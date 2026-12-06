use std::env;

use serde_json::Value;

pub const DEFAULT_BASE_URL: &str = "https://dashscope.aliyuncs.com/compatible-mode/v1";
pub const DEFAULT_MODEL: &str = "qwen-flash";

/// Fixed EasyTier ("mesh") port. Desktop discovery scans this port on
/// `10.144.0.0/24`, so keep it in sync with `MeshAddress.PORT` on Android.
pub const DEFAULT_MESH_PORT: u16 = 17873;

#[derive(Clone)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub private_key: String,
    pub passphrase: String,
    pub password: String,
    pub jump: Option<std::sync::Arc<SshConfig>>,
    pub hosts: Vec<MachineHost>,
}

impl SshConfig {
    pub fn label(&self) -> String {
        let base = format!("{}@{}:{}", self.user, self.host, self.port);
        match &self.jump {
            Some(jump) => format!("{base} via {}@{}", jump.user, jump.host),
            None => base,
        }
    }

    pub fn has_credentials(&self) -> bool {
        !self.private_key.trim().is_empty() || !self.password.is_empty()
    }
}

#[derive(Clone)]
pub struct MachineHost {
    pub label: String,
    pub host: String,
    pub port: u16,
}

/// One computer that completed the pairing handshake. Persisted on Android in
/// the Keystore-encrypted pairing config; a fresh agent process loads it back so
/// `/api/device.paired` survives restarts.
#[derive(Clone, Debug)]
pub struct PairedDevice {
    pub addr: String,
    pub paired_at: u64,
}

#[derive(Clone)]
pub struct MachineConfig {
    pub id: String,
    pub name: String,
    pub hosts: Vec<MachineHost>,
    pub user: String,
    pub key_ref: String,
    pub password_ref: String,
    pub platform: String,
    pub shell: String,
    pub workspace: String,
}

impl MachineConfig {
    pub fn to_ssh_config(&self, data_dir: &str) -> Result<SshConfig, String> {
        let first = self.hosts.first().ok_or_else(|| format!("机器 {} 没有地址", self.name))?;
        let secret_dir = std::path::Path::new(data_dir).join(".secrets");
        let key_path = secret_dir.join(&self.key_ref);
        let private_key = std::fs::read_to_string(&key_path).map_err(|error| {
            format!(
                "机器 {} 的密钥 {} 不可读：{error}",
                self.name,
                key_path.display()
            )
        })?;
        let meta_path = secret_dir.join(format!("{}.meta", self.key_ref));
        let meta = std::fs::read_to_string(&meta_path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({}));
        let passphrase = meta
            .get("passphrase")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let password = if self.password_ref.trim().is_empty() {
            String::new()
        } else {
            let path = secret_dir.join(self.password_ref.trim());
            std::fs::read_to_string(&path)
                .map_err(|error| {
                    format!(
                        "机器 {} 的密码引用 {} 不可读：{error}",
                        self.name,
                        path.display()
                    )
                })?
                .trim_end_matches(['\n', '\r'])
                .to_string()
        };
        Ok(SshConfig {
            host: first.host.clone(),
            port: first.port,
            user: self.user.clone(),
            private_key,
            passphrase,
            password,
            jump: None,
            hosts: self.hosts.clone(),
        })
    }
}

#[derive(Clone)]
pub struct Config {
    pub api_key: String,
    pub base_url: String,
    pub model: String,
    pub protocol: String,
    pub host: String,
    pub port: u16,
    pub web_dir: String,
    pub data_dir: String,
    pub workspace: String,
    pub snapshot_dir: String,
    pub remote_workspace: String,
    pub remote_command: String,
    pub remote_timeout_secs: u64,
    pub context_window: u64,
    pub repair_model: String,
    pub approval_mode: String,
    pub turn_token_budget: u64,
    pub tool_output_chars: u64,
    pub max_concurrent_child_sessions: u64,
    pub resume_interrupted: String,
    pub machines: Vec<MachineConfig>,
    /// EasyTier listener: off by default, fixed port, bind address of the
    /// EasyTier interface when available (else `0.0.0.0`).
    pub mesh_enabled: bool,
    pub mesh_port: u16,
    pub mesh_bind: String,
    /// Stable discovery identity shown by `GET /api/device` on the mesh port.
    pub device_id: String,
    pub device_name: String,
    /// Long-term pairing token: generated once by Android (`SettingsStore`),
    /// kept across agent restarts, and rotated only by an explicit "unpair all".
    /// Empty on desktop builds.
    pub pair_token: String,
    /// Computers that already completed `POST /api/pair/claim`.
    pub paired_devices: Vec<PairedDevice>,
    /// Whether the in-process Rust Host is enabled. The Host owns the single
    /// pairing code; with it off `agentd` refuses new claims instead of
    /// inventing a second code.
    pub rhost_enabled: bool,
    /// Loopback port of the Rust Host, used by `/api/pair.reset` to rotate the
    /// shared code through the only writer.
    pub rhost_port: u16,
}

impl Config {
    /// Desktop/server entry: environment variables plus optional `.env`.
    pub fn from_env() -> Self {
        let api_key = env::var("DASHSCOPE_API_KEY").unwrap_or_default();
        let model = env::var("DASHSCOPE_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.into());
        let base_url = env::var("DASHSCOPE_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.into());
        let protocol = env::var("AGENTD_LLM_PROTOCOL").unwrap_or_else(|_| "openai".into());
        let host = env::var("AGENTD_HOST").unwrap_or_else(|_| "127.0.0.1".into());
        let port = env::var("AGENTD_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(8788);
        let web_dir = env::var("AGENTD_WEB_DIR").unwrap_or_else(|_| "web".into());
        let data_dir = env::var("AGENTD_DATA_DIR").unwrap_or_else(|_| "data".into());
        let workspace = env::var("AGENTD_WORKSPACE").unwrap_or_else(|_| {
            std::env::current_dir()
                .map(|path| path.to_string_lossy().to_string())
                .unwrap_or_else(|_| ".".into())
        });
        let remote_workspace = env::var("AGENTD_REMOTE_WORKSPACE").unwrap_or_default();
        let snapshot_dir = env::var("AGENTD_SNAPSHOT_DIR").unwrap_or_default();
        let remote_command = env::var("AGENTD_REMOTE_COMMAND").unwrap_or_default();
        let remote_timeout_secs = env::var("AGENTD_REMOTE_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(3600);
        let context_window = env::var("AGENTD_CONTEXT_WINDOW")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value: &u64| *value >= 2000)
            .unwrap_or(128_000);
        let repair_model = env::var("AGENTD_REPAIR_MODEL").unwrap_or_default();
        let approval_mode = env::var("AGENTD_APPROVAL_MODE").unwrap_or_else(|_| "normal".into());
        let turn_token_budget = env::var("AGENTD_TURN_TOKEN_BUDGET")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(context_window * 60 / 100);
        let tool_output_chars = env::var("AGENTD_TOOL_OUTPUT_CHARS")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value: &u64| *value >= 2000)
            .unwrap_or(24_000);
        let max_concurrent_child_sessions = env::var("AGENTD_MAX_CHILD_SESSIONS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(3);
        let resume_interrupted = env::var("AGENTD_RESUME_INTERRUPTED")
            .unwrap_or_else(|_| "manual".into());
        let mesh_enabled = env::var("AGENTD_MESH_ENABLED")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let mesh_port = env::var("AGENTD_MESH_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value: &u16| *value >= 1024)
            .unwrap_or(DEFAULT_MESH_PORT);
        let mesh_bind = env::var("AGENTD_MESH_BIND").unwrap_or_default();
        let device_id = env::var("AGENTD_DEVICE_ID").unwrap_or_default();
        let device_name = env::var("AGENTD_DEVICE_NAME").unwrap_or_default();
        let pair_token = env::var("AGENTD_PAIR_TOKEN").unwrap_or_default();
        let rhost_enabled = env::var("AGENTD_RHOST_ENABLED")
            .map(|value| {
                matches!(
                    value.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);
        let rhost_port = env::var("AGENTD_RHOST_PORT")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|value: &u16| *value >= 1024)
            .unwrap_or(18080);
        let machines = machines_from_json(&Value::Null);
        Self {
            api_key,
            base_url,
            model,
            protocol,
            host,
            port,
            web_dir,
            data_dir,
            workspace,
            snapshot_dir,
            remote_workspace,
            remote_command,
            remote_timeout_secs,
            context_window,
            repair_model,
            approval_mode,
            turn_token_budget,
            tool_output_chars,
            max_concurrent_child_sessions,
            resume_interrupted,
            machines,
            mesh_enabled,
            mesh_port,
            mesh_bind,
            device_id,
            device_name,
            pair_token,
            paired_devices: Vec::new(),
            rhost_enabled,
            rhost_port,
        }
    }

    /// Android entry: Kotlin passes a JSON object. Missing fields fall back to
    /// the same defaults as desktop.
    pub fn from_json(raw: &str) -> Self {
        let value: Value = serde_json::from_str(raw).unwrap_or(Value::Null);
        let api_key = value
            .get("apiKey")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let base_url = value
            .get("baseUrl")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_BASE_URL)
            .to_string();
        let model = value
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_MODEL)
            .to_string();
        let protocol = value
            .get("protocol")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("openai")
            .to_string();
        let web_dir = value
            .get("webDir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let data_dir = value
            .get("dataDir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let workspace = value
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let snapshot_dir = value
            .get("snapshotDir")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let remote_workspace = value
            .get("remoteWorkspace")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let remote_command = value
            .get("remoteCommand")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let remote_timeout_secs = value
            .get("remoteTimeoutSecs")
            .and_then(Value::as_u64)
            .filter(|value| *value >= 30)
            .unwrap_or(3600);
        let context_window = value
            .get("contextWindow")
            .and_then(Value::as_u64)
            .filter(|value| *value >= 2000)
            .unwrap_or(128_000);
        let repair_model = value
            .get("repairModel")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let approval_mode = value
            .get("approvalMode")
            .and_then(Value::as_str)
            .unwrap_or("normal")
            .to_string();
        let turn_token_budget = value
            .get("turnTokenBudget")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or(context_window * 60 / 100);
        let tool_output_chars = value
            .get("toolOutputChars")
            .and_then(Value::as_u64)
            .filter(|value| *value >= 2000)
            .unwrap_or(24_000);
        let max_concurrent_child_sessions = value
            .get("maxConcurrentChildSessions")
            .and_then(Value::as_u64)
            .filter(|value| *value > 0)
            .unwrap_or(3);
        let resume_interrupted = value
            .get("resumeInterrupted")
            .and_then(Value::as_str)
            .unwrap_or("manual")
            .to_string();
        let mesh_enabled = value
            .get("meshEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let mesh_port = value
            .get("meshPort")
            .and_then(Value::as_u64)
            .map(|port| port as u16)
            .filter(|port| *port >= 1024)
            .unwrap_or(DEFAULT_MESH_PORT);
        let mesh_bind = value
            .get("meshBind")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let device_id = value
            .get("deviceId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let device_name = value
            .get("deviceName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let pair_token = value
            .get("pairToken")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string();
        let paired_devices = value
            .get("pairedDevices")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| {
                        let addr = item.get("addr").and_then(Value::as_str)?.trim();
                        if addr.is_empty() {
                            return None;
                        }
                        Some(PairedDevice {
                            addr: addr.to_string(),
                            paired_at: item
                                .get("pairedAt")
                                .and_then(Value::as_u64)
                                .unwrap_or(0),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let machines = machines_from_json(&value);
        let rhost_enabled = value
            .get("rhostEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let rhost_port = value
            .get("rhostPort")
            .and_then(Value::as_u64)
            .map(|port| port as u16)
            .filter(|port| *port >= 1024)
            .unwrap_or(18080);
        Self {
            api_key,
            base_url,
            model,
            protocol,
            host: "127.0.0.1".into(),
            port: 0,
            web_dir,
            data_dir,
            workspace,
            snapshot_dir,
            remote_workspace,
            remote_command,
            remote_timeout_secs,
            context_window,
            repair_model,
            approval_mode,
            turn_token_budget,
            tool_output_chars,
            max_concurrent_child_sessions,
            resume_interrupted,
            machines,
            mesh_enabled,
            mesh_port,
            mesh_bind,
            device_id,
            device_name,
            pair_token,
            paired_devices,
            rhost_enabled,
            rhost_port,
        }
    }

    pub fn has_api_key(&self) -> bool {
        !self.api_key.trim().is_empty()
    }
}

pub fn machines_from_value(value: &Value) -> Vec<MachineConfig> {
    machines_from_json(value)
}

fn machines_from_json(value: &Value) -> Vec<MachineConfig> {
    let mut machines = Vec::new();
    if let Some(items) = value.get("machines").and_then(Value::as_array) {
        for item in items {
            let hosts: Vec<MachineHost> = item
                .get("hosts")
                .and_then(Value::as_array)
                .map(|hosts| {
                    hosts
                        .iter()
                        .filter_map(|host| {
                            let address = host.get("host").and_then(Value::as_str)?.trim();
                            if address.is_empty() {
                                return None;
                            }
                            Some(MachineHost {
                                label: host
                                    .get("label")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                host: address.to_string(),
                                port: host.get("port").and_then(Value::as_u64).unwrap_or(22) as u16,
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if hosts.is_empty() {
                continue;
            }
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("machine-{}", machines.len() + 1));
            let name = item
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(&hosts[0].host)
                .to_string();
            machines.push(MachineConfig {
                id,
                name,
                hosts,
                user: item
                    .get("user")
                    .and_then(Value::as_str)
                    .unwrap_or("root")
                    .to_string(),
                key_ref: item
                    .get("keyRef")
                    .and_then(Value::as_str)
                    .unwrap_or("default")
                    .to_string(),
                password_ref: item
                    .get("passwordRef")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                platform: item
                    .get("platform")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                shell: item
                    .get("shell")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                workspace: item
                    .get("workspace")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
            });
        }
    }
    machines
}

#[cfg(test)]
mod reload_test {
    use super::machines_from_value;


    #[test]
    fn machine_password_ref_takes_precedence_and_passphrase_from_meta() {
        let dir = std::env::temp_dir().join(format!("agent-pw-{}", std::process::id()));
        let secrets = dir.join(".secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join("phone"), "key").unwrap();
        std::fs::write(secrets.join("a.password"), "secret-a\n").unwrap();
        std::fs::write(
            secrets.join("phone.meta"),
            r#"{"passphrase":"pass","password":"legacy"}"#,
        )
        .unwrap();
        let base = serde_json::json!({
            "machines": [
                {"id":"a","name":"A","hosts":[{"label":"lan","host":"127.0.0.1","port":22}],"user":"me","keyRef":"phone","passwordRef":"a.password"},
                {"id":"b","name":"B","hosts":[{"label":"lan","host":"127.0.0.1","port":22}],"user":"me","keyRef":"phone"}
            ]
        });
        let machines = machines_from_value(&base);
        let a = machines[0].to_ssh_config(dir.to_str().unwrap()).unwrap();
        let b = machines[1].to_ssh_config(dir.to_str().unwrap()).unwrap();
        assert_eq!(a.password, "secret-a");
        assert_eq!(b.password, "");
        assert_eq!(a.passphrase, "pass");
        std::fs::remove_dir_all(dir).ok();
    }    #[test]
    fn parses_machines_payload() {
        let value = serde_json::json!({
            "machines": [{
                "id": "m1",
                "name": "mac",
                "hosts": [{"label": "lan", "host": "10.88.0.13", "port": 22}],
                "user": "tal",
                "keyRef": "phone_ed25519"
            }]
        });
        assert_eq!(machines_from_value(&value).len(), 1);
    }
}