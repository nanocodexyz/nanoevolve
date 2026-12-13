// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @title FlashLiquidatorHL — Lean Solar-compiled HyperEVM (chain 999) Morpho Blue liquidator
/// @notice Uses Morpho Blue's native liquidate() callback (0% flash-loan fee), EIP-1153 transient
///         guards, one-time Morpho max approval, multi-DEX V3/Algebra/CL callbacks, strict
///         profit enforcement, and automatic WHYPE -> native HYPE unwrapping to owner.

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

uint160 constant MIN_SQRT_RATIO_PLUS_ONE  = 4295128740;
uint160 constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

contract FlashLiquidatorHL {
    address public immutable owner;
    address public constant MORPHO = 0x68e37dE8d93d3496ae143F2E900490f6280C57cD;
    address public constant WHYPE  = 0x5555555555555555555555555555555555555555;

    uint256 private transient _active;
    address private transient _expectedPool;

    error NotOwner();
    error Reentrant();
    error BadCaller();
    error BadPool();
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
        _approve(token, MORPHO, type(uint256).max);
    }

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

    /// @notice Morpho Blue liquidate callback. Receives collateral before Morpho pulls repaidAssets.
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != MORPHO || _active != 1) revert BadCaller();
        _active = 2;

        (
            address collateralToken,
            address loanToken,
            address swapPool,
            bool zeroForOne,
            address swapPool2,
            address midToken,
            bool zeroForOne2,
            uint256 minProfit,
            bool unwrapWhypeToOwner
        ) = abi.decode(
            data,
            (address, address, address, bool, address, address, bool, uint256, bool)
        );

        uint256 collBal = IERC20(collateralToken).balanceOf(address(this));
        if (swapPool2 == address(0)) {
            _swapV3(swapPool, collateralToken, zeroForOne, collBal);
        } else {
            uint256 midAmt = _swapV3(swapPool, collateralToken, zeroForOne, collBal);
            _swapV3(swapPool2, midToken, zeroForOne2, midAmt);
        }

        uint256 loanBal = IERC20(loanToken).balanceOf(address(this));
        uint256 required = repaidAssets + minProfit;
        if (loanBal < required) revert InsufficientProfit(loanBal, required);

        uint256 profit = loanBal - repaidAssets;
        if (profit > 0) {
            if (unwrapWhypeToOwner && loanToken == WHYPE) {
                IWHYPE(WHYPE).withdraw(profit);
                (bool ok,) = owner.call{value: profit}("");
                if (!ok) revert TransferFailed();
            } else {
                _transfer(loanToken, owner, profit);
            }
        }
    }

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

    // ---- Multi-DEX V3 / Algebra / CL callbacks ----

    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function hyperswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function pancakeV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function algebraSwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function laminarV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function prjxV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function ramsesV2SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function hybraV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function ramsesV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function kittenswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    function swapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        _v3Callback(amount0Delta, amount1Delta, data);
    }

    // ---- Helpers & owner rescue ----

    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0xa9059cbb, to, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
    }

    function _approve(address token, address spender, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(0x095ea7b3, spender, amount));
        if (!ok || (ret.length > 0 && !abi.decode(ret, (bool)))) revert TransferFailed();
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
