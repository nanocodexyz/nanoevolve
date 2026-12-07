// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @notice Minimal ERC-20 surface. Transfers and approvals go through low-level calls that also
/// accept tokens returning nothing (USDT).
interface IERC20 {
    function balanceOf(address who) external view returns (uint256);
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

/// Few Wrapped Token (Ring V2 pairs trade these): wraps the underlying 1:1.
interface IFewToken {
    function wrap(uint256 amount) external;
    function unwrap(uint256 amount) external;
}

/// Maker LitePSM (gem <-> DAI).
interface ILitePsm {
    function sellGem(address usr, uint256 gemAmt) external returns (uint256 daiOutWad);
    function buyGem(address usr, uint256 gemAmt) external returns (uint256 daiInWad);
    function tout() external view returns (uint256);
    function to18ConversionFactor() external view returns (uint256);
}

interface IUniswapV3Pool {
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1);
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

/// Curve StableSwap with int128 coin indices (3pool, stETH/ETH, most plain pools).
interface ICurveI128 {
    function exchange(int128 i, int128 j, uint256 dx, uint256 minDy) external payable;
    function exchange_underlying(int128 i, int128 j, uint256 dx, uint256 minDy) external payable;
}

/// Curve StableSwap-NG / CryptoSwap with uint256 coin indices.
interface ICurveU256 {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy) external payable;
    function exchange_underlying(uint256 i, uint256 j, uint256 dx, uint256 minDy) external payable;
}

/// Tricrypto2-style pools: the same exchange with a use_eth flag.
interface ICurveCryptoEth {
    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy, bool useEth) external payable;
}

interface IERC4626 {
    function deposit(uint256 assets, address receiver) external returns (uint256 shares);
    function redeem(uint256 shares, address receiver, address owner) external returns (uint256 assets);
}

/// @notice Multi-venue, flashloan-funded atomic arbitrage executor.
///
/// Borrows the route's start token from Morpho Blue or the Balancer V2 Vault (both fee free), runs a
/// list of swaps over nine venue kinds, repays the loan, pays the block builder `bidBps` of the
/// surplus as ETH to block.coinbase (token must be WETH), requires the remaining profit to be at least
/// `minProfit` and sends it to the owner.
///
/// Step kinds:
///   0 Uniswap V2 / SushiSwap   (`fee` in ppm, 3000 = 0.30%)
///   1 Uniswap V3               (exact input, paid in the pool callback)
///   2 Uniswap V4               (PoolManager unlock; flags bit2 = currency0 is native ETH)
///   3 Curve StableSwap         (flags bit0 = exchange_underlying, bit1 = uint256 indices, bit2 = native ETH)
///   4 Curve CryptoSwap         (uint256 indices; flags bit2 = use_eth variant)
///   5 Balancer V2 Vault single swap (`poolId`)
///   6 ERC-4626 vault           (zeroForOne: deposit assets, else redeem shares)
///   7 Maker LitePSM            (zeroForOne: sellGem gem -> DAI exact in, else buyGem DAI -> gem; `pool` is the PSM)
///   8 Ring V2                  (Uniswap V2 pair over Few Wrapped Tokens: wrap, swap, unwrap; tokenIn/tokenOut
///                               are the underlying tokens, `fee` in ppm, zeroForOne = tokenIn is the pair's token0 underlying)
///
/// Balancer: a route that swaps on a Balancer pool must not borrow from the Balancer Vault (the vault is
/// non-reentrant); borrow from Morpho instead.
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

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    uint256 internal constant MAX_STEPS = 64;
    uint8 internal constant FLASH_MORPHO = 0;
    uint8 internal constant FLASH_BALANCER = 1;

    uint8 internal constant FLAG_UNDERLYING = 1;
    uint8 internal constant FLAG_UINT_INDEX = 2;
    uint8 internal constant FLAG_NATIVE = 4;

    address public immutable owner;

    /// 0 = idle, 1 = flashloan requested and awaiting the lender's callback, 2 = inside the callback (route
    /// running). Each lender callback is accepted exactly once, so nothing that gets control mid-route
    /// (a V4 hook, a token) can start a second, attacker-shaped route through the lender.
    uint8 private _phase;
    /// True when the pending flashloan is from the Balancer Vault (else Morpho).
    bool private _viaBalancer;
    /// Set while we are inside PoolManager.unlock (guards unlockCallback, consumed on entry).
    bool private _inV4Unlock;
    /// The V3 pool we are currently swapping on (guards uniswapV3SwapCallback, consumed on entry).
    address private _expectedPool;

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

    /// Accepts ETH only while a route is running (WETH withdrawals, Curve and V4 ETH legs).
    receive() external payable {
        if (_phase != 2) revert BadCaller();
    }

    // ---------------------------------------------------------------------------------------------
    // Entry points
    // ---------------------------------------------------------------------------------------------

    /// @notice Runs `steps` on a flashloan of `amountIn` `token` from `flashSource` (0 = Morpho Blue,
    /// 1 = Balancer V2 Vault) and sends the profit to the owner after paying the builder bid.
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
        if (steps.length == 0 || steps.length > MAX_STEPS) revert BadRoute();
        bytes memory data = abi.encode(token, minProfit, bidBps, steps);
        _phase = 1;
        if (flashSource == FLASH_MORPHO) {
            _viaBalancer = false;
            IMorpho(MORPHO).flashLoan(token, amountIn, data);
        } else if (flashSource == FLASH_BALANCER) {
            _viaBalancer = true;
            address[] memory tokens = new address[](1);
            tokens[0] = token;
            uint256[] memory amounts = new uint256[](1);
            amounts[0] = amountIn;
            IBalancerVault(BALANCER_VAULT).flashLoan(address(this), tokens, amounts, data);
        } else {
            revert BadRoute();
        }
        _phase = 0;
    }

    /// @notice Recovers tokens (or ETH when `token` is the zero address) stuck in the contract.
    function rescue(address token, address to, uint256 amount) external {
        if (msg.sender != owner) revert NotOwner();
        if (token == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            if (!ok) revert TransferFailed();
        } else {
            _transfer(token, to, amount);
        }
    }

    // ---------------------------------------------------------------------------------------------
    // Flashloan callbacks
    // ---------------------------------------------------------------------------------------------

    /// @dev Morpho Blue flashloan callback. Morpho pulls `assets` back with transferFrom (no fee).
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _viaBalancer) revert BadCaller();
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
        if (msg.sender != BALANCER_VAULT || _phase != 1 || !_viaBalancer) revert BadCaller();
        _phase = 2;
        if (tokens.length != 1 || amounts.length != 1 || feeAmounts.length != 1) revert BadRoute();
        address token = _runAndSettle(amounts[0], feeAmounts[0], data);
        if (token != tokens[0]) revert BadRoute();
        _transfer(token, BALANCER_VAULT, amounts[0] + feeAmounts[0]);
    }

    /// Runs the route and settles everything except the repayment itself: pays the bid, sends the
    /// net profit to the owner and leaves exactly `assets + fee` in the contract for the lender.
    function _runAndSettle(uint256 assets, uint256 fee, bytes calldata data) internal returns (address token) {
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
        if (_expectedPool != address(0)) revert BadCaller(); // the pool must have called back
        amountOut = uint256(-(s.zeroForOne ? a1 : a0));
    }

    /// @dev Uniswap V3 swap callback: pays the pool what it is owed, only for the pool we called.
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        if (msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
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
        if (_inV4Unlock) revert BadCaller(); // the manager must have called back
        amountOut = abi.decode(ret, (uint256));
    }

    /// @dev PoolManager.unlock callback: swap, settle what we owe, take what we are owed.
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
        // Wrap the underlying (measured, so a wrapper that keeps back a fee is still priced correctly).
        _forceApprove(s.tokenIn, fwIn, amountIn);
        uint256 wrappedBefore = IERC20(fwIn).balanceOf(address(this));
        IFewToken(fwIn).wrap(amountIn);
        uint256 wrapped = IERC20(fwIn).balanceOf(address(this)) - wrappedBefore;
        (uint112 r0, uint112 r1,) = pair.getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = wrapped * (1_000_000 - uint256(s.fee));
        uint256 fwOutAmount = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        _transfer(fwIn, s.pool, wrapped);
        (uint256 out0, uint256 out1) = s.zeroForOne ? (uint256(0), fwOutAmount) : (fwOutAmount, uint256(0));
        pair.swap(out0, out1, address(this), "");
        uint256 outBefore = IERC20(s.tokenOut).balanceOf(address(this));
        IFewToken(fwOut).unwrap(fwOutAmount);
        amountOut = IERC20(s.tokenOut).balanceOf(address(this)) - outBefore;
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

    /// Approves `amount`, first resetting to zero for tokens (USDT) that refuse a non-zero to non-zero change.
    function _forceApprove(address token, address spender, uint256 amount) internal {
        if (_approve(token, spender, amount)) return;
        if (!_approve(token, spender, 0) || !_approve(token, spender, amount)) revert ApproveFailed();
    }
}
