//! # 这段官方示例想表达什么
//!
//! 一句话：**用 30 行代码，证明"一个 Agent 从建立到跑完一轮"的最小完整链路。**
//!
//! 它刻意把真实世界最麻烦的部分（网络、API key、真实大模型、不确定的输出）全部拿掉，
//! 只留下 rpi 的核心骨架。所以它不是"能聊天的机器人"，而是**这张图的可执行版**：
//!
//! ```text
//!   AgentBuilder  ──>  Agent  ──>  agent_loop（agent 主循环）
//!      │                │              │
//!      │                │              ├─ 组装 Context（系统提示 + 历史消息 + 工具列表）
//!      │                │              ├─ 调 stream_fn 向 provider 要一次流式回答
//!      │                │              ├─ 把回答追加进 transcript（会话记录）
//!      │                │              └─ 有 tool_call 就执行工具、把结果喂回去、再来一轮
//!      │                │
//!      │                └─ 对外提供：prompt() / state() / subscribe() / abort()
//!      │
//!      └─ 注入两个必需件：用哪个 model、找谁要回答（stream_fn）
//! ```
//!
//! ## 为什么是用 "faux"（假的）provider
//!
//! `FauxProvider` 是 rpi 全仓库测试都在用的**脚本化假 provider**（见
//! `crates/rpi-ai/src/providers/faux.rs`）。它按你预先写好的"剧本"逐块吐出回答，
//! 但**吐的方式和真 provider 完全一样**：MessageStart → 一堆 MessageUpdate(delta) → MessageEnd。
//!
//! 好处有三个：
//! 1. **离线**：不联网、不要 API key，CI 里也能跑；
//! 2. **确定性**：同样的剧本永远得到同样结果，断言才能写；
//! 3. **仍然在测真实协议**：agent 主循环、事件广播、消息落库走的是和线上同一条代码路径。
//!
//! 所以这个示例验证的是"管道通不通"，而不是"模型聪不聪明"。
//!
//! ## 依赖（对应 Cargo.toml，官网示例不会告诉你，坑就在这）
//!
//! ```toml
//! [dependencies]
//! rpi-agent = { workspace = true }   # Agent / AgentBuilder / AgentEvent
//! rpi-ai    = { workspace = true }   # Model / FauxProvider / Provider trait / 消息类型
//! tokio     = { workspace = true }   # 异步运行时；且必须是多线程 flavor（见文末说明）
//! ```

use std::sync::Arc;

use rpi_agent::AgentBuilder;
// FauxScript = 剧本；FauxProvider = 按剧本演出的假 provider
use rpi_ai::providers::faux::{FauxProvider, FauxScript};
// 必须显式导入 Provider trait：stream_simple 是 trait 方法，不导入就调不到
// （这是新手最容易卡住的一点，报错会写成 "no method named stream_simple"）
use rpi_ai::Provider;

#[tokio::main]
async fn main() {
    // =====================================================================
    // 第 1 步：写剧本 —— 规定"模型"这次该怎么回答
    // =====================================================================
    //
    // FauxScript 内部就是一个队列（Vec<FauxStep>）。每次 agent 向 provider 要回答，
    // provider 就从这个队列里 `shift()` 弹出一步。
    //
    // **一步 = 一条完整的 assistant 消息**，不是"一句话"也不是"一个 delta"。
    //
    // 剧本可用的"台词"（来自 faux.rs 的 FauxScript 方法）：
    //
    //   .with_text("...")                  → 纯文本回答，stop_reason = Stop
    //   .with_thinking("...")              → thinking / 推理块
    //   .with_tool_call("bash", json!{..}) → 工具调用，stop_reason = ToolUse
    //   .with_usage_estimate()             → 附带一个假的 token 用量估算
    //   .with_abort_after(dur)             → 流到一半自动中断，用来测 abort
    //   .with_tokens_per_second(f64)       → 限速，模拟真实网络的速度
    //
    // 这里只排了一步：一句文本。
    let script = FauxScript::new().with_text("Hello from rpi!");

    // 把剧本交给假 provider。它是 in-process 的纯内存对象，没有任何 socket。
    let provider = FauxProvider::new(script);

    // Model 是"用哪个模型"的描述体（provider 名 / model id / API 形态 / 上下文窗口等）。
    // FauxProvider 自带一个默认模型，id 是 "faux-1"，provider 名是 "faux"。
    //
    // 注意这里必须 `.clone()`：下面的 AgentBuilder 要**拿走** model 的所有权，
    // 而 provider 还得活着（它要被 move 进 stream_fn 的闭包里）。
    let model = provider.default_model().clone();

    // =====================================================================
    // 第 2 步：组装 Agent —— 两个必需件：model + stream_fn
    // =====================================================================
    //
    // AgentBuilder::new() 本身几乎什么都不带。可选配置里有：
    //
    //   .system_prompt("...")       系统提示词
    //   .tools(vec![...])           可用工具（不设就是无工具，模型只能说话）
    //   .messages(vec![...])        初始历史（用于"接着上次继续"）
    //   .thinking_level(level)      思考等级
    //   .before_tool_call(hook)     工具执行前拦截（权限、审批、改写参数）
    //   .after_tool_call(hook)      工具执行后处理
    //   .tool_execution(mode)       一批多个 tool_call 是顺序执行还是并发执行
    //   .async_stream_fn(...)       异步版 stream_fn（更推荐，见文末）
    //
    // **这里只设了两项，正好是"最小可运行"的下限**：
    //   1. model       —— 它决定发请求时带上什么模型元信息
    //   2. stream_fn   —— 它才是真正"找谁要回答"的那根管子
    //
    // 如果把 stream_fn 漏掉会怎样？rpi-agent 不会偷偷给你接一个 provider 上去
    // （为了保持 crate 解耦），而是直接报错 "no default stream_fn installed"。
    let agent = AgentBuilder::new()
        .model(model)
        .stream_fn(make_stream_fn(provider))
        .build()
        // `expect` 的语义：我确信这里是 Ok；万一真是 Err，就立刻 panic，
        // 并把这句字符串当作"上下文"贴在错误前面。
        //
        // 它**不是**"打印东西的函数"，也不负责栈：默认 panic 只打印
        //   panicked at src/main.rs:行:列:
        //   agent builds: <错误内容>
        // 要看到调用栈必须设 RUST_BACKTRACE=1。
        //
        // 这里的字符串写的是"应该成立的事实"（agent 应该能构建出来），
        // 而不是"出了什么错"——这是 Rust 社区的通行惯例，因为 panic 输出里
        // 会自己带上错误内容，人只需要补一句"我当时期望什么"。
        //
        // 这句**不是摆设**：build() 真有一条失败路径（见 agent.rs 的 build()）——
        // 没提供 stream_fn、且没人装过默认 stream_fn 时，会返回
        //   AgentError::State("no default stream fn configured — pass one to
        //                     AgentBuilder or call set_default_stream_fn")
        // 也就是下面 `.stream_fn(...)` 那行一旦被删掉，这里就会立刻炸，
        // 并且炸得很有信息量（它精确告诉你缺了 stream_fn）。
        .expect("agent builds");

    // =====================================================================
    // 第 3 步：跑一轮 —— prompt 是"同步等待整轮结束"的入口
    // =====================================================================
    //
    // 这**一行**背后发生了很多事（全在 crates/rpi-agent/src/agent_loop.rs）：
    //
    //   1. 把 "hi" 包成一条 user 消息，追加进 transcript，广播 MessageStart / MessageEnd
    //   2. 广播 AgentStart、TurnStart
    //   3. 组装 Context（系统提示 + 全部历史 + 工具 schema）交给 stream_fn
    //   4. stream_fn 返回一个事件流；主循环边读边广播 MessageUpdate（每个 delta 一次）
    //   5. 读到 MessageEnd，把 assistant 消息落进 transcript，广播 MessageEnd、TurnEnd
    //   6. 如果这条 assistant 消息里有 tool_call → 执行工具 → 结果作为 toolResult 消息
    //      喂回去 → 回到第 3 步再来一轮（这就是"工具调用循环"）
    //   7. 没有 tool_call 了 → 广播 AgentEnd，返回
    //
    // 所以 `await` 结束时，"整轮对话 + 所有工具调用"都已经跑完了。
    // 本示例剧本里没有 tool_call，所以只跑了第 1~5 步、一次 provider 请求就结束。
    //
    // 想边跑边看过程？在 prompt 之前加一行 `let mut rx = agent.subscribe();`，
    // 就能用 `rx.recv().await` 逐个收到 AgentStart / TurnStart / MessageUpdate... /
    // AgentEnd 事件（examples/minimal 就是这么做的，并且断言了 AgentEnd 到过）。
    //
    // `expect` 在 prompt 上同样是"我确信整轮会成功"的断言。它**确实可能失败**：
    // AgentError 有 Tool / Validation / Abort / Provider / Queue / State 七类
    // （见 crates/rpi-agent/src/error.rs）。比如：
    //   - 上一个 prompt 还没跑完就又调一次 → State("Agent is already processing")
    //   - 调用方 abort() → Abort
    //   - 工具执行失败 / 参数校验失败 → Tool / Validation
    //
    // 一个反直觉的地方：**"剧本耗尽"并不算这里失败**。faux provider 会把
    // stop_reason=Error("No more faux responses queued") 写进 assistant 消息里，
    // 而不是返回 Err —— 于是 prompt 返回 Ok，程序"成功"结束，但最后一条消息
    // 是个错误消息。本示例只排了一步剧本、也只发一次请求，所以正好不触发。
    agent.prompt("hi").await.expect("prompt completes");

    // =====================================================================
    // 第 4 步：读结果 —— transcript 里现在应该正好 2 条消息
    // =====================================================================
    //
    // state() 返回的是**快照**（而不是引用），所以它在 prompt 之后随时可调用，
    // 也不会因为后续对话而变。
    let state = agent.state();

    // 预期正好 2 条：
    //   1. user      —— 我们发进去的 "hi"
    //   2. assistant —— 剧本里那句 "Hello from rpi!"
    //
    // 如果剧本里排了 tool_call，这里就会是 4 条：
    //   user → assistant(带 tool_call) → toolResult → assistant(看到结果后的收尾文本)
    println!("{} messages", state.messages.len());
    for m in &state.messages {
        // role() 返回 user / assistant / toolResult 之类的角色枚举
        println!("  - {}", m.role().as_str());
    }

    // 顺带说一句：剧本里那句文本其实被 faux provider **切块流式发出**的。
    // faux.rs 里的 split_string_by_token_size 会按"每块约 12~20 个字符"随机切
    // （token_size ∈ [3,5]，×4 字符），所以 "Hello from rpi!" 到达时是好几段 delta。
    // 只是我们没订阅事件流，所以看不到这些中间过程 —— 最终拼起来的文本才是完整的。
}

/// 把 `Provider` 桥接成 `StreamFn` —— **这是整个示例里唯一有点技术含量的地方**。
///
/// ## 为什么需要这个函数
///
/// `AgentBuilder::stream_fn` 要求的是这个类型（见 `crates/rpi-agent/src/stream_fn.rs`）：
///
/// ```text
/// Arc<dyn Fn(&Model, &Context, &SimpleStreamOptions) -> AssistantMessageEventStream + Send + Sync>
/// ```
///
/// 注意它是 **`Fn` 而不是 `async Fn`**：调用时**必须同步返回**一个已经"活"的事件流对象。
///
/// 而 `Provider::stream_simple` 是 `async fn`，返回的是一个 Future ——
/// 这中间存在 sync / async 的鸿沟，所以要手动搭桥。
///
/// ## 桥怎么搭的
///
/// ```text
///   tokio::task::block_in_place(|| { ... })      // 告诉 runtime：当前 worker 要阻塞了，
///                                                // 请让别的任务先跑（仅多线程 runtime 可用）
///     Handle::current()                          // 拿到当前 runtime 的句柄
///       .block_on(async { p.stream_simple(...) }) // 在这里面把 Future 跑完，
///                                                // 拿到那个 AssistantMessageEventStream
/// ```
///
/// 能这么做的**前提**是：faux provider 在 `stream_simple` 返回之前，就已经把生产
/// 事件的后台任务 spawn 出去了（生产者是 detach 的）。所以 await 完拿到的流立刻
/// 就是活的，后续消费者可以正常从中读取事件。
///
/// ## 三个必须遵守的契约（官方文档里写在 StreamFn 的类型注释上）
///
/// 1. **实现里绝不能 panic、也绝不能返回 `Err`**。请求失败、模型报错、网络断，
///    统统要编码成事件流里的一个 terminal `Error` 事件。因为调用方拿不到 Result。
/// 2. **闭包要能跨线程**：所以是 `Send + Sync`，且捕获的东西必须是 `'static` ——
///    这就是为什么用 `Arc<FauxProvider>` 而不是 `&provider`。
/// 3. **每次调用都要能独立工作**：同一个 Agent 会被多次调用（多轮对话、工具循环的
///    第二轮），所以三个入参都要 `.clone()` 出来自己持有，不能借用外面临时的值。
///
/// ## 生产代码别这么写
///
/// `block_in_place` 会阻塞一个 worker 线程，而且**单线程 runtime 上直接 panic**。
/// 正式代码用 `AgentBuilder::async_stream_fn(...)` + `AsyncStreamFn`，它允许
/// "借用式的异步打开"，不需要阻塞、也不需要把所有参数 clone 一遍。
fn make_stream_fn(provider: Arc<FauxProvider>) -> rpi_agent::StreamFn {
    // stream_fn 只是把这个闭包包成 Arc 的语法糖，等价于 `Arc::new(move |...| ...)`
    rpi_agent::stream_fn(move |model, ctx, opts| {
        // 三个入参都是引用，生命周期活不过这次调用，所以必须深拷贝进 async 块：
        //   model: &Model               —— 用哪个模型
        //   ctx:   &Context             —— 系统提示 + 历史消息 + 工具 schema
        //   opts:  &SimpleStreamOptions —— 温度、max_tokens、session_id、
        //                                  取消令牌(opts.signal) 等
        // Arc::clone 只是引用计数 +1，很便宜；后三个是真正的数据拷贝。
        let p = Arc::clone(&provider);
        let model = model.clone();
        let ctx = ctx.clone();
        let opts = opts.clone();

        tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current()
                .block_on(async move { p.stream_simple(&model, &ctx, &opts).await })
        })
        // 返回值就是 AssistantMessageEventStream：一个由
        //   Start → Update(delta)* → Done/Error
        // 组成的事件流。agent 主循环会消费它并翻译成对外的 AgentEvent。
    })
}

// =========================================================================
// 这份示例"没讲"但很值得知道的两件事
// =========================================================================
//
// ## 1. 剧本用完会怎样？
//
// 不会 panic，也不会卡住。faux provider 会返回一条
//   stop_reason = Error, "No more faux responses queued"
// 的消息。也就是说：**要发 N 轮请求，剧本里就得排至少 N 步**。
// 比如加了工具调用，一轮对话会消费两步（第一次要 tool_call，第二次要收尾文本），
// 只排一步就会看到这个错误。
//
// ## 2. 想看"流式"到底长什么样
//
// 在这份代码里插一行订阅，就能看到被切碎的真实事件序列：
//
//     let mut rx = agent.subscribe();          // 必须在 prompt 之前
//     let handle = tokio::spawn(async move {   // 另开任务不停收事件
//         while let Ok(ev) = rx.recv().await {
//             println!("{ev:?}");              // AgentStart / TurnStart /
//                                              // MessageUpdate(delta) × N / ...
//         }
//     });
//     agent.prompt("hi").await.unwrap();
//     handle.abort();                          // 事件通道是 broadcast(256)，
//                                              // 没人收也不会堵住调用方
//
// 你会看到 `MessageUpdate` 出现好几次 —— 那就是 faux provider 按 12~20 字符切片
// 发出来的 delta，和真实 SSE 流的行为一致。
