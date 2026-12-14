// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @title FlashLiquidatorHL — Lean Solar-compiled HyperEVM (chain 999) Multi-Protocol Flash Liquidator
/// @notice Supports Morpho Blue (native 0% callback: 1-hop, 2-hop, and arbitrary multi-hop swapPlan),
///         Aave V3 (HyperLend & HypurrFi via Morpho 0% flashLoan), Euler V2 EVK (EVC batch via
///         Morpho 0% flashLoan), and Felix feUSD redemptions (via Morpho 0% flashLoan).
///         Uses EIP-1153 transient guards, USDT0-safe auto-approve, balance-delta accounting,
///         13 V3/Algebra/CL callbacks, and compact 65-byte packed swapPlan decoding.

struct MarketParams {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IERC20 {
    function balanceOf(address who) external view returns (uint256);
}

interface IWHYPE {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

interface IMorpho {
    function liquidate(
        MarketParams calldata marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes calldata data
    ) external returns (uint256 seized, uint256 repaid);
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IAaveV3Pool {
    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bool receiveAToken
    ) external;
}

interface IEVC {
    struct BatchItem {
        address targetContract;
        address onBehalfOfAccount;
        uint256 value;
        bytes data;
    }
    function enableController(address account, address vault) external;
    function enableCollateral(address account, address vault) external;
    function disableCollateral(address account, address vault) external;
    function batch(BatchItem[] calldata items) external payable;
}

interface IEVault {
    function liquidate(address violator, address collateral, uint256 repayAssets, uint256 minYieldBalance) external;
    function repay(uint256 amount, address receiver) external returns (uint256);
    function disableController() external;
}

interface ICollateralRegistry {
    function redeemCollateral(uint256 _feUSDAmount, uint256 _maxIterations, uint256 _maxFeePercentage) external;
}

interface IUniswapV2Pair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IUniswapV3Pool {
    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160 sqrtPriceLimitX96,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1);
}

interface IERC4626 {
    function deposit(uint256 assets, address receiver) external returns (uint256 shares);
    function redeem(uint256 shares, address receiver, address owner) external returns (uint256 assets);
}

interface IWooPP {
    function swap(address tokenIn, address tokenOut, uint256 amount, uint256 minimum, address to, address rebateTo) external;
}

interface ILadderPool {
    function swapExactIn(address token, uint256 amount, uint256 minimum, address to, uint256 deadline) external;
}

interface ISovereignPool {
    struct SovereignPoolSwapContextData {
        bytes externalContext;
        bytes verifierContext;
        bytes swapCallbackContext;
        bytes swapFeeModuleContext;
    }
    struct SovereignPoolSwapParams {
        bool isSwapCallback;
        bool isZeroToOne;
        uint256 amountIn;
        uint256 amountOutMin;
        uint256 deadline;
        address recipient;
        address swapTokenOut;
        SovereignPoolSwapContextData swapContext;
    }
    function swap(SovereignPoolSwapParams calldata _swapParams) external returns (uint256 amountInUsed, uint256 amountOut);
}

interface IBalancerV3Vault {
    struct VaultSwapParams {
        uint8 kind;
        address pool;
        address tokenIn;
        address tokenOut;
        uint256 amountGivenRaw;
        uint256 limitRaw;
        bytes userData;
    }
    function unlock(bytes calldata data) external returns (bytes memory result);
    function swap(VaultSwapParams calldata params)
        external returns (uint256 amountCalculated, uint256 amountIn, uint256 amountOut);
    function settle(address token, uint256 amountHint) external returns (uint256 credit);
    function sendTo(address token, address to, uint256 amount) external;
}

uint160 constant MIN_SQRT_RATIO_PLUS_ONE  = 4295128740;
uint160 constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

contract FlashLiquidatorHL {
    address public immutable owner;
    address public constant MORPHO            = 0x68e37dE8d93d3496ae143F2E900490f6280C57cD;
    address public constant WHYPE             = 0x5555555555555555555555555555555555555555;
    address public constant FEUSD             = 0x02c6a2fA58cC01A18B8D9E00eA48d65E4dF26c70;
    address public constant BALANCER_V3_VAULT = 0xbA1333333333a1BA1108E8412f11850A5C319bA9;

    // EIP-1153 transient execution state (zero SSTORE on hot paths).
    // _active: 0=idle, 1=Morpho legacy, 2=callback done, 3=Morpho multi, 4=AaveV3, 5=EulerV2, 6=Felix
    uint256 private transient _active;
    address private transient _expectedPool;
    uint256 private transient _preColl;
    uint256 private transient _preLoan;

    error NotOwner();
    error Reentrant();
    error BadCaller();
    error BadPool();
    error BadPlan();
    error UnknownKind(uint8 kind);
    error InsufficientProfit(uint256 loanBalance, uint256 required);
    error TransferFailed();

    constructor() {
        owner = msg.sender;
    }

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    receive() external payable {}

    /// @notice One-time max approval for Morpho Blue so hot-path liquidations skip approve (~25k gas saved).
    function approveMorpho(address token) external onlyOwner {
        _forceApprove(token, MORPHO, type(uint256).max);
    }

    /// @notice One-time max approval for any lending pool/vault (HyperLend, HypurrFi, Euler EVK).
    function approveSpender(address token, address spender) external onlyOwner {
        _forceApprove(token, spender, type(uint256).max);
    }

    // ---- Morpho Blue entrypoints (existing 1-hop & 2-hop preserved intact + new multi-hop) ----

    /// @notice 1-hop Morpho Blue liquidation: seize collateral -> V3/Algebra swap -> repay Morpho -> profit to owner.
    function liquidateMorpho(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        address swapPool,
        bool zeroForOne,
        uint256 minProfit,
        bool unwrapWhypeToOwner
    ) external onlyOwner {
        _liquidate(
            mp,
            borrower,
            seizedAssets,
            repaidShares,
            swapPool,
            zeroForOne,
            address(0),
            address(0),
            false,
            minProfit,
            unwrapWhypeToOwner
        );
    }

    /// @notice 2-hop Morpho Blue liquidation for non-WHYPE pairs (e.g. UBTC -> WHYPE -> USDe).
    function liquidateMorpho2Hop(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        address swapPool,
        bool zeroForOne,
        address swapPool2,
        address midToken,
        bool zeroForOne2,
        uint256 minProfit,
        bool unwrapWhypeToOwner
    ) external onlyOwner {
        if (swapPool2 == address(0) || midToken == address(0)) revert BadPool();
        _liquidate(
            mp,
            borrower,
            seizedAssets,
            repaidShares,
            swapPool,
            zeroForOne,
            swapPool2,
            midToken,
            zeroForOne2,
            minProfit,
            unwrapWhypeToOwner
        );
    }

    function _liquidate(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        address swapPool,
        bool zeroForOne,
        address swapPool2,
        address midToken,
        bool zeroForOne2,
        uint256 minProfit,
        bool unwrapWhypeToOwner
    ) internal {
        if (_active != 0) revert Reentrant();
        if (swapPool == address(0)) revert BadPool();
        _active = 1;
        _preColl = _bal(mp.collateralToken);
        _preLoan = _bal(mp.loanToken);
        bytes memory cbData = abi.encode(
            mp.collateralToken,
            mp.loanToken,
            swapPool,
            zeroForOne,
            swapPool2,
            midToken,
            zeroForOne2,
            minProfit,
            unwrapWhypeToOwner
        );
        IMorpho(MORPHO).liquidate(mp, borrower, seizedAssets, repaidShares, cbData);
        if (_active != 2) revert BadCaller();
        _active = 0;
    }

    /// @notice Multi-hop Morpho Blue liquidation supporting V2/V3/Algebra/Solidly/ERC4626/WOOFi/CustomPMM/ValantisSTEX/BalancerV3.
    function liquidateMorphoMulti(
        MarketParams calldata mp,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external onlyOwner {
        if (_active != 0) revert Reentrant();
        _active = 3;
        _preColl = _bal(mp.collateralToken);
        _preLoan = _bal(mp.loanToken);
        bytes memory cbData = abi.encode(mp.collateralToken, mp.loanToken, minProfit, swapPlan);
        IMorpho(MORPHO).liquidate(mp, borrower, seizedAssets, repaidShares, cbData);
        if (_active != 2) revert BadCaller();
        _active = 0;
    }

    // ---- Morpho-flashloan-funded multi-protocol entrypoints ----

    /// @notice Parameterized Aave V3 liquidation (HyperLend 0x00a89d... & HypurrFi 0xcecce0...) funded by 0% Morpho flashLoan.
    function liquidateAaveV3(
        address pool,
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external onlyOwner {
        if (_active != 0) revert Reentrant();
        if (pool == address(0) || debtToCover == 0) revert BadPool();
        _active = 4;
        _preColl = _bal(collateralAsset);
        _preLoan = _bal(debtAsset);
        IMorpho(MORPHO).flashLoan(
            debtAsset,
            debtToCover,
            abi.encode(pool, collateralAsset, debtAsset, user, minProfit, swapPlan)
        );
        if (_active != 2) revert BadCaller();
        _active = 0;
    }

    /// @notice Euler V2 EVK liquidation (via EVC batch) funded by 0% Morpho flashLoan.
    function liquidateEulerV2(
        address evc,
        address liabilityVault,
        address violator,
        address collateralVault,
        uint256 repayAssets,
        address debtToken,
        address colToken,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external onlyOwner {
        if (_active != 0) revert Reentrant();
        if (liabilityVault == address(0) || collateralVault == address(0) || repayAssets == 0) revert BadPool();
        _active = 5;
        _preColl = _bal(colToken);
        _preLoan = _bal(debtToken);
        IMorpho(MORPHO).flashLoan(
            debtToken,
            repayAssets,
            abi.encode(evc, liabilityVault, violator, collateralVault, debtToken, colToken, minProfit, swapPlan)
        );
        if (_active != 2) revert BadCaller();
        _active = 0;
    }

    /// @notice Felix feUSD (Liquity V2) redemption arbitrage funded by 0% Morpho flashLoan.
    function redeemFelixFeUsd(
        address collateralRegistry,
        uint256 feUsdAmount,
        uint256 maxIterations,
        uint256 maxFeePct,
        address collateralToken,
        bytes calldata swapPlan,
        uint256 minProfit
    ) external onlyOwner {
        if (_active != 0) revert Reentrant();
        if (collateralRegistry == address(0) || feUsdAmount == 0) revert BadPool();
        address feUsdToken = _resolveFeUsd(collateralRegistry);
        _active = 6;
        _preColl = _bal(collateralToken);
        _preLoan = _bal(feUsdToken);
        IMorpho(MORPHO).flashLoan(
            feUsdToken,
            feUsdAmount,
            abi.encode(collateralRegistry, maxIterations, maxFeePct, collateralToken, feUsdToken, minProfit, swapPlan)
        );
        if (_active != 2) revert BadCaller();
        _active = 0;
    }

    function _resolveFeUsd(address registry) internal view returns (address tok) {
        (bool ok, bytes memory ret) = registry.staticcall(abi.encodeWithSignature("boldToken()"));
        if (ok && ret.length >= 32) {
            tok = abi.decode(ret, (address));
            if (tok != address(0)) return tok;
        }
        (ok, ret) = registry.staticcall(abi.encodeWithSignature("feUSDToken()"));
        if (ok && ret.length >= 32) {
            tok = abi.decode(ret, (address));
            if (tok != address(0)) return tok;
        }
        return FEUSD;
    }

    // ---- Morpho Blue callbacks ----

    /// @notice Morpho Blue liquidate callback. Receives collateral before Morpho pulls repaidAssets.
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        uint256 mode = _active;
        if (msg.sender != MORPHO || (mode != 1 && mode != 3)) revert BadCaller();
        _active = 2;

        address loanToken;
        uint256 minProfit;
        bool unwrapWhypeToOwner;

        if (mode == 1) {
            address collateralToken;
            address swapPool;
            bool zeroForOne;
            address swapPool2;
            address midToken;
            bool zeroForOne2;
            (
                collateralToken,
                loanToken,
                swapPool,
                zeroForOne,
                swapPool2,
                midToken,
                zeroForOne2,
                minProfit,
                unwrapWhypeToOwner
            ) = abi.decode(
                data,
                (address, address, address, bool, address, address, bool, uint256, bool)
            );
            uint256 seized = _bal(collateralToken) - _preColl;
            if (swapPool2 == address(0)) {
                _swapV3(swapPool, collateralToken, zeroForOne, seized);
            } else {
                uint256 midAmt = _swapV3(swapPool, collateralToken, zeroForOne, seized);
                _swapV3(swapPool2, midToken, zeroForOne2, midAmt);
            }
        } else {
            address collateralToken;
            bytes memory swapPlan;
            (collateralToken, loanToken, minProfit, swapPlan) =
                abi.decode(data, (address, address, uint256, bytes));
            uint256 seized = _bal(collateralToken) - _preColl;
            _runSwapPlan(swapPlan, seized);
            unwrapWhypeToOwner = (loanToken == WHYPE);
        }

        uint256 postLoan = _bal(loanToken);
        uint256 preL = _preLoan;
        uint256 gained = postLoan >= preL ? postLoan - preL : 0;
        uint256 required = repaidAssets + minProfit;
        if (gained < required) revert InsufficientProfit(gained, required);

        _ensureApprove(loanToken, MORPHO, repaidAssets);
        _payout(loanToken, gained - repaidAssets, unwrapWhypeToOwner);
    }

    /// @notice Morpho Blue 0% flashLoan callback for Aave V3, Euler V2 EVK, and Felix feUSD redemptions.
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        uint256 mode = _active;
        if (msg.sender != MORPHO || mode < 4 || mode > 6) revert BadCaller();
        _active = 2;

        address loanToken;
        uint256 minProfit;

        if (mode == 4) {
            (
                address pool,
                address collateralAsset,
                address debtAsset,
                address user,
                uint256 mp,
                bytes memory swapPlan
            ) = abi.decode(data, (address, address, address, address, uint256, bytes));
            loanToken = debtAsset;
            minProfit = mp;
            _ensureApprove(debtAsset, pool, assets);
            IAaveV3Pool(pool).liquidationCall(collateralAsset, debtAsset, user, assets, false);
            uint256 seized = _bal(collateralAsset) - _preColl;
            if (seized == 0) revert BadPlan();
            _runSwapPlan(swapPlan, seized);
        } else if (mode == 5) {
            (
                address evc,
                address liabilityVault,
                address violator,
                address collateralVault,
                address debtToken,
                address colToken,
                uint256 mp,
                bytes memory swapPlan
            ) = abi.decode(data, (address, address, address, address, address, address, uint256, bytes));
            loanToken = debtToken;
            minProfit = mp;
            uint256 preShares = _bal(collateralVault);
            _ensureApprove(debtToken, liabilityVault, assets);
            if (evc != address(0)) {
                IEVC.BatchItem[] memory items = new IEVC.BatchItem[](6);
                items[0] = IEVC.BatchItem(evc, address(0), 0, abi.encodeCall(IEVC.enableController, (address(this), liabilityVault)));
                items[1] = IEVC.BatchItem(evc, address(0), 0, abi.encodeCall(IEVC.enableCollateral, (address(this), collateralVault)));
                items[2] = IEVC.BatchItem(liabilityVault, address(this), 0, abi.encodeCall(IEVault.liquidate, (violator, collateralVault, assets, 0)));
                items[3] = IEVC.BatchItem(liabilityVault, address(this), 0, abi.encodeCall(IEVault.repay, (type(uint256).max, address(this))));
                items[4] = IEVC.BatchItem(liabilityVault, address(this), 0, abi.encodeCall(IEVault.disableController, ()));
                items[5] = IEVC.BatchItem(evc, address(0), 0, abi.encodeCall(IEVC.disableCollateral, (address(this), collateralVault)));
                IEVC(evc).batch(items);
            } else {
                IEVault(liabilityVault).liquidate(violator, collateralVault, assets, 0);
                IEVault(liabilityVault).repay(type(uint256).max, address(this));
            }
            if (collateralVault != colToken) {
                uint256 shares = _bal(collateralVault) - preShares;
                if (shares > 0) IERC4626(collateralVault).redeem(shares, address(this), address(this));
            }
            uint256 seized = _bal(colToken) - _preColl;
            if (seized == 0) revert BadPlan();
            _runSwapPlan(swapPlan, seized);
        } else {
            (
                address collateralRegistry,
                uint256 maxIterations,
                uint256 maxFeePct,
                address collateralToken,
                address feUsdToken,
                uint256 mp,
                bytes memory swapPlan
            ) = abi.decode(data, (address, uint256, uint256, address, address, uint256, bytes));
            loanToken = feUsdToken;
            minProfit = mp;
            _ensureApprove(feUsdToken, collateralRegistry, assets);
            uint256 preEth = address(this).balance;
            ICollateralRegistry(collateralRegistry).redeemCollateral(assets, maxIterations, maxFeePct);
            uint256 seized = _bal(collateralToken) - _preColl;
            if (collateralToken == WHYPE && seized == 0 && address(this).balance > preEth) {
                seized = address(this).balance - preEth;
                IWHYPE(WHYPE).deposit{value: seized}();
            }
            if (seized == 0) revert BadPlan();
            _runSwapPlan(swapPlan, seized);
        }

        uint256 postLoan = _bal(loanToken);
        uint256 preL = _preLoan;
        uint256 gained = postLoan >= preL ? postLoan - preL : 0;
        uint256 required = assets + minProfit;
        if (gained < required) revert InsufficientProfit(gained, required);

        _ensureApprove(loanToken, MORPHO, assets);
        _payout(loanToken, gained - assets, loanToken == WHYPE);
    }

    // ---- Compact multi-step swapPlan decoder (1 + 65*N bytes) ----
    // Step record (65 bytes):
    //   [0]      uint8   kind (0=V2, 1=V3, 2=Algebra, 3=Solidly, 4=ERC4626, 5=WOOFi, 6=CustomPMM, 7=ValantisSTEX, 8=BalancerV3)
    //   [1..21]  address pool
    //   [21..41] address tokenIn
    //   [41..61] address tokenOut
    //   [61]     uint8   flags (bit0=zeroForOne / 4626 deposit(1) vs redeem(0); bit1=Solidly isStable)
    //   [62..65] uint24  fee (ppm)

    function _runSwapPlan(bytes memory plan, uint256 amountIn) internal returns (uint256 carry) {
        carry = amountIn;
        uint256 len = plan.length;
        if (len == 0) return carry;
        uint256 n = uint8(plan[0]);
        if (n == 0 || n > 8 || len != 1 + n * 65) revert BadPlan();

        for (uint256 i = 0; i < n; ) {
            uint8 kind;
            address pool;
            address tokenIn;
            address tokenOut;
            uint8 flags;
            uint24 fee;
            assembly {
                let ptr := add(add(plan, 33), mul(i, 65))
                kind     := byte(0, mload(ptr))
                pool     := shr(96, mload(add(ptr, 1)))
                tokenIn  := shr(96, mload(add(ptr, 21)))
                tokenOut := shr(96, mload(add(ptr, 41)))
                flags    := byte(0, mload(add(ptr, 61)))
                fee      := shr(232, mload(add(ptr, 62)))
            }
            carry = _execStep(kind, pool, tokenIn, tokenOut, flags, fee, carry);
            unchecked { ++i; }
        }
    }

    function _execStep(
        uint8 kind,
        address pool,
        address tokenIn,
        address tokenOut,
        uint8 flags,
        uint24 fee,
        uint256 amountIn
    ) internal returns (uint256 amountOut) {
        bool zfo = (flags & 1) != 0;
        if (kind == 1 || kind == 2) {
            return _swapV3(pool, tokenIn, zfo, amountIn);
        }
        if (kind == 0) {
            (uint112 r0, uint112 r1,) = IUniswapV2Pair(pool).getReserves();
            (uint256 rIn, uint256 rOut) = zfo ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
            uint256 inFee = amountIn * (1_000_000 - uint256(fee));
            amountOut = (inFee * rOut) / (rIn * 1_000_000 + inFee);
            _transfer(tokenIn, pool, amountIn);
            IUniswapV2Pair(pool).swap(zfo ? 0 : amountOut, zfo ? amountOut : 0, address(this), "");
            return amountOut;
        }
        if (kind == 3) {
            (uint112 r0, uint112 r1,) = IUniswapV2Pair(pool).getReserves();
            (uint256 rIn, uint256 rOut) = zfo ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
            uint256 netIn = amountIn * (1_000_000 - uint256(fee)) / 1_000_000;
            amountOut = (flags & 2) != 0
                ? _solidlyStableOut(rIn, rOut, netIn)
                : (netIn * rOut) / (rIn + netIn);
            _transfer(tokenIn, pool, amountIn);
            IUniswapV2Pair(pool).swap(zfo ? 0 : amountOut, zfo ? amountOut : 0, address(this), "");
            return amountOut;
        }
        if (kind == 4) {
            if (zfo) {
                _ensureApprove(tokenIn, pool, amountIn);
                return IERC4626(pool).deposit(amountIn, address(this));
            }
            return IERC4626(pool).redeem(amountIn, address(this), address(this));
        }
        if (kind == 5) {
            uint256 beforeBal = _bal(tokenOut);
            _transfer(tokenIn, pool, amountIn);
            IWooPP(pool).swap(tokenIn, tokenOut, amountIn, 1, address(this), address(0));
            amountOut = _bal(tokenOut) - beforeBal;
            if (amountOut == 0) revert BadPlan();
            return amountOut;
        }
        if (kind == 6) {
            uint256 beforeBal = _bal(tokenOut);
            _forceApprove(tokenIn, pool, amountIn);
            ILadderPool(pool).swapExactIn(tokenIn, amountIn, 1, address(this), block.timestamp);
            _approveRaw(tokenIn, pool, 0);
            amountOut = _bal(tokenOut) - beforeBal;
            if (amountOut == 0) revert BadPlan();
            return amountOut;
        }
        if (kind == 7) {
            uint256 beforeBal = _bal(tokenOut);
            _forceApprove(tokenIn, pool, amountIn);
            ISovereignPool(pool).swap(
                ISovereignPool.SovereignPoolSwapParams({
                    isSwapCallback: false,
                    isZeroToOne: zfo,
                    amountIn: amountIn,
                    amountOutMin: 1,
                    deadline: block.timestamp,
                    recipient: address(this),
                    swapTokenOut: tokenOut,
                    swapContext: ISovereignPool.SovereignPoolSwapContextData("", "", "", "")
                })
            );
            _approveRaw(tokenIn, pool, 0);
            amountOut = _bal(tokenOut) - beforeBal;
            if (amountOut == 0) revert BadPlan();
            return amountOut;
        }
        if (kind == 8) {
            _expectedPool = BALANCER_V3_VAULT;
            bytes memory res = IBalancerV3Vault(BALANCER_V3_VAULT).unlock(
                abi.encodeCall(this.balancerV3SwapHook, (pool, tokenIn, tokenOut, amountIn))
            );
            if (_expectedPool != address(0)) revert BadCaller();
            return abi.decode(res, (uint256));
        }
        revert UnknownKind(kind);
    }

    function balancerV3SwapHook(
        address pool,
        address tokenIn,
        address tokenOut,
        uint256 amountIn
    ) external returns (uint256 amountOut) {
        if (msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
        _expectedPool = address(0);
        (,, amountOut) = IBalancerV3Vault(msg.sender).swap(
            IBalancerV3Vault.VaultSwapParams(0, pool, tokenIn, tokenOut, amountIn, 1, "")
        );
        _transfer(tokenIn, msg.sender, amountIn);
        IBalancerV3Vault(msg.sender).settle(tokenIn, amountIn);
        IBalancerV3Vault(msg.sender).sendTo(tokenOut, address(this), amountOut);
    }

    function _solidlyStableOut(uint256 x, uint256 y, uint256 dx) internal pure returns (uint256) {
        uint256 xy = x * y / 1e18;
        uint256 k = xy * (x * x / 1e18 + y * y / 1e18) / 1e18;
        uint256 xNew = x + dx;
        uint256 dy = y * dx / (x + dx);
        for (uint256 i = 0; i < 8; ) {
            uint256 yNew = y - dy;
            uint256 xyNew = xNew * yNew / 1e18;
            uint256 kNew = xyNew * (xNew * xNew / 1e18 + yNew * yNew / 1e18) / 1e18;
            uint256 denom = 3 * yNew * yNew / 1e18 + xNew * xNew / 1e18;
            if (kNew >= k) {
                if (kNew == k) break;
                dy = dy + (kNew - k) * 1e18 / denom;
                if (dy > y) dy = y - 1;
            } else {
                dy = dy - (k - kNew) * 1e18 / denom;
            }
            unchecked { ++i; }
        }
        return dy;
    }

    // ---- V3 / Algebra swap & multi-DEX callbacks ----

    function _swapV3(address pool, address tokenIn, bool zeroForOne, uint256 amountIn)
        internal
        returns (uint256 amountOut)
    {
        _expectedPool = pool;
        (int256 a0, int256 a1) = IUniswapV3Pool(pool).swap(
            address(this),
            zeroForOne,
            int256(amountIn),
            zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(tokenIn)
        );
        if (_expectedPool != address(0)) revert BadCaller();
        amountOut = uint256(-(zeroForOne ? a1 : a0));
    }

    function _v3Callback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) internal {
        if (msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
        _expectedPool = address(0);
        uint256 owed = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        address tokenIn = abi.decode(data, (address));
        _transfer(tokenIn, msg.sender, owed);
    }

    function uniswapV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function hyperswapV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function pancakeV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function algebraSwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function laminarV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function prjxV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function ramsesV2SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function hybraV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function ramsesV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function kittenswapV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function gliquidSwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function nestV3SwapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }
    function swapCallback(int256 a0, int256 a1, bytes calldata d) external { _v3Callback(a0, a1, d); }

    // ---- Helpers & owner rescue ----

    function _bal(address token) internal view returns (uint256) {
        return IERC20(token).balanceOf(address(this));
    }

    function _payout(address loanToken, uint256 profit, bool unwrapWhype) internal {
        if (profit == 0) return;
        if (unwrapWhype && loanToken == WHYPE) {
            IWHYPE(WHYPE).withdraw(profit);
            (bool ok,) = owner.call{value: profit}("");
            if (!ok) revert TransferFailed();
        } else {
            _transfer(loanToken, owner, profit);
        }
    }

    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0xa9059cbb, to, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function _approveRaw(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0x095ea7b3, spender, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    /// @dev USDT0-safe approve: resets non-zero allowance to 0 before setting target amount.
    function _forceApprove(address token, address spender, uint256 amount) internal {
        if (amount != 0) {
            (bool okA, bytes memory retA) = token.staticcall(
                abi.encodeWithSelector(0xdd62ed3e, address(this), spender)
            );
            if (okA && retA.length >= 32 && abi.decode(retA, (uint256)) != 0) {
                _approveRaw(token, spender, 0);
            }
        }
        _approveRaw(token, spender, amount);
    }

    /// @dev Zero-SSTORE hot-path check: only auto-approves (USDT0-safe) when allowance < needed.
    function _ensureApprove(address token, address spender, uint256 needed) internal {
        (bool okA, bytes memory retA) = token.staticcall(
            abi.encodeWithSelector(0xdd62ed3e, address(this), spender)
        );
        uint256 cur = (okA && retA.length >= 32) ? abi.decode(retA, (uint256)) : 0;
        if (cur >= needed) return;
        if (cur != 0) _approveRaw(token, spender, 0);
        _approveRaw(token, spender, type(uint256).max);
    }

    /// @notice Rescue ERC20 tokens (or native HYPE when token == address(0)).
    function rescue(address token, address to, uint256 amount) external onlyOwner {
        if (token == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            _transfer(token, to, amount);
        }
    }
}
