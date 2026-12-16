//! Shared-journal tools for background runs.
use super::{capabilities, recall};
use crate::aja::AjaToolRunner;
use crate::config::ProviderKind;
use crate::hands::Hands;
use crate::http::truncate_utf8;
use crate::llm::ToolOutput;
use crate::runtime::EventSink;
use crate::sandbox::{Sandbox, TrustedDir};
use crate::tool::{ToolSpec, ToolTarget};
use eja_core::{eja, Entry, Fact, Id, Outcome};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

pub(super) struct BackgroundRuntime {
    journal_path: PathBuf,
    hands: Arc<Mutex<Hands>>,
    sandbox: Sandbox,
    data_dir: TrustedDir,
    recall: Arc<Mutex<recall::Recall>>,
    provider: ProviderKind,
    tools: HashMap<String, ToolSpec>,
    emit: EventSink,
    run_id: Id,
}

impl BackgroundRuntime {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        journal_path: PathBuf,
        hands: Arc<Mutex<Hands>>,
        sandbox: Sandbox,
        data_dir: TrustedDir,
        recall: Arc<Mutex<recall::Recall>>,
        provider: ProviderKind,
        worker_tools: &[ToolSpec],
        emit: EventSink,
        run_id: Id,
    ) -> Self {
        let tools = worker_tools
            .iter()
            .filter(|spec| matches!(spec.target, ToolTarget::Capability(_)))
            .map(|spec| (spec.name.clone(), spec.clone()))
            .collect();
        Self {
            journal_path,
            hands,
            sandbox,
            data_dir,
            recall,
            provider,
            tools,
            emit,
            run_id,
        }
    }

    pub(super) fn runner(self: Arc<Self>) -> AjaToolRunner {
        Arc::new(move |name, tag, args, budget, cancel| match name {
            "read" => self.read(args),
            "search" => self.search(args, budget),
            _ => self.capability(name, tag, args, cancel),
        })
    }

    fn open(&self) -> Result<eja, String> {
        eja::open(&self.journal_path).map_err(|err| err.to_string())
    }

    fn record_on(
        &self,
        journal: &eja,
        capability: &str,
        input: Value,
        outcome: Outcome,
    ) -> Result<(), String> {
        journal
            .transaction(|tx| {
                let call = tx.act_with_cause(capability, input, Some(self.run_id))?;
                tx.finish(call.id, outcome)?;
                Ok(())
            })
            .map_err(|err| err.to_string())
    }

    fn record(&self, capability: &str, input: Value, outcome: Outcome) -> Result<(), String> {
        self.record_on(&self.open()?, capability, input, outcome)
    }

    fn read(&self, args: &Value) -> Result<ToolOutput, String> {
        let Some(id) = args["fact"].as_i64() else {
            let message = "read 需要整数 fact".to_string();
            self.record("read", args.clone(), Outcome::Failed(message.clone()))?;
            return Ok(ToolOutput::Value(json!({ "error": message })));
        };
        let offset = args["offset"].as_u64().unwrap_or(0) as usize;
        let journal = self.open()?;
        let evidence = journal
            .transaction(|tx| {
                let call = tx.act_with_cause(
                    "read",
                    json!({ "fact": id, "offset": offset }),
                    Some(self.run_id),
                )?;
                let evidence = tx.evidence(id);
                let outcome = match &evidence {
                    Ok(evidence) => Outcome::Observed(format!(
                        "读取事实 {}（{} 字节）",
                        evidence.entry.id,
                        serde_json::to_string(evidence).map_or(0, |text| text.len())
                    )),
                    Err(err) => Outcome::Failed(err.to_string()),
                };
                tx.finish(call.id, outcome)?;
                Ok(evidence)
            })
            .map_err(|err| err.to_string())?;
        match evidence {
            Ok(evidence) => Ok(ToolOutput::Read(evidence, offset)),
            Err(err) => Ok(ToolOutput::Value(json!({ "error": err.to_string() }))),
        }
    }

    fn search(&self, args: &Value, budget: usize) -> Result<ToolOutput, String> {
        let cue = args["cue"].as_str().unwrap_or("").trim().to_string();
        let journal = self.open()?;
        let result = self
            .recall
            .lock()
            .map_err(|_| "检索状态锁异常".to_string())?
            .search(&journal, &cue, &self.provider, budget, None);
        let outcome = match &result {
            Ok(value) => Outcome::Observed(search_summary(value)),
            Err(err) => Outcome::Failed(err.to_string()),
        };
        self.record_on(&journal, "search", json!({ "cue": cue }), outcome)?;
        match result {
            Ok(value) => Ok(ToolOutput::Value(value)),
            Err(err) => Ok(ToolOutput::Value(json!({ "error": err.to_string() }))),
        }
    }

    fn capability(
        &self,
        name: &str,
        tag: &str,
        args: &Value,
        cancel: &Arc<AtomicBool>,
    ) -> Result<ToolOutput, String> {
        let Some(spec) = self.tools.get(name) else {
            let message = format!("未知后台工具: {name}");
            self.record(name, args.clone(), Outcome::Failed(message.clone()))?;
            return Ok(ToolOutput::Value(json!({ "error": message })));
        };
        let ToolTarget::Capability(generation) = spec.target else {
            return Err("未知后台工具".into());
        };
        let prepared =
            capabilities::prepare_from_pool(&self.hands, &spec.capability, Some(generation));
        let call = match prepared {
            Ok(call) => call,
            Err(err) => {
                self.record(&spec.capability, args.clone(), Outcome::Failed(err.clone()))?;
                return Ok(ToolOutput::Value(json!({ "error": err })));
            }
        };
        let journal = self.open()?;
        let acted = journal
            .transaction(|tx| {
                tx.act_with_cause(spec.capability.clone(), args.clone(), Some(self.run_id))
            })
            .map_err(|err| err.to_string())?;
        let scoped = self.sandbox.with_cancel(Arc::clone(cancel));
        let execution = call.execute(&scoped, &self.data_dir, tag, args);
        if let Some(event) = capabilities::changed_event(&call, &execution.outcome) {
            (self.emit)(event);
        }
        let receipt = journal
            .transaction(|tx| tx.finish(acted.id, execution.outcome))
            .map_err(|err| err.to_string())?;
        let Fact::Returned { outcome, .. } = receipt.fact else {
            unreachable!();
        };
        let value = json!({
            "id": receipt.id,
            "action": acted.id,
            "outcome": outcome
        });
        Ok(if execution.images.is_empty() {
            ToolOutput::Value(value)
        } else {
            ToolOutput::Images(value, execution.images)
        })
    }
}

fn search_summary(value: &Value) -> String {
    let ids: Vec<Id> = value["matches"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit["id"].as_i64())
        .collect();
    truncate_utf8(&json!({ "matches": ids }).to_string(), 1024)
}

pub(super) fn task_trace(journal: &eja, run_id: Id) -> eja_core::Result<Option<Vec<Entry>>> {
    let dispatch = match journal.evidence(run_id) {
        Ok(evidence) => evidence,
        Err(eja_core::Error::Invalid(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    if !matches!(
        dispatch.entry.fact,
        Fact::Acted { ref capability, .. } if capability == "dispatch"
    ) {
        return Ok(None);
    }
    let through = journal.revision()?;
    let mut trace = vec![dispatch.entry];
    trace.extend(dispatch.latest);
    trace.extend(journal.entries_for_cause(run_id, through)?);
    trace.sort_by_key(|entry| entry.id);
    Ok(Some(trace))
}
