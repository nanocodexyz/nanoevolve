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

interface IMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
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

/// @notice Multi-venue, flashloan-funded atomic arbitrage executor.
///
/// Borrows the route's start token from Morpho Blue, Balancer V2 Vault, or Uniswap V4 PoolManager
/// (all fee-free; or auto-selected via FLASH_AUTO), runs a list of swaps over ten venue kinds,
/// repays the loan, pays the block builder `bidBps` of the surplus as ETH to block.coinbase (token
/// must be WETH), requires the remaining profit to be at least `minProfit` and sends it to the owner.
///
/// Flash sources:
///   0 Morpho Blue
///   1 Balancer V2 Vault
///   2 Uniswap V4 PoolManager (unlock -> take -> route -> settle; taps native ETH when WETH > PM WETH)
///   3 Auto (Morpho if balance >= amountIn, else Balancer V2 if no Balancer step & balance >= amountIn, else UniV4)
///
/// Step kinds:
///   0 Uniswap V2 / SushiSwap   (`fee` in ppm, 3000 = 0.30%)
///   1 Uniswap V3 / PancakeV3   (exact input, paid via uniswapV3SwapCallback or pancakeV3SwapCallback)
///   2 Uniswap V4               (PoolManager unlock; flags bit2 = currency0 is native ETH)
///   3 Curve StableSwap         (flags bit0 = exchange_underlying, bit1 = uint256 indices, bit2 = native ETH)
///   4 Curve CryptoSwap         (uint256 indices; flags bit2 = use_eth variant)
///   5 Balancer V2 Vault single swap (`poolId`)
///   6 ERC-4626 vault           (zeroForOne: deposit assets, else redeem shares)
///   7 Maker LitePSM            (zeroForOne: sellGem gem -> DAI exact in, else buyGem DAI -> gem; `pool` is the PSM)
///   8 Ring V2                  (Uniswap V2 pair over Few Wrapped Tokens: wrap, swap, unwrap; tokenIn/tokenOut
///                               are the underlying tokens, `fee` in ppm, zeroForOne = tokenIn is the pair's token0 underlying)
///   9 Fluid DexT1              (swapInWithCallback -> dexCallback(address,uint256) paying Fluid Liquidity Layer;
///                               flags bit2 = native ETH leg via WETH unwrap/wrap)
///
/// Balancer: a route that swaps on a Balancer pool must not borrow from the Balancer Vault (the vault is
/// non-reentrant); borrow from Morpho, UniV4, or FLASH_AUTO instead.
///
/// Multi-cycle stacking: a step with `amountOverride != 0` parks the running amount ("carry") in
/// `held` and starts a new sub-cycle with exactly `amountOverride` taken from `held`. Every
/// sub-cycle starts and ends in the flash token; the route's result is carry + held.
contract FlashArb {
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

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant MORPHO = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address internal constant FLUID_LIQUIDITY = 0x52Aa899454998Be5b000Ad077a46Bbe360F4e497;
    address internal constant FLUID_NATIVE = 0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE;

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    uint256 internal constant MAX_STEPS = 256;
    uint8 internal constant FLASH_MORPHO = 0;
    uint8 internal constant FLASH_BALANCER = 1;
    uint8 internal constant FLASH_UNIV4 = 2;
    uint8 internal constant FLASH_AUTO = 3;

    uint8 internal constant KIND_FLUID_DEX = 9;

    uint8 internal constant FLAG_UNDERLYING = 1;
    uint8 internal constant FLAG_UINT_INDEX = 2;
    uint8 internal constant FLAG_NATIVE = 4;

    address public immutable owner;

    /// 0 = idle, 1 = flashloan requested and awaiting the lender's callback, 2 = inside the callback (route
    /// running). Each lender callback is accepted exactly once, so nothing that gets control mid-route
    /// (a V4 hook, a token) can start a second, attacker-shaped route through the lender.
    uint8 private _phase;
    /// Active flashloan source while _phase == 1 (0 = Morpho, 1 = Balancer, 2 = UniV4).
    uint8 private _flashKind;
    /// Set while we are inside PoolManager.unlock for a kind-2 swap step (consumed on entry).
    bool private _inV4Unlock;
    /// True while already inside PoolManager.unlock (e.g., FLASH_UNIV4), avoiding nested unlock().
    bool private _v4Unlocked;
    /// The V3 / PancakeV3 pool we are currently swapping on (guards V3 callbacks, consumed on entry).
    address private _expectedPool;
    /// The Fluid DexT1 pool we are currently swapping on (guards dexCallback, consumed on entry).
    address private _expectedFluidPool;

    error NotOwner();
    error BadBid();
    error BadCaller();
    error BadRoute();
    error BadStep(uint256 index);
    error UnknownKind(uint8 kind);
    error Reentrant();
    error V4PoolMismatch();
    error V4Partial();
    error TransferFailed();
    error ApproveFailed();
    error BidFailed();
    error InsufficientProfit(uint256 finalAmount, uint256 owed, uint256 minProfit);

    constructor() {
        owner = msg.sender;
    }

    /// Accepts ETH only while a route is running (WETH withdrawals, Curve, V4, and Fluid ETH legs).
    receive() external payable {
        if (_phase != 2) revert BadCaller();
    }

    // ---------------------------------------------------------------------------------------------
    // Entry points
    // ---------------------------------------------------------------------------------------------

    /// @notice Runs `steps` on a flashloan of `amountIn` `token` from `flashSource` (0 = Morpho Blue,
    /// 1 = Balancer V2 Vault, 2 = Uniswap V4 PoolManager, 3 = Auto) and sends the profit to the owner
    /// after paying the builder bid.
    function executeAndBid(
        uint8 flashSource,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata steps
    ) external {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
        if (bidBps > 10_000 || (bidBps > 0 && token != WETH)) revert BadBid();
        uint256 n = steps.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();

        if (flashSource == FLASH_AUTO) {
            bool hasBal;
            for (uint256 i = 0; i < n; i++) {
                if (steps[i].kind == 5) {
                    hasBal = true;
                    break;
                }
            }
            flashSource = _selectAutoFlash(token, amountIn, hasBal);
        }

        bytes memory data = abi.encode(token, minProfit, bidBps, steps);
        _dispatchFlash(flashSource, token, amountIn, data);
    }

    /// @notice Compact binary-encoded entry point for lower calldata gas on multi-hop / multi-cycle routes.
    ///
    /// Binary layout (big-endian, no padding):
    ///   Header (57 bytes):
    ///     [0]      uint8   flashSource (0=Morpho, 1=Balancer, 2=UniV4, 3=Auto)
    ///     [1..21]  address token
    ///     [21..37] uint128 amountIn
    ///     [37..53] uint128 minProfit
    ///     [53..55] uint16  bidBps
    ///     [55..57] uint16  numSteps (1..MAX_STEPS)
    ///   Per step (variable length):
    ///     uint8   kind
    ///     uint8   meta (bit0=zeroForOne, bit1=hasAmountOverride, bits2..4=flags)
    ///     address pool
    ///     address tokenIn
    ///     address tokenOut
    ///     kind-specific fields:
    ///       kind 0, 8: uint24 fee (3B)
    ///       kind 2:    bytes32 poolId (32B) | uint24 fee (3B) | int24 tickSpacing (3B) | address hooks (20B)
    ///       kind 3, 4: uint8 curveI (1B) | uint8 curveJ (1B)
    ///       kind 5:    bytes32 poolId (32B)
    ///       kind 1, 6, 7, 9: none
    ///     if (meta & 2) != 0: uint128 amountOverride (16B)
    function executePacked(bytes calldata packed) external {
        if (msg.sender != owner) revert NotOwner();
        if (_phase != 0) revert Reentrant();
        (
            uint8 flashSource,
            address token,
            uint256 amountIn,
            uint256 minProfit,
            uint256 bidBps,
            bool hasBal,
            Step[] memory steps
        ) = _decodePacked(packed);

        if (bidBps > 10_000 || (bidBps > 0 && token != WETH)) revert BadBid();
        if (flashSource == FLASH_AUTO) {
            flashSource = _selectAutoFlash(token, amountIn, hasBal);
        }

        bytes memory data = abi.encode(token, minProfit, bidBps, steps);
        _dispatchFlash(flashSource, token, amountIn, data);
    }

    /// @notice Recovers tokens (or ETH when `token` is the zero address) stuck in the contract.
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

    function _selectAutoFlash(address token, uint256 amountIn, bool hasBalancerStep) internal view returns (uint8) {
        if (IERC20(token).balanceOf(MORPHO) >= amountIn) return FLASH_MORPHO;
        if (!hasBalancerStep && IERC20(token).balanceOf(BALANCER_VAULT) >= amountIn) return FLASH_BALANCER;
        return FLASH_UNIV4;
    }

    function _dispatchFlash(uint8 flashSource, address token, uint256 amountIn, bytes memory data) internal {
        _phase = 1;
        _flashKind = flashSource;
        if (flashSource == FLASH_MORPHO) {
            IMorpho(MORPHO).flashLoan(token, amountIn, data);
        } else if (flashSource == FLASH_BALANCER) {
            address[] memory tokens = new address[](1);
            tokens[0] = token;
            uint256[] memory amounts = new uint256[](1);
            amounts[0] = amountIn;
            IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, data);
        } else if (flashSource == FLASH_UNIV4) {
            IPoolManager(POOL_MANAGER).unlock(abi.encode(token, amountIn, data));
        } else {
            _phase = 0;
            revert BadRoute();
        }
        if (_phase != 2) revert BadCaller();
        _phase = 0;
    }

    // ---------------------------------------------------------------------------------------------
    // Packed calldata decoder
    // ---------------------------------------------------------------------------------------------

    function _decodePacked(bytes calldata b)
        internal
        pure
        returns (
            uint8 flashSource,
            address token,
            uint256 amountIn,
            uint256 minProfit,
            uint256 bidBps,
            bool hasBal,
            Step[] memory steps
        )
    {
        uint256 len = b.length;
        if (len < 57) revert BadRoute();
        flashSource = uint8(b[0]);
        token = address(bytes20(b[1:21]));
        amountIn = uint256(uint128(bytes16(b[21:37])));
        minProfit = uint256(uint128(bytes16(b[37:53])));
        bidBps = uint256(uint16(bytes2(b[53:55])));
        uint256 n = uint256(uint16(bytes2(b[55:57])));
        if (n == 0 || n > MAX_STEPS) revert BadRoute();

        steps = new Step[](n);
        uint256 off = 57;
        for (uint256 i = 0; i < n; i++) {
            if (off + 62 > len) revert BadRoute();
            Step memory s = steps[i];
            uint8 kind = uint8(b[off]);
            uint8 meta = uint8(b[off + 1]);
            s.kind = kind;
            s.zeroForOne = (meta & 1) != 0;
            s.flags = (meta >> 2) & 7;
            s.pool = address(bytes20(b[off + 2:off + 22]));
            s.tokenIn = address(bytes20(b[off + 22:off + 42]));
            s.tokenOut = address(bytes20(b[off + 42:off + 62]));
            off += 62;

            if (kind == 0 || kind == 8) {
                if (off + 3 > len) revert BadRoute();
                s.fee = uint24(bytes3(b[off:off + 3]));
                off += 3;
            } else if (kind == 2) {
                if (off + 58 > len) revert BadRoute();
                s.poolId = bytes32(b[off:off + 32]);
                s.fee = uint24(bytes3(b[off + 32:off + 35]));
                s.tickSpacing = int24(uint24(bytes3(b[off + 35:off + 38])));
                s.hooks = address(bytes20(b[off + 38:off + 58]));
                off += 58;
            } else if (kind == 3 || kind == 4) {
                if (off + 2 > len) revert BadRoute();
                s.curveI = uint8(b[off]);
                s.curveJ = uint8(b[off + 1]);
                off += 2;
            } else if (kind == 5) {
                if (off + 32 > len) revert BadRoute();
                s.poolId = bytes32(b[off:off + 32]);
                hasBal = true;
                off += 32;
            } else if (kind != 1 && kind != 6 && kind != 7 && kind != KIND_FLUID_DEX) {
                revert UnknownKind(kind);
            }

            if ((meta & 2) != 0) {
                if (off + 16 > len) revert BadRoute();
                s.amountOverride = uint256(uint128(bytes16(b[off:off + 16])));
                off += 16;
            }
        }
        if (off != len) revert BadRoute();
    }

    // ---------------------------------------------------------------------------------------------
    // Flashloan callbacks
    // ---------------------------------------------------------------------------------------------

    /// @dev Morpho Blue flashloan callback. Morpho pulls `assets` back with transferFrom (no fee).
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _flashKind != FLASH_MORPHO) revert BadCaller();
        _phase = 2;
        address token = _runAndSettle(assets, 0, data);
        _forceApprove(token, MORPHO, assets);
    }

    /// @dev Balancer V2 flashloan callback. The vault is repaid by transfer.
    function receiveFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        uint256[] calldata feeAmounts,
        bytes calldata data
    ) external {
        if (msg.sender != BALANCER_VAULT || _phase != 1 || _flashKind != FLASH_BALANCER) revert BadCaller();
        _phase = 2;
        if (tokens.length != 1 || amounts.length != 1 || feeAmounts.length != 1) revert BadRoute();
        address token = _runAndSettle(amounts[0], feeAmounts[0], data);
        if (token != tokens[0]) revert BadRoute();
        _transfer(token, BALANCER_VAULT, amounts[0] + feeAmounts[0]);
    }

    /// Runs the route and settles everything except the repayment itself: pays the bid, sends the
    /// net profit to the owner and leaves exactly `assets + fee` in the contract for the lender.
    function _runAndSettle(uint256 assets, uint256 fee, bytes memory data) internal returns (address token) {
        uint256 minProfit;
        uint256 bidBps;
        Step[] memory steps;
        (token, minProfit, bidBps, steps) = abi.decode(data, (address, uint256, uint256, Step[]));
        uint256 finalAmount = _route(token, assets, steps);
        uint256 owed = assets + fee;
        if (finalAmount < owed) revert InsufficientProfit(finalAmount, owed, minProfit);
        uint256 profit = finalAmount - owed;
        uint256 bid = profit * bidBps / 10_000;
        if (profit - bid < minProfit) revert InsufficientProfit(finalAmount, owed, minProfit);
        if (bid > 0) {
            IWETH(WETH).withdraw(bid);
            (bool ok,) = block.coinbase.call{value: bid}("");
            if (!ok) revert BidFailed();
        }
        if (profit > bid) _transfer(token, owner, profit - bid);
    }

    // ---------------------------------------------------------------------------------------------
    // Routing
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

    // ---- kind 1: Uniswap V3 / PancakeSwap V3 ----

    function _swapV3(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        _expectedPool = s.pool;
        (int256 a0, int256 a1) = IUniswapV3Pool(s.pool).swap(
            address(this),
            s.zeroForOne,
            int256(amountIn),
            s.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(s.tokenIn)
        );
        if (_expectedPool != address(0)) revert BadCaller(); // the pool must have called back
        amountOut = uint256(-(s.zeroForOne ? a1 : a0));
    }

    /// @dev Uniswap V3 swap callback: pays the pool what it is owed, only for the pool we called.
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    /// @dev PancakeSwap V3 swap callback (selector 0x23a69e75): shares exact guard & logic with UniV3.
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

    // ---- kind 2: Uniswap V4 (and FLASH_UNIV4 unlock callback) ----

    function _swapV4(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (amountIn > uint256(uint128(type(int128).max))) revert BadRoute();
        if (_v4Unlocked) {
            return _v4SwapSettleTake(s, amountIn);
        }
        _inV4Unlock = true;
        bytes memory ret = IPoolManager(POOL_MANAGER).unlock(abi.encode(s, amountIn));
        if (_inV4Unlock) revert BadCaller(); // the manager must have called back
        amountOut = abi.decode(ret, (uint256));
    }

    /// @dev PoolManager.unlock callback: handles both FLASH_UNIV4 flash loans and kind-2 V4 swap legs.
    function unlockCallback(bytes calldata data) external returns (bytes memory) {
        if (msg.sender != POOL_MANAGER) revert BadCaller();
        if (_phase == 1 && _flashKind == FLASH_UNIV4) {
            _phase = 2;
            _v4Unlocked = true;
            (address token, uint256 assets, bytes memory routeData) = abi.decode(data, (address, uint256, bytes));
            bool nativeEthLoan = token == WETH && IERC20(WETH).balanceOf(POOL_MANAGER) < assets;
            if (nativeEthLoan) {
                IPoolManager(POOL_MANAGER).take(address(0), address(this), assets);
                IWETH(WETH).deposit{value: assets}();
            } else {
                IPoolManager(POOL_MANAGER).take(token, address(this), assets);
            }
            address settledToken = _runAndSettle(assets, 0, routeData);
            if (settledToken != token) revert BadRoute();
            if (nativeEthLoan) {
                IWETH(WETH).withdraw(assets);
                IPoolManager(POOL_MANAGER).settle{value: assets}();
            } else {
                IPoolManager(POOL_MANAGER).sync(token);
                _transfer(token, POOL_MANAGER, assets);
                IPoolManager(POOL_MANAGER).settle();
            }
            _v4Unlocked = false;
            return "";
        }
        if (_phase == 2 && _inV4Unlock) {
            _inV4Unlock = false;
            (Step memory s, uint256 amountIn) = abi.decode(data, (Step, uint256));
            return abi.encode(_v4SwapSettleTake(s, amountIn));
        }
        revert BadCaller();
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
                ICurveI128(s.pool).exchange_underlying{value: value}(int128(uint128(s.curveI)), int128(uint128(s.curveJ)), amountIn, 1);
            } else {
                ICurveI128(s.pool).exchange{value: value}(int128(uint128(s.curveI)), int128(uint128(s.curveJ)), amountIn, 1);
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
            // sellGem is exact in on the gem side and returns the DAI paid out.
            _forceApprove(s.tokenIn, s.pool, amountIn);
            amountOut = ILitePsm(s.pool).sellGem(address(this), amountIn);
        } else {
            // buyGem is exact out on the gem side and costs gemAmt * to18 * (1 + tout) DAI: buy the most
            // whole gem units amountIn pays for (the sub-unit remainder stays here as dust).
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
            // Wrap the underlying (measured, so a wrapper that keeps back a fee is still priced correctly).
            _forceApprove(s.tokenIn, fwIn, amountIn);
            uint256 wrappedBefore = IERC20(fwIn).balanceOf(address(this));
            IFewToken(fwIn).wrap(amountIn);
            uint256 wrapped = IERC20(fwIn).balanceOf(address(this)) - wrappedBefore;
            (uint112 r0, uint112 r1,) = pair.getReserves();
            (uint256 reserveIn, uint256 reserveOut) =
                s.zeroForOne ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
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

    /// Persistent max-approval: skips SSTORE when existing allowance covers `amount`, otherwise
    /// approves type(uint256).max with 0-reset fallback for USDT-like tokens.
    function _forceApprove(address token, address spender, uint256 amount) internal {
        if (IERC20(token).allowance(address(this), spender) >= amount) return;
        if (_approve(token, spender, type(uint256).max)) return;
        if (_approve(token, spender, 0) && _approve(token, spender, type(uint256).max)) return;
        if (_approve(token, spender, 0) && _approve(token, spender, amount)) return;
        revert ApproveFailed();
    }
}
