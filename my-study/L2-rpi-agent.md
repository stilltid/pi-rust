## L2. rpi-agent —— agent loop 本体

> `crates/rpi-agent/src/` 6,297 行 / 20 个文件，主战场 `agent_loop.rs`（1,956 行）。
> 行号会漂移，按函数名/类型名搜。

#### 核心特征

```rust
// lib.rs:1
//! Provider-agnostic agent runtime. The LLM boundary is [`StreamSource`]...
//! Everything else talks in [`AgentMessage`] and never touches a provider wire format.
//!
//! The critical invariants — tool-execution ordering (end in completion order,
//! tool-result `MessageEnd` in source/ordinal order), truncate-fail, and
//! late-update suppression — live in [`agent_loop`].
```

三句话说完这个 crate：

1. 唯一的对外接口是注入进来的 `StreamSource`（拿流）+ `Vec<Arc<dyn AgentTool>>`（跑工具）+ `Arc<dyn AgentEmitter>`（吐事件）。
2. **它是一个双层循环**，全部靠 `.await` 串起来，**主路径里一个 `tokio::spawn` 都没有**。
3. **它不决定任何策略**：什么时候停、什么时候插话、上下文怎么转、工具怎么跑，全是 13 个 hook 说的算。

**为什么它这么小**（6.3k vs rpi-ai 的 22k）：因为难点都被下推了——协议翻译在 `rpi-ai`，具体工具在 `rpi-tools`，持久化/压缩在 `rpi-harness`。这里只剩下"什么时候调谁"。

#### 全局图：一次 run

```text
run_agent_loop_with_stream(prompts, context, config, emit, stream_fn)
  │
  │  emit AgentStart / TurnStart / 每条 prompt 的 MessageStart+MessageEnd
  ▼
run_loop ──────────────────────────────── outer loop（等 follow-up）
   │
   ├─ ① drain_steering()                    取"运行中插进来的话"
   │
   └─ inner while (has_more_tool_calls || !pending_messages.is_empty())
        │
        ├─ ② stream_assistant_response()     ← 唯一调 provider 的地方
        │     convert_to_llm → Context → stream_fn → 消费事件 → AssistantMessage
        │
        ├─ ③ stop_reason 分流
        │     Error/Aborted  → TurnEnd + AgentEnd + return
        │     Length         → fail_tool_calls_from_truncated_message（全失败，不执行）
        │     Stop/Deferred  → 没有工具，跳出
        │     ToolUse        → execute_tool_calls
        │
        ├─ ④ execute_tool_calls()           顺序 or 并行
        ├─ ⑤ after_tool_results()            hook
        ├─ ⑥ emit TurnEnd
        ├─ ⑦ prepare_next_turn()             hook（可换 model/context）
        ├─ ⑧ should_stop_after_turn()?       → AgentEnd + return Completed
        ├─ ⑨ drain_steering()                再取一次
        └─ ⑩ 取消检查（有工具时补一条 Aborted 收尾）
   │
   ├─ ⑪ drain_follow_up()?  非空 → pending_messages = follow_ups，回 outer
   └─ break → emit AgentEnd → Completed
```

#### 六个入口函数

```rust
pub async fn run_agent_loop(
    prompts: Vec<AgentMessage>,
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: StreamFn,
) -> Result<NewMessages, AgentError> {
    run_agent_loop_with_stream(prompts, context, config, emit, stream_fn.into()).await
}
pub async fn run_agent_loop_continue(
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: StreamFn,
) -> Result<NewMessages, AgentError> {
    run_agent_loop_continue_with_stream(context, config, emit, stream_fn.into()).await
}
pub async fn run_agent_loop_from_assistant(
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: StreamFn,
) -> Result<NewMessages, AgentError> {
    run_agent_loop_from_assistant_with_stream(context, config, emit, stream_fn.into()).await
}

//上面这三个就是穿透了一下，所以还是得看具体的
```
#### run_agent_loop_with_stream
``` rust
pub async fn run_agent_loop_with_stream(
    prompts: Vec<AgentMessage>,//疑似是消息？或者是历史消息？
    context: AgentContext,//调用方快照
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,//反正就是一个输出东西的端口
    stream_fn: StreamSource,
) -> Result<NewMessages, AgentError> {
    let mut new_messages: Vec<AgentMessage> = prompts.clone();
    // The caller transferred ownership. Only prompts need a separate copy for
    // the returned additions; the existing history can move into the loop.
    let mut current_context = context;
    current_context.messages.extend(prompts);

    emit_event(&emit, AgentEvent::AgentStart).await;
    emit_event(&emit, AgentEvent::TurnStart).await;
    for prompt in &new_messages {
        emit_event(
            &emit,
            AgentEvent::MessageStart {
                message_id: None,
                message: prompt.clone(),
            },
        )
        .await;
        emit_event(
            &emit,
            AgentEvent::MessageEnd {
                message_id: None,
                message: prompt.clone(),
            },
        )
        .await;
    }

    //所以其实这个方法就是继续包一层，核心循环还是run_loop
    run_loop(
        &mut current_context,
        &mut new_messages,
        &config,
        &emit,
        &stream_fn,
        None,
    )
    .await?;
    Ok(new_messages)
}
```

#### run_agent_loop_continue_with_stream
``` rust run_agent_loop_continue_with_stream
/// 相比 run_agent_loop_with_stream，
/// 这个方法不需要 prompts，
/// 直接从 context.messages.last() 继续。
pub async fn run_agent_loop_continue_with_stream(
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: StreamSource,
) -> Result<NewMessages, AgentError> {
    if context.messages.is_empty() {
        return Err(AgentError::State(
            "cannot continue: no messages in context".into(),
        ));
    }
    if context.messages.last().unwrap().is_assistant() {
        return Err(AgentError::State(
            "cannot continue from message role: assistant".into(),
        ));
    }

    let mut new_messages: Vec<AgentMessage> = Vec::new();
    let mut current_context = context;

    emit_event(&emit, AgentEvent::AgentStart).await;
    emit_event(&emit, AgentEvent::TurnStart).await;

    run_loop(
        &mut current_context,
        &mut new_messages,
        &config,
        &emit,
        &stream_fn,
        None,
    )
    .await?;
    Ok(new_messages)
}
```

#### run_agent_loop_from_assistant_with_stream
``` rust run_agent_loop_from_assistant_with_stream
pub async fn run_agent_loop_from_assistant_with_stream(
    context: AgentContext,
    config: AgentLoopConfig,
    emit: Arc<dyn AgentEmitter>,
    stream_fn: StreamSource,
) -> Result<NewMessages, AgentError> {
    let mut current_context = context;
    let Some(AgentMessage::Assistant(assistant)) = current_context.messages.last().cloned() else {
        return Err(AgentError::State(
            "cannot continue from an assistant whose tools already ran: the last message is not an              assistant message"
                .into(),
        ));
    };
    let mut new_messages: Vec<AgentMessage> = Vec::new();

    emit_event(&emit, AgentEvent::AgentStart).await;
    // The turn whose tools are about to run is the current turn.
    emit_event(&emit, AgentEvent::TurnStart).await;

    ///这里会继续跑上一个 assistant 里发出的工具调用请求
    run_loop(
        &mut current_context,
        &mut new_messages,
        &config,
        &emit,
        &stream_fn,
        Some(*assistant),
    )
    .await?;
    Ok(new_messages)
}
```

#### run_loop
``` rust
async fn run_loop(
    current_context: &mut AgentContext,
    new_messages: &mut Vec<AgentMessage>,
    config: &AgentLoopConfig,
    emit: &Arc<dyn AgentEmitter>,
    stream_fn: &StreamSource,
    pending_assistant: Option<AssistantMessage>,//一般是上一个的ai发送的工具调用请求，用来如果有的话，那就用
) -> Result<LoopOutcome, AgentError> {
    let mut pending_assistant = pending_assistant;
    let mut provider_cache = ProviderMessageCache::new();
    let mut first_turn = true;
    // Check for steering messages at start (user may have typed while waiting).
    //取出用户在 agent 运行期间输入的话 
    let mut pending_messages = drain_steering(config).await;

    // Outer loop: continues when queued follow-up messages arrive after the
    // agent would otherwise stop.
    loop {
        let mut has_more_tool_calls = true;

        // Inner loop: process tool calls and steering messages.
        while has_more_tool_calls || !pending_messages.is_empty() {
            if !first_turn {
                emit_event(emit, AgentEvent::TurnStart).await;
            } else {
                first_turn = false;
            }

            // Inject pending (steering/follow-up) messages before the next LLM call.
            //把排队中的消息转换成一条“完整消息事件”，并将其追加到历史中
            if !pending_messages.is_empty() {
                // Steering/follow-up hooks may return any AgentMessage, not
                // only append-safe user messages. In particular, an injected
                // ToolResult can be orphaned; the full converter is responsible
                // for repairing/filtering that history. Do not feed such a
                // suffix through the incremental converter.
                // 让之前的缓存失效
                provider_cache.invalidate();
                for message in pending_messages.drain(..) {
                    emit.emit_injected(AgentEvent::MessageStart {
                        message_id: None,
                        message: message.clone(),
                    })
                    .await;
                    emit_event(
                        emit,
                        AgentEvent::MessageEnd {
                            message_id: None,
                            message: message.clone(),
                        },
                    )
                    .await;
                    current_context.messages.push(message.clone());
                    new_messages.push(message);
                }
            }

            // Stream the assistant response — unless the caller handed us one
            // whose tools still have to run.

            //message就是新返回的增量的东西
            let message = match pending_assistant.take() {
                Some(message) => message,
                None => {
                    //stream_assistant_response 发送一次模型请求，再把流式响应逐条收拢成一条完整的 AssistantMessage，同时把每个 delta 转成 AgentEvent 发给 UI，最后把这条消息写进 context.messages。
                    // 等于这里其实就是哪个主要的链路。
                    let message = stream_assistant_response(
                        current_context,
                        config,
                        &mut provider_cache,
                        emit,
                        stream_fn,
                    )
                    .await?;
                    new_messages.push(AgentMessage::Assistant(Box::new(message.clone())));
                    message
                }
            };

            if matches!(message.stop_reason, StopReason::Error | StopReason::Aborted) {
                let am = AgentMessage::Assistant(Box::new(message.clone()));
                emit_event(
                    emit,
                    AgentEvent::TurnEnd {
                        message: am,
                        tool_results: Vec::new(),
                        pending_messages: pending_count(config),
                    },
                )
                .await;
                emit_event(
                    emit,
                    AgentEvent::AgentEnd {
                        messages: new_messages.clone(),
                    },
                )
                .await;
                return Ok(LoopOutcome::from_stop(message.stop_reason));
            }

            // Collect tool calls (in content order = source/ordinal order).
            //判断新返回的这个里面有没有工具调用请求，如果有就收集起来，后续会去执行这些工具调用。
            let tool_calls: Vec<ToolCall> = message
                .content
                .iter()
                .filter_map(|c| match c {
                    Content::ToolCall(tc) => Some(tc.clone()),
                    _ => None,
                })
                .collect();

            let mut tool_results: Vec<ToolResultMessage> = Vec::new();
            has_more_tool_calls = false;
            if !tool_calls.is_empty() {
                let batch = if matches!(message.stop_reason, StopReason::Length) {
                    // Truncate-fail invariant: Length → fail ALL without executing.
                    fail_tool_calls_from_truncated_message(&tool_calls, emit).await?
                } else {
                    execute_tool_calls(current_context, &message, &tool_calls, config, emit).await?
                };
                tool_results.extend(batch.messages);
                has_more_tool_calls = !batch.terminate;

                for result in &tool_results {
                    let am = AgentMessage::ToolResult(Box::new(result.clone()));
                    current_context.messages.push(am.clone());
                    new_messages.push(am);
                }
            }

            if !tool_results.is_empty() {
                if let Some(upd) = after_tool_results(
                    config,
                    &message,
                    &tool_results,
                    current_context,
                    new_messages,
                )
                .await
                {
                    if let Some(ctx) = upd.context {
                        *current_context = ctx;
                        provider_cache.invalidate();
                    }
                }
            }

            let am = AgentMessage::Assistant(Box::new(message.clone()));
            emit_event(
                emit,
                AgentEvent::TurnEnd {
                    message: am,
                    tool_results: tool_results.clone(),
                    pending_messages: pending_count(config),
                },
            )
            .await;

            // prepareNextTurn: replace context if provided. (Model/thinking swaps
            // are owned by Agent; run_loop borrows config immutably for hook
            // stability. M2 tests exercise context replacement only.)
            if let Some(upd) = prepare_next_turn(
                config,
                &message,
                &tool_results,
                current_context,
                new_messages,
            )
            .await
            {
                if let Some(ctx) = upd.context {
                    *current_context = ctx;
                    provider_cache.invalidate();
                }
            }

            if should_stop_after_turn(
                config,
                &message,
                &tool_results,
                current_context,
                new_messages,
            )
            .await
                && !(config.signal.is_cancelled() && !tool_calls.is_empty())
            {
                emit_event(
                    emit,
                    AgentEvent::AgentEnd {
                        messages: new_messages.clone(),
                    },
                )
                .await;
                return Ok(LoopOutcome::Completed);
            }

            // Retain steering queued during the tool batch even on abort. A
            // cancelled tool continuation must end with a NEW terminal assistant:
            // public callers return messages, not LoopOutcome, and the harness
            // derives/persists its authoritative outcome from that assistant.
            pending_messages = drain_steering(config).await;
            if config.signal.is_cancelled() && !tool_calls.is_empty() {
                emit_event(emit, AgentEvent::TurnStart).await;
                let aborted = AgentMessage::Assistant(Box::new(AssistantMessage::terminal(
                    message.api.clone(),
                    message.provider.clone(),
                    message.model.clone(),
                    StopReason::Aborted,
                    "Operation aborted",
                    crate::clock::now_ms(),
                )));
                // Do not call a provider just to manufacture an abort, or mutate
                // the original tool-call assistant and its settled tool results.
                let queued_count = pending_messages.len();
                for (ordinal, message) in pending_messages
                    .drain(..)
                    .chain(std::iter::once(aborted.clone()))
                    .enumerate()
                {
                    let start = AgentEvent::MessageStart {
                        message_id: None,
                        message: message.clone(),
                    };
                    if ordinal < queued_count {
                        emit.emit_injected(start).await;
                    } else {
                        emit_event(emit, start).await;
                    }
                    current_context.messages.push(message.clone());
                    new_messages.push(message.clone());
                    emit_event(
                        emit,
                        AgentEvent::MessageEnd {
                            message_id: None,
                            message,
                        },
                    )
                    .await;
                }
                emit_event(
                    emit,
                    AgentEvent::TurnEnd {
                        message: aborted,
                        tool_results: Vec::new(),
                        // 上游新加的 abort 收尾路径也要带上排队计数，否则
                        // 远程 UI 在这条路径上看到的是「没有排队」。
                        pending_messages: pending_count(config),
                    },
                )
                .await;
                emit_event(
                    emit,
                    AgentEvent::AgentEnd {
                        messages: new_messages.clone(),
                    },
                )
                .await;
                return Ok(LoopOutcome::Aborted);
            }
        }

        // Agent would stop here. Check for follow-up messages.
        let follow_ups = drain_follow_up(config).await;
        if !follow_ups.is_empty() {
            pending_messages = follow_ups;
            continue;
        }
        break;
    }

    emit_event(
        emit,
        AgentEvent::AgentEnd {
            messages: new_messages.clone(),
        },
    )
    .await;
    Ok(LoopOutcome::Completed)
}
```

##### ProviderMessageCache 
``` rust
// agent_loop.rs:630
struct ProviderMessageCache {
    initialized: bool,           // 缓存里有没有可信的全量结果
    source_len: usize,           // 已经转换到 AgentMessage 的第几条
    messages: Vec<Message>,      // 转换好的 provider 消息（借用中时是空的）
    has_result_directives: bool, // 历史里有没有 tool-result 过期指令
}
```

#### stream_assistant_response
``` rust
// 在 run_loop 里又有一个loop的，但总的来说，这个方法是用来发起一次模型请求，然后把流式响应逐条收拢成一条完整的 AssistantMessage，同时把每个 delta 转成 AgentEvent 发给 UI，最后把这条消息写进 context.messages。。所以这里的loop是为了拼接流式
async fn stream_assistant_response(
    context: &mut AgentContext,
    config: &AgentLoopConfig,
    provider_cache: &mut ProviderMessageCache,
    emit: &Arc<dyn AgentEmitter>,
    stream_fn: &StreamSource,
) -> Result<AssistantMessage, AgentError> {
    let mut diagnostics =
        AssistantRequestDiagnostics::new(context.messages.len(), context.tools.len());
    // The incremental path owns the converted provider messages between turns.
    // Moving them into `Context` avoids cloning the full provider history.
    // Neither factory form may retain the borrowed context after opening.
    let cached_messages = provider_cache.take_messages(context, config);
    let cache_enabled =
        config.transform_context.is_none() && config.convert_to_llm_incremental.is_some();
    let llm_messages = if let Some(messages) = cached_messages {
        messages
    } else {
        let transform_started = diagnostics.enabled.then(Instant::now);
        let messages = if let Some(transform) = &config.transform_context {
            let clone_started = diagnostics.enabled.then(Instant::now);
            let messages = context.messages.clone();
            if let Some(started) = clone_started {
                diagnostics.history_clone_ns = AssistantRequestDiagnostics::elapsed_ns(started);
            }
            transform(messages, config.signal.clone()).await
        } else {
            let clone_started = diagnostics.enabled.then(Instant::now);
            let messages = context.messages.clone();
            if let Some(started) = clone_started {
                diagnostics.history_clone_ns = AssistantRequestDiagnostics::elapsed_ns(started);
            }
            messages
        };
        if let Some(started) = transform_started {
            diagnostics.transform_ns = AssistantRequestDiagnostics::elapsed_ns(started);
        }
        let convert_started = diagnostics.enabled.then(Instant::now);
        let converted = (config.convert_to_llm)(messages).await;
        provider_cache.has_result_directives = converted
            .iter()
            .any(crate::tool_result_context::has_directive);
        if let Some(started) = convert_started {
            diagnostics.convert_ns = AssistantRequestDiagnostics::elapsed_ns(started);
        }
        converted
    };
    diagnostics.llm_messages = llm_messages.len();

    let context_build_started = diagnostics.enabled.then(Instant::now);
    let mut llm_context = rpi_ai::types::Context {
        system_prompt: if context.system_prompt.is_empty() {
            None
        } else {
            Some(context.system_prompt.clone())
        },
        messages: llm_messages,
        tools: context.tools.iter().map(|t| t.schema().clone()).collect(),
    };
    if let Some(started) = context_build_started {
        diagnostics.context_build_ns = AssistantRequestDiagnostics::elapsed_ns(started);
    }

    // Resolve API key: getApiKey(provider) ?? config.api_key.
    let resolved_api_key = if let Some(get_key) = &config.get_api_key {
        get_key(&config.model.provider)
            .await
            .or_else(|| config.api_key.clone())
    } else {
        config.api_key.clone()
    };

    let opts = config.to_stream_options(resolved_api_key);
    let stream_open_started = diagnostics.enabled.then(Instant::now);
    let projection = provider_cache
        .has_result_directives
        .then(|| crate::tool_result_context::Projection::apply(&mut llm_context.messages));
    let mut response = stream_fn.open(&config.model, &llm_context, &opts).await;
    if cache_enabled {
        if let Some(projection) = projection {
            projection.restore(&mut llm_context.messages);
        }
        provider_cache.source_len = context.messages.len();
        provider_cache.restore_messages(std::mem::take(&mut llm_context.messages));
    }
    if let Some(started) = stream_open_started {
        diagnostics.stream_open_ns = AssistantRequestDiagnostics::elapsed_ns(started);
        diagnostics.stream_started = Some(Instant::now());
    }

    let mut added_partial = false;
    let mut first_poll = true;

    loop {
        let poll_started = diagnostics.enabled.then(Instant::now);
        let next = response.next().await;
        let poll_ns = poll_started.map(AssistantRequestDiagnostics::elapsed_ns);
        let Some(event) = next else {
            break;
        };
        let event_started = diagnostics.enabled.then(Instant::now);
        if diagnostics.enabled {
            diagnostics.provider_events += 1;
            if first_poll {
                diagnostics.first_poll_ns = poll_ns.unwrap_or_default();
                if let Some(stream_started) = diagnostics.stream_started {
                    diagnostics.first_event_ns =
                        AssistantRequestDiagnostics::elapsed_ns(stream_started);
                }
                first_poll = false;
            }
        }
        match &event {
            AssistantMessageEvent::Start { partial } => {
                let am = AgentMessage::Assistant(Box::new((**partial).clone()));
                context.messages.push(am.clone());
                added_partial = true;
                diagnostics
                    .emit_agent_event(
                        emit,
                        AgentEvent::MessageStart {
                            message_id: None,
                            message: am,
                        },
                    )
                    .await;
            }
            AssistantMessageEvent::TextStart { partial, .. }
            | AssistantMessageEvent::TextDelta { partial, .. }
            | AssistantMessageEvent::TextEnd { partial, .. }
            | AssistantMessageEvent::ThinkingStart { partial, .. }
            | AssistantMessageEvent::ThinkingDelta { partial, .. }
            | AssistantMessageEvent::ThinkingEnd { partial, .. }
            | AssistantMessageEvent::ToolCallStart { partial, .. }
            | AssistantMessageEvent::ToolCallDelta { partial, .. }
            | AssistantMessageEvent::ToolCallEnd { partial, .. } => {
                if added_partial {
                    // No `context.messages` update here: nothing reads it between
                    // deltas (`transform_context`/`convert_to_llm` ran before this
                    // loop), and `Start` already pushed the slot while the
                    // terminal arm replaces it with the finalized message. Keeping
                    // the old `*last = am.clone()` copied the whole growing message
                    // once per delta for no observable effect.
                    diagnostics
                        .emit_agent_event(
                            emit,
                            AgentEvent::MessageUpdate {
                                message_id: None,
                                // `Arc` bump, not a deep clone: this fires once per
                                // streaming delta, and the provider already built the
                                // snapshot it hands us.
                                message: Arc::clone(partial),
                                assistant_message_event: Box::new(event),
                            },
                        )
                        .await;
                }
            }
            AssistantMessageEvent::Done { .. } | AssistantMessageEvent::Error { .. } => {
                let final_message = response.result().await.map_err(|_| {
                    AgentError::Provider(
                        "assistant-message event stream ended without a terminal event".into(),
                    )
                })?;
                let am = AgentMessage::Assistant(Box::new(final_message.clone()));
                if added_partial {
                    if let Some(last) = context.messages.last_mut() {
                        *last = am.clone();
                    }
                } else {
                    context.messages.push(am.clone());
                    diagnostics
                        .emit_agent_event(
                            emit,
                            AgentEvent::MessageStart {
                                message_id: None,
                                message: am.clone(),
                            },
                        )
                        .await;
                }
                if let Some(hooks) = &config.provider_hooks {
                    hooks
                        .after_response_async(&config.model, &final_message)
                        .await;
                }
                diagnostics
                    .emit_agent_event(
                        emit,
                        AgentEvent::MessageEnd {
                            message_id: None,
                            message: am,
                        },
                    )
                    .await;
                if let Some(started) = event_started {
                    diagnostics.fold_ns += AssistantRequestDiagnostics::elapsed_ns(started);
                }
                return Ok(final_message);
            }
        }
        if let Some(started) = event_started {
            diagnostics.fold_ns += AssistantRequestDiagnostics::elapsed_ns(started);
        }
    }

    // Stream ended without a terminal event — finalize from result() (TS has the
    // same fallback).
    let final_message = response.result().await.map_err(|_| {
        AgentError::Provider("assistant-message event stream ended without a terminal event".into())
    })?;
    let am = AgentMessage::Assistant(Box::new(final_message.clone()));
    if added_partial {
        if let Some(last) = context.messages.last_mut() {
            *last = am.clone();
        }
    } else {
        context.messages.push(am.clone());
        diagnostics
            .emit_agent_event(
                emit,
                AgentEvent::MessageStart {
                    message_id: None,
                    message: am.clone(),
                },
            )
            .await;
    }
    if let Some(hooks) = &config.provider_hooks {
        hooks
            .after_response_async(&config.model, &final_message)
            .await;
    }
    diagnostics
        .emit_agent_event(
            emit,
            AgentEvent::MessageEnd {
                message_id: None,
                message: am,
            },
        )
        .await;
    Ok(final_message)
}
```
