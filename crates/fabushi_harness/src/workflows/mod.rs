#![forbid(unsafe_code)]

//! Zero-Token Durable Workflow Engine (Plan B: Minimal 4-Primitive Topology + Durable Execution).
//!
//! Replaces sprawling fixed node catalogs with 4 composable primitives (`Trigger`, `Run`, `AiStep`,
//! `Approval`) backed by:
//! - Direct zero-token invocation of `FabushiToolCatalog` & MCP tools (`ToolExecutor`)
//! - SQLite-backed cross-run KV state & durable run checkpoints (`FabushiStateDb`)
//! - Cross-device browser automation routing (`DesktopLocal`, `RemoteDesktop`, `MobileWebView`,
//!   `HttpDistilled`) with interactive mobile/Telegram `HumanCheckpoint` takeover
//! - Zero-Token First, AI-on-Failure gated self-healing proposals.

pub mod browser_bridge;
pub mod durable;
pub mod expr;
pub mod model;
pub mod runtime;

#[cfg(test)]
mod tests;

pub use browser_bridge::{
    BrowserRouteError, BrowserRunOutcome, ExecutionSurface, ResolvedBrowserRoute,
    WorkflowBrowserBackend, select_browser_route,
};
pub use durable::WorkflowStateStore;
pub use expr::{
    EvalContext, ResolvedValue, eval_predicate, extract_path, navigate_json,
    redact_secrets_in_str, redact_secrets_in_value, resolve_template, resolve_value,
};
pub use model::{
    BrowserExecutionTarget, DurableWorkflow, FlowNode, FlowNodeKind, PredicateExpr, RunOp,
    SelfHealPatchProposal, SelfHealPolicy, TakeoverRequest, WorkflowRunReport, WorkflowRunState,
    WorkflowRunStatus,
};
pub use runtime::{
    AiStepOutcome, DurableWorkflowEngine, WorkflowAiDriver, WorkflowEngineError,
    WorkflowHttpClient, WorkflowSecretResolver,
};
