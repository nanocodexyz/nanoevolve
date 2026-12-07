//! Mutation and review agents are commands, not linked code: nanoevolve runs one per session in the
//! slot's worktree, with the prompt on stdin, and reads its reply from stdout. The default is
//! nanocode's headless mode; any agent CLI that takes a prompt on stdin works.
//!
//! The `AgentBackend` trait lets nanocode (and other agents) run IN-PROCESS with zero subprocess
//! spawning, while keeping the CLI/process fallback for backwards compatibility.

use crate::{
    Result,
    config::{Config, ModelChoice},
    util::tail,
};
use std::{
    fs,
    io::Write,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

// ---- AgentBackend trait and associated types ----

/// A request to run one agent session.
pub struct AgentRequest {
    /// The prompt text (also written to prompt_file).
    pub prompt: String,
    /// Model identifier (e.g. "claude-3-7-sonnet").
    pub model: String,
    /// Harness identifier (e.g. "nanocode", "anthropic").
    pub harness: String,
    /// Thinking level ("high", "low", "none").
    pub thinking: String,
    /// Working directory for the agent.
    pub dir: PathBuf,
    /// Session timeout.
    pub timeout: Duration,
    /// Environment variables for the session.
    pub env: Vec<(String, String)>,
    /// Slot number (for scratch dir).
    pub slot: usize,
    /// Program ID.
    pub id: usize,
    /// Path where the agent should write its cost in USD.
    pub cost_file: PathBuf,
}

/// Token usage for one agent session.
#[derive(Clone, Debug, Default)]
pub struct UsageReport {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost_usd: f64,
}

/// The response from one agent session.
pub struct AgentResponse {
    /// The agent's final reply text.
    pub reply: String,
    /// Session cost in USD (from cost file or usage report).
    pub cost_usd: f64,
    /// Whether the session was killed by its timeout.
    pub timed_out: bool,
    /// Wall-clock seconds elapsed.
    pub secs: f64,
    /// Optional token usage statistics.
    pub usage: Option<UsageReport>,
}

impl From<AgentResponse> for AgentRun {
    fn from(r: AgentResponse) -> Self {
        AgentRun { reply: r.reply, cost_usd: r.cost_usd, timed_out: r.timed_out, secs: r.secs }
    }
}

/// A backend that can run agent sessions in-process (or fall back to subprocess).
///
/// Implement this trait to run nanocode in-process (zero subprocess spawning).
/// The default subprocess-based path is used when no `AgentBackend` is registered.
pub trait AgentBackend: Send + Sync + 'static {
    /// Run one agent session and return its response.
    fn run_session(&self, req: AgentRequest) -> Result<AgentResponse>;

    /// A short name identifying this backend (e.g. "subprocess", "nanocode-inprocess").
    fn name(&self) -> &str;
}

/// A global registry for the in-process backend.
/// When set, `agent::run` will use this backend instead of spawning a subprocess.
static BACKEND: std::sync::OnceLock<Box<dyn AgentBackend>> = std::sync::OnceLock::new();

/// Register a global in-process backend. Must be called before any `agent::run`.
/// Returns `false` if a backend was already registered.
pub fn register_backend(backend: Box<dyn AgentBackend>) -> bool {
    BACKEND.set(backend).is_ok()
}

/// Returns the registered backend, if any.
pub fn backend() -> Option<&'static dyn AgentBackend> {
    BACKEND.get().map(|b| b.as_ref())
}

pub struct AgentRun {
    /// The agent's reply (the end of its stdout).
    pub reply: String,
    /// What the session cost, if the agent wrote it to NE_COST_FILE.
    pub cost_usd: f64,
    pub timed_out: bool,
    pub secs: f64,
}

pub struct Session<'a> {
    pub model: &'a ModelChoice,
    pub prompt: &'a str,
    pub dir: &'a Path,
    pub slot: usize,
    pub id: usize,
    /// Where the prompt, stdout, stderr and cost files go, named <name>.*.
    pub log_dir: &'a Path,
    pub name: &'a str,
    pub timeout: Duration,
}

/// Fills in the agent command's placeholders. An argument that is exactly one placeholder resolving to
/// an empty string is dropped, along with the --flag before it, so the agent's own default applies.
pub fn command_line(template: &[String], vars: &[(&str, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for arg in template {
        if vars.iter().any(|(k, v)| v.is_empty() && arg == &format!("{{{k}}}")) {
            if out.last().is_some_and(|f| f.starts_with('-')) {
                out.pop();
            }
            continue;
        }
        let mut a = arg.clone();
        for (k, v) in vars {
            a = a.replace(&format!("{{{k}}}"), v);
        }
        out.push(a);
    }
    out
}

pub fn run(cfg: &Config, s: Session<'_>) -> Result<AgentRun> {
    fs::create_dir_all(s.log_dir)?;
    let prompt_file = s.log_dir.join(format!("{}.prompt.md", s.name));
    let cost_file = s.log_dir.join(format!("{}.cost", s.name));
    // Use in-process backend if registered, otherwise fall through to subprocess.
    if let Some(bk) = backend() {
        fs::write(&prompt_file, s.prompt)?;
        let req = AgentRequest {
            prompt: s.prompt.to_owned(),
            model: s.model.model.clone(),
            harness: s.model.harness.clone(),
            thinking: s.model.thinking.clone(),
            dir: s.dir.to_owned(),
            timeout: s.timeout,
            env: cfg.env_for(s.slot),
            slot: s.slot,
            id: s.id,
            cost_file,
        };
        let resp = bk.run_session(req)?;
        return Ok(AgentRun { reply: resp.reply, cost_usd: resp.cost_usd, timed_out: resp.timed_out, secs: resp.secs });
    }
    let out_file = s.log_dir.join(format!("{}.out", s.name));
    fs::write(&prompt_file, s.prompt)?;
    let _ = fs::remove_file(&cost_file);
    let vars = [
        ("model", s.model.model.clone()),
        ("harness", s.model.harness.clone()),
        ("thinking", s.model.thinking.clone()),
        ("dir", s.dir.display().to_string()),
        ("prompt_file", prompt_file.display().to_string()),
        ("id", s.id.to_string()),
        ("slot", s.slot.to_string()),
        ("web_search", if cfg.web_search { "on".into() } else { "off".into() }),
    ];
    let argv = command_line(&cfg.agent, &vars);
    let t0 = Instant::now();
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(s.dir)
        .envs(cfg.env_for(s.slot))
        .env("NE_COST_FILE", &cost_file)
        .stdin(Stdio::piped())
        .stdout(fs::File::create(&out_file)?)
        .stderr(fs::File::create(s.log_dir.join(format!("{}.err", s.name)))?)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("starting agent {:?}: {e}", argv[0]))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(s.prompt.as_bytes());
    }
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if t0.elapsed() >= s.timeout {
            timed_out = true;
            kill_group(child.id(), "TERM");
            std::thread::sleep(Duration::from_secs(5));
            kill_group(child.id(), "KILL");
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(250));
    };
    let stdout = fs::read_to_string(&out_file).unwrap_or_default();
    let mut reply = final_message(&stdout);
    if timed_out {
        reply = format!("(timed out before finishing)\n{reply}");
    } else if reply.is_empty() {
        reply = format!("(the agent printed nothing; {})", status.map(|s| s.to_string()).unwrap_or_default());
    }
    let cost_usd = fs::read_to_string(&cost_file).ok().and_then(|s| s.trim().parse::<f64>().ok()).unwrap_or(0.0);
    Ok(AgentRun { reply, cost_usd, timed_out, secs: t0.elapsed().as_secs_f64() })
}

/// The agent's final message: from the last line that starts with "Title:" (agents that stream every
/// message to stdout print their working notes first), else the end of stdout.
pub fn final_message(stdout: &str) -> String {
    let lines: Vec<&str> = stdout.lines().collect();
    if let Some(i) = lines.iter().rposition(|l| l.trim_start().trim_start_matches(['#', '*', ' ']).starts_with("Title:")) {
        let first = lines[i].trim_start().trim_start_matches(['#', '*', ' ']).trim_start_matches("Title:").trim().trim_end_matches('*').trim();
        let rest = lines[i + 1..].join("\n");
        return tail(&format!("{first}\n{rest}"), 8000).trim().to_owned();
    }
    tail(stdout.trim(), 8000).trim().to_owned()
}

fn kill_group(pid: u32, signal: &str) {
    let _ = Command::new("kill").arg(format!("-{signal}")).arg("--").arg(format!("-{pid}")).status();
}

#[cfg(test)]
mod tests {
    use super::command_line;

    #[test]
    fn the_reply_starts_at_the_last_title() {
        let out = "Now edit FlashArb.\nTitle: draft\nworking...\n**Title: Golden-section sizing**\nwhy it helps\n";
        assert_eq!(super::final_message(out), "Golden-section sizing\nwhy it helps");
        assert_eq!(super::final_message("just a reply\n"), "just a reply");
    }

    #[test]
    fn empty_placeholders_drop_their_flag() {
        let t: Vec<String> = ["nanocode", "exec", "--harness", "{harness}", "--model", "{model}", "--thinking", "{thinking}", "-C", "{dir}"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let v = command_line(&t, &[("harness", String::new()), ("model", "m1".into()), ("thinking", "high".into()), ("dir", "/w".into())]);
        assert_eq!(v, ["nanocode", "exec", "--model", "m1", "--thinking", "high", "-C", "/w"]);
        let v = command_line(&["sh".into(), "-c".into(), "echo {id}-{slot}".into()], &[("id", "3".into()), ("slot", "1".into())]);
        assert_eq!(v, ["sh", "-c", "echo 3-1"]);
    }
}
