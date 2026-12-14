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

interface IBalancerV3Vault {
    struct VaultSwapParams {
        uint8 kind; // 0 = EXACT_IN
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

/// @notice Multi-venue, flashloan-funded atomic arbitrage executor (V2, EIP-1153 transient storage).
///
/// Flash sources (uint8 flashKind):
///   0 Morpho Blue
///   1 Balancer V2 Vault
///   2 Uniswap V4 PoolManager (unlock -> take -> route -> settle; taps native ETH when WETH > PM WETH)
///   3 Auto (Morpho -> Balancer V3 -> Balancer V2 if no B2 step -> UniV4)
///   4 Balancer V3 Vault (0-bps unlock -> sendTo -> route -> transfer + settle)
///
/// Step kinds (uint8 kind):
///   0  Uniswap V2 / SushiSwap   (fee in ppm, 3000 = 0.30%)
///   1  Uniswap V3 / PancakeV3   (exact input via uniswapV3SwapCallback / pancakeV3SwapCallback)
///   2  Uniswap V4               (PoolManager unlock; supports multi-hop flash accounting via bit2 0x04 + hookData)
///   3  Curve StableSwap         (flags bit0 = underlying, bit1 = uint256 indices, bit2 = native ETH)
///   4  Curve CryptoSwap         (uint256 indices; bit1/bit2 = use_eth variant)
///   5  Balancer V2 Vault        (single swap via poolId)
///   6  ERC-4626 vault           (zeroForOne: deposit assets, else redeem shares)
///   7  Maker LitePSM            (zeroForOne: sellGem exact in, else buyGem)
///   8  Ring V2                  (Uniswap V2 pair over Few Wrapped Tokens: wrap, swap, unwrap)
///   9  Fluid DexT1              (swapInWithCallback -> dexCallback paying Fluid Liquidity Layer)
///   10 Ekubo Core               (lock -> locked_6416899205 -> swap -> pay + withdraw; poolId = PoolConfig)
///   11 Balancer V3 Vault        (unlock -> swap -> transfer + settle + sendTo; pool = B3 pool address)
///   12 Maverick V2              (swap -> maverickV2SwapCallback; pool = MavV2 pool address)
///
/// Step flags bitmask (uint8 flags):
///   bit0 (0x01) = zeroForOne (or Curve StableSwap exchange_underlying)
///   bit1 (0x02) = FLAG_NATIVE (or Curve StableSwap uint256 indices)
///   bit2 (0x04) = UniV4 batch-continue inside active PoolManager.unlock (legacy FLAG_NATIVE fallback supported)
///   bit3 (0x08) = Split-leg start/continue (execute step with explicit amountOverride and accumulate output)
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
    address internal constant BALANCER_V3_VAULT = 0xbA1333333333a1BA1108E8412f11850A5C319bA9;
    address internal constant POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address internal constant FLUID_LIQUIDITY = 0x52Aa899454998Be5b000Ad077a46Bbe360F4e497;
    address internal constant FLUID_NATIVE = 0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE;
    address internal constant EKUBO_CORE = 0x00000000000014aA86C5d3c41765bb24e11bd701;

    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;
    uint96 internal constant EKUBO_MIN_SQRT_RATIO = 4611797791050542631;
    uint96 internal constant EKUBO_MAX_SQRT_RATIO = 79227682466138141934206691491;

    uint256 internal constant MAX_STEPS = 256;
    uint8 internal constant FLASH_MORPHO = 0;
    uint8 internal constant FLASH_BALANCER = 1;
    uint8 internal constant FLASH_UNIV4 = 2;
    uint8 internal constant FLASH_AUTO = 3;
    uint8 internal constant FLASH_BALANCER_V3 = 4;

    uint8 internal constant KIND_FLUID_DEX = 9;
    uint8 internal constant KIND_EKUBO = 10;
    uint8 internal constant KIND_BALANCER_V3 = 11;
    uint8 internal constant KIND_MAVERICK_V2 = 12;

    uint8 internal constant FLAG_UNDERLYING = 0x01;
    uint8 internal constant FLAG_UINT_INDEX = 0x02;
    uint8 internal constant FLAG_NATIVE_LEGACY = 0x04;

    uint8 internal constant FLAG_ZFO = 0x01;
    uint8 internal constant FLAG_NATIVE = 0x02;
    uint8 internal constant FLAG_V4_BATCH = 0x04;
    uint8 internal constant FLAG_SPLIT = 0x08;

    address public immutable owner;

    // EIP-1153 transient storage guards (zero persistent SLOAD/SSTORE gas)
    uint8 private transient _phase;
    uint8 private transient _flashKind;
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

    receive() external payable {
        if (_phase != 2) revert BadCaller();
    }

    // ---------------------------------------------------------------------------------------------
    // Entry points
    // ---------------------------------------------------------------------------------------------

    function executeAndBid(
        uint8 flashSource,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata steps
    ) external {
        bytes[] memory emptyHooks = new bytes[](0);
        _executeEntry(flashSource, token, amountIn, minProfit, bidBps, steps, emptyHooks);
    }

    function executeAndBidWithHookData(
        uint8 flashSource,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata steps,
        bytes[] calldata hookDatas
    ) external {
        if (hookDatas.length != 0 && hookDatas.length != steps.length) revert BadRoute();
        _executeEntry(flashSource, token, amountIn, minProfit, bidBps, steps, hookDatas);
    }

    function _executeEntry(
        uint8 flashSource,
        address token,
        uint256 amountIn,
        uint256 minProfit,
        uint256 bidBps,
        Step[] calldata steps,
        bytes[] memory hookDatas
    ) internal {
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

        bytes memory data = abi.encode(token, minProfit, bidBps, steps, hookDatas);
        _dispatchFlash(flashSource, token, amountIn, data);
    }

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

        bytes[] memory emptyHooks = new bytes[](0);
        bytes memory data = abi.encode(token, minProfit, bidBps, steps, emptyHooks);
        _dispatchFlash(flashSource, token, amountIn, data);
    }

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

    function _selectAutoFlash(address token, uint256 amountIn, bool hasBalancerV2Step) internal view returns (uint8) {
        if (IERC20(token).balanceOf(MORPHO) >= amountIn) return FLASH_MORPHO;
        if (IERC20(token).balanceOf(BALANCER_V3_VAULT) >= amountIn) return FLASH_BALANCER_V3;
        if (!hasBalancerV2Step && IERC20(token).balanceOf(BALANCER_VAULT) >= amountIn) return FLASH_BALANCER;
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
        } else if (flashSource == FLASH_BALANCER_V3) {
            IBalancerV3Vault(BALANCER_V3_VAULT).unlock(
                abi.encodeWithSelector(this.onBalancerV3Flash.selector, token, amountIn, data)
            );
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
            s.flags = meta >> 2;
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
            } else if (kind == 5 || kind == KIND_EKUBO) {
                if (off + 32 > len) revert BadRoute();
                s.poolId = bytes32(b[off:off + 32]);
                if (kind == 5) hasBal = true;
                off += 32;
            } else if (
                kind != 1 && kind != 6 && kind != 7 && kind != KIND_FLUID_DEX && kind != KIND_BALANCER_V3
                    && kind != KIND_MAVERICK_V2
            ) {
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

    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external {
        if (msg.sender != MORPHO || _phase != 1 || _flashKind != FLASH_MORPHO) revert BadCaller();
        _phase = 2;
        address token = _runAndSettle(assets, 0, data);
        _forceApprove(token, MORPHO, assets);
    }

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

    function onBalancerV3Flash(address token, uint256 assets, bytes calldata routeData) external returns (bytes memory) {
        if (msg.sender != BALANCER_V3_VAULT || _phase != 1 || _flashKind != FLASH_BALANCER_V3) revert BadCaller();
        _phase = 2;
        _balV3Unlocked = true;
        IBalancerV3Vault(BALANCER_V3_VAULT).sendTo(token, address(this), assets);
        address settledToken = _runAndSettle(assets, 0, routeData);
        if (settledToken != token) revert BadRoute();
        _transfer(token, BALANCER_V3_VAULT, assets);
        IBalancerV3Vault(BALANCER_V3_VAULT).settle(token, assets);
        _balV3Unlocked = false;
        return "";
    }

    function _runAndSettle(uint256 assets, uint256 fee, bytes memory data) internal returns (address token) {
        uint256 minProfit;
        uint256 bidBps;
        Step[] memory steps;
        bytes[] memory hookDatas;
        (token, minProfit, bidBps, steps, hookDatas) = abi.decode(data, (address, uint256, uint256, Step[], bytes[]));
        uint256 finalAmount = _route(token, assets, steps, hookDatas);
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
    // Routing (multi-cycle stacking + split-path merging + UniV4 multi-hop batching)
    // ---------------------------------------------------------------------------------------------

    function _route(address token, uint256 amountIn, Step[] memory steps, bytes[] memory hookDatas)
        internal
        returns (uint256)
    {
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
                    splitAcc += _swapSingle(s, legIn, _hookAt(hookDatas, i));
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
                splitAcc = _swapSingle(s, legIn, _hookAt(hookDatas, i));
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
                carry = _swapV4Range(steps, i, end, carry, hookDatas);
                i = end;
            } else {
                carry = _swapSingle(s, carry, _hookAt(hookDatas, i));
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

    function _hookAt(bytes[] memory hookDatas, uint256 idx) internal pure returns (bytes memory) {
        return idx < hookDatas.length ? hookDatas[idx] : bytes("");
    }

    function _zfo(Step memory s) internal pure returns (bool) {
        return s.zeroForOne || ((s.flags & FLAG_ZFO) != 0);
    }

    function _swapSingle(Step memory s, uint256 amountIn, bytes memory hookData) internal returns (uint256) {
        if (s.kind == 0) return _swapV2(s, amountIn);
        if (s.kind == 1) return _swapV3(s, amountIn);
        if (s.kind == 2) return _swapV4Single(s, amountIn, hookData);
        if (s.kind == 3) return _swapCurveStable(s, amountIn);
        if (s.kind == 4) return _swapCurveCrypto(s, amountIn);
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

    // ---- kind 0: Uniswap V2 / SushiSwap ----

    function _swapV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = zfo ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = amountIn * (1_000_000 - uint256(s.fee));
        amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
        _transfer(s.tokenIn, s.pool, amountIn);
        (uint256 out0, uint256 out1) = zfo ? (uint256(0), amountOut) : (amountOut, uint256(0));
        IUniswapV2Pair(s.pool).swap(out0, out1, address(this), "");
    }

    // ---- kind 1: Uniswap V3 / PancakeSwap V3 ----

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

    // ---- kind 2: Uniswap V4 ----

    function _swapV4Single(Step memory s, uint256 amountIn, bytes memory hookData) internal returns (uint256) {
        Step[] memory batch = new Step[](1);
        batch[0] = s;
        bytes[] memory hooks;
        if (hookData.length > 0) {
            hooks = new bytes[](1);
            hooks[0] = hookData;
        }
        return _swapV4Range(batch, 0, 0, amountIn, hooks);
    }

    function _swapV4Range(
        Step[] memory steps,
        uint256 start,
        uint256 end,
        uint256 amountIn,
        bytes[] memory hookDatas
    ) internal returns (uint256 amountOut) {
        if (amountIn > uint256(uint128(type(int128).max))) revert BadRoute();
        if (_v4Unlocked) {
            return _v4ExecRange(steps, start, end, amountIn, hookDatas);
        }
        uint256 len = end - start + 1;
        Step[] memory batch = new Step[](len);
        bytes[] memory batchHooks = hookDatas.length > 0 ? new bytes[](len) : new bytes[](0);
        for (uint256 k = 0; k < len; k++) {
            batch[k] = steps[start + k];
            if (batchHooks.length > 0) batchHooks[k] = _hookAt(hookDatas, start + k);
        }
        _inV4Unlock = true;
        bytes memory ret = IPoolManager(POOL_MANAGER).unlock(abi.encode(batch, amountIn, batchHooks));
        if (_inV4Unlock) revert BadCaller();
        amountOut = abi.decode(ret, (uint256));
    }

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
            (Step[] memory batch, uint256 amountIn, bytes[] memory batchHooks) =
                abi.decode(data, (Step[], uint256, bytes[]));
            return abi.encode(_v4ExecRange(batch, 0, batch.length - 1, amountIn, batchHooks));
        }
        revert BadCaller();
    }

    function _v4ResolveKey(Step memory s, bool zfo) internal pure returns (PoolKey memory key) {
        address t0 = zfo ? s.tokenIn : s.tokenOut;
        address t1 = zfo ? s.tokenOut : s.tokenIn;
        bool explicitNative = (s.flags & FLAG_NATIVE) != 0;
        key = PoolKey({
            currency0: explicitNative ? address(0) : t0,
            currency1: t1,
            fee: s.fee,
            tickSpacing: s.tickSpacing,
            hooks: s.hooks
        });
        if (keccak256(abi.encode(key)) == s.poolId) return key;
        if (!explicitNative && (s.flags & FLAG_NATIVE_LEGACY) != 0) {
            key.currency0 = address(0);
            if (keccak256(abi.encode(key)) == s.poolId) return key;
        }
        revert V4PoolMismatch();
    }

    function _v4ExecRange(
        Step[] memory steps,
        uint256 start,
        uint256 end,
        uint256 amountIn,
        bytes[] memory hookDatas
    ) internal returns (uint256 cur) {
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
                key,
                SwapParams({
                    zeroForOne: zfo,
                    amountSpecified: -int256(cur),
                    sqrtPriceLimitX96: zfo ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE
                }),
                _hookAt(hookDatas, k)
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

    // ---- kind 3: Curve StableSwap ----

    function _swapCurveStable(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool native = (s.flags & FLAG_NATIVE_LEGACY) != 0;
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
        bool native = (s.flags & (FLAG_NATIVE | FLAG_NATIVE_LEGACY)) != 0;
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
        if (_zfo(s)) {
            _forceApprove(s.tokenIn, s.pool, amountIn);
            amountOut = IERC4626(s.pool).deposit(amountIn, address(this));
        } else {
            amountOut = IERC4626(s.pool).redeem(amountIn, address(this), address(this));
        }
    }

    // ---- kind 7: Maker LitePSM ----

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

    // ---- kind 8: Ring V2 ----

    function _swapRingV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        IUniswapV2Pair pair = IUniswapV2Pair(s.pool);
        (address fwIn, address fwOut) = zfo ? (pair.token0(), pair.token1()) : (pair.token1(), pair.token0());
        uint256 fwOutAmount;
        {
            _forceApprove(s.tokenIn, fwIn, amountIn);
            uint256 wrappedBefore = IERC20(fwIn).balanceOf(address(this));
            IFewToken(fwIn).wrap(amountIn);
            uint256 wrapped = IERC20(fwIn).balanceOf(address(this)) - wrappedBefore;
            (uint112 r0, uint112 r1,) = pair.getReserves();
            (uint256 reserveIn, uint256 reserveOut) = zfo ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
            uint256 amountInWithFee = wrapped * (1_000_000 - uint256(s.fee));
            fwOutAmount = (amountInWithFee * reserveOut) / (reserveIn * 1_000_000 + amountInWithFee);
            _transfer(fwIn, s.pool, wrapped);
            (uint256 out0, uint256 out1) = zfo ? (uint256(0), fwOutAmount) : (fwOutAmount, uint256(0));
            pair.swap(out0, out1, address(this), "");
        }
        uint256 outBefore = IERC20(s.tokenOut).balanceOf(address(this));
        IFewToken(fwOut).unwrap(fwOutAmount);
        amountOut = IERC20(s.tokenOut).balanceOf(address(this)) - outBefore;
    }

    // ---- kind 9: Fluid DexT1 ----

    function _swapFluidDex(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        bool native = (s.flags & (FLAG_NATIVE | FLAG_NATIVE_LEGACY)) != 0;
        bool ethIn = native && s.tokenIn == WETH;
        bool ethOut = native && s.tokenOut == WETH;
        if (ethIn) {
            IWETH(WETH).withdraw(amountIn);
        } else {
            _expectedFluidPool = s.pool;
        }
        uint256 ethBefore = ethOut ? address(this).balance : 0;
        amountOut = IFluidDexT1(s.pool).swapInWithCallback{value: ethIn ? amountIn : 0}(
            zfo, amountIn, 1, address(this)
        );
        if (!ethIn && _expectedFluidPool != address(0)) revert BadCaller();
        if (ethOut) {
            amountOut = address(this).balance - ethBefore;
            IWETH(WETH).deposit{value: amountOut}();
        }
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

    // ---- kind 10: Ekubo Core V3 ----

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
        uint256 amountOut = _ekuboSwapInLock(core, token0, token1, config, zfo, amountIn);
        assembly ("memory-safe") {
            mstore(0x00, amountOut)
            return(0x00, 0x20)
        }
    }

    function _ekuboSwapInLock(
        address core,
        address token0,
        address token1,
        bytes32 config,
        bool zfo,
        uint256 amountIn
    ) internal returns (uint256 amountOut) {
        address cIn = zfo ? token0 : token1;
        address cOut = zfo ? token1 : token0;
        bytes32 balUpdate;
        {
            uint96 limit = zfo ? EKUBO_MIN_SQRT_RATIO : EKUBO_MAX_SQRT_RATIO;
            bytes32 swapParams = bytes32(
                (uint256(limit) << 160) | (uint256(uint128(amountIn)) << 32) | (zfo ? 0 : (uint256(1) << 31))
            );
            uint256 ethVal = 0;
            if (cIn == address(0)) {
                IWETH(WETH).withdraw(amountIn);
                ethVal = amountIn;
            }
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
        }
        {
            int128 d0 = int128(int256(uint256(balUpdate)) >> 128);
            int128 d1 = int128(int256(uint256(balUpdate)));
            (int128 dIn, int128 dOut) = zfo ? (d0, d1) : (d1, d0);
            if (dIn != int128(int256(amountIn)) || dOut >= 0) revert BadRoute();
            amountOut = uint256(uint128(-dOut));
        }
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
    }

    // ---- kind 11: Balancer V3 Vault ----

    function _swapBalancerV3(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        if (_balV3Unlocked) {
            return _balV3SwapSettle(s, amountIn);
        }
        _inBalV3Unlock = true;
        bytes memory ret = IBalancerV3Vault(BALANCER_V3_VAULT).unlock(
            abi.encodeWithSelector(this.onBalancerV3Swap.selector, s, amountIn)
        );
        if (_inBalV3Unlock) revert BadCaller();
        amountOut = abi.decode(ret, (uint256));
    }

    function onBalancerV3Swap(Step calldata s, uint256 amountIn) external returns (uint256) {
        if (msg.sender != BALANCER_V3_VAULT || _phase != 2 || !_inBalV3Unlock) revert BadCaller();
        _inBalV3Unlock = false;
        return _balV3SwapSettle(s, amountIn);
    }

    function _balV3SwapSettle(Step memory s, uint256 amountIn) internal returns (uint256 actualOut) {
        uint256 actualIn;
        (, actualIn, actualOut) = IBalancerV3Vault(BALANCER_V3_VAULT).swap(
            IBalancerV3Vault.VaultSwapParams({
                kind: 0,
                pool: s.pool,
                tokenIn: s.tokenIn,
                tokenOut: s.tokenOut,
                amountGivenRaw: amountIn,
                limitRaw: 1,
                userData: ""
            })
        );
        _transfer(s.tokenIn, BALANCER_V3_VAULT, actualIn);
        IBalancerV3Vault(BALANCER_V3_VAULT).settle(s.tokenIn, actualIn);
        IBalancerV3Vault(BALANCER_V3_VAULT).sendTo(s.tokenOut, address(this), actualOut);
    }

    // ---- kind 12: Maverick V2 ----

    function _swapMaverickV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        bool zfo = _zfo(s);
        int32 tickLimit = s.tickSpacing != 0 ? int32(s.tickSpacing) : (zfo ? type(int32).max : type(int32).min);
        _expectedMavPool = s.pool;
        (, amountOut) = IMaverickV2Pool(s.pool).swap(
            address(this),
            IMaverickV2Pool.MavSwapParams({
                amount: amountIn,
                tokenAIn: zfo,
                exactOutput: false,
                tickLimit: tickLimit
            }),
            abi.encode(s.tokenIn)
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
        if (_approve(token, spender, type(uint256).max)) {
            assembly ("memory-safe") {
                tstore(cacheSlot, 1)
            }
            return;
        }
        if (_approve(token, spender, 0) && _approve(token, spender, type(uint256).max)) {
            assembly ("memory-safe") {
                tstore(cacheSlot, 1)
            }
            return;
        }
        if (_approve(token, spender, 0) && _approve(token, spender, amount)) return;
        revert ApproveFailed();
    }
}

