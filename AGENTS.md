# pocket-harness — Agent 入口

## 这是什么

把 DSH 兼容内核/Host、Android 壳与桌面桥放进一棵 monorepo：手机在应用进程内跑 Rust Host
（`libdsh_host_android.so`）并加载官方 Web UI；桌面通过 `packages/mobile-bridge` 接入手机会话；
`packages/peers-panel` 让手机官方 UI 发现并打开 mesh 上的其他设备。协议基准是
`docs/PROTOCOL.md` 与 `packages/protocol-cli`。

## 目录

- `crates/`：Rust workspace（`dsh-kernel` / `dsh-host` / `dsh-rust-cli` / `dsh-android-jni`），
  外加 `tools/`（形状对照与容器验收）和 `docs/`（每轮实现记录）。出
  `libdsh_host_android.so`（进程内 DSH Host）。
- `apps/android/`：Gradle 工程、Java/JNI 桥与 PowerShell 构建脚本。
- `apps/android/agentd/`：legacy mesh 运行时 `agentd`（从旧 `nearby-agent/agent` 收编），
  独立 cargo workspace，出 `libagentd.so`（EasyTier `:17873` 设备面、配对存储、SSH 工具）。
- `packages/mobile-bridge/`：桌面 DSH bundle（Host 半 + 客户端半 + 安装指南）。
- `packages/peers-panel/`：手机官方 UI 的「设备」面板客户端模块。
- `packages/protocol-cli/`：零依赖 Node 协议参考实现 + CLI + 最小兼容 Host。

## 常用命令

**构建/测试都放后台 job**，`job_output` 用 `wait:false`；前台命令 ≤30s。

```powershell
# Rust（workspace 根在 crates/）
cd crates
cargo check --workspace --offline
cargo test  --workspace --offline

# Node
npm test --prefix packages/mobile-bridge
npm run smoke --prefix packages/protocol-cli

# 协议形状对照（需要先起好 JS/Rust 两侧的 Host）
node crates/tools/compare-shapes.mjs
```

容器模板（本机 wslc，非 Docker；镜像都在本地）：

```powershell
wslc run --session wslc-cli-$env:USERNAME --rm `
  -v ${PWD}:/work -w /work `
  -v "$env:USERPROFILE\.cargo\registry:/usr/local/cargo/registry" `
  rust:slim cargo check --workspace --offline
```

Android 产物需要 `rust-android-builder` 镜像和本机 DSH 安装（`app.asar`）；脚本在
`apps/android/scripts/`，产物（`.so` / APK / 抽取出的官方资产）一律不入库。

```powershell
apps/android/scripts/build-rust.ps1 -Abi arm64   # libagentd.so + libdsh_host_android.so
apps/android/scripts/build-apk.ps1  -Abi arm64   # 官方资产 → 分发 bundle → .so → APK
apps/android/scripts/build-rust.ps1 -WhatIf      # 路径自检
```

## 不变式

- 不提交官方 Web 资产、`.so`、APK、`*.tgz`、`data/`、`.secrets/`、截图与诊断输出。
- 不提交/不打印 API key、配对码、SSH 私钥；凭据只从环境变量或 App 私有存储读。
- 协议形状改动先跑形状对照，并在 `docs/PROTOCOL.md` 登记差异。
- 官方 UI 依赖 `app.asar`：桌面/Android 都先确保资产已抽取，否则 `/` 会退化。

## 已知坑

- `wslc run` 不带 `--session` 会落到空 admin 会话并联网 pull，超时挂死；始终固定 session。
- `cargo --offline` 若报 `walkdir` 等锁版本不一致，挂载 rsproxy 源配置再跑；不要删 `Cargo.lock`。
- 反向代理只能发一个 `content-length`：浏览器原头与自拼头重复会导致 Node 回无 body 的 `400`。
- 真机换 `.so` 后必须 `am force-stop` 再启动；JNI 库不会热替换。
- `apps/android/scripts/` 以 `apps/android` 为应用根、`crates/` 为 Rust 侧，全部使用 monorepo
  相对路径；脚本可用 `-WhatIf` 做路径自检（不起容器、不跑构建）。
- APK 里有**两个** Rust 产物，源码是两棵独立 workspace：`libdsh_host_android.so` 来自
  `crates/`（`dsh-android-jni`），`libagentd.so` 来自 `apps/android/agentd`（legacy mesh 运行时）。
  `agentd` 不进 `crates/` 的 workspace members（`edition = 2024`、自己的 `Cargo.lock`）；
  只跑 `build-host.ps1` 只会得到 Host 的 `.so`，`libagentd.so` 由 `build-rust.ps1` 一起出。
- 手机分发 bundle（`/dist/*`）由 `scripts/build-dist.ps1` 从 `packages/mobile-bridge` 现打：
  它**无条件**重生成 `lib/client.js`（面板/控制开关只存在于这个生成文件），并把 mtime 与 gzip
  时钟归零，所以同一份源码永远得到同一个 sha256。手机侧 `DistAssets` 按 bundle sha256 判断
  是否需要重解压。重打 APK 后可用 `assets/dist/BUILD.json` 的 `sha256` 与
  `GET /dist/manifest.json` 对照验证。
- 配对设备的令牌**不能直接转发给官方 shell**：官方 `/api/*` 只认绑定 `host:port` 的
  `dsh-auth-*` / v2 cookie。网关必须先用 `/connect?token=<launch>` 换 operator cookie，
  转发时去掉设备 `authorization` 并注入它，否则表现为 401（手机侧显示 502）。控制门禁
  （`allowInbound`）仍要在代理之前判定。
- **设备 id 持久化后仍可能变**（删 `identity.json`、迁移、重装）。所以扫描阶段必须按
  `host:port` 合并"已配对但离线"的旧身份与在线身份（迁移 token、删旧行），否则同一台机器会
  出现两行；无法判定归属时保留并标 `needsRepair`，绝不要静默删 token。
- `adb install -r` 要求签名一致：不同 clone 会生成不同 debug keystore。保留设备在用的
  `apps/android/.android/debug.keystore`，否则只能卸载重装（丢 App 数据）。
