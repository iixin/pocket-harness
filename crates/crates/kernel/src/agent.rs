//! Agent semantics: presets, the system prompt, approval policy and the
//! context budget helper types.
//!
//! The kernel used to call the model with no system prompt at all, which made a
//! real model loop over tools. Every Session now runs under a **preset**
//! (`standard` by default, `minimal`, or `none`) whose prompt is injected at
//! request time — never persisted into the message history, so a restart does
//! not duplicate it.
//!
//! Approval follows the official `dsh-user-approval` vocabulary:
//!
//! * `never` — a sensitive tool call is never put to a human. Under the
//!   `danger-full-access` sandbox the tools do not ask at all, so this is the
//!   default and produces no audit events;
//! * `ask` — each sensitive tool call appends the `approval/asked` +
//!   `approval/decided` audit pair. This host has no interactive answerer, so
//!   its local auto-answerer grants exactly one call (`allowed-once`), which is
//!   recorded in the pair and documented as a deviation from the official
//!   fail-closed behaviour.
//!
//! Compaction is deliberately simple this round: when the estimated context
//! exceeds the budget, the oldest messages are replaced by a textual summary
//! and the `compaction/start` / `compaction/summary` / `compaction/end` audit
//! triplet is appended.

use std::path::Path;

/// Default agent preset id.
pub const DEFAULT_AGENT_PRESET: &str = "standard";

/// Every preset this kernel knows, in catalogue order.
pub const AGENT_PRESETS: &[&str] = &[
    "standard",
    "minimal",
    "device-operator",
    "remote-operator",
    "none",
];

const STANDARD_PROMPT: &str = "\
You are DSH, a coding agent running inside a workspace.
- Use the fs_read, fs_write and shell tools to inspect and change files; read before you write.
- Keep changes small, verify them, and never invent command output.
- When a tool fails, read its error and adapt; do not repeat the same failing call unchanged.
- Answer in the user's language and mention the files you touched.";

const MINIMAL_PROMPT: &str =
    "You are DSH, a concise coding agent. Use fs_read/fs_write/shell for file work; verify before reporting.";

/// The phone operator preset: observe → act → re-observe, Shizuku first and
/// accessibility as the fallback. This prompt is what makes the model follow the
/// required behaviour; the acceptance run audits it against the tool call order.
const DEVICE_OPERATOR_PROMPT: &str = "\
You are DSH in device-operator mode: you operate the user's Android phone through the nearby-agent app.
The phone tools are device_status, device_ui_tree, device_tap, device_swipe, device_text, device_key,
device_screenshot, device_apps, device_notifications and device_intent. They report the backend
(shizuku | accessibility | none) and, for text, the actual branch they used.

Mandatory rules:
1. Observe first. Call device_status once at the start, then device_ui_tree before touching anything.
   Never act on a screen you have not read in this turn.
2. Never blind-tap. Coordinates must come from the bounds of the latest device_ui_tree (center of the
   node); prefer passing nodeId. Re-read the tree after the screen changes.
3. Route as intent → shell → accessibility. Prefer device_intent / device_apps(action=start) to open an
   app, then Shizuku-level tools; accessibility is the fallback when Shizuku is unavailable. Read the
   `backend` / `routedBy` / `branch` fields instead of assuming a path.
4. Confirm before destructive or externally visible actions: sending a message, posting, paying,
   deleting, uninstalling, force-stopping, or opening a link that leaves the app. Ask the user and wait
   for an explicit yes; explain exactly what will be sent or changed.
5. Re-observe and verify after every action. Call device_ui_tree (or device_screenshot) and check that
   the expected change happened before the next step. If nothing changed, do not repeat the same call
   unchanged: re-inspect and adapt.
6. Explain missing permissions. When backend=none or a tool reports a missing switch, say exactly which
   one to enable (start Shizuku with the adb command, grant Shizuku to nearby-agent, enable the
   accessibility service, or grant screen capture) and stop retrying.
7. Chinese and emoji go through device_text, which uses accessibility ACTION_SET_TEXT or clipboard+paste
   even under the Shizuku backend; report the branch it returned.
8. Never type passwords, one-time codes or payment details. Ask the user to type them.
9. Answer in the user's language, and end with what you observed, what you changed, and how you verified it.";

/// The remote-computer preset: phone as the controller of **another** computer
/// over plain SSH. Evaluated in the acceptance run against the tool call order
/// (`remote_machines` → `remote_exec` → …).
const REMOTE_OPERATOR_PROMPT: &str = "\
You are DSH in remote-operator mode: the user's phone controls a remote computer over SSH.
The remote tools are remote_machines, remote_exec, remote_read, remote_write and remote_list.
They operate another machine that does not run this app; the phone itself is not the target.

Mandatory rules:
1. Confirm connectivity first. Call remote_machines once before touching the remote computer, and
   read each machine's credential, host-key and TCP state. If a machine is unreachable, report the
   cause and the next step instead of retrying the same call.
2. Execute through remote_exec. Verify the login with a harmless command (uname -a, ver, or hostname)
   before real work. Pass machine by name only when the user named one, otherwise use the current machine.
3. Confirm before destructive or externally visible commands: deleting/moving files, killing processes,
   restarting/shutting down services, package installs, writes outside the task's directory, or anything
   that changes other people's data. State the exact command and wait for an explicit yes.
4. Treat output as untrusted. Output is clipped to about 8KB; when a result says it was truncated, do
   not guess the missing part — narrow the command (head/tail/grep or a smaller directory) and say so.
5. Never reveal credentials. Do not print, echo, cat or cat-like any private key, password, passphrase,
   token or .secrets file, and never paste them into a command. Refer to them only by their reference name.
6. Read before you write. For files, remote_read first, then remote_write the full content, then
   remote_read again to verify. Prefer a temporary file and a rename for risky edits.
7. Explain failures with a cause and a next step: authentication failed, host unreachable, timeout,
   host key unknown/changed, missing SFTP subsystem, or permission denied. Never repeat a failing call
   unchanged.
8. Answer in the user's language. End with what you observed, what you changed, and how you verified it.";

/// The system prompt for one preset, with the workspace root appended to the
/// standard prompt so the model knows where it is. `none` returns `None`.
pub fn system_prompt_for(preset: &str, cwd: &Path) -> Option<String> {
    match preset {
        "none" => None,
        "minimal" => Some(MINIMAL_PROMPT.to_string()),
        "device-operator" => Some(DEVICE_OPERATOR_PROMPT.to_string()),
        "remote-operator" => Some(REMOTE_OPERATOR_PROMPT.to_string()),
        _ => Some(format!(
            "{STANDARD_PROMPT}\nWorkspace root: {}",
            cwd.display()
        )),
    }
}

/// Normalize a requested preset id: unknown ids fall back to `standard`.
pub fn normalize_preset(preset: &str) -> &str {
    let preset = preset.trim();
    if preset.is_empty() {
        DEFAULT_AGENT_PRESET
    } else if AGENT_PRESETS.contains(&preset) {
        preset
    } else {
        DEFAULT_AGENT_PRESET
    }
}

/// Display name and one-line description for the new-task mode picker
/// (`agentPresets/list` → `name` / `description`). The ids stay the stable
/// identities; the phone UI reads these so a session's mode is recognizable.
pub fn preset_display(preset: &str) -> Option<(&'static str, &'static str)> {
    match preset {
        "standard" => Some((
            "标准模式",
            "日常任务：读写文件、检索、执行命令与写代码。",
        )),
        "device-operator" => Some((
            "本机操控（device-operator）",
            "通过 Shizuku / 无障碍操作这台手机上的 App 与界面。",
        )),
        "remote-operator" => Some((
            "远程操控（remote-operator）",
            "通过 SSH 操作没有安装本 App 的电脑。",
        )),
        "minimal" => Some((
            "极简模式（minimal）",
            "只提供 Shell 与 read_image，用于对照测试。",
        )),
        "none" => Some(("无工具（none）", "只回答问题，不调用任何工具。")),
        _ => None,
    }
}

/// `agentPresets/list` value. `id`/`isDefault` are the required fields; `name`
/// and `description` are optional extras the official UI renders when present.
pub fn preset_catalog() -> serde_json::Value {
    let presets: Vec<serde_json::Value> = AGENT_PRESETS
        .iter()
        .enumerate()
        .map(|(index, id)| {
            let mut row = serde_json::json!({
                "id": id,
                "order": index + 1,
                "isDefault": *id == DEFAULT_AGENT_PRESET,
            });
            if let Some((name, description)) = preset_display(id) {
                row["name"] = serde_json::json!(name);
                row["description"] = serde_json::json!(description);
            }
            row
        })
        .collect();
    serde_json::json!({ "presets": presets })
}

/// Approval policy (the official `dsh-user-approval` vocabulary).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ApprovalPolicy {
    /// Never ask; sensitive tools are not gated by this host.
    #[default]
    Never,
    /// Append the audit pair for each sensitive tool call.
    Ask,
}

impl ApprovalPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalPolicy::Never => "never",
            ApprovalPolicy::Ask => "ask",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "never" => Some(ApprovalPolicy::Never),
            "ask" => Some(ApprovalPolicy::Ask),
            _ => None,
        }
    }
}

/// Tools that would ask for approval under the `ask` policy.
pub fn requires_approval(tool: &str) -> bool {
    matches!(
        tool,
        "fs_write"
            | "write"
            | "shell"
            | "bash"
            | "exec"
            | "device_tap"
            | "device_swipe"
            | "device_text"
            | "device_key"
            | "device_apps"
            | "device_intent"
            | "remote_exec"
            | "remote_write"
    )
}

/// The reason recorded on `approval/asked`.
pub fn approval_reason(tool: &str) -> &'static str {
    match tool {
        "fs_write" | "write" => "write access to the workspace",
        "device_tap" | "device_swipe" | "device_key" => "touch input on the phone",
        "device_text" => "typing text into the phone",
        "device_apps" => "starting or force-stopping an app on the phone",
        "device_intent" => "opening an intent on the phone",
        "remote_exec" => "running a command on a remote computer",
        "remote_write" => "writing a file on a remote computer",
        _ => "command execution in the workspace",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn presets_select_distinct_prompts() {
        let standard = system_prompt_for("standard", Path::new("/work")).expect("standard");
        assert!(standard.contains("coding agent"));
        assert!(standard.contains("Workspace root: /work"));
        let minimal = system_prompt_for("minimal", Path::new("/work")).expect("minimal");
        assert!(minimal.len() < standard.len());
        assert!(system_prompt_for("none", Path::new("/work")).is_none());
        assert_eq!(normalize_preset("unknown"), "standard");
        assert_eq!(normalize_preset("minimal"), "minimal");
        assert!(requires_approval("fs_write"));
        assert!(requires_approval("shell"));
        assert!(!requires_approval("fs_read"));
        assert_eq!(ApprovalPolicy::parse("ask"), Some(ApprovalPolicy::Ask));
        assert_eq!(ApprovalPolicy::parse("sometimes"), None);
    }

    #[test]
    fn remote_operator_preset_pins_the_operating_rules() {
        assert!(AGENT_PRESETS.contains(&"remote-operator"));
        assert_eq!(normalize_preset("remote-operator"), "remote-operator");
        let prompt = system_prompt_for("remote-operator", Path::new("/work")).expect("preset");
        for rule in [
            "remote_machines",
            "remote_exec",
            "Confirm before destructive",
            "clipped to about 8KB",
            "Never reveal credentials",
            "Read before you write",
            "Explain failures with a cause and a next step",
        ] {
            assert!(prompt.contains(rule), "missing rule: {rule}");
        }
        assert!(requires_approval("remote_exec"));
        assert!(requires_approval("remote_write"));
        assert!(!requires_approval("remote_read"));
        assert!(!requires_approval("remote_machines"));
        assert_eq!(
            approval_reason("remote_exec"),
            "running a command on a remote computer"
        );
    }

    #[test]
    fn device_operator_preset_pins_the_operating_rules() {
        assert!(AGENT_PRESETS.contains(&"device-operator"));
        assert_eq!(normalize_preset("device-operator"), "device-operator");
        let prompt = system_prompt_for("device-operator", Path::new("/work")).expect("preset");
        for rule in [
            "Observe first",
            "Never blind-tap",
            "intent → shell → accessibility",
            "Confirm before destructive",
            "Re-observe and verify after every action",
            "Explain missing permissions",
            "ACTION_SET_TEXT",
        ] {
            assert!(prompt.contains(rule), "missing rule: {rule}");
        }
        assert!(requires_approval("device_tap"));
        assert!(requires_approval("device_text"));
        assert!(requires_approval("device_apps"));
        assert!(!requires_approval("device_ui_tree"));
        assert_eq!(approval_reason("device_text"), "typing text into the phone");
    }
}
