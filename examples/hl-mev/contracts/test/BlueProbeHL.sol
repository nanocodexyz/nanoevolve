// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

import {LendingProbeHL} from "./LendingProbeHL.sol";
import {MORPHO_BLUE} from "../src/FlashArbHL.sol";

struct BlueMarket {
    address loanToken;
    address collateralToken;
    address oracle;
    address irm;
    uint256 lltv;
}

interface IBlueLiquidation {
    function idToMarketParams(bytes32 id) external view returns (BlueMarket memory);
    function accrueInterest(BlueMarket calldata market) external;
    function market(bytes32 id) external view returns (uint128, uint128, uint128, uint128, uint128, uint128);
    function position(bytes32 id, address user) external view returns (uint256, uint128, uint128);
    function liquidate(BlueMarket calldata market, address user, uint256 seizedAssets, uint256 repaidShares, bytes calldata data)
        external returns (uint256, uint256);
}

interface IBlueOracle {
    function price() external view returns (uint256);
}

/// @dev Only for a zero-origin historical eth_call. The native settlement
/// callback receives collateral before the liquidator has to return debt.
/// No upfront inventory or second loan is needed.
contract BlueProbeHL is LendingProbeHL {
    IBlueLiquidation private constant BLUE = IBlueLiquidation(MORPHO_BLUE);
    bytes32 transient private settlementHash;

    function probeBlue(Plan calldata plan, bytes32 id, uint8 parts, uint256 bid, uint256 reserve)
        external returns (Result memory r, uint256)
    {
        uint256 start = gasleft();
        _validate(plan);
        BlueMarket memory m = BLUE.idToMarketParams(id);
        if (keccak256(abi.encode(m)) != id || m.loanToken != plan.debt || m.collateralToken != plan.collateral) {
            revert InvalidRoute();
        }
        if (parts == 0 || parts > 20) revert InvalidRoute();
        BLUE.accrueInterest(m);
        uint256 assets;
        uint256 shares;
        (r.health, assets, shares) = _sizing(id, m, plan.account);
        assets = assets * parts / 20;
        shares = shares * parts / 20;
        if (assets == 0 && shares == 0) revert InvalidRoute();
        bytes memory data = abi.encode(plan);
        settlementHash = keccak256(data);
        bool preview = plan.repayments.length == 0 && plan.sales.length == 0;
        try BLUE.liquidate(m, plan.account, assets, shares, data) returns (uint256 seized, uint256 repaid) {
            if (preview || settlementHash != 0 || repaid != paid || seized != received) revert NotRepaid();
            return _finish(plan.debt, r, bid, reserve, start);
        } catch (bytes memory reason) {
            if (!preview) revert NotRepaid();
            return _preview(reason, r, start);
        }
    }

    function _sizing(bytes32 id, BlueMarket memory m, address user)
        private view returns (uint256 health, uint256 assets, uint256 shares)
    {
        (, uint128 owed, uint128 collateral) = BLUE.position(id, user);
        (,, uint128 debt, uint128 supply,,) = BLUE.market(id);
        if (owed == 0 || collateral == 0 || m.lltv > 1e18) revert InvalidRoute();
        // Morpho's virtual shares and assets. Compute a solvency check
        // independently, then let the deployed contract determine the amounts.
        uint256 numerator = uint256(owed) * (uint256(debt) + 1);
        uint256 divisor = uint256(supply) + 1_000_000;
        uint256 due = (numerator - 1) / divisor + 1;
        uint256 px = IBlueOracle(m.oracle).price();
        if (px == 0) revert InvalidRoute();
        health = ((uint256(collateral) * px / 1e36) * m.lltv / 1e18) * 1e18 / due;
        if (health >= 1e18) revert Healthy(health);
        uint256 incentive = 1e36 / (1e18 - 3e17 * (1e18 - m.lltv) / 1e18);
        if (incentive > 1.15e18) incentive = 1.15e18;
        uint256 seizure = ((numerator / divisor) * incentive / 1e18) * 1e36 / px;
        if (seizure > collateral) assets = collateral;
        else shares = owed;
    }

    function onMorphoLiquidate(uint256 repaidAssets, bytes calldata data) external {
        if (msg.sender != MORPHO_BLUE || settlementHash == 0 || keccak256(data) != settlementHash) revert BadCallback();
        settlementHash = 0;
        Plan memory plan = abi.decode(data, (Plan));
        paid = repaidAssets;
        received = _balance(plan.collateral);
        _repay(plan, repaidAssets);
    }
}
