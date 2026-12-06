// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

// Test doubles for FlashArb. Compiled with Solar by build_solar.sh and injected, as runtime code, at the
// hard-coded mainnet addresses (WETH, Morpho Blue, Balancer Vault, V4 PoolManager) by the engine's evm2 tests.
// Mock pools are priced by a fixed rate (not an invariant) except the V2 pair, which enforces x*y=k.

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

interface IMockToken {
    function balanceOf(address who) external view returns (uint256);
    function transfer(address to, uint256 amount) external returns (bool);
    function transferFrom(address from, address to, uint256 amount) external returns (bool);
    function mint(address to, uint256 amount) external;
    function burn(address from, uint256 amount) external;
}

/// ERC-20 that is also WETH9 (deposit / withdraw).
contract MockToken {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function burn(address from, uint256 amount) external {
        balanceOf[from] -= amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        uint256 a = allowance[from][msg.sender];
        require(a >= amount, "allowance");
        allowance[from][msg.sender] = a - amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function approve(address spender, uint256 amount) external returns (bool) {
        allowance[msg.sender][spender] = amount;
        return true;
    }

    function deposit() external payable {
        balanceOf[msg.sender] += msg.value;
    }

    function withdraw(uint256 amount) external {
        balanceOf[msg.sender] -= amount;
        (bool ok,) = msg.sender.call{value: amount}("");
        require(ok, "eth");
    }
}

/// USDT-like approve: returns nothing and refuses a non-zero to non-zero change. (transfers return bool so the
/// other mocks can move it; FlashArb's no-return handling is exercised through approve.)
contract MockUSDT {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
    }

    function burn(address from, uint256 amount) external {
        balanceOf[from] -= amount;
    }

    /// Test hook: plants a stale non-zero allowance.
    function setAllowance(address owner, address spender, uint256 amount) external {
        allowance[owner][spender] = amount;
    }

    function transfer(address to, uint256 amount) external returns (bool) {
        balanceOf[msg.sender] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function transferFrom(address from, address to, uint256 amount) external returns (bool) {
        uint256 a = allowance[from][msg.sender];
        require(a >= amount, "allowance");
        allowance[from][msg.sender] = a - amount;
        balanceOf[from] -= amount;
        balanceOf[to] += amount;
        return true;
    }

    function approve(address spender, uint256 amount) external {
        require(amount == 0 || allowance[msg.sender][spender] == 0, "usdt approve");
        allowance[msg.sender][spender] = amount;
    }
}

interface IMorphoCallback {
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external;
}

contract MockMorpho {
    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        IMockToken(token).transfer(msg.sender, assets);
        IMorphoCallback(msg.sender).onMorphoFlashLoan(assets, data);
        IMockToken(token).transferFrom(msg.sender, address(this), assets);
    }
}

interface IBalancerCallback {
    function receiveFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        uint256[] calldata feeAmounts,
        bytes calldata userData
    ) external;
}

contract MockBalancerVault {
    uint256 public flashFee;
    mapping(bytes32 => uint256) public rate;

    function setFlashFee(uint256 fee) external {
        flashFee = fee;
    }

    /// amountOut = amountIn * rate / 1e18 for the pool.
    function setRate(bytes32 poolId, uint256 r) external {
        rate[poolId] = r;
    }

    function flashLoan(address recipient, address[] calldata tokens, uint256[] calldata amounts, bytes calldata userData)
        external
    {
        uint256 before = IMockToken(tokens[0]).balanceOf(address(this));
        IMockToken(tokens[0]).transfer(recipient, amounts[0]);
        uint256[] memory fees = new uint256[](1);
        fees[0] = flashFee;
        IBalancerCallback(recipient).receiveFlashLoan(tokens, amounts, fees, userData);
        require(IMockToken(tokens[0]).balanceOf(address(this)) >= before + flashFee, "flash not repaid");
    }

    function swap(SingleSwap memory s, FundManagement memory funds, uint256 limit, uint256 deadline)
        external
        returns (uint256 out)
    {
        require(block.timestamp <= deadline && s.kind == 0, "bad swap");
        IMockToken(s.assetIn).transferFrom(funds.sender, address(this), s.amount);
        out = s.amount * rate[s.poolId] / 1e18;
        require(out >= limit, "limit");
        IMockToken(s.assetOut).transfer(funds.recipient, out);
    }
}

interface IV3Callback {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

/// Uniswap V3 pool at a fixed price: token1 per token0 = price / 1e18 (fee is ignored).
contract MockV3Pool {
    address public token0;
    address public token1;
    uint256 public price;

    function init(address t0, address t1, uint256 p) external {
        token0 = t0;
        token1 = t1;
        price = p;
    }

    /// Test hook: calls the swap callback of `target` outside a swap and reports whether it was accepted.
    function poke(address target) external returns (bool ok, bytes memory ret) {
        (ok, ret) = target.call(abi.encodeWithSelector(0xfa461e33, int256(1), int256(0), bytes("")));
    }

    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1)
    {
        require(amountSpecified > 0, "exact input only");
        uint256 amountIn = uint256(amountSpecified);
        uint256 amountOut = zeroForOne ? amountIn * price / 1e18 : amountIn * 1e18 / price;
        (address tIn, address tOut) = zeroForOne ? (token0, token1) : (token1, token0);
        (amount0, amount1) = zeroForOne
            ? (int256(amountIn), -int256(amountOut))
            : (-int256(amountOut), int256(amountIn));
        IMockToken(tOut).transfer(recipient, amountOut);
        uint256 before = IMockToken(tIn).balanceOf(address(this));
        IV3Callback(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        require(IMockToken(tIn).balanceOf(address(this)) >= before + amountIn, "V3: not paid");
    }
}

/// Uniswap V2 pair enforcing x*y=k with the 0.3% fee.
contract MockV2Pair {
    address public token0;
    address public token1;
    uint112 private r0;
    uint112 private r1;

    function init(address t0, address t1) external {
        token0 = t0;
        token1 = t1;
    }

    function sync() external {
        r0 = uint112(IMockToken(token0).balanceOf(address(this)));
        r1 = uint112(IMockToken(token1).balanceOf(address(this)));
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (r0, r1, 0);
    }

    function swap(uint256 out0, uint256 out1, address to, bytes calldata) external {
        require(out0 > 0 || out1 > 0, "INSUFFICIENT_OUTPUT");
        require(out0 < r0 && out1 < r1, "INSUFFICIENT_LIQUIDITY");
        if (out0 > 0) IMockToken(token0).transfer(to, out0);
        if (out1 > 0) IMockToken(token1).transfer(to, out1);
        uint256 b0 = IMockToken(token0).balanceOf(address(this));
        uint256 b1 = IMockToken(token1).balanceOf(address(this));
        uint256 in0 = b0 > r0 - out0 ? b0 - (r0 - out0) : 0;
        uint256 in1 = b1 > r1 - out1 ? b1 - (r1 - out1) : 0;
        require(in0 > 0 || in1 > 0, "INSUFFICIENT_INPUT");
        uint256 adj0 = b0 * 1000 - in0 * 3;
        uint256 adj1 = b1 * 1000 - in1 * 3;
        require(adj0 * adj1 >= uint256(r0) * uint256(r1) * 1_000_000, "K");
        r0 = uint112(b0);
        r1 = uint112(b1);
    }
}

/// ERC-4626: one share is worth price / 1e18 assets.
contract MockVault4626 {
    address public asset;
    address public share;
    uint256 public price;

    function init(address a, address s, uint256 p) external {
        asset = a;
        share = s;
        price = p;
    }

    function deposit(uint256 assets, address receiver) external returns (uint256 shares) {
        IMockToken(asset).transferFrom(msg.sender, address(this), assets);
        shares = assets * 1e18 / price;
        IMockToken(share).mint(receiver, shares);
    }

    function redeem(uint256 shares, address receiver, address owner) external returns (uint256 assets) {
        require(owner == msg.sender, "owner");
        IMockToken(share).burn(owner, shares);
        assets = shares * price / 1e18;
        IMockToken(asset).transfer(receiver, assets);
    }
}

/// Two-coin Curve pool at a fixed price (coin1 per coin0 = price / 1e18). A coin of address(0) is ETH.
/// Covers int128 / uint256 index variants, exchange_underlying and the tricrypto use_eth variant.
contract MockCurve {
    address public coin0;
    address public coin1;
    uint256 public price;
    uint256 public lastValue;

    function init(address a, address b, uint256 p) external {
        coin0 = a;
        coin1 = b;
        price = p;
    }

    receive() external payable {}

    function exchange(int128 i, int128 j, uint256 dx, uint256 minDy) external payable {
        _exchange(uint256(uint128(i)), uint256(uint128(j)), dx, minDy);
    }

    function exchange_underlying(int128 i, int128 j, uint256 dx, uint256 minDy) external payable {
        _exchange(uint256(uint128(i)), uint256(uint128(j)), dx, minDy);
    }

    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy) external payable {
        _exchange(i, j, dx, minDy);
    }

    function exchange_underlying(uint256 i, uint256 j, uint256 dx, uint256 minDy) external payable {
        _exchange(i, j, dx, minDy);
    }

    function exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy, bool) external payable {
        _exchange(i, j, dx, minDy);
    }

    function _exchange(uint256 i, uint256 j, uint256 dx, uint256 minDy) internal {
        require(i != j && i < 2 && j < 2, "idx");
        lastValue = msg.value;
        (address cIn, address cOut) = i == 0 ? (coin0, coin1) : (coin1, coin0);
        uint256 dy = i == 0 ? dx * price / 1e18 : dx * 1e18 / price;
        require(dy >= minDy, "slippage");
        if (cIn == address(0)) {
            require(msg.value == dx, "eth in");
        } else {
            require(msg.value == 0, "no eth");
            IMockToken(cIn).transferFrom(msg.sender, address(this), dx);
        }
        if (cOut == address(0)) {
            (bool ok,) = msg.sender.call{value: dy}("");
            require(ok, "eth out");
        } else {
            IMockToken(cOut).transfer(msg.sender, dy);
        }
    }
}

interface IUnlockCallback {
    function unlockCallback(bytes calldata data) external returns (bytes memory);
}

/// Uniswap V4 PoolManager with flash accounting for a single fixed-price pool: every swap is priced at
/// price (currency1 per currency0, 1e18), unlock reverts unless both currency deltas are settled.
contract MockPoolManager {
    uint256 public price;
    address private _synced;
    uint256 private _syncedBalance;
    address private _c0;
    address private _c1;
    mapping(address => int256) public delta;

    function setPrice(uint256 p) external {
        price = p;
    }

    receive() external payable {}

    function unlock(bytes calldata data) external returns (bytes memory result) {
        result = IUnlockCallback(msg.sender).unlockCallback(data);
        require(delta[_c0] == 0 && delta[_c1] == 0, "CurrencyNotSettled");
    }

    function swap(PoolKey memory key, SwapParams memory params, bytes calldata) external returns (int256) {
        require(params.amountSpecified < 0, "exact input only");
        uint256 amountIn = uint256(-params.amountSpecified);
        uint256 amountOut = params.zeroForOne ? amountIn * price / 1e18 : amountIn * 1e18 / price;
        _c0 = key.currency0;
        _c1 = key.currency1;
        int256 d0 = params.zeroForOne ? -int256(amountIn) : int256(amountOut);
        int256 d1 = params.zeroForOne ? int256(amountOut) : -int256(amountIn);
        delta[key.currency0] += d0;
        delta[key.currency1] += d1;
        return (d0 << 128) | int256(uint256(d1) & type(uint128).max);
    }

    function sync(address currency) external {
        _synced = currency;
        _syncedBalance = currency == address(0) ? 0 : IMockToken(currency).balanceOf(address(this));
    }

    function settle() external payable returns (uint256 paid) {
        address c = _synced;
        if (c == address(0)) {
            paid = msg.value;
        } else {
            paid = IMockToken(c).balanceOf(address(this)) - _syncedBalance;
        }
        delta[c] += int256(paid);
        _synced = address(0);
    }

    function take(address currency, address to, uint256 amount) external {
        delta[currency] -= int256(amount);
        if (currency == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            require(ok, "eth");
        } else {
            IMockToken(currency).transfer(to, amount);
        }
    }
}
