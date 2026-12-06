#!/bin/bash
# on_best hook: builds the new best program and drops it into the live shadow's strategies dir,
# where a running "mevsim follow" loads it before the next block (no restart).
#   promote.sh <checkout> <program id>
# MEV_STRATEGIES: the follower's strategies dir (default ~/mev-live/strategies).
set -euo pipefail
dir=$1 id=$2
out=${MEV_STRATEGIES:-$HOME/mev-live/strategies}/ne-$id
forge build --root "$dir/examples/mev/searcher" >/dev/null
sim=${MEVSIM:-$HOME/.cache/mevsim-target/release/mevsim}
"$sim" pack "$dir/examples/mev/searcher" "$out" --name "ne-$id"
