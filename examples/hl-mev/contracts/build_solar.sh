#!/usr/bin/env bash
# Compiles FlashArbHL, FlashLiquidatorHL, and MocksHL strictly with Solar (no solc).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOLAR="${SOLAR:-$(command -v solar || echo /home/hand/.local/bin/solar)}"
OUT="$HERE/out"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$OUT" "$TMP/arb" "$TMP/liq" "$TMP/mocks" "$TMP/probe"
cd "$HERE"
"$SOLAR" --evm-version prague -O size --emit abi,bin,bin-runtime --out-dir "$TMP/arb" src/FlashArbHL.sol
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/liq" src/FlashLiquidatorHL.sol
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/mocks" test/MocksHL.sol

for lens in FlashProbeHL RangeLens LendingProbeHL LendingCurveHL BlueProbeHL; do
  "$SOLAR" --evm-version prague -O gas --emit bin-runtime --out-dir "$TMP/probe" "test/$lens.sol"
  jq -er --arg suffix ":$lens" '.contracts | to_entries[] | select(.key | endswith($suffix)) | .value["bin-runtime"] | if startswith("0x") then . else "0x" + . end' \
    "$TMP/probe/combined.json" > "$OUT/$lens.hex"
done

NORMALIZE='{abi: .abi,
  bytecode: (if (.bin | startswith("0x")) then .bin else "0x" + .bin end),
  deployedBytecode: (if (.["bin-runtime"] | startswith("0x")) then .["bin-runtime"] else "0x" + .["bin-runtime"] end)}'

jq ".contracts | to_entries[] | select(.key | endswith(\":FlashArbHL\")) | .value | $NORMALIZE" \
  "$TMP/arb/combined.json" > "$OUT/FlashArbHL.json"

jq ".contracts | to_entries[] | select(.key | endswith(\":FlashLiquidatorHL\")) | .value | $NORMALIZE" \
  "$TMP/liq/combined.json" > "$OUT/FlashLiquidatorHL.json"

jq ".contracts | to_entries
    | map(select(.value.bin != null and (.value.bin | length) > 0)
          | {key: (.key | split(\":\") | last), value: (.value | $NORMALIZE)})
    | from_entries" "$TMP/mocks/combined.json" > "$OUT/MocksHL.json"

BYTES=$(jq -r '.deployedBytecode | (length - 2) / 2' "$OUT/FlashArbHL.json")
INIT=$(jq -r '.bytecode | (length - 2) / 2' "$OUT/FlashArbHL.json")
test "$BYTES" -gt 0 && test "$INIT" -gt "$BYTES"
echo "FlashArbHL: initcode $INIT bytes, runtime $BYTES bytes -> $OUT/FlashArbHL.json"

LIQ_BYTES=$(jq -r '.deployedBytecode | (length - 2) / 2' "$OUT/FlashLiquidatorHL.json")
LIQ_INIT=$(jq -r '.bytecode | (length - 2) / 2' "$OUT/FlashLiquidatorHL.json")
test "$LIQ_BYTES" -gt 0 && test "$LIQ_BYTES" -lt 10000 && test "$LIQ_INIT" -gt "$LIQ_BYTES"
echo "FlashLiquidatorHL: initcode $LIQ_INIT bytes, runtime $LIQ_BYTES bytes -> $OUT/FlashLiquidatorHL.json"

echo "MocksHL: $(jq -r 'keys | join(", ")' "$OUT/MocksHL.json") -> $OUT/MocksHL.json"
