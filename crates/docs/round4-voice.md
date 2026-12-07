# 第 4 轮：官方 UI 语音输入接通（voice-stream → DashScope Realtime ASR）

真机 `3B15AJ01UBZ00000`（PLK110）上的官方 DeepSeek Harness UI 里，点输入框的
麦克风按钮 → 说一句话 → 文字进入 composer。**走 A 路线**：在 Rust Host 里实现官方
`voice-stream` 插件要求的两个端点，插件本身一行没改，UI 无感。

改动只在 `crates/**` 与 `apps/android/**`；桌面 profile 未碰，未 commit，
桌面 App 未重启。

## 1. 结论

| 项 | 状态 |
|---|---|
| `GET /voice-stream/config` | ✅ 与桌面真 Host 响应逐字段一致 |
| `GET /voice-stream/ws`（WebSocket → DashScope） | ✅ 真机真语音，22 个事件、2 句 final |
| ASR key 来源 | ✅ JNI `nativeSetAsrKey`，App 从 Keystore 加密设置读，Rust 只放内存 |
| 真机 UI 验收 | ✅ 官方 UI 麦克风 → composer 出现「你好，这是自动停止测试。」 |
| 截图 + 日志 | ✅ `artifacts/voice/41-listening.png`、`42-transcript.png`、`43-voice-logcat.log` |

## 2. 契约来源（不是猜的）

### 2.1 桌面真 Host 的响应

桌面 GUI（`http://127.0.0.1:14856`）上直接打同一个路由，拿到 JSON 契约：

```powershell
PS> Invoke-WebRequest 'http://127.0.0.1:14856/voice-stream/config' -UseBasicParsing
STATUS 200
Cache-Control    no-store
Content-Type     application/json; charset=utf-8
{"enabled":true,"provider":"dashscope","model":"qwen-audio-3.1-asr-flash-streaming",
 "streaming":true,"wsUrl":"ws://127.0.0.1:14856/voice-stream/ws"}
```

要点：`content-type: application/json; charset=utf-8`、`cache-control: no-store`、
`enabled/provider/model/streaming/wsUrl`；未配置时桌面发
`{"enabled":false,"provider":"local",…,"reason":"no-api-key"}` 且**不带** `wsUrl`
（`JSON.stringify` 丢掉 `undefined`）。

### 2.2 插件侧的协议（源码即契约）

`~/.dsh` 里安装的 `dsh-plugin-voice-stream`（工作区里有一份可读副本
`../voice-stream/lib/{index.js,client.js}`）：

* 浏览器每 20 ms 一帧 **裸 PCM16 小端、16 kHz、单声道**，二进制帧直接发；
* 文本控制帧 `{"kind":"finish"}` / `{"kind":"abort"}`；
* Host 回 `{"kind":"state","state":"started"}`、`{"kind":"asr","event":<DashScope
  事件原样>}`、`{"kind":"error","message":…}`；
* 上游 `run-task` / 二进制 PCM / `finish-task`，`result-generated` 里
  `payload.output.sentence{sentence_end, text, heartbeat}`。

Rust 实现按这份协议逐字段对齐（`crates/host/src/voice.rs` 的模块注释里也写了同一张表）。

### 2.3 改动前的故障证据（真机）

```
PS> # adb forward tcp:18081 tcp:18080
PS> Invoke-WebRequest 'http://127.0.0.1:18081/voice-stream/config'
404 Not Found

# 官方 UI 里点麦克风（WebView CDP 快照）：
{"phase":"feedback","status":"云端听写未配置（缺少 DashScope Key）"}
```

即：插件已挂载、按钮在、点了以后自己把 `/voice-stream/config` 404 解释成「未配置」。
这就是「点麦克风没反应」的根因。

## 3. 改动清单

### Rust Host（`crates/`）

| 文件 | 改动 |
|---|---|
| `crates/host/src/voice.rs` | **新增**（~880 行）：`/voice-stream/config` 响应、`/voice-stream/ws` 双向桥、rustls WSS 客户端、run/finish-task、事件转发、诊断日志与 6 个单测 |
| `crates/host/src/lib.rs` | `pub mod voice`；`HostContext` 增加 `asr`（`AsrSettings`，内存）、`voice_stats`、`voice_logs` 环、`log_sink`；`set_asr_key` / `asr_snapshot` / `voice_log` / `record_voice_event` / `voice_log_text`；`/__host/stats` 里加 `voice` 段 |
| `crates/host/src/server.rs` | 路由：`GET /voice-stream/config`、`GET /voice-stream/ws`（要求 Upgrade）、非 GET → 405、其它 `/voice-stream/*` → 404、`GET /__host/voice-log`（本机诊断） |
| `crates/host/src/mux.rs` | 抽出 `encode_frame(opcode, payload, mask)`（服务端不掩码、客户端掩码），`parse_frame` 改 `pub(crate)` 共用；原有 `WsConn` 行为不变 |
| `crates/host/Cargo.toml` | 直接依赖 `rustls 0.23`（`default-features=false`，`ring/std/tls12/logging`）+ `webpki-roots 1`。两者本来就在 `Cargo.lock`（kernel 的 `reqwest` 已经用 ring 编译过），没有新增第三方代码 |
| `crates/android-jni/src/lib.rs` | `nativeSetAsrKey(key)` / `nativeSetAsrModel(model)` 导出；`app_asr_settings()` 内存态；`nativeStart` 里保存 `JavaVM` 并把 `HostContext::voice_log` 接到 logcat（`[voice]` 前缀，跨线程 attach）；启动/状态行带 `asr=` |
| `tools/voice-bridge-probe.mjs` | 新增：PC 侧按插件协议把 16k PCM16 WAV 打进 Host 的 WS，打印全部事件与 final 文本（不需要 key） |
| `tools/phone-voice-ui.mjs` | 新增：WebView CDP 驱动官方 UI（快照 / 点麦克风 / 轮询 composer） |
| `tools/phone-mic-probe.mjs` | 新增：测 WebView 麦克风实测电平（AEC 开/关对比，见 §6.1） |
| `tools/phone-voice-evidence.ps1` | 新增：一条命令跑完真机验收（清 logcat → 点击 → 放音 → 截图 → 收 `[voice]` 日志） |
| `artifacts/voice/` | 截图、日志、探针输出 |

### Android（`apps/android/`）

| 文件 | 改动 |
|---|---|
| `.../rhost/RustHost.java` | 新增 `nativeSetAsrKey` / `nativeSetAsrModel` 声明 |
| `.../rhost/RustHostManager.java` | `startIfEnabled` 里把加密设置中的 `asrApiKey` / `asrModel` 交给 Rust（只记 `installed (redacted)`） |
| `.../MainActivity.java` | WebView `WebChromeClient.onPermissionRequest`：`RESOURCE_AUDIO_CAPTURE` 给定权限才 `grant`，否则用独立请求码 `REQUEST_WEBVIEW_MIC=0x4D02` 走系统对话框，回调里再 `grant/deny`（与原生 `startVoice` 的 `REQUEST_RECORD_AUDIO` 分开，避免误触发原生 ASR） |

## 4. 实现要点

### 4.1 端点

`GET /voice-stream/config` —— `enabled` 取决于 Host 内存里有没有 key；`wsUrl` 用请求的
`Host` 头拼（与桌面插件从 `webServer.getOrigin()` 派生等价，真机上就是
`ws://127.0.0.1:18080/voice-stream/ws`，同源、WebView 的 cookie 照常带上）。

`GET /voice-stream/ws` —— 一条浏览器连接对应一条 DashScope realtime 任务：

```
浏览器线程：读 WS 帧 → binary 交给上游线程；{"kind":"finish"} → Outbound::Finish；
            {"kind":"abort"} / 断线 → 收尾
上游线程  ：run-task → 逐帧 masked binary → finish-task → 转发
            result-generated / task-failed / task-finished → 浏览器
```

细节对齐桌面实现：`task-started` 之前把音频缓冲（上限 2 MB），到点后按序补发；`finish`
后 15 s 宽限；`task-finished`/`task-failed` 后先转发事件再发 close(1000,"done")；
浏览器没发 finish 就断线时补发 `finish-task`。

### 4.2 为什么要自己写 WSS 客户端

Host 是 std 线程 + 手写 HTTP/1.1/RFC6455，没有 tokio/tungstenite。`wss://` 只缺 TLS
和客户端掩码两件事：

* TLS 用 `rustls` + `ring`（kernel 的 `reqwest` 已经为 Android 编过同一套，交叉编译
  没有问题），当 `REQ` 里 `webpki-roots` 之外还额外加载设备系统 CA 目录
  （`/apex/com.android.conscrypt/cacerts`、`/system/etc/security/cacerts`，PEM 自己解），
  这样设备上装了本地抓包/代理 CA 时校验行为和 App 的 Java 网络栈一致；
* 掩码复用 `mux::encode_frame(..., Some(mask))`，解析复用 `mux::parse_frame`。

### 4.3 key 的路径（不打印、不落盘）

```
SettingsStore.load()（AES-GCM，key 在 Android Keystore）→ asrApiKey
  → RustHost.nativeSetAsrKey(String)      # JNI，Rust 内存
  → HostContext.asr (Mutex<AsrSettings>)  # 仅内存；Debug 实现已脱敏
  → voice::Upstream::open()  Authorization: Bearer …
```

* logcat 只有 `asr key installed (redacted)` / `asr model=…`；
* `AsrSettings` 手写 `Debug`，`{:?}` 也打不出 key；
* 错误串只带 host / TLS / 状态行，不带请求头；
* 插件侧（WebView）从头到尾看不到 key，和桌面语义一致。

### 4.4 诊断

`GET /__host/voice-log` 返回最近 200 行 `[voice]` 事件（无密钥）；同时在 Android 上
镜像到 logcat：

```
I rhost   : [voice] bridge open model=qwen-audio-3.1-asr-flash-streaming
I rhost   : [voice] upstream task-started
I rhost   : [voice] upstream task-finished
```

## 5. 真机验收证据

设备：`3B15AJ01UBZ00000`（PLK110，Android/ColorOS），Host 在 `127.0.0.1:18080`
（`:agent` 进程内 JNI）。

### 5.1 端点契约（真机）

```
PS> adb forward tcp:18081 tcp:18080
PS> Invoke-WebRequest 'http://127.0.0.1:18081/voice-stream/config'
STATUS 200   content-type: application/json; charset=utf-8   cache-control: no-store
{"enabled":true,"model":"qwen-audio-3.1-asr-flash-streaming","provider":"dashscope",
 "streaming":true,"wsUrl":"ws://127.0.0.1:18081/voice-stream/ws"}
```

### 5.2 桥本身（真语音、真 DashScope）

`node tools/voice-bridge-probe.mjs`（PC 按插件协议喂 `speech-zh.wav`，11.4 s）：

```
state started
partial 你 / 你好 / 你好，这是 / … / 你好，这是一次实时听写测试
final   你好，这是一次实时听写测试。
partial 现 / 现在 / … / 现在我来验证语音能不能自动变成文字，并且停顿以后自动上传
audio sent; finish
final   现在我来验证语音能不能自动变成文字，并且停顿以后自动上屏。
event task-finished
close code=1000 reason=done
events=22 ["result-generated","task-finished"]
TRANSCRIPT="你好，这是一次实时听写测试。现在我来验证语音能不能自动变成文字，并且停顿以后自动上屏。"
PASS
```

完整输出见 `artifacts/voice/10-probe-bridge.log`。

### 5.3 官方 UI（人点麦克风的那条路）

`tools/phone-voice-evidence.ps1`（WebView CDP 点插件自己的麦克风按钮；插件约束**未改**）：

```
initial  {"trigger":{"label":"开始实时听写"},"phase":null,"draft":""}
clicked  true
t+2s     {"phase":"listening","status":"云端实时听写 · 停顿自动上屏","draft":""}
t+4s     {"phase":"listening","status":"你好，这是","draft":""}
t+8s     {"phase":"listening","status":"…","draft":"你好，这是自动停止测试。"}
final    {"phase":null,"draft":"你好，这是自动停止测试。",
          "debug":{"start":{…},"open":{…},"started":{…}}}
PASS: the official UI put text in the composer: "你好，这是自动停止测试。"

# logcat
I rhost : [voice] bridge open model=qwen-audio-3.1-asr-flash-streaming
I rhost : [voice] upstream task-started
I rhost : [voice] upstream task-finished
```

* `41-listening.png`：composer 变成实时听写行（波形 + 半句「你好，这是」+ 停止键）；
* `42-transcript.png`：composer 里是整句「你好，这是自动停止测试。」，麦克风按钮回来。

`__dshVoiceStreamDebug` 里 `start → open → started` 三态齐全，说明
fetch 配置、WS 建连、DashScope `task-started` 都走到了。

## 6. 踩到的坑（都已解决，写下来省下一轮）

### 6.1 麦克风权限：WebView 需要自己的 `onPermissionRequest`

App 有 `RECORD_AUDIO`、页面在 `http://127.0.0.1`（secure context，`getUserMedia` 可用），
但 **WebView 默认拒绝** `getUserMedia`：必须实现
`WebChromeClient.onPermissionRequest` 并 `grant(RESOURCE_AUDIO_CAPTURE)`。原来没有，
所以即使端点通了，插件也只会报 `microphone permission denied`。

### 6.2 用手机扬声器做自动化回放的假象：平台 AEC 会把它消掉

自动化里没有真人说话，最省事的做法是让手机自己放 WAV。**行不通**，而且是
插件写得对：

```
node tools/phone-mic-probe.mjs
plain (echoCancellation:false)  baseline peak 0.0002 → 放音时 peak 0.383 / mean 0.147
aec   (echoCancellation:true)   baseline peak 0.0000 → 放音时 peak 0.0012 / mean 0.00003
```

也就是说：手机麦克风完全听得见扬声器，但插件的 `echoCancellation:true +
noiseSuppression:true`（真人用时的正确选择）把「自己放出来的声音」按参考信号消干净了。
`tools/phone-voice-evidence.ps1` 因此**改由 PC 扬声器**发声（对手机来说是外部声源，
AEC 不会消），插件约束一行未改，走的还是真实的系统麦克风采集链路。

### 6.3 WebView devtools 端口跟着 pid 走

`adb forward tcp:9223 localabstract:webview_devtools_remote_<pid>`：`am force-stop`
之后 pid 变了，旧 forward 会 `SocketError: other side closed`。证据脚本每次先用
`pidof` 重新 forward。

### 6.4 后台时插件会立刻结束录音

插件的 `visibilitychange` 里 `document.hidden` 就 `finish()`。真机验收必须先把
MainActivity 拉到前台，不能只靠 CDP。

## 7. 未完成 / 风险

1. **真人说话没在本次自动化里复现**：证据用 PC 扬声器当声源（§6.2）。真人对着手机说话
   时 AEC 的参考信号为空，只会更容易通过；但仍建议由人手点一次确认（1 分钟）。
2. `/voice-stream/*` 与桌面插件一致**不校验 cookie**（同源 + 只绑 loopback）。若以后
   Host 监听非 loopback（例如 `0.0.0.0` 调试），这里要补鉴权，否则等于把 ASR 额度暴露
   给同网段。
3. `nativeSetAsrKey` 只在 `nativeStart` 时读取；用户在设置里改了 key 需要重启 Host
   （与 `nativeSetModelKey` 同一语义）。可以在 `SettingsActivity` 保存后加一句
   `RustHostManager.stop/start`，本轮没做。
4. WSS 客户端只支持 `wss://`（默认走 TLS 分支）；`Transport::Plain` 保留但未启用。
5. 证书信任 = `webpki-roots` + 设备系统 CA。设备若把 DashScope 劫持到只带 user CA 的
   MITM，Rust 侧会校验失败（Java 侧走 user CA 是另一套）。真机上没出现（DNS 假 IP
   只做 TCP 转发，TLS 端到端）。
6. 没做重连/重试：和桌面一致，一次点击一条任务，失败让用户重按。

## 8. 下一轮建议

1. 让真人点一次麦克风复验（顺手把 `41/42` 两张截图换成真人场景）。
2. `SettingsActivity` 保存 ASR key 后自动重启 Host，省掉「改完不生效」的困惑。
3. 若要在桌面 `dsh-rust-host` 上也开语音，把 `ds_resolve` 扩成
   `DSH_ASR_KEY` 环境变量 → `set_asr_key`，同一套 `voice.rs` 直接复用。
4. 给 `/voice-stream/ws` 加「同一时刻只允许一条桥」的闸门（官方插件本来也不会并发，
   但手机端多点几下会各开一条 DashScope 任务）。
5. `voice-log` 目前只在内存里；可以顺带落 `stateDir/voice-stream.log`，方便 `run-as` 取。

## 9. 复跑

```powershell
# 1. 构建 .so（后台 job）
cd <仓库根>\apps\android
.\scripts\wslc-run.ps1 -TimeoutSec 1500 -Label dsh-rust-android -RequireImage rust-android-builder:latest -- `
  run --rm -v <仓库根>\crates:/work -w /work `
  -v "$env:USERPROFILE\.cargo\registry:/usr/local/cargo/registry" `
  rust-android-builder:latest cargo ndk -t arm64-v8a -o /work/artifacts/android-jniLibs build --release -p dsh-android-jni
Copy-Item <仓库根>\crates\artifacts\android-jniLibs\arm64-v8a\libdsh_host_android.so `
          <仓库根>\apps\android\app\src\main\jniLibs\arm64-v8a\ -Force

# 2. APK + 安装
.\scripts\build-apk.ps1
adb -s 3B15AJ01UBZ00000 install -r android\app\build\outputs\apk\debug\app-debug.apk
adb -s 3B15AJ01UBZ00000 shell am force-stop com.nearby.agent
adb -s 3B15AJ01UBZ00000 shell am start -n com.nearby.agent/.MainActivity   # 注意：改 .so 必须 force-stop

# 3. 验收（一条命令：点击 → PC 放音 → 截图 → 收日志）
cd <仓库根>\crates
.\tools\phone-voice-evidence.ps1
```

单元测试：`cargo test --workspace`（44 + 18 + 16 + 5 + 6 + 15 全绿，含 `voice::tests::*` 6 个）。
