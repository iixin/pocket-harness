//! `dsh-host` — the DSH wire-protocol shell around `dsh-kernel`.
//!
//! The host has two halves:
//!
//! - **the protocol shell** (`server.rs`, `api.rs`, `mux.rs`, `streams.rs`):
//!   `GET /`, `GET /?token=`, `POST /api/<ns>/<method>`, `GET /api/remote.mux`;
//! - **the official Web shell** (`asar.rs`, `modules.rs`, `hmr.rs`): the
//!   composed `__DSH_BOOT__` document, `/plugins/??…` combo bundles read out of
//!   the installed `app.asar`, and the `/plugins/events` HMR stream.
//!
//! [`HostContext`] is the shared state both halves need.

pub mod api;
pub mod asar;
pub mod attachments;
pub mod auth;
pub mod control;
pub mod crypto;
pub mod dist;
pub mod files;
pub mod hmr;
pub mod http;
pub mod modules;
pub mod mux;
pub mod paircode;
pub mod pairing;
pub mod peers;
pub mod server;
pub mod state;
pub mod store;
pub mod streams;
pub mod voice;

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dsh_kernel::Kernel;

pub use auth::Auth;
pub use control::ControlPolicy;
pub use dist::DistServer;
pub use modules::ModuleRegistry;
pub use pairing::PairingStore;
pub use peers::Peers;
pub use paircode::{PairCodeSnapshot, PairCodeStore, PairVerdict};
pub use server::{HostServer, HostServerOptions, AUTH_REQUIRED_BODY};
pub use state::HostState;
pub use store::Store;
pub use voice::AsrSettings;

/// One line of voice-stream diagnostics; the sink is usually logcat on Android.
pub type LogSink = Arc<dyn Fn(&str) + Send + Sync>;

/// Everything a request handler needs: the kernel, the Host's own registry, the
/// client-module registry and the HMR hub.
pub struct HostContext {
    pub kernel: Arc<Kernel>,
    pub state: Arc<HostState>,
    pub modules: Arc<ModuleRegistry>,
    pub hmr: Arc<hmr::HmrHub>,
    /// Mesh discovery, pairing store and the same-origin device UI proxy.
    pub peers: Arc<Peers>,
    /// The phone's inbound pairing record: the long-lived token desktops
    /// present on the mesh listener and the addresses already paired. The Host
    /// is the only writer; `agentd` and the Settings page read it.
    pub pairing: Arc<PairingStore>,
    /// Per-device "may control me" grants. Pairing is not permission: a fresh
    /// pairing is denied until the local user flips the switch, and `agentd`
    /// reads the same file before letting a mesh caller drive this device.
    pub control: Arc<ControlPolicy>,
    /// Staged composer uploads and the content-addressed object store the
    /// kernel reads history images from.
    pub uploads: Arc<attachments::UploadStore>,
    /// `session/follow` assistant-stream frames produced for a client (live text).
    pub assistant_stream_frames: AtomicU64,
    /// Stream opens per endpoint (`GET /__host/stats`).
    pub stream_opens: Mutex<HashMap<String, u64>>,
    /// Unary method calls, and failures keyed `method|code`.
    pub api_calls: Mutex<HashMap<String, u64>>,
    pub api_errors: Mutex<HashMap<String, u64>>,
    /// DashScope ASR credentials handed over by the app (`nativeSetAsrKey`);
    /// memory only — never logged, never persisted.
    asr: Mutex<AsrSettings>,
    /// Voice-stream bridge counters (opens, task-started, task-finished, errors).
    pub voice_stats: Mutex<HashMap<String, u64>>,
    /// Recent voice-stream diagnostics, for `/__host/voice-log` (no secrets).
    voice_logs: Mutex<VecDeque<String>>,
    /// Where diagnostics are mirrored (logcat through the JNI layer).
    log_sink: Mutex<Option<LogSink>>,
}

impl HostContext {
    /// The durable state directory, when this Host has one (memory-only Hosts
    /// keep their peer pairings in memory).
    fn state_store_root(state: &HostState) -> Option<std::path::PathBuf> {
        state.store().map(|store| store.root().to_path_buf())
    }

    /// Build the context for a kernel, with the official install's module
    /// registry and one default workspace (the kernel's working directory).
    pub fn new(kernel: Arc<Kernel>, modules: Arc<ModuleRegistry>) -> Self {
        Self::with_state(kernel, modules, HostState::new(home_dir()))
    }

    /// Build the context around a state that may have been restored from disk.
    pub fn with_state(
        kernel: Arc<Kernel>,
        modules: Arc<ModuleRegistry>,
        state: HostState,
    ) -> Self {
        let state = Arc::new(state);
        if state.workspace_ids().is_empty() {
            state.initialize_default(&kernel.config().cwd.to_string_lossy());
        }
        // A restored Session whose workspace row was lost/renamed is linked to
        // the first workspace, so the sidebar never silently drops it.
        state.relink_sessions();
        let state_root = Self::state_store_root(&state);
        // The grant file must exist in the same directory as `pairing.json` /
        // `peers.json`: `agentd` reads it from `<filesDir>/rhost` directly.
        let control = Arc::new(control::ControlPolicy::open(state_root.as_deref()));
        let peers = Arc::new(
            Peers::new(state_root.as_deref()).with_control(Arc::clone(&control)),
        );
        let pairing = Arc::new(PairingStore::open(state_root.as_deref()));
        let uploads = Arc::new(attachments::UploadStore::new(state_root.as_deref()));
        // History replay resolves durable image references through this store;
        // Sessions restored before this point are refreshed by the kernel.
        kernel.set_attachment_reader(uploads.reader());
        Self {
            kernel,
            state,
            modules,
            hmr: Arc::new(hmr::HmrHub::new()),
            peers,
            pairing,
            control,
            uploads,
            assistant_stream_frames: AtomicU64::new(0),
            stream_opens: Mutex::new(HashMap::new()),
            api_calls: Mutex::new(HashMap::new()),
            api_errors: Mutex::new(HashMap::new()),
            asr: Mutex::new(AsrSettings::default()),
            voice_stats: Mutex::new(HashMap::new()),
            voice_logs: Mutex::new(VecDeque::with_capacity(voice::MAX_LOG_LINES)),
            log_sink: Mutex::new(None),
        }
    }

    /// Build the context with the module registry discovered from the official
    /// install (or an unavailable one when it is not installed).
    pub fn discover(kernel: Arc<Kernel>) -> Self {
        Self::new(kernel, Arc::new(ModuleRegistry::from_install()))
    }

    /// Start the per-Session watchers for Sessions that already exist (restored
    /// from disk), so their projections and notifications keep flowing.
    pub fn start_watchers(self: &Arc<Self>) {
        for session in self.kernel.sessions() {
            api::watch_session(Arc::clone(self), session);
        }
    }

    pub fn record_stream_open(&self, endpoint: &str) {
        let mut opens = self
            .stream_opens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *opens.entry(endpoint.to_string()).or_insert(0) += 1;
    }

    /// Install (or clear) the DashScope ASR credentials. Memory only.
    pub fn set_asr_key(&self, key: &str, model: &str) {
        let mut asr = self.asr.lock().unwrap_or_else(|poison| poison.into_inner());
        asr.api_key = key.trim().to_string();
        let model = model.trim();
        asr.model = if model.is_empty() {
            voice::DEFAULT_MODEL.to_string()
        } else {
            model.to_string()
        };
    }

    /// Snapshot of the ASR credentials (never logged).
    pub fn asr_snapshot(&self) -> AsrSettings {
        self.asr
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Mirror voice-stream diagnostics to the platform log (logcat on Android).
    pub fn set_log_sink(&self, sink: LogSink) {
        *self
            .log_sink
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(sink);
    }

    /// One voice-stream diagnostic line: ring buffer + platform log.
    ///
    /// Callers must never pass the API key or audio payloads.
    pub fn voice_log(&self, message: impl AsRef<str>) {
        let line = message.as_ref().to_string();
        {
            let mut logs = self
                .voice_logs
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if logs.len() >= voice::MAX_LOG_LINES {
                logs.pop_front();
            }
            logs.push_back(line.clone());
        }
        let sink = self
            .log_sink
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if let Some(sink) = sink {
            sink(&line);
        }
        eprintln!("[voice] {line}");
    }

    /// Bump one voice-stream counter (`bridge-open`, `task-started`, …).
    pub fn record_voice_event(&self, event: &str) {
        let mut stats = self
            .voice_stats
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *stats.entry(event.to_string()).or_insert(0) += 1;
    }

    /// `GET /__host/voice-log`: recent diagnostics, newest last.
    pub fn voice_log_text(&self) -> String {
        self.voice_logs
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn record_assistant_stream_frame(&self) {
        self.assistant_stream_frames.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one unary call (`error_code` = `None` when the method succeeded).
    pub fn record_api_call(&self, method: &str, error_code: Option<&str>) {
        let mut calls = self
            .api_calls
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *calls.entry(method.to_string()).or_insert(0) += 1;
        drop(calls);
        if let Some(code) = error_code {
            let mut errors = self
                .api_errors
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            *errors
                .entry(format!("{method}|{code}"))
                .or_insert(0) += 1;
        }
    }

    /// `GET /__host/stats` payload.
    pub fn stats(&self) -> serde_json::Value {
        let opens = self
            .stream_opens
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let calls = self
            .api_calls
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let errors = self
            .api_errors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let voice_stats = self
            .voice_stats
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let asr = self.asr_snapshot();
        serde_json::json!({
            "sessions": self.kernel.list().len(),
            "workspaces": self.state.workspace_ids().len(),
            "stateDir": self.state.store().map(|store| store.root().display().to_string()),
            "hmrClients": self.hmr.client_count(),
            "assistantStreamFrames": self.assistant_stream_frames.load(Ordering::Relaxed),
            "streamOpens": opens,
            "apiCalls": calls,
            "apiErrors": errors,
            "modules": self.modules.snapshot(),
            "voice": {
                "asrConfigured": asr.configured(),
                "model": asr.model(),
                "events": voice_stats,
            },
        })
    }
}

/// The user's home directory, reported in the `$events` `ready` frame.
pub fn home_dir() -> String {
    for key in ["USERPROFILE", "HOME"] {
        if let Ok(value) = std::env::var(key) {
            if !value.trim().is_empty() {
                return value;
            }
        }
    }
    "/".to_string()
}
