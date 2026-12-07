//! In-process nanocode session runner: shared multi-threaded executor, worktree-scoped
//! Nanocode runtime, live session pool, TurnControl steering, ForkRequest branching,
//! exact TurnUsage / UsdAmount cost accounting, and deterministic timeout cancellation.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use nanocode::antigravity::GoogleBuilder;
use nanocode::backend::BackendRegistration;
use nanocode::pi::PiBuilder;
use nanocode::prelude::{AntigravityHarness, PiHarness};
use nanocode::{
    Agent, ClaudeHarness, CodexHarness, ForkRequest, Nanocode, PromptRequest, PromptRoute,
    SessionCheckpoint, Turn, TurnControl, TurnResult, TurnUsage,
};
use nanocode_durability::{DurableBackendRegistration, MemoryStore};
use nanocode_executor::Runtime as ExecutorRuntime;
use nanocode_types::events::{AgentEventData, AgentEventKind, AssistantEvent, RunEvent};

use crate::model::{ResolvedModel, resolve_model};

const DEFAULT_CANCEL_GRACE: Duration = Duration::from_secs(5);
const DEFAULT_EXECUTOR_WORKERS: usize = 4;

/// Configuration for [NanocodeSessionRunner].
#[derive(Debug, Clone)]
pub struct NanocodeBackendConfig {
    /// Fallback harness when a model does not specify one ("claude", "codex", "antigravity", "pi").
    pub default_harness: String,
    /// Fallback model identifier when request model is empty.
    pub default_model: String,
    /// Default thinking budget ("none", "low", "medium", "high", "xhigh", "max").
    pub default_thinking: String,
    /// Optional base instructions applied to spawned in-process agents.
    pub instructions: Option<String>,
    /// Number of worker threads in the shared nanocode-executor runtime.
    pub executor_workers: usize,
    /// Grace window after TurnControl::cancel() before abandoning a timed-out turn.
    pub cancel_grace: Duration,
    /// Optional default workspace root (every session overrides this via working_directory_resolver).
    pub default_workspace: Option<PathBuf>,
    /// Extra environment variables exposed to in-process shell/file tools.
    pub tool_env: Vec<(String, String)>,
    /// Maximum number of live sessions retained in the in-process pool before LRU eviction.
    pub max_live_sessions: usize,
    /// Whether to write .prompt.md, .out, and .usage.json artifacts into req.log_dir.
    pub write_logs: bool,
}

impl Default for NanocodeBackendConfig {
    fn default() -> Self {
        Self {
            default_harness: "claude".to_owned(),
            default_model: String::new(),
            default_thinking: "high".to_owned(),
            instructions: None,
            executor_workers: DEFAULT_EXECUTOR_WORKERS,
            cancel_grace: DEFAULT_CANCEL_GRACE,
            default_workspace: None,
            tool_env: Vec::new(),
            max_live_sessions: 128,
            write_logs: true,
        }
    }
}

/// Model & turn request handled by [NanocodeSessionRunner].
#[derive(Debug, Clone)]
pub struct InProcessTurnRequest {
    pub model: String,
    pub harness: String,
    pub thinking: String,
    pub prompt: String,
    pub dir: PathBuf,
    pub slot: usize,
    pub id: u64,
    pub log_dir: PathBuf,
    pub name: String,
    pub timeout: Duration,
    pub parent_session_id: Option<String>,
    pub steering_feedback: Option<String>,
}

/// Exact token & USD cost summary extracted from nanocode's TurnUsage.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageSummary {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_write_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
    /// Exact cost in nano-USD (1e-9 USD) accumulated across calls with zero float drift.
    pub nano_usd: u64,
    pub cost_usd: f64,
    pub cost_known: bool,
}

impl UsageSummary {
    pub fn from_turn_usage(usage: &TurnUsage) -> Self {
        let (nano_usd, cost_usd, cost_known) = match usage.estimated_cost() {
            Some(est) => {
                let amount = est.amount();
                (amount.nano_usd(), amount.as_f64(), true)
            }
            None => (0, 0.0, false),
        };
        Self {
            input_tokens: usage.input_tokens(),
            cached_input_tokens: usage.cached_input_tokens(),
            cache_write_input_tokens: usage.cache_write_input_tokens(),
            output_tokens: usage.output_tokens(),
            reasoning_output_tokens: usage.reasoning_output_tokens(),
            total_tokens: usage.total_tokens(),
            nano_usd,
            cost_usd,
            cost_known,
        }
    }

    pub fn accumulate(&mut self, other: &UsageSummary) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_write_input_tokens = self
            .cache_write_input_tokens
            .saturating_add(other.cache_write_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(other.reasoning_output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
        self.nano_usd = self.nano_usd.saturating_add(other.nano_usd);
        self.cost_usd = (self.nano_usd as f64) / 1_000_000_000.0;
        self.cost_known |= other.cost_known;
    }
}

/// Outcome returned by [NanocodeSessionRunner::run_turn] and [NanocodeSessionRunner::steer_turn].
#[derive(Debug, Clone)]
pub struct InProcessTurnResult {
    pub reply: String,
    pub cost_usd: f64,
    pub timed_out: bool,
    pub secs: f64,
    pub session_id: String,
    pub tool_calls: u32,
    pub failed_error: Option<String>,
    pub usage: UsageSummary,
    pub forked_from: Option<String>,
    pub turn_count: u32,
}

/// Snapshot of a tracked in-process session's cumulative metrics.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub session_id: String,
    pub parent_session_id: Option<String>,
    pub worktree: PathBuf,
    pub turns: u32,
    pub steer_turns: u32,
    pub tool_calls: u32,
    pub usage: UsageSummary,
    pub has_checkpoint: bool,
}

struct LiveSession {
    agent: Arc<Agent>,
    worktree: PathBuf,
    parent_session_id: Option<String>,
    checkpoint: Option<SessionCheckpoint>,
    active_control: Option<TurnControl>,
    turns: u32,
    steer_turns: u32,
    tool_calls: u32,
    usage: UsageSummary,
    last_used_seq: u64,
}

/// Thread-safe registry mapping nanocode session IDs to their git worktree paths.
#[derive(Clone, Default)]
pub struct WorkspaceRegistry {
    inner: Arc<RwLock<HashMap<String, PathBuf>>>,
}

impl WorkspaceRegistry {
    pub fn bind(&self, session_id: impl Into<String>, dir: PathBuf) {
        if let Ok(mut map) = self.inner.write() {
            map.insert(session_id.into(), dir);
        }
    }

    pub fn resolve(&self, session_id: &str) -> Option<PathBuf> {
        self.inner
            .read()
            .ok()
            .and_then(|map| map.get(session_id).cloned())
    }

    pub fn unbind(&self, session_id: &str) {
        if let Ok(mut map) = self.inner.write() {
            map.remove(session_id);
        }
    }

    pub fn len(&self) -> usize {
        self.inner.read().map(|m| m.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Core in-process nanocode execution engine.
pub struct NanocodeSessionRunner {
    config: NanocodeBackendConfig,
    executor: ExecutorRuntime,
    runtime: Arc<Nanocode>,
    workspaces: WorkspaceRegistry,
    sessions: Arc<Mutex<HashMap<String, LiveSession>>>,
    seq: AtomicU64,
    total_nano_usd: AtomicU64,
    total_tool_calls: AtomicU64,
}

impl NanocodeSessionRunner {
    /// Create a runner wired with nanocode's built-in harnesses (Claude, Codex/OpenAI,
    /// Antigravity/Google, Pi) in headless mode and an in-memory MemoryStore for checkpoints/forks.
    pub fn new(config: NanocodeBackendConfig) -> Result<Self, String> {
        let executor = build_executor(config.executor_workers)?;
        let workspaces = WorkspaceRegistry::default();
        let ws_resolver = workspaces.clone();

        let store = MemoryStore::new()
            .map_err(|e| format!("failed to initialize in-memory session store: {e}"))?;

        let mut builder = Nanocode::builder()
            .openai(CodexHarness::default().headless(true))
            .claude(ClaudeHarness::default().headless(true))
            .google(AntigravityHarness::new())
            .pi(PiHarness::new().headless(true))
            .without_cua()
            .without_runners()
            .durability(store)
            .working_directory_resolver(move |session_id| Ok(ws_resolver.resolve(session_id)));

        if let Some(ref ws) = config.default_workspace {
            builder = builder.workspace(ws.clone());
        }
        if let Some(ref instructions) = config.instructions
            && !instructions.trim().is_empty()
        {
            builder = builder.instructions(instructions.clone());
        }
        if !config.tool_env.is_empty() {
            builder = builder.tool_environment(config.tool_env.clone());
        }

        let runtime = executor
            .block_on(async move { builder.build() })
            .map_err(|e| format!("failed to build in-process Nanocode runtime: {e}"))?;

        Ok(Self {
            config,
            executor,
            runtime: Arc::new(runtime),
            workspaces,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            seq: AtomicU64::new(1),
            total_nano_usd: AtomicU64::new(0),
            total_tool_calls: AtomicU64::new(0),
        })
    }

    /// Create a runner backed by a custom [BackendRegistration] (for deterministic,
    /// zero-API-key integration tests or custom gateways).
    pub fn with_custom_backend<B>(
        config: NanocodeBackendConfig,
        backend: B,
    ) -> Result<Self, String>
    where
        B: BackendRegistration + DurableBackendRegistration + 'static,
    {
        let executor = build_executor(config.executor_workers)?;
        let workspaces = WorkspaceRegistry::default();
        let ws_resolver = workspaces.clone();

        let store = MemoryStore::new()
            .map_err(|e| format!("failed to initialize in-memory session store: {e}"))?;

        let mut builder = Nanocode::builder()
            .backend(backend)
            .without_cua()
            .without_runners()
            .durability(store)
            .working_directory_resolver(move |session_id| Ok(ws_resolver.resolve(session_id)));

        if let Some(ref ws) = config.default_workspace {
            builder = builder.workspace(ws.clone());
        }
        if let Some(ref instructions) = config.instructions
            && !instructions.trim().is_empty()
        {
            builder = builder.instructions(instructions.clone());
        }
        if !config.tool_env.is_empty() {
            builder = builder.tool_environment(config.tool_env.clone());
        }

        let runtime = executor
            .block_on(async move { builder.build() })
            .map_err(|e| format!("failed to build custom Nanocode runtime: {e}"))?;

        Ok(Self {
            config,
            executor,
            runtime: Arc::new(runtime),
            workspaces,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            seq: AtomicU64::new(1),
            total_nano_usd: AtomicU64::new(0),
            total_tool_calls: AtomicU64::new(0),
        })
    }

    pub fn config(&self) -> &NanocodeBackendConfig {
        &self.config
    }

    pub fn workspaces(&self) -> &WorkspaceRegistry {
        &self.workspaces
    }

    /// Cumulative USD spent across all turns executed by this runner (exact integer accumulation).
    pub fn total_cost_usd(&self) -> f64 {
        (self.total_nano_usd.load(Ordering::Relaxed) as f64) / 1_000_000_000.0
    }

    pub fn total_nano_usd(&self) -> u64 {
        self.total_nano_usd.load(Ordering::Relaxed)
    }

    pub fn total_tool_calls(&self) -> u64 {
        self.total_tool_calls.load(Ordering::Relaxed)
    }

    /// Inspect a tracked session's cumulative state.
    pub fn session_snapshot(&self, session_id: &str) -> Option<SessionSnapshot> {
        let guard = self.sessions.lock().ok()?;
        let s = guard.get(session_id)?;
        Some(SessionSnapshot {
            session_id: session_id.to_owned(),
            parent_session_id: s.parent_session_id.clone(),
            worktree: s.worktree.clone(),
            turns: s.turns,
            steer_turns: s.steer_turns,
            tool_calls: s.tool_calls,
            usage: s.usage.clone(),
            has_checkpoint: s.checkpoint.is_some(),
        })
    }

    /// Number of warm sessions currently held in the pool.
    pub fn active_session_count(&self) -> usize {
        self.sessions.lock().map(|m| m.len()).unwrap_or(0)
    }

    /// Steer an actively executing turn mid-flight via its live [TurnControl].
    pub fn steer_in_flight(&self, session_id: &str, feedback: &str) -> Result<bool, String> {
        let control = {
            let guard = self
                .sessions
                .lock()
                .map_err(|_| "session pool lock poisoned".to_owned())?;
            guard
                .get(session_id)
                .and_then(|entry| entry.active_control.clone())
        };
        let Some(control) = control else {
            return Ok(false);
        };
        let msg = feedback.to_owned();
        self.executor
            .block_on(async move { control.steer(msg).await })
            .map_err(|e| format!("in-flight steer failed for session {session_id}: {e}"))?;
        Ok(true)
    }

    /// Run a fresh turn (or fork from req.parent_session_id when present) in-process.
    pub fn run_turn(&self, req: &InProcessTurnRequest) -> InProcessTurnResult {
        let started = Instant::now();
        let prompt_text = match &req.steering_feedback {
            Some(fb) if !fb.trim().is_empty() => {
                format!("{}\n\n## Previous Feedback\n{}", req.prompt, fb)
            }
            _ => req.prompt.clone(),
        };

        let effective_model = if req.model.trim().is_empty() {
            self.config.default_model.as_str()
        } else {
            req.model.as_str()
        };
        let effective_thinking = if req.thinking.trim().is_empty() {
            self.config.default_thinking.as_str()
        } else {
            req.thinking.as_str()
        };

        let resolved = match resolve_model(
            effective_model,
            &req.harness,
            effective_thinking,
            &self.config.default_harness,
        ) {
            Ok(r) => r,
            Err(err) => {
                return failed_result(
                    String::new(),
                    started.elapsed().as_secs_f64(),
                    err,
                    None,
                );
            }
        };

        let seq = self.seq.fetch_add(1, Ordering::Relaxed);
        let session_id = format!("ne-p{}-s{}-{}", req.id, req.slot, seq);
        self.workspaces.bind(session_id.clone(), req.dir.clone());

        let (agent, forked_from) = match self.acquire_or_fork_agent(
            &session_id,
            req.parent_session_id.as_deref(),
            &resolved,
        ) {
            Ok(pair) => pair,
            Err(err) => {
                self.workspaces.unbind(&session_id);
                return failed_result(session_id, started.elapsed().as_secs_f64(), err, None);
            }
        };

        self.insert_session(
            &session_id,
            Arc::clone(&agent),
            req.dir.clone(),
            forked_from.clone(),
            seq,
        );

        let res = self.execute_prompt_on_agent(
            &session_id,
            Arc::clone(&agent),
            &prompt_text,
            req,
            started,
            forked_from,
            false,
        );
        self.maybe_write_logs(req, &prompt_text, &res);
        res
    }

    /// Steer an existing warm in-process session with follow-up feedback without cold-starting.
    pub fn steer_turn(
        &self,
        session_id: &str,
        feedback: &str,
        req: &InProcessTurnRequest,
    ) -> InProcessTurnResult {
        let started = Instant::now();

        let existing = {
            let mut guard = match self.sessions.lock() {
                Ok(g) => g,
                Err(_) => {
                    return failed_result(
                        session_id.to_owned(),
                        started.elapsed().as_secs_f64(),
                        "session pool lock poisoned".to_owned(),
                        None,
                    );
                }
            };
            let seq = self.seq.fetch_add(1, Ordering::Relaxed);
            guard.get_mut(session_id).map(|entry| {
                entry.last_used_seq = seq;
                entry.worktree = req.dir.clone();
                (Arc::clone(&entry.agent), entry.parent_session_id.clone())
            })
        };

        let Some((agent, parent_session_id)) = existing else {
            let mut fallback_req = req.clone();
            if fallback_req.parent_session_id.is_none() {
                fallback_req.parent_session_id = Some(session_id.to_owned());
            }
            fallback_req.steering_feedback = Some(feedback.to_owned());
            return self.run_turn(&fallback_req);
        };

        self.workspaces.bind(session_id.to_owned(), req.dir.clone());

        let res = self.execute_prompt_on_agent(
            session_id,
            agent,
            feedback,
            req,
            started,
            parent_session_id,
            true,
        );
        self.maybe_write_logs(req, feedback, &res);
        res
    }

    /// Gracefully shut down and evict a live session from the in-process pool.
    pub fn close_session(&self, session_id: &str) {
        let removed = self
            .sessions
            .lock()
            .ok()
            .and_then(|mut map| map.remove(session_id));
        self.workspaces.unbind(session_id);
        if let Some(entry) = removed {
            let _ = self
                .executor
                .block_on(async move { entry.agent.shutdown().await });
        }
    }

    fn acquire_or_fork_agent(
        &self,
        new_session_id: &str,
        parent_session_id: Option<&str>,
        resolved: &ResolvedModel,
    ) -> Result<(Arc<Agent>, Option<String>), String> {
        if let Some(parent_id) = parent_session_id.filter(|s| !s.trim().is_empty()) {
            let parent_state = self.sessions.lock().ok().and_then(|map| {
                map.get(parent_id)
                    .map(|s| (Arc::clone(&s.agent), s.checkpoint.clone()))
            });

            if let Some((parent_agent, parent_checkpoint)) = parent_state {
                if parent_agent.capabilities().fork {
                    let fork_req = match parent_checkpoint.clone() {
                        Some(cp) => ForkRequest::at(cp).session_id(new_session_id.to_owned()),
                        None => ForkRequest::latest().session_id(new_session_id.to_owned()),
                    };
                    let fork_res = self
                        .executor
                        .block_on(async move { parent_agent.fork(fork_req).await });
                    if let Ok((forked_agent, _events)) = fork_res {
                        return Ok((Arc::new(forked_agent), Some(parent_id.to_owned())));
                    }
                }

                if let Some(cp) = parent_checkpoint {
                    let runtime = Arc::clone(&self.runtime);
                    let resume_res = self.executor.block_on(async move { runtime.resume(cp).await });
                    if let Ok((resumed_agent, _events)) = resume_res {
                        return Ok((Arc::new(resumed_agent), Some(parent_id.to_owned())));
                    }
                }
            }
        }

        let runtime = Arc::clone(&self.runtime);
        let selection = resolved.selection.clone();
        let thinking = resolved.thinking;
        let sid = new_session_id.to_owned();
        let instructions = self.config.instructions.clone();

        let (agent, _events) = self
            .executor
            .block_on(async move {
                let mut spawner = runtime
                    .spawn()
                    .harness_model(selection)
                    .thinking(thinking)
                    .session_id(sid);
                if let Some(inst) = instructions
                    && !inst.trim().is_empty()
                {
                    spawner = spawner.instructions(inst);
                }
                spawner.build().await
            })
            .map_err(|e| format!("failed to spawn in-process nanocode agent: {e}"))?;

        Ok((Arc::new(agent), None))
    }

    fn insert_session(
        &self,
        session_id: &str,
        agent: Arc<Agent>,
        worktree: PathBuf,
        parent_session_id: Option<String>,
        seq: u64,
    ) {
        let evicted = {
            let Ok(mut map) = self.sessions.lock() else {
                return;
            };
            map.insert(
                session_id.to_owned(),
                LiveSession {
                    agent,
                    worktree,
                    parent_session_id,
                    checkpoint: None,
                    active_control: None,
                    turns: 0,
                    steer_turns: 0,
                    tool_calls: 0,
                    usage: UsageSummary::default(),
                    last_used_seq: seq,
                },
            );

            if map.len() > self.config.max_live_sessions {
                let victim = map
                    .iter()
                    .filter(|(k, v)| k.as_str() != session_id && v.active_control.is_none())
                    .min_by_key(|(_, v)| v.last_used_seq)
                    .map(|(k, _)| k.clone());
                victim.and_then(|k| map.remove(&k).map(|v| (k, v)))
            } else {
                None
            }
        };

        if let Some((evicted_id, entry)) = evicted {
            self.workspaces.unbind(&evicted_id);
            let _ = self
                .executor
                .block_on(async move { entry.agent.shutdown().await });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_prompt_on_agent(
        &self,
        session_id: &str,
        agent: Arc<Agent>,
        prompt_text: &str,
        req: &InProcessTurnRequest,
        started: Instant,
        forked_from: Option<String>,
        is_steer: bool,
    ) -> InProcessTurnResult {
        let timeout = if req.timeout.is_zero() {
            Duration::from_secs(600)
        } else {
            req.timeout
        };
        let cancel_grace = self.config.cancel_grace;
        let prompt_owned = prompt_text.to_owned();
        let session_id_owned = session_id.to_owned();
        let sessions_ref = Arc::clone(&self.sessions);

        let turn_outcome = self.executor.block_on(async move {
            let turn: Turn = if is_steer {
                match agent.route_prompt(prompt_owned.clone()).await {
                    Ok(PromptRoute::Started(t)) => t,
                    Ok(PromptRoute::Steered) => {
                        return Ok(TurnExecution::SteeredInFlight);
                    }
                    Err(_) => agent
                        .prompt(PromptRequest::new(prompt_owned))
                        .await
                        .map_err(|e| format!("failed to submit steered prompt: {e}"))?,
                }
            } else {
                agent
                    .prompt(PromptRequest::new(prompt_owned))
                    .await
                    .map_err(|e| format!("failed to submit prompt: {e}"))?
            };

            let Turn {
                control,
                mut events,
                result,
                ..
            } = turn;

            if let Ok(mut map) = sessions_ref.lock()
                && let Some(entry) = map.get_mut(&session_id_owned)
            {
                entry.active_control = Some(control.clone());
            }

            let control_for_cancel = control.clone();
            let event_stats = Arc::new(Mutex::new(StreamedStats::default()));
            let event_stats_task = Arc::clone(&event_stats);

            let collector = nanocode::platform::spawn_task(async move {
                while let Some(ev) = events.recv().await {
                    let Ok(mut stats) = event_stats_task.lock() else {
                        break;
                    };
                    match ev.kind {
                        AgentEventKind::ToolCall => {
                            stats.tool_calls = stats.tool_calls.saturating_add(1);
                        }
                        AgentEventKind::AssistantDelta => {
                            if let Ok(AgentEventData::Assistant(AssistantEvent::Delta(delta))) =
                                ev.data()
                            {
                                stats.streamed_text.push_str(&delta.text);
                            }
                        }
                        AgentEventKind::AssistantMessage => {
                            if let Ok(AgentEventData::Assistant(AssistantEvent::Message(msg))) =
                                ev.data()
                                && !msg.text.is_empty()
                            {
                                stats.last_message = Some(msg.text);
                            }
                        }
                        AgentEventKind::RunCompleted | AgentEventKind::RunFailed => {
                            if let Ok(AgentEventData::Run(
                                RunEvent::Completed(term) | RunEvent::Failed(term),
                            )) = ev.data()
                            {
                                stats.reported_tool_calls = Some(term.metrics.tool_calls);
                            }
                        }
                        _ => {}
                    }
                }
            });

            let mut result_fut = Box::pin(result);
            let outcome = match nanocode::platform::timeout(timeout, &mut result_fut).await {
                Ok(Ok(turn_result)) => {
                    let _ = nanocode::platform::timeout(Duration::from_millis(250), collector).await;
                    let stats = event_stats
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    let cp = match turn_result.checkpoint() {
                        Some(c) => Some(c),
                        None => agent.checkpoint().await.ok(),
                    };
                    TurnExecution::Completed {
                        turn_result,
                        checkpoint: Box::new(cp),
                        stats,
                    }
                }
                Ok(Err(err)) => {
                    let _ = nanocode::platform::timeout(Duration::from_millis(250), collector).await;
                    let stats = event_stats
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    TurnExecution::Failed {
                        error: err.to_string(),
                        stats,
                    }
                }
                Err(_elapsed) => {
                    let _ = control_for_cancel.cancel().await;
                    let cancelled_res =
                        nanocode::platform::timeout(cancel_grace, result_fut).await;
                    let _ = nanocode::platform::timeout(Duration::from_millis(250), collector).await;
                    let stats = event_stats
                        .lock()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    let partial_usage = match cancelled_res {
                        Ok(Ok(ref tr)) => tr.usage().map(UsageSummary::from_turn_usage),
                        _ => None,
                    };
                    let partial_msg = match cancelled_res {
                        Ok(Ok(tr)) if !tr.final_message().is_empty() => {
                            Some(tr.into_final_message())
                        }
                        _ => None,
                    };
                    TurnExecution::TimedOut {
                        partial_msg,
                        partial_usage,
                        stats,
                    }
                }
            };

            if let Ok(mut map) = sessions_ref.lock()
                && let Some(entry) = map.get_mut(&session_id_owned)
            {
                entry.active_control = None;
            }

            Ok::<TurnExecution, String>(outcome)
        });

        let secs = started.elapsed().as_secs_f64();

        match turn_outcome {
            Ok(TurnExecution::Completed {
                turn_result,
                checkpoint,
                stats,
            }) => {
                let usage = turn_result
                    .usage()
                    .map(UsageSummary::from_turn_usage)
                    .unwrap_or_default();
                let tool_calls = stats
                    .reported_tool_calls
                    .unwrap_or(stats.tool_calls)
                    .max(stats.tool_calls);
                let reply = if !turn_result.final_message().is_empty() {
                    turn_result.into_final_message()
                } else {
                    stats.last_message.unwrap_or(stats.streamed_text)
                };

                self.total_nano_usd
                    .fetch_add(usage.nano_usd, Ordering::Relaxed);
                self.total_tool_calls
                    .fetch_add(u64::from(tool_calls), Ordering::Relaxed);

                let turn_count = self.record_turn_completion(
                    session_id,
                    *checkpoint,
                    &usage,
                    tool_calls,
                    is_steer,
                );

                InProcessTurnResult {
                    reply,
                    cost_usd: usage.cost_usd,
                    timed_out: false,
                    secs,
                    session_id: session_id.to_owned(),
                    tool_calls,
                    failed_error: None,
                    usage,
                    forked_from,
                    turn_count,
                }
            }
            Ok(TurnExecution::SteeredInFlight) => {
                let turn_count = self.record_turn_completion(
                    session_id,
                    None,
                    &UsageSummary::default(),
                    0,
                    true,
                );
                InProcessTurnResult {
                    reply: String::new(),
                    cost_usd: 0.0,
                    timed_out: false,
                    secs,
                    session_id: session_id.to_owned(),
                    tool_calls: 0,
                    failed_error: None,
                    usage: UsageSummary::default(),
                    forked_from,
                    turn_count,
                }
            }
            Ok(TurnExecution::TimedOut {
                partial_msg,
                partial_usage,
                stats,
            }) => {
                let usage = partial_usage.unwrap_or_default();
                let tool_calls = stats
                    .reported_tool_calls
                    .unwrap_or(stats.tool_calls)
                    .max(stats.tool_calls);
                let reply = partial_msg
                    .or(stats.last_message)
                    .unwrap_or(stats.streamed_text);

                self.total_nano_usd
                    .fetch_add(usage.nano_usd, Ordering::Relaxed);
                self.total_tool_calls
                    .fetch_add(u64::from(tool_calls), Ordering::Relaxed);

                let turn_count =
                    self.record_turn_completion(session_id, None, &usage, tool_calls, is_steer);

                InProcessTurnResult {
                    reply,
                    cost_usd: usage.cost_usd,
                    timed_out: true,
                    secs,
                    session_id: session_id.to_owned(),
                    tool_calls,
                    failed_error: Some(format!("turn timed out after {:.1}s", timeout.as_secs_f64())),
                    usage,
                    forked_from,
                    turn_count,
                }
            }
            Ok(TurnExecution::Failed { error, stats }) => {
                let tool_calls = stats
                    .reported_tool_calls
                    .unwrap_or(stats.tool_calls)
                    .max(stats.tool_calls);
                self.total_tool_calls
                    .fetch_add(u64::from(tool_calls), Ordering::Relaxed);
                let turn_count = self.record_turn_completion(
                    session_id,
                    None,
                    &UsageSummary::default(),
                    tool_calls,
                    is_steer,
                );
                InProcessTurnResult {
                    reply: stats.last_message.unwrap_or(stats.streamed_text),
                    cost_usd: 0.0,
                    timed_out: false,
                    secs,
                    session_id: session_id.to_owned(),
                    tool_calls,
                    failed_error: Some(error),
                    usage: UsageSummary::default(),
                    forked_from,
                    turn_count,
                }
            }
            Err(error) => failed_result(session_id.to_owned(), secs, error, forked_from),
        }
    }

    fn record_turn_completion(
        &self,
        session_id: &str,
        checkpoint: Option<SessionCheckpoint>,
        usage: &UsageSummary,
        tool_calls: u32,
        is_steer: bool,
    ) -> u32 {
        let Ok(mut map) = self.sessions.lock() else {
            return 1;
        };
        if let Some(entry) = map.get_mut(session_id) {
            entry.active_control = None;
            entry.turns = entry.turns.saturating_add(1);
            if is_steer {
                entry.steer_turns = entry.steer_turns.saturating_add(1);
            }
            entry.tool_calls = entry.tool_calls.saturating_add(tool_calls);
            entry.usage.accumulate(usage);
            if let Some(cp) = checkpoint {
                entry.checkpoint = Some(cp);
            }
            entry.turns
        } else {
            1
        }
    }

    fn maybe_write_logs(
        &self,
        req: &InProcessTurnRequest,
        prompt_text: &str,
        res: &InProcessTurnResult,
    ) {
        if !self.config.write_logs || req.log_dir.as_os_str().is_empty() {
            return;
        }
        let name = if req.name.is_empty() {
            format!("turn-{}", req.id)
        } else {
            req.name.clone()
        };
        let _ = fs::create_dir_all(&req.log_dir);
        let _ = fs::write(req.log_dir.join(format!("{name}.prompt.md")), prompt_text);
        let _ = fs::write(req.log_dir.join(format!("{name}.out")), &res.reply);
        let usage_json = serde_json::json!({
            "session_id": res.session_id,
            "forked_from": res.forked_from,
            "turn_count": res.turn_count,
            "secs": res.secs,
            "timed_out": res.timed_out,
            "tool_calls": res.tool_calls,
            "cost_usd": res.cost_usd,
            "nano_usd": res.usage.nano_usd,
            "cost_known": res.usage.cost_known,
            "input_tokens": res.usage.input_tokens,
            "cached_input_tokens": res.usage.cached_input_tokens,
            "cache_write_input_tokens": res.usage.cache_write_input_tokens,
            "output_tokens": res.usage.output_tokens,
            "reasoning_output_tokens": res.usage.reasoning_output_tokens,
            "total_tokens": res.usage.total_tokens,
            "failed_error": res.failed_error,
        });
        let _ = fs::write(
            req.log_dir.join(format!("{name}.usage.json")),
            serde_json::to_string_pretty(&usage_json).unwrap_or_default(),
        );
    }
}

#[derive(Default, Clone)]
struct StreamedStats {
    tool_calls: u32,
    reported_tool_calls: Option<u32>,
    streamed_text: String,
    last_message: Option<String>,
}

enum TurnExecution {
    Completed {
        turn_result: TurnResult,
        checkpoint: Box<Option<SessionCheckpoint>>,
        stats: StreamedStats,
    },
    SteeredInFlight,
    TimedOut {
        partial_msg: Option<String>,
        partial_usage: Option<UsageSummary>,
        stats: StreamedStats,
    },
    Failed {
        error: String,
        stats: StreamedStats,
    },
}

fn build_executor(workers: usize) -> Result<ExecutorRuntime, String> {
    let workers = workers.max(1);
    nanocode_executor::Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name("nanoevolve-nc")
        .build()
        .map_err(|e| format!("failed to start nanocode-executor runtime: {e}"))
}

fn failed_result(
    session_id: String,
    secs: f64,
    error: String,
    forked_from: Option<String>,
) -> InProcessTurnResult {
    InProcessTurnResult {
        reply: String::new(),
        cost_usd: 0.0,
        timed_out: false,
        secs,
        session_id,
        tool_calls: 0,
        failed_error: Some(error),
        usage: UsageSummary::default(),
        forked_from,
        turn_count: 0,
    }
}

/// Helper to build default NanocodeBackendConfig from a workspace path.
pub fn default_config_for_workspace(workspace: impl AsRef<Path>) -> NanocodeBackendConfig {
    NanocodeBackendConfig {
        default_workspace: Some(workspace.as_ref().to_path_buf()),
        ..NanocodeBackendConfig::default()
    }
}
