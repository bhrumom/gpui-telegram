//! Unified Fabushi Agent Harness core (`fabushi_harness`).
//!
//! Consolidates the canonical branding resolver, security guardrails (single-use
//! approvals, monotonic capability attenuation, SSRF-hardened HTTP policy, OS sandbox
//! supervision), two-tier progressive BM25 tool catalog, versioned WAL SQLite state
//! storage with crash recovery and atomic idempotency, OS keyring secret vault,
//! isolated git worktree leases, and foundational `opencode_core` / `browser_policy` /
//! `bot_browser::host_facts` primitives into one cohesive crate.

pub mod atomic_io;
pub mod brand;
pub mod brand_preamble;
pub mod drivers;
pub mod engine;
pub mod gateway;
pub mod group_coord;
pub mod marketplace;
pub mod mcp;
pub mod memory;
pub mod opencode_ops;
pub mod runtime_downloads;
pub mod scheduler;
pub mod security;
pub mod server_ops;
pub mod skills;
pub mod storage;
mod storage_pool;
pub mod tools;
pub mod vault;
pub mod workflows;
pub mod workspace;

#[cfg(test)]
mod perf_proof_tests;

/// Re-exported `browser_policy` network, origin, local filesystem, and CDP guardrails.
pub use browser_policy;

/// Re-exported host-authoritative browser ground-truth types from `bot-browser`.
pub mod browser_facts {
    pub use bot_browser::host_facts::{
        BlockedOriginEvent, BrowserHostFacts, HostFactsCollector, OriginObservation,
        UserDeniedOriginEvent, redact_sensitive_url,
    };
}

/// Integrated `opencode_core` state-machine, queuing, streaming, and 0600 journal primitives.
pub mod runtime_core {
    pub use opencode_core::draft_journal::{
        DEFAULT_COALESCE_MS, DraftEntry, DraftJournal, DraftJournalError, FlushReason,
        enforce_owner_only_0600,
    };
    pub use opencode_core::kernel::{
        PriorityWriteRouter, RoutedWrite, WireError, WireKind, WriteLane, classify_http_response,
    };
    pub use opencode_core::state_machine::{
        Attempt, AttemptCounter, Delivery, LiveActivity, QueueEffect, QueueEvent, QueueMachine,
        QueueMutationOp, QueueState, QueuedPrompt, RetryInfo, RunEvent, RunSignals,
        SessionRunState, Ticket, derive_live_activity,
    };
    pub use opencode_core::streaming::{
        CodeModeFlattener, CollapsedToolRow, DEFAULT_END_DRAIN_MS, ExecuteScriptPart,
        FLATTEN_THRESHOLD, FlattenedExecute, InnerToolCall, InnerToolStatus, LineReveal,
        LineRevealConfig, MAX_REFRESH_HZ, MIN_REFRESH_HZ, StepTiming, TurnTpsCalculator,
        snap_stream_slice,
    };

    /// Session turn coordinator combining [`AttemptCounter`] fencing with
    /// [`SessionRunState`] so late events from cancelled/superseded turns are dropped.
    #[derive(Debug, Clone)]
    pub struct HarnessTurnFence {
        session_id: String,
        attempts: AttemptCounter,
        state: SessionRunState,
    }

    impl HarnessTurnFence {
        pub fn new(session_id: impl Into<String>) -> Self {
            Self {
                session_id: session_id.into(),
                attempts: AttemptCounter::new(),
                state: SessionRunState::Idle,
            }
        }

        pub fn session_id(&self) -> &str {
            &self.session_id
        }

        pub fn state(&self) -> &SessionRunState {
            &self.state
        }

        pub fn current_attempt(&self) -> Attempt {
            self.attempts.current()
        }

        /// Starts a new fenced turn, invalidating any previous attempt ticket.
        pub fn start_turn(&mut self, signals: RunSignals) -> Ticket<&'static str> {
            let attempt = self.attempts.next();
            self.state.transition(RunEvent::TurnStarted { signals });
            Ticket::new("turn", self.session_id.clone(), attempt)
        }

        /// Applies an activity update only if `ticket` is still current and the session is not stopping.
        pub fn apply_activity(
            &mut self,
            ticket: &Ticket<&'static str>,
            signals: RunSignals,
        ) -> bool {
            if !ticket.is_current_for(&self.attempts, &self.session_id) {
                return false;
            }
            self.state.transition(RunEvent::ActivityUpdated { signals })
        }

        /// Requests cancellation of the active turn and advances the attempt fence so late events cannot resurrect it.
        pub fn request_stop(&mut self, now_ms: u64) -> bool {
            self.attempts.invalidate();
            self.state.transition(RunEvent::StopRequested { now_ms })
        }

        /// Marks the turn finished (completed or interrupted).
        pub fn finish_turn(&mut self, interrupted: bool, now_ms: u64) -> bool {
            self.state.transition(RunEvent::TurnFinished {
                interrupted,
                now_ms,
            })
        }
    }
}

pub use atomic_io::{
    floor_char_boundary, harden_sqlite_permissions, truncate_utf8_bytes, write_file_atomic,
};
pub use brand::{
    BRAND_NAME, BRAND_SLUG, BrandConfigPaths, BrandEnvResolver, KeyringServicePolicy,
    LEGACY_CONFIG_DIR_REL_PATHS, LEGACY_ENV_PREFIXES, LEGACY_KEYRING_SERVICES,
    PRIMARY_CONFIG_DIR_NAME, PRIMARY_ENV_PREFIX, PRIMARY_KEYRING_SERVICE, PathSource,
    ResolvedEnvVar, ResolvedPath,
};
pub use browser_facts::{BrowserHostFacts, HostFactsCollector};
pub use engine::{
    AgentMailbox, DagError, DagExecutionPlan, DagRunReport, DagTaskNode, DagTaskSpec,
    DagTaskStatus, DagWorkerContext, DagWorkerExecutor, EngineError, FabushiAgentEngine,
    MailboxMessage, MailboxMessageKind, SessionTurnContext, ToolDispatchOutcome, ToolExecutor,
};
pub use mcp::{
    BotRelayGrant, FabushiMcpHub, LoopbackToolRelay, LoopbackToolRelayConfig,
    McpAuthorizationOutcome, McpHubError, McpRegisteredTool, McpRegistry, McpServerDescriptor,
    McpServerHealth, McpToolRiskLevel, RelayError, RelayToolAuth, RelayToolRegistration,
    StderrRingBuffer, StdioMcpError, StdioMcpPool, StdioMcpServerConfig,
};
pub use memory::{
    FabushiMemoryService, FrozenWorkingMemory, L1MemoryLimits, MemoryAddOutcome, MemoryError,
    MemorySearchHit, TranscriptSearchHit,
};
pub use runtime_core::HarnessTurnFence;
pub use scheduler::{
    FabushiScheduler, FileWatchEvent, JobExecutor, JobRunRecord, JobRunStatus, ScheduleSpec,
    ScheduledJob, SchedulerConfig, SchedulerError,
};
pub use security::approval::{
    ApprovalCheckResult, ApprovalLedger, ApprovalPolicyError, SanitizedArguments,
    UNTRUSTED_ARG_TRUST_FIELDS, canonical_args_sha256, is_safe_readonly_command,
    is_safe_readonly_command_in_workspace, sanitize_tool_arguments,
};
pub use security::capability::{CapabilityError, CapabilityToken, SubagentCapabilityRequest};
pub use security::http_client::{SafeHttpClient, SafePublicDnsResolver, read_body_bounded};
pub use security::policy::{
    HttpPolicyError, SafeHttpConfig, SafeHttpPolicy, SafeHttpResponse, UntrustedDataFence,
    ValidatedEndpoint, wrap_untrusted_data,
};
pub use security::sandbox::{
    SandboxBackend, SandboxCapability, SandboxError, SandboxProfile, SupervisedChild,
    SupervisedCommandSpec, SupervisedOutput, TimeoutReason, probe_sandbox_capability,
};
pub use skills::{
    FabushiSkillsManager, SkillIndexBudget, SkillIndexEntry, SkillProgressiveIndex,
    SkillProposalStatus, SkillScanFinding, SkillScanReport, SkillScanSeverity, SkillWriteProposal,
    SkillsError, scan_skill_content,
};
pub use storage::{
    CURRENT_SCHEMA_VERSION, CrashRecoveryReport, FabushiStateDb, IdempotentOutcome, StorageError,
    TaskRecord, TaskStatus,
};
pub use tools::catalog::{
    CatalogError, DeferredToolSummary, DirectToolSchema, FabushiToolCatalog, ToolDefinition,
    ToolExposureTier, ToolPromptPayload, ToolSchemaDetail, ToolSearchHit, ToolSource,
};
pub use vault::{
    KeyringBackend, OsKeyringProvider, SecretOrigin, SecretReadResult, SecretStore, VaultError,
};
pub use workflows::{
    AiStepOutcome, BrowserExecutionTarget, BrowserRouteError, BrowserRunOutcome,
    DurableWorkflow, DurableWorkflowEngine, ExecutionSurface, FlowNode, FlowNodeKind,
    PredicateExpr, ResolvedBrowserRoute, RunOp, SelfHealPatchProposal, SelfHealPolicy,
    TakeoverRequest, WorkflowAiDriver, WorkflowBrowserBackend, WorkflowEngineError,
    WorkflowHttpClient, WorkflowRunReport, WorkflowRunState, WorkflowRunStatus,
    WorkflowSecretResolver, WorkflowStateStore, select_browser_route,
};
pub use workspace::{
    OrphanCleanupReport, WorkspaceError, WorkspaceLease, WorkspaceLeaseKind, WorkspaceManager,
    WorktreeEntry,
};

#[cfg(test)]
mod tests {
    use super::browser_facts::HostFactsCollector;
    use super::runtime_core::{HarnessTurnFence, LiveActivity, RunSignals, SessionRunState};

    #[test]
    fn turn_fence_blocks_stale_and_post_stop_updates() {
        let mut fence = HarnessTurnFence::new("sess-1");
        let ticket_1 = fence.start_turn(RunSignals {
            preparing: true,
            ..RunSignals::default()
        });
        assert_eq!(
            fence.state(),
            &SessionRunState::Running(LiveActivity::Preparing)
        );
        assert!(fence.apply_activity(
            &ticket_1,
            RunSignals {
                thinking: true,
                ..RunSignals::default()
            }
        ));
        assert_eq!(
            fence.state(),
            &SessionRunState::Running(LiveActivity::Thinking)
        );

        assert!(fence.request_stop(1_000));
        assert_eq!(
            fence.state(),
            &SessionRunState::Stopping { since_ms: 1_000 }
        );
        // Late event carrying old ticket must never resurrect Running.
        assert!(!fence.apply_activity(
            &ticket_1,
            RunSignals {
                thinking: true,
                ..RunSignals::default()
            }
        ));
        assert_eq!(
            fence.state(),
            &SessionRunState::Stopping { since_ms: 1_000 }
        );
        assert!(fence.finish_turn(true, 1_200));
        assert_eq!(
            fence.state(),
            &SessionRunState::Interrupted { at_ms: 1_200 }
        );
    }

    #[test]
    fn reexported_browser_host_facts_and_policy_work_together() {
        assert!(browser_policy::is_public_http_url(
            "https://example.com/docs"
        ));
        assert!(!browser_policy::is_public_http_url(
            "http://127.0.0.1/admin"
        ));

        let collector = HostFactsCollector::new("sub-1", "br-1");
        collector.record_origin_observation(
            "navigate",
            "https://example.com",
            "https://example.com/docs?token=secret123",
        );
        let rendered = collector.render_system_block(Some("call-1"));
        assert!(rendered.contains("[BROWSER_HOST_FACTS]"));
        assert!(rendered.contains("token=[REDACTED]"));
        assert!(!rendered.contains("secret123"));
    }
}
