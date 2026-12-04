//! Tool runtime: `fs_read`, `fs_write`, `shell`.
//!
//! Every path is confined to the session workspace root: relative paths resolve
//! against it, `..` escapes and absolute paths outside it are rejected. `shell`
//! runs with the workspace root as cwd, captures stdout+stderr, enforces a
//! timeout and a bounded output size.
//!
//! Alias names (`read`, `write`, `bash`, `exec`) are accepted because models
//! reach for them; the canonical DSH-Rust names are the three above.

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::device::{DeviceChannel, DeviceTools, DEVICE_STATUS, DEVICE_TOOLS};
use crate::remote::{RemoteConfig, RemoteTools, REMOTE_TOOLS};
use crate::llm::ToolSpec;

pub const FS_READ: &str = "fs_read";
pub const FS_WRITE: &str = "fs_write";
pub const SHELL: &str = "shell";

const DEFAULT_READ_LIMIT: usize = 400;
const MAX_OUTPUT_BYTES: usize = 16_000;

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub text: String,
    pub is_error: bool,
}

impl ToolOutcome {
    pub fn ok(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: false,
        }
    }

    pub fn err(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            is_error: true,
        }
    }
}

pub struct ToolRuntime {
    root: PathBuf,
    shell_timeout: Duration,
    /// `None` on the desktop and whenever the Android app has no device bridge.
    device: Option<DeviceTools>,
    /// `None` unless the Host was started with a remote-computer (SSH) config.
    remote: Option<RemoteTools>,
}

impl std::fmt::Debug for ToolRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolRuntime")
            .field("root", &self.root)
            .field("shell_timeout", &self.shell_timeout)
            .field("device", &self.device)
            .field("remote", &self.remote)
            .finish()
    }
}

impl ToolRuntime {
    pub fn new(root: impl AsRef<Path>, shell_timeout: Duration) -> std::io::Result<Self> {
        Self::with_device(root, shell_timeout, None)
    }

    /// A runtime that can also run the `device_*` tools through `channel`
    /// (the Android JNI bridge; absent on the desktop).
    pub fn with_device(
        root: impl AsRef<Path>,
        shell_timeout: Duration,
        channel: Option<Arc<dyn DeviceChannel>>,
    ) -> std::io::Result<Self> {
        Self::with_channels(root, shell_timeout, channel, None)
    }

    /// Full constructor: device channel (phone control) **and** remote config
    /// (SSH control of another computer). Either may be absent.
    pub fn with_channels(
        root: impl AsRef<Path>,
        shell_timeout: Duration,
        channel: Option<Arc<dyn DeviceChannel>>,
        remote: Option<Arc<std::sync::RwLock<RemoteConfig>>>,
    ) -> std::io::Result<Self> {
        let root = root.as_ref();
        let root = if root.exists() {
            root.canonicalize()?
        } else {
            fs::create_dir_all(root)?;
            root.canonicalize()?
        };
        Ok(Self {
            root,
            shell_timeout,
            device: channel.map(DeviceTools::attach),
            remote: remote.map(RemoteTools::attach),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The device layer, when this runtime was built with a channel.
    pub fn device(&self) -> Option<&DeviceTools> {
        self.device.as_ref()
    }

    /// The `tools` array advertised to the model (OpenAI function schema).
    /// Includes every `device_*` tool only when a device bridge is attached.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs = Self::base_specs();
        if self.device.is_some() {
            specs.extend(DeviceTools::specs());
        }
        if self.remote.is_some() {
            specs.extend(RemoteTools::specs());
        }
        specs
    }

    /// The desktop tool set (`fs_read` / `fs_write` / `shell`).
    pub fn base_specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: FS_READ.into(),
                description: "Read a UTF-8 text file from the session workspace.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root." },
                        "offset": { "type": "integer", "description": "1-based first line to read." },
                        "limit": { "type": "integer", "description": "Maximum number of lines (default 400)." }
                    },
                    "required": ["path"]
                }),
            },
            ToolSpec {
                name: FS_WRITE.into(),
                description: "Create or overwrite a UTF-8 text file in the session workspace.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "Path relative to the workspace root." },
                        "content": { "type": "string", "description": "Full file contents." }
                    },
                    "required": ["path", "content"]
                }),
            },
            ToolSpec {
                name: SHELL.into(),
                description: "Run a shell command in the session workspace and return its output.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": { "type": "string", "description": "Command line to run." },
                        "timeout_ms": { "type": "integer", "description": "Timeout in milliseconds (default 10000)." }
                    },
                    "required": ["command"]
                }),
            },
        ]
    }

    /// Resolve a model-supplied path inside the workspace root.
    pub fn resolve(&self, raw: &str) -> Result<PathBuf, ToolOutcome> {
        if raw.trim().is_empty() {
            return Err(ToolOutcome::err("path must not be empty"));
        }
        let candidate = Path::new(raw);
        let candidate = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.root.join(candidate)
        };
        if let Some(escape) = escape_of(&candidate) {
            if !candidate.starts_with(&self.root) {
                return Err(ToolOutcome::err(format!(
                    "path escapes the workspace root ({escape})"
                )));
            }
        }
        // Normalise `..` components lexically so a non-existent target can still
        // be checked before it is created.
        let mut normalised = PathBuf::new();
        for component in candidate.components() {
            match component {
                Component::ParentDir => {
                    normalised.pop();
                }
                Component::CurDir => {}
                other => normalised.push(other.as_os_str()),
            }
        }
        if !normalised.starts_with(&self.root) {
            return Err(ToolOutcome::err(format!(
                "path {} escapes the workspace root {}",
                normalised.display(),
                self.root.display()
            )));
        }
        Ok(normalised)
    }

    pub fn execute(&self, name: &str, arguments: &str) -> ToolOutcome {
        let args: Value = if arguments.trim().is_empty() {
            json!({})
        } else {
            match serde_json::from_str(arguments) {
                Ok(value) => value,
                Err(cause) => {
                    return ToolOutcome::err(format!("arguments are not valid JSON: {cause}"))
                }
            }
        };
        match name {
            FS_READ | "read" => self.fs_read(&args),
            FS_WRITE | "write" => self.fs_write(&args),
            SHELL | "bash" | "exec" => self.shell(&args),
            other if DEVICE_TOOLS.contains(&other) || other == DEVICE_STATUS => {
                match &self.device {
                    Some(device) => device.execute(other, &args),
                    None => ToolOutcome::err(format!(
                        "`{other}` 需要 Android 设备桥，但当前 Host 没有设备后端（桌面构建或 App 内部桥未安装）。\
                         手机端请确认 App 运行在 :agent 进程且 DeviceBridge 可用。"
                    )),
                }
            }
            other if REMOTE_TOOLS.contains(&other) => match &self.remote {
                Some(remote) => remote.execute(other, &args),
                None => ToolOutcome::err(format!(
                    "`{other}` 需要远程电脑（SSH）配置，但当前 Host 没有加载 sshMachines。\
                     下一步：在 App 设置 →「远程电脑（SSH）」添加机器后重启 Agent。"
                )),
            },
            other => ToolOutcome::err(format!("unknown tool `{other}`")),
        }
    }

    fn fs_read(&self, args: &Value) -> ToolOutcome {
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let path = match self.resolve(raw_path) {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        let content = match fs::read_to_string(&path) {
            Ok(content) => content,
            Err(cause) => return ToolOutcome::err(format!("{}: {cause}", path.display())),
        };
        let offset = args
            .get("offset")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or(1) as usize;
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or(DEFAULT_READ_LIMIT as u64) as usize;
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let start = (offset - 1).min(total);
        let end = (start + limit).min(total);
        let mut body = String::new();
        for (index, line) in lines[start..end].iter().enumerate() {
            body.push_str(&format!("{:>5}| {line}\n", start + index + 1));
        }
        if end < total {
            body.push_str(&format!(
                "… truncated: {end} of {total} lines (use offset/limit)\n"
            ));
        }
        let mut out = format!("{} ({total} lines)\n{body}", path.display());
        truncate(&mut out);
        ToolOutcome::ok(out)
    }

    fn fs_write(&self, args: &Value) -> ToolOutcome {
        let raw_path = args.get("path").and_then(Value::as_str).unwrap_or("");
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        let path = match self.resolve(raw_path) {
            Ok(path) => path,
            Err(outcome) => return outcome,
        };
        if let Some(parent) = path.parent() {
            if let Err(cause) = fs::create_dir_all(parent) {
                return ToolOutcome::err(format!("{}: {cause}", parent.display()));
            }
        }
        match fs::write(&path, content) {
            Ok(()) => ToolOutcome::ok(format!(
                "wrote {} bytes to {}",
                content.as_bytes().len(),
                path.display()
            )),
            Err(cause) => ToolOutcome::err(format!("{}: {cause}", path.display())),
        }
    }

    fn shell(&self, args: &Value) -> ToolOutcome {
        let command = args.get("command").and_then(Value::as_str).unwrap_or("");
        if command.trim().is_empty() {
            return ToolOutcome::err("command must not be empty");
        }
        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map(Duration::from_millis)
            .unwrap_or(self.shell_timeout);
        // Capture through temp files, not pipes: a timed-out command can leave a
        // grandchild holding the pipe open, which would block the read forever.
        let stamp = unique_stamp();
        let out_path = std::env::temp_dir().join(format!("dsh-shell-{stamp}.out"));
        let err_path = std::env::temp_dir().join(format!("dsh-shell-{stamp}.err"));
        let out_file = match fs::File::create(&out_path) {
            Ok(file) => file,
            Err(cause) => return ToolOutcome::err(format!("cannot create output file: {cause}")),
        };
        let err_file = match fs::File::create(&err_path) {
            Ok(file) => file,
            Err(cause) => {
                let _ = fs::remove_file(&out_path);
                return ToolOutcome::err(format!("cannot create output file: {cause}"));
            }
        };
        let mut builder = if cfg!(windows) {
            let mut builder = Command::new("cmd");
            builder.arg("/C").arg(command);
            builder
        } else {
            let mut builder = Command::new("sh");
            builder.arg("-c").arg(command);
            builder
        };
        builder
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(out_file))
            .stderr(Stdio::from(err_file));
        let mut child = match builder.spawn() {
            Ok(child) => child,
            Err(cause) => {
                let _ = fs::remove_file(&out_path);
                let _ = fs::remove_file(&err_path);
                return ToolOutcome::err(format!("failed to spawn shell: {cause}"));
            }
        };
        let started = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {
                    if started.elapsed() >= timeout {
                        let _ = child.kill();
                        let _ = child.wait();
                        break None;
                    }
                    sleep(Duration::from_millis(10));
                }
                Err(cause) => {
                    let _ = fs::remove_file(&out_path);
                    let _ = fs::remove_file(&err_path);
                    return ToolOutcome::err(format!("wait failed: {cause}"));
                }
            }
        };
        let stdout = fs::read_to_string(&out_path).unwrap_or_default();
        let stderr = fs::read_to_string(&err_path).unwrap_or_default();
        let _ = fs::remove_file(&out_path);
        let _ = fs::remove_file(&err_path);
        let mut out = String::new();
        if !stdout.is_empty() {
            out.push_str(&stdout);
        }
        if !stderr.is_empty() {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("[stderr] ");
            out.push_str(&stderr);
        }
        match status {
            None => {
                truncate(&mut out);
                ToolOutcome::err(format!(
                    "command timed out after {} ms\n{out}",
                    timeout.as_millis()
                ))
            }
            Some(status) => {
                if !status.success() {
                    if out.trim().is_empty() {
                        out = format!("command exited with {status}");
                    }
                    truncate(&mut out);
                    ToolOutcome::err(out)
                } else {
                    if out.trim().is_empty() {
                        out = "(no output)".to_string();
                    }
                    truncate(&mut out);
                    ToolOutcome::ok(out)
                }
            }
        }
    }
}

fn unique_stamp() -> String {
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{nanos}-{counter}", std::process::id())
}

fn escape_of(path: &Path) -> Option<String> {
    let mut depth: isize = 0;
    for component in path.components() {
        match component {
            Component::ParentDir => depth -= 1,
            Component::Normal(_) => depth += 1,
            Component::RootDir | Component::Prefix(_) => depth = 0,
            Component::CurDir => {}
        }
    }
    (depth < 0).then(|| format!("unbalanced `..` (depth {depth})"))
}

fn truncate(text: &mut String) {
    if text.len() > MAX_OUTPUT_BYTES {
        let mut cut = MAX_OUTPUT_BYTES;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        let dropped = text.len() - cut;
        text.truncate(cut);
        text.push_str(&format!("\n… truncated {dropped} bytes"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn workspace() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dsh-kernel-tools-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn write_then_read_round_trips_line_numbers() {
        let root = workspace();
        let runtime = ToolRuntime::new(&root, Duration::from_secs(5)).unwrap();
        let written = runtime.execute(FS_WRITE, r#"{"path":"notes/a.txt","content":"one\ntwo\nthree\n"}"#);
        assert!(!written.is_error, "{}", written.text);
        let read = runtime.execute(FS_READ, r#"{"path":"notes/a.txt","limit":2}"#);
        assert!(!read.is_error, "{}", read.text);
        assert!(read.text.contains("    1| one"), "{}", read.text);
        assert!(read.text.contains("    2| two"), "{}", read.text);
        assert!(read.text.contains("truncated"), "{}", read.text);
        assert_eq!(fs::read_to_string(root.join("notes/a.txt")).unwrap(), "one\ntwo\nthree\n");
    }

    #[test]
    fn paths_cannot_escape_the_workspace() {
        let root = workspace();
        let runtime = ToolRuntime::new(&root, Duration::from_secs(5)).unwrap();
        let escape = runtime.execute(FS_READ, r#"{"path":"../../etc/passwd"}"#);
        assert!(escape.is_error);
        assert!(escape.text.contains("escapes"), "{}", escape.text);

        let absolute = runtime.execute(
            FS_READ,
            &json!({ "path": if cfg!(windows) { "C:\\Windows\\win.ini" } else { "/etc/passwd" } }).to_string(),
        );
        assert!(absolute.is_error, "absolute path outside root must be rejected");
    }

    #[test]
    fn shell_captures_output_and_reports_failures() {
        let root = workspace();
        let runtime = ToolRuntime::new(&root, Duration::from_secs(5)).unwrap();
        let command = if cfg!(windows) { "echo hello" } else { "printf hello" };
        let ok = runtime.execute(SHELL, &json!({ "command": command }).to_string());
        assert!(!ok.is_error, "{}", ok.text);
        assert!(ok.text.contains("hello"), "{}", ok.text);

        let failed = runtime.execute(SHELL, r#"{"command":"exit 3"}"#);
        assert!(failed.is_error, "{}", failed.text);
    }

    #[test]
    fn shell_times_out() {
        let root = workspace();
        let runtime = ToolRuntime::new(&root, Duration::from_millis(200)).unwrap();
        let command = if cfg!(windows) { "ping -n 10 127.0.0.1 >nul" } else { "sleep 5" };
        let started = Instant::now();
        let outcome = runtime.execute(SHELL, &json!({ "command": command }).to_string());
        assert!(outcome.is_error, "{}", outcome.text);
        assert!(outcome.text.contains("timed out"), "{}", outcome.text);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn unreadable_and_unknown_tools_report_errors() {
        let root = workspace();
        let runtime = ToolRuntime::new(&root, Duration::from_secs(5)).unwrap();
        let missing = runtime.execute(FS_READ, r#"{"path":"nope.txt"}"#);
        assert!(missing.is_error);
        let unknown = runtime.execute("teleport", "{}");
        assert!(unknown.is_error);
        assert!(unknown.text.contains("unknown tool"));
        let bad_json = runtime.execute(FS_READ, "{not json");
        assert!(bad_json.is_error);
        assert!(bad_json.text.contains("valid JSON"));
    }
}
