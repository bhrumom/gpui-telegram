# PRD：零 Token 持久化工作流引擎（Plan B：Durable Script + MCP + 跨端浏览器路由）

> **创建日期**：2026-12-05
> **适用基线**：`bhrumom/gpui-telegram`（`fabushi_ui_specs` / `fabushi_harness` / `bot-browser`）
> **状态**：核心引擎、图契约扩展与自动化测试已完成实现

---

## 1. 设计哲学：为什么不照搬 n8n 的几十种固定节点

n8n 的核心价值是**零 LLM Token 的确定性自动化**，但直接复制其“数百种固定节点 + 可视化表达式连线”模型在纯 Rust + GPUI + Agent 架构下会带来三个结构性问题：

1. **节点爆炸与表单维护地狱**：每增加一个连接器或数据算子都需要扩展前端节点类型与配置面板。
2. **静态 DAG 难以表达真实控制流**：分页循环、跨次运行去重（记住上次推到哪条 ID）、长时挂起与断点续跑都与静态 DAG 冲突。
3. **对 AI 编排不友好**：LLM 极易写错大型可视化节点图 JSON，但极其擅长生成结构清晰、可单测的确定性执行块。

## 2. 核心架构（4 原语 + 零 Token 执行面）

将工作流抽象收敛为 **4 个核心原语**（`crates/fabushi_harness/src/workflows/model.rs`）：

| 原语 | Token 消耗 | 职责 |
| :--- | :--- | :--- |
| **`Trigger`** | `0` | 统一事件入口（Schedule/Cron、Webhook、Telegram、GitHub、FileWatch、Manual） |
| **`Run`** | `0` | 确定性微操作块：直调 `ToolExecutor`（122+ 内置与 MCP 工具）、`HttpFetch`、`Transform`、`KvGet`/`KvSet`/`KvDedupe`、`ForEach`、`BrowserScript`、`Sleep`、`WaitEvent` |
| **`AiStep`** | 按需 | 仅在真正需要非结构化抽取或语义总结时显式插入 |
| **`Approval`** | `0` | 持久化人工审批门，挂起落盘等待 Telegram/桌面端确认后从断点续跑 |

### 关键能力闭环

1. **直接复用 MCP 与工具目录（0 Token Tool-Calling）**：`RunOp::ToolCall` 直接调用 `ToolExecutor::execute`，跳过大模型工具选择与参数生成，复用全部内置工具与外部 MCP 连接器。
2. **跨次运行持久化 KV 与断点续跑（`WorkflowStateStore`）**：复用 `FabushiStateDb` 的 WAL SQLite `kv_state`（0600 权限硬化），提供工作流隔离命名空间（`wf:kv:<workflow_id>:*`）用于去重/游标，以及运行级检查点（`wf:run:<run_id>`），进程重启或人工接管恢复时**绝不重复执行已完成步骤**。
3. **凭据零泄漏**：`{{ $secrets.<key> }}` 仅在执行瞬间由 `WorkflowSecretResolver` 注入请求头/参数，持久化输出与错误日志自动脱敏为 `[REDACTED_SECRET]`。
4. **编译期 AI + 运行期 0 Token + 异常时 AI 自愈**：平时严格 `llm_tokens_used == 0`；当确定性 `Run` 节点因目标网页 DOM 变更或接口字段漂移失败且启用 `SelfHealPolicy` 时，唤醒一次 `WorkflowAiDriver::propose_self_heal_patch` 生成受控的 `SelfHealPatchProposal`，**必须经人工审批确认后才应用更新**。

## 3. 跨端（桌面 + 服务端 + 移动端）网页自动化路由

通过 `crates/fabushi_harness/src/workflows/browser_bridge.rs` 将 `bot_browser::script_app::AutomationScriptApp`（`ScriptStep` + `SemanticLocator`）与具体浏览器宿主解耦：

- **`Desktop` / `ServerHeadless`** → `DesktopLocal`（本地 CEF 156 / Chrome CDP）。
- **`MobileForeground`** → `MobileWebView`（端侧 `WKWebView` / Android `WebView` 实现 `WorkflowBrowserBackend`，复用本地网络与登录态，遇验证码直接弹前台）。
- **`MobileBackground`** → 严禁启动本地 WebView（规避 iOS ~30s 后台挂起与 Android Doze）；优先走 `HttpDistilled` 降级，其次自动路由到配对桌面/自托管节点的 `RemoteDesktop`；遇到 `HumanCheckpoint` 时持久化断点并下发 `TakeoverRequest` 供移动端交互式接管，完成后调用 `resume()` 零 Token 续跑。

## 4. 代码落点

- `crates/fabushi_ui_specs/src/contracts/workflows.rs`：扩展 `WorkflowNodeKind::Run`、`WorkflowPortType::Json`、`is_zero_token()`、`WorkflowExecutionTarget`。
- `crates/fabushi_harness/src/engine/dag.rs`：为 `DagTaskStatus` 增加 `Skipped` 与 `skip_task` 级联剪枝能力。
- `crates/fabushi_harness/src/workflows/`：`model.rs`、`expr.rs`、`browser_bridge.rs`、`durable.rs`、`runtime.rs`、`tests.rs`。
