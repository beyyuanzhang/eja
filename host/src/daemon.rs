use crate::runtime::{EventSink, HostCommand, TargetedEventSink};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const CLIENT_QUEUE_CAPACITY: usize = 64;

struct Client {
    events: SyncSender<Arc<str>>,
    stream: UnixStream,
    // The first state is projected by the host. Later events follow it in queue order.
    ready: bool,
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

pub struct SocketGuard {
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub struct DaemonHub {
    clients: Mutex<HashMap<u64, Client>>,
    next_id: AtomicU64,
}

impl DaemonHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            clients: Mutex::default(),
            next_id: AtomicU64::new(1),
        })
    }

    pub fn event_sink(self: &Arc<Self>) -> EventSink {
        let hub = Arc::clone(self);
        Arc::new(move |value| hub.broadcast(&value))
    }

    pub fn targeted_sink(self: &Arc<Self>) -> TargetedEventSink {
        let hub = Arc::clone(self);
        Arc::new(move |client_id, value| hub.send_to(client_id, &value))
    }

    pub fn broadcast(&self, value: &Value) {
        let line: Arc<str> = format!("{value}\n").into();
        if let Ok(mut clients) = self.clients.lock() {
            clients.retain(|_, client| {
                !client.ready || client.events.try_send(Arc::clone(&line)).is_ok()
            });
        }
    }

    pub fn send_to(&self, client_id: u64, value: &Value) {
        if let Ok(mut clients) = self.clients.lock() {
            if let Some(client) = clients.get_mut(&client_id) {
                if !client.ready && value["event"] != "state" {
                    return;
                }
                if client.events.try_send(format!("{value}\n").into()).is_ok() {
                    client.ready = true;
                } else {
                    clients.remove(&client_id);
                }
            }
        }
    }

    fn remove_client(&self, client_id: u64) {
        if let Ok(mut clients) = self.clients.lock() {
            clients.remove(&client_id);
        }
    }

    pub fn serve(
        self: &Arc<Self>,
        sock_path: &Path,
        tx: Sender<Result<HostCommand, String>>,
    ) -> Result<SocketGuard, String> {
        if let Some(parent) = sock_path.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("创建 socket 目录失败: {err}"))?;
        }
        if sock_path.exists() {
            let _ = fs::remove_file(sock_path);
        }
        let listener = UnixListener::bind(sock_path)
            .map_err(|err| format!("监听守护进程 socket 失败 ({}): {err}", sock_path.display()))?;
        let guard = SocketGuard {
            path: sock_path.to_path_buf(),
        };
        fs::set_permissions(sock_path, fs::Permissions::from_mode(0o600))
            .map_err(|err| format!("设置守护进程 socket 权限失败: {err}"))?;

        let hub = Arc::clone(self);
        thread::spawn(move || {
            for incoming in listener.incoming() {
                let Ok(stream) = incoming else { continue };
                if stream
                    .set_write_timeout(Some(CLIENT_WRITE_TIMEOUT))
                    .is_err()
                {
                    continue;
                }
                let Ok(reader_stream) = stream.try_clone() else {
                    continue;
                };
                let Ok(mut writer_stream) = stream.try_clone() else {
                    continue;
                };
                let client_id = hub.next_id.fetch_add(1, Ordering::Relaxed);
                let (events, pending) = mpsc::sync_channel::<Arc<str>>(CLIENT_QUEUE_CAPACITY);
                if let Ok(mut clients) = hub.clients.lock() {
                    clients.insert(
                        client_id,
                        Client {
                            events,
                            stream,
                            ready: false,
                        },
                    );
                }
                if tx
                    .send(Ok(HostCommand::ClientConnected { client_id }))
                    .is_err()
                {
                    hub.remove_client(client_id);
                    break;
                }
                let writer_hub = Arc::clone(&hub);
                thread::spawn(move || {
                    for line in pending {
                        if writer_stream.write_all(line.as_bytes()).is_err() {
                            break;
                        }
                    }
                    writer_hub.remove_client(client_id);
                });
                let client_hub = Arc::clone(&hub);
                let client_tx = tx.clone();
                thread::spawn(move || {
                    crate::read_commands(
                        BufReader::new(reader_stream),
                        &client_tx,
                        Some(client_id),
                    );
                    client_hub.remove_client(client_id);
                });
            }
        });

        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::HostRuntime;
    use std::io::BufRead;
    use std::sync::atomic::AtomicBool;

    #[track_caller]
    fn read_json_line(reader: &mut BufReader<UnixStream>) -> Value {
        use std::os::fd::AsRawFd;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        // macOS SO_RCVTIMEO does not wake a blocked unix-socket read, so wait with poll.
        let _ = reader.get_mut().set_read_timeout(None);
        let mut line = Vec::new();
        loop {
            if let Some(value) = take_buffered_line(reader, &mut line) {
                return value;
            }
            wait_until_readable(reader.get_ref().as_raw_fd(), deadline);
            let _ = reader
                .get_mut()
                .set_read_timeout(Some(Duration::from_millis(50)));
            match reader.fill_buf() {
                Ok([]) => panic!("expected non-empty json line"),
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(err) => panic!("read line: {err}"),
            }
            let _ = reader.get_mut().set_read_timeout(None);
        }
    }

    fn take_buffered_line(reader: &mut BufReader<UnixStream>, line: &mut Vec<u8>) -> Option<Value> {
        let (chunk, finished) = {
            let buffered = reader.buffer();
            if buffered.is_empty() {
                return None;
            }
            let end = buffered.iter().position(|byte| *byte == b'\n');
            let consumed = end.map(|index| index + 1).unwrap_or(buffered.len());
            (buffered[..consumed].to_vec(), end.is_some())
        };
        reader.consume(chunk.len());
        line.extend_from_slice(&chunk);
        if !finished {
            return None;
        }
        let text = String::from_utf8(std::mem::take(line)).expect("utf8");
        Some(serde_json::from_str(text.trim_end()).expect("valid json"))
    }

    fn wait_until_readable(fd: i32, deadline: std::time::Instant) {
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                panic!("timed out waiting for json line");
            }
            let millis = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut fds = [libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            }];
            let rc = unsafe { libc::poll(fds.as_mut_ptr(), 1, millis) };
            if rc > 0 {
                return;
            }
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    panic!("poll failed: {err}");
                }
            }
        }
    }

    #[test]
    fn new_frontend_can_sync_and_read_history_during_model_io() {
        use crate::config::ProviderConfig;
        use crate::llm::{Brain, ModelReply, ToolCall};
        use crate::tool::ToolSpec;
        use serde_json::json;
        use std::time::Instant;

        struct StalledModel {
            dispatched: AtomicBool,
            entered: Sender<bool>,
            release: Arc<AtomicBool>,
        }
        impl Brain for StalledModel {
            fn complete(
                &self,
                _: &ProviderConfig,
                _: &str,
                _: &str,
                _: &[Value],
                tools: &[ToolSpec],
            ) -> Result<ModelReply, String> {
                let worker = !tools.iter().any(|tool| tool.name == "dispatch");
                if !worker && !self.dispatched.swap(true, Ordering::Relaxed) {
                    let args =
                        json!({"title":"background", "goal":"verify progress", "max_steps":2});
                    return Ok(ModelReply {
                        text: String::new(),
                        message: json!({"role":"assistant", "content":null, "tool_calls":[{
                            "id":"dispatch-1", "type":"function",
                            "function":{"name":"dispatch", "arguments":args.to_string()}
                        }]}),
                        calls: vec![ToolCall {
                            id: "dispatch-1".into(),
                            name: "dispatch".into(),
                            args,
                        }],
                    });
                }
                let _ = self.entered.send(worker);
                let deadline = Instant::now() + Duration::from_secs(5);
                while !self.release.load(Ordering::Relaxed) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(ModelReply {
                    text: "done".into(),
                    message: Value::Null,
                    calls: vec![],
                })
            }

            fn test_connection(&self, _: &ProviderConfig, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let hub = DaemonHub::new();
        let (started, entered) = mpsc::channel();
        let release = Arc::new(AtomicBool::new(false));
        let brain = Arc::new(StalledModel {
            dispatched: AtomicBool::new(false),
            entered: started,
            release: Arc::clone(&release),
        });
        let mut runtime =
            HostRuntime::open_with_brain(tmp.path().join("data"), brain, hub.event_sink()).unwrap();
        runtime.set_targeted_sink(hub.targeted_sink());
        let path = runtime.core_dir_path().join("host.sock");
        let (tx, rx) = mpsc::channel();
        let guard = hub.serve(&path, tx.clone()).unwrap();
        let runner = thread::spawn(move || {
            let _guard = guard;
            runtime.run(tx, rx).unwrap();
        });
        let mut first = UnixStream::connect(&path).unwrap();
        let mut initial = BufReader::new(first.try_clone().unwrap());
        assert_eq!(read_json_line(&mut initial)["event"], "state");
        let config = serde_json::json!({
            "cmd": "save_config", "id": "setup",
            "config": {
                "providers": [{
                    "id": "test", "name": "test", "kind": "openai", "base_url": "http://localhost",
                    "api_key": "fixture", "models": ["model"]
                }],
                "judge": {"provider_id": "test", "model": "model"}
            }
        });
        writeln!(first, "{config}").unwrap();
        assert_eq!(read_json_line(&mut initial)["configured"], true);
        assert_eq!(read_json_line(&mut initial)["save_id"], "setup");
        writeln!(first, "{{\"cmd\":\"send\",\"text\":\"test\"}}").unwrap();
        let first_worker = entered.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_ne!(
            first_worker,
            entered.recv_timeout(Duration::from_secs(2)).unwrap()
        );

        let mut second = UnixStream::connect(&path).unwrap();
        let mut events = BufReader::new(second.try_clone().unwrap());
        let state = read_json_line(&mut events);
        assert_eq!(state["status"], "thinking");
        assert_eq!(state["ajas"][0]["step"], 1);
        writeln!(second, "{{\"cmd\":\"history\",\"before\":1}}").unwrap();
        assert_eq!(read_json_line(&mut events)["event"], "history");
        release.store(true, Ordering::Relaxed);
        writeln!(second, "{{\"cmd\":\"shutdown\"}}").unwrap();
        runner.join().unwrap();
    }

    #[test]
    fn slow_mcp_discovery_keeps_history_and_new_turns_available() {
        use serde_json::json;
        use std::net::TcpListener;

        use crate::config::ProviderConfig;
        use crate::llm::{Brain, ModelReply};
        use crate::tool::ToolSpec;

        struct UnavailableModel;
        impl Brain for UnavailableModel {
            fn complete(
                &self,
                _: &ProviderConfig,
                _: &str,
                _: &str,
                _: &[Value],
                _: &[ToolSpec],
            ) -> Result<ModelReply, String> {
                Err("模型不可用".into())
            }
            fn test_connection(&self, _: &ProviderConfig, _: &str) -> Result<String, String> {
                unreachable!()
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let hub = DaemonHub::new();
        let mut runtime = HostRuntime::open_with_brain(
            tmp.path().join("data"),
            Arc::new(UnavailableModel),
            hub.event_sink(),
        )
        .unwrap();
        runtime.set_targeted_sink(hub.targeted_sink());
        let path = runtime.core_dir_path().join("host.sock");
        let (tx, rx) = mpsc::channel();
        let guard = hub.serve(&path, tx.clone()).unwrap();
        let runner = thread::spawn(move || {
            let _guard = guard;
            runtime.run(tx, rx).unwrap();
        });
        let connect = || {
            let stream = UnixStream::connect(&path).unwrap();
            let mut reader = BufReader::new(stream);
            assert_eq!(read_json_line(&mut reader)["event"], "state");
            reader
        };
        let mut first = connect();
        let mut second = connect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let (accepted_tx, accepted) = mpsc::sync_channel(1);
        let server = thread::spawn(move || {
            accepted_tx.send(listener.accept().unwrap().0).unwrap();
        });
        let command = json!({"cmd":"save_config", "id":"slow", "config":{"capabilities":[{
            "id":"slow", "name":"Slow", "enabled":true, "transport":{"type":"http", "url":url}
        }]}});
        writeln!(first.get_mut(), "{command}").unwrap();
        let mut remote = accepted.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            read_json_line(&mut first)["capability_statuses"][1]["connected"],
            false
        );
        assert_eq!(read_json_line(&mut first)["save_id"], "slow");
        assert_eq!(read_json_line(&mut second)["event"], "state");
        writeln!(second.get_mut(), "{{\"cmd\":\"history\",\"before\":1}}").unwrap();
        assert_eq!(read_json_line(&mut second)["event"], "history");

        writeln!(
            second.get_mut(),
            "{{\"cmd\":\"send\",\"text\":\"new turn\"}}"
        )
        .unwrap();
        assert_eq!(read_json_line(&mut second)["status"], "thinking");
        assert_eq!(read_json_line(&mut second)["event"], "error");
        assert_eq!(read_json_line(&mut second)["status"], "idle");

        let body = r#"{"jsonrpc":"2.0","id":1,"result":{"resultType":"complete","tools":[]}}"#;
        write!(remote, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        assert_eq!(
            read_json_line(&mut second)["capability_statuses"][1]["connected"],
            true
        );
        writeln!(second.get_mut(), "{{\"cmd\":\"shutdown\"}}").unwrap();
        runner.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn a_full_client_queue_does_not_block_other_clients() {
        let hub = DaemonHub::new();
        let (slow, _slow_peer) = UnixStream::pair().unwrap();
        let (fast, _fast_peer) = UnixStream::pair().unwrap();
        let (slow_events, _pending_slow) = mpsc::sync_channel(1);
        let (fast_events, pending_fast) = mpsc::sync_channel(2);
        hub.clients.lock().unwrap().extend([
            (
                1,
                Client {
                    events: slow_events,
                    stream: slow,
                    ready: true,
                },
            ),
            (
                2,
                Client {
                    events: fast_events,
                    stream: fast,
                    ready: true,
                },
            ),
        ]);
        hub.broadcast(&serde_json::json!({"event": "first"}));
        hub.broadcast(&serde_json::json!({"event": "second"}));
        assert!(!hub.clients.lock().unwrap().contains_key(&1));
        assert!(pending_fast.recv().unwrap().contains("first"));
        assert!(pending_fast.recv().unwrap().contains("second"));
    }

    #[test]
    fn daemon_serves_multiple_clients_and_survives_client_disconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("demo");
        let hub = DaemonHub::new();
        let mut runtime = HostRuntime::open(data_dir.clone(), hub.event_sink()).unwrap();
        runtime.set_targeted_sink(hub.targeted_sink());
        let sock_path = runtime.core_dir_path().join("host.sock");
        let (tx, rx) = mpsc::channel();
        let guard = hub.serve(&sock_path, tx.clone()).unwrap();

        let runner = thread::spawn(move || {
            let _guard = guard;
            runtime.run(tx, rx).unwrap();
        });

        let mut c1 = UnixStream::connect(&sock_path).unwrap();
        let mut r1 = BufReader::new(c1.try_clone().unwrap());
        let s1 = read_json_line(&mut r1);
        assert_eq!(s1["event"], "state");

        let mut c2 = UnixStream::connect(&sock_path).unwrap();
        let mut r2 = BufReader::new(c2.try_clone().unwrap());
        let s2 = read_json_line(&mut r2);
        assert_eq!(s2["event"], "state");

        writeln!(c1, "{{\"cmd\":\"history\",\"before\":1}}").unwrap();
        assert_eq!(read_json_line(&mut r1)["event"], "history");
        writeln!(
            c1,
            "{{\"cmd\":\"save_config\",\"id\":\"c1-save\",\"config\":{{}}}}"
        )
        .unwrap();
        assert_eq!(read_json_line(&mut r1)["event"], "state");
        assert_eq!(read_json_line(&mut r1)["save_id"], "c1-save");
        let shared = read_json_line(&mut r2);
        assert_eq!(shared["event"], "state");
        assert!(shared.get("save_id").is_none());

        let call = |command: &str| {
            serde_json::json!({
                "cmd": "call_capability", "id": "same-id", "capability": "shell",
                "input": { "command": command, "timeout_seconds": 5 }
            })
        };
        writeln!(
            c1,
            "{}",
            call("while [ ! -f release ]; do sleep 0.05; done; echo slow")
        )
        .unwrap();
        writeln!(c2, "{}", call("echo fast")).unwrap();
        assert_eq!(read_json_line(&mut r2)["output"], "fast");
        writeln!(c2, "{{\"cmd\":\"shutdown\",\"if_idle\":true}}").unwrap();
        assert_eq!(read_json_line(&mut r2)["event"], "shutdown_blocked");
        fs::write(data_dir.join("release"), "").unwrap();
        assert_eq!(read_json_line(&mut r1)["output"], "slow");

        // Disconnect client 1; daemon must keep serving client 2.
        drop(r1);
        drop(c1);

        writeln!(c2, "{{\"cmd\":\"reload_capabilities\"}}").unwrap();
        c2.flush().unwrap();
        let s2_next = read_json_line(&mut r2);
        assert_eq!(s2_next["event"], "state");

        // Clean shutdown via command.
        writeln!(c2, "{{\"cmd\":\"shutdown\"}}").unwrap();
        c2.flush().unwrap();
        runner.join().unwrap();
        assert!(!sock_path.exists());
    }
}
