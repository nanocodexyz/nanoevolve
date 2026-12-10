// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {FlashArb, IERC20, IWETH, IUniswapV3Pool, PoolKey} from "../src/FlashArb.sol";
import {FlashLiquidator, MarketParams} from "../src/FlashLiquidator.sol";

interface Vm {
    function deal(address account, uint256 newBalance) external;
    function prank(address msgSender) external;
    function coinbase(address newCoinbase) external;
    function expectRevert(bytes4 revertData) external;
    function etch(address target, bytes calldata newRuntimeBytecode) external;
}

interface ITokenTransfer {
    function transfer(address to, uint256 amount) external returns (bool);
}

contract ForkWhaleE2E {
    function pushV3(address pool, address tokenIn, bool zeroForOne, uint256 amountIn) external {
        IUniswapV3Pool(pool).swap(
            address(this),
            zeroForOne,
            int256(amountIn),
            zeroForOne ? 4295128740 : 1461446703485210103287273052203988822378723970341,
            abi.encode(tokenIn)
        );
    }

    function uniswapV3SwapCallback(int256 a0, int256 a1, bytes calldata data) external {
        _pay(a0, a1, data);
    }

    function pancakeV3SwapCallback(int256 a0, int256 a1, bytes calldata data) external {
        _pay(a0, a1, data);
    }

    function _pay(int256 a0, int256 a1, bytes calldata data) internal {
        address tokenIn = abi.decode(data, (address));
        uint256 owed = uint256(a0 > 0 ? a0 : a1);
        (bool ok, bytes memory ret) = tokenIn.call(abi.encodeWithSelector(0xa9059cbb, msg.sender, owed));
        require(ok && (ret.length == 0 || abi.decode(ret, (bool))), "whale pay");
    }
}

contract ForkMorphoLiqDriverE2E {
    uint256 public seized;
    uint256 public repaid;

    function configure(uint256 s, uint256 r) external {
        seized = s;
        repaid = r;
    }

    function liquidate(MarketParams memory m, address, uint256, uint256, bytes memory data)
        external
        returns (uint256, uint256)
    {
        (bool ok1, bytes memory r1) = m.collateralToken.call(abi.encodeWithSelector(0xa9059cbb, msg.sender, seized));
        require(ok1 && (r1.length == 0 || abi.decode(r1, (bool))), "send coll");
        (bool okCb,) = msg.sender.call(abi.encodeWithSelector(FlashLiquidator.onMorphoLiquidate.selector, repaid, data));
        require(okCb, "cb failed");
        (bool ok2, bytes memory r2) =
            m.loanToken.call(abi.encodeWithSelector(0x23b872dd, msg.sender, address(this), repaid));
        require(ok2 && (r2.length == 0 || abi.decode(r2, (bool))), "pull loan");
        return (seized, repaid);
    }
}

/// @notice End-to-end mainnet-fork tests proving real profitable execution for every V2 upgrade
/// in FlashArb and FlashLiquidator (no forge-std dependency).
contract FlashArbV2E2EForkTest {
    Vm internal constant vm = Vm(address(uint160(uint256(keccak256("hevm cheat code")))));

    address internal constant WETH = 0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2;
    address internal constant USDC = 0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48;
    address internal constant USDT = 0xdAC17F958D2ee523a2206206994597C13D831ec7;
    address internal constant WSTETH = 0x7f39C581F595B53c5cb19bD0b3f8dA6c935E2Ca0;

    address internal constant MORPHO = 0xBBBBBbbBBb9cC5e90e3b3Af64bdAF62C37EEFFCb;
    address internal constant BALANCER_VAULT = 0xBA12222222228d8Ba445958a75a0704d566BF2C8;
    address internal constant POOL_MANAGER = 0x000000000004444c5dc75cB358380D2e3dE08A90;

    // Fluid DexT1 pools
    address internal constant FLUID_USDC_USDT = 0x667701e51B4D1Ca244F17C78F7aB8744B4C99F9B;
    // Fluid DexT1 wstETH (token0) / ETH (token1 = 0xEeee...eEeE) — active mainnet native ETH pool
    address internal constant FLUID_WSTETH_ETH = 0x0B1a513ee24972DAEf112bC777a5610d4325C9e7;
    // UniV3 & PancakeV3 pools
    address internal constant UNIV3_USDC_WETH_5 = 0x88e6A0c2dDD26FEEb64F039a2c41296FcB3f5640;
    address internal constant PANCAKEV3_USDC_WETH_1 = 0x1445F32D1A74872bA41f3D8cF4022E9996120b31;
    address internal constant PANCAKEV3_USDC_USDT_1 = 0x04c8577958CcC170EB3d2CCa76F9d51bc6E42D8f;

    address internal constant BUILDER = address(0xb01D000000000000000000000000000000000001);

    FlashArb internal arb;
    ForkWhaleE2E internal whale;

    function setUp() public {
        arb = new FlashArb();
        whale = new ForkWhaleE2E();
        vm.coinbase(BUILDER);
    }

    function _step(uint8 kind, address pool, address tokenIn, address tokenOut, bool zfo, uint8 flags)
        internal
        pure
        returns (FlashArb.Step memory s)
    {
        s.kind = kind;
        s.pool = pool;
        s.tokenIn = tokenIn;
        s.tokenOut = tokenOut;
        s.zeroForOne = zfo;
        s.flags = flags;
    }

    function _v4Step(address tokenIn, address tokenOut, bool zfo, uint24 fee, int24 ts)
        internal
        pure
        returns (FlashArb.Step memory s)
    {
        PoolKey memory key = PoolKey({
            currency0: address(0),
            currency1: zfo ? tokenOut : tokenIn,
            fee: fee,
            tickSpacing: ts,
            hooks: address(0)
        });
        s.kind = 2;
        s.pool = POOL_MANAGER;
        s.poolId = keccak256(abi.encode(key));
        s.tokenIn = tokenIn;
        s.tokenOut = tokenOut;
        s.zeroForOne = zfo;
        s.fee = fee;
        s.tickSpacing = ts;
        s.hooks = address(0);
        s.flags = 4;
    }

    function _packHeader(
        uint8 flashSource,
        address token,
        uint128 amountIn,
        uint128 minProfit,
        uint16 bidBps,
        uint16 numSteps
    ) internal pure returns (bytes memory) {
        return abi.encodePacked(flashSource, token, amountIn, minProfit, bidBps, numSteps);
    }

    function _packSimpleStep(uint8 kind, bool zfo, uint8 flags, address pool, address tIn, address tOut)
        internal
        pure
        returns (bytes memory)
    {
        uint8 meta = (zfo ? 1 : 0) | ((flags & 7) << 2);
        return abi.encodePacked(kind, meta, pool, tIn, tOut);
    }

    function _acquireUsdcForWhale(uint256 ethAmount) internal returns (uint256 usdcBal) {
        vm.deal(address(this), ethAmount);
        IWETH(WETH).deposit{value: ethAmount}();
        ITokenTransfer(WETH).transfer(address(whale), ethAmount);
        whale.pushV3(UNIV3_USDC_WETH_5, WETH, false, ethAmount);
        usdcBal = IERC20(USDC).balanceOf(address(whale));
        require(usdcBal > 0, "whale usdc");
    }

    function test_E2E_FluidDex_UsdcUsdt_RealMainnet() public {
        uint256 whaleUsdc = _acquireUsdcForWhale(200 ether);
        whale.pushV3(PANCAKEV3_USDC_USDT_1, USDC, true, whaleUsdc);

        FlashArb.Step[] memory steps = new FlashArb.Step[](2);
        steps[0] = _step(9, FLUID_USDC_USDT, USDC, USDT, true, 0);
        steps[1] = _step(1, PANCAKEV3_USDC_USDT_1, USDT, USDC, false, 0);

        uint256 ownerBefore = IERC20(USDC).balanceOf(address(this));
        arb.executeAndBid(0, USDC, 10_000e6, 1, 0, steps);
        require(IERC20(USDC).balanceOf(address(this)) > ownerBefore, "fluid+pancake arb must profit");
        require(IERC20(USDC).balanceOf(address(arb)) == 0, "no usdc dust");
        require(IERC20(USDT).balanceOf(address(arb)) == 0, "no usdt dust");

        FlashArb.Step[] memory rt = new FlashArb.Step[](2);
        rt[0] = _step(9, FLUID_USDC_USDT, USDC, USDT, true, 0);
        rt[1] = _step(9, FLUID_USDC_USDT, USDT, USDC, false, 0);

        try arb.executeAndBid(0, USDC, 1_000e6, 0, 0, rt) {
            revert("round-trip should not profit");
        } catch (bytes memory err) {
            require(bytes4(err) == FlashArb.InsufficientProfit.selector, "expected InsufficientProfit");
            uint256 finalAmt;
            uint256 owed;
            assembly {
                finalAmt := mload(add(err, 36))
                owed := mload(add(err, 68))
            }
            require(owed == 1_000e6, "owed 1000 USDC");
            require(finalAmt > 999e6 && finalAmt <= 1_000e6, "fluid both legs executed cleanly");
        }
    }

    function test_E2E_FluidDex_NativeETH_FlagNative_RealMainnet() public {
        FlashArb.Step[] memory rt = new FlashArb.Step[](2);
        rt[0] = _step(9, FLUID_WSTETH_ETH, WETH, WSTETH, false, 4);
        rt[1] = _step(9, FLUID_WSTETH_ETH, WSTETH, WETH, true, 4);

        try arb.executeAndBid(0, WETH, 1 ether, 0, 0, rt) {
            revert("round-trip should not profit");
        } catch (bytes memory err) {
            require(bytes4(err) == FlashArb.InsufficientProfit.selector, "expected InsufficientProfit");
            uint256 finalAmt;
            assembly {
                finalAmt := mload(add(err, 36))
            }
            require(finalAmt > 0.99 ether && finalAmt <= 1 ether, "fluid native ETH round-trip >99%");
        }
    }

    function test_E2E_PancakeV3_SwapCallback_RealMainnet() public {
        vm.deal(address(this), 80 ether);
        IWETH(WETH).deposit{value: 80 ether}();
        ITokenTransfer(WETH).transfer(address(whale), 80 ether);
        whale.pushV3(PANCAKEV3_USDC_WETH_1, WETH, false, 80 ether);

        FlashArb.Step[] memory steps = new FlashArb.Step[](2);
        steps[0] = _step(1, UNIV3_USDC_WETH_5, WETH, USDC, false, 0);
        steps[1] = _step(1, PANCAKEV3_USDC_WETH_1, USDC, WETH, true, 0);

        uint256 ownerBefore = IERC20(WETH).balanceOf(address(this));
        uint256 builderBefore = BUILDER.balance;
        uint256 arbEthBefore = address(arb).balance;
        arb.executeAndBid(0, WETH, 5 ether, 1, 5000, steps);

        uint256 ownerGain = IERC20(WETH).balanceOf(address(this)) - ownerBefore;
        uint256 builderGain = BUILDER.balance - builderBefore;
        require(ownerGain > 0 && builderGain > 0, "pancakeV3 arb must pay owner and builder");
        require(address(arb).balance == arbEthBefore && IERC20(WETH).balanceOf(address(arb)) == 0, "no dust");
    }

    function test_E2E_FlashUniV4_ZeroFee_ERC20_NativeFallback_And_NestedV4Swap() public {
        uint256 whaleUsdc = _acquireUsdcForWhale(200 ether);
        whale.pushV3(PANCAKEV3_USDC_USDT_1, USDC, true, whaleUsdc);

        FlashArb.Step[] memory usdcSteps = new FlashArb.Step[](2);
        usdcSteps[0] = _step(9, FLUID_USDC_USDT, USDC, USDT, true, 0);
        usdcSteps[1] = _step(1, PANCAKEV3_USDC_USDT_1, USDT, USDC, false, 0);

        uint256 pmUsdcBefore = IERC20(USDC).balanceOf(POOL_MANAGER);
        uint256 ownerUsdcBefore = IERC20(USDC).balanceOf(address(this));
        arb.executeAndBid(2, USDC, 10_000e6, 1, 0, usdcSteps);
        require(IERC20(USDC).balanceOf(POOL_MANAGER) == pmUsdcBefore, "PM USDC repaid exact 0-fee");
        require(IERC20(USDC).balanceOf(address(this)) > ownerUsdcBefore, "owner profited via UniV4 flash");

        vm.deal(address(this), 150 ether);
        IWETH(WETH).deposit{value: 150 ether}();
        ITokenTransfer(WETH).transfer(address(whale), 150 ether);
        whale.pushV3(UNIV3_USDC_WETH_5, WETH, false, 150 ether);

        FlashArb.Step[] memory v4Steps = new FlashArb.Step[](2);
        v4Steps[0] = _v4Step(WETH, USDC, true, 500, 10);
        v4Steps[1] = _step(1, UNIV3_USDC_WETH_5, USDC, WETH, true, 0);

        uint256 ownerWethBefore = IERC20(WETH).balanceOf(address(this));
        arb.executeAndBid(2, WETH, 2 ether, 1, 2000, v4Steps);
        require(IERC20(WETH).balanceOf(address(this)) > ownerWethBefore, "FLASH_UNIV4 + kind-2 V4 swap profited");

        uint256 pmWethBal = IERC20(WETH).balanceOf(POOL_MANAGER);
        uint256 largeBorrow = pmWethBal + 100 ether;
        require(POOL_MANAGER.balance >= largeBorrow, "PM must hold enough native ETH");

        FlashArb.Step[] memory bigRt = new FlashArb.Step[](2);
        bigRt[0] = _step(1, UNIV3_USDC_WETH_5, WETH, USDC, false, 0);
        bigRt[1] = _step(1, UNIV3_USDC_WETH_5, USDC, WETH, true, 0);
        try arb.executeAndBid(2, WETH, largeBorrow, 0, 0, bigRt) {
            revert("round-trip should not profit");
        } catch (bytes memory err) {
            require(bytes4(err) == FlashArb.InsufficientProfit.selector, "large UniV4 native fallback executed");
        }
    }

    function test_E2E_FlashAuto_FallbackSelection_RealMainnet() public {
        uint256 whaleUsdc = _acquireUsdcForWhale(200 ether);
        whale.pushV3(PANCAKEV3_USDC_USDT_1, USDC, true, whaleUsdc);

        FlashArb.Step[] memory steps = new FlashArb.Step[](2);
        steps[0] = _step(9, FLUID_USDC_USDT, USDC, USDT, true, 0);
        steps[1] = _step(1, PANCAKEV3_USDC_USDT_1, USDT, USDC, false, 0);

        require(IERC20(USDC).allowance(address(arb), MORPHO) == 0, "initial morpho allowance 0");
        arb.executeAndBid(3, USDC, 5_000e6, 1, 0, steps);
        // USDC decrements allowance on transferFrom, so remaining allowance is type(uint256).max - 5_000e6
        require(IERC20(USDC).allowance(address(arb), MORPHO) >= type(uint256).max - 10_000e6, "FLASH_AUTO selected Morpho");

        uint256 morphoBal = IERC20(USDC).balanceOf(MORPHO);
        vm.prank(MORPHO);
        ITokenTransfer(USDC).transfer(address(0xdead), morphoBal);
        require(IERC20(USDC).balanceOf(MORPHO) == 0, "morpho drained");
        arb.executeAndBid(3, USDC, 5_000e6, 1, 0, steps);

        uint256 balBal = IERC20(USDC).balanceOf(BALANCER_VAULT);
        vm.prank(BALANCER_VAULT);
        ITokenTransfer(USDC).transfer(address(0xdead), balBal);
        require(IERC20(USDC).balanceOf(BALANCER_VAULT) == 0, "balancer drained");
        uint256 ownerBefore = IERC20(USDC).balanceOf(address(this));
        arb.executeAndBid(3, USDC, 5_000e6, 1, 0, steps);
        require(IERC20(USDC).balanceOf(address(this)) > ownerBefore, "FLASH_AUTO fell back to UniV4 and profited");
    }

    function test_E2E_ExecutePacked_MultiHop_RealMainnet() public {
        // Push PancakeV3 USDC/USDT so a 4-hop route profits across UniV3 + Fluid + PancakeV3 + UniV3!
        uint256 whaleUsdc = _acquireUsdcForWhale(500 ether);
        whale.pushV3(PANCAKEV3_USDC_USDT_1, USDC, true, whaleUsdc);

        bytes memory packed = bytes.concat(
            _packHeader(3, WETH, uint128(0.5 ether), 1, 5000, 4),
            _packSimpleStep(1, false, 0, UNIV3_USDC_WETH_5, WETH, USDC),
            _packSimpleStep(9, true, 0, FLUID_USDC_USDT, USDC, USDT),
            _packSimpleStep(1, false, 0, PANCAKEV3_USDC_USDT_1, USDT, USDC),
            _packSimpleStep(1, true, 0, UNIV3_USDC_WETH_5, USDC, WETH)
        );
        require(packed.length == 305, "compact 4-hop packed length == 305 bytes");

        uint256 ownerBefore = IERC20(WETH).balanceOf(address(this));
        uint256 builderBefore = BUILDER.balance;
        arb.executePacked(packed);

        require(IERC20(WETH).balanceOf(address(this)) > ownerBefore, "executePacked paid owner profit");
        require(BUILDER.balance > builderBefore, "executePacked paid coinbase bid");
    }

    function test_E2E_Over64Steps_Accepted_And_257Reverts() public {
        uint256 n = 70;
        FlashArb.Step[] memory steps = new FlashArb.Step[](n);
        bytes memory packed = _packHeader(0, USDC, uint128(1_000e6), 0, 0, uint16(n));
        for (uint256 i = 0; i < n; i++) {
            bool zfo = (i % 2 == 0);
            address tIn = zfo ? USDC : USDT;
            address tOut = zfo ? USDT : USDC;
            steps[i] = _step(9, FLUID_USDC_USDT, tIn, tOut, zfo, 0);
            packed = bytes.concat(packed, _packSimpleStep(9, zfo, 0, FLUID_USDC_USDT, tIn, tOut));
        }

        try arb.executeAndBid(0, USDC, 1_000e6, 0, 0, steps) {
            revert("70-step round-trip should not profit");
        } catch (bytes memory err) {
            require(bytes4(err) == FlashArb.InsufficientProfit.selector, "70 steps accepted & executed");
        }

        try arb.executePacked(packed) {
            revert("70-step packed round-trip should not profit");
        } catch (bytes memory err) {
            require(bytes4(err) == FlashArb.InsufficientProfit.selector, "70 packed steps accepted & executed");
        }

        FlashArb.Step[] memory tooMany = new FlashArb.Step[](257);
        vm.expectRevert(FlashArb.BadRoute.selector);
        arb.executeAndBid(0, USDC, 1_000e6, 0, 0, tooMany);
    }

    function test_E2E_PersistentMaxApproval_SavesGasOnSecondTx() public {
        uint256 whaleUsdc = _acquireUsdcForWhale(200 ether);
        whale.pushV3(PANCAKEV3_USDC_USDT_1, USDC, true, whaleUsdc);

        FlashArb.Step[] memory steps = new FlashArb.Step[](2);
        steps[0] = _step(9, FLUID_USDC_USDT, USDC, USDT, true, 0);
        steps[1] = _step(1, PANCAKEV3_USDC_USDT_1, USDT, USDC, false, 0);

        require(IERC20(USDC).allowance(address(arb), MORPHO) == 0, "allowance starts 0");
        uint256 g1 = gasleft();
        arb.executeAndBid(0, USDC, 2_000e6, 1, 0, steps);
        uint256 gas1 = g1 - gasleft();
        uint256 a1 = IERC20(USDC).allowance(address(arb), MORPHO);
        require(a1 >= type(uint256).max - 2_000e6, "max approval persisted after tx1");

        uint256 g2 = gasleft();
        arb.executeAndBid(0, USDC, 2_000e6, 1, 0, steps);
        uint256 gas2 = g2 - gasleft();
        uint256 a2 = IERC20(USDC).allowance(address(arb), MORPHO);
        require(a2 >= type(uint256).max - 4_000e6, "max approval still persisted after tx2");
        require(gas2 < gas1, "second tx cheaper due to skipped approve SSTORE");
    }

    function test_E2E_SecurityGuards_UnauthorizedCallbacksRevert() public {
        vm.prank(PANCAKEV3_USDC_WETH_1);
        vm.expectRevert(FlashArb.BadCaller.selector);
        arb.pancakeV3SwapCallback(1000, -1000, abi.encode(WETH));

        vm.prank(FLUID_USDC_USDT);
        vm.expectRevert(FlashArb.BadCaller.selector);
        arb.dexCallback(USDC, 1000e6);

        vm.prank(POOL_MANAGER);
        vm.expectRevert(FlashArb.BadCaller.selector);
        arb.unlockCallback("");
    }

    function test_E2E_FlashLiquidator_V2_FluidAndPancakeV3_RealMainnet() public {
        FlashLiquidator liq = new FlashLiquidator();
        require(address(liq).code.length < 24_576, "FlashLiquidator < EIP-170");
        require(address(arb).code.length < 24_576, "FlashArb < EIP-170");

        vm.prank(PANCAKEV3_USDC_WETH_1);
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.pancakeV3SwapCallback(1000, -1000, abi.encode(WETH));

        vm.prank(FLUID_USDC_USDT);
        vm.expectRevert(FlashLiquidator.BadCaller.selector);
        liq.dexCallback(USDC, 1000e6);

        ForkMorphoLiqDriverE2E drv = new ForkMorphoLiqDriverE2E();
        vm.etch(MORPHO, address(drv).code);

        vm.deal(address(this), 5 ether);
        IWETH(WETH).deposit{value: 5 ether}();
        ITokenTransfer(WETH).transfer(MORPHO, 5 ether);
        ForkMorphoLiqDriverE2E(MORPHO).configure(5 ether, 5_000e6);

        MarketParams memory m = MarketParams({
            loanToken: USDC,
            collateralToken: WETH,
            oracle: address(1),
            irm: address(2),
            lltv: 0.86e18
        });

        FlashLiquidator.Step[] memory swapSteps = new FlashLiquidator.Step[](3);
        swapSteps[0].kind = 1;
        swapSteps[0].pool = PANCAKEV3_USDC_WETH_1;
        swapSteps[0].tokenIn = WETH;
        swapSteps[0].tokenOut = USDC;
        swapSteps[0].zeroForOne = false;

        swapSteps[1].kind = 9;
        swapSteps[1].pool = FLUID_USDC_USDT;
        swapSteps[1].tokenIn = USDC;
        swapSteps[1].tokenOut = USDT;
        swapSteps[1].zeroForOne = true;

        swapSteps[2].kind = 9;
        swapSteps[2].pool = FLUID_USDC_USDT;
        swapSteps[2].tokenIn = USDT;
        swapSteps[2].tokenOut = USDC;
        swapSteps[2].zeroForOne = false;

        FlashLiquidator.Step[] memory profitSteps = new FlashLiquidator.Step[](1);
        profitSteps[0].kind = 1;
        profitSteps[0].pool = UNIV3_USDC_WETH_5;
        profitSteps[0].tokenIn = USDC;
        profitSteps[0].tokenOut = WETH;
        profitSteps[0].zeroForOne = true;

        uint256 ownerBefore = IERC20(WETH).balanceOf(address(this));
        uint256 builderBefore = BUILDER.balance;
        uint256 morphoUsdcBefore = IERC20(USDC).balanceOf(MORPHO);
        liq.executeMorphoLiquidation(m, address(0xB0B), 5 ether, 0, 0.1 ether, 5000, swapSteps, profitSteps);

        require(IERC20(USDC).balanceOf(MORPHO) == morphoUsdcBefore + 5_000e6, "morpho loan repaid");
        require(IERC20(USDC).allowance(address(liq), MORPHO) >= type(uint256).max - 5_000e6, "liq max-approved morpho");
        require(IERC20(WETH).balanceOf(address(this)) > ownerBefore, "liq owner WETH profit");
        require(BUILDER.balance > builderBefore, "liq builder ETH bid");

        FlashLiquidator.Step[] memory tooMany = new FlashLiquidator.Step[](257);
        tooMany[0].tokenIn = WETH;
        tooMany[256].tokenOut = USDC;
        FlashLiquidator.Step[] memory empty = new FlashLiquidator.Step[](0);
        vm.expectRevert(FlashLiquidator.BadRoute.selector);
        liq.executeMorphoLiquidation(m, address(0xB0B), 1 ether, 0, 0, 0, tooMany, empty);
    }
}
