#!/usr/bin/env bash
set -euo pipefail
LIVE_DIR="${MEV_LIVE_DIR:-$HOME/.cache/mevbot/live}"
mkdir -p "$LIVE_DIR"
tmp="$LIVE_DIR/params.json.tmp.$$"
cp examples/mev/target_v2/params.json "$tmp"
mv -f "$tmp" "$LIVE_DIR/params.json"
echo "promoted params.json atomically to $LIVE_DIR/params.json"
