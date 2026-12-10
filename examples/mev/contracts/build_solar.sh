#!/usr/bin/env bash
# Compiles the FlashArb executor and its test mocks strictly with Solar (no solc).
#   out/FlashArb.json  {abi, bytecode, deployedBytecode}
#   out/Mocks.json     { "<MockName>": {abi, bytecode, deployedBytecode}, ... }
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOLAR="${SOLAR:-/home/hand/.local/bin/solar}"
OUT="$HERE/out"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$OUT" "$TMP/arb" "$TMP/liq" "$TMP/mocks"
cd "$HERE"
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/arb" src/FlashArb.sol
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/liq" src/FlashLiquidator.sol
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/mocks" test/Mocks.sol

# Normalizes one combined.json entry into {abi, bytecode, deployedBytecode} with 0x prefixes.
NORMALIZE='{abi: .abi,
  bytecode: (if (.bin | startswith("0x")) then .bin else "0x" + .bin end),
  deployedBytecode: (if (.["bin-runtime"] | startswith("0x")) then .["bin-runtime"] else "0x" + .["bin-runtime"] end)}'

jq ".contracts | to_entries[] | select(.key | endswith(\":FlashArb\")) | .value | $NORMALIZE" \
  "$TMP/arb/combined.json" > "$OUT/FlashArb.json"

jq ".contracts | to_entries[] | select(.key | endswith(\":FlashLiquidator\")) | .value | $NORMALIZE" \
  "$TMP/liq/combined.json" > "$OUT/FlashLiquidator.json"

jq ".contracts | to_entries
    | map(select(.value.bin != null and (.value.bin | length) > 0)
          | {key: (.key | split(\":\") | last), value: (.value | $NORMALIZE)})
    | from_entries" "$TMP/mocks/combined.json" > "$OUT/Mocks.json"

BYTES=$(jq -r '.deployedBytecode | (length - 2) / 2' "$OUT/FlashArb.json")
INIT=$(jq -r '.bytecode | (length - 2) / 2' "$OUT/FlashArb.json")
test "$BYTES" -gt 0 && test "$INIT" -gt "$BYTES"
echo "FlashArb: initcode $INIT bytes, runtime $BYTES bytes -> $OUT/FlashArb.json"
LBYTES=$(jq -r '.deployedBytecode | (length - 2) / 2' "$OUT/FlashLiquidator.json")
LINIT=$(jq -r '.bytecode | (length - 2) / 2' "$OUT/FlashLiquidator.json")
test "$LBYTES" -gt 0 && test "$LINIT" -gt "$LBYTES"
echo "FlashLiquidator: initcode $LINIT bytes, runtime $LBYTES bytes -> $OUT/FlashLiquidator.json"
echo "Mocks: $(jq -r 'keys | join(", ")' "$OUT/Mocks.json") -> $OUT/Mocks.json"
