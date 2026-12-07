## L1. rpi-ai 多厂商 LLM 层
#### 核心trait：Provider
``` rust
#[async_trait::async_trait]        // ← async fn 会被装箱成 Pin<Box<dyn Future>>
pub trait Provider: Send + Sync {  // ← Send+Sync：要能 Arc 共享、跨线程调
    /// 稳定标识符（如 "anthropic" / "faux"），运行时用它从注册表里查找实例。
    fn id(&self) -> &str;

    /// 该 provider 提供的模型目录。
    fn models(&self) -> &[Model];

    /// 发起一次流式请求：建流 + spawn 生产者，立刻返回消费端。
    /// 失败编码成 Error 事件；永不返回 Err、永不 panic。
    async fn stream_simple(&self, model: &Model, ctx: &Context,opts: &SimpleStreamOptions) -> AssistantMessageEventStream;

    /// 若支持延迟响应（批处理 / 长轮询续传）则返回续传能力，否则 None。
    fn deferred(&self) -> Option<&dyn DeferredProvider> { None }
}
```
#### Model
``` rust
pub struct Model {
    pub id: String,                  // 模型 id，原样发给厂商
    pub name: String,                // 给人看的名字（TUI 里显示）
    pub api: Api,                    // wire 方言 → 决定构造哪个 provider 实现。这部分还真不是key，因为为了安全，key不在这儿获取的。这是啥我也不知道。
    pub provider: ProviderId,        // = String。凭据边界 + 运行时查找键
    pub base_url: String,            // 端点，换代理/自建网关就改这里
    pub reasoning: bool,             // 这模型支不支持 thinking
    pub thinking_level_map: Option<ThinkingLevelMap>, // 思考深度，pi 级别 → 厂商级别
    pub input: Vec<InputModality>,   // Text / Image
    pub cost: ModelCost,             // 单价（footer 算钱用）
    pub cost_configured: bool,       // 价格是显式给的？（含"故意免费"）
    pub context_window: u64,         // 上下文窗口 → 压缩阈值
    pub max_tokens: u64,             // 单次输出上限
    pub sampling_params: Option<Map>,// 原样透传给厂商的额外采样参数
    pub headers: Option<BTreeMap<String, String>>, // 模型级自定义头
    pub compat: Option<StreamingProtocolCompat>,   // 协议怪癖（不同网关的 SSE 差异）
}

Model::new(id, name, api, provider, base_url)   // 其余字段取默认：窗口 0、max_tokens 0、非 reasoning
```
#### Context
``` rust
pub struct Context {
    pub system_prompt: Option<String>,   // 系统提示；None 和 Some("") 语义不同
    pub messages: Vec<Message>,          // 完整历史，不是增量
    pub tools: Vec<Tool>,                // 工具 schema（Tool { name, description, parameters: Schema, .. }）
}
```
#### Message
``` rust 
pub enum Message {
    User(UserMessage),
    Assistant(Box<AssistantMessage>),// ai的
    ToolResult(Box<ToolResultMessage>),// ai调用工具以后，工具返回的。
}
```
##### UserMessage
``` rust
pub struct UserMessage {
    #[serde(rename = "role")]
    pub role: UserRole,        // 零大小类型，序列化恒为 "user"
    pub content: UserContent,  // Text(String) | Blocks(Vec<Content>)
    pub timestamp: i64,        // 毫秒
}
pub enum UserContent {
    Text(String),          // 纯文本，走快路径
    Blocks(Vec<Content>),  // 图文混合：文字 + 图片 + 粘贴的大块内容
}

impl UserContent {
    pub fn as_text(&self) -> Option<&str>;  // 只有 Text 返回 Some，Blocks 返回 None
}
```

##### AssistantMessage
``` rust
pub struct AssistantMessage {
    #[serde(rename = "role")]
    pub role: AssistantRole,               // 恒为 "assistant"

    pub content: Vec<Content>,             // Text / Thinking / Image / ToolCall

    // ── 来源指纹：谁生成的这条消息 ──
    pub api: Api,                          // 协议方言
    pub provider: ProviderId,              // 凭据边界
    pub model: String,                     // 请求时用的 model.id

    pub response_model: Option<String>,    // 服务端实际返回的模型（可能和请求的不同）
    pub response_id: Option<String>,       // 厂商响应 id，调试 / 追踪用

    pub usage: Usage,                      // input / output / cacheRead / cacheWrite / cost
    pub stop_reason: StopReason,           // Pending / Stop / Length / ToolUse / Error / Aborted / Deferred
    pub deferred: Option<DeferredHandle>,  // 延迟响应句柄（批处理 / 长轮询续传）
    pub error_message: Option<String>,     // 失败原因文本

    pub raw_stop_reason: Option<String>,   // 厂商原始 stop 字符串，未映射的怪值存这
    pub end_turn: Option<bool>,            // 某些 API 显式给的 end_turn 标志
    pub timestamp: i64,
}

AssistantMessage::empty(api, provider, model, timestamp)  // stop_reason = Pending，usage = 0
```
##### ToolResultMessage  
``` rust
pub struct ToolResultMessage {
    #[serde(rename = "role")]
    pub role: ToolResultRole,          // 恒为 "toolResult"

    pub tool_call_id: String,          // ← 对上 ToolCall.id，靠它配对
    pub tool_name: String,             // 冗余存一份，给模型和 UI 看

    pub content: Vec<Content>,         // 结果正文，可以有 Image（比如截图工具的产物）

    pub details: Option<serde_json::Value>,
        // 给 UI / 插件用的结构化元数据。**不进模型上下文**——
        // 模型只看 content，details 是给人看的（行号、耗时、diff 摘要等）

    pub usage: Option<Usage>,          // 工具内部又调了 LLM（子 agent）时的 token 账
    pub added_tool_names: Vec<String>, // 这个工具执行后新注册进来的工具名
    pub is_error: bool,                // 工具失败 ≠ 请求失败，这是一条正常结果
    pub timestamp: i64,
}
```

##### Content
``` rust
pub enum Content {
    Text(TextContent),
    Thinking(ThinkingContent),   // 思考链的内容，带 signature，用于复用思考上下文
    Image(ImageContent), // base64 
    ToolCall(ToolCall), // ai 调用工具时的请求，ToolResultMessage.tool_call_id 对应它的 id
}
pub struct ToolCall {
    pub kind: ToolCallType,              // 恒为 "toolCall"
    pub id: String,                      // ← ToolResultMessage.tool_call_id 对的就是它
    pub name: String,
    pub arguments: serde_json::Value,    // 正常是 Object；故意放宽，给半截 JSON 留停车位
    pub thought_signature: Option<String>,  // Google：复用思考上下文
    pub namespace: Option<String>,          // OpenAI：动态 / 命名空间工具
    pub result: Option<...>,                // 上游已执行过的工具结果（录制回放）
}
```
#### SimpleStreamOptions
``` rust
pub struct SimpleStreamOptions {
    pub api_key: Option<String>,            // None → 由 provider 决定要不要读 env
    pub timeout: Option<Duration>,          // 请求总超时，默认 600s
    pub stream_idle_timeout: Option<Duration>, // 静默多久算死，默认 300s；Some(ZERO) 关闭
    pub max_retries: Option<u32>,           // 408/409/429/5xx 重试次数，None = 0
    pub max_retry_delay: Option<Duration>,  // 服务端要求等待的上限，默认 60s
    pub headers: Option<BTreeMap<String, String>>,   // 额外 HTTP 头
    pub metadata: Option<BTreeMap<String, String>>,  // 厂商侧追踪字段（如 user_id）
    pub cache_retention: CacheRetention,    // None / Short(默认) / Long，prompt 缓存提示
    pub session_id: Option<String>,         // faux 用它模拟缓存命中
    pub signal: CancellationToken,          // ← 取消令牌，每个 chunk 都查
    pub reasoning: Option<ThinkingLevel>,   // Off(默认)/Minimal/Low/Medium/High/Xhigh/Max
    pub max_tokens: Option<u64>,            // 覆盖模型的输出上限
    pub temperature: Option<f64>,           // 只在非 thinking 时生效（Anthropic 会拒绝）
    pub thinking_budgets: Option<ThinkingBudgets>, // 按级别给 thinking 的 token 预算
}
```
#### AssistantMessageEventStream 消费端

``` rust AssistantMessageEventStream 结构体
pub struct AssistantMessageEventStream {
    rx: mpsc::Receiver<QueuedEvent>,           // 普通事件，容量 64
    terminal_rx: Option<oneshot::Receiver<AssistantMessageEvent>>,  // 终止事件，独占信道
    result_rx: Option<oneshot::Receiver<AssistantMessage>>,         // 最终消息
    cancellation: CancellationToken,
    done: bool,
}
struct QueuedEvent {
    event: AssistantMessageEvent,
    _payload: OwnedSemaphorePermit,
}
```
``` rust AssistantMessageEventStream 方法
impl AssistantMessageEventStream {
    /// 拿下一个事件。生产者 drop ⇒ None
    pub async fn next(&mut self) -> Option<AssistantMessageEvent> {
        if self.done {
            return None;
        }
        if let Some(event) = self.rx.recv().await {
            return Some(event.event);
        }
        let terminal = self.terminal_rx.as_mut()?.await.ok();
        self.done = true;
        terminal
    }

    /// 取最终消息（消费 self）。会顺带把剩余事件读完
    pub async fn result(mut self) -> Result<AssistantMessage, RecvError> {
        let mut result = self.result_rx.take().unwrap();
        loop {
            tokio::select! {
                biased;
                message = &mut result => return message.map_err(|_| RecvError),
                event = self.rx.recv() => {
                    if event.is_none() { return result.await.map_err(|_| RecvError); }
                }
            }
        }
    }
}
```
``` rust AssistantMessageEvent 事件[有好多的哪个]
pub enum AssistantMessageEvent {
    // ── 开场，恰好一次 ──
    Start {
        partial: Arc<AssistantMessage>,      // 空壳快照：content 空、stop_reason=Pending
    },

    // ── 三种内容块，各自 Start → Delta* → End ──
    TextStart {
        content_index: usize,                // 这一块在 partial.content 里的下标
        partial: Arc<AssistantMessage>,      // 完整快照（不是增量）
    },
    TextDelta {
        content_index: usize,
        delta: String,                       // 只有新增的部分（合批后可能 ~64 字节一块）
        partial: Arc<AssistantMessage>,
    },
    TextEnd {
        content_index: usize,
        content: String,                     // 累积后的全文，不用你自己拼
        partial: Arc<AssistantMessage>,
    },

    ThinkingStart {                          // 思考链，和 Text 同构
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    ThinkingDelta {
        content_index: usize,
        delta: String,
        partial: Arc<AssistantMessage>,
    },
    ThinkingEnd {
        content_index: usize,
        content: String,                     // signature 不在这里，在 partial 的 ThinkingContent 里
        partial: Arc<AssistantMessage>,
    },

    ToolCallStart {
        content_index: usize,
        partial: Arc<AssistantMessage>,
    },
    ToolCallDelta {
        content_index: usize,
        delta: String,                       // 是 arguments 的 JSON **碎片**，不能单独解析
        partial: Arc<AssistantMessage>,
    },
    ToolCallEnd {
        content_index: usize,
        tool_call: ToolCall,                 // ← 唯一给结构化体的 End：arguments 已拼好并解析完
        partial: Arc<AssistantMessage>,
    },

    // ── 收场，恰好一次 ──
    Done {
        reason: DoneReason,                  // Stop / Length / ToolUse / Deferred
        message: AssistantMessage,           // owned，不是 Arc：这是唯一的一份权威成品
    },
    Error {
        reason: ErrorReason,                 // Aborted（取消）/ Error（认证、网络、协议）
        error: AssistantMessage,             // 注意：类型是消息，不是错误对象
    },
}
```
#### AssistantMessageEventStreamProducer 生产端
``` rust AssistantMessageEventStreamProducer 定义
pub struct AssistantMessageEventStreamProducer {
    tx: Option<mpsc::Sender<QueuedEvent>>,          // ① 普通事件；take() = 关闭 FIFO
    terminal_tx: Option<oneshot::Sender<Event>>,    // ② 终止；take() = 只能用一次
    result_tx: Option<oneshot::Sender<AssistantMessage>>, // ③ 最终消息
    payload: Arc<Semaphore>,                        // ④ 字节预算（4MB）
    payload_bytes: usize,                           // ⑤ 单条事件的上限，防止一条吃掉全部预算
    cancellation: CancellationToken,                // ⑥ 中止检查点
    committed: Option<Arc<AssistantMessage>>,       // ⑦ 最后**成功入队**的快照
    done: bool,                                     // ⑧ 终止幂等
}
```
```rust AssistantMessageEventStreamProducer 方法
运行的时候的举例：
``` rust
所以啊，具体怎么处理生产者流程的，都是写在stream_simple方法的实现中的，换句话说。
什么时候根据llm的http返回执行对应的生产者的方法，都是由provider自己决定的。
这就是为什么想要添加新的供应商的话，比如openai啊，或者opencodego之类的需要一个新的provider的原因。
```
``` rust
impl AssistantMessageEventStreamProducer {
    ///克隆一份 cancellation token，给 run_stream 里用
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation.clone()
    }

    /// Last successfully queued snapshot; a cancelled capacity wait commits nothing.
    pub fn committed_message(&self) -> Option<&AssistantMessage> {
        self.committed.as_deref()
    }

    /// Checkpoint applied message metadata while retaining the last queued content.
    /// Cancellation during an enqueue prevents the frame's metadata from committing.
    pub fn commit_metadata(&mut self, message: &AssistantMessage) {
        if self.cancellation.is_cancelled() {
            return;
        }
        if let Some(previous) = self.committed.as_deref() {
            if previous.api == message.api
                && previous.provider == message.provider
                && previous.model == message.model
                && previous.response_model == message.response_model
                && previous.response_id == message.response_id
                && previous.usage == message.usage
                && previous.stop_reason == message.stop_reason
                && previous.deferred == message.deferred
                && previous.error_message == message.error_message
                && previous.raw_stop_reason == message.raw_stop_reason
                && previous.end_turn == message.end_turn
                && previous.timestamp == message.timestamp
            {
                return;
            }
        }
        self.committed = Some(Arc::new(AssistantMessage {
            role: message.role,
            content: self
                .committed
                .as_ref()
                .map(|previous| previous.content.clone())
                .unwrap_or_default(),
            api: message.api.clone(),
            provider: message.provider.clone(),
            model: message.model.clone(),
            response_model: message.response_model.clone(),
            response_id: message.response_id.clone(),
            usage: message.usage.clone(),
            stop_reason: message.stop_reason,
            deferred: message.deferred.clone(),
            error_message: message.error_message.clone(),
            raw_stop_reason: message.raw_stop_reason.clone(),
            end_turn: message.end_turn,
            timestamp: message.timestamp,
        }));
    }

    /// 最常用
    /// 将一个事件推入流中
    pub async fn push(&mut self, mut event: AssistantMessageEvent) -> bool {
        if self.done {
            return true;
        }
        // 终止事件（Done / Error）走独占信道，普通事件走 FIFO
        if event.is_terminal() {
            self.done = true;
            // Mapper state may include an event whose enqueue was cancelled. Only
            // successfully queued content belongs in the cancellation result.
            if self.cancellation.is_cancelled() {
                let source = event.partial();
                let mut error = self.committed.as_deref().cloned().unwrap_or_else(|| {
                    AssistantMessage::empty(
                        source.api.clone(),
                        source.provider.clone(),
                        source.model.clone(),
                        source.timestamp,
                    )
                });
                error.stop_reason = crate::types::StopReason::Aborted;
                error.error_message = Some(match &event {
                    AssistantMessageEvent::Error {
                        reason: crate::types::ErrorReason::Aborted,
                        error,
                    } => error
                        .error_message
                        .clone()
                        .unwrap_or_else(|| "Request aborted".into()),
                    _ => "Request aborted".into(),
                });
                event = AssistantMessageEvent::Error {
                    reason: crate::types::ErrorReason::Aborted,
                    error,
                };
            }
            let message = event.partial().clone();
            if let Some(tx) = self.result_tx.take() {
                let _ = tx.send(message);
            }
            let delivered = self.terminal_tx.take().unwrap().send(event).is_ok();
            // Closing the FIFO orders every queued event before the terminal,
            // even when publication races a consumer polling an empty queue.
            self.tx.take();
            return delivered;
        }
        let tx = self.tx.as_ref().unwrap();
        let weight = event
            .accounted_payload_bytes()
            .max(1)
            .min(self.payload_bytes) as u32;
        tokio::select! {
            biased;//一个模式,严格按书写顺序，前面的优先
            _ = self.cancellation.cancelled() => false,//取消了
            _ = tx.closed() => false,//消费者关闭了
            permit = self.payload.clone().acquire_many_owned(weight) => {
                let payload = permit.expect("payload semaphore remains open");
                tokio::select! {
                    biased;
                    _ = self.cancellation.cancelled() => false,
                    permit = tx.reserve() => {
                        let Ok(permit) = permit else { return false; };
                        self.committed = Some(match &event {
                            AssistantMessageEvent::Start { partial }
                            | AssistantMessageEvent::TextStart { partial, .. }
                            | AssistantMessageEvent::TextDelta { partial, .. }
                            | AssistantMessageEvent::TextEnd { partial, .. }
                            | AssistantMessageEvent::ThinkingStart { partial, .. }
                            | AssistantMessageEvent::ThinkingDelta { partial, .. }
                            | AssistantMessageEvent::ThinkingEnd { partial, .. }
                            | AssistantMessageEvent::ToolCallStart { partial, .. }
                            | AssistantMessageEvent::ToolCallDelta { partial, .. }
                            | AssistantMessageEvent::ToolCallEnd { partial, .. } => partial.clone(),
                            _ => unreachable!("terminals bypass ordinary queue"),
                        });
                        permit.send(QueuedEvent { event, _payload: payload });
                        true
                    }
                }
            }
        }
    }
    pub fn is_done(&self) -> bool {
        self.done
    }
    pub fn close(self) {
        drop(self);
    }
}

```
####  stream_simple
``` rust 
async fn stream_simple(&self, model, ctx, opts) -> AssistantMessageEventStream {
    let (mut producer, stream) =                                    // ①
        create_assistant_message_event_stream_with_cancellation(&opts.signal);
    let preparation = prepare_request(model, ctx, opts, ...);        // ② 借 Context 时先干完重活
    let mut opts = opts.clone();
    opts.signal = producer.cancellation_token();                    // ③
    tokio::spawn(async move {                                       // ④
        run_stream(&mut producer, http, &model, preparation, &opts).await;
    });
    stream                                                          // ⑤
}
```
