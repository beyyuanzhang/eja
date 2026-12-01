use crate::runtime::{EventSink, HostCommand, TargetedEventSink};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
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
    ready: bool,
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
    clients: Mutex<HashMap<u64, Client>>,
    next_id: AtomicU64,
}

impl DaemonHub {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            clients: Mutex::new(HashMap::new()),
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
                client.ready = true;
                if client.events.try_send(format!("{value}\n").into()).is_err() {
                    clients.remove(&client_id);
                }
            }
        }
    }

    fn remove_client(&self, client_id: u64) {
        if let Ok(mut guard) = self.clients.lock() {
            guard.remove(&client_id);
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
                if let Ok(mut clients) = hub.clients.lock() {
                    clients.insert(
                        client_id,
                        Client {
                            ready: false,
                            events,
                            stream,
                        },
                    );
                }
                if tx.send(Ok(HostCommand::SyncClient { client_id })).is_err() {
                    hub.remove_client(client_id);
                    return;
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
                    let reader = BufReader::new(reader_stream);
                    for line in reader.lines() {
                        let Ok(line) = line else { break };
                        if line.trim().is_empty() {
                            continue;
                        }
                        let command =
                            serde_json::from_str(&line).map_err(|err| format!("无效指令: {err}"));
                        if matches!(
                            command,
                            Ok(HostCommand::Cancel | HostCommand::Shutdown { if_idle: false })
                        ) {
                            client_cancel.store(true, Ordering::Relaxed);
                        }
                        if client_tx
                            .send(Ok(HostCommand::FromClient {
                                client_id,
                                command: Box::new(command),
                            }))
                            .is_err()
                        {
                            break;
                        }
                    }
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

    fn read_json_line(reader: &mut BufReader<UnixStream>) -> Value {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).expect("read line");
        assert!(bytes > 0, "expected non-empty json line");
        serde_json::from_str(&line).expect("valid json")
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
                    ready: true,
                    events: slow_events,
                    stream: slow,
                },
            ),
            (
                2,
                Client {
                    ready: true,
                    events: fast_events,
                    stream: fast,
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
