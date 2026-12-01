mod aja;
mod config;
mod daemon;
mod hands;
mod http;
mod llm;
mod mcp;
mod oauth;
mod runtime;
mod sandbox;
mod state;
mod tool;

use daemon::DaemonHub;
use runtime::{EventSink, HostCommand, HostRuntime, OpenError};
use serde_json::{json, Value};
use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;

fn read_commands(
    reader: impl BufRead,
    sender: &Sender<Result<HostCommand, String>>,
    cancel: &AtomicBool,
    client_id: Option<u64>,
) {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let command = serde_json::from_str(&line).map_err(|err| format!("无效指令: {err}"));
        if matches!(
            command,
            Ok(HostCommand::Cancel | HostCommand::Shutdown { if_idle: false })
        ) {
            cancel.store(true, Ordering::Relaxed);
        }
        let incoming = match client_id {
            Some(client_id) => Ok(HostCommand::FromClient {
                client_id,
                command: Box::new(command),
            }),
            None => command,
        };
        if sender.send(incoming).is_err() {
            return;
        }
    }
    if client_id.is_none() {
        let _ = sender.send(Ok(HostCommand::InputClosed));
    }
}

fn default_data_dir() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home)
        .join("Library")
        .join("Application Support")
        .join("eja")
}

struct CliArgs {
    data_dir: PathBuf,
    daemon: bool,
}

fn parse_args() -> CliArgs {
    let mut data_dir = default_data_dir();
    let mut daemon = false;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            if let Some(val) = args.next() {
                data_dir = PathBuf::from(val);
            }
        } else if arg == "--daemon" {
            daemon = true;
        }
    }
    CliArgs { data_dir, daemon }
}

fn send_owner(value: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn main() -> std::process::ExitCode {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let cli = parse_args();
    if cli.daemon {
        let hub = DaemonHub::new();
        let mut runtime = match HostRuntime::open(cli.data_dir, hub.event_sink()) {
            Ok(rt) => rt,
            Err(OpenError::AlreadyRunning) => std::process::exit(0),
            Err(OpenError::Failed(err)) => {
                eprintln!("eja-host daemon 初始化失败: {err}");
                std::process::exit(1);
            }
        };
        runtime.set_targeted_sink(hub.targeted_sink());
        let (tx, rx) = mpsc::channel();
        runtime.set_wake_sender(tx.clone());
        let cancel = runtime.cancel_handle();
        let sock_path = runtime.core_dir_path().join("host.sock");
        let _sock_guard = match hub.serve(&sock_path, tx, cancel) {
            Ok(guard) => guard,
            Err(err) => {
                eprintln!("eja-host daemon socket 失败: {err}");
                std::process::exit(1);
            }
        };
        if let Err(err) = runtime.run(rx) {
            runtime.emit_error(&err);
            eprintln!("eja-host daemon 运行失败: {err}");
            return std::process::ExitCode::FAILURE;
        }
        return std::process::ExitCode::SUCCESS;
    }

    let emit: EventSink = Arc::new(|value| send_owner(&value));
    let mut runtime = match HostRuntime::open(cli.data_dir, emit) {
        Ok(rt) => rt,
        Err(OpenError::AlreadyRunning) => std::process::exit(0),
        Err(OpenError::Failed(err)) => {
            send_owner(&json!({ "event": "error", "message": format!("初始化失败: {err}") }));
            std::process::exit(1);
        }
    };
    let (tx, rx) = mpsc::channel();
    runtime.set_wake_sender(tx.clone());
    let cancel = runtime.cancel_handle();
    thread::spawn(move || read_commands(io::stdin().lock(), &tx, &cancel, None));
    if let Err(err) = runtime.run(rx) {
        runtime.emit_error(err);
    }
    std::process::ExitCode::SUCCESS
}
