// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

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

interface IAavePool {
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

interface IFluidVaultT1 {
    function liquidate(uint256 debtAmt_, uint256 debtPerColMin_, address to_, bool absorb_)
        external
        payable
        returns (uint256 actualDebtAmt_, uint256 actualColAmt_);
}

interface ILlamalendController {
    function liquidate(address user, uint256 minX) external;
}

interface IEVC {
    struct BatchItem {
        address targetContract;
        address onBehalfOfAccount;
        uint256 value;
        bytes data;
    }

    function enableController(address account, address vault) external;
    function enableCollateral(address account, address collateral) external;
    function disableCollateral(address account, address collateral) external;
    function batch(BatchItem[] calldata items) external;
}

interface IEVault {
    function liquidate(address violator, address collateral, uint256 repayAssets, uint256 minYieldBalance) external;
    function repay(uint256 amount, address receiver) external returns (uint256);
    function disableController() external;
}

interface IClipper {
    function take(uint256 id, uint256 amt, uint256 max, address who, bytes calldata data) external;
}

interface IVat {
    function can(address owner, address usr) external view returns (uint256);
    function hope(address usr) external;
    function gem(bytes32 ilk, address usr) external view returns (uint256);
    function dai(address usr) external view returns (uint256);
}

interface IGemJoin {
    function ilk() external view returns (bytes32);
    function dec() external view returns (uint256);
    function exit(address usr, uint256 wad) external;
}

interface IDaiJoin {
    function vat() external view returns (address);
    function join(address usr, uint256 wad) external;
    function exit(address usr, uint256 wad) external;
}

interface IFirepit {
    function nonce() external view returns (uint256);
    function release(uint256 _nonce, address[] calldata assets, address recipient) external;
}

interface IBalancerVault {
    struct SingleSwap {
        bytes32 poolId;
        uint8 kind;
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
    function sendTo(address token, address to, uint256 amount) external;
    function settle(address token, uint256 amountHint) external returns (uint256 credit);
    function swap(VaultSwapParams memory params)
        external
        returns (uint256 amountCalculatedRaw, uint256 amountInRaw, uint256 amountOutRaw);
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

interface IMaverickV2Pool {
    struct MavSwapParams {
        uint256 amount;
        bool tokenAIn;
        bool exactOutput;
        int32 tickLimit;
    }

    function swap(address recipient, MavSwapParams memory params, bytes calldata data)
        external
        returns (uint256 amountIn, uint256 amountOut);
}

/// @notice Multi-protocol, multi-venue atomic flash-liquidation & Firepit executor (V2, EIP-1153).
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

    struct LiqEnv {
        uint8 mode;
        address colToken;
        address debtToken;
        uint256 minProfit;
        uint256 bid;
        bool isBps;
        address a0;
        address a1;
        address a2;
        address a3;
        uint256 u0;
        uint256 u1;
        uint256 u2;
        bool b0;
        address[] addrs;
        bytes swapBytes;
        bytes profitBytes;
    }

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant MORPHO = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant BALANCER_V3_VAULT = 0xbA1333333333a1BA1108E8412f11850A5C319bA9;
    address internal constant POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address internal constant AAVE_V3_POOL = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;
    address internal constant FLUID_LIQUIDITY = 0x52Aa899454998Be5b000Ad077a46Bbe360F4e497;
    address internal constant FLUID_NATIVE = 0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE;
    address internal constant EKUBO_CORE = 0x00000000000014aA86C5d3c41765bb24e11bd701;

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;
    uint96 internal constant EKUBO_MIN_SQRT_RATIO = 4611797791050542631;
    uint96 internal constant EKUBO_MAX_SQRT_RATIO = 79227682466138141934206691491;

    uint256 internal constant MAX_STEPS = 256;

    uint8 internal constant KIND_FLUID_DEX = 9;
    uint8 internal constant KIND_EKUBO = 10;
    uint8 internal constant KIND_BALANCER_V3 = 11;
    uint8 internal constant KIND_MAVERICK_V2 = 12;

    uint8 internal constant FLASH_MORPHO = 0;
    uint8 internal constant FLASH_BALANCER = 1;
    uint8 internal constant FLASH_UNIV4 = 2;
    uint8 internal constant FLASH_AUTO = 3;
    uint8 internal constant FLASH_BALANCER_V3 = 4;

    uint8 internal constant FLAG_UNDERLYING = 0x01;
    uint8 internal constant FLAG_UINT_INDEX = 0x02;
    uint8 internal constant FLAG_NATIVE_LEGACY = 0x04;

    uint8 internal constant FLAG_ZFO = 0x01;
    uint8 internal constant FLAG_NATIVE = 0x02;
    uint8 internal constant FLAG_V4_BATCH = 0x04;
    uint8 internal constant FLAG_SPLIT = 0x08;

    uint8 internal constant CB_NONE = 0;
    uint8 internal constant CB_MORPHO_LIQ = 1;
    uint8 internal constant CB_MORPHO_FLASH = 2;
    uint8 internal constant CB_BALANCER_FLASH = 3;
    uint8 internal constant CB_UNIV4_FLASH = 4;
    uint8 internal constant CB_BALANCER_V3_FLASH = 5;

    uint8 internal constant MODE_AAVE = 1;
    uint8 internal constant MODE_COMET = 2;
    uint8 internal constant MODE_FLUID = 3;
    uint8 internal constant MODE_LLAMALEND = 4;
    uint8 internal constant MODE_EULER = 5;
    uint8 internal constant MODE_SKY = 6;
    uint8 internal constant MODE_FIREPIT = 7;

    address public immutable owner;

    // EIP-1153 transient storage guards (zero persistent SLOAD/SSTORE gas)
    uint8 private transient _phase;
    uint8 private transient _expectedCallback;
    bool private transient _inV4Unlock;
    bool private transient _v4Unlocked;
    bool private transient _inBalV3Unlock;
    bool private transient _balV3Unlocked;
    address private transient _expectedPool;
    address private transient _expectedFluidPool;
    address private transient _expectedEkuboCore;
    address private transient _expectedMavPool;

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

    receive() external payable {
        if (_phase != 2) revert BadCaller();
    }

    // ---------------------------------------------------------------------------------------------
    // Legacy entry points (preserved intact for backward compatibility)
    // ---------------------------------------------------------------------------------------------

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
        _checkOwnerIdle();
        if ((seizedAssets == 0) == (repaidShares == 0)) revert ZeroLiquidation();
        _validateRouteAndBid(market.collateralToken, market.loanToken, bidBps, true, false, swapSteps, profitSteps);

        LiqEnv memory env;
        env.colToken = market.collateralToken;
        env.debtToken = market.loanToken;
        env.minProfit = minProfit;
        env.bid = bidBps;
        env.isBps = true;
        env.u0 = _bal(market.collateralToken);
        env.swapBytes = _encodeSteps(swapSteps);
        env.profitBytes = _encodeSteps(profitSteps);

        _phase = 1;
        _expectedCallback = CB_MORPHO_LIQ;
        IMorpho(MORPHO).liquidate(market, borrower, seizedAssets, repaidShares, _encodeEnv(env));
        if (_phase != 2) revert BadCaller();
        _phase = 0;
        _expectedCallback = CB_NONE;
    }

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
        _startAavePool(
            AAVE_V3_POOL, collateralAsset, debtAsset, borrower, debtToCover, flashSource, swapSteps, profitSteps, minProfit, bidBps, true
        );
    }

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
        _checkOwnerIdle();
        if (comet == address(0) || baseAmount == 0) revert ZeroLiquidation();
        _validateRouteAndBid(collateralAsset, baseAsset, bidBps, true, false, swapSteps, profitSteps);

        LiqEnv memory env;
        env.mode = MODE_COMET;
        env.colToken = collateralAsset;
        env.debtToken = baseAsset;
        env.minProfit = minProfit;
        env.bid = bidBps;
        env.isBps = true;
        env.a0 = comet;
        env.u0 = minCollateralAmount;
        env.addrs = absorbAccounts;
        _launchFlash(flashSource, baseAmount, env, swapSteps, profitSteps);
    }

    // ---------------------------------------------------------------------------------------------
    // V2 Liquidation & Firepit entry points
    // ---------------------------------------------------------------------------------------------

    function executeAaveV3PoolLiquidation(
        address pool,
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _startAavePool(
            pool, collateralAsset, debtAsset, user, debtToCover, flashKind, swapSteps, profitSteps, minProfit, coinbaseBid, false
        );
    }

    function executeAaveV2Liquidation(
        address pool,
        address collateralAsset,
        address debtAsset,
        address user,
        uint256 debtToCover,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _startAavePool(
            pool, collateralAsset, debtAsset, user, debtToCover, flashKind, swapSteps, profitSteps, minProfit, coinbaseBid, false
        );
    }

    function executeFluidLiquidation(
        address vault,
        uint256 debtAmt,
        uint256 debtPerColMin,
        address debtToken,
        address colToken,
        bool absorb,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _checkOwnerIdle();
        if (vault == address(0) || debtAmt == 0) revert ZeroLiquidation();
        _validateRouteAndBid(colToken, debtToken, coinbaseBid, false, false, swapSteps, profitSteps);

        LiqEnv memory env;
        env.mode = MODE_FLUID;
        env.colToken = colToken;
        env.debtToken = debtToken;
        env.minProfit = minProfit;
        env.bid = coinbaseBid;
        env.a0 = vault;
        env.u0 = debtPerColMin;
        env.b0 = absorb;
        _launchFlash(flashKind, debtAmt, env, swapSteps, profitSteps);
    }

    function executeLlamalendLiquidation(
        address controller,
        address user,
        uint256 minX,
        address debtToken,
        address colToken,
        uint256 debtAmt,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _checkOwnerIdle();
        if (controller == address(0) || debtAmt == 0) revert ZeroLiquidation();
        _validateRouteAndBid(colToken, debtToken, coinbaseBid, false, true, swapSteps, profitSteps);

        LiqEnv memory env;
        env.mode = MODE_LLAMALEND;
        env.colToken = colToken;
        env.debtToken = debtToken;
        env.minProfit = minProfit;
        env.bid = coinbaseBid;
        env.a0 = controller;
        env.a1 = user;
        env.u0 = minX;
        _launchFlash(flashKind, debtAmt, env, swapSteps, profitSteps);
    }

    function executeEulerV2Liquidation(
        address evc,
        address liabilityVault,
        address violator,
        address collateralVault,
        uint256 maxRepayShares,
        uint256 minYieldBalance,
        address debtToken,
        address colToken,
        uint256 debtAmt,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _checkOwnerIdle();
        if (evc == address(0) || liabilityVault == address(0) || collateralVault == address(0) || debtAmt == 0) {
            revert ZeroLiquidation();
        }
        _validateRouteAndBid(colToken, debtToken, coinbaseBid, false, false, swapSteps, profitSteps);

        LiqEnv memory env;
        env.mode = MODE_EULER;
        env.colToken = colToken;
        env.debtToken = debtToken;
        env.minProfit = minProfit;
        env.bid = coinbaseBid;
        env.a0 = evc;
        env.a1 = liabilityVault;
        env.a2 = violator;
        env.a3 = collateralVault;
        env.u0 = maxRepayShares;
        env.u1 = minYieldBalance;
        _launchFlash(flashKind, debtAmt, env, swapSteps, profitSteps);
    }

    function executeSkyClipperLiquidation(
        address clipper,
        uint256 auctionId,
        uint256 amt,
        uint256 maxPrice,
        address gemJoin,
        address daiJoin,
        address colToken,
        address debtToken,
        uint256 debtAmt,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _checkOwnerIdle();
        if (clipper == address(0) || gemJoin == address(0) || daiJoin == address(0) || amt == 0 || debtAmt == 0) {
            revert ZeroLiquidation();
        }
        _validateRouteAndBid(colToken, debtToken, coinbaseBid, false, false, swapSteps, profitSteps);

        LiqEnv memory env;
        env.mode = MODE_SKY;
        env.colToken = colToken;
        env.debtToken = debtToken;
        env.minProfit = minProfit;
        env.bid = coinbaseBid;
        env.a0 = clipper;
        env.a1 = gemJoin;
        env.a2 = daiJoin;
        env.u0 = auctionId;
        env.u1 = amt;
        env.u2 = maxPrice;
        _launchFlash(flashKind, debtAmt, env, swapSteps, profitSteps);
    }

    function executeFirepitRelease(
        address firepit,
        address tokenJar,
        address uniToken,
        uint256 uniThreshold,
        address[] calldata releaseAssets,
        uint8 flashKind,
        Step[] calldata swapSteps,
        uint256 minProfit,
        uint256 coinbaseBid
    ) external {
        _checkOwnerIdle();
        if (firepit == address(0) || uniToken == address(0) || uniThreshold == 0 || releaseAssets.length == 0) {
            revert ZeroLiquidation();
        }
        if (swapSteps.length > MAX_STEPS) revert BadRoute();

        LiqEnv memory env;
        env.mode = MODE_FIREPIT;
        env.colToken = tokenJar;
        env.debtToken = uniToken;
        env.minProfit = minProfit;
        env.bid = coinbaseBid;
        env.a0 = firepit;
        env.addrs = releaseAssets;
        Step[] calldata emptyProfit = swapSteps[:0];
        _launchFlash(flashKind, uniThreshold, env, swapSteps, emptyProfit);
    }

    function rescue(address token, address to, uint256 amount) external {
        _checkOwnerIdle();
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

    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _expectedCallback != CB_MORPHO_LIQ) revert BadCaller();
        _phase = 2;
        _expectedCallback = CB_NONE;

        LiqEnv memory env = _decodeEnv(data);
        uint256 seized = _bal(env.colToken) - env.u0;
        if (seized == 0) revert ZeroLiquidation();

        uint256 loanOut = _route(env.colToken, seized, _decodeSteps(env.swapBytes));
        _settleProfit(env.debtToken, loanOut, repaidAssets, env.minProfit, env.bid, true, _decodeSteps(env.profitBytes));
        _forceApprove(env.debtToken, MORPHO, repaidAssets);
    }

    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _expectedCallback != CB_MORPHO_FLASH) revert BadCaller();
        _phase = 2;
        _expectedCallback = CB_NONE;

        address token = _dispatchFlashLiquidation(assets, 0, data);
        _forceApprove(token, MORPHO, assets);
    }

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

    function onBalancerV3Flash(address token, uint256 assets, bytes calldata routeData) external returns (bytes memory) {
        if (msg.sender != BALANCER_V3_VAULT || _phase != 1 || _expectedCallback != CB_BALANCER_V3_FLASH) {
            revert BadCaller();
        }
        _phase = 2;
        _expectedCallback = CB_NONE;
        _balV3Unlocked = true;
        IBalancerV3Vault(BALANCER_V3_VAULT).sendTo(token, address(this), assets);
        address settledToken = _dispatchFlashLiquidation(assets, 0, routeData);
        if (settledToken != token) revert BadRoute();
        _transfer(token, BALANCER_V3_VAULT, assets);
        IBalancerV3Vault(BALANCER_V3_VAULT).settle(token, assets);
        _balV3Unlocked = false;
        return "";
    }

    // ---------------------------------------------------------------------------------------------
    // Internal helpers
    // ---------------------------------------------------------------------------------------------

    function _checkOwnerIdle() internal view {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
    }

    function _bal(address token) internal view returns (uint256) {
        return IERC20(token).balanceOf(address(this));
    }

    function _encodeEnv(LiqEnv memory env) internal pure returns (bytes memory) {
        return abi.encode(env);
    }

    function _decodeEnv(bytes memory raw) internal pure returns (LiqEnv memory) {
        return abi.decode(raw, (LiqEnv));
    }

    function _encodeSteps(Step[] memory steps) internal pure returns (bytes memory) {
        return abi.encode(steps);
    }

    function _decodeSteps(bytes memory raw) internal pure returns (Step[] memory) {
        return abi.decode(raw, (Step[]));
    }

    function _startAavePool(
        address pool,
        address collateralAsset,
        address debtAsset,
        address borrower,
        uint256 debtToCover,
        uint8 flashKind,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps,
        uint256 minProfit,
        uint256 bid,
        bool isBps
    ) internal {
        _checkOwnerIdle();
        if (pool == address(0) || debtToCover == 0) revert ZeroLiquidation();
        _validateRouteAndBid(collateralAsset, debtAsset, bid, isBps, false, swapSteps, profitSteps);

        LiqEnv memory env;
        env.mode = MODE_AAVE;
        env.colToken = collateralAsset;
        env.debtToken = debtAsset;
        env.minProfit = minProfit;
        env.bid = bid;
        env.isBps = isBps;
        env.a0 = pool;
        env.a1 = borrower;
        _launchFlash(flashKind, debtToCover, env, swapSteps, profitSteps);
    }

    function _launchFlash(
        uint8 flashKind,
        uint256 amount,
        LiqEnv memory env,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps
    ) internal {
        address token = env.debtToken;
        if (flashKind == FLASH_AUTO) {
            flashKind = _selectAutoFlash(token, amount, _hasBalV2(swapSteps) || _hasBalV2(profitSteps));
        }
        env.swapBytes = _encodeSteps(swapSteps);
        env.profitBytes = _encodeSteps(profitSteps);
        bytes memory data = _encodeEnv(env);

        _phase = 1;
        if (flashKind == FLASH_MORPHO) {
            _expectedCallback = CB_MORPHO_FLASH;
            IMorpho(MORPHO).flashLoan(token, amount, data);
        } else if (flashKind == FLASH_BALANCER) {
            _expectedCallback = CB_BALANCER_FLASH;
            address[] memory tokens = new address[](1);
            tokens[0] = token;
            uint256[] memory amounts = new uint256[](1);
            amounts[0] = amount;
            IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, data);
        } else if (flashKind == FLASH_UNIV4) {
            _expectedCallback = CB_UNIV4_FLASH;
            IPoolManager(POOL_MANAGER).unlock(abi.encode(token, amount, data));
        } else if (flashKind == FLASH_BALANCER_V3) {
            _expectedCallback = CB_BALANCER_V3_FLASH;
            IBalancerV3Vault(BALANCER_V3_VAULT).unlock(
                abi.encodeWithSelector(this.onBalancerV3Flash.selector, token, amount, data)
            );
        } else {
            _phase = 0;
            _expectedCallback = CB_NONE;
            revert BadFlashSource();
        }
        if (_phase != 2) revert BadCaller();
        _phase = 0;
        _expectedCallback = CB_NONE;
    }

    function _validateRouteAndBid(
        address collateralToken,
        address debtToken,
        uint256 bid,
        bool isBps,
        bool allowEmptySwap,
        Step[] calldata swapSteps,
        Step[] calldata profitSteps
    ) internal pure {
        if (isBps && bid > 10_000) revert BadBid();
        uint256 nSwap = swapSteps.length;
        uint256 nProfit = profitSteps.length;
        if ((!allowEmptySwap && nSwap == 0) || nSwap + nProfit > MAX_STEPS) revert BadRoute();
        if (nSwap > 0 && (swapSteps[0].tokenIn != collateralToken || swapSteps[nSwap - 1].tokenOut != debtToken)) {
            revert BadRoute();
        }
        if (debtToken == WETH) {
            if (nProfit != 0) revert BadRoute();
        } else if (nProfit == 0) {
            if (bid > 0) revert BadBid();
        } else {
            if (profitSteps[0].tokenIn != debtToken || profitSteps[nProfit - 1].tokenOut != WETH) revert BadRoute();
        }
    }

    function _hasBalV2(Step[] calldata steps) internal pure returns (bool) {
        for (uint256 i = 0; i < steps.length; i++) {
            if (steps[i].kind == 5) return true;
        }
        return false;
    }

    function _selectAutoFlash(address token, uint256 amount, bool hasB2) internal view returns (uint8) {
        if (IERC20(token).balanceOf(MORPHO) >= amount) return FLASH_MORPHO;
        if (IERC20(token).balanceOf(BALANCER_V3_VAULT) >= amount) return FLASH_BALANCER_V3;
        if (!hasB2 && IERC20(token).balanceOf(BALANCER_VAULT) >= amount) return FLASH_BALANCER;
        return FLASH_UNIV4;
    }

    function _dispatchFlashLiquidation(uint256 assets, uint256 fee, bytes memory data) internal returns (address) {
        LiqEnv memory env = _decodeEnv(data);
        if (env.mode == MODE_FIREPIT) return _execFirepit(env, assets, fee);

        uint256 seized;
        uint256 unspentDebt;
        if (env.mode == MODE_AAVE) (seized, unspentDebt) = _execAave(env, assets);
        else if (env.mode == MODE_COMET) (seized, unspentDebt) = _execComet(env, assets);
        else if (env.mode == MODE_FLUID) (seized, unspentDebt) = _execFluid(env, assets);
        else if (env.mode == MODE_LLAMALEND) (seized, unspentDebt) = _execLlamalend(env, assets);
        else if (env.mode == MODE_EULER) (seized, unspentDebt) = _execEuler(env, assets);
        else if (env.mode == MODE_SKY) (seized, unspentDebt) = _execSky(env, assets);
        else revert BadRoute();

        Step[] memory swapSteps = _decodeSteps(env.swapBytes);
        if (seized == 0 && !(env.mode == MODE_LLAMALEND && unspentDebt > assets)) revert ZeroLiquidation();
        uint256 swappedDebt = (seized > 0 && swapSteps.length > 0) ? _route(env.colToken, seized, swapSteps) : 0;
        _settleProfit(
            env.debtToken,
            swappedDebt + unspentDebt,
            assets + fee,
            env.minProfit,
            env.bid,
            env.isBps,
            _decodeSteps(env.profitBytes)
        );
        return env.debtToken;
    }

    function _wrapEthDelta(address colToken, uint256 ethBefore) internal returns (uint256 ethDelta) {
        if (colToken == WETH) {
            ethDelta = address(this).balance - ethBefore;
            if (ethDelta > 0) IWETH(WETH).deposit{value: ethDelta}();
        }
    }

    function _execAave(LiqEnv memory env, uint256 assets) internal returns (uint256 seized, uint256 unspentDebt) {
        uint256 collBefore = _bal(env.colToken);
        uint256 debtBefore = _bal(env.debtToken);
        _forceApprove(env.debtToken, env.a0, assets);
        IAavePool(env.a0).liquidationCall(env.colToken, env.debtToken, env.a1, assets, false);
        unspentDebt = assets - (debtBefore - _bal(env.debtToken));
        seized = _bal(env.colToken) - collBefore;
    }

    function _execComet(LiqEnv memory env, uint256 assets) internal returns (uint256 seized, uint256 unspentDebt) {
        if (env.addrs.length > 0) IComet(env.a0).absorb(address(this), env.addrs);
        uint256 collBefore = _bal(env.colToken);
        uint256 baseBefore = _bal(env.debtToken);
        _forceApprove(env.debtToken, env.a0, assets);
        IComet(env.a0).buyCollateral(env.colToken, env.u0, assets, address(this));
        unspentDebt = assets - (baseBefore - _bal(env.debtToken));
        seized = _bal(env.colToken) - collBefore;
    }

    function _execFluid(LiqEnv memory env, uint256 assets) internal returns (uint256 seized, uint256 unspentDebt) {
        uint256 collBefore = _bal(env.colToken);
        uint256 ethBefore = env.colToken == WETH ? address(this).balance : 0;
        uint256 debtBefore = _bal(env.debtToken);
        _forceApprove(env.debtToken, env.a0, assets);
        IFluidVaultT1(env.a0).liquidate(assets, env.u0, address(this), env.b0);
        unspentDebt = assets - (debtBefore - _bal(env.debtToken));
        seized = (_bal(env.colToken) - collBefore) + _wrapEthDelta(env.colToken, ethBefore);
    }

    function _execLlamalend(LiqEnv memory env, uint256 assets) internal returns (uint256 seized, uint256 unspentDebt) {
        uint256 collBefore = _bal(env.colToken);
        uint256 ethBefore = env.colToken == WETH ? address(this).balance : 0;
        uint256 debtBefore = _bal(env.debtToken);
        _forceApprove(env.debtToken, env.a0, assets);
        ILlamalendController(env.a0).liquidate(env.a1, env.u0);
        uint256 debtAfter = _bal(env.debtToken);
        if (debtAfter + assets < debtBefore) revert BadRoute();
        unspentDebt = debtAfter + assets - debtBefore;
        seized = (_bal(env.colToken) - collBefore) + _wrapEthDelta(env.colToken, ethBefore);
    }

    function _execEuler(LiqEnv memory env, uint256 assets) internal returns (uint256 seized, uint256 unspentDebt) {
        uint256 debtBefore = _bal(env.debtToken);
        uint256 sharesBefore = _bal(env.a3);
        _forceApprove(env.debtToken, env.a1, assets);

        IEVC.BatchItem[] memory items = new IEVC.BatchItem[](6);
        items[0] = IEVC.BatchItem(env.a0, address(0), 0, abi.encodeWithSelector(IEVC.enableController.selector, address(this), env.a1));
        items[1] = IEVC.BatchItem(env.a0, address(0), 0, abi.encodeWithSelector(IEVC.enableCollateral.selector, address(this), env.a3));
        items[2] = IEVC.BatchItem(env.a1, address(this), 0, abi.encodeWithSelector(IEVault.liquidate.selector, env.a2, env.a3, env.u0, env.u1));
        items[3] = IEVC.BatchItem(env.a1, address(this), 0, abi.encodeWithSelector(IEVault.repay.selector, type(uint256).max, address(this)));
        items[4] = IEVC.BatchItem(env.a1, address(this), 0, abi.encodeWithSelector(IEVault.disableController.selector));
        items[5] = IEVC.BatchItem(env.a0, address(0), 0, abi.encodeWithSelector(IEVC.disableCollateral.selector, address(this), env.a3));
        IEVC(env.a0).batch(items);

        unspentDebt = assets - (debtBefore - _bal(env.debtToken));
        uint256 shares = _bal(env.a3) - sharesBefore;
        if (shares == 0) revert ZeroLiquidation();
        if (env.colToken == env.a3) {
            seized = shares;
        } else {
            uint256 colBefore = _bal(env.colToken);
            IERC4626(env.a3).redeem(shares, address(this), address(this));
            seized = _bal(env.colToken) - colBefore;
        }
    }

    function _execSky(LiqEnv memory env, uint256 assets) internal returns (uint256 seized, uint256 unspentDebt) {
        address vat = IDaiJoin(env.a2).vat();
        uint256 colBefore = _bal(env.colToken);
        _forceApprove(env.debtToken, env.a2, assets);
        IDaiJoin(env.a2).join(address(this), assets);
        if (IVat(vat).can(address(this), env.a0) == 0) IVat(vat).hope(env.a0);
        if (IVat(vat).can(address(this), env.a2) == 0) IVat(vat).hope(env.a2);
        IClipper(env.a0).take(env.u0, env.u1, env.u2, address(this), "");

        uint256 gemWad = IVat(vat).gem(IGemJoin(env.a1).ilk(), address(this));
        uint256 dec = IGemJoin(env.a1).dec();
        uint256 exitAmt = dec < 18 ? gemWad / (10 ** (18 - dec)) : gemWad;
        if (exitAmt > 0) IGemJoin(env.a1).exit(address(this), exitAmt);

        unspentDebt = IVat(vat).dai(address(this)) / 1e27;
        if (unspentDebt > 0) IDaiJoin(env.a2).exit(address(this), unspentDebt);
        seized = _bal(env.colToken) - colBefore;
    }

    function _execFirepit(LiqEnv memory env, uint256 assets, uint256 fee) internal returns (address) {
        Step[] memory swapSteps = _decodeSteps(env.swapBytes);
        uint256 ethBefore = address(this).balance;
        uint256 wethBefore = _bal(WETH);
        uint256 uniBefore = _bal(env.debtToken) - assets;

        uint256 rLen = env.addrs.length;
        uint256[] memory relBefore = new uint256[](rLen);
        for (uint256 i = 0; i < rLen; i++) {
            if (env.addrs[i] != address(0)) relBefore[i] = _bal(env.addrs[i]);
        }

        _forceApprove(env.debtToken, env.a0, assets);
        IFirepit(env.a0).release(IFirepit(env.a0).nonce(), env.addrs, address(this));
        _wrapEthDelta(WETH, ethBefore);

        if (swapSteps.length > 0) {
            uint256 carry;
            address prevOut = address(0);
            for (uint256 i = 0; i < swapSteps.length; i++) {
                Step memory s = swapSteps[i];
                if (i == 0 || s.tokenIn != prevOut) {
                    carry = s.amountOverride != 0
                        ? s.amountOverride
                        : _releasedBalance(s.tokenIn, env.addrs, relBefore, wethBefore);
                    if (carry == 0) revert ZeroLiquidation();
                } else if (s.amountOverride != 0) {
                    carry = s.amountOverride;
                }
                carry = _swapSingle(s, carry);
                prevOut = s.tokenOut;
            }
        }

        uint256 uniNow = _bal(env.debtToken);
        uint256 owed = assets + fee;
        if (uniNow < uniBefore + owed) revert InsufficientProfit(uniNow - uniBefore, owed, env.minProfit);
        uint256 uniSurplus = uniNow - uniBefore - owed;

        uint256 wethNow = _bal(WETH);
        uint256 wethSurplus = (env.debtToken == WETH)
            ? uniSurplus
            : (wethNow > wethBefore ? wethNow - wethBefore : 0);

        if (env.bid > 0) {
            if (wethSurplus < env.bid || wethSurplus - env.bid < env.minProfit) {
                revert InsufficientProfit(wethSurplus, env.bid, env.minProfit);
            }
            _payBid(env.bid);
            if (wethSurplus > env.bid) _transfer(WETH, owner, wethSurplus - env.bid);
        } else {
            uint256 primaryProfit = wethSurplus > 0 ? wethSurplus : uniSurplus;
            if (primaryProfit < env.minProfit) revert InsufficientProfit(primaryProfit, 0, env.minProfit);
            if (wethSurplus > 0) _transfer(WETH, owner, wethSurplus);
        }
        if (env.debtToken != WETH && uniSurplus > 0) _transfer(env.debtToken, owner, uniSurplus);
        return env.debtToken;
    }

    function _releasedBalance(
        address tok,
        address[] memory releaseAssets,
        uint256[] memory relBefore,
        uint256 wethBefore
    ) internal view returns (uint256) {
        uint256 nowBal = _bal(tok);
        if (tok == WETH) return nowBal > wethBefore ? nowBal - wethBefore : 0;
        for (uint256 i = 0; i < releaseAssets.length; i++) {
            if (releaseAssets[i] == tok) return nowBal > relBefore[i] ? nowBal - relBefore[i] : 0;
        }
        return nowBal;
    }

    function _payBid(uint256 bid) internal {
        IWETH(WETH).withdraw(bid);
        (bool ok,) = block.coinbase.call{value: bid}("");
        if (!ok) revert BidFailed();
    }

    function _settleProfit(
        address debtToken,
        uint256 recovered,
        uint256 owed,
        uint256 minProfit,
        uint256 bidParam,
        bool isBps,
        Step[] memory profitSteps
    ) internal {
        if (recovered < owed) revert InsufficientProfit(recovered, owed, minProfit);
        uint256 surplus = recovered - owed;

        address profitToken = debtToken;
        uint256 profit = surplus;
        if (debtToken != WETH && profitSteps.length > 0) {
            if (surplus == 0) {
                if (minProfit > 0 || (!isBps && bidParam > 0)) revert InsufficientProfit(0, 0, minProfit);
                return;
            }
            profit = _route(debtToken, surplus, profitSteps);
            profitToken = WETH;
        }

        uint256 bid = isBps ? (profit * bidParam) / 10_000 : bidParam;
        if (profit < bid || profit - bid < minProfit) {
            revert InsufficientProfit(profitToken == WETH && debtToken != WETH ? profit : recovered, owed, minProfit);
        }
        if (bid > 0) _payBid(bid);
        if (profit > bid) _transfer(profitToken, owner, profit - bid);
    }

    // ---------------------------------------------------------------------------------------------
    // Multi-venue routing (13 venues + UniV4 batching + split-path 0x08)
    // ---------------------------------------------------------------------------------------------

    function _route(address token, uint256 amountIn, Step[] memory steps) internal returns (uint256) {
        uint256 n = steps.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();
        uint256 carry = amountIn;
        uint256 held = 0;

        bool inSplit = false;
        address splitInToken;
        address splitOutToken;
        uint256 splitRem;
        uint256 splitAcc;

        for (uint256 i = 0; i < n; i++) {
            Step memory s = steps[i];
            bool isSplit = (s.flags & FLAG_SPLIT) != 0;

            if (inSplit) {
                if (s.tokenIn == splitInToken && s.tokenOut == splitOutToken && (isSplit || splitRem > 0)) {
                    uint256 legIn = s.amountOverride != 0 ? s.amountOverride : splitRem;
                    if (legIn == 0 || legIn > splitRem) revert BadStep(i);
                    splitRem -= legIn;
                    splitAcc += _swapSingle(s, legIn);
                    if (!isSplit) {
                        if (splitRem != 0) {
                            if (splitInToken != token) revert BadStep(i);
                            held += splitRem;
                            splitRem = 0;
                        }
                        carry = splitAcc;
                        inSplit = false;
                        splitAcc = 0;
                    }
                    continue;
                } else {
                    if (splitRem != 0) {
                        if (splitInToken != token) revert BadStep(i);
                        held += splitRem;
                        splitRem = 0;
                    }
                    carry = splitAcc;
                    inSplit = false;
                    splitAcc = 0;
                }
            }

            if (isSplit) {
                uint256 avail = carry;
                if (s.tokenIn == token && held > 0) {
                    avail += held;
                    held = 0;
                }
                uint256 legIn = s.amountOverride != 0 ? s.amountOverride : avail;
                if (legIn == 0 || legIn > avail) revert BadStep(i);
                inSplit = true;
                splitInToken = s.tokenIn;
                splitOutToken = s.tokenOut;
                splitRem = avail - legIn;
                splitAcc = _swapSingle(s, legIn);
                carry = 0;
                continue;
            }

            if (s.amountOverride != 0) {
                held += carry;
                if (held < s.amountOverride || s.tokenIn != token) revert BadStep(i);
                held -= s.amountOverride;
                carry = s.amountOverride;
            }

            if (s.kind == 2) {
                uint256 end = i;
                while (
                    (steps[end].flags & FLAG_V4_BATCH) != 0 && end + 1 < n && steps[end + 1].kind == 2
                        && (steps[end + 1].flags & FLAG_SPLIT) == 0 && steps[end + 1].amountOverride == 0
                ) {
                    end++;
                }
                carry = _swapV4Range(steps, i, end, carry);
                i = end;
            } else {
                carry = _swapSingle(s, carry);
            }
        }

        if (inSplit) {
            if (splitRem != 0) {
                if (splitInToken != token) revert BadStep(n - 1);
                held += splitRem;
            }
            carry = splitAcc;
        }
        return carry + held;
    }

    function _zfo(Step memory s) internal pure returns (bool) {
        return s.zeroForOne || ((s.flags & FLAG_ZFO) != 0);
    }

    function _swapSingle(Step memory s, uint256 amountIn) internal returns (uint256) {
        if (s.kind == 0) return _v2Exec(s.pool, s.tokenIn, _zfo(s), s.fee, amountIn);
        if (s.kind == 1) return _swapV3(s, amountIn);
        if (s.kind == 2) {
            Step[] memory b = new Step[](1);
            b[0] = s;
            return _swapV4Range(b, 0, 0, amountIn);
        }
        if (s.kind == 3) return _swapCurve(s, amountIn, false);
        if (s.kind == 4) return _swapCurve(s, amountIn, true);
        if (s.kind == 5) return _swapBalancer(s, amountIn);
        if (s.kind == 6) return _swap4626(s, amountIn);
        if (s.kind == 7) return _swapLitePsm(s, amountIn);
        if (s.kind == 8) return _swapRingV2(s, amountIn);
        if (s.kind == KIND_FLUID_DEX) return _swapFluidDex(s, amountIn);
        if (s.kind == KIND_EKUBO) return _swapEkubo(s, amountIn);
        if (s.kind == KIND_BALANCER_V3) return _swapBalancerV3(s, amountIn);
        if (s.kind == KIND_MAVERICK_V2) return _swapMaverickV2(s, amountIn);
        revert UnknownKind(s.kind);
    }

    function _v2Exec(address pool, address tokenIn, bool zfo, uint24 fee, uint256 amountIn)
        internal
        returns (uint256 amountOut)
    {
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = zfo ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = amountIn * (1_000_000 - uint256(fee));
        amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        _transfer(tokenIn, pool, amountIn);
        (uint256 out0, uint256 out1) = zfo ? (uint256(0), amountOut) : (amountOut, uint256(0));
        IUniswapV2Pair(pool).swap(out0, out1, address(this), "");
    }

    function _swapV3(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        _expectedPool = s.pool;
        (int256 a0, int256 a1) = IUniswapV3Pool(s.pool).swap(
            address(this),
            zfo,
            int256(amountIn),
            zfo ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(s.tokenIn)
        );
        if (_expectedPool != address(0)) revert BadCaller();
        amountOut = uint256(-(zfo ? a1 : a0));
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

    function _swapV4Range(Step[] memory steps, uint256 start, uint256 end, uint256 amountIn)
        internal
        returns (uint256 amountOut)
    {
        if (amountIn > uint256(uint128(type(int128).max))) revert BadRoute();
        if (_v4Unlocked) return _v4ExecRange(steps, start, end, amountIn);
        uint256 len = end - start + 1;
        Step[] memory batch = new Step[](len);
        for (uint256 k = 0; k < len; k++) batch[k] = steps[start + k];
        _inV4Unlock = true;
        bytes memory ret = IPoolManager(POOL_MANAGER).unlock(abi.encode(_encodeSteps(batch), amountIn));
        if (_inV4Unlock) revert BadCaller();
        amountOut = abi.decode(ret, (uint256));
    }

    function unlockCallback(bytes calldata data) external returns (bytes memory) {
        if (msg.sender != POOL_MANAGER) revert BadCaller();
        if (_phase == 1 && _expectedCallback == CB_UNIV4_FLASH) {
            _phase = 2;
            _expectedCallback = CB_NONE;
            _v4Unlocked = true;
            (address token, uint256 assets, bytes memory routeData) = abi.decode(data, (address, uint256, bytes));
            bool nativeEthLoan = token == WETH && IERC20(WETH).balanceOf(POOL_MANAGER) < assets;
            _v4Take(nativeEthLoan ? address(0) : token, assets);
            address settledToken = _dispatchFlashLiquidation(assets, 0, routeData);
            if (settledToken != token) revert BadRoute();
            _v4Settle(nativeEthLoan ? address(0) : token, assets);
            _v4Unlocked = false;
            return "";
        }
        if (_phase == 2 && _inV4Unlock) {
            _inV4Unlock = false;
            (bytes memory batchRaw, uint256 amountIn) = abi.decode(data, (bytes, uint256));
            Step[] memory batch = _decodeSteps(batchRaw);
            return abi.encode(_v4ExecRange(batch, 0, batch.length - 1, amountIn));
        }
        revert BadCaller();
    }

    function _v4ResolveKey(Step memory s, bool zfo) internal pure returns (PoolKey memory key) {
        address t0 = zfo ? s.tokenIn : s.tokenOut;
        address t1 = zfo ? s.tokenOut : s.tokenIn;
        bool explicitNative = (s.flags & FLAG_NATIVE) != 0;
        key = PoolKey(explicitNative ? address(0) : t0, t1, s.fee, s.tickSpacing, s.hooks);
        if (keccak256(abi.encode(key)) == s.poolId) return key;
        if (!explicitNative && (s.flags & FLAG_NATIVE_LEGACY) != 0) {
            key.currency0 = address(0);
            if (keccak256(abi.encode(key)) == s.poolId) return key;
        }
        revert V4PoolMismatch();
    }

    function _v4ExecRange(Step[] memory steps, uint256 start, uint256 end, uint256 amountIn)
        internal
        returns (uint256 cur)
    {
        cur = amountIn;
        address inCur;
        uint256 inAmt;
        address prevOutCur;
        for (uint256 k = start; k <= end; k++) {
            Step memory s = steps[k];
            if (cur > uint256(uint128(type(int128).max))) revert BadRoute();
            bool zfo = _zfo(s);
            PoolKey memory key = _v4ResolveKey(s, zfo);
            address cIn = zfo ? key.currency0 : key.currency1;
            address cOut = zfo ? key.currency1 : key.currency0;
            if (k == start) {
                inCur = cIn;
                inAmt = cur;
            } else if (cIn != prevOutCur) {
                _v4Nettle(inCur, inAmt, prevOutCur, cur);
                inCur = cIn;
                inAmt = cur;
            }
            int256 delta = IPoolManager(POOL_MANAGER).swap(
                key, SwapParams(zfo, -int256(cur), zfo ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE), ""
            );
            int256 d0 = int256(int128(delta >> 128));
            int256 d1 = int256(int128(delta));
            (int256 dIn, int256 dOut) = zfo ? (d0, d1) : (d1, d0);
            if (dIn != -int256(cur) || dOut <= 0) revert V4Partial();
            cur = uint256(dOut);
            prevOutCur = cOut;
        }
        _v4Nettle(inCur, inAmt, prevOutCur, cur);
    }

    function _v4Nettle(address inCur, uint256 inAmt, address outCur, uint256 outAmt) internal {
        if (inCur == outCur) {
            if (outAmt > inAmt) _v4Take(outCur, outAmt - inAmt);
            else if (inAmt > outAmt) _v4Settle(inCur, inAmt - outAmt);
        } else {
            _v4Settle(inCur, inAmt);
            _v4Take(outCur, outAmt);
        }
    }

    function _v4Settle(address cur, uint256 amt) internal {
        if (cur == address(0)) {
            IWETH(WETH).withdraw(amt);
            IPoolManager(POOL_MANAGER).settle{value: amt}();
        } else {
            IPoolManager(POOL_MANAGER).sync(cur);
            _transfer(cur, POOL_MANAGER, amt);
            IPoolManager(POOL_MANAGER).settle();
        }
    }

    function _v4Take(address cur, uint256 amt) internal {
        IPoolManager(POOL_MANAGER).take(cur, address(this), amt);
        if (cur == address(0)) IWETH(WETH).deposit{value: amt}();
    }

    function _swapCurve(Step memory s, uint256 amountIn, bool isCrypto) internal returns (uint256 amountOut) {
        bool native = isCrypto
            ? ((s.flags & (FLAG_NATIVE | FLAG_NATIVE_LEGACY)) != 0)
            : ((s.flags & FLAG_NATIVE_LEGACY) != 0);
        bool ethIn = native && s.tokenIn == WETH;
        bool ethOut = native && s.tokenOut == WETH;
        if (ethIn) IWETH(WETH).withdraw(amountIn);
        else _forceApprove(s.tokenIn, s.pool, amountIn);
        uint256 before = ethOut ? address(this).balance : _bal(s.tokenOut);
        uint256 value = ethIn ? amountIn : 0;
        if (isCrypto) {
            if (native) ICurveCryptoEth(s.pool).exchange{value: value}(s.curveI, s.curveJ, amountIn, 1, true);
            else ICurveU256(s.pool).exchange(s.curveI, s.curveJ, amountIn, 1);
        } else {
            bool underlying = (s.flags & FLAG_UNDERLYING) != 0;
            if ((s.flags & FLAG_UINT_INDEX) != 0) {
                if (underlying) ICurveU256(s.pool).exchange_underlying{value: value}(s.curveI, s.curveJ, amountIn, 1);
                else ICurveU256(s.pool).exchange{value: value}(s.curveI, s.curveJ, amountIn, 1);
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
        }
        amountOut = ethOut ? _wrapEthDelta(WETH, before) : (_bal(s.tokenOut) - before);
    }

    function _swapBalancer(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        _forceApprove(s.tokenIn, BALANCER_VAULT, amountIn);
        amountOut = IBalancerVault(BALANCER_VAULT).swap(
            IBalancerVault.SingleSwap(s.poolId, 0, s.tokenIn, s.tokenOut, amountIn, ""),
            IBalancerVault.FundManagement(address(this), false, address(this), false),
            1,
            type(uint256).max
        );
    }

    function _swap4626(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (_zfo(s)) {
            _forceApprove(s.tokenIn, s.pool, amountIn);
            amountOut = IERC4626(s.pool).deposit(amountIn, address(this));
        } else {
            amountOut = IERC4626(s.pool).redeem(amountIn, address(this), address(this));
        }
    }

    function _swapLitePsm(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (_zfo(s)) {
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

    function _swapRingV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        IUniswapV2Pair pair = IUniswapV2Pair(s.pool);
        (address fwIn, address fwOut) = zfo ? (pair.token0(), pair.token1()) : (pair.token1(), pair.token0());
        _forceApprove(s.tokenIn, fwIn, amountIn);
        uint256 wrappedBefore = _bal(fwIn);
        IFewToken(fwIn).wrap(amountIn);
        uint256 fwOutAmount = _v2Exec(s.pool, fwIn, zfo, s.fee, _bal(fwIn) - wrappedBefore);
        uint256 outBefore = _bal(s.tokenOut);
        IFewToken(fwOut).unwrap(fwOutAmount);
        amountOut = _bal(s.tokenOut) - outBefore;
    }

    function _swapFluidDex(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        bool native = (s.flags & (FLAG_NATIVE | FLAG_NATIVE_LEGACY)) != 0;
        bool ethIn = native && s.tokenIn == WETH;
        bool ethOut = native && s.tokenOut == WETH;
        if (ethIn) IWETH(WETH).withdraw(amountIn);
        else _expectedFluidPool = s.pool;
        uint256 ethBefore = ethOut ? address(this).balance : 0;
        amountOut = IFluidDexT1(s.pool).swapInWithCallback{value: ethIn ? amountIn : 0}(zfo, amountIn, 1, address(this));
        if (!ethIn && _expectedFluidPool != address(0)) revert BadCaller();
        if (ethOut) amountOut = _wrapEthDelta(WETH, ethBefore);
    }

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

    function _swapEkubo(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (amountIn > uint256(uint128(type(int128).max))) revert BadRoute();
        address core = s.pool != address(0) ? s.pool : EKUBO_CORE;
        bool zfo = _zfo(s);
        bool native = (s.flags & (FLAG_NATIVE | FLAG_NATIVE_LEGACY)) != 0;
        address token0 = native ? address(0) : (zfo ? s.tokenIn : s.tokenOut);
        address token1 = zfo ? s.tokenOut : s.tokenIn;
        bytes32 config = s.poolId != bytes32(0)
            ? s.poolId
            : bytes32(
                (uint256(uint160(s.hooks)) << 96) | (uint256(s.fee) << 32) | (uint256(1) << 31)
                    | uint256(uint32(int32(s.tickSpacing)))
            );
        bytes memory payload = abi.encode(token0, token1, config, zfo, amountIn);
        _expectedEkuboCore = core;
        assembly ("memory-safe") {
            let free := mload(0x40)
            mstore(free, shl(224, 0xf83d08ba))
            let len := mload(payload)
            mcopy(add(free, 4), add(payload, 32), len)
            if iszero(call(gas(), core, 0, free, add(len, 4), 0x00, 0x20)) {
                returndatacopy(free, 0, returndatasize())
                revert(free, returndatasize())
            }
            amountOut := mload(0x00)
        }
        if (_expectedEkuboCore != address(0)) revert BadCaller();
    }

    function locked_6416899205(uint256) external {
        address core = _expectedEkuboCore;
        if (_phase != 2 || msg.sender != core || core == address(0)) revert BadCaller();
        _expectedEkuboCore = address(0);
        (address token0, address token1, bytes32 config, bool zfo, uint256 amountIn) =
            abi.decode(msg.data[36:], (address, address, bytes32, bool, uint256));

        bool isToken1 = !zfo;
        uint96 limit = isToken1 ? EKUBO_MAX_SQRT_RATIO : EKUBO_MIN_SQRT_RATIO;
        bytes32 swapParams = bytes32(
            (uint256(limit) << 160) | (uint256(uint128(amountIn)) << 32) | (isToken1 ? (uint256(1) << 31) : 0)
        );
        address cIn = zfo ? token0 : token1;
        address cOut = zfo ? token1 : token0;
        uint256 ethVal = 0;
        if (cIn == address(0)) {
            IWETH(WETH).withdraw(amountIn);
            ethVal = amountIn;
        }

        bytes32 balUpdate;
        assembly ("memory-safe") {
            let free := mload(0x40)
            mstore(free, 0)
            mstore(add(free, 4), token0)
            mstore(add(free, 36), token1)
            mstore(add(free, 68), config)
            mstore(add(free, 100), swapParams)
            if iszero(call(gas(), core, ethVal, free, 132, free, 64)) {
                returndatacopy(free, 0, returndatasize())
                revert(free, returndatasize())
            }
            balUpdate := mload(free)
        }

        int128 d0 = int128(int256(uint256(balUpdate)) >> 128);
        int128 d1 = int128(int256(uint256(balUpdate)));
        (int128 dIn, int128 dOut) = zfo ? (d0, d1) : (d1, d0);
        if (dIn != int128(int256(amountIn)) || dOut >= 0) revert BadRoute();
        uint256 amountOut = uint256(uint128(-dOut));

        if (cIn != address(0)) {
            assembly ("memory-safe") {
                mstore(0x00, 0xf9b6a796)
                mstore(0x20, cIn)
                pop(call(gas(), core, 0, 0x1c, 36, 0, 0))
            }
            _transfer(cIn, core, amountIn);
            assembly ("memory-safe") {
                mstore(0x00, 0x12e103f1)
                mstore(0x20, cIn)
                pop(call(gas(), core, 0, 0x1c, 36, 0, 0))
            }
        }

        assembly ("memory-safe") {
            let free := mload(0x40)
            mstore(free, shl(224, 0x3ccfd60b))
            mstore(add(free, 4), shl(96, cOut))
            mstore(add(free, 24), shl(96, address()))
            mstore(add(free, 44), shl(128, amountOut))
            if iszero(call(gas(), core, 0, free, 60, 0, 0)) {
                returndatacopy(free, 0, returndatasize())
                revert(free, returndatasize())
            }
        }
        if (cOut == address(0)) IWETH(WETH).deposit{value: amountOut}();

        assembly ("memory-safe") {
            mstore(0x00, amountOut)
            return(0x00, 0x20)
        }
    }

    function _swapBalancerV3(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (_balV3Unlocked) return _balV3SwapSettle(s.pool, s.tokenIn, s.tokenOut, amountIn);
        _inBalV3Unlock = true;
        bytes memory ret = IBalancerV3Vault(BALANCER_V3_VAULT).unlock(
            abi.encodeWithSelector(this.onBalancerV3Swap.selector, s.pool, s.tokenIn, s.tokenOut, amountIn)
        );
        if (_inBalV3Unlock) revert BadCaller();
        amountOut = abi.decode(ret, (uint256));
    }

    function onBalancerV3Swap(address pool, address tokenIn, address tokenOut, uint256 amountIn)
        external
        returns (uint256)
    {
        if (msg.sender != BALANCER_V3_VAULT || _phase != 2 || !_inBalV3Unlock) revert BadCaller();
        _inBalV3Unlock = false;
        return _balV3SwapSettle(pool, tokenIn, tokenOut, amountIn);
    }

    function _balV3SwapSettle(address pool, address tokenIn, address tokenOut, uint256 amountIn)
        internal
        returns (uint256 actualOut)
    {
        uint256 actualIn;
        (, actualIn, actualOut) = IBalancerV3Vault(BALANCER_V3_VAULT).swap(
            IBalancerV3Vault.VaultSwapParams(0, pool, tokenIn, tokenOut, amountIn, 1, "")
        );
        _transfer(tokenIn, BALANCER_V3_VAULT, actualIn);
        IBalancerV3Vault(BALANCER_V3_VAULT).settle(tokenIn, actualIn);
        IBalancerV3Vault(BALANCER_V3_VAULT).sendTo(tokenOut, address(this), actualOut);
    }

    function _swapMaverickV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        int32 tickLimit = s.tickSpacing != 0 ? int32(s.tickSpacing) : (zfo ? type(int32).max : type(int32).min);
        _expectedMavPool = s.pool;
        (, amountOut) = IMaverickV2Pool(s.pool).swap(
            address(this), IMaverickV2Pool.MavSwapParams(amountIn, zfo, false, tickLimit), abi.encode(s.tokenIn)
        );
        if (_expectedMavPool != address(0)) revert BadCaller();
    }

    function maverickV2SwapCallback(address tokenIn, uint256 amountIn, uint256, bytes calldata data) external {
        if (_phase != 2 || msg.sender != _expectedMavPool || msg.sender == address(0)) revert BadCaller();
        _expectedMavPool = address(0);
        address expectedToken = data.length >= 32 ? abi.decode(data, (address)) : tokenIn;
        _transfer(expectedToken, msg.sender, amountIn);
    }

    // ---------------------------------------------------------------------------------------------
    // ERC-20 helpers (EIP-1153 transient max-approval cache)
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
        bytes32 cacheSlot;
        bool cached;
        assembly ("memory-safe") {
            mstore(0x00, token)
            mstore(0x20, spender)
            cacheSlot := keccak256(0x00, 0x40)
            cached := tload(cacheSlot)
        }
        if (cached && amount < (type(uint256).max >> 2)) return;

        uint256 cur = IERC20(token).allowance(address(this), spender);
        if (cur >= amount) {
            if (cur >= (type(uint256).max >> 1)) {
                assembly ("memory-safe") {
                    tstore(cacheSlot, 1)
                }
            }
            return;
        }
        bool maxed = _approve(token, spender, type(uint256).max)
            || (_approve(token, spender, 0) && _approve(token, spender, type(uint256).max));
        if (maxed) {
            assembly ("memory-safe") {
                tstore(cacheSlot, 1)
            }
            return;
        }
        if (_approve(token, spender, 0) && _approve(token, spender, amount)) return;
        revert ApproveFailed();
    }
}

