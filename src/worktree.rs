//! Worktrees: one per slot, checked out at the parent program, with the ./ne helper and the slot's
//! environment; and staging an agent's changes as a candidate commit.

use crate::{
    Result,
    config::Config,
    guard,
    util::{clip, git, sh_quote},
};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

const HELPER: &str = r#"#!/bin/sh
# nanoevolve helper: ./ne quick (the default) or ./ne check. Runs the target's evaluator on this
# worktree and prints its JSON report.
here=$(cd "$(dirname "$0")" && pwd)
. "$here/.ne/env"
mode=${1:-quick}
case "$mode" in quick|check) ;; *) echo "usage: ./ne [quick|check]" >&2; exit 2 ;; esac
mkdir -p "$NE_SCRATCH"
out="$NE_SCRATCH/ne-$mode.json"
rm -f "$out"
cd @HARNESS@ && @EVALUATOR@ "$mode" "$here" "$NE_SCRATCH" "$out"
code=$?
if [ -f "$out" ]; then cat "$out"; echo; else echo "the evaluator wrote no report (exit $code)" >&2; fi
exit $code
"#;

/// Files nanoevolve puts in a worktree; never part of a candidate.
pub fn is_ours(path: &str) -> bool {
    path == "ne" || path.starts_with(".ne/")
}

/// Resolves the evaluator (or setup) command against the harness copy: a relative program path with a
/// slash in it names a file of the target.
pub fn resolve_command(cfg: &Config, argv: &[String]) -> Vec<String> {
    let mut v = argv.to_vec();
    if let Some(p) = v.first_mut()
        && p.contains('/')
        && !Path::new(p.as_str()).is_absolute()
    {
        *p = cfg.harness.join(p.as_str()).display().to_string();
    }
    v
}

/// Checks out commit in the worktree at dir (creating it), writes ./ne and .ne/env, and runs setup.
pub fn prepare(cfg: &Config, dir: &Path, slot: usize, commit: &str) -> Result<()> {
    if !dir.exists() {
        fs::create_dir_all(dir.parent().ok_or("slot dir has no parent")?)?;
        // A work dir deleted by hand leaves its worktrees registered in the repository.
        git(&cfg.repo, &["worktree", "prune"])?;
        git(&cfg.repo, &["worktree", "add", "-q", "--detach", &dir.display().to_string(), &cfg.base])?;
    }
    git(dir, &["checkout", "-q", "-f", "--detach", commit])?;
    git(dir, &["clean", "-q", "-fdx", "-e", "/ne", "-e", "/.ne"])?;
    fs::create_dir_all(dir.join(".ne"))?;
    fs::create_dir_all(cfg.scratch_dir(slot))?;
    let env: String = cfg.env_for(slot).into_iter().map(|(k, v)| format!("export {k}={}\n", sh_quote(&v))).collect();
    fs::write(dir.join(".ne").join("env"), env)?;
    let helper = dir.join("ne");
    match &cfg.helper_script {
        Some(h) => {
            fs::copy(h, &helper)?;
        }
        None => {
            let eval = resolve_command(cfg, &cfg.evaluator).iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" ");
            fs::write(&helper, HELPER.replace("@HARNESS@", &sh_quote(&cfg.harness.display().to_string())).replace("@EVALUATOR@", &eval))?;
        }
    }
    fs::set_permissions(&helper, fs::Permissions::from_mode(0o755))?;
    run_setup(cfg, dir, slot)
}

fn run_setup(cfg: &Config, dir: &Path, slot: usize) -> Result<()> {
    if cfg.setup.is_empty() {
        return Ok(());
    }
    let argv = resolve_command(cfg, &cfg.setup);
    let o = Command::new(&argv[0]).args(&argv[1..]).arg(dir).arg(cfg.scratch_dir(slot)).current_dir(&cfg.harness).envs(cfg.env_for(slot)).output()?;
    if !o.status.success() {
        return Err(format!("setup failed: {}", clip(&String::from_utf8_lossy(&o.stderr), 2000)).into());
    }
    Ok(())
}

/// Reverts everything outside the editable area (and protected paths and the target's own directory),
/// stages the rest, and returns the changed files and line count.
pub fn stage_changes(cfg: &Config, dir: &Path) -> Result<(Vec<String>, usize)> {
    let harness = cfg.harness_in_repo();
    let status = git(dir, &["status", "--porcelain", "-uall", "--no-renames"])?;
    for line in status.lines() {
        if line.len() < 4 {
            continue;
        }
        let path = line[3..].trim().trim_matches('"').to_owned();
        if is_ours(&path) {
            continue;
        }
        let editable = cfg.editable.iter().any(|e| e.is_empty() || e == "." || path.starts_with(e.as_str()));
        let in_harness = harness.as_deref().is_some_and(|h| path.starts_with(h));
        if !editable || guard::protected(&cfg.guard, &path) || in_harness {
            if line.starts_with("??") {
                let _ = fs::remove_file(dir.join(&path));
            } else {
                git(dir, &["checkout", "HEAD", "--", &path])?;
            }
        }
    }
    git(dir, &["add", "-A", "--", ".", ":(exclude)ne", ":(exclude).ne"])?;
    let numstat = git(dir, &["diff", "--cached", "--numstat"])?;
    let mut files = Vec::new();
    let mut lines = 0;
    for l in numstat.lines() {
        let mut it = l.split('\t');
        let a: usize = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        let d: usize = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
        if let Some(f) = it.next() {
            files.push(f.to_owned());
        }
        lines += a + d;
    }
    Ok((files, lines))
}

/// Commits the staged candidate and returns its commit.
pub fn commit(dir: &Path, id: usize, idea: &str) -> Result<String> {
    let title = format!("ne-{id}: {}", idea.lines().next().unwrap_or("candidate"));
    git(dir, &["-c", "user.name=nanoevolve", "-c", "user.email=nanoevolve@localhost", "commit", "-q", "--no-verify", "-m", &title])?;
    Ok(git(dir, &["rev-parse", "HEAD"])?.trim().to_owned())
}

/// The diff of a commit against the base over the editable paths.
pub fn diff_vs_base(cfg: &Config, commit: &str) -> String {
    diff(cfg, &cfg.base, commit, 2)
}

pub fn diff(cfg: &Config, from: &str, to: &str, context: usize) -> String {
    let u = format!("-U{context}");
    let mut args = vec!["diff", "--stat", "-p", u.as_str(), from, to, "--"];
    args.extend(cfg.editable.iter().map(String::as_str));
    git(&cfg.repo, &args).unwrap_or_default()
}
