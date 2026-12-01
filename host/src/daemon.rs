use crate::runtime::{EventSink, HostCommand, TargetedEventSink};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufReader, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const CLIENT_WRITE_TIMEOUT: Duration = Duration::from_millis(250);
const CLIENT_QUEUE_CAPACITY: usize = 64;

struct Client {
    events: SyncSender<Arc<str>>,
    stream: UnixStream,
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
    connections: Mutex<Connections>,
    next_id: AtomicU64,
}

#[derive(Default)]
struct Connections {
    clients: HashMap<u64, Client>,
    // Replay the latest shared snapshot before the new connection receives live events.
    state: Option<Arc<str>>,
}

impl DaemonHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            connections: Mutex::default(),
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
        if let Ok(mut connections) = self.connections.lock() {
            if value["event"] == "state" {
                connections.state = Some(Arc::clone(&line));
            }
            if connections.state.is_some() {
                connections
                    .clients
                    .retain(|_, client| client.events.try_send(Arc::clone(&line)).is_ok());
            }
        }
    }

    pub fn send_to(&self, client_id: u64, value: &Value) {
        if let Ok(mut connections) = self.connections.lock() {
            if let Some(client) = connections.clients.get(&client_id) {
                if client.events.try_send(format!("{value}\n").into()).is_err() {
                    connections.clients.remove(&client_id);
                }
            }
        }
    }

    fn remove_client(&self, client_id: u64) {
        if let Ok(mut connections) = self.connections.lock() {
            connections.clients.remove(&client_id);
        }
    }

    pub fn serve(
        self: &Arc<Self>,
        sock_path: &Path,
        tx: Sender<Result<HostCommand, String>>,
        cancel: Arc<AtomicBool>,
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
                if let Ok(mut connections) = hub.connections.lock() {
                    if let Some(state) = &connections.state {
                        let _ = events.try_send(Arc::clone(state));
                    }
                    connections
                        .clients
                        .insert(client_id, Client { events, stream });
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
                let client_cancel = Arc::clone(&cancel);
                thread::spawn(move || {
                    crate::read_commands(
                        BufReader::new(reader_stream),
                        &client_tx,
                        &client_cancel,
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

    fn read_json_line(reader: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).expect("read line");
        assert!(bytes > 0, "expected non-empty json line");
        serde_json::from_str(&line).expect("valid json")
    }

    #[test]
    fn new_frontend_can_sync_and_read_history_during_model_io() {
        use crate::config::ProviderConfig;
        use crate::llm::{Brain, ModelReply};
        use crate::tool::ToolSpec;
        use std::sync::mpsc::Receiver;

        struct StalledModel(Sender<()>, Mutex<Receiver<()>>);
        impl Brain for StalledModel {
            fn complete(
                &self,
                _: &ProviderConfig,
                _: &str,
                _: &str,
                _: &[Value],
                _: &[ToolSpec],
            ) -> Result<ModelReply, String> {
                self.0.send(()).unwrap();
                self.1
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .map_err(|err| err.to_string())?;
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
        let (release, blocked) = mpsc::channel();
        let brain = Arc::new(StalledModel(started, Mutex::new(blocked)));
        let mut runtime =
            HostRuntime::open_with_brain(tmp.path().join("data"), brain, hub.event_sink()).unwrap();
        runtime.set_targeted_sink(hub.targeted_sink());
        let path = runtime.core_dir_path().join("host.sock");
        let (tx, rx) = mpsc::channel();
        let guard = hub.serve(&path, tx, runtime.cancel_handle()).unwrap();
        let runner = thread::spawn(move || {
            let _guard = guard;
            runtime.run(rx).unwrap();
        });
        let mut first = UnixStream::connect(&path).unwrap();
        first
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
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
        entered.recv_timeout(Duration::from_secs(2)).unwrap();

        let mut second = UnixStream::connect(&path).unwrap();
        second
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut events = BufReader::new(second.try_clone().unwrap());
        assert_eq!(read_json_line(&mut events)["status"], "thinking");
        writeln!(second, "{{\"cmd\":\"history\",\"before\":1}}").unwrap();
        assert_eq!(read_json_line(&mut events)["event"], "history");
        release.send(()).unwrap();
        writeln!(second, "{{\"cmd\":\"shutdown\"}}").unwrap();
        runner.join().unwrap();
    }

    #[test]
    fn a_full_client_queue_does_not_block_other_clients() {
        let hub = DaemonHub::new();
        let (slow, _slow_peer) = UnixStream::pair().unwrap();
        let (fast, _fast_peer) = UnixStream::pair().unwrap();
        let (slow_events, _pending_slow) = mpsc::sync_channel(1);
        let (fast_events, pending_fast) = mpsc::sync_channel(2);
        hub.broadcast(&serde_json::json!({"event": "state"}));
        hub.connections.lock().unwrap().clients.extend([
            (
                1,
                Client {
                    events: slow_events,
                    stream: slow,
                },
            ),
            (
                2,
                Client {
                    events: fast_events,
                    stream: fast,
                },
            ),
        ]);
        hub.broadcast(&serde_json::json!({"event": "first"}));
        hub.broadcast(&serde_json::json!({"event": "second"}));
        assert!(!hub.connections.lock().unwrap().clients.contains_key(&1));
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
        let cancel = runtime.cancel_handle();
        let guard = hub.serve(&sock_path, tx, cancel).unwrap();

        let runner = thread::spawn(move || {
            let _guard = guard;
            runtime.run(rx).unwrap();
        });

        let mut c1 = UnixStream::connect(&sock_path).unwrap();
        c1.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut r1 = BufReader::new(c1.try_clone().unwrap());
        let s1 = read_json_line(&mut r1);
        assert_eq!(s1["event"], "state");

        let mut c2 = UnixStream::connect(&sock_path).unwrap();
        c2.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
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
