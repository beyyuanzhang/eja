use crate::config::ProviderConfig;
use crate::hands::activity_label;
use crate::http::truncate_utf8;
use crate::llm::{expire_tool_images, messages_bytes, msg_bytes, tool_messages, Brain, ToolOutput};
use crate::runtime::EventSink;
use crate::tool::{ToolExecution, ToolSpec};
use eja_core::{Id, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

const MAX_HISTORY: usize = 32;
const MAX_RUNNING_AJAS: usize = 4;
pub const MAX_TASK_TEXT_BYTES: usize = 8 * 1024;
const MAX_SUMMARY_BYTES: usize = 4 * 1024;

#[derive(Deserialize)]
pub struct DispatchRequest<'a> {
    pub title: &'a str,
    pub goal: &'a str,
    pub context: Option<&'a str>,
    pub max_steps: NonZeroU32,
}

pub type AjaToolRunner =
    Arc<dyn Fn(&str, &str, &Value, &Arc<AtomicBool>) -> ToolExecution + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AjaStatus {
    Running,
    Completed,
    Exhausted,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Serialize)]
pub struct AjaSummary {
    pub id: Id,
    pub title: String,
    pub goal: String,
    pub status: AjaStatus,
    pub detail: String,
    pub step: u32,
    pub max_steps: u32,
    pub started_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

pub struct AjaSpawnRequest {
    pub title: String,
    pub goal: String,
    pub context: Option<String>,
    pub max_steps: NonZeroU32,
    pub window_bytes: usize,
    pub provider: ProviderConfig,
    pub model: String,
    pub system_preamble: String,
    pub tools: Vec<ToolSpec>,
    pub brain: Arc<dyn Brain>,
    pub tool_runner: AjaToolRunner,
    pub emit: EventSink,
    pub notify_done: Arc<dyn Fn() + Send + Sync>,
}

struct Worker {
    cancel: Arc<AtomicBool>,
    thread: JoinHandle<()>,
}

pub struct AjaManager {
    records: Arc<Mutex<Vec<AjaSummary>>>,
    workers: HashMap<Id, Worker>,
    completion_tx: Sender<AjaSummary>,
    completion_rx: Receiver<AjaSummary>,
}

impl AjaManager {
    pub fn new() -> Self {
        let (completion_tx, completion_rx) = mpsc::channel();
        Self {
            records: Arc::default(),
            workers: HashMap::new(),
            completion_tx,
            completion_rx,
        }
    }

    pub fn with_summaries<T>(&self, read: impl FnOnce(&[AjaSummary]) -> T) -> T {
        let records = self.records.lock().unwrap();
        read(&records)
    }

    pub fn summaries(&self) -> Vec<AjaSummary> {
        self.with_summaries(<[AjaSummary]>::to_vec)
    }

    pub fn get(&self, id: Id) -> Option<AjaSummary> {
        self.with_summaries(|records| records.iter().find(|item| item.id == id).cloned())
    }

    pub fn cancel(&self, id: Id) -> bool {
        if self
            .get(id)
            .is_some_and(|item| item.status == AjaStatus::Running)
        {
            if let Some(worker) = self.workers.get(&id) {
                worker.cancel.store(true, Ordering::Relaxed);
                return true;
            }
        }
        false
    }

    pub fn stop(&mut self) {
        for worker in self.workers.values() {
            worker.cancel.store(true, Ordering::Relaxed);
        }
        for (_, worker) in self.workers.drain() {
            let _ = worker.thread.join();
        }
    }

    pub fn drain_completions(&mut self) -> Vec<AjaSummary> {
        self.completion_rx
            .try_iter()
            .inspect(|item| {
                if let Some(worker) = self.workers.remove(&item.id) {
                    let _ = worker.thread.join();
                }
            })
            .collect()
    }

    pub fn spawn(&mut self, id: Id, req: AjaSpawnRequest) -> Result<AjaSummary, String> {
        if self.workers.len() >= MAX_RUNNING_AJAS {
            return Err(format!("后台任务已达并发上限（{MAX_RUNNING_AJAS}）"));
        }
        let prompt = task_prompt(&req);
        if msg_bytes(&prompt) > req.window_bytes {
            return Err("后台任务目标和上下文超过模型窗口，请缩短后重试。".into());
        }
        let max_steps = req.max_steps.get();
        let initial = AjaSummary {
            id,
            title: req.title.clone(),
            goal: req.goal.clone(),
            status: AjaStatus::Running,
            detail: "已启动".into(),
            step: 0,
            max_steps,
            started_at: Timestamp::now().as_unix(),
            finished_at: None,
            summary: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let records = Arc::clone(&self.records);
        let completion = self.completion_tx.clone();
        let emit = Arc::clone(&req.emit);
        let mut summaries = self.records.lock().unwrap();
        let thread = thread::Builder::new()
            .name(format!("aja-{id}"))
            .spawn(move || {
                let progress = |step, detail| {
                    update_record(&records, &req.emit, id, |task| {
                        task.step = step;
                        task.detail = detail;
                    });
                };
                let result = run_worker(id, max_steps, &req, prompt, &worker_cancel, progress);
                let summary = update_record(&records, &req.emit, id, |task| {
                    let (status, detail, summary) = if worker_cancel.load(Ordering::Relaxed) {
                        (AjaStatus::Cancelled, "已取消", "任务已取消。".into())
                    } else {
                        match result {
                            Ok(Some(text)) => (AjaStatus::Completed, "已返回报告", text),
                            Ok(None) => (
                                AjaStatus::Exhausted,
                                "步数用尽，未生成报告",
                                format!("已用完 {max_steps} 次模型调用，未生成报告。此前调用的工具可能已经生效。"),
                            ),
                            Err(error) => (AjaStatus::Failed, "执行失败", error),
                        }
                    };
                    task.status = status;
                    task.detail = detail.into();
                    task.finished_at = Some(Timestamp::now().as_unix());
                    task.summary = Some(truncate_utf8(&summary, MAX_SUMMARY_BYTES));
                });
                let _ = completion.send(summary);
                (req.notify_done)();
            })
            .map_err(|error| format!("后台任务线程创建失败: {error}"))?;
        if summaries.len() == MAX_HISTORY {
            let oldest = summaries
                .iter()
                .position(|task| task.status != AjaStatus::Running)
                .unwrap();
            let removed = summaries.remove(oldest);
            emit(json!({ "event": "aja_update_removed", "aja_id": removed.id }));
        }
        summaries.push(initial.clone());
        emit(json!({ "event": "aja_update", "aja": initial }));
        self.workers.insert(id, Worker { cancel, thread });
        Ok(initial)
    }
}

impl Drop for AjaManager {
    fn drop(&mut self) {
        self.stop();
    }
}

fn update_record(
    records: &Mutex<Vec<AjaSummary>>,
    emit: &EventSink,
    id: Id,
    mutate: impl FnOnce(&mut AjaSummary),
) -> AjaSummary {
    let mut records = records.lock().unwrap();
    let task = records.iter_mut().find(|task| task.id == id).unwrap();
    mutate(task);
    emit(json!({ "event": "aja_update", "aja": task }));
    task.clone()
}

fn task_prompt(req: &AjaSpawnRequest) -> Value {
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

    json!({ "role": "user", "content": user_prompt })
}

fn run_worker(
    id: Id,
    max_steps: u32,
    req: &AjaSpawnRequest,
    prompt: Value,
    cancel: &Arc<AtomicBool>,
    progress: impl Fn(u32, String),
) -> Result<Option<String>, String> {
    let system = crate::prompt::worker_prompt(id, &req.system_preamble);
    let history_budget = req.window_bytes - msg_bytes(&prompt);
    let mut history: VecDeque<Vec<Value>> = VecDeque::new();

    for step in 1..=max_steps {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        progress(step, format!("思考中… ({step}/{max_steps})"));
        let messages: Vec<_> = std::iter::once(&prompt)
            .chain(history.iter().flatten())
            .cloned()
            .collect();
        let reply = req.brain.complete_streaming(
            &req.provider,
            &req.model,
            &system,
            &messages,
            &req.tools,
            &mut |_| {},
            cancel,
        )?;
        if reply.calls.is_empty() {
            let text = reply.text.trim();
            return if text.is_empty() {
                Err("模型未返回任务结果。".into())
            } else {
                Ok(Some(text.into()))
            };
        }

        let mut index = 0;
        let exchange = tool_messages(&req.provider.kind, reply, history_budget, |call, budget| {
            if cancel.load(Ordering::Relaxed) {
                return Err("任务已取消。".into());
            }
            if budget == 0 {
                return Err("工具交换超过后台任务上下文预算。".into());
            }
            let label = activity_label(&call.name);
            progress(step, format!("{label} ({step}/{max_steps})"));
            let tag = format!("aja-{id}-{step}-{index}");
            index += 1;
            let execution = (req.tool_runner)(&call.name, &tag, &call.args, cancel);
            let value = json!({ "outcome": execution.outcome });
            Ok(if execution.images.is_empty() {
                ToolOutput::Value(value)
            } else {
                ToolOutput::Images(value, execution.images)
            })
        })?
        .filter(|exchange| messages_bytes(exchange) <= history_budget)
        .ok_or("工具交换超过后台任务上下文预算。")?;
        if let Some(previous) = history.back_mut() {
            expire_tool_images(previous, &req.provider.kind);
        }
        history.push_back(exchange);
        while history
            .iter()
            .map(|batch| messages_bytes(batch))
            .sum::<usize>()
            > history_budget
        {
            history.pop_front();
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderKind;
    use crate::llm::{ModelReply, ToolCall, WINDOW_MAX_BYTES};
    use crate::tool::{ModelImage, ToolSpec};
    use eja_core::Outcome;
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
            messages: &[Value],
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
                    message: json!({
                        "role": "assistant", "content": null,
                        "tool_calls": [{
                            "id": "c1", "type": "function",
                            "function": { "name": "shell", "arguments": "{\"command\":\"echo hi\"}" }
                        }]
                    }),
                })
            } else {
                assert_eq!(messages[2]["tool_call_id"], "c1");
                assert_eq!(messages[3]["content"][1]["type"], "image_url");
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
        let mut mgr = AjaManager::new();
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
            let events_sink = Arc::clone(&events_sink);
            AjaSpawnRequest {
                window_bytes: WINDOW_MAX_BYTES,
                title: title.into(),
                goal: goal.into(),
                context: None,
                max_steps: NonZeroU32::new(max_steps).expect("测试步数"),
                provider,
                model: "m".into(),
                system_preamble: String::new(),
                tools: Vec::new(),
                brain: Arc::new(MockWorkerBrain {
                    calls: AtomicUsize::new(0),
                }),
                tool_runner: Arc::new(|_name, _tag, _args, _cancel| {
                    thread::sleep(Duration::from_millis(40));
                    ToolExecution {
                        outcome: Outcome::Observed("hi".into()),
                        images: vec![ModelImage {
                            media_type: "image/png",
                            bytes: vec![1, 2, 3],
                        }],
                    }
                }),
                emit: Arc::new(move |ev| {
                    events_sink.lock().unwrap().push(ev);
                }),
                notify_done: Arc::new(move || {
                    done_flag.store(true, Ordering::Relaxed);
                }),
            }
        };
        let mut oversized = spawn_request(
            provider.clone(),
            "测试后台任务",
            "运行 echo hi 并汇报",
            4,
            Arc::clone(&done_clone),
        );
        oversized.window_bytes = msg_bytes(&task_prompt(&oversized)) - 1;
        assert!(mgr
            .spawn(1, oversized)
            .unwrap_err()
            .contains("超过模型窗口"));
        assert!(mgr.summaries().is_empty());

        let spawned = mgr
            .spawn(
                1,
                spawn_request(
                    provider.clone(),
                    "测试后台任务",
                    "运行 echo hi 并汇报",
                    4,
                    done_clone,
                ),
            )
            .unwrap();
        assert_eq!(spawned.id, 1);
        assert_eq!(spawned.status, AjaStatus::Running);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while !done_flag.load(Ordering::Relaxed) && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(done_flag.load(Ordering::Relaxed));
        let completions = mgr.drain_completions();
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].status, AjaStatus::Completed);
        assert!(completions[0]
            .summary
            .as_deref()
            .unwrap()
            .contains("后台任务已完成"));
        let summary = mgr.get(1).unwrap();
        assert_eq!(summary.status, AjaStatus::Completed);

        let mut exhausted = spawn_request(
            provider,
            "仅有一步的任务",
            "运行 echo hi 并汇报",
            1,
            Arc::new(AtomicBool::new(false)),
        );
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_runner = Arc::clone(&calls);
        exhausted.tool_runner = Arc::new(move |_, _, _, _| {
            calls_for_runner.fetch_add(1, Ordering::Relaxed);
            Outcome::Observed("hi".into()).into()
        });
        mgr.spawn(2, exhausted).unwrap();
        let result = mgr
            .completion_rx
            .recv_timeout(Duration::from_secs(3))
            .unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(result.status, AjaStatus::Exhausted);
        assert_eq!(json!(result)["status"], "exhausted");
        assert_eq!(result.detail, "步数用尽，未生成报告");
        assert!(result
            .summary
            .unwrap()
            .contains("此前调用的工具可能已经生效"));
    }

    #[test]
    fn aja_rejects_spawns_over_running_limit() {
        let mut mgr = AjaManager::new();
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
                window_bytes: WINDOW_MAX_BYTES,
                title: "blocked".into(),
                goal: "blocked".into(),
                context: None,
                max_steps: NonZeroU32::new(1).expect("测试步数"),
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
        for id in 1..=MAX_RUNNING_AJAS as Id {
            mgr.spawn(id, request()).unwrap();
        }
        assert!(mgr.spawn(MAX_RUNNING_AJAS as Id + 1, request()).is_err());
        mgr.stop();
        let cancelled = mgr.drain_completions();
        assert_eq!(cancelled.len(), MAX_RUNNING_AJAS);
        assert!(cancelled
            .iter()
            .all(|task| task.status == AjaStatus::Cancelled));
    }
}
