//! Zero-Token Durable Workflow Execution Runtime (`DurableWorkflowEngine`).
//!
//! Architecture (Plan B):
//! - Runs `Trigger`, `Run` (ToolCall/MCP, HttpFetch, Transform, KvGet/KvSet/KvDedupe,
//!   ForEach, BrowserScript, Sleep, WaitEvent), and `Approval` with **0 LLM tokens**.
//! - Persists every completed node output to `FabushiStateDb` so runs survive restarts
//!   and resume cleanly after `Approval`, `Sleep`, `WaitEvent`, or mobile `HumanCheckpoint`.
//! - Supports optional `AiStep` nodes and **Zero-Token First, AI-on-Failure** self-healing
//!   proposals gated behind explicit approval.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Map, Value, json};
use thiserror::Error;
use uuid::Uuid;

use crate::engine::runner::ToolExecutor;
use crate::storage::{FabushiStateDb, StorageError};
use crate::workflows::browser_bridge::{
    BrowserRouteError, BrowserRunOutcome, ExecutionSurface, WorkflowBrowserBackend,
    select_browser_route,
};
use crate::workflows::durable::WorkflowStateStore;
use crate::workflows::expr::{
    EvalContext, eval_predicate, extract_path, navigate_json, redact_secrets_in_str,
    redact_secrets_in_value, resolve_template, resolve_value,
};
use crate::workflows::model::{
    DurableWorkflow, FlowNode, FlowNodeKind, RunOp, SelfHealPatchProposal, TakeoverRequest,
    WorkflowRunReport, WorkflowRunState, WorkflowRunStatus,
};

/// Errors produced by [`DurableWorkflowEngine`].
#[derive(Debug, Error)]
pub enum WorkflowEngineError {
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("workflow run `{run_id}` not found")]
    RunNotFound { run_id: String },
    #[error("workflow run `{run_id}` is in terminal state `{status:?}` and cannot be resumed")]
    RunNotResumable {
        run_id: String,
        status: WorkflowRunStatus,
    },
    #[error("browser routing error: {0}")]
    BrowserRoute(#[from] BrowserRouteError),
    #[error("node `{node_id}` failed: {reason}")]
    NodeExecutionFailed { node_id: String, reason: String },
}

/// Pluggable HTTP client for `RunOp::HttpFetch` (production wires `SafeHttpClient`).
#[async_trait]
pub trait WorkflowHttpClient: Send + Sync {
    async fn fetch(
        &self,
        method: &str,
        url: &str,
        headers: &BTreeMap<String, String>,
        body: Option<&Value>,
    ) -> Result<Value, String>;
}

/// Pluggable secret lookup for `{{ $secrets.<key> }}` (production wires `SecretStore`).
pub trait WorkflowSecretResolver: Send + Sync {
    fn get_secret(&self, key: &str) -> Option<String>;
}

/// Output returned by an optional [`WorkflowAiDriver`] for `FlowNodeKind::AiStep`.
#[derive(Debug, Clone)]
pub struct AiStepOutcome {
    pub output: Value,
    pub tokens_used: u64,
}

/// Pluggable AI driver used ONLY for explicit `AiStep` nodes and `SelfHealPolicy` proposals.
#[async_trait]
pub trait WorkflowAiDriver: Send + Sync {
    async fn run_ai_step(
        &self,
        prompt: &str,
        model: Option<&str>,
        max_tokens: Option<u32>,
    ) -> Result<AiStepOutcome, String>;

    async fn propose_self_heal_patch(
        &self,
        workflow: &DurableWorkflow,
        failed_node: &FlowNode,
        error_summary: &str,
    ) -> Result<SelfHealPatchProposal, String>;
}

/// Zero-token durable workflow orchestrator integrating `FabushiStateDb`, `ToolExecutor` (MCP),
/// HTTP, cross-device `WorkflowBrowserBackend`, and optional AI self-healing.
pub struct DurableWorkflowEngine {
    store: WorkflowStateStore,
    tool_executor: Option<Arc<dyn ToolExecutor>>,
    http_client: Option<Arc<dyn WorkflowHttpClient>>,
    browser_backend: Option<Arc<dyn WorkflowBrowserBackend>>,
    secret_resolver: Option<Arc<dyn WorkflowSecretResolver>>,
    ai_driver: Option<Arc<dyn WorkflowAiDriver>>,
    has_remote_daemon: bool,
}

impl DurableWorkflowEngine {
    pub fn new(db: Arc<FabushiStateDb>) -> Self {
        Self {
            store: WorkflowStateStore::new(db),
            tool_executor: None,
            http_client: None,
            browser_backend: None,
            secret_resolver: None,
            ai_driver: None,
            has_remote_daemon: false,
        }
    }

    pub fn with_tool_executor(mut self, exec: Arc<dyn ToolExecutor>) -> Self {
        self.tool_executor = Some(exec);
        self
    }

    pub fn with_http_client(mut self, client: Arc<dyn WorkflowHttpClient>) -> Self {
        self.http_client = Some(client);
        self
    }

    pub fn with_browser_backend(mut self, backend: Arc<dyn WorkflowBrowserBackend>) -> Self {
        self.browser_backend = Some(backend);
        self
    }

    pub fn with_secret_resolver(mut self, resolver: Arc<dyn WorkflowSecretResolver>) -> Self {
        self.secret_resolver = Some(resolver);
        self
    }

    pub fn with_ai_driver(mut self, driver: Arc<dyn WorkflowAiDriver>) -> Self {
        self.ai_driver = Some(driver);
        self
    }

    pub fn with_remote_daemon_available(mut self, available: bool) -> Self {
        self.has_remote_daemon = available;
        self
    }

    pub fn state_store(&self) -> &WorkflowStateStore {
        &self.store
    }

    /// Starts a fresh durable workflow run on the specified [`ExecutionSurface`].
    pub async fn run(
        &self,
        workflow: &DurableWorkflow,
        trigger_payload: Value,
        surface: ExecutionSurface,
    ) -> Result<WorkflowRunReport, WorkflowEngineError> {
        let state = WorkflowRunState {
            run_id: format!("wfr_{}", Uuid::new_v4().simple()),
            workflow_id: workflow.workflow_id.clone(),
            status: WorkflowRunStatus::Running,
            trigger_payload,
            next_node_index: 0,
            step_outputs: BTreeMap::new(),
            skipped_nodes: Vec::new(),
            llm_tokens_used: 0,
            pending_takeover: None,
            pending_approval_reason: None,
            pending_event_key: None,
            resume_after_ms: None,
            last_error: None,
            self_heal_proposal: None,
            updated_at_ms: Utc::now().timestamp_millis(),
        };
        self.store.save_run(&state)?;
        self.execute_from_state(workflow, state, 0, surface).await
    }

    /// Resumes a paused durable workflow run (after `Approval`, `HumanCheckpoint` takeover,
    /// `Sleep`, or `WaitEvent`) without re-executing already checkpointed nodes.
    pub async fn resume(
        &self,
        workflow: &DurableWorkflow,
        run_id: &str,
        resume_payload: Value,
        surface: ExecutionSurface,
    ) -> Result<WorkflowRunReport, WorkflowEngineError> {
        let mut state = self
            .store
            .load_run(run_id)?
            .ok_or_else(|| WorkflowEngineError::RunNotFound {
                run_id: run_id.to_string(),
            })?;

        if !matches!(
            state.status,
            WorkflowRunStatus::PausedForApproval
                | WorkflowRunStatus::PausedForTakeover
                | WorkflowRunStatus::PausedForSleep
                | WorkflowRunStatus::PausedForEvent
        ) {
            return Err(WorkflowEngineError::RunNotResumable {
                run_id: run_id.to_string(),
                status: state.status,
            });
        }

        let replayed = state.step_outputs.len();
        // Record the resume payload for the paused node and advance past it.
        if let Some(paused_node) = workflow.nodes.get(state.next_node_index) {
            state
                .step_outputs
                .insert(paused_node.id.clone(), resume_payload);
            state.next_node_index += 1;
        }
        state.status = WorkflowRunStatus::Running;
        state.pending_takeover = None;
        state.pending_approval_reason = None;
        state.pending_event_key = None;
        state.resume_after_ms = None;
        state.updated_at_ms = Utc::now().timestamp_millis();
        self.store.save_run(&state)?;

        self.execute_from_state(workflow, state, replayed, surface)
            .await
    }

    async fn execute_from_state(
        &self,
        workflow: &DurableWorkflow,
        mut state: WorkflowRunState,
        replayed_from_checkpoint: usize,
        surface: ExecutionSurface,
    ) -> Result<WorkflowRunReport, WorkflowEngineError> {
        let mut steps_executed = 0usize;
        let secret_fn = |key: &str| -> Option<String> {
            self.secret_resolver
                .as_ref()
                .and_then(|r| r.get_secret(key))
        };

        while state.next_node_index < workflow.nodes.len() {
            let node = &workflow.nodes[state.next_node_index];
            let kv_snap = self.store.kv_snapshot(&workflow.workflow_id)?;

            // Evaluate optional zero-token `when` guard predicate.
            if let Some(ref pred) = node.when {
                let empty_locals = BTreeMap::new();
                let ctx = EvalContext {
                    trigger: &state.trigger_payload,
                    steps: &state.step_outputs,
                    locals: &empty_locals,
                    kv: &kv_snap,
                    item: None,
                    secret_resolver: &secret_fn,
                };
                if !eval_predicate(pred, &ctx) {
                    state.skipped_nodes.push(node.id.clone());
                    state.next_node_index += 1;
                    state.updated_at_ms = Utc::now().timestamp_millis();
                    self.store.save_run(&state)?;
                    continue;
                }
            }

            let mut touched_secrets: Vec<String> = Vec::new();
            let step_outcome = self
                .execute_node(
                    workflow,
                    &state,
                    node,
                    &kv_snap,
                    surface,
                    &secret_fn,
                    &mut touched_secrets,
                )
                .await;

            match step_outcome {
                Ok(NodeOutcome::Completed { output, tokens_used }) => {
                    let safe_output = redact_secrets_in_value(&output, &touched_secrets);
                    state.step_outputs.insert(node.id.clone(), safe_output);
                    state.llm_tokens_used = state.llm_tokens_used.saturating_add(tokens_used);
                    state.next_node_index += 1;
                    state.updated_at_ms = Utc::now().timestamp_millis();
                    steps_executed += 1;
                    self.store.save_run(&state)?;
                }
                Ok(NodeOutcome::PauseApproval { reason }) => {
                    state.status = WorkflowRunStatus::PausedForApproval;
                    state.pending_approval_reason =
                        Some(redact_secrets_in_str(&reason, &touched_secrets));
                    state.updated_at_ms = Utc::now().timestamp_millis();
                    self.store.save_run(&state)?;
                    return Ok(build_report(
                        state,
                        steps_executed,
                        replayed_from_checkpoint,
                    ));
                }
                Ok(NodeOutcome::PauseTakeover(req)) => {
                    state.status = WorkflowRunStatus::PausedForTakeover;
                    state.pending_takeover = Some(req);
                    state.updated_at_ms = Utc::now().timestamp_millis();
                    self.store.save_run(&state)?;
                    return Ok(build_report(
                        state,
                        steps_executed,
                        replayed_from_checkpoint,
                    ));
                }
                Ok(NodeOutcome::PauseSleep { duration_ms }) => {
                    state.status = WorkflowRunStatus::PausedForSleep;
                    state.resume_after_ms = Some(
                        Utc::now()
                            .timestamp_millis()
                            .saturating_add(duration_ms as i64),
                    );
                    state.updated_at_ms = Utc::now().timestamp_millis();
                    self.store.save_run(&state)?;
                    return Ok(build_report(
                        state,
                        steps_executed,
                        replayed_from_checkpoint,
                    ));
                }
                Ok(NodeOutcome::PauseEvent { event_key }) => {
                    state.status = WorkflowRunStatus::PausedForEvent;
                    state.pending_event_key = Some(event_key);
                    state.updated_at_ms = Utc::now().timestamp_millis();
                    self.store.save_run(&state)?;
                    return Ok(build_report(
                        state,
                        steps_executed,
                        replayed_from_checkpoint,
                    ));
                }
                Err(raw_err) => {
                    let safe_err = redact_secrets_in_str(&raw_err, &touched_secrets);
                    state.status = WorkflowRunStatus::Failed;
                    state.last_error = Some(safe_err.clone());

                    // Zero-Token First, AI-on-Failure: propose a gated patch when enabled.
                    if workflow.self_heal.enabled && node.kind.is_zero_token() {
                        if let Some(ref ai) = self.ai_driver {
                            if let Ok(mut proposal) =
                                ai.propose_self_heal_patch(workflow, node, &safe_err).await
                            {
                                proposal.requires_approval = workflow.self_heal.require_approval;
                                state.llm_tokens_used = state
                                    .llm_tokens_used
                                    .saturating_add(proposal.llm_tokens_used);
                                state.self_heal_proposal = Some(proposal);
                            }
                        }
                    }

                    state.updated_at_ms = Utc::now().timestamp_millis();
                    self.store.save_run(&state)?;
                    return Ok(build_report(
                        state,
                        steps_executed,
                        replayed_from_checkpoint,
                    ));
                }
            }
        }

        state.status = WorkflowRunStatus::Completed;
        state.updated_at_ms = Utc::now().timestamp_millis();
        self.store.save_run(&state)?;
        Ok(build_report(
            state,
            steps_executed,
            replayed_from_checkpoint,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_node(
        &self,
        workflow: &DurableWorkflow,
        state: &WorkflowRunState,
        node: &FlowNode,
        kv_snap: &BTreeMap<String, Value>,
        surface: ExecutionSurface,
        secret_fn: &dyn Fn(&str) -> Option<String>,
        touched_secrets: &mut Vec<String>,
    ) -> Result<NodeOutcome, String> {
        match &node.kind {
            FlowNodeKind::Trigger { source } => Ok(NodeOutcome::Completed {
                output: json!({
                    "source": source,
                    "payload": state.trigger_payload,
                }),
                tokens_used: 0,
            }),
            FlowNodeKind::Approval { reason_template } => {
                let empty_locals = BTreeMap::new();
                let ctx = EvalContext {
                    trigger: &state.trigger_payload,
                    steps: &state.step_outputs,
                    locals: &empty_locals,
                    kv: kv_snap,
                    item: None,
                    secret_resolver: secret_fn,
                };
                let (reason, secrets) = resolve_template(reason_template, &ctx);
                touched_secrets.extend(secrets);
                Ok(NodeOutcome::PauseApproval { reason })
            }
            FlowNodeKind::AiStep {
                prompt_template,
                model,
                max_tokens,
            } => {
                let ai = self
                    .ai_driver
                    .as_ref()
                    .ok_or_else(|| "no WorkflowAiDriver configured for AiStep".to_string())?;
                let empty_locals = BTreeMap::new();
                let ctx = EvalContext {
                    trigger: &state.trigger_payload,
                    steps: &state.step_outputs,
                    locals: &empty_locals,
                    kv: kv_snap,
                    item: None,
                    secret_resolver: secret_fn,
                };
                let (prompt, secrets) = resolve_template(prompt_template, &ctx);
                touched_secrets.extend(secrets);
                let outcome = ai
                    .run_ai_step(&prompt, model.as_deref(), *max_tokens)
                    .await?;
                Ok(NodeOutcome::Completed {
                    output: outcome.output,
                    tokens_used: outcome.tokens_used,
                })
            }
            FlowNodeKind::Run {
                ops,
                max_loop_items,
            } => {
                let mut locals = BTreeMap::new();
                let mut kv_live = kv_snap.clone();
                let mut last_value = Value::Null;

                for op in ops {
                    match self
                        .execute_run_op(
                            workflow,
                            state,
                            &node.id,
                            op,
                            *max_loop_items,
                            &mut locals,
                            &mut kv_live,
                            None,
                            surface,
                            secret_fn,
                            touched_secrets,
                        )
                        .await?
                    {
                        OpOutcome::Value(v) => last_value = v,
                        OpOutcome::PauseTakeover(req) => return Ok(NodeOutcome::PauseTakeover(req)),
                        OpOutcome::PauseSleep { duration_ms } => {
                            return Ok(NodeOutcome::PauseSleep { duration_ms });
                        }
                        OpOutcome::PauseEvent { event_key } => {
                            return Ok(NodeOutcome::PauseEvent { event_key });
                        }
                    }
                }

                let output = if locals.is_empty() {
                    last_value
                } else {
                    let mut obj = Map::with_capacity(locals.len() + 1);
                    for (k, v) in locals {
                        obj.insert(k, v);
                    }
                    if !obj.contains_key("result") {
                        obj.insert("result".to_string(), last_value);
                    }
                    Value::Object(obj)
                };

                Ok(NodeOutcome::Completed {
                    output,
                    tokens_used: 0,
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_run_op(
        &self,
        workflow: &DurableWorkflow,
        state: &WorkflowRunState,
        node_id: &str,
        op: &RunOp,
        max_loop_items: usize,
        locals: &mut BTreeMap<String, Value>,
        kv_live: &mut BTreeMap<String, Value>,
        item: Option<&Value>,
        surface: ExecutionSurface,
        secret_fn: &dyn Fn(&str) -> Option<String>,
        touched_secrets: &mut Vec<String>,
    ) -> Result<OpOutcome, String> {
        let ctx = EvalContext {
            trigger: &state.trigger_payload,
            steps: &state.step_outputs,
            locals,
            kv: kv_live,
            item,
            secret_resolver: secret_fn,
        };

        match op {
            RunOp::Transform { value, output_key } => {
                let resolved = resolve_value(value, &ctx);
                touched_secrets.extend(resolved.resolved_secrets);
                if let Some(key) = output_key {
                    locals.insert(key.clone(), resolved.value.clone());
                }
                Ok(OpOutcome::Value(resolved.value))
            }
            RunOp::ToolCall {
                tool_name,
                args,
                output_key,
            } => {
                let exec = self
                    .tool_executor
                    .as_ref()
                    .ok_or_else(|| format!("no ToolExecutor configured for `{tool_name}`"))?;
                let resolved = resolve_value(args, &ctx);
                touched_secrets.extend(resolved.resolved_secrets);
                let result = exec
                    .execute(&state.run_id, tool_name, resolved.value)
                    .await?;
                if let Some(key) = output_key {
                    locals.insert(key.clone(), result.clone());
                }
                Ok(OpOutcome::Value(result))
            }
            RunOp::HttpFetch {
                method,
                url,
                headers,
                body,
                output_key,
            } => {
                let client = self
                    .http_client
                    .as_ref()
                    .ok_or_else(|| "no WorkflowHttpClient configured for HttpFetch".to_string())?;
                let (resolved_url, s1) = resolve_template(url, &ctx);
                touched_secrets.extend(s1);
                let mut resolved_headers = BTreeMap::new();
                for (k, v) in headers {
                    let (rv, sh) = resolve_template(v, &ctx);
                    touched_secrets.extend(sh);
                    resolved_headers.insert(k.clone(), rv);
                }
                let resolved_body = body.as_ref().map(|b| {
                    let r = resolve_value(b, &ctx);
                    touched_secrets.extend(r.resolved_secrets);
                    r.value
                });
                let result = client
                    .fetch(method, &resolved_url, &resolved_headers, resolved_body.as_ref())
                    .await?;
                if let Some(key) = output_key {
                    locals.insert(key.clone(), result.clone());
                }
                Ok(OpOutcome::Value(result))
            }
            RunOp::KvGet {
                key,
                default,
                output_key,
            } => {
                let (resolved_key, s) = resolve_template(key, &ctx);
                touched_secrets.extend(s);
                let val = self
                    .store
                    .kv_get(&workflow.workflow_id, &resolved_key)
                    .map_err(|e| e.to_string())?
                    .or_else(|| default.clone())
                    .unwrap_or(Value::Null);
                kv_live.insert(resolved_key, val.clone());
                locals.insert(output_key.clone(), val.clone());
                Ok(OpOutcome::Value(val))
            }
            RunOp::KvSet { key, value } => {
                let (resolved_key, s) = resolve_template(key, &ctx);
                touched_secrets.extend(s);
                let resolved = resolve_value(value, &ctx);
                touched_secrets.extend(resolved.resolved_secrets);
                let safe_val = redact_secrets_in_value(&resolved.value, touched_secrets);
                self.store
                    .kv_set(&workflow.workflow_id, &resolved_key, &safe_val)
                    .map_err(|e| e.to_string())?;
                kv_live.insert(resolved_key, safe_val.clone());
                Ok(OpOutcome::Value(safe_val))
            }
            RunOp::KvDedupe {
                items_expr,
                id_path,
                state_key,
                max_seen,
                output_key,
            } => {
                let mut s = Vec::new();
                let raw_items = extract_path(items_expr, &ctx, &mut s).unwrap_or(Value::Array(vec![]));
                touched_secrets.extend(s);
                let items = raw_items
                    .as_array()
                    .ok_or_else(|| format!("KvDedupe `{items_expr}` did not evaluate to an array"))?;

                let mut seen_list: Vec<String> = self
                    .store
                    .kv_get(&workflow.workflow_id, state_key)
                    .map_err(|e| e.to_string())?
                    .and_then(|v| serde_json::from_value(v).ok())
                    .unwrap_or_default();
                let mut seen_set: HashSet<String> = seen_list.iter().cloned().collect();

                let mut unseen = Vec::new();
                for entry in items {
                    let id_str = navigate_json(entry, id_path)
                        .map(|v| match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        })
                        .unwrap_or_else(|| entry.to_string());
                    if seen_set.insert(id_str.clone()) {
                        seen_list.push(id_str);
                        unseen.push(entry.clone());
                    }
                }
                if seen_list.len() > *max_seen && *max_seen > 0 {
                    let drop_count = seen_list.len() - *max_seen;
                    seen_list.drain(0..drop_count);
                }
                let seen_json = serde_json::to_value(&seen_list).map_err(|e| e.to_string())?;
                self.store
                    .kv_set(&workflow.workflow_id, state_key, &seen_json)
                    .map_err(|e| e.to_string())?;
                kv_live.insert(state_key.clone(), seen_json);

                let out = Value::Array(unseen);
                locals.insert(output_key.clone(), out.clone());
                Ok(OpOutcome::Value(out))
            }
            RunOp::ForEach {
                items_expr,
                body,
                output_key,
            } => {
                let mut s = Vec::new();
                let raw_items = extract_path(items_expr, &ctx, &mut s).unwrap_or(Value::Array(vec![]));
                touched_secrets.extend(s);
                let items = raw_items
                    .as_array()
                    .ok_or_else(|| format!("ForEach `{items_expr}` did not evaluate to an array"))?
                    .clone();
                if items.len() > max_loop_items {
                    return Err(format!(
                        "ForEach exceeded max_loop_items ({} > {})",
                        items.len(),
                        max_loop_items
                    ));
                }

                let mut results = Vec::with_capacity(items.len());
                for elem in &items {
                    let mut iter_val = Value::Null;
                    for sub_op in body {
                        match Box::pin(self.execute_run_op(
                            workflow,
                            state,
                            node_id,
                            sub_op,
                            max_loop_items,
                            locals,
                            kv_live,
                            Some(elem),
                            surface,
                            secret_fn,
                            touched_secrets,
                        ))
                        .await?
                        {
                            OpOutcome::Value(v) => iter_val = v,
                            other => return Ok(other),
                        }
                    }
                    results.push(iter_val);
                }
                let out = Value::Array(results);
                if let Some(key) = output_key {
                    locals.insert(key.clone(), out.clone());
                }
                Ok(OpOutcome::Value(out))
            }
            RunOp::BrowserScript {
                app,
                params,
                route,
                has_http_fallback,
                output_key,
            } => {
                let resolved_route = select_browser_route(
                    *route,
                    surface,
                    *has_http_fallback,
                    self.has_remote_daemon,
                )
                .map_err(|e| e.to_string())?;
                let backend = self.browser_backend.as_ref().ok_or_else(|| {
                    "no WorkflowBrowserBackend configured for BrowserScript".to_string()
                })?;

                let mut resolved_params = BTreeMap::new();
                for (k, v) in params {
                    let (rv, s) = resolve_template(v, &ctx);
                    touched_secrets.extend(s);
                    resolved_params.insert(k.clone(), rv);
                }

                match backend
                    .run_script(&state.run_id, node_id, resolved_route, app, &resolved_params)
                    .await?
                {
                    BrowserRunOutcome::Completed { route, extracted } => {
                        let val = json!({
                            "route": route,
                            "extracted": extracted,
                        });
                        if let Some(key) = output_key {
                            locals.insert(key.clone(), val.clone());
                        }
                        Ok(OpOutcome::Value(val))
                    }
                    BrowserRunOutcome::HumanCheckpointRequired(req) => {
                        Ok(OpOutcome::PauseTakeover(req))
                    }
                }
            }
            RunOp::Sleep { duration_ms } => Ok(OpOutcome::PauseSleep {
                duration_ms: *duration_ms,
            }),
            RunOp::WaitEvent { event_key } => {
                let (resolved_key, s) = resolve_template(event_key, &ctx);
                touched_secrets.extend(s);
                Ok(OpOutcome::PauseEvent {
                    event_key: resolved_key,
                })
            }
        }
    }
}

enum NodeOutcome {
    Completed { output: Value, tokens_used: u64 },
    PauseApproval { reason: String },
    PauseTakeover(TakeoverRequest),
    PauseSleep { duration_ms: u64 },
    PauseEvent { event_key: String },
}

enum OpOutcome {
    Value(Value),
    PauseTakeover(TakeoverRequest),
    PauseSleep { duration_ms: u64 },
    PauseEvent { event_key: String },
}

fn build_report(
    state: WorkflowRunState,
    steps_executed: usize,
    steps_replayed_from_checkpoint: usize,
) -> WorkflowRunReport {
    WorkflowRunReport {
        run_id: state.run_id,
        workflow_id: state.workflow_id,
        status: state.status,
        llm_tokens_used: state.llm_tokens_used,
        steps_executed,
        steps_skipped: state.skipped_nodes.len(),
        steps_replayed_from_checkpoint,
        step_outputs: state.step_outputs,
        pending_takeover: state.pending_takeover,
        pending_approval_reason: state.pending_approval_reason,
        pending_event_key: state.pending_event_key,
        resume_after_ms: state.resume_after_ms,
        error: state.last_error,
        self_heal_proposal: state.self_heal_proposal,
    }
}
