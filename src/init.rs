//! nanoevolve init: scaffolds a target directory (manifest, task and evaluator template).

use crate::Result;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const EVALUATE: &str = r#"#!/bin/sh
# nanoevolve evaluator: ./evaluate.sh <mode> <worktree> <scratch> <out.json>
# Replace this with something that scores the program's output.
mode=$1 wt=$2 scratch=$3 out=$4
score=1.0
echo "{"ok": true, "stage": "done", "score": $score, "scenarios": {}, "feedback": "mode=$mode"}" > "$out"
"#;

const TASK: &str = "Describe the goal here.

Scoring: the evaluator in evaluate.sh measures progress.
";

pub fn init(dir: &Path, editable: &[String]) -> Result<()> {
    fs::create_dir_all(dir)?;
    let editable_list: Vec<crate::json::Value> = editable.iter().map(|s| crate::json::Value::String(s.clone())).collect();
    let manifest = crate::json!({
        "name": dir.file_name().and_then(|s| s.to_str()).unwrap_or("target"),
        "editable": editable_list,
        "evaluator": ["./evaluate.sh"],
        "task": "task.md",
        "workers": 2usize,
        "islands": 2usize,
        "max_programs": 20usize,
        "agent_timeout_min": 45u64,
        "guard": crate::json!({"audit": "off"})
    });
    fs::write(
        dir.join("nanoevolve.json"),
        crate::json::to_string_pretty(&manifest)
            + "
",
    )?;
    fs::write(dir.join("task.md"), TASK)?;
    let ev = dir.join("evaluate.sh");
    fs::write(&ev, EVALUATE)?;
    fs::set_permissions(&ev, fs::Permissions::from_mode(0o755))?;
    Ok(())
}
