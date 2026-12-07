//! nanoevolve-nanocode — in-process nanocode Rust library backend for nanoevolve.

pub mod model;
pub mod session;

use std::sync::Arc;

use nanocode::backend::BackendRegistration;
use nanocode_durability::DurableBackendRegistration;

pub use model::{ResolvedModel, infer_harness_from_model, parse_thinking, resolve_model};
pub use session::{
    InProcessTurnRequest, InProcessTurnResult, NanocodeBackendConfig, NanocodeSessionRunner,
    SessionSnapshot, UsageSummary, WorkspaceRegistry, default_config_for_workspace,
};

/// In-process nanocode backend for nanoevolve.
pub struct NanocodeLibBackend {
    runner: Arc<NanocodeSessionRunner>,
}

impl NanocodeLibBackend {
    /// Construct a backend wired with nanocode's built-in harnesses
    /// (Claude, Codex/OpenAI, Antigravity/Google, Pi).
    pub fn new(config: NanocodeBackendConfig) -> Result<Self, String> {
        let runner = NanocodeSessionRunner::new(config)?;
        Ok(Self {
            runner: Arc::new(runner),
        })
    }

    /// Construct a backend wired with a custom BackendRegistration (for deterministic
    /// in-process tests or custom gateways).
    pub fn with_custom_backend<B>(
        config: NanocodeBackendConfig,
        backend: B,
    ) -> Result<Self, String>
    where
        B: BackendRegistration + DurableBackendRegistration + 'static,
    {
        let runner = NanocodeSessionRunner::with_custom_backend(config, backend)?;
        Ok(Self {
            runner: Arc::new(runner),
        })
    }

    pub fn runner(&self) -> &NanocodeSessionRunner {
        &self.runner
    }

    pub fn backend_name(&self) -> &'static str {
        "nanocode-lib"
    }

    pub fn run_turn_in_process(&self, req: &InProcessTurnRequest) -> InProcessTurnResult {
        self.runner.run_turn(req)
    }

    pub fn steer_turn_in_process(
        &self,
        session_id: &str,
        feedback: &str,
        req: &InProcessTurnRequest,
    ) -> InProcessTurnResult {
        self.runner.steer_turn(session_id, feedback, req)
    }

    pub fn steer_in_flight(&self, session_id: &str, feedback: &str) -> Result<bool, String> {
        self.runner.steer_in_flight(session_id, feedback)
    }

    pub fn total_cost_usd(&self) -> f64 {
        self.runner.total_cost_usd()
    }

    pub fn total_nano_usd(&self) -> u64 {
        self.runner.total_nano_usd()
    }

    pub fn session_snapshot(&self, session_id: &str) -> Option<SessionSnapshot> {
        self.runner.session_snapshot(session_id)
    }

    pub fn close_session(&self, session_id: &str) {
        self.runner.close_session(session_id);
    }
}
