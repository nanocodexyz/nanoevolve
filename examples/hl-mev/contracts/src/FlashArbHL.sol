// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @title FlashArbHL — HyperEVM (chain 999) atomic arbitrage executor with multi-source FlashLoans
/// @notice Supports Morpho Blue (0 bps), HyperLend Aave V3 (4 bps), UniV3/AlgebraV3 callback flash swaps (0 bps),
///         UniV2 callback flash swaps (0 bps), and self-funded execution across UniV2/Solidly, UniV3/AlgebraV3,
///         ERC-4626, HIP-1 bridge, HIP-3 CoreWriter v1, and full L1Read precompile guards (0x0807-0x080e).
///         Owner-only, strict profit guard, Solar-compiled.

interface IERC20 {
    function balanceOf(address who) external view returns (uint256);
}

interface IWHYPE {
    function deposit() external payable;
    function withdraw(uint256 amount) external;
}

interface ILadderPool {
    function swapExactIn(address token, uint256 amount, uint256 minimum, address to, uint256 deadline) external;
}

interface IWooPP {
    function swap(address tokenIn, address tokenOut, uint256 amount, uint256 minimum, address to, address rebateTo) external;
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

interface IMorphoBlue {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IHyperLendPool {
    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16 referralCode
    ) external;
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

/// @dev Verified HyperEVM (chain 999) flash-loan lender addresses.
address constant MORPHO_BLUE    = 0x68e37dE8d93d3496ae143F2E900490f6280C57cD;
address constant HYPERLEND_POOL = 0x00A89d7a5A02160f20150EbEA7a2b5E4879A1A8b;

/// @dev Flash-loan source identifiers.
uint8 constant FLASH_SELF        = 0;
uint8 constant FLASH_MORPHO      = 1;
uint8 constant FLASH_HYPERLEND   = 2;
uint8 constant FLASH_CALLBACK_V3 = 3;
uint8 constant FLASH_CALLBACK_V2 = 4;

/// @dev CoreWriter v1 encoding version and action IDs.
uint8  constant CORE_WRITER_VERSION       = 1;
uint24 constant ACTION_LIMIT_ORDER        = 1;
uint24 constant ACTION_SPOT_SEND          = 6;
uint24 constant ACTION_USD_CLASS_TRANSFER = 7;

uint160 constant MIN_SQRT_RATIO_PLUS_ONE  = 4295128740;
uint160 constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

uint256 constant MAX_STEPS = 12;

struct Step {
    uint8   kind;        // 0=V2, 1=V3, 2=AlgebraV3, 3=Solidly, 4=ERC4626, 5=CoreWriter, 6=Hip1Bridge, 7=Quoted, 8=WooPP
    address pool;
    address tokenIn;
    address tokenOut;
    bool    zeroForOne;
    uint24  fee;
    uint256 amountOverride;
    bytes   extra;
}

struct L1Guard {
    bool    enabled;
    uint64  maxStalenessBlocks;
    uint64  minExpectedL1Block;
    uint32  spotAssetId;
    uint64  minSpotRaw;
    uint64  maxSpotRaw;
    uint32  oracleAssetId;
    uint64  minOracleRaw;
    uint64  maxOracleRaw;
    uint32  bboAssetId;
    uint64  minBboBidRaw;
    uint64  maxBboAskRaw;
}

contract FlashArbHL {
    address public immutable owner;
    address public constant WHYPE = 0x5555555555555555555555555555555555555555;

    uint256 private _locked;
    address private _expectedPool;
    address private _expectedFlashLender;
    uint8   private _flashMode;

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
    error UnknownFlashSource(uint8 source);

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

    // ---- Main entry points ----

    /// @notice Execute a self-funded multi-step arbitrage route (backwards-compatible).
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
        _runStepsMem(steps, amountIn);
        uint256 postBalance = IERC20(token).balanceOf(address(this));
        if (postBalance < preBalance + minProfit) {
            revert InsufficientProfit(postBalance, preBalance + minProfit);
        }
    }

    /// @notice Execute a flash-loan-funded arbitrage route with zero upfront token balance.
    /// @param flashSource 0=SelfFunded, 1=MorphoBlue (0 bps), 2=HyperLend (4 bps), 3=CallbackV3 (0 bps), 4=CallbackV2 (0 bps).
    /// @param flashLender Lender address override (address(0) uses verified mainnet default for source 1/2).
    function executeFlash(
        uint8 flashSource,
        address flashLender,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        L1Guard calldata l1Guard,
        Step[] calldata steps
    ) external onlyOwner nonReentrant {
        if (l1Guard.enabled) {
            _checkL1(l1Guard);
        }
        uint256 n = steps.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();

        uint256 preBalance = IERC20(token).balanceOf(address(this));

        if (flashSource == FLASH_SELF) {
            _runStepsMem(steps, amountIn);
        } else if (flashSource == FLASH_MORPHO) {
            address lender = flashLender == address(0) ? MORPHO_BLUE : flashLender;
            _expectedFlashLender = lender;
            IMorphoBlue(lender).flashLoan(token, amountIn, abi.encode(token, steps));
            if (_expectedFlashLender != address(0)) revert BadCaller();
        } else if (flashSource == FLASH_HYPERLEND) {
            address lender = flashLender == address(0) ? HYPERLEND_POOL : flashLender;
            _expectedFlashLender = lender;
            IHyperLendPool(lender).flashLoanSimple(address(this), token, amountIn, abi.encode(steps), 0);
            if (_expectedFlashLender != address(0)) revert BadCaller();
        } else if (flashSource == FLASH_CALLBACK_V3) {
            _executeCallbackV3(steps, amountIn);
        } else if (flashSource == FLASH_CALLBACK_V2) {
            _executeCallbackV2(steps, amountIn);
        } else {
            revert UnknownFlashSource(flashSource);
        }

        uint256 postBalance = IERC20(token).balanceOf(address(this));
        if (postBalance < preBalance + minProfit) {
            revert InsufficientProfit(postBalance, preBalance + minProfit);
        }
    }

    function _sliceTail(Step[] calldata steps) internal pure returns (Step[] memory tail) {
        uint256 m = steps.length - 1;
        tail = new Step[](m);
        for (uint256 i = 0; i < m; i++) {
            tail[i] = steps[i + 1];
        }
    }

    function _executeCallbackV3(Step[] calldata steps, uint256 amountIn) internal {
        if (steps.length < 2) revert BadRoute();
        Step calldata s0 = steps[0];
        if (s0.kind != 1 && s0.kind != 2) revert BadRoute();
        Step[] memory tail = _sliceTail(steps);
        _expectedPool = s0.pool;
        _flashMode = 1;
        IUniswapV3Pool(s0.pool).swap(
            address(this),
            s0.zeroForOne,
            int256(amountIn),
            s0.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(s0.tokenIn, tail)
        );
        if (_expectedPool != address(0) || _flashMode != 0) revert BadCaller();
    }

    function _executeCallbackV2(Step[] calldata steps, uint256 amountIn) internal {
        if (steps.length < 2) revert BadRoute();
        Step calldata s0 = steps[0];
        if (s0.kind != 0 && s0.kind != 3) revert BadRoute();
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s0.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s0.zeroForOne
            ? (uint256(r0), uint256(r1))
            : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = amountIn * (1_000_000 - uint256(s0.fee));
        uint256 amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        (uint256 out0, uint256 out1) = s0.zeroForOne
            ? (uint256(0), amountOut)
            : (amountOut, uint256(0));
        Step[] memory tail = _sliceTail(steps);
        _expectedPool = s0.pool;
        _flashMode = 1;
        IUniswapV2Pair(s0.pool).swap(out0, out1, address(this), abi.encode(s0.tokenIn, amountIn, tail));
        if (_expectedPool != address(0) || _flashMode != 0) revert BadCaller();
    }

    // ---- Flash-loan callbacks ----

    /// @notice Morpho Blue flashLoan callback (0 bps fee).
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != _expectedFlashLender || msg.sender == address(0)) revert BadCaller();
        _expectedFlashLender = address(0);
        (address token, Step[] memory steps) = abi.decode(data, (address, Step[]));
        _runStepsMem(steps, assets);
        _approve(token, msg.sender, assets);
    }

    /// @notice HyperLend (Aave V3) flashLoanSimple callback (4 bps fee).
    function executeOperation(
        address asset,
        uint256 amount,
        uint256 premium,
        address initiator,
        bytes calldata params
    ) external returns (bool) {
        if (msg.sender != _expectedFlashLender || msg.sender == address(0) || initiator != address(this)) {
            revert BadCaller();
        }
        _expectedFlashLender = address(0);
        Step[] memory steps = abi.decode(params, (Step[]));
        _runStepsMem(steps, amount);
        _approve(asset, msg.sender, amount + premium);
        return true;
    }

    function _handleV2Callback(address sender, uint256 amount0, uint256 amount1, bytes calldata data) internal {
        if (msg.sender != _expectedPool || msg.sender == address(0) || sender != address(this) || _flashMode != 1) {
            revert BadCaller();
        }
        _expectedPool = address(0);
        _flashMode = 0;
        (address tokenIn, uint256 owed, Step[] memory tail) = abi.decode(data, (address, uint256, Step[]));
        uint256 received = amount0 > 0 ? amount0 : amount1;
        _runStepsMem(tail, received);
        _transfer(tokenIn, msg.sender, owed);
    }

    /// @notice UniV2 flash-swap callback (0 bps extra fee).
    function uniswapV2Call(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external {
        _handleV2Callback(sender, amount0, amount1, data);
    }

    /// @notice HyperSwap V2 flash-swap callback.
    function hyperswapV2Call(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external {
        _handleV2Callback(sender, amount0, amount1, data);
    }

    /// @notice PancakeV2-fork flash-swap callback.
    function pancakeCall(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external {
        _handleV2Callback(sender, amount0, amount1, data);
    }

    /// @notice Solidly / KittenSwap V2 volatile flash-swap callback (verified live on chain 999).
    function hook(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external {
        _handleV2Callback(sender, amount0, amount1, data);
    }

    /// @notice Generic Solidly flash-swap callback.
    function solidlyCall(address sender, uint256 amount0, uint256 amount1, bytes calldata data) external {
        _handleV2Callback(sender, amount0, amount1, data);
    }

    /// @notice Direct owner-gated CoreWriter v1 dispatch with L1Read pre-check.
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

    function _runStepsMem(Step[] memory steps, uint256 amountIn) internal returns (uint256 carry) {
        uint256 n = steps.length;
        if (n == 0 || n > MAX_STEPS) revert BadRoute();
        carry = amountIn;
        for (uint256 i = 0; i < n; i++) {
            carry = _swapMem(steps[i], carry, i);
        }
    }

    function _swapMem(Step memory s, uint256 amountIn, uint256 idx) internal returns (uint256) {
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
        if (s.kind == 7 || s.kind == 8) return _swapQuoted(s, amountIn, idx);
        revert UnknownKind(s.kind);
    }

    // ---- kinds 7 & 8: on-chain oracle quotes ----
    function _swapQuoted(Step memory s, uint256 amount, uint256 idx) internal returns (uint256 received) {
        if (s.tokenIn == s.tokenOut || amount == 0) revert BadStep(idx);
        uint256 beforeBalance = IERC20(s.tokenOut).balanceOf(address(this));
        if (s.kind == 7) {
            address quote;
            if (s.pool == 0xeD2EF1b02f2d82D238d6AF17e6404A4977b0feFA) {
                quote = address(bytes20(hex"b88339cb7199b77e23db6e890353e22632ba630f"));
            } else if (s.pool == 0xB9fA3BdfA88dA2dC78C20ca03472E043992C6671) {
                quote = address(bytes20(hex"b8ce59fc3717ada4c02eadf9682a9e934f625ebb"));
            } else revert BadStep(idx);
            if (!((s.tokenIn == WHYPE && s.tokenOut == quote) || (s.tokenIn == quote && s.tokenOut == WHYPE))) {
                revert BadStep(idx);
            }
            _approve(s.tokenIn, s.pool, amount);
            ILadderPool(s.pool).swapExactIn(s.tokenIn, amount, 1, address(this), block.timestamp);
            _approve(s.tokenIn, s.pool, 0);
        } else {
            if (s.pool != 0x5520385bFcf07Ec87C4c53A7d8d65595Dff69FA4) revert BadStep(idx);
            _transfer(s.tokenIn, s.pool, amount);
            IWooPP(s.pool).swap(s.tokenIn, s.tokenOut, amount, 1, address(this), address(0));
        }
        received = IERC20(s.tokenOut).balanceOf(address(this)) - beforeBalance;
        if (received == 0) revert BadStep(idx);
    }

    // ---- kind 0: Uniswap V2 / HyperSwap V2 ----

    function _swapV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne
            ? (uint256(r0), uint256(r1))
            : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = amountIn * (1_000_000 - uint256(s.fee));
        amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        _transfer(s.tokenIn, s.pool, amountIn);
        (uint256 out0, uint256 out1) = s.zeroForOne
            ? (uint256(0), amountOut)
            : (amountOut, uint256(0));
        IUniswapV2Pair(s.pool).swap(out0, out1, address(this), "");
    }

    // ---- kind 1 & 2: Uniswap V3 / AlgebraV3 (normal & callback flash-swap) ----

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

    function _swapAlgebra(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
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

    function _handleV3Callback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) internal {
        if (msg.sender != _expectedPool || msg.sender == address(0)) revert BadCaller();
        uint8 mode = _flashMode;
        _expectedPool = address(0);
        _flashMode = 0;
        uint256 owed = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        if (mode == 1) {
            (address tokenIn, Step[] memory tail) = abi.decode(data, (address, Step[]));
            uint256 received = uint256(-(amount0Delta < 0 ? amount0Delta : amount1Delta));
            _runStepsMem(tail, received);
            _transfer(tokenIn, msg.sender, owed);
        } else {
            address tokenIn = abi.decode(data, (address));
            _transfer(tokenIn, msg.sender, owed);
        }
    }

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function hyperswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    /// @notice Laminar V3 swap callback (verified live on chain 999 factory 0x40059a6f...).
    function laminarV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    /// @notice Ramses / CL-fork V2 & V3 swap callbacks.
    function ramsesV2SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function ramsesV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    /// @notice Hybra / KittenSwap / ProjectX / Gliquid / Nest V3 swap callbacks.
    function hybraV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function kittenswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function prjxV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function gliquidSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function nestV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    function swapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _handleV3Callback(amount0Delta, amount1Delta, data);
    }

    // ---- kind 3: Solidly ----

    function _swapSolidly(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne
            ? (uint256(r0), uint256(r1))
            : (uint256(r1), uint256(r0));
        uint256 netIn = amountIn * (1_000_000 - uint256(s.fee)) / 1_000_000;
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

    function _swap4626(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (s.zeroForOne) {
            _approve(s.tokenIn, s.pool, amountIn);
            amountOut = IERC4626(s.pool).deposit(amountIn, address(this));
        } else {
            amountOut = IERC4626(s.pool).redeem(amountIn, address(this), address(this));
        }
    }

    // ---- kind 5: CoreWriter v1 ----

    function _swapCoreWriter(Step memory s, uint256 amountIn, uint256 idx) internal returns (uint256) {
        if (s.extra.length == 0) revert BadStep(idx);
        uint8 actionId = uint8(s.extra[0]);
        uint256 payloadLen = s.extra.length - 1;
        bytes memory payload = new bytes(payloadLen);
        for (uint256 k = 0; k < payloadLen; k++) {
            payload[k] = s.extra[k + 1];
        }

        bytes memory rawAction;
        if (actionId == uint8(ACTION_LIMIT_ORDER)) {
            if (payloadLen < 7 * 32) revert BadStep(idx);
            rawAction = abi.encodePacked(CORE_WRITER_VERSION, ACTION_LIMIT_ORDER, payload);
        } else if (actionId == uint8(ACTION_SPOT_SEND)) {
            if (payloadLen < 3 * 32) revert BadStep(idx);
            rawAction = abi.encodePacked(CORE_WRITER_VERSION, ACTION_SPOT_SEND, payload);
        } else if (actionId == uint8(ACTION_USD_CLASS_TRANSFER)) {
            if (payloadLen < 2 * 32) revert BadStep(idx);
            rawAction = abi.encodePacked(CORE_WRITER_VERSION, ACTION_USD_CLASS_TRANSFER, payload);
        } else {
            revert BadStep(idx);
        }

        (bool ok,) = CORE_WRITER.call(
            abi.encodeWithSelector(ICoreWriter.sendRawAction.selector, rawAction)
        );
        if (!ok) revert CoreWriterFailed();
        return amountIn;
    }

    // ---- kind 6: HIP-1 Bridge ----

    function _swapHip1Bridge(Step memory s, uint256 amountIn) internal returns (uint256) {
        address sysAddr = s.pool;
        if (!_isValidSystemAddress(sysAddr)) revert BadSystemAddress(sysAddr);
        _transfer(s.tokenIn, sysAddr, amountIn);
        return amountIn;
    }

    function _isValidSystemAddress(address target) internal pure returns (bool) {
        if (target == HYPE_SYSTEM_ADDR) return true;
        uint160 raw = uint160(target);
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
