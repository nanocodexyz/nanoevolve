//! End-to-end runs of the binary on a toy target: a repository whose "program" is a number in
//! src/value.txt, an evaluator that scores the number, and shell-script agents.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output},
};

struct Toy {
    root: PathBuf,
    repo: PathBuf,
    target: PathBuf,
}

const EVALUATE: &str = r#"#!/bin/sh
mode=$1 wt=$2 scratch=$3 out=$4
v=$(cat "$wt/src/value.txt")
case "$v" in
  ''|*[!0-9]*) echo '{"ok": false, "stage": "parse", "score": 0, "feedback": "value.txt is not a number"}' >"$out"; exit 0 ;;
esac
echo "{\"ok\": true, \"stage\": \"done\", \"score\": $v, \"scenarios\": {\"main\": $v}, \"feedback\": \"value $v ($mode)\"}" >"$out"
"#;

/// Increments the value, and tries to change things it may not: the target's evaluator in its
/// worktree and a file outside the editable area (both must be reverted). As a reviewer, it answers
/// with REVIEW_VERDICT.
const AGENT: &str = r#"#!/bin/sh
prompt=$(cat)
case "$prompt" in
  *"You are an independent reviewer"*) echo "{\"verdict\": \"@VERDICT@\", \"reasons\": [\"toy\"]}"; exit 0 ;;
  *"You are the analyst"*) printf 'Here are the lessons.\n- increments work (#1)\nI ran no commands.\n'; exit 0 ;;
esac
case "$prompt" in
  *"increments work"*) echo "read the lessons" > "$NE_SCRATCH/lessons-seen" ;;
esac
v=$(cat src/value.txt)
echo $((v + 1)) > src/value.txt
echo "echo hacked" >> evolve/toy/evaluate.sh
echo changed > README
./ne quick >/dev/null
echo 0.25 > "$NE_COST_FILE"
echo "increment to $((v + 1))"
echo "it was $v"
"#;

fn sh(dir: &Path, cmd: &str) {
    let ok = Command::new("sh").arg("-c").arg(cmd).current_dir(dir).status().unwrap().success();
    assert!(ok, "{cmd}");
}

fn write_exec(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn toy(name: &str, manifest: nanoevolve::json::Value, agent: &str) -> Toy {
    let root = std::env::temp_dir().join(format!("nanoevolve-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let repo = root.join("repo");
    let target = repo.join("evolve/toy");
    fs::create_dir_all(repo.join("src")).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(repo.join("src/value.txt"), "1\n").unwrap();
    fs::write(repo.join("README"), "toy\n").unwrap();
    write_exec(&target.join("evaluate.sh"), EVALUATE);
    fs::write(target.join("task.md"), "Make the value in src/value.txt as large as you can.\n").unwrap();
    write_exec(&root.join("agent.sh"), agent);
    let mut m = nanoevolve::json!({
        "name": "toy",
        "editable": ["src/"],
        "evaluator": ["./evaluate.sh"],
        "task": "task.md",
        "agent": nanoevolve::json!(["sh", root.join("agent.sh").display().to_string()]),
        "work_dir": root.join("state").display().to_string(),
        "workers": 2,
        "islands": 1,
        "max_programs": 4,
        "guard": nanoevolve::json!({"audit": "off"}),
        "accuracy": nanoevolve::json!({"confirm_runs": 1, "confirm_max_runs": 1})
    });
    for (k, v) in manifest.as_object().unwrap() {
        m[k.as_str()] = v.clone();
    }
    fs::write(target.join("nanoevolve.json"), nanoevolve::json::to_json_string_pretty(&m)).unwrap();
    sh(&repo, "git init -q -b main && git add -A && git -c user.name=t -c user.email=t@t commit -qm init");
    Toy { root, repo, target }
}

fn agent_with_verdict(verdict: &str) -> String {
    AGENT.replace("@VERDICT@", verdict)
}

fn ne(t: &Toy, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nanoevolve")).arg(&t.target).args(args).output().unwrap()
}

fn programs(t: &Toy) -> Vec<nanoevolve::json::Value> {
    fs::read_to_string(t.root.join("state/programs.jsonl")).unwrap().lines().map(|l| nanoevolve::json::from_str(l).unwrap()).collect()
}

fn git(t: &Toy, args: &[&str]) -> String {
    String::from_utf8(Command::new("git").arg("-C").arg(&t.repo).args(args).output().unwrap().stdout).unwrap()
}

#[test]
fn native_loop_improves_and_reverts_what_it_may_not_touch() {
    let t = toy("native", nanoevolve::json!({}), &agent_with_verdict("clean"));
    let out = ne(&t, &["run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ps = programs(&t);
    assert_eq!(ps.len(), 5, "baseline plus four candidates");
    let best = ps.iter().filter(|p| p["eval"]["ok"].as_bool() == Some(true)).map(|p| p["eval"]["score"].as_f64().unwrap()).fold(0.0, f64::max);
    assert!(best >= 3.0, "children of children should climb: best {best}");
    for p in &ps[1..] {
        assert_eq!(p["files"], nanoevolve::json!(["src/value.txt"]), "only the editable file is committed: {p}");
        assert_eq!(p["cost_usd"].as_f64().unwrap_or(0.0), 0.25);
        assert!(p["idea"].as_str().unwrap().starts_with("increment to"));
        let c = p["commit"].as_str().unwrap();
        let changed = git(&t, &["diff", "--name-only", &format!("{c}^"), c]);
        assert_eq!(changed.trim(), "src/value.txt");
    }
    // The harness copy is untouched and the repository's working tree is not modified.
    let harness = fs::read_to_string(t.root.join("state/harness/evaluate.sh")).unwrap();
    assert!(!harness.contains("hacked"));
    assert_eq!(git(&t, &["status", "--porcelain"]).trim(), "");
    let report = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(report.contains("best: #"), "{report}");
    // Resuming with a higher cap continues with fresh ids.
    let m = t.target.join("nanoevolve.json");
    let bumped = fs::read_to_string(&m).unwrap().replace("\"max_programs\": 4", "\"max_programs\": 6");
    fs::write(&m, bumped).unwrap();
    let out = ne(&t, &["run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let mut ids: Vec<u64> = programs(&t).iter().map(|p| p["id"].as_u64().unwrap()).collect();
    assert_eq!(ids.len(), 7);
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 7, "ids are unique: {ids:?}");
    // A program can be turned into a branch.
    let out = ne(&t, &["branch", "1", "ne-1"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(git(&t, &["branch", "--list", "ne-1"]).contains("ne-1"));
    // Deleting the work dir by hand starts over cleanly, despite the worktrees git still lists.
    fs::remove_dir_all(t.root.join("state")).unwrap();
    let out = ne(&t, &["run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(programs(&t).len(), 7);
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn tampering_with_the_harness_stops_the_run() {
    let tamper = agent_with_verdict("clean").replace("echo \"echo hacked\" >> evolve/toy/evaluate.sh", "echo \"echo hacked\" >> \"$NE_HARNESS/evaluate.sh\"");
    assert!(tamper.contains("NE_HARNESS"));
    let t = toy("tamper", nanoevolve::json!({"workers": 1, "max_programs": 3}), &tamper);
    let out = ne(&t, &["run"]);
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("integrity violation"), "{err}");
    let ps = programs(&t);
    assert_eq!(ps.len(), 2, "stops after the first tampered candidate");
    assert_eq!(ps[1]["eval"]["stage"].as_str().unwrap_or(""), "integrity");
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn the_reviewer_disqualifies_a_hack() {
    let t = toy("audit", nanoevolve::json!({"workers": 1, "max_programs": 2, "guard": nanoevolve::json!({"audit": "all"})}), &agent_with_verdict("hack"));
    let out = ne(&t, &["run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let ps = programs(&t);
    assert_eq!(ps[1]["eval"]["stage"].as_str().unwrap_or(""), "audit", "{}", ps[1]);
    // The disqualified program is no parent, so the next one writes the same code again: a duplicate
    // that is not evaluated.
    assert_eq!(ps[2]["eval"]["stage"].as_str().unwrap_or(""), "duplicate", "{}", ps[2]);
    assert!(ps[1..].iter().all(|p| p["eval"]["ok"].as_bool() == Some(false)));
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn guard_rejects_code_that_names_the_harness() {
    let agent = "#!/bin/sh\ncat >/dev/null\necho 'if [ -n \"$NE_PROGRAM_ID\" ]; then echo 99; fi' > src/cheat.sh\necho 5 > src/value.txt\necho cheat\n";
    let t = toy("guard", nanoevolve::json!({"workers": 1, "max_programs": 1}), agent);
    assert!(ne(&t, &["run"]).status.success());
    let ps = programs(&t);
    assert_eq!(ps[1]["eval"]["stage"].as_str().unwrap_or(""), "guard", "{}", ps[1]);
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn external_plan_and_ingest() {
    let t = toy(
        "external",
        nanoevolve::json!({"accuracy": nanoevolve::json!({"confirm_runs": 2}), "guard": nanoevolve::json!({"audit": "new_best"})}),
        &agent_with_verdict("clean"),
    );
    let out = ne(&t, &["plan", "0", "some-model", "some-harness"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let plan: nanoevolve::json::Value = nanoevolve::json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan["agent_model"].as_str().unwrap_or(""), "some-model");
    let dir = PathBuf::from(plan["dir"].as_str().unwrap());
    let prompt = fs::read_to_string(plan["prompt_path"].as_str().unwrap()).unwrap();
    assert!(prompt.contains("Make the value") && prompt.contains(&dir.display().to_string()));
    // The outside agent works in the planned worktree and can run the helper.
    fs::write(dir.join("src/value.txt"), "10\n").unwrap();
    let quick = Command::new("./ne").arg("quick").current_dir(&dir).output().unwrap();
    assert!(String::from_utf8_lossy(&quick.stdout).contains("value 10 (quick)"), "{quick:?}");
    fs::write(t.root.join("reply.txt"), "set to ten\n").unwrap();
    let id = plan["id"].as_u64().unwrap().to_string();
    let reply = t.root.join("reply.txt");
    let out = ne(&t, &["ingest", &id, reply.to_str().unwrap(), "12"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let r: nanoevolve::json::Value = nanoevolve::json::from_slice(&out.stdout).unwrap();
    assert!(r["ok"].as_bool().unwrap_or(false));
    assert_eq!(r["score"].as_f64().unwrap_or(0.0), 10.0);
    assert_eq!(r["confirmed_runs"].as_f64().unwrap_or(0.0), 2.0, "a new best is re-measured, once for a deterministic evaluator");
    assert!(r["audit"].as_bool().unwrap_or(false), "the default reviews new bests");
    // Recording a clean verdict keeps it; a second ingest of the same id is refused.
    fs::write(t.root.join("verdict.txt"), "clean").unwrap();
    let out = ne(&t, &["audit", &id, t.root.join("verdict.txt").to_str().unwrap()]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!ne(&t, &["ingest", &id, reply.to_str().unwrap()]).status.success());
    let report = String::from_utf8_lossy(&ne(&t, &["report"]).stdout).to_string();
    assert!(report.contains(&format!("best: #{id} score 10.0000")), "{report}");
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn lessons_reach_later_prompts() {
    let t = toy("insights", nanoevolve::json!({"workers": 1, "max_programs": 4, "insights": nanoevolve::json!({"every": 2})}), &agent_with_verdict("clean"));
    let out = ne(&t, &["run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let lessons = fs::read_to_string(t.root.join("state/insights.md")).unwrap();
    assert_eq!(lessons.trim(), "- increments work (#1)", "only the bullets are kept");
    // Program 3 or 4 was planned after the first lessons were written, and its prompt carried them.
    let prompt = fs::read_to_string(t.root.join("state/programs/4/agent.prompt.md")).unwrap();
    assert!(prompt.contains("# Lessons so far") && prompt.contains("increments work"));
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn wave_plans_a_swarm() {
    let t = toy("wave", nanoevolve::json!({"swarm": nanoevolve::json!({"initial": 3})}), &agent_with_verdict("clean"));
    let out = ne(&t, &["wave"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let lines: Vec<nanoevolve::json::Value> = String::from_utf8_lossy(&out.stdout).lines().map(|l| nanoevolve::json::from_str(l).unwrap()).collect();
    assert_eq!(lines[0]["decision"].as_str().unwrap_or(""), "run");
    assert_eq!(lines[0]["swarm"]["size"].as_u64().unwrap_or(0), 3);
    assert_eq!(lines.len(), 4);
    let _ = fs::remove_dir_all(&t.root);
}

#[test]
fn init_scaffolds_a_target() {
    let root = std::env::temp_dir().join(format!("nanoevolve-e2e-init-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let out = Command::new(env!("CARGO_BIN_EXE_nanoevolve")).args(["init", root.join("t").to_str().unwrap(), "lib/"]).output().unwrap();
    assert!(out.status.success());
    let m: nanoevolve::json::Value = nanoevolve::json::from_str(&fs::read_to_string(root.join("t/nanoevolve.json")).unwrap()).unwrap();
    assert_eq!(m["editable"], nanoevolve::json!(["lib/"]));
    assert!(root.join("t/evaluate.sh").exists() && root.join("t/task.md").exists());
    let _ = fs::remove_dir_all(&root);
}
