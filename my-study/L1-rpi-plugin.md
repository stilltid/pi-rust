## L1. rpi-plugin-sdk 插件 ABI 层

> `crates/rpi-plugin-sdk/src/` 约 7.4k 行（`lib.rs` 3151 行是 ABI 本体，其余是可选的 Rust 侧包装）。
> 行号会漂移，按方法名/类型名搜。

#### 核心特征

```rust
// lib.rs:1
//! Stable #[repr(C)] ABI contract for rpi Rust-native (cdylib) plugins.
//! rpi loads extensions as compiled Rust cdylibs (.dll/.so/.dylib) via libloading
//! — not TS/jiti.
```

**关键前提**：插件是 Rust 写的，但边界不是 Rust 边界。宿主的 `rpi` 和插件的 `.dll` 可能用**不同的 Rust 版本 / 不同的 crate 版本**编译。所以两边只认 C ABI。

**五条 soundness 规则**（注释里明说是"对抗性评审"验过的，`lib.rs:12-37`）：

| # | 规则 | 后果 |
|---|---|---|
| 1 | 跨界的每个类型都是 `#[repr(C)]`；union 里的枚举加 `#[repr(u32)]` | 判别子的宽度被钉死 |
| 2 | **不许有 `Drop` 类型过界** —— 没有 `Vec`/`String`/`Value`/`Option<T>`/`Result` | 否则两侧 allocator 不同 → 崩溃 |
| 3 | 结构化数据一律 JSON 字符串走 | 要求两侧都开 `preserve_order` + `arbitrary_precision` |
| 4 | union 的成员全是 `Copy` | 读错变体是 `unsafe`，靠 `tag` 分辨 |
| 5 | **unwinding 永不过界**，两侧都用 `catch_unwind` | panic 跨 `extern "C"` = 进程 abort |

第 2 条是最本质的一条：**Rust 的所有权模型不能过 `extern "C"`**。因为 `String` 的 `Drop` 会调**分配它的那一边**的 allocator。宿主用系统分配器、插件可能用别的（比如 rquickjs 的），free 就炸了。

**怎么绕过去**：所有字符串都变成 `(ptr, len)`，谁分配谁提供 `free_string`。

**版本化是双轨的**：

```text
abi_version  → 硬版本，不匹配直接拒绝加载
struct_size  → 软版本，追加式演进（新字段加在尾部）
```

这两条同时存在，才能做到"加字段不破旧插件，但改语义必须升版本"。

#### StbString —— 拥有所有权的一对指针

```rust
// lib.rs:112
#[repr(C)]
#[derive(Clone, Copy)]          // ← Copy！但语义上是"唯一所有权"
pub struct StbString {
    pub ptr: *mut c_char,       // UTF-8，不是 NUL 结尾
    pub len: usize,             // 字节数
}
```

`Copy` 是**为了能塞进 `#[repr(C)]` struct 和 union**，不是让你随便复制。语义规则写得极清楚（`lib.rs:270`）：

```text
宿主收到的每个 StbString，宿主调 plugin 的 free_string 释放
插件收到的每个 StbString，插件调 host 的 free_string 释放

→ 每个分配恰好释放一次
→ 复制 StbString 只是复制指针，不复制分配
```

**所以 `Clone` 是陷阱**：Rust 的类型系统保证不了"只释放一次"，只能靠纪律 + `OwnedString` 包装。

```rust
// callbacks.rs:17 —— Rust 侧的 RAII 包装
pub struct OwnedString {
    raw: StbString,
    free: Option<FreeStringFn>,
}
// 不是 Copy、不是 Clone。文档用一个 compile_fail 示例演示：
// 想 double free 在安全代码里根本写不出来
```

构造 / 读取：

```rust
impl StbString {
    pub const fn empty() -> Self;              // null + 0，free 是 no-op
    pub fn from_owned(buf: Box<[u8]>) -> Self; // 接管一个已 box 的分配
    pub fn from_string(s: String) -> Self;     // 便捷版
    pub unsafe fn to_string_lossy(&self) -> String;  // 复制出内容，不释放原件
    pub unsafe fn free_with(self, free_fn: Option<FreeStringFn>);
}
```

`StbStringRef` 是它的借用版：

```rust
// lib.rs:214
pub struct StbStringRef { pub ptr: *const c_char, pub len: usize }
// 只在本次调用期间有效，被调用方不得释放、不得保留
pub unsafe fn as_str<'a>(&self) -> &'a str;   // 非法 UTF-8 会 panic（trampoline 兜住）
```

**为什么输入用 ref、输出用 owned**：

```text
宿主 → 插件（输入）  StbStringRef  借用，插件不用管释放
插件 → 宿主（输出）  StbString     插件分配，宿主事后调 plugin.free_string
```

#### StepResult —— 一次 poll 的返回值

```rust
// lib.rs:426
pub type StepHandle = *mut c_void;   // 不透明句柄，宿主永不 deref

// lib.rs:432
#[repr(u32)]                          // ← 宽度钉死，union 才安全
pub enum StepResultTag { Pending = 0, Done = 1, Err = 2 }

#[repr(C)] #[derive(Clone, Copy)]
pub union StepResultPayload {
    pub pending: StbPending,   // { progress: StbString }  —— JSON AgentToolResult
    pub done:    StbDone,      // { result: StbString }    —— JSON AgentToolResult
    pub err:     StbErr,       // { message: StbString }   —— UTF-8 错误文本
}

#[repr(C)] #[derive(Clone, Copy)]
pub struct StepResult {
    pub tag: StepResultTag,
    pub payload: StepResultPayload,   // ← 读错变体是 UB，必须先看 tag
}
```

三个构造函数就是给插件用的 `StepResult::pending / done / err`。

这是 C ABI 里典型的 **tagged union**：Rust 的 `enum` 不能过界（布局未定义），所以拆成"判别子 + 裸 union"。

#### 工具的四函数

一个被注册的工具，生命周期由**四个插件导出的函数**驱动：

```rust
// lib.rs:559
pub type ToolExecuteFn = extern "C" fn(
    tool_call_id: StbStringRef,      // 借用
    params: StbString,               // 拥有：JSON 参数，插件负责释放
    free_params: Option<FreeStringFn>,  // ← 给你释放 params 用的
) -> StepHandle;                     // 分配失败返回 null

// lib.rs:568
pub type ToolPollFn = extern "C" fn(
    handle: StepHandle,              // 借用，不释放
    partial_cb: Option<ToolPartialCb>,
    user_data: *mut c_void,
) -> StepResult;                     // 非阻塞！

// lib.rs:576
pub type ToolCancelFn = extern "C" fn(handle: StepHandle);
// 设一个 AtomicBool。幂等、线程安全、不释放

// lib.rs:581
pub type ToolDestroyFn = extern "C" fn(handle: StepHandle);
// 释放。幂等。由阻塞驱动器在退出时恰好调一次
```

```text
execute  ──→ StepHandle          （插件分配）
poll     ──→ Pending | Done | Err（借 handle，非阻塞）
cancel   ──→ 只置标志             （不释放！）
destroy  ──→ 释放                 （只调一次）
```

**`cancel` ≠ `destroy`。** 注释写得很直白（`lib.rs:47`）：把两者混起来就是 **UAF / double free**。

`poll` 的两条硬约束：

```text
1. 非阻塞
2. 必须观察 cancel 标志，在有界次数 poll 内返回 Done/Err
```

否则：**取消一次调用就永久泄漏一个 `spawn_blocking` 线程**（那些任务不受外层 future drop 影响，见下）。

**wake 机制**（不是必须，但最优）：

```rust
// lib.rs:586
pub type ToolWakeCb = extern "C" fn(callback_data: *mut c_void);
// lib.rs:593
pub type ToolSetWakerFn =
    extern "C" fn(handle: StepHandle, callback: Option<ToolWakeCb>, callback_data: *mut c_void);
```

没有 waker 就只能**忙轮询**；有 waker，宿主在 `Pending` 之后**等通知**再 poll。宿主对同一个 handle 的 execute/install/poll/cancel/destroy 是**串行化**的。

#### StablePluginEvent —— 38 种事件

```rust
// lib.rs:903
#[repr(C)] #[derive(Clone, Copy)]
pub struct StablePluginEvent {
    pub tag: EventTag,          // #[repr(u32)]，38 个变体
    pub payload: EventPayload,  // 6 个成员，全是 Copy
}

#[repr(C)] #[derive(Clone, Copy)]
pub union EventPayload {
    pub empty: EventEmpty,
    pub message: EventMessage,       // { message: StbString }
    pub tool_call: EventToolCall,    // { tool_call_id, tool_name, params }
    pub tool_result: EventToolResult,// { tool_call_id, tool_name, result, is_error: u8 }
    pub error: EventError,           // { message }
    pub data: EventData,             // { data } —— 万能 JSON 口袋
}
```

38 个 `EventTag` 分五组：

```text
① 生命周期    ProjectTrust, SessionStart, SessionInfoChanged,
              SessionShutdown, SessionBeforeSwitch, SessionBeforeFork,
              SessionBeforeCompact, SessionCompact, SessionBeforeTree,
              SessionTree, BeforeTuiStart                              (11)
② 上下文/请求 Context, BeforeProviderRequest, BeforeProviderHeaders,
              AfterProviderResponse, BeforeAgentStart                  (5)
③ 回合        AgentStart, AgentEnd, AgentSettled,
              TurnStart, TurnEnd, TurnEndPayload                       (6)
④ 消息/工具   MessageStart, MessageUpdate, MessageEnd, ToolCall, ToolResult,
              ToolExecutionStart, ToolExecutionUpdate, ToolExecutionEnd (8)
⑤ 交互        ModelSelect, ThinkingLevelSelect, UserBash, Input,
              UiPromptStart, UiPromptEnd, EditorChange,
              ResourcesDiscover                                        (8)
                                                           合计 = 38
```

**`empty()` 里那个细节值得记**（`lib.rs:903` 往下，`impl StablePluginEvent` 里）：

```rust
pub fn empty(tag: EventTag) -> Self {
    Self {
        tag,
        payload: EventPayload {
            // 初始化"最大的 union 成员"，不是 EventEmpty
            data: EventData { data: StbString::empty() },
        },
    }
}
```

为什么：`EventEmpty` 只有 1 字节，而 `EventData` 是 16 字节（ptr+len）。只写 1 字节，剩下 15 字节是**未初始化内存**；一个按 `tag` 判断"应该读 data"的消费者会读到垃圾指针。

**所有 payload 在 fan-out 期间是借用的**：

```text
宿主先把事件分发给所有 handler，全部返回后才释放字符串
→ handler 不得 free，不得保存指针
→ 想留就自己复制（events::EventView 给你 safe 的 owned 拷贝）
```

#### EventHandlerFn 的四个返回码

```rust
pub type EventHandlerFn =
    extern "C" fn(event: StablePluginEvent, user_data: *mut c_void) -> i32;

pub const EVENT_HANDLER_CONTINUE: i32 = 0;  // 成功，继续下一个 handler
pub const EVENT_HANDLER_ERROR: i32 = 1;     // 报错：记日志，继续 fan-out
pub const EVENT_HANDLER_ABORT: i32 = 2;     // 否决：只有 lifecycle dispatch 认
pub const EVENT_HANDLER_CLAIMED: i32 = 3;   // 认领：只有 Input 键路由认
```

设计要点：**普通 observe fan-out 里，2 和 3 都退化成 1（记日志 + 继续）**。因为 agent loop 不能被插件中途否决。

#### PluginApi —— 宿主填的函数表

```rust
// lib.rs:1842
#[repr(C)]
pub struct PluginApi {
    // ── 头部：必须最先读 ──
    pub abi_version: u32,          // 硬版本
    pub struct_size: u32,          // 宿主编译时的 sizeof(PluginApi)

    // ── 宿主提供给插件的服务 ──
    pub free_string: FreeStringFn, // 永不为 null

    // ── 注册器（插件 → 宿主："把我这个塞进去"），全是 Option ──
    pub register_tool: Option<extern "C" fn(
        schema: *const StableToolSchema,
        execute_fn: ToolExecuteFn,
        poll_fn: ToolPollFn,
        cancel_fn: ToolCancelFn,
        destroy_fn: ToolDestroyFn,
        plugin_free_string: FreeStringFn,   // ← 反向：宿主释放插件串时用
    ) -> i32>,
    pub register_command: Option<...>,
    pub register_shortcut: Option<...>,
    pub register_flag: Option<...>,
    pub register_provider: Option<...>,
    pub register_message_renderer: Option<...>,
    pub register_markdown_transformer: Option<...>,
    pub register_entry_renderer: Option<...>,
    pub register_event_handler: Option<...>,
    pub register_resources_discover: Option<...>,
    pub register_before_agent_start: Option<...>,
    pub register_oauth_provider: Option<...>,
    pub register_streaming_provider: Option<...>,
    pub register_tool_with_wake: Option<...>,
    pub register_plugin_lifecycle: Option<RegisterPluginLifecycleFn>,
    pub register_tool_prompt: Option<...>,
    pub register_oauth_provider_cancellable: Option<...>,
    pub register_tool_result: Option<...>,
    pub register_autocomplete_provider: Option<...>,
    pub register_command_completions: Option<...>,
    pub register_argument_suggester: Option<...>,

    // ── 通用调用口（不是 Option，必填）──
    pub runtime_action: RuntimeActionFn,
    pub dispatch_event: Option<extern "C" fn(StablePluginEvent, *mut c_void) -> i32>,
    pub user_data: *mut c_void,

    // ── 声明（必填前缀的最后一格）──
    pub declare: Option<extern "C" fn(json: StbStringRef) -> i32>,
    // 之后全是追加进来的 Option 槽位……
}
```

三个设计点：

1. **全是 `Option<fn>`**。老宿主没这个能力 → 是 `None`；插件写 `if let Some(f) = api.register_foo { ... }` 就自动降级。
2. **`declare` 是"必填前缀"的边界**。注册入口用它算 `required_size`，前面的字段一个都不能少。
3. **`runtime_action` 不是 Option**。因为它是唯一的口子：`(action_id: u32, args_json, out, user_data) -> i32`。`action_id` 故意是裸 `u32` 而不是 Rust enum——**未知值要能当普通协议错误拒绝，而不是构造出一个非法 enum 判别子**。

#### 注册入口与 ABI 版本

```rust
// lib.rs:1826
pub const RPI_PLUGIN_ABI_VERSION_UNIFIED: u32 = 4;
pub const REGISTER_SYMBOL_UNIFIED: &[u8] = b"rpi_plugin_register\0";

// lib.rs:2250
pub type RpiPluginRegisterUnified = extern "C" fn(api: *const PluginApi) -> i32;
```

```rust
// lib.rs:2342
pub unsafe fn register_entrypoint(api: *const PluginApi, body: impl FnOnce(&PluginApi) -> i32) -> i32
```

它做的事，按顺序：

```text
null 指针                  → 返回 2
abi_version != 4           → 返回 1（宿主记 "ABI version mismatch" 并跳过）
struct_size < required     → 返回 3（截断的必填前缀）
struct_size 不是指针宽度   → 返回 3（半个函数指针）
否则：零初始化一个 PluginApi，只 copy min(host_size, known_size) 字节 → body(&api)
body panic                 → 返回 70（REGISTER_PANIC_STATUS）
```

那个 `zeroed + copy` 手法是关键：

```rust
let mut normalized = MaybeUninit::<PluginApi>::zeroed();
copy_nonoverlapping(api.cast::<u8>(), normalized.as_mut_ptr().cast::<u8>(),
                    host_size.min(known_size));
let api = normalized.assume_init();      // 缺的尾部槽位 = 0 = None
```

**老宿主（结构更短）+ 新插件（结构更长）** → 多出来的槽位是 0 → `None` → 插件走降级路径。永远不构造一个越界的 `&PluginApi`。

**70 这个返回码的意义**：

```text
panic 从 extern "C" 函数里逃出去 → Rust 直接 abort 整个进程
（"panic in a function that cannot unwind"）
```

所以每个导出函数都必须 `catch_unwind`。SDK 给了 `guard` / `guard_or`：

```rust
// lib.rs:2271
pub fn guard<R>(body: impl FnOnce() -> R) -> Result<R, Box<dyn Any + Send>>;
pub fn guard_or<R>(fallback: R, body: impl FnOnce() -> R) -> R;
```

#### 两个导出宏

```rust
// lib.rs:2301
export_plugin!(|api| { ...; 0 });
// 展开成：
#[no_mangle]
pub extern "C" fn rpi_plugin_register(api: *const PluginApi) -> i32 {
    unsafe { register_entrypoint(api, |api| { ...; 0 }) }
}

// lib.rs:2323
export_shared_plugin!(|api| { ... });
// 额外导出 rpi_plugin_shared_sessions_v1（空函数，只是个标记）
```

`export_shared_plugin!` 对应的是"一个库镜像里注册多份会话"：宿主的多个 session 共享同一个 `Library`，所以要保证**每个 registration 的状态互相独立**，`user_data` 不能跨 registration 缓存。

#### 可选模块

| feature | 文件 | 行数 | 作用 |
|---|---|---|---|
| 默认 `json` | `dialogs.rs` / `events.rs` | 105 / 283 | `EventView`：tag 校验 + owned 拷贝 |
| — | `callbacks.rs` | 927 | `OwnedString`、`Output<'a>`、`Step`、`AbiText` trampoline |
| — | `handles.rs` | 221 | `ToolHandles<T>`：数字 token 注册表（`#![forbid(unsafe_code)]`） |
| `binary` | `binary.rs` | 264 | CBOR 载荷（高频小数据） |
| `provider` | `provider.rs` + `provider/context.rs` | 825 + 643 | `rpi_ai::Provider` → ABI 桥 |
| `process` | `process.rs` | 165 | Job Object（Win）/ 进程组（Unix）管理 |
| `stdio` | `stdio.rs` | 295 | 插件占用的标准流 |
| `quickjs-allocator` | `quickjs.rs` | 324 | rquickjs 分配器对接（`=0.8.1` 钉死版本） |

`handles.rs` 值得单独看一眼——它把 `StepHandle` 从"裸指针"变成"数字 token"：

```rust
// handles.rs:1
//! Handles are non-reused numeric tokens, never addresses to dereference.
static NEXT_HANDLE: AtomicUsize = AtomicUsize::new(1);

pub struct ToolHandles<T> {
    entries: Mutex<Option<HashMap<usize, Arc<ToolState<T>>>>>,
}
pub struct ToolState<T> {
    state: Mutex<T>,
    pub cancelled: Arc<AtomicBool>,
}
```

**句柄是 1,2,3... 而不是地址**。好处：

- 宿主拿到一个伪造的句柄 → 查表 miss → 报错，而不是段错误
- 移除句柄时**取消它并阻止后续查找**，但已经在跑的调用各自持有 `Arc`，直到返回
- `Option<HashMap>`：整体 close 之后置 `None`，此后一切查找失败

#### 宿主侧怎么用（L3 预览）

这部分属于 `rpi-extensions`，但不知道它就看不懂 ABI 为什么长这样。

```rust
// rpi-extensions/src/loader.rs:280
unsafe { Library::new(module) }          // libloading 打开 cdylib

// loader.rs:223
pub fn load_one(...) -> Result<LoadedPlugin, PluginLoadError>
// 找到 rpi_plugin_register → 校验 → 调一次 → 非零就记诊断

// loader.rs:80
pub struct LoadedPlugin { /* 持有 libloading::Library */ }
// drop 它 = 关停 + 卸载。所以必须活到 session 结束
```

工具执行在 `rpi-extensions/src/tool.rs`：

```rust
// tool.rs:11-15（模块头）
//! The adapter spawns a blocking driver that loops `poll`, forwards `Pending`
//! partials through an mpsc, sends the terminal result through a oneshot, and
//! calls `destroy` exactly once. Cancel sets an AtomicBool (never drops the
//! driver). `cancel` ≠ `destroy`.

// tool.rs:828
runtime.spawn_blocking(move || {
    // execute → poll loop → destroy exactly once
});

// tool.rs:872
let terminal: Result<AgentToolResult, AgentError> = loop {
    if cancel_flag_drive.load(Ordering::SeqCst) { /* 告诉插件，然后 break */ }
    ...
};
```

**线程模型是这里最要紧的东西**：

```text
async task（agent loop）
   │  ① 调 execute（同步，立刻返回 handle）
   │  ② spawn_blocking 出 driver
   ▼
blocking driver 线程（OS 线程池）
   │  ③ loop { poll(handle) }     ← 插件在这里干活，可以是 CPU 密集或阻塞 IO
   │     Pending → partial 走 mpsc 回 async 侧
   │     Done/Err → terminal 走 oneshot 回 async 侧
   │  ④ destroy(handle) 恰好一次
   ▼
async task 被 mpsc/oneshot 唤醒，继续 agent loop
```

**为什么必须 `spawn_blocking`**：`poll` 是同步函数，插件里面可能 `sleep`、读文件、跑 CPU 循环。放在 async task 里会**卡死整个 tokio worker**（前面 `stream_simple` 那节讲过这个区别）。

**为什么 `spawn_blocking` 是危险的**：tokio 的 blocking 线程池**不响应取消**。外层 future 被 drop 了，里面那个 driver 还在跑。所以才有那条硬约束：**`poll` 必须有界返回**，否则一个被取消的工具会永久占住一个 blocking 线程。

`wake.rs` 那一层是给"能主动通知"的工具用的：`Pending` 之后不忙轮询，而是等 `ToolWakeCb` 被调（`wake.rs:162` 处又一层 `spawn_blocking`）。

#### 一次工具调用的完整往返

```text
 1. agent loop 决定调 my_tool              （rpi-agent）
 2. 找到注册的 4 个函数指针                 （rpi-extensions/registry）
 3. execute(tool_call_id: ref, params: owned, free_params)
       ↓ 插件：解析 JSON，分配 handle，启动自己的活
    → StepHandle (usize token)
 4. spawn_blocking 出 driver
 5. loop:
      poll(handle, partial_cb, user_data)
        Pending{progress}  → 插件**同步**调 partial_cb(progress)
                             → 宿主复制成 AgentEvent::ToolExecutionUpdate
        Done{result}       → break，result 是 JSON AgentToolResult
        Err{message}       → break，转成 is_error 的工具结果
 6. destroy(handle) 恰好一次
 7. driver 结束，oneshot 把 terminal 交回 async 侧
 8. 变成 ToolResultMessage，进 context，喂回模型
```

穿越边界 4 次（execute / poll×N / cancel? / destroy），**每次穿越两侧都 `catch_unwind`**。

内存归属：

```text
params      宿主分配 → 拥有权转移给插件 → 插件用 free_params 释放
            （free_params 就是宿主的 free_string，宿主在 tool.rs:842 传
             Some(host_free_string)；等价于用 PluginApi.free_string）
progress    插件分配 → 在 partial_cb 里交给宿主 → 宿主用该工具的
            plugin_free_string 释放
result      插件分配 → Done 里交给宿主 → 同上
message     插件分配 → Err 里交给宿主 → 同上
```

规律：**“谁分配谁提供 free，接收方负责调一次”**，跨界的每个 owned 字符串都附赠一个释放函数指针，绝不假设对方的 allocator 和自己一样。

#### 最容易踩的 5 个坑

1. **`cancel` 当 `destroy` 用** → UAF 或 double free。cancel 只置标志，destroy 只释放，两者都幂等但语义完全不同。
2. **`poll` 不返回** → 永久泄漏一个 `spawn_blocking` 线程。外层取消救不了它。
3. **`StbString` 是 `Copy`，但所有权不是** → 复制后释放两次 = 双重释放。用 `OwnedString`。
4. **`StablePluginEvent::empty()` 只写 `EventEmpty`** → union 剩下 15 字节未初始化，消费者读 `data` 拿到垃圾指针。必须写最大成员。
5. **导出函数忘了 `guard`** → panic 跨 `extern "C"` = **整个进程 abort**，不是"插件崩了"。

#### 阅读锚点

| 想搞清什么 | 去哪 |
|---|---|
| 为什么不能过 Rust 类型 | `lib.rs:1-60` 模块文档（五条规则） |
| 字符串所有权 | `lib.rs:100-290` + `callbacks.rs` 的 `OwnedString` |
| 工具四函数契约 | `lib.rs:414-620` |
| 事件怎么分类 | `lib.rs:637-745`（38 个 tag 带注释） |
| union 初始化陷阱 | `lib.rs:903-935`（`empty()` 的注释） |
| 返回码语义 | `lib.rs:1028-1060` |
| 版本兼容手法 | `lib.rs:1842-1860` + `lib.rs:2342-2388` |
| 插件侧 RAII 包装 | `callbacks.rs`、`handles.rs`、`events.rs` |
| 宿主怎么驱动 | `rpi-extensions/src/loader.rs:280`、`tool.rs:11-15` / `:828-880` |

#### 与 rpi-ai 的那层对照

| | `rpi-ai` 的 `Provider` | `rpi-plugin-sdk` 的 `PluginApi` |
|---|---|---|
| 边界 | Rust trait | C ABI（`#[repr(C)]` + fn 指针） |
| 版本化 | 靠 Cargo 语义化版本 | `abi_version`（硬）+ `struct_size`（软） |
| 可选能力 | `deferred() -> Option<&dyn …>` | `Option<extern "C" fn …>` |
| 失败表达 | 流里的 `Error` 事件 | 返回码（`i32`） |
| 资源释放 | `Drop` | 显式 `free_string` / `destroy` |
| panic | 不可发生（有测试） | `catch_unwind` 兜住，码 70 |

**同一个设计思想，两种代价**：trait 里可以随便用 Rust 类型（因为不跨编译器版本），C ABI 里必须把每个所有权、每个失败、每个 panic 都显式化。
