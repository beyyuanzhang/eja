use crate::aja::{AjaManager, AjaSpawnRequest, AjaStatus, DispatchRequest, MAX_TASK_TEXT_BYTES};
use crate::config::{
    write_json_atomic, CapabilityConfig, CapabilityTransport, ConfigPatch, HostConfig,
    ProviderConfig, ProviderKind,
};
use crate::hands::{activity_label, format_local_unix, Hands, ANSWER_WITH_RECEIPT};
use crate::http::truncate_utf8;
use crate::llm::{
    apply_tool_exchange, expire_tool_images, list_models, project_window, tool_messages, Brain,
    HttpBrain, ToolCall, ToolOutput, MIN_WINDOW_BYTES,
};
use crate::mcp::{CapabilityStatus, DiscoveredCapability};
use crate::oauth::{spawn_oauth_flow, OAuthEvent};
use crate::sandbox::{Sandbox, TrustedDir};
use crate::state::{
    self, concern,
    watch::{self, WakeAlarm},
};
use crate::tool::{ToolSpec, ToolTarget};
use eja_core::{eja, Entry, Fact, Id, Outcome, Source, Timestamp};
use eja_memory::MemoryIndex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

mod recall;

pub type EventSink = Arc<dyn Fn(Value) + Send + Sync>;
pub type TargetedEventSink = Arc<dyn Fn(u64, Value) + Send + Sync>;
pub const PROTOCOL_VERSION: u32 = 3;
pub const KERNEL_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_RETRY_ATTEMPTS: u8 = 3;
const MAX_FRONTEND_CALLS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    AlreadyRunning,
    Failed(String),
}

impl From<String> for OpenError {
    fn from(msg: String) -> Self {
        Self::Failed(msg)
    }
}

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum HostCommand {
    Send {
        text: String,
    },
    SaveConfig {
        config: ConfigPatch,
        id: Option<String>,
    },
    TestProvider {
        id: String,
        provider: ProviderConfig,
        model: String,
    },
    ListModels {
        id: String,
        provider: ProviderConfig,
    },
    OauthCapability {
        id: String,
    },
    ReloadCapabilities,
    CallCapability {
        id: String,
        capability: String,
        #[serde(default)]
        input: Value,
    },
    Cancel,
    History {
        before: Id,
        limit: Option<usize>,
    },
    DismissWake {
        id: String,
    },
    CancelAja {
        id: Id,
    },
    Shutdown {
        #[serde(default)]
        if_idle: bool,
    },
    UiFallback {
        reason: String,
    },
    #[serde(skip)]
    FromClient {
        client_id: u64,
        command: Box<Result<HostCommand, String>>,
    },
    #[serde(skip)]
    ClientConnected {
        client_id: u64,
    },
    #[serde(skip)]
    AjaFinished,
    #[serde(skip)]
    InputClosed,
    #[serde(skip)]
    CapabilityFinished,
    #[serde(skip)]
    CapabilityDiscovered {
        result: DiscoveredCapability,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamItem {
    pub id: Id,
    pub kind: String, // "person" | "eja" | "event"
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proactive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub receipt_id: Option<Id>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConcernDto {
    pub id: Id,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HostState {
    pub protocol_version: u32,
    pub kernel_version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resources_dir: Option<String>,
    pub status: String,
    pub status_detail: String,
    pub data_dir: String,
    pub configured: bool,
    pub config: HostConfig,
    pub capability_statuses: Vec<CapabilityStatus>,
    pub stream: Vec<StreamItem>,
    pub concerns: Vec<ConcernDto>,
    pub wakes: Vec<WakeAlarm>,
}

struct DiscoveryJob {
    generation: u64,
    cancel: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

pub struct HostRuntime {
    data_dir: TrustedDir,
    core_dir: TrustedDir,
    resources_dir: Option<PathBuf>,
    _instance_lock: fs::File,
    eja: eja,
    recall: recall::Recall,
    config: HostConfig,
    capabilities_bytes: Option<Vec<u8>>,
    sandbox: Sandbox,
    hands: Arc<Mutex<Hands>>,
    discovery: Option<DiscoveryJob>,
    ajas: AjaManager,
    wake_tx: Option<Sender<Result<HostCommand, String>>>,
    next_capability_call: u64,
    frontend_calls: Vec<std::thread::JoinHandle<()>>,
    frontend_cancel: Arc<AtomicBool>,
    oauth_tx: Sender<OAuthEvent>,
    oauth_rx: Receiver<OAuthEvent>,
    oauth_cancels: HashMap<String, Arc<AtomicBool>>,
    inbox: Option<Receiver<Result<HostCommand, String>>>,
    input_closed: bool,
    anchor: Id,
    retry_at: Option<Instant>,
    retry_attempts: u8,
    local_tz: String,
    status: (String, String),
    brain: Arc<dyn Brain>,
    emit: EventSink,
    emit_to: Option<TargetedEventSink>,
    cancel: Arc<AtomicBool>,
    shutting_down: bool,
}

impl HostRuntime {
    pub fn open(data_dir: PathBuf, emit: EventSink) -> Result<Self, OpenError> {
        Self::open_with_brain(data_dir, Arc::new(HttpBrain), emit)
    }

    pub fn open_with_brain(
        data_dir: PathBuf,
        brain: Arc<dyn Brain>,
        emit: EventSink,
    ) -> Result<Self, OpenError> {
        fs::create_dir_all(&data_dir).map_err(|err| err.to_string())?;
        let data_path = fs::canonicalize(data_dir).map_err(|err| err.to_string())?;
        let data_dir =
            TrustedDir::open(data_path).map_err(|err| format!("锁定数据目录失败: {err}"))?;
        let name = data_dir
            .path()
            .file_name()
            .ok_or_else(|| OpenError::Failed("数据目录不能是文件系统根目录".into()))?;
        let mut core_name = name.to_os_string();
        if name.to_str().is_some_and(|s| s.eq_ignore_ascii_case("eja")) {
            core_name = "ai.eja.kernel".into();
        } else {
            core_name.push(".kernel");
        }
        let core_path = data_dir.path().with_file_name(core_name);
        let instance_lock = match lock_core_dir(&core_path) {
            Ok(lock) => lock,
            Err(LockError::AlreadyRunning(ui_pid)) => {
                (emit)(json!({ "event": "already_running", "ui_pid": ui_pid }));
                return Err(OpenError::AlreadyRunning);
            }
            Err(LockError::Io(msg)) => return Err(OpenError::Failed(msg)),
        };
        let core_dir =
            TrustedDir::open(core_path).map_err(|err| format!("锁定内核目录失败: {err}"))?;
        let sandbox = Sandbox::new(core_dir.path())?;
        let eja = eja::open(core_dir.path().join("subject.db")).map_err(|err| err.to_string())?;
        let resources_dir = resolve_resources_dir();
        let memory = open_memory(&core_dir.path().join("memory.db"), resources_dir.as_deref());
        let ui_fallback_reason = std::env::var("eja_UI_FALLBACK_REASON")
            .ok()
            .filter(|reason| !reason.trim().is_empty());
        let anchor = state::bootstrap(
            &eja,
            resources_dir.as_deref(),
            KERNEL_VERSION,
            PROTOCOL_VERSION,
            ui_fallback_reason.as_deref(),
        )?;
        let mut config = HostConfig::load(&core_dir);
        let capabilities_bytes = HostConfig::read_capabilities(&data_dir).unwrap_or_else(|err| {
            (emit)(json!({"event":"error", "message":err}));
            None
        });
        config.capabilities = HostConfig::parse_capabilities(capabilities_bytes.as_deref())
            .unwrap_or_else(|err| {
                (emit)(json!({"event":"error", "message":err}));
                vec![CapabilityConfig::builtin_shell()]
            });
        let status = ("idle".into(), "在线".into());
        let cancel = Arc::clone(sandbox.cancel_flag());
        let hands = Hands::open(
            data_dir.clone(),
            core_dir.clone(),
            sandbox.clone(),
            &config.capabilities,
        );
        let (oauth_tx, oauth_rx) = mpsc::channel();
        Ok(Self {
            data_dir,
            core_dir,
            resources_dir,
            _instance_lock: instance_lock,
            eja,
            recall: recall::Recall::new(memory),
            config,
            capabilities_bytes,
            sandbox,
            hands: Arc::new(Mutex::new(hands)),
            discovery: None,
            ajas: AjaManager::new(),
            wake_tx: None,
            next_capability_call: 0,
            frontend_calls: Vec::new(),
            frontend_cancel: Arc::new(AtomicBool::new(false)),
            oauth_tx,
            oauth_rx,
            oauth_cancels: HashMap::new(),
            inbox: None,
            input_closed: false,
            anchor,
            retry_at: None,
            retry_attempts: 0,
            local_tz: detect_local_tz(),
            status,
            brain,
            emit,
            emit_to: None,
            cancel,
            shutting_down: false,
        })
    }

    pub fn set_targeted_sink(&mut self, sink: TargetedEventSink) {
        self.emit_to = Some(sink);
    }

    pub fn core_dir_path(&self) -> &Path {
        self.core_dir.path()
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn run(
        &mut self,
        sender: Sender<Result<HostCommand, String>>,
        inbox: Receiver<Result<HostCommand, String>>,
    ) -> Result<(), String> {
        self.wake_tx = Some(sender);
        self.inbox = Some(inbox);
        self.emit_state(None);
        self.start_capability_discovery();
        self.drain_commands(false);
        self.process_pending_turn();
        self.recall.warm(&self.eja);
        while !self.shutting_down && (!self.input_closed || self.discovery.is_some()) {
            if self.drain_aja_completions() && self.retry_at.is_none() {
                self.process_pending_turn();
                continue;
            }
            let delay = self.next_timer_delay()?;
            if delay.is_some_and(|delay| delay.is_zero()) {
                self.tick_timers()?;
                continue;
            }
            let inbox = self.inbox.as_ref().expect("host command inbox");
            let received = match delay {
                Some(delay) => inbox.recv_timeout(delay),
                None => inbox
                    .recv()
                    .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            match received {
                Ok(command) => self.handle_command(command, false),
                Err(mpsc::RecvTimeoutError::Timeout) => self.tick_timers()?,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        self.stop_workers();
        self.drain_aja_completions();
        Ok(())
    }

    fn handle_command(&mut self, command: Result<HostCommand, String>, during_turn: bool) {
        let (client, command) = match command {
            Ok(HostCommand::FromClient { client_id, command }) => (Some(client_id), *command),
            command => (None, command),
        };
        let reply = self.reply_sink(client);
        match command {
            Ok(HostCommand::Send { text }) if during_turn => {
                if self.record_user_message(&text) {
                    self.emit_state(None);
                }
            }
            Ok(HostCommand::Send { text }) => self.handle_user_message(&text),
            Ok(HostCommand::SaveConfig { config, id }) => {
                self.save_config_request(config, id, !during_turn, client)
            }
            Ok(HostCommand::TestProvider {
                id,
                provider,
                model,
            }) => self.test_provider(id, provider, model, reply),
            Ok(HostCommand::ListModels { id, provider }) => {
                self.list_provider_models(id, provider, reply)
            }
            Ok(HostCommand::OauthCapability { id }) => self.oauth_capability(id),
            Ok(HostCommand::ReloadCapabilities) => self.reload_capabilities(),
            Ok(HostCommand::CallCapability {
                id,
                capability,
                input,
            }) => {
                self.call_capability(id, capability, input, reply);
            }
            Ok(HostCommand::Cancel) if during_turn => self.cancel.store(true, Ordering::Relaxed),
            Ok(HostCommand::Cancel) => self.cancel.store(false, Ordering::Relaxed),
            Ok(HostCommand::History { before, limit }) => self.emit_history(before, limit, &reply),
            Ok(HostCommand::DismissWake { id }) => self.dismiss_wake(&id),
            Ok(HostCommand::CancelAja { id }) => {
                self.ajas.cancel(id);
            }
            Ok(HostCommand::UiFallback { reason }) => {
                let reason = crate::http::truncate_utf8(reason.trim(), 4096);
                if !reason.is_empty() {
                    let text = state::ui_fallback_text(&reason, self.resources_dir.as_deref());
                    match self.eja.notice(Source::World, text) {
                        Ok(_) => self.emit_state(None),
                        Err(err) => self.emit_error(err.to_string()),
                    }
                }
            }
            Ok(HostCommand::InputClosed) => self.input_closed = true,
            Ok(HostCommand::Shutdown { if_idle: true })
                if during_turn
                    || self.ajas.with_summaries(|tasks| {
                        tasks.iter().any(|task| task.status == AjaStatus::Running)
                    })
                    || self
                        .frontend_calls
                        .iter()
                        .any(|thread| !thread.is_finished()) =>
            {
                reply(json!({ "event": "shutdown_blocked" }));
            }
            Ok(HostCommand::Shutdown { .. }) => {
                self.shutting_down = true;
                self.cancel.store(true, Ordering::Relaxed);
            }
            Ok(HostCommand::ClientConnected { client_id }) => {
                self.emit_state_to(Some(client_id), None)
            }
            Ok(HostCommand::CapabilityFinished) => self.update_dead_capabilities(),
            Ok(HostCommand::CapabilityDiscovered { result }) => {
                self.finish_capability_discovery(result);
                if !during_turn && self.retry_at.is_none() {
                    self.process_pending_turn();
                }
            }
            Ok(HostCommand::AjaFinished) => {}
            Ok(HostCommand::FromClient { .. }) => unreachable!("nested client command"),
            Err(err) => reply(json!({ "event": "error", "message": err })),
        }
    }

    fn drain_commands(&mut self, during_turn: bool) {
        while !self.shutting_down {
            let Some(command) = self.inbox.as_ref().and_then(|inbox| inbox.try_recv().ok()) else {
                break;
            };
            self.handle_command(command, during_turn);
        }
    }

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
    fn wait_during_turn<T: Send>(&mut self, work: impl FnOnce() -> T + Send) -> Result<T, String> {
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

    fn drain_aja_completions(&mut self) -> bool {
        let completions = self.ajas.drain_completions();
        if completions.is_empty() {
            return false;
        }
        let mut recorded = false;
        for item in completions {
            let (tag, outcome) = match item.status {
                // Observed means that dispatch delivered a report. The report itself
                // is a model claim, so it never becomes a tool receipt.
                AjaStatus::Completed => ("完成", Outcome::Observed(String::new())),
                AjaStatus::Cancelled => ("已取消", Outcome::Failed("后台执行体已取消".into())),
                AjaStatus::Exhausted => ("步数用尽", Outcome::Failed(item.detail.clone())),
                AjaStatus::Running | AjaStatus::Failed => {
                    ("失败", Outcome::Failed("后台执行体未返回报告".into()))
                }
            };
            let summary = item.summary.as_deref().unwrap_or_default();
            let report_note = if item.status == AjaStatus::Completed {
                "执行体自述，外部行动需要工具核验。\n"
            } else {
                ""
            };
            let notice = format!(
                "[aja #{} {tag}] {}\n{report_note}{summary}",
                item.id, item.title,
            );
            match state::record_aja_completion(&self.eja, item.id, outcome, &notice) {
                Ok(_) => recorded = true,
                Err(err) => self.emit_error(format!("记录后台任务结果失败: {err}")),
            }
        }
        if recorded {
            self.emit_state(None);
        }
        recorded
    }

    fn dispatch_aja(&mut self, args: &Value) -> eja_core::Result<ToolOutput> {
        let request = DispatchRequest::deserialize(args)
            .map_err(|err| eja_core::Error::Invalid(format!("dispatch 参数无效：{err}")))?;
        let title = request.title.trim();
        let goal = request.goal.trim();
        if title.is_empty() || goal.is_empty() {
            return Err(eja_core::Error::Invalid(
                "dispatch 需要非空的 title 和 goal".into(),
            ));
        }
        let context = request.context.unwrap_or_default().trim();
        if title.len() > 256 || goal.len() + context.len() > MAX_TASK_TEXT_BYTES {
            return Err(eja_core::Error::Invalid("后台任务标题或上下文过长".into()));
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
        let tool_map: HashMap<String, ToolSpec> = worker_tools
            .iter()
            .map(|spec| (spec.name.clone(), spec.clone()))
            .collect();
        let hands = Arc::clone(&self.hands);
        let sandbox = self.sandbox.clone();
        let data_dir = self.data_dir.clone();
        let emit_for_runner = Arc::clone(&self.emit);
        let tool_runner: crate::aja::AjaToolRunner = Arc::new(move |name, tag, input, cancel| {
            let Some(spec) = tool_map.get(name) else {
                return Outcome::Failed(format!("未知后台工具: {name}")).into();
            };
            let prepared = hands
                .lock()
                .map_err(|_| "能力池锁异常".to_string())
                .and_then(|hands| match spec.target {
                    ToolTarget::Capability(generation) => {
                        hands.prepare(&spec.capability, Some(generation))
                    }
                    _ => Err("未知后台工具".into()),
                });
            let call = match prepared {
                Ok(call) => call,
                Err(err) => return Outcome::Failed(err).into(),
            };
            let scoped = sandbox.with_cancel(Arc::clone(cancel));
            let execution = call.execute(&scoped, &data_dir, tag, input);
            if call.owner() != "shell" && matches!(execution.outcome, Outcome::Observed(_)) {
                (emit_for_runner)(json!({
                    "event": "capability_changed",
                    "id": call.owner(),
                    "capability": spec.capability,
                }));
            }
            execution
        });
        let wake_tx = self.wake_tx.clone();
        let notify_done: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            if let Some(tx) = &wake_tx {
                let _ = tx.send(Ok(HostCommand::AjaFinished));
            }
        });
        let local_now = self
            .eja
            .now()
            .ok()
            .map(|ts| format_local_unix(ts.as_unix()))
            .unwrap_or_default();
        let system_preamble = format!(
            "数据目录：{}\n本地时区：{}（当前本地时间：{}）",
            self.data_dir.path().display(),
            self.local_tz,
            local_now
        );
        // Keep an unfinished action until the worker's result is recorded in the journal.
        let action = self
            .eja
            .act(self.eja.revision()?, "dispatch", args.clone())?;
        let summary = self.ajas.spawn(
            action.id,
            AjaSpawnRequest {
                title: title.to_string(),
                goal: goal.to_string(),
                context: (!context.is_empty()).then(|| context.to_string()),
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

    fn next_wake_delay(&self) -> Result<Option<Duration>, String> {
        let now = self
            .eja
            .now()
            .unwrap_or_else(|_| Timestamp::now())
            .as_unix();
        watch::next_wake_at(&self.eja)
            .map(|at| at.map(|at| Duration::from_secs(at.saturating_sub(now).max(0) as u64)))
            .map_err(|err| err.to_string())
    }

    pub fn next_timer_delay(&self) -> Result<Option<Duration>, String> {
        let retry = self
            .retry_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        let oauth_poll = (!self.oauth_cancels.is_empty()).then_some(Duration::from_millis(100));
        Ok(self
            .next_wake_delay()?
            .into_iter()
            .chain(retry)
            .chain(oauth_poll)
            .min())
    }

    fn clear_retry(&mut self) {
        self.retry_at = None;
        self.retry_attempts = 0;
    }

    #[cfg(test)]
    fn has_pending_trigger(&self) -> bool {
        state::next_trigger(&self.eja).unwrap().is_some()
    }

    pub fn process_pending_turn(&mut self) {
        while !self.shutting_down {
            match state::next_trigger(&self.eja) {
                Ok(Some((id, source))) => {
                    let completed = self.run_turn(source != Source::Person, id);
                    self.cancel.store(false, Ordering::Relaxed);
                    if !completed {
                        return;
                    }
                }
                Ok(None) => return,
                Err(err) => return self.emit_error(format!("检查待处理触发失败: {err}")),
            }
        }
    }

    fn persist_anchor(&mut self, next_anchor: Id) -> Result<(), String> {
        if next_anchor != self.anchor {
            state::save_anchor(&self.eja, next_anchor)
                .map_err(|err| format!("保存窗口状态失败: {err}"))?;
            self.anchor = next_anchor;
        }
        Ok(())
    }

    pub fn snapshot(&self) -> HostState {
        let revision = self.eja.revision().unwrap_or(0);
        let entries = self.eja.recent(80).unwrap_or_default();
        let concerns = self
            .eja
            .concerns(revision)
            .map(|items| {
                items
                    .iter()
                    .map(|concern| ConcernDto {
                        id: concern.id,
                        text: concern.text.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        let proactive_replies = state::proactive_reply_ids(&self.eja);
        HostState {
            protocol_version: PROTOCOL_VERSION,
            kernel_version: KERNEL_VERSION.to_string(),
            resources_dir: self
                .resources_dir
                .as_ref()
                .map(|dir| dir.display().to_string()),
            status: self.status.0.clone(),
            status_detail: self.status.1.clone(),
            data_dir: self.data_dir.path().display().to_string(),
            configured: self.config.is_configured(),
            config: self.config.redacted_for_ui(),
            capability_statuses: self
                .hands
                .lock()
                .map(|hands| hands.capability_statuses())
                .unwrap_or_default(),
            stream: build_stream(&entries, &proactive_replies),
            concerns,
            wakes: watch::pending_wakes(&self.eja).unwrap_or_default(),
        }
    }

    fn emit_state(&self, save_id: Option<String>) {
        self.emit_state_to(None, save_id);
    }

    fn emit_state_to(&self, client_id: Option<u64>, save_id: Option<String>) {
        let Ok(mut payload) = serde_json::to_value(self.snapshot()) else {
            return;
        };
        if let Some(id) = save_id {
            payload["save_id"] = Value::String(id);
        }
        payload["event"] = Value::String("state".into());
        let sink = self.reply_sink(client_id);
        self.ajas.with_summaries(|tasks| {
            payload["ajas"] = json!(tasks);
            if client_id.is_some() && payload.get("save_id").is_some() {
                let mut shared = payload.clone();
                shared.as_object_mut().unwrap().remove("save_id");
                (self.emit)(shared);
            }
            sink(payload);
        });
    }

    fn reply_sink(&self, client: Option<u64>) -> EventSink {
        match (client, &self.emit_to) {
            (Some(id), Some(sink)) => {
                let sink = Arc::clone(sink);
                Arc::new(move |value| sink(id, value))
            }
            _ => Arc::clone(&self.emit),
        }
    }

    fn emit_history(&self, before: Id, limit: Option<usize>, reply: &EventSink) {
        let limit = limit.unwrap_or(80).clamp(1, 200);
        let end = before.saturating_sub(1).max(0);
        let through = self.eja.revision().unwrap_or(end).min(end + limit as Id);
        let proactive = state::proactive_reply_ids(&self.eja);
        let (mut start, mut span, mut items) = (end, limit as Id, Vec::new());
        while start > 0 && items.len() < limit {
            start = start.saturating_sub(span).max(0);
            span = span.saturating_mul(2);
            match self.eja.entries_after(start, through) {
                Ok(entries) => items = build_stream(&entries, &proactive),
                Err(err) => return reply(json!({ "event": "error", "message": err.to_string() })),
            }
            items.retain(|item| item.id < before);
        }
        let excess = items.len().saturating_sub(limit);
        items.drain(..excess);
        let more = start > 0 || excess > 0;
        reply(json!({ "event": "history", "items": items, "more": more }));
    }

    fn dismiss_wake(&self, id: &str) {
        match watch::dismiss_wake(&self.eja, id) {
            Ok(_) => self.emit_state(None),
            Err(err) => self.emit_error(err.to_string()),
        }
    }

    pub fn emit_error(&self, message: impl Into<String>) {
        (self.emit)(json!({ "event": "error", "message": message.into() }));
    }

    #[cfg(test)]
    fn save_config(&mut self, patch: impl Into<ConfigPatch>) {
        self.save_config_request(patch.into(), None, true, None);
    }

    fn save_config_request(
        &mut self,
        patch: ConfigPatch,
        id: Option<String>,
        resume: bool,
        client: Option<u64>,
    ) {
        let result = self.apply_config_patch(patch);
        if let Err(err) = &result {
            self.reply_sink(client)(json!({ "event": "error", "message": err }));
        }
        if id.is_some() {
            self.emit_state_to(client, id);
        } else {
            self.emit_state(None);
        }
        if resume && result.is_ok() && self.config.is_configured() {
            self.clear_retry();
            self.process_pending_turn();
        }
    }

    fn apply_config_patch(&mut self, patch: ConfigPatch) -> Result<(), String> {
        if let Some(capabilities) = patch.capabilities {
            let capabilities = HostConfig::normalize_capabilities(capabilities)?;
            if capabilities != self.config.capabilities {
                write_json_atomic(&self.data_dir, "capabilities.json", &capabilities)
                    .map_err(|err| format!("保存能力配置失败: {err}"))?;
            }
        }
        self.refresh_capabilities(false);

        let has_model_update = patch.providers.is_some()
            || patch.judge.is_some()
            || patch.window_max_bytes.is_some()
            || patch.max_steps.is_some();
        if has_model_update {
            let mut updated = self.config.clone();
            if let Some(providers) = patch.providers {
                updated.providers = providers;
            }
            if let Some(judge) = patch.judge {
                updated.judge = judge;
            }
            updated.window_max_bytes = patch.window_max_bytes.or(updated.window_max_bytes);
            updated.max_steps = patch.max_steps.or(updated.max_steps);
            updated.preserve_api_keys(&self.config);
            if updated != self.config {
                updated
                    .save_models(&self.core_dir)
                    .map_err(|err| format!("保存模型配置失败: {err}"))?;
                self.config = updated;
            }
        }
        Ok(())
    }

    pub fn reload_capabilities(&mut self) {
        self.refresh_capabilities(true);
        self.emit_state(None);
    }

    fn prepare_capability(
        &self,
        capability: &str,
        generation: Option<u64>,
    ) -> Result<crate::mcp::CapabilityCall, String> {
        self.hands
            .lock()
            .map_err(|_| "能力池锁异常".to_string())?
            .prepare(capability, generation)
    }

    fn update_dead_capabilities(&self) {
        if self
            .hands
            .lock()
            .is_ok_and(|mut hands| hands.disconnect_dead())
        {
            self.emit_state(None);
        }
    }

    fn call_capability(
        &mut self,
        request_id: String,
        capability: String,
        input: Value,
        reply: EventSink,
    ) {
        self.refresh_capabilities(false);
        self.frontend_calls.retain(|thread| !thread.is_finished());
        let call_name = capability.clone();
        let respond = move |outcome| {
            let mut payload = json!({
                "event": "capability_result",
                "id": request_id,
                "capability": call_name,
            });
            match outcome {
                Outcome::Observed(output) => {
                    payload["ok"] = json!(true);
                    payload["output"] = json!(output);
                }
                Outcome::Failed(error) | Outcome::Unknown(error) => {
                    payload["ok"] = json!(false);
                    payload["error"] = json!(error);
                }
            }
            reply(payload);
        };
        if self.frontend_calls.len() >= MAX_FRONTEND_CALLS {
            respond(Outcome::Failed("前端能力调用已达并发上限".into()));
            return;
        }
        let prepared = match self.prepare_capability(&capability, None) {
            Ok(call) => call,
            Err(error) => {
                respond(Outcome::Failed(error));
                return;
            }
        };
        self.next_capability_call += 1;
        let tag = format!("cap-{}-{}", std::process::id(), self.next_capability_call);
        let sandbox = self.sandbox.with_cancel(Arc::clone(&self.frontend_cancel));
        let dir = self.data_dir.clone();
        let wake = self.wake_tx.clone();
        let in_thread = respond.clone();
        match std::thread::Builder::new().spawn(move || {
            in_thread(prepared.execute(&sandbox, &dir, &tag, &input).outcome);
            if let Some(tx) = wake {
                let _ = tx.send(Ok(HostCommand::CapabilityFinished));
            }
        }) {
            Ok(thread) => self.frontend_calls.push(thread),
            Err(error) => respond(Outcome::Failed(error.to_string())),
        }
    }

    pub fn oauth_capability(&mut self, id: String) {
        self.refresh_capabilities(false);
        let Some(cfg) = self
            .config
            .capabilities
            .iter()
            .find(|c| c.enabled && c.id == id)
            .cloned()
        else {
            self.emit_error(format!("能力缺失或已关闭: {id}"));
            return;
        };
        let CapabilityTransport::Http { url, headers } = cfg.transport else {
            self.emit_error("仅 HTTP 能力支持 OAuth 授权");
            return;
        };
        if url.trim().is_empty() {
            self.emit_error("请先填写能力 URL");
            return;
        }
        if let Some(prev) = self.oauth_cancels.remove(&id) {
            prev.store(true, Ordering::Relaxed);
        }
        if let Ok(mut hands) = self.hands.lock() {
            hands.set_oauth_code(&id, None);
        }
        let cancel = spawn_oauth_flow(id.clone(), url, headers, self.oauth_tx.clone());
        self.oauth_cancels.insert(id, cancel);
    }

    pub fn poll_oauth_events(&mut self) -> bool {
        let mut changed = false;
        while let Ok(ev) = self.oauth_rx.try_recv() {
            match ev {
                OAuthEvent::DeviceCode { id, flow, code } => {
                    if self
                        .oauth_cancels
                        .get(&id)
                        .is_some_and(|current| Arc::ptr_eq(current, &flow))
                    {
                        if let Ok(mut hands) = self.hands.lock() {
                            hands.set_oauth_code(&id, Some(code));
                        }
                        changed = true;
                    }
                }
                OAuthEvent::Finished { id, flow, result } => {
                    if !self
                        .oauth_cancels
                        .get(&id)
                        .is_some_and(|current| Arc::ptr_eq(current, &flow))
                    {
                        continue;
                    }
                    self.oauth_cancels.remove(&id);
                    if let Ok(mut hands) = self.hands.lock() {
                        hands.set_oauth_code(&id, None);
                    }
                    match result {
                        Ok(token) => {
                            let save_res = match self.hands.lock() {
                                Ok(mut hands) => hands.save_oauth_token(&id, token),
                                Err(_) => Err("能力池锁异常".into()),
                            };
                            if let Err(err) = save_res {
                                self.emit_error(format!("保存 OAuth 凭证失败: {err}"));
                            } else {
                                self.start_capability_discovery();
                            }
                        }
                        Err(err) => {
                            self.emit_error(err);
                        }
                    }
                    changed = true;
                }
            }
        }
        if changed {
            self.emit_state(None);
        }
        changed
    }

    fn test_provider(
        &self,
        id: String,
        mut provider: ProviderConfig,
        model: String,
        emit: EventSink,
    ) {
        provider.reuse_api_key(&self.config.providers);
        let brain = Arc::clone(&self.brain);
        std::thread::spawn(move || {
            let (ok, message) = match brain.test_connection(&provider, &model) {
                Ok(message) => (true, message),
                Err(err) => (false, err),
            };
            emit(json!({ "event": "provider_test", "id": id, "ok": ok, "message": message }));
        });
    }

    fn list_provider_models(&self, id: String, mut provider: ProviderConfig, emit: EventSink) {
        provider.reuse_api_key(&self.config.providers);
        std::thread::spawn(move || {
            emit(match list_models(&provider) {
                Ok(models) => json!({"event":"provider_models", "id":id, "models":models}),
                Err(err) => json!({"event":"provider_models", "id":id, "error":err}),
            });
        });
    }

    fn record_user_message(&mut self, raw: &str) -> bool {
        let text = raw.trim();
        if text.is_empty() {
            return false;
        }
        if let Err(err) = self.eja.notice(Source::Person, text) {
            self.emit_error(format!("写入消息失败: {err}"));
            return false;
        }
        true
    }

    pub fn handle_user_message(&mut self, raw: &str) {
        if !self.record_user_message(raw) {
            return;
        }
        self.clear_retry();
        self.process_pending_turn();
    }

    pub fn tick_timers(&mut self) -> Result<(), String> {
        if !self.oauth_cancels.is_empty() {
            self.refresh_capabilities(false);
        }
        self.poll_oauth_events();
        if !self.tick_watches(false)? && self.retry_at.is_some_and(|at| Instant::now() >= at) {
            self.retry_at = None;
            self.process_pending_turn();
        }
        Ok(())
    }

    fn tick_watches(&mut self, during_turn: bool) -> Result<bool, String> {
        let (fired, checked_guards) =
            watch::tick(&self.eja, &self.data_dir, format_local_unix, |error| {
                self.emit_error(error)
            })
            .map_err(|err| err.to_string())?;
        if fired && !during_turn {
            self.clear_retry();
            self.process_pending_turn();
        } else if fired || checked_guards {
            self.emit_state(None);
        }
        Ok(fired)
    }

    fn refresh_capabilities(&mut self, force: bool) {
        let bytes = match HostConfig::read_capabilities(&self.data_dir) {
            Ok(bytes) => bytes,
            Err(err) => return self.emit_error(err),
        };
        if !force && self.capabilities_bytes == bytes {
            self.update_dead_capabilities();
            return;
        }
        self.capabilities_bytes = bytes;
        match HostConfig::parse_capabilities(self.capabilities_bytes.as_deref()) {
            Ok(capabilities) if force || self.config.capabilities != capabilities => {
                self.oauth_cancels.retain(|id, cancel| {
                    let previous = self.config.capabilities.iter().find(|cap| cap.id == *id);
                    let current = capabilities.iter().find(|cap| cap.id == *id && cap.enabled);
                    let keep = previous
                        .zip(current)
                        .is_some_and(|(old, new)| old.transport == new.transport);
                    if !keep {
                        cancel.store(true, Ordering::Relaxed);
                    }
                    keep
                });
                if let Ok(mut hands) = self.hands.lock() {
                    hands.reload(&capabilities, force);
                }
                self.config.capabilities = capabilities;
                self.start_capability_discovery();
            }
            Ok(_) => {}
            Err(err) => self.emit_error(err),
        }
    }

    fn start_capability_discovery(&mut self) {
        if self.shutting_down {
            return;
        }
        if let Some(active) = &self.discovery {
            if self
                .hands
                .lock()
                .is_ok_and(|hands| !hands.is_pending_discovery(active.generation))
            {
                active.cancel.store(true, Ordering::Relaxed);
            }
            return;
        }
        loop {
            let Some(discovery) = self
                .hands
                .lock()
                .ok()
                .and_then(|hands| hands.next_discovery())
            else {
                return;
            };
            #[cfg(test)]
            if self.wake_tx.is_none() {
                self.apply_capability_discovery(discovery.run(&AtomicBool::default()));
                continue;
            }
            let sender = self.wake_tx.as_ref().expect("host command sender").clone();
            let generation = discovery.generation;
            let cancel = Arc::new(AtomicBool::new(false));
            let worker_cancel = Arc::clone(&cancel);
            match std::thread::Builder::new()
                .name("mcp-discovery".into())
                .spawn(move || {
                    let result = discovery.run(&worker_cancel);
                    let _ = sender.send(Ok(HostCommand::CapabilityDiscovered { result }));
                }) {
                Ok(thread) => {
                    self.discovery = Some(DiscoveryJob {
                        generation,
                        cancel,
                        thread,
                    });
                    return;
                }
                Err(error) => self.apply_capability_discovery(DiscoveredCapability::failed(
                    generation,
                    error.to_string(),
                )),
            }
        }
    }

    fn finish_capability_discovery(&mut self, result: DiscoveredCapability) {
        if let Some(active) = self.discovery.take() {
            let _ = active.thread.join();
        }
        self.apply_capability_discovery(result);
        self.start_capability_discovery();
    }

    fn apply_capability_discovery(&mut self, result: DiscoveredCapability) {
        if self
            .hands
            .lock()
            .is_ok_and(|mut hands| hands.complete_discovery(result))
        {
            self.emit_state(None);
        }
    }

    fn run_turn(&mut self, proactive: bool, trigger_id: Id) -> bool {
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
        let local_now = self
            .eja
            .now()
            .ok()
            .map(|ts| format_local_unix(ts.as_unix()));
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
                    if let Err(err) =
                        self.recall
                            .learn(&self.eja, trigger_id, trace, receipt, &provider.kind)
                    {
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
            if let Err(err) = self.recall.settle(&self.eja, trace) {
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
            self.recall.warm(&self.eja);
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
    ) -> eja_core::Result<ToolOutput> {
        match call.name.as_str() {
            "search" => self
                .recall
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
            "dispatch" => self.dispatch_aja(&call.args),
            "aja_status" => {
                if let Some(id) = call.args["aja_id"].as_i64() {
                    Ok(ToolOutput::Value(match self.ajas.get(id) {
                        Some(item) => json!({ "aja": item }),
                        None => json!({ "error": format!("未找到 aja #{id}") }),
                    }))
                } else {
                    Ok(ToolOutput::Value(json!({ "ajas": self.ajas.summaries() })))
                }
            }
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
                        self.prepare_capability(&spec.capability, Some(generation))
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
                if matches!(outcome, Outcome::Observed(_)) {
                    if let Some(cap_id) = prepared
                        .as_ref()
                        .map(|call| call.owner())
                        .filter(|id| *id != "shell")
                    {
                        (self.emit)(json!({
                            "event": "capability_changed",
                            "id": cap_id,
                            "capability": spec.capability,
                        }));
                    }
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

    fn stop_workers(&mut self) {
        self.frontend_cancel.store(true, Ordering::Relaxed);
        if let Some(active) = self.discovery.take() {
            active.cancel.store(true, Ordering::Relaxed);
            let _ = active.thread.join();
        }
        self.ajas.stop();
        for thread in self.frontend_calls.drain(..) {
            let _ = thread.join();
        }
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

impl Drop for HostRuntime {
    fn drop(&mut self) {
        self.stop_workers();
        let _ = self._instance_lock.unlock();
    }
}

fn open_memory(index_path: &Path, resources_dir: Option<&Path>) -> MemoryIndex {
    #[cfg(feature = "onnx")]
    {
        let override_dir = std::env::var_os("eja_ONNX_MODEL_DIR")
            .filter(|path| !path.is_empty())
            .map(PathBuf::from);
        for model_dir in override_dir
            .into_iter()
            .chain(resources_dir.map(|dir| dir.join("memory-model")))
        {
            if let Ok(memory) = eja_memory::OnnxEncoder::load(model_dir)
                .and_then(|encoder| MemoryIndex::open(index_path, encoder))
            {
                return memory;
            }
        }
    }
    let _ = (index_path, resources_dir);
    MemoryIndex::keyword()
}

fn build_stream(entries: &[Entry], proactive_replies: &HashSet<Id>) -> Vec<StreamItem> {
    let mut returns = HashMap::new();
    for entry in entries {
        if let Fact::Returned { action, outcome } = &entry.fact {
            returns.insert(*action, (entry.id, outcome));
        }
    }
    let mut items = Vec::new();
    for entry in entries {
        match &entry.fact {
            Fact::Noticed { text, .. } | Fact::Said { text } => {
                let kind = match entry.fact {
                    Fact::Noticed {
                        source: Source::Person,
                        ..
                    } => "person",
                    Fact::Said { .. } => "eja",
                    _ => "event",
                };
                items.push(StreamItem {
                    id: entry.id,
                    kind: kind.into(),
                    text: text.clone(),
                    detail: None,
                    proactive: (kind == "eja" && proactive_replies.contains(&entry.id))
                        .then_some(true),
                    outcome_status: None,
                    receipt_id: None,
                    truncated: None,
                });
            }
            Fact::Acted { capability, input } if capability != recall::CHANGE => {
                let receipt = returns.get(&entry.id).copied();
                let (status, prefix, detail) = match receipt.map(|(_, outcome)| outcome) {
                    Some(outcome) => {
                        let prefix = match outcome {
                            Outcome::Observed(_) => "",
                            Outcome::Failed(_) => "失败: ",
                            Outcome::Unknown(_) => "未知: ",
                        };
                        let text = match outcome {
                            Outcome::Observed(text)
                            | Outcome::Failed(text)
                            | Outcome::Unknown(text) => text,
                        };
                        (outcome.status(), prefix, Some(text))
                    }
                    None => ("pending", "", None),
                };
                let label = match capability.as_str() {
                    "wake" => format!(
                        "定时唤醒: {}",
                        input.get("reason").and_then(|v| v.as_str()).unwrap_or("")
                    ),
                    "shell" => format!(
                        "shell: {}",
                        truncate_utf8(
                            input.get("command").and_then(|v| v.as_str()).unwrap_or(""),
                            64
                        )
                    ),
                    other => other.to_string(),
                };
                items.push(StreamItem {
                    id: entry.id,
                    kind: "event".into(),
                    text: label,
                    detail: detail
                        .map(|text| format!("{prefix}{text}"))
                        .or_else(|| serde_json::to_string_pretty(input).ok()),
                    proactive: None,
                    outcome_status: Some(status.into()),
                    receipt_id: receipt.map(|(id, _)| id),
                    truncated: detail
                        .filter(|text| is_truncated_receipt(text))
                        .map(|_| true),
                });
            }
            _ => {}
        }
    }
    items
}

fn is_truncated_receipt(detail: &str) -> bool {
    detail.contains("… [truncated;") || detail.contains("[output truncated at ")
}

fn normalize_reply_text(raw: &str, proactive: bool) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "";
    }
    if !proactive {
        return trimmed;
    }
    let stripped = trimmed
        .trim_matches(|ch: char| matches!(ch, '(' | ')' | '（' | '）' | '[' | ']' | '【' | '】'))
        .trim();
    if stripped.is_empty()
        || matches!(
            stripped,
            "保持沉默" | "沉默" | "静默" | "无需回复" | "不打扰"
        )
        || stripped.eq_ignore_ascii_case("silent")
        || stripped.eq_ignore_ascii_case("silence")
        || stripped.eq_ignore_ascii_case("no_reply")
    {
        ""
    } else {
        trimmed
    }
}

fn is_recoverable_llm_error(err: &str) -> bool {
    if let Some(rest) = err.strip_prefix("HTTP ") {
        let code = rest
            .split(|ch: char| !ch.is_ascii_digit())
            .next()
            .and_then(|digits| digits.parse::<u16>().ok())
            .unwrap_or(0);
        return matches!(code, 408 | 429 | 500..=599);
    }
    err.starts_with("网络请求失败") || err.starts_with("等待 LLM 响应失败")
}

fn detect_local_tz() -> String {
    Command::new("/bin/date")
        .arg("+%Z (%z)")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "UTC (+0000)".into())
}

fn resolve_resources_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let macos_dir = exe.parent()?;
    if macos_dir.file_name()? != "MacOS" {
        return None;
    }
    let resources = macos_dir.parent()?.join("Resources");
    resources.is_dir().then_some(resources)
}

enum LockError {
    AlreadyRunning(Option<u32>),
    Io(String),
}

fn lock_core_dir(core_dir: &Path) -> Result<fs::File, LockError> {
    fs::create_dir_all(core_dir)
        .map_err(|err| LockError::Io(format!("准备内核目录失败: {err}")))?;
    let lock_path = core_dir.join("host.lock");
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|err| LockError::Io(format!("打开实例锁失败: {err}")))?;
    match file.try_lock() {
        Ok(()) => {
            let _ = file.set_len(0);
            let _ = file.seek(SeekFrom::Start(0));
            #[cfg(unix)]
            let owner_pid = std::os::unix::process::parent_id();
            #[cfg(not(unix))]
            let owner_pid = std::process::id();
            let _ = writeln!(file, "{owner_pid}");
            let _ = file.flush();
            Ok(file)
        }
        Err(fs::TryLockError::WouldBlock) => {
            let ui_pid = fs::read_to_string(&lock_path)
                .ok()
                .and_then(|s| s.trim().parse::<u32>().ok());
            Err(LockError::AlreadyRunning(ui_pid))
        }
        Err(fs::TryLockError::Error(err)) => Err(LockError::Io(format!("获取实例锁失败: {err}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{CapabilityConfig, CapabilityTransport, ModelRef, ProviderKind};
    use crate::llm::{messages_bytes, ModelReply};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    fn text_reply(text: &str) -> ModelReply {
        ModelReply {
            message: json!({ "role": "assistant", "content": text }),
            text: text.into(),
            calls: Vec::new(),
        }
    }

    fn tool_reply(id: &str, name: &str, args: Value) -> ModelReply {
        ModelReply {
            message: json!({
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": { "name": name, "arguments": args.to_string() }
                }]
            }),
            text: String::new(),
            calls: vec![ToolCall {
                id: id.into(),
                name: name.into(),
                args,
            }],
        }
    }

    struct MockBrain {
        judge_calls: AtomicUsize,
        mode: &'static str,
    }

    impl Brain for MockBrain {
        fn complete(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            messages: &[Value],
            tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            self.judge_calls.fetch_add(1, Ordering::SeqCst);
            if self.mode == "mcp" {
                let already_called = messages.iter().any(|m| {
                    m["role"] == "tool"
                        && m["content"].as_str().unwrap_or("").contains("pong:hello")
                });
                if !already_called {
                    let name = tools
                        .iter()
                        .find(|t| t.capability.starts_with("cap."))
                        .unwrap()
                        .name
                        .clone();
                    return Ok(tool_reply("c1", &name, json!({ "msg": "hello" })));
                }
                return Ok(text_reply("mcp ok"));
            }
            Ok(text_reply("你好，我在。"))
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            model: &str,
        ) -> Result<String, String> {
            Ok(format!("ok:{model}"))
        }
    }

    fn configured(capabilities: Vec<CapabilityConfig>) -> HostConfig {
        HostConfig {
            providers: vec![ProviderConfig {
                id: "local".into(),
                name: "Local".into(),
                kind: ProviderKind::OpenAi,
                base_url: "http://127.0.0.1:9999/v1".into(),
                api_key: String::new(),
                has_api_key: false,
                models: vec!["demo".into()],
            }],
            judge: ModelRef {
                provider_id: "local".into(),
                model: "demo".into(),
            },
            capabilities: HostConfig::normalize_capabilities(capabilities).unwrap(),
            window_max_bytes: None,
            max_steps: None,
        }
    }

    #[test]
    fn user_turn_records_stream_and_runs_multiple_turns() {
        let dir = tempfile::tempdir().unwrap();
        let events: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = events.clone();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut rt = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain.clone(),
            Arc::new(move |ev| events_sink.lock().unwrap().push(ev)),
        )
        .unwrap();
        rt.save_config(configured(vec![]));
        rt.handle_user_message("你好");

        let snap = rt.snapshot();
        assert!(snap.configured);
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "person" && item.text == "你好"));
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "你好，我在。"));
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| ev["event"] == "delta" && ev["text"] == "你好，我在。"));
        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 1);

        rt.handle_user_message("第 2 轮");
        rt.handle_user_message("第 3 轮");
        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn history_pages_older_items_with_receipts_and_dismiss_wake_records_notice() {
        let dir = tempfile::tempdir().unwrap();
        let events: Arc<Mutex<Vec<Value>>> = Arc::default();
        let sink = events.clone();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let rt = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain,
            Arc::new(move |ev| sink.lock().unwrap().push(ev)),
        )
        .unwrap();
        let notice = rt.eja.notice(Source::World, "旧通知").unwrap();
        for index in 0..5 {
            rt.eja.keep(None, format!("挂念 {index}")).unwrap();
        }
        let notice_head = rt.eja.revision().unwrap();
        let call = rt
            .eja
            .act(notice_head, "shell", json!({"command": "ls"}))
            .unwrap();
        let receipt = rt
            .eja
            .finish(call.id, Outcome::Observed("ok".into()))
            .unwrap();

        rt.emit_history(receipt.id, Some(1), &rt.emit);
        rt.emit_history(call.id, Some(1), &rt.emit);
        {
            let events = events.lock().unwrap();
            let pages: Vec<&Value> = events
                .iter()
                .filter(|ev| ev["event"] == "history")
                .collect();
            assert_eq!(pages[0]["items"].as_array().unwrap().len(), 1);
            assert_eq!(pages[0]["items"][0]["id"], call.id);
            assert_eq!(pages[0]["items"][0]["outcome_status"], "observed");
            assert_eq!(pages[0]["more"], true);
            assert_eq!(pages[1]["items"][0]["id"], notice);
            assert_eq!(pages[1]["items"][0]["kind"], "event");
            assert_eq!(pages[1]["more"], false);
        }

        watch::schedule_wakes(
            &rt.eja,
            &[WakeAlarm {
                id: "w-1".into(),
                fire_at_unix: i64::MAX,
                fire_at_display: "later".into(),
                reason: "喝水提醒".into(),
                guard: None,
            }],
        )
        .unwrap();
        rt.dismiss_wake("w-1");
        assert!(watch::pending_wakes(&rt.eja).unwrap().is_empty());
        let head = rt.eja.read(rt.eja.revision().unwrap()).unwrap();
        assert!(matches!(
            head.fact,
            Fact::Noticed { source: Source::World, ref text } if text == "用户取消了定时唤醒：喝水提醒"
        ));
        assert!(!rt.has_pending_trigger());
        assert!(events.lock().unwrap().last().unwrap()["event"] == "state");
    }

    #[test]
    fn unified_capabilities_builtin_exec_and_stdio_discover_and_invoke_in_turn() {
        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("mock_mcp.py");
        fs::write(
            &script_path,
            r#"import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    meta = msg["params"]["_meta"]
    assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
    assert meta["io.modelcontextprotocol/clientCapabilities"] == {}
    if method == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","tools":[{"name":"echo","description":"Echo tool","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}},"required":["msg"]}}]}}), flush=True)
    elif method == "tools/call":
        arg = msg["params"]["arguments"].get("msg", "")
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","content":[{"type":"text","text":"pong:" + arg}]}}), flush=True)
"#,
        )
        .unwrap();
        let exec_script = dir.path().join("plugin_exec.py");
        fs::write(
            &exec_script,
            "import json, sys\nargs = json.load(sys.stdin)\nprint('exec:' + args.get('msg', ''))\n",
        )
        .unwrap();

        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "mcp",
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let mut rt = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain,
            Arc::new(move |event| sink.lock().unwrap().push(event)),
        )
        .unwrap();
        rt.save_config(configured(vec![
            CapabilityConfig {
                id: "demo".into(),
                name: "Demo MCP".into(),
                enabled: true,
                transport: CapabilityTransport::Stdio {
                    command: "/usr/bin/python3".into(),
                    args: vec![script_path.display().to_string()],
                    env: BTreeMap::new(),
                },
            },
            CapabilityConfig {
                id: "plug".into(),
                name: "Local Plugin".into(),
                enabled: true,
                transport: CapabilityTransport::Exec {
                    command: "/usr/bin/python3".into(),
                    args: vec![exec_script.display().to_string()],
                    env: BTreeMap::new(),
                    description: "Local free-form exec capability".into(),
                    schema: None,
                },
            },
        ]));

        let snap = rt.snapshot();
        assert_eq!(snap.capability_statuses.len(), 3);
        assert_eq!(snap.capability_statuses[0].id, "shell");
        assert!(snap.capability_statuses[0].connected);
        assert_eq!(snap.capability_statuses[0].tools[0].capability, "shell");
        assert!(snap.capability_statuses[1].connected);
        assert_eq!(
            snap.capability_statuses[1].tools[0].capability,
            "cap.demo.echo"
        );
        assert!(snap.capability_statuses[2].connected);
        assert_eq!(snap.capability_statuses[2].tools[0].capability, "cap.plug");
        assert_eq!(
            rt.prepare_capability("cap.plug", None)
                .unwrap()
                .execute(
                    &rt.sandbox,
                    &rt.data_dir,
                    "test-exec",
                    &json!({ "msg": "free" })
                )
                .outcome,
            Outcome::Observed("exec:free".into())
        );

        rt.handle_user_message("ping mcp");
        let after = rt.snapshot();
        assert!(after
            .stream
            .iter()
            .any(|item| item.kind == "event" && item.detail.as_deref() == Some("pong:hello")));
        assert!(after
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "mcp ok"));
        let events = events.lock().unwrap();
        let activity: Vec<_> = events
            .iter()
            .filter_map(|e| e["status_detail"].as_str())
            .collect();
        assert!(activity.ends_with(&["思考中…", "cap_demo_echo", "思考中…", "在线"]));
    }

    struct WindowRecordingBrain {
        windows: Mutex<Vec<Vec<Value>>>,
    }

    impl Brain for WindowRecordingBrain {
        fn complete(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            messages: &[Value],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            if messages.last().is_some_and(|m| m["role"] == "tool") {
                return Ok(text_reply("收到"));
            }
            let mut windows = self.windows.lock().unwrap();
            let first_turn = windows.is_empty();
            windows.push(messages.to_vec());
            if first_turn {
                return Ok(tool_reply("k1", "keep", json!({ "text": "长期挂念" })));
            }
            Ok(text_reply("收到"))
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            model: &str,
        ) -> Result<String, String> {
            Ok(format!("ok:{model}"))
        }
    }

    #[test]
    fn window_stays_append_only_across_turns_and_persists_anchor_on_reset() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(WindowRecordingBrain {
            windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        let mut cfg = configured(vec![]);
        cfg.window_max_bytes = Some(900);
        rt.save_config(cfg);

        rt.handle_user_message("第一轮");
        rt.handle_user_message("第二轮");

        {
            let windows = brain.windows.lock().unwrap();
            assert_eq!(windows.len(), 2);
            assert!(windows[1].starts_with(&windows[0]));
        }

        // Exceed the window budget so the persisted anchor advances.
        rt.handle_user_message(&"长消息".repeat(120));
        rt.handle_user_message("推进窗口");
        drop(rt);

        // Reopen runtime and verify persisted anchor starts cleanly with the open concern snapshot.
        let mut restarted =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        restarted.handle_user_message("重启后第一轮");

        let windows = brain.windows.lock().unwrap();
        let last = windows.last().unwrap();
        let first_line: Value = serde_json::from_str(last[0]["content"].as_str().unwrap()).unwrap();
        assert!(first_line["anchor"].as_i64().unwrap() > 0);
        assert_eq!(first_line["concerns"][0]["text"], "长期挂念");
    }

    struct SelfHealingBrain {
        seen_error: Mutex<Option<String>>,
    }

    impl Brain for SelfHealingBrain {
        fn complete(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            messages: &[Value],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            if let Some(tool_msg) = messages.last().filter(|m| m["role"] == "tool") {
                let parsed: Value =
                    serde_json::from_str(tool_msg["content"].as_str().unwrap()).unwrap();
                if let Some(err) = parsed.get("error").and_then(Value::as_str) {
                    *self.seen_error.lock().unwrap() = Some(err.to_string());
                    return Ok(text_reply("已自行纠正"));
                }
            }
            Ok(tool_reply("r1", "release", json!({ "concern": 99999 })))
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            model: &str,
        ) -> Result<String, String> {
            Ok(format!("ok:{model}"))
        }
    }

    #[test]
    fn invalid_commit_feeds_error_back_instead_of_aborting_turn() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(SelfHealingBrain {
            seen_error: Mutex::new(None),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(configured(vec![]));

        rt.handle_user_message("测试自纠");
        assert!(brain.seen_error.lock().unwrap().is_some());
        let snap = rt.snapshot();
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "已自行纠正"));
    }

    #[test]
    fn split_config_and_capabilities_and_preserve_state_on_invalid_capabilities_json() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(configured(vec![]));

        let core_config = HostConfig::config_path(&dir.path().join("ai.eja.kernel"));
        let capabilities_path = HostConfig::capabilities_path(&dir.path().join("eja"));
        assert!(core_config.exists());
        assert!(!capabilities_path.exists());
        assert!(!dir.path().join("eja/core").exists());
        assert!(!fs::read_to_string(&core_config)
            .unwrap()
            .contains("capabilities"));

        fs::write(&capabilities_path, "{ broken json").unwrap();
        rt.handle_user_message("依然可用");

        let snap = rt.snapshot();
        assert!(snap.configured);
        assert_eq!(snap.config.judge.provider_id, "local");
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "你好，我在。"));
    }

    #[test]
    fn redacts_api_key_in_state_and_preserves_it_on_empty_save() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain, Arc::new(|_| {})).unwrap();
        let mut cfg = configured(vec![]);
        cfg.providers[0].api_key = "sk-top-secret".into();
        rt.save_config(cfg);

        let snap = rt.snapshot();
        assert_eq!(snap.protocol_version, PROTOCOL_VERSION);
        assert_eq!(snap.kernel_version, KERNEL_VERSION);
        assert_eq!(snap.config.providers[0].api_key, "");
        assert!(snap.config.providers[0].has_api_key);

        // Saving redacted config back from UI must preserve stored api_key on disk.
        rt.save_config(snap.config);
        let disk =
            fs::read_to_string(HostConfig::config_path(&dir.path().join("ai.eja.kernel"))).unwrap();
        assert!(disk.contains("sk-top-secret"));
        assert!(!disk.contains("has_api_key"));

        let mut edited = rt.snapshot().config;
        edited.providers[0].base_url = "http://127.0.0.1:10000/v1".into();
        rt.save_config(edited);
        assert!(!rt.snapshot().config.providers[0].has_api_key);
        let disk =
            fs::read_to_string(HostConfig::config_path(&dir.path().join("ai.eja.kernel"))).unwrap();
        assert!(!disk.contains("sk-top-secret"));
    }

    #[test]
    fn capability_change_during_a_model_step_revokes_the_advertised_tool() {
        struct SwitchingBrain(Mutex<Option<Sender<Result<HostCommand, String>>>>);
        impl Brain for SwitchingBrain {
            fn complete(
                &self,
                _: &ProviderConfig,
                _: &str,
                _: &str,
                messages: &[Value],
                tools: &[ToolSpec],
            ) -> Result<ModelReply, String> {
                if let Some(send) = self.0.lock().unwrap().take() {
                    assert!(tools.iter().any(|tool| tool.name == "cap_toggle"));
                    let command = serde_json::from_value(json!({
                        "cmd":"save_config", "id":"switch",
                        "config":{"capabilities":[{"id":"toggle","name":"Toggle","enabled":false,
                            "transport":{"type":"exec","command":"/bin/cat"}}]}
                    }))
                    .unwrap();
                    send.send(Ok(command)).unwrap();
                    return Ok(tool_reply("a1", "cap_toggle", json!({})));
                }
                assert!(!tools.iter().any(|tool| tool.name == "cap_toggle"));
                assert!(messages.last().unwrap()["content"]
                    .as_str()
                    .unwrap()
                    .contains("能力已关闭"));
                Ok(text_reply("已关闭"))
            }

            fn test_connection(&self, _: &ProviderConfig, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = mpsc::channel();
        let brain = Arc::new(SwitchingBrain(Mutex::new(Some(tx))));
        let events = Arc::new(Mutex::new(Vec::new()));
        let received = Arc::clone(&events);
        let mut rt = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain,
            Arc::new(move |event| received.lock().unwrap().push(event)),
        )
        .unwrap();
        let enabled = serde_json::from_value(json!({"id":"toggle","name":"Toggle",
            "transport":{"type":"exec","command":"/bin/cat"}}))
        .unwrap();
        rt.save_config(configured(vec![enabled]));
        rt.inbox = Some(rx);
        rt.handle_user_message("检查开关");
        assert!(!rt
            .eja
            .recent(10)
            .unwrap()
            .iter()
            .any(|entry| matches!(entry.fact, Fact::Acted { .. })));
        assert!(!rt.snapshot().config.capabilities[1].enabled);
        assert!(events.lock().unwrap().iter().any(|event| {
            event["event"] == "state"
                && event["save_id"] == "switch"
                && event["config"]["capabilities"][1]["enabled"] == false
        }));
    }

    #[test]
    fn background_report_is_delivered_once_without_becoming_tool_evidence() {
        let dir = tempfile::tempdir().unwrap();
        let report = "未经工具验证的后台声明";
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![Ok(text_reply(report))]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut host =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain, Arc::new(|_| {})).unwrap();
        host.save_config(configured(vec![]));

        let ToolOutput::Value(dispatched) = host
            .dispatch_aja(&json!({"title": "check", "goal": "verify", "max_steps": 1}))
            .unwrap()
        else {
            panic!("expected dispatch result");
        };
        let action = dispatched["aja_id"].as_i64().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !host.drain_aja_completions() {
            assert!(Instant::now() < deadline, "worker did not return a report");
            std::thread::sleep(Duration::from_millis(10));
        }
        let journal = &host.eja;
        let head = journal.revision().unwrap();
        assert!(matches!(
            journal.evidence(action).unwrap().latest.unwrap().fact,
            Fact::Returned { outcome: Outcome::Observed(text), .. } if text.is_empty()
        ));
        assert!(matches!(
            journal.read(head).unwrap().fact,
            Fact::Noticed { source: Source::World, text }
                if text.contains("执行体自述") && text.contains(report)
        ));
        assert_eq!(
            state::next_trigger(journal).unwrap(),
            Some((head, Source::World))
        );

        state::record_aja_completion(journal, action, Outcome::Observed("".into()), report)
            .unwrap();
        assert_eq!(journal.revision().unwrap(), head);
    }

    #[test]
    fn cancel_queued_before_the_first_turn_does_not_cancel_it() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut host =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        host.save_config(configured(vec![]));
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(HostCommand::Cancel)).unwrap();
        tx.send(Ok(HostCommand::Send {
            text: "你好".into(),
        }))
        .unwrap();
        tx.send(Ok(HostCommand::InputClosed)).unwrap();

        host.run(tx, rx).unwrap();

        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 1);
        assert!(host.snapshot().stream.iter().any(|item| item.kind == "eja"));
    }

    #[test]
    fn mid_turn_messages_are_recorded_at_once_and_cancel_settles_the_turn() {
        type Inject = mpsc::Sender<Result<HostCommand, String>>;
        struct CancellingBrain(Mutex<Option<Inject>>, AtomicUsize);
        impl Brain for CancellingBrain {
            fn complete(
                &self,
                _: &ProviderConfig,
                _: &str,
                _: &str,
                _: &[Value],
                _: &[ToolSpec],
            ) -> Result<ModelReply, String> {
                self.1.fetch_add(1, Ordering::SeqCst);
                if let Some(send) = self.0.lock().unwrap().take() {
                    send.send(Ok(HostCommand::Send {
                        text: "补充".into(),
                    }))
                    .unwrap();
                    send.send(Ok(HostCommand::Cancel)).unwrap();
                    return Ok(tool_reply("a1", "shell", json!({"command": "echo never"})));
                }
                Ok(text_reply("收到补充"))
            }

            fn test_connection(&self, _: &ProviderConfig, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(CancellingBrain(Mutex::new(None), AtomicUsize::new(0)));
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(configured(vec![CapabilityConfig::builtin_shell()]));
        let (tx, rx) = mpsc::channel();
        *brain.0.lock().unwrap() = Some(tx);
        rt.inbox = Some(rx);
        rt.handle_user_message("第一条");

        let facts: Vec<Fact> = rt
            .eja
            .recent(20)
            .unwrap()
            .into_iter()
            .map(|entry| entry.fact)
            .collect();
        assert!(!facts.iter().any(|fact| matches!(fact, Fact::Acted { .. })));
        let persons: Vec<&str> = facts
            .iter()
            .filter_map(|fact| match fact {
                Fact::Noticed {
                    source: Source::Person,
                    text,
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(persons, ["第一条", "补充"]);
        let said: Vec<&str> = facts
            .iter()
            .filter_map(|fact| match fact {
                Fact::Said { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(said, ["收到补充"]);
        assert_eq!(brain.1.load(Ordering::SeqCst), 2);
        assert!(!rt.cancelled());
        assert!(state::next_trigger(&rt.eja).unwrap().is_none());
    }

    #[test]
    fn queued_oauth_events_cannot_settle_a_replacement_flow() {
        let dir = tempfile::tempdir().unwrap();
        let mut rt = HostRuntime::open(dir.path().join("eja"), Arc::new(|_| {})).unwrap();
        let old = Arc::new(AtomicBool::new(true));
        let current = Arc::new(AtomicBool::new(false));
        rt.oauth_cancels.insert("http".into(), Arc::clone(&current));
        rt.oauth_tx
            .send(OAuthEvent::DeviceCode {
                id: "http".into(),
                flow: Arc::clone(&old),
                code: "OLD".into(),
            })
            .unwrap();
        rt.oauth_tx
            .send(OAuthEvent::Finished {
                id: "http".into(),
                flow: old,
                result: Ok(crate::oauth::OAuthToken::default()),
            })
            .unwrap();
        assert!(!rt.poll_oauth_events());
        assert!(Arc::ptr_eq(&rt.oauth_cancels["http"], &current));
        assert!(!dir.path().join("ai.eja.kernel/oauth.json").exists());
    }

    #[test]
    fn detects_kernel_upgrade_and_emits_world_notice_once() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        assert!(rt.snapshot().stream.is_empty());
        state::set_kernel_version_for_test(&rt.eja, "0.9.0").unwrap();
        drop(rt);

        let upgraded =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain, Arc::new(|_| {})).unwrap();
        assert!(upgraded
            .snapshot()
            .stream
            .iter()
            .any(|item| item.text.contains("0.9.0") && item.text.contains(KERNEL_VERSION)));
    }

    #[test]
    fn rejects_second_instance_on_same_data_dir_until_first_drops() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let rt1 =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();

        let events = Arc::new(Mutex::new(Vec::new()));
        let sink_events = Arc::clone(&events);
        let second = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain.clone(),
            Arc::new(move |val| sink_events.lock().unwrap().push(val)),
        );
        assert!(matches!(second, Err(OpenError::AlreadyRunning)));
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|v| v["event"] == "already_running"));

        drop(rt1);
        assert!(
            HostRuntime::open_with_brain(dir.path().join("eja"), brain, Arc::new(|_| {}),).is_ok()
        );
    }

    #[test]
    fn restart_reconciles_unfinished_actions_once() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("eja");
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let rt = HostRuntime::open_with_brain(data_dir.clone(), brain.clone(), Arc::new(|_| {}))
            .unwrap();
        let dangling = rt
            .eja
            .act(
                rt.eja.revision().unwrap(),
                "shell",
                json!({ "command": "sleep 999" }),
            )
            .unwrap();
        drop(rt);

        let rt = HostRuntime::open_with_brain(data_dir.clone(), brain.clone(), Arc::new(|_| {}))
            .unwrap();
        let snap = rt.snapshot();
        assert!(snap.stream.iter().any(|item| {
            item.id == dangling.id
                && item
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.contains("未知:") && d.contains("中断"))
        }));
        let rev_after_first = rt.eja.revision().unwrap();
        drop(rt);

        let reopened = HostRuntime::open_with_brain(data_dir, brain, Arc::new(|_| {})).unwrap();
        assert_eq!(reopened.eja.revision().unwrap(), rev_after_first);
    }

    struct ScriptedBrain {
        replies: Mutex<Vec<Result<ModelReply, String>>>,
        seen_windows: Mutex<Vec<Vec<Value>>>,
    }

    impl Brain for ScriptedBrain {
        fn complete(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            messages: &[Value],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            self.seen_windows.lock().unwrap().push(messages.to_vec());
            self.replies.lock().unwrap().remove(0)
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            model: &str,
        ) -> Result<String, String> {
            Ok(format!("ok:{model}"))
        }
    }

    #[test]
    fn due_wake_persists_pending_across_unconfigured_restart_and_resumes_on_config() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(HostConfig {
            providers: Vec::new(),
            judge: ModelRef::default(),
            capabilities: Vec::new(),
            window_max_bytes: None,
            max_steps: None,
        });
        watch::schedule_wakes(
            &rt.eja,
            &[WakeAlarm {
                id: "w-1".into(),
                fire_at_unix: 1,
                fire_at_display: "00:00:01".into(),
                reason: "喝水提醒".into(),
                guard: None,
            }],
        )
        .unwrap();
        rt.tick_timers().unwrap();
        assert!(rt.has_pending_trigger());
        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 0);
        drop(rt);

        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let mut restarted = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain.clone(),
            Arc::new(move |event| sink.lock().unwrap().push(event)),
        )
        .unwrap();
        assert!(restarted.has_pending_trigger());
        restarted.save_config(configured(vec![]));
        assert!(!restarted.has_pending_trigger());
        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 1);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|event| event["event"] == "notify" && event["body"] == "你好，我在。"));
        drop(restarted);

        let mut settled =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        assert!(!settled.has_pending_trigger());
        settled.process_pending_turn();
        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn completed_tool_receipt_survives_retry_and_restart_of_the_same_turn() {
        for restart in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let data_dir = dir.path().join("eja");
            let brain = Arc::new(ScriptedBrain {
                replies: Mutex::new(vec![
                    Ok(tool_reply(
                        "inspect",
                        "shell",
                        json!({"command": "cat fixture.txt"}),
                    )),
                    Err("HTTP 503: temporary after tool execution".into()),
                    Ok(text_reply("恢复完成")),
                    Ok(text_reply("下一轮完成")),
                ]),
                seen_windows: Mutex::new(Vec::new()),
            });
            let mut rt =
                HostRuntime::open_with_brain(data_dir.clone(), brain.clone(), Arc::new(|_| {}))
                    .unwrap();
            fs::write(data_dir.join("fixture.txt"), "RETRY_RECEIPT_MARKER").unwrap();
            rt.save_config(configured(vec![]));
            rt.handle_user_message("读取文件");
            assert!(rt.has_pending_trigger());
            assert!(rt.retry_at.is_some());

            if restart {
                drop(rt);
                rt = HostRuntime::open_with_brain(data_dir, brain.clone(), Arc::new(|_| {}))
                    .unwrap();
                rt.process_pending_turn();
            } else {
                rt.retry_at = Some(Instant::now());
                rt.tick_timers().unwrap();
            }
            assert!(!rt.has_pending_trigger());
            rt.handle_user_message("继续下一轮");

            let windows = brain.seen_windows.lock().unwrap();
            let contains = |index: usize, text: &str| {
                windows[index].iter().any(|message| {
                    message["content"]
                        .as_str()
                        .is_some_and(|content| content.contains(text))
                })
            };
            assert!(contains(1, "RETRY_RECEIPT_MARKER"));
            assert!(contains(2, "RETRY_RECEIPT_MARKER"), "restart={restart}");
            assert!(!contains(3, "RETRY_RECEIPT_MARKER"));
            assert!(contains(3, "details_omitted"));
        }
    }

    #[test]
    fn intentional_silence_settles_and_recoverable_failure_retries_without_replaying_actions() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![
                Ok(text_reply("   ")),
                Err("HTTP 503: temporary".into()),
                Err("HTTP 503: still down".into()),
                Ok(text_reply("恢复完成")),
            ]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(configured(vec![]));
        rt.handle_user_message("保持沉默测试");
        assert!(!rt.has_pending_trigger());
        assert!(rt.retry_at.is_none());

        rt.handle_user_message("故障恢复测试");
        assert!(rt.has_pending_trigger());
        assert!(rt.retry_at.is_some());
        assert!(rt.next_timer_delay().unwrap().is_some());
        rt.retry_at = Some(Instant::now());
        rt.tick_timers().unwrap();
        assert!(rt.has_pending_trigger());
        assert_eq!(rt.retry_attempts, 2);

        let rev = rt.eja.revision().unwrap();
        let acted = rt
            .eja
            .act(rev, "shell", json!({ "command": "echo once" }))
            .unwrap();
        drop(rt);

        let mut restarted =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        assert!(restarted.has_pending_trigger());
        restarted.process_pending_turn();
        assert!(!restarted.has_pending_trigger());

        let windows = brain.seen_windows.lock().unwrap();
        let resumed_window = windows.last().unwrap();
        assert!(resumed_window.iter().any(|msg| {
            msg["content"].as_str().is_some_and(|text| {
                text.contains(&format!("\"action\":{}", acted.id)) && text.contains("unknown")
            })
        }));
        let snap = restarted.snapshot();
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "恢复完成"));
    }

    #[test]
    fn max_steps_and_unrecoverable_failures_settle_trigger_without_blocking_later_turns() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![
                Ok(tool_reply("s1", "search", json!({ "cue": "咖啡" }))),
                Ok(tool_reply("s2", "search", json!({ "cue": "老地方" }))),
                Ok(text_reply("G1 之后正常回复")),
                Err("HTTP 400: invalid_request_error".into()),
                Ok(text_reply("400 之后正常回复")),
            ]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&events);
        let mut rt = HostRuntime::open_with_brain(
            dir.path().join("eja"),
            brain.clone(),
            Arc::new(move |event| sink.lock().unwrap().push(event)),
        )
        .unwrap();
        let mut cfg = configured(vec![]);
        cfg.max_steps = Some(2);
        rt.save_config(cfg);

        rt.handle_user_message("G1 连续检索触发步数上限");
        assert!(!rt.has_pending_trigger());
        assert!(rt.retry_at.is_none());
        assert!(events.lock().unwrap().iter().any(|ev| {
            ev["event"] == "error"
                && ev["message"]
                    .as_str()
                    .is_some_and(|msg| msg.contains("达到单回合最大步数上限 (2)"))
        }));

        rt.handle_user_message("E1 我叫什么名字？");
        assert!(!rt.has_pending_trigger());

        rt.handle_user_message("触发不可恢复 400");
        assert!(!rt.has_pending_trigger());
        assert!(rt.retry_at.is_none());

        rt.handle_user_message("后续消息仍可执行");
        assert!(!rt.has_pending_trigger());

        let snap = rt.snapshot();
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "G1 之后正常回复"));
        assert!(snap
            .stream
            .iter()
            .any(|item| item.kind == "eja" && item.text == "400 之后正常回复"));
    }

    #[test]
    fn partial_save_config_preserves_other_domain() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain, Arc::new(|_| {})).unwrap();
        let mut cfg = configured(vec![]);
        cfg.providers[0].api_key = "sk-keep-me".into();
        cfg.max_steps = Some(7);
        cfg.window_max_bytes = Some(4096);
        rt.save_config(cfg);

        let external_capabilities = vec![CapabilityConfig {
            id: "ext".into(),
            name: "External".into(),
            enabled: false,
            transport: CapabilityTransport::Http {
                url: "http://127.0.0.1:8080/mcp".into(),
                headers: BTreeMap::new(),
            },
        }];
        let data_root = TrustedDir::open(dir.path().join("eja")).unwrap();
        write_json_atomic(&data_root, "capabilities.json", &external_capabilities).unwrap();
        rt.reload_capabilities();

        let mut renamed = rt.snapshot().config.providers;
        renamed[0].name = "Renamed Local".into();
        rt.save_config(ConfigPatch {
            providers: Some(renamed),
            judge: Some(rt.snapshot().config.judge),
            ..ConfigPatch::default()
        });

        let expected_capabilities =
            HostConfig::normalize_capabilities(external_capabilities.clone()).unwrap();
        assert_eq!(rt.snapshot().config.capabilities, expected_capabilities);
        assert_eq!(rt.snapshot().config.providers[0].name, "Renamed Local");
        assert_eq!(rt.config.max_steps, Some(7));
        assert_eq!(rt.config.window_max_bytes, Some(4096));
        let disk_capabilities: Vec<CapabilityConfig> = serde_json::from_slice(
            &fs::read(HostConfig::capabilities_path(&dir.path().join("eja"))).unwrap(),
        )
        .unwrap();
        assert_eq!(disk_capabilities, external_capabilities);

        rt.save_config(ConfigPatch {
            capabilities: Some(Vec::new()),
            ..ConfigPatch::default()
        });
        assert_eq!(
            rt.snapshot().config.capabilities,
            vec![CapabilityConfig::builtin_shell()]
        );
        assert!(rt.snapshot().config.providers[0].has_api_key);
    }

    struct MultiSearchBrain {
        max_seen_bytes: Mutex<usize>,
        step: AtomicUsize,
    }

    impl Brain for MultiSearchBrain {
        fn complete(
            &self,
            _provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            messages: &[Value],
            tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            assert!(tools.iter().any(|tool| tool.name == ANSWER_WITH_RECEIPT));
            let bytes = messages_bytes(messages);
            let mut guard = self.max_seen_bytes.lock().unwrap();
            *guard = (*guard).max(bytes);
            if self.step.fetch_add(1, Ordering::SeqCst) < 3 {
                return Ok(tool_reply(
                    &format!("s{}", self.step.load(Ordering::SeqCst)),
                    "search",
                    json!({ "cue": "alpha" }),
                ));
            }
            Ok(text_reply("done"))
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            model: &str,
        ) -> Result<String, String> {
            Ok(format!("ok:{model}"))
        }
    }

    #[test]
    fn in_turn_tool_results_stay_within_window_budget() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(MultiSearchBrain {
            max_seen_bytes: Mutex::new(0),
            step: AtomicUsize::new(0),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        let mut cfg = configured(vec![]);
        cfg.window_max_bytes = Some(4096);
        rt.save_config(cfg);
        let blob = "alpha ".repeat(1200);
        for _ in 0..4 {
            rt.eja.notice(Source::World, &blob).unwrap();
        }

        rt.handle_user_message("检索 alpha");
        assert!(*brain.max_seen_bytes.lock().unwrap() <= 4096);
    }

    struct CompactionAuditBrain {
        seen_windows: Mutex<Vec<Vec<Value>>>,
        mode: &'static str,
        step: AtomicUsize,
    }

    impl Brain for CompactionAuditBrain {
        fn complete(
            &self,
            provider: &ProviderConfig,
            _model: &str,
            _system: &str,
            messages: &[Value],
            _tools: &[ToolSpec],
        ) -> Result<ModelReply, String> {
            self.seen_windows.lock().unwrap().push(messages.to_vec());
            let current = self.step.fetch_add(1, Ordering::SeqCst);
            let read_reply = |id: String, args: Value| {
                let mut reply = tool_reply(&id, "read", args.clone());
                if provider.kind == ProviderKind::Anthropic {
                    reply.message = json!({"role":"assistant", "content":[{"type":"tool_use","id":id,"name":"read","input":args}]});
                }
                reply
            };
            match (self.mode, current) {
                ("preserve_trigger", 0) => Ok(tool_reply(
                    "c1",
                    "shell",
                    json!({ "command": "python3 -c 'print(\"z\" * 2500)'" }),
                )),
                ("oversized_call", 0) => Ok(tool_reply(
                    "c1",
                    "shell",
                    json!({ "command": format!("echo {}", "a".repeat(3000)) }),
                )),
                ("read_large_fact", 0) => Ok(tool_reply("r1", "read", json!({ "fact": 1 }))),
                ("read_paginated", 0) => Ok(read_reply("r1".into(), json!({"fact": 1}))),
                ("read_paginated", _) => {
                    let last = messages.last().unwrap();
                    let body: Value = serde_json::from_str(
                        last["content"]
                            .as_str()
                            .or_else(|| last["content"][0]["content"].as_str())
                            .unwrap(),
                    )
                    .unwrap();
                    if body["truncated"] == true {
                        let next = body["next_offset"].as_u64().unwrap();
                        return Ok(read_reply(
                            format!("r{}", current + 1),
                            json!({ "fact": 1, "offset": next }),
                        ));
                    }
                    Ok(text_reply("read complete"))
                }
                _ => Ok(text_reply("finished")),
            }
        }

        fn test_connection(
            &self,
            _provider: &ProviderConfig,
            model: &str,
        ) -> Result<String, String> {
            Ok(format!("ok:{model}"))
        }
    }

    #[test]
    fn mid_turn_compaction_preserves_unfinished_request_and_bounds_oversized_calls() {
        for mode in ["preserve_trigger", "oversized_call"] {
            let dir = tempfile::tempdir().unwrap();
            let brain = Arc::new(CompactionAuditBrain {
                seen_windows: Mutex::new(Vec::new()),
                mode,
                step: AtomicUsize::new(0),
            });
            let mut rt = HostRuntime::open_with_brain(
                dir.path().join("eja"),
                brain.clone(),
                Arc::new(|_| {}),
            )
            .unwrap();
            let mut cfg = configured(vec![]);
            cfg.window_max_bytes = Some(2048);
            rt.save_config(cfg);
            for i in 0..4 {
                rt.eja
                    .notice(Source::World, format!("old-{i}-{}", "q".repeat(400)))
                    .unwrap();
            }

            let marker = "CRITICAL_UNFINISHED_USER_REQUEST";
            rt.handle_user_message(marker);

            let windows = brain.seen_windows.lock().unwrap();
            assert_eq!(windows.len(), 2, "mode {mode} should run 2 steps");
            for (idx, win) in windows.iter().enumerate() {
                assert!(
                    messages_bytes(win) <= 2048,
                    "mode {mode} step {idx} exceeded budget: {}",
                    messages_bytes(win)
                );
                assert!(
                    win.iter().any(|msg| msg["content"]
                        .as_str()
                        .is_some_and(|text| text.contains(marker))),
                    "mode {mode} step {idx} dropped user trigger"
                );
            }
        }
    }

    #[test]
    fn read_tool_returns_full_60k_fact_in_default_window_and_paginates_in_small_window() {
        let big = "记".repeat(20_000);

        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(CompactionAuditBrain {
            seen_windows: Mutex::new(Vec::new()),
            mode: "read_large_fact",
            step: AtomicUsize::new(0),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(configured(vec![]));
        let fact_id = rt.eja.notice(Source::World, &big).unwrap();
        assert_eq!(fact_id, 1);
        rt.handle_user_message("读第 1 条");
        let windows = brain.seen_windows.lock().unwrap();
        let tool_msg = windows[1].last().unwrap();
        let payload: Value = serde_json::from_str(tool_msg["content"].as_str().unwrap()).unwrap();
        assert_eq!(payload["id"], 1);
        assert_eq!(payload["fact"]["text"], big);

        let escaped = "{\"id\":12,\"active\":true}\n".repeat(1000);
        for (kind, body) in [
            (ProviderKind::OpenAi, &big),
            (ProviderKind::Anthropic, &escaped),
        ] {
            let small_dir = tempfile::tempdir().unwrap();
            let small_brain = Arc::new(CompactionAuditBrain {
                seen_windows: Mutex::new(Vec::new()),
                mode: "read_paginated",
                step: AtomicUsize::new(0),
            });
            let mut small_rt = HostRuntime::open_with_brain(
                small_dir.path().join("eja"),
                small_brain.clone(),
                Arc::new(|_| {}),
            )
            .unwrap();
            let mut cfg = configured(vec![]);
            cfg.window_max_bytes = Some(8192);
            cfg.providers[0].kind = kind;
            small_rt.save_config(cfg);
            let id = small_rt.eja.notice(Source::World, body).unwrap();
            let original = serde_json::to_string(&small_rt.eja.evidence(id).unwrap()).unwrap();
            small_rt.handle_user_message("分页读第 1 条");

            let small_windows = small_brain.seen_windows.lock().unwrap();
            assert!(small_windows.len() > 2);
            for win in small_windows.iter() {
                assert!(messages_bytes(win) <= 8192);
            }
            let mut reassembled = String::new();
            for window in &small_windows[1..] {
                let content = &window.last().unwrap()["content"];
                let page: Value = serde_json::from_str(
                    content
                        .as_str()
                        .or_else(|| content[0]["content"].as_str())
                        .unwrap(),
                )
                .unwrap();
                assert_eq!(page["offset"], reassembled.len());
                reassembled.push_str(page["chunk"].as_str().unwrap());
                if page["truncated"] == true {
                    assert_eq!(page["next_offset"], reassembled.len());
                }
            }
            assert_eq!(reassembled, original);
        }
    }

    #[test]
    fn silent_turn_persists_the_wake_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("eja");
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![
                Ok(tool_reply(
                    "w",
                    "wake",
                    json!({"delay_seconds": 3600, "reason": "once"}),
                )),
                Ok(text_reply("")),
            ]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(data.clone(), brain.clone(), Arc::new(|_| {})).unwrap();
        rt.save_config(configured(vec![]));
        rt.handle_user_message("请预约一次，随后保持沉默");
        assert!(!rt.has_pending_trigger());
        assert_eq!(watch::pending_wakes(&rt.eja).unwrap().len(), 1);
        drop(rt);
        let mut rt = HostRuntime::open_with_brain(data, brain.clone(), Arc::new(|_| {})).unwrap();
        rt.process_pending_turn();
        assert_eq!(watch::pending_wakes(&rt.eja).unwrap().len(), 1);
        assert_eq!(brain.seen_windows.lock().unwrap().len(), 2);
    }

    #[test]
    fn unusable_window_keeps_the_request_until_configuration_recovers() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![Ok(text_reply("seen"))]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        let mut cfg = configured(vec![]);
        cfg.window_max_bytes = Some(1);
        rt.save_config(cfg);
        rt.handle_user_message("pending");
        assert!(rt.has_pending_trigger());
        assert!(brain.seen_windows.lock().unwrap().is_empty());
        let mut cfg = configured(vec![]);
        cfg.window_max_bytes = Some(256);
        rt.save_config(cfg);
        assert!(!rt.has_pending_trigger());
        let windows = brain.seen_windows.lock().unwrap();
        assert_eq!(windows.len(), 1);
        assert!(messages_bytes(&windows[0]) <= 256);
    }

    #[test]
    fn simultaneous_wakes_each_reach_the_model_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![Ok(text_reply("first")), Ok(text_reply("second"))]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        let mut cfg = configured(vec![]);
        cfg.window_max_bytes = Some(2048);
        rt.save_config(cfg);
        let alarms = ["alarm-alpha", "alarm-beta"].map(|marker| WakeAlarm {
            id: marker.into(),
            fire_at_unix: 1,
            fire_at_display: "00:00:01".into(),
            reason: format!("{marker} {}", "x".repeat(1400)),
            guard: None,
        });
        watch::schedule_wakes(&rt.eja, &alarms).unwrap();
        rt.tick_timers().unwrap();
        let windows = brain.seen_windows.lock().unwrap();
        assert_eq!(windows.len(), 2);
        let contains = |window: &[Value], marker: &str| {
            window
                .iter()
                .any(|m| m["content"].as_str().is_some_and(|s| s.contains(marker)))
        };
        assert!(contains(&windows[0], "alarm-alpha"));
        assert!(!contains(&windows[0], "alarm-beta"));
        assert!(contains(&windows[1], "alarm-beta"));
        assert_eq!(windows[1].last().unwrap()["role"], "user");
        assert!(windows.iter().all(|w| messages_bytes(w) <= 2048));
        assert!(!rt.has_pending_trigger());
    }

    #[test]
    fn saved_anchor_at_pending_trigger_restores_user_request() {
        let dir = tempfile::tempdir().unwrap();
        let core = dir.path().join("ai.eja.kernel");
        fs::create_dir(&core).unwrap();
        let eja = eja::open(core.join("subject.db")).unwrap();
        eja.notice(Source::Person, "original request").unwrap();
        eja.keep(None, "later concern").unwrap();
        state::save_anchor(&eja, 1).unwrap();
        drop(eja);
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![Ok(text_reply(""))]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(dir.path().join("eja"), brain.clone(), Arc::new(|_| {}))
                .unwrap();
        rt.save_config(configured(vec![]));
        assert!(brain.seen_windows.lock().unwrap()[0]
            .iter()
            .any(|m| m["content"]
                .as_str()
                .is_some_and(|s| s.contains("original request"))));
        assert!(!rt.has_pending_trigger());
    }

    #[test]
    fn restart_resumes_pending_clock_wake_after_a_settled_turn() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("eja");
        let core_dir = dir.path().join("ai.eja.kernel");
        fs::create_dir_all(&data_dir).unwrap();
        fs::create_dir_all(&core_dir).unwrap();
        {
            let eja = eja::open(core_dir.join("subject.db")).unwrap();
            let trigger = eja.notice(Source::Person, "消息").unwrap();
            state::complete_turn(&eja, trigger, "回复").unwrap();
            eja.notice(Source::Clock, "定时唤醒：重启前的提醒").unwrap();
        }
        let core_root = TrustedDir::open(&core_dir).unwrap();
        configured(vec![]).save_models(&core_root).unwrap();

        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "chat",
        });
        let mut rt =
            HostRuntime::open_with_brain(data_dir, brain.clone(), Arc::new(|_| {})).unwrap();
        assert!(rt.has_pending_trigger());
        rt.process_pending_turn();
        assert_eq!(brain.judge_calls.load(Ordering::SeqCst), 1);
        assert!(!rt.has_pending_trigger());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn registered_check_drives_silent_watch_and_verified_release_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("eja");
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![
                Ok(tool_reply(
                    "register",
                    "promote_tool",
                    json!({
                        "name":"ready", "file":"status.txt", "equals":"ready"
                    }),
                )),
                Ok(tool_reply(
                    "keep",
                    "keep",
                    json!({"text":"等状态就绪","checker":"ready"}),
                )),
                Ok(tool_reply(
                    "wake",
                    "wake",
                    json!({
                        "delay_seconds":10, "reason":"检查状态", "guard_tool":"ready","max_checks":3
                    }),
                )),
                Ok(text_reply("已守望")),
            ]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let open = || {
            let sink = events.clone();
            HostRuntime::open_with_brain(
                data.clone(),
                brain.clone(),
                Arc::new(move |event| sink.lock().unwrap().push(event)),
            )
            .unwrap()
        };
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(100));
        let open_subject = || {
            let clock = clock.clone();
            eja::open(dir.path().join("ai.eja.kernel/subject.db"))
                .unwrap()
                .with_clock(move || Timestamp(clock.load(Ordering::SeqCst)))
        };
        let mut rt = open();
        rt.eja = open_subject();
        rt.save_config(configured(vec![]));
        let status = data.join("status.txt");
        fs::write(&status, "waiting").unwrap();
        rt.handle_user_message("检查状态");
        let concern = rt.eja.concerns(rt.eja.revision().unwrap()).unwrap()[0].id;
        let passive = rt
            .eja
            .notice(Source::World, "检查规则 ready 已命中")
            .unwrap();
        assert!(!rt.has_pending_trigger());
        assert!(concern::release_with_witness(&rt.eja, concern, None).is_err());
        assert!(concern::release_with_witness(&rt.eja, concern, Some(passive)).is_err());

        clock.store(110, Ordering::SeqCst);
        rt.tick_timers().unwrap();
        assert_eq!(rt.eja.revision().unwrap(), passive);
        assert_eq!(brain.seen_windows.lock().unwrap().len(), 4);
        drop(rt);

        fs::write(&status, "ready\n").unwrap();
        clock.store(120, Ordering::SeqCst);
        let mut rt = open();
        rt.eja = open_subject();
        let hit = passive + 1;
        brain.replies.lock().unwrap().extend([
            Ok(tool_reply(
                "reschedule",
                "wake",
                json!({"delay_seconds":10, "reason":"重复检查", "guard_tool":"ready"}),
            )),
            Ok(tool_reply(
                "release",
                "release",
                json!({"concern": concern,"witness_fact_id":hit}),
            )),
            Ok(text_reply("状态已就绪")),
        ]);
        rt.tick_timers().unwrap();
        assert!(matches!(rt.eja.read(hit).unwrap().fact, Fact::Noticed {
            source: Source::World, text
        } if text.contains("ready")));
        let persisted = open_subject().evidence(concern).unwrap().latest.unwrap();
        assert_eq!(
            persisted.fact,
            Fact::Released {
                concern,
                witness_fact_id: Some(hit)
            }
        );
        assert!(rt
            .eja
            .concerns(rt.eja.revision().unwrap())
            .unwrap()
            .is_empty());
        let pending = watch::pending_wakes(&rt.eja).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].reason, "重复检查");
        assert_eq!(brain.seen_windows.lock().unwrap().len(), 7);
        drop(rt);

        let mut rt = open();
        rt.eja = open_subject();
        assert_eq!(watch::pending_wakes(&rt.eja).unwrap(), pending);
        let before = rt.eja.revision().unwrap();
        clock.store(130, Ordering::SeqCst);
        brain.replies.lock().unwrap().push(Ok(text_reply("")));
        rt.tick_timers().unwrap();
        assert_eq!(rt.eja.revision().unwrap(), before + 1);
        assert!(matches!(
            rt.eja.read(before + 1).unwrap().fact,
            Fact::Noticed {
                source: Source::World,
                ..
            }
        ));
        assert!(watch::pending_wakes(&rt.eja).unwrap().is_empty());
        assert_eq!(brain.seen_windows.lock().unwrap().len(), 8);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|ev| ev["event"] == "notify")
                .count(),
            1
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn registered_check_rejects_changes_to_rule_and_unsafe_files() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let data = TrustedDir::open(dir.path()).unwrap();
        let eja = eja::open(":memory:").unwrap();
        assert!(
            watch::register_check(&eja, "unsafe", "../private", Some("yes"), None, None).is_err()
        );
        watch::register_check(&eja, "ready", "status.txt", Some("yes"), None, None).unwrap();
        assert!(
            watch::register_check(&eja, "ready", "other.txt", Some("yes"), None, None).is_err()
        );
        let check = watch::registered_check(&eja, "ready").unwrap();
        assert!(!check.matches(&data).unwrap());
        fs::write(dir.path().join("target"), "yes").unwrap();
        symlink("target", dir.path().join("status.txt")).unwrap();
        assert!(check.matches(&data).is_err());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn predicate_checks_wake_dedup_cancel_and_silent_proactive_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("eja");
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(vec![
                // Turn 1: register `not_equals: ""` check on inbox.md, keep concern, revise concern,
                // schedule two wakes with same reason (second replaces first), schedule a test wake and cancel it,
                // and schedule guarded wake on `inbox_nonempty`.
                Ok(tool_reply(
                    "p1",
                    "promote_tool",
                    json!({
                        "name": "inbox_nonempty",
                        "file": "inbox.md",
                        "not_equals": "",
                        "contains": "紧急"
                    }),
                )),
                Ok(tool_reply(
                    "k1",
                    "keep",
                    json!({ "text": "守望 inbox.md 紧急消息", "checker": "inbox_nonempty" }),
                )),
                Ok(tool_reply(
                    "k2",
                    "keep",
                    json!({
                        "concern": 2,
                        "text": "守望 inbox.md 紧急消息（已激活）\n验收规则：inbox_nonempty"
                    }),
                )),
                Ok(tool_reply(
                    "w1",
                    "wake",
                    json!({ "delay_seconds": 60, "reason": "提醒喝水" }),
                )),
                Ok(tool_reply(
                    "w2",
                    "wake",
                    json!({ "delay_seconds": 120, "reason": "提醒喝水" }),
                )),
                Ok(tool_reply(
                    "w_tmp",
                    "wake",
                    json!({ "delay_seconds": 86400, "reason": "校准测试" }),
                )),
                Ok(tool_reply(
                    "w_cancel",
                    "wake",
                    json!({ "delay_seconds": 0, "reason": "校准测试" }),
                )),
                Ok(tool_reply(
                    "w_guard",
                    "wake",
                    json!({
                        "delay_seconds": 10,
                        "reason": "守望 inbox",
                        "guard_tool": "inbox_nonempty",
                        "max_checks": 5
                    }),
                )),
                Ok(text_reply("已部署静默守望")),
            ]),
            seen_windows: Mutex::new(Vec::new()),
        });
        let events = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = events.clone();
        let clock = Arc::new(std::sync::atomic::AtomicI64::new(1_700_000_000));
        let mut rt = HostRuntime::open_with_brain(
            data.clone(),
            brain.clone(),
            Arc::new(move |event| sink.lock().unwrap().push(event)),
        )
        .unwrap();
        let clock_ref = clock.clone();
        rt.eja = eja::open(dir.path().join("ai.eja.kernel/subject.db"))
            .unwrap()
            .with_clock(move || Timestamp(clock_ref.load(Ordering::SeqCst)));
        rt.save_config(configured(vec![]));

        let inbox = data.join("inbox.md");
        fs::write(&inbox, "\n").unwrap();
        rt.handle_user_message("开始守望");

        // 1. Concern revision must not duplicate `验收规则：inbox_nonempty`
        let concerns = rt.eja.concerns(rt.eja.revision().unwrap()).unwrap();
        assert_eq!(concerns.len(), 1);
        assert_eq!(
            concerns[0].text.matches("验收规则：inbox_nonempty").count(),
            1
        );
        let concern_id = concerns[0].id;

        // 2. Wakes deduplicated by reason and cancelled via delay_seconds: 0
        let wakes = watch::pending_wakes(&rt.eja).unwrap();
        assert_eq!(wakes.len(), 2);
        let drink_wake = wakes.iter().find(|w| w.reason == "提醒喝水").unwrap();
        assert_eq!(drink_wake.fire_at_unix, 1_700_000_120);
        assert!(
            drink_wake.fire_at_display.contains('-'),
            "fire_at_display must include YYYY-MM-DD date: {}",
            drink_wake.fire_at_display
        );

        // 3. Guarded wake at t+10 with empty inbox and t+20 with non-matching inbox stays 100% silent (0 LLM calls)
        let calls_before = brain.seen_windows.lock().unwrap().len();
        clock.store(1_700_000_010, Ordering::SeqCst);
        rt.tick_timers().unwrap();
        fs::write(&inbox, "普通通知：无事发生\n").unwrap();
        clock.store(1_700_000_020, Ordering::SeqCst);
        rt.tick_timers().unwrap();
        assert_eq!(brain.seen_windows.lock().unwrap().len(), calls_before);

        // 4. Plain wake fires at t+120, model replies "（保持沉默）" -> settles without Said fact or notify event!
        brain
            .replies
            .lock()
            .unwrap()
            .push(Ok(text_reply("（保持沉默）")));
        clock.store(1_700_000_120, Ordering::SeqCst);
        // Push guarded wake forward so only the plain wake fires here
        fs::write(&inbox, "普通通知\n").unwrap();
        rt.tick_timers().unwrap();
        assert!(!rt.has_pending_trigger());
        assert!(
            !rt.snapshot()
                .stream
                .iter()
                .any(|item| item.text.contains("保持沉默")),
            "explicit silence marker must not record a Said fact"
        );
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|ev| ev["event"] == "notify")
                .count(),
            0
        );

        // 5. Write matching message to inbox.md; guarded wake fires and model releases concern
        fs::write(&inbox, "紧急：请立即汇报\n").unwrap();
        let next_fact_id = rt.eja.revision().unwrap() + 1;
        brain.replies.lock().unwrap().extend([
            Ok(tool_reply(
                "rel",
                "release",
                json!({ "concern": concern_id, "witness_fact_id": next_fact_id }),
            )),
            Ok(text_reply("收到紧急消息")),
        ]);
        clock.store(1_700_000_130, Ordering::SeqCst);
        rt.tick_timers().unwrap();
        assert!(rt
            .eja
            .concerns(rt.eja.revision().unwrap())
            .unwrap()
            .is_empty());
        assert!(watch::pending_wakes(&rt.eja).unwrap().is_empty());
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|ev| ev["event"] == "notify" && ev["body"] == "收到紧急消息")
                .count(),
            1
        );
    }

    #[test]
    fn http_mcp_capability_oauth_flow_persists_kernel_token_and_auto_refreshes() {
        use std::io::{BufRead, BufReader, Read};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let base = format!("http://127.0.0.1:{port}");
        let base_srv = base.clone();
        let active_token = Arc::new(Mutex::new("tok_initial".to_string()));
        let active_token_srv = Arc::clone(&active_token);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        listener.set_nonblocking(true).unwrap();
        let server = std::thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(10));
                    continue;
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut reader = BufReader::new(&mut stream);
                let mut req = String::new();
                if reader.read_line(&mut req).unwrap() == 0 {
                    continue;
                }
                let mut body_len = 0;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            body_len = value.trim().parse().unwrap();
                        }
                    }
                    req.push_str(&line);
                }
                let mut body = vec![0; body_len];
                reader.read_exact(&mut body).unwrap();
                let body_part = std::str::from_utf8(&body).unwrap();
                let first_line = req.lines().next().unwrap_or("");

                let (status, extra_hdr, resp_body) = if first_line
                    .contains("/.well-known/oauth-protected-resource")
                {
                    (
                        "200 OK",
                        String::new(),
                        json!({
                            "authorization_servers": [format!("{base_srv}/login/oauth")],
                            "scopes_supported": ["repo"]
                        })
                        .to_string(),
                    )
                } else if first_line.contains("/.well-known/oauth-authorization-server") {
                    (
                        "200 OK",
                        String::new(),
                        json!({
                            "issuer": format!("{base_srv}/login/oauth"),
                            "device_authorization_endpoint": format!("{base_srv}/login/device/code"),
                            "token_endpoint": format!("{base_srv}/login/oauth/access_token")
                        })
                        .to_string(),
                    )
                } else if first_line.contains("/login/device/code") {
                    (
                        "200 OK",
                        String::new(),
                        json!({
                            "device_code": "dev_code_1",
                            "user_code": "1111-2222",
                            "verification_uri": format!("{base_srv}/login/device"),
                            "interval": 1,
                            "expires_in": 60
                        })
                        .to_string(),
                    )
                } else if first_line.contains("/login/oauth/access_token") {
                    if body_part.contains("grant_type=refresh_token") {
                        *active_token_srv.lock().unwrap() = "tok_refreshed".into();
                        (
                            "200 OK",
                            String::new(),
                            json!({
                                "access_token": "tok_refreshed",
                                "refresh_token": "ref_2"
                            })
                            .to_string(),
                        )
                    } else {
                        (
                            "200 OK",
                            String::new(),
                            json!({
                                "access_token": "tok_initial",
                                "refresh_token": "ref_1"
                            })
                            .to_string(),
                        )
                    }
                } else if first_line.contains("/mcp") {
                    let expected_auth =
                        format!("authorization: bearer {}", active_token_srv.lock().unwrap());
                    let authorized = req
                        .lines()
                        .any(|line| line.trim().to_ascii_lowercase() == expected_auth);
                    if !authorized {
                        (
                            "401 Unauthorized",
                            format!(
                                "WWW-Authenticate: Bearer resource_metadata=\"{base_srv}/.well-known/oauth-protected-resource/mcp\"\r\n"
                            ),
                            json!({"error": "unauthorized"}).to_string(),
                        )
                    } else {
                        let rpc: Value = serde_json::from_str(body_part).unwrap();
                        let id = &rpc["id"];
                        let method = rpc["method"].as_str().unwrap();
                        let headers = req.to_ascii_lowercase();
                        assert!(headers.contains("mcp-protocol-version: 2026-07-28\r\n"));
                        assert!(headers.contains(&format!("mcp-method: {method}\r\n")));
                        assert_eq!(
                            rpc["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
                            "2026-07-28"
                        );
                        assert_eq!(
                            rpc["params"]["_meta"]["io.modelcontextprotocol/clientCapabilities"],
                            json!({})
                        );
                        let body = match method {
                            "tools/list" => json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "resultType": "complete",
                                    "tools": [{
                                        "name": "whoami",
                                        "description": "Return current identity",
                                        "inputSchema": {"type": "object", "properties": {
                                            "context": {"type": "object", "properties": {
                                                "region": {"type": "string", "x-mcp-header": "Region"}
                                            }}
                                        }}
                                    }]
                                }
                            })
                            .to_string(),
                            "tools/call" => {
                                assert!(headers.contains("mcp-name: whoami\r\n"));
                                assert!(req.lines().any(|line| line == "Mcp-Param-Region: =?base64?5LiK5rW3?="));
                                assert_eq!(rpc["params"]["arguments"]["context"]["region"], "上海");
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "result": {
                                        "resultType": "complete",
                                        "content": [],
                                        "structuredContent": {
                                            "identity": format!("authed:{}", active_token_srv.lock().unwrap())
                                        }
                                    }
                                }).to_string()
                            }
                            _ => panic!("unexpected MCP method {method}"),
                        };
                        ("200 OK", String::new(), body)
                    }
                } else {
                    ("404 Not Found", String::new(), "{}".to_string())
                };

                let resp = format!(
                    "HTTP/1.1 {status}\r\n{extra_hdr}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("eja");
        let brain = Arc::new(ScriptedBrain {
            replies: Mutex::new(Vec::new()),
            seen_windows: Mutex::new(Vec::new()),
        });
        let mut rt =
            HostRuntime::open_with_brain(data_dir.clone(), brain.clone(), Arc::new(|_| {}))
                .unwrap();

        let mut headers = std::collections::BTreeMap::new();
        headers.insert("X-OAuth-Client-Id".into(), "cli_test".into());
        let cfg = configured(vec![CapabilityConfig {
            id: "gh".into(),
            name: "GitHub".into(),
            enabled: true,
            transport: CapabilityTransport::Http {
                url: format!("{base}/mcp"),
                headers,
            },
        }]);
        rt.save_config(cfg);

        let snap0 = rt.snapshot();
        assert_eq!(snap0.capability_statuses.len(), 2);
        assert!(!snap0.capability_statuses[1].connected);
        assert!(snap0.capability_statuses[1].auth_required);

        rt.oauth_capability("gh".into());
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            rt.tick_timers().unwrap();
            if rt.snapshot().capability_statuses[1].connected {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let snap1 = rt.snapshot();
        assert!(snap1.capability_statuses[1].connected);
        assert!(!snap1.capability_statuses[1].auth_required);
        assert_eq!(snap1.capability_statuses[1].tools.len(), 1);

        let core_oauth_path = dir.path().join("ai.eja.kernel").join("oauth.json");
        assert!(
            core_oauth_path.exists(),
            "oauth.json must live in kernel dir"
        );
        let capabilities_raw = fs::read_to_string(data_dir.join("capabilities.json")).unwrap();
        assert!(
            !capabilities_raw.contains("tok_initial"),
            "capabilities.json must not contain OAuth access token"
        );

        // Rotate server token to force 401 -> automatic refresh_token exchange during tool call!
        *active_token.lock().unwrap() = "rotated_away".into();
        brain.replies.lock().unwrap().extend([
            Ok(tool_reply(
                "c1",
                "cap_gh_whoami",
                json!({"context":{"region":"上海"}}),
            )),
            Ok(text_reply("调用成功")),
        ]);
        rt.handle_user_message("测试刷新");

        let seen = brain.seen_windows.lock().unwrap();
        let last_win = seen.last().unwrap();
        assert!(
            last_win
                .iter()
                .any(|m| m.to_string().contains("authed:tok_refreshed")),
            "expected auto-refreshed token in tool output: {last_win:?}"
        );

        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn execution_status_comes_from_the_journal_receipt() {
        let eja = eja::open(":memory:").unwrap();
        let said = eja.say("已经执行并核验。").unwrap();
        let acted = eja.act(said, "check", json!({})).unwrap().id;
        let observed = eja.finish(acted, Outcome::Observed("ok".into())).unwrap();
        let stream = build_stream(&eja.recent(10).unwrap(), &HashSet::new());
        assert_eq!(stream.len(), 2);
        assert!(stream[0].outcome_status.is_none() && stream[0].receipt_id.is_none());
        assert_eq!(stream[1].outcome_status.as_deref(), Some("observed"));
        assert_eq!(stream[1].receipt_id, Some(observed.id));
    }

    #[test]
    fn normalize_reply_text_only_folds_silence_markers_on_proactive_turns() {
        assert_eq!(normalize_reply_text("   ", false), "");
        assert_eq!(normalize_reply_text("沉默", false), "沉默");
        assert_eq!(normalize_reply_text("silent", false), "silent");
        assert_eq!(normalize_reply_text("（保持沉默）", true), "");
        assert_eq!(normalize_reply_text("silent", true), "");
        assert_eq!(normalize_reply_text("提醒内容", true), "提醒内容");
        assert_eq!(normalize_reply_text("仍为空", true), "仍为空");
        assert_eq!(normalize_reply_text("未就绪", true), "未就绪");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn rule_registration_does_not_depend_on_bindings_or_pending_wake_limit() {
        let eja = eja::open(":memory:").unwrap();
        let mut alarms = Vec::new();
        for idx in 0..65 {
            let name = format!("check{idx}");
            watch::register_check(&eja, &name, "status.txt", Some("ok"), None, None).unwrap();
            concern::keep_with_check(&eja, None, &format!("挂念 {idx}"), Some(&name)).unwrap();
            alarms.push(WakeAlarm {
                id: name.clone(),
                fire_at_unix: 100,
                fire_at_display: "at 100".into(),
                reason: name.clone(),
                guard: Some(watch::WakeGuard {
                    checker: name,
                    interval_seconds: 1,
                    remaining: Some(1),
                }),
            });
        }
        assert!(watch::registered_check(&eja, "check0").is_ok());
        assert!(watch::registered_check(&eja, "check64").is_ok());
        watch::schedule_wakes(&eja, &alarms[..64]).unwrap();
        let pending = watch::pending_wakes(&eja).unwrap();
        assert_eq!(pending.len(), 64);
        assert!(watch::schedule_wakes(&eja, &alarms[64..]).is_err());
        assert_eq!(watch::pending_wakes(&eja).unwrap(), pending);
        watch::cancel_wakes(&eja, "check0", None).unwrap();
        watch::schedule_wakes(&eja, &alarms[64..]).unwrap();
        assert_eq!(watch::pending_wakes(&eja).unwrap().len(), 64);
        assert!(watch::registered_check(&eja, "check0").is_ok());
    }

    #[test]
    fn frontend_call_capability_enforces_enabled_gate_injects_scoped_dir_and_emits_changed() {
        let dir = tempfile::tempdir().unwrap();
        let exec_script = dir.path().join("desk_cap.py");
        fs::write(
            &exec_script,
            r#"import json, os, pathlib, sys
args = json.load(sys.stdin)
cap_id = os.environ["EJA_CAPABILITY_ID"]
cap_dir = pathlib.Path(os.environ["EJA_CAPABILITY_DATA_DIR"])
state_file = cap_dir / "state.json"
if args.get("action") == "write":
    state_file.write_text(json.dumps({"value": args["value"]}), encoding="utf-8")
    print(json.dumps({"id": cap_id, "saved": args["value"]}))
elif args.get("action") == "read":
    data = json.loads(state_file.read_text(encoding="utf-8")) if state_file.exists() else {}
    print(json.dumps({"id": cap_id, "value": data.get("value")}))
"#,
        )
        .unwrap();

        let brain = Arc::new(MockBrain {
            judge_calls: AtomicUsize::new(0),
            mode: "simple",
        });
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&events);
        let data_dir = dir.path().join("eja");
        let mut rt = HostRuntime::open_with_brain(
            data_dir.clone(),
            brain,
            Arc::new(move |event| sink.lock().unwrap().push(event)),
        )
        .unwrap();

        let make_desk = |enabled: bool| CapabilityConfig {
            id: "desk".into(),
            name: "Desk".into(),
            enabled,
            transport: CapabilityTransport::Exec {
                command: "/usr/bin/python3".into(),
                args: vec![exec_script.display().to_string()],
                env: BTreeMap::new(),
                description: "Desk capability".into(),
                schema: None,
            },
        };

        rt.save_config(configured(vec![make_desk(true)]));
        events.lock().unwrap().clear();
        let revision_before = rt.eja.revision().unwrap();

        rt.call_capability(
            "req-1".into(),
            "cap.desk".into(),
            json!({ "action": "write", "value": "briefing" }),
            Arc::clone(&rt.emit),
        );
        for thread in rt.frontend_calls.drain(..) {
            thread.join().unwrap();
        }
        {
            let log = events.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0]["event"], "capability_result");
            assert_eq!(log[0]["id"], "req-1");
            assert_eq!(log[0]["ok"], true);
            let out: Value = serde_json::from_str(log[0]["output"].as_str().unwrap()).unwrap();
            assert_eq!(out["id"], "desk");
            assert_eq!(out["saved"], "briefing");
        }
        assert_eq!(rt.eja.revision().unwrap(), revision_before);
        assert!(data_dir.join("capabilities/desk/data/state.json").is_file());

        rt.save_config(configured(vec![make_desk(false)]));
        events.lock().unwrap().clear();

        rt.call_capability(
            "req-2".into(),
            "cap.desk".into(),
            json!({ "action": "read" }),
            Arc::clone(&rt.emit),
        );
        {
            let log = events.lock().unwrap();
            assert_eq!(log.len(), 1);
            assert_eq!(log[0]["event"], "capability_result");
            assert_eq!(log[0]["id"], "req-2");
            assert_eq!(log[0]["ok"], false);
            assert!(log[0]["error"]
                .as_str()
                .unwrap()
                .contains("能力已关闭: desk"));
        }
    }
}
