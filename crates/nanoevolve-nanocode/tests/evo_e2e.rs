#![cfg(feature = "nanoevolve-core")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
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
    AdmittedTurn, CheckpointFormat, DurableBackendRegistration, DurableSession,
    Result as DurableResult, SessionRecord, TranscriptItem,
};
use nanocode_types::Prompt;
use nanocode_types::events::{AgentEventKind, EventPayload};
use serde_json::Value;

use nanoevolve::bandit::EvolutionBandits;
use nanoevolve::pool::{
    ArchiveEntry, ArchivePool, AttemptClass, AttemptStats, FailureRecord, Operator,
};
use nanoevolve_nanocode::{InProcessTurnRequest, NanocodeBackendConfig, NanocodeLibBackend};

const TEST_HARNESS: &str = "mock-evo";

#[derive(Clone)]
struct EvoMockRegistration {
    cost_per_turn_nano_usd: u64,
}

impl EvoMockRegistration {
    fn new(cost_nano: u64) -> Self {
        Self {
            cost_per_turn_nano_usd: cost_nano,
        }
    }
}

impl BackendRegistration for EvoMockRegistration {
    fn id(&self) -> BackendId {
        BackendId::new(TEST_HARNESS)
    }

    fn default_model(&self) -> String {
        "evo-mock-v1".to_owned()
    }

    fn validate_model(&self, _model: &str) -> NcResult<()> {
        Ok(())
    }

    fn build(&self, request: BackendRequest) -> BackendFuture<NcResult<(Agent, AgentEvents)>> {
        let cost_nano = self.cost_per_turn_nano_usd;
        Box::pin(async move {
            let session_id = request
                .options
                .session_id
                .clone()
                .unwrap_or_else(|| "evo-session".to_owned());
            let backend = EvoMockLifecycle {
                session_id: session_id.clone(),
                model: request.model.clone(),
                workspace: request.workspace.clone(),
                cost_nano,
                turn_seq: AtomicU32::new(0),
                cancelled: AtomicBool::new(false),
            };
            let (rt, events) = BackendRuntime::new(session_id);
            let agent = rt.bind(backend);
            Ok((agent, events))
        })
    }
}

struct EvoMockCheckpointFormat;

impl CheckpointFormat for EvoMockCheckpointFormat {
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

impl DurableBackendRegistration for EvoMockRegistration {
    fn checkpoint_format(&self) -> Option<Arc<dyn CheckpointFormat>> {
        Some(Arc::new(EvoMockCheckpointFormat))
    }

    fn build_durable(
        &self,
        request: BackendRequest,
        state: DurableSession,
    ) -> BackendFuture<NcResult<(Agent, AgentEvents)>> {
        let session_id = state.state_id().to_owned();
        let cost_nano = self.cost_per_turn_nano_usd;
        Box::pin(async move {
            let backend = EvoMockLifecycle {
                session_id: session_id.clone(),
                model: request.model.clone(),
                workspace: request.workspace,
                cost_nano,
                turn_seq: AtomicU32::new(0),
                cancelled: AtomicBool::new(false),
            };
            let (rt, events) = BackendRuntime::new(session_id);
            let agent = rt.bind(backend);
            Ok((agent, events))
        })
    }
}

struct EvoMockLifecycle {
    session_id: String,
    model: ModelSelection,
    workspace: PathBuf,
    cost_nano: u64,
    turn_seq: AtomicU32,
    cancelled: AtomicBool,
}

impl EvoMockLifecycle {
    fn make_checkpoint(&self) -> SessionCheckpoint {
        SessionCheckpoint::native(
            self.session_id.clone(),
            self.model.clone(),
            Thinking::High,
            Lineage::root(self.session_id.as_str()),
            self.session_id.clone(),
            None,
            true,
            serde_json::json!({"workspace": self.workspace.to_string_lossy()}),
        )
    }

    fn make_usage(&self) -> TurnUsage {
        let reported = ReportedTurnUsage {
            input_tokens: 800,
            cached_input_tokens: 200,
            cache_write_input_tokens: 0,
            output_tokens: 200,
            reasoning_output_tokens: 30,
            total_tokens: 1_000,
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

impl LifecycleBackend for EvoMockLifecycle {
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
        let turn_num = self.turn_seq.fetch_add(1, Ordering::Relaxed) + 1;
        let turn_id = format!("{}-t{turn_num}", self.session_id);
        let usage = self.make_usage();
        let checkpoint = self.make_checkpoint();
        let session_id = self.session_id.clone();
        let req_id = prompt.request_id.clone().unwrap_or_else(|| turn_id.clone());
        let publisher = prompt.events;

        Box::pin(async move {
            let result_turn_id = turn_id.clone();
            let result_req_id = req_id.clone();

            let result: BackendFuture<NcResult<TurnResult>> = Box::pin(async move {
                let payload = EventPayload::encode(&serde_json::json!({
                    "call_id": "call-0",
                    "tool": "edit_file",
                    "arguments": {"path": "src/lib.rs"},
                    "model_call_index": 0
                }))
                .unwrap();
                let _ = publisher.publish_next(AgentEventKind::ToolCall, payload);

                let reply = format!("evo-session={session_id} turn={turn_num}");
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

    fn steer(&self, _key: BackendTurnKey, _prompt: Prompt) -> BackendFuture<NcResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn cancel(&self, _key: BackendTurnKey) -> BackendFuture<NcResult<()>> {
        self.cancelled.store(true, Ordering::SeqCst);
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
        let child = EvoMockLifecycle {
            session_id: child_id.clone(),
            model: self.model.clone(),
            workspace: self.workspace.clone(),
            cost_nano: self.cost_nano,
            turn_seq: AtomicU32::new(0),
            cancelled: AtomicBool::new(false),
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

fn make_evo_req(
    id: u64,
    slot: usize,
    dir: PathBuf,
    prompt: &str,
    timeout: Duration,
    parent: Option<String>,
) -> InProcessTurnRequest {
    InProcessTurnRequest {
        model: "evo-mock-v1".to_owned(),
        harness: TEST_HARNESS.to_owned(),
        thinking: "high".to_owned(),
        prompt: prompt.to_owned(),
        dir,
        slot,
        id,
        log_dir: PathBuf::new(),
        name: format!("evo-{id}"),
        timeout,
        parent_session_id: parent,
        steering_feedback: None,
    }
}

#[test]
fn multi_generation_evolutionary_loop_with_nanocode_backend() {
    let reg = EvoMockRegistration::new(1_000_000);
    let cfg = NanocodeBackendConfig {
        default_harness: TEST_HARNESS.to_owned(),
        write_logs: false,
        ..NanocodeBackendConfig::default()
    };
    let backend = NanocodeLibBackend::with_custom_backend(cfg, reg).unwrap();

    let mut pool = ArchivePool::new_boxed(2);
    let mut bandits = EvolutionBandits::new(2, 2);
    let mut stats = AttemptStats::new();

    let baseline = ArchiveEntry {
        id: 0,
        parent_id: 0,
        island: 0,
        operator: Operator::Mutate,
        active: true,
        ok: true,
        quarantined: false,
        lines_changed: 0,
        children_count: 0,
        cell_hash: 0,
        score: 1.0,
        scenario_count: 1,
        scenarios: {
            let mut s = [0.0; 16];
            s[0] = 1.0;
            s
        },
    };
    pool.insert(baseline);
    assert_eq!(pool.len(), 1);
    assert!(pool.best().is_some());
    assert!((pool.best().unwrap().score - 1.0).abs() < 1e-12);

    let generation_count = 4u32;
    let candidates_per_gen = 3u32;
    let mut next_id = 1u32;

    for generation in 0..generation_count {
        let island = bandits.select_island(generation as u64);
        let operator_idx = bandits.select_operator(generation as u64 * 7);
        let operator = Operator::from_index(operator_idx);
        let model_idx = bandits.select_model(generation as u64 * 13).unwrap_or(0);

        let parent_idx = pool
            .select_parent(island, generation % 2 == 0, 1.0, generation as u64 * 31)
            .unwrap_or(0);
        let parent_id = pool.entry_by_index(parent_idx).id;
        let parent_score = pool.entry_by_index(parent_idx).score;

        for cand in 0..candidates_per_gen {
            let prog_id = next_id;
            next_id += 1;

            let wt = PathBuf::from(format!("/tmp/ne-evo-wt-g{generation}-c{cand}"));
            let prompt = format!(
                "{} Parent #{parent_id} (score={parent_score:.4}, island={island}). Candidate #{prog_id}.",
                operator.prompt_guidance(),
            );

            let parent_session = if cand > 0 {
                None
            } else {
                backend
                    .session_snapshot(&format!("ne-p{parent_id}-s0-1"))
                    .map(|_| format!("ne-p{parent_id}-s0-1"))
            };

            let res = backend.run_turn_in_process(&make_evo_req(
                prog_id as u64,
                cand as usize,
                wt,
                &prompt,
                Duration::from_secs(10),
                parent_session,
            ));
            assert!(
                !res.timed_out,
                "generation={generation} cand={cand} timed_out: {:?}",
                res.failed_error
            );
            assert!(
                res.failed_error.is_none(),
                "generation={generation} cand={cand} error: {:?}",
                res.failed_error
            );
            assert_eq!(res.tool_calls, 1);
            assert_eq!(res.usage.nano_usd, 1_000_000);

            let passed = cand < 2;
            let score = if passed {
                1.0 + (prog_id as f64) * 0.01
            } else {
                0.0
            };

            if passed {
                let entry = ArchiveEntry {
                    id: prog_id,
                    parent_id,
                    island: island as u16,
                    operator,
                    active: true,
                    ok: true,
                    quarantined: false,
                    lines_changed: 10 + prog_id,
                    children_count: 0,
                    cell_hash: u64::from(prog_id).wrapping_mul(0x9e3779b97f4a7c15),
                    score,
                    scenario_count: 1,
                    scenarios: {
                        let mut s = [0.0; 16];
                        s[0] = score;
                        s
                    },
                };
                pool.insert(entry);
                stats.record(AttemptClass::Passed);

                let reward = (score - 1.0).max(0.0).min(1.0);
                let won = score > pool.best().map_or(0.0, |b| b.score) - 0.01;
                bandits.update_all(island, model_idx, operator_idx, reward, won);
            } else {
                pool.record_failure(FailureRecord {
                    program_id: prog_id,
                    parent_id,
                    island: island as u16,
                    class: AttemptClass::EvalFailed,
                    stage_hash: 0xdead,
                });
                stats.record(AttemptClass::EvalFailed);

                bandits.update_all(island, model_idx, operator_idx, 0.0, false);
            }
        }
    }

    stats.assert_invariants();
    assert_eq!(stats.attempted, (generation_count * candidates_per_gen) as u64);
    assert_eq!(stats.passed + stats.failed_total(), stats.attempted);
    assert_eq!(stats.eval_failed, generation_count as u64);
    assert!(stats.pass_rate() > 0.5);
    assert!(stats.pass_rate() < 1.0);

    bandits.assert_invariants();
    assert!(bandits.islands.total_pulls() > 0);
    assert!(bandits.models.total_pulls() > 0);
    assert!(bandits.operators.total_pulls() > 0);

    assert!(pool.len() > 1);
    let best = pool.best().expect("pool must have a best entry");
    assert!(best.score > 1.0, "evolution must improve on baseline");
    assert!(best.is_eligible());
    assert!(!pool.failed_ring().is_empty());

    let mut recent = [FailureRecord::EMPTY; 4];
    let found = pool.failed_ring().recent_for_parent(0, 0, &mut recent);
    assert!(found > 0, "failure ring must have entries for parent 0");

    let total_cost = backend.total_nano_usd();
    assert_eq!(
        total_cost,
        (generation_count * candidates_per_gen) as u64 * 1_000_000
    );
    assert!(
        (backend.total_cost_usd() - (total_cost as f64) / 1e9).abs() < 1e-12,
        "cost USD must match nano_usd"
    );

    let passed_in_pool = pool.passed_count();
    assert!(
        passed_in_pool >= generation_count as usize,
        "pool must have at least one passed per generation"
    );

    if pool.len() > 2 {
        let disqualify_id = pool.entry_by_index(1).id;
        if disqualify_id != 0 && Some(1) != pool.best_index() {
            pool.disqualify(disqualify_id);
            let entry = pool.entry_by_index(1);
            assert!(!entry.is_eligible(), "disqualified entry must not be eligible");
        }
    }
}
