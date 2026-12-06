//! Minimal SSH client for remote execution.
//!
//! Supports key/password auth, TOFU host-key pinning, `exec`, SFTP
//! read/write, and one level of jump host (ProxyJump via `direct-tcpip`).

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::time::Duration;

use base64::Engine;
use russh::client;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use russh::ChannelMsg;
use russh_sftp::client::SftpSession;
use russh_sftp::protocol::OpenFlags;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::config::SshConfig;
use crate::store::Store;

const MAX_OUTPUT_BYTES: usize = 256 * 1024;
const MAX_OUTPUT_CHARS: usize = 30_000;
const OUTPUT_HEAD_CHARS: usize = 6_000;
const OUTPUT_TAIL_CHARS: usize = 12_000;
const MAX_FILE_BYTES: usize = 512 * 1024;
const MAX_JOBS: usize = 20;

struct HostKeyHandler {
    store: Arc<Store>,
    meta_key: String,
}

impl client::Handler for HostKeyHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let fingerprint = server_public_key.public_key().fingerprint(HashAlg::Sha256).to_string();
        match self.store.get_meta(&self.meta_key) {
            Some(known) if known == fingerprint => Ok(true),
            Some(known) => {
                log::error!(
                    "SSH host key changed for {}: pinned={} presented={}",
                    self.meta_key,
                    known,
                    fingerprint
                );
                Ok(false)
            }
            None => {
                // Trust on first use: remember the fingerprint, never silently
                // accept a *different* key later.
                self.store.set_meta(&self.meta_key, &fingerprint);
                log::info!("SSH TOFU host key {} -> {}", self.meta_key, fingerprint);
                Ok(true)
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_status: Option<u32>,
    pub truncated: bool,
}


fn trim_output(text: String) -> String {
    let total = text.chars().count();
    if total <= MAX_OUTPUT_CHARS {
        return text;
    }
    let head: String = text.chars().take(OUTPUT_HEAD_CHARS).collect();
    let tail: String = text
        .chars()
        .skip(total.saturating_sub(OUTPUT_TAIL_CHARS))
        .collect();
    let omitted = total.saturating_sub(OUTPUT_HEAD_CHARS + OUTPUT_TAIL_CHARS);
    format!("{head}\n...[已省略 {omitted} 字符]...\n{tail}")
}
impl ExecResult {
    pub fn ok(&self) -> bool {
        self.exit_status == Some(0)
    }

    pub fn combined(&self) -> String {
        let mut text = self.stdout.clone();
        if !self.stderr.trim().is_empty() {
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&self.stderr);
        }
        trim_output(text)
    }
}

struct Connection {
    target: client::Handle<HostKeyHandler>,
    /// Keeping the jump handle alive keeps its channels (and therefore the
    /// target connection's stream) alive.
    _jump: Option<client::Handle<HostKeyHandler>>,
}

struct JobState {
    command: String,
    status: String,
    output: String,
    stderr: String,
    exit_status: Option<u32>,
    started: u64,
    updated: u64,
    truncated: bool,
}

struct JobHandle {
    state: StdMutex<JobState>,
    cancel: CancellationToken,
}

#[derive(Debug, Clone)]
pub struct JobSnapshot {
    pub id: String,
    pub command: String,
    pub status: String,
    pub output: String,
    pub stderr: String,
    pub exit_status: Option<u32>,
    pub elapsed_ms: u64,
    pub truncated: bool,
}

impl JobSnapshot {
    pub fn combined(&self) -> String {
        let mut text = self.output.clone();
        if !self.stderr.trim().is_empty() {
            if !text.ends_with('\n') && !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&self.stderr);
        }
        trim_output(text)
    }
}

pub struct LocalForward {
    pub local_port: u16,
    cancel: CancellationToken,
}

impl Drop for LocalForward {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl SshManager {
    /// `-L` equivalent restricted to the DSH loopback endpoint. The remote
    /// destination is fixed to 127.0.0.1 so this can not become a generic
    /// network pivot.
    pub async fn listen_local(&self, remote_port: u16) -> Result<LocalForward, String> {
        let mut guard = self.client.lock().await;
        let connection = match guard.take() {
            Some(connection) => connection,
            None => {
                drop(guard);
                self.connect().await?
            }
        };
        let connection = Arc::new(connection);
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|error| format!("本地监听失败：{error}"))?;
        let local_port = listener
            .local_addr()
            .map_err(|error| format!("读取本地端口失败：{error}"))?
            .port();
        let cancel = CancellationToken::new();
        let child = cancel.clone();
        let keep_alive = connection.clone();
        tokio::spawn(async move {
            let _keep_alive = keep_alive;
            loop {
                let accept = tokio::select! {
                    _ = child.cancelled() => break,
                    result = listener.accept() => result,
                };
                let Ok((mut socket, _)) = accept else {
                    continue;
                };
                let connection = connection.clone();
                tokio::spawn(async move {
                    let channel = match connection
                        .target
                        .channel_open_direct_tcpip("127.0.0.1", remote_port as u32, "127.0.0.1", 0)
                        .await
                    {
                        Ok(channel) => channel,
                        Err(error) => {
                            log::warn!("local forward direct-tcpip failed: {error}");
                            return;
                        }
                    };
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut stream).await;
                });
            }
        });
        Ok(LocalForward {
            local_port,
            cancel,
        })
    }
}

pub struct SshManager {
    config: SshConfig,
    store: Arc<Store>,
    client: Mutex<Option<Connection>>,
    jobs: StdMutex<HashMap<String, Arc<JobHandle>>>,
    active: StdMutex<String>,
}

impl SshManager {
    pub fn new(config: SshConfig, store: Arc<Store>) -> Self {
        let active = config.host.clone();
        Self {
            config,
            store,
            client: Mutex::new(None),
            jobs: StdMutex::new(HashMap::new()),
            active: StdMutex::new(active),
        }
    }

    pub fn active_host(&self) -> String {
        self.active.lock().map(|value| value.clone()).unwrap_or_default()
    }

    fn set_active(&self, host: &str) {
        if let Ok(mut slot) = self.active.lock() {
            *slot = host.to_string();
        }
    }

    /// When running on the backup address, periodically try the primary and
    /// switch back as soon as it answers. The probe never holds the client
    /// lock while dialing, so running commands are not stalled.
    pub async fn probe_primary(&self) {
        let Some((primary, port)) = self.endpoints().into_iter().next() else {
            return;
        };
        if self.active_host() == primary {
            return;
        }
        let mut config = self.config.clone();
        config.host = primary.clone();
        config.port = port;
        let probe = tokio::time::timeout(Duration::from_secs(6), self.connect_via(&config)).await;
        let Ok(Ok(connection)) = probe else {
            return;
        };
        let mut guard = self.client.lock().await;
        if self.active_host() != primary {
            *guard = Some(connection);
            self.set_active(&primary);
            log::info!("ssh primary {primary} recovered; switched back");
        }
    }

    pub fn label(&self) -> String {
        self.config.label()
    }

    pub fn fingerprint(&self) -> Option<String> {
        self.store.get_meta(&self.meta_key(&self.config))
    }

    fn meta_key(&self, config: &SshConfig) -> String {
        format!("ssh.hostkey.{}:{}", config.host, config.port)
    }

    fn client_config(&self) -> Arc<client::Config> {
        Arc::new(client::Config {
            keepalive_interval: Some(Duration::from_secs(20)),
            keepalive_max: 3,
            inactivity_timeout: Some(Duration::from_secs(300)),
            nodelay: true,
            ..Default::default()
        })
    }

    pub async fn exec(&self, command: &str, timeout: Duration) -> Result<ExecResult, String> {
        let mut guard = self.client.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect().await?);
        }
        let handle = &guard.as_ref().expect("client just connected").target;
        match tokio::time::timeout(timeout, exec_on(handle, command)).await {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(error)) => {
                // Drop a possibly broken connection so the next call redials.
                *guard = None;
                Err(error)
            }
            Err(_) => {
                *guard = None;
                Err(format!("SSH 命令超时（{} 秒）", timeout.as_secs()))
            }
        }
    }

    /// Starts a detached remote command. The channel is read by a background
    /// task, so the client mutex is released immediately and other tools can
    /// run while the job is alive.
    pub async fn start_job(&self, command: &str, timeout: Duration) -> Result<String, String> {
        let mut guard = self.client.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect().await?);
        }
        let handle = &guard.as_ref().expect("client just connected").target;
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|error| format!("打开 SSH 通道失败：{error}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|error| format!("SSH exec 失败：{error}"))?;
        drop(guard);

        let now = crate::session::now_ms();
        let job = Arc::new(JobHandle {
            state: StdMutex::new(JobState {
                command: command.to_string(),
                status: "running".to_string(),
                output: String::new(),
                stderr: String::new(),
                exit_status: None,
                started: now,
                updated: now,
                truncated: false,
            }),
            cancel: CancellationToken::new(),
        });
        let id = format!("job_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]);
        {
            let mut jobs = self.jobs.lock().unwrap();
            if jobs.len() >= MAX_JOBS {
                let finished = jobs
                    .iter()
                    .find(|(_, job)| job.state.lock().unwrap().status != "running")
                    .map(|(id, _)| id.clone());
                if let Some(victim) = finished {
                    jobs.remove(&victim);
                }
            }
            jobs.insert(id.clone(), job.clone());
        }
        tokio::spawn(run_job(channel, job, timeout));
        log::info!("ssh job {id} started: {command}");
        Ok(id)
    }

    pub fn job_snapshot(&self, id: &str) -> Option<JobSnapshot> {
        let job = self.jobs.lock().unwrap().get(id).cloned()?;
        let state = job.state.lock().unwrap();
        Some(JobSnapshot {
            id: id.to_string(),
            command: state.command.clone(),
            status: state.status.clone(),
            output: state.output.clone(),
            stderr: state.stderr.clone(),
            exit_status: state.exit_status,
            elapsed_ms: crate::session::now_ms().saturating_sub(state.started),
            truncated: state.truncated,
        })
    }

    pub async fn wait_job(&self, id: &str, wait: Duration) -> Option<JobSnapshot> {
        let started = tokio::time::Instant::now();
        loop {
            let snapshot = self.job_snapshot(id)?;
            if snapshot.status != "running" || started.elapsed() >= wait {
                return Some(snapshot);
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }

    pub fn cancel_job(&self, id: &str) -> bool {
        if let Some(job) = self.jobs.lock().unwrap().get(id).cloned() {
            job.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Opens an exec channel and returns its duplex stream without holding the
    /// client lock, used by the remote worker relay.
    pub async fn open_exec(
        &self,
        command: &str,
    ) -> Result<russh::ChannelStream<russh::client::Msg>, String> {
        let mut guard = self.client.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect().await?);
        }
        let handle = &guard.as_ref().expect("client just connected").target;
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|error| format!("打开 SSH 通道失败：{error}"))?;
        channel
            .exec(true, command)
            .await
            .map_err(|error| format!("SSH exec 失败：{error}"))?;
        drop(guard);
        Ok(channel.into_stream())
    }

    async fn open_sftp(&self) -> Result<SftpSession, String> {        let mut guard = self.client.lock().await;
        if guard.is_none() {
            *guard = Some(self.connect().await?);
        }
        let handle = &guard.as_ref().expect("client just connected").target;
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|error| format!("打开 SFTP 通道失败：{error}"))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|error| format!("请求 SFTP 子系统失败：{error}"))?;
        SftpSession::new(channel.into_stream())
            .await
            .map_err(|error| format!("SFTP 初始化失败：{error}"))
    }

    /// Reads a remote text file, capped at 512 KiB. Returns (content, size).
    pub async fn read_file(&self, path: &str) -> Result<(String, usize), String> {
        let sftp = self.open_sftp().await?;
        let mut file = sftp
            .open(path)
            .await
            .map_err(|error| format!("打开远程文件 {path} 失败：{error}"))?;
        let size = file
            .metadata()
            .await
            .map(|metadata| metadata.len() as usize)
            .unwrap_or(0);
        let mut data = Vec::new();
        (&mut file)
            .take(MAX_FILE_BYTES as u64)
            .read_to_end(&mut data)
            .await
            .map_err(|error| format!("读取远程文件失败：{error}"))?;
        Ok((String::from_utf8_lossy(&data).into_owned(), size))
    }

    /// Overwrites a remote file with the given bytes (512 KiB tool limit).
    pub async fn write_file(&self, path: &str, content: &[u8]) -> Result<usize, String> {
        self.write_file_limited(path, content, MAX_FILE_BYTES).await
    }

    /// Uploads a larger payload (worker binary). Not exposed to tools.
    pub async fn upload_file(&self, path: &str, content: &[u8]) -> Result<usize, String> {
        self.write_file_limited(path, content, 32 * 1024 * 1024).await
    }

    async fn write_file_limited(
        &self,
        path: &str,
        content: &[u8],
        limit: usize,
    ) -> Result<usize, String> {
        if content.len() > limit {
            return Err(format!("内容超过 {} KiB 上限", limit / 1024));
        }
        let sftp = self.open_sftp().await?;
        let mut file = sftp
            .open_with_flags(
                path,
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            )
            .await
            .map_err(|error| format!("打开远程文件 {path} 失败：{error}"))?;
        file.write_all(content)
            .await
            .map_err(|error| format!("写入远程文件失败：{error}"))?;
        file.flush()
            .await
            .map_err(|error| format!("flush 远程文件失败：{error}"))?;
        file.shutdown()
            .await
            .map_err(|error| format!("关闭远程文件失败：{error}"))?;
        Ok(content.len())
    }

    fn endpoints(&self) -> Vec<(String, u16)> {
        if !self.config.hosts.is_empty() {
            return self
                .config
                .hosts
                .iter()
                .map(|host| (host.host.clone(), host.port))
                .collect();
        }
        vec![(self.config.host.clone(), self.config.port)]
    }

    async fn connect(&self) -> Result<Connection, String> {
        let endpoints = self.endpoints();
        if endpoints.is_empty() {
            return Err("没有配置 SSH 地址".to_string());
        }
        let active = self.active_host();
        let mut ordered: Vec<(String, u16)> = Vec::new();
        if let Some(hit) = endpoints.iter().find(|(host, _)| *host == active) {
            ordered.push(hit.clone());
        }
        for endpoint in &endpoints {
            if !ordered.iter().any(|(host, _)| host == &endpoint.0) {
                ordered.push(endpoint.clone());
            }
        }
        let timeout = if ordered.len() > 1 {
            Duration::from_secs(8)
        } else {
            Duration::from_secs(20)
        };
        let mut errors = Vec::new();
        for (host, port) in ordered {
            let mut config = self.config.clone();
            config.host = host.clone();
            config.port = port;
            let result = match tokio::time::timeout(timeout, self.connect_via(&config)).await {
                Ok(result) => result,
                Err(_) => Err(format!("{host}:{port} 连接超时")),
            };
            match result {
                Ok(connection) => {
                    self.set_active(&host);
                    log::info!("ssh connected to {host}:{port}");
                    return Ok(connection);
                }
                Err(error) => {
                    log::warn!("ssh {host}:{port} failed: {error}");
                    errors.push(format!("{host}:{port}：{error}"));
                }
            }
        }
        Err(format!("所有 SSH 地址均失败：{}", errors.join("；")))
    }

    async fn connect_via(&self, config: &SshConfig) -> Result<Connection, String> {
        let Some(jump_config) = config.jump.clone() else {
            let target = self.dial(config).await?;
            return Ok(Connection { target, _jump: None });
        };

        // ProxyJump: authenticate to the jump host, open a direct-tcpip channel
        // to the target, then run SSH over that channel.
        let jump = self.dial(&jump_config).await?;
        let channel = jump
            .channel_open_direct_tcpip(config.host.clone(), config.port as u32, "127.0.0.1", 0)
            .await
            .map_err(|error| {
                format!("通过跳板机连接 {}:{} 失败：{error}", config.host, config.port)
            })?;
        let connect = client::connect_stream(
            self.client_config(),
            channel.into_stream(),
            self.handler(config),
        );
        let mut target = tokio::time::timeout(Duration::from_secs(20), connect)
            .await
            .map_err(|_| "通过跳板机建立 SSH 连接超时".to_string())?
            .map_err(|error| format!("通过跳板机建立 SSH 连接失败：{error}"))?;
        authenticate(&mut target, config).await?;
        log::info!("ssh connected to {} via jump host", config.label());
        Ok(Connection { target, _jump: Some(jump) })
    }

    fn handler(&self, config: &SshConfig) -> HostKeyHandler {
        HostKeyHandler {
            store: self.store.clone(),
            meta_key: self.meta_key(config),
        }
    }

    async fn dial(&self, config: &SshConfig) -> Result<client::Handle<HostKeyHandler>, String> {
        let connect = client::connect(
            self.client_config(),
            (config.host.as_str(), config.port),
            self.handler(config),
        );
        let mut handle = tokio::time::timeout(Duration::from_secs(20), connect)
            .await
            .map_err(|_| format!("SSH 连接 {} 超时", config.label()))?
            .map_err(|error| format!("SSH 连接失败：{error}"))?;
        authenticate(&mut handle, config).await?;
        log::info!("ssh connected to {}", config.label());
        Ok(handle)
    }
}

pub struct MachineManager {
    managers: HashMap<String, Arc<SshManager>>,
    infos: Vec<MachineInfo>,
    runtime: StdMutex<HashMap<String, (String, String)>>,
    active: StdMutex<String>,
    store: Arc<Store>,
}

#[derive(Clone)]
pub struct MachineInfo {
    pub id: String,
    pub name: String,
    pub hosts: Vec<crate::config::MachineHost>,
    pub key_ref: String,
    pub password_ref: String,
    pub platform: String,
    pub shell: String,
    pub workspace: String,
    pub label: String,
}

impl MachineManager {
    pub fn validate(
        machines: &[crate::config::MachineConfig],
        data_dir: &str,
    ) -> Result<(), String> {
        for machine in machines {
            machine.to_ssh_config(data_dir)?;
        }
        Ok(())
    }

    pub fn new(
        machines: &[crate::config::MachineConfig],
        store: Arc<Store>,
        data_dir: &str,
    ) -> Option<Self> {
        let mut managers = HashMap::new();
        let mut infos = Vec::new();
        let mut runtime = HashMap::new();
        for machine in machines {
            let config = match machine.to_ssh_config(data_dir) {
                Ok(config) => config,
                Err(error) => {
                    log::error!("machine {} disabled: {error}", machine.name);
                    continue;
                }
            };
            let label = config.label();
            let manager = Arc::new(SshManager::new(config, store.clone()));
            managers.insert(machine.id.clone(), manager);
            if !machine.platform.is_empty() {
                runtime.insert(machine.id.clone(), (machine.platform.clone(), machine.shell.clone()));
            }
            infos.push(MachineInfo {
                id: machine.id.clone(),
                name: machine.name.clone(),
                hosts: machine.hosts.clone(),
                key_ref: machine.key_ref.clone(),
                password_ref: machine.password_ref.clone(),
                platform: machine.platform.clone(),
                shell: machine.shell.clone(),
                workspace: machine.workspace.clone(),
                label,
            });
        }
        if infos.is_empty() {
            return None;
        }
        let configured = store.get_meta("ssh.active").unwrap_or_default();
        let active = if infos.iter().any(|info| info.id == configured) {
            configured
        } else {
            infos[0].id.clone()
        };
        store.set_meta("ssh.active", &active);
        Some(Self {
            managers,
            infos,
            runtime: StdMutex::new(runtime),
            active: StdMutex::new(active),
            store,
        })
    }

    pub fn active_id(&self) -> String {
        self.active.lock().map(|value| value.clone()).unwrap_or_default()
    }

    pub fn resolve(&self, selector: Option<&str>) -> Option<(String, Arc<SshManager>)> {
        let wanted = selector
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.active_id());
        let hit = self
            .infos
            .iter()
            .find(|info| info.id == wanted)
            .or_else(|| self.infos.iter().find(|info| info.name == wanted))
            .or_else(|| {
                self.infos
                    .iter()
                    .find(|info| info.name.eq_ignore_ascii_case(&wanted))
            })?;
        let manager = self.managers.get(&hit.id)?.clone();
        Some((hit.id.clone(), manager))
    }

    pub fn use_machine(&self, selector: &str) -> Result<String, String> {
        let (id, _) = self
            .resolve(Some(selector))
            .ok_or_else(|| format!("没有机器 {selector}"))?;
        if let Ok(mut active) = self.active.lock() {
            *active = id.clone();
        }
        self.store.set_meta("ssh.active", &id);
        Ok(id)
    }

    pub async fn ensure_runtime(&self, selector: Option<&str>) -> Option<(String, String)> {
        let (id, manager) = self.resolve(selector)?;
        if let Some(runtime) = self.runtime.lock().ok().and_then(|map| map.get(&id).cloned()) {
            if !runtime.0.is_empty() {
                return Some(runtime);
            }
        }
        let runtime = manager.detect_runtime().await?;
        self.store.set_machine_runtime(&id, &runtime.0, &runtime.1);
        if let Ok(mut map) = self.runtime.lock() {
            map.insert(id, runtime.clone());
        }
        Some(runtime)
    }

    pub fn runtime_for(&self, selector: Option<&str>) -> Option<(String, String)> {
        let (id, _) = self.resolve(selector)?;
        self.runtime.lock().ok().and_then(|map| map.get(&id).cloned())
    }    pub fn infos(&self) -> &[MachineInfo] {
        &self.infos
    }

    pub fn list_value(&self) -> serde_json::Value {
        let active = self.active_id();
        serde_json::Value::Array(
            self.infos
                .iter()
                .map(|info| {
                    serde_json::json!({
                        "id": info.id,
                        "name": info.name,
                        "label": info.label,
                        "hosts": info.hosts.iter().map(|host| serde_json::json!({
                            "label": host.label,
                            "host": host.host,
                            "port": host.port,
                        })).collect::<Vec<_>>(),
                        "keyRef": info.key_ref,
                        "passwordRef": info.password_ref,
                        "passwordAuth": !info.password_ref.is_empty(),
                        "platform": self.runtime.lock().ok().and_then(|map| map.get(&info.id).cloned()).map(|value| value.0).unwrap_or_else(|| info.platform.clone()),
                        "shell": self.runtime.lock().ok().and_then(|map| map.get(&info.id).cloned()).map(|value| value.1).unwrap_or_else(|| info.shell.clone()),
                        "workspace": info.workspace,
                        "current": info.id == active,
                    })
                })
                .collect(),
        )
    }

    pub async fn listen_local(
        &self,
        machine: Option<&str>,
        remote_port: u16,
    ) -> Result<LocalForward, String> {
        let (_, manager) = self
            .resolve(machine)
            .ok_or_else(|| "没有可用的 SSH 机器".to_string())?;
        manager.listen_local(remote_port).await
    }

    pub async fn discover_dsh_port(&self, machine: Option<&str>) -> Result<u16, String> {
        let (_, manager) = self
            .resolve(machine)
            .ok_or_else(|| "没有可用的 SSH 机器".to_string())?;
        manager.discover_dsh_port().await
    }
}

impl SshManager {
    pub async fn detect_runtime(&self) -> Option<(String, String)> {
        if let Ok(result) = self.exec("uname -s", Duration::from_secs(8)).await {
            if result.ok() {
                let name = result.stdout.trim().to_ascii_lowercase();
                if name.contains("darwin") {
                    return Some(("macos".into(), "zsh".into()));
                }
                if name.contains("linux") {
                    return Some(("linux".into(), "bash".into()));
                }
            }
        }
        let script = "[Console]::Out.Write($env:OS + '|' + $PSVersionTable.PSEdition)";
        let utf16: Vec<u8> = script
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let command = format!("powershell -NoProfile -EncodedCommand {encoded}");
        if let Ok(result) = self.exec(&command, Duration::from_secs(10)).await {
            if result.ok() && result.stdout.contains("Windows_NT") {
                let shell = if self
                    .exec("pwsh -NoProfile -Command \"exit 0\"", Duration::from_secs(5))
                    .await
                    .map(|result| result.ok())
                    .unwrap_or(false)
                {
                    "powershell"
                } else if self
                    .exec("powershell -NoProfile -Command \"exit 0\"", Duration::from_secs(5))
                    .await
                    .map(|result| result.ok())
                    .unwrap_or(false)
                {
                    "powershell"
                } else {
                    "cmd"
                };
                return Some(("windows".into(), shell.into()));
            }
        }
        None
    }    pub async fn discover_dsh_port(&self) -> Result<u16, String> {
        let script = r#"sh -lc 'for f in "$HOME/.dsh/profiles/desktop" "$HOME/.dsh/profiles/desktop.json"; do [ -f "$f" ] && { echo PROFILE; cat "$f"; }; done; echo PORTS; { lsof -nP -iTCP -sTCP:LISTEN 2>/dev/null | grep -i -E "deepseek|dsh" | head -20; ss -lntp 2>/dev/null | grep -i -E "deepseek|dsh" | head -20; netstat -an 2>/dev/null | grep LISTEN | grep -i -E "deepseek|dsh" | head -20; }'"#;
        let posix = self.exec(script, Duration::from_secs(15)).await;
        if let Ok(result) = posix {
            let text = result.combined();
            if let Some(port) = profile_port(&text) {
                return Ok(port);
            }
            if let Some(port) = extract_port(&text) {
                return Ok(port);
            }
        }
        let script = "Get-NetTCPConnection -State Listen | ForEach-Object { $n=(Get-Process -Id $_.OwningProcess -ErrorAction SilentlyContinue).ProcessName; if($n -match 'deepseek|dsh'){ \"$($_.LocalAddress):$($_.LocalPort) $n\" } }";
        let utf16: Vec<u8> = script
            .encode_utf16()
            .flat_map(|unit| unit.to_le_bytes())
            .collect();
        let encoded = base64::engine::general_purpose::STANDARD.encode(utf16);
        let windows = format!("powershell -NoProfile -EncodedCommand {encoded}");
        let result = self
            .exec(&windows, Duration::from_secs(15))
            .await
            .map_err(|error| format!("发现 DSH 端口失败：{error}"))?;
        extract_port(&result.combined())
            .ok_or_else(|| "没有在远端找到 DSH 的监听端口（可配置 profiles/desktop 的固定 port）".to_string())
    }
}

fn profile_port(text: &str) -> Option<u16> {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
        fn find(value: &serde_json::Value) -> Option<u16> {
            match value {
                serde_json::Value::Object(map) => {
                    if let Some(port) = map.get("port").and_then(|port| port.as_u64()) {
                        if (1..=65535).contains(&port) {
                            return Some(port as u16);
                        }
                    }
                    map.values().find_map(find)
                }
                serde_json::Value::Array(items) => items.iter().find_map(find),
                _ => None,
            }
        }
        if let Some(port) = find(&value) {
            return Some(port);
        }
    }
    let lower = text.to_ascii_lowercase();
    let index = lower.find("port")?;
    let rest = &text[index + 4..];
    extract_port(rest)
}

fn extract_port(text: &str) -> Option<u16> {
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| !c.is_ascii_digit() && c != ':');
        if let Some(index) = trimmed.rfind(':') {
            if let Ok(port) = trimmed[index + 1..].parse::<u16>() {
                if (1024..=65535).contains(&port) {
                    return Some(port);
                }
            }
        }
    }
    None
}

async fn authenticate(    handle: &mut client::Handle<HostKeyHandler>,
    config: &SshConfig,
) -> Result<(), String> {
    if !config.private_key.trim().is_empty() {
        let mut key = PrivateKey::from_openssh(&config.private_key)
            .map_err(|error| format!("SSH 私钥解析失败：{error}"))?;
        if key.is_encrypted() {
            if config.passphrase.is_empty() {
                return Err("SSH 私钥已加密，但没有提供 passphrase".into());
            }
            key = key
                .decrypt(config.passphrase.as_bytes())
                .map_err(|error| format!("SSH 私钥解密失败：{error}"))?;
        }
        let hash = handle
            .best_supported_rsa_hash()
            .await
            .map_err(|error| format!("SSH 算法协商失败：{error}"))?
            .flatten();
        let auth = handle
            .authenticate_publickey(
                config.user.clone(),
                PrivateKeyWithHashAlg::new(Arc::new(key), hash),
            )
            .await
            .map_err(|error| format!("SSH 公钥认证失败：{error}"))?;
        if !auth.success() {
            return Err("SSH 公钥认证被拒绝".into());
        }
    } else if !config.password.is_empty() {
        let auth = handle
            .authenticate_password(config.user.clone(), config.password.clone())
            .await
            .map_err(|error| format!("SSH 密码认证失败：{error}"))?;
        if !auth.success() {
            return Err("SSH 密码认证被拒绝".into());
        }
    } else {
        return Err("没有可用的 SSH 凭据".into());
    }
    Ok(())
}

async fn exec_on(
    handle: &client::Handle<HostKeyHandler>,
    command: &str,
) -> Result<ExecResult, String> {
    let mut channel = handle
        .channel_open_session()
        .await
        .map_err(|error| format!("打开 SSH 通道失败：{error}"))?;
    channel
        .exec(true, command)
        .await
        .map_err(|error| format!("SSH exec 失败：{error}"))?;

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_status = None;
    let mut truncated = false;

    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
            ChannelMsg::ExtendedData { data, ext } if ext == 1 => {
                stderr.extend_from_slice(&data)
            }
            ChannelMsg::ExitStatus { exit_status: code } => exit_status = Some(code),
            ChannelMsg::Close => break,
            _ => {}
        }
        if stdout.len() + stderr.len() > MAX_OUTPUT_BYTES {
            truncated = true;
            break;
        }
    }

    Ok(ExecResult {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        exit_status,
        truncated,
    })
}

async fn run_job(
    mut channel: russh::Channel<russh::client::Msg>,
    job: Arc<JobHandle>,
    timeout: Duration,
) {
    let start = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = job.cancel.cancelled() => {
                finish_job(&job, "cancelled");
                return;
            }
            _ = tokio::time::sleep_until(start + timeout) => {
                finish_job(&job, "timeout");
                return;
            }
            message = channel.wait() => {
                match message {
                    None => {
                        finish_job(&job, "done");
                        return;
                    }
                    Some(ChannelMsg::Data { data }) => append_job(&job, &data, false),
                    Some(ChannelMsg::ExtendedData { data, ext }) if ext == 1 => {
                        append_job(&job, &data, true)
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        job.state.lock().unwrap().exit_status = Some(exit_status);
                    }
                    Some(ChannelMsg::Close) => {
                        finish_job(&job, "done");
                        return;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn append_job(job: &JobHandle, data: &[u8], stderr: bool) {
    let mut state = job.state.lock().unwrap();
    let mut truncated_now = false;
    {
        let target = if stderr { &mut state.stderr } else { &mut state.output };
        target.push_str(&String::from_utf8_lossy(data));
        if target.len() > MAX_OUTPUT_BYTES {
            let cut = target.len() - MAX_OUTPUT_BYTES;
            let mut boundary = cut;
            while boundary < target.len() && !target.is_char_boundary(boundary) {
                boundary += 1;
            }
            target.drain(..boundary);
            truncated_now = true;
        }
    }
    if truncated_now {
        state.truncated = true;
    }
    state.updated = crate::session::now_ms();
}

fn finish_job(job: &JobHandle, status: &str) {
    let mut state = job.state.lock().unwrap();
    if state.status == "running" {
        state.status = status.to_string();
    }
    state.updated = crate::session::now_ms();
}

#[cfg(test)]
mod tests {
    use super::{extract_port, profile_port};

    #[test]
    fn trims_large_output_head_and_tail() {
        let input = "x".repeat(100_000);
        let output = super::trim_output(input);
        assert!(output.contains("[已省略"));
        assert_eq!(output.chars().count(), 18_000 + "\n...[已省略 82000 字符]...\n".chars().count());
    }
    #[test]
    fn parses_macos_lsof_output() {
        let output = "DeepSeek  19057  tal   21u  IPv4 0x43800dfcafc00bc1      0t0  TCP 127.0.0.1:51212 (LISTEN)";
        assert_eq!(extract_port(output), Some(51212));
    }

    #[test]
    fn parses_profile_json_port() {
        assert_eq!(profile_port(r#"{"webserver":{"port":61900}}"#), Some(61900));
    }

    #[test]
    fn parses_windows_port_line() {
        assert_eq!(extract_port("127.0.0.1:60136 DeepSeek"), Some(60136));
    }
}
