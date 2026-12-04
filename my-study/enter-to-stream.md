# Enter → 逐行输出：最简链路

> 范围：交互 TUI（`rpi` 直接启动）里一次普通 prompt、一次 assistant 回复。
> 行号以当前工作区为准且会漂移，**按方法名搜**。
> 路径省略 `crates/`。全程不展开：session 分页、compaction、扩展、远程模式、mini/daemon。

---

## 0. 五个执行体

先记住这张表，后面全是顺序问题。

| # | 执行体 | 类型 | 创建位置 | 职责 |
|---|---|---|---|---|
| 1 | key thread | `tokio::task::spawn_blocking` | `rpi-cli/src/interactive_tui.rs:2047` | 阻塞读 crossterm 事件，分发按键 |
| 2 | main task | `tokio::spawn`（TUI 主循环） | `rpi-cli/src/interactive_tui.rs:799` | 收 `TuiMessage`，驱动整次 run |
| 3 | drain task | `tokio::spawn` | `rpi-cli/src/interactive_tui.rs:1866` | 消费 `AgentEvent` 广播，改 UI 状态 |
| 4 | producer task | `tokio::spawn`（provider 内部） | `rpi-ai/src/providers/anthropic/mod.rs:283` | 发 HTTP，解析 SSE，推事件 |
| 5 | render thread | `std::thread`，名 `rpi-tui-render` | `rpi-tui/src/tui_alt_screen.rs:430` | condvar 等待 + ≤16ms 一帧 |

**要害**：从 Enter 到 run 结束是**一条 await 链，中间不 spawn**。

```
key thread ──mpsc──> main task ══await══> harness ══await══> agent_loop ══await══> provider
                                                                     │
                                                          tokio::spawn│(HTTP/SSE)
                                                                     ▼
                                                              producer task
                                                                     │ mpsc(64)
main task <──────────────────────────────────────── next().await ────┘
   │ emit AgentEvent
   ▼
broadcast(256) ──> drain task ──> TuiState ──request_render──> render thread
```

所以：主循环在整轮里被占住，界面还能继续动，全靠 3 号和 5 号。

---

## 1. key thread：Enter 变成一段文本

带超时的阻塞读键（`interactive_tui.rs:2101-2118`）：

```rust
// 不是裸 event::read()：先 poll 50ms，shutdown 才停得下来
match terminal_for_key.read(idle) {
    Ok(Some(TerminalInput::Event(event))) => event,
    ...
}
```

分发到编辑器（`interactive_tui.rs:3349`）：

```rust
// rpi-tui/src/editor.rs:1600
pub fn handle_key(&self, key: crossterm::event::KeyEvent) -> bool

// 匹配分支 (editor.rs:1657)
(KeyModifiers::NONE, KeyCode::Enter) => { self.submit(); }
```

```rust
// rpi-tui/src/editor.rs:1566
fn submit(&self)
```

它做三件事：取展开后的文本（折叠的 `[paste #id]` 要还原）→ 写输入历史 → 调回调。

**业务意义**：Editor 只懂文本和光标，不认识 agent。它是整个链路的「终端像素」边界。

---

## 2. key thread：文本变成一条 UI 消息

回调签名（`editor.rs:859`）：

```rust
pub fn on_submit(&self, callback: Arc<dyn Fn(&str) + Send + Sync>)
```

回调体在 `interactive_tui.rs:1725-1830`，做四件事：

1. 分流：`/command`、`!bash`、**运行中**（`lane.steer`）、空闲（正常 prompt）。
2. **先画用户气泡**：`add_user_message(...)` + `tui.request_render(false)`。
3. 记历史：`push_history(...)`。
4. 投递：

```rust
// interactive_tui.rs:1819
ctx.tx.send(TuiMessage::UserInput(text.to_string(), images))
```

`TuiMessage` 是 `mpsc::unbounded_channel`（`interactive_tui.rs:1162`），跨线程、不阻塞按键。

**业务意义**：*先显示，后执行*。用户看到气泡时，模型还没被调用。
**线程切换**：`send` 是唯一的交接点；回调本身仍在 key thread 上跑。

---

## 3. main task：取出消息，开始一次 run

```rust
// interactive_tui.rs:3467
Some(TuiMessage::UserInput(prompt, prompt_images)) => { /* ... */ run_prompt_streaming(..).await }
```

```rust
// rpi-cli/src/interactive_tui/run.rs:147
pub(super) async fn run_prompt_streaming(
    lane: &Arc<dyn AgentLane>,
    prompt: &str,
    resume: bool,
    tui: &Arc<TuiAltScreen>,
    state: &Arc<TuiState>,
    streaming: bool,
    images: Vec<rpi_ai::types::ImageContent>,
)
```

关键只有一句（`run.rs:174`）：

```rust
lane.prompt_text(prompt, images).await
```

**线程切换**：key thread → main task。`await` 会把 worker 线程让出去，但**这个 task 本身在整轮 run 结束前不会向下走**。

---

## 4. main task：Harness 把「一轮」变成可执行的 loop

### 4.1 三层薄壳

```rust
// rpi-harness/src/agent_harness.rs:453（trait）
async fn prompt_text(&self, text: &str, images: Vec<rpi_ai::types::ImageContent>)
    -> HarnessResult<RunResult>;

// :6691 LaneHandle 实现 —— 纯转发
self.runner().prompt_text(text, images).await

// :6131 AgentHarness 实现 —— 拼消息
UserContent::Text / Blocks  →  UserMessage::new(content, now_ms())
    →  AgentMessage::User
    →  self.run_core(vec![message]).await
```

```rust
// :4857
async fn run_core(&self, prompts: Vec<AgentMessage>) -> HarnessResult<RunResult>
```

`run_core` 只做准入 + 图片归一化，然后：

```rust
// :4907
async fn run_core_with_admission(
    &self,
    prompts: Vec<AgentMessage>,
    from_assistant: bool,
    admission: (String, CancellationToken, Arc<tokio::sync::Notify>),
    resume: Option<PendingResume>,
) -> HarnessResult<RunResult>
```

`run_core` 里的 `acquire_run`（`:4862`，实现 `:3268`）会**串行化**同一 harness 的 run —— 这就是 §2 里「运行中再回车只能 steer」的底层原因。

### 4.2 真正的准备（`run_admitted_inner`，`:4922`）

按顺序：

1. `RunStart` + **先把用户消息持久化**（落盘成功才继续）。
2. 恢复被中断的 operation、消费 `nextRun` 队列、读 session branch。
3. 判断是否触发 compaction。
4. 组上下文（`:5241`）：

```rust
let mut agent_context = AgentContext { system_prompt, messages: ctx.messages, tools };
```

5. 建 StreamFn（`:5255` → `:4174`）：

```rust
fn build_stream_fn(
    models: Vec<Arc<dyn AiProvider>>,
    provider_hooks: Option<Arc<dyn rpi_ai::ProviderHooks>>,
    stream_options: AgentHarnessStreamOptions,
) -> HarnessResult<AsyncStreamFn>
```

6. 包 emitter，**三层**（`:5560-5600`），emit 顺序由外到内：

```text
SettlingEmitter  →  FrameRecordingEmitter  →  BroadcastEmitter
   结算/中止语义        每帧追加进 session        发给 TUI
```

7. 调 loop（`:5611`）：

```rust
run_agent_loop_with_stream(
    Vec::new(),              // ← 空的 prompts，见下
    attempt_context,
    config.clone(),
    Arc::clone(&emitter),
    Arc::clone(&stream_fn).into(),
).await
```

**为什么是空 Vec**：prompt 已经在第 1 步持久化、也已经出现在 `agent_context.messages` 里。再传一次，模型会看到两遍。
这不是清理代码，是**单一来源**原则。

---

## 5. main task：Agent Loop

```rust
// rpi-agent/src/agent_loop.rs:95
pub async fn run_agent_loop_with_stream(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: StreamSource,
) -> Result<NewMessages, AgentError>
```

开工先广播 `AgentStart` + `TurnStart`（`:107-108`）——界面在**第一个 token 之前**就该显示 "Working"。

```rust
// :261
async fn run_loop(
    current_context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
    stream_fn: &StreamSource,
    pending_assistant: Option<AssistantMessage>,
) -> Result<LoopOutcome, AgentError>
```

双层循环：
- 内层 `while has_more_tool_calls || !pending_messages.is_empty()`：一次模型请求 + 一批工具。
- 外层：模型本来要停了，但 follow-up 队列里还有消息。

请求模型：

```rust
// :691
async fn stream_assistant_response(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    provider_cache: &mut ProviderMessageCache,
    emit: &Arc<dyn AgentEmitter>,
    stream_fn: &StreamSource,
) -> Result<AssistantMessage, AgentError>
```

它做四件事，顺序不能换：

1. `AgentMessage[]` →（`transform_context`，可选）→ `convert_to_llm` → `Message[]`。
   **这是全仓最重要的类型边界**：`AgentMessage` 是"你的会话"，`Message` 是"发给厂商的形状"。
2. 组 `rpi_ai::types::Context { system_prompt, messages, tools }`。
3. 解析 API key、合 `SimpleStreamOptions`。
4. 开流（`:768`）：

```rust
let mut response = stream_fn.open(&config.model, &llm_context, &opts).await;
```

---

## 6. producer task：Provider 真正发请求

```rust
// rpi-agent/src/stream_fn.rs:72
pub async fn open(&self, model: &Model, context: &Context, options: &SimpleStreamOptions)
    -> AssistantMessageEventStream
```

`StreamSource` 有两种形态，harness 走 `Async`：`tokio::select!` 先看 `options.signal`，已取消就直接伪造一个 `Aborted` 终止流，**不启动任何外部工作**。

闭包落到 provider（`agent_harness.rs:4228`）：

```rust
// rpi-ai/src/provider.rs:316（trait）
async fn stream_simple(&self, model: &Model, ctx: &Context, opts: &SimpleStreamOptions)
    -> AssistantMessageEventStream;
```

Anthropic 实现（`anthropic/mod.rs:261`）**先建流、再 spawn**：

```rust
let (mut prod, stream) =
    create_assistant_message_event_stream_with_cancellation(&opts.signal);
tokio::spawn(async move { run_anthropic_stream(&mut prod, ...).await; });
stream            // ← 立刻返回消费端
```

**业务意义**：`stream_simple` 是同步返回的，HTTP 在后台。loop 手里只有一个 `next()`，不需要知道是 HTTP、SSE 还是内存脚本。
**线程切换**：第 1 次真正的并发分叉。producer 用另一个 worker 线程跑 reqwest。

生产者内部：

```text
reqwest POST
  → response.bytes_stream()                     （sse.rs:138）
  → SseEventStream::next_event()  -> Option<ServerSentEvent>
  → mapper: message_start / content_block_delta / message_stop
  → prod.push(AssistantMessageEvent)            （event_stream.rs:186）
```

通道容量与终止语义（`event_stream.rs:15,273`）：

- 普通事件 `mpsc::channel(64)` + 字节预算（背压在这里）。
- 终止事件走 `oneshot`，**不排队、不丢**；`result()` 另有一个 `oneshot`。
- 消费端 drop ⇒ 取消传播，生产者停。

**delta 不是逐 token 上来的**（`providers/anthropic/mapper.rs:111`）：

```rust
pending.len() >= DELTA_FLUSH_BYTES || self.last_flush.elapsed() >= DELTA_FLUSH_INTERVAL
//            64 字节                    或            40ms
```

块边界（`content_block_stop` / `message_stop` / 切通道）强制 flush，所以只会让观感更平滑，不会改内容、不会乱序。注释里给了实测：8000 个 1 字节 delta 不合并约 105ms，且随消息长度超线性。

---

## 7. main task：事件折成 AgentEvent

回到 `stream_assistant_response` 的消费循环（`:810-890`）：

| `AssistantMessageEvent` | 动作 |
|---|---|
| `Start { partial }` | 把 partial 压进 `context.messages`，发 `AgentEvent::MessageStart` |
| `TextStart/Delta/End`、`Thinking*`、`ToolCall*` | 发 `AgentEvent::MessageUpdate { message: Arc<cloned partial>, .. }`（`:837`） |
| `Done` / `Error` | `response.result().await` 拿最终消息，替换 partial，发 `MessageEnd`（`:850`） |

注意注释里那句：`MessageUpdate` 用的是 `Arc::clone(partial)`，不是深拷贝 —— 每个 delta 一次，拷整个消息会让长回答变成 O(n²)。

`emit` 的签名（`rpi-agent/src/events.rs:159`）：

```rust
fn emit(&self, event: AgentEvent) -> futures::future::BoxFuture<'static, ()>;
```

`BroadcastEmitter` 的实现就是 `let _ = tx.send(event);`——**不等消费者**。广播容量 256（`rpi-cli/src/session.rs:1403`）。满了收端会 `Lagged`，drain task 记一个 `events_lagged` 标志，在 `AgentEnd` 时用持久化日志重建 footer 计数（`interactive_tui/events.rs:157`）。

---

## 8. drain task → render thread：逐行反馈

```rust
// rpi-cli/src/interactive_tui/events.rs:149
pub(super) async fn drain_agent_events(
    mut rx: broadcast::Receiver<AgentEvent>,
    tui: Arc<TuiAltScreen>,
    state: Arc<TuiState>,
    lane: Arc<dyn AgentLane>,
)

// :171
pub(super) async fn handle_agent_event(
    event: AgentEvent,
    tui: &Arc<TuiAltScreen>,
    state: &Arc<TuiState>,
    lane: &Arc<dyn AgentLane>,
)
```

`MessageUpdate` 分支（`:345`）：

```rust
state.transcript_view().apply(
    &UiEvent::AssistantUpdate { blocks, tool_calls },
    tui.width(),
);
*state.last_assistant_text.lock().unwrap() = text;
tui.request_render(false);
```

`AssistantUpdate` 是**幂等快照合并**，不是增量拼接（`transcript_view.rs:232`）：

```rust
self.ensure_assistant();
self.sync_tool_calls(tool_calls);
comp.update_blocks(blocks);
```

所以丢一个中间事件不会花屏——下一个快照自动对齐。这也是它敢用「不等待的广播」的原因。

渲染：

```rust
// rpi-tui/src/tui_alt_screen.rs:1840
fn request_render(&self, force: bool)   // false ⇒ park_render → condvar notify

// :445
fn run_render_scheduler(self: Arc<Self>)  // MIN_RENDER_INTERVAL_MS = 16
```

**「逐行」的真相是三级合并**：

| 级 | 位置 | 粒度 |
|---|---|---|
| 1 | provider mapper | 64 字节 / 40ms |
| 2 | broadcast | 不合并，但异步、容量 256 |
| 3 | render scheduler | 一帧 ≤16ms |

净效果：界面刷新率与 token 速率**解耦**。模型狂吐不会把终端打爆（没有这层，长输出会占满终端的 GPU 合成器），模型慢吐也不会卡住 6 秒（40ms 的定时兜底）。

---

## 9. 一轮怎么结束

`run_loop` 里按 `stop_reason` 分流：

- `Error` / `Aborted` → `TurnEnd` + `AgentEnd` 直接返回（`:342-351`）。
- 有 tool_call 且 `stop_reason != Length` → 执行工具，结果回填，内层再转一圈。
- 没有 tool_call → `TurnEnd` + `AgentEnd`（`:408-446`）→ 返回 `NewMessages`。

回到 harness：`persist_new_messages` 落盘 → 返回 `RunResult`。
回到 `run_prompt_streaming`（`run.rs:200+`）收尾：

1. `reconcile_streamed_assistant_completion(...)`：用**权威结果**校正 UI 尾块（广播可能还没送到）。
2. `state.set_status(RunStatus::Idle)`。
3. `lane.drain_session().await`：退出前把这次 run 的写入刷到磁盘（强退会跳过整个 shutdown 流程，窗口就限在这一轮）。

---

## 10. 工具分支（最短版）

```rust
// agent_loop.rs:1025
async fn execute_tool_calls(
    current_context: &AgentContext,
    assistant_message: &AssistantMessage,
    tool_calls: &[ToolCall],
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
) -> Result<ExecutedToolBatch, AgentError>
```

分流规则：配置 `Sequential`，**或批里任何一个工具 `execution_mode() == Sequential`** → 整批串行；否则并行。

```rust
// rpi-agent/src/agent_tool.rs:59
async fn execute(
    &self,
    tool_call_id: &str,
    params: serde_json::Value,
    signal: CancellationToken,
    on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
) -> Result<AgentToolResult, AgentError>;
```

两条不变量（后面精读时用得上）：

- **并行执行、顺序回填**：结果按 content index 落位，完成顺序不影响 `ToolResultMessage` 的顺序。
- `stop_reason == Length` → `fail_tool_calls_from_truncated_message`（`:975`）：**一个工具都不执行**，全部记为失败。半个 `write` 比没有 `write` 危险。

---

## 11. 阅读锚点：12 个函数，按这个顺序读

| # | 位置 | 方法 |
|---|---|---|
| 1 | `rpi-tui/src/editor.rs:1600` | `Editor::handle_key` |
| 2 | `rpi-tui/src/editor.rs:1566` | `Editor::submit` |
| 3 | `rpi-cli/src/interactive_tui.rs:1740+` | `on_submit` 回调体 |
| 4 | `rpi-cli/src/interactive_tui/run.rs:147` | `run_prompt_streaming` |
| 5 | `rpi-harness/src/agent_harness.rs:6131` | `AgentHarness::prompt_text` |
| 6 | `:4857` / `:4922` | `run_core` / `run_admitted_inner` |
| 7 | `:4174` | `build_stream_fn` |
| 8 | `rpi-agent/src/agent_loop.rs:261` | `run_loop` |
| 9 | `rpi-agent/src/agent_loop.rs:691` | `stream_assistant_response` |
| 10 | `rpi-ai/src/providers/anthropic/mod.rs:261` | `stream_simple` |
| 11 | `rpi-cli/src/interactive_tui/events.rs:149` | `drain_agent_events` |
| 12 | `rpi-tui/src/tui_alt_screen.rs:445` | `run_render_scheduler` |

`run_admitted_inner` 只管两件事：**取准入、把 run 需要的四样东西（context / config / stream_fn / emitter）凑齐**。中间那些 recovery / compaction / queue 分支第一遍全跳过。

---

## 12. 四个设计要害

1. **prompt 传空 Vec** —— prompt 在进 loop 前就已持久化并进入 `messages`。持久化和"模型看到什么"共用一份事实，不靠调用方记性。
2. **emitter 三层** —— 广播（UI）、逐帧落盘（崩溃可恢复）、结算（中止语义）互不干扰。加一层不改别人。
3. **快照 + 合批** —— `MessageUpdate` 携带完整 partial，消费端幂等合并；所以允许丢事件、允许异步、允许合并 delta。增量协议在这三条上全都做不到。
4. **主循环敢 await 整轮** —— 因为 UI 正确性不依赖主循环转圈：drain task 改状态，render thread 画帧，主循环只负责「一次 run 的生命周期」。

---

## 13. 交接点与同步原语（精确计数）

先分开三个词，否则数不清：

- **OS 线程**：key thread（blocking pool）、worker 线程池（main / drain / producer 共用）、render thread（独立 `std::thread`）。
- **tokio task**：可在 worker 之间迁移，所以「task 切换」≠「线程切换」。
- **原语**：通道 / condvar / 原子，一次交接只对应一个原语。

### 13.1 一次最简 turn 的 5 个交接点

| # | 方向 | 原语 | 载荷 | 位置 |
|---|---|---|---|---|
| 1 | key thread → main task | `mpsc::unbounded_channel<TuiMessage>` | `UserInput(String, Vec<Image>)` | `interactive_tui.rs:1819` / `:3467` |
| 2 | main task → producer task | `tokio::spawn`（**不是通道**，是建任务） | 参数已 owned；返回消费端 stream | `anthropic/mod.rs:283` |
| 3 | producer task → main task | `mpsc::channel(64)` + `oneshot` 终止 + `oneshot` 结果 | `AssistantMessageEvent` | `event_stream.rs:273` |
| 4 | main task → drain task | `tokio::sync::broadcast(256)` | `AgentEvent` | `events.rs:159`（emit） |
| 5 | drain task → render thread | `Mutex<Option<bool>>` + `Condvar::notify` | 只有「欠一帧」标志，不带数据 | `tui_alt_screen.rs:1840` / `:445` |

**#2 与 #3 是同一件事的两端**：`stream_simple` 先建流、再 spawn，然后把消费端立刻返回。按「spawn 交接」算 1 次，按「数据跨执行体」算 2 次。上表按后者。

### 13.2 每个原语为什么是它

| 原语 | 阻塞生产端？ | 会丢吗 | 选择的理由 |
|---|---|---|---|
| unbounded mpsc | 不 | 不丢 | 按键绝不能卡；代价是内存无界 |
| `mpsc(64)` + 字节预算 | **会**（`push().await`） | 不丢 | 模型吐太快时，把背压一路传回 HTTP 读端 |
| `broadcast(256)` | 不 | **会**（`Lagged`） | UI 是快照消费，丢中间态自愈；慢 UI 不许拖慢 agent |
| Mutex + Condvar | 不 | 合并 | 一帧只保留最后一次请求，天然去重 |

### 13.3 容易误数成「切换」的四处

1. **工具并行执行**：`execute_tool_calls_parallel` 用 `RunningToolCalls` 持有 future，在**同一个 agent loop task** 上并发 poll。不 spawn、不换线程。（工具内部自己起子进程 / `spawn_blocking` 才算。）
2. **每帧落盘**：`FrameRecordingEmitter::emit` 先 `record(...).await`（写 session）再 `inner.emit()`。**同一个 task 内 await**，没有 writer 线程 —— 所以语义是「先持久化、后广播」，代价是每帧多一次落盘开销。
3. **扩展的 `TeeEmitter`**：函数调用扇出，不是通道。
4. **`state` / `editor` 跨线程**：`Arc<Mutex<..>>` 共享内存，不是消息传递。key thread 和 main task 都直接改。

### 13.4 取消是第 6 条，不在快乐路径

Esc → `lane.abort()` → harness 的 `CancellationToken` → `opts.signal`：

- `StreamSource::open` 里 `tokio::select!` 先看 signal；
- provider 的 `SseEventStream` 每次 read 都检查。

原子 + waker 列表，没有通道，**跨线程唤醒 producer**。

### 13.5 一句话

**5 次交接**（1 次跨线程池传数据 + 1 次 spawn + 1 次事件流回传 + 1 次广播 + 1 次 condvar 唤醒），底层 **7 个同步原语**：TuiMessage 无界 mpsc、provider `mpsc(64)`、终止 oneshot、结果 oneshot、AgentEvent `broadcast`、渲染 `Mutex+Condvar`、取消 token。OS 线程只有 **3 类**。
