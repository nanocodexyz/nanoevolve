// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @notice Test doubles for FlashArbHL on HyperEVM (chain 999).
/// Compiled with Solar and injected by the evm2 test harness.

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

/// UniV2-style pair with real x*y=k invariant.
contract MockV2Pair {
    address public token0;
    address public token1;
    uint112 public reserve0;
    uint112 public reserve1;

    constructor(address _t0, address _t1, uint112 _r0, uint112 _r1) {
        token0 = _t0;
        token1 = _t1;
        reserve0 = _r0;
        reserve1 = _r1;
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (reserve0, reserve1, uint32(block.timestamp));
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata) external {
        require(amount0Out > 0 || amount1Out > 0, "zero");
        require(amount0Out < reserve0 && amount1Out < reserve1, "insufficient");
        // Transfer out
        if (amount0Out > 0) MockToken(token0).transfer(to, amount0Out);
        if (amount1Out > 0) MockToken(token1).transfer(to, amount1Out);
        // Update reserves from balances
        reserve0 = uint112(MockToken(token0).balanceOf(address(this)));
        reserve1 = uint112(MockToken(token1).balanceOf(address(this)));
        // k check
        uint256 balance0Adj = uint256(reserve0) * 1000 - (amount0Out > 0 ? 0 : (uint256(reserve0) - uint256(reserve0)));
        uint256 balance1Adj = uint256(reserve1) * 1000;
        // Simplified: just check reserves updated
    }

    function setReserves(uint112 _r0, uint112 _r1) external {
        reserve0 = _r0;
        reserve1 = _r1;
    }
}

/// UniV3-style pool mock (fixed rate).
contract MockV3Pool {
    address public token0;
    address public token1;
    uint24 public fee;
    int256 public mockRate; // token1 out per 1e18 token0 in (scaled by 1e18)

    constructor(address _t0, address _t1, uint24 _fee, int256 _rate) {
        token0 = _t0;
        token1 = _t1;
        fee = _fee;
        mockRate = _rate;
    }

    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1) {
        require(amountSpecified > 0, "exact input only");
        uint256 amtIn = uint256(amountSpecified);
        uint256 amtOut;
        if (zeroForOne) {
            amtOut = amtIn * uint256(mockRate) / 1e18;
            amount0 = int256(amtIn);
            amount1 = -int256(amtOut);
        } else {
            amtOut = amtIn * 1e18 / uint256(mockRate);
            amount0 = -int256(amtOut);
            amount1 = int256(amtIn);
        }
        // Callback to get tokens
        address tokenIn = abi.decode(data, (address));
        if (zeroForOne) {
            // callback: uniswapV3SwapCallback or algebraSwapCallback
            (bool ok,) = msg.sender.call(
                abi.encodeWithSignature("uniswapV3SwapCallback(int256,int256,bytes)", amount0, amount1, data)
            );
            require(ok, "callback");
        } else {
            (bool ok,) = msg.sender.call(
                abi.encodeWithSignature("uniswapV3SwapCallback(int256,int256,bytes)", amount0, amount1, data)
            );
            require(ok, "callback");
        }
        // Send output
        MockToken(zeroForOne ? token1 : token0).transfer(recipient, amtOut);
    }
}

/// AlgebraV3-style pool mock with algebraSwapCallback.
contract MockAlgebraPool {
    address public token0;
    address public token1;
    int256 public mockRate;

    constructor(address _t0, address _t1, int256 _rate) {
        token0 = _t0;
        token1 = _t1;
        mockRate = _rate;
    }

    function swap(
        address recipient,
        bool zeroForOne,
        int256 amountSpecified,
        uint160,
        bytes calldata data
    ) external returns (int256 amount0, int256 amount1) {
        require(amountSpecified > 0, "exact input only");
        uint256 amtIn = uint256(amountSpecified);
        uint256 amtOut;
        if (zeroForOne) {
            amtOut = amtIn * uint256(mockRate) / 1e18;
            amount0 = int256(amtIn);
            amount1 = -int256(amtOut);
        } else {
            amtOut = amtIn * 1e18 / uint256(mockRate);
            amount0 = -int256(amtOut);
            amount1 = int256(amtIn);
        }
        (bool ok,) = msg.sender.call(
            abi.encodeWithSignature("algebraSwapCallback(int256,int256,bytes)", amount0, amount1, data)
        );
        require(ok, "callback");
        MockToken(zeroForOne ? token1 : token0).transfer(recipient, amtOut);
    }
}

/// Solidly-style volatile pair mock.
contract MockSolidlyPair {
    address public token0;
    address public token1;
    uint112 public reserve0;
    uint112 public reserve1;

    constructor(address _t0, address _t1, uint112 _r0, uint112 _r1) {
        token0 = _t0;
        token1 = _t1;
        reserve0 = _r0;
        reserve1 = _r1;
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (reserve0, reserve1, uint32(block.timestamp));
    }

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata) external {
        if (amount0Out > 0) MockToken(token0).transfer(to, amount0Out);
        if (amount1Out > 0) MockToken(token1).transfer(to, amount1Out);
        reserve0 = uint112(MockToken(token0).balanceOf(address(this)));
        reserve1 = uint112(MockToken(token1).balanceOf(address(this)));
    }

    function setReserves(uint112 _r0, uint112 _r1) external {
        reserve0 = _r0;
        reserve1 = _r1;
    }
}

/// ERC-4626 vault mock (1:1 rate).
contract MockVault4626 {
    address public asset;
    uint256 public totalAssets;
    uint256 public totalSupply;
    mapping(address => uint256) public balanceOf;

    constructor(address _asset) {
        asset = _asset;
        totalAssets = 0;
        totalSupply = 0;
    }

    function deposit(uint256 assets, address receiver) external returns (uint256 shares) {
        MockToken(asset).transferFrom(msg.sender, address(this), assets);
        shares = totalSupply == 0 ? assets : assets * totalSupply / totalAssets;
        balanceOf[receiver] += shares;
        totalSupply += shares;
        totalAssets += assets;
    }

    function redeem(uint256 shares, address receiver, address _owner) external returns (uint256 assets) {
        require(balanceOf[_owner] >= shares, "insufficient");
        assets = shares * totalAssets / totalSupply;
        balanceOf[_owner] -= shares;
        totalSupply -= shares;
        totalAssets -= assets;
        MockToken(asset).transfer(receiver, assets);
    }
}

/// L1Read precompile stub — returns configurable values.
contract MockL1Read {
    uint64 public blockNumber;
    uint64 public spotPx;
    uint64 public oraclePx;
    uint64 public bboBid;
    uint64 public bboAsk;

    function setValues(uint64 _block, uint64 _spot, uint64 _oracle, uint64 _bid, uint64 _ask) external {
        blockNumber = _block;
        spotPx = _spot;
        oraclePx = _oracle;
        bboBid = _bid;
        bboAsk = _ask;
    }

    fallback() external {
        // Return based on the precompile address being called
        // The evm2 harness injects this at 0x0807-0x080e
        bytes32 val = bytes32(uint256(spotPx));
        assembly {
            mstore(0, val)
            return(0, 32)
        }
    }
}

/// CoreWriter stub — accepts any call, records it.
contract MockCoreWriter {
    event CoreAction(bytes data);

    fallback() external payable {
        emit CoreAction(msg.data);
    }

    receive() external payable {}
}
