use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use bot_browser::script_app::{AutomationScriptApp, SCRIPT_APP_SCHEMA_VERSION, ScriptStep};
use parking_lot::Mutex;
use serde_json::{Value, json};
use tempfile::tempdir;

use crate::engine::runner::ToolExecutor;
use crate::storage::FabushiStateDb;
use crate::workflows::browser_bridge::{
    BrowserRouteError, BrowserRunOutcome, ExecutionSurface, ResolvedBrowserRoute,
    WorkflowBrowserBackend, select_browser_route,
};
use crate::workflows::model::{
    BrowserExecutionTarget, DurableWorkflow, FlowNode, FlowNodeKind, PredicateExpr, RunOp,
    SelfHealPatchProposal, SelfHealPolicy, TakeoverRequest, WorkflowRunStatus,
};
use crate::workflows::runtime::{
    AiStepOutcome, DurableWorkflowEngine, WorkflowAiDriver, WorkflowHttpClient,
    WorkflowSecretResolver,
};

struct RecordingToolExecutor {
    calls: Mutex<Vec<(String, Value)>>,
    fail_on_tool: Option<String>,
}

impl RecordingToolExecutor {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_on_tool: None,
        }
    }

    fn failing(tool: &str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            fail_on_tool: Some(tool.to_string()),
        }
    }
}

#[async_trait]
impl ToolExecutor for RecordingToolExecutor {
    async fn execute(
        &self,
        _session_id: &str,
        tool_name: &str,
        args: Value,
    ) -> Result<Value, String> {
        self.calls.lock().push((tool_name.to_string(), args.clone()));
        if self.fail_on_tool.as_deref() == Some(tool_name) {
            return Err(format!("simulated selector drift in `{tool_name}`"));
        }
        Ok(json!({ "ok": true, "tool": tool_name, "echo": args }))
    }
}

struct MockHttpClient {
    payload: Value,
    seen_headers: Mutex<Vec<BTreeMap<String, String>>>,
    call_count: AtomicUsize,
}

impl MockHttpClient {
    fn new(payload: Value) -> Self {
        Self {
            payload,
            seen_headers: Mutex::new(Vec::new()),
            call_count: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl WorkflowHttpClient for MockHttpClient {
    async fn fetch(
        &self,
        _method: &str,
        _url: &str,
        headers: &BTreeMap<String, String>,
        _body: Option<&Value>,
    ) -> Result<Value, String> {
        self.call_count.fetch_add(1, Ordering::SeqCst);
        self.seen_headers.lock().push(headers.clone());
        Ok(self.payload.clone())
    }
}

struct MapSecrets(BTreeMap<String, String>);

impl WorkflowSecretResolver for MapSecrets {
    fn get_secret(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

struct MockBrowserBackend {
    routes_used: Mutex<Vec<ResolvedBrowserRoute>>,
    trigger_takeover: bool,
}

#[async_trait]
impl WorkflowBrowserBackend for MockBrowserBackend {
    async fn run_script(
        &self,
        run_id: &str,
        node_id: &str,
        route: ResolvedBrowserRoute,
        _app: &AutomationScriptApp,
        _params: &BTreeMap<String, String>,
    ) -> Result<BrowserRunOutcome, String> {
        self.routes_used.lock().push(route);
        if self.trigger_takeover {
            return Ok(BrowserRunOutcome::HumanCheckpointRequired(TakeoverRequest {
                run_id: run_id.to_string(),
                node_id: node_id.to_string(),
                reason: "CAPTCHA verification required".to_string(),
                page_url: Some("https://example.com/login".to_string()),
                remote_stream_hint: Some("fabushi-remote://session/tab-1".to_string()),
            }));
        }
        Ok(BrowserRunOutcome::Completed {
            route,
            extracted: json!({ "price": "199.00" }),
        })
    }
}

struct MockAiDriver;

#[async_trait]
impl WorkflowAiDriver for MockAiDriver {
    async fn run_ai_step(
        &self,
        prompt: &str,
        _model: Option<&str>,
        _max_tokens: Option<u32>,
    ) -> Result<AiStepOutcome, String> {
        Ok(AiStepOutcome {
            output: json!({ "summary": format!("AI:{prompt}") }),
            tokens_used: 120,
        })
    }

    async fn propose_self_heal_patch(
        &self,
        workflow: &DurableWorkflow,
        failed_node: &FlowNode,
        error_summary: &str,
    ) -> Result<SelfHealPatchProposal, String> {
        let mut patched = failed_node.clone();
        patched.kind = FlowNodeKind::Run {
            ops: vec![RunOp::Transform {
                value: json!({ "healed": true }),
                output_key: Some("healed_output".to_string()),
            }],
            max_loop_items: 64,
        };
        Ok(SelfHealPatchProposal {
            proposal_id: "heal_001".to_string(),
            workflow_id: workflow.workflow_id.clone(),
            failed_node_id: failed_node.id.clone(),
            error_summary: error_summary.to_string(),
            rationale: "Replaced drifted selector with stable fallback".to_string(),
            patched_node: patched,
            requires_approval: true,
            llm_tokens_used: 350,
        })
    }
}

fn sample_browser_app() -> AutomationScriptApp {
    AutomationScriptApp {
        schema_version: SCRIPT_APP_SCHEMA_VERSION,
        app_id: "app_price_check".to_string(),
        slug: "price-check".to_string(),
        name: "Price Check".to_string(),
        version: "1.0.0".to_string(),
        description: "Check product price deterministically".to_string(),
        category: "monitoring".to_string(),
        target_domains: vec!["example.com".to_string()],
        parameters: vec![],
        steps: vec![ScriptStep::Navigate {
            url_template: "https://example.com/item".to_string(),
        }],
        required_capabilities: vec![],
        author_id: None,
        source_trace_summary: None,
    }
}

#[tokio::test]
async fn zero_token_http_dedupe_foreach_mcp_and_cross_run_deduplication() {
    let dir = tempdir().expect("tempdir");
    let db = Arc::new(FabushiStateDb::open(dir.path().join("state.db")).expect("open db"));
    let tools = Arc::new(RecordingToolExecutor::new());
    let http = Arc::new(MockHttpClient::new(json!({
        "items": [
            { "id": "pr-1", "title": "Add Plan B" },
            { "id": "pr-2", "title": "Add Mobile Bridge" }
        ]
    })));
    let mut secret_map = BTreeMap::new();
    secret_map.insert("gh_token".to_string(), "ghp_SUPER_SECRET_12345".to_string());
    let secrets = Arc::new(MapSecrets(secret_map));

    let engine = DurableWorkflowEngine::new(db)
        .with_tool_executor(tools.clone())
        .with_http_client(http.clone())
        .with_secret_resolver(secrets);

    let workflow = DurableWorkflow {
        workflow_id: "wf_github_watch".to_string(),
        name: "GitHub PR Watch".to_string(),
        version: 1,
        description: "Fetch PRs, dedupe via SQLite KV, notify Telegram at 0 tokens".to_string(),
        self_heal: SelfHealPolicy::default(),
        nodes: vec![
            FlowNode {
                id: "trigger".to_string(),
                title: "Cron Trigger".to_string(),
                kind: FlowNodeKind::Trigger {
                    source: "schedule".to_string(),
                },
                when: None,
            },
            FlowNode {
                id: "fetch_and_dedupe".to_string(),
                title: "Fetch + KV Dedupe".to_string(),
                kind: FlowNodeKind::Run {
                    max_loop_items: 64,
                    ops: vec![
                        RunOp::HttpFetch {
                            method: "GET".to_string(),
                            url: "https://api.github.com/repos/bhrumom/gpui-telegram/pulls"
                                .to_string(),
                            headers: BTreeMap::from([(
                                "Authorization".to_string(),
                                "Bearer {{ $secrets.gh_token }}".to_string(),
                            )]),
                            body: None,
                            output_key: Some("resp".to_string()),
                        },
                        RunOp::KvDedupe {
                            items_expr: "$locals.resp.items".to_string(),
                            id_path: "id".to_string(),
                            state_key: "seen_pr_ids".to_string(),
                            max_seen: 100,
                            output_key: "new_items".to_string(),
                        },
                        RunOp::Transform {
                            value: json!({
                                "auth_echo_test": "token={{ $secrets.gh_token }}"
                            }),
                            output_key: Some("debug_redaction".to_string()),
                        },
                    ],
                },
                when: None,
            },
            FlowNode {
                id: "notify".to_string(),
                title: "Notify Telegram via MCP".to_string(),
                kind: FlowNodeKind::Run {
                    max_loop_items: 64,
                    ops: vec![RunOp::ForEach {
                        items_expr: "$steps.fetch_and_dedupe.new_items".to_string(),
                        output_key: Some("sent".to_string()),
                        body: vec![RunOp::ToolCall {
                            tool_name: "telegram.send_message".to_string(),
                            args: json!({
                                "text": "New PR {{ $item.id }}: {{ $item.title }}"
                            }),
                            output_key: None,
                        }],
                    }],
                },
                when: Some(PredicateExpr::NonEmpty {
                    value: json!("{{ $steps.fetch_and_dedupe.new_items }}"),
                }),
            },
        ],
    };

    // Run #1: both PRs are new -> 2 Telegram MCP calls, strictly 0 LLM tokens.
    let r1 = engine
        .run(&workflow, json!({ "tick": 1 }), ExecutionSurface::Desktop)
        .await
        .expect("run 1");
    assert_eq!(r1.status, WorkflowRunStatus::Completed);
    assert_eq!(r1.llm_tokens_used, 0);
    assert_eq!(r1.steps_skipped, 0);
    assert_eq!(tools.calls.lock().len(), 2);

    // Verify secret was injected into HTTP header...
    assert_eq!(
        http.seen_headers.lock()[0].get("Authorization").map(String::as_str),
        Some("Bearer ghp_SUPER_SECRET_12345")
    );
    // ...and strictly redacted from persisted step outputs!
    let debug_str = r1.step_outputs["fetch_and_dedupe"]["debug_redaction"]["auth_echo_test"]
        .as_str()
        .unwrap();
    assert!(!debug_str.contains("ghp_SUPER_SECRET_12345"));
    assert!(debug_str.contains("[REDACTED_SECRET]"));

    // Run #2: same items -> KvDedupe returns empty -> notify node is Skipped -> 0 new MCP calls!
    let r2 = engine
        .run(&workflow, json!({ "tick": 2 }), ExecutionSurface::Desktop)
        .await
        .expect("run 2");
    assert_eq!(r2.status, WorkflowRunStatus::Completed);
    assert_eq!(r2.llm_tokens_used, 0);
    assert_eq!(r2.steps_skipped, 1);
    assert_eq!(tools.calls.lock().len(), 2);
}

#[tokio::test]
async fn mobile_browser_routing_and_durable_human_checkpoint_takeover_resume() {
    // 1. Verify route selection invariants for MobileBackground vs MobileForeground.
    assert_eq!(
        select_browser_route(
            BrowserExecutionTarget::Auto,
            ExecutionSurface::MobileForeground,
            false,
            false
        ),
        Ok(ResolvedBrowserRoute::MobileWebView)
    );
    assert_eq!(
        select_browser_route(
            BrowserExecutionTarget::Auto,
            ExecutionSurface::MobileBackground,
            false,
            true
        ),
        Ok(ResolvedBrowserRoute::RemoteDesktop)
    );
    assert_eq!(
        select_browser_route(
            BrowserExecutionTarget::Auto,
            ExecutionSurface::MobileBackground,
            true,
            true
        ),
        Ok(ResolvedBrowserRoute::HttpDistilled)
    );
    assert_eq!(
        select_browser_route(
            BrowserExecutionTarget::Auto,
            ExecutionSurface::MobileBackground,
            false,
            false
        ),
        Err(BrowserRouteError::MobileBackgroundRequiresRemoteOrHttp)
    );

    // 2. Durable pause on HumanCheckpoint + resume without re-executing step 1!
    let dir = tempdir().expect("tempdir");
    let db = Arc::new(FabushiStateDb::open(dir.path().join("state.db")).expect("open db"));
    let http = Arc::new(MockHttpClient::new(json!({ "ready": true })));
    let tools = Arc::new(RecordingToolExecutor::new());
    let browser = Arc::new(MockBrowserBackend {
        routes_used: Mutex::new(Vec::new()),
        trigger_takeover: true,
    });

    let engine = DurableWorkflowEngine::new(db)
        .with_http_client(http.clone())
        .with_tool_executor(tools.clone())
        .with_browser_backend(browser.clone())
        .with_remote_daemon_available(true);

    let workflow = DurableWorkflow {
        workflow_id: "wf_mobile_web".to_string(),
        name: "Mobile Web Automation".to_string(),
        version: 1,
        description: "Runs remotely in mobile background, pauses on CAPTCHA for mobile takeover"
            .to_string(),
        self_heal: SelfHealPolicy::default(),
        nodes: vec![
            FlowNode {
                id: "preflight".to_string(),
                title: "Preflight HTTP".to_string(),
                kind: FlowNodeKind::Run {
                    max_loop_items: 16,
                    ops: vec![RunOp::HttpFetch {
                        method: "GET".to_string(),
                        url: "https://example.com/health".to_string(),
                        headers: BTreeMap::new(),
                        body: None,
                        output_key: Some("health".to_string()),
                    }],
                },
                when: None,
            },
            FlowNode {
                id: "web_step".to_string(),
                title: "Browser Checkout Check".to_string(),
                kind: FlowNodeKind::Run {
                    max_loop_items: 16,
                    ops: vec![RunOp::BrowserScript {
                        app: sample_browser_app(),
                        params: BTreeMap::new(),
                        route: BrowserExecutionTarget::Auto,
                        has_http_fallback: false,
                        output_key: Some("web".to_string()),
                    }],
                },
                when: None,
            },
            FlowNode {
                id: "finish".to_string(),
                title: "Push Result".to_string(),
                kind: FlowNodeKind::Run {
                    max_loop_items: 16,
                    ops: vec![RunOp::ToolCall {
                        tool_name: "telegram.send_message".to_string(),
                        args: json!({ "status": "{{ $steps.web_step.captcha_solved }}" }),
                        output_key: None,
                    }],
                },
                when: None,
            },
        ],
    };

    let paused = engine
        .run(&workflow, json!({}), ExecutionSurface::MobileBackground)
        .await
        .expect("run until takeover");
    assert_eq!(paused.status, WorkflowRunStatus::PausedForTakeover);
    assert_eq!(paused.llm_tokens_used, 0);
    assert_eq!(http.call_count.load(Ordering::SeqCst), 1);
    assert_eq!(*browser.routes_used.lock(), vec![ResolvedBrowserRoute::RemoteDesktop]);
    assert!(paused.pending_takeover.is_some());

    // User completes CAPTCHA on mobile -> resume run -> preflight is NOT re-executed!
    let resumed = engine
        .resume(
            &workflow,
            &paused.run_id,
            json!({ "captcha_solved": true }),
            ExecutionSurface::MobileBackground,
        )
        .await
        .expect("resume run");
    assert_eq!(resumed.status, WorkflowRunStatus::Completed);
    assert_eq!(resumed.llm_tokens_used, 0);
    assert_eq!(resumed.steps_replayed_from_checkpoint, 1);
    assert_eq!(http.call_count.load(Ordering::SeqCst), 1);
    assert_eq!(tools.calls.lock().len(), 1);
}

#[tokio::test]
async fn zero_token_first_ai_on_failure_produces_gated_self_heal_proposal() {
    let dir = tempdir().expect("tempdir");
    let db = Arc::new(FabushiStateDb::open(dir.path().join("state.db")).expect("open db"));
    let failing_tools = Arc::new(RecordingToolExecutor::failing("scrape.dom"));
    let ai = Arc::new(MockAiDriver);

    let engine = DurableWorkflowEngine::new(db)
        .with_tool_executor(failing_tools)
        .with_ai_driver(ai);

    let mut workflow = DurableWorkflow {
        workflow_id: "wf_self_heal".to_string(),
        name: "Self-Healing Scraper".to_string(),
        version: 1,
        description: "0 tokens normally; AI proposes gated patch on failure".to_string(),
        self_heal: SelfHealPolicy {
            enabled: true,
            require_approval: true,
            max_attempts: 2,
        },
        nodes: vec![FlowNode {
            id: "scrape".to_string(),
            title: "Scrape".to_string(),
            kind: FlowNodeKind::Run {
                max_loop_items: 16,
                ops: vec![RunOp::ToolCall {
                    tool_name: "scrape.dom".to_string(),
                    args: json!({ "selector": "#old-price" }),
                    output_key: None,
                }],
            },
            when: None,
        }],
    };

    let failed = engine
        .run(&workflow, json!({}), ExecutionSurface::Desktop)
        .await
        .expect("run failure with self-heal");
    assert_eq!(failed.status, WorkflowRunStatus::Failed);
    let proposal = failed
        .self_heal_proposal
        .expect("AI self-heal proposal must be attached");
    assert!(proposal.requires_approval);
    assert_eq!(proposal.failed_node_id, "scrape");
    assert_eq!(failed.llm_tokens_used, 350);

    // User approves patch -> apply patched node -> re-run succeeds at strictly 0 tokens!
    workflow.nodes[0] = proposal.patched_node;
    let healed = engine
        .run(&workflow, json!({}), ExecutionSurface::Desktop)
        .await
        .expect("re-run healed workflow");
    assert_eq!(healed.status, WorkflowRunStatus::Completed);
    assert_eq!(healed.llm_tokens_used, 0);
    assert_eq!(healed.step_outputs["scrape"]["healed_output"]["healed"], json!(true));
}
