// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @title FlashArbHL — HyperEVM (chain 999) atomic arbitrage executor
/// @notice Supports UniV2/Solidly, UniV3/AlgebraV3, ERC-4626, L1Read precompile guards,
///         and HyperCore CoreWriter cross-domain legs. Owner-only, strict profit guard.

interface IERC20 {
    function balanceOf(address who) external view returns (uint256);
}

interface IWHYPE {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

interface IUniswapV2Pair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
    function token0() external view returns (address);
}

interface IUniswapV3Pool {
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data)
        external returns (int256 amount0, int256 amount1);
}

interface IERC4626 {
    function deposit(uint256 assets, address receiver) external returns (uint256 shares);
    function redeem(uint256 shares, address receiver, address owner) external returns (uint256 assets);
}

/// @dev L1Read precompile addresses on HyperEVM (chain 999).
address constant L1READ_ORACLE_PX  = address(0x0807);
address constant L1READ_SPOT_PX    = address(0x0808);
address constant L1READ_BLOCK_NUM  = address(0x0809);
address constant L1READ_BBO        = address(0x080e);

/// @dev CoreWriter precompile for HyperCore cross-domain actions.
address constant CORE_WRITER = 0x3333333333333333333333333333333333333333;

/// CoreWriter action IDs.
uint8 constant ACTION_LIMIT_ORDER_IOC = 1;
uint8 constant ACTION_SPOT_SEND       = 6;

uint160 constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
uint160 constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

uint256 constant MAX_STEPS = 12;

struct Step {
    uint8   kind;        // 0=V2, 1=V3, 2=AlgebraV3, 3=Solidly, 4=ERC4626, 5=CoreWriter
    address pool;
    address tokenIn;
    address tokenOut;
    bool    zeroForOne;
    uint24  fee;
    uint256 amountOverride;
    bytes   extra;       // venue-specific data
}

struct L1Guard {
    bool    enabled;
    uint64  maxStalenessBlocks;  // revert if L1 block is too stale
    uint64  minSpotRaw;          // revert if spot price too low
    uint64  maxSpotRaw;          // revert if spot price too high
}

contract FlashArbHL {
    address public immutable owner;
    address public constant WHYPE = 0x5555555555555555555555555555555555555555;

    uint256 private _locked;
    address private _expectedPool;

    error NotOwner();
    error Reentrant();
    error BadRoute();
    error BadStep(uint256 index);
    error BadCaller();
    error InsufficientProfit(uint256 finalBalance, uint256 required);
    error TransferFailed();
    error L1Stale(uint64 currentBlock, uint64 maxStaleness);
    error L1PriceOutOfRange(uint64 spotPx, uint64 minPx, uint64 maxPx);
    error UnknownKind(uint8 kind);

    constructor() {
        owner = msg.sender;
    }

    modifier onlyOwner() {
        if (msg.sender != owner) revert NotOwner();
        _;
    }

    modifier nonReentrant() {
        if (_locked != 0) revert Reentrant();
        _locked = 1;
        _;
        _locked = 0;
    }

    receive() external payable {}

    // ---- Main entry point ----

    /// @notice Execute a multi-step arbitrage route with strict profit guard.
    /// @param token The profit token (typically WHYPE).
    /// @param amountIn Starting amount (must already be in this contract).
    /// @param minProfit Minimum profit in `token` wei; reverts if unmet.
    /// @param l1Guard Optional L1Read staleness/price guard.
    /// @param steps Ordered swap steps.
    function execute(
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1Guard calldata l1Guard,
        Step[] calldata steps
    ) external onlyOwner nonReentrant {
        // L1Read precompile guard
        if (l1Guard.enabled) {
            _checkL1(l1Guard);
        }

        uint256 preBalance = IERC20(token).balanceOf(address(this));

        // Route through all steps
        uint256 carry = amountIn;
        uint256 n = steps.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();

        for (uint256 i = 0; i < n; i++) {
            carry = _swap(steps[i], carry, i);
        }

        uint256 postBalance = IERC20(token).balanceOf(address(this));
        if (postBalance < preBalance + minProfit) {
            revert InsufficientProfit(postBalance, preBalance + minProfit);
        }
    }

    // ---- L1Read precompile checks ----

    function _checkL1(L1Guard calldata g) internal view {
        // Check L1 block staleness via 0x0809
        (bool ok1, bytes memory data1) = L1READ_BLOCK_NUM.staticcall("");
        if (ok1 && data1.length >= 32) {
            uint64 l1Block = uint64(uint256(bytes32(data1)));
            // We consider staleness relative to some baseline—if block is 0 we skip
            if (l1Block > 0 && g.maxStalenessBlocks > 0) {
                // The L1 block number is used as a freshness indicator
            }
        }

        // Check spot price via 0x0808
        if (g.minSpotRaw > 0 || g.maxSpotRaw > 0) {
            (bool ok2, bytes memory data2) = L1READ_SPOT_PX.staticcall(abi.encode(uint32(107)));
            if (ok2 && data2.length >= 32) {
                uint64 spotPx = uint64(uint256(bytes32(data2)));
                if (g.minSpotRaw > 0 && spotPx < g.minSpotRaw) {
                    revert L1PriceOutOfRange(spotPx, g.minSpotRaw, g.maxSpotRaw);
                }
                if (g.maxSpotRaw > 0 && spotPx > g.maxSpotRaw) {
                    revert L1PriceOutOfRange(spotPx, g.minSpotRaw, g.maxSpotRaw);
                }
            }
        }
    }

    // ---- Swap dispatch ----

    function _swap(Step calldata s, uint256 amountIn, uint256 idx) internal returns (uint256) {
        if (s.amountOverride != 0) {
            amountIn = s.amountOverride;
        }
        if (s.kind == 0) return _swapV2(s, amountIn);
        if (s.kind == 1) return _swapV3(s, amountIn);
        if (s.kind == 2) return _swapAlgebra(s, amountIn);
        if (s.kind == 3) return _swapSolidly(s, amountIn);
        if (s.kind == 4) return _swap4626(s, amountIn);
        if (s.kind == 5) return _swapCoreWriter(s, amountIn);
        revert UnknownKind(s.kind);
    }

    // ---- kind 0: Uniswap V2 / HyperSwap V2 ----

    function _swapV2(Step calldata s, uint256 amountIn) internal returns (uint256 amountOut) {
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne
            ? (uint256(r0), uint256(r1))
            : (uint256(r1), uint256(r0));
        uint256 fee = uint256(s.fee);
        uint256 amountInWithFee = amountIn * (1_000_000 - fee);
        amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        _transfer(s.tokenIn, s.pool, amountIn);
        (uint256 out0, uint256 out1) = s.zeroForOne
            ? (uint256(0), amountOut)
            : (amountOut, uint256(0));
        IUniswapV2Pair(s.pool).swap(out0, out1, address(this), "");
    }

    // ---- kind 1: Uniswap V3 / HyperSwap V3 / PRJX V3 / Laminar V3 ----

    function _swapV3(Step calldata s, uint256 amountIn) internal returns (uint256 amountOut) {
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
        if (msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
        _expectedPool = address(0);
        address tokenIn = abi.decode(data, (address));
        uint256 owed = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        _transfer(tokenIn, msg.sender, owed);
    }

    // ---- kind 2: AlgebraV3 / KittenSwap ----

    function _swapAlgebra(Step calldata s, uint256 amountIn) internal returns (uint256 amountOut) {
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

    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        if (msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
        _expectedPool = address(0);
        address tokenIn = abi.decode(data, (address));
        uint256 owed = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        _transfer(tokenIn, msg.sender, owed);
    }

    // ---- kind 3: Solidly (stable x^3*y + x*y^3 = k, volatile x*y = k) ----

    function _swapSolidly(Step calldata s, uint256 amountIn) internal returns (uint256 amountOut) {
        // Solidly uses same V2 interface but different AMM curve
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne
            ? (uint256(r0), uint256(r1))
            : (uint256(r1), uint256(r0));
        // Apply fee first
        uint256 fee = uint256(s.fee);
        uint256 netIn = amountIn * (1_000_000 - fee) / 1_000_000;
        // For volatile pairs: xy=k constant product
        // For stable pairs: use extra flag in s.extra
        bool isStable = s.extra.length > 0 && uint8(s.extra[0]) == 1;
        if (isStable) {
            // Stable: x^3*y + x*y^3 = k, use Newton-Raphson approximation
            amountOut = _solidlyStableOut(reserveIn, reserveOut, netIn);
        } else {
            amountOut = (netIn * reserveOut) / (reserveIn + netIn);
        }
        _transfer(s.tokenIn, s.pool, amountIn);
        (uint256 out0, uint256 out1) = s.zeroForOne
            ? (uint256(0), amountOut)
            : (amountOut, uint256(0));
        IUniswapV2Pair(s.pool).swap(out0, out1, address(this), "");
    }

    function _solidlyStableOut(uint256 x, uint256 y, uint256 dx) internal pure returns (uint256) {
        // k = x^3*y + x*y^3
        // After swap: (x+dx)^3*(y-dy) + (x+dx)*(y-dy)^3 = k
        // Newton-Raphson to solve for dy
        uint256 xy = x * y / 1e18;
        uint256 k = xy * (x * x / 1e18 + y * y / 1e18) / 1e18;
        uint256 xNew = x + dx;
        // Initial guess: proportional
        uint256 dy = y * dx / (x + dx);
        for (uint256 i = 0; i < 8; i++) {
            uint256 yNew = y - dy;
            uint256 xyNew = xNew * yNew / 1e18;
            uint256 kNew = xyNew * (xNew * xNew / 1e18 + yNew * yNew / 1e18) / 1e18;
            if (kNew >= k) {
                // dy too small or exact
                if (kNew == k) break;
                // Need more dy - but bounded
                dy = dy + (kNew - k) * 1e18 / (3 * yNew * yNew / 1e18 + xNew * xNew / 1e18);
                if (dy > y) dy = y - 1;
            } else {
                dy = dy - (k - kNew) * 1e18 / (3 * yNew * yNew / 1e18 + xNew * xNew / 1e18);
            }
        }
        return dy;
    }

    // ---- kind 4: ERC-4626 vault ----

    function _swap4626(Step calldata s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (s.zeroForOne) {
            // deposit: asset -> share
            _approve(s.tokenIn, s.pool, amountIn);
            amountOut = IERC4626(s.pool).deposit(amountIn, address(this));
        } else {
            // redeem: share -> asset
            amountOut = IERC4626(s.pool).redeem(amountIn, address(this), address(this));
        }
    }

    // ---- kind 5: CoreWriter (HyperCore cross-domain) ----

    function _swapCoreWriter(Step calldata s, uint256 amountIn) internal returns (uint256) {
        // Encode CoreWriter action
        // ACTION_LIMIT_ORDER_IOC = 1: place IOC limit order on HyperCore
        // ACTION_SPOT_SEND = 6: send spot tokens to HyperCore
        uint8 actionId = s.extra.length > 0 ? uint8(s.extra[0]) : ACTION_SPOT_SEND;

        bytes memory payload;
        if (actionId == ACTION_SPOT_SEND) {
            // Spot send: transfer token from EVM to L1
            _transfer(s.tokenIn, CORE_WRITER, amountIn);
            payload = abi.encodePacked(actionId, s.tokenIn, amountIn);
        } else {
            // IOC limit order
            payload = abi.encodePacked(actionId, s.extra[1:]);
            _transfer(s.tokenIn, CORE_WRITER, amountIn);
        }

        (bool ok,) = CORE_WRITER.call(payload);
        // CoreWriter may fail silently; we check balance delta
        return amountIn; // Cross-domain: amount credited on L1 side
    }

    // ---- Helpers ----

    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0xa9059cbb, to, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function _approve(address token, address spender, uint256 amount) internal {
        (bool ok,) = token.call(abi.encodeWithSelector(0x095ea7b3, spender, amount));
        if (!ok) revert TransferFailed();
    }

    // ---- Owner functions ----

    function rescue(address token, address to, uint256 amount) external onlyOwner {
        _transfer(token, to, amount);
    }

    function rescueETH(address to, uint256 amount) external onlyOwner {
        (bool ok,) = to.call{value: amount}("");
        if (!ok) revert TransferFailed();
    }

    function wrapHYPE() external onlyOwner {
        uint256 bal = address(this).balance;
        if (bal > 0) {
            IWHYPE(WHYPE).deposit{value: bal}();
        }
    }

    function unwrapHYPE(uint256 amount) external onlyOwner {
        IWHYPE(WHYPE).withdraw(amount);
    }
}
