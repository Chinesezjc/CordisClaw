//! The plugin-iteration seam.
//!
//! Running an iteration — staging a candidate, verifying it, replaying a canary,
//! then promoting or rolling back — is policy, and it is about to live in
//! `cordis-agent` next to the loop that drives it. The kernel keeps the tool
//! entry point and this trait, exactly like `agent_loop`: the kernel ships a
//! default implementation, an embedding crate may replace it.
//!
//! Dependency direction stays acyclic: the crate depends on these traits, never
//! the other way round.

use std::sync::OnceLock;

use crate::core::error::RuntimeError;
use crate::host::{KernelPluginIterationResult, RuntimeHost, RuntimeKernel};
use crate::kernel::plugin_iteration::KernelPluginIterationRequest;

/// One iteration runner, as the kernel sees it.
pub trait IterationRunner: Send + Sync {
    /// Run one plugin iteration to its final verdict.
    ///
    /// `origin_session_id` is the session that asked for the iteration, when
    /// there is one. The iteration session hangs off it so the two can talk;
    /// `None` (a CLI/operator call) falls back to the main session.
    fn iterate(
        &self,
        host: &RuntimeHost,
        request: KernelPluginIterationRequest,
        origin_session_id: Option<&str>,
    ) -> Result<KernelPluginIterationResult, RuntimeError>;

    /// Promote a previously blocked iteration.
    fn approve(
        &self,
        host: &RuntimeHost,
        iteration_id: &str,
    ) -> Result<KernelPluginIterationResult, RuntimeError>;
}

/// What the pipeline needs from a host.
///
/// The pipeline is a state machine over host state — it stages candidates,
/// verifies them, replays a canary, then promotes or rolls back — so it cannot
/// move as a file: it needs a named boundary. This trait is that boundary, and
/// a host implements it by exposing capabilities (not its internals).
pub trait IterationHost: Send + Sync {
    fn fixtures_root(&self) -> &std::path::Path;
    /// Workspace `data/` directory, where per-iteration audit records live.
    fn data_dir(&self) -> std::path::PathBuf;
    fn snapshot_root(&self) -> &std::path::Path;
    fn kernel(&self) -> &RuntimeKernel;
    fn current_snapshot(&self) -> std::sync::Arc<crate::host::RuntimeSnapshot>;
    fn candidate_snapshot(&self) -> Option<std::sync::Arc<crate::host::RuntimeSnapshot>>;
    fn invoke_candidate(
        &self,
        plugin_path: &str,
        node_id: &str,
        payload: String,
    ) -> Result<crate::plugin::abi::PluginResponse, RuntimeError>;
    fn cleanup_retired_snapshots(&self);
    fn rollback_candidate_if_staged(
        &self,
        expected_candidate_snapshot_id: Option<&str>,
    ) -> Option<Result<(), RuntimeError>>;
    fn drop_session(&self, session_id: &str);
    fn agent_status(
        &self,
        session_id: &str,
    ) -> Result<crate::agent_api::AgentSessionStatus, RuntimeError>;
    /// Register a plugin-iteration agent session and return its id.
    ///
    /// `origin_session_id` is the session that asked for the iteration; the
    /// new session becomes its child so the two can talk.
    fn start_iteration_session(
        &self,
        prepared: crate::host::PreparedPluginIteration,
        context_paths: crate::host::PluginIterationContextPaths,
        origin_session_id: Option<&str>,
    ) -> Result<String, RuntimeError>;
    /// Tool-execution summary of a live iteration session.
    fn iteration_session_tool_summary(
        &self,
        session_id: &str,
    ) -> Option<crate::agent_api::AgentToolExecutionSummary>;
    fn agent_send(
        &self,
        session_id: &str,
        input: &str,
    ) -> Result<crate::agent_api::AgentReply, RuntimeError>;
    fn agent_transcript(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::agent_api::AgentTranscriptEntry>, RuntimeError>;
    fn reload_candidate(&self) -> Result<crate::host::CandidateSnapshotStatus, RuntimeError>;
    fn promote_candidate_matching(
        &self,
        expected_candidate_snapshot_id: Option<&str>,
    ) -> Result<crate::host::ReloadReport, RuntimeError>;
    fn rollback_candidate(&self) -> Result<crate::host::CandidateSnapshotStatus, RuntimeError>;
    fn recent_invocation_samples(&self) -> Vec<crate::host::InvocationSample>;
    fn iteration_agent_snapshot(
        &self,
        session_id: &str,
    ) -> Result<crate::host::PluginIterationAgentRun, RuntimeError>;
}

impl IterationHost for RuntimeHost {
    fn fixtures_root(&self) -> &std::path::Path {
        RuntimeHost::fixtures_root(self)
    }
    fn data_dir(&self) -> std::path::PathBuf {
        RuntimeHost::data_dir(self)
    }
    fn snapshot_root(&self) -> &std::path::Path {
        RuntimeHost::snapshot_root(self)
    }
    fn kernel(&self) -> &RuntimeKernel {
        self.kernel_state()
    }
    fn current_snapshot(&self) -> std::sync::Arc<crate::host::RuntimeSnapshot> {
        RuntimeHost::current_snapshot(self)
    }
    fn candidate_snapshot(&self) -> Option<std::sync::Arc<crate::host::RuntimeSnapshot>> {
        RuntimeHost::candidate_snapshot(self)
    }
    fn invoke_candidate(
        &self,
        plugin_path: &str,
        node_id: &str,
        payload: String,
    ) -> Result<crate::plugin::abi::PluginResponse, RuntimeError> {
        RuntimeHost::invoke_candidate(self, plugin_path, node_id, payload)
    }
    fn cleanup_retired_snapshots(&self) {
        RuntimeHost::cleanup_retired_snapshots(self)
    }
    fn rollback_candidate_if_staged(
        &self,
        expected_candidate_snapshot_id: Option<&str>,
    ) -> Option<Result<(), RuntimeError>> {
        RuntimeHost::rollback_candidate_if_staged(self, expected_candidate_snapshot_id)
    }
    fn drop_session(&self, session_id: &str) {
        RuntimeHost::drop_session(self, session_id)
    }
    fn agent_status(
        &self,
        session_id: &str,
    ) -> Result<crate::agent_api::AgentSessionStatus, RuntimeError> {
        RuntimeHost::agent_status(self, session_id)
    }
    fn start_iteration_session(
        &self,
        prepared: crate::host::PreparedPluginIteration,
        context_paths: crate::host::PluginIterationContextPaths,
        origin_session_id: Option<&str>,
    ) -> Result<String, RuntimeError> {
        RuntimeHost::start_iteration_session(self, prepared, context_paths, origin_session_id)
    }
    fn iteration_session_tool_summary(
        &self,
        session_id: &str,
    ) -> Option<crate::agent_api::AgentToolExecutionSummary> {
        RuntimeHost::iteration_session_tool_summary(self, session_id)
    }
    fn agent_send(
        &self,
        session_id: &str,
        input: &str,
    ) -> Result<crate::agent_api::AgentReply, RuntimeError> {
        RuntimeHost::agent_send(self, session_id, input)
    }
    fn agent_transcript(
        &self,
        session_id: &str,
    ) -> Result<Vec<crate::agent_api::AgentTranscriptEntry>, RuntimeError> {
        RuntimeHost::agent_transcript(self, session_id)
    }
    fn reload_candidate(&self) -> Result<crate::host::CandidateSnapshotStatus, RuntimeError> {
        RuntimeHost::reload_candidate(self)
    }
    fn promote_candidate_matching(
        &self,
        expected_candidate_snapshot_id: Option<&str>,
    ) -> Result<crate::host::ReloadReport, RuntimeError> {
        RuntimeHost::promote_candidate_matching(self, expected_candidate_snapshot_id)
    }
    fn rollback_candidate(&self) -> Result<crate::host::CandidateSnapshotStatus, RuntimeError> {
        RuntimeHost::rollback_candidate(self)
    }
    fn recent_invocation_samples(&self) -> Vec<crate::host::InvocationSample> {
        RuntimeHost::recent_invocation_samples(self)
    }
    fn iteration_agent_snapshot(
        &self,
        session_id: &str,
    ) -> Result<crate::host::PluginIterationAgentRun, RuntimeError> {
        RuntimeHost::iteration_agent_snapshot(self, session_id)
    }
}

static RUNNER: OnceLock<Box<dyn IterationRunner>> = OnceLock::new();

/// Install the process-wide iteration runner. Idempotent: a second install
/// returns `false` and leaves the first one in place.
pub fn install_iteration_runner(runner: Box<dyn IterationRunner>) -> bool {
    RUNNER.set(runner).is_ok()
}

/// The installed runner, or `None` before one is installed.
pub fn iteration_runner() -> Option<&'static dyn IterationRunner> {
    RUNNER.get().map(|installed| installed.as_ref())
}

/// The uniform error for a path that needs a runner but has none installed.
pub fn missing_runner_error() -> RuntimeError {
    RuntimeError::Invariant {
        message: "no plugin iteration runner installed (this build has no iteration runner)"
            .to_string(),
    }
}
