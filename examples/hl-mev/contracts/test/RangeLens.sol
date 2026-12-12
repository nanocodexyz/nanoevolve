// SPDX-License-Identifier: MIT
pragma solidity ^0.8.28;

/// @dev Read-only eth_call override. One bounded request per block with no
/// separate block/price lookups. A missing field invalidates that whole row.
contract RangeLens {
    // Input: pool (20), positive tick spacing or zero (2), state kind (1).
    // Output: packed price / signed tick / fee / hasBitmap, liquidity, bitmap.
    function sample(bytes calldata list) external view returns (bytes memory raw) {
        uint256 n = list.length / 23;
        require(n * 23 == list.length && n <= 256);
        raw = new bytes(n * 96);
        for (uint256 i; i < n; ++i) {
            uint256 off = i * 23;
            address pool = address(bytes20(list[off:off + 20]));
            int256 spacing = int256(uint256(uint16(bytes2(list[off + 20:off + 22]))));
            bool algebra = list[off + 22] == 0x02;
            // globalState() vs slot0(). Oracle-derived pools can be expensive.
            (bool ok, bytes memory info) = pool.staticcall{gas: 200000}(
                abi.encodeWithSelector(algebra ? bytes4(0xe76c01e4) : bytes4(0x3850c7bd))
            );
            if (!ok || info.length < 64) continue;
            uint256 px;
            int256 tick;
            assembly {
                px := mload(add(info, 32))
                tick := mload(add(info, 64))
            }
            if (px == 0 || px > type(uint160).max || tick < -887272 || tick > 887272) continue;
            (ok, info) = pool.staticcall{gas: 30000}(hex"1a686502"); // liquidity()
            if (!ok || info.length < 32) continue;
            uint256 liq = abi.decode(info, (uint256));
            if (liq == 0 || liq > type(uint128).max) continue;
            (ok, info) = pool.staticcall{gas: 180000}(hex"ddca3f43"); // fee()
            if (!ok || info.length < 32) continue;
            uint256 fee = abi.decode(info, (uint256));
            if (fee >= 1000000) continue;
            uint256 bitmap;
            uint256 hasBitmap;
            if (spacing > 0 && !algebra) {
                int256 compressed = tick / spacing;
                if (tick < 0 && tick % spacing != 0) --compressed;
                int16 wordPos = int16(compressed >> 8);
                (ok, info) = pool.staticcall{gas: 25000}(
                    abi.encodeWithSelector(bytes4(0x5339c296), wordPos) // tickBitmap(int16)
                );
                if (ok && info.length == 32) {
                    bitmap = abi.decode(info, (uint256));
                    hasBitmap = 1;
                }
            }
            uint256 packed = px | uint256(uint24(int24(tick))) << 160 | fee << 184 | hasBitmap << 208;
            assembly {
                let ptr := add(add(raw, 32), mul(i, 96))
                mstore(ptr, packed)
                mstore(add(ptr, 32), liq)
                mstore(add(ptr, 64), bitmap)
            }
        }
    }
}
