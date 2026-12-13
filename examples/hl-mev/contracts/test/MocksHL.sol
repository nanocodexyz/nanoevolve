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

    function swap(uint256 amount0Out, uint256 amount1Out, address to, bytes calldata data) external {
        require(amount0Out > 0 || amount1Out > 0, "zero");
        require(amount0Out < reserve0 && amount1Out < reserve1, "insufficient");
        if (amount0Out > 0) MockToken(token0).transfer(to, amount0Out);
        if (amount1Out > 0) MockToken(token1).transfer(to, amount1Out);
        if (data.length > 0) {
            (bool ok,) = to.call(
                abi.encodeWithSignature("uniswapV2Call(address,uint256,uint256,bytes)", msg.sender, amount0Out, amount1Out, data)
            );
            require(ok, "v2callback");
        }
        uint256 bal0 = MockToken(token0).balanceOf(address(this));
        uint256 bal1 = MockToken(token1).balanceOf(address(this));
        require(bal0 * bal1 >= uint256(reserve0) * uint256(reserve1), "k");
        reserve0 = uint112(bal0);
        reserve1 = uint112(bal1);
    }

    function setReserves(uint112 _r0, uint112 _r1) external {
        reserve0 = _r0;
        reserve1 = _r1;
    }
}

/// UniV3-style pool mock (fixed rate).
contract MockV3Pool {
    bytes4 public callback = bytes4(keccak256("uniswapV3SwapCallback(int256,int256,bytes)"));

    function setCallback(bytes4 selector) external { callback = selector; }

    address public token0;
    address public token1;
    uint24 public fee;
    int256 public mockRate;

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
        address tokIn = zeroForOne ? token0 : token1;
        uint256 preIn = MockToken(tokIn).balanceOf(address(this));
        MockToken(zeroForOne ? token1 : token0).transfer(recipient, amtOut);
        (bool ok,) = msg.sender.call(
            abi.encodeWithSelector(callback, amount0, amount1, data)
        );
        require(ok, "callback");
        require(MockToken(tokIn).balanceOf(address(this)) >= preIn + amtIn, "repay");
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
        address tokIn = zeroForOne ? token0 : token1;
        uint256 preIn = MockToken(tokIn).balanceOf(address(this));
        MockToken(zeroForOne ? token1 : token0).transfer(recipient, amtOut);
        (bool ok,) = msg.sender.call(
            abi.encodeWithSignature("algebraSwapCallback(int256,int256,bytes)", amount0, amount1, data)
        );
        require(ok, "callback");
        require(MockToken(tokIn).balanceOf(address(this)) >= preIn + amtIn, "repay");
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

/// ERC-4626 vault mock.
contract MockVault4626 {
    address public asset;
    uint256 public totalAssets;
    uint256 public totalSupply;
    mapping(address => uint256) public balanceOf;

    constructor(address _asset) {
        asset = _asset;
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

/// L1Read precompile stub — supports single uint64 (0x0807/0x0808/0x0809) and (uint64,uint64) BBO (0x080e).
contract MockL1Read {
    uint8  public mode; // 0 = single uint64, 1 = (uint64 bid, uint64 ask)
    uint64 public val0;
    uint64 public val1;

    function setSingle(uint64 _v0) external {
        mode = 0;
        val0 = _v0;
        val1 = 0;
    }

    function setBbo(uint64 _bid, uint64 _ask) external {
        mode = 1;
        val0 = _bid;
        val1 = _ask;
    }

    fallback() external {
        uint8 m = mode;
        uint256 a = uint256(val0);
        uint256 b = uint256(val1);
        assembly {
            mstore(0x00, a)
            if eq(m, 1) {
                mstore(0x20, b)
                return(0x00, 0x40)
            }
            return(0x00, 0x20)
        }
    }
}

/// CoreWriter v1 stub — records raw actions for evm2 test assertions.
contract MockCoreWriter {
    event CoreAction(bytes data);

    uint256 public actionCount;
    bytes   public lastAction;

    function sendRawAction(bytes calldata data) external {
        require(data.length >= 4 && uint8(data[0]) == 1, "bad version");
        actionCount += 1;
        lastAction = data;
        emit CoreAction(data);
    }

    fallback() external payable {
        actionCount += 1;
        lastAction = msg.data;
        emit CoreAction(msg.data);
    }

    receive() external payable {}
}


/// Morpho Blue flash-loan mock (0 bps fee, matches HyperEVM 0x68e37dE8... singleton).
contract MockMorphoBlue {
    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        require(assets > 0, "zero");
        MockToken(token).transfer(msg.sender, assets);
        (bool ok, bytes memory reason) = msg.sender.call(
            abi.encodeWithSignature("onMorphoFlashLoan(uint256,bytes)", assets, data)
        );
        if (!ok) {
            assembly { revert(add(reason, 32), mload(reason)) }
        }
        MockToken(token).transferFrom(msg.sender, address(this), assets);
    }
}

/// HyperLend (Aave V3) flashLoanSimple mock (4 bps premium, matches HyperEVM 0x00A89d7a...).
contract MockHyperLend {
    uint256 public constant PREMIUM_BPS = 4;

    function flashLoanSimple(
        address receiverAddress,
        address asset,
        uint256 amount,
        bytes calldata params,
        uint16
    ) external {
        require(amount > 0, "zero");
        uint256 premium = (amount * PREMIUM_BPS + 9_999) / 10_000;
        MockToken(asset).transfer(receiverAddress, amount);
        (bool ok, bytes memory ret) = receiverAddress.call(
            abi.encodeWithSignature(
                "executeOperation(address,uint256,uint256,address,bytes)",
                asset, amount, premium, msg.sender, params
            )
        );
        require(ok && ret.length >= 32 && abi.decode(ret, (bool)), "hyperlend_cb");
        MockToken(asset).transferFrom(receiverAddress, address(this), amount + premium);
    }
}

/// The liquidation tests use a separate market: it repays half the variable
/// balance and hands 1.1 WHYPE to the liquidator for each 50 USDC of debt.
contract MockLoanMarket {
    address private constant W = 0x5555555555555555555555555555555555555555;
    address private constant D = 0xb88339CB7199b77E23DB6E890353E22632Ba630f;

    function getUserAccountData(address) external pure
        returns (uint256, uint256, uint256, uint256, uint256, uint256)
    {
        return (0, 0, 0, 0, 0, 0.99e18);
    }

    function getReserveData(address asset) external pure returns (uint256[15] memory words) {
        words[10] = uint160(asset);
    }

    function liquidationCall(address collateral, address debt, address, uint256 amount, bool receiveAToken) external {
        require((debt == D || debt == W) && !receiveAToken);
        uint256 paid = amount / 2;
        MockToken(debt).transferFrom(msg.sender, address(this), paid);
        MockToken(collateral).transfer(msg.sender, debt == W ? paid * 11 / 10 : paid * 22_000_000_000);
    }
}

/// Exact-output WHYPE/USDC at 50 USDC per WHYPE, or exact input at 1:1 for
/// the optional collateral conversion. Propagate quote reverts like a V3 pool.
contract MockDebtPool {
    address private constant W = 0x5555555555555555555555555555555555555555;
    address private constant D = 0xb88339CB7199b77E23DB6E890353E22632Ba630f;
    address private constant C = address(0x9999);

    function swap(address to, bool forward, int256 amount, uint160, bytes calldata data)
        external returns (int256 a, int256 b)
    {
        require(forward && amount != 0);
        address pay = amount > 0 ? C : W;
        address take = amount > 0 ? W : D;
        a = amount > 0 ? amount : -amount * 20_000_000_000;
        b = amount > 0 ? -amount : amount;
        uint256 beforeAmount = MockToken(pay).balanceOf(address(this));
        MockToken(take).transfer(to, uint256(-b));
        (bool ok, bytes memory reason) = msg.sender.call(
            abi.encodeWithSignature("uniswapV3SwapCallback(int256,int256,bytes)", a, b, data)
        );
        if (!ok) {
            assembly { revert(add(reason, 32), mload(reason)) }
        }
        require(MockToken(pay).balanceOf(address(this)) == beforeAmount + uint256(a));
    }
}

/// Collateral-first liquidation (no outer flash loan). The borrower has
/// 100 USDC debt against 2.25 WHYPE at 50 USD, LLTV 80%.
contract MockBlueLiquidation {
    struct Params {
        address debt;
        address collateral;
        address oracle;
        address irm;
        uint256 lltv;
    }
    address private constant W = 0x5555555555555555555555555555555555555555;
    address private constant D = 0xb88339CB7199b77E23DB6E890353E22632Ba630f;
    function idToMarketParams(bytes32) external view returns (Params memory) {
        return Params(D, W, address(this), address(0), 0.8e18);
    }
    function price() external pure returns (uint256) { return 5e25; }
    function accrueInterest(Params calldata) external {}
    function market(bytes32) external pure returns (uint128, uint128, uint128, uint128, uint128, uint128) {
        return (0, 0, 100e6, 100e12, 0, 0);
    }
    function position(bytes32, address) external pure returns (uint256, uint128, uint128) {
        return (0, 100e12, 2.25e18);
    }
    function liquidate(Params calldata m, address, uint256 assets, uint256 shares, bytes calldata data)
        external returns (uint256 collateral, uint256 paid)
    {
        require(m.debt == D && m.collateral == W && assets == 0 && shares > 0 && shares <= 100e12);
        paid = shares / 1e6;
        collateral = paid * 22_000_000_000;
        MockToken(W).transfer(msg.sender, collateral);
        (bool ok, bytes memory reason) = msg.sender.call(
            abi.encodeWithSignature("onMorphoLiquidate(uint256,bytes)", paid, data)
        );
        if (!ok) {
            assembly { revert(add(reason, 32), mload(reason)) }
        }
        MockToken(D).transferFrom(msg.sender, address(this), paid);
    }
}

/// Generic Morpho Blue liquidation mock for evm2 FlashLiquidatorHL testing.
/// Sends seized collateral first, invokes onMorphoLiquidate(repaidAssets, data), then pulls repaidAssets.
contract MockMorphoBlueLiq {
    struct MarketParams {
        address loanToken;
        address collateralToken;
        address oracle;
        address irm;
        uint256 lltv;
    }

    uint256 public nextSeized;
    uint256 public nextRepaid;

    function configure(uint256 seized, uint256 repaid) external {
        nextSeized = seized;
        nextRepaid = repaid;
    }

    function liquidate(
        MarketParams calldata mp,
        address,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes calldata data
    ) external returns (uint256 seized, uint256 repaid) {
        require((seizedAssets == 0) != (repaidShares == 0), "xor");
        seized = nextSeized;
        repaid = nextRepaid;
        MockToken(mp.collateralToken).transfer(msg.sender, seized);
        (bool ok, bytes memory reason) = msg.sender.call(
            abi.encodeWithSignature("onMorphoLiquidate(uint256,bytes)", repaid, data)
        );
        if (!ok) {
            assembly { revert(add(reason, 32), mload(reason)) }
        }
        MockToken(mp.loanToken).transferFrom(msg.sender, address(this), repaid);
    }
}
