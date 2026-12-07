# nanoevolve-nanocode

In-process Rust library integration between [nanoevolve](../..) and [nanocode](https://github.com/nanocodexyz/nanocode).

Instead of spawning a `nanocode` subprocess per evolution turn and scraping `NE_COST_FILE`, `nanoevolve-nanocode` embeds `nanocode`'s `Nanocode` runtime, `Agent`, `Turn`, `TurnControl`, `ForkRequest`, and `TurnUsage` directly in-process:

- **Zero subprocess spawning** — runs Claude, Codex/OpenAI, Antigravity/Google, and Pi harnesses directly inside the `nanoevolve-nc` process on a shared multi-threaded `nanocode-executor` runtime.
- **Worktree-scoped tool execution** — registers every session ID with a dynamic `working_directory_resolver` so file/shell tools execute inside the worker slot's git worktree (`req.dir`).
- **Multi-turn steering without cold starts** — keeps live `Agent` handles and active `TurnControl`s in a session pool so compile/test failures steer the warm session directly (`TurnControl::steer` for live in-flight steering, `Agent::route_prompt` / `Agent::prompt` for post-eval follow-up steering).
- **Session checkpoint forking** — branches child candidates from a winning parent session via `Agent::fork(ForkRequest::at(checkpoint))` or `Runtime::resume(checkpoint)`.
- **Exact usage & USD cost tracking** — extracts `TurnUsage` / `EstimatedUsdCost` / `UsdAmount` directly from `TurnResult` with exact integer `nano_usd` accumulation (no temp cost files).
- **Deterministic timeout cancellation** — enforces per-turn deadlines via `nanocode::platform::timeout` + `TurnControl::cancel()`, leaving zero orphan process groups.

## Building & Testing

Against a local sibling checkout (`../nanocode`):

```bash
cargo test --release --manifest-path crates/nanoevolve-nanocode/Cargo.toml
```

For standalone builds without a local `nanocode` checkout, replace the `path = "../../../nanocode/..."` entries in `Cargo.toml` with:

```toml
nanocode = { git = "https://github.com/nanocodexyz/nanocode", package = "nanocode", default-features = false }
nanocode-executor = { git = "https://github.com/nanocodexyz/nanocode", package = "nanocode-executor" }
nanocode-durability = { git = "https://github.com/nanocodexyz/nanocode", package = "nanocode-durability" }
nanocode-types = { git = "https://github.com/nanocodexyz/nanocode", package = "nanocode-types" }
```
