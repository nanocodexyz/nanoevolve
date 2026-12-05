# nanoevolve

Evolutionary code search where each mutation is a coding-agent session. See README.md.

- One binary crate, std plus serde/serde_json. Keep it that way: no async runtime, no agent SDK. Agents are subprocesses (`src/agent.rs`), and nanocode is the default command, not a dependency.
- No run logs or campaign state in this repository. Targets live in the repositories they optimize. The examples (`examples/fib`, `examples/mev`) are the exception: self-contained demos.
- Measure engine changes with `bench/bench.py synthetic` (free, minutes) before changing a default, and report the table. `bench/bench.py packing` uses real agents and costs model calls.
- `examples/mev` evaluates only on local anvil forks. Never add anything that broadcasts to a real network.
- Module map: `config` (manifest, harness copy), `worktree` (slots, ./ne helper, staging), `agent` (agent command), `evaluate` (evaluator, gates, confirmation, calibrate), `select` (parent and model selection), `engine` (prompts, reviewer, insights, external protocol, reports), `run` (native loop), `guard`, `prefs`, `rotation`, `swarm`.
- Never let mutation agents change what scores them: evaluations run from work_dir/harness, which is hashed per wave (`evaluate::snapshot`).
- Before pushing, run `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings` and `cargo test`. `tests/e2e.rs` runs the binary against a toy target with shell-script agents and needs no model access.
