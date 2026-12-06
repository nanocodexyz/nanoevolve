#!/usr/bin/env bash
set -euo pipefail
DIR="${1:-.}"
ID="${2:-best}"
LIVE_DIR="${MEV_LIVE_DIR:-$HOME/.cache/mevbot/live}"
mkdir -p "$LIVE_DIR"
tmp="$LIVE_DIR/params.json.tmp.$$"
cp "$DIR/examples/mev/target_v2/params.json" "$tmp"
mv -f "$tmp" "$LIVE_DIR/params.json"
echo "promoted program $ID params.json atomically to $LIVE_DIR/params.json"
