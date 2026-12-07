//! End-to-end integration tests exercising the REAL in-process Nanocode runtime,
//! worktree working_directory_resolver, multi-turn steering, live TurnControl steering,
//! ForkRequest branching, exact ReportedTurnUsage / EstimatedUsdCost accounting,
//! concurrent multi-worker execution, and deterministic timeout cancellation —
//! with ZERO external API keys and ZERO subprocess spawning.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nanocode::backend::{BackendId, BackendRegistration, BackendRequest};
use nanocode::{
    Agent, AgentEvents, AgentSessionContext, Capabilities, CostStatus, EstimatedUsdCost,
    ForkRequest, HarnessFamily, Lineage, ModelSelection, NanocodeError, ReportedTurnUsage,
    ServiceTier, SessionCheckpoint, Thinking, TurnResult, TurnUsage, UsdAmount,
};
use nanocode_agent_core::backend::{
    BackendFuture, BackendPrompt, BackendPromptRoute, BackendRuntime, BackendTurn, BackendTurnKey,
    LifecycleBackend, TurnBoundary,
};
use nanocode_agent_core::{Result as NcResult, SpawnOptions};
use nanocode_durability::{
    AdmittedTurn, CheckpointFormat, DurableBackendRegistration, DurableSession, Result as DurableResult,
    SessionRecord, TranscriptItem,
};
use serde_json::Value;
use nanocode_types::Prompt;
use nanocode_types::events::{AgentEventKind, EventPayload};
use nanoevolve_nanocode::{InProcessTurnRequest, NanocodeBackendConfig, NanocodeLibBackend};

const TEST_HARNESS: &str = "mock-inproc";

#[derive(Clone, Default)]
struct RecordedState {
    workspaces: Arc<Mutex<Vec<(String, PathBuf)>>>,
    prompts: Arc<Mutex<Vec<(String, String)>>>,
    forks: Arc<Mutex<Vec<(String, String)>>>,
    cancelled_turns: Arc<AtomicU32>,
    steered_messages: Arc<Mutex<Vec<String>>>,
}

#[derive(Clone)]
struct MockRegistration {
    state: RecordedState,
    turn_delay: Duration,
    cost_per_turn_nano_usd: u64,
    tool_calls_per_turn: u32,
}

impl MockRegistration {
    fn new(cost_per_turn_nano_usd: u64, tool_calls_per_turn: u32, turn_delay: Duration) -> Self {
        Self {
            state: RecordedState::default(),
            turn_delay,
            cost_per_turn_nano_usd,
            tool_calls_per_turn,
        }
    }
}

impl BackendRegistration for MockRegistration {
    fn id(&self) -> BackendId {
        BackendId::new(TEST_HARNESS)
    }

    fn default_model(&self) -> String {
        "mock-v1".to_owned()
    }

    fn validate_model(&self, _model: &str) -> NcResult<()> {
        Ok(())
    }

    fn build(&self, request: BackendRequest) -> BackendFuture<NcResult<(Agent, AgentEvents)>> {
        let state = self.state.clone();
        let turn_delay = self.turn_delay;
        let cost_nano = self.cost_per_turn_nano_usd;
        let tool_calls = self.tool_calls_per_turn;

        Box::pin(async move {
            let session_id = request
                .options
                .session_id
                .clone()
                .unwrap_or_else(|| "mock-session".to_owned());
            state
                .workspaces
                .lock()
                .unwrap()
                .push((session_id.clone(), request.workspace.clone()));

            let backend = MockLifecycleBackend {
                session_id: session_id.clone(),
                model: request.model.clone(),
                thinking: request.thinking.unwrap_or(Thinking::High),
                workspace: request.workspace.clone(),
                state,
                turn_delay,
                cost_nano,
                tool_calls,
                turn_seq: AtomicU32::new(0),
                cancelled: AtomicBool::new(false),
                history: Mutex::new(Vec::new()),
            };

            let (rt, events) = BackendRuntime::new(session_id);
            let agent = rt.bind(backend);
            Ok((agent, events))
        })
    }
}

/// Minimal checkpoint format for the mock backend: marks itself as non-ephemeral
/// so the nanocode runtime applies the persistent_recipe wrapper, which calls
/// working_directory_resolver(session_id) and sets BackendRequest.workspace correctly.
struct MockCheckpointFormat;

impl CheckpointFormat for MockCheckpointFormat {
    fn family(&self) -> HarnessFamily {
        HarnessFamily::new(TEST_HARNESS)
    }

    fn owns(&self, _checkpoint: &Value) -> bool {
        true
    }

    fn session_checkpoint(
        &self,
        record: &SessionRecord,
        checkpoint: Value,
    ) -> DurableResult<SessionCheckpoint> {
        Ok(SessionCheckpoint::native(
            record.session_id.clone(),
            record.model.clone(),
            Thinking::High,
            record.lineage.clone(),
            record.session_id.clone(),
            None,
            true,
            checkpoint,
        ))
    }

    fn transcript(&self, _checkpoint: &Value, _turns: &[AdmittedTurn<'_>]) -> Vec<TranscriptItem> {
        Vec::new()
    }
}

impl DurableBackendRegistration for MockRegistration {
    fn checkpoint_format(&self) -> Option<std::sync::Arc<dyn CheckpointFormat>> {
        Some(std::sync::Arc::new(MockCheckpointFormat))
    }

    /// Build a durable session using the durable state_id as the session identifier
    /// so that workspace binding (and the worktree assertions) use the nanocode-assigned
    /// session key (e.g. "ne-p1-s0-1") rather than falling back to "mock-session".
    fn build_durable(
        &self,
        request: BackendRequest,
        state: DurableSession,
    ) -> BackendFuture<NcResult<(Agent, AgentEvents)>> {
        let session_id = state.state_id().to_owned();
        let backend_state = self.state.clone();
        let turn_delay = self.turn_delay;
        let cost_nano = self.cost_per_turn_nano_usd;
        let tool_calls = self.tool_calls_per_turn;

        Box::pin(async move {
            backend_state
                .workspaces
                .lock()
                .unwrap()
                .push((session_id.clone(), request.workspace.clone()));

            let backend = MockLifecycleBackend {
                session_id: session_id.clone(),
                model: request.model.clone(),
                thinking: request.thinking.unwrap_or(Thinking::High),
                workspace: request.workspace,
                state: backend_state,
                turn_delay,
                cost_nano,
                tool_calls,
                turn_seq: AtomicU32::new(0),
                cancelled: AtomicBool::new(false),
                history: Mutex::new(Vec::new()),
            };

            let (rt, events) = BackendRuntime::new(session_id);
            let agent = rt.bind(backend);
            Ok((agent, events))
        })
    }
}

struct MockLifecycleBackend {
    session_id: String,
    model: ModelSelection,
    thinking: Thinking,
    workspace: PathBuf,
    state: RecordedState,
    turn_delay: Duration,
    cost_nano: u64,
    tool_calls: u32,
    turn_seq: AtomicU32,
    cancelled: AtomicBool,
    history: Mutex<Vec<String>>,
}

impl MockLifecycleBackend {
    fn make_checkpoint(&self) -> SessionCheckpoint {
        SessionCheckpoint::native(
            self.session_id.clone(),
            self.model.clone(),
            self.thinking,
            Lineage::root(self.session_id.as_str()),
            self.session_id.clone(),
            None,
            true,
            serde_json::json!({
                "workspace": self.workspace.to_string_lossy(),
                "history": self.history.lock().unwrap().clone(),
            }),
        )
    }

    fn make_usage(&self) -> TurnUsage {
        let reported = ReportedTurnUsage {
            input_tokens: 1_200,
            cached_input_tokens: 400,
            cache_write_input_tokens: 0,
            output_tokens: 350,
            reasoning_output_tokens: 50,
            total_tokens: 1_550,
            estimated_cost: Some(EstimatedUsdCost::new(
                UsdAmount::from_nano_usd(self.cost_nano / 2),
                UsdAmount::from_nano_usd(0),
                UsdAmount::from_nano_usd(0),
                UsdAmount::from_nano_usd(self.cost_nano - self.cost_nano / 2),
                ServiceTier::Standard,
            )),
            cost_status: CostStatus::EstimatedFromUsage,
        };
        TurnUsage::from_reported(reported)
    }
}

fn prompt_to_string(prompt: &Prompt) -> String {
    // Prompt does not implement Display; extract the text from the instruction field.
    serde_json::to_string(&prompt.instruction).unwrap_or_else(|_| "[prompt]".to_owned())
}

impl LifecycleBackend for MockLifecycleBackend {
    fn harness_family(&self) -> HarnessFamily {
        HarnessFamily::new(TEST_HARNESS)
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::default();
        caps.checkpoint = true;
        caps.resume = true;
        caps.fork = true;
        caps.fork_at = true;
        caps.steering = true;
        caps
    }

    fn submit(&self, prompt: BackendPrompt) -> BackendFuture<NcResult<BackendTurn>> {
        let prompt_text = prompt_to_string(&prompt.prompt);
        let turn_num = self.turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let turn_id = format!("{}-t{turn_num}", self.session_id);

        self.state
            .prompts
            .lock()
            .unwrap()
            .push((self.session_id.clone(), prompt_text.clone()));
        self.history.lock().unwrap().push(prompt_text.clone());

        let history_len = self.history.lock().unwrap().len();
        let workspace = self.workspace.clone();
        let delay = self.turn_delay;
        let tool_calls = self.tool_calls;
        let usage = self.make_usage();
        let checkpoint = self.make_checkpoint();
        let session_id = self.session_id.clone();
        let publisher = prompt.events;
        let req_id = prompt.request_id.clone().unwrap_or_else(|| turn_id.clone());

        Box::pin(async move {
            let result_turn_id = turn_id.clone();
            let result_req_id = req_id.clone();

            let result: BackendFuture<NcResult<TurnResult>> = Box::pin(async move {
                for i in 0..tool_calls {
                    let payload = EventPayload::encode(&serde_json::json!({
                        "call_id": format!("call-{i}"),
                        "tool": "edit_file",
                        "arguments": { "path": "src/lib.rs" },
                        "model_call_index": 0
                    }))
                    .unwrap();
                    let _ = publisher.publish_next(AgentEventKind::ToolCall, payload);
                }

                if !delay.is_zero() {
                    nanocode::platform::sleep(delay).await;
                }

                let reply = format!(
                    "session={session_id} turn={turn_num} history={history_len} dir={} prompt={prompt_text}",
                    workspace.display()
                );

                let cp_state = Arc::new(checkpoint);
                let boundary = TurnBoundary::live(cp_state, |cp| Ok(cp.clone()));

                Ok(TurnResult {
                    request_id: Some(result_req_id),
                    turn_id: Some(result_turn_id),
                    final_message: reply,
                    usage: Some(usage),
                    boundary: Some(boundary),
                })
            });

            Ok(BackendTurn {
                request_id: Some(req_id),
                result,
            })
        })
    }

    fn route(&self, prompt: BackendPrompt) -> BackendFuture<NcResult<BackendPromptRoute>> {
        let submitted = self.submit(prompt);
        Box::pin(async move { Ok(BackendPromptRoute::Started(submitted.await?)) })
    }

    fn steer(&self, _key: BackendTurnKey, prompt: Prompt) -> BackendFuture<NcResult<()>> {
        let text = prompt_to_string(&prompt);
        self.state.steered_messages.lock().unwrap().push(text);
        Box::pin(async { Ok(()) })
    }

    fn cancel(&self, _key: BackendTurnKey) -> BackendFuture<NcResult<()>> {
        self.cancelled.store(true, Ordering::SeqCst);
        self.state.cancelled_turns.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(()) })
    }

    fn set_harness_model(&self, _model: ModelSelection) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_thinking(&self, _thinking: Thinking) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn set_fast_mode(&self, _enabled: bool) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn compact(&self) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn append_developer_message(
        &self,
        _text: String,
    ) -> BackendFuture<NcResult<AgentSessionContext>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "developer_messages",
            })
        })
    }

    fn context(&self) -> BackendFuture<NcResult<AgentSessionContext>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "context",
            })
        })
    }

    fn checkpoint(&self) -> BackendFuture<NcResult<SessionCheckpoint>> {
        let cp = self.make_checkpoint();
        Box::pin(async move { Ok(cp) })
    }

    fn spawn(&self, _options: SpawnOptions) -> BackendFuture<NcResult<(Agent, AgentEvents)>> {
        Box::pin(async {
            Err(NanocodeError::UnsupportedCapability {
                capability: "spawn",
            })
        })
    }

    fn fork(&self, request: ForkRequest) -> BackendFuture<NcResult<(Agent, AgentEvents)>> {
        let child_id = request
            .requested_session_id()
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}-fork", self.session_id));
        let parent_id = self.session_id.clone();
        self.state
            .forks
            .lock()
            .unwrap()
            .push((parent_id, child_id.clone()));

        let inherited_history = self.history.lock().unwrap().clone();
        let child = MockLifecycleBackend {
            session_id: child_id.clone(),
            model: self.model.clone(),
            thinking: self.thinking,
            workspace: self.workspace.clone(),
            state: self.state.clone(),
            turn_delay: self.turn_delay,
            cost_nano: self.cost_nano,
            tool_calls: self.tool_calls,
            turn_seq: AtomicU32::new(0),
            cancelled: AtomicBool::new(false),
            history: Mutex::new(inherited_history),
        };

        Box::pin(async move {
            let (rt, events) = BackendRuntime::new(child_id);
            let agent = rt.bind(child);
            Ok((agent, events))
        })
    }

    fn flush(&self) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }
}

fn make_req(
    id: u64,
    slot: usize,
    dir: PathBuf,
    prompt: &str,
    timeout: Duration,
    parent_session_id: Option<String>,
) -> InProcessTurnRequest {
    InProcessTurnRequest {
        model: "mock-v1".to_owned(),
        harness: TEST_HARNESS.to_owned(),
        thinking: "high".to_owned(),
        prompt: prompt.to_owned(),
        dir,
        slot,
        id,
        log_dir: PathBuf::new(),
        name: format!("test-{id}"),
        timeout,
        parent_session_id,
        steering_feedback: None,
    }
}

#[test]
fn in_process_session_worktree_scoping_steering_forking_and_cost() {
    let reg = MockRegistration::new(2_500_000, 3, Duration::ZERO);
    let state = reg.state.clone();

    let cfg = NanocodeBackendConfig {
        default_harness: TEST_HARNESS.to_owned(),
        write_logs: false,
        ..NanocodeBackendConfig::default()
    };
    let backend = NanocodeLibBackend::with_custom_backend(cfg, reg).unwrap();

    // 1. Fresh turn scoped to slot 0's worktree.
    let wt0 = PathBuf::from("/tmp/ne-worktree-slot-0");
    let r1 = backend.run_turn_in_process(&make_req(
        1,
        0,
        wt0.clone(),
        "implement fast path",
        Duration::from_secs(10),
        None,
    ));
    assert!(!r1.timed_out, "timed_out: failed_error={:?}", r1.failed_error);
    assert!(r1.failed_error.is_none(), "error: {:?}", r1.failed_error);
    assert_eq!(r1.tool_calls, 3, "reply: {}", r1.reply);
    assert_eq!(r1.usage.nano_usd, 2_500_000, "reply: {}", r1.reply);
    assert!((r1.cost_usd - 0.0025).abs() < 1e-12);
    assert!(r1.reply.contains("/tmp/ne-worktree-slot-0"), "r1.reply={}", r1.reply);
    assert!(r1.reply.contains("history=1"));

    {
        let ws = state.workspaces.lock().unwrap();
        assert_eq!(ws.len(), 1);
        assert_eq!(ws[0].0, r1.session_id);
        assert_eq!(ws[0].1, wt0);
    }

    // 2. Steer the EXISTING warm in-process session on compile failure (zero cold start).
    let r2 = backend.steer_turn_in_process(
        &r1.session_id,
        "cargo check failed: missing semicolon on line 42",
        &make_req(1, 0, wt0.clone(), "", Duration::from_secs(10), None),
    );
    assert!(!r2.timed_out);
    assert!(r2.failed_error.is_none());
    assert_eq!(r2.session_id, r1.session_id);
    assert_eq!(r2.turn_count, 2);
    assert_eq!(r2.tool_calls, 3);
    assert!(
        r2.reply.contains("history=2"),
        "warm session must retain turn 1 history: {}",
        r2.reply
    );

    let snap = backend.session_snapshot(&r1.session_id).unwrap();
    assert_eq!(snap.turns, 2);
    assert_eq!(snap.steer_turns, 1);
    assert_eq!(snap.tool_calls, 6);
    assert_eq!(snap.usage.nano_usd, 5_000_000);
    assert!(snap.has_checkpoint);

    // 3. Fork a new candidate from the winning parent session.
    let wt1 = PathBuf::from("/tmp/ne-worktree-slot-1");
    let r3 = backend.run_turn_in_process(&make_req(
        2,
        1,
        wt1,
        "optimize SIMD inner loop",
        Duration::from_secs(10),
        Some(r1.session_id.clone()),
    ));
    assert!(!r3.timed_out);
    assert!(r3.failed_error.is_none());
    assert_ne!(r3.session_id, r1.session_id);
    assert_eq!(r3.forked_from.as_deref(), Some(r1.session_id.as_str()));
    assert!(
        r3.reply.contains("history=3"),
        "forked child must inherit parent's 2 turns + its own prompt: {}",
        r3.reply
    );

    {
        let forks = state.forks.lock().unwrap();
        assert_eq!(forks.len(), 1);
        assert_eq!(forks[0].0, r1.session_id);
        assert_eq!(forks[0].1, r3.session_id);
    }

    assert_eq!(backend.total_nano_usd(), 7_500_000);
    assert!((backend.total_cost_usd() - 0.0075).abs() < 1e-12);
}

#[test]
fn deterministic_in_process_timeout_cancels_turn() {
    let reg = MockRegistration::new(1_000_000, 1, Duration::from_secs(5));
    let state = reg.state.clone();

    let cfg = NanocodeBackendConfig {
        default_harness: TEST_HARNESS.to_owned(),
        cancel_grace: Duration::from_millis(50),
        write_logs: false,
        ..NanocodeBackendConfig::default()
    };
    let backend = NanocodeLibBackend::with_custom_backend(cfg, reg).unwrap();

    let res = backend.run_turn_in_process(&make_req(
        99,
        0,
        PathBuf::from("/tmp/ne-timeout-wt"),
        "slow turn",
        Duration::from_millis(80),
        None,
    ));
    assert!(res.timed_out, "turn should have timed out");
    assert!(res.failed_error.as_deref().unwrap_or("").contains("timed out"));
    assert!(
        res.secs < 1.5,
        "timeout + grace should return promptly, took {}s",
        res.secs
    );
    assert_eq!(
        state.cancelled_turns.load(Ordering::SeqCst),
        1,
        "TurnControl::cancel() must be invoked deterministically on timeout"
    );
}

#[test]
fn concurrent_workers_share_executor_and_accumulate_exact_cost() {
    let reg = MockRegistration::new(1_250_000, 2, Duration::from_millis(10));
    let cfg = NanocodeBackendConfig {
        default_harness: TEST_HARNESS.to_owned(),
        executor_workers: 4,
        write_logs: false,
        ..NanocodeBackendConfig::default()
    };
    let backend = Arc::new(NanocodeLibBackend::with_custom_backend(cfg, reg).unwrap());

    let mut handles = Vec::new();
    for slot in 0..8usize {
        let b = Arc::clone(&backend);
        handles.push(std::thread::spawn(move || {
            let wt = PathBuf::from(format!("/tmp/ne-concurrent-wt-{slot}"));
            let r = b.run_turn_in_process(&make_req(
                (slot + 1) as u64,
                slot,
                wt,
                &format!("candidate {slot}"),
                Duration::from_secs(10),
                None,
            ));
            assert!(!r.timed_out);
            assert!(r.failed_error.is_none());
            assert_eq!(r.tool_calls, 2);
            assert_eq!(r.usage.nano_usd, 1_250_000);
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    assert_eq!(backend.total_nano_usd(), 8 * 1_250_000);
    assert!((backend.total_cost_usd() - 0.01).abs() < 1e-12);
}
