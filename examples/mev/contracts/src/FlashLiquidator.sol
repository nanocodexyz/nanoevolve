// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @notice Minimal ERC-20 surface. Transfers and approvals go through low-level calls that also
/// accept tokens returning nothing (USDT).
interface IERC20 {
    function balanceOf(address who) external view returns (uint256);
    function allowance(address owner, address spender) external view returns (uint256);
}

interface IWETH {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

struct MarketParams {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;

    function liquidate(
        MarketParams memory marketParams,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes memory data
    ) external returns (uint256, uint256);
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

interface IComet {
    function absorb(address absorber, address[] calldata accounts) external;
    function buyCollateral(address asset, uint256 minAmount, uint256 baseAmount, address recipient) external;
}

interface IBalancerVault {
    struct SingleSwap {
        bytes32 poolId;
        uint8 kind; // 0 = GIVEN_IN
        address assetIn;
        address assetOut;
        uint256 amount;
        bytes userData;
    }

    struct FundManagement {
        address sender;
        bool fromInternalBalance;
        address recipient;
        bool toInternalBalance;
    }

    function flashLoan(address recipient, address[] calldata tokens, uint256[] calldata amounts, bytes calldata userData)
        external;

    function swap(SingleSwap memory singleSwap, FundManagement memory funds, uint256 limit, uint256 deadline)
        external
        returns (uint256 amountCalculated);
}

interface IUniswapV2Pair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function token0() external view returns (address);
    function token1() external view returns (address);
}

interface IFewToken {
    function wrap(uint256 amount) external;
    function unwrap(uint256 amount) external;
}

interface ILitePsm {
    function sellGem(address usr, uint256 gemAmt) external returns (uint256 daiOutWad);
    function buyGem(address usr, uint256 gemAmt) external returns (uint256 daiInWad);
    function tout() external view returns (uint256);
    function to18ConversionFactor() external view returns (uint256);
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

struct PoolKey {
    address currency0;
    address currency1;
    uint24 fee;
    int24 tickSpacing;
    address hooks;
}

struct SwapParams {
    bool zeroForOne;
    int256 amountSpecified;
    uint160 sqrtPriceLimitX96;
}

interface IPoolManager {
    function unlock(bytes calldata data) external returns (bytes memory);
    function swap(PoolKey memory key, SwapParams memory params, bytes calldata hookData)
        external
        returns (int256 delta);
    function sync(address currency) external;
    function settle() external payable returns (uint256 paid);
    function take(address currency, address to, uint256 amount) external;
}

interface ICurveI128 {
    function exchange(int128 i, int128 j, uint256 dx, uint256 minDy) external payable;
    function exchange_underlying(int128 i, int128 j, uint256 dx, uint256 minDy) external payable;
}

interface ICurveU256 {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy) external payable;
    function exchange_underlying(uint256 i, uint256 j, uint256 dx, uint256 minDy) external payable;
}

interface ICurveCryptoEth {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy, bool useEth) external payable;
}

interface IERC4626 {
    function deposit(uint256 assets, address receiver) external returns (uint256 shares);
    function redeem(uint256 shares, address receiver, address owner) external returns (uint256 assets);
}

interface IFluidDexT1 {
    function swapInWithCallback(bool swap0to1, uint256 amountIn, uint256 amountOutMin, address to)
        external
        payable
        returns (uint256 amountOut);
}

/// @notice Multi-protocol, multi-venue atomic flash-liquidation executor for Ethereum mainnet.
///
/// Supports:
///   1. Morpho Blue native flash-liquidation (liquidate -> onMorphoLiquidate callback, zero flashloan).
///   2. Aave V3 liquidationCall funded by a Morpho Blue or Balancer V2 flashloan.
///   3. Compound V3 (Comet) optional absorb + buyCollateral funded by a Morpho Blue or Balancer V2 flashloan.
///
/// Reuses the exact 13-field Step struct and 9-venue swap dispatch of FlashArb so the Rust PoolGraph
/// routes directly into FlashLiquidator. Profit surplus is optionally converted to WETH via profitSteps,
/// pays bidBps as ETH to block.coinbase, enforces minProfit, and sends the remainder to owner.
contract FlashLiquidator {
    struct Step {
        uint8 kind;
        address pool;
        bytes32 poolId;
        address tokenIn;
        address tokenOut;
        bool zeroForOne;
        uint24 fee;
        int24 tickSpacing;
        address hooks;
        uint8 curveI;
        uint8 curveJ;
        uint8 flags;
        uint256 amountOverride;
    }

    struct MorphoMeta {
        address collateralToken;
        address loanToken;
        uint256 collateralBefore;
        uint256 minProfit;
        uint256 bidBps;
    }

    struct AaveMeta {
        address collateralAsset;
        address debtAsset;
        address borrower;
        uint256 minProfit;
        uint256 bidBps;
    }

    struct CometMeta {
        address comet;
        address collateralAsset;
        address baseAsset;
        uint256 minCollateralAmount;
        uint256 minProfit;
        uint256 bidBps;
    }

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant MORPHO = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address internal constant AAVE_V3_POOL = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;
    address internal constant FLUID_LIQUIDITY = 0x52Aa899454998Be5b000Ad077a46Bbe360F4e497;
    address internal constant FLUID_NATIVE = 0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE;

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    uint256 internal constant MAX_STEPS = 256;
    uint8 internal constant KIND_FLUID_DEX = 9;
    uint8 internal constant FLASH_MORPHO = 0;
    uint8 internal constant FLASH_BALANCER = 1;

    uint8 internal constant FLAG_UNDERLYING = 1;
    uint8 internal constant FLAG_UINT_INDEX = 2;
    uint8 internal constant FLAG_NATIVE = 4;

    uint8 internal constant CB_NONE = 0;
    uint8 internal constant CB_MORPHO_LIQ = 1;
    uint8 internal constant CB_MORPHO_FLASH = 2;
    uint8 internal constant CB_BALANCER_FLASH = 3;

    uint8 internal constant FLASH_MODE_AAVE = 1;
    uint8 internal constant FLASH_MODE_COMET = 2;

    address public immutable owner;

    /// 0 = idle, 1 = awaiting protocol callback, 2 = inside callback running liquidation & swaps.
    uint8 private _phase;
    /// Expected callback during _phase == 1 (consumed on entry into _phase == 2).
    uint8 private _expectedCallback;
    /// Set while inside PoolManager.unlock (guards unlockCallback, consumed on entry).
    bool private _inV4Unlock;
    /// Active V3 / PancakeV3 pool during a swap (guards V3 callbacks, consumed on entry).
    address private _expectedPool;
    /// Active Fluid DexT1 pool during a swap (guards dexCallback, consumed on entry).
    address private _expectedFluidPool;

    error NotOwner();
    error BadBid();
    error BadCaller();
    error BadRoute();
    error BadStep(uint256 index);
    error BadFlashSource();
    error UnknownKind(uint8 kind);
    error Reentrant();
    error ZeroLiquidation();
    error V4PoolMismatch();
    error V4Partial();
    error TransferFailed();
    error ApproveFailed();
    error BidFailed();
    error InsufficientProfit(uint256 finalAmount, uint256 owed, uint256 minProfit);

    constructor() {
        owner = msg.sender;
    }

    /// Accepts ETH only while a liquidation route is running (WETH withdrawals, Curve / V4 ETH legs).
    receive() external payable {
        if (_phase != 2) revert BadCaller();
    }

    // ---------------------------------------------------------------------------------------------
    // Entry points
    // ---------------------------------------------------------------------------------------------

    /// @notice Executes an atomic Morpho Blue native flash-liquidation (no external flashloan).
    /// Exactly one of seizedAssets or repaidShares must be non-zero.
    function executeMorphoLiquidation(
        MarketParams calldata market,
        address borrower,
        uint256 seizedAssets,
        uint256 repaidShares,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps
    ) external {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
        if ((seizedAssets == 0) == (repaidShares == 0)) revert ZeroLiquidation();
        _validateRouteAndBid(market.collateralToken, market.loanToken, bidBps, swapSteps, profitSteps);

        bytes memory cbData = abi.encode(
            MorphoMeta({
                collateralToken: market.collateralToken,
                loanToken: market.loanToken,
                collateralBefore: IERC20(market.collateralToken).balanceOf(address(this)),
                minProfit: minProfit,
                bidBps: bidBps
            }),
            abi.encode(swapSteps),
            abi.encode(profitSteps)
        );

        _phase = 1;
        _expectedCallback = CB_MORPHO_LIQ;
        IMorpho(MORPHO).liquidate(market, borrower, seizedAssets, repaidShares, cbData);
        if (_phase != 2) revert BadCaller();
        _phase = 0;
        _expectedCallback = CB_NONE;
    }

    /// @notice Executes an atomic Aave V3 liquidation funded by a Morpho Blue or Balancer V2 flashloan.
    function executeAaveV3Liquidation(
        uint8 flashSource,
        address collateralAsset,
        address debtAsset,
        address borrower,
        uint256 debtToCover,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps
    ) external {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
        if (debtToCover == 0) revert ZeroLiquidation();
        _validateRouteAndBid(collateralAsset, debtAsset, bidBps, swapSteps, profitSteps);

        bytes memory payload = abi.encode(
            AaveMeta({
                collateralAsset: collateralAsset,
                debtAsset: debtAsset,
                borrower: borrower,
                minProfit: minProfit,
                bidBps: bidBps
            }),
            abi.encode(swapSteps),
            abi.encode(profitSteps)
        );

        _initiateFlashLoan(flashSource, debtAsset, debtToCover, abi.encode(FLASH_MODE_AAVE, payload));
    }

    /// @notice Executes an atomic Compound V3 (Comet) absorb + buyCollateral liquidation funded by a
    /// Morpho Blue or Balancer V2 flashloan. absorbAccounts may be empty if already absorbed.
    function executeCometLiquidation(
        uint8 flashSource,
        address comet,
        address collateralAsset,
        address baseAsset,
        address[] calldata absorbAccounts,
        uint256 baseAmount,
        uint256 minCollateralAmount,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps
    ) external {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
        if (comet == address(0) || baseAmount == 0) revert ZeroLiquidation();
        _validateRouteAndBid(collateralAsset, baseAsset, bidBps, swapSteps, profitSteps);

        bytes memory payload = abi.encode(
            CometMeta({
                comet: comet,
                collateralAsset: collateralAsset,
                baseAsset: baseAsset,
                minCollateralAmount: minCollateralAmount,
                minProfit: minProfit,
                bidBps: bidBps
            }),
            abi.encode(absorbAccounts),
            abi.encode(swapSteps),
            abi.encode(profitSteps)
        );

        _initiateFlashLoan(flashSource, baseAsset, baseAmount, abi.encode(FLASH_MODE_COMET, payload));
    }

    /// @notice Recovers tokens (or ETH when token is the zero address) stuck in the contract.
    function rescue(address token, address to, uint256 amount) external {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
        if (token == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            _transfer(token, to, amount);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Protocol & flashloan callbacks
    // ---------------------------------------------------------------------------------------------

    /// @dev Morpho Blue native liquidation callback. Seized collateral is already in this contract;
    /// Morpho pulls repaidAssets of loanToken via transferFrom immediately after this returns.
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _expectedCallback != CB_MORPHO_LIQ) revert BadCaller();
        _phase = 2;
        _expectedCallback = CB_NONE;

        (MorphoMeta memory meta, bytes memory swapBytes, bytes memory profitBytes) =
            abi.decode(data, (MorphoMeta, bytes, bytes));
        uint256 seized = IERC20(meta.collateralToken).balanceOf(address(this)) - meta.collateralBefore;
        if (seized == 0) revert ZeroLiquidation();

        uint256 loanOut = _route(meta.collateralToken, seized, _decodeSteps(swapBytes));
        _settleProfit(meta.loanToken, loanOut, repaidAssets, meta.minProfit, meta.bidBps, _decodeSteps(profitBytes));
        _forceApprove(meta.loanToken, MORPHO, repaidAssets);
    }

    /// @dev Morpho Blue flashloan callback (used for Aave V3 and Compound V3).
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _expectedCallback != CB_MORPHO_FLASH) revert BadCaller();
        _phase = 2;
        _expectedCallback = CB_NONE;

        address token = _dispatchFlashLiquidation(assets, 0, data);
        _forceApprove(token, MORPHO, assets);
    }

    /// @dev Balancer V2 flashloan callback (used for Aave V3 and Compound V3).
    function receiveFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        uint256[] calldata feeAmounts,
        bytes calldata data
    ) external {
        if (msg.sender != BALANCER_VAULT || _phase != 1 || _expectedCallback != CB_BALANCER_FLASH) revert BadCaller();
        _phase = 2;
        _expectedCallback = CB_NONE;
        if (tokens.length != 1 || amounts.length != 1 || feeAmounts.length != 1) revert BadRoute();

        address token = _dispatchFlashLiquidation(amounts[0], feeAmounts[0], data);
        if (token != tokens[0]) revert BadRoute();
        _transfer(token, BALANCER_VAULT, amounts[0] + feeAmounts[0]);
    }

    // ---------------------------------------------------------------------------------------------
    // Internal liquidation dispatch & settlement
    // ---------------------------------------------------------------------------------------------

    function _validateRouteAndBid(
        address collateralToken,
        address debtToken,
        uint256 bidBps,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps
    ) internal pure {
        if (bidBps > 10_000) revert BadBid();
        uint256 nSwap = swapSteps.length;
        uint256 nProfit = profitSteps.length;
        if (nSwap == 0 || nSwap + nProfit > MAX_STEPS) revert BadRoute();
        if (swapSteps[0].tokenIn != collateralToken || swapSteps[nSwap - 1].tokenOut != debtToken) revert BadRoute();
        if (debtToken == WETH) {
            if (nProfit != 0) revert BadRoute();
        } else if (nProfit == 0) {
            if (bidBps > 0) revert BadBid();
        } else {
            if (profitSteps[0].tokenIn != debtToken || profitSteps[nProfit - 1].tokenOut != WETH) revert BadRoute();
        }
    }

    function _initiateFlashLoan(uint8 flashSource, address token, uint256 amount, bytes memory data) internal {
        _phase = 1;
        if (flashSource == FLASH_MORPHO) {
            _expectedCallback = CB_MORPHO_FLASH;
            IMorpho(MORPHO).flashLoan(token, amount, data);
        } else if (flashSource == FLASH_BALANCER) {
            _expectedCallback = CB_BALANCER_FLASH;
            address[] memory tokens = new address[](1);
            tokens[0] = token;
            uint256[] memory amounts = new uint256[](1);
            amounts[0] = amount;
            IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, data);
        } else {
            _phase = 0;
            _expectedCallback = CB_NONE;
            revert BadFlashSource();
        }
        if (_phase != 2) revert BadCaller();
        _phase = 0;
        _expectedCallback = CB_NONE;
    }

    function _decodeSteps(bytes memory raw) internal pure returns (Step[] memory) {
        return abi.decode(raw, (Step[]));
    }

    function _dispatchFlashLiquidation(uint256 assets, uint256 fee, bytes calldata data) internal returns (address) {
        (uint8 mode, bytes memory payload) = abi.decode(data, (uint8, bytes));
        if (mode == FLASH_MODE_AAVE) {
            return _executeAaveInsideFlash(assets, fee, payload);
        }
        if (mode == FLASH_MODE_COMET) {
            return _executeCometInsideFlash(assets, fee, payload);
        }
        revert BadRoute();
    }

    function _executeAaveInsideFlash(uint256 assets, uint256 fee, bytes memory payload)
        internal
        returns (address)
    {
        (AaveMeta memory meta, bytes memory swapBytes, bytes memory profitBytes) =
            abi.decode(payload, (AaveMeta, bytes, bytes));
        uint256 seized;
        uint256 unspentDebt;
        {
            uint256 collBefore = IERC20(meta.collateralAsset).balanceOf(address(this));
            uint256 debtBefore = IERC20(meta.debtAsset).balanceOf(address(this));
            _forceApprove(meta.debtAsset, AAVE_V3_POOL, assets);
            IAaveV3Pool(AAVE_V3_POOL).liquidationCall(meta.collateralAsset, meta.debtAsset, meta.borrower, assets, false);
            uint256 debtSpent = debtBefore - IERC20(meta.debtAsset).balanceOf(address(this));
            unspentDebt = assets - debtSpent;
            seized = IERC20(meta.collateralAsset).balanceOf(address(this)) - collBefore;
        }
        if (seized == 0) revert ZeroLiquidation();

        uint256 swappedDebt = _route(meta.collateralAsset, seized, _decodeSteps(swapBytes));
        _settleProfit(meta.debtAsset, swappedDebt + unspentDebt, assets + fee, meta.minProfit, meta.bidBps, _decodeSteps(profitBytes));
        return meta.debtAsset;
    }

    function _executeCometInsideFlash(uint256 assets, uint256 fee, bytes memory payload)
        internal
        returns (address)
    {
        (CometMeta memory meta, bytes memory accBytes, bytes memory swapBytes, bytes memory profitBytes) =
            abi.decode(payload, (CometMeta, bytes, bytes, bytes));
        {
            address[] memory absorbAccounts = abi.decode(accBytes, (address[]));
            if (absorbAccounts.length > 0) {
                IComet(meta.comet).absorb(address(this), absorbAccounts);
            }
        }
        uint256 bought;
        uint256 unspentBase;
        {
            uint256 collBefore = IERC20(meta.collateralAsset).balanceOf(address(this));
            uint256 baseBefore = IERC20(meta.baseAsset).balanceOf(address(this));
            _forceApprove(meta.baseAsset, meta.comet, assets);
            IComet(meta.comet).buyCollateral(meta.collateralAsset, meta.minCollateralAmount, assets, address(this));
            uint256 baseSpent = baseBefore - IERC20(meta.baseAsset).balanceOf(address(this));
            unspentBase = assets - baseSpent;
            bought = IERC20(meta.collateralAsset).balanceOf(address(this)) - collBefore;
        }
        if (bought == 0) revert ZeroLiquidation();

        uint256 swappedBase = _route(meta.collateralAsset, bought, _decodeSteps(swapBytes));
        _settleProfit(meta.baseAsset, swappedBase + unspentBase, assets + fee, meta.minProfit, meta.bidBps, _decodeSteps(profitBytes));
        return meta.baseAsset;
    }

    /// @dev Enforces solvency (recovered >= owed), optionally swaps surplus into WETH via
    /// profitSteps, pays bidBps as ETH to block.coinbase, enforces minProfit, and pays owner.
    function _settleProfit(
        address debtToken,
        uint256 recovered,
        uint256 owed,
        uint256 minProfit,
        uint256 bidBps,
        Step[] memory profitSteps
    ) internal {
        if (recovered < owed) revert InsufficientProfit(recovered, owed, minProfit);
        uint256 surplus = recovered - owed;

        if (debtToken != WETH && profitSteps.length > 0) {
            if (surplus == 0) {
                if (minProfit > 0) revert InsufficientProfit(0, 0, minProfit);
                return;
            }
            uint256 wethProfit = _route(debtToken, surplus, profitSteps);
            uint256 bid = (wethProfit * bidBps) / 10_000;
            if (wethProfit - bid < minProfit) revert InsufficientProfit(wethProfit, 0, minProfit);
            if (bid > 0) {
                IWETH(WETH).withdraw(bid);
                (bool ok,) = block.coinbase.call{value: bid}("");
                if (!ok) revert BidFailed();
            }
            if (wethProfit > bid) _transfer(WETH, owner, wethProfit - bid);
            return;
        }

        uint256 bidDirect = (surplus * bidBps) / 10_000;
        if (surplus - bidDirect < minProfit) revert InsufficientProfit(recovered, owed, minProfit);
        if (bidDirect > 0) {
            // Validated in _validateRouteAndBid that debtToken == WETH when bidBps > 0 and profitSteps is empty.
            IWETH(WETH).withdraw(bidDirect);
            (bool ok,) = block.coinbase.call{value: bidDirect}("");
            if (!ok) revert BidFailed();
        }
        if (surplus > bidDirect) _transfer(debtToken, owner, surplus - bidDirect);
    }

    // ---------------------------------------------------------------------------------------------
    // Multi-venue routing (identical 9-venue dispatch to FlashArb.sol)
    // ---------------------------------------------------------------------------------------------

    function _route(address token, uint256 amountIn, Step[] memory steps) internal returns (uint256) {
        uint256 n = steps.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();
        uint256 carry = amountIn;
        uint256 held = 0;
        for (uint256 i = 0; i < n; i++) {
            Step memory s = steps[i];
            if (s.amountOverride != 0) {
                held += carry;
                if (held < s.amountOverride || s.tokenIn != token) revert BadStep(i);
                held -= s.amountOverride;
                carry = s.amountOverride;
            }
            carry = _swap(s, carry);
        }
        return carry + held;
    }

    function _swap(Step memory s, uint256 amountIn) internal returns (uint256) {
        if (s.kind == 0) return _swapV2(s, amountIn);
        if (s.kind == 1) return _swapV3(s, amountIn);
        if (s.kind == 2) return _swapV4(s, amountIn);
        if (s.kind == 3) return _swapCurveStable(s, amountIn);
        if (s.kind == 4) return _swapCurveCrypto(s, amountIn);
        if (s.kind == 5) return _swapBalancer(s, amountIn);
        if (s.kind == 6) return _swap4626(s, amountIn);
        if (s.kind == 7) return _swapLitePsm(s, amountIn);
        if (s.kind == 8) return _swapRingV2(s, amountIn);
        if (s.kind == KIND_FLUID_DEX) return _swapFluidDex(s, amountIn);
        revert UnknownKind(s.kind);
    }

    // ---- kind 0: Uniswap V2 / SushiSwap ----

    function _swapV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = amountIn * (1_000_000 - uint256(s.fee));
        amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        _transfer(s.tokenIn, s.pool, amountIn);
        (uint256 out0, uint256 out1) = s.zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
        IUniswapV2Pair(s.pool).swap(out0, out1, address(this), "");
    }

    // ---- kind 1: Uniswap V3 ----

    function _swapV3(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        _expectedPool = s.pool;
        (int256 a0, int256 a1) = IUniswapV3Pool(s.pool).swap(
            address(this),
            s.zeroForOne,
            int256(amountIn),
            s.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(s.tokenIn)
        );
        if (_expectedPool != address(0)) revert BadCaller();
        amountOut = uint256(-(s.zeroForOne ? a1 : a0));
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function _v3Callback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) internal {
        if (_phase != 2 || msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
        _expectedPool = address(0);
        address tokenIn = abi.decode(data, (address));
        uint256 owed = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        _transfer(tokenIn, msg.sender, owed);
    }

    // ---- kind 2: Uniswap V4 ----

    function _swapV4(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (amountIn > uint256(uint128(type(int128).max))) revert BadRoute();
        _inV4Unlock = true;
        bytes memory ret = IPoolManager(POOL_MANAGER).unlock(abi.encode(s, amountIn));
        if (_inV4Unlock) revert BadCaller();
        amountOut = abi.decode(ret, (uint256));
    }

    function unlockCallback(bytes calldata data) external returns (bytes memory) {
        if (msg.sender != POOL_MANAGER || !_inV4Unlock) revert BadCaller();
        _inV4Unlock = false;
        (Step memory s, uint256 amountIn) = abi.decode(data, (Step, uint256));
        return abi.encode(_v4SwapSettleTake(s, amountIn));
    }

    function _v4SwapSettleTake(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool native = (s.flags & FLAG_NATIVE) != 0;
        PoolKey memory key = PoolKey({
            currency0: native ? address(0) : (s.zeroForOne ? s.tokenIn : s.tokenOut),
            currency1: s.zeroForOne ? s.tokenOut : s.tokenIn,
            fee: s.fee,
            tickSpacing: s.tickSpacing,
            hooks: s.hooks
        });
        if (keccak256(abi.encode(key)) != s.poolId) revert V4PoolMismatch();

        int256 delta = IPoolManager(POOL_MANAGER).swap(
            key,
            SwapParams({
                zeroForOne: s.zeroForOne,
                amountSpecified: -int256(amountIn),
                sqrtPriceLimitX96: s.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE
            }),
            ""
        );
        int256 d0 = int256(int128(delta >> 128));
        int256 d1 = int256(int128(delta));
        (int256 dIn, int256 dOut) = s.zeroForOne ? (d0, d1) : (d1, d0);
        if (dIn != -int256(amountIn) || dOut <= 0) revert V4Partial();
        amountOut = uint256(dOut);

        address cIn = s.zeroForOne ? key.currency0 : key.currency1;
        address cOut = s.zeroForOne ? key.currency1 : key.currency0;
        if (cIn == address(0)) {
            IWETH(WETH).withdraw(amountIn);
            IPoolManager(POOL_MANAGER).settle{value: amountIn}();
        } else {
            IPoolManager(POOL_MANAGER).sync(cIn);
            _transfer(cIn, POOL_MANAGER, amountIn);
            IPoolManager(POOL_MANAGER).settle();
        }
        IPoolManager(POOL_MANAGER).take(cOut, address(this), amountOut);
        if (cOut == address(0)) IWETH(WETH).deposit{value: amountOut}();
    }

    // ---- kind 3: Curve StableSwap ----

    function _swapCurveStable(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool native = (s.flags & FLAG_NATIVE) != 0;
        bool ethIn = native && s.tokenIn == WETH;
        bool ethOut = native && s.tokenOut == WETH;
        if (ethIn) {
            IWETH(WETH).withdraw(amountIn);
        } else {
            _forceApprove(s.tokenIn, s.pool, amountIn);
        }
        uint256 before = ethOut ? address(this).balance : IERC20(s.tokenOut).balanceOf(address(this));
        uint256 value = ethIn ? amountIn : 0;
        bool underlying = (s.flags & FLAG_UNDERLYING) != 0;
        if ((s.flags & FLAG_UINT_INDEX) != 0) {
            if (underlying) {
                ICurveU256(s.pool).exchange_underlying{value: value}(s.curveI, s.curveJ, amountIn, 1);
            } else {
                ICurveU256(s.pool).exchange{value: value}(s.curveI, s.curveJ, amountIn, 1);
            }
        } else {
            if (underlying) {
                ICurveI128(s.pool).exchange_underlying{value: value}(
                    int128(uint128(s.curveI)), int128(uint128(s.curveJ)), amountIn, 1
                );
            } else {
                ICurveI128(s.pool).exchange{value: value}(
                    int128(uint128(s.curveI)), int128(uint128(s.curveJ)), amountIn, 1
                );
            }
        }
        if (ethOut) {
            amountOut = address(this).balance - before;
            IWETH(WETH).deposit{value: amountOut}();
        } else {
            amountOut = IERC20(s.tokenOut).balanceOf(address(this)) - before;
        }
    }

    // ---- kind 4: Curve CryptoSwap / Tricrypto ----

    function _swapCurveCrypto(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool native = (s.flags & FLAG_NATIVE) != 0;
        bool ethIn = native && s.tokenIn == WETH;
        bool ethOut = native && s.tokenOut == WETH;
        if (ethIn) {
            IWETH(WETH).withdraw(amountIn);
        } else {
            _forceApprove(s.tokenIn, s.pool, amountIn);
        }
        uint256 before = ethOut ? address(this).balance : IERC20(s.tokenOut).balanceOf(address(this));
        if (native) {
            ICurveCryptoEth(s.pool).exchange{value: ethIn ? amountIn : 0}(s.curveI, s.curveJ, amountIn, 1, true);
        } else {
            ICurveU256(s.pool).exchange(s.curveI, s.curveJ, amountIn, 1);
        }
        if (ethOut) {
            amountOut = address(this).balance - before;
            IWETH(WETH).deposit{value: amountOut}();
        } else {
            amountOut = IERC20(s.tokenOut).balanceOf(address(this)) - before;
        }
    }

    // ---- kind 5: Balancer V2 single swap ----

    function _swapBalancer(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        _forceApprove(s.tokenIn, BALANCER_VAULT, amountIn);
        amountOut = IBalancerVault(BALANCER_VAULT).swap(
            IBalancerVault.SingleSwap({
                poolId: s.poolId,
                kind: 0,
                assetIn: s.tokenIn,
                assetOut: s.tokenOut,
                amount: amountIn,
                userData: ""
            }),
            IBalancerVault.FundManagement({
                sender: address(this),
                fromInternalBalance: false,
                recipient: address(this),
                toInternalBalance: false
            }),
            1,
            type(uint256).max
        );
    }

    // ---- kind 6: ERC-4626 ----

    function _swap4626(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (s.zeroForOne) {
            _forceApprove(s.tokenIn, s.pool, amountIn);
            amountOut = IERC4626(s.pool).deposit(amountIn, address(this));
        } else {
            amountOut = IERC4626(s.pool).redeem(amountIn, address(this), address(this));
        }
    }

    // ---- kind 7: Maker LitePSM ----

    function _swapLitePsm(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (s.zeroForOne) {
            _forceApprove(s.tokenIn, s.pool, amountIn);
            amountOut = ILitePsm(s.pool).sellGem(address(this), amountIn);
        } else {
            ILitePsm psm = ILitePsm(s.pool);
            uint256 gemAmt = (amountIn * 1e18) / (psm.to18ConversionFactor() * (1e18 + psm.tout()));
            if (gemAmt == 0) revert BadRoute();
            _forceApprove(s.tokenIn, s.pool, amountIn);
            psm.buyGem(address(this), gemAmt);
            amountOut = gemAmt;
        }
    }

    // ---- kind 8: Ring V2 (Uniswap V2 pair over Few Wrapped Tokens) ----

    function _swapRingV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        IUniswapV2Pair pair = IUniswapV2Pair(s.pool);
        (address fwIn, address fwOut) = s.zeroForOne ? (pair.token0(), pair.token1()) : (pair.token1(), pair.token0());
        uint256 fwOutAmount;
        {
            _forceApprove(s.tokenIn, fwIn, amountIn);
            uint256 wrappedBefore = IERC20(fwIn).balanceOf(address(this));
            IFewToken(fwIn).wrap(amountIn);
            uint256 wrapped = IERC20(fwIn).balanceOf(address(this)) - wrappedBefore;
            (uint112 r0, uint112 r1,) = pair.getReserves();
            (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
            uint256 amountInWithFee = wrapped * (1_000_000 - uint256(s.fee));
            fwOutAmount = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
            _transfer(fwIn, s.pool, wrapped);
            (uint256 out0, uint256 out1) = s.zeroForOne ? (uint256(0), fwOutAmount) : (fwOutAmount, uint256(0));
            pair.swap(out0, out1, address(this), "");
        }
        uint256 outBefore = IERC20(s.tokenOut).balanceOf(address(this));
        IFewToken(fwOut).unwrap(fwOutAmount);
        amountOut = IERC20(s.tokenOut).balanceOf(address(this)) - outBefore;
    }

    // ---- kind 9: Fluid DexT1 ----

    function _swapFluidDex(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool native = (s.flags & FLAG_NATIVE) != 0;
        bool ethIn = native && s.tokenIn == WETH;
        bool ethOut = native && s.tokenOut == WETH;
        if (ethIn) {
            IWETH(WETH).withdraw(amountIn);
        } else {
            _expectedFluidPool = s.pool;
        }
        uint256 ethBefore = ethOut ? address(this).balance : 0;
        amountOut = IFluidDexT1(s.pool).swapInWithCallback{value: ethIn ? amountIn : 0}(
            s.zeroForOne, amountIn, 1, address(this)
        );
        if (!ethIn && _expectedFluidPool != address(0)) revert BadCaller();
        if (ethOut) {
            amountOut = address(this).balance - ethBefore;
            IWETH(WETH).deposit{value: amountOut}();
        }
    }

    /// @dev Fluid DexT1 swapInWithCallback callback (selector 0x9410ae88): pays Fluid Liquidity Layer.
    function dexCallback(address token, uint256 amount) external {
        if (_phase != 2 || msg.sender != _expectedFluidPool || msg.sender == address(0)) revert BadCaller();
        _expectedFluidPool = address(0);
        if (token == FLUID_NATIVE) {
            (bool ok,) = FLUID_LIQUIDITY.call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            _transfer(token, FLUID_LIQUIDITY, amount);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // ERC-20 helpers (accept tokens that return nothing)
    // ---------------------------------------------------------------------------------------------

    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0xa9059cbb, to, amount));
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function _approve(address token, address spender, uint256 amount) internal returns (bool) {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0x095ea7b3, spender, amount));
        return ok && (ret.length == 0 || abi.decode(ret, (bool)));
    }

    function _forceApprove(address token, address spender, uint256 amount) internal {
        if (IERC20(token).allowance(address(this), spender) >= amount) return;
        if (_approve(token, spender, type(uint256).max)) return;
        if (_approve(token, spender, 0) && _approve(token, spender, type(uint256).max)) return;
        if (_approve(token, spender, 0) && _approve(token, spender, amount)) return;
        revert ApproveFailed();
    }
}
