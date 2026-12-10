// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {
    FlashLiquidator,
    MarketParams,
    PoolKey,
    SwapParams
} from "../src/FlashLiquidator.sol";

interface Vm {
    function etch(address target, bytes calldata newRuntimeBytecode) external;
    function prank(address msgSender) external;
    function deal(address account, uint256 newBalance) external;
    function coinbase(address newCoinbase) external;
    function expectRevert(bytes4 revertData) external;
    function expectRevert(bytes calldata revertData) external;
}

interface ILiqToken {
    function balanceOf(address) external view returns (uint256);
    function transfer(address, uint256) external returns (bool);
    function transferFrom(address, address, uint256) external returns (bool);
    function mint(address, uint256) external;
}

contract LiqMockToken {
    mapping(address => uint256) public balanceOf;
    mapping(address => mapping(address => uint256)) public allowance;

    function mint(address to, uint256 amount) external {
        balanceOf[to] += amount;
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
        require(ok, "eth withdraw");
    }
}

interface IMorphoLiqCb {
    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external;
    function onMorphoFlashLoan(uint256 assets, bytes calldata data) external;
}

contract LiqMockMorpho {
    uint256 public configuredSeized;
    uint256 public configuredRepaid;
    bool public skipCallback;

    function configureLiquidation(uint256 seized, uint256 repaid) external {
        configuredSeized = seized;
        configuredRepaid = repaid;
        skipCallback = false;
    }

    function setSkipCallback(bool skip) external {
        skipCallback = skip;
    }

    function liquidate(
        MarketParams memory marketParams,
        address,
        uint256 seizedAssets,
        uint256 repaidShares,
        bytes memory data
    ) external returns (uint256, uint256) {
        require((seizedAssets == 0) != (repaidShares == 0), "morpho args");
        uint256 seized = configuredSeized;
        uint256 repaid = configuredRepaid;
        ILiqToken(marketParams.collateralToken).transfer(msg.sender, seized);
        if (data.length > 0 && !skipCallback) {
            IMorphoLiqCb(msg.sender).onMorphoLiquidate(repaid, data);
        }
        ILiqToken(marketParams.loanToken).transferFrom(msg.sender, address(this), repaid);
        return (seized, repaid);
    }

    function flashLoan(address token, uint256 assets, bytes calldata data) external {
        ILiqToken(token).transfer(msg.sender, assets);
        if (!skipCallback) {
            IMorphoLiqCb(msg.sender).onMorphoFlashLoan(assets, data);
        }
        ILiqToken(token).transferFrom(msg.sender, address(this), assets);
    }
}

interface IBalCb {
    function receiveFlashLoan(
        address[] calldata tokens,
        uint256[] calldata amounts,
        uint256[] calldata feeAmounts,
        bytes calldata userData
    ) external;
}

contract LiqMockBalancerVault {
    uint256 public flashFee;

    function setFlashFee(uint256 fee) external {
        flashFee = fee;
    }

    function flashLoan(address recipient, address[] calldata tokens, uint256[] calldata amounts, bytes calldata userData)
        external
    {
        uint256 before = ILiqToken(tokens[0]).balanceOf(address(this));
        ILiqToken(tokens[0]).transfer(recipient, amounts[0]);
        uint256[] memory fees = new uint256[](1);
        fees[0] = flashFee;
        IBalCb(recipient).receiveFlashLoan(tokens, amounts, fees, userData);
        require(ILiqToken(tokens[0]).balanceOf(address(this)) >= before + flashFee, "bal not repaid");
    }
}

contract LiqMockAaveV3Pool {
    uint256 public maxDebtToCover;
    uint256 public seizeRateE18;

    function configure(uint256 maxDebt, uint256 rateE18) external {
        maxDebtToCover = maxDebt;
        seizeRateE18 = rateE18;
    }

    function liquidationCall(
        address collateralAsset,
        address debtAsset,
        address,
        uint256 debtToCover,
        bool receiveAToken
    ) external {
        require(!receiveAToken, "no aToken");
        uint256 actualDebt = debtToCover > maxDebtToCover ? maxDebtToCover : debtToCover;
        ILiqToken(debtAsset).transferFrom(msg.sender, address(this), actualDebt);
        uint256 seized = (actualDebt * seizeRateE18) / 1e18;
        ILiqToken(collateralAsset).transfer(msg.sender, seized);
    }
}

contract LiqMockComet {
    uint256 public absorbCount;
    uint256 public maxBaseSpend;
    uint256 public buyRateE18;
    address public baseTokenAddr;

    function setBaseToken(address baseToken) external {
        baseTokenAddr = baseToken;
    }

    function configure(uint256 maxBase, uint256 rateE18) external {
        maxBaseSpend = maxBase;
        buyRateE18 = rateE18;
    }

    function absorb(address, address[] calldata accounts) external {
        absorbCount += accounts.length;
    }

    function buyCollateral(address asset, uint256 minAmount, uint256 baseAmount, address recipient) external {
        uint256 actualBase = baseAmount > maxBaseSpend ? maxBaseSpend : baseAmount;
        uint256 collateralOut = (actualBase * buyRateE18) / 1e18;
        require(collateralOut >= minAmount, "minCollateral");
        ILiqToken(baseTokenAddr).transferFrom(msg.sender, address(this), actualBase);
        ILiqToken(asset).transfer(recipient, collateralOut);
    }
}

contract LiqMockV2Pair {
    address public token0;
    address public token1;
    uint112 private r0;
    uint112 private r1;

    function init(address t0, address t1) external {
        token0 = t0;
        token1 = t1;
    }

    function sync() external {
        r0 = uint112(ILiqToken(token0).balanceOf(address(this)));
        r1 = uint112(ILiqToken(token1).balanceOf(address(this)));
    }

    function getReserves() external view returns (uint112, uint112, uint32) {
        return (r0, r1, 0);
    }

    function swap(uint256 out0, uint256 out1, address to, bytes calldata) external {
        require(out0 > 0 || out1 > 0, "INSUFFICIENT_OUTPUT");
        if (out0 > 0) ILiqToken(token0).transfer(to, out0);
        if (out1 > 0) ILiqToken(token1).transfer(to, out1);
        uint256 b0 = ILiqToken(token0).balanceOf(address(this));
        uint256 b1 = ILiqToken(token1).balanceOf(address(this));
        uint256 in0 = b0 > r0 - out0 ? b0 - (r0 - out0) : 0;
        uint256 in1 = b1 > r1 - out1 ? b1 - (r1 - out1) : 0;
        require(in0 > 0 || in1 > 0, "INSUFFICIENT_INPUT");
        require((b0 * 1000 - in0 * 3) * (b1 * 1000 - in1 * 3) >= uint256(r0) * uint256(r1) * 1_000_000, "K");
        r0 = uint112(b0);
        r1 = uint112(b1);
    }
}

interface IV3SwapCb {
    function uniswapV3SwapCallback(int256 amount0Delta, int256 amount1Delta, bytes calldata data) external;
}

contract LiqMockV3Pool {
    address public token0;
    address public token1;
    uint256 public priceE18;

    function init(address t0, address t1, uint256 p) external {
        token0 = t0;
        token1 = t1;
        priceE18 = p;
    }

    function swap(address recipient, bool zeroForOne, int256 amountSpecified, uint160, bytes calldata data)
        external
        returns (int256 amount0, int256 amount1)
    {
        uint256 amountIn = uint256(amountSpecified);
        uint256 amountOut = zeroForOne ? (amountIn * priceE18) / 1e18 : (amountIn * 1e18) / priceE18;
        (address tIn, address tOut) = zeroForOne ? (token0, token1) : (token1, token0);
        (amount0, amount1) = zeroForOne
            ? (int256(amountIn), -int256(amountOut))
            : (-int256(amountOut), int256(amountIn));
        ILiqToken(tOut).transfer(recipient, amountOut);
        uint256 before = ILiqToken(tIn).balanceOf(address(this));
        IV3SwapCb(msg.sender).uniswapV3SwapCallback(amount0, amount1, data);
        require(ILiqToken(tIn).balanceOf(address(this)) >= before + amountIn, "v3 unpaid");
    }
}

interface IV4UnlockCb {
    function unlockCallback(bytes calldata data) external returns (bytes memory);
}

contract LiqMockPoolManager {
    uint256 public priceE18;
    address private _synced;
    uint256 private _syncedBalance;
    address private _c0;
    address private _c1;
    mapping(address => int256) public delta;

    function setPrice(uint256 p) external {
        priceE18 = p;
    }

    receive() external payable {}

    function unlock(bytes calldata data) external returns (bytes memory result) {
        result = IV4UnlockCb(msg.sender).unlockCallback(data);
        require(delta[_c0] == 0 && delta[_c1] == 0, "unsettled");
    }

    function swap(PoolKey memory key, SwapParams memory params, bytes calldata) external returns (int256) {
        uint256 amountIn = uint256(-params.amountSpecified);
        uint256 amountOut = params.zeroForOne ? (amountIn * priceE18) / 1e18 : (amountIn * 1e18) / priceE18;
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
        _syncedBalance = currency == address(0) ? 0 : ILiqToken(currency).balanceOf(address(this));
    }

    function settle() external payable returns (uint256 paid) {
        address c = _synced;
        paid = c == address(0) ? msg.value : ILiqToken(c).balanceOf(address(this)) - _syncedBalance;
        delta[c] += int256(paid);
        _synced = address(0);
    }

    function take(address currency, address to, uint256 amount) external {
        delta[currency] -= int256(amount);
        if (currency == address(0)) {
            (bool ok,) = to.call{value: amount}("");
            require(ok, "eth take");
        } else {
            ILiqToken(currency).transfer(to, amount);
        }
    }
}

/// Malicious V3 pool that attempts to re-enter FlashLiquidator mid-swap.
contract ReentrantV3Pool {
    address public target;
    bytes public attackCalldata;

    function setAttack(address t, bytes calldata data) external {
        target = t;
        attackCalldata = data;
    }

    function swap(address, bool, int256, uint160, bytes calldata) external returns (int256, int256) {
        (bool ok, bytes memory ret) = target.call(attackCalldata);
        if (!ok) {
            assembly {
                revert(add(ret, 32), mload(ret))
            }
        }
        return (0, 0);
    }
}

contract FlashLiquidatorTest {
    Vm internal constant vm = Vm(0x7109709ECfa91a80626fF3989D68f67F5b1DD12D);

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant MORPHO = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;
    address internal constant AAVE_V3_POOL = 0x87870Bca3F3fD6335C3F4ce8392D69350B4fA4E2;

    address internal constant BUILDER = address(0xB01D);
    address internal constant BORROWER = address(0xB0B);
    address internal constant ATTACKER = address(0xBAD);

    FlashLiquidator internal liq;
    LiqMockToken internal usdc;
    LiqMockToken internal wbtc;
    LiqMockComet internal cometUsdc;
    LiqMockComet internal cometWeth;

    function setUp() public {
        LiqMockToken wethImpl = new LiqMockToken();
        vm.etch(WETH, address(wethImpl).code);
        vm.deal(WETH, 1_000 ether);

        LiqMockMorpho morphoImpl = new LiqMockMorpho();
        vm.etch(MORPHO, address(morphoImpl).code);

        LiqMockBalancerVault balImpl = new LiqMockBalancerVault();
        vm.etch(BALANCER_VAULT, address(balImpl).code);

        LiqMockPoolManager pmImpl = new LiqMockPoolManager();
        vm.etch(POOL_MANAGER, address(pmImpl).code);
        vm.deal(POOL_MANAGER, 1_000 ether);

        LiqMockAaveV3Pool aaveImpl = new LiqMockAaveV3Pool();
        vm.etch(AAVE_V3_POOL, address(aaveImpl).code);

        usdc = new LiqMockToken();
        wbtc = new LiqMockToken();
        cometUsdc = new LiqMockComet();
        cometUsdc.setBaseToken(address(usdc));
        cometWeth = new LiqMockComet();
        cometWeth.setBaseToken(WETH);

        liq = new FlashLiquidator();
        vm.coinbase(BUILDER);
        vm.deal(BUILDER, 0);
    }

    function _v2Step(address pool, address tIn, address tOut, bool zfo)
        internal
        pure
        returns (FlashLiquidator.Step memory s)
    {
        s.kind = 0;
        s.pool = pool;
        s.tokenIn = tIn;
        s.tokenOut = tOut;
        s.zeroForOne = zfo;
        s.fee = 3000;
    }

    function _v3Step(address pool, address tIn, address tOut, bool zfo)
        internal
        pure
        returns (FlashLiquidator.Step memory s)
    {
        s.kind = 1;
        s.pool = pool;
        s.tokenIn = tIn;
        s.tokenOut = tOut;
        s.zeroForOne = zfo;
        s.fee = 500;
    }

    function _assertEq(uint256 a, uint256 b, string memory msgStr) internal pure {
        require(a == b, msgStr);
    }

    // 1. Morpho Blue native flash-liquidation (loan = WETH, no external flash)
    function testMorphoNativeLiquidationWethLoan() public {
        LiqMockV2Pair pair = new LiqMockV2Pair();
        pair.init(address(wbtc), WETH);
        wbtc.mint(address(pair), 100e18);
        LiqMockToken(WETH).mint(address(pair), 1_060e18);
        pair.sync();

        wbtc.mint(MORPHO, 1e18);
        LiqMockMorpho(MORPHO).configureLiquidation(1e18, 10e18);

        MarketParams memory m = MarketParams({
            loanToken: WETH,
            collateralToken: address(wbtc),
            oracle: address(0x1111),
            irm: address(0x2222),
            lltv: 0.86e18
        });

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0] = _v2Step(address(pair), address(wbtc), WETH, true);
        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](0);

        uint256 ownerBefore = LiqMockToken(WETH).balanceOf(address(this));
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0.05e18, 8000, swapSteps, profitSteps);

        _assertEq(LiqMockToken(WETH).balanceOf(MORPHO), 10e18, "morpho repaid");
        uint256 builderEth = BUILDER.balance;
        uint256 ownerGain = LiqMockToken(WETH).balanceOf(address(this)) - ownerBefore;
        require(builderEth > 0.35e18, "builder bid paid");
        require(ownerGain > 0.08e18, "owner profit paid");
        uint256 totalProfit = builderEth + ownerGain;
        _assertEq(builderEth, (totalProfit * 8000) / 10_000, "80/20 bid split");
        _assertEq(LiqMockToken(WETH).balanceOf(address(liq)), 0, "no weth dust");
        _assertEq(wbtc.balanceOf(address(liq)), 0, "no wbtc dust");
    }

    // 2. Morpho Blue native flash-liquidation (loan = USDC, surplus -> WETH)
    function testMorphoNativeLiquidationUsdcLoanWithProfitSwap() public {
        LiqMockV3Pool v3CollToUsdc = new LiqMockV3Pool();
        v3CollToUsdc.init(address(wbtc), address(usdc), 63_000e18);
        usdc.mint(address(v3CollToUsdc), 100_000e18);

        LiqMockV3Pool v3UsdcToWeth = new LiqMockV3Pool();
        v3UsdcToWeth.init(WETH, address(usdc), 3_000e18);
        LiqMockToken(WETH).mint(address(v3UsdcToWeth), 100e18);

        wbtc.mint(MORPHO, 1e18);
        LiqMockMorpho(MORPHO).configureLiquidation(1e18, 60_000e18);

        MarketParams memory m = MarketParams({
            loanToken: address(usdc),
            collateralToken: address(wbtc),
            oracle: address(0x1111),
            irm: address(0x2222),
            lltv: 0.86e18
        });

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0] = _v3Step(address(v3CollToUsdc), address(wbtc), address(usdc), true);
        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](1);
        profitSteps[0] = _v3Step(address(v3UsdcToWeth), address(usdc), WETH, false);

        liq.executeMorphoLiquidation(m, BORROWER, 0, 60_000e18, 0.1e18, 9000, swapSteps, profitSteps);

        _assertEq(usdc.balanceOf(MORPHO), 60_000e18, "morpho usdc repaid");
        _assertEq(BUILDER.balance, 0.9e18, "builder 0.9 ETH");
        _assertEq(LiqMockToken(WETH).balanceOf(address(this)), 0.1e18, "owner 0.1 WETH");
    }

    // 3. Morpho Blue liquidation with bidBps = 0 and empty profitSteps
    function testMorphoNativeLiquidationNoBidTakesLoanToken() public {
        LiqMockV3Pool v3CollToUsdc = new LiqMockV3Pool();
        v3CollToUsdc.init(address(wbtc), address(usdc), 62_000e18);
        usdc.mint(address(v3CollToUsdc), 100_000e18);

        wbtc.mint(MORPHO, 1e18);
        LiqMockMorpho(MORPHO).configureLiquidation(1e18, 60_000e18);

        MarketParams memory m = MarketParams({
            loanToken: address(usdc),
            collateralToken: address(wbtc),
            oracle: address(0x1111),
            irm: address(0x2222),
            lltv: 0.86e18
        });

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0] = _v3Step(address(v3CollToUsdc), address(wbtc), address(usdc), true);
        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](0);

        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 1_500e18, 0, swapSteps, profitSteps);

        _assertEq(usdc.balanceOf(MORPHO), 60_000e18, "morpho repaid");
        _assertEq(usdc.balanceOf(address(this)), 2_000e18, "owner received usdc profit");
        _assertEq(BUILDER.balance, 0, "no builder bid");
    }

    // 4. Aave V3 liquidation via Morpho Blue flashloan (USDC debt, WETH coll)
    function testAaveV3LiquidationViaMorphoFlash() public {
        usdc.mint(MORPHO, 50_000e18);
        LiqMockToken(WETH).mint(AAVE_V3_POOL, 20e18);
        LiqMockAaveV3Pool(AAVE_V3_POOL).configure(30_000e18, 350_000_000_000_000);

        LiqMockV3Pool v3 = new LiqMockV3Pool();
        v3.init(WETH, address(usdc), 3_000e18);
        usdc.mint(address(v3), 100_000e18);
        LiqMockToken(WETH).mint(address(v3), 100e18);

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0] = _v3Step(address(v3), WETH, address(usdc), true);
        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](1);
        profitSteps[0] = _v3Step(address(v3), address(usdc), WETH, false);

        liq.executeAaveV3Liquidation(0, WETH, address(usdc), BORROWER, 30_000e18, 0.05e18, 8000, swapSteps, profitSteps);

        _assertEq(usdc.balanceOf(MORPHO), 50_000e18, "morpho flash repaid");
        _assertEq(usdc.balanceOf(AAVE_V3_POOL), 30_000e18, "aave debt covered");
        _assertEq(BUILDER.balance, 0.4e18, "builder 0.4 ETH");
        _assertEq(LiqMockToken(WETH).balanceOf(address(this)), 0.1e18, "owner 0.1 WETH");
    }

    // 5. Aave V3 liquidation via Balancer V2 flashloan + partial cover + UniV4
    function testAaveV3LiquidationViaBalancerFlashPartialCoverAndV4() public {
        LiqMockToken(WETH).mint(BALANCER_VAULT, 100e18);
        LiqMockBalancerVault(BALANCER_VAULT).setFlashFee(0.01e18);

        wbtc.mint(AAVE_V3_POOL, 20e18);
        LiqMockAaveV3Pool(AAVE_V3_POOL).configure(8e18, 1.05e18);

        LiqMockPoolManager(payable(POOL_MANAGER)).setPrice(1e18);
        PoolKey memory key = PoolKey({
            currency0: address(0),
            currency1: address(wbtc),
            fee: 500,
            tickSpacing: 10,
            hooks: address(0)
        });
        bytes32 poolId = keccak256(abi.encode(key));

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0].kind = 2;
        swapSteps[0].pool = POOL_MANAGER;
        swapSteps[0].poolId = poolId;
        swapSteps[0].tokenIn = address(wbtc);
        swapSteps[0].tokenOut = WETH;
        swapSteps[0].zeroForOne = false;
        swapSteps[0].fee = 500;
        swapSteps[0].tickSpacing = 10;
        swapSteps[0].flags = 4;

        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](0);

        liq.executeAaveV3Liquidation(1, address(wbtc), WETH, BORROWER, 10e18, 0.05e18, 5000, swapSteps, profitSteps);

        _assertEq(LiqMockToken(WETH).balanceOf(BALANCER_VAULT), 100.01e18, "balancer repaid with fee");
        _assertEq(LiqMockToken(WETH).balanceOf(AAVE_V3_POOL), 8e18, "aave partial debt covered");
        _assertEq(BUILDER.balance, 0.195e18, "builder 50% of 0.39 ETH");
        _assertEq(LiqMockToken(WETH).balanceOf(address(this)), 0.195e18, "owner 50% of 0.39 WETH");
    }

    // 6. Compound V3 (Comet USDC) absorb + buyCollateral via Morpho flashloan
    function testCometLiquidationAbsorbAndBuyViaMorphoFlash() public {
        usdc.mint(MORPHO, 100_000e18);
        LiqMockToken(WETH).mint(address(cometUsdc), 50e18);
        cometUsdc.configure(10_000e18, 345_000_000_000_000);

        LiqMockV3Pool v3 = new LiqMockV3Pool();
        v3.init(WETH, address(usdc), 3_000e18);
        usdc.mint(address(v3), 100_000e18);
        LiqMockToken(WETH).mint(address(v3), 100e18);

        address[] memory accounts = new address[](2);
        accounts[0] = BORROWER;
        accounts[1] = address(0xC0C);

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0] = _v3Step(address(v3), WETH, address(usdc), true);
        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](1);
        profitSteps[0] = _v3Step(address(v3), address(usdc), WETH, false);

        liq.executeCometLiquidation(
            0,
            address(cometUsdc),
            WETH,
            address(usdc),
            accounts,
            10_000e18,
            3.4e18,
            0.01e18,
            7500,
            swapSteps,
            profitSteps
        );

        _assertEq(cometUsdc.absorbCount(), 2, "absorbed 2 accounts");
        _assertEq(usdc.balanceOf(MORPHO), 100_000e18, "morpho flash repaid");
        _assertEq(usdc.balanceOf(address(cometUsdc)), 10_000e18, "comet received base");
        require(BUILDER.balance > 0.08e18, "builder bid paid");
        require(LiqMockToken(WETH).balanceOf(address(this)) > 0.025e18, "owner profit paid");
    }

    // 7. Compound V3 (Comet WETH) already absorbed via Balancer flashloan
    function testCometLiquidationAlreadyAbsorbedViaBalancerFlash() public {
        LiqMockToken(WETH).mint(BALANCER_VAULT, 100e18);
        wbtc.mint(address(cometWeth), 20e18);
        cometWeth.configure(10e18, 1.04e18);

        LiqMockV3Pool v3 = new LiqMockV3Pool();
        v3.init(address(wbtc), WETH, 1e18);
        LiqMockToken(WETH).mint(address(v3), 50e18);

        address[] memory emptyAccounts = new address[](0);
        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](1);
        swapSteps[0] = _v3Step(address(v3), address(wbtc), WETH, true);
        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](0);

        liq.executeCometLiquidation(
            1, address(cometWeth), address(wbtc), WETH, emptyAccounts, 10e18, 10.3e18, 0.05e18, 8000, swapSteps, profitSteps
        );

        _assertEq(cometWeth.absorbCount(), 0, "no absorb called");
        _assertEq(LiqMockToken(WETH).balanceOf(BALANCER_VAULT), 100e18, "balancer repaid");
        _assertEq(BUILDER.balance, 0.32e18, "builder 0.32 ETH");
        _assertEq(LiqMockToken(WETH).balanceOf(address(this)), 0.08e18, "owner 0.08 WETH");
    }

    // 8. Access control: NotOwner reverts
    function testRevertNotOwner() public {
        MarketParams memory m = MarketParams(WETH, address(wbtc), address(1), address(2), 0.86e18);
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        FlashLiquidator.Step[] memory p = new FlashLiquidator.Step[](0);
        address[] memory acc = new address[](0);

        vm.prank(ATTACKER);
        vm.expectRevert(FlashLiquidator.NotOwner.selector);
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0, 0, s, p);

        vm.prank(ATTACKER);
        vm.expectRevert(FlashLiquidator.NotOwner.selector);
        liq.executeAaveV3Liquidation(0, address(wbtc), WETH, BORROWER, 1e18, 0, 0, s, p);

        vm.prank(ATTACKER);
        vm.expectRevert(FlashLiquidator.NotOwner.selector);
        liq.executeCometLiquidation(0, address(cometWeth), address(wbtc), WETH, acc, 1e18, 0, 0, 0, s, p);

        vm.prank(ATTACKER);
        vm.expectRevert(FlashLiquidator.NotOwner.selector);
        liq.rescue(WETH, ATTACKER, 1);
    }

    // 9. BadBid reverts
    function testRevertBadBid() public {
        MarketParams memory mWeth = MarketParams(WETH, address(wbtc), address(1), address(2), 0.86e18);
        MarketParams memory mUsdc = MarketParams(address(usdc), address(wbtc), address(1), address(2), 0.86e18);
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        s[0] = _v3Step(address(0x99), address(wbtc), WETH, true);
        FlashLiquidator.Step[] memory p = new FlashLiquidator.Step[](0);

        vm.expectRevert(FlashLiquidator.BadBid.selector);
        liq.executeMorphoLiquidation(mWeth, BORROWER, 1e18, 0, 0, 10_001, s, p);

        s[0].tokenOut = address(usdc);
        vm.expectRevert(FlashLiquidator.BadBid.selector);
        liq.executeMorphoLiquidation(mUsdc, BORROWER, 1e18, 0, 0, 5000, s, p);
    }

    // 10. Unauthorized callbacks & stray ETH revert with BadCaller
    function testRevertUnauthorizedCallbacks() public {
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.onMorphoLiquidate(1e18, "");

        vm.prank(MORPHO);
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.onMorphoLiquidate(1e18, "");

        vm.prank(MORPHO);
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.onMorphoFlashLoan(1e18, "");

        address[] memory toks = new address[](1);
        uint256[] memory amts = new uint256[](1);
        vm.prank(BALANCER_VAULT);
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.receiveFlashLoan(toks, amts, amts, "");

        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.uniswapV3SwapCallback(1, -1, abi.encode(WETH));

        vm.prank(POOL_MANAGER);
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.unlockCallback("");

        vm.deal(address(this), 1 ether);
        (bool ok,) = address(liq).call{value: 0.1 ether}("");
        require(!ok, "stray eth must revert");
    }

    // 11. Reentrancy attempts mid-swap revert cleanly
    function testRevertReentrancyMidRoute() public {
        ReentrantV3Pool evil = new ReentrantV3Pool();
        wbtc.mint(MORPHO, 1e18);
        LiqMockMorpho(MORPHO).configureLiquidation(1e18, 10e18);

        MarketParams memory m = MarketParams(WETH, address(wbtc), address(1), address(2), 0.86e18);
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        s[0] = _v3Step(address(evil), address(wbtc), WETH, true);
        FlashLiquidator.Step[] memory p = new FlashLiquidator.Step[](0);

        evil.setAttack(address(liq), abi.encodeWithSelector(FlashLiquidator.onMorphoLiquidate.selector, 1e18, bytes("")));
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0, 0, s, p);

        evil.setAttack(address(liq), abi.encodeWithSelector(FlashLiquidator.rescue.selector, WETH, ATTACKER, 1));
        vm.expectRevert(FlashLiquidator.NotOwner.selector);
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0, 0, s, p);

        // Also test owner-originated reentrancy via malicious owner contract.
        ReentrantOwnerHarness harness = new ReentrantOwnerHarness();
        wbtc.mint(MORPHO, 1e18);
        vm.expectRevert(FlashLiquidator.Reentrant.selector);
        harness.runReentrantAttack(m, address(wbtc), WETH);
    }

    // 12. InsufficientProfit reverts (underwater swap OR below minProfit)
    function testRevertInsufficientProfit() public {
        LiqMockV3Pool badPool = new LiqMockV3Pool();
        badPool.init(address(wbtc), WETH, 9.5e18);
        LiqMockToken(WETH).mint(address(badPool), 100e18);

        wbtc.mint(MORPHO, 1e18);
        LiqMockMorpho(MORPHO).configureLiquidation(1e18, 10e18);

        MarketParams memory m = MarketParams(WETH, address(wbtc), address(1), address(2), 0.86e18);
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        s[0] = _v3Step(address(badPool), address(wbtc), WETH, true);
        FlashLiquidator.Step[] memory p = new FlashLiquidator.Step[](0);

        vm.expectRevert(abi.encodeWithSelector(FlashLiquidator.InsufficientProfit.selector, 9.5e18, 10e18, 0.1e18));
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0.1e18, 0, s, p);

        LiqMockV3Pool tightPool = new LiqMockV3Pool();
        tightPool.init(address(wbtc), WETH, 10.5e18);
        LiqMockToken(WETH).mint(address(tightPool), 100e18);
        s[0] = _v3Step(address(tightPool), address(wbtc), WETH, true);

        vm.expectRevert(abi.encodeWithSelector(FlashLiquidator.InsufficientProfit.selector, 10.5e18, 10e18, 0.1e18));
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0.1e18, 9000, s, p);
    }

    // 13. ZeroLiquidation, BadRoute, and BadFlashSource reverts
    function testRevertValidationErrors() public {
        MarketParams memory m = MarketParams(WETH, address(wbtc), address(1), address(2), 0.86e18);
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        s[0] = _v3Step(address(0x99), address(wbtc), WETH, true);
        FlashLiquidator.Step[] memory empty = new FlashLiquidator.Step[](0);

        vm.expectRevert(FlashLiquidator.ZeroLiquidation.selector);
        liq.executeMorphoLiquidation(m, BORROWER, 0, 0, 0, 0, s, empty);

        vm.expectRevert(FlashLiquidator.ZeroLiquidation.selector);
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 1e18, 0, 0, s, empty);

        vm.expectRevert(FlashLiquidator.BadRoute.selector);
        liq.executeMorphoLiquidation(m, BORROWER, 1e18, 0, 0, 0, empty, empty);

        vm.expectRevert(FlashLiquidator.BadFlashSource.selector);
        liq.executeAaveV3Liquidation(2, address(wbtc), WETH, BORROWER, 1e18, 0, 0, s, empty);

        vm.expectRevert(FlashLiquidator.ZeroLiquidation.selector);
        liq.executeAaveV3Liquidation(0, address(wbtc), WETH, BORROWER, 0, 0, 0, s, empty);

        address[] memory acc = new address[](0);
        vm.expectRevert(FlashLiquidator.ZeroLiquidation.selector);
        liq.executeCometLiquidation(0, address(0), address(wbtc), WETH, acc, 1e18, 0, 0, 0, s, empty);
    }

    // 14. Owner rescue of ERC20 and ETH
    function testRescueErc20AndEth() public {
        usdc.mint(address(liq), 500e18);
        vm.deal(address(liq), 2 ether);

        liq.rescue(address(usdc), address(0xCAFE), 500e18);
        _assertEq(usdc.balanceOf(address(0xCAFE)), 500e18, "erc20 rescued");

        liq.rescue(address(0), address(0xCAFE), 2 ether);
        _assertEq(address(0xCAFE).balance, 2 ether, "eth rescued");
    }
}

/// Owner contract that also acts as a malicious V3 pool to test _phase != 0 Reentrant() directly.
contract ReentrantOwnerHarness {
    FlashLiquidator public liq;
    MarketParams public savedMarket;

    constructor() {
        liq = new FlashLiquidator();
    }

    function runReentrantAttack(MarketParams memory m, address wbtc, address weth) external {
        savedMarket = m;
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        s[0].kind = 1;
        s[0].pool = address(this);
        s[0].tokenIn = wbtc;
        s[0].tokenOut = weth;
        s[0].zeroForOne = true;
        s[0].fee = 500;
        FlashLiquidator.Step[] memory empty = new FlashLiquidator.Step[](0);
        liq.executeMorphoLiquidation(m, address(0xB0B), 1e18, 0, 0, 0, s, empty);
    }

    function swap(address, bool, int256, uint160, bytes calldata) external returns (int256, int256) {
        FlashLiquidator.Step[] memory s = new FlashLiquidator.Step[](1);
        s[0].kind = 1;
        s[0].pool = address(this);
        s[0].tokenIn = savedMarket.collateralToken;
        s[0].tokenOut = savedMarket.loanToken;
        s[0].zeroForOne = true;
        FlashLiquidator.Step[] memory empty = new FlashLiquidator.Step[](0);
        // msg.sender to liq is address(this) == liq.owner(), so NotOwner passes and _phase != 0 triggers Reentrant()!
        liq.executeMorphoLiquidation(savedMarket, address(0xB0B), 1e18, 0, 0, 0, s, empty);
        return (0, 0);
    }
}
