//! Conversation hygiene: token budgeting, compaction, and repair of message
//! histories that were truncated by a crash or a failed model call.

use serde_json::{json, Value};

use crate::config::Config;

#[derive(Debug, Default, Clone)]
pub struct RepairReport {
    pub removed: usize,
    pub inserted: usize,
    pub changed: bool,
}

#[derive(Debug, Default, Clone)]
pub struct CompactReport {
    pub compacted: bool,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub dropped_messages: usize,
    pub boundary: usize,
    pub summary: String,
}

fn message_text(message: &Value) -> String {
    match message.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                Some("text") => part.get("text").and_then(Value::as_str).map(str::to_string),
                Some("image_url") | Some("image") => Some("[图片]".to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

/// Rough token estimate: CJK text is closer to 1.5 chars/token, English 4.
/// We are conservative and use characters / 2.5 plus per-message overhead.
pub fn estimate_tokens(messages: &[Value]) -> u64 {
    let mut total = 0u64;
    for message in messages {
        let text = message_text(message);
        let chars = text.chars().count() as u64;
        total += chars * 2 / 5 + 12;
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            total += calls.len() as u64 * 30;
        }
        if message.get("content").map(|value| value.is_array()).unwrap_or(false) {
            // Image blocks are expensive; count a flat allowance per image.
            if let Some(parts) = message.get("content").and_then(Value::as_array) {
                total += parts
                    .iter()
                    .filter(|part| {
                        matches!(
                            part.get("type").and_then(Value::as_str),
                            Some("image_url") | Some("image")
                        )
                    })
                    .count() as u64
                    * 1200;
            }
        }
    }
    total
}

fn synthetic_tool_result(tool_call_id: &str) -> Value {
    json!({
        "role": "tool",
        "tool_call_id": tool_call_id,
        "content": "[自愈] 该工具调用的结果在进程中断/崩溃时丢失，已自动补为失败结果；请不要假设它执行成功。",
    })
}

fn tool_call_ids(message: &Value) -> Vec<String> {
    message
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .filter_map(|call| call.get("id").and_then(Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Repairs a persisted OpenAI-style history:
/// - removes orphan tool results (no matching assistant tool call);
/// - appends synthetic failed results for tool calls whose result was lost;
/// - drops empty assistant messages and unknown roles;
/// - keeps at most one result per tool call.
/// Replace older tool outputs with one-line summaries while keeping the most
/// recent `keep` tool messages intact. Idempotent: already-aged messages are
/// left untouched, and tool_call_id/role are never changed.
pub fn age_tool_results(messages: &mut [Value], keep: usize) -> usize {
    use std::collections::HashMap;
    let mut meta: HashMap<String, (String, String)> = HashMap::new();
    for message in messages.iter() {
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(calls) = message.get("tool_calls").and_then(Value::as_array) else {
            continue;
        };
        for call in calls {
            let id = call.get("id").and_then(Value::as_str).unwrap_or("");
            if id.is_empty() {
                continue;
            }
            let name = call
                .pointer("/function/name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let args = call
                .pointer("/function/arguments")
                .and_then(Value::as_str)
                .unwrap_or("");
            let command = serde_json::from_str::<Value>(args)
                .ok()
                .and_then(|value| {
                    value
                        .get("command")
                        .or_else(|| value.get("path"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .unwrap_or_default();
            meta.insert(id.to_string(), (name, command));
        }
    }
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| message.get("role").and_then(Value::as_str) == Some("tool"))
        .map(|(index, _)| index)
        .collect();
    let start = tool_indices.len().saturating_sub(keep);
    let mut changed = 0;
    for index in tool_indices.into_iter().take(start) {
        let Some(message) = messages.get_mut(index) else { continue };
        let old = message_text(message);
        if old.starts_with("[已压缩]") {
            continue;
        }
        let id = message
            .get("tool_call_id")
            .and_then(Value::as_str)
            .unwrap_or("");
        let (name, command) = meta.get(id).cloned().unwrap_or_default();
        let first = old
            .lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("")
            .trim();
        let preview: String = first.chars().take(100).collect();
        let label = if command.trim().is_empty() {
            name
        } else {
            format!("{name}: {}", command.trim().chars().take(80).collect::<String>())
        };
        let summary = format!("[已压缩] {label} → {preview}（原文 {} 字符）", old.chars().count());
        message["content"] = Value::String(summary);
        changed += 1;
    }
    changed
}
pub fn repair_messages(messages: &mut Vec<Value>) -> RepairReport {
    let mut report = RepairReport::default();
    let mut out: Vec<Value> = Vec::with_capacity(messages.len());
    let mut pending: Vec<String> = Vec::new();

    let flush_pending = |out: &mut Vec<Value>, pending: &mut Vec<String>, report: &mut RepairReport| {
        for id in pending.drain(..) {
            out.push(synthetic_tool_result(&id));
            report.inserted += 1;
            report.changed = true;
        }
    };

    for message in messages.drain(..) {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        match role.as_str() {
            "assistant" => {
                flush_pending(&mut out, &mut pending, &mut report);
                let ids = tool_call_ids(&message);
                let has_text = !message_text(&message).trim().is_empty();
                if ids.is_empty() && !has_text {
                    report.removed += 1;
                    report.changed = true;
                    continue;
                }
                if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
                    let mut cleaned = Vec::new();
                    for call in calls {
                        let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                        let name = call
                            .get("function")
                            .and_then(|function| function.get("name"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if !id.is_empty() && !name.is_empty() {
                            cleaned.push(call.clone());
                        } else {
                            report.removed += 1;
                            report.changed = true;
                        }
                    }
                    let mut copy = message.clone();
                    if cleaned.is_empty() {
                        copy.as_object_mut()
                            .map(|object| object.remove("tool_calls"));
                    } else {
                        copy["tool_calls"] = Value::Array(cleaned);
                    }
                    pending = tool_call_ids(&copy);
                    out.push(copy);
                } else {
                    out.push(message);
                }
            }
            "tool" => {
                let id = message
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if id.is_empty() || !pending.iter().any(|item| item == &id) {
                    report.removed += 1;
                    report.changed = true;
                    continue;
                }
                pending.retain(|item| item != &id);
                out.push(message);
            }
            "user" | "system" => {
                flush_pending(&mut out, &mut pending, &mut report);
                out.push(message);
            }
            _ => {
                report.removed += 1;
                report.changed = true;
            }
        }
    }
    flush_pending(&mut out, &mut pending, &mut report);
    *messages = out;
    report
}

fn split_units(messages: &[Value]) -> (Vec<Value>, Vec<Vec<Value>>) {
    let mut system = Vec::new();
    let mut units: Vec<Vec<Value>> = Vec::new();
    let mut current: Vec<Value> = Vec::new();
    for message in messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system" && units.is_empty() && current.is_empty() {
            system.push(message.clone());
            continue;
        }
        if role == "user" && !current.is_empty() {
            units.push(std::mem::take(&mut current));
        }
        current.push(message.clone());
    }
    if !current.is_empty() {
        units.push(current);
    }
    (system, units)
}

/// Builds the exact text that would be dropped by compaction, for an LLM
/// summarizer. Returns `None` when the history already fits.
pub fn summary_prompt(messages: &[Value], target_tokens: u64) -> Option<String> {
    if estimate_tokens(messages) <= target_tokens {
        return None;
    }
    let (_, units) = split_units(messages);
    let mut kept_units = 0usize;
    let mut kept_tokens = 0u64;
    for unit in units.iter().rev() {
        let tokens = estimate_tokens(unit);
        if kept_units > 0 && kept_tokens + tokens > target_tokens {
            break;
        }
        kept_tokens += tokens;
        kept_units += 1;
    }
    let keep_from = units.len().saturating_sub(kept_units);
    let dropped = &units[..keep_from];
    let mut lines = Vec::new();
    let mut total = 0usize;
    for unit in dropped {
        for message in unit {
            let role = message.get("role").and_then(Value::as_str).unwrap_or("");
            let text = message_text(message);
            if text.trim().is_empty() {
                continue;
            }
            let clipped: String = text.chars().take(2400).collect();
            total += clipped.chars().count();
            lines.push(format!("{role}: {clipped}"));
            if total > 18_000 {
                break;
            }
        }
        if total > 18_000 {
            break;
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n\n"))
    }
}

/// Manual compaction path: summarize dropped turns with the active model and
/// fall back to the deterministic text when the model is unavailable.
pub async fn summarize_with_model(config: &Config, dropped: &str) -> Result<String, String> {
    let prompt = format!(
        "请把下面这段较早的对话压缩成一份后续对话真正需要的历史摘要。\n\
         要求：\n\
         - 只保留：用户目标、已确认的决策、已经完成的改动、未完成事项、关键文件/路径、失败原因与结论。\n\
         - 不要复述全部细节，不要编造，不要输出与摘要无关的话。\n\
         - 用简体中文，结构化短段落或小标题；控制在 800~1200 字。\n\
         - 如果某类信息不存在，直接省略这一类。\n\n\
         待压缩历史：\n{dropped}"
    );
    let messages = vec![
        json!({
            "role": "system",
            "content": "你是严谨的上下文压缩器，只输出结构化摘要，不回答原对话中的问题。"
        }),
        json!({ "role": "user", "content": prompt }),
    ];
    let output = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let sink = output.clone();
    let tools = json!([]);
    let call = crate::llm::stream_chat(config, &messages, &tools, move |delta| {
        sink.lock().unwrap().push_str(delta);
    });
    match tokio::time::timeout(std::time::Duration::from_secs(30), call).await {
        Ok(Ok(_)) => {
            let text = output.lock().unwrap().trim().to_string();
            if text.is_empty() {
                Err("摘要模型返回空内容".into())
            } else {
                let clipped: String = text.chars().take(8000).collect();
                Ok(clipped)
            }
        }
        Ok(Err(error)) => Err(error),
        Err(_) => Err("摘要模型调用超时（30s）".into()),
    }
}

fn recent_user_message_start(messages: &[Value], count: usize) -> usize {
    let mut seen = 0usize;
    for (index, message) in messages.iter().enumerate().rev() {
        if message.get("role").and_then(Value::as_str) == Some("user") {
            seen += 1;
            if seen >= count {
                return index;
            }
        }
    }
    0
}
pub fn compact_messages_with_summary(
    messages: &mut Vec<Value>,
    target_tokens: u64,
    summary: &str,
) -> CompactReport {
    let before = estimate_tokens(messages);
    if before <= target_tokens || summary.trim().is_empty() {
        return CompactReport {
            before_tokens: before,
            after_tokens: before,
            ..Default::default()
        };
    }
    let (system, units) = split_units(messages);
    let mut kept_units: Vec<Vec<Value>> = Vec::new();
    let mut kept_tokens = 0u64;
    for unit in units.iter().rev() {
        let tokens = estimate_tokens(unit);
        if !kept_units.is_empty() && kept_tokens + tokens > target_tokens {
            break;
        }
        kept_tokens += tokens;
        kept_units.push(unit.clone());
    }
    kept_units.reverse();
    let mut keep_from = units.len().saturating_sub(kept_units.len());
    let protected = recent_user_message_start(messages, 3);
    let mut unit_start = 0usize;
    let mut protected_unit = units.len();
    for (index, unit) in units.iter().enumerate() {
        if protected < unit_start + unit.len() {
            protected_unit = index;
            break;
        }
        unit_start += unit.len();
    }
    if keep_from > protected_unit {
        keep_from = protected_unit;
    }
    let dropped = &units[..keep_from];
    let mut out = system;
    let mut summary_text_out = String::new();
    if !dropped.is_empty() {
        summary_text_out = summary.to_string();
        out.push(json!({
            "role": "system",
            "content": format!("历史摘要（上下文自动压缩，较早内容）：\n{summary}"),
        }));
    }
    for unit in units[keep_from..].iter() {
        out.extend(unit.iter().cloned());
    }
    let after = estimate_tokens(&out);
    let dropped_count = dropped.iter().map(Vec::len).sum();
    *messages = out;
    CompactReport {
        compacted: true,
        before_tokens: before,
        after_tokens: after,
        dropped_messages: dropped_count,
        boundary: dropped_count,
        summary: summary_text_out,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repairs_lost_tool_result_and_orphan() {
        let mut messages = vec![
            json!({"role":"user","content":"hi"}),
            json!({"role":"assistant","content":"","tool_calls":[
                {"id":"call_1","type":"function","function":{"name":"shell","arguments":"{}"}}
            ]}),
            json!({"role":"tool","tool_call_id":"call_orphan","content":"x"}),
            json!({"role":"user","content":"again"}),
        ];
        let report = repair_messages(&mut messages);
        assert!(report.changed);
        assert_eq!(report.inserted, 1);
        assert_eq!(report.removed, 1);
        assert!(messages.iter().any(|message| {
            message.get("role").and_then(Value::as_str) == Some("tool")
                && message.get("tool_call_id").and_then(Value::as_str) == Some("call_1")
                && message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .contains("自愈")
        }));
        assert!(!messages.iter().any(|message| {
            message.get("tool_call_id").and_then(Value::as_str) == Some("call_orphan")
        }));
    }

    #[test]
    fn compaction_keeps_tool_groups_and_reduces_tokens() {
        let mut messages = Vec::new();
        for index in 0..40 {
            messages.push(json!({"role":"user","content":format!("问题 {index} {}", "a".repeat(200))}));
            messages.push(json!({"role":"assistant","content":"","tool_calls":[
                {"id":format!("c{index}"),"type":"function","function":{"name":"shell","arguments":"{}"}}
            ]}));
            messages.push(json!({"role":"tool","tool_call_id":format!("c{index}"),"content":"b".repeat(400)}));
            messages.push(json!({"role":"assistant","content":"回答"}));
        }
        let before = estimate_tokens(&messages);
        let report = compact_messages_with_summary(&mut messages, before / 2, "固定测试摘要，保留用户目标与结论。");
        assert!(report.compacted);
        assert!(estimate_tokens(&messages) < before);
        for index in 0..40 {
            let id = format!("c{index}");
            let has_call = messages.iter().any(|message| {
                message
                    .get("tool_calls")
                    .and_then(Value::as_array)
                    .map(|calls| calls.iter().any(|call| call["id"] == id))
                    .unwrap_or(false)
            });
            let has_result = messages.iter().any(|message| {
                message.get("tool_call_id").and_then(Value::as_str) == Some(id.as_str())
            });
            assert_eq!(has_call, has_result, "tool group {index} split");
        }
    }

    #[test]
    fn ages_old_tool_results_without_breaking_groups() {
        let mut messages = Vec::new();
        for i in 0..20 {
            messages.push(json!({
                "role":"assistant","content":"",
                "tool_calls":[{"id":format!("call{i}"),"type":"function","function":{"name":"shell","arguments":format!("{{\"command\":\"echo {i}\"}}")}}]
            }));
            messages.push(json!({
                "role":"tool","tool_call_id":format!("call{i}"),
                "content": format!("result-{i} {}", "x".repeat(400))
            }));
        }
        let before = estimate_tokens(&messages);
        let changed = age_tool_results(&mut messages, 6);
        assert_eq!(changed, 14);
        assert!(messages.iter().filter(|m| m["role"] == "tool").take(14).all(|m| m["content"].as_str().unwrap().starts_with("[已压缩]")));
        assert!(messages.iter().filter(|m| m["role"] == "tool").skip(14).all(|m| !m["content"].as_str().unwrap().starts_with("[已压缩]")));
        assert_eq!(age_tool_results(&mut messages, 6), 0);
        let repair = repair_messages(&mut messages);
        assert!(!repair.changed, "{repair:?}");
        let after = estimate_tokens(&messages);
        eprintln!("age before={before} after={after}");
        assert!(after < before, "before={before} after={after}");
    }}
