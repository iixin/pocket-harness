# 架构

本文描述 pocket-harness 的进程划分、信任边界与数据流。协议级别的细节见
[PROTOCOL.md](PROTOCOL.md)，远程执行见 [REMOTE.md](REMOTE.md)。

## 1. 定位与边界

pocket-harness 不是 DeepSeek Harness 的分支，也不是它的插件市场。它做的是：

1. 用 Rust 重新实现一套可独立运行的 **DSH 兼容 Host**（内核 + wire protocol 外壳）；
2. 把这套 Host 装进 Android 应用进程，让手机成为一个完整的 Host 节点；
3. 用桌面 bundle 与设备面板把手机、桌面、mesh 上的其他 Host 连成互为设备的协作面。

因此仓库里有三种可独立部署的产物：桌面 Host（`crates/`）、Android APK（`apps/android/`）、
桌面 DSH bundle（`packages/mobile-bridge/`）。三者通过协议而不是共享进程耦合。

## 2. 进程与端口

| 运行环境 | 进程 | 监听 | 说明 |
|---|---|---|---|
| Android | `:agent` 前台服务 | `127.0.0.1:18080`（Host） | WebView 通过回环访问；JNI 启停 Host |
| Android | `:agent` 内的 agentd | `:17873`（mesh） | EasyTier 上的设备面；转发到本机 Host |
| Android | agentd 分发端 | `:17875` | `/dist/*`：清单、bundle、安装页 |
| 桌面 | `dsh-rust-host` | `--port`（默认示例 `47817`） | 官方 shell + `/api/*` + mux |
| 桌面 | `mobile-bridge` bundle | `17872` / `17873` / `17874` | 会话网关 / mesh 身份 / 设备发现与配对 |
| 开发期 | `packages/protocol-cli` | `17901` 等 | 零依赖参考 Host，用于协议对照 |

端口是约定而不是发现机制：Host 端口由启动参数决定，mesh 与分发端口固定，配对码里带地址。
所有 Host 默认只绑定 loopback；只有 mesh 设备面主动监听非回环地址。

## 3. 一轮 turn 的数据流

```text
WebView (官方 UI)
  │ POST /api/session/prompt {sessionId, content}
  ▼
dsh-host: api.rs
  │ 校验 cookie / 会话 / preset
  ▼
dsh-kernel: session.rs → pipeline.rs
  │ turn/start → user/message → (model) → assistant/chunk*
  │                    │
  │                    ├─ tool/call → tools.rs → fs_* / shell / device_* / remote_*
  │                    └─ tool/result → assistant/message → turn/end
  ▼
event.rs: 追加 seq、广播订阅、写 Journal
  │
  ├─ session/follow（mux）→ snapshot + event + assistant-stream
  └─ /api/session/events（分页回放）
```

事件日志是唯一事实源：UI 不自行推导运行状态，所有断线重连都按 `seq` / `cursor` 续上。
`assistant-stream` 只承载“当前 attempt 的增量文本”，最终答案仍然是一条 `assistant/message`
事件。

## 4. 状态与持久化

Host 的状态目录在桌面由 `--state-dir` / `DSH_RUST_STATE_DIR` 指定，在 Android 上是
`<filesDir>/rhost`。所有文件都采用“同目录临时文件 + fsync + rename”的原子替换，读到损坏文件时
降级而不是崩溃。

| 文件 | 内容 | 写者 |
|---|---|---|
| `workspaces.json` | 工作区注册表与置顶/归档 | Host |
| `sessions.json` | 会话索引与元数据 | Host |
| `settings.json` | UI 设置命名空间覆盖 | Host |
| `pair-code.json` | 当前 6 位配对码与轮换时间 | Host |
| `pairing.json` | 本机作为被控端的长期配对记录 | Host |
| `peers.json` | 本机作为控制端的已配对设备 | Host |
| `control-policy.json` | 逐设备“允许控制我”的授权 | Host（App 仅读） |
| `*/events.jsonl` | 每个会话的事件日志 | kernel Journal |
| `uploads/` | 内容寻址的附件对象 | Host |

桌面与 Android 共用同一套文件格式；差异只在目录位置和进程生命周期。Android 上 Host 被杀后由
`:agent` 服务重启，状态从磁盘恢复，不伪造中断的 turn。

## 5. 信任边界

| 边界 | 机制 | 不做什么 |
|---|---|---|
| 浏览器 ↔ 本机 Host | `GET /?token=<6 位配对码>` → `303` + `dsh-auth-<b64url(sha256(authority))>` 签名 cookie；码轮换后旧 cookie 失效 | 不把 token 放在 URL 之后继续复用；不跨 authority 复用 cookie |
| 客户端 ↔ 分发端点 | `GET /dist/bundle.tgz` 需要 `Authorization: Bearer <配对码>`，常量时间比较并限速 | 清单与安装页公开；bundle 不公开 |
| mesh 设备 ↔ 本机 Host | 无 token 的 `GET /api/device` 只返回身份；`POST /api/pair/claim` 需要配对码；来源地址白名单 | 配对 ≠ 授权：新设备默认不能控制本机 |
| 本机用户 ↔ 被控设备 | `control-policy.json` 的逐设备开关，默认拒绝 | 不在配对时自动放行 |
| Host ↔ 模型/ASR 上游 | 凭据只从环境变量或 App 私有存储读；错误信息不含 key | 不把 key 写进日志、事件或响应 |
| Host ↔ 远程电脑 | SSH 主机密钥 TOFU；私钥/密码只在 App 私有目录 | 不返回、不记录密钥材料 |

回环 Host 的静态资产与 `/plugins/*` 故意不校验 cookie：它们与文档同源，401 风暴会破坏首屏；
真正有副作用的一元调用与流仍然校验。

## 6. 官方 UI 的装载

构建期：

```text
本机 DSH 安装 app.asar
  └─ apps/android/scripts/extract-official-dist.ps1
       └─ APK assets/official/ + 官方 LICENSE / THIRD_PARTY_NOTICES
```

运行期：

```text
GET /            → 组合 document：官方 index.html + __DSH_BOOT__ + <base> + 注入脚本
GET /assets/*    → 官方 dist 文件（从 app.asar 或 APK 解压目录读取）
GET /plugins/??  → 客户端模块 combo（模块表决定 id/url/rev）
GET /plugins/events → HMR SSE（心跳 + graph 帧）
```

所以 git 里没有官方源码副本，UI 跟随本机已安装的 DSH 版本；`app.asar` 缺失时 `/` 返回占位页并
在日志里说明原因，不会静默加载旧资产。

## 7. monorepo 边界

- `crates/` 是 Rust workspace 的根：`cargo check --workspace` 就在这一层。
- `apps/android/` 放 Android 壳、JNI 调用面与构建脚本。手机上的 agentd mesh 运行时已经收编为
  `apps/android/agentd/`（独立 cargo workspace，源自旧单仓 `nearby-agent/agent`），
  出 `libagentd.so`；`libdsh_host_android.so` 由 `crates/crates/android-jni` 产出。
  两个 `.so` 都由 `apps/android/scripts/build-rust.ps1` 打进 `jniLibs`。
- `packages/*` 是 Node/浏览器侧代码，全部零运行时依赖或只依赖宿主注入模块。
- `docs/` 是跨组件文档；`crates/docs/` 是每轮实现记录（第 2/3/4 轮）。

## 8. 产物矩阵

| 产物 | 来源 | 验证方式 |
|---|---|---|
| `dsh-rust-host` / `dsh-rust-cli` | `crates/crates/{host,cli}` | `cargo check` / `cargo test` |
| `libdsh_host_android.so` | `crates/crates/android-jni` | `cargo check`；真机加载由 Android 构建验证 |
| APK | `apps/android` + 抽取资产 + 两个 `.so` | 需要 Android SDK/NDK 镜像；不在本仓库的常规 CI 内 |
| `mobile-bridge` bundle | `packages/mobile-bridge` | `npm test` |
| 设备面板模块 | `packages/peers-panel` | 由官方 UI 加载；构建期嵌入模块表 |
| 协议参考 Host | `packages/protocol-cli` | `npm run smoke` / `host-c` 冒烟 |
