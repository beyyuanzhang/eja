//! Capability discovery, OAuth, frontend invocation, and provider checks.
use super::{EventSink, HostCommand, HostRuntime};
use crate::config::{CapabilityTransport, HostConfig, ProviderConfig};
use crate::hands::Hands;
use crate::llm::list_models;
use crate::mcp::{CapabilityCall, DiscoveredCapability};
use crate::oauth::{spawn_oauth_flow, OAuthEvent};
use eja_core::Outcome;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAX_FRONTEND_CALLS: usize = 8;

pub(super) struct DiscoveryJob {
    pub(super) generation: u64,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) thread: std::thread::JoinHandle<()>,
}

pub(super) fn prepare_from_pool(
    hands: &Mutex<Hands>,
    capability: &str,
    generation: Option<u64>,
) -> Result<CapabilityCall, String> {
    hands
        .lock()
        .map_err(|_| "能力池锁异常".to_string())
        .and_then(|hands| hands.prepare(capability, generation))
}

pub(super) fn changed_event(call: &CapabilityCall, outcome: &Outcome) -> Option<Value> {
    (call.owner() != "shell" && matches!(outcome, Outcome::Observed(_))).then(|| {
        json!({
            "event": "capability_changed",
            "id": call.owner(),
            "capability": call.capability(),
        })
    })
}

impl HostRuntime {
    pub(super) fn reload_capabilities(&mut self) {
        self.refresh_capabilities(true);
        self.emit_state(None);
    }

    pub(super) fn update_dead_capabilities(&self) {
        if self
            .hands
            .lock()
            .is_ok_and(|mut hands| hands.disconnect_dead())
        {
            self.emit_state(None);
        }
    }

    pub(super) fn call_capability(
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
        let prepared = match prepare_from_pool(&self.hands, &capability, None) {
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

    pub(super) fn oauth_capability(&mut self, id: String) {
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

    pub(super) fn poll_oauth_events(&mut self) -> bool {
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

    pub(super) fn test_provider(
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

    pub(super) fn list_provider_models(
        &self,
        id: String,
        mut provider: ProviderConfig,
        emit: EventSink,
    ) {
        provider.reuse_api_key(&self.config.providers);
        std::thread::spawn(move || {
            emit(match list_models(&provider) {
                Ok(models) => json!({"event":"provider_models", "id":id, "models":models}),
                Err(err) => json!({"event":"provider_models", "id":id, "error":err}),
            });
        });
    }

    pub(super) fn refresh_capabilities(&mut self, force: bool) {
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

    pub(super) fn start_capability_discovery(&mut self) {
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

    pub(super) fn finish_capability_discovery(&mut self, result: DiscoveredCapability) {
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
}
