//! nanoevolve init: scaffolds a target directory (manifest, task and evaluator template).

use crate::Result;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const EVALUATE: &str = r#"#!/bin/sh
# nanoevolve evaluator: ./evaluate.sh <mode> <worktree> <scratch> <out.json>
#
# mode is prepare (the baseline, once), eval (a candidate), quick or check (the agent's ./ne), or
# holdout (confirmation runs on fresh inputs seeded with $NE_SEED_SALT, if you support it).
# It runs from nanoevolve's copy of this directory; write only to <scratch> and <out.json>.
#
# Write to out.json: {"ok": bool, "stage": "build|test|measure|...", "score": number (higher is
# better), "scenarios": {"name": number}, "metrics": {"name": number}, "feedback": "what the agent
# should read"}. Run the gates first (build, tests, outputs identical to the baseline), then measure.
set -u
mode=$1 worktree=$2 scratch=$3 out=$4
cd "$worktree" || exit 1

fail() { # fail <stage> <log file>
  python3 -c 'import json,sys; print(json.dumps({"ok": False, "stage": sys.argv[1], "score": 0, "feedback": open(sys.argv[2], errors="replace").read()[-4000:]}))' "$1" "$2" >"$out"
  exit 0
}

# 1. Build and test. Replace with the repository's own commands.
# cargo test --release >"$scratch/test.log" 2>&1 || fail test "$scratch/test.log"

# 2. Measure, and write the report.
echo '{"ok": false, "stage": "todo", "score": 0, "feedback": "evaluate.sh is a template: fill in the build, the gates and the measurement"}' >"$out"
"#;

const TASK: &str = r#"# Goal

Say what to improve, for whom, and what "better" means in their words.

# Rules

- Keep every output identical to the baseline's (or say what may change).
- No special-casing the benchmark's inputs, sizes or names.

# Scoring

Say what the evaluator measures and how the score is computed.
"#;

pub fn init(dir: &Path, editable: &[String]) -> Result<()> {
    if dir.join("nanoevolve.json").exists() {
        return Err(format!("{} already has a nanoevolve.json", dir.display()).into());
    }
    fs::create_dir_all(dir)?;
    let name = dir.canonicalize()?.file_name().and_then(|s| s.to_str()).unwrap_or("target").to_owned();
    let editable = if editable.is_empty() { vec!["src/".to_owned()] } else { editable.to_vec() };
    let manifest = serde_json::json!({
        "name": name,
        "editable": editable,
        "evaluator": ["./evaluate.sh"],
        "task": "task.md",
        "models": [{"harness": "claude", "model": "", "thinking": "high"}],
        "workers": 2,
        "max_programs": 20,
    });
    fs::write(dir.join("nanoevolve.json"), serde_json::to_string_pretty(&manifest)? + "\n")?;
    fs::write(dir.join("task.md"), TASK)?;
    let ev = dir.join("evaluate.sh");
    fs::write(&ev, EVALUATE)?;
    fs::set_permissions(&ev, fs::Permissions::from_mode(0o755))?;
    Ok(())
}
