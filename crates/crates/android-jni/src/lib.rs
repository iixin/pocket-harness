//! In-process JNI entry points for the Android port of the DSH Rust Host.
//!
//! The Android app loads `libdsh_host_android.so` and calls `nativeStart` from
//! its `:agent` service. The Host runs on threads inside the app process and
//! listens on loopback only:
//!
//! ```text
//! nativeStart(stateDir, bindAddr, port, pairToken, installDir) -> handle (0 = failure)
//! nativeStop(handle)
//! nativeStatus(handle) -> {"listening":true,"port":N,"sessions":N,"uptimeMs":N,...}
//! nativeSetModelKey(key)            // in-memory only, never logged
//! nativeSetModelConfig(baseUrl, model) // legacy: arguments ignored, the endpoint is fixed
//! nativeSetAsrKey(key)              // DashScope ASR key for /voice-stream/ws
//! nativeSetAsrModel(model)          // optional model override (default qwen-audio-3.1-asr-flash-streaming)
//! nativeSetSshMachines(json, secretsDir, knownHostsPath) // remote_* (SSH) machines; secrets stay on disk
//! ```
//!
//! `installDir` is the directory the app extracted the official shell into
//! (`assets/official` → `filesDir/rhost/official`), laid out as
//! `<installDir>/dist/**` plus `<installDir>/modules/dsh/node_modules/**`. It is
//! optional: when empty or missing, the same fallback chain as the desktop host
//! (asar discovery) runs, which normally finds nothing on Android and serves the
//! placeholder page.
//!
//! Phone capability bridge: every Host started here also gets a
//! [`DeviceChannel`] that calls
//! `com.nearby.agent.core.DeviceBridge.deviceCall(method, args)` in this same
//! process. Java forwards that to the main process (`ShizukuBackend` /
//! `AccessibilityBackend`) over the `com.nearby.agent.device` provider. The
//! kernel probes `devicePing` at startup, records `backend: shizuku |
//! accessibility | none`, and routes the `device_*` tools accordingly. The
//! `[device]` log lines go to logcat under the same `[rhost]` tag.
//!
//! The Java class is `com.nearby.agent.rhost.RustHost`, hence the
//! `Java_com_nearby_agent_rhost_RustHost_*` symbol names.
//!
//! Everything else is delegated to `dsh-host`: [`Store`] gives durable state
//! (workspaces/sessions/settings under the app's files dir), and
//! [`HostServer`] is the same HTTP/WebSocket surface the desktop host serves.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use dsh_host::{
    AsrSettings, DistServer, HostContext, HostServer, HostServerOptions, HostState, ModuleRegistry,
    Store,
};
use dsh_kernel::{
    AnthropicConfig, AnthropicLlm, DeviceChannel, Event, Journal, Kernel, KernelConfig, Llm,
    MockLlm, RemoteConfig, RestoreRecord,
};
use jni::objects::{GlobalRef, JClass, JObject, JString, JValue};
use jni::sys::{jint, jlong};
use jni::{JNIEnv, JavaVM};

/// logcat tag used by every Rust-side line.
const LOG_TAG: &str = "rhost";

/// API key handed over by the app (Keystore-decrypted settings), kept in memory
/// only. It is never logged and never written to disk here.
fn app_model_key() -> &'static Mutex<Option<String>> {
    static KEY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    KEY.get_or_init(|| Mutex::new(None))
}

/// DashScope ASR credentials handed over by the app (`nativeSetAsrKey` /
/// `nativeSetAsrModel`). Also memory only: never logged, never persisted.
fn app_asr_settings() -> &'static Mutex<AsrSettings> {
    static SETTINGS: OnceLock<Mutex<AsrSettings>> = OnceLock::new();
    SETTINGS.get_or_init(|| Mutex::new(AsrSettings::default()))
}

/// Raw SSH machine metadata handed over by the app. The private keys and
/// passwords are **not** here: only `secrets_dir` and the per-machine
/// references, so Rust reads the files on demand and never logs their contents.
#[derive(Debug, Clone, Default)]
struct SshAppSettings {
    machines_json: String,
    secrets_dir: String,
    known_hosts_path: String,
}

fn app_ssh_settings() -> &'static Mutex<SshAppSettings> {
    static SETTINGS: OnceLock<Mutex<SshAppSettings>> = OnceLock::new();
    SETTINGS.get_or_init(|| Mutex::new(SshAppSettings::default()))
}

/// The live config shared by every running Host and by `nativeSetSshMachines`,
/// so a machine saved in the settings page is visible to `remote_*` at once.
fn app_remote_config() -> &'static OnceLock<Arc<RwLock<RemoteConfig>>> {
    static CONFIG: OnceLock<Arc<RwLock<RemoteConfig>>> = OnceLock::new();
    &CONFIG
}

fn remote_config_from_app() -> RemoteConfig {
    let settings = app_ssh_settings()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    RemoteConfig::from_settings(
        &settings.machines_json,
        &settings.secrets_dir,
        &settings.known_hosts_path,
    )
}

/// Shared remote config for a Host. Parsed once from the settings the app
/// handed over before `nativeStart`; later updates replace its contents.
fn shared_remote_config() -> Arc<RwLock<RemoteConfig>> {
    Arc::clone(app_remote_config().get_or_init(|| Arc::new(RwLock::new(remote_config_from_app()))))
}

/// The app's JavaVM, captured at `nativeStart`, so background Host threads (the
/// voice-stream bridge) can write to logcat under the same `[rhost]` prefix.
fn app_vm() -> &'static OnceLock<JavaVM> {
    static VM: OnceLock<JavaVM> = OnceLock::new();
    &VM
}

/// Global reference to `com.nearby.agent.core.DeviceBridge`, captured while
/// `nativeStart` still runs on a Java thread (an attached native thread's
/// `FindClass` uses the system loader and would not see app classes).
fn device_bridge_class() -> &'static OnceLock<GlobalRef> {
    static CLASS: OnceLock<GlobalRef> = OnceLock::new();
    &CLASS
}

/// Global reference to `com.nearby.agent.rhost.HostCallbacks`, captured while
/// `nativeStart` still runs on a Java thread (same reason as the device bridge).
fn host_callbacks_class() -> &'static OnceLock<GlobalRef> {
    static CLASS: OnceLock<GlobalRef> = OnceLock::new();
    &CLASS
}

/// Sessions with a running turn, derived from the kernel's own durable
/// `turn/start` / `turn/end` events (not from `session/follow` clients: a turn
/// must keep the CPU awake even when no client is attached). The app holds a
/// `PARTIAL_WAKE_LOCK` while this set is non-empty.
fn active_turns() -> &'static Mutex<HashSet<String>> {
    static ACTIVE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Tell Java whether any turn is running. Called on the kernel's own append
/// path (a Rust thread), so it attaches to the app's JavaVM first.
fn notify_turn_active(active: bool) {
    let Some(class) = host_callbacks_class().get() else {
        return;
    };
    let Some(vm) = app_vm().get() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    let result = env.call_static_method(
        class,
        "onTurnActive",
        "(Z)V",
        &[JValue::Bool(if active { 1 } else { 0 })],
    );
    if result.is_err() {
        let _ = env.exception_clear();
    }
}

/// `Store` wrapper that forwards every durable event to the real journal and
/// turns `turn/start` / `turn/end` into the wake-lock edge the app needs.
///
/// Hooking the journal (rather than a follow stream) is deliberate: the kernel
/// journals from the turn's own thread for every session, so the lock is taken
/// within microseconds of the turn starting and dropped only when the *last*
/// running turn ends, regardless of which client (official UI, overlay bubble,
/// Java `HostApi`) started it.
struct TurnWatchJournal {
    inner: Arc<dyn Journal>,
}

impl Journal for TurnWatchJournal {
    fn append(&self, session_id: &str, event: &Event) {
        self.inner.append(session_id, event);
        let edge = {
            let mut set = active_turns()
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            match event.kind.as_str() {
                "turn/start" => {
                    let was_idle = set.is_empty();
                    set.insert(session_id.to_string());
                    if was_idle {
                        Some(true)
                    } else {
                        None
                    }
                }
                "turn/end" => {
                    let removed = set.remove(session_id);
                    if removed && set.is_empty() {
                        Some(false)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if let Some(active) = edge {
            notify_turn_active(active);
        }
    }
}

/// Forgets every running turn (used when a Host is stopped while one runs) and
/// reports whether a wake-lock release is needed.
fn clear_active_turns() -> bool {
    let mut set = active_turns()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let had_any = !set.is_empty();
    set.clear();
    had_any
}

/// The Rust → Java half of the phone capability bridge.
struct JniDeviceChannel {
    class: GlobalRef,
}

impl DeviceChannel for JniDeviceChannel {
    fn call(&self, method: &str, args: &[String]) -> Result<String, String> {
        let vm = app_vm()
            .get()
            .ok_or_else(|| "JavaVM 尚未初始化（nativeStart 未执行）".to_string())?;
        let mut env = vm
            .attach_current_thread()
            .map_err(|error| format!("JNI attach 失败：{error}"))?;
        let name = env
            .new_string(method)
            .map_err(|error| format!("JNI new_string 失败：{error}"))?;
        let array = env
            .new_object_array(args.len() as jint, "java/lang/String", JObject::null())
            .map_err(|error| format!("JNI new_object_array 失败：{error}"))?;
        for (index, arg) in args.iter().enumerate() {
            let value = env
                .new_string(arg)
                .map_err(|error| format!("JNI new_string 失败：{error}"))?;
            env.set_object_array_element(&array, index as jint, &value)
                .map_err(|error| format!("JNI set_object_array_element 失败：{error}"))?;
        }
        let result = env.call_static_method(
            &self.class,
            "deviceCall",
            "(Ljava/lang/String;[Ljava/lang/String;)Ljava/lang/String;",
            &[JValue::Object(&name), JValue::Object(&array)],
        );
        let value = match result {
            Ok(value) => value,
            Err(error) => {
                let pending = env.exception_check().unwrap_or(false);
                let _ = env.exception_clear();
                return Err(format!(
                    "设备桥调用 {method} 抛异常：{error}{}",
                    if pending {
                        "（Java 侧细节见 logcat）"
                    } else {
                        ""
                    }
                ));
            }
        };
        let object = value
            .l()
            .map_err(|error| format!("设备桥返回值类型错误：{error}"))?;
        if object.is_null() {
            return Err(format!("设备桥 {method} 返回 null"));
        }
        let text: String = env
            .get_string(&JString::from(object))
            .map(|text| text.into())
            .map_err(|error| format!("JNI get_string 失败：{error}"))?;
        Ok(text)
    }
}

/// logcat sink for the kernel's `[device]` routing lines, safe from any thread.
fn device_log_sink(line: &str) {
    let Some(vm) = app_vm().get() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    android_log(&mut env, "i", line);
}

/// logcat sink for `HostContext::voice_log`, safe from any Rust thread.
fn logcat_sink(message: &str) {
    let Some(vm) = app_vm().get() else {
        return;
    };
    let Ok(mut env) = vm.attach_current_thread() else {
        return;
    };
    android_log(&mut env, "i", &format!("[voice] {message}"));
}

/// One running in-process Host.
struct HostEntry {
    /// Held only so `HostServer::drop` shuts the listener down on `nativeStop`.
    _server: HostServer,
    /// Phone-side distribution listener (`GET /dist/*`); absent when the APK
    /// carried no `assets/dist` payload.
    _dist: Option<DistServer>,
    /// Distribution listener address for the start log line.
    dist_note: String,
    context: Arc<HostContext>,
    started: Instant,
    port: u16,
    bind: String,
    token: String,
    /// Restored Session count at startup (for the start log line).
    restored: usize,
    /// Which model the kernel will use (for the start log line).
    model: String,
    /// Where the official shell came from (dir:… / discovered / MISSING …).
    install_note: String,
    /// Whether the DashScope ASR bridge is armed (never the key itself).
    asr_note: String,
    /// `backend=shizuku|accessibility|none (…)` from the device probe.
    device_note: String,
}

fn handles() -> &'static Mutex<HashMap<i64, HostEntry>> {
    static HANDLES: OnceLock<Mutex<HashMap<i64, HostEntry>>> = OnceLock::new();
    HANDLES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn next_handle() -> i64 {
    static NEXT: AtomicI64 = AtomicI64::new(1);
    NEXT.fetch_add(1, Ordering::SeqCst)
}

fn lock_handles() -> std::sync::MutexGuard<'static, HashMap<i64, HostEntry>> {
    handles()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
}

/// Log one line through `android.util.Log` so every Rust message shows up in
/// `adb logcat` under the same `[rhost]` prefix as the Java side.
fn android_log(env: &mut JNIEnv, level: &str, message: &str) {
    let result = (|| -> jni::errors::Result<()> {
        let class = env.find_class("android/util/Log")?;
        let tag = env.new_string(LOG_TAG)?;
        let text = env.new_string(message)?;
        env.call_static_method(
            class,
            level,
            "(Ljava/lang/String;Ljava/lang/String;)I",
            &[JValue::Object(&tag), JValue::Object(&text)],
        )?;
        Ok(())
    })();
    if result.is_err() {
        // Never leave a pending exception behind: the caller is Rust code that
        // keeps using this JNIEnv.
        let _ = env.exception_clear();
    }
}

fn java_string(env: &mut JNIEnv, value: JString) -> Result<String, String> {
    env.get_string(&value)
        .map(|text| text.into())
        .map_err(|error| format!("cannot read JNI string: {error}"))
}

/// Build the [`Llm`] the Host will use.
///
/// The model is **fixed**: DeepSeek official through its Anthropic-compatible
/// endpoint (`https://api.deepseek.com/anthropic`, `POST /v1/messages`,
/// `deepseek-flash`). There is exactly one configuration, shared with the
/// desktop client; nothing the app stores can swap the endpoint or the model.
///
/// Priority for the key only:
///
/// 1. the key the app handed over via `nativeSetModelKey` (the same DeepSeek key
///    its encrypted settings hold) → real DeepSeek Flash;
/// 2. a `DEEPSEEK_API_KEY` / `ANTHROPIC_API_KEY` present in the app process
///    environment (unusual on Android);
/// 3. the deterministic mock model, so the Host still boots and the UI shell is
///    testable without a network key (the CLI's fallback).
fn build_llm() -> (Arc<dyn Llm>, String) {
    let app_key = app_model_key()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(key) = app_key {
        let llm = AnthropicLlm::new(key, AnthropicConfig::deepseek(None));
        let description = format!(
            "deepseek base={} model={} (app key, anthropic)",
            llm.base_url(),
            llm.model()
        );
        return (Arc::new(llm), description);
    }
    let has_key = |name: &str| {
        std::env::var(name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    };
    for name in ["DEEPSEEK_API_KEY", "ANTHROPIC_API_KEY"] {
        if !has_key(name) {
            continue;
        }
        match AnthropicLlm::from_env_named(name, AnthropicConfig::deepseek(None)) {
            Ok(llm) => {
                let description = format!(
                    "deepseek base={} model={} (env {name})",
                    llm.base_url(),
                    llm.model()
                );
                return (Arc::new(llm), description);
            }
            Err(error) => {
                return (
                    Arc::new(MockLlm::echo()),
                    format!("mock ({name} unusable: {error})"),
                )
            }
        }
    }
    (Arc::new(MockLlm::echo()), "mock (no API key in the app process)".to_string())
}

/// Open the durable state, restore persisted Sessions, and start the HTTP
/// server on `bind`.
fn build_host(
    state_dir: &str,
    bind: &str,
    pair_token: &str,
    install_dir: &str,
    device: Option<Arc<dyn DeviceChannel>>,
    remote: Option<Arc<RwLock<RemoteConfig>>>,
) -> Result<HostEntry, String> {
    let state_dir = PathBuf::from(state_dir);
    if state_dir.as_os_str().is_empty() {
        return Err("stateDir is empty".to_string());
    }
    std::fs::create_dir_all(&state_dir)
        .map_err(|error| format!("cannot create stateDir {}: {error}", state_dir.display()))?;
    // The kernel's workspace: keep it inside the app's private state dir so
    // tool calls (fs_read/fs_write/shell) are scoped to app-owned storage.
    let cwd = state_dir.join("workspace");
    std::fs::create_dir_all(&cwd)
        .map_err(|error| format!("cannot create workspace {}: {error}", cwd.display()))?;

    let (llm, model_description) = build_llm();

    let store = Arc::new(
        Store::open(&state_dir)
            .map_err(|error| format!("cannot open state dir {}: {error}", state_dir.display()))?,
    );
    // Every durable event passes through this journal; it forwards to the Store
    // and turns turn/start / turn/end into the wake-lock edge in the app process.
    let journal: Arc<dyn Journal> = Arc::new(TurnWatchJournal {
        inner: Arc::clone(&store) as Arc<dyn Journal>,
    });
    let mut config = KernelConfig::new(&cwd);
    // The operating mode is a **session-level** choice, not a host-wide switch:
    // every new Session starts as `standard` and the user picks 本机操控
    // (`device-operator`) or 远程操控 (`remote-operator`) for that session only
    // (the official UI's new-task preset chip, persisted as `agentPreset`).
    //
    // Step budget: **0 = unlimited**, matching the official agent loop, which
    // has no per-turn step cap (`dsh-agent-loop/src/agent.ts` loops until the
    // model stops calling tools). This Host previously forced 18 here, which is
    // why phone tasks stopped after ~18 tool steps.
    //
    // Context: the default `DEFAULT_CONTEXT_BUDGET_TOKENS` already mirrors
    // `dsh-compaction-basic`'s effective trigger for a 128k window (8k output
    // reservation + 64k headroom), so the phone no longer overrides it with a
    // smaller hand-picked 48k.
    config.agent_preset = "standard".to_string();
    config.max_steps = 0;
    if device.is_some() {
        let sink: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(device_log_sink);
        dsh_kernel::device::set_log_sink(Some(sink));
    }
    let kernel = Kernel::with_journal_and_channels(llm, config, Some(journal), device, remote)
        .map_err(|error| format!("cannot initialise kernel: {error}"))?;
    let device_note = match kernel.device_status() {
        Some(status) => status.summary(),
        None => "backend=none (no DeviceBridge channel)".to_string(),
    };
    let kernel = Arc::new(kernel);

    let stored = store.load_sessions();
    let mut restored = 0usize;
    let mut metas = Vec::with_capacity(stored.len());
    for persisted in stored {
        let meta = persisted.meta;
        metas.push(meta.clone());
        let session_cwd = PathBuf::from(&meta.cwd);
        let session_cwd = if session_cwd.as_os_str().is_empty() {
            cwd.clone()
        } else {
            session_cwd
        };
        kernel.restore(RestoreRecord {
            session_id: meta.session_id,
            cwd: session_cwd,
            agent_preset: meta.agent_preset,
            workspace_id: meta.workspace_id,
            title: meta.title,
            created_at: meta.created_at,
            updated_at: meta.updated_at,
            last_prompt_at: meta.last_prompt_at,
            blank: meta.blank,
            events: persisted.events,
        });
        restored += 1;
    }

    let state = HostState::restore(
        state_dir.to_string_lossy().to_string(),
        Arc::clone(&store),
        store.load_registry(),
        store.load_settings(),
        metas,
    );
    seed_settings_namespaces(&state);
    let (modules, install_note) = {
        let install = install_dir.trim();
        let root = PathBuf::from(install);
        if !install.is_empty() && root.join("dist").join("index.html").is_file() {
            (
                Arc::new(ModuleRegistry::from_install_dir(&root)),
                format!("dir:{install}"),
            )
        } else if install.is_empty() {
            (Arc::new(ModuleRegistry::from_install()), "discovered".to_string())
        } else {
            // Say exactly what was missing so logcat is enough to diagnose it.
            (
                Arc::new(ModuleRegistry::from_install()),
                format!("MISSING {}/dist/index.html", install),
            )
        }
    };
    let context = Arc::new(HostContext::with_state(kernel, modules, state));
    context.start_watchers();

    // Voice input: the DashScope key the app decrypted from its Keystore blob.
    // Rust holds it in memory only, so `/voice-stream/ws` can spend it without
    // ever handing it to the WebView.
    let asr = app_asr_settings()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    context.set_asr_key(&asr.api_key, &asr.model);
    context.set_log_sink(std::sync::Arc::new(logcat_sink));
    let asr_note = if asr.configured() {
        format!("asr=dashscope model={}", asr.model())
    } else {
        "asr=disabled (no asr key)".to_string()
    };

    let seed = pair_token.trim().to_string();
    // The one pairing code: the Rust Host generates/rotates/persists it in
    // `<stateDir>/pair-code.json`; `agentd` only reads that file. `seed` is the
    // legacy `SettingsStore.rhostCode`, used solely for the first migration.
    let pair_code = std::sync::Arc::new(dsh_host::PairCodeStore::persisted(&state_dir, &seed));
    let server = HostServer::start(HostServerOptions {
        bind: bind.to_string(),
        pair_code: std::sync::Arc::clone(&pair_code),
        context: Arc::clone(&context),
    })
    .map_err(|error| format!("cannot listen on {bind}: {error}"))?;

    // Phone-side distribution: serve the bundle packed into the APK. The
    // listener is optional (an APK without assets/dist still runs), binds all
    // interfaces so a mesh peer can pull, and protects only `bundle.tgz` with
    // the same live pairing code as the browser token exchange.
    let (dist, dist_note) = match DistServer::start(&state_dir, pair_code) {
        Ok(Some(server)) => {
            let note = format!("{} ({} bytes bundle)", server.base_url(), server.bundle_len());
            (Some(server), note)
        }
        Ok(None) => (None, "dist assets not in this APK".to_string()),
        Err(error) => (None, format!("dist listener failed: {error}")),
    };

    let port = server.addr.port();
    Ok(HostEntry {
        _server: server,
        _dist: dist,
        dist_note,
        context,
        started: Instant::now(),
        port,
        bind: bind.to_string(),
        token: String::new(),
        restored,
        model: model_description,
        install_note,
        asr_note,
        device_note,
    })
}

/// Namespaces the official shell's first-run UI expects to exist.
///
/// A fresh Android install has no settings document at all, so the shell's
/// `WelcomeNotice` scope derives "unavailable" and renders its "cannot save the
/// acknowledgement" error before the user has clicked anything (seen on the
/// first phone boot of the official UI). An empty object is enough: the click
/// then writes `welcomeNoticeVersion` into it normally and the error is gone.
fn seed_settings_namespaces(state: &HostState) {
    const SEEDED: &[&str] = &["ui-settings-general", "ui-settings-models"];
    let described = state.settings_describe();
    let existing: Vec<String> = described
        .get("namespaces")
        .and_then(serde_json::Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| row.get("ns").and_then(serde_json::Value::as_str))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for ns in SEEDED {
        if !existing.iter().any(|name| name == ns) {
            state.settings_update(ns, &serde_json::json!({}));
        }
    }
}

/// `RustHost.nativeStart(stateDir, bindAddr, port, pairToken, installDir) -> handle`
///
/// Starts the Host and returns a positive handle, or `0` when it could not be
/// started (the reason is logged to logcat under `[rhost]`).
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeStart(
    mut env: JNIEnv,
    _class: JClass,
    state_dir: JString,
    bind_addr: JString,
    port: jint,
    pair_token: JString,
    install_dir: JString,
) -> jlong {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // Keep the VM so background Host threads (the voice bridge) can log to
        // logcat; a failure here must never stop the Host from starting.
        if let Ok(vm) = env.get_java_vm() {
            let _ = app_vm().set(vm);
        }
        // The device bridge class must be resolved here, on a Java thread.
        if let Ok(class) = env.find_class("com/nearby/agent/core/DeviceBridge") {
            match env.new_global_ref(class) {
                Ok(global) => {
                    let _ = device_bridge_class().set(global);
                }
                Err(error) => {
                    android_log(
                        &mut env,
                        "w",
                        &format!("[rhost] device bridge global ref failed: {error}"),
                    );
                }
            }
        }
        // Wake-lock callbacks (turn/start / turn/end) go to the :agent process.
        if let Ok(class) = env.find_class("com/nearby/agent/rhost/HostCallbacks") {
            match env.new_global_ref(class) {
                Ok(global) => {
                    let _ = host_callbacks_class().set(global);
                }
                Err(error) => {
                    android_log(
                        &mut env,
                        "w",
                        &format!("[rhost] host callbacks global ref failed: {error}"),
                    );
                }
            }
        } else {
            let _ = env.exception_clear();
            android_log(&mut env, "w", "[rhost] HostCallbacks class not found: turn wake lock disabled");
        }
        let device: Option<Arc<dyn DeviceChannel>> = device_bridge_class().get().map(|class| {
            Arc::new(JniDeviceChannel {
                class: class.clone(),
            }) as Arc<dyn DeviceChannel>
        });
        let state_dir = java_string(&mut env, state_dir)?;
        let bind_addr = java_string(&mut env, bind_addr)?;
        let pair_token = java_string(&mut env, pair_token)?;
        let install_dir = java_string(&mut env, install_dir)?;
        let remote = shared_remote_config();
        let host = if (0..=65535).contains(&port) {
            let addr = if bind_addr.trim().is_empty() {
                "127.0.0.1".to_string()
            } else {
                bind_addr.trim().to_string()
            };
            build_host(
                &state_dir,
                &format!("{addr}:{port}"),
                &pair_token,
                &install_dir,
                device.clone(),
                Some(Arc::clone(&remote)),
            )?
        } else {
            let addr = if bind_addr.trim().is_empty() {
                "127.0.0.1"
            } else {
                bind_addr.trim()
            };
            build_host(
                &state_dir,
                addr,
                &pair_token,
                &install_dir,
                device.clone(),
                Some(Arc::clone(&remote)),
            )?
        };
        let handle = next_handle();
        let listening = host.port;
        let sessions = host.context.kernel.list().len();
        let bind = host.bind.clone();
        let restored = host.restored;
        let model = host.model.clone();
        let install_note = host.install_note.clone();
        let asr_note = host.asr_note.clone();
        let device_note = host.device_note.clone();
        let dist_note = host.dist_note.clone();
        let modules = host.context.modules.snapshot();
        let dist = modules
            .get("dist")
            .and_then(|value| value.as_str())
            .unwrap_or("none")
            .to_string();
        let module_counts = format!(
            "modules={} missing={} dist={}",
            modules.get("modules").and_then(|value| value.as_u64()).unwrap_or(0),
            modules.get("missing").and_then(|value| value.as_u64()).unwrap_or(0),
            dist
        );
        let token_hint = if host.token.is_empty() {
            "persisted-code".to_string()
        } else {
            "explicit-code".to_string()
        };
        lock_handles().insert(handle, host);
        Ok::<(jlong, String), String>((
            handle,
            format!(
                "host started handle={handle} bind={bind} port={listening} sessions={sessions} restored={restored} model={model} {asr_note} device={device_note} dist={dist_note} token={token_hint} install={install_note} {module_counts}"
            ),
        ))
    }));

    match outcome {
        Ok(Ok((handle, line))) => {
            android_log(&mut env, "i", &format!("[rhost] {line}"));
            handle
        }
        Ok(Err(error)) => {
            android_log(&mut env, "e", &format!("[rhost] start failed: {error}"));
            0
        }
        Err(_) => {
            android_log(&mut env, "e", "[rhost] start panicked");
            0
        }
    }
}

/// `RustHost.nativeStop(handle)` — stops and frees one Host.
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeStop(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    let removed = lock_handles().remove(&handle);
    match removed {
        Some(entry) => {
            let bind = entry.bind.clone();
            // Dropping the server runs `HostServer::shutdown`, which stops the
            // accept loop and closes the listening socket.
            drop(entry);
            // A turn cut short by this stop never emits `turn/end`; release the
            // app's wake lock explicitly.
            if clear_active_turns() {
                notify_turn_active(false);
            }
            android_log(&mut env, "i", &format!("[rhost] stopped handle={handle} bind={bind}"));
        }
        None => android_log(
            &mut env,
            "w",
            &format!("[rhost] stop ignored: unknown handle {handle}"),
        ),
    }
}

/// `RustHost.nativeStatus(handle)` — JSON snapshot for the debug UI/logcat.
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeStatus(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jni::sys::jstring {
    let guard = lock_handles();
    let status = match guard.get(&handle) {
        Some(entry) => serde_json::json!({
            "listening": true,
            "port": entry.port,
            "sessions": entry.context.kernel.list().len(),
            "paired": entry.context.pairing.paired_count(),
            "uptimeMs": entry.started.elapsed().as_millis() as u64,
            "bind": entry.bind,
            "dist": entry.dist_note,
            "install": entry.install_note,
            "asr": entry.asr_note,
            "device": entry
                .context
                .kernel
                .device_status()
                .map(|status| status.to_json())
                .unwrap_or(serde_json::Value::Null),
            "stateDir": entry.context.state.store().map(|store| store.root().display().to_string()),
        }),
        None => serde_json::json!({
            "listening": false,
            "port": 0,
            "sessions": 0,
            "paired": 0,
            "uptimeMs": 0,
        }),
    };
    drop(guard);
    match env.new_string(status.to_string()) {
        Ok(text) => text.into_raw(),
        Err(error) => {
            let _ = env.exception_clear();
            android_log(&mut env, "e", &format!("[rhost] status serialization failed: {error}"));
            std::ptr::null_mut()
        }
    }
}

/// `RustHost.nativeSetModelKey(key)` — hand the app's DeepSeek key to the Host.
///
/// The key is held in memory only, never logged and never persisted by Rust.
/// It takes effect on the next `nativeStart` (call this before starting, or
/// restart the Host after the user edits the key).
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeSetModelKey(
    mut env: JNIEnv,
    _class: JClass,
    key: JString,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        java_string(&mut env, key)
    }));
    let line = match outcome {
        Ok(Ok(key)) => {
            let trimmed = key.trim().to_string();
            let present = !trimmed.is_empty();
            *app_model_key()
                .lock()
                .unwrap_or_else(|poison| poison.into_inner()) =
                if present { Some(trimmed) } else { None };
            format!("model key {}", if present { "installed (redacted)" } else { "cleared" })
        }
        Ok(Err(error)) => format!("model key not installed: {error}"),
        Err(_) => "model key not installed: JNI panic".to_string(),
    };
    android_log(&mut env, "i", &format!("[rhost] {line}"));
}

/// `RustHost.nativeSetAsrKey(key)` — the DashScope key for `/voice-stream/ws`.
///
/// Read from the app's Keystore-encrypted settings and kept in memory only: it
/// is never printed, never logged and never written to disk by Rust. It takes
/// effect on the next `nativeStart`.
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeSetAsrKey(
    mut env: JNIEnv,
    _class: JClass,
    key: JString,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        java_string(&mut env, key)
    }));
    let line = match outcome {
        Ok(Ok(key)) => {
            let trimmed = key.trim().to_string();
            let present = !trimmed.is_empty();
            {
                let mut settings = app_asr_settings()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                settings.api_key = if present { trimmed } else { String::new() };
            }
            format!(
                "asr key {}",
                if present {
                    "installed (redacted)"
                } else {
                    "cleared"
                }
            )
        }
        Ok(Err(error)) => format!("asr key not installed: {error}"),
        Err(_) => "asr key not installed: JNI panic".to_string(),
    };
    android_log(&mut env, "i", &format!("[rhost] {line}"));
}

/// `RustHost.nativeSetAsrModel(model)` — optional DashScope ASR model override.
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeSetAsrModel(
    mut env: JNIEnv,
    _class: JClass,
    model: JString,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        java_string(&mut env, model)
    }));
    let line = match outcome {
        Ok(Ok(model)) => {
            let trimmed = model.trim().to_string();
            let effective = {
                let mut settings = app_asr_settings()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                settings.model = trimmed;
                settings.model().to_string()
            };
            format!("asr model={effective}")
        }
        Ok(Err(error)) => format!("asr model not installed: {error}"),
        Err(_) => "asr model not installed: JNI panic".to_string(),
    };
    android_log(&mut env, "i", &format!("[rhost] {line}"));
}

/// `RustHost.nativeSetModelConfig(baseUrl, model)` — **legacy, pinned**.
///
/// The model endpoint is fixed by [`build_llm`]: DeepSeek official, Anthropic
/// protocol, `https://api.deepseek.com/anthropic` + `deepseek-flash`. The two
/// arguments are therefore ignored (they are only accepted so an older APK
/// keeps working); nothing the app passes can change the provider, the base URL
/// or the model. The key itself is passed separately by `nativeSetModelKey`.
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeSetModelConfig(
    mut env: JNIEnv,
    _class: JClass,
    base_url: JString,
    model: JString,
) {
    let requested = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let base_url = java_string(&mut env, base_url)?;
        let model = java_string(&mut env, model)?;
        Ok::<(String, String), String>((base_url, model))
    }));
    let ignored = match requested {
        Ok(Ok((base_url, model))) => format!(
            " (ignored base={} model={})",
            if base_url.trim().is_empty() { "<empty>" } else { base_url.trim() },
            if model.trim().is_empty() { "<empty>" } else { model.trim() }
        ),
        Ok(Err(error)) => format!(" (arguments unreadable: {error})"),
        Err(_) => " (arguments unreadable: JNI panic)".to_string(),
    };
    android_log(
        &mut env,
        "i",
        &format!(
            "[rhost] model config fixed provider=deepseek base={} model={} protocol=anthropic{ignored}",
            dsh_kernel::ANTHROPIC_DEFAULT_BASE_URL,
            dsh_kernel::ANTHROPIC_DEFAULT_MODEL
        ),
    );
}

/// `RustHost.nativeSetSshMachines(machinesJson, secretsDir, knownHostsPath)` —
/// hands the Keystore-decrypted `sshMachines` metadata to Rust.
///
/// Only machine metadata and the two app-private **paths** cross JNI. Private
/// keys and passwords stay in `secretsDir` and are read on demand; nothing here
/// is echoed to logcat beyond a count. When a Host is already running the shared
/// config is replaced in place, so saved machines take effect immediately.
#[no_mangle]
pub extern "system" fn Java_com_nearby_agent_rhost_RustHost_nativeSetSshMachines(
    mut env: JNIEnv,
    _class: JClass,
    machines: JString,
    secrets_dir: JString,
    known_hosts: JString,
) {
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let machines = java_string(&mut env, machines)?;
        let secrets_dir = java_string(&mut env, secrets_dir)?;
        let known_hosts = java_string(&mut env, known_hosts)?;
        Ok::<(String, String, String), String>((machines, secrets_dir, known_hosts))
    }));
    let line = match outcome {
        Ok(Ok((machines, secrets_dir, known_hosts))) => {
            let count = serde_json::from_str::<serde_json::Value>(&machines)
                .ok()
                .and_then(|value| {
                    value
                        .as_array()
                        .map(|rows| rows.len())
                        .or_else(|| value.get("machines").and_then(|rows| rows.as_array()).map(|rows| rows.len()))
                })
                .unwrap_or(0);
            {
                let mut settings = app_ssh_settings()
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                settings.machines_json = machines;
                settings.secrets_dir = secrets_dir;
                settings.known_hosts_path = known_hosts;
            }
            if let Some(shared) = app_remote_config().get() {
                if let Ok(mut config) = shared.write() {
                    *config = remote_config_from_app();
                }
            }
            format!("ssh machines updated: {count} (secrets redacted)")
        }
        Ok(Err(error)) => format!("ssh machines not installed: {error}"),
        Err(_) => "ssh machines not installed: JNI panic".to_string(),
    };
    android_log(&mut env, "i", &format!("[rhost] {line}"));
}
