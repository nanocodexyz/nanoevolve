// SPDX-License-Identifier: MIT
pragma solidity 0.8.30;

interface IERC20 {
    function balanceOf(address) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
}

interface IWETH {
    function withdraw(uint256 amount) external;
}

interface IBalancerVault {
    function flashLoan(address recipient, address[] calldata tokens, uint256[] calldata amounts, bytes calldata userData)
        external;
}

interface IUniswapV2Pair {
    function getReserves() external view returns (uint112 reserve0, uint112 reserve1, uint32 blockTimestampLast);
    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external;
}

interface IUniswapV3Pool {
    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160 sqrtPriceLimitX96, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1);
}

/// @notice Flashloan-funded atomic arbitrage executor.
/// Borrows `token` from the Balancer V2 Vault (zero fee), runs a route of swaps that must end in
/// `token`, repays the loan, pays the block builder `bidBps` of the surplus (as ETH to block.coinbase,
/// when `token` is WETH), requires what is left to be at least `minProfit` and sends it to the owner.
///
/// A route is a list of steps. Step i spends the whole output of step i-1 (step 0 spends the loan).
///   kind 0 (V2): Uniswap V2-style pair (Uniswap V2, SushiSwap). `fee` is the pair's fee in
///                parts per million (3000 = 0.30%).
///   kind 1 (V3): Uniswap V3 pool, exact-input swap with no price limit; paid in the callback.
contract FlashArb {
    struct Step {
        uint8 kind;
        address pool;
        address tokenIn;
        bool zeroForOne;
        uint24 fee;
        /// Cycle start: when non-zero, this step starts a new WETH cycle that spends exactly this
        /// amount of the WETH held (the loan plus what earlier cycles returned). 0 = chain the
        /// previous step's output (and, on step 0, spend the whole loan).
        uint256 amount;
    }

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    IBalancerVault internal constant VAULT = IBalancerVault(0xBA12222222228d8Ba445958a75a0704d566BF2C8);
    uint160 internal constant MIN_SQRT_RATIO_PLUS_ONE = 4295128740;
    uint160 internal constant MAX_SQRT_RATIO_MINUS_ONE = 1461446703485210103287273052203988822378723970341;

    uint8 internal constant MODE_EXECUTE = 1;
    uint8 internal constant MODE_PROBE = 2;

    address public immutable owner;

    /// Set while a flashloan we started is in flight (guards receiveFlashLoan).
    bool private _inFlash;
    /// The V3 pool we are currently swapping on (guards uniswapV3SwapCallback).
    address private _expectedPool;

    error NotOwner();
    error BadBid();
    error BadCaller();
    error UnknownKind(uint8 kind);
    error InsufficientProfit(uint256 amountOut, uint256 amountIn, uint256 minProfit);
    /// Thrown by probe() with the route's output for `amountIn` (always, so probe never changes state).
    error ProbeResult(uint256 amountOut);

    constructor() {
        owner = msg.sender;
    }

    /// @notice Runs the route on borrowed `token` and sends the profit (in `token`) to the owner.
    function execute(address token, uint256 amountIn, uint256 minProfit, Step[] calldata steps) external {
        if (msg.sender != owner) revert NotOwner();
        _flash(token, amountIn, abi.encode(MODE_EXECUTE, minProfit, uint256(0), steps));
    }

    /// @notice Like execute, and pays `bidBps` (basis points) of the profit to block.coinbase in ETH:
    /// the bid for inclusion that builders such as Titan rank bundles by. Needs `token` to be WETH.
    function executeAndBid(address token, uint256 amountIn, uint256 minProfit, uint256 bidBps, Step[] calldata steps)
        external
    {
        if (msg.sender != owner) revert NotOwner();
        if (bidBps > 10_000 || (bidBps > 0 && token != WETH)) revert BadBid();
        _flash(token, amountIn, abi.encode(MODE_EXECUTE, minProfit, bidBps, steps));
    }

    /// Accepts ETH from WETH withdrawals (to pay the builder).
    receive() external payable {
        if (msg.sender != WETH) revert BadCaller();
    }

    /// @notice Quote-by-revert: runs the route on a real flashloan and always reverts with
    /// ProbeResult(amountOut). Safe to leave public because it can never change state.
    function probe(address token, uint256 amountIn, Step[] calldata steps) external {
        _flash(token, amountIn, abi.encode(MODE_PROBE, uint256(0), uint256(0), steps));
    }

    function _flash(address token, uint256 amountIn, bytes memory userData) internal {
        address[] memory tokens = new address[](1);
        tokens[0] = token;
        uint256[] memory amounts = new uint256[](1);
        amounts[0] = amountIn;
        _inFlash = true;
        VAULT.flashLoan(address(this), tokens, amounts, userData);
        _inFlash = false;
    }

    /// @dev Balancer V2 flashloan callback.
    function receiveFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        uint256[] calldata feeAmounts,
        bytes calldata userData
    ) external {
        if (msg.sender != address(VAULT) || !_inFlash) revert BadCaller();
        (uint8 mode, uint256 minProfit, uint256 bidBps, Step[] memory steps) =
            abi.decode(userData, (uint8, uint256, uint256, Step[]));
        uint256 amountIn = amounts[0];
        uint256 amountOut = _route(amountIn, steps);
        if (mode == MODE_PROBE) revert ProbeResult(amountOut);
        _settle(tokens[0], amountIn + feeAmounts[0], amountOut, minProfit, bidBps);
    }

    /// Repays the loan, pays the builder its bid in ETH and sends the rest of the profit to the owner.
    function _settle(address token, uint256 owed, uint256 amountOut, uint256 minProfit, uint256 bidBps) internal {
        if (amountOut < owed) revert InsufficientProfit(amountOut, owed, minProfit);
        uint256 profit = amountOut - owed;
        uint256 bid = profit * bidBps / 10_000;
        if (profit - bid < minProfit) revert InsufficientProfit(amountOut, owed, minProfit);
        _transfer(token, address(VAULT), owed);
        if (bid > 0) {
            IWETH(WETH).withdraw(bid);
            (bool ok,) = block.coinbase.call{value: bid}("");
            require(ok, "bid failed");
        }
        _transfer(token, owner, profit - bid);
    }

    /// Runs the steps. Several cycles can share one loan: a step with `amount != 0` starts a cycle
    /// that spends that much of the WETH held; the output of the earlier cycles is kept aside.
    /// The profit is what is held at the end minus the loan (checked in _settle).
    function _route(uint256 loan, Step[] memory steps) internal returns (uint256) {
        uint256 carry = loan; // what flows from step to step
        uint256 held; // set aside by finished cycles
        for (uint256 i = 0; i < steps.length; i++) {
            Step memory s = steps[i];
            if (s.amount != 0) {
                held += carry;
                held -= s.amount; // reverts if the cycle spends more than is held
                carry = s.amount;
            }
            if (s.kind == 0) carry = _swapV2(s, carry);
            else if (s.kind == 1) carry = _swapV3(s, carry);
            else revert UnknownKind(s.kind);
        }
        return held + carry;
    }

    function _swapV2(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        (uint112 r0, uint112 r1,) = IUniswapV2Pair(s.pool).getReserves();
        (uint256 reserveIn, uint256 reserveOut) = s.zeroForOne ? (uint256(r0), uint256(r1)) : (uint256(r1), uint256(r0));
        uint256 amountInWithFee = amountIn * (1e6 - s.fee);
        amountOut = (amountInWithFee * reserveOut) / (reserveIn * 1e6 + amountInWithFee);
        _transfer(s.tokenIn, s.pool, amountIn);
        (uint256 out0, uint256 out1) = s.zeroForOne ? (uint256(0), amountOut) : (amountOut, uint256(0));
        IUniswapV2Pair(s.pool).swap(out0, out1, address(this), "");
    }

    function _swapV3(Step memory s, uint256 amountIn) internal returns (uint256 amountOut) {
        _expectedPool = s.pool;
        (int256 a0, int256 a1) = IUniswapV3Pool(s.pool).swap(
            address(this),
            s.zeroForOne,
            int256(amountIn),
            s.zeroForOne ? MIN_SQRT_RATIO_PLUS_ONE : MAX_SQRT_RATIO_MINUS_ONE,
            abi.encode(s.tokenIn)
        );
        _expectedPool = address(0);
        amountOut = uint256(-(s.zeroForOne ? a1 : a0));
    }

    /// @dev Uniswap V3 swap callback: pays the pool what it is owed, only for the pool we called.
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external {
        if (msg.sender != _expectedPool) revert BadCaller();
        address tokenIn = abi.decode(data, (address));
        uint256 owed = uint256(amount0Delta > 0 ? amount0Delta : amount1Delta);
        _transfer(tokenIn, msg.sender, owed);
    }

    /// @dev ERC20 transfer that accepts tokens returning nothing (USDT).
    function _transfer(address token, address to, uint256 amount) internal {
        (bool ok, bytes memory ret) = token.call(abi.encodeCall(IERC20.transfer, (to, amount)));
        require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "transfer failed");
    }
}
