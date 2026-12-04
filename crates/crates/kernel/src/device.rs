//! Phone device tools: **Shizuku first, accessibility fallback**.
//!
//! The kernel runs on the desktop too, where no phone exists. Everything phone
//! shaped therefore goes through [`DeviceChannel`], a small transport trait:
//!
//! * on Android the JNI crate implements it by calling
//!   `com.nearby.agent.core.DeviceBridge.deviceCall(method, args)` inside the
//!   app process, and Java routes the call to `ShizukuBackend` (shell, uid 2000)
//!   or `AccessibilityBackend` (semantic UI control);
//! * on the desktop it is absent, so the `device_*` tools are not advertised to
//!   the model at all (and a direct call answers a readable error).
//!
//! Backend routing is decided **here**, not in Java, so the Rust log line is the
//! authoritative record of which path ran:
//!
//! | tool | shizuku | accessibility | none |
//! |------|---------|---------------|------|
//! | `device_ui_tree` | `uiTree` (uiautomator dump + XML) | `uiTreeA11y` | readable error |
//! | `device_tap` | `tapShell` / `tapNode` | `tapA11y` / `tapNode` | readable error |
//! | `device_swipe` | `swipeShell` | `swipeA11y` | readable error |
//! | `device_text` ASCII | `typeInputText` (`input text`) | `typeA11y` (ACTION_SET_TEXT) | readable error |
//! | `device_text` 中文/emoji | `typeSmart` → a11y SET_TEXT, else 剪贴板+粘贴 | `typeSmart` | readable error |
//! | `device_key` | `keyShell` (`input keyevent`) | `keyA11y` (global action) | readable error |
//! | `device_screenshot` | `screenshotShizuku` (`screencap -p`) | `screenshotProjection` | readable error |
//! | `device_apps` | `apps` (pm/am) | `apps` (PackageManager/current focus) | readable error |
//! | `device_notifications` | `notificationsShell` (`dumpsys notification`) | `notificationsA11y` (listener ring buffer) | readable error |
//! | `device_intent` | `intentShell` (`am start -a -d`) | `intentApp` (`startActivity`) | readable error |
//! | `device_status` | `devicePing` | `devicePing` | `devicePing` (still answers) |
//!
//! Every failure carries a cause **and** the next step (start Shizuku, grant it,
//! enable the accessibility service, grant screen capture), because the model
//! (and the user) must be able to act on it without reading Java source.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::Instant;

use serde_json::{json, Value};

use crate::llm::ToolSpec;
use crate::tools::ToolOutcome;

pub const DEVICE_STATUS: &str = "device_status";
pub const DEVICE_UI_TREE: &str = "device_ui_tree";
pub const DEVICE_TAP: &str = "device_tap";
pub const DEVICE_SWIPE: &str = "device_swipe";
pub const DEVICE_TEXT: &str = "device_text";
pub const DEVICE_KEY: &str = "device_key";
pub const DEVICE_SCREENSHOT: &str = "device_screenshot";
pub const DEVICE_APPS: &str = "device_apps";
pub const DEVICE_NOTIFICATIONS: &str = "device_notifications";
pub const DEVICE_INTENT: &str = "device_intent";

/// Every device tool name, in catalogue order.
pub const DEVICE_TOOLS: &[&str] = &[
    DEVICE_STATUS,
    DEVICE_UI_TREE,
    DEVICE_TAP,
    DEVICE_SWIPE,
    DEVICE_TEXT,
    DEVICE_KEY,
    DEVICE_SCREENSHOT,
    DEVICE_APPS,
    DEVICE_NOTIFICATIONS,
    DEVICE_INTENT,
];

/// The path from the Rust kernel to the phone capability bridge.
pub trait DeviceChannel: Send + Sync {
    /// Call one bridge method with positional string arguments. The bridge
    /// returns a JSON object string (`{"ok":true,…}` / `{"ok":false,"error":…}`).
    fn call(&self, method: &str, args: &[String]) -> Result<String, String>;
}

/// Which capability backend the app reported at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceBackend {
    Shizuku,
    Accessibility,
    None,
}

impl DeviceBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            DeviceBackend::Shizuku => "shizuku",
            DeviceBackend::Accessibility => "accessibility",
            DeviceBackend::None => "none",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "shizuku" => DeviceBackend::Shizuku,
            "accessibility" | "a11y" => DeviceBackend::Accessibility,
            _ => DeviceBackend::None,
        }
    }

    pub fn usable(self) -> bool {
        !matches!(self, DeviceBackend::None)
    }
}

/// Backend snapshot handed over by `devicePing` at startup (and refreshed by
/// `device_status` / whenever a routed call fails).
#[derive(Debug, Clone)]
pub struct DeviceStatus {
    pub backend: DeviceBackend,
    pub shizuku_running: bool,
    pub shizuku_granted: bool,
    pub shizuku_version: i64,
    pub accessibility: bool,
    pub screen_capture: bool,
    pub android: String,
    /// One human sentence from the app (why the backend is what it is).
    pub detail: String,
}

impl Default for DeviceStatus {
    fn default() -> Self {
        Self {
            backend: DeviceBackend::None,
            shizuku_running: false,
            shizuku_granted: false,
            shizuku_version: 0,
            accessibility: false,
            screen_capture: false,
            android: String::new(),
            detail: "尚未探测设备后端".to_string(),
        }
    }
}

impl DeviceStatus {
    pub fn from_value(value: &Value) -> Self {
        let shizuku = value.get("shizuku").cloned().unwrap_or(Value::Null);
        let flag = |value: &Value, key: &str| {
            value.get(key).and_then(Value::as_bool).unwrap_or(false)
        };
        let backend_raw = value
            .get("backend")
            .and_then(Value::as_str)
            .unwrap_or("none");
        Self {
            backend: DeviceBackend::parse(backend_raw),
            shizuku_running: flag(&shizuku, "running"),
            shizuku_granted: flag(&shizuku, "granted"),
            shizuku_version: shizuku.get("version").and_then(Value::as_i64).unwrap_or(0),
            accessibility: flag(value, "accessibility"),
            screen_capture: flag(value, "screenCapture"),
            android: value
                .get("android")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            detail: value
                .get("detail")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        }
    }

    /// One line for the system/settings surface, e.g.
    /// `backend=shizuku (Shizuku v13 已授权; 无障碍 开; 截屏授权 是)`.
    pub fn summary(&self) -> String {
        format!(
            "backend={} (Shizuku 运行={} 已授权={}{}; 无障碍 服务={}; 截屏授权={}; Android {})",
            self.backend.as_str(),
            self.shizuku_running,
            self.shizuku_granted,
            if self.shizuku_version > 0 {
                format!(" v{}", self.shizuku_version)
            } else {
                String::new()
            },
            self.accessibility,
            self.screen_capture,
            if self.android.is_empty() {
                "?"
            } else {
                self.android.as_str()
            }
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "ok": true,
            "backend": self.backend.as_str(),
            "shizuku": {
                "running": self.shizuku_running,
                "granted": self.shizuku_granted,
                "version": self.shizuku_version,
            },
            "accessibility": self.accessibility,
            "screenCapture": self.screen_capture,
            "android": self.android,
            "detail": self.detail,
        })
    }

    /// What the user (or model) should do to make this backend usable.
    pub fn next_step(&self) -> String {
        if !self.shizuku_running && !self.accessibility {
            return "两条路任选其一：① 在电脑执行 `adb shell sh /storage/emulated/0/Android/data/moe.shizuku.privileged.api/start.sh` 启动 Shizuku（手机需已开 USB/无线调试）；② 打开「设置 → 无障碍 → Nearby Agent」开启无障碍服务。"
                .to_string();
        }
        if !self.shizuku_running {
            return "Shizuku 未运行：在电脑执行 `adb shell sh /storage/emulated/0/Android/data/moe.shizuku.privileged.api/start.sh`，然后在 Shizuku 应用里给 nearby-agent 授权；或继续用无障碍服务（能力较弱：不能 am/pm/screencap）。"
                .to_string();
        }
        if !self.shizuku_granted {
            return "Shizuku 已运行但 nearby-agent 没有授权：打开 Shizuku 应用 → 「授权」里勾选 nearby-agent（或重启 App 时在弹出的授权框点允许）。"
                .to_string();
        }
        "后端可用；如果某个工具仍失败，先用 device_ui_tree 重新观察当前界面再重试。".to_string()
    }
}

// ---------------------------------------------------------------------------
// Rust-side log sink (installed by the Android JNI layer → logcat `[rhost]`)
// ---------------------------------------------------------------------------

type LogFn = dyn Fn(&str) + Send + Sync + 'static;

fn log_sink() -> &'static Mutex<Option<Arc<LogFn>>> {
    static SINK: OnceLock<Mutex<Option<Arc<LogFn>>>> = OnceLock::new();
    SINK.get_or_init(|| Mutex::new(None))
}

/// Install the sink the device layer writes to (logcat on Android, stderr in
/// tests). Passing `None` removes it.
pub fn set_log_sink(sink: Option<Arc<LogFn>>) {
    *log_sink().lock().unwrap_or_else(|poison| poison.into_inner()) = sink;
}

fn log_line(line: &str) {
    let sink = log_sink()
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .clone();
    if let Some(sink) = sink {
        sink(line);
    }
}

/// Whether a device channel is registered right now (the host advertises the
/// `device_*` tool specs only when this is true).
static CHANNEL_PRESENT: AtomicBool = AtomicBool::new(false);

pub fn channel_available() -> bool {
    CHANNEL_PRESENT.load(Ordering::SeqCst)
}

// ---------------------------------------------------------------------------
// DeviceTools: the router + executor held by ToolRuntime
// ---------------------------------------------------------------------------

pub struct DeviceTools {
    channel: Arc<dyn DeviceChannel>,
    status: RwLock<DeviceStatus>,
}

impl std::fmt::Debug for DeviceTools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceTools")
            .field("status", &self.status())
            .finish()
    }
}

impl DeviceTools {
    /// Wrap a channel and probe the backend (`devicePing`). A failed probe does
    /// not fail the kernel: the tools then report `backend=none` readably.
    pub fn attach(channel: Arc<dyn DeviceChannel>) -> Self {
        CHANNEL_PRESENT.store(true, Ordering::SeqCst);
        let status = Self::probe(&channel);
        log_line(&format!("[device] probe {}", status.summary()));
        Self {
            channel,
            status: RwLock::new(status),
        }
    }

    pub fn backend(&self) -> DeviceBackend {
        self.status()
            .backend
    }

    pub fn status(&self) -> DeviceStatus {
        self.status
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Re-run `devicePing` and cache the result.
    pub fn refresh(&self) -> DeviceStatus {
        let status = Self::probe(&self.channel);
        *self
            .status
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = status.clone();
        status
    }

    fn probe(channel: &Arc<dyn DeviceChannel>) -> DeviceStatus {
        match channel.call("devicePing", &[]) {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(value) if value.get("ok").and_then(Value::as_bool) == Some(true) => {
                    DeviceStatus::from_value(&value)
                }
                Ok(value) => DeviceStatus {
                    detail: value
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("设备桥探测失败")
                        .to_string(),
                    ..DeviceStatus::default()
                },
                Err(cause) => DeviceStatus {
                    detail: format!("设备桥探测返回非 JSON：{cause}"),
                    ..DeviceStatus::default()
                },
            },
            Err(cause) => DeviceStatus {
                detail: format!("设备桥不可用：{cause}"),
                ..DeviceStatus::default()
            },
        }
    }

    /// The `tools` entries advertised when a channel is present.
    pub fn specs() -> Vec<ToolSpec> {
        vec![
            ToolSpec {
                name: DEVICE_STATUS.into(),
                description: "查询手机操控后端（shizuku / accessibility / none）与授权状态：Shizuku 是否运行/已授权、无障碍服务、截屏授权。设备任务开始前先调用它；工具报错后也先调用它确认降级原因。".into(),
                parameters: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            },
            ToolSpec {
                name: DEVICE_UI_TREE.into(),
                description: "读取当前屏幕的界面节点树。优先 Shizuku `uiautomator dump` 解析 XML，失败退无障碍节点树。返回精简节点：nodeId/text/desc/id/class/bounds/clickable/scrollable。任何点击前必须先观察；操作后再次观察验证。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "maxNodes": { "type": "integer", "description": "最多返回多少个节点（默认 120，上限 400）。" }
                    },
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_TAP.into(),
                description: "点击屏幕。传 nodeId（来自最近一次 device_ui_tree）或 x/y 坐标。不要盲点：坐标必须来自最近一次 ui_tree 的 bounds 中心；点完必须重新观察验证。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "nodeId": { "type": "string", "description": "device_ui_tree 返回的 nodeId，例如 n12。" },
                        "x": { "type": "integer", "description": "屏幕 x 坐标（像素）。" },
                        "y": { "type": "integer", "description": "屏幕 y 坐标（像素）。" }
                    },
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_SWIPE.into(),
                description: "滑动屏幕（列表滚动、翻页、下拉刷新）。用 ui_tree 里 scrollable=true 的区域计算起点终点，滑动后再观察验证。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "x1": { "type": "integer" },
                        "y1": { "type": "integer" },
                        "x2": { "type": "integer" },
                        "y2": { "type": "integer" },
                        "durationMs": { "type": "integer", "description": "滑动时长，默认 300ms。" }
                    },
                    "required": ["x1", "y1", "x2", "y2"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_TEXT.into(),
                description: "在当前焦点输入框输入文本。纯 ASCII 走 Shizuku `input text`；中文/emoji 自动改走无障碍 ACTION_SET_TEXT，失败再走剪贴板+粘贴（返回 branch 字段说明实际分支）。发送消息等对外可见操作，先向用户确认。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "要输入的文本。" }
                    },
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_KEY.into(),
                description: "发送系统按键：home / back / recents / notifications / enter。back 常用于验证返回上一级。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "key": {
                            "type": "string",
                            "enum": ["home", "back", "recents", "notifications", "enter"],
                            "description": "目标按键。"
                        }
                    },
                    "required": ["key"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_SCREENSHOT.into(),
                description: "截屏。优先 Shizuku `screencap -p`（无弹窗），失败退 MediaProjection（需要用户先授权截屏）。返回手机上的 png 路径、字节数、分辨率和实际使用的 method。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "可选文件名后缀（字母数字/下划线/短横线）。" }
                    },
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_APPS.into(),
                description: "应用管理。action=list 列包名（query 过滤）；start 启动应用（package 或 component，如 com.tencent.mm/.ui.LauncherUI）；stop 强制停止（需 Shizuku）；foreground 查前台包名/Activity。启动/停止属于影响设备状态的操作。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "start", "stop", "foreground"] },
                        "package": { "type": "string", "description": "包名，如 com.tencent.mm。" },
                        "component": { "type": "string", "description": "显式组件，如 com.tencent.mm/.ui.LauncherUI。" },
                        "query": { "type": "string", "description": "list 的包名子串过滤。" }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_NOTIFICATIONS.into(),
                description: "读取最近通知：优先 Shizuku `dumpsys notification` 解析（包名/标题/正文），失败退通知监听服务缓存。适合先看通知再决定是否点开。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "limit": { "type": "integer", "description": "最多返回条数（默认 10，上限 30）。" }
                    },
                    "additionalProperties": false
                }),
            },
            ToolSpec {
                name: DEVICE_INTENT.into(),
                description: "用 intent 打开界面：Shizuku `am start -a <action> -d <uri>` 或显式组件；没有 Shizuku 时退 startActivity（可能被系统限制）。打开外部 App/网页属于对外可见操作。".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "description": "intent action，例如 android.intent.action.VIEW。" },
                        "uri": { "type": "string", "description": "data uri，例如 https://… 或 weixin://…。" },
                        "component": { "type": "string", "description": "可选显式组件 package/Class。" }
                    },
                    "required": ["action"],
                    "additionalProperties": false
                }),
            },
        ]
    }

    pub fn execute(&self, name: &str, args: &Value) -> ToolOutcome {
        let started = Instant::now();
        let outcome = self.dispatch(name, args);
        log_line(&format!(
            "[device] tool={name} backend={} ok={} ms={} args={}",
            self.backend().as_str(),
            !outcome.is_error,
            started.elapsed().as_millis(),
            summarize_args(name, args)
        ));
        outcome
    }

    fn dispatch(&self, name: &str, args: &Value) -> ToolOutcome {
        match name {
            DEVICE_STATUS => self.device_status(),
            DEVICE_UI_TREE => self.device_ui_tree(args),
            DEVICE_TAP => self.device_tap(args),
            DEVICE_SWIPE => self.device_swipe(args),
            DEVICE_TEXT => self.device_text(args),
            DEVICE_KEY => self.device_key(args),
            DEVICE_SCREENSHOT => self.device_screenshot(args),
            DEVICE_APPS => self.device_apps(args),
            DEVICE_NOTIFICATIONS => self.device_notifications(args),
            DEVICE_INTENT => self.device_intent(args),
            other => ToolOutcome::err(format!(
                "未知设备工具 `{other}`；可用：{}",
                DEVICE_TOOLS.join(", ")
            )),
        }
    }

    // ---- tools ----

    fn device_status(&self) -> ToolOutcome {
        let mut status = self.refresh();
        status.detail = if status.detail.is_empty() {
            status.next_step()
        } else {
            status.detail.clone()
        };
        let mut value = status.to_json();
        value["nextStep"] = json!(status.next_step());
        value["tools"] = json!(DEVICE_TOOLS);
        ToolOutcome::ok(value.to_string())
    }

    fn device_ui_tree(&self, args: &Value) -> ToolOutcome {
        let max_nodes = args
            .get("maxNodes")
            .and_then(Value::as_u64)
            .unwrap_or(120)
            .clamp(1, 400)
            .to_string();
        let status = self.status();
        match status.backend {
            DeviceBackend::Shizuku => match self.call_ok("uiTree", &[max_nodes.clone()]) {
                Ok(mut value) => {
                    value["routedBy"] = json!("rust:shizuku");
                    ToolOutcome::ok(trim_tree(value, TREE_MAX_CHARS).to_string())
                }
                Err(primary) => {
                    // uiautomator dump failed (idle state, secure window, ...):
                    // fall back to the accessibility tree when the service is up.
                    if !status.accessibility {
                        return ToolOutcome::err(format!(
                            "device_ui_tree 失败：Shizuku 后端读界面树失败：{primary}\n无障碍服务也未开启，无法兜底。\n下一步：{}\n当前后端：{}",
                            status.next_step(),
                            status.summary()
                        ));
                    }
                    match self.call_ok("uiTreeA11y", &[max_nodes]) {
                        Ok(mut value) => {
                            value["fallback"] = json!(format!("uiautomator 失败，已退无障碍：{primary}"));
                            value["routedBy"] = json!("rust:shizuku→accessibility");
                            ToolOutcome::ok(trim_tree(value, TREE_MAX_CHARS).to_string())
                        }
                        Err(secondary) => ToolOutcome::err(format!(
                            "device_ui_tree 失败：Shizuku 路径：{primary}；无障碍路径：{secondary}\n下一步：{}\n当前后端：{}",
                            status.next_step(),
                            status.summary()
                        )),
                    }
                }
            },
            DeviceBackend::Accessibility => match self.call_ok("uiTreeA11y", &[max_nodes]) {
                Ok(mut value) => {
                    value["routedBy"] = json!("rust:accessibility");
                    ToolOutcome::ok(trim_tree(value, TREE_MAX_CHARS).to_string())
                }
                Err(cause) => ToolOutcome::err(format!(
                    "device_ui_tree 失败：{cause}\n下一步：{}\n当前后端：{}",
                    status.next_step(),
                    status.summary()
                )),
            },
            DeviceBackend::None => self.no_backend(DEVICE_UI_TREE),
        }
    }

    fn device_tap(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        if !status.backend.usable() {
            return self.no_backend(DEVICE_TAP);
        }
        if let Some(node_id) = str_arg(args, "nodeId") {
            return match self.call_ok("tapNode", &[node_id.to_string()]) {
                Ok(value) => ToolOutcome::ok(value.to_string()),
                Err(cause) => ToolOutcome::err(format!(
                    "device_tap 失败：nodeId={node_id} 无法点击：{cause}\n下一步：重新调用 device_ui_tree 获取最新 nodeId（界面可能已变化），或改用 bounds 中心坐标。\n当前后端：{}",
                    status.summary()
                )),
            };
        }
        let (Some(x), Some(y)) = (
            args.get("x").and_then(Value::as_i64),
            args.get("y").and_then(Value::as_i64),
        ) else {
            return ToolOutcome::err(
                "device_tap 需要 nodeId，或同时提供整数 x 与 y（坐标应取自最近一次 device_ui_tree 的 bounds 中心）。",
            );
        };
        let method = if status.backend == DeviceBackend::Shizuku {
            "tapShell"
        } else {
            "tapA11y"
        };
        match self.call_ok(method, &[x.to_string(), y.to_string()]) {
            Ok(value) => ToolOutcome::ok(value.to_string()),
            Err(cause) => ToolOutcome::err(format!(
                "device_tap 失败：({x},{y}) 点击失败：{cause}\n下一步：重新观察界面，确认坐标在当前屏幕范围内（设备可能已旋转或分辨率变化）。\n当前后端：{}",
                status.summary()
            )),
        }
    }

    fn device_swipe(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        if !status.backend.usable() {
            return self.no_backend(DEVICE_SWIPE);
        }
        let (Some(x1), Some(y1), Some(x2), Some(y2)) = (
            args.get("x1").and_then(Value::as_i64),
            args.get("y1").and_then(Value::as_i64),
            args.get("x2").and_then(Value::as_i64),
            args.get("y2").and_then(Value::as_i64),
        ) else {
            return ToolOutcome::err("device_swipe 需要整数 x1/y1/x2/y2（屏幕像素坐标）。");
        };
        let duration = args
            .get("durationMs")
            .and_then(Value::as_u64)
            .unwrap_or(300)
            .clamp(50, 5_000);
        let method = if status.backend == DeviceBackend::Shizuku {
            "swipeShell"
        } else {
            "swipeA11y"
        };
        match self.call_ok(
            method,
            &[
                x1.to_string(),
                y1.to_string(),
                x2.to_string(),
                y2.to_string(),
                duration.to_string(),
            ],
        ) {
            Ok(value) => ToolOutcome::ok(value.to_string()),
            Err(cause) => ToolOutcome::err(format!(
                "device_swipe 失败：({x1},{y1})→({x2},{y2}) {duration}ms：{cause}\n下一步：用 device_ui_tree 找 scrollable=true 的区域，再按该区域 bounds 计算滑动起终点。\n当前后端：{}",
                status.summary()
            )),
        }
    }

    fn device_text(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        if !status.backend.usable() {
            return self.no_backend(DEVICE_TEXT);
        }
        let Some(text) = args.get("text").and_then(Value::as_str) else {
            return ToolOutcome::err("device_text 需要 text 参数。");
        };
        if text.is_empty() {
            return ToolOutcome::err("device_text 的 text 不能为空。");
        }
        let ascii = text.is_ascii();
        let args_vec = vec![text.to_string()];
        // Chinese/emoji never go through `input text`: `input text` cannot carry
        // non-ASCII reliably on many OEM ROMs, so the bridge uses ACTION_SET_TEXT
        // first and clipboard+paste second, even when Shizuku is the backend.
        let (method, expected_branch) = if ascii {
            match status.backend {
                DeviceBackend::Shizuku => ("typeInputText", "input-text"),
                _ => ("typeA11y", "a11y-set-text"),
            }
        } else {
            ("typeSmart", "a11y-set-text|clipboard-paste")
        };
        match self.call_ok(method, &args_vec) {
            Ok(mut value) => {
                value["ascii"] = json!(ascii);
                value["routedBy"] = json!(format!("rust:{}", method));
                if value.get("branch").is_none() {
                    value["branch"] = json!(expected_branch);
                }
                ToolOutcome::ok(value.to_string())
            }
            Err(cause) => ToolOutcome::err(format!(
                "device_text 失败：{}（{} 字符，ASCII={ascii}）：{cause}\n下一步：先用 device_ui_tree 确认输入框已获得焦点（editable=true），再重试；中文路径需要无障碍服务开启（ACTION_SET_TEXT），或允许本应用写入剪贴板。\n当前后端：{}",
                if ascii { "ASCII 路径" } else { "中文/emoji 路径" },
                text.chars().count(),
                status.summary()
            )),
        }
    }

    fn device_key(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        if !status.backend.usable() {
            return self.no_backend(DEVICE_KEY);
        }
        let Some(key) = str_arg(args, "key") else {
            return ToolOutcome::err(
                "device_key 需要 key：home / back / recents / notifications / enter。",
            );
        };
        let key = key.to_ascii_lowercase();
        if !matches!(
            key.as_str(),
            "home" | "back" | "recents" | "notifications" | "enter"
        ) {
            return ToolOutcome::err(format!(
                "device_key 不支持 `{key}`；可用：home / back / recents / notifications / enter。"
            ));
        }
        let method = if status.backend == DeviceBackend::Shizuku {
            "keyShell"
        } else {
            "keyA11y"
        };
        match self.call_ok(method, &[key.clone()]) {
            Ok(value) => ToolOutcome::ok(value.to_string()),
            Err(cause) => ToolOutcome::err(format!(
                "device_key 失败：key={key}：{cause}\n下一步：{}\n当前后端：{}",
                status.next_step(),
                status.summary()
            )),
        }
    }

    fn device_screenshot(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        let name = str_arg(args, "name").unwrap_or("shot").to_string();
        let name = name
            .chars()
            .filter(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-')
            .take(40)
            .collect::<String>();
        let name = if name.is_empty() {
            "shot".to_string()
        } else {
            name
        };
        let mut primary_error = String::new();
        if status.backend == DeviceBackend::Shizuku {
            match self.call_ok("screenshotShizuku", &[name.clone()]) {
                Ok(value) => return ToolOutcome::ok(value.to_string()),
                Err(cause) => primary_error = cause,
            }
        }
        if status.screen_capture {
            match self.call_ok("screenshotProjection", &[name]) {
                Ok(mut value) => {
                    value["routedBy"] = json!("rust:mediaprojection");
                    if !primary_error.is_empty() {
                        value["fallback"] = json!(format!(
                            "screencap 失败，已退 MediaProjection：{primary_error}"
                        ));
                    }
                    return ToolOutcome::ok(value.to_string());
                }
                Err(cause) => {
                    return ToolOutcome::err(format!(
                        "device_screenshot 失败：screencap：{}；MediaProjection：{cause}\n下一步：在「设置 → 权限与后台 → 截屏权限」重新授权（系统每次录制都需要一次确认），或启动 Shizuku。\n当前后端：{}",
                        if primary_error.is_empty() {
                            "未尝试（后端不是 shizuku）"
                        } else {
                            primary_error.as_str()
                        },
                        status.summary()
                    ))
                }
            }
        }
        ToolOutcome::err(format!(
            "device_screenshot 失败：{}（没有可用的截图后端）\n下一步：启动 Shizuku 后截图无需授权；或在「设置 → 权限与后台 → 截屏权限」先授权 MediaProjection。\n当前后端：{}",
            if primary_error.is_empty() {
                "Shizuku 不可用"
            } else {
                primary_error.as_str()
            },
            status.summary()
        ))
    }

    fn device_apps(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        let Some(action) = str_arg(args, "action") else {
            return ToolOutcome::err("device_apps 需要 action：list / start / stop / foreground。");
        };
        let action = action.to_ascii_lowercase();
        if !matches!(action.as_str(), "list" | "start" | "stop" | "foreground") {
            return ToolOutcome::err(format!(
                "device_apps 不支持 action=`{action}`；可用：list / start / stop / foreground。"
            ));
        }
        if action == "stop" && status.backend != DeviceBackend::Shizuku {
            return ToolOutcome::err(format!(
                "device_apps stop 需要 Shizuku（am force-stop 是 shell 级能力，无障碍无法执行）。\n下一步：{}\n当前后端：{}",
                status.next_step(),
                status.summary()
            ));
        }
        if action == "start" && str_arg(args, "package").is_none() && str_arg(args, "component").is_none()
        {
            return ToolOutcome::err("device_apps start 需要 package 或 component。");
        }
        let package = str_arg(args, "package").unwrap_or("").to_string();
        let component = str_arg(args, "component").unwrap_or("").to_string();
        let query = str_arg(args, "query").unwrap_or("").to_string();
        match self.call_ok("apps", &[action.clone(), package, component, query]) {
            Ok(mut value) => {
                value["routedBy"] = json!(format!("rust:{}", status.backend.as_str()));
                ToolOutcome::ok(value.to_string())
            }
            Err(cause) => ToolOutcome::err(format!(
                "device_apps {action} 失败：{cause}\n下一步：先用 action=list 确认包名；启动可用显式 component（package/Activity）。\n当前后端：{}",
                status.summary()
            )),
        }
    }

    fn device_notifications(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        let limit = args
            .get("limit")
            .and_then(Value::as_u64)
            .unwrap_or(10)
            .clamp(1, 30)
            .to_string();
        let (method, expect_a11y) = if status.backend == DeviceBackend::Shizuku {
            ("notificationsShell", false)
        } else if status.accessibility {
            ("notificationsA11y", true)
        } else {
            return self.no_backend(DEVICE_NOTIFICATIONS);
        };
        match self.call_ok(method, &[limit.clone()]) {
            Ok(mut value) => {
                value["routedBy"] = json!(format!("rust:{}", status.backend.as_str()));
                ToolOutcome::ok(value.to_string())
            }
            Err(cause) if !expect_a11y && status.accessibility => {
                // dumpsys parsing failed; the listener ring buffer still has data.
                match self.call_ok("notificationsA11y", &[limit]) {
                    Ok(mut value) => {
                        value["fallback"] = json!(format!("dumpsys notification 失败，已退通知监听：{cause}"));
                        value["routedBy"] = json!("rust:shizuku→accessibility");
                        ToolOutcome::ok(value.to_string())
                    }
                    Err(secondary) => ToolOutcome::err(format!(
                        "device_notifications 失败：dumpsys：{cause}；通知监听：{secondary}\n下一步：在「设置 → 通知」开启通知访问权限，或启动 Shizuku。\n当前后端：{}",
                        status.summary()
                    )),
                }
            }
            Err(cause) => ToolOutcome::err(format!(
                "device_notifications 失败：{cause}\n下一步：在「设置 → 通知」开启通知访问权限；Shizuku 后端下需要 dumpsys 可用。\n当前后端：{}",
                status.summary()
            )),
        }
    }

    fn device_intent(&self, args: &Value) -> ToolOutcome {
        let status = self.status();
        let Some(action) = str_arg(args, "action") else {
            return ToolOutcome::err(
                "device_intent 需要 action（例如 android.intent.action.VIEW），可选 uri / component。",
            );
        };
        let uri = str_arg(args, "uri").unwrap_or("").to_string();
        let component = str_arg(args, "component").unwrap_or("").to_string();
        let method = if status.backend == DeviceBackend::Shizuku {
            "intentShell"
        } else {
            "intentApp"
        };
        match self.call_ok(
            method,
            &[action.to_string(), uri.clone(), component.clone()],
        ) {
            Ok(mut value) => {
                value["routedBy"] = json!(format!("rust:{}", status.backend.as_str()));
                ToolOutcome::ok(value.to_string())
            }
            Err(cause) => ToolOutcome::err(format!(
                "device_intent 失败：action={action} uri={uri} component={component}：{cause}\n下一步：核对 action/uri 是否被系统接受；显式启动可直接用 device_apps(action=start)。\n当前后端：{}",
                status.summary()
            )),
        }
    }

    // ---- plumbing ----

    fn no_backend(&self, tool: &str) -> ToolOutcome {
        let status = self.status();
        ToolOutcome::err(format!(
            "{tool} 无法执行：当前没有任何可用的设备后端（backend=none）。\n原因：{}\n下一步：{}\n后端详情：{}",
            if status.detail.is_empty() {
                "Shizuku 未运行/未授权，无障碍服务未开启"
            } else {
                status.detail.as_str()
            },
            status.next_step(),
            status.summary()
        ))
    }

    fn call_raw(&self, method: &str, args: &[String]) -> Result<String, String> {
        self.channel.call(method, args)
    }

    /// Call a bridge method and require `ok:true`; the error text includes both
    /// the app's cause and its suggested next step.
    fn call_ok(&self, method: &str, args: &[String]) -> Result<Value, String> {
        let started = Instant::now();
        let raw = self.call_raw(method, args);
        let elapsed = started.elapsed().as_millis();
        match raw {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(value) => {
                    let ok = value.get("ok").and_then(Value::as_bool).unwrap_or(false);
                    log_line(&format!(
                        "[device] bridge method={method} ok={ok} ms={elapsed}"
                    ));
                    if ok {
                        Ok(value)
                    } else {
                        let error = value
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("设备桥返回失败但没有原因");
                        let hint = value
                            .get("hint")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        if hint.is_empty() {
                            Err(error.to_string())
                        } else {
                            Err(format!("{error}\n建议：{hint}"))
                        }
                    }
                }
                Err(cause) => Err(format!(
                    "设备桥返回的不是 JSON（{cause}）：{}",
                    clip(&raw, 400)
                )),
            },
            Err(cause) => Err(cause),
        }
    }
}

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push('…');
    out
}

/// Upper bound for one `device_ui_tree` result. The tree is re-read after every
/// action, so an unbounded dump would eat the model's context budget.
const TREE_MAX_CHARS: usize = 9_000;

/// Keep the first nodes while the JSON stays under `max_chars`, and say how many
/// were dropped (never silently: the model must know the list is partial).
fn trim_tree(mut value: Value, max_chars: usize) -> Value {
    let mut nodes: Vec<Value> = match value.get_mut("nodes").and_then(Value::as_array_mut) {
        Some(array) => std::mem::take(array),
        None => return value,
    };
    let total = nodes.len();
    let mut len = serde_json::to_string(&nodes)
        .map(|text| text.chars().count())
        .unwrap_or(0);
    while len > max_chars && nodes.len() > 8 {
        if let Some(node) = nodes.pop() {
            let removed = serde_json::to_string(&node)
                .map(|text| text.chars().count() + 1)
                .unwrap_or(0);
            len = len.saturating_sub(removed);
        }
    }
    let kept = nodes.len();
    value["nodes"] = Value::Array(nodes);
    value["returned"] = json!(kept);
    if kept < total {
        value["truncated"] = json!(true);
        value["dropped"] = json!(total - kept);
        value["note"] = json!(format!(
            "界面树过大，只返回前 {kept} 个节点；先滚动或缩小范围再观察，别按缺失的节点位置盲点"
        ));
    }
    value
}

/// Log argument summary that never dumps a whole typed message.
fn summarize_args(tool: &str, args: &Value) -> String {
    match tool {
        DEVICE_TEXT => {
            let text = args.get("text").and_then(Value::as_str).unwrap_or("");
            format!(
                "chars={} ascii={}",
                text.chars().count(),
                text.is_ascii()
            )
        }
        _ => clip(&args.to_string(), 240),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
    use std::time::Duration;

    /// Records every bridge call and answers from a per-method queue.
    struct MockChannel {
        ping: String,
        calls: Mutex<Vec<(String, Vec<String>)>>,
        queue: Mutex<HashMap<String, VecDeque<String>>>,
    }

    impl MockChannel {
        fn new(ping: Value) -> Self {
            Self {
                ping: ping.to_string(),
                calls: Mutex::new(Vec::new()),
                queue: Mutex::new(HashMap::new()),
            }
        }

        fn push(self, method: &str, value: Value) -> Self {
            self.queue
                .lock()
                .unwrap()
                .entry(method.to_string())
                .or_default()
                .push_back(value.to_string());
            self
        }

        fn calls(&self) -> Vec<(String, Vec<String>)> {
            self.calls.lock().unwrap().clone()
        }

        fn called(&self, method: &str) -> bool {
            self.calls().iter().any(|(name, _)| name == method)
        }

        fn args_of(&self, method: &str) -> Vec<String> {
            self.calls()
                .into_iter()
                .find(|(name, _)| name == method)
                .map(|(_, args)| args)
                .unwrap_or_default()
        }
    }

    impl DeviceChannel for MockChannel {
        fn call(&self, method: &str, args: &[String]) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_string(), args.to_vec()));
            if method == "devicePing" {
                return Ok(self.ping.clone());
            }
            if let Some(next) = self
                .queue
                .lock()
                .unwrap()
                .get_mut(method)
                .and_then(VecDeque::pop_front)
            {
                return Ok(next);
            }
            Ok(json!({ "ok": true, "method": method }).to_string())
        }
    }

    fn status(backend: &str, accessibility: bool, screen_capture: bool) -> Value {
        json!({
            "ok": true,
            "backend": backend,
            "shizuku": { "running": backend == "shizuku", "granted": backend == "shizuku", "version": 13 },
            "accessibility": accessibility,
            "screenCapture": screen_capture,
            "android": "17",
            "detail": "测试后端"
        })
    }

    #[test]
    fn ui_tree_prefers_uiautomator_and_falls_back_to_accessibility() {
        let channel = Arc::new(
            MockChannel::new(status("shizuku", true, true))
                .push(
                    "uiTree",
                    json!({ "ok": false, "error": "uiautomator 超时（idle state）" }),
                )
                .push(
                    "uiTreeA11y",
                    json!({ "ok": true, "backend": "accessibility", "nodes": [{ "nodeId": "n1", "text": "微信" }] }),
                ),
        );
        let tools = DeviceTools::attach(channel.clone());
        let outcome = tools.execute(DEVICE_UI_TREE, &json!({}));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(
            outcome.text.contains("uiautomator 失败，已退无障碍"),
            "{}",
            outcome.text
        );
        assert!(outcome.text.contains("\"nodeId\":\"n1\""), "{}", outcome.text);
        assert!(channel.called("uiTree"));
        assert!(channel.called("uiTreeA11y"));
    }

    #[test]
    fn chinese_text_never_goes_through_input_text() {
        let channel = Arc::new(MockChannel::new(status("shizuku", true, false)).push(
            "typeSmart",
            json!({ "ok": true, "branch": "a11y-set-text", "chars": 2 }),
        ));
        let tools = DeviceTools::attach(channel.clone());
        let outcome = tools.execute(DEVICE_TEXT, &json!({ "text": "你好" }));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert_eq!(tools.backend(), DeviceBackend::Shizuku);
        assert!(channel.called("typeSmart"));
        assert!(!channel.called("typeInputText"), "中文不能走 input text");
        assert!(outcome.text.contains("a11y-set-text"), "{}", outcome.text);
        // The typed text is forwarded verbatim to the bridge.
        assert_eq!(channel.args_of("typeSmart"), vec!["你好".to_string()]);
    }

    #[test]
    fn ascii_text_uses_input_text_on_the_shizuku_path() {
        let channel = Arc::new(
            MockChannel::new(status("shizuku", false, false))
                .push("typeInputText", json!({ "ok": true, "branch": "input-text" })),
        );
        let tools = DeviceTools::attach(channel.clone());
        let outcome = tools.execute(DEVICE_TEXT, &json!({ "text": "hello 123" }));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(channel.called("typeInputText"));
        assert!(!channel.called("typeSmart"));
        assert!(outcome.text.contains("input-text"));
    }

    #[test]
    fn tap_routes_by_backend_and_supports_node_ids() {
        let channel = Arc::new(
            MockChannel::new(status("accessibility", true, false))
                .push("tapNode", json!({ "ok": true, "method": "a11y-click" })),
        );
        let tools = DeviceTools::attach(channel.clone());
        let outcome = tools.execute(DEVICE_TAP, &json!({ "nodeId": "n7" }));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert_eq!(channel.args_of("tapNode"), vec!["n7".to_string()]);

        let outcome = tools.execute(DEVICE_TAP, &json!({ "x": 540, "y": 1200 }));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert_eq!(
            channel.args_of("tapA11y"),
            vec!["540".to_string(), "1200".to_string()]
        );
        assert!(!channel.called("tapShell"));

        let missing = tools.execute(DEVICE_TAP, &json!({}));
        assert!(missing.is_error);
        assert!(missing.text.contains("nodeId"), "{}", missing.text);
    }

    #[test]
    fn missing_backend_returns_a_readable_next_step() {
        let channel = Arc::new(MockChannel::new(status("none", false, false)));
        let tools = DeviceTools::attach(channel);
        let outcome = tools.execute(DEVICE_UI_TREE, &json!({}));
        assert!(outcome.is_error);
        assert!(outcome.text.contains("backend=none"), "{}", outcome.text);
        assert!(outcome.text.contains("下一步"), "{}", outcome.text);
        assert!(outcome.text.contains("Shizuku"), "{}", outcome.text);
        assert!(outcome.text.contains("无障碍"), "{}", outcome.text);
    }

    #[test]
    fn screenshot_falls_back_to_media_projection() {
        let channel = Arc::new(
            MockChannel::new(status("shizuku", true, true))
                .push(
                    "screenshotShizuku",
                    json!({ "ok": false, "error": "screencap 权限被拒绝" }),
                )
                .push(
                    "screenshotProjection",
                    json!({ "ok": true, "method": "mediaprojection", "path": "/sdcard/shot.png" }),
                ),
        );
        let tools = DeviceTools::attach(channel.clone());
        let outcome = tools.execute(DEVICE_SCREENSHOT, &json!({}));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(outcome.text.contains("mediaprojection"), "{}", outcome.text);
        assert!(outcome.text.contains("screencap 失败"), "{}", outcome.text);
        assert!(channel.called("screenshotProjection"));
    }

    #[test]
    fn specs_follow_the_runtime() {
        let desktop = crate::tools::ToolRuntime::new(root(), Duration::from_secs(1)).unwrap();
        let names: Vec<String> = desktop.specs().into_iter().map(|spec| spec.name).collect();
        assert_eq!(names, vec!["fs_read", "fs_write", "shell"]);
        let without = desktop.execute(DEVICE_UI_TREE, "{}");
        assert!(without.is_error);
        assert!(without.text.contains("设备桥"), "{}", without.text);

        let with = crate::tools::ToolRuntime::with_device(
            root(),
            Duration::from_secs(1),
            Some(Arc::new(MockChannel::new(status("shizuku", true, true)))),
        )
        .unwrap();
        let names: Vec<String> = with.specs().into_iter().map(|spec| spec.name).collect();
        for tool in DEVICE_TOOLS {
            assert!(names.iter().any(|name| name == tool), "missing {tool}");
        }
        assert_eq!(names.len(), 3 + DEVICE_TOOLS.len());
        assert_eq!(
            with.device().map(|device| device.backend()),
            Some(DeviceBackend::Shizuku)
        );
    }

    #[test]
    fn status_reports_next_step_and_tool_catalogue() {
        let channel = Arc::new(MockChannel::new(status("none", true, false)));
        let tools = DeviceTools::attach(channel);
        let outcome = tools.execute(DEVICE_STATUS, &json!({}));
        assert!(!outcome.is_error, "{}", outcome.text);
        assert!(outcome.text.contains("\"nextStep\""), "{}", outcome.text);
        assert!(outcome.text.contains("device_ui_tree"), "{}", outcome.text);
        assert!(outcome.text.contains("\"backend\":\"none\""), "{}", outcome.text);
    }

    #[test]
    fn device_log_lines_record_the_routing_decision() {
        static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
        // The sink is process wide; only assert on lines this test produced by
        // filtering on a keyword unique to it.
        set_log_sink(Some(Arc::new(|line: &str| {
            LINES.lock().unwrap().push(line.to_string())
        })));
        let channel = Arc::new(
            MockChannel::new(status("shizuku", true, false))
                .push("typeSmart", json!({ "ok": true, "branch": "clipboard-paste" })),
        );
        let tools = DeviceTools::attach(channel);
        let _ = tools.execute(DEVICE_TEXT, &json!({ "text": "截图看看" }));
        let lines = LINES.lock().unwrap().clone();
        set_log_sink(None);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("tool=device_text") && line.contains("backend=shizuku")),
            "{lines:?}"
        );
        // The message body is not logged, only its size/encoding.
        assert!(lines.iter().any(|line| line.contains("chars=4 ascii=false")), "{lines:?}");
    }

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    fn root() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "dsh-device-tools-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, AtomicOrdering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
}
