#!/usr/bin/env bash
# Promote evolved params to live config.
set -euo pipefail
PARAMS="${1:?Usage: promote.sh <params.json>}"
DEST="${2:-/etc/hl-mev/params.json}"
echo "Promoting $PARAMS -> $DEST"
cp "$PARAMS" "$DEST"
echo "Done. Restart hl-mev shadow runner to pick up new params."
