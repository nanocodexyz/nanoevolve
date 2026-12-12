// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {IERC20, IWHYPE, IUniswapV3Pool, MORPHO_BLUE, HYPERLEND_POOL} from "../src/FlashArbHL.sol";

interface IBlueProbe {
    function flashLoan(address token, uint256 assets, bytes calldata data) external;
}

interface IMarketProbe {
    function getUserAccountData(address) external view
        returns (uint256, uint256, uint256, uint256, uint256, uint256);
    // HyperLend exposes Aave's ReserveDataLegacy layout. Word 10 = variableDebtTokenAddress.
    function getReserveData(address) external view returns (uint256[15] memory);
    function liquidationCall(address collateral, address debt, address account, uint256 amount, bool receiveAToken)
        external;
}

/// @dev Chain-999 historical eth_call fixture. No deployment, signing, bidding or payouts.
/// The simulation must originate from zero. The bid is unwrapped and retained, not sent.
/// Always use an empty address override: prefunding would invalidate the measurement.
contract LendingProbeHL {
    address internal constant W = 0x5555555555555555555555555555555555555555;
    address internal constant USDC = 0xb88339CB7199b77E23DB6E890353E22632Ba630f;
    address internal constant USDT0 = 0xB8CE59FC3717ada4C02eaDF9682A9e934F625ebb;
    uint256 private constant PPM = 1_000_000;

    struct Leg {
        address pool;
        uint32 share;
    }

    struct Plan {
        address account;
        address collateral;
        address debt;
        Leg[] sales;
        Leg[] repayments;
    }

    struct Result {
        uint256 health;
        uint256 borrowed;
        uint256 repaid;
        uint256 seized;
        uint256 spent;
        uint256 surplus;
        uint256 gasSpent;
    }

    bytes32 transient internal loanHash;
    address transient private awaiting;
    uint256 transient internal paid;
    uint256 transient internal received;
    uint256 transient internal converted;
    address transient private paymentToken;

    error Preview(uint256 paid, uint256 seized);
    error NotSimulation();
    error Healthy(uint256 health);
    error InvalidRoute();
    error NotRepaid();
    error BelowFloor(uint256 remaining);
    error BadCallback();

    receive() external payable {
        if (msg.sender != W) revert BadCallback();
    }

    function probe(Plan calldata plan, uint256 bid, uint256 reserve)
        external returns (Result memory r, uint256 convertedWhype)
    {
        uint256 start = gasleft();
        _validate(plan);
        address account = plan.account;
        address debt = plan.debt;
        IMarketProbe market = IMarketProbe(HYPERLEND_POOL);
        (,,,,,r.health) = market.getUserAccountData(account);
        if (r.health >= 1e18) revert Healthy(r.health);
        address variableDebt = address(uint160(market.getReserveData(debt)[10]));
        r.borrowed = IERC20(variableDebt).balanceOf(account);
        uint256 available = IERC20(debt).balanceOf(MORPHO_BLUE);
        if (r.borrowed > available) r.borrowed = available;
        if (r.borrowed == 0) revert InvalidRoute();

        bytes memory data = abi.encode(plan);
        loanHash = keccak256(abi.encode(r.borrowed, data));
        if (plan.repayments.length == 0 && plan.sales.length == 0) {
            // Measure the protocol's close factor and rounding before choosing
            // a route. Nothing is retained from the reverted callback.
            try IBlueProbe(MORPHO_BLUE).flashLoan(debt, r.borrowed, data) {
                revert NotRepaid();
            } catch (bytes memory reason) {
                return _preview(reason, r, start);
            }
        }
        IBlueProbe(MORPHO_BLUE).flashLoan(debt, r.borrowed, data);
        return _finish(debt, r, bid, reserve, start);
    }

    function _validate(Plan calldata plan) internal view {
        if (block.chainid != 999 || msg.sender != address(0) || tx.origin != address(0)) revert NotSimulation();
        address account = plan.account;
        address debt = plan.debt;
        if (plan.collateral == address(0) || plan.collateral == debt) revert InvalidRoute();
        if (debt != USDC && debt != USDT0 && debt != W) revert InvalidRoute();
        if (plan.repayments.length > 6 || plan.sales.length > 6 || account == address(0)) revert InvalidRoute();
        if (address(this).balance != 0 || _balance(W) != 0 || _balance(debt) != 0) revert InvalidRoute();

        if (_balance(plan.collateral) != 0) revert InvalidRoute();
    }

    function _preview(bytes memory reason, Result memory r, uint256 start) internal view returns (Result memory, uint256) {
        if (reason.length != 68 || bytes4(reason) != Preview.selector) revert NotRepaid();
        uint256 repaid;
        uint256 seized;
        assembly {
            repaid := mload(add(reason, 36))
            seized := mload(add(reason, 68))
        }
        r.repaid = repaid;
        r.seized = seized;
        r.gasSpent = start - gasleft();
        return (r, 0);
    }

    function _finish(address debt, Result memory r, uint256 bid, uint256 reserve, uint256 start)
        internal returns (Result memory, uint256 convertedWhype)
    {
        if (loanHash != 0 || (debt != W && _balance(debt) != 0) || paid == 0) revert NotRepaid();
        r.repaid = paid;
        r.seized = received;
        uint256 remaining = _balance(W);
        convertedWhype = converted;
        r.spent = convertedWhype - remaining;
        if (remaining <= bid || remaining - bid <= reserve) revert BelowFloor(remaining);
        if (bid != 0) IWHYPE(W).withdraw(bid);
        r.surplus = _balance(W);
        if (r.surplus != remaining - bid || address(this).balance != bid) revert NotRepaid();
        r.gasSpent = start - gasleft();
        return (r, convertedWhype);
    }

    function onMorphoFlashLoan(uint256 amount, bytes calldata data) external {
        if (msg.sender != MORPHO_BLUE || loanHash == 0 || loanHash != keccak256(abi.encode(amount, data))) {
            revert BadCallback();
        }
        loanHash = 0;
        Plan memory plan = abi.decode(data, (Plan));
        address debt = plan.debt;
        if (_balance(debt) != amount) revert NotRepaid();
        _pay(debt, 0x095ea7b3, HYPERLEND_POOL, amount);
        IMarketProbe(HYPERLEND_POOL).liquidationCall(plan.collateral, debt, plan.account, amount, false);
        _pay(debt, 0x095ea7b3, HYPERLEND_POOL, 0);
        paid = amount - _balance(debt);
        received = _balance(plan.collateral);
        _repay(plan, amount);
    }

    function _repay(Plan memory plan, uint256 amount) internal {
        address debt = plan.debt;
        if (paid == 0 || received == 0 || paid > type(uint128).max) revert NotRepaid();

        if (plan.repayments.length == 0 && plan.sales.length == 0) revert Preview(paid, received);
        if (plan.collateral != W) {
            _split(plan.sales, plan.collateral, W, received, true);
            if (_balance(plan.collateral) != 0) revert NotRepaid();
        } else if (plan.sales.length != 0) {
            revert InvalidRoute();
        }
        if (debt == W) {
            // Subtract unspent principal: only the sale proceeds are income.
            if (plan.repayments.length != 0 || _balance(W) < amount) revert NotRepaid();
            converted = _balance(W) - (amount - paid);
        } else {
            converted = _balance(W);
            if (converted == 0) revert NotRepaid();
            _split(plan.repayments, W, debt, paid, false);
            if (_balance(debt) != amount) revert NotRepaid();
        }
        _pay(debt, 0x095ea7b3, MORPHO_BLUE, amount);
    }

    function _split(Leg[] memory legs, address tokenIn, address tokenOut, uint256 amount, bool exactIn) private {
        if (amount > type(uint128).max) revert InvalidRoute();
        paymentToken = tokenIn;
        bool forward = tokenIn < tokenOut;
        uint256 total;
        uint256 filled;
        for (uint256 i; i < legs.length; ++i) {
            Leg memory leg = legs[i];
            total += leg.share;
            if (leg.share == 0 || total > PPM || leg.pool.code.length == 0) revert InvalidRoute();
            uint256 goal = amount * total / PPM;
            uint256 quantity = goal - filled;
            if (quantity == 0) revert InvalidRoute();
            uint256 beforeSwap = _balance(exactIn ? tokenIn : tokenOut);
            awaiting = leg.pool;
            IUniswapV3Pool(leg.pool).swap(
                address(this), forward, exactIn ? int256(quantity) : -int256(quantity),
                forward ? 4295128740 : 1461446703485210103287273052203988822378723970341, hex"01"
            );
            if (awaiting != address(0)) revert BadCallback();
            if (exactIn) {
                if (_balance(tokenIn) + quantity != beforeSwap) revert NotRepaid();
            } else if (_balance(tokenOut) != beforeSwap + quantity) {
                revert NotRepaid();
            }
            filled = goal;
        }
        if (total != PPM || filled != amount) revert NotRepaid();
        paymentToken = address(0);
    }

    function uniswapV3SwapCallback(int256 a, int256 b, bytes calldata) external { _settle(a, b); }
    function hyperswapV3SwapCallback(int256 a, int256 b, bytes calldata) external { _settle(a, b); }
    function pancakeV3SwapCallback(int256 a, int256 b, bytes calldata) external { _settle(a, b); }
    function algebraSwapCallback(int256 a, int256 b, bytes calldata) external { _settle(a, b); }

    function _settle(int256 a, int256 b) private {
        if (awaiting == address(0) || msg.sender != awaiting) revert BadCallback();
        if (!((a > 0 && b < 0) || (a < 0 && b > 0))) revert BadCallback();
        awaiting = address(0);
        _pay(paymentToken, 0xa9059cbb, msg.sender, uint256(a > 0 ? a : b));
    }

    function _balance(address token) internal view returns (uint256) {
        return IERC20(token).balanceOf(address(this));
    }

    function _pay(address token, bytes4 selector, address to, uint256 amount) private {
        (bool ok, bytes memory ret) = token.call(abi.encodeWithSelector(selector, to, amount));
        if (!ok || (ret.length != 0 && !abi.decode(ret, (bool)))) revert NotRepaid();
    }
}
