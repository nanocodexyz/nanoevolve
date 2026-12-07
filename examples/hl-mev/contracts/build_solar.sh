#!/usr/bin/env bash
# Compiles FlashArbHL and MocksHL strictly with Solar (no solc).
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SOLAR="${SOLAR:-/home/hand/.local/bin/solar}"
OUT="$HERE/out"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

mkdir -p "$OUT" "$TMP/arb" "$TMP/mocks"
cd "$HERE"
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/arb" src/FlashArbHL.sol
"$SOLAR" --evm-version prague -O gas --emit abi,bin,bin-runtime --out-dir "$TMP/mocks" test/MocksHL.sol

NORMALIZE='{abi: .abi,
  bytecode: (if (.bin | startswith("0x")) then .bin else "0x" + .bin end),
  deployedBytecode: (if (.["bin-runtime"] | startswith("0x")) then .["bin-runtime"] else "0x" + .["bin-runtime"] end)}'

jq ".contracts | to_entries[] | select(.key | endswith(\":FlashArbHL\")) | .value | $NORMALIZE" \
  "$TMP/arb/combined.json" > "$OUT/FlashArbHL.json"

jq ".contracts | to_entries
    | map(select(.value.bin != null and (.value.bin | length) > 0)
          | {key: (.key | split(\":\") | last), value: (.value | $NORMALIZE)})
    | from_entries" "$TMP/mocks/combined.json" > "$OUT/MocksHL.json"

BYTES=$(jq -r '.deployedBytecode | (length - 2) / 2' "$OUT/FlashArbHL.json")
INIT=$(jq -r '.bytecode | (length - 2) / 2' "$OUT/FlashArbHL.json")
test "$BYTES" -gt 0 && test "$INIT" -gt "$BYTES"
echo "FlashArbHL: initcode $INIT bytes, runtime $BYTES bytes -> $OUT/FlashArbHL.json"
echo "MocksHL: $(jq -r 'keys | join(", ")' "$OUT/MocksHL.json") -> $OUT/MocksHL.json"
