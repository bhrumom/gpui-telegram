//! Four-primitive durable workflow schema (`Trigger`, `Run`, `AiStep`, `Approval`)
//! designed for zero-token deterministic execution across desktop, server, and mobile.

use std::collections::BTreeMap;

use bot_browser::script_app::AutomationScriptApp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Top-level durable workflow definition (Plan B: minimal macro-topology + deterministic blocks).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DurableWorkflow {
    pub workflow_id: String,
    pub name: String,
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub description: String,
    /// Ordered macro-nodes in the workflow. Branching/skipping is controlled by `when` predicates.
    pub nodes: Vec<FlowNode>,
    #[serde(default)]
    pub self_heal: SelfHealPolicy,
}

fn default_version() -> u32 {
    1
}

/// Single macro-node in a [`DurableWorkflow`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowNode {
    pub id: String,
    pub title: String,
    pub kind: FlowNodeKind,
    /// Optional zero-token guard predicate; when `false`, the node is cleanly `Skipped`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<PredicateExpr>,
}

/// The 4 core primitives replacing n8n's sprawling node catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FlowNodeKind {
    /// Entry trigger metadata (schedule, webhook, telegram, github, file-watch, manual).
    Trigger {
        source: String,
    },
    /// Zero-token deterministic execution block (sequential micro-ops with KV, HTTP, MCP, Browser).
    Run {
        ops: Vec<RunOp>,
        #[serde(default = "default_max_loop_items")]
        max_loop_items: usize,
    },
    /// Optional AI reasoning step (only invoked when fuzzy semantics are genuinely needed).
    AiStep {
        prompt_template: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default)]
        max_tokens: Option<u32>,
    },
    /// Human-in-the-loop approval gate persisted durably until approved or rejected.
    Approval {
        reason_template: String,
    },
}

fn default_max_loop_items() -> usize {
    256
}

impl FlowNodeKind {
    pub fn is_zero_token(&self) -> bool {
        !matches!(self, Self::AiStep { .. })
    }
}

/// Deterministic zero-token micro-operations executed inside a [`FlowNodeKind::Run`] block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RunOp {
    /// Direct invocation of any registered `FabushiToolCatalog` or MCP tool (0 LLM tokens).
    ToolCall {
        tool_name: String,
        #[serde(default)]
        args: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_key: Option<String>,
    },
    /// Safe HTTP request via `SafeHttpClient` + `SecretStore` (0 LLM tokens).
    HttpFetch {
        method: String,
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_key: Option<String>,
    },
    /// Pure JSON transformation / template projection.
    Transform {
        value: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_key: Option<String>,
    },
    /// Reads a persistent workflow-scoped KV entry from `FabushiStateDb`.
    KvGet {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<Value>,
        output_key: String,
    },
    /// Writes a persistent workflow-scoped KV entry to `FabushiStateDb`.
    KvSet {
        key: String,
        value: Value,
    },
    /// Filters an array of items by `id_path` against a persistent KV seen-set, returning only unseen items
    /// and atomically recording their IDs so subsequent runs never duplicate notifications.
    KvDedupe {
        items_expr: String,
        id_path: String,
        state_key: String,
        #[serde(default = "default_max_seen_ids")]
        max_seen: usize,
        output_key: String,
    },
    /// Deterministic loop over an array expression (bounded by `max_loop_items`).
    ForEach {
        items_expr: String,
        body: Vec<RunOp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_key: Option<String>,
    },
    /// Deterministic browser automation delegating to `bot-browser` (`AutomationScriptApp`),
    /// with automatic desktop/remote/mobile-webview routing and `HumanCheckpoint` pause/resume.
    BrowserScript {
        app: AutomationScriptApp,
        #[serde(default)]
        params: BTreeMap<String, String>,
        #[serde(default)]
        route: BrowserExecutionTarget,
        #[serde(default)]
        has_http_fallback: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_key: Option<String>,
    },
    /// Durable sleep: checkpoints state and yields `Paused` with `resume_after_ms`.
    Sleep {
        duration_ms: u64,
    },
    /// Durable external event wait (e.g., webhook callback or Telegram button press).
    WaitEvent {
        event_key: String,
    },
}

fn default_max_seen_ids() -> usize {
    1_000
}

/// Pure-Rust zero-token boolean predicate for conditional branching without LLM calls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmp", rename_all = "snake_case")]
pub enum PredicateExpr {
    Eq { left: Value, right: Value },
    Ne { left: Value, right: Value },
    Gt { left: Value, right: Value },
    Lt { left: Value, right: Value },
    Contains { haystack: Value, needle: Value },
    NonEmpty { value: Value },
    Exists { path: String },
    And { terms: Vec<PredicateExpr> },
    Or { terms: Vec<PredicateExpr> },
    Not { inner: Box<PredicateExpr> },
}

/// Requested browser execution target for cross-device web automation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserExecutionTarget {
    #[default]
    Auto,
    DesktopLocal,
    RemoteDesktop,
    MobileWebView,
    HttpDistilled,
}

/// Zero-Token First, AI-on-Failure self-healing configuration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SelfHealPolicy {
    #[serde(default)]
    pub enabled: bool,
    /// When `true` (default), proposed script/node patches are NEVER auto-applied without approval.
    #[serde(default = "default_true")]
    pub require_approval: bool,
    #[serde(default = "default_max_heal_attempts")]
    pub max_attempts: u32,
}

fn default_true() -> bool {
    true
}

fn default_max_heal_attempts() -> u32 {
    2
}

/// Structured takeover request emitted when a browser automation hits a `HumanCheckpoint`
/// (login, payment, or CAPTCHA) so mobile/Telegram clients can take over interactively.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TakeoverRequest {
    pub run_id: String,
    pub node_id: String,
    pub reason: String,
    pub page_url: Option<String>,
    pub remote_stream_hint: Option<String>,
}

/// Gated patch proposal produced by `AiSelfHealDriver` when a zero-token node fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SelfHealPatchProposal {
    pub proposal_id: String,
    pub workflow_id: String,
    pub failed_node_id: String,
    pub error_summary: String,
    pub rationale: String,
    pub patched_node: FlowNode,
    pub requires_approval: bool,
    pub llm_tokens_used: u64,
}

/// Durable lifecycle status of a workflow run persisted in `FabushiStateDb`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowRunStatus {
    Running,
    PausedForApproval,
    PausedForTakeover,
    PausedForSleep,
    PausedForEvent,
    Completed,
    Failed,
}

/// Persisted checkpoint record for crash-safe & pause/resume durable execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunState {
    pub run_id: String,
    pub workflow_id: String,
    pub status: WorkflowRunStatus,
    pub trigger_payload: Value,
    pub next_node_index: usize,
    pub step_outputs: BTreeMap<String, Value>,
    pub skipped_nodes: Vec<String>,
    pub llm_tokens_used: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_takeover: Option<TakeoverRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_approval_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_event_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub self_heal_proposal: Option<SelfHealPatchProposal>,
    pub updated_at_ms: i64,
}

/// Final or paused execution report returned by [`crate::workflows::DurableWorkflowEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkflowRunReport {
    pub run_id: String,
    pub workflow_id: String,
    pub status: WorkflowRunStatus,
    pub llm_tokens_used: u64,
    pub steps_executed: usize,
    pub steps_skipped: usize,
    pub steps_replayed_from_checkpoint: usize,
    pub step_outputs: BTreeMap<String, Value>,
    pub pending_takeover: Option<TakeoverRequest>,
    pub pending_approval_reason: Option<String>,
    pub pending_event_key: Option<String>,
    pub resume_after_ms: Option<i64>,
    pub error: Option<String>,
    pub self_heal_proposal: Option<SelfHealPatchProposal>,
}
