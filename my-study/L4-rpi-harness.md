## L4. rpi-harness —— agent 的产品化外壳

> 75,372 行（其中 tests 47,790，占 63%；生产代码约 27.5k）。
> 行号会漂移，按函数名搜。

#### 核心特征

```rust
// lib.rs:1
//! Mirrors `packages/agent/src/harness` (AgentHarness: session tree, JSONL
//! persistence, compaction, the run loop that drives `pi-agent`).
```

一句话：**它把 `rpi-agent` 那个 200 行的循环，变成"能交付、能恢复、能算钱"的产品。**

| | rpi-agent | rpi-harness |
|---|---|---|
| 输入 | `AgentMessage[]` + `AgentLoopConfig` | 一行文本 |
| 输出 | `Vec<AgentMessage>`（内存） | `RunResult` + **磁盘上的一段 JSONL** |
| 状态 | 无 | 会话树、操作账本、帧记录、预算 |
| 崩溃 | 不考虑 | 核心关切 |

#### 入口

```rust
// ① 构造入口（唯一）
// agent_harness.rs:1109
pub async fn create(options: AgentHarnessOptions) -> HarnessResult<Self>

// ② 主入口（trait 方法，CLI 只认这个）
// agent_harness.rs:437
pub trait AgentLane: Send + Sync {
    // :453 声明 / :6131 实现
    async fn prompt_text(&self, text: &str, images: Vec<ImageContent>)-> HarnessResult<RunResult>;
    async fn prompt_message(&self, message: AgentMessage) -> HarnessResult<RunResult>;
    async fn prompt_messages(&self, messages: Vec<AgentMessage>) -> HarnessResult<RunResult>;
}

// ③ 恢复入口
// agent_harness.rs:1547 / :1565
pub fn pending_resume(&self) -> Option<PendingResume>;
pub async fn resume_pending(&self) -> HarnessResult<Option<RunResult>>;
```

**`prompt_text` 就是入口方法。** 它的实现只有十几行，全在做输入整形：

```rust
// agent_harness.rs:6131
async fn prompt_text(&self, text: &str, images: Vec<ImageContent>) -> HarnessResult<RunResult> {
    let content = if images.is_empty() {
        UserContent::Text(text.to_string())
    } else {
        let mut blocks = vec![Content::text(text)];
        for img in images { blocks.push(Content::Image(img)); }
        UserContent::Blocks(blocks)
    };
    let message = AgentMessage::User(UserMessage::new(content, now_ms()));
    self.run_core(vec![message]).await          // ← 真正的工作从这里开始
}
```

#### 四层下潜

```text
prompt_text(text, images)                    :6131  ← 整形
  └─ run_core(vec![message])                 :4857  ← 准入 + 预处理
       ├─ acquire_run(OperationKind::Run)         同一 session 只能一个 run
       ├─ expand_skill_input(..)                  把 /skill 展开
       ├─ normalize_user_images(..)               图片解码成内容块
       └─ run_core_with_admission(..)        :4907  ← 执行域包装
            └─ run_admitted_inner(..)        :4922  ← 主体（约 300 行）
                 ├─ …10 步…
                 └─ run_agent_loop_with_stream(..)     ← 交给 L2
```

四层各自负责一件事：

| 层 | 职责 | 为什么单独一层 |
|---|---|---|
| `prompt_text` | 文本/图片 → `AgentMessage` | 入口兼容层 |
| `run_core` | 准入 + 图片/技能预处理 | 取消要能在预处理阶段生效 |
| `run_core_with_admission` | 套执行作用域 | 让整个 run 变成一个可观测单元 |
| `run_admitted_inner` | 持久化 + 循环 + 结算 | 主体 |


#### 文字总结梳理
##### 一 输入的简单处理
用户在 TUI 里输入「看看 src/main.rs 为什么编译不过」，并附了一张截图，然后按下回车。
lane.prompt_text("看看 src/main.rs 为什么编译不过", [截图]) 被调用。

实现只有 15 行：因为有图片，所以它要把文本和图片打包成一条多块内容的用户消息（Text 块 + Image 块），并加上当前时间戳，然后变成一条 AgentMessage::User。

做完这一步后，它直接调用 run_core，不再处理其他事情，因为真正的流程在下面四层。

##### 二 跑之前的枪锁
run_core 先尝试“抢跑令牌”。

同一会话同时只允许一个 run 在运行。如果上一轮还在运行，这里会立刻返回 lane_busy，并不会默默排队。这也解释了为什么运行中打字必须走 steer（进队列），而不能再次调用 prompt_text。

抢到令牌后会拿到三样东西：一个 run_id、一个取消令牌（本次 run 专用）、一个“空闲通知”句柄。同时注册一个“活跃租约”：如果这次 run 过程异常退出，租约被丢弃时会自动释放令牌，避免会话被永久锁死。

##### 三 预处理：技能展开 + 图片解码 + 再检查取消
对用户输入逐条处理，并每一步都检查取消：

① 展开技能。如果用户输入的是 /skill xxx，就把它展开成真正的 prompt 文本；否则原样保留。

② 解码图片。把图片内容规范化成 provider 能接受的格式。这一步可能真的消耗 CPU，所以注释特别说明：取消时必须等这次解码结束再退出，不能直接丢弃进行中的任务，否则会泄漏资源。

③ 再检查一次取消。如果这时已经取消，就直接返回错误，保证任何内容都不会被写入磁盘。

然后把处理好的消息交给带执行作用域的 run_core_with_admission。

##### 四 主循环：持久化 + 循环 + 结算
这里开始和磁盘打交道，顺序如下：

① 校验恢复账本。检查上一次运行是否留下了说不清的记录。如果上次崩溃时正处于“准备重试”状态，现在要能识别出来，而不能把它当成一个普通的中断 run。

② 消费“下一轮”遗留消息。上一次 run 结束时如果还有排队的 follow-up，它们会被标记为“下一轮开始时先处理”，并在用户的这条新 prompt 之前插入。

③ 修复上次中断的工具调用。如果历史停在“模型说要读文件，但不知道读没读”的位置，就在加入新上下文之前先把状态判断清楚，并标记成失败或已执行。顺序不能反：如果把新的用户消息先插进去，就无法确定那条工具调用属于哪个回合了。

④ 记下当前位置。记下当前会话树的叶子节点（也就是“从哪个历史点开始”），写进即将保存的操作记录。

⑤ 发 RunStart 事件，写入 operation_started。这一步是整个耐久性保证的基础：

从现在开始，磁盘上有一条“run X 开始了”的记录。

它携带 run_id、起始叶子、意图。再加上之前那条 operation_finished，重启时就能判断“这次 run 有没有走完”。

⑥ 立刻把用户的输入写入磁盘。第一条 prompt 跟着 operation_started 一起写，剩下的逐条追加。

这里有一个很容易被忽略的取舍：先写入磁盘，再请求模型。如果反过来，那么用户发完消息、进程崩了，这条消息就永远不存在；现在最坏情况也只是“存了但没跑”。

如果这一步写入磁盘失败，不会静默处理：它会记进“写失败列表”，由 UI 显式告诉用户“你这条消息在屏幕上，但没存下来”，并且保留一份原文，保证 /export 导出的内容和屏幕一致。

⑦ 压缩检查。检查上下文是否接近阈值；如果接近，就当场做一次压缩（调用一次模型生成摘要，然后在会话树里插入一个“压缩节点”）。原消息不删除，只是从压缩节点之后不再进入模型上下文。

⑧ 交给 agent loop。构建 StreamFn（查找 provider、挂上 hooks、合并请求选项），然后调用 run_agent_loop_with_stream。

从这一刻起，控制权交给 L2（rpi-agent）。 harness 这一层在 await 等待。

L2 内部会发生：「把消息转成 provider 格式 → 请求模型 → 流式转发给 UI → 拿到带工具调用的回复 → 执行工具 → 把结果写回历史 → 再请求模型……」一直循环，直到模型不再调用工具。所有中间进展都通过事件总线发出，markdown 逐字渲染、工具卡片出现，都是这些事件。

##### 五
L2 返回后，harness 做收尾：

① 结算。把这一轮产生的 assistant 消息和工具结果逐条写进会话树和 JSONL，同时结算 usage 和成本。

② 处理重试。如果 L2 是因为“可重试的 provider 失败”而结束，harness 会在这里进行整轮重试：把这次失败的那一代消息从记录里撤掉，写入一条“即将重试”的持久化记录，然后按指数退避等待，发出 RetryScheduled 事件（UI 显示“重试中，3 秒后”），再重跑一遍。

这里有一个严格的例外：如果这次 run 是“从一条已存在的 assistant 消息恢复”的，只允许一次尝试。因为那条消息的工具可能已经执行过，重试会导致重复执行。

③ 写入 operation_finished。带上结局（完成、取消还是失败）和错误信息。

④ 释放运行租约、通知空闲，把 RunResult { run_id, outcome } 返回给最初调用 prompt_text 的地方。
