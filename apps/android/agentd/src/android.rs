//! JNI entry points used by the Android `:agent` process.
//!
//! Kotlin owns process lifecycle, storage, and the API key; Rust owns the HTTP
//! agent. `start` binds an ephemeral loopback port, reports it back, and then
//! serves until the process dies.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use android_logger::Config as LogConfig;
use jni::objects::{GlobalRef, JClass, JValue, JString};
use jni::sys::{jint, jstring};
use jni::{JNIEnv, JavaVM};
use log::LevelFilter;

use crate::config::Config;
use crate::server;

static LAST_ERROR: Mutex<String> = Mutex::new(String::new());

/// Cached at `start` time, while the native method's class loader is available.
static JVM: OnceLock<JavaVM> = OnceLock::new();
static CALLBACK_CLASS: OnceLock<GlobalRef> = OnceLock::new();
const CALLBACK_CLASS_NAME: &str = "com/nearby/agent/core/AgentEvents";
static DEVICE_CLASS: OnceLock<GlobalRef> = OnceLock::new();
const DEVICE_CLASS_NAME: &str = "com/nearby/agent/core/DeviceBridge";
static PAIRING_CLASS: OnceLock<GlobalRef> = OnceLock::new();
const PAIRING_CLASS_NAME: &str = "com/nearby/agent/PairingBridge";

fn set_error(message: impl Into<String>) {
    let message = message.into();
    log::error!("{message}");
    if let Ok(mut slot) = LAST_ERROR.lock() {
        *slot = message;
    }
}

fn read(env: &mut JNIEnv, value: &JString) -> Result<String, String> {
    env.get_string(value)
        .map(|value| value.into())
        .map_err(|error| format!("jni string: {error}"))
}

fn init_callbacks(env: &mut JNIEnv) {
    if JVM.get().is_none() {
        match env.get_java_vm() {
            Ok(vm) => {
                let _ = JVM.set(vm);
            }
            Err(error) => log::warn!("get_java_vm failed: {error}"),
        }
    }
    if CALLBACK_CLASS.get().is_none() {
        match env.find_class(CALLBACK_CLASS_NAME) {
            Ok(class) => match env.new_global_ref(class) {
                Ok(global) => {
                    let _ = CALLBACK_CLASS.set(global);
                }
                Err(error) => log::warn!("new_global_ref({CALLBACK_CLASS_NAME}) failed: {error}"),
            },
            Err(error) => {
                log::warn!("find_class({CALLBACK_CLASS_NAME}) failed: {error}");
                // A failed FindClass leaves a pending Java exception; clear it
                // or the next JNI call aborts the process.
                let _ = env.exception_clear();
            }
        }
    }
    if DEVICE_CLASS.get().is_none() {
        match env.find_class(DEVICE_CLASS_NAME) {
            Ok(class) => match env.new_global_ref(class) {
                Ok(global) => {
                    let _ = DEVICE_CLASS.set(global);
                }
                Err(error) => log::warn!("new_global_ref({DEVICE_CLASS_NAME}) failed: {error}"),
            },
            Err(error) => {
                log::warn!("find_class({DEVICE_CLASS_NAME}) failed: {error}");
                let _ = env.exception_clear();
            }
        }
    }
    if PAIRING_CLASS.get().is_none() {
        match env.find_class(PAIRING_CLASS_NAME) {
            Ok(class) => match env.new_global_ref(class) {
                Ok(global) => {
                    let _ = PAIRING_CLASS.set(global);
                }
                Err(error) => log::warn!("new_global_ref({PAIRING_CLASS_NAME}) failed: {error}"),
            },
            Err(error) => {
                log::warn!("find_class({PAIRING_CLASS_NAME}) failed: {error}");
                let _ = env.exception_clear();
            }
        }
    }
}

/// Calls a static `String... -> String` method on one of the cached Java bridge
/// classes from any Rust thread.
fn static_string_call(
    slot: &OnceLock<GlobalRef>,
    missing: &str,
    method: &str,
    args: &[&str],
) -> Result<String, String> {
    let vm = JVM.get().ok_or_else(|| "JNI 未初始化".to_string())?;
    let class = slot.get().ok_or_else(|| missing.to_string())?;
    let mut guard = vm
        .attach_current_thread()
        .map_err(|error| format!("JNI attach: {error}"))?;
    let env: &mut JNIEnv = &mut guard;
    let class_object = env
        .new_local_ref(class.as_obj())
        .map_err(|error| format!("JNI class ref: {error}"))?;
    let mut owned = Vec::with_capacity(args.len());
    for arg in args {
        owned.push(
            env.new_string(*arg)
                .map_err(|error| format!("JNI string: {error}"))?,
        );
    }
    let values: Vec<JValue> = owned
        .iter()
        .map(|value| JValue::Object(value.as_ref()))
        .collect();
    let signature = format!(
        "({})Ljava/lang/String;",
        "Ljava/lang/String;".repeat(args.len())
    );
    let result = env
        .call_static_method(JClass::from(class_object), method, signature, &values)
        .map_err(|error| format!("JNI {method}: {error}"))?;
    let object = result
        .l()
        .map_err(|error| format!("JNI return: {error}"))?;
    let text: String = env
        .get_string(&JString::from(object))
        .map_err(|error| format!("JNI text: {error}"))?
        .into();
    Ok(text)
}

/// Calls a static String->String method on `DeviceBridge` from any Rust thread.
pub fn device_call(method: &str, args: &[&str]) -> Result<String, String> {
    static_string_call(&DEVICE_CLASS, "设备桥未初始化", method, args)
}

/// Calls a static String->String method on `PairingBridge` (encrypted pairing
/// config writes) from any Rust thread.
pub fn pairing_call(method: &str, args: &[&str]) -> Result<String, String> {
    static_string_call(&PAIRING_CLASS, "配对桥未初始化", method, args)
}

/// Invokes a static method on `AgentEvents` from any Rust thread.
fn emit<F>(callback: F)
where
    F: FnOnce(&mut JNIEnv, JClass) -> jni::errors::Result<()>,
{
    let (Some(vm), Some(global)) = (JVM.get(), CALLBACK_CLASS.get()) else {
        return;
    };
    let Ok(mut guard) = vm.attach_current_thread() else {
        return;
    };
    let env: &mut JNIEnv = &mut guard;
    match env.new_local_ref(global.as_obj()) {
        Ok(object) => {
            if let Err(error) = callback(env, JClass::from(object)) {
                log::warn!("java callback failed: {error}");
            }
        }
        Err(error) => log::warn!("java callback local ref failed: {error}"),
    }
}

pub fn emit_turn_active(active: bool) {
    emit(|env, class| {
        env.call_static_method(
            class,
            "onTurnActive",
            "(Z)V",
            &[JValue::Bool(active as u8)],
        )?;
        Ok(())
    });
}

pub fn emit_pending(session: &str, id: &str, kind: &str, detail: &str, meta: &str) {
    emit(|env, class| {
        let session = env.new_string(session)?;
        let id = env.new_string(id)?;
        let kind = env.new_string(kind)?;
        let detail = env.new_string(detail)?;
        let meta = env.new_string(meta)?;
        env.call_static_method(
            class,
            "onPending",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            &[
                JValue::Object(session.as_ref()),
                JValue::Object(id.as_ref()),
                JValue::Object(kind.as_ref()),
                JValue::Object(detail.as_ref()),
                JValue::Object(meta.as_ref()),
            ],
        )?;
        Ok(())
    });
}

pub fn emit_pending_resolved(id: &str) {
    emit(|env, class| {
        let id = env.new_string(id)?;
        env.call_static_method(
            class,
            "onPendingResolved",
            "(Ljava/lang/String;)V",
            &[JValue::Object(id.as_ref())],
        )?;
        Ok(())
    });
}

pub fn emit_task_finished(session_id: &str, task_id: &str, goal: &str, status: &str, result: &str) {
    emit(|env, class| {
        let session_id = env.new_string(session_id)?;
        let task_id = env.new_string(task_id)?;
        let goal = env.new_string(goal)?;
        let status = env.new_string(status)?;
        let result = env.new_string(result)?;
        env.call_static_method(
            class,
            "onTaskFinished",
            "(Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
            &[
                JValue::Object(session_id.as_ref()),
                JValue::Object(task_id.as_ref()),
                JValue::Object(goal.as_ref()),
                JValue::Object(status.as_ref()),
                JValue::Object(result.as_ref()),
            ],
        )?;
        Ok(())
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_nearby_agent_core_AgentNative_start<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    web_dir: JString<'local>,
    data_dir: JString<'local>,
    token: JString<'local>,
    config_json: JString<'local>,
) -> jint {
    android_logger::init_once(
        LogConfig::default()
            .with_max_level(LevelFilter::Info)
            .with_tag("agentd"),
    );
    init_callbacks(&mut env);

    let inputs = (|| -> Result<(String, String, String, String), String> {
        let web_dir = read(&mut env, &web_dir)?;
        let data_dir = read(&mut env, &data_dir)?;
        let token = read(&mut env, &token)?;
        let config_json = read(&mut env, &config_json)?;
        Ok((web_dir, data_dir, token, config_json))
    })();

    let (web_dir, data_dir, token, config_json) = match inputs {
        Ok(values) => values,
        Err(error) => {
            set_error(error);
            return -1;
        }
    };

    if token.trim().is_empty() {
        set_error("empty agent token");
        return -1;
    }

    let mut config = Config::from_json(&config_json);
    config.web_dir = web_dir.clone();
    config.data_dir = data_dir.clone();

    let (tx, rx) = std::sync::mpsc::channel::<Result<u16, String>>();
    let spawned = std::thread::Builder::new()
        .name("agentd-runtime".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    let _ = tx.send(Err(format!("tokio runtime: {error}")));
                    return;
                }
            };
            runtime.block_on(async move {
                let listener = match tokio::net::TcpListener::bind("127.0.0.1:0").await {
                    Ok(listener) => listener,
                    Err(error) => {
                        let _ = tx.send(Err(format!("bind loopback: {error}")));
                        return;
                    }
                };
                let port = match listener.local_addr() {
                    Ok(address) => address.port(),
                    Err(error) => {
                        let _ = tx.send(Err(format!("local_addr: {error}")));
                        return;
                    }
                };
                let _ = tx.send(Ok(port));
                log::info!(
                    "agentd listening on 127.0.0.1:{port} web={web_dir} data={data_dir} model={}",
                    config.model
                );
                if let Err(error) = server::run(config, token, listener).await {
                    set_error(format!("agentd stopped: {error:#}"));
                }
            });
        });

    if let Err(error) = spawned {
        set_error(format!("spawn agent thread: {error}"));
        return -1;
    }

    match rx.recv_timeout(Duration::from_secs(10)) {
        Ok(Ok(port)) => port as jint,
        Ok(Err(error)) => {
            set_error(error);
            -2
        }
        Err(_) => {
            set_error("agentd did not bind within 10s");
            -3
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_nearby_agent_core_AgentNative_lastError<'local>(
    env: JNIEnv<'local>,
    _class: JClass<'local>,
) -> jstring {
    let message = LAST_ERROR
        .lock()
        .map(|value| value.clone())
        .unwrap_or_default();
    env.new_string(message)
        .map(|value| value.into_raw())
        .unwrap_or(std::ptr::null_mut())
}
