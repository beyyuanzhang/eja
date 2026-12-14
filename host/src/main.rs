mod aja;
mod config;
mod context;
mod daemon;
mod hands;
mod http;
mod llm;
mod mcp;
mod oauth;
mod prompt;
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
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;

fn read_commands(
    reader: impl BufRead,
    sender: &Sender<Result<HostCommand, String>>,
    client_id: Option<u64>,
) {
    for line in reader.lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let command = serde_json::from_str(&line).map_err(|err| format!("无效指令: {err}"));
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
    describe_tools: bool,
}

fn parse_args() -> CliArgs {
    let mut data_dir = default_data_dir();
    let mut daemon = false;
    let mut describe_tools = false;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            if let Some(val) = args.next() {
                data_dir = PathBuf::from(val);
            }
        } else if arg == "--daemon" {
            daemon = true;
        } else if arg == "--describe-tools" {
            describe_tools = true;
        }
    }
    CliArgs {
        data_dir,
        daemon,
        describe_tools,
    }
}

fn send_owner(value: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{value}");
    let _ = out.flush();
}

fn describe_tools() -> Value {
    let tools: Vec<_> = hands::Hands::builtin_tools(true)
        .into_iter()
        .map(|spec| {
            json!({
                "name": spec.name,
                "description": spec.description,
                "parameters": spec.schema,
            })
        })
        .collect();
    json!({
        "protocol_version": runtime::PROTOCOL_VERSION,
        "kernel_version": runtime::KERNEL_VERSION,
        "tools": tools,
    })
}

fn main() -> std::process::ExitCode {
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }
    let cli = parse_args();
    if cli.describe_tools {
        send_owner(&describe_tools());
        return std::process::ExitCode::SUCCESS;
    }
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
        let sock_path = runtime.core_dir_path().join("host.sock");
        let _sock_guard = match hub.serve(&sock_path, tx.clone()) {
            Ok(guard) => guard,
            Err(err) => {
                eprintln!("eja-host daemon socket 失败: {err}");
                std::process::exit(1);
            }
        };
        if let Err(err) = runtime.run(tx, rx) {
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
    let input_tx = tx.clone();
    thread::spawn(move || read_commands(io::stdin().lock(), &input_tx, None));
    if let Err(err) = runtime.run(tx, rx) {
        runtime.emit_error(err);
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_protocol_examples_are_valid_wire_messages() {
        let doc = include_str!("../../PROTOCOL.md");
        let examples: Vec<Value> = doc
            .split('`')
            .filter(|text| text.starts_with("{\"cmd\":") || text.starts_with("{\"event\":"))
            .map(|text| {
                let parsed: Value =
                    serde_json::from_str(text).unwrap_or_else(|error| panic!("{text}: {error}"));
                if parsed.get("cmd").is_some() {
                    serde_json::from_value::<HostCommand>(parsed.clone())
                        .unwrap_or_else(|error| panic!("{text}: {error}"));
                }
                parsed
            })
            .collect();
        assert!(examples.iter().any(|example| example["cmd"] == "send"));
        let state = examples
            .iter()
            .find(|example| example["event"] == "state")
            .unwrap();
        assert_eq!(state["protocol_version"], runtime::PROTOCOL_VERSION);
        assert_eq!(state["kernel_version"], runtime::KERNEL_VERSION);
    }

    #[test]
    fn described_tool_schemas_use_the_same_contract_as_the_model() {
        let description = describe_tools();
        assert_eq!(description["protocol_version"], runtime::PROTOCOL_VERSION);
        let tools = description["tools"].as_array().unwrap();
        let dispatch = tools
            .iter()
            .find(|tool| tool["name"] == "dispatch")
            .unwrap();
        assert!(dispatch["parameters"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("max_steps")));
        assert_eq!(
            dispatch["parameters"]["properties"]["max_steps"]["minimum"],
            1
        );
        use serde::Deserialize;
        let mut request = json!({"title":"评估","goal":"检查工具参数"});
        assert!(aja::DispatchRequest::deserialize(&request).is_err());
        request["max_steps"] = json!(0);
        assert!(aja::DispatchRequest::deserialize(&request).is_err());
        request["max_steps"] = json!(49);
        assert_eq!(
            aja::DispatchRequest::deserialize(&request)
                .unwrap()
                .max_steps
                .get(),
            49
        );
    }
}
