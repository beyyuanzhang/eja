mod process;

use self::process::{execute_shell, run_process, ProcessInput};
use crate::config::{CapabilityConfig, CapabilityTransport};
use crate::http::{post_bytes, truncate_utf8, HttpError, HttpResponse};
use crate::oauth::{is_auth_error, OAuthStore, OAuthToken};
use crate::sandbox::{kill_process_tree, write_process_input, Sandbox, TrustedDir};
use crate::tool::{ModelImage, ToolExecution, MAX_TOOL_IMAGE_BYTES};
use base64::{engine::general_purpose::STANDARD, Engine};
use eja_core::Outcome;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;
use std::io::{BufRead, BufReader};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
    Arc, Mutex, TryLockError,
};
use std::thread;
use std::time::{Duration, Instant};

const MCP_TIMEOUT: Duration = Duration::from_secs(30);
const TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_OUTCOME_BYTES: usize = 32 * 1024;
const MAX_STDERR_BYTES: usize = 4 * 1024;
const PROTOCOL_VERSION: &str = "2026-07-28";

#[derive(Debug, PartialEq, Eq)]
enum RequestError {
    Failed(String),
    Unknown(String),
}

impl RequestError {
    fn into_message(self) -> String {
        match self {
            Self::Failed(message) | Self::Unknown(message) => message,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CapabilityToolSummary {
    pub name: String,
    pub description: String,
    pub capability: String,
}

#[derive(Debug, Clone)]
pub struct CapabilityTool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub capability: String,
    http_header_params: Vec<HeaderParam>,
}

impl CapabilityTool {
    fn summary(&self) -> CapabilityToolSummary {
        CapabilityToolSummary {
            name: self.name.clone(),
            description: self.description.clone(),
            capability: self.capability.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CapabilityStatus {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub connected: bool,
    pub auth_required: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub tools: Vec<CapabilityToolSummary>,
}

fn request_message(id: u64, method: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": PROTOCOL_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
        "io.modelcontextprotocol/clientInfo": { "name": "eja", "version": env!("CARGO_PKG_VERSION") }
    });
    json!({
        "jsonrpc": "2.0", "id": id, "method": method, "params": params
    })
}

struct StdioConnection {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<String>,
    stderr: Arc<Mutex<String>>,
    next_id: u64,
    broken: bool,
}

impl StdioConnection {
    fn connect(
        sandbox: &Sandbox,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let mut cmd = sandbox.command(command, args);
        cmd.envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd
            .spawn()
            .map_err(|err| format!("启动 MCP 进程失败 ({command}): {err}"))?;
        let stdin = child.stdin.take().ok_or("无法打开 MCP stdin")?;
        let stdout = child.stdout.take().ok_or("无法打开 MCP stdout")?;
        let stderr = Arc::new(Mutex::new(String::new()));
        if let Some(err_pipe) = child.stderr.take() {
            let buf = Arc::clone(&stderr);
            thread::spawn(move || {
                let reader = BufReader::new(err_pipe);
                for line in reader.lines().map_while(Result::ok) {
                    let mut guard = buf.lock().unwrap_or_else(|err| err.into_inner());
                    if !guard.is_empty() {
                        guard.push('\n');
                    }
                    guard.push_str(&line);
                    if guard.len() > MAX_STDERR_BYTES {
                        let drop_to = guard.len() - MAX_STDERR_BYTES;
                        let start = guard.ceil_char_boundary(drop_to);
                        guard.drain(..start);
                    }
                }
            });
        }
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            rx,
            stderr,
            next_id: 1,
            broken: false,
        })
    }

    fn send(&mut self, msg: &Value, deadline: Instant) -> Result<(), String> {
        let mut line = serde_json::to_vec(msg).map_err(|err| err.to_string())?;
        line.push(b'\n');
        write_process_input(&mut self.stdin, &line, deadline).map_err(|err| {
            self.broken = true;
            self.with_stderr(format!("写入 MCP 请求失败: {err}"))
        })
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, RequestError> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = request_message(id, method, params);
        let deadline = Instant::now() + timeout;
        self.send(&msg, deadline).map_err(RequestError::Unknown)?;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.broken = true;
                return Err(RequestError::Unknown(
                    self.with_stderr(format!("MCP 请求超时 ({method})")),
                ));
            }
            let raw = match self
                .rx
                .recv_timeout(remaining.min(Duration::from_millis(50)))
            {
                Ok(raw) => raw,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
                        return Err(RequestError::Unknown(format!("MCP 请求已中止 ({method})")));
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.broken = true;
                    return Err(RequestError::Unknown(
                        self.with_stderr(format!("MCP 响应超时或进程退出 ({method})")),
                    ));
                }
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if !matches_response_id(&val, id) {
                continue;
            }
            return extract_jsonrpc_result(&val, "MCP 返回错误");
        }
    }

    fn with_stderr(&self, message: String) -> String {
        let err = self
            .stderr
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .trim()
            .to_string();
        if err.is_empty() {
            message
        } else {
            format!("{message}\n[stderr]\n{err}")
        }
    }
}

impl Drop for StdioConnection {
    fn drop(&mut self) {
        kill_process_tree(&mut self.child);
    }
}

struct HttpConnection {
    url: String,
    headers: BTreeMap<String, String>,
    next_id: u64,
}

impl HttpConnection {
    fn new(url: &str, headers: &BTreeMap<String, String>) -> Self {
        Self {
            url: url.trim().to_string(),
            headers: headers
                .iter()
                .filter(|(name, _)| {
                    let name = name.to_ascii_lowercase();
                    !matches!(
                        name.as_str(),
                        "accept"
                            | "content-type"
                            | "mcp-protocol-version"
                            | "mcp-method"
                            | "mcp-name"
                    ) && !name.starts_with("mcp-param-")
                })
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
            next_id: 1,
        }
    }

    fn set_bearer_token(&mut self, token: &str) {
        self.headers
            .retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
        self.headers
            .insert("Authorization".to_string(), format!("Bearer {token}"));
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        tool: Option<&CapabilityTool>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, RequestError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut headers = vec![
            ("Content-Type".into(), "application/json".into()),
            (
                "Accept".into(),
                "application/json, text/event-stream".into(),
            ),
            ("MCP-Protocol-Version".into(), PROTOCOL_VERSION.into()),
            ("Mcp-Method".into(), method.into()),
        ];
        if let Some(name) = params["name"].as_str() {
            headers.push(("Mcp-Name".into(), encode_header_value(name)));
        }
        if let Some(tool) = tool {
            for param in &tool.http_header_params {
                if let Some(header) = param.header(&params["arguments"])? {
                    headers.push(header);
                }
            }
        }
        headers.extend(self.headers.iter().map(|(k, v)| (k.clone(), v.clone())));
        let payload = request_message(id, method, params).to_string();
        let resp = post_bytes(
            &self.url,
            &headers,
            payload.as_bytes(),
            timeout.as_secs().max(1),
            cancel,
        )
        .map_err(|err| match err {
            HttpError::Launch(msg) => RequestError::Failed(msg),
            HttpError::Wait(msg) => RequestError::Unknown(format!("MCP {msg}")),
            HttpError::Transport { exit_code, message } => {
                let msg = format!("MCP HTTP 请求失败: {message}");
                match exit_code {
                    Some(3 | 6 | 7) => RequestError::Failed(msg),
                    _ => RequestError::Unknown(msg),
                }
            }
            HttpError::InvalidResponse(msg) => RequestError::Unknown(msg),
            HttpError::Cancelled => RequestError::Unknown("MCP 请求已中止".into()),
        })?;
        let body = check_mcp_http_status(resp)?;
        let parsed = parse_http_jsonrpc(&body, id).map_err(RequestError::Unknown)?;
        extract_jsonrpc_result(&parsed, "MCP HTTP 返回错误")
    }
}

#[derive(Debug, Clone)]
struct HeaderParam {
    name: String,
    path: Vec<String>,
}

impl HeaderParam {
    fn header(&self, arguments: &Value) -> Result<Option<(String, String)>, RequestError> {
        let value = self.path.iter().fold(arguments, |value, key| &value[key]);
        let encoded = match value {
            Value::Null => return Ok(None),
            Value::String(value) => encode_header_value(value),
            Value::Bool(value) => value.to_string(),
            value => value
                .as_f64()
                .filter(|n| n.fract() == 0.0 && n.abs() < ((1u64 << 53) as f64))
                .map(|n| (n as i64).to_string())
                .ok_or_else(|| {
                    RequestError::Failed(format!("MCP 请求头参数无效: {}", self.name))
                })?,
        };
        Ok(Some((format!("Mcp-Param-{}", self.name), encoded)))
    }
}

fn encode_header_value(value: &str) -> String {
    if !value.is_empty()
        && value.trim() == value
        && value.bytes().all(|c| matches!(c, b'\t' | b' '..=b'~'))
        && !(value.starts_with("=?base64?") && value.ends_with("?="))
    {
        value.into()
    } else {
        format!("=?base64?{}?=", STANDARD.encode(value))
    }
}

fn collect_header_params(
    schema: &Value,
    path: Option<&[String]>,
    params: &mut Vec<HeaderParam>,
) -> Result<(), &'static str> {
    let Some(schema) = schema.as_object() else {
        return Ok(());
    };
    if let Some(name) = schema.get("x-mcp-header") {
        let path = path.filter(|path| !path.is_empty()).ok_or("位置无效")?;
        let name = name
            .as_str()
            .filter(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&c))
            })
            .ok_or("名称无效")?;
        if !matches!(
            schema.get("type").and_then(Value::as_str),
            Some("string" | "integer" | "boolean")
        ) || params
            .iter()
            .any(|param| param.name.eq_ignore_ascii_case(name))
        {
            return Err("类型无效或名称重复");
        }
        params.push(HeaderParam {
            name: name.into(),
            path: path.to_vec(),
        });
    }
    for (key, nested) in schema {
        match key.as_str() {
            "properties" | "patternProperties" | "dependentSchemas" | "dependencies" | "$defs"
            | "definitions" => {
                if let Some(properties) = nested.as_object() {
                    for (name, child) in properties {
                        let child_path = path.filter(|_| key == "properties").map(|path| {
                            let mut path = path.to_vec();
                            path.push(name.clone());
                            path
                        });
                        collect_header_params(child, child_path.as_deref(), params)?;
                    }
                }
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" | "items" if nested.is_array() => {
                for child in nested.as_array().into_iter().flatten() {
                    collect_header_params(child, None, params)?;
                }
            }
            "not"
            | "if"
            | "then"
            | "else"
            | "items"
            | "contains"
            | "additionalItems"
            | "additionalProperties"
            | "propertyNames"
            | "unevaluatedItems"
            | "unevaluatedProperties"
            | "contentSchema" => {
                collect_header_params(nested, None, params)?;
            }
            _ => {}
        }
    }
    Ok(())
}

fn check_mcp_http_status(resp: HttpResponse) -> Result<String, RequestError> {
    if !(200..300).contains(&resp.status) {
        let message = format!(
            "MCP HTTP {}: {}",
            resp.status,
            truncate_utf8(resp.body.trim(), 240)
        );
        return Err(match resp.status {
            400..=407 | 409..=498 => RequestError::Failed(message),
            _ => RequestError::Unknown(message),
        });
    }
    Ok(resp.body)
}

#[cfg(test)]
fn split_http_response(raw: &str) -> Result<String, RequestError> {
    let resp = crate::http::parse_http_response(raw).map_err(|err| match err {
        HttpError::InvalidResponse(msg) => RequestError::Unknown(msg),
        other => RequestError::Unknown(format!("{other:?}")),
    })?;
    check_mcp_http_status(resp)
}

fn extract_jsonrpc_result(val: &Value, default_error: &str) -> Result<Value, RequestError> {
    if let Some(err) = val.get("error").filter(|v| !v.is_null()) {
        let message = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or(default_error);
        return Err(RequestError::Failed(message.to_string()));
    }
    if let Some(result) = val.get("result") {
        return Ok(result.clone());
    }
    Err(RequestError::Unknown(format!(
        "MCP 响应缺少 result 字段: {}",
        truncate_utf8(&val.to_string(), 240)
    )))
}

fn matches_response_id(value: &Value, id: u64) -> bool {
    value["id"].as_u64() == Some(id)
}

fn parse_http_jsonrpc(body: &str, id: u64) -> Result<Value, String> {
    let parse_matching = |data: &str| {
        serde_json::from_str::<Value>(data)
            .ok()
            .filter(|value| matches_response_id(value, id))
    };
    if let Some(result) = parse_matching(body) {
        return Ok(result);
    }
    let mut event_data = String::new();
    for line in body.lines().chain(std::iter::once("")) {
        if let Some(data) = line.strip_prefix("data:") {
            event_data.push_str(data.strip_prefix(' ').unwrap_or(data));
            event_data.push('\n');
        } else if line.is_empty() && !event_data.is_empty() {
            if let Some(result) = parse_matching(&event_data) {
                return Ok(result);
            }
            event_data.clear();
        }
    }
    Err(format!(
        "MCP HTTP 响应缺少匹配请求 ID ({id}) 的结果: {}",
        truncate_utf8(body.trim(), 240)
    ))
}

enum ActiveConnection {
    Builtin,
    Exec,
    Stdio(StdioConnection),
    Http(HttpConnection),
}

impl ActiveConnection {
    fn request(
        &mut self,
        method: &str,
        params: Value,
        tool: Option<&CapabilityTool>,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Value, RequestError> {
        match self {
            Self::Stdio(conn) => conn.request(method, params, timeout, cancel),
            Self::Http(conn) => conn.request(method, params, tool, timeout, cancel),
            Self::Builtin | Self::Exec => Err(RequestError::Failed(
                "非 MCP 能力不支持 JSON-RPC 请求".into(),
            )),
        }
    }

    fn refresh_http_auth(
        &mut self,
        cfg: &CapabilityConfig,
        oauth: &OAuthStore,
        error: &str,
    ) -> bool {
        let (Self::Http(http), CapabilityTransport::Http { headers, .. }) = (self, &cfg.transport)
        else {
            return false;
        };
        if !is_auth_error(error) || has_authorization_header(headers) {
            return false;
        }
        let rejected = http
            .headers
            .get("Authorization")
            .and_then(|value| value.strip_prefix("Bearer "));
        let Some(token) = oauth.refresh(&cfg.id, &http.url, rejected) else {
            return false;
        };
        http.set_bearer_token(&token);
        true
    }

    fn is_alive(&mut self) -> bool {
        match self {
            Self::Stdio(conn) => !conn.broken && matches!(conn.child.try_wait(), Ok(None)),
            Self::Builtin | Self::Exec | Self::Http(_) => true,
        }
    }
}

struct ConnectedCapability {
    connection: Arc<CapabilityConnection>,
    tools: Vec<CapabilityTool>,
}

impl ConnectedCapability {
    fn new(connection: ActiveConnection, tools: Vec<CapabilityTool>) -> Self {
        Self {
            connection: Arc::new(CapabilityConnection {
                transport: Mutex::new(Some(connection)),
                retired: AtomicBool::new(false),
            }),
            tools,
        }
    }
}

struct CapabilityConnection {
    transport: Mutex<Option<ActiveConnection>>,
    retired: AtomicBool,
}

impl CapabilityConnection {
    fn is_alive(&self) -> bool {
        match self.transport.try_lock() {
            Ok(mut transport) => transport.as_mut().is_some_and(ActiveConnection::is_alive),
            Err(TryLockError::WouldBlock) => true,
            Err(TryLockError::Poisoned(_)) => false,
        }
    }
}

impl Drop for ConnectedCapability {
    fn drop(&mut self) {
        self.connection.retired.store(true, Ordering::Release);
        if let Ok(mut transport) = self.connection.transport.try_lock() {
            let _ = transport.take();
        }
    }
}

struct CapabilityEntry {
    config: CapabilityConfig,
    oauth_code: Option<String>,
    connection: Result<Option<ConnectedCapability>, String>,
    generation: u64,
}

impl CapabilityEntry {
    fn needs_discovery(&self) -> bool {
        self.config.enabled && self.config.transport.is_mcp() && matches!(self.connection, Ok(None))
    }
}

pub struct CapabilityDiscovery {
    pub generation: u64,
    config: CapabilityConfig,
    sandbox: Sandbox,
    oauth: Arc<OAuthStore>,
    data_dir: TrustedDir,
}

pub struct DiscoveredCapability {
    generation: u64,
    connection: Result<ConnectedCapability, String>,
}

impl CapabilityDiscovery {
    pub fn run(self, cancel: &AtomicBool) -> DiscoveredCapability {
        DiscoveredCapability {
            generation: self.generation,
            connection: connect_and_list(
                &self.sandbox,
                &self.oauth,
                &self.config,
                &self.data_dir,
                Some(cancel),
            )
            .map(|(connection, tools)| ConnectedCapability::new(connection, tools)),
        }
    }
}

impl DiscoveredCapability {
    pub fn failed(generation: u64, error: String) -> Self {
        Self {
            generation,
            connection: Err(error),
        }
    }
}

pub struct CapabilityPool {
    sandbox: Sandbox,
    oauth: Arc<OAuthStore>,
    entries: Vec<CapabilityEntry>,
    next_generation: u64,
}

impl CapabilityPool {
    #[cfg(test)]
    pub fn new(sandbox: Sandbox) -> Self {
        Self::open(sandbox, None)
    }

    pub fn with_core_dir(sandbox: Sandbox, core_dir: TrustedDir) -> Self {
        Self::open(sandbox, Some(core_dir))
    }

    fn open(sandbox: Sandbox, core_dir: Option<TrustedDir>) -> Self {
        Self {
            sandbox,
            oauth: Arc::new(OAuthStore::load(core_dir)),
            entries: Vec::new(),
            next_generation: 1,
        }
    }

    pub fn set_oauth_code(&mut self, id: &str, code: Option<String>) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.config.id == id) {
            entry.oauth_code = code;
        }
    }

    pub fn save_oauth_token(&mut self, id: &str, token: OAuthToken) -> Result<(), String> {
        self.oauth.save(id, token)?;
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.config.id == id) {
            entry.oauth_code = None;
            entry.connection = Ok(None);
            entry.generation = self.next_generation;
            self.next_generation += 1;
        }
        Ok(())
    }

    #[cfg(test)]
    pub fn reload(&mut self, configs: &[CapabilityConfig], force: bool, data_dir: &TrustedDir) {
        self.reconcile(configs, force, data_dir);
        while let Some(discovery) = self.next_discovery(data_dir) {
            self.complete_discovery(discovery.run(&AtomicBool::default()));
        }
    }

    pub fn reconcile(&mut self, configs: &[CapabilityConfig], force: bool, data_dir: &TrustedDir) {
        let mut previous: HashMap<_, _> = std::mem::take(&mut self.entries)
            .into_iter()
            .map(|entry| (entry.config.id.clone(), entry))
            .collect();
        previous.retain(|id, entry| {
            entry.config.enabled
                && configs.iter().any(|config| {
                    config.enabled && config.id == *id && config.transport == entry.config.transport
                })
        });

        for config in configs {
            let old = previous.remove(&config.id);
            let keep = !force
                && old.as_ref().is_some_and(|entry| match &entry.connection {
                    Ok(Some(active)) => active.connection.is_alive(),
                    Ok(None) => true,
                    Err(_) => false,
                });
            let mut entry = if keep {
                old.unwrap()
            } else {
                // Retire the old transport before publishing its replacement.
                let oauth_code = old.and_then(|entry| entry.oauth_code);
                let generation = self.next_generation;
                self.next_generation += 1;
                let connection = if config.enabled && !config.transport.is_mcp() {
                    connect_and_list(&self.sandbox, &self.oauth, config, data_dir, None).map(
                        |(connection, tools)| Some(ConnectedCapability::new(connection, tools)),
                    )
                } else {
                    Ok(None)
                };
                CapabilityEntry {
                    config: config.clone(),
                    oauth_code,
                    connection,
                    generation,
                }
            };
            entry.config.clone_from(config);
            self.entries.push(entry);
        }
    }

    pub fn next_discovery(&self, data_dir: &TrustedDir) -> Option<CapabilityDiscovery> {
        let entry = self.entries.iter().find(|entry| entry.needs_discovery())?;
        Some(CapabilityDiscovery {
            generation: entry.generation,
            config: entry.config.clone(),
            sandbox: self.sandbox.clone(),
            oauth: Arc::clone(&self.oauth),
            data_dir: data_dir.clone(),
        })
    }

    pub fn is_pending_discovery(&self, generation: u64) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.generation == generation && entry.needs_discovery())
    }

    pub fn complete_discovery(&mut self, discovery: DiscoveredCapability) -> bool {
        let Some(entry) = self
            .entries
            .iter_mut()
            .find(|entry| entry.generation == discovery.generation && entry.needs_discovery())
        else {
            return false;
        };
        entry.connection = discovery.connection.map(Some);
        true
    }

    pub fn disconnect_dead(&mut self) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if let Ok(Some(active)) = &entry.connection {
                if !active.connection.is_alive() {
                    entry.connection = Err("MCP 连接已关闭".into());
                    changed = true;
                }
            }
        }
        changed
    }

    pub fn statuses(&self) -> Vec<CapabilityStatus> {
        self.entries
            .iter()
            .map(|entry| {
                let active = entry.connection.as_ref().ok().and_then(Option::as_ref);
                let error = entry.connection.as_ref().err();
                CapabilityStatus {
                    id: entry.config.id.clone(),
                    name: entry.config.name.clone(),
                    enabled: entry.config.enabled,
                    connected: active.is_some(),
                    auth_required: matches!(
                        entry.config.transport,
                        CapabilityTransport::Http { .. }
                    ) && error.is_some_and(|err| is_auth_error(err)),
                    oauth_code: entry.oauth_code.clone(),
                    error: error.cloned(),
                    tools: active
                        .into_iter()
                        .flat_map(|active| &active.tools)
                        .map(CapabilityTool::summary)
                        .collect(),
                }
            })
            .collect()
    }

    pub fn tools(&self) -> impl Iterator<Item = (&CapabilityTool, u64)> {
        self.entries
            .iter()
            .filter_map(|entry| Some((entry, entry.connection.as_ref().ok()?.as_ref()?)))
            .flat_map(|(entry, active)| active.tools.iter().map(|tool| (tool, entry.generation)))
    }

    pub fn prepare_generation(
        &self,
        capability: &str,
        generation: Option<u64>,
    ) -> Result<CapabilityCall, String> {
        if let Some(call) = self.entries.iter().find_map(|entry| {
            let active = entry.connection.as_ref().ok()?.as_ref()?;
            let tool = active
                .tools
                .iter()
                .find(|tool| tool.capability == capability)?;
            if generation.is_some_and(|generation| generation != entry.generation) {
                return None;
            }
            Some(CapabilityCall {
                config: entry.config.clone(),
                connection: Arc::clone(&active.connection),
                tool: tool.clone(),
                oauth: Arc::clone(&self.oauth),
            })
        }) {
            return Ok(call);
        }
        if generation.is_some() {
            return Err("能力已关闭或变更，请按当前工具列表重试".into());
        }
        if let Some(entry) = self.entries.iter().find(|entry| {
            if entry.config.enabled {
                return false;
            }
            let prefix = format!("cap.{}", route_component(&entry.config.id));
            capability == prefix || capability.starts_with(&format!("{prefix}."))
        }) {
            return Err(format!("能力已关闭: {}", entry.config.id));
        }
        Err(format!("未知能力: {capability}"))
    }

    #[cfg(test)]
    pub fn call(
        &self,
        capability: &str,
        output_tag: &str,
        input: &Value,
        data_dir: &TrustedDir,
    ) -> ToolExecution {
        match self.prepare_generation(capability, None) {
            Ok(call) => call.execute(&self.sandbox, data_dir, output_tag, input),
            Err(err) => Outcome::Failed(err).into(),
        }
    }
}

pub struct CapabilityCall {
    config: CapabilityConfig,
    connection: Arc<CapabilityConnection>,
    tool: CapabilityTool,
    oauth: Arc<OAuthStore>,
}

impl CapabilityCall {
    pub fn owner(&self) -> &str {
        &self.config.id
    }

    pub fn capability(&self) -> &str {
        &self.tool.capability
    }

    pub fn execute(
        &self,
        sandbox: &Sandbox,
        data_dir: &TrustedDir,
        output_tag: &str,
        input: &Value,
    ) -> ToolExecution {
        if self.connection.retired.load(Ordering::Acquire) {
            return Outcome::Failed("能力已关闭或变更".into()).into();
        }
        let cancel = sandbox.cancel_flag().as_ref();
        if cancel.load(Ordering::Relaxed) {
            return Outcome::Failed("能力调用已中止".into()).into();
        }
        let args = if input.is_object() {
            input.clone()
        } else {
            json!({})
        };
        match &self.config.transport {
            CapabilityTransport::Builtin => {
                return execute_shell(sandbox, data_dir, output_tag, input).into();
            }
            CapabilityTransport::Exec {
                command,
                args: command_args,
                env,
                ..
            } => {
                let env = match capability_env(&self.config, env, data_dir) {
                    Ok(env) => env,
                    Err(err) => return Outcome::Failed(err).into(),
                };
                let stdin_bytes = serde_json::to_vec(&args).unwrap_or_else(|_| b"{}".to_vec());
                return run_process(
                    sandbox,
                    command.trim(),
                    command_args,
                    &env,
                    ProcessInput::Exec(&stdin_bytes),
                    data_dir.path(),
                    TOOL_TIMEOUT,
                    data_dir,
                    output_tag,
                );
            }
            CapabilityTransport::Stdio { .. } | CapabilityTransport::Http { .. } => {}
        }
        let mut transport = match self.connection.transport.try_lock() {
            Ok(transport) => transport,
            Err(TryLockError::WouldBlock) => {
                return Outcome::Failed(format!("能力正在执行其它调用: {}", self.owner())).into();
            }
            Err(TryLockError::Poisoned(_)) => {
                return Outcome::Failed("MCP 连接锁异常".into()).into()
            }
        };
        let Some(transport) = transport
            .as_mut()
            .filter(|_| !self.connection.retired.load(Ordering::Acquire))
        else {
            return Outcome::Failed("能力已关闭或变更".into()).into();
        };
        let request = |connection: &mut ActiveConnection| {
            if self.connection.retired.load(Ordering::Acquire) {
                return Err(RequestError::Failed("能力已关闭或变更".into()));
            }
            if cancel.load(Ordering::Relaxed) {
                return Err(RequestError::Failed("能力调用已中止".into()));
            }
            connection.request(
                "tools/call",
                json!({ "name": self.tool.name, "arguments": args }),
                Some(&self.tool),
                TOOL_TIMEOUT,
                Some(cancel),
            )
        };
        let response = match request(transport) {
            Err(RequestError::Failed(err))
                if !cancel.load(Ordering::Relaxed)
                    && !self.connection.retired.load(Ordering::Acquire)
                    && transport.refresh_http_auth(&self.config, &self.oauth, &err) =>
            {
                request(transport)
            }
            response => response,
        };
        match response {
            Ok(result) => tool_result(&result),
            Err(RequestError::Failed(err)) => {
                Outcome::Failed(truncate_utf8(&err, MAX_OUTCOME_BYTES)).into()
            }
            Err(RequestError::Unknown(err)) => {
                Outcome::Unknown(truncate_utf8(&err, MAX_OUTCOME_BYTES)).into()
            }
        }
    }
}

fn capability_env(
    cfg: &CapabilityConfig,
    base_env: &BTreeMap<String, String>,
    data_dir: &TrustedDir,
) -> Result<BTreeMap<String, String>, String> {
    let cap_data_dir = data_dir
        .ensure_nested_dir(&["capabilities", &route_component(&cfg.id), "data"])
        .map_err(|err| format!("创建能力数据目录失败 ({}): {err}", cfg.id))?;
    let mut env = base_env.clone();
    env.insert("eja_DATA_DIR".into(), data_dir.path().display().to_string());
    env.insert("EJA_CAPABILITY_ID".into(), cfg.id.clone());
    env.insert(
        "EJA_CAPABILITY_DATA_DIR".into(),
        cap_data_dir.display().to_string(),
    );
    Ok(env)
}

fn connect_and_list(
    sandbox: &Sandbox,
    oauth: &OAuthStore,
    cfg: &CapabilityConfig,
    data_dir: &TrustedDir,
    cancel: Option<&AtomicBool>,
) -> Result<(ActiveConnection, Vec<CapabilityTool>), String> {
    let mut conn = match &cfg.transport {
        CapabilityTransport::Builtin => {
            let tool = CapabilityTool {
                name: "shell".into(),
                description: "执行本机 shell 命令。".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "cwd": { "type": "string" },
                        "timeout_seconds": { "type": "integer", "minimum": 1 }
                    },
                    "required": ["command"]
                }),
                capability: "shell".into(),
                http_header_params: Vec::new(),
            };
            return Ok((ActiveConnection::Builtin, vec![tool]));
        }
        CapabilityTransport::Exec {
            command,
            description,
            schema,
            ..
        } => {
            let trimmed = command.trim();
            if trimmed.is_empty() {
                return Err("未配置执行命令".into());
            }
            let id = route_component(&cfg.id);
            let desc = if description.trim().is_empty() {
                cfg.name.clone()
            } else {
                description.clone()
            };
            let input_schema = schema
                .clone()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let tool = CapabilityTool {
                name: cfg.id.clone(),
                description: desc,
                input_schema,
                capability: format!("cap.{id}"),
                http_header_params: Vec::new(),
            };
            return Ok((ActiveConnection::Exec, vec![tool]));
        }
        CapabilityTransport::Stdio { command, args, env } => {
            let stdio_env = capability_env(cfg, env, data_dir)?;
            StdioConnection::connect(sandbox, command, args, &stdio_env)
                .map(ActiveConnection::Stdio)?
        }
        CapabilityTransport::Http { url, headers } => {
            let mut http = HttpConnection::new(url, headers);
            if !has_authorization_header(headers) {
                if let Some(token) = oauth.access_token(&cfg.id, url) {
                    http.set_bearer_token(&token);
                }
            }
            ActiveConnection::Http(http)
        }
    };
    let tools = match list_tools(&mut conn, cfg, cancel) {
        Err(err)
            if !cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
                && conn.refresh_http_auth(cfg, oauth, &err) =>
        {
            list_tools(&mut conn, cfg, cancel)?
        }
        tools => tools?,
    };
    Ok((conn, tools))
}

fn list_tools(
    conn: &mut ActiveConnection,
    cfg: &CapabilityConfig,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<CapabilityTool>, String> {
    let id = route_component(&cfg.id);
    let mut names = HashSet::new();
    let mut cursors = HashSet::new();
    let mut params = json!({});
    let mut tools = Vec::new();
    let deadline = Instant::now() + MCP_TIMEOUT;
    loop {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            return Err("MCP 工具列表请求超时".into());
        }
        let result = conn
            .request("tools/list", params, None, timeout, cancel)
            .map_err(RequestError::into_message)?;
        if result["resultType"] != "complete" {
            return Err("MCP 工具列表缺少完整结果".into());
        }
        for item in result["tools"].as_array().ok_or("MCP 工具列表无效")? {
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .filter(|name| !name.is_empty())
                .ok_or("MCP 工具名称无效")?;
            if !names.insert(name.to_owned()) {
                return Err("MCP 工具名称重复".into());
            }
            let description = item["description"].as_str().unwrap_or("").to_string();
            let input_schema = item
                .get("inputSchema")
                .filter(|v| v.is_object())
                .cloned()
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let capability = format!("cap.{id}.{}", route_component(name));
            let mut http_header_params = Vec::new();
            if matches!(conn, ActiveConnection::Http(_)) {
                if let Err(err) =
                    collect_header_params(&input_schema, Some(&[]), &mut http_header_params)
                {
                    eprintln!("MCP 工具 {capability} 的 x-mcp-header {err}");
                    continue;
                }
            }
            tools.push(CapabilityTool {
                name: name.into(),
                description,
                input_schema,
                capability,
                http_header_params,
            });
        }
        let Some(next) = result.get("nextCursor") else {
            break;
        };
        let next = next.as_str().ok_or("MCP 工具列表游标无效")?;
        if !cursors.insert(next.to_owned()) {
            return Err("MCP 工具列表游标重复".into());
        }
        params = json!({ "cursor": next });
    }
    tools.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(tools)
}

fn tool_result(result: &Value) -> ToolExecution {
    let invalid = || Outcome::Unknown("MCP 工具返回了无效结果".into()).into();
    match result["resultType"].as_str() {
        Some("complete") => {}
        Some("input_required") => return Outcome::Unknown("MCP 工具需要额外输入".into()).into(),
        _ => return invalid(),
    }
    let Some(blocks) = result.get("content").and_then(Value::as_array) else {
        return invalid();
    };
    if result
        .get("isError")
        .is_some_and(|value| !value.is_boolean())
    {
        return invalid();
    }
    let mut parts = Vec::new();
    let mut images = Vec::new();
    let mut image_bytes = MAX_TOOL_IMAGE_BYTES;
    let structured = result.get("structuredContent");
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => {
                let Some(text) = block["text"].as_str() else {
                    return invalid();
                };
                if !structured.is_some_and(|value| {
                    serde_json::from_str::<Value>(text).is_ok_and(|text| text == *value)
                }) {
                    parts.push(text.to_string());
                }
            }
            Some("image") => {
                let image = block["data"]
                    .as_str()
                    .filter(|data| data.len() <= image_bytes.div_ceil(3) * 4)
                    .and_then(|data| STANDARD.decode(data).ok())
                    .filter(|bytes| bytes.len() <= image_bytes)
                    .and_then(|bytes| {
                        let media_type = ModelImage::media_type(&bytes)?;
                        (block["mimeType"].as_str() == Some(media_type))
                            .then_some(ModelImage { media_type, bytes })
                    });
                if let Some(image) = image {
                    image_bytes -= image.bytes.len();
                    parts.push(image.receipt());
                    images.push(image);
                } else {
                    parts.push("MCP 图像格式无效或超出大小限制".into());
                }
            }
            Some("resource") => {
                let resource = &block["resource"];
                parts.push(
                    resource["text"]
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| {
                            format!("工具返回资源 {}", resource["uri"].as_str().unwrap_or(""))
                        }),
                );
            }
            Some("resource_link") => parts.push(format!(
                "工具返回资源链接 {}",
                block["uri"].as_str().unwrap_or("")
            )),
            Some(kind) if !kind.is_empty() => parts.push(format!("工具返回 {kind} 内容")),
            _ => return invalid(),
        }
    }
    if let Some(value) = structured {
        parts.insert(0, value.to_string());
    }
    if parts.is_empty() {
        parts.push("(no output)".into());
    }
    let text = truncate_utf8(&parts.join("\n"), MAX_OUTCOME_BYTES);
    let outcome = if result["isError"].as_bool() == Some(true) {
        Outcome::Failed(text)
    } else {
        Outcome::Observed(text)
    };
    ToolExecution { outcome, images }
}

fn has_authorization_header(headers: &BTreeMap<String, String>) -> bool {
    headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("authorization") && !v.trim().is_empty())
}

fn route_component(raw: &str) -> String {
    let mut encoded = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') {
            encoded.push(char::from(byte));
        } else {
            write!(encoded, "%{byte:02X}").expect("writing to String cannot fail");
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_connection_keeps_its_tools_visible_and_retired_calls_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = TrustedDir::open(dir.path()).unwrap();
        let sandbox = Sandbox::new(dir.path()).unwrap();
        let mut pool = CapabilityPool::new(sandbox.clone());
        let config = CapabilityConfig {
            id: "test".into(),
            name: "Test".into(),
            enabled: true,
            transport: CapabilityTransport::Http {
                url: "http://127.0.0.1:1".into(),
                headers: BTreeMap::new(),
            },
        };
        let connection = Arc::new(CapabilityConnection {
            transport: Mutex::new(Some(ActiveConnection::Http(HttpConnection::new(
                "http://127.0.0.1:1",
                &BTreeMap::new(),
            )))),
            retired: AtomicBool::new(false),
        });
        pool.entries.push(CapabilityEntry {
            config: config.clone(),
            oauth_code: None,
            generation: 1,
            connection: Ok(Some(ConnectedCapability {
                connection: Arc::clone(&connection),
                tools: vec![CapabilityTool {
                    name: "test".into(),
                    description: String::new(),
                    input_schema: json!({"type": "object"}),
                    capability: "cap.test.test".into(),
                    http_header_params: Vec::new(),
                }],
            })),
        });
        let prepared = pool.prepare_generation("cap.test.test", None).unwrap();
        let active_call = connection.transport.lock().unwrap();
        assert!(!pool.disconnect_dead());
        assert_eq!(pool.tools().count(), 1);
        assert!(matches!(
            prepared.execute(&sandbox, &data_dir, "test", &json!({})).outcome,
            Outcome::Failed(message) if message.contains("正在执行")
        ));
        drop(active_call);
        pool.reload(&[], false, &data_dir);
        assert!(matches!(
            prepared.execute(&sandbox, &data_dir, "test", &json!({})).outcome,
            Outcome::Failed(message) if message.contains("关闭或变更")
        ));
        assert!(connection.transport.lock().unwrap().is_none());
    }

    #[test]
    fn discovery_from_a_replaced_configuration_is_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let data = TrustedDir::open(dir.path()).unwrap();
        let mut pool = CapabilityPool::new(Sandbox::new(dir.path()).unwrap());
        let config = |url: &str| CapabilityConfig {
            id: "remote".into(),
            name: "Remote".into(),
            enabled: true,
            transport: CapabilityTransport::Http {
                url: url.into(),
                headers: BTreeMap::new(),
            },
        };
        let previous = "http://localhost:1";
        pool.reconcile(&[config(previous)], false, &data);
        let obsolete = pool.next_discovery(&data).unwrap().generation;
        pool.reconcile(&[config("http://localhost:2")], false, &data);
        let current = pool.next_discovery(&data).unwrap().generation;
        assert_ne!(obsolete, current);
        assert!(!pool.complete_discovery(DiscoveredCapability {
            generation: obsolete,
            connection: Ok(ConnectedCapability::new(
                ActiveConnection::Http(HttpConnection::new(previous, &BTreeMap::new())),
                vec![],
            )),
        }));
        assert!(!pool.statuses()[0].connected);
        assert!(pool.is_pending_discovery(current));
    }

    #[test]
    fn routing_keeps_raw_ids_distinct_and_mcp_images_stay_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let data = TrustedDir::open(dir.path()).unwrap();
        let config = |id: &str, text: &str| CapabilityConfig {
            id: id.into(),
            name: id.into(),
            enabled: true,
            transport: CapabilityTransport::Exec {
                command: "/bin/sh".into(),
                args: vec!["-c".into(), format!("cat >/dev/null; printf %s {text}")],
                env: BTreeMap::new(),
                description: String::new(),
                schema: None,
            },
        };
        let core = dir.path().join("private");
        std::fs::create_dir(&core).unwrap();
        let mut pool = CapabilityPool::new(Sandbox::new(&core).unwrap());
        pool.reload(
            &[config("a.b", "first"), config("a_b", "second")],
            false,
            &data,
        );
        let routes: Vec<_> = pool
            .tools()
            .map(|(tool, _)| tool.capability.clone())
            .collect();
        assert_ne!(routes[0], routes[1]);
        assert_eq!(
            pool.call(&routes[1], "shell-1", &json!({}), &data).outcome,
            Outcome::Observed("second".into())
        );
        assert_ne!(route_component("a.b"), route_component("a%2Eb"));

        let picture = b"\x89PNG\r\n\x1a\n";
        let encoded = STANDARD.encode(picture);
        let result = tool_result(&json!({"resultType":"complete","content":[
            {"type":"text","text":"完整回执"},
            {"type":"image","mimeType":"image/png","data":encoded},
        ]}));
        assert_eq!(result.images.len(), 1);
        assert_eq!(result.images[0].bytes, picture);
        assert!(matches!(result.outcome, Outcome::Observed(ref text)
            if text.contains("完整回执") && !text.contains(&encoded)));
    }

    #[test]
    fn split_http_response_preserves_sse_blank_lines_and_handles_continue() {
        let raw = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\r\n\r\nevent: message\r\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\r\ndata: \"result\":{\"ok\":true}}\r\n\r\n";
        let body = split_http_response(raw).unwrap();
        let parsed = parse_http_jsonrpc(&body, 1).unwrap();
        let result = extract_jsonrpc_result(&parsed, "err").unwrap();
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn split_http_response_distinguishes_unknown_gateway_and_explicit_errors() {
        let server_error = "HTTP/1.1 500 Internal Server Error\r\n\r\ncrashed after write";
        assert!(matches!(
            split_http_response(server_error),
            Err(RequestError::Unknown(ref msg)) if msg.contains("500")
        ));

        let gateway = "HTTP/1.1 502 Bad Gateway\r\n\r\nupstream failed";
        assert!(matches!(
            split_http_response(gateway),
            Err(RequestError::Unknown(ref msg)) if msg.contains("502") && msg.contains("upstream failed")
        ));

        let client = "HTTP/1.1 400 Bad Request\r\n\r\ninvalid arguments";
        assert!(matches!(
            split_http_response(client),
            Err(RequestError::Failed(ref msg)) if msg.contains("400") && msg.contains("invalid arguments")
        ));

        assert!(parse_http_jsonrpc(r#"{"jsonrpc":"2.0","id":2,"result":{"ok":true}}"#, 1).is_err());
        assert!(
            parse_http_jsonrpc("data: {\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n\n", 1).is_err()
        );
        let missing_result = parse_http_jsonrpc(r#"{"jsonrpc":"2.0","id":1}"#, 1).unwrap();
        assert!(matches!(
            extract_jsonrpc_result(&missing_result, "err"),
            Err(RequestError::Unknown(_))
        ));
    }

    #[test]
    fn stdio_disconnect_maps_to_unknown_and_jsonrpc_error_maps_to_failed() {
        let dir = tempfile::tempdir().unwrap();
        let core_dir = dir.path().join("core");
        std::fs::create_dir_all(&core_dir).unwrap();
        let script = dir.path().join("flaky_mcp.py");
        std::fs::write(
            &script,
            r#"import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    meta = msg["params"]["_meta"]
    assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
    assert meta["io.modelcontextprotocol/clientCapabilities"] == {}
    if method == "tools/list":
        result = {"resultType":"complete"}
        if "cursor" not in msg["params"]:
            result.update(tools=[{"name":"z","inputSchema":{"type":"object"}}], nextCursor="next")
        else:
            assert msg["params"]["cursor"] == "next"
            result["tools"] = [{"name":"op","description":"Op","inputSchema":{"type":"object"}}]
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":result}), flush=True)
    elif method == "tools/call":
        mode = msg["params"]["arguments"].get("mode")
        if mode in ("null", "empty", "bad_flag", "bad_block", "input_required"):
            result = {"null": None, "empty": {"resultType":"complete","content":[]}, "bad_flag":{"resultType":"complete","content":[], "isError":"yes"}, "bad_block":{"resultType":"complete","content":[None]}, "input_required":{"resultType":"input_required","requestState":"more"}}[mode]
            print(json.dumps({"jsonrpc":"2.0","id":mid,"result":result}), flush=True)
        elif mode == "err":
            print(json.dumps({"jsonrpc":"2.0","id":mid,"error":{"code":-32000,"message":"rejected"}}), flush=True)
        else:
            sys.exit(0)
"#,
        )
        .unwrap();

        let data_dir = TrustedDir::open(dir.path()).unwrap();
        let mut pool = CapabilityPool::new(Sandbox::new(&core_dir).unwrap());
        pool.reload(
            &[CapabilityConfig {
                id: "flaky".into(),
                name: "Flaky".into(),
                enabled: true,
                transport: CapabilityTransport::Stdio {
                    command: "/usr/bin/python3".into(),
                    args: vec![script.display().to_string()],
                    env: BTreeMap::new(),
                },
            }],
            false,
            &data_dir,
        );

        let names: Vec<_> = pool.tools().map(|(tool, _)| tool.name.as_str()).collect();
        assert_eq!(names, ["op", "z"]);
        for mode in ["null", "bad_flag", "bad_block", "input_required"] {
            assert!(matches!(
                pool.call("cap.flaky.op", "shell-1", &json!({"mode":mode}), &data_dir)
                    .outcome,
                Outcome::Unknown(_)
            ));
        }
        assert!(matches!(
            pool.call(
                "cap.flaky.op",
                "shell-1",
                &json!({"mode":"empty"}),
                &data_dir
            )
            .outcome,
            Outcome::Observed(_)
        ));
        assert_eq!(
            pool.call(
                "cap.flaky.op",
                "shell-1",
                &json!({ "mode": "err" }),
                &data_dir
            )
            .outcome,
            Outcome::Failed("rejected".into())
        );
        assert!(matches!(
            pool.call("cap.flaky.op", "shell-1", &json!({ "mode": "drop" }), &data_dir).outcome,
            Outcome::Unknown(ref msg) if msg.contains("MCP 响应超时或进程退出")
        ));
    }

    #[test]
    fn incremental_reload_reuses_unchanged_connections_and_force_restarts_them() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = TrustedDir::open(dir.path()).unwrap();
        let core_dir = dir.path().join("core");
        std::fs::create_dir_all(&core_dir).unwrap();
        let script = dir.path().join("pid_mcp.py");
        std::fs::write(
            &script,
            r#"import json, os, sys
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    meta = msg["params"]["_meta"]
    assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
    assert meta["io.modelcontextprotocol/clientCapabilities"] == {}
    if method == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","tools":[{"name":"pid","description":"Pid","inputSchema":{"type":"object"}}]}}), flush=True)
    elif method == "tools/call":
        if msg.get("params", {}).get("arguments", {}).get("exit"):
            sys.exit(0)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","content":[{"type":"text","text":str(os.getpid())}]}}), flush=True)
"#,
        )
        .unwrap();

        let make_cfg = |id: &str, name: &str, enabled: bool| CapabilityConfig {
            id: id.into(),
            name: name.into(),
            enabled,
            transport: CapabilityTransport::Stdio {
                command: "/usr/bin/python3".into(),
                args: vec![script.display().to_string()],
                env: BTreeMap::new(),
            },
        };

        let mut pool = CapabilityPool::new(Sandbox::new(&core_dir).unwrap());
        let first = make_cfg("a", "A", true);
        let second = make_cfg("b", "B", true);
        pool.reload(std::slice::from_ref(&first), false, &data_dir);
        let Outcome::Observed(pid_before) = pool
            .call("cap.a.pid", "shell-1", &json!({}), &data_dir)
            .outcome
        else {
            panic!("expected observed pid");
        };

        let mut renamed_first = first.clone();
        renamed_first.name = "A Renamed".into();
        pool.reload(&[renamed_first.clone(), second.clone()], false, &data_dir);
        assert_eq!(
            pool.call("cap.a.pid", "shell-1", &json!({}), &data_dir)
                .outcome,
            Outcome::Observed(pid_before.clone())
        );
        assert!(matches!(
            pool.call("cap.b.pid", "shell-1", &json!({}), &data_dir)
                .outcome,
            Outcome::Observed(_)
        ));

        pool.reload(std::slice::from_ref(&renamed_first), true, &data_dir);
        let Outcome::Observed(pid_after_force) = pool
            .call("cap.a.pid", "shell-1", &json!({}), &data_dir)
            .outcome
        else {
            panic!("expected observed pid after force reload");
        };
        assert_ne!(pid_after_force, pid_before);

        assert!(matches!(
            pool.call("cap.a.pid", "shell-1", &json!({ "exit": true }), &data_dir)
                .outcome,
            Outcome::Unknown(_)
        ));
        pool.reload(std::slice::from_ref(&renamed_first), false, &data_dir);
        let Outcome::Observed(pid_after_crash) = pool
            .call("cap.a.pid", "shell-1", &json!({}), &data_dir)
            .outcome
        else {
            panic!("expected observed pid after dead process reload");
        };
        assert_ne!(pid_after_crash, pid_after_force);
    }

    #[test]
    fn renaming_capability_id_closes_old_process_before_starting_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = TrustedDir::open(dir.path()).unwrap();
        let core_dir = dir.path().join("core");
        std::fs::create_dir_all(&core_dir).unwrap();
        let lock_file = dir.path().join("exclusive.lock");
        let script = dir.path().join("exclusive_mcp.py");
        std::fs::write(
            &script,
            r#"import fcntl, json, sys
lock = open(sys.argv[1], "w")
fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
for line in sys.stdin:
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    meta = msg["params"]["_meta"]
    assert meta["io.modelcontextprotocol/protocolVersion"] == "2026-07-28"
    assert meta["io.modelcontextprotocol/clientCapabilities"] == {}
    if method == "tools/list":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","tools":[{"name":"ping","description":"Ping","inputSchema":{"type":"object"}}]}}), flush=True)
    elif method == "tools/call":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"resultType":"complete","content":[{"type":"text","text":"ok"}]}}), flush=True)
"#,
        )
        .unwrap();

        let make_cfg = |id: &str| CapabilityConfig {
            id: id.into(),
            name: id.into(),
            enabled: true,
            transport: CapabilityTransport::Stdio {
                command: "/usr/bin/python3".into(),
                args: vec![
                    script.display().to_string(),
                    lock_file.display().to_string(),
                ],
                env: BTreeMap::new(),
            },
        };

        let mut pool = CapabilityPool::new(Sandbox::new(&core_dir).unwrap());
        pool.reload(&[make_cfg("old_id")], false, &data_dir);
        assert_eq!(
            pool.call("cap.old_id.ping", "shell-1", &json!({}), &data_dir)
                .outcome,
            Outcome::Observed("ok".into())
        );

        pool.reload(&[make_cfg("new_id")], false, &data_dir);
        let statuses = pool.statuses();
        assert_eq!(statuses.len(), 1);
        assert!(
            statuses[0].connected,
            "expected new_id to connect: {:?}",
            statuses[0].error
        );
        assert_eq!(
            pool.call("cap.new_id.ping", "shell-1", &json!({}), &data_dir)
                .outcome,
            Outcome::Observed("ok".into())
        );
    }
}
