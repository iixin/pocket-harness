use std::sync::Arc;
use std::time::Duration;
use std::{fs, path::Path};

use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::session::{Hub, Session};

fn ssh_for(hub: &Arc<Hub>, args: &Value) -> Option<Arc<crate::ssh::SshManager>> {
    let selector = args
        .get("machine")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(pool) = hub.machine_pool() {
        if selector.is_some() {
            return pool.resolve(selector).map(|(_, manager)| manager);
        }
        if let Some((_, manager)) = pool.resolve(None) {
            return Some(manager);
        }
    }
    if selector.is_some() {
        return None;
    }
    None
}

pub fn system_prompt(workspace: &str) -> String {
    format!(
        r#"你是 Nearby Agent，工作区是 {workspace}。

规则：
- 用中文回答，简短、具体，适合手机阅读；不要写大段前言。
- 先用 fs_list 查看目录、fs_read 读文件，再用 shell 运行命令或构建。
- 修改文件必须用 fs_write 提交完整内容；路径相对于工作区，不要写绝对路径。
- 工具会直接执行（完全信任模式），它们真实修改工作区；不要假装已经执行。
- 如果工作区是空的，就直说，不要编造文件、构建输出或测试结果。
- 如果配置了 SSH，远程操作使用 ssh_exec / ssh_read_file / ssh_write_file / ssh_job_*。
- 远程机器可能是不同操作系统，命令语法不同；当前机器信息见下方运行环境。
- 只有确实存在两个以上方案时才调用 ask_user；最后用不超过三行给出结论。
"#
    )
}
pub fn tools(ssh_enabled: bool, output_chars: u64) -> Value {
    let mut list = real_tools(output_chars);
    if ssh_enabled {
        if let Some(array) = list.as_array_mut() {
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_exec",
                    "description": "在配置的远程主机上执行一条 shell 命令，返回 stdout/stderr 与退出码；直接执行。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "要执行的 shell 命令" },
                            "timeout_ms": { "type": "integer", "description": "超时毫秒，默认 60000，最大 300000" },
                            "machine": { "type": "string", "description": "机器名或 id；省略用当前机器" }
                        },
                        "required": ["command"]
                    }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_read_file",
                    "description": "读取远程主机上的一个文本文件（最大 512 KiB）；直接执行。",
                    "parameters": {
                        "type": "object",
                        "properties": { "path": { "type": "string", "description": "远程绝对或相对路径" }, "machine": { "type": "string", "description": "机器名或 id；省略用当前机器" } },
                        "required": ["path"]
                    }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_write_file",
                    "description": "用给定内容覆盖远程主机上的文件（最大 512 KiB）；直接执行。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string", "description": "远程绝对或相对路径" },
                            "content": { "type": "string", "description": "完整的新文件内容" },
                            "machine": { "type": "string", "description": "机器名或 id；省略用当前机器" }
                        },
                        "required": ["path", "content"]
                    }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_job_start",
                    "description": "在远程主机后台启动一条长命令（构建/测试/下载），立即返回 jobId；直接执行。用 ssh_job_status 轮询输出。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string", "description": "要执行的长命令" },
                            "timeout_ms": { "type": "integer", "description": "job 总超时毫秒，默认 600000，最大 3600000" },
                            "machine": { "type": "string", "description": "机器名或 id；省略用当前机器" }
                        },
                        "required": ["command"]
                    }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_job_status",
                    "description": "查询远程 job 的状态与输出尾部；可等待最多 25 秒。",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "jobId": { "type": "string" },
                            "wait_ms": { "type": "integer", "description": "最多等待毫秒，默认 0，最大 25000" },
                            "machine": { "type": "string", "description": "机器名或 id；省略用当前机器" }
                        },
                        "required": ["jobId"]
                    }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_job_cancel",
                    "description": "取消一个正在运行的远程 job。",
                    "parameters": {
                        "type": "object",
                        "properties": { "jobId": { "type": "string" }, "machine": { "type": "string", "description": "机器名或 id；省略用当前机器" } },
                        "required": ["jobId"]
                    }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_machines",
                    "description": "列出所有已配置的 SSH 机器、按顺序的地址、当前选中机器与连通性。",
                    "parameters": { "type": "object", "properties": {} }
                }
            }));
            array.push(json!({
                "type": "function",
                "function": {
                    "name": "ssh_use",
                    "description": "切换当前 SSH 机器；后续 ssh_* 不传 machine 时使用它。",
                    "parameters": {
                        "type": "object",
                        "properties": { "machine": { "type": "string", "description": "机器名或 id" } },
                        "required": ["machine"]
                    }
                }
            }));
        }
    }
    if let Some(array) = list.as_array_mut() {
        array.push(json!({
            "type": "function",
            "function": {
                "name": "device_state",
                "description": "查看手机设备能力状态：Shizuku 是否运行/已授权、无障碍服务是否连接。",
                "parameters": { "type": "object", "properties": {} }
            }
        }));
        array.push(json!({
            "type": "function",
            "function": {
                "name": "shizuku_exec",
                "description": "通过 Shizuku 以 shell 身份执行命令（am/pm/settings/input 等系统操作）。需要 Shizuku 运行且已授权；返回 JSON（code/stdout/stderr）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "要执行的 shell 命令" },
                        "timeout_ms": { "type": "integer", "description": "超时毫秒，默认 60000，最大 300000" }
                    },
                    "required": ["command"]
                }
            }
        }));
        array.push(json!({
            "type": "function",
            "function": {
                "name": "ui_dump",
                "description": "用无障碍服务读取当前界面的控件树（文本、id、可点击、可编辑、坐标），返回 JSON。",
                "parameters": { "type": "object", "properties": {} }
            }
        }));
        array.push(json!({
            "type": "function",
            "function": {
                "name": "ui_click",
                "description": "在当前界面按文本或 view id 点击控件；text/id 至少给一个，index 用于多个匹配。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "控件文本或描述（包含匹配）" },
                        "id": { "type": "string", "description": "view id 后缀，例如 button_ok" },
                        "index": { "type": "integer", "description": "第几个匹配，默认 0" }
                    }
                }
            }
        }));
        array.push(json!({
            "type": "function",
            "function": {
                "name": "ui_type",
                "description": "向当前焦点输入框写入文本；没有焦点时找第一个可编辑控件。",
                "parameters": {
                    "type": "object",
                    "properties": { "text": { "type": "string" } },
                    "required": ["text"]
                }
            }
        }));
        array.push(json!({
            "type": "function",
            "function": {
                "name": "ui_key",
                "description": "触发系统导航：back / home / recents / notifications。",
                "parameters": {
                    "type": "object",
                    "properties": { "key": { "type": "string" } },
                    "required": ["key"]
                }
            }
        }));
    }
    list
}

fn command_summary(command: &str) -> String {
    let cleaned: String = command
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut summary: String = normalized.chars().take(72).collect();
    if normalized.chars().count() > 72 {
        summary.push('…');
    }
    summary
}
fn announce_tool(session: &Arc<Session>, call_id: &str, name: &str, title: &str, args: &Value) {
    session.publish(
        "tool/call",
        json!({ "callId": call_id, "name": name, "title": title, "input": args }),
    );
}

fn is_read_only_tool(name: &str) -> bool {
    matches!(
        name,
        "ask_user"
            | "fs_list"
            | "fs_read"
            | "device_state"
            | "ui_dump"
            | "read_snapshot"
            | "ssh_read_file"
            | "ssh_job_status"
            | "task_status"
            | "schedule_list"
            | "plan_list"
            | "memory_list"
            | "memory_search"
            | "session_doctor"
            | "session_list"
            | "session_digest"
            | "session_read_messages"
            | "session_scan"
            | "session_restore_latest"
            | "session_rewrite_messages"
            | "context_compact"
    )
}

#[derive(Debug)]
enum Approval {
    Allow,
    Ask(String),
    Deny(String),
}

fn command_segments(command: &str) -> Vec<String> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in command.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            current.push(ch);
            escaped = true;
            continue;
        }
        if let Some(active) = quote {
            current.push(ch);
            if ch == active {
                quote = None;
            }
            continue;
        }
        if ch == '\'' || ch == '"' {
            current.push(ch);
            quote = Some(ch);
            continue;
        }
        if matches!(ch, '|' | ';' | '&' | '\n') {
            if !current.trim().is_empty() {
                segments.push(current.trim().to_string());
            }
            current.clear();
            continue;
        }
        current.push(ch);
    }
    if !current.trim().is_empty() {
        segments.push(current.trim().to_string());
    }
    segments
}
fn approval_decision(mode: &str, tool: &str, args: &Value) -> Approval {
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let mode = mode.trim().to_lowercase();
    let compact = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut ask: Option<String> = None;
    let mut deny: Option<String> = None;

    for segment in command_segments(&command) {
        let segment = segment.trim();
        if segment.is_empty() {
            continue;
        }
        let tokens: Vec<&str> = segment.split_whitespace().collect();
        let mut index = 0;
        while index < tokens.len() && matches!(tokens[index], "sudo" | "doas" | "command") {
            index += 1;
        }
        let first = tokens.get(index).copied().unwrap_or("");
        let second = tokens.get(index + 1).copied().unwrap_or("");
        let third = tokens.get(index + 2).copied().unwrap_or("");
        let two = format!("{first} {second}");

        // Destructive operations: never allowed.
        if first == "rm"
            && tokens[index + 1..]
                .iter()
                .any(|flag| matches!(*flag, "-rf" | "-fr" | "-r" | "--recursive"))
            && tokens[index + 1..]
                .iter()
                .any(|arg| matches!(*arg, "/" | "/*" | "--no-preserve-root"))
        {
            deny = Some("命中禁止命令（根目录删除）".into());
            break;
        }
        if first == "dd" && segment.contains("of=/dev/block")
            || first == "mkfs"
            || first == "format"
            || first == "diskpart"
        {
            deny = Some("命中禁止命令（块设备写入/格式化）".into());
            break;
        }
        if two == "pm uninstall" && third.starts_with("com.android") {
            deny = Some("命中禁止命令（卸载系统包）".into());
            break;
        }

        let asks = matches!(
            two.as_str(),
            "pm uninstall" | "pm disable" | "pm install" | "settings put" | "am force-stop"
        ) || (first == "su" && second == "-c");
        if asks {
            ask = Some(format!("需要确认的命令：{compact}"));
            continue;
        }

        // /system and /data outside /data/local are protected when the segment
        // writes to them, including shell redirection.
        let write_action = matches!(
            first,
            "rm" | "cp" | "mv" | "chmod" | "chown" | "dd" | "mkdir" | "rmdir" | "ln"
                | "touch" | "tee" | "install" | "mount" | "umount"
        ) || (first == "sed" && segment.contains(" -i"));
        let has_protected_path = segment.contains("/system")
            || (segment.contains("/data") && !segment.contains("/data/local"));
        if has_protected_path && (write_action || segment.contains('>')) {
            ask = Some(format!("需要确认的命令：{compact}"));
        }
    }

    if let Some(reason) = deny {
        return Approval::Deny(reason);
    }
    if mode == "trusted" {
        return Approval::Allow;
    }
    let write_tool = matches!(
        tool,
        "fs_write" | "ssh_write_file" | "shell" | "shizuku_exec" | "pm_install"
    );
    if mode == "strict" && write_tool {
        return Approval::Ask("strict 模式：写操作需要确认".into());
    }
    if let Some(reason) = ask {
        return Approval::Ask(reason);
    }
    if path.starts_with("/system") || (path.starts_with("/data") && !path.starts_with("/data/local")) {
        return Approval::Ask(format!("需要确认的路径：{path}"));
    }
    Approval::Allow
}
async fn approval_gate(
    session: &Arc<Session>,
    mode: &str,
    tool: &str,
    args: &Value,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let reason = match approval_decision(mode, tool, args) {
        Approval::Allow => return Ok(()),
        Approval::Deny(reason) => return Err(format!("安全策略拒绝执行：{reason}")),
        Approval::Ask(reason) => reason,
    };
    if !session.has_subscribers() {
        return Err("需要确认但当前没有确认通道，请用 approval_mode=trusted 临时放行".into());
    }
    let id = format!("approval_{}", uuid::Uuid::new_v4().simple());
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let receiver = session.register_approval(&id);
    session.publish(
        "host/approval",
        json!({
            "approvalId": id,
            "tool": tool,
            "command": command,
            "reason": reason,
            "timeoutSecs": 60,
        }),
    );
    let outcome = tokio::select! {
        _ = cancel.cancelled() => {
            session.clear_approval(&id);
            return Err("已取消，未执行".into());
        }
        result = tokio::time::timeout(std::time::Duration::from_secs(60), receiver) => result,
    };
    let approved = matches!(outcome, Ok(Ok(true)));
    session.publish(
        "approval/resolved",
        json!({ "approvalId": id, "approved": approved }),
    );
    match outcome {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err("用户拒绝执行".into()),
        Ok(Err(_)) => Err("审批通道已关闭，未执行".into()),
        Err(_) => {
            session.clear_approval(&id);
            Err("审批超时（60s），视为拒绝执行".into())
        }
    }
}
const HISTORY_PAGE_MAX: usize = 50;
const HISTORY_ITEM_CHARS: usize = 4_000;

fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        return Some((width, height));
    }
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut index = 2;
        while index + 9 < bytes.len() {
            if bytes[index] != 0xFF {
                index += 1;
                continue;
            }
            let marker = bytes[index + 1];
            let length = u16::from_be_bytes([bytes[index + 2], bytes[index + 3]]) as usize;
            if matches!(marker, 0xC0..=0xC3) && index + 9 <= bytes.len() {
                let height = u16::from_be_bytes([bytes[index + 5], bytes[index + 6]]) as u32;
                let width = u16::from_be_bytes([bytes[index + 7], bytes[index + 8]]) as u32;
                return Some((width, height));
            }
            index += 2 + length.max(2);
        }
    }
    None
}

fn image_placeholder(data_url: &str, message_idx: usize) -> String {
    let mime = data_url
        .strip_prefix("data:")
        .and_then(|rest| rest.split(';').next())
        .unwrap_or("image");
    let payload = data_url.split_once("base64,").map(|(_, value)| value).unwrap_or("");
    let bytes = payload.len().saturating_mul(3) / 4;
    let mut dimensions = None;
    if !payload.is_empty() {
        use base64::Engine as _;
        let usable = (payload.len().min(4096) / 4) * 4;
        if usable > 0 {
            if let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(&payload[..usable]) {
                dimensions = image_dimensions(&decoded);
            }
        }
    }
    let size = dimensions
        .map(|(width, height)| format!("{width}x{height}"))
        .unwrap_or_else(|| "尺寸未知".to_string());
    format!(
        "[图片已省略: type={mime}, 尺寸={size}, 大小≈{bytes} bytes, 消息 idx={message_idx}；需要看图请调用图片/快照工具]"
    )
}

fn sanitize_history_text(text: &str, message_idx: usize) -> String {
    let mut output = String::with_capacity(text.len().min(8_000));
    let mut rest = text;
    while let Some(start) = rest.find("data:image/") {
        output.push_str(&rest[..start]);
        let tail = &rest[start..];
        let end = tail
            .find(char::is_whitespace)
            .or_else(|| tail.find('"'))
            .or_else(|| tail.find('}'))
            .unwrap_or(tail.len());
        output.push_str(&image_placeholder(&tail[..end], message_idx));
        rest = &tail[end..];
    }
    output.push_str(rest);
    output
}

fn sanitize_history_part(part: &Value, message_idx: usize) -> Value {
    match part.get("type").and_then(Value::as_str) {
        Some("image_url") => {
            let url = part
                .get("image_url")
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str)
                .or_else(|| part.get("image_url").and_then(Value::as_str))
                .unwrap_or("");
            json!({ "type": "text", "text": image_placeholder(url, message_idx) })
        }
        Some("image") => {
            let url = part
                .get("image")
                .and_then(|value| value.get("url"))
                .and_then(Value::as_str)
                .or_else(|| part.get("image").and_then(Value::as_str))
                .unwrap_or("");
            json!({ "type": "text", "text": image_placeholder(url, message_idx) })
        }
        _ => {
            let mut clean = part.clone();
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                clean["text"] = Value::String(sanitize_history_text(text, message_idx));
            }
            clean
        }
    }
}

fn sanitize_history_message(message: &Value, message_idx: usize) -> Value {
    let mut clean = message.clone();
    match message.get("content") {
        Some(Value::String(text)) => {
            let text = sanitize_history_text(text, message_idx);
            let capped: String = text.chars().take(HISTORY_ITEM_CHARS).collect();
            clean["content"] = Value::String(if capped.len() < text.len() {
                format!("{capped}…[单条消息已截断]")
            } else {
                text
            });
        }
        Some(Value::Array(parts)) => {
            let sanitized: Vec<Value> = parts
                .iter()
                .map(|part| sanitize_history_part(part, message_idx))
                .collect();
            clean["content"] = Value::Array(sanitized);
        }
        _ => {}
    }
    clean
}

fn bounded_history_messages(
    messages: &[Value],
    start: usize,
    end: usize,
    budget: usize,
) -> (Vec<Value>, usize, usize) {
    let mut output = Vec::new();
    let mut used = 0usize;
    for message_idx in start..end {
        let mut clean = sanitize_history_message(&messages[message_idx], message_idx);
        clean["index"] = json!(message_idx);
        let size = serde_json::to_string(&clean).map(|text| text.len()).unwrap_or(0);
        if used + size > budget {
            if output.is_empty() {
                output.push(json!({
                    "index": message_idx,
                    "role": clean.get("role").cloned().unwrap_or(Value::Null),
                    "content": "[单条历史消息超出输出预算，已省略；请缩小 offset/end 或分页读取]",
                }));
                used += 120;
            }
            break;
        }
        used += size + 1;
        output.push(clean);
    }
    (output, used, budget.saturating_sub(used))
}
pub async fn execute_tool(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
    call: &Value,
    cancel: &CancellationToken,
) -> String {
    let call_id = call["id"].as_str().unwrap_or("call_unknown").to_string();
    let name = call["function"]["name"].as_str().unwrap_or("").to_string();
    let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
    let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
    if let Some(message) = session.guard_replay(&name, &args) {
        session.publish(
            "tool/replay_blocked",
            json!({ "tool": name, "message": message }),
        );
        return message;
    }
    if let Err(message) = approval_gate(session, &hub.config.approval_mode, &name, &args, cancel).await {
        return message;
    }
    let safe_mode = session.kind() == "repair";
    if safe_mode && !is_read_only_tool(&name) {
        let message = format!(
            "修复模式：工具 {name} 会修改数据/设备，已被禁用。请用只读工具诊断，或让用户关闭修复模式。"
        );
        session.publish(
            "tool/result",
            json!({
                "callId": call_id,
                "name": name,
                "ok": false,
                "output": &message,
            }),
        );
        return message;
    }

    let task_id = session.task_id();
    if !task_id.is_empty() {
        if let Some(task) = hub.store.task(&task_id) {
            if task.max_steps > 0 && !hub.store.consume_step(&task_id, task.max_steps) {
                let message = format!("已达到工具调用预算（{} 次），任务停止。", task.max_steps);
                session.publish(
                    "tool/result",
                    json!({
                        "callId": call_id,
                        "ok": false,
                        "output": &message,
                        "view": { "kind": "terminal", "wrap": true },
                    }),
                );
                session.finish_task("budget");
                session.cancel();
                return message;
            }
        }
    }

    if session.max_steps() > 0 && !session.consume_step() {
        let message = format!("已达到工具调用预算（{} 次），任务停止。", session.max_steps());
        session.publish(
            "tool/result",
            json!({
                "callId": call_id,
                "ok": false,
                "output": &message,
                "view": { "kind": "terminal", "wrap": true },
            }),
        );
        session.cancel();
        return message;
    }

    if name == "read_snapshot" {
        return read_snapshot(hub, &args);
    }

    if name == "session_read_messages" {
        let target = match args.get("sessionId").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => match hub.require(id) {
                Ok(target) => target,
                Err(_) => return format!("没有会话 {id}。"),
            },
            _ => session.clone(),
        };
        let messages = target.messages();
        let total = messages.len();
        let start = args
            .get("offset")
            .and_then(Value::as_u64)
            .or_else(|| args.get("start").and_then(Value::as_u64))
            .unwrap_or(0) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(HISTORY_PAGE_MAX as u64)
            .clamp(1, HISTORY_PAGE_MAX as u64) as usize;
        let requested_end = args
            .get("end")
            .and_then(Value::as_u64)
            .map(|value| value as usize)
            .unwrap_or_else(|| start + limit);
        let start = start.min(total);
        let end = requested_end.min(start + limit).min(total).max(start);
        let budget = hub.config.tool_output_chars.max(2_000) as usize;
        let (view, used, remaining) = bounded_history_messages(
            &messages,
            start,
            end,
            budget.saturating_sub(512),
        );
        let next_offset = start + view.len();
        let dropped = end.saturating_sub(next_offset);
        let truncated = dropped > 0;
        let note = if truncated {
            format!("已截断 {dropped} 条；剩余可用 offset={next_offset}")
        } else {
            String::new()
        };
        return serde_json::to_string(&json!({
            "sessionId": target.id,
            "title": target.summary().title,
            "total": total,
            "start": start,
            "end": end,
            "limit": limit,
            "budgetChars": budget,
            "usedChars": used,
            "remainingChars": remaining,
            "truncated": truncated,
            "dropped": dropped,
            "nextOffset": next_offset,
            "note": note,
            "messages": view,
        }))
        .unwrap_or_else(|_| "{}".into());
    }
    if name == "session_scan" {
        let repair = args.get("repair").and_then(Value::as_bool).unwrap_or(false);
        let mut scanned = 0usize;
        let mut issues = 0usize;
        let mut repaired = 0usize;
        let mut rows = Vec::new();
        for summary in hub.list_active() {
            let Some(target) = hub.get(&summary.id) else { continue };
            scanned += 1;
            let mut messages = target.messages();
            let report = crate::context::repair_messages(&mut messages);
            if !report.changed {
                continue;
            }
            issues += 1;
            let mut backup = None;
            let mut write_error = None;
            if repair {
                match crate::server::backup_session(hub, &target, "scan") {
                    Ok(name) => {
                        target.replace_messages(&messages);
                        if crate::server::validate_session_history(&target) {
                            repaired += 1;
                            backup = Some(name);
                        } else {
                            let _ = crate::server::restore_latest_backup(hub, &target);
                            crate::server::publish_rollback(&target, "批量修复校验未通过");
                            write_error = Some("校验未通过，已自动回滚".to_string());
                        }
                    }
                    Err(error) => write_error = Some(error.message),
                }
            }
            rows.push(json!({
                "sessionId": target.id,
                "title": summary.title,
                "changed": report.changed,
                "inserted": report.inserted,
                "removed": report.removed,
                "messages": messages.len(),
                "repaired": repair && write_error.is_none(),
                "backup": backup,
                "error": write_error,
            }));
        }
        return serde_json::to_string(&json!({
            "scanned": scanned,
            "issueSessions": issues,
            "repaired": repaired,
            "sessions": rows,
        }))
        .unwrap_or_else(|_| "{}".into());
    }

    if name == "session_list" {
        let include_archived = args
            .get("includeArchived")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sessions: Vec<Value> = (if include_archived {
            hub.list()
        } else {
            hub.list_active()
        })
            .into_iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "title": session.title,
                    "kind": session.kind,
                    "archived": session.archived,
                    "running": session.running,
                    "lastText": session.last_text.chars().take(160).collect::<String>(),
                })
            })
            .collect();
        return serde_json::to_string(&json!({ "sessions": sessions }))
            .unwrap_or_else(|_| "{}".into());
    }

    if name == "session_rewrite_messages" {
        let target = match args.get("sessionId").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => match hub.require(id) {
                Ok(target) => target,
                Err(_) => return format!("没有会话 {id}。"),
            },
            _ => session.clone(),
        };
        let Some(messages) = args.get("messages").and_then(Value::as_array) else {
            return "session_rewrite_messages 需要 messages 数组。".to_string();
        };
        if messages.iter().any(|message| {
            !message.is_object()
                || !matches!(
                    message.get("role").and_then(Value::as_str),
                    Some("system" | "user" | "assistant" | "tool")
                )
        }) {
            return "messages 必须是带合法 role 的对象数组。".to_string();
        }
        return match crate::server::backup_session(hub, &target, "rewrite") {
            Ok(backup) => {
                target.replace_messages(messages);
                if !crate::server::validate_session_history(&target) {
                    let _ = crate::server::restore_latest_backup(hub, &target);
                    crate::server::publish_rollback(&target, "重写后校验未通过");
                    return "重写后校验未通过，已自动回滚到重写前备份。".to_string();
                }
                format!(
                    "已重写会话 {} 的聊天记录（{} 条消息），备份：{backup}。",
                    target.id,
                    messages.len()
                )
            }
            Err(error) => format!("重写前备份失败，已中止：{}", error.message),
        }
    } else if name == "session_restore_latest" {
        let target = match args.get("sessionId").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => match hub.require(id) {
                Ok(target) => target,
                Err(_) => return format!("没有会话 {id}。"),
            },
            _ => session.clone(),
        };
        return match crate::server::restore_latest_backup(hub, &target) {
            Ok(value) => format!(
                "已从最近备份恢复会话 {} 的消息（{} 条），仍处于修复模式。建议先自检，再让用户决定是否退出修复模式。",
                target.id,
                value.get("messages").and_then(Value::as_u64).unwrap_or(0)
            ),
            Err(error) => format!("恢复失败：{}", error.message),
        };
    } else if name == "session_doctor" {
        let target = match args.get("sessionId").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => match hub.require(id) {
                Ok(target) => target,
                Err(_) => return format!("没有会话 {id}。"),
            },
            _ => session.clone(),
        };
        let repair = args.get("repair").and_then(Value::as_bool).unwrap_or(true);
        if repair {
            if let Err(error) = crate::server::backup_session(hub, &target, "doctor") {
                return format!("修复前备份失败，已中止：{}", error.message);
            }
        }
        let result = target.doctor(repair);
        if repair && !crate::server::validate_session_history(&target) {
            let _ = crate::server::restore_latest_backup(hub, &target);
            crate::server::publish_rollback(&target, "doctor 校验未通过");
            return "本次修复未生效，已自动回滚。".to_string();
        }
        return serde_json::to_string(&result)
            .unwrap_or_else(|error| format!("诊断失败：{error}"));
    }

    if name == "session_digest" {
        if !hub.is_current_main(&session.id) {
            return "只有当前主会话可以读取其它会话摘要。".to_string();
        }
        let target_id = args.get("sessionId").and_then(Value::as_str).unwrap_or("");
        let target = match hub.require(target_id) {
            Ok(target) => target,
            Err(_) => return format!("没有会话 {target_id}。"),
        };
        let budget = hub.config.tool_output_chars.max(2_000) as usize;
        let mut opts = crate::server::DigestOptions::default();
        opts.offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .map(|value| value as usize);
        opts.limit = args
            .get("limit")
            .or_else(|| args.get("tail"))
            .and_then(Value::as_u64)
            .unwrap_or(crate::server::DIGEST_SEGMENT_DEFAULT as u64)
            as usize;
        opts.recent = args
            .get("recent")
            .and_then(Value::as_u64)
            .unwrap_or(crate::server::DIGEST_RECENT_DEFAULT as u64) as usize;
        opts.recent_chars = args
            .get("recentChars")
            .and_then(Value::as_u64)
            .unwrap_or(crate::server::DIGEST_RECENT_CHARS_DEFAULT as u64) as usize;
        // The configured tool-output budget is a real ceiling here instead of
        // being applied only to terminal/history results.
        opts.max_chars = budget.min(crate::server::DIGEST_MAX_CHARS);
        let value = crate::server::session_digest_value(hub, &target, &opts);
        return serde_json::to_string(&value).unwrap_or_else(|_| "{}".into());
    }
    if name == "context_compact" {
        if let Err(error) = crate::server::backup_session(hub, session, "compact") {
            return format!("压缩前备份失败，已中止：{}", error.message);
        }
        let target = hub.config.context_window.saturating_mul(55) / 100;
        let Some(prompt) = session.compaction_prompt(target) else {
            return "当前上下文已经足够精简，无需压缩。".to_string();
        };
        session.publish(
            "context/summarizing",
            json!({ "active": true, "message": "正在总结历史…" }),
        );
        let summary = match crate::context::summarize_with_model(&hub.config, &prompt).await {
            Ok(summary) => summary,
            Err(error) => {
                session.publish(
                    "context/summarizing",
                    json!({ "active": false, "error": &error }),
                );
                return format!("摘要失败：{error}，历史未改动。");
            }
        };
        session.publish("context/summarizing", json!({ "active": false }));
        let report = session.compact_now_with(target, summary, &hub.config.model);
        if report.compacted {
            session.publish(
                "context/compacted",
                json!({
                    "before": report.before_tokens,
                    "after": report.after_tokens,
                    "boundarySeq": report.boundary,
                    "droppedCount": report.dropped_messages,
                    "summaryText": report.summary,
                    "forced": true,
                    "source": "model",
                    "model": hub.config.model,
                }),
            );
            return format!(
                "已压缩上下文：{} → {} tokens，丢弃 {} 条。",
                report.before_tokens, report.after_tokens, report.dropped_messages
            );
        }
        return "当前上下文已经足够精简，无需压缩。".to_string();
    }

    if name == "plan_list" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以读取全局计划。".to_string();
        }
        let section = args.get("section").and_then(Value::as_str).unwrap_or("");
        let keyword = args
            .get("keyword")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let plans: Vec<Value> = hub
            .store
            .plans()
            .into_iter()
            .filter(|plan| section.is_empty() || plan.section == section)
            .filter(|plan| {
                keyword.is_empty()
                    || plan.text.to_lowercase().contains(&keyword)
                    || plan.note.to_lowercase().contains(&keyword)
            })
            .map(|plan| {
                json!({
                    "id": plan.id,
                    "section": plan.section,
                    "text": plan.text,
                    "note": plan.note,
                    "invalidatedReason": plan.invalidated_reason,
                    "sourceSession": plan.source_session,
                    "createdAt": plan.created_at,
                    "updatedAt": plan.updated_at,
                })
            })
            .collect();
        return serde_json::to_string(&json!({
            "count": plans.len(),
            "plans": plans,
        }))
        .unwrap_or_else(|_| "{\"plans\":[]}".into());
    }

    if name == "plan_bulk_section" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以维护全局计划。".to_string();
        }
        let section = match args.get("section").and_then(Value::as_str).unwrap_or("") {
            "planned" => "planned",
            "doing" => "doing",
            "done" => "done",
            "archived" => "archived",
            _ => return "plan_bulk_section 的 section 必须是 planned/doing/done/archived。".into(),
        };
        let mut ids: Vec<String> = args
            .get("ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if ids.is_empty() {
            if let Some(from) = args.get("fromSection").and_then(Value::as_str) {
                ids = hub
                    .store
                    .plans()
                    .into_iter()
                    .filter(|plan| plan.section == from)
                    .map(|plan| plan.id)
                    .collect();
            }
        }
        if ids.is_empty() {
            return "plan_bulk_section 需要 ids，或 fromSection 选中一个分区。".into();
        }
        let mut updated = Vec::new();
        let mut missing = Vec::new();
        for id in ids {
            if hub.store.update_plan(&id, None, Some(section), None) {
                updated.push(id);
            } else {
                missing.push(id);
            }
        }
        return serde_json::to_string(&json!({
            "section": section,
            "updated": updated,
            "missing": missing,
        }))
        .unwrap_or_else(|_| "{}".into());
    }

    if name == "plan_bulk_invalidate" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以维护全局计划。".to_string();
        }
        let reason = args
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if reason.is_empty() {
            return "plan_bulk_invalidate 需要 reason，作废必须写原因。".into();
        }
        let ids: Vec<String> = args
            .get("ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        if ids.is_empty() {
            return "plan_bulk_invalidate 需要 ids。".into();
        }
        let plans = hub.store.plans();
        let mut invalidated = Vec::new();
        let mut missing = Vec::new();
        for id in ids {
            let Some(plan) = plans.iter().find(|plan| plan.id == id) else {
                missing.push(id);
                continue;
            };
            let note = if plan.note.trim().is_empty() {
                format!("[作废] {reason}")
            } else {
                format!("{}\n[作废] {reason}", plan.note.trim())
            };
            if hub.store.update_plan(&id, None, Some("archived"), Some(&note)) {
                hub.store.set_plan_invalidated_reason(&id, &reason);
                invalidated.push(id);
            } else {
                missing.push(id);
            }
        }
        return serde_json::to_string(&json!({
            "reason": reason,
            "invalidated": invalidated,
            "missing": missing,
        }))
        .unwrap_or_else(|_| "{}".into());
    }
    if name == "plan_add" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以维护全局计划。".to_string();
        }
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            return "plan_add 需要 text。".to_string();
        }
        let section = match args.get("section").and_then(Value::as_str).unwrap_or("planned") {
            "doing" => "doing",
            "done" => "done",
            _ => "planned",
        };
        let now = crate::session::now_ms();
        let plan = crate::store::Plan {
            id: format!("plan_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
            text,
            section: section.to_string(),
            note: args.get("note").and_then(Value::as_str).unwrap_or("").to_string(),
            invalidated_reason: String::new(),
            source_session: args
                .get("sourceSession")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            created_at: now,
            updated_at: now,
        };
        hub.store.insert_plan(&plan);
        return format!("计划已添加 {}（{}）。", plan.id, plan.text);
    }

    if name == "plan_update" || name == "plan_section" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以维护全局计划。".to_string();
        }
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        let section = if name == "plan_section" {
            args.get("section").and_then(Value::as_str).map(|value| match value {
                "doing" => "doing",
                "done" => "done",
                "archived" => "archived",
                _ => "planned",
            })
        } else {
            args.get("section").and_then(Value::as_str).map(|value| match value {
                "doing" => "doing",
                "done" => "done",
                "archived" => "archived",
                _ => "planned",
            })
        };
        if !hub.store.update_plan(
            id,
            args.get("text").and_then(Value::as_str),
            section,
            args.get("note").and_then(Value::as_str),
        ) {
            return "计划不存在。".to_string();
        }
        return "计划已更新。".to_string();
    }

    if name == "step_add" {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if text.is_empty() {
            return "step_add 需要 text。".to_string();
        }
        let status = match args.get("status").and_then(Value::as_str).unwrap_or("todo") {
            "doing" => "doing",
            "done" => "done",
            _ => "todo",
        };
        let index = hub.store.add_step(&session.id, &text, status);
        return format!("会话进度已添加 #{index}：{text}");
    }

    if name == "step_update" || name == "step_done" {
        let index = args.get("idx").and_then(Value::as_i64).unwrap_or(-1);
        let status = if name == "step_done" {
            Some(if args.get("done").and_then(Value::as_bool).unwrap_or(true) {
                "done"
            } else {
                "todo"
            })
        } else {
            args.get("status").and_then(Value::as_str).map(|value| match value {
                "doing" => "doing",
                "done" => "done",
                _ => "todo",
            })
        };
        if !hub.store.update_step(
            &session.id,
            index,
            args.get("text").and_then(Value::as_str),
            status,
        ) {
            return "会话进度不存在。".to_string();
        }
        return "会话进度已更新。".to_string();
    }

    if name == "step_list" {
        return serde_json::to_string(&json!({
            "steps": hub.store.steps(&session.id).iter().map(|step| json!({
                "idx": step.idx,
                "text": step.text,
                "status": step.status,
            })).collect::<Vec<_>>()
        }))
        .unwrap_or_else(|_| "{\"steps\":[]}".into());
    }

    if name == "session_rename" || name == "session_archive" || name == "session_restore"
        || name == "session_undo"
    {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以整理会话。".to_string();
        }
        if name == "session_undo" {
            let Some(entry) = hub.store.last_audit(&session.id) else {
                return "没有可撤销的操作。".to_string();
            };
            let Ok(target) = hub.require(&entry.target) else {
                return format!("目标会话 {} 不存在。", entry.target);
            };
            match entry.action.as_str() {
                "rename" => target.set_title(&entry.before),
                "archive" => target.set_archived(entry.before == "1"),
                _ => {}
            }
            hub.store.delete_audit(&entry.id);
            return format!("已撤销 {}（{}）。", entry.action, entry.target);
        }
        let target_id = args.get("sessionId").and_then(Value::as_str).unwrap_or("");
        let Ok(target) = hub.require(target_id) else {
            return format!("没有会话 {target_id}。");
        };
        if name == "session_rename" {
            let title = args.get("title").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if title.is_empty() {
                return "session_rename 需要 title。".to_string();
            }
            let before = target.summary().title;
            target.set_title(&title);
            hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                &session.id,
                "rename",
                &target.id,
                &before,
                &title,
            );
            return format!("已将会话重命名为“{title}”。");
        }
        if name == "session_archive" {
            let archived = args.get("archived").and_then(Value::as_bool).unwrap_or(true);
            let before = if target.summary().archived { "1" } else { "0" };
            target.set_archived(archived);
            hub.store.record_audit(
                &format!("aud_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]),
                &session.id,
                "archive",
                &target.id,
                before,
                if archived { "1" } else { "0" },
            );
            return format!("会话已{}。", if archived { "归档" } else { "取消归档" });
        }
        if name == "session_restore" {
            target.set_archived(false);
            return "会话已从归档恢复。".to_string();
        }
    }

        if name == "memory_extract" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以抽取记忆。".to_string();
        }
        let candidates = crate::server::extract_memories(hub, session);
        return serde_json::to_string(&json!({
            "candidates": candidates,
            "hint": "用 memory_approve 将候选写入全局记忆，memory_reject 丢弃。"
        }))
        .unwrap_or_else(|_| "{}".into());
    }

    if name == "memory_summarize" {
        let target = match args.get("sessionId").and_then(Value::as_str) {
            Some(id) if !id.is_empty() => match hub.require(id) {
                Ok(target) => target,
                Err(_) => return format!("没有会话 {id}。"),
            },
            _ => session.clone(),
        };
        let summary = crate::server::summarize_session(hub, &target);
        let id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        hub.store
            .replace_session_memory(&id, &target.id, &summary);
        return format!("会话记忆已更新（{id}）：\n{summary}");
    }

    if name == "memory_search" {
        let query = args.get("query").and_then(Value::as_str).unwrap_or("");
        let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(10) as usize;
        let rows: Vec<Value> = hub
            .store
            .search_memories(query, limit)
            .into_iter()
            .map(|memory| {
                json!({
                    "id": memory.id,
                    "scope": memory.scope,
                    "text": memory.text,
                    "status": memory.status,
                })
            })
            .collect();
        return serde_json::to_string(&json!({ "memories": rows, "query": query }))
            .unwrap_or_else(|_| "{}".into());
    }

    if name == "memory_list" {
        let rows: Vec<Value> = hub
            .store
            .memories(None)
            .into_iter()
            .map(|memory| {
                json!({
                    "id": memory.id,
                    "scope": memory.scope,
                    "text": memory.text,
                    "status": memory.status,
                    "confidence": memory.confidence,
                })
            })
            .collect();
        return serde_json::to_string(&json!({ "memories": rows }))
            .unwrap_or_else(|_| "{}".into());
    }

    if name == "memory_write" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以写全局记忆。".to_string();
        }
        let text = args.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if text.is_empty() {
            return "memory_write 需要 text。".to_string();
        }
        let scope = args.get("scope").and_then(Value::as_str).unwrap_or("global");
        let id = format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        hub.store.insert_memory(&id, scope, &text, "active", &session.id, 0.9);
        return format!("已写入全局记忆 {id}：{text}");
    }

    if name == "memory_approve" || name == "memory_reject" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以审核记忆。".to_string();
        }
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        let status = if name == "memory_approve" { "active" } else { "rejected" };
        hub.store.set_memory_status(id, status);
        return format!("记忆 {id} 已置为 {status}。");
    }

    if name == "memory_forget" {
        if !hub.is_current_main(&session.id) {
            return "只有主会话可以删除记忆。".to_string();
        }
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        hub.store.delete_memory(id);
        return format!("记忆 {id} 已删除。");
    }

    if name == "session_merge" {
            if !hub.is_current_main(&session.id) {
                return "只有主会话可以合并会话。".to_string();
            }
            let source_id = args.get("sourceSessionId").and_then(Value::as_str).unwrap_or("");
            let target_id = args.get("targetSessionId").and_then(Value::as_str).unwrap_or("");
            let Ok(source) = hub.require(source_id) else {
                return format!("没有来源会话 {source_id}。");
            };
            let Ok(target) = hub.require(target_id) else {
                return format!("没有目标会话 {target_id}。");
            };
            return match crate::server::merge_sessions(hub, &source, &target, &session.id) {
                Ok(value) => format!("合并完成：{}", value),
                Err(error) => format!("合并失败：{}", error.message),
            };
        }

    if name == "task_dispatch" {
        let goal = args.get("goal").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if goal.is_empty() {
            return "task_dispatch 需要 goal。".to_string();
        }
        let max_children = hub.config.max_concurrent_child_sessions.max(1) as usize;
        let active = hub
            .store
            .tasks(100)
            .into_iter()
            .filter(|task| matches!(task.status.as_str(), "queued" | "running"))
            .count();
        if active >= max_children {
            return format!("已达并发上限 {max_children}，请等待或取消现有子任务");
        }
        let now = crate::session::now_ms();
        let parent = hub.current_main_session();
        let task = crate::store::Task {
            id: format!("task_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            goal: goal.chars().take(2000).collect(),
            status: "queued".into(),
            capture_ids: Vec::new(),
            executor: args
                .get("executor")
                .and_then(Value::as_str)
                .unwrap_or("local")
                .to_string(),
            session_id: String::new(),
            result: String::new(),
            deadline_at: 0,
            max_steps: args.get("maxSteps").and_then(Value::as_u64).unwrap_or(0),
            steps: 0,
            artifacts: Vec::new(),
            attempts: 0,
            retry_at: 0,
            parent_session_id: parent.id.clone(),
            created: now,
            updated: now,
        };
        hub.store.insert_task(&task);
        hub.queue_task_dispatch(task.id.clone());
        return format!(
            "已派发子任务 {}（parent {}）。完成后结果会回到主会话。",
            task.id, parent.id
        );
    }

    if name == "task_status" {
        if let Some(task_id) = args.get("taskId").and_then(Value::as_str) {
            if let Some(task) = hub.store.task(task_id) {
                return serde_json::to_string(&json!({
                    "id": task.id,
                    "goal": task.goal,
                    "status": task.status,
                    "result": task.result,
                    "attempts": task.attempts,
                    "sessionId": task.session_id,
                    "parentSessionId": task.parent_session_id,
                }))
                .unwrap_or_else(|_| "{}".into());
            }
            return format!("没有任务 {task_id}。");
        }
        let rows: Vec<Value> = hub
            .store
            .tasks(10)
            .into_iter()
            .map(|task| {
                json!({
                    "id": task.id,
                    "goal": task.goal,
                    "status": task.status,
                    "attempts": task.attempts,
                    "sessionId": task.session_id,
                })
            })
            .collect();
        return serde_json::to_string(&json!({ "tasks": rows }))
            .unwrap_or_else(|_| "{}".into());
    }

    if name == "task_cancel" {
        let task_id = args.get("taskId").and_then(Value::as_str).unwrap_or("");
        let Some(task) = hub.store.task(task_id) else {
            return format!("没有任务 {task_id}。");
        };
        if !task.session_id.is_empty() {
            if let Some(session) = hub.get(&task.session_id) {
                session.cancel();
            }
        }
        hub.store.update_task_status(&task.id, "cancelled", "用户取消");
        return format!("已取消任务 {}。", task.id);
    }

    if name == "schedule_create" {
        let text = args.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if text.is_empty() {
            return "schedule_create 需要 text。".to_string();
        }
        let delay = args
            .get("delaySecs")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or(60);
        let every = args
            .get("everySecs")
            .and_then(Value::as_u64)
            .filter(|value| *value >= 60)
            .unwrap_or(0);
        let now = crate::session::now_ms();
        let next = now + if every > 0 { every } else { delay } * 1000;
        let id = format!("sch_{}", &uuid::Uuid::new_v4().simple().to_string()[..10]);
        hub.store.create_schedule(&id, &text, next, every, now);
        return format!(
            "已创建定时触发 {id}：{}；重复间隔 {} 秒，下次 {}。",
            text,
            every,
            next
        );
    }

    if name == "schedule_list" {
        let now = crate::session::now_ms();
        let schedules = hub.store.schedules();
        let mut groups: Vec<Vec<&crate::store::StoredSchedule>> = Vec::new();
        for index in 0..schedules.len() {
            if groups.iter().any(|group| group.iter().any(|item| item.id == schedules[index].id)) {
                continue;
            }
            let mut group = vec![&schedules[index]];
            for other in schedules.iter().skip(index + 1) {
                if similar_schedule_text(&schedules[index].text, &other.text) {
                    group.push(other);
                }
            }
            if group.len() > 1 {
                groups.push(group);
            }
        }
        let duplicates: Vec<Value> = groups
            .into_iter()
            .map(|group| {
                json!({
                    "text": group[0].text,
                    "ids": group.iter().map(|item| item.id.clone()).collect::<Vec<_>>(),
                })
            })
            .collect();
        let expired: Vec<Value> = schedules
            .iter()
            .filter(|schedule| !schedule.enabled && schedule.next_at > 0 && schedule.next_at < now)
            .map(|schedule| {
                json!({
                    "id": schedule.id,
                    "text": schedule.text,
                    "nextAt": schedule.next_at,
                    "enabled": schedule.enabled,
                })
            })
            .collect();
        let rows: Vec<Value> = schedules
            .into_iter()
            .map(|schedule| {
                json!({
                    "id": schedule.id,
                    "text": schedule.text,
                    "nextAt": schedule.next_at,
                    "everySecs": schedule.every_secs,
                    "enabled": schedule.enabled,
                    "status": if schedule.enabled { "active" } else { "disabled" },
                })
            })
            .collect();
        return serde_json::to_string(&json!({
            "count": rows.len(),
            "schedules": rows,
            "duplicates": duplicates,
            "expiredCandidates": expired,
        }))
        .unwrap_or_else(|_| "{}".into());
    }

    if name == "schedule_bulk_cancel" {
        let ids: Vec<String> = args
            .get("ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let keyword = args
            .get("keyword")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let only_disabled = args
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if ids.is_empty() && keyword.is_empty() && !only_disabled {
            return "schedule_bulk_cancel 需要 ids、keyword 或 disabled=true，拒绝无差别取消。".into();
        }
        let schedules = hub.store.schedules();
        let mut cancelled = Vec::new();
        let mut already_disabled = Vec::new();
        for schedule in schedules {
            let matches = if !ids.is_empty() {
                ids.contains(&schedule.id)
            } else {
                (keyword.is_empty() || schedule.text.to_lowercase().contains(&keyword))
                    && (!only_disabled || !schedule.enabled)
            };
            if !matches {
                continue;
            }
            if !schedule.enabled {
                already_disabled.push(schedule.id.clone());
            }
            hub.store.disable_schedule(&schedule.id);
            cancelled.push(schedule.id);
        }
        return serde_json::to_string(&json!({
            "cancelled": cancelled,
            "alreadyDisabled": already_disabled,
            "duplicates": [],
        }))
        .unwrap_or_else(|_| "{}".into());
    }

    if name == "schedule_bulk_delete" {
        if !args.get("confirm").and_then(Value::as_bool).unwrap_or(false) {
            return "schedule_bulk_delete 需要 confirm=true；先让用户确认，再删除。".into();
        }
        let ids: Vec<String> = args
            .get("ids")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let keyword = args
            .get("keyword")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let only_disabled = args
            .get("disabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if ids.is_empty() && keyword.is_empty() && !only_disabled {
            return "schedule_bulk_delete 需要 ids、keyword 或 disabled=true，拒绝无差别删除。".into();
        }
        let matches: Vec<String> = hub
            .store
            .schedules()
            .into_iter()
            .filter(|schedule| {
                if !ids.is_empty() {
                    return ids.contains(&schedule.id);
                }
                (keyword.is_empty() || schedule.text.to_lowercase().contains(&keyword))
                    && (!only_disabled || !schedule.enabled)
            })
            .map(|schedule| schedule.id)
            .collect();
        for id in &matches {
            hub.store.delete_schedule(id);
        }
        return serde_json::to_string(&json!({ "deleted": matches }))
            .unwrap_or_else(|_| "{}".into());
    }
    if name == "schedule_cancel" {
        let id = args.get("id").and_then(Value::as_str).unwrap_or("");
        hub.store.disable_schedule(id);
        return format!("已取消定时触发 {id}。");
    }

    if name == "ask_user" {
        let options = args.get("options").cloned().unwrap_or_else(|| json!([]));
        let question_id = format!("q_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        let value = session
            .wait_request(
                &question_id,
                "question",
                json!({
                    "header": args.get("header").and_then(Value::as_str).unwrap_or("需要你决定"),
                    "questions": [{
                        "id": "q0",
                        "question": args.get("question").and_then(Value::as_str).unwrap_or("选一个方向"),
                        "options": options
                    }]
                }),
                Duration::from_secs(300),
            )
            .await;
        let Some(value) = value else {
            return "用户没有在时限内回答。".to_string();
        };
        if value.get("cancelled").and_then(Value::as_bool).unwrap_or(false) {
            return "用户跳过了这个问题，继续推进。".to_string();
        }
        let answer = value
            .get("answers")
            .and_then(|answers| answers.get("q0"))
            .and_then(|answers| answers.get(0))
            .and_then(Value::as_str)
            .unwrap_or("");
        return format!("用户选择了：{}", if answer.is_empty() { "（未选择）" } else { answer });
    }

    if matches!(
        name.as_str(),
        "device_state" | "shizuku_exec" | "ui_dump" | "ui_click" | "ui_type" | "ui_key"
    ) {
        return run_device_tool(session, &call_id, &name, &args).await;
    }

    if name == "ssh_machines" {
        let Some(pool) = hub.machine_pool() else {
            return "没有配置 SSH 机器。".to_string();
        };
        let mut machines = pool.list_value();
        if let Some(items) = machines.as_array_mut() {
            for (index, info) in pool.infos().iter().enumerate() {
                let connected = match pool.resolve(Some(&info.id)) {
                    Some((_, manager)) => manager
                        .exec("exit 0", Duration::from_secs(5))
                        .await
                        .map(|result| result.ok())
                        .unwrap_or(false),
                    None => false,
                };
                if let Some(item) = items.get_mut(index) {
                    item["connected"] = json!(connected);
                }
            }
        }
        return serde_json::to_string(&json!({
            "machines": machines,
            "active": pool.active_id(),
        }))
        .unwrap_or_else(|_| "{}".into());
    }

    if name == "ssh_use" {
        let machine = args.get("machine").and_then(Value::as_str).unwrap_or("");
        let Some(pool) = hub.machine_pool() else {
            return "没有配置 SSH 机器。".to_string();
        };
        return match pool.use_machine(machine) {
            Ok(id) => format!("当前 SSH 机器：{id}"),
            Err(error) => error,
        };
    }

    if name == "ssh_exec" {
        let Some(ssh) = ssh_for(hub, &args) else {
            return "没有配置 SSH 主机；请在 Agent 设置里填写远程主机与私钥。".to_string();
        };
        let command = args.get("command").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if command.is_empty() {
            return "命令为空，未执行。".to_string();
        }
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(60_000)
            .clamp(1_000, 300_000);
        let summary = command_summary(&command);
        let title = if summary.is_empty() {
            format!("ssh {}", ssh.label())
        } else {
            format!("ssh · {} @ {}", summary, ssh.label())
        };
        announce_tool(session, &call_id, &name, &title, &args);

        let result = tokio::select! {
            _ = cancel.cancelled() => return "用户取消了本轮。".to_string(),
            result = ssh.exec(&command, Duration::from_millis(timeout_ms)) => result,
        };
        return match result {
            Ok(exec) => {
                let mut output = exec.combined();
                if exec.truncated {
                    output.push_str("\n…（输出已截断）");
                }
                session.publish(
                    "tool/result",
                    json!({
                        "callId": &call_id,
                        "ok": exec.ok(),
                        "output": &output,
                        "view": { "kind": "terminal", "wrap": true }
                    }),
                );
                let status = match exec.exit_status {
                    Some(code) => format!("exit {code}"),
                    None => "exit ?".to_string(),
                };
                if exec.ok() {
                    format!("远程命令成功（{status}）：\n{output}")
                } else {
                    format!("远程命令失败（{status}）：\n{output}")
                }
            }
            Err(error) => {
                session.publish(
                    "tool/result",
                    json!({
                        "callId": &call_id,
                        "ok": false,
                        "output": &error,
                        "view": { "kind": "terminal" }
                    }),
                );
                format!("SSH 执行失败：{error}")
            }
        };
    }

    if name == "ssh_read_file" || name == "ssh_write_file" {
        let Some(ssh) = ssh_for(hub, &args) else {
            return "没有配置 SSH 主机；请在 Agent 设置里填写远程主机与私钥。".to_string();
        };
        let path = args.get("path").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if path.is_empty() {
            return "远程路径为空。".to_string();
        }
        let write = name == "ssh_write_file";
        let content = args.get("content").and_then(Value::as_str).unwrap_or("").to_string();
        if write && content.is_empty() {
            return "content 为空，未写入。".to_string();
        }
        if write && content.len() > 512 * 1024 {
            return "内容超过 512 KiB 上限，未写入。".to_string();
        }

        let title = format!("{} {}", if write { "sftp put" } else { "sftp get" }, path);
        announce_tool(session, &call_id, &name, &title, &args);

        let result = tokio::select! {
            _ = cancel.cancelled() => return "用户取消了本轮。".to_string(),
            result = async {
                if write {
                    ssh.write_file(&path, content.as_bytes())
                        .await
                        .map(|bytes| format!("已写入 {path}（{bytes} 字节）"))
                } else {
                    ssh.read_file(&path)
                        .await
                        .map(|(text, size)| format!("{path}（{size} 字节）：\n{text}"))
                }
            } => result,
        };

        return match result {
            Ok(output) => {
                session.publish(
                    "tool/result",
                    json!({
                        "callId": &call_id,
                        "ok": true,
                        "output": &output,
                        "view": { "kind": "terminal", "wrap": true }
                    }),
                );
                output
            }
            Err(error) => {
                session.publish(
                    "tool/result",
                    json!({
                        "callId": &call_id,
                        "ok": false,
                        "output": &error,
                        "view": { "kind": "terminal" }
                    }),
                );
                format!("SFTP 操作失败：{error}")
            }
        };
    }

    if name == "ssh_job_start" {
        let Some(ssh) = ssh_for(hub, &args) else {
            return "没有配置 SSH 主机；请在 Agent 设置里填写远程主机与私钥。".to_string();
        };
        let command = args.get("command").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if command.is_empty() {
            return "命令为空，未执行。".to_string();
        }
        let timeout_ms = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .unwrap_or(600_000)
            .clamp(1_000, 3_600_000);
        let title = format!("ssh job {}", ssh.label());
        announce_tool(session, &call_id, &name, &title, &args);
        return match ssh.start_job(&command, Duration::from_millis(timeout_ms)).await {
            Ok(job_id) => {
                let output = format!(
                    "job {job_id} 已启动（超时 {} 秒）。用 ssh_job_status 轮询输出，必要时 ssh_job_cancel。",
                    timeout_ms / 1000
                );
                session.publish(
                    "tool/result",
                    json!({
                        "callId": &call_id,
                        "ok": true,
                        "output": &output,
                        "view": { "kind": "terminal", "wrap": true }
                    }),
                );
                output
            }
            Err(error) => {
                session.publish(
                    "tool/result",
                    json!({
                        "callId": &call_id,
                        "ok": false,
                        "output": &error,
                        "view": { "kind": "terminal" }
                    }),
                );
                format!("启动远程 job 失败：{error}")
            }
        };
    }

    if name == "ssh_job_status" {
        let Some(ssh) = ssh_for(hub, &args) else {
            return "没有配置 SSH 主机。".to_string();
        };
        let job_id = args.get("jobId").and_then(Value::as_str).unwrap_or("").trim().to_string();
        if job_id.is_empty() {
            return "jobId 为空。".to_string();
        }
        let wait_ms = args
            .get("wait_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            .clamp(0, 25_000);
        session.publish(
            "tool/call",
            json!({
                "callId": &call_id,
                "name": &name,
                "title": format!("job {job_id}"),
                "input": &args
            }),
        );
        let Some(snapshot) = ssh.wait_job(&job_id, Duration::from_millis(wait_ms)).await else {
            let message = format!("找不到 job {job_id}（可能已随进程重启消失）。");
            session.publish(
                "tool/result",
                json!({
                    "callId": &call_id,
                    "ok": false,
                    "output": &message,
                    "view": { "kind": "terminal" }
                }),
            );
            return message;
        };
        let tail = tail_chars(&snapshot.combined(), 12_000);
        let status_text = match snapshot.exit_status {
            Some(code) => format!("{} · exit {code}", snapshot.status),
            None => snapshot.status.clone(),
        };
        let output = format!(
            "job {} [{}] {}ms\n{}",
            snapshot.id,
            status_text,
            snapshot.elapsed_ms,
            if tail.is_empty() { "（还没有输出）" } else { tail.as_str() }
        );
        let ok = snapshot.status == "running"
            || snapshot.exit_status == Some(0)
            || snapshot.status == "done" && snapshot.exit_status.is_none();
        session.publish(
            "tool/result",
            json!({
                "callId": &call_id,
                "ok": ok,
                "output": &output,
                "view": { "kind": "terminal", "wrap": true }
            }),
        );
        return output;
    }

    if name == "ssh_job_cancel" {
        let Some(ssh) = ssh_for(hub, &args) else {
            return "没有配置 SSH 主机。".to_string();
        };
        let job_id = args.get("jobId").and_then(Value::as_str).unwrap_or("").trim().to_string();
        session.publish(
            "tool/call",
            json!({
                "callId": &call_id,
                "name": &name,
                "title": format!("cancel {job_id}"),
                "input": &args
            }),
        );
        let found = !job_id.is_empty() && ssh.cancel_job(&job_id);
        let output = if found {
            format!("已请求取消 job {job_id}。")
        } else {
            format!("找不到 job {job_id}。")
        };
        session.publish(
            "tool/result",
            json!({
                "callId": &call_id,
                "ok": found,
                "output": &output,
                "view": { "kind": "terminal" }
            }),
        );
        return output;
    }

    run_real_tool(hub, session, &call_id, &name, &args, cancel).await
}


fn tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        text.to_string()
    } else {
        text.chars().skip(count - max).collect()
    }
}

fn read_snapshot(hub: &Hub, args: &Value) -> String {
    let dir = hub.config.snapshot_dir.trim();
    if dir.is_empty() {
        return "没有可用的悬浮球快照（未配置快照目录）。".to_string();
    }
    let requested = args.get("path").and_then(Value::as_str).map(str::trim);
    let mut files: Vec<std::path::PathBuf> = fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .and_then(|value| value.to_str())
                    .map(|value| value.eq_ignore_ascii_case("png"))
                    .unwrap_or(false)
        })
        .collect();
    files.sort_by_key(|path| fs::metadata(path).and_then(|meta| meta.modified()).ok());
    let snapshot = match requested {
        Some(name) if !name.is_empty() && !name.contains('/') && !name.contains('\\') => {
            let candidate = Path::new(dir).join(name);
            if candidate.is_file() {
                Some(candidate)
            } else {
                None
            }
        }
        _ => files.pop(),
    };
    let Some(snapshot) = snapshot else {
        return "没有可用的悬浮球快照。".to_string();
    };
    let bytes = match fs::read(&snapshot) {
        Ok(bytes) => bytes,
        Err(error) => return format!("快照读取失败：{error}"),
    };
    let attachments = Path::new(&hub.config.data_dir).join("attachments");
    if fs::create_dir_all(&attachments).is_err() {
        return "无法创建附件目录。".to_string();
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|value| value.as_millis())
        .unwrap_or(0);
    let name = format!("snapshot-{stamp}.png");
    let target = attachments.join(&name);
    if let Err(error) = fs::write(&target, &bytes) {
        return format!("快照保存到附件失败：{error}");
    }
    // The snapshot is consumed once the model asks for it; the persistent copy
    // lives under attachments/ for the rest of the session.
    let _ = fs::remove_file(&snapshot);
    format!(
        "SNAPSHOT_IMAGE:{}\n已读取悬浮球快照（{} 字节），并保存为会话附件 {}。",
        target.display(),
        bytes.len(),
        name
    )
}

fn real_tools(output_chars: u64) -> Value {    json!([
        {
            "type": "function",
            "function": {
                "name": "ask_user",
                "description": "当需要用户在多个方案中做选择时，向用户提问。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "header": { "type": "string", "description": "短标题" },
                        "question": { "type": "string" },
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "label": { "type": "string" },
                                    "description": { "type": "string" }
                                },
                                "required": ["label"]
                            }
                        }
                    },
                    "required": ["question", "options"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_snapshot",
                "description": "读取用户点悬浮球时自动拍下的最近一张屏幕快照（只在和当前问题相关时调用）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "可选，指定快照文件名；默认最新一张"
                        }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_list",
                "description": "列出会话；默认只返回未归档会话，includeArchived=true 可含归档。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "includeArchived": { "type": "boolean" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_read_messages",
                "description": format!("只读读取指定会话的原始消息；limit 硬上限 50，单次最多约 {} 字符；图片/附件返回占位描述（类型/尺寸/大小/消息 idx），需要看图请另行调用图片工具；超预算时按 nextOffset 继续分页。", output_chars),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string" },
                        "offset": { "type": "integer" },
                        "start": { "type": "integer" },
                        "end": { "type": "integer" },
                        "limit": { "type": "integer" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_digest",
                "description": format!("主会话按需读取指定会话的分段摘要。默认只返回最近 10 条 segments（每条一句话）和最近 3 条 recent（每条最多 300 字）；返回里有 segmentTotal 总数与分页提示。要看更多/更早：limit 或 tail（每页条数，最多 50）、offset（从第几条 segment 开始，0 起）、recent、recentChars。单次输出最多 {} 字符（且不超过 {}），超限会退化为极小摘要并提示用 offset / limit 分页。", output_chars, crate::server::DIGEST_MAX_CHARS),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string" },
                        "limit": { "type": "integer", "description": "每页 segments 条数，默认 10，最大 50" },
                        "tail": { "type": "integer", "description": "同 limit；只取最近 N 条 segments" },
                        "offset": { "type": "integer", "description": "segments 起始下标（0 起）；省略则显示最近一页" },
                        "recent": { "type": "integer", "description": "最近原始消息条数，默认 3，最大 20" },
                        "recentChars": { "type": "integer", "description": "recent 每条截断字符数，默认 300，最大 600" }
                    },
                    "required": ["sessionId"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_scan",
                "description": "扫描所有会话的工具调用配对问题；repair=true 时逐个备份并修复。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "repair": { "type": "boolean" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_rewrite_messages",
                "description": "重写指定会话的聊天记录（修复模式专用，写入前自动备份）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string" },
                        "messages": {
                            "type": "array",
                            "items": { "type": "object" }
                        }
                    },
                    "required": ["messages"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_restore_latest",
                "description": "修复模式下从指定会话最近一次备份恢复消息。",
                "parameters": {
                    "type": "object",
                    "properties": { "sessionId": { "type": "string" } }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_doctor",
                "description": "体检并自愈指定会话（默认当前）：修复丢失结果的工具调用、孤立工具结果和空消息。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string" },
                        "repair": { "type": "boolean", "description": "是否写回修复结果，默认 true" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "context_compact",
                "description": "用当前模型总结较早的历史并压缩上下文，可能耗时数秒；模型失败或超时则本次不压缩、历史与摘要状态保持不变。",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "plan_add",
                "description": "主会话维护全局计划看板。发现用户提到未来的事时克制地添加，不要批量乱写。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "section": { "type": "string", "enum": ["planned", "doing", "done"] },
                        "note": { "type": "string" },
                        "sourceSession": { "type": "string" }
                    },
                    "required": ["text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "plan_update",
                "description": "主会话更新全局计划的文本、分区或备注。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "text": { "type": "string" },
                        "section": { "type": "string", "enum": ["planned", "doing", "done"] },
                        "note": { "type": "string" }
                    },
                    "required": ["id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "plan_section",
                "description": "主会话把计划移动到 计划中/进行中/已完成/归档。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "section": { "type": "string", "enum": ["planned", "doing", "done", "archived"] }
                    },
                    "required": ["id", "section"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "plan_list",
                "description": "全量列举全局计划：id、分区、正文、备注、来源、创建/更新时间；不截断正文和备注。可按 section/keyword 过滤。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "section": { "type": "string" },
                        "keyword": { "type": "string" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "plan_bulk_section",
                "description": "批量修改计划分区；传 ids，或传 fromSection 批量移动一个分区的全部条目。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "fromSection": { "type": "string" },
                        "section": { "type": "string", "enum": ["planned", "doing", "done", "archived"] }
                    },
                    "required": ["section"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "plan_bulk_invalidate",
                "description": "批量作废计划：移到归档分区，并把作废原因追加到备注；必须提供 reason。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "reason": { "type": "string" }
                    },
                    "required": ["ids", "reason"]
                }
            }
        },        {
            "type": "function",
            "function": {
                "name": "step_add",
                "description": "在本会话草稿纸添加一条进度，只有本会话 Agent 可见和可写。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "status": { "type": "string", "enum": ["todo", "doing", "done"] }
                    },
                    "required": ["text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "step_update",
                "description": "更新本会话草稿纸的进度条目。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "idx": { "type": "integer" },
                        "text": { "type": "string" },
                        "status": { "type": "string", "enum": ["todo", "doing", "done"] }
                    },
                    "required": ["idx"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "step_done",
                "description": "勾选/取消本会话草稿纸的进度条目。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "idx": { "type": "integer" },
                        "done": { "type": "boolean" }
                    },
                    "required": ["idx"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "step_list",
                "description": "读取本会话的进度草稿纸。",
                "parameters": { "type": "object", "properties": {} }
            }
        },        {
            "type": "function",
            "function": {
                "name": "session_rename",
                "description": "重命名一个会话（仅主会话）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string" },
                        "title": { "type": "string" }
                    },
                    "required": ["sessionId", "title"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_archive",
                "description": "归档/取消归档一个会话（仅主会话）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sessionId": { "type": "string" },
                        "archived": { "type": "boolean" }
                    },
                    "required": ["sessionId"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_restore",
                "description": "将已归档会话恢复为正常状态（不能恢复已删除会话）。",
                "parameters": {
                    "type": "object",
                    "properties": { "sessionId": { "type": "string" } },
                    "required": ["sessionId"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_extract",
                "description": "从当前主会话抽取全局记忆候选（不直接生效）。",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_summarize",
                "description": "生成/更新当前会话的会话记忆摘要，下一轮会话可见。",
                "parameters": {
                    "type": "object",
                    "properties": { "sessionId": { "type": "string" } }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_search",
                "description": "按关键词检索记忆（全局/会话），修复模式只读可用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer" }
                    }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_list",
                "description": "列出记忆（含候选/已生效）。",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_write",
                "description": "直接写入一条全局记忆（主会话）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "scope": { "type": "string", "description": "global 或 session" }
                    },
                    "required": ["text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_approve",
                "description": "批准候选记忆。",
                "parameters": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_reject",
                "description": "拒绝候选记忆。",
                "parameters": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "memory_forget",
                "description": "删除一条全局记忆。",
                "parameters": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_merge",
                "description": "把来源会话摘要合并到目标会话，来源归档并写备份（仅主会话）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "sourceSessionId": { "type": "string" },
                        "targetSessionId": { "type": "string" }
                    },
                    "required": ["sourceSessionId", "targetSessionId"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "session_undo",
                "description": "撤销主会话最近一次 rename/archive 操作。",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "task_dispatch",
                "description": "派生一个子会话执行任务；完成后结果会回到主会话。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "goal": { "type": "string" },
                        "executor": { "type": "string", "description": "local 或 remote" },
                        "maxSteps": { "type": "integer" }
                    },
                    "required": ["goal"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "task_status",
                "description": "查看任务状态；不传 taskId 时列出最近任务。",
                "parameters": {
                    "type": "object",
                    "properties": { "taskId": { "type": "string" } }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "task_cancel",
                "description": "取消一个子任务。",
                "parameters": {
                    "type": "object",
                    "properties": { "taskId": { "type": "string" } },
                    "required": ["taskId"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "schedule_create",
                "description": "创建定时触发：到期后把 text 投递到主会话触发队列。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string" },
                        "delaySecs": { "type": "integer", "description": "一次性延迟秒数，默认 60" },
                        "everySecs": { "type": "integer", "description": "重复间隔秒数，0 表示一次性" }
                    },
                    "required": ["text"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "schedule_list",
                "description": "列出全部定时触发，text 原样完整返回；附带重复与过期候选提示，不自动删除。",
                "parameters": { "type": "object", "properties": {} }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "schedule_bulk_cancel",
                "description": "按 ids、关键词或 disabled=true 批量取消定时；不会删除记录，只置为停用。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "keyword": { "type": "string" },
                        "disabled": { "type": "boolean" }
                    }
                }
            }
        },        {
            "type": "function",
            "function": {
                "name": "schedule_bulk_delete",
                "description": "人工确认后清理定时记录：支持 ids、keyword 或 disabled=true；必须 confirm=true，默认不自动删除。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "ids": { "type": "array", "items": { "type": "string" } },
                        "keyword": { "type": "string" },
                        "disabled": { "type": "boolean" },
                        "confirm": { "type": "boolean" }
                    },
                    "required": ["confirm"]
                }
            }
        },        {
            "type": "function",
            "function": {
                "name": "schedule_cancel",
                "description": "取消一个定时触发。",
                "parameters": {
                    "type": "object",
                    "properties": { "id": { "type": "string" } },
                    "required": ["id"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "fs_list",
                "description": "列出工作区目录（最多 200 项）。",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string", "description": "相对工作区的路径，默认 ." } }
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "fs_read",
                "description": "读取工作区里的文本文件（最大 512 KiB）。",
                "parameters": {
                    "type": "object",
                    "properties": { "path": { "type": "string" } },
                    "required": ["path"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "fs_write",
                "description": "用完整内容覆盖工作区里的文件（最大 512 KiB）；直接执行。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" }
                    },
                    "required": ["path", "content"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "shell",
                "description": "在工作区执行一条 shell 命令（构建/测试/固定脚本），返回输出与退出码；直接执行。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "timeout_ms": { "type": "integer", "description": "默认 120000，最大 300000" }
                    },
                    "required": ["command"]
                }
            }
        }
    ])
}

fn resolve_workspace_path(workspace: &str, path: &str) -> Result<std::path::PathBuf, String> {
    let root = std::fs::canonicalize(workspace)
        .map_err(|error| format!("工作区不可用（{workspace}）：{error}"))?;
    let joined = if std::path::Path::new(path).is_absolute() {
        std::path::PathBuf::from(path)
    } else {
        root.join(path)
    };
    let mut normalized = std::path::PathBuf::new();
    for component in joined.components() {
        use std::path::Component;
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    if !normalized.starts_with(&root) {
        return Err("路径越出工作区，已拒绝".to_string());
    }
    Ok(normalized)
}

fn similar_schedule_text(a: &str, b: &str) -> bool {
    fn normalize(text: &str) -> Vec<char> {
        text.chars()
            .filter(|ch| ch.is_alphanumeric())
            .flat_map(|ch| ch.to_lowercase())
            .collect()
    }
    fn bigrams(chars: &[char]) -> std::collections::HashSet<(char, char)> {
        chars
            .windows(2)
            .map(|pair| (pair[0], pair[1]))
            .collect()
    }
    let left = normalize(a);
    let right = normalize(b);
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let left_set = bigrams(&left);
    let right_set = bigrams(&right);
    if left_set.is_empty() || right_set.is_empty() {
        return false;
    }
    let intersection = left_set.intersection(&right_set).count();
    let union = left_set.union(&right_set).count();
    intersection as f32 / union.max(1) as f32 >= 0.72
}
fn preview_text(text: &str, limit: usize) -> String {
    let mut preview: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        preview.push_str("\n…");
    }
    preview
}

async fn run_real_tool(
    hub: &Arc<Hub>,
    session: &Arc<Session>,
    call_id: &str,
    name: &str,
    args: &Value,
    cancel: &CancellationToken,
) -> String {
    let workspace = hub.config.workspace.clone();
    match name {
        "fs_list" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            session.publish(
                "tool/call",
                json!({ "callId": call_id, "name": name, "title": format!("ls {path}"), "input": args }),
            );
            let target = match resolve_workspace_path(&workspace, path) {
                Ok(target) => target,
                Err(error) => {
                    session.publish(
                        "tool/result",
                        json!({ "callId": call_id, "ok": false, "output": &error, "view": { "kind": "terminal" } }),
                    );
                    return error;
                }
            };
            let mut dir = match tokio::fs::read_dir(&target).await {
                Ok(dir) => dir,
                Err(error) => {
                    let message = format!("列目录失败：{error}");
                    session.publish(
                        "tool/result",
                        json!({ "callId": call_id, "ok": false, "output": &message, "view": { "kind": "terminal" } }),
                    );
                    return message;
                }
            };
            let mut lines = Vec::new();
            while let Ok(Some(entry)) = dir.next_entry().await {
                let meta = entry.metadata().await.ok();
                let kind = if meta.as_ref().map(|m| m.is_dir()).unwrap_or(false) { "dir" } else { "file" };
                let size = meta.map(|m| m.len()).unwrap_or(0);
                lines.push(format!("{kind}\t{size}\t{}", entry.file_name().to_string_lossy()));
                if lines.len() >= 200 {
                    lines.push("…".to_string());
                    break;
                }
            }
            lines.sort();
            let output = if lines.is_empty() { "（空目录）".to_string() } else { lines.join("\n") };
            session.publish(
                "tool/result",
                json!({ "callId": call_id, "ok": true, "output": &output, "view": { "kind": "terminal", "wrap": true } }),
            );
            output
        }
        "fs_read" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            session.publish(
                "tool/call",
                json!({ "callId": call_id, "name": name, "title": format!("read {path}"), "input": args }),
            );
            let target = match resolve_workspace_path(&workspace, path) {
                Ok(target) => target,
                Err(error) => {
                    session.publish(
                        "tool/result",
                        json!({ "callId": call_id, "ok": false, "output": &error, "view": { "kind": "terminal" } }),
                    );
                    return error;
                }
            };
            let meta = match tokio::fs::metadata(&target).await {
                Ok(meta) => meta,
                Err(error) => {
                    let message = format!("读取失败：{error}");
                    session.publish(
                        "tool/result",
                        json!({ "callId": call_id, "ok": false, "output": &message, "view": { "kind": "terminal" } }),
                    );
                    return message;
                }
            };
            if meta.len() > 512 * 1024 {
                let message = format!("文件太大（{} 字节），超过 512 KiB 上限", meta.len());
                session.publish(
                    "tool/result",
                    json!({ "callId": call_id, "ok": false, "output": &message, "view": { "kind": "terminal" } }),
                );
                return message;
            }
            let bytes = match tokio::fs::read(&target).await {
                Ok(bytes) => bytes,
                Err(error) => {
                    let message = format!("读取失败：{error}");
                    session.publish(
                        "tool/result",
                        json!({ "callId": call_id, "ok": false, "output": &message, "view": { "kind": "terminal" } }),
                    );
                    return message;
                }
            };
            let output = String::from_utf8_lossy(&bytes).into_owned();
            session.publish(
                "tool/result",
                json!({ "callId": call_id, "ok": true, "output": &output, "view": { "kind": "terminal", "wrap": true } }),
            );
            output
        }
        "fs_write" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            let content = args.get("content").and_then(Value::as_str).unwrap_or("");
            if path.is_empty() {
                return "path 为空。".to_string();
            }
            if content.len() > 512 * 1024 {
                return "内容超过 512 KiB 上限。".to_string();
            }
            let target = match resolve_workspace_path(&workspace, path) {
                Ok(target) => target,
                Err(error) => return error,
            };
            let title = format!("write {path}");
            announce_tool(session, call_id, name, &title, args);
            if let Some(parent) = target.parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            let outcome = tokio::fs::write(&target, content.as_bytes()).await;
            let (ok, output) = match outcome {
                Ok(()) => (true, format!("已写入 {path}（{} 字节）", content.len())),
                Err(error) => (false, format!("写入失败：{error}")),
            };
            session.publish(
                "tool/result",
                json!({ "callId": call_id, "ok": ok, "output": &output, "view": { "kind": "terminal" } }),
            );
            output
        }
        "shell" => {
            let command = args.get("command").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if command.is_empty() {
                return "command 为空。".to_string();
            }
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(120_000)
                .clamp(1_000, 300_000);
            let title = format!("shell {}", preview_text(&command, 40));
            announce_tool(session, call_id, name, &title, args);
            let mut process = tokio::process::Command::new("sh");
            process
                .arg("-c")
                .arg(&command)
                .current_dir(&workspace)
                .kill_on_drop(true);
            let output = tokio::select! {
                _ = cancel.cancelled() => return "用户取消了本轮。".to_string(),
                result = tokio::time::timeout(
                    Duration::from_millis(timeout_ms),
                    process.output(),
                ) => result,
            };
            let (ok, text) = match output {
                Ok(Ok(output)) => {
                    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if !stderr.trim().is_empty() {
                        if !text.ends_with('\n') && !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&stderr);
                    }
                    let code = output.status.code().unwrap_or(-1);
                    (output.status.success(), format!("exit {code}\n{text}"))
                }
                Ok(Err(error)) => (false, format!("执行失败：{error}")),
                Err(_) => (false, format!("命令超时（{} 秒）", timeout_ms / 1000)),
            };
            session.publish(
                "tool/result",
                json!({ "callId": call_id, "ok": ok, "output": &text, "view": { "kind": "terminal", "wrap": true } }),
            );
            text
        }
        other => format!("未知工具 {other}"),
    }
}

async fn run_device_tool(
    session: &Arc<Session>,
    call_id: &str,
    name: &str,
    args: &Value,
) -> String {
    let (method, params, title) = match name {
        "device_state" => ("deviceState", vec![], "device state".to_string()),
        "shizuku_exec" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if command.is_empty() {
                return "命令为空，未执行。".to_string();
            }
            let timeout = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .unwrap_or(60_000)
                .clamp(1_000, 300_000);
            (
                "shizukuExec",
                vec![command.clone(), timeout.to_string()],
                format!("shizuku {command}"),
            )
        }
        "ui_dump" => ("uiDump", vec![], "ui dump".to_string()),
        "ui_click" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            let id = args.get("id").and_then(Value::as_str).unwrap_or("");
            if text.is_empty() && id.is_empty() {
                return "ui_click 需要 text 或 id。".to_string();
            }
            let selector = json!({
                "text": text,
                "id": id,
                "index": args.get("index").and_then(Value::as_u64).unwrap_or(0),
            })
            .to_string();
            ("uiClick", vec![selector], "ui click".to_string())
        }
        "ui_type" => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            ("uiType", vec![text.to_string()], "ui type".to_string())
        }
        "ui_key" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("back")
                .to_string();
            ("uiGlobal", vec![key.clone()], format!("ui key {key}"))
        }
        _ => return "未知设备工具".to_string(),
    };

    announce_tool(session, call_id, name, &title, args);
    let (ok, mut text) = match device_call_async(method, params).await {
        Ok(text) => (true, text),
        Err(error) => (false, format!("设备调用失败：{error}")),
    };
    if text.chars().count() > 40_000 {
        text = text.chars().take(40_000).collect::<String>() + "\n…（已截断）";
    }
    session.publish(
        "tool/result",
        json!({ "callId": call_id, "ok": ok, "output": &text, "view": { "kind": "terminal", "wrap": true } }),
    );
    text
}

#[cfg(target_os = "android")]
async fn device_call_async(method: &'static str, args: Vec<String>) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let refs: Vec<&str> = args.iter().map(String::as_str).collect();
        crate::android::device_call(method, &refs)
    })
    .await
    .map_err(|error| format!("设备调用线程失败：{error}"))?
}

#[cfg(not(target_os = "android"))]
async fn device_call_async(_method: &'static str, _args: Vec<String>) -> Result<String, String> {
    Err("设备能力仅在 Android 上可用".into())
}

#[cfg(test)]
mod approval_tests {
    use super::{approval_decision, Approval};
    use serde_json::json;

    #[test]
    fn classifies_commands() {
        match approval_decision("normal", "shizuku_exec", &json!({"command":"pm uninstall com.nearby.agent"})) {
            Approval::Ask(_) => {}
            _ => panic!("pm uninstall should ask"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"pm uninstall com.android.systemui"})) {
            Approval::Deny(_) => {}
            _ => panic!("system package uninstall should deny"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"ls /sdcard"})) {
            Approval::Allow => {}
            _ => panic!("ls should allow"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"ls /system/bin | head -3"})) {
            Approval::Allow => {}
            _ => panic!("read-only /system should allow"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"rm /system/foo"})) {
            Approval::Ask(_) => {}
            _ => panic!("rm /system should ask"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"ls /system | rm foo"})) {
            Approval::Allow => {}
            _ => panic!("rm without /system path should allow"),
        }
        match approval_decision("normal", "ssh_exec", &json!({"command":"grep \"pm uninstall\" tools.rs"})) {
            Approval::Allow => {}
            _ => panic!("quoted pm uninstall must allow"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"cat x | pm uninstall com.nearby.agent"})) {
            Approval::Ask(_) => {}
            _ => panic!("pipeline pm uninstall should ask"),
        }
        match approval_decision("normal", "shizuku_exec", &json!({"command":"pm install /sdcard/x.apk"})) {
            Approval::Ask(_) => {}
            _ => panic!("pm install should ask"),
        }
        match approval_decision("normal", "ssh_exec", &json!({"command":"Select-String -Path tools.rs -Pattern \"pm install|pm uninstall|settings put\""})) {
            Approval::Allow => {}
            _ => panic!("quoted pipe pattern must allow"),
        }
    }

    #[tokio::test]
    async fn gate_rejects_after_user_denial() {
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("approval-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(crate::store::Store::open(dir.to_str().unwrap()).unwrap());
        let session = Arc::new(crate::session::Session::new("s".into(), "t".into(), store, "chat", ""));
        let _events = session.subscribe(0);
        let cancel = tokio_util::sync::CancellationToken::new();
        let allow = super::approval_gate(&session, "normal", "shizuku_exec", &json!({"command":"ls /sdcard"}), &cancel).await;
        assert!(allow.is_ok(), "{allow:?}");
        let deny = super::approval_gate(&session, "normal", "shizuku_exec", &json!({"command":"pm uninstall com.android.systemui"}), &cancel).await;
        assert!(deny.unwrap_err().contains("安全策略拒绝执行"));

        let waiting = session.clone();
        let cancel2 = cancel.clone();
        let task = tokio::spawn(async move {
            super::approval_gate(&waiting, "normal", "shizuku_exec", &json!({"command":"pm uninstall com.nearby.agent"}), &cancel2).await
        });
        let mut id = String::new();
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            let frames = session.inner.lock().unwrap().frames.clone();
            if let Some(frame) = frames.iter().rev().find(|frame| frame.kind == "host/approval") {
                id = frame.data["approvalId"].as_str().unwrap_or("").to_string();
                break;
            }
        }
        assert!(!id.is_empty());
        assert!(session.resolve_approval(&id, false));
        assert_eq!(task.await.unwrap().unwrap_err(), "用户拒绝执行");
        std::fs::remove_dir_all(dir).ok();
    }
    #[tokio::test]
    async fn task_dispatch_refuses_over_concurrency_limit() {
        use std::sync::Arc;
        let dir = std::env::temp_dir().join(format!("task-limit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = serde_json::json!({
            "dataDir": dir.to_str().unwrap(),
            "workspace": dir.to_str().unwrap(),
            "maxConcurrentChildSessions": 3,
            "apiKey": "test",
        });
        let config = crate::config::Config::from_json(&raw.to_string());
        let store = Arc::new(crate::store::Store::open(dir.to_str().unwrap()).unwrap());
        let hub = Arc::new(crate::session::Hub::new(config, store, None, None));
        let session = hub.create("limit".into());
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut results = Vec::new();
        for index in 0..5 {
            let call = serde_json::json!({
                "id": format!("call{index}"),
                "function": {
                    "name": "task_dispatch",
                    "arguments": format!("{{\"goal\":\"task {index}\"}}"),
                }
            });
            results.push(super::execute_tool(&hub, &session, &call, &cancel).await);
        }
        assert!(results[0].contains("已派发"));
        assert!(results[1].contains("已派发"));
        assert!(results[2].contains("已派发"));
        assert!(results[3].contains("已达并发上限 3"), "{}", results[3]);
        assert!(results[4].contains("已达并发上限 3"), "{}", results[4]);
        std::fs::remove_dir_all(dir).ok();
    }
    #[test]
    fn exact_windows_path_with_quoted_pipes_is_allowed() {
        let command = "Select-String -Path C:\\Code\\Harness\\workspace\\nearby-agent\\agent\\src\\tools.rs -Pattern \"pm install|pm uninstall|settings put\"";
        let decision = approval_decision("normal", "ssh_exec", &json!({"command": command}));
        eprintln!("exact-decision={decision:?}");
        match decision {
            Approval::Allow => {}
            other => panic!("expected Allow, got {other:?}"),
        }
    }
    #[test]
    fn command_summary_is_single_line_and_bounded() {
        let raw = "  echo\tone\n two \u{7}three  ";
        let summary = super::command_summary(raw);
        assert_eq!(summary, "echo one two three");
        let long = "x".repeat(100);
        let summary = super::command_summary(&long);
        assert_eq!(summary.chars().count(), 73);
        assert!(summary.ends_with('…'));
    }}

#[cfg(test)]
mod history_budget_tests {
    use super::*;

    #[test]
    fn history_budget_strips_image_base64_and_caps_output() {
        let image = format!(
            "data:image/png;base64,{}",
            "A".repeat(120_000)
        );
        let messages: Vec<Value> = (0..30)
            .map(|index| {
                json!({
                    "role": "user",
                    "content": [
                        { "type": "text", "text": format!("看图 {index}") },
                        { "type": "image_url", "image_url": { "url": &image } }
                    ]
                })
            })
            .collect();
        let (view, used, _remaining) = bounded_history_messages(&messages, 0, 30, 4_000);
        let serialized = serde_json::to_string(&view).unwrap();
        assert!(used <= 4_000, "used={used}");
        assert!(view.len() < 30, "budget must drop entries: {}", view.len());
        assert!(!serialized.contains("base64,"), "base64 must be stripped");
        assert!(serialized.contains("图片已省略"), "placeholder missing");
        assert!(serialized.contains("消息 idx="), "message idx missing");
    }
}

#[cfg(test)]
mod digest_tests {
    use std::sync::Arc;

    use serde_json::{json, Value};

    use crate::server::{session_digest_value, DigestOptions, DIGEST_MAX_CHARS};
    use crate::session::{Hub, Session};

    fn temp_hub(tag: &str) -> (Arc<Hub>, Arc<Session>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "nearby-digest-{tag}-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = json!({
            "dataDir": dir.to_str().unwrap(),
            "workspace": dir.to_str().unwrap(),
            "apiKey": "test",
        });
        let config = crate::config::Config::from_json(&raw.to_string());
        let store = Arc::new(crate::store::Store::open(dir.to_str().unwrap()).unwrap());
        let hub = Arc::new(Hub::new(config, store, None, None));
        let session = hub.create("digest".into());
        (hub, session, dir)
    }

    /// One segment per user turn, with deliberately long texts so a full dump
    /// would be large.
    fn fill_turns(session: &Arc<Session>, turns: usize, width: usize) {
        for index in 0..turns {
            session.push_message(json!({
                "role": "user",
                "content": format!("第 {index} 个问题：{}", "背景".repeat(width)),
            }));
            session.push_message(json!({
                "role": "assistant",
                "content": format!("第 {index} 个回答：{}", "结论".repeat(width)),
            }));
        }
    }

    #[test]
    fn defaults_to_recent_ten_segments_and_three_recent_messages() {
        let (hub, session, dir) = temp_hub("defaults");
        fill_turns(&session, 62, 2);
        let value = session_digest_value(&hub, &session, &DigestOptions::default());
        assert_eq!(value["segmentTotal"], 62);
        let segments = value["segments"].as_array().unwrap();
        assert_eq!(segments.len(), 10, "default page must be 10 segments");
        assert_eq!(value["segmentsShown"], 10);
        assert_eq!(value["nextNewerOffset"], Value::Null);
        // Default page is 52..62; the previous (older) page starts at 42.
        assert_eq!(value["nextOlderOffset"], 42);
        assert_eq!(value["recentTotal"], 124);
        assert_eq!(value["recent"].as_array().unwrap().len(), 3);
        let note = value["note"].as_str().unwrap();
        assert!(note.contains("segments 共 62 条"), "{note}");
        assert!(note.contains("仅显示最近 10 条"), "{note}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn offset_pages_forward_from_the_requested_segment() {
        let (hub, session, dir) = temp_hub("offset");
        fill_turns(&session, 62, 2);
        let opts = DigestOptions {
            offset: Some(0),
            limit: 5,
            ..DigestOptions::default()
        };
        let value = session_digest_value(&hub, &session, &opts);
        assert_eq!(value["segments"].as_array().unwrap().len(), 5);
        assert_eq!(value["segments"][0]["from"], 1);
        assert_eq!(value["hasOlderSegments"], false);
        assert_eq!(value["hasNewerSegments"], true);
        assert_eq!(value["nextNewerOffset"], 5);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn recent_messages_are_clipped_to_the_default_300_chars() {
        let (hub, session, dir) = temp_hub("recent");
        fill_turns(&session, 4, 2);
        session.push_message(json!({
            "role": "assistant",
            "content": "长".repeat(3_000),
        }));
        let value = session_digest_value(&hub, &session, &DigestOptions::default());
        let recent = value["recent"].as_array().unwrap();
        assert_eq!(recent.len(), 3);
        for item in recent {
            let text = item["text"].as_str().unwrap();
            assert!(
                text.chars().count() <= 300,
                "recent item too long: {}",
                text.chars().count()
            );
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn oversized_digest_degrades_to_a_tiny_summary_with_paging_hint() {
        let (hub, session, dir) = temp_hub("too-large");
        fill_turns(&session, 40, 200);
        let opts = DigestOptions {
            limit: 50,
            recent: 20,
            recent_chars: 600,
            max_chars: 512,
            ..DigestOptions::default()
        };
        let value = session_digest_value(&hub, &session, &opts);
        let text = serde_json::to_string(&value).unwrap();
        assert!(
            text.chars().count() <= 512,
            "fallback must respect the ceiling: {} chars",
            text.chars().count()
        );
        assert_eq!(value["tooLarge"], true);
        assert_eq!(value["segmentTotal"], 40);
        let hint = value["hint"].as_str().unwrap();
        assert!(hint.contains("内容过大，请用 offset / limit 分页"), "{hint}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn configured_budget_shrinks_the_page_instead_of_dumping_everything() {
        let (hub, session, dir) = temp_hub("shrink");
        fill_turns(&session, 40, 200);
        let opts = DigestOptions {
            limit: 50,
            recent: 20,
            recent_chars: 600,
            max_chars: 3_000,
            ..DigestOptions::default()
        };
        let value = session_digest_value(&hub, &session, &opts);
        let text = serde_json::to_string(&value).unwrap();
        let chars = text.chars().count();
        assert!(chars <= 3_000, "digest ignored max_chars: {chars}");
        assert_eq!(value["tooLarge"], false);
        assert_eq!(value["trimmedForBudget"], true);
        assert!(
            value["hint"].as_str().unwrap().contains("offset / limit"),
            "trimmed digest must tell the model how to page"
        );
        assert!(
            value["segments"].as_array().unwrap().len() < 40,
            "page must be trimmed"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn digest_tool_respects_budget_and_default_page() {
        let (hub, session, dir) = temp_hub("tool");
        fill_turns(&session, 62, 2);
        hub.set_main_session(&session.id).unwrap();
        let call = json!({
            "id": "call-digest",
            "function": {
                "name": "session_digest",
                "arguments": format!("{{\"sessionId\":\"{}\"}}", session.id),
            }
        });
        let cancel = tokio_util::sync::CancellationToken::new();
        let output = super::execute_tool(&hub, &session, &call, &cancel).await;
        assert!(
            output.chars().count() <= DIGEST_MAX_CHARS,
            "tool result exceeds digest ceiling: {} chars",
            output.chars().count()
        );
        let value: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(value["segments"].as_array().unwrap().len(), 10);
        assert_eq!(value["segmentTotal"], 62);
        std::fs::remove_dir_all(dir).ok();
    }
}
