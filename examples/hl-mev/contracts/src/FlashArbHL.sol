// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @title FlashArbHL — HyperEVM (chain 999) atomic arbitrage executor
/// @notice Supports UniV2/Solidly, UniV3/AlgebraV3, ERC-4626, HIP-1 system-address bridge,
///         HIP-3 CoreWriter v1 (perp orders + USD class transfer + spot send), and full
///         L1Read precompile guards (0x0807 oraclePx, 0x0808 spotPx, 0x0809 blockNum, 0x080e bbo).
///         Owner-only, strict profit guard, Solar-compiled.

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

interface ICoreWriter {
    function sendRawAction(bytes calldata data) external;
}

/// @dev L1Read precompile addresses on HyperEVM (chain 999).
address constant L1READ_ORACLE_PX  = address(0x0807);
address constant L1READ_SPOT_PX    = address(0x0808);
address constant L1READ_BLOCK_NUM  = address(0x0809);
address constant L1READ_BBO        = address(0x080e);

/// @dev CoreWriter precompile for HyperCore cross-domain actions.
address constant CORE_WRITER = 0x3333333333333333333333333333333333333333;

/// @dev Native HYPE HyperCore bridge system address.
address constant HYPE_SYSTEM_ADDR = 0x2222222222222222222222222222222222222222;

/// @dev CoreWriter v1 encoding version and action IDs.
uint8  constant CORE_WRITER_VERSION       = 1;
uint24 constant ACTION_LIMIT_ORDER        = 1; // Spot, HIP-2, native perp, HIP-3 perp (asset >= 100000), HIP-4
uint24 constant ACTION_SPOT_SEND          = 6; // HyperCore spot token transfer
uint24 constant ACTION_USD_CLASS_TRANSFER = 7; // USDC transfer between Spot <-> Perp / HIP-3 DEX margin

uint160 constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
uint160 constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

uint256 constant MAX_STEPS = 12;

struct Step {
    uint8   kind;        // 0=V2, 1=V3, 2=AlgebraV3, 3=Solidly, 4=ERC4626, 5=CoreWriter, 6=Hip1Bridge
    address pool;        // Pool address, or 0x2000...{tokenIdx} / 0x2222...2222 for kind 6
    address tokenIn;
    address tokenOut;
    bool    zeroForOne;
    uint24  fee;
    uint256 amountOverride;
    bytes   extra;       // Venue-specific payload (e.g. CoreWriter actionId + ABI params)
}

/// @notice Full L1Read precompile slippage & freshness guard (0x0807, 0x0808, 0x0809, 0x080e).
struct L1Guard {
    bool    enabled;
    uint64  maxStalenessBlocks;  // 0x0809: max allowed lag behind minExpectedL1Block
    uint64  minExpectedL1Block;  // 0x0809: baseline L1 block (0 = skip staleness check)
    uint32  spotAssetId;         // 0x0808: spot pair index (e.g. 107 for HYPE/USDC)
    uint64  minSpotRaw;          // 0x0808: revert if spotPx < minSpotRaw (0 = skip)
    uint64  maxSpotRaw;          // 0x0808: revert if spotPx > maxSpotRaw (0 = skip)
    uint32  oracleAssetId;       // 0x0807: native or HIP-3 perp asset index
    uint64  minOracleRaw;        // 0x0807: revert if oraclePx < minOracleRaw (0 = skip)
    uint64  maxOracleRaw;        // 0x0807: revert if oraclePx > maxOracleRaw (0 = skip)
    uint32  bboAssetId;          // 0x080e: spot/perp/HIP-3 asset index for BBO check
    uint64  minBboBidRaw;        // 0x080e: revert if best bid < minBboBidRaw (0 = skip)
    uint64  maxBboAskRaw;        // 0x080e: revert if best ask > maxBboAskRaw (0 = skip)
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
    error L1OracleOutOfRange(uint64 oraclePx, uint64 minPx, uint64 maxPx);
    error L1BboOutOfRange(uint64 bidPx, uint64 askPx, uint64 minBid, uint64 maxAsk);
    error BadSystemAddress(address target);
    error CoreWriterFailed();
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

    /// @notice Execute a multi-step arbitrage route with strict L1Read & profit guards.
    /// @param token The profit token (typically WHYPE or USDC).
    /// @param amountIn Starting amount (must already be in this contract).
    /// @param minProfit Minimum profit in `token` wei; reverts if unmet.
    /// @param l1Guard Optional L1Read staleness/oracle/spot/BBO guard.
    /// @param steps Ordered swap / CoreWriter / HIP-1 bridge steps.
    function execute(
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1Guard calldata l1Guard,
        Step[] calldata steps
    ) external onlyOwner nonReentrant {
        if (l1Guard.enabled) {
            _checkL1(l1Guard);
        }

        uint256 preBalance = IERC20(token).balanceOf(address(this));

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

    /// @notice Direct owner-gated CoreWriter v1 dispatch with L1Read pre-check (e.g. HIP-3 perp order + USD class transfer).
    function executeCoreWriter(
        L1Guard calldata l1Guard,
        bytes[] calldata rawActions
    ) external onlyOwner nonReentrant {
        if (l1Guard.enabled) {
            _checkL1(l1Guard);
        }
        uint256 n = rawActions.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();
        for (uint256 i = 0; i < n; i++) {
            if (rawActions[i].length < 4) revert BadStep(i);
            (bool ok,) = CORE_WRITER.call(
                abi.encodeWithSelector(ICoreWriter.sendRawAction.selector, rawActions[i])
            );
            if (!ok) revert CoreWriterFailed();
        }
    }

    // ---- L1Read precompile checks ----

    function _checkL1(L1Guard calldata g) internal view {
        // 1. L1 block freshness via 0x0809
        if (g.minExpectedL1Block > 0) {
            (bool okBlk, bytes memory dataBlk) = L1READ_BLOCK_NUM.staticcall("");
            if (!okBlk || dataBlk.length < 32) {
                revert L1Stale(0, g.maxStalenessBlocks);
            }
            uint64 l1Block = uint64(uint256(bytes32(dataBlk)));
            if (l1Block + g.maxStalenessBlocks < g.minExpectedL1Block) {
                revert L1Stale(l1Block, g.maxStalenessBlocks);
            }
        }

        // 2. Spot price guard via 0x0808
        if (g.minSpotRaw > 0 || g.maxSpotRaw > 0) {
            uint32 spotId = g.spotAssetId == 0 ? 107 : g.spotAssetId;
            (bool okSpot, bytes memory dataSpot) = L1READ_SPOT_PX.staticcall(abi.encode(spotId));
            if (!okSpot || dataSpot.length < 32) {
                revert L1PriceOutOfRange(0, g.minSpotRaw, g.maxSpotRaw);
            }
            uint64 spotPx = uint64(uint256(bytes32(dataSpot)));
            if (g.minSpotRaw > 0 && spotPx < g.minSpotRaw) {
                revert L1PriceOutOfRange(spotPx, g.minSpotRaw, g.maxSpotRaw);
            }
            if (g.maxSpotRaw > 0 && spotPx > g.maxSpotRaw) {
                revert L1PriceOutOfRange(spotPx, g.minSpotRaw, g.maxSpotRaw);
            }
        }

        // 3. Oracle price guard via 0x0807 (native perps & HIP-3 builder perps)
        if (g.minOracleRaw > 0 || g.maxOracleRaw > 0) {
            (bool okOra, bytes memory dataOra) = L1READ_ORACLE_PX.staticcall(abi.encode(g.oracleAssetId));
            if (!okOra || dataOra.length < 32) {
                revert L1OracleOutOfRange(0, g.minOracleRaw, g.maxOracleRaw);
            }
            uint64 oraclePx = uint64(uint256(bytes32(dataOra)));
            if (g.minOracleRaw > 0 && oraclePx < g.minOracleRaw) {
                revert L1OracleOutOfRange(oraclePx, g.minOracleRaw, g.maxOracleRaw);
            }
            if (g.maxOracleRaw > 0 && oraclePx > g.maxOracleRaw) {
                revert L1OracleOutOfRange(oraclePx, g.minOracleRaw, g.maxOracleRaw);
            }
        }

        // 4. BBO guard via 0x080e (best bid / best ask slippage & crossed-book check)
        if (g.minBboBidRaw > 0 || g.maxBboAskRaw > 0) {
            (bool okBbo, bytes memory dataBbo) = L1READ_BBO.staticcall(abi.encode(g.bboAssetId));
            if (!okBbo || dataBbo.length < 64) {
                revert L1BboOutOfRange(0, 0, g.minBboBidRaw, g.maxBboAskRaw);
            }
            (uint64 bidPx, uint64 askPx) = abi.decode(dataBbo, (uint64, uint64));
            if (bidPx == 0 || askPx == 0 || bidPx > askPx) {
                revert L1BboOutOfRange(bidPx, askPx, g.minBboBidRaw, g.maxBboAskRaw);
            }
            if (g.minBboBidRaw > 0 && bidPx < g.minBboBidRaw) {
                revert L1BboOutOfRange(bidPx, askPx, g.minBboBidRaw, g.maxBboAskRaw);
            }
            if (g.maxBboAskRaw > 0 && askPx > g.maxBboAskRaw) {
                revert L1BboOutOfRange(bidPx, askPx, g.minBboBidRaw, g.maxBboAskRaw);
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
        if (s.kind == 5) return _swapCoreWriter(s, amountIn, idx);
        if (s.kind == 6) return _swapHip1Bridge(s, amountIn);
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
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne
            ? (uint256(r0), uint256(r1))
            : (uint256(r1), uint256(r0));
        uint256 fee = uint256(s.fee);
        uint256 netIn = amountIn * (1_000_000 - fee) / 1_000_000;
        bool isStable = s.extra.length > 0 && uint8(s.extra[0]) == 1;
        if (isStable) {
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
        uint256 xy = x * y / 1e18;
        uint256 k = xy * (x * x / 1e18 + y * y / 1e18) / 1e18;
        uint256 xNew = x + dx;
        uint256 dy = y * dx / (x + dx);
        for (uint256 i = 0; i < 8; i++) {
            uint256 yNew = y - dy;
            uint256 xyNew = xNew * yNew / 1e18;
            uint256 kNew = xyNew * (xNew * xNew / 1e18 + yNew * yNew / 1e18) / 1e18;
            if (kNew >= k) {
                if (kNew == k) break;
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
            _approve(s.tokenIn, s.pool, amountIn);
            amountOut = IERC4626(s.pool).deposit(amountIn, address(this));
        } else {
            amountOut = IERC4626(s.pool).redeem(amountIn, address(this), address(this));
        }
    }

    // ---- kind 5: CoreWriter v1 (HyperCore Spot / HIP-3 Perp Order / USD Class Transfer) ----

    function _swapCoreWriter(Step calldata s, uint256 amountIn, uint256 idx) internal returns (uint256) {
        if (s.extra.length == 0) revert BadStep(idx);
        uint8 actionId = uint8(s.extra[0]);

        bytes memory rawAction;
        if (actionId == uint8(ACTION_LIMIT_ORDER)) {
            // s.extra[1:] is ABI-encoded (uint32 asset, bool isBuy, uint64 limitPx, uint64 sz, bool reduceOnly, uint8 tif, uint128 cloid)
            // Supports native spot, HIP-2, native perp, HIP-3 builder perp (asset >= 100000), and HIP-4 outcomes.
            if (s.extra.length < 1 + 7 * 32) revert BadStep(idx);
            rawAction = abi.encodePacked(CORE_WRITER_VERSION, ACTION_LIMIT_ORDER, s.extra[1:]);
        } else if (actionId == uint8(ACTION_SPOT_SEND)) {
            // s.extra[1:] is ABI-encoded (address destination, uint64 tokenIndex, uint64 coreWei)
            if (s.extra.length < 1 + 3 * 32) revert BadStep(idx);
            rawAction = abi.encodePacked(CORE_WRITER_VERSION, ACTION_SPOT_SEND, s.extra[1:]);
        } else if (actionId == uint8(ACTION_USD_CLASS_TRANSFER)) {
            // s.extra[1:] is ABI-encoded (uint64 ntl, bool toPerp) for Spot <-> Perp / HIP-3 DEX margin
            if (s.extra.length < 1 + 2 * 32) revert BadStep(idx);
            rawAction = abi.encodePacked(CORE_WRITER_VERSION, ACTION_USD_CLASS_TRANSFER, s.extra[1:]);
        } else {
            revert BadStep(idx);
        }

        (bool ok,) = CORE_WRITER.call(
            abi.encodeWithSelector(ICoreWriter.sendRawAction.selector, rawAction)
        );
        if (!ok) revert CoreWriterFailed();
        return amountIn;
    }

    // ---- kind 6: HIP-1 ERC-20 -> HyperCore System Address Bridge (0x2000...{tokenIndex}) ----

    function _swapHip1Bridge(Step calldata s, uint256 amountIn) internal returns (uint256) {
        address sysAddr = s.pool;
        if (!_isValidSystemAddress(sysAddr)) revert BadSystemAddress(sysAddr);
        _transfer(s.tokenIn, sysAddr, amountIn);
        return amountIn;
    }

    function _isValidSystemAddress(address target) internal pure returns (bool) {
        if (target == HYPE_SYSTEM_ADDR) return true;
        uint160 raw = uint160(target);
        // Must be 0x20 followed by 15 zero bytes and 4-byte tokenIndex
        uint160 prefix = raw >> 152;
        uint160 middle = (raw >> 32) & ((uint160(1) << 120) - 1);
        return prefix == 0x20 && middle == 0;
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
