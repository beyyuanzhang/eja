//! Deterministic projection and sizing for the model context window.
use crate::http::truncate_utf8;
use crate::state::{entries_for_turn, TurnRevision};
use eja_core::{eja, Entry, Fact, Id, Outcome};
use serde_json::{json, Value};
use std::io::{self, Write};

pub(crate) fn messages_bytes(messages: &[Value]) -> usize {
    messages.iter().map(msg_bytes).sum()
}

pub(crate) fn msg_bytes(msg: &Value) -> usize {
    if msg.get("tool_calls").is_some() {
        return json_bytes(msg) + 1;
    }
    msg["content"]
        .as_str()
        .map(|text| text.len() + 1)
        .unwrap_or_else(|| json_bytes(msg) + 1)
}

pub(crate) fn json_bytes(value: &Value) -> usize {
    struct ByteCounter(usize);

    impl Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).expect("counting JSON bytes cannot fail");
    counter.0
}

pub(crate) fn user_message(content: impl Into<String>) -> Value {
    json!({ "role": "user", "content": content.into() })
}

pub(crate) fn fit_utf8_prefix(
    text: &str,
    max_prefix: usize,
    mut fits: impl FnMut(&str) -> bool,
) -> &str {
    let mut hi = text.floor_char_boundary(max_prefix.min(text.len()));
    if fits(&text[..hi]) {
        return &text[..hi];
    }
    let mut lo = 0usize;
    while lo < hi {
        let mut mid = text.floor_char_boundary(lo + (hi - lo) / 2);
        if mid <= lo {
            mid = text.ceil_char_boundary(lo + 1);
            if mid >= hi {
                break;
            }
        }
        if fits(&text[..mid]) {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    &text[..lo]
}

pub(crate) fn apply_tool_exchange(
    exchange: Option<Vec<Value>>,
    messages: &mut Vec<Value>,
    eja: &eja,
    anchor: &mut Id,
    before: Id,
    turn: TurnRevision,
    max_bytes: usize,
) -> eja_core::Result<()> {
    let (head, tail) = match exchange {
        Some(tail) if messages_bytes(messages) + messages_bytes(&tail) <= max_bytes => {
            messages.extend(tail);
            return Ok(());
        }
        Some(tail) => (before, tail),
        None => (eja.revision()?, Vec::new()),
    };
    let budget = max_bytes.saturating_sub(messages_bytes(&tail));
    let mut prefix = project_window(eja, anchor, head, budget, turn)?;
    prefix.extend(tail);
    *messages = prefix;
    Ok(())
}

/// Project a turn at a fixed revision, keeping its triggering notice in the window.
#[cfg(test)]
pub(crate) fn project_window_through(
    eja: &eja,
    anchor: &mut Id,
    through: Id,
    max_bytes: usize,
    trigger: Id,
) -> eja_core::Result<Vec<Value>> {
    project_window(
        eja,
        anchor,
        through,
        max_bytes,
        TurnRevision {
            trigger,
            start_head: through,
        },
    )
}

pub(crate) fn project_window(
    eja: &eja,
    anchor: &mut Id,
    through: Id,
    max_bytes: usize,
    turn: TurnRevision,
) -> eja_core::Result<Vec<Value>> {
    if max_bytes == 0 {
        return Ok(Vec::new());
    }
    if *anchor > through {
        *anchor = 0;
    }
    let trigger = turn.trigger;
    *anchor = (*anchor).min(trigger.saturating_sub(1));
    let entries = entries_for_turn(eja, *anchor, through, trigger)?;
    let entry_msgs: Vec<Value> = entries
        .iter()
        .map(|entry| {
            // A queued trigger may precede the reply to an earlier turn. Supply
            // that reply as journal evidence, never as an assistant prefill.
            if entry.id > trigger && matches!(entry.fact, Fact::Said { .. }) {
                Ok(user_message(serde_json::to_string(entry)?))
            } else {
                render_entry(entry, entry.id <= turn.start_head)
            }
        })
        .collect::<eja_core::Result<_>>()?;
    let header_budget = max_bytes / 2;
    let header = if *anchor > 0 {
        render_anchor_header(eja, *anchor, header_budget)?
    } else {
        None
    };
    let total_bytes =
        header.as_ref().map_or(0, msg_bytes) + entry_msgs.iter().map(msg_bytes).sum::<usize>();
    if total_bytes <= max_bytes {
        return Ok(header.into_iter().chain(entry_msgs).collect());
    }

    let target_bytes = max_bytes / 2;
    let mut kept_bytes = 0usize;
    let mut tail_start = entries.len().saturating_sub(1);
    for idx in (0..entries.len()).rev() {
        let line_len = msg_bytes(&entry_msgs[idx]);
        if idx < entries.len() - 1 && kept_bytes + line_len > target_bytes {
            break;
        }
        kept_bytes += line_len;
        tail_start = idx;
    }
    let trigger_idx = entries
        .binary_search_by_key(&trigger, |entry| entry.id)
        .map_err(|_| eja_core::Error::Invalid(format!("窗口缺少触发记录 {trigger}")))?;
    let keep_from = tail_start.min(trigger_idx);

    let active_header = if keep_from > 0 {
        *anchor = entries[keep_from - 1].id;
        render_anchor_header(eja, *anchor, header_budget)?
    } else {
        header
    };
    let header_bytes = active_header.as_ref().map_or(0, msg_bytes);
    let remaining_budget = max_bytes.saturating_sub(header_bytes);
    let slice_bytes: usize = entry_msgs[keep_from..].iter().map(msg_bytes).sum();

    let mut out: Vec<Value> = active_header.into_iter().collect();
    if slice_bytes <= remaining_budget {
        out.extend(entry_msgs.into_iter().skip(keep_from));
        return Ok(out);
    }
    let later = &entry_msgs[trigger_idx + 1..];
    let tail_reserve = later.last().map_or(0, msg_bytes).min(remaining_budget / 2);
    let notice = bound_entry_message(
        &entries[trigger_idx],
        entry_msgs[trigger_idx].clone(),
        remaining_budget - tail_reserve,
    );
    let tail_budget = remaining_budget - msg_bytes(&notice);
    out.push(notice);
    collect_tail_within(&entries[trigger_idx + 1..], later, tail_budget, &mut out);
    Ok(out)
}

fn collect_tail_within(entries: &[Entry], msgs: &[Value], mut budget: usize, out: &mut Vec<Value>) {
    let mut selected = Vec::new();
    for idx in (0..entries.len()).rev() {
        let line_len = msg_bytes(&msgs[idx]);
        if line_len <= budget {
            budget -= line_len;
            selected.push(msgs[idx].clone());
        } else if selected.is_empty() && budget >= 1 {
            selected.push(bound_entry_message(
                &entries[idx],
                msgs[idx].clone(),
                budget,
            ));
            break;
        } else {
            break;
        }
    }
    out.extend(selected.into_iter().rev());
}

fn bound_entry_message(entry: &Entry, message: Value, budget: usize) -> Value {
    if msg_bytes(&message) <= budget {
        return message;
    }
    let content_budget = budget.saturating_sub(1);
    let role = message["role"].as_str().unwrap_or("user");
    let raw = message["content"].as_str().unwrap_or("");
    let suffix = match &entry.fact {
        Fact::Returned { outcome, .. } => {
            let status = outcome.status();
            format!(" [status={status}; truncated; read fact {}]", entry.id)
        }
        _ => format!(" [truncated; read fact {}]", entry.id),
    };
    let bounded = if content_budget <= suffix.len() {
        truncate_utf8(&suffix, content_budget)
    } else {
        format!(
            "{}{suffix}",
            truncate_utf8(raw, content_budget - suffix.len())
        )
    };
    json!({ "role": role, "content": bounded })
}

fn render_anchor_header(eja: &eja, anchor: Id, budget: usize) -> eja_core::Result<Option<Value>> {
    let content_budget = budget.saturating_sub(1);
    let unknowns: Vec<Value> = eja
        .unsettled_unknowns(anchor, 8)?
        .into_iter()
        .filter_map(|entry| match entry.fact {
            Fact::Returned {
                action,
                outcome: Outcome::Unknown(detail),
            } => Some(json!({
                "id": entry.id,
                "action": action,
                "at": entry.at,
                "detail": truncate_utf8(&detail, 120)
            })),
            _ => None,
        })
        .collect();
    let encode = |items: &[Value], omitted: usize, unk: &[Value]| {
        let mut obj = json!({ "anchor": anchor, "concerns": items });
        if omitted > 0 {
            obj["omitted_concerns"] = json!(omitted);
        }
        if !unk.is_empty() {
            obj["unsettled_unknowns"] = json!(unk);
        }
        obj.to_string()
    };
    if content_budget == 0 || encode(&[], 0, &[]).len() > content_budget {
        return Ok(None);
    }
    let pack_with_unknowns = |items: &[Value], omitted: usize| {
        let mut kept: Vec<Value> = Vec::new();
        for item in unknowns.iter().rev() {
            kept.insert(0, item.clone());
            if encode(items, omitted, &kept).len() > content_budget {
                kept.remove(0);
                break;
            }
        }
        encode(items, omitted, &kept)
    };
    let concerns = eja.concerns(anchor)?;
    let full_items: Vec<Value> = concerns
        .iter()
        .map(serde_json::to_value)
        .collect::<serde_json::Result<_>>()?;
    if encode(&full_items, 0, &[]).len() <= content_budget {
        return Ok(Some(user_message(pack_with_unknowns(&full_items, 0))));
    }

    let max_each = (content_budget / concerns.len().max(1)).clamp(48, 2048);
    let mut packed: Vec<Value> = Vec::new();
    for (index, concern) in concerns.iter().enumerate() {
        let rest = concerns.len() - index - 1;
        let trunc = |text: &str| {
            json!({
                "id": concern.id, "latest": concern.latest, "at": concern.at,
                "text": text, "truncated": true
            })
        };
        if concern.text.len() <= max_each {
            packed.push(serde_json::to_value(concern)?);
            if encode(&packed, rest, &[]).len() <= content_budget {
                continue;
            }
            packed.pop();
        }
        packed.push(trunc(""));
        let fits_empty = encode(&packed, rest, &[]).len() <= content_budget;
        packed.pop();
        if !fits_empty {
            break;
        }
        let prefix = fit_utf8_prefix(&concern.text, max_each, |slice| {
            packed.push(trunc(slice));
            let ok = encode(&packed, rest, &[]).len() <= content_budget;
            packed.pop();
            ok
        });
        packed.push(trunc(prefix));
    }
    let mut rendered = pack_with_unknowns(&packed, concerns.len() - packed.len());
    if rendered.len() > content_budget {
        rendered = encode(&packed, 0, &[]);
    }
    Ok(Some(user_message(rendered)))
}

fn render_entry(entry: &Entry, historical: bool) -> eja_core::Result<Value> {
    let fact = match &entry.fact {
        Fact::Said { text } => return Ok(json!({ "role": "assistant", "content": text })),
        Fact::Acted { capability, .. } if historical => {
            json!({ "kind": "acted", "capability": capability })
        }
        Fact::Returned { action, outcome } if historical => {
            json!({ "kind": "returned", "action": action, "outcome": { "status": outcome.status() } })
        }
        _ => return Ok(user_message(serde_json::to_string(entry)?)),
    };
    Ok(user_message(
        json!({ "id": entry.id, "at": entry.at, "fact": fact, "details_omitted": true })
            .to_string(),
    ))
}
