//! Turn execution: model exchange, tool dispatch, cancellation, and settlement.
use super::background::{self, BackgroundRuntime};
use super::capabilities;
use super::{
    is_recoverable_llm_error, normalize_reply_text, HostCommand, HostRuntime, KERNEL_VERSION,
    MAX_RETRY_ATTEMPTS, PROTOCOL_VERSION,
};
use crate::aja::{AjaSpawnRequest, DispatchRequest, MAX_TASK_TEXT_BYTES};
use crate::config::ProviderKind;
use crate::context::{apply_tool_exchange, project_window};
use crate::hands::{activity_label, format_local_unix, Hands, ANSWER_WITH_RECEIPT};
use crate::http::truncate_utf8;
use crate::llm::{expire_tool_images, tool_messages, ToolCall, ToolOutput, MIN_WINDOW_BYTES};
use crate::runtime::recall;
use crate::state::{self, concern, watch};
use crate::tool::{ToolSpec, ToolTarget};
use eja_core::{Fact, Id, Outcome};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::{atomic::Ordering, mpsc, Arc};
use std::time::{Duration, Instant};

impl HostRuntime {
    fn drain_turn_commands(&mut self) {
        self.drain_commands(true);
        if self.shutting_down {
            return;
        }
        if self
            .next_wake_delay()
            .is_ok_and(|delay| delay.is_some_and(|delay| delay.is_zero()))
        {
            if let Err(err) = self.tick_watches(true) {
                self.emit_error(err);
            }
        }
        let _ = self.drain_aja_completions();
    }

    // Keep journal and command handling on the host thread while external I/O waits.
    pub(super) fn wait_during_turn<T: Send>(
        &mut self,
        work: impl FnOnce() -> T + Send,
    ) -> Result<T, String> {
        std::thread::scope(|scope| {
            let (done, result) = mpsc::sync_channel(1);
            let worker = std::thread::Builder::new()
                .spawn_scoped(scope, move || {
                    let _ = done.send(work());
                })
                .map_err(|err| format!("无法启动回合执行线程: {err}"))?;
            let value = loop {
                self.drain_turn_commands();
                match result.recv_timeout(Duration::from_millis(25)) {
                    Ok(value) => break Some(value),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break None,
                }
            };
            let _ = worker.join();
            self.drain_turn_commands();
            value.ok_or_else(|| "回合执行线程异常退出".into())
        })
    }

    pub(super) fn dispatch_aja(
        &mut self,
        trigger_id: Id,
        args: &Value,
    ) -> eja_core::Result<ToolOutput> {
        let request = DispatchRequest::deserialize(args)
            .map_err(|err| eja_core::Error::Invalid(format!("dispatch 参数无效：{err}")))?;
        let title = request.title.trim().to_string();
        let goal = request.goal.trim().to_string();
        let mut context = request.context.unwrap_or_default().trim().to_string();
        if title.is_empty() || goal.is_empty() {
            return Err(eja_core::Error::Invalid(
                "dispatch 需要非空的 title 和 goal".into(),
            ));
        }
        if title.len() > 256 || goal.len() + context.len() > MAX_TASK_TEXT_BYTES {
            return Err(eja_core::Error::Invalid("后台任务标题或上下文过长".into()));
        }
        if trigger_id > 0 {
            let trigger = self.eja.read(trigger_id)?;
            let fact = serde_json::to_string(&trigger.fact)
                .map_err(|err| eja_core::Error::Storage(err.to_string()))?;
            let base_len = "目标：\n任务详情：\n".len() + title.len() + goal.len();
            let reserve = 512usize;
            let window = self.config.window_max_bytes();
            let header = format!(
                "\n\n本轮触发事实 #{trigger_id}（完整对话可在共享日志中用 read/search 查阅）：\n"
            );
            let used = base_len + context.len() + reserve;
            if window > used + header.len() + 64 {
                context.push_str(&header);
                context.push_str(&truncate_utf8(&fact, window - used - header.len()));
            } else if window > used + 64 {
                context.push_str(&format!(
                    "\n\n本轮触发事实：#{trigger_id}（可用 read 读取）"
                ));
            }
        }
        let Some((provider, model)) = self.config.resolve_judge() else {
            return Err(eja_core::Error::Invalid("尚未配置可用的 LLM 模型".into()));
        };
        let (provider, model) = (provider.clone(), model.to_string());
        let worker_tools = self
            .hands
            .lock()
            .map(|hands| hands.worker_tools())
            .unwrap_or_default();
        let wake_tx = self.wake_tx.clone();
        let notify_done: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(tx) = &wake_tx {
                let _ = tx.send(Ok(HostCommand::AjaFinished));
            }
        });
        let local_now = self.local_now().unwrap_or_default();
        let system_preamble = format!(
            "数据目录：{}\n本地时区：{}（当前本地时间：{}）",
            self.data_dir.path().display(),
            self.local_tz,
            local_now
        );
        // Keep an unfinished action until the worker's result is recorded in the journal.
        let cause = (trigger_id > 0).then_some(trigger_id);
        let action = self
            .eja
            .transaction(|tx| tx.act_with_cause("dispatch", args.clone(), cause))?;
        let background = Arc::new(BackgroundRuntime::new(
            self.core_dir.path().join("subject.db"),
            Arc::clone(&self.hands),
            self.sandbox.clone(),
            self.data_dir.clone(),
            Arc::clone(&self.recall),
            provider.kind.clone(),
            &worker_tools,
            Arc::clone(&self.emit),
            action.id,
        ));
        let tool_runner = background.runner();
        let summary = self.ajas.spawn(
            action.id,
            AjaSpawnRequest {
                title,
                goal,
                context: (!context.is_empty()).then_some(context),
                max_steps: request.max_steps,
                window_bytes: self.config.window_max_bytes(),
                provider,
                model,
                system_preamble,
                tools: worker_tools,
                brain: Arc::clone(&self.brain),
                tool_runner,
                emit: Arc::clone(&self.emit),
                notify_done,
            },
        );
        match summary {
            Ok(summary) => Ok(ToolOutput::Value(json!({
                "status": "dispatched",
                "aja_id": summary.id,
                "title": summary.title,
                "max_steps": summary.max_steps
            }))),
            Err(message) => {
                self.eja
                    .finish(action.id, Outcome::Failed(message.clone()))?;
                Ok(ToolOutput::Value(json!({ "error": message })))
            }
        }
    }

    pub(super) fn aja_status(&self, id: Option<Id>) -> eja_core::Result<ToolOutput> {
        Ok(ToolOutput::Value(match id {
            Some(id) => {
                let trace = background::task_trace(&self.eja, id)
                    .map_err(|err| eja_core::Error::Storage(err.to_string()))?;
                match (self.ajas.get(id), trace) {
                    (Some(aja), Some(trace)) => json!({ "aja": aja, "trace": trace }),
                    (Some(aja), None) => json!({ "aja": aja }),
                    (None, Some(trace)) => json!({ "aja_id": id, "trace": trace }),
                    (None, None) => json!({ "error": format!("未找到 aja #{id}") }),
                }
            }
            None => json!({ "ajas": self.ajas.summaries() }),
        }))
    }

    pub(super) fn run_turn(&mut self, proactive: bool, trigger_id: Id) -> bool {
        self.drain_turn_commands();
        self.set_status("thinking", "思考中…");
        self.refresh_capabilities(false);
        let window_max_bytes = self.config.window_max_bytes();
        let max_steps = self.config.max_steps();
        let setup = (|| -> Result<_, (bool, String)> {
            let Some((provider, model)) = self.config.resolve_judge() else {
                return Err((true, "请先在设置中配置可用的 LLM Provider 与主模型".into()));
            };
            let (provider, model) = (provider.clone(), model.to_string());
            if window_max_bytes < MIN_WINDOW_BYTES {
                return Err((
                    true,
                    format!(
                        "上下文窗口至少需要 {MIN_WINDOW_BYTES} 字节。请调整设置，当前请求已保留。"
                    ),
                ));
            }
            let head = self
                .eja
                .revision()
                .map_err(|err| (false, format!("读取日志版本失败: {err}")))?;
            let turn = state::begin_turn(&self.eja, trigger_id, head)
                .map_err(|err| (false, format!("保存回合起点失败: {err}")))?;
            let mut next_anchor = self.anchor;
            let messages =
                project_window(&self.eja, &mut next_anchor, head, window_max_bytes, turn)
                    .map_err(|err| (false, format!("构建日志窗口失败: {err}")))?;
            self.persist_anchor(next_anchor)
                .map_err(|err| (false, err))?;
            Ok((provider, model, messages, head, turn))
        })();
        let (provider, model, mut messages, policy_head, turn) = match setup {
            Ok(ready) => ready,
            Err((clear_retry, msg)) => {
                if clear_retry {
                    self.clear_retry();
                }
                self.emit_error(msg);
                self.set_status("idle", "在线");
                return false;
            }
        };
        let data_dir_str = self.data_dir.path().display().to_string();
        let local_now = self.local_now();
        let system = crate::prompt::executive_prompt(crate::prompt::Grounding {
            kernel_version: KERNEL_VERSION,
            protocol_version: PROTOCOL_VERSION,
            resources_dir: self.resources_dir.as_deref(),
            data_dir: &data_dir_str,
            local_tz: &self.local_tz,
            local_now: local_now.as_deref(),
        });

        let mut completed = false;
        let mut fatal_error: Option<String> = None;
        let mut recoverable = false;
        let mut search_turn = (!proactive).then(|| recall::SearchTurn::new(policy_head));
        for _ in 0..max_steps {
            self.drain_turn_commands();
            if self.cancelled() {
                break;
            }
            self.set_status("thinking", "思考中…");
            self.refresh_capabilities(false);
            self.poll_oauth_events();
            let tools = self
                .hands
                .lock()
                .map(|hands| hands.tools(search_turn.is_some()))
                .unwrap_or_default();
            let brain = Arc::clone(&self.brain);
            let emit = Arc::clone(&self.emit);
            let cancel = Arc::clone(&self.cancel);
            let result = self.wait_during_turn(|| {
                brain.complete_streaming(
                    &provider,
                    &model,
                    &system,
                    &messages,
                    &tools,
                    &mut |delta| {
                        if !proactive && !delta.is_empty() && !cancel.load(Ordering::Relaxed) {
                            emit(json!({ "event": "delta", "text": delta }));
                        }
                    },
                    &cancel,
                )
            });
            if self.cancelled() {
                break;
            }
            let reply = match result.and_then(|reply| reply) {
                Ok(r) => r,
                Err(err) => {
                    recoverable = is_recoverable_llm_error(&err);
                    fatal_error = Some(err);
                    break;
                }
            };
            expire_tool_images(&mut messages, &provider.kind);

            let answer = match (reply.calls.as_slice(), &search_turn) {
                ([], _) => Some((reply.text.as_str(), None)),
                ([call], Some(trace)) if call.name == ANSWER_WITH_RECEIPT => call.args["text"]
                    .as_str()
                    .zip(call.args["receipt"].as_i64())
                    .filter(|(text, id)| !text.trim().is_empty() && trace.received(*id))
                    .map(|(text, id)| (text, Some(id))),
                _ => None,
            };
            if let Some((text, receipt)) = answer {
                let text = normalize_reply_text(text, proactive);
                if let Err(err) = state::complete_turn(&self.eja, trigger_id, text) {
                    fatal_error = Some(format!("保存回合结算状态失败: {err}"));
                    break;
                }
                if let (Some(trace), Some(receipt)) = (&search_turn, receipt) {
                    if let Err(err) = self.recall_lock().and_then(|mut recall| {
                        recall.learn(&self.eja, trigger_id, trace, receipt, &provider.kind)
                    }) {
                        self.emit_error(format!("保存检索策略失败: {err}"));
                    }
                }
                if proactive && !text.is_empty() {
                    (self.emit)(json!({ "event": "notify", "title": "eja", "body": text }));
                }
                completed = true;
                break;
            }

            let step_journal_head = match self.eja.revision() {
                Ok(rev) => rev,
                Err(err) => {
                    fatal_error = Some(err.to_string());
                    break;
                }
            };
            if let Some(trace) = &mut search_turn {
                trace.batch += 1;
            }
            let step = tool_messages(&provider.kind, reply, window_max_bytes, |call, budget| {
                self.drain_turn_commands();
                if self.cancelled() {
                    return Err("回合已中止".into());
                }
                self.refresh_capabilities(false);
                self.set_status("thinking", activity_label(&call.name));
                match self.execute_tool_call(
                    call,
                    &tools,
                    &provider.kind,
                    budget,
                    search_turn.as_mut(),
                    trigger_id,
                ) {
                    Err(eja_core::Error::Invalid(msg)) => {
                        Ok(ToolOutput::Value(json!({"error":msg})))
                    }
                    result => result.map_err(|err| err.to_string()),
                }
            });
            let mut anchor = self.anchor;
            let applied = step.and_then(|step| {
                apply_tool_exchange(
                    step,
                    &mut messages,
                    &self.eja,
                    &mut anchor,
                    step_journal_head,
                    turn,
                    window_max_bytes,
                )
                .map_err(|err| format!("重投影日志窗口失败: {err}"))?;
                self.persist_anchor(anchor)
            });
            if let Err(err) = applied {
                fatal_error = Some(err);
                break;
            }
        }

        if let Some(trace) = &search_turn {
            if let Err(err) = self
                .recall_lock()
                .and_then(|recall| recall.settle(&self.eja, trace))
            {
                self.emit_error(format!("更新检索策略失败: {err}"));
            }
        }
        if completed {
            self.clear_retry();
        } else if self.cancelled() {
            self.clear_retry();
            completed = state::complete_turn(&self.eja, trigger_id, "").is_ok();
        } else if let Some(err) = fatal_error {
            if recoverable && self.retry_attempts < MAX_RETRY_ATTEMPTS {
                let delay_secs = 5u64 * 3u64.pow(u32::from(self.retry_attempts));
                self.retry_attempts += 1;
                self.retry_at = Some(Instant::now() + Duration::from_secs(delay_secs));
            } else {
                self.clear_retry();
                completed = state::complete_turn(&self.eja, trigger_id, "").is_ok();
            }
            self.emit_error(format!("执行回合失败: {err}"));
        } else {
            self.clear_retry();
            completed = state::complete_turn(&self.eja, trigger_id, "").is_ok();
            self.emit_error(format!("达到单回合最大步数上限 ({max_steps})，回合已暂停"));
        }
        self.set_status("idle", "在线");
        if completed {
            if let Ok(mut recall) = self.recall_lock() {
                recall.warm(&self.eja);
            }
        }
        completed
    }

    fn execute_tool_call(
        &mut self,
        call: &ToolCall,
        tools: &[ToolSpec],
        provider: &ProviderKind,
        budget: usize,
        trace: Option<&mut recall::SearchTurn>,
        trigger_id: Id,
    ) -> eja_core::Result<ToolOutput> {
        match call.name.as_str() {
            "search" => self
                .recall_lock()?
                .search(
                    &self.eja,
                    call.args["cue"].as_str().unwrap_or("").trim(),
                    provider,
                    budget,
                    trace,
                )
                .map(ToolOutput::Value),
            ANSWER_WITH_RECEIPT if trace.is_some() => Err(eja_core::Error::Invalid(
                "请单独提交非空回复，并提供本回合检索已返回的已观测回执 ID".into(),
            )),
            "keep" => {
                let text = call.args["text"].as_str().unwrap_or("").trim();
                let checker = match call.args.get("checker") {
                    None | Some(Value::Null) => None,
                    Some(value) => {
                        let name = value.as_str().ok_or_else(|| {
                            eja_core::Error::Invalid("checker 需要规则名称".into())
                        })?;
                        watch::registered_check(&self.eja, name)?;
                        Some(name)
                    }
                };
                concern::keep_with_check(&self.eja, call.args["concern"].as_i64(), text, checker)
                    .map(|entry| {
                        let Fact::Kept { concern, .. } = entry.fact else {
                            unreachable!()
                        };
                        ToolOutput::Value(
                            json!({"status":"kept", "concern":concern, "fact_id":entry.id}),
                        )
                    })
            }
            "release" => match call.args["concern"].as_i64() {
                Some(id) => {
                    let witness = call.args["witness_fact_id"].as_i64();
                    concern::release_with_witness(&self.eja, id, witness).map(|entry| {
                        let Fact::Released {
                            concern,
                            witness_fact_id,
                        } = entry.fact
                        else {
                            unreachable!()
                        };
                        ToolOutput::Value(json!({
                            "status": "released",
                            "concern": concern,
                            "fact_id": entry.id,
                            "witness_fact_id": witness_fact_id
                        }))
                    })
                }
                None => Err(eja_core::Error::Invalid("release 需要整数 concern".into())),
            },
            "read" => match call.args["fact"].as_i64() {
                Some(id) => {
                    let offset = call.args["offset"].as_u64().unwrap_or(0) as usize;
                    self.eja.evidence(id).map(|ev| ToolOutput::Read(ev, offset))
                }
                None => Err(eja_core::Error::Invalid("read 需要整数 fact".into())),
            },
            "dispatch" => self.dispatch_aja(trigger_id, &call.args),
            "aja_status" => self.aja_status(call.args["aja_id"].as_i64()),
            "aja_cancel" => match call.args["aja_id"].as_i64() {
                Some(id) => {
                    let ok = self.ajas.cancel(id);
                    Ok(ToolOutput::Value(json!({ "aja_id": id, "cancelled": ok })))
                }
                None => Err(eja_core::Error::Invalid(
                    "aja_cancel 需要整数 aja_id".into(),
                )),
            },
            other => {
                let spec = tools
                    .iter()
                    .find(|tool| tool.target != ToolTarget::Kernel && tool.name == other)
                    .ok_or_else(|| eja_core::Error::Invalid(format!("未知工具: {other}")))?;
                let prepared = match spec.target {
                    ToolTarget::Capability(generation) => Some(
                        capabilities::prepare_from_pool(
                            &self.hands,
                            &spec.capability,
                            Some(generation),
                        )
                        .map_err(eja_core::Error::Invalid)?,
                    ),
                    _ => None,
                };
                let acted =
                    self.eja
                        .act(self.eja.revision()?, &spec.capability, call.args.clone())?;
                let execution = match &prepared {
                    Some(call) => {
                        let sandbox = self.sandbox.clone();
                        let data_dir = self.data_dir.clone();
                        self.wait_during_turn(|| {
                            call.execute(
                                &sandbox,
                                &data_dir,
                                &format!("shell-{}", acted.id),
                                &acted.input,
                            )
                        })
                        .unwrap_or_else(|err| Outcome::Unknown(err).into())
                    }
                    None => Hands::execute_host(&acted, &self.eja),
                };
                let receipt = self.eja.finish(acted.id, execution.outcome)?;
                self.update_dead_capabilities();
                let Fact::Returned { outcome, .. } = receipt.fact else {
                    unreachable!()
                };
                if let Some(event) = prepared
                    .as_ref()
                    .and_then(|call| capabilities::changed_event(call, &outcome))
                {
                    (self.emit)(event);
                }
                let value = json!({ "id": receipt.id, "action": acted.id, "outcome": outcome });
                Ok(if execution.images.is_empty() {
                    ToolOutput::Value(value)
                } else {
                    ToolOutput::Images(value, execution.images)
                })
            }
        }
    }

    fn local_now(&self) -> Option<String> {
        self.eja
            .now()
            .ok()
            .map(|ts| format_local_unix(ts.as_unix()))
    }

    fn set_status(&mut self, status: &str, detail: &str) {
        if self.status.0 != status || self.status.1 != detail {
            let phase_changed = self.status.0 != status;
            self.status = (status.to_string(), detail.to_string());
            if phase_changed {
                self.emit_state(None);
            } else {
                (self.emit)(json!({ "event": "activity", "status_detail": detail }));
            }
        }
    }
}
