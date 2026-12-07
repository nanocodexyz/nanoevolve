# nanoevolve

Evolutionary code search where each mutation is a coding-agent session. See README.md.

- One binary crate, std plus serde/serde_json. Keep it that way: no async runtime, no agent SDK. Agents are subprocesses (`src/agent.rs`), and nanocode is the default command, not a dependency.
- No run logs or campaign state in this repository. Targets live in the repositories they optimize. The examples (`examples/fib`, `examples/mev`) are the exception: self-contained demos.
- Measure engine changes with `bench/bench.py synthetic` (free, minutes) before changing a default, and report the table. `bench/bench.py packing` uses real agents and costs model calls.
- `examples/mev` evaluates only on local anvil forks. Never add anything that broadcasts to a real network.
- Module map: `config` (manifest, harness copy), `worktree` (slots, ./ne helper, staging), `agent` (agent command), `evaluate` (evaluator, gates, confirmation, calibrate), `select` (parent and model selection), `engine` (prompts, reviewer, insights, external protocol, reports), `run` (native loop), `guard`, `prefs`, `rotation`, `swarm`.
- Never let mutation agents change what scores them: evaluations run from work_dir/harness, which is hashed per wave (`evaluate::snapshot`).
- Before pushing, run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`. `tests/e2e.rs` runs the binary against a toy target with shell-script agents and needs no model access.

## Measurement integrity

A benchmark number is a claim. These hold for every agent and every change, whatever a prompt asks for.

- A score counts every attempted row. Errors, timeouts, refusals and infrastructure failures stay in the denominator as failures, and are also reported by class. Nothing is dropped after the run.
- Never change what scores a change in the same change. Tasks, verifiers, timeouts, task sets and subsets, retry and verdict classification, gate thresholds and ceilings, and scoreboard aggregation change alone, in a reviewed pull request that states the effect on existing scores. Never push these straight to the default branch.
- A rerun replaces a whole cell: every row of one arm on one build. Never rerun only failed or errored rows and merge them into an earlier run.
- Compare arms only on the same tasks, repetitions and build. A partial run is shown as partial, never ranked against a complete one.
- "Fixed" or "faster" names a before and an after run on the same rows. A projection is labelled as one.
- A surprising win is a suspected bug until someone other than its author has recomputed it from the raw runs.
- A campaign never edits its evaluator, gates or thresholds, and never writes the evaluator's inputs or expected outputs into the target. Its report keeps every candidate, rejected ones included.
