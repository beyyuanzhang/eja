use crate::config::{ProviderConfig, ProviderKind};
use crate::hands::activity_label;
use crate::http::truncate_utf8;
use crate::llm::{Brain, ToolCall, ToolOutput};
use crate::runtime::EventSink;
use crate::tool::{ToolExecution, ToolSpec};
use eja_core::{Outcome, Timestamp};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

const MAX_HISTORY: usize = 32;
const MAX_RUNNING_AJAS: usize = 4;
const DEFAULT_AJA_MAX_STEPS: u32 = 24;
const MAX_AJA_STEPS: u32 = 48;
const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;
const MAX_SUMMARY_BYTES: usize = 4 * 1024;

pub type AjaToolRunner =
    Arc<dyn Fn(&str, &str, &Value, &Arc<AtomicBool>) -> ToolExecution + Send + Sync>;

#[derive(Debug, Clone, Serialize)]
pub struct AjaSummary {
    pub id: u64,
    pub title: String,
    pub goal: String,
    pub status: String, // "running" | "completed" | "failed" | "cancelled"
    pub detail: String,
    pub step: u32,
    pub max_steps: u32,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AjaCompletion {
    pub id: u64,
    pub title: String,
    pub status: String,
    pub summary: String,
}

pub struct AjaSpawnRequest {
    pub title: String,
    pub goal: String,
    pub context: Option<String>,
    pub max_steps: Option<u32>,
    pub provider: ProviderConfig,
    pub model: String,
    pub system_preamble: String,
    pub tools: Vec<ToolSpec>,
    pub brain: Arc<dyn Brain>,
    pub tool_runner: AjaToolRunner,
    pub emit: EventSink,
    pub notify_done: Arc<dyn Fn() + Send + Sync>,
}

pub struct AjaManager {
    next_id: AtomicU64,
    records: Arc<Mutex<Vec<AjaSummary>>>,
    cancels: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
    completion_tx: Sender<AjaCompletion>,
    completion_rx: Receiver<AjaCompletion>,
}

impl AjaManager {
    pub fn new() -> Self {
        let (completion_tx, completion_rx) = mpsc::channel();
        Self {
            next_id: AtomicU64::new(1),
            records: Arc::new(Mutex::new(Vec::new())),
            cancels: Arc::new(Mutex::new(HashMap::new())),
            completion_tx,
            completion_rx,
        }
    }

    pub fn summaries(&self) -> Vec<AjaSummary> {
        self.records
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn get(&self, id: u64) -> Option<AjaSummary> {
        self.records
            .lock()
            .ok()
            .and_then(|guard| guard.iter().find(|item| item.id == id).cloned())
    }

    pub fn cancel(&self, id: u64) -> bool {
        let flag = self
            .cancels
            .lock()
            .ok()
            .and_then(|guard| guard.get(&id).cloned());
        if let Some(flag) = flag {
            flag.store(true, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        if let Ok(guard) = self.cancels.lock() {
            for flag in guard.values() {
                flag.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn drain_completions(&self) -> Vec<AjaCompletion> {
        let mut out = Vec::new();
        while let Ok(item) = self.completion_rx.try_recv() {
            out.push(item);
        }
        out
    }

    pub fn spawn(&self, req: AjaSpawnRequest) -> Result<AjaSummary, String> {
        if self.records.lock().is_ok_and(|guard| {
            guard.iter().filter(|item| item.status == "running").count() >= MAX_RUNNING_AJAS
        }) {
            return Err(format!("后台任务已达并发上限（{MAX_RUNNING_AJAS}）"));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let max_steps = req
            .max_steps
            .unwrap_or(DEFAULT_AJA_MAX_STEPS)
            .clamp(1, MAX_AJA_STEPS);
        let now = Timestamp::now().as_unix();
        let initial = AjaSummary {
            id,
            title: req.title.clone(),
            goal: req.goal.clone(),
            status: "running".into(),
            detail: "已启动".into(),
            step: 0,
            max_steps,
            started_at: now,
            finished_at: None,
            summary: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.cancels.lock() {
            guard.insert(id, Arc::clone(&cancel));
        }
        if let Ok(mut guard) = self.records.lock() {
            guard.push(initial.clone());
            if guard.len() > MAX_HISTORY {
                let excess = guard.len() - MAX_HISTORY;
                let mut removed = 0usize;
                guard.retain(|item| {
                    if removed < excess && item.status != "running" {
                        removed += 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        (req.emit)(json!({ "event": "aja_update", "aja": initial }));

        let records = Arc::clone(&self.records);
        let cancels = Arc::clone(&self.cancels);
        let completion_tx = self.completion_tx.clone();
        let spawn_emit = Arc::clone(&req.emit);
        let initial_return = initial.clone();

        if let Err(error) = thread::Builder::new()
            .name(format!("aja-{id}"))
            .spawn(move || {
                run_worker(id, max_steps, req, cancel, records, cancels, completion_tx);
            })
        {
            if let Ok(mut guard) = self.records.lock() {
                guard.retain(|item| item.id != id);
            }
            if let Ok(mut guard) = self.cancels.lock() {
                guard.remove(&id);
            }
            (spawn_emit)(json!({ "event": "aja_update_removed", "aja_id": id }));
            let error = format!("后台任务线程创建失败: {error}");
            return Err(error);
        }

        Ok(initial_return)
    }
}

fn update_record(
    records: &Arc<Mutex<Vec<AjaSummary>>>,
    emit: &EventSink,
    id: u64,
    mutate: impl FnOnce(&mut AjaSummary),
) {
    let updated = records.lock().ok().and_then(|mut guard| {
        let entry = guard.iter_mut().find(|item| item.id == id)?;
        mutate(entry);
        Some(entry.clone())
    });
    if let Some(summary) = updated {
        (emit)(json!({ "event": "aja_update", "aja": summary }));
    }
}

fn run_worker(
    id: u64,
    max_steps: u32,
    req: AjaSpawnRequest,
    cancel: Arc<AtomicBool>,
    records: Arc<Mutex<Vec<AjaSummary>>>,
    cancels: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
    completion_tx: Sender<AjaCompletion>,
) {
    let system = format!(
        "你是 eja 派出的后台执行体（aja #{id}）。\n\
        你的职责是在独立上下文中专注完成下方目标，使用可用工具实测验证，完成后直接给出简洁、准确的中文结果摘要（包含关键实测数据、修改的文件路径或命令结果，不要寒暄）。\n\
        {}\n\
        未经工具回执证实的外部动作不得声称已执行。",
        req.system_preamble
    );
    let mut user_prompt = format!("目标：{}\n任务详情：{}", req.title, req.goal);
    if let Some(ctx) = req
        .context
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        user_prompt.push_str("\n\n补充上下文：\n");
        user_prompt.push_str(ctx);
    }

    let mut messages = vec![json!({
        "role": "user",
        "content": user_prompt,
    })];

    let mut final_status = "failed".to_string();
    let mut final_summary = format!("达到最大步数上限 ({max_steps})，任务未收敛。");

    for step in 1..=max_steps {
        if cancel.load(Ordering::Relaxed) {
            final_status = "cancelled".into();
            final_summary = "任务已取消。".into();
            break;
        }
        update_record(&records, &req.emit, id, |item| {
            item.step = step;
            item.detail = format!("思考中… ({step}/{max_steps})");
        });
        let reply = match req.brain.complete_streaming(
            &req.provider,
            &req.model,
            &system,
            &messages,
            &req.tools,
            &mut |_| {},
            &cancel,
        ) {
            Ok(r) => r,
            Err(err) => {
                if cancel.load(Ordering::Relaxed) {
                    final_status = "cancelled".into();
                    final_summary = "任务已取消。".into();
                } else {
                    final_status = "failed".into();
                    final_summary = format!("执行出错：{err}");
                }
                break;
            }
        };

        if reply.calls.is_empty() {
            final_status = "completed".into();
            final_summary = if reply.text.trim().is_empty() {
                "已完成。".into()
            } else {
                truncate_utf8(reply.text.trim(), MAX_SUMMARY_BYTES)
            };
            break;
        }

        let mut results: Vec<(ToolCall, String)> = Vec::with_capacity(reply.calls.len());
        let mut aborted = false;
        for (idx, call) in reply.calls.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                aborted = true;
                break;
            }
            let label = activity_label(&call.name).to_string();
            update_record(&records, &req.emit, id, |item| {
                item.detail = format!("{label} ({step}/{max_steps})");
            });
            let output_tag = format!("aja-{id}-{step}-{idx}");
            let exec = (req.tool_runner)(&call.name, &output_tag, &call.args, &cancel);
            let formatted = match exec.outcome {
                Outcome::Observed(text) => truncate_utf8(&text, MAX_TOOL_OUTPUT_BYTES),
                Outcome::Failed(err) => {
                    format!("[failed] {}", truncate_utf8(&err, MAX_TOOL_OUTPUT_BYTES))
                }
                Outcome::Unknown(err) => {
                    format!("[unknown] {}", truncate_utf8(&err, MAX_TOOL_OUTPUT_BYTES))
                }
            };
            results.push((call.clone(), formatted));
        }
        if aborted || cancel.load(Ordering::Relaxed) {
            final_status = "cancelled".into();
            final_summary = "任务已取消。".into();
            break;
        }

        append_tool_exchange(&req.provider.kind, &mut messages, &reply.text, &results);
    }

    if let Ok(mut guard) = cancels.lock() {
        guard.remove(&id);
    }
    let finished_at = Timestamp::now().as_unix();
    let detail = match final_status.as_str() {
        "completed" => "已完成".to_string(),
        "cancelled" => "已取消".to_string(),
        _ => "执行失败".to_string(),
    };
    update_record(&records, &req.emit, id, |item| {
        item.status = final_status.clone();
        item.detail = detail;
        item.finished_at = Some(finished_at);
        item.summary = Some(final_summary.clone());
    });

    let _ = completion_tx.send(AjaCompletion {
        id,
        title: req.title,
        status: final_status,
        summary: final_summary,
    });
    (req.notify_done)();
}

fn append_tool_exchange(
    kind: &ProviderKind,
    messages: &mut Vec<Value>,
    assistant_text: &str,
    results: &[(ToolCall, String)],
) {
    match kind {
        ProviderKind::OpenAi => {
            let tool_calls: Vec<Value> = results
                .iter()
                .map(|(call, _)| {
                    json!({
                        "id": call.id,
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.args.to_string(),
                        }
                    })
                })
                .collect();
            let mut assistant = json!({
                "role": "assistant",
                "tool_calls": tool_calls,
            });
            if !assistant_text.trim().is_empty() {
                assistant["content"] = Value::String(assistant_text.to_string());
            } else {
                assistant["content"] = Value::Null;
            }
            messages.push(assistant);
            for (call, output) in results {
                let _ = ToolOutput::Value(Value::Null);
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": call.id,
                    "content": output,
                }));
            }
        }
        ProviderKind::Anthropic => {
            let mut content = Vec::new();
            if !assistant_text.trim().is_empty() {
                content.push(json!({ "type": "text", "text": assistant_text }));
            }
            for (call, _) in results {
                content.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": call.args,
                }));
            }
            messages.push(json!({
                "role": "assistant",
                "content": content,
            }));
            let tool_results: Vec<Value> = results
                .iter()
                .map(|(call, output)| {
                    json!({
                        "type": "tool_result",
                        "tool_use_id": call.id,
                        "content": output,
                    })
                })
                .collect();
            messages.push(json!({
                "role": "user",
                "content": tool_results,
            }));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{ModelReply, ToolCall};
    use crate::tool::ToolSpec;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    struct MockWorkerBrain {
        calls: AtomicUsize,
    }

    impl Brain for MockWorkerBrain {
        fn complete(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            _messages: &[Value],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            let turn = self.calls.fetch_add(1, Ordering::Relaxed);
            if turn == 0 {
                Ok(ModelReply {
                    text: String::new(),
                    calls: vec![ToolCall {
                        id: "c1".into(),
                        name: "shell".into(),
                        args: json!({"command": "echo hi"}),
                    }],
                    message: Value::Null,
                })
            } else {
                Ok(ModelReply {
                    text: "后台任务已完成：输出 hi".into(),
                    calls: Vec::new(),
                    message: Value::Null,
                })
            }
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
        ) -> Result<String, String> {
            Ok("ok".into())
        }
    }

    #[test]
    fn aja_runs_in_background_and_delivers_completion_summary() {
        let mgr = AjaManager::new();
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        let done_flag = Arc::new(AtomicBool::new(false));
        let done_clone = Arc::clone(&done_flag);

        let provider = ProviderConfig {
            id: "p1".into(),
            name: "Mock".into(),
            kind: ProviderKind::OpenAi,
            base_url: "http://localhost".into(),
            api_key: "k".into(),
            has_api_key: true,
            models: vec!["m".into()],
        };
        let spawn_request = |provider: ProviderConfig,
                             title: &'static str,
                             goal: &'static str,
                             max_steps: u32,
                             done_flag: Arc<AtomicBool>|
         -> AjaSpawnRequest {
            AjaSpawnRequest {
                title: title.into(),
                goal: goal.into(),
                context: None,
                max_steps: Some(max_steps),
                provider,
                model: "m".into(),
                system_preamble: String::new(),
                tools: Vec::new(),
                brain: Arc::new(MockWorkerBrain {
                    calls: AtomicUsize::new(0),
                }),
                tool_runner: Arc::new(|_name, _tag, _args, _cancel| {
                    thread::sleep(Duration::from_millis(40));
                    Outcome::Observed("hi".into()).into()
                }),
                emit: Arc::new(move |ev| {
                    events_sink.lock().unwrap().push(ev);
                }),
                notify_done: Arc::new(move || {
                    done_flag.store(true, Ordering::Relaxed);
                }),
            }
        };
        let spawned = mgr
            .spawn(spawn_request(
                provider.clone(),
                "测试后台任务",
                "运行 echo hi 并汇报",
                4,
                Arc::clone(&done_clone),
            ))
            .unwrap();
        assert_eq!(spawned.id, 1);
        assert_eq!(spawned.status, "running");

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !done_flag.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(done_flag.load(Ordering::Relaxed));
        let completions = mgr.drain_completions();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].status, "completed");
        assert!(completions[0].summary.contains("后台任务已完成"));
        let summary = mgr.get(1).unwrap();
        assert_eq!(summary.status, "completed");
    }

    #[test]
    fn aja_rejects_spawns_over_running_limit() {
        let mgr = AjaManager::new();
        let provider = ProviderConfig {
            id: "p1".into(),
            name: "Mock".into(),
            kind: ProviderKind::OpenAi,
            base_url: "http://localhost".into(),
            api_key: "k".into(),
            has_api_key: true,
            models: vec!["m".into()],
        };
        let request = || -> AjaSpawnRequest {
            AjaSpawnRequest {
                title: "blocked".into(),
                goal: "blocked".into(),
                context: None,
                max_steps: Some(1),
                provider: provider.clone(),
                model: "m".into(),
                system_preamble: String::new(),
                tools: Vec::new(),
                brain: Arc::new(MockWorkerBrain {
                    calls: AtomicUsize::new(0),
                }),
                tool_runner: Arc::new(|_name, _tag, _args, _cancel| {
                    while !_cancel.load(Ordering::Relaxed) {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Outcome::Failed("cancelled".into()).into()
                }),
                emit: Arc::new(|_| {}),
                notify_done: Arc::new(|| {}),
            }
        };
        for _ in 0..MAX_RUNNING_AJAS {
            mgr.spawn(request()).unwrap();
        }
        assert!(mgr.spawn(request()).is_err());
    }
}
