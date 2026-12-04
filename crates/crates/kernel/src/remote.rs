//! Remote-computer tools: SSH, the second operating mode next to `device_*`.
//!
//! The phone is the controller. `device_*` drives **this** phone through
//! Shizuku/accessibility; `remote_*` drives **another** computer over plain SSH,
//! which needs no desktop client of this app installed on the far side.
//!
//! | tool | what it does |
//! |------|--------------|
//! | `remote_machines` | list configured machines + credential/host-key/TCP state |
//! | `remote_exec` | run one command, return stdout/stderr/exit code |
//! | `remote_read` | read a remote file over SFTP (capped) |
//! | `remote_write` | overwrite a remote file over SFTP (capped) |
//! | `remote_list` | list a remote directory over SFTP (capped) |
//!
//! Machine metadata comes from the app's Keystore-encrypted `sshMachines`
//! setting over JNI; the private key and password stay in the app-private
//! `.secrets` directory and are read on demand. **No tool ever returns or logs
//! key material.** Host keys use trust-on-first-use: the first fingerprint is
//! recorded and every later mismatch is refused with a readable reason.
//!
//! Every failure explains the cause *and* the next step (check address/port,
//! credential, host key, or start sshd), and every output is clipped to
//! [`OUTPUT_LIMIT_BYTES`] with an explicit truncation note.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use russh::client;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::ChannelMsg;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::llm::ToolSpec;
use crate::tools::ToolOutcome;

pub const REMOTE_EXEC: &str = "remote_exec";
pub const REMOTE_READ: &str = "remote_read";
pub const REMOTE_WRITE: &str = "remote_write";
pub const REMOTE_LIST: &str = "remote_list";
pub const REMOTE_MACHINES: &str = "remote_machines";

/// Every remote tool name, in catalogue order.
pub const REMOTE_TOOLS: &[&str] = &[
    REMOTE_MACHINES,
    REMOTE_EXEC,
    REMOTE_READ,
    REMOTE_WRITE,
    REMOTE_LIST,
];

/// Hard ceiling for the model-visible output of one call.
pub const OUTPUT_LIMIT_BYTES: usize = 8 * 1024;
/// Hard ceiling for one `remote_read` / `remote_write` payload.
pub const MAX_FILE_BYTES: usize = 512 * 1024;
const DEFAULT_READ_BYTES: usize = 64 * 1024;
/// Per-stream read cap before clipping; keeps a runaway command from filling RAM.
const STREAM_READ_CAP: usize = 256 * 1024;
const DEFAULT_EXEC_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_EXEC_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const TCP_PROBE_TIMEOUT: Duration = Duration::from_millis(2500);
const MAX_LIST_ENTRIES: usize = 300;

/// One address for a machine. `label` describes the network path (lan/wan/…).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHost {
    pub label: String,
    pub host: String,
    pub port: u16,
}

/// One configured remote computer. Contains **references** to secrets, never
/// the secret itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMachine {
    pub id: String,
    pub name: String,
    pub user: String,
    pub key_ref: String,
    pub password_ref: String,
    pub hosts: Vec<RemoteHost>,
    pub current: bool,
    pub workspace: String,
}

impl RemoteMachine {
    pub fn endpoint(&self) -> String {
        self.hosts
            .first()
            .map(|host| format!("{}:{}", host.host, host.port))
            .unwrap_or_else(|| "未配置地址".to_string())
    }

    /// One-line credential summary: filenames only, never contents.
    pub fn credential_summary(&self) -> String {
        let mut parts = Vec::new();
        if !self.key_ref.trim().is_empty() {
            parts.push(format!("私钥引用 {}", self.key_ref));
        }
        if !self.password_ref.trim().is_empty() {
            parts.push("密码已配置".to_string());
        }
        if parts.is_empty() {
            "没有凭据（需要私钥或密码）".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

/// Trust-on-first-use host-key store, persisted as a small JSON map.
#[derive(Debug)]
pub struct KnownHosts {
    path: PathBuf,
    entries: Mutex<HashMap<String, String>>,
}

impl KnownHosts {
    fn load(path: impl Into<PathBuf>) -> Arc<Self> {
        let path = path.into();
        let entries = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<HashMap<String, String>>(&text).ok())
            .unwrap_or_default();
        Arc::new(Self {
            path,
            entries: Mutex::new(entries),
        })
    }

    fn get(&self, key: &str) -> Option<String> {
        self.entries
            .lock()
            .map(|entries| entries.get(key).cloned())
            .unwrap_or(None)
    }

    fn record(&self, key: &str, fingerprint: &str) {
        let snapshot = {
            let mut entries = match self.entries.lock() {
                Ok(entries) => entries,
                Err(_) => return,
            };
            entries.insert(key.to_string(), fingerprint.to_string());
            entries.clone()
        };
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(text) = serde_json::to_string_pretty(&snapshot) {
            let _ = std::fs::write(&self.path, text);
        }
    }
}

/// Everything the tools need for one call. Clone is cheap (`KnownHosts` is
/// shared) and keeps the read lock off the async path.
#[derive(Debug, Clone)]
pub struct RemoteConfig {
    pub machines: Vec<RemoteMachine>,
    pub secrets_dir: PathBuf,
    known_hosts: Arc<KnownHosts>,
    /// When true an unknown host key is refused instead of trusted on first use.
    pub strict_host_keys: bool,
}

impl RemoteConfig {
    pub fn empty() -> Self {
        Self {
            machines: Vec::new(),
            secrets_dir: PathBuf::new(),
            known_hosts: KnownHosts::load(std::env::temp_dir().join("dsh-ssh-known-hosts.json")),
            strict_host_keys: false,
        }
    }

    /// Parse the app's `sshMachines` array. A malformed document degrades to
    /// "no machines" instead of failing the Host start.
    pub fn from_settings(
        machines_json: &str,
        secrets_dir: impl Into<PathBuf>,
        known_hosts_path: impl Into<PathBuf>,
    ) -> Self {
        let value: Value = serde_json::from_str(if machines_json.trim().is_empty() {
            "[]"
        } else {
            machines_json
        })
        .unwrap_or(Value::Null);
        let list = value
            .as_array()
            .cloned()
            .or_else(|| {
                value
                    .get("machines")
                    .and_then(Value::as_array)
                    .cloned()
            })
            .unwrap_or_default();
        let strict = value
            .get("strictHostKeys")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        Self {
            machines: list.iter().filter_map(parse_machine).collect(),
            secrets_dir: secrets_dir.into(),
            known_hosts: KnownHosts::load(known_hosts_path),
            strict_host_keys: strict,
        }
    }

    fn machine(&self, requested: Option<&str>) -> Result<&RemoteMachine, String> {
        if self.machines.is_empty() {
            return Err(
                "还没有配置远程电脑。下一步：打开 App 设置 →「远程电脑（SSH）」→ + 添加电脑，\
                 填名称、用户、地址，并导入私钥或填写密码。"
                    .to_string(),
            );
        }
        if let Some(selector) = requested.map(str::trim).filter(|value| !value.is_empty()) {
            if let Some(hit) = self
                .machines
                .iter()
                .find(|machine| machine.id == selector || machine.name == selector)
            {
                return Ok(hit);
            }
            let lowered = selector.to_lowercase();
            if let Some(hit) = self.machines.iter().find(|machine| {
                machine.id.to_lowercase() == lowered || machine.name.to_lowercase() == lowered
            }) {
                return Ok(hit);
            }
            let names: Vec<String> = self
                .machines
                .iter()
                .map(|machine| format!("{}（{}）", machine.name, machine.id))
                .collect();
            return Err(format!(
                "找不到机器「{selector}」。已配置：{}。不传 machine 时使用当前机器。",
                names.join("、")
            ));
        }
        if let Some(hit) = self.machines.iter().find(|machine| machine.current) {
            return Ok(hit);
        }
        Ok(&self.machines[0])
    }
}

fn parse_machine(value: &Value) -> Option<RemoteMachine> {
    let name = value.get("name").and_then(Value::as_str)?.trim();
    let user = value.get("user").and_then(Value::as_str)?.trim();
    if name.is_empty() || user.is_empty() {
        return None;
    }
    let id = value
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(name)
        .to_string();
    let hosts: Vec<RemoteHost> = value
        .get("hosts")
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(parse_host).collect())
        .unwrap_or_default();
    if hosts.is_empty() {
        return None;
    }
    Some(RemoteMachine {
        id: id.clone(),
        name: name.to_string(),
        user: user.to_string(),
        key_ref: value
            .get("keyRef")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        password_ref: value
            .get("passwordRef")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        hosts,
        current: value
            .get("current")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        workspace: value
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

fn parse_host(value: &Value) -> Option<RemoteHost> {
    let host = value.get("host").and_then(Value::as_str)?.trim();
    if host.is_empty() {
        return None;
    }
    let port = value
        .get("port")
        .and_then(Value::as_u64)
        .filter(|port| *port > 0 && *port <= 65535)
        .unwrap_or(22) as u16;
    Some(RemoteHost {
        label: value
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        host: host.to_string(),
        port,
    })
}

/// The SSH half of the tool runtime. Held by [`crate::tools::ToolRuntime`]
/// exactly like `DeviceTools`, but independent: a Host can have either, both,
/// or neither.
#[derive(Debug)]
pub struct RemoteTools {
    shared: Arc<RwLock<RemoteConfig>>,
}

impl RemoteTools {
    pub fn attach(shared: Arc<RwLock<RemoteConfig>>) -> Self {
        Self { shared }
    }

    pub fn specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: REMOTE_MACHINES.to_string(),
                description: "List the configured remote computers (SSH) with credential, host-key and \
                              TCP reachability state. Never prints keys or passwords. Call this first."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {},
                    "required": []
                }),
            },
            ToolSpec {
                name: REMOTE_EXEC.to_string(),
                description: "Run one command on a remote computer over SSH and return stdout, stderr and \
                              the exit code. Output is clipped to 8KB with an explicit note. Use \
                              timeout_ms (default 20000, max 30000) for slow commands."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "machine": { "type": "string", "description": "Machine name or id; omit for the current machine." },
                        "command": { "type": "string", "description": "Command line to run on the remote computer." },
                        "timeout_ms": { "type": "integer", "description": "Timeout in milliseconds (default 20000, max 30000)." }
                    },
                    "required": ["command"]
                }),
            },
            ToolSpec {
                name: REMOTE_READ.to_string(),
                description: "Read a UTF-8 text file from a remote computer over SFTP. Capped at 512KB; \
                              output is clipped to 8KB with an explicit note."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "machine": { "type": "string", "description": "Machine name or id; omit for the current machine." },
                        "path": { "type": "string", "description": "Absolute or remote-relative path." },
                        "max_bytes": { "type": "integer", "description": "Bytes to read (default 65536, max 524288)." }
                    },
                    "required": ["path"]
                }),
            },
            ToolSpec {
                name: REMOTE_WRITE.to_string(),
                description: "Create or overwrite a text file on a remote computer over SFTP (max 512KB)."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "machine": { "type": "string", "description": "Machine name or id; omit for the current machine." },
                        "path": { "type": "string", "description": "Absolute or remote-relative path." },
                        "content": { "type": "string", "description": "Full file contents (UTF-8)." }
                    },
                    "required": ["path", "content"]
                }),
            },
            ToolSpec {
                name: REMOTE_LIST.to_string(),
                description: "List a directory on a remote computer over SFTP: name, type, size and mtime. \
                              Capped at 300 entries with an explicit note."
                    .to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "machine": { "type": "string", "description": "Machine name or id; omit for the current machine." },
                        "path": { "type": "string", "description": "Directory path (default: remote home)." }
                    },
                    "required": []
                }),
            },
        ]
    }

    pub fn execute(&self, name: &str, args: &Value) -> ToolOutcome {
        let config = match self.shared.read() {
            Ok(config) => config.clone(),
            Err(_) => return ToolOutcome::err("远程电脑配置不可用（配置锁已中毒），请重启 Agent。"),
        };
        let machine_arg = args.get("machine").and_then(Value::as_str);
        match name {
            REMOTE_MACHINES => self.remote_machines(&config),
            REMOTE_EXEC => self.remote_exec(&config, machine_arg, args),
            REMOTE_READ => self.remote_read(&config, machine_arg, args),
            REMOTE_WRITE => self.remote_write(&config, machine_arg, args),
            REMOTE_LIST => self.remote_list(&config, machine_arg, args),
            other => ToolOutcome::err(format!("unknown remote tool `{other}`")),
        }
    }

    fn remote_machines(&self, config: &RemoteConfig) -> ToolOutcome {
        if config.machines.is_empty() {
            return ToolOutcome::err(
                "还没有配置远程电脑。下一步：打开 App 设置 →「远程电脑（SSH）」→ + 添加电脑，\
                 填名称、用户、地址，并导入私钥或填写密码。",
            );
        }
        let mut lines = vec![format!(
            "已配置 {} 台远程电脑（配置来自手机 App 的加密设置；密钥/口令不会显示）。",
            config.machines.len()
        )];
        for machine in &config.machines {
            let marker = if machine.current { "* " } else { "  " };
            lines.push(format!(
                "{marker}{}（{}）{}@{}",
                machine.name,
                machine.id,
                machine.user,
                machine.endpoint()
            ));
            lines.push(format!("    凭据：{}", machine.credential_summary()));
            let host_key = machine
                .hosts
                .iter()
                .filter_map(|host| {
                    config
                        .known_hosts
                        .get(&format!("{}:{}", host.host, host.port))
                })
                .next();
            lines.push(match host_key {
                Some(fingerprint) => format!("    主机密钥：{fingerprint}（已记录）"),
                None => "    主机密钥：未记录（首次连接按 TOFU 记录）".to_string(),
            });
            match probe_tcp(machine) {
                Ok(Some((host, ms))) => lines.push(format!(
                    "    连通：TCP 可达 {}:{}（{}ms，未认证；用 remote_exec 验证登录）",
                    host.host, host.port, ms
                )),
                Ok(None) => lines.push(
                    "    连通：TCP 不可达（所有地址均失败；检查地址/端口/sshd）".to_string(),
                ),
                Err(cause) => lines.push(format!("    连通：探测失败（{cause}）")),
            }
        }
        lines.push(
            "下一步：先对目标机器调用 remote_exec（例如 uname -a 或 ver）确认登录，再执行实际操作。"
                .to_string(),
        );
        ToolOutcome::ok(lines.join("\n"))
    }

    fn remote_exec(
        &self,
        config: &RemoteConfig,
        machine_arg: Option<&str>,
        args: &Value,
    ) -> ToolOutcome {
        let command = args
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if command.is_empty() {
            return ToolOutcome::err("command 不能为空");
        }
        let timeout = args
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_EXEC_TIMEOUT)
            .min(MAX_EXEC_TIMEOUT);
        let machine = match config.machine(machine_arg) {
            Ok(machine) => machine.clone(),
            Err(cause) => return ToolOutcome::err(cause),
        };
        let snapshot = Snapshot {
            machine,
            config: config.clone(),
        };
        let result = run_remote("remote_exec", timeout, async move {
            let budget = timeout;
            let outcome = tokio::time::timeout(budget, async {
                let established = connect_machine(&snapshot, budget).await?;
                exec_once(&established.handle, &command)
                    .await
                    .map(|result| (established, result))
            })
            .await;
            match outcome {
                Ok(result) => result,
                Err(_) => Err(format!(
                    "命令超时（{} 秒）。下一步：检查命令是否在等待输入，或用 timeout_ms 增大预算（上限 30 秒）。",
                    budget.as_secs()
                )),
            }
        });
        match result {
            Ok((established, result)) => {
                let mut out = format!(
                    "机器 {}（{}@{}）\n退出码：{}\n",
                    snapshot_name(&established),
                    established.user,
                    established.endpoint,
                    result
                        .exit_status
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "未知".to_string())
                );
                if let Some(note) = &established.host_key_note {
                    out.push_str(&format!("主机密钥：{note}\n"));
                }
                out.push_str("\n--- stdout ---\n");
                out.push_str(&clip(&result.stdout));
                out.push_str("\n--- stderr ---\n");
                out.push_str(&clip(&result.stderr));
                if result.truncated {
                    out.push_str("\n（远端输出超过读取上限，已停止读取）");
                }
                ToolOutcome::ok(out)
            }
            Err(cause) => ToolOutcome::err(cause),
        }
    }

    fn remote_read(
        &self,
        config: &RemoteConfig,
        machine_arg: Option<&str>,
        args: &Value,
    ) -> ToolOutcome {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        if path.is_empty() {
            return ToolOutcome::err("path 不能为空");
        }
        let limit = args
            .get("max_bytes")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .map(|value| value as usize)
            .unwrap_or(DEFAULT_READ_BYTES)
            .min(MAX_FILE_BYTES);
        let machine = match config.machine(machine_arg) {
            Ok(machine) => machine.clone(),
            Err(cause) => return ToolOutcome::err(cause),
        };
        let snapshot = Snapshot {
            machine: machine.clone(),
            config: config.clone(),
        };
        let owner = format!("{}（{}@{}）", machine.name, machine.user, machine.endpoint());
        let path_owned = path.to_string();
        let result = run_remote("remote_read", DEFAULT_IO_TIMEOUT, async move {
            let established = connect_machine(&snapshot, DEFAULT_IO_TIMEOUT).await?;
            let sftp = open_sftp(&established.handle).await?;
            let mut file = sftp
                .open(&path_owned)
                .await
                .map_err(|cause| format!("打开远程文件 {path_owned} 失败：{cause}"))?;
            let size = file
                .metadata()
                .await
                .map(|metadata| metadata.size.unwrap_or(0) as usize)
                .unwrap_or(0);
            let mut data = Vec::new();
            (&mut file)
                .take((limit + 1) as u64)
                .read_to_end(&mut data)
                .await
                .map_err(|cause| format!("读取远程文件失败：{cause}"))?;
            Ok((established, data, size))
        });
        match result {
            Ok((established, mut data, size)) => {
                let truncated_by_limit = data.len() > limit;
                if truncated_by_limit {
                    data.truncate(limit);
                }
                let text = String::from_utf8_lossy(&data).into_owned();
                let mut out = format!(
                    "机器 {owner}\n路径 {path}（{}，共 {} 字节）\n",
                    if truncated_by_limit {
                        format!("只读取前 {}", limit)
                    } else {
                        "全部读取".to_string()
                    },
                    size
                );
                if let Some(note) = &established.host_key_note {
                    out.push_str(&format!("主机密钥：{note}\n"));
                }
                out.push_str("--- content ---\n");
                out.push_str(&clip(&text));
                if truncated_by_limit {
                    out.push_str(&format!(
                        "\n（文件超过 {} 字节上限，仅返回前 {} 字节；需要更多请用 remote_exec 分段读取）",
                        limit, limit
                    ));
                }
                ToolOutcome::ok(out)
            }
            Err(cause) => ToolOutcome::err(cause),
        }
    }

    fn remote_write(
        &self,
        config: &RemoteConfig,
        machine_arg: Option<&str>,
        args: &Value,
    ) -> ToolOutcome {
        let path = args.get("path").and_then(Value::as_str).unwrap_or("").trim();
        if path.is_empty() {
            return ToolOutcome::err("path 不能为空");
        }
        let content = args.get("content").and_then(Value::as_str).unwrap_or("");
        if content.len() > MAX_FILE_BYTES {
            return ToolOutcome::err(format!(
                "内容超过 {} KiB 上限（实际 {} 字节）",
                MAX_FILE_BYTES / 1024,
                content.len()
            ));
        }
        let machine = match config.machine(machine_arg) {
            Ok(machine) => machine.clone(),
            Err(cause) => return ToolOutcome::err(cause),
        };
        let snapshot = Snapshot {
            machine: machine.clone(),
            config: config.clone(),
        };
        let owner = format!("{}（{}@{}）", machine.name, machine.user, machine.endpoint());
        let path_owned = path.to_string();
        let bytes = content.as_bytes().to_vec();
        let len = bytes.len();
        let result = run_remote("remote_write", DEFAULT_IO_TIMEOUT, async move {
            let established = connect_machine(&snapshot, DEFAULT_IO_TIMEOUT).await?;
            let sftp = open_sftp(&established.handle).await?;
            let mut file = sftp
                .open_with_flags(
                    &path_owned,
                    OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                )
                .await
                .map_err(|cause| {
                    format!(
                        "打开远程文件 {path_owned} 失败：{cause}。下一步：确认目录存在（可先用 remote_exec 创建）且用户有写权限。"
                    )
                })?;
            file.write_all(&bytes)
                .await
                .map_err(|cause| format!("写入远程文件失败：{cause}"))?;
            file.flush()
                .await
                .map_err(|cause| format!("flush 远程文件失败：{cause}"))?;
            file.shutdown()
                .await
                .map_err(|cause| format!("关闭远程文件失败：{cause}"))?;
            Ok(established)
        });
        match result {
            Ok(established) => ToolOutcome::ok(format!(
                "机器 {owner}\n已写入 {path}：{len} 字节{}",
                established
                    .host_key_note
                    .map(|note| format!("\n主机密钥：{note}"))
                    .unwrap_or_default()
            )),
            Err(cause) => ToolOutcome::err(cause),
        }
    }

    fn remote_list(
        &self,
        config: &RemoteConfig,
        machine_arg: Option<&str>,
        args: &Value,
    ) -> ToolOutcome {
        let path = args
            .get("path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(".")
            .to_string();
        let machine = match config.machine(machine_arg) {
            Ok(machine) => machine.clone(),
            Err(cause) => return ToolOutcome::err(cause),
        };
        let snapshot = Snapshot {
            machine: machine.clone(),
            config: config.clone(),
        };
        let owner = format!("{}（{}@{}）", machine.name, machine.user, machine.endpoint());
        let path_owned = path.clone();
        let result = run_remote("remote_list", DEFAULT_IO_TIMEOUT, async move {
            let established = connect_machine(&snapshot, DEFAULT_IO_TIMEOUT).await?;
            let sftp = open_sftp(&established.handle).await?;
            let mut entries: Vec<String> = Vec::new();
            let mut total = 0usize;
            let dir = sftp
                .read_dir(&path_owned)
                .await
                .map_err(|cause| format!("列出远程目录 {path_owned} 失败：{cause}"))?;
            for entry in dir {
                total += 1;
                if entries.len() >= MAX_LIST_ENTRIES {
                    continue;
                }
                let metadata = entry.metadata();
                let kind = if metadata.is_dir() {
                    "dir "
                } else if metadata.is_symlink() {
                    "link"
                } else {
                    "file"
                };
                entries.push(format!(
                    "{kind}  {:>10}  {}  {}",
                    metadata.size.unwrap_or(0),
                    metadata.mtime.unwrap_or(0),
                    entry.file_name()
                ));
            }
            entries.sort();
            Ok((established, entries, total))
        });
        match result {
            Ok((established, entries, total)) => {
                let mut out = format!(
                    "机器 {owner}\n目录 {path}（共 {total} 项）\n",
                );
                if let Some(note) = &established.host_key_note {
                    out.push_str(&format!("主机密钥：{note}\n"));
                }
                out.push_str("--- entries (type size mtime name) ---\n");
                out.push_str(&entries.join("\n"));
                if total > MAX_LIST_ENTRIES {
                    out.push_str(&format!(
                        "\n（只列出前 {} 项，共 {} 项；需要更多请用 remote_exec 或缩小目录）",
                        MAX_LIST_ENTRIES, total
                    ));
                }
                ToolOutcome::ok(out)
            }
            Err(cause) => ToolOutcome::err(cause),
        }
    }
}

#[derive(Debug, Clone)]
struct Snapshot {
    machine: RemoteMachine,
    config: RemoteConfig,
}

struct Established {
    handle: client::Handle<ClientHandler>,
    endpoint: String,
    user: String,
    machine_name: String,
    host_key_note: Option<String>,
}

fn snapshot_name(established: &Established) -> &str {
    &established.machine_name
}

#[derive(Debug)]
struct ExecResult {
    stdout: String,
    stderr: String,
    exit_status: Option<u32>,
    truncated: bool,
}

struct ClientHandler {
    known: Arc<KnownHosts>,
    key: String,
    strict: bool,
    rejection: Arc<Mutex<Option<String>>>,
    first_use: Arc<AtomicBool>,
    presented: Arc<Mutex<Option<String>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = server_public_key
            .public_key()
            .fingerprint(HashAlg::Sha256)
            .to_string();
        if let Ok(mut slot) = self.presented.lock() {
            *slot = Some(fingerprint.clone());
        }
        match self.known.get(&self.key) {
            Some(known) if known == fingerprint => Ok(true),
            Some(known) => {
                if let Ok(mut slot) = self.rejection.lock() {
                    *slot = Some(format!(
                        "主机密钥已变更（已记录 {known}，本次 {fingerprint}）。\
                         可能是系统重装或中间人攻击。下一步：核对目标机器指纹；确认无误后删除 \
                         App 私有目录 rhost/ssh-known-hosts.json 中对应条目再连。"
                    ));
                }
                Ok(false)
            }
            None if self.strict => {
                if let Ok(mut slot) = self.rejection.lock() {
                    *slot = Some(format!(
                        "主机密钥未知（{fingerprint}），当前为严格模式，已拒绝。\
                         下一步：确认这是目标机器后关闭严格模式（strictHostKeys=false）或预置指纹。"
                    ));
                }
                Ok(false)
            }
            None => {
                self.known.record(&self.key, &fingerprint);
                self.first_use.store(true, Ordering::SeqCst);
                Ok(true)
            }
        }
    }
}

async fn connect_machine(snapshot: &Snapshot, limit: Duration) -> Result<Established, String> {
    let machine = &snapshot.machine;
    if machine.hosts.is_empty() {
        return Err(format!("机器「{}」没有配置地址。", machine.name));
    }
    let mut errors: Vec<String> = Vec::new();
    for host in &machine.hosts {
        let rejection = Arc::new(Mutex::new(None));
        let first_use = Arc::new(AtomicBool::new(false));
        let presented = Arc::new(Mutex::new(None));
        let handler = ClientHandler {
            known: Arc::clone(&snapshot.config.known_hosts),
            key: format!("{}:{}", host.host, host.port),
            strict: snapshot.config.strict_host_keys,
            rejection: Arc::clone(&rejection),
            first_use: Arc::clone(&first_use),
            presented: Arc::clone(&presented),
        };
        let client_config = Arc::new(client::Config {
            keepalive_interval: Some(Duration::from_secs(15)),
            keepalive_max: 3,
            inactivity_timeout: Some(Duration::from_secs(60)),
            nodelay: true,
            ..Default::default()
        });
        let connect_timeout = limit.min(CONNECT_TIMEOUT);
        let endpoint = format!("{}:{}", host.host, host.port);
        let attempt = tokio::time::timeout(
            connect_timeout,
            client::connect(
                client_config,
                (host.host.as_str(), host.port),
                handler,
            ),
        )
        .await;
        let mut handle = match attempt {
            Err(_) => {
                errors.push(format!(
                    "{endpoint}：连接超时（{connect_timeout:?}）。下一步：检查地址/端口、防火墙，确认 sshd 已启动。"
                ));
                continue;
            }
            Ok(Err(cause)) => {
                if let Some(reason) = rejection.lock().ok().and_then(|slot| slot.clone()) {
                    errors.push(format!("{endpoint}：{reason}"));
                } else {
                    errors.push(format!(
                        "{endpoint}：{}",
                        explain_connect_error(&cause.to_string())
                    ));
                }
                continue;
            }
            Ok(Ok(handle)) => handle,
        };
        match authenticate(&mut handle, machine, &snapshot.config).await {
            Ok(()) => {
                let host_key_note = if first_use.load(Ordering::SeqCst) {
                    presented.lock().ok().and_then(|slot| slot.clone()).map(|fp| {
                        format!("首次连接，已记录指纹 {fp}（TOFU；下次不匹配会拒绝）")
                    })
                } else {
                    None
                };
                return Ok(Established {
                    handle,
                    endpoint,
                    user: machine.user.clone(),
                    machine_name: machine.name.clone(),
                    host_key_note,
                });
            }
            Err(cause) => {
                errors.push(format!("{endpoint}：{cause}"));
            }
        }
    }
    Err(format!(
        "连接机器「{}」失败：\n- {}\n下一步：核对用户/端口/私钥或密码；若主机密钥已变更，按上面的提示先核对指纹。",
        machine.name,
        errors.join("\n- ")
    ))
}

async fn authenticate(
    handle: &mut client::Handle<ClientHandler>,
    machine: &RemoteMachine,
    config: &RemoteConfig,
) -> Result<(), String> {
    let mut failures: Vec<String> = Vec::new();
    if !machine.key_ref.trim().is_empty() {
        match authenticate_key(handle, machine, config).await {
            Ok(()) => return Ok(()),
            Err(cause) => failures.push(format!("公钥：{cause}")),
        }
    }
    if !machine.password_ref.trim().is_empty() {
        match authenticate_password(handle, machine, config).await {
            Ok(()) => return Ok(()),
            Err(cause) => failures.push(format!("密码：{cause}")),
        }
    }
    if failures.is_empty() {
        return Err(format!(
            "没有可用凭据（keyRef 为空或密码未配置）。下一步：在 App 设置里为本机导入私钥，或填写机器密码。\
             当前凭据信息：{}。",
            machine.credential_summary()
        ));
    }
    Err(format!(
        "认证失败（{}）。下一步：核对用户名，以及私钥文件/密码是否属于该远端账号。",
        failures.join("；")
    ))
}

async fn authenticate_key(
    handle: &mut client::Handle<ClientHandler>,
    machine: &RemoteMachine,
    config: &RemoteConfig,
) -> Result<(), String> {
    let path = config.secrets_dir.join(&machine.key_ref);
    let text = std::fs::read_to_string(&path).map_err(|cause| {
        format!(
            "读不到私钥 .secrets/{}（{cause}）。下一步：在设置页「导入/粘贴私钥」。",
            machine.key_ref
        )
    })?;
    let mut key = PrivateKey::from_openssh(&text)
        .map_err(|cause| format!("私钥解析失败（{cause}）。请确认粘贴的是 OpenSSH 私钥全文。"))?;
    if key.is_encrypted() {
        let passphrase = read_passphrase(config, &machine.key_ref).ok_or_else(|| {
            "私钥已加密，但没有 passphrase。下一步：在设置页填写 passphrase 后重新导入。".to_string()
        })?;
        key = key
            .decrypt(passphrase.as_bytes())
            .map_err(|_| "私钥解密失败：passphrase 不正确。".to_string())?;
    }
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(|cause| format!("算法协商失败：{cause}"))?
        .flatten();
    let auth = handle
        .authenticate_publickey(
            machine.user.clone(),
            PrivateKeyWithHashAlg::new(Arc::new(key), hash),
        )
        .await
        .map_err(|cause| format!("公钥认证请求失败：{cause}"))?;
    if auth.success() {
        Ok(())
    } else {
        Err("公钥被拒绝".to_string())
    }
}

async fn authenticate_password(
    handle: &mut client::Handle<ClientHandler>,
    machine: &RemoteMachine,
    config: &RemoteConfig,
) -> Result<(), String> {
    let path = config.secrets_dir.join(&machine.password_ref);
    let password = std::fs::read_to_string(&path)
        .map_err(|cause| format!("读不到密码文件 {cause}（设置页重新填写密码即可修复）"))?;
    let password = password.trim_end_matches(['\r', '\n']).to_string();
    if password.is_empty() {
        return Err("密码为空（设置页重新填写）".to_string());
    }
    let auth = handle
        .authenticate_password(machine.user.clone(), password)
        .await
        .map_err(|cause| format!("密码认证请求失败：{cause}"))?;
    if auth.success() {
        Ok(())
    } else {
        Err("密码被拒绝".to_string())
    }
}

fn read_passphrase(config: &RemoteConfig, key_ref: &str) -> Option<String> {
    let path = config.secrets_dir.join(format!("{key_ref}.meta"));
    let text = std::fs::read_to_string(path).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    value
        .get("passphrase")
        .and_then(Value::as_str)
        .map(str::to_string)
}

async fn exec_once(
    handle: &client::Handle<ClientHandler>,
    command: &str,
) -> Result<ExecResult, String> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|cause| format!("打开 SSH 通道失败：{cause}"))?;
    channel
        .exec(true, command)
        .await
        .map_err(|cause| format!("SSH exec 失败：{cause}"))?;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status = None;
    let mut truncated = false;
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } => {
                if stdout.len() < STREAM_READ_CAP {
                    let room = STREAM_READ_CAP - stdout.len();
                    stdout.extend_from_slice(&data[..data.len().min(room)]);
                    if data.len() > room {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            ChannelMsg::ExtendedData { data, ext } if ext == 1 => {
                if stderr.len() < STREAM_READ_CAP {
                    let room = STREAM_READ_CAP - stderr.len();
                    stderr.extend_from_slice(&data[..data.len().min(room)]);
                    if data.len() > room {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    Ok(ExecResult {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        exit_status,
        truncated,
    })
}

async fn open_sftp(handle: &client::Handle<ClientHandler>) -> Result<SftpSession, String> {
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|cause| format!("打开 SFTP 通道失败：{cause}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|cause| {
            format!(
                "请求 SFTP 子系统失败：{cause}。下一步：确认远端的 sshd 启用了 sftp-server（Linux 通常已启用）。"
            )
        })?;
    SftpSession::new(channel.into_stream())
        .await
        .map_err(|cause| format!("SFTP 初始化失败：{cause}"))
}

fn break_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Clip a string to [`OUTPUT_LIMIT_BYTES`], keeping the head and the tail and
/// saying exactly how much was dropped.
pub fn clip(text: &str) -> String {
    if text.len() <= OUTPUT_LIMIT_BYTES {
        return text.to_string();
    }
    let head_end = break_char_boundary(text, OUTPUT_LIMIT_BYTES * 3 / 4);
    let tail_start = break_char_boundary(text, text.len() - OUTPUT_LIMIT_BYTES / 4);
    let omitted = text.len().saturating_sub(head_end + (text.len() - tail_start));
    format!(
        "{}\n…[输出已截断：省略中间 ~{} 字节；原输出 {} 字节，上限 {} 字节]…\n{}",
        &text[..head_end],
        omitted,
        text.len(),
        OUTPUT_LIMIT_BYTES,
        &text[tail_start..]
    )
}

fn explain_connect_error(cause: &str) -> String {
    let lowered = cause.to_lowercase();
    let next = "下一步：确认地址/端口正确、远端 sshd 已启动、防火墙放行，且手机能访问该网络。";
    if lowered.contains("refused") {
        return format!("主机不可达：端口拒绝连接。{next}");
    }
    if lowered.contains("timed out")
        || lowered.contains("timeout")
        || lowered.contains("deadline")
    {
        return format!("连接超时。{next}");
    }
    if lowered.contains("unreachable")
        || lowered.contains("no route")
        || lowered.contains("failed to lookup")
        || lowered.contains("nodename nor servname")
        || lowered.contains("name or service")
        || lowered.contains("dns")
    {
        return format!("主机不可达：域名解析或网络路由失败。{next}");
    }
    if lowered.contains("reset") || lowered.contains("closed") {
        return format!("连接被远端重置（sshd 拒绝或网络中断）。{next}");
    }
    format!("SSH 连接失败：{cause}。{next}")
}

/// Run one async operation on a fresh current-thread runtime and return its
/// result. Tool calls are synchronous; this is the bridge. A wall-clock guard
/// keeps a stuck DNS/handshake from blocking the kernel forever.
fn run_remote<T, F>(label: &str, limit: Duration, future: F) -> Result<T, String>
where
    T: Send + 'static,
    F: Future<Output = Result<T, String>> + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name(format!("dsh-{label}"))
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(future),
                Err(cause) => Err(format!("无法启动异步运行时：{cause}")),
            };
            let _ = sender.send(result);
        })
        .map_err(|cause| format!("无法启动远程任务线程：{cause}"))?;
    match receiver.recv_timeout(limit + Duration::from_secs(3)) {
        Ok(result) => result,
        Err(_) => Err(format!(
            "{label} 超时（{} 秒）。下一步：确认远端主机在线且命令不会等待交互输入。",
            limit.as_secs()
        )),
    }
}

struct TcpProbe {
    host: RemoteHost,
}

/// TCP-only probe: cheap and does not authenticate. Returns the first reachable
/// address, or `None` when every address failed.
fn probe_tcp(machine: &RemoteMachine) -> Result<Option<(RemoteHost, u128)>, String> {
    let started = std::time::Instant::now();
    let (sender, receiver) = std::sync::mpsc::channel();
    let hosts = machine.hosts.clone();
    std::thread::spawn(move || {
        let result = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()
            .map(|runtime| {
                runtime.block_on(async move {
                    for host in hosts {
                        let target = format!("{}:{}", host.host, host.port);
                        let attempt = tokio::time::timeout(
                            TCP_PROBE_TIMEOUT,
                            tokio::net::TcpStream::connect(target),
                        )
                        .await;
                        if let Ok(Ok(_)) = attempt {
                            return Ok(Some(TcpProbe { host }));
                        }
                    }
                    Ok(None)
                })
            });
        let _ = sender.send(match result {
            Some(value) => value,
            None => Err("无法启动异步运行时".to_string()),
        });
    });
    let guard = TCP_PROBE_TIMEOUT * (machine.hosts.len().max(1) as u32) + Duration::from_secs(2);
    match receiver.recv_timeout(guard) {
        Ok(Ok(Some(probe))) => Ok(Some((probe.host, started.elapsed().as_millis()))),
        Ok(Ok(None)) => Ok(None),
        Ok(Err(cause)) => Err(cause),
        Err(_) => Err("探测超时".to_string()),
    }
}

/// Path to the TOFU store for a Host (also referenced by the JNI layer).
pub fn known_hosts_for(state_dir: &Path) -> PathBuf {
    state_dir.join("ssh-known-hosts.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> RemoteConfig {
        RemoteConfig {
            machines: vec![RemoteMachine {
                id: "m1".into(),
                name: "workstation".into(),
                user: "tester".into(),
                key_ref: "phone_ed25519".into(),
                password_ref: String::new(),
                hosts: vec![RemoteHost {
                    label: "lan".into(),
                    host: "192.0.2.10".into(),
                    port: 22,
                }],
                current: true,
                workspace: String::new(),
            }],
            secrets_dir: std::env::temp_dir(),
            known_hosts: KnownHosts::load(
                std::env::temp_dir().join("dsh-remote-test-known-hosts.json"),
            ),
            strict_host_keys: false,
        }
    }

    #[test]
    fn parses_machines_and_selects_current() {
        let config = RemoteConfig::from_settings(
            r#"[{"id":"a","name":"alpha","user":"me","keyRef":"k",
                 "hosts":[{"label":"lan","host":"203.0.113.1","port":2222}],"current":false},
                {"id":"b","name":"beta","user":"me","passwordRef":"p","hosts":[{"host":"127.0.0.1","port":22}],"current":true}]"#,
            "/tmp/secrets",
            "/tmp/known.json",
        );
        assert_eq!(config.machines.len(), 2);
        assert_eq!(config.machine(None).unwrap().id, "b");
        assert_eq!(config.machine(Some("alpha")).unwrap().id, "a");
        assert!(config.machine(Some("ALPHA")).is_ok());
        assert!(config.machine(Some("missing")).is_err());
        assert_eq!(config.machines[0].hosts[0].port, 2222);
    }

    #[test]
    fn empty_settings_answer_with_next_step() {
        let config = RemoteConfig::empty();
        let error = config.machine(None).expect_err("no machines");
        assert!(error.contains("远程电脑（SSH）"));
    }

    #[test]
    fn clips_large_output_with_explicit_note() {
        let text = "x".repeat(20_000);
        let clipped = clip(&text);
        assert!(clipped.len() < 20_000);
        assert!(clipped.contains("输出已截断"));
        assert!(clipped.contains("20000"));
        assert!(!clip("short").contains("截断"));
    }

    #[test]
    fn connect_errors_are_actionable() {
        assert!(explain_connect_error("Connection refused").contains("端口拒绝"));
        assert!(explain_connect_error("Connection timed out").contains("超时"));
        assert!(explain_connect_error("Network is unreachable").contains("不可达"));
        for message in [
            explain_connect_error("Connection refused"),
            explain_connect_error("Connection timed out"),
            explain_connect_error("Network is unreachable"),
        ] {
            assert!(message.contains("下一步"));
        }
    }

    #[test]
    fn credential_summary_never_contains_secret_material() {
        let machine = &sample_config().machines[0];
        let summary = machine.credential_summary();
        assert!(summary.contains("phone_ed25519"));
        assert!(!summary.to_lowercase().contains("password:"));
    }
}
