# nanoevolve

Evolutionary search over code where every mutation is a full coding-agent session, in the style of AlphaEvolve. Programs live on islands; parents come from a MAP-Elites grid per island, inspirations from the best and from other islands, and the best migrate between islands. Each candidate is gated, measured, re-measured if it would lead, and read by a reviewer before it counts.

nanoevolve is one small binary (Rust, two dependencies: serde and serde_json). It holds no targets, links no agent and keeps no run state in your repository:

- **Targets live with the code they optimize.** A target is a directory with `nanoevolve.json`, a task file and an evaluator, usually inside the repository it evolves (for example `evolve/<name>/`). nanoevolve copies it into the run's work dir and evaluates from that copy, so agents can't edit the evaluator.
- **Agents are commands.** Each mutation runs an agent CLI in a git worktree, with the prompt on stdin and the reply on stdout. The default is [nanocode](https://github.com/nanocodexyz/nanocode)'s headless `nanocode exec`, so Claude, Codex and the other harnesses nanocode supports all work. Any CLI that reads a prompt on stdin works.
- **State lives outside the repository**, in `~/.local/state/nanoevolve/<name>` (or `$NANOEVOLVE_HOME/<name>`). Candidates are commits on detached worktrees of your repository. `nanoevolve <target> branch <id> <name>` turns one into a branch.
- **Orchestrators can run the agents themselves.** `plan`/`wave` write prompts and worktrees, and `ingest` scores what came back. Any system that can spawn agents can drive the search without nanoevolve knowing about it.

```
              ┌──────────────────────────── nanoevolve ────────────────────────────┐
 your repo    │ plan: island, parent, inspirations ─► worktree at parent + ./ne    │
 evolve/x/ ──►│ agent command (nanocode exec …) edits the editable paths           │
 (manifest,   │ stage + commit ─► guards ─► evaluator ─► confirm ─► reviewer       │
  task,       │ record in programs.jsonl ─► MAP-Elites, migration, rotation, swarm │
  evaluator)  └─────────────────────── state: ~/.local/state/nanoevolve/x ────────┘
```

## Install

```sh
cargo install --git https://github.com/nanocodexyz/nanoevolve
curl -fsSL https://nanocode.xyz/install | sh   # the default agent
```

## Quick start

```sh
cd your-repo
nanoevolve init evolve/speed src/          # nanoevolve.json, task.md and an evaluate.sh template
$EDITOR evolve/speed/task.md evolve/speed/evaluate.sh
git add evolve/speed && git commit -m "evolve: speed target"
nanoevolve evolve/speed baseline           # evaluates the unmodified code once
nanoevolve evolve/speed calibrate 5        # optional: measures evaluator noise
nanoevolve evolve/speed                    # runs the search; resumes where it stopped
nanoevolve evolve/speed report
nanoevolve evolve/speed branch 7 speed-7   # review the winner as a branch
```

[examples/fib](examples/fib) is a complete target in this repository: `nanoevolve examples/fib/target`.

## A target

```jsonc
{
  "name": "speed",                       // default: the directory's name
  "editable": ["src/"],                  // the only paths agents may change; the rest is reverted
  "evaluator": ["./evaluate.sh"],        // run from nanoevolve's copy of this directory
  "task": "task.md",                     // the goal, the rules, how it is scored
  "base": "HEAD",                        // pinned to a commit on first use
  "models": [
    {"harness": "claude", "model": "claude-opus-5-5", "thinking": "high", "weight": 2},
    {"harness": "codex", "model": "gpt-6.2-sol", "thinking": "high", "weight": 1, "budget_usd": 50}
  ],
  "workers": 4, "islands": 2, "max_programs": 40, "agent_timeout_min": 45,
  "budget_usd": 0,                       // cap on reported spend; 0 = none
  "focus": ["memory layout", "algorithmic changes"],   // one line per island
  "env": {"CARGO_TARGET_DIR": "{scratch}/target"},    // {scratch}, {slot}, {work_dir}
  "setup": [],                           // run in each worktree after checkout
  "agent": [],                           // default: nanocode exec --harness {harness} --model {model} --thinking {thinking}
  "guard": {}, "accuracy": {}, "rotation": null, "swarm": null, "preferences": null
}
```

Only `editable`, `evaluator` and `task` are required. Unknown keys are an error, so typos fail at load time.

### The evaluator

`<evaluator...> <mode> <worktree> <scratch> <out.json>`, with the working directory set to the harness copy. Modes:

- `prepare`: the baseline, once. Record baseline measurements here, for example under `$NE_WORK_DIR`.
- `eval`: a candidate.
- `quick` and `check`: what the agent's `./ne quick` and `./ne check` run (a fast measurement, and the correctness gates only).
- `holdout`: optional. Confirmation runs on fresh inputs derived from `$NE_SEED_SALT`, which agents never see.

It writes `{"ok", "stage", "score", "scenarios", "metrics", "feedback"}` to `out.json`. A higher `score` is better. `scenarios` holds per-scenario scores (they drive the default MAP-Elites cells and the rotation's Pareto front), `metrics` holds anything else worth showing, and `feedback` is the report the next agent reads. Run the cheap deterministic gates first (build, tests, outputs identical to the baseline), then measure. Write only to `<scratch>` and `<out.json>`: the harness copy is hashed, and a change to it stops the run.

The environment has `NE_WORK_DIR`, `NE_SCRATCH`, `NE_SLOT`, `NE_PROGRAM_ID`, `NE_ARTIFACTS` (a per-program directory), `NE_OPPONENTS`, `NE_BASE` and `NE_SEED_SALT`, plus the manifest's `env`. Evaluators that spend money (LLM judges) can append `{"usd": x}` lines to `$NE_WORK_DIR/eval_costs.jsonl` to count toward `budget_usd`.

### The agent command

Placeholders: `{model}`, `{harness}`, `{thinking}`, `{dir}`, `{prompt_file}`, `{id}`, `{slot}` and `{web_search}` (`on`/`off`). An argument that is exactly a placeholder resolving to an empty string is dropped along with the flag before it, so an empty `model` falls back to the agent's default. The agent runs in the worktree with the slot's environment. Its stdout is the reply, whose first line is the idea's title. If it writes a number to `$NE_COST_FILE`, that becomes the session's cost. Sessions past `agent_timeout_min` are killed with their process group.

## Commands

    nanoevolve init <dir> [editable...]          scaffold a target
    nanoevolve <target> [run]                    run the search (resumes from the work dir)
    nanoevolve <target> baseline | report | where
    nanoevolve <target> branch <id> <name>       a branch at a program's commit
    nanoevolve <target> calibrate [n]            A/A test of the evaluator -> noise.json
    nanoevolve <target> reeval <id>
    nanoevolve <target> refresh-harness          copy the target directory again (after editing the evaluator)

    nanoevolve <target> plan <slot> [model] [harness] [thinking]
    nanoevolve <target> wave                     a wave sized by the swarm schedule (and rotation)
    nanoevolve <target> rotate <slot,slot,...>
    nanoevolve <target> ingest <id> <reply-file> [secs]
    nanoevolve <target> audit-plan <id>
    nanoevolve <target> audit <id> <verdict-file> [model]

    nanoevolve <target> refit | surveys          preference targets

`<target>` is a `nanoevolve.json` or the directory that holds it.

## Driving it from an orchestrator

`wave` prints a decision line, then one JSON plan per agent: `id`, `dir` (a prepared worktree with `./ne`), `prompt_path`, `agent_model`, `harness` and `thinking`. Run an agent per plan however you like, save its final message to a file, and call `ingest <id> <file> <secs>`. Ingest prints `{"ok", "score", "audit", "audit_prompt", ...}`. When `audit` is true, run a reviewer on `audit_prompt` and record its answer with `audit <id> <file>`. Repeat until the decision is `stop`. Ingest exits non-zero on an integrity violation, so a driver stops too.

## Accuracy and reward-hack guards

```jsonc
"accuracy": {
  "confirm_runs": 2,      // a would-be new best is evaluated this many more times (0 = off)
  "confirm_mode": "eval", // or "holdout"
  "select": "lcb",        // lcb (mean - z * stderr), median, mean or min of the fresh runs
  "z": 1.0,
  "min_gain_pct": 0.5,    // smaller gaps (or under 2x calibrated noise) are close calls
  "confirm_max_runs": 8   // close calls race: both challenger and champion get more runs
},
"guard": {
  "forbid": ["scenario_name", "4096"], // strings no added code may contain
  "protected": ["tests/fixtures/"],    // editable paths agents may not change
  "watch": [],                         // extra files that must not change during a wave
  "keep_tests": true,                  // reject deleted or ignored tests
  "audit": "new_best",                 // reviewer on would-be new bests; "all" or "off"
  "audit_model": "", "audit_harness": ""
}
```

- **Winner's curse.** Picking the max of many noisy evaluations picks noise. Would-be bests are re-measured and scored on the fresh runs only.
- **Overfitting the benchmark.** `holdout` re-measures on inputs agents never saw.
- **Nondeterminism.** A gate that fails on any confirmation run fails the candidate.
- **Reading the harness.** Added code that names `NE_*` variables, harness files or `forbid` strings fails before it is measured (comments are allowed).
- **Weakening tests.** Deleted tests and new `#[ignore]`s fail. Protected paths and the target's own directory are reverted.
- **Tampering.** The harness copy and `watch` paths are hashed when a wave starts and checked before and after each candidate is scored.
- **Everything else.** A reviewer agent reads each would-be best's diff against the task's rules. `hack` disqualifies it. `suspect` quarantines it (it is kept, but never used as a parent or counted as the best) until a `clean` verdict is recorded.
- **Telling agents.** Every prompt lists what is enforced.

## Optimizer rotation and swarm size

A plateau switches optimizers instead of stopping. An optimizer is a model, a harness, a strategy (`evolve`, `reflective`, `rewrite`, `crossover`, `autotune`) and whether it sees the history:

```jsonc
"rotation": {
  "plateau_pct": 1.0, "plateau_window": 0, "slice_evals": 12, "budget_evals": 60,
  "optimizers": [
    {"name": "evolve",  "harness": "claude", "model": "claude-opus-5-5", "strategy": "evolve"},
    {"name": "rewrite", "harness": "codex",  "model": "gpt-6.2-sol",     "strategy": "rewrite", "inherit_history": false}
  ]
},
"swarm": {"initial": 3, "min": 2, "max": 12, "grow": 2.0, "grow_above_pct": 1.0, "shrink": 0.5, "shrink_below_pct": 0.25, "patience": 1}
```

Each switch starts an epoch seeded from the current best. The rotation stops when every optimizer is stuck at the same best or the budget is spent. The swarm schedule treats the wave size like a learning rate: a wave that gains doubles the next one, and flat waves halve it. Both drive `wave`.

## Preference targets

When "better" is a matter of taste, the evaluator returns pairwise `comparisons` from an LLM judge against the baseline and the incumbent. nanoevolve fits a Bradley-Terry rating over the judge's verdicts and human labels, weights the judge by how often people agree with it, and writes surveys for the pairs that would change a decision most to `work_dir/surveys/pending/`. Answers go in `surveys/answered/`. nanoevolve never contacts anyone: whatever drives the run delivers the surveys. See `src/prefs.rs` for the `preferences` section.

## Lessons from real runs

- Wall time on a shared machine can be 10-50% noisy. Counters such as user-space instructions are stable to about 0.02%, but they overstate SIMD wins. Score on cycles and recheck wall time on an idle machine.
- Different models search differently: some make large rewrites, others safe 1-5% tweaks. Mix them, and rotate on plateaus.
- Gate hard on correctness: reference outputs, byte-identical results against the baseline, and determinism across thread counts.

## License

MIT or Apache-2.0, at your option.
