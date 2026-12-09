# 构建与运行指南

## 前置

| 项 | 版本/说明 |
|---|---|
| Rust | 1.82+（workspace `rust-version`），验证用容器 `rust:slim` |
| Node | `packages/mobile-bridge` 需要 20+；`packages/protocol-cli` 需要 22+ |
| Android | Gradle 工程 `apps/android`；构建需要 Android SDK/NDK 镜像与本机 DSH 安装 |
| DSH | 桌面安装（提供 `resources/app.asar`），用于抽取官方 Web 资产 |

Rust 依赖走 `--offline`；容器里挂载本机 cargo registry（或 rsproxy 源配置）。

## Rust：检查、测试、运行

```powershell
cd crates
cargo check --workspace --offline
cargo test  --workspace --offline
```

容器模板：

```powershell
wslc run --session wslc-cli-$env:USERNAME --rm `
  -v ${PWD}:/work -w /work `
  -v "$env:USERPROFILE\.cargo\registry:/usr/local/cargo/registry" `
  rust:slim cargo check --workspace --offline
```

起桌面 Host（官方 shell 需要 `DSH_ASAR` 指向 `app.asar`，或 `DSH_WEB_DIST_DIR`）：

```powershell
cargo run --offline -p dsh-host -- --port 47817 --token devtoken --state-dir .\state
# 浏览器打开 http://127.0.0.1:47817/?token=devtoken
```

无浏览器验收：

```powershell
cargo run --offline -p dsh-rust-cli -- auth --url http://127.0.0.1:47817 --token devtoken
cargo run --offline -p dsh-rust-cli -- sessions create --cwd .
cargo run --offline -p dsh-rust-cli -- prompt <sessionId> --text "你好"
cargo run --offline -p dsh-rust-cli -- follow <sessionId>
```

`dsh-rust-host` 的 `--help` 列出持久化、preset、approval、context budget 等参数；状态目录里
保存 workspace/会话/设置，重启后侧栏与历史恢复。

## Node 包

```powershell
npm test --prefix packages/mobile-bridge      # bundle / 配对 / 平台
npm run smoke --prefix packages/protocol-cli  # CLI 冒烟
```

`packages/protocol-cli` 也能作为最小兼容 Host 单独启动：

```powershell
node packages/protocol-cli/bin/dsh-host.mjs --state-dir .\host-c-state
# 打开输出的 http://127.0.0.1:<port>/?token=<token>
```

## Android

脚本在 `apps/android/scripts/`：

```powershell
# 需要本机 app.asar；agentd 运行时已在仓库里（apps/android/agentd）。先读脚本头部的参数说明
.\apps\android\scripts\build-apk.ps1 -Abi arm64   # 官方资产 → bundle → 两个 .so → APK
.\apps\android\scripts\build-rust.ps1 -Abi arm64  # 只编 .so：libagentd.so + libdsh_host_android.so
.\apps\android\scripts\build-host.ps1             # 只编 libdsh_host_android.so
.\apps\android\scripts\install.ps1 -Serial emulator-5554
```

注意：

- 官方 Web 资产在构建期从 `app.asar` 抽取到 `apps/android/app/src/main/assets/official/`，
  不进入 git；`extract-official-dist.ps1` 失败应视为构建失败，不要复用旧资产。
- `.so`、APK、Gradle 缓存都在 `.gitignore` 里；重打 APK 前先删旧 APK（Gradle 增量打包会打开
  半截文件）。
- 脚本里保留的是单仓布局的相对路径（`scripts/..`、`..\android`、`..\agent`）。在 monorepo 下
  运行前需要按当前布局调整；本仓库不把 Android 构建纳入常规验证。
- 改 `.so` 后必须 `am force-stop` 再启动，JNI 库不会热替换。

## 配对与设备互连

1. 手机 App 设置里看 6 位配对码。
2. 同一 mesh/局域网内打开 `http://<phone>:17875/?token=<码>` 安装桌面 bundle；或
   `curl -fL -H "Authorization: Bearer <码>" http://<phone>:17875/dist/bundle.tgz`。
3. 桌面 DSH 安装 bundle 后，`mobile-bridge` 在 `:17872`/`:17873`/`:17874` 提供服务。
4. 手机官方 UI 的「设备」面板扫描 `10.144.0.0/24:17873`；配对后仍需在本机逐设备打开
   「允许控制」。

## 排障

| 现象 | 处理 |
|---|---|
| `/` 返回占位页，日志 `official Web shell not found` | 设 `DSH_ASAR` / `DSH_WEB_DIST_DIR`，或确认 APK 资产已抽取 |
| `cargo test --offline` 报锁版本不一致 | 挂 rsproxy 源配置后重跑；不要删 `Cargo.lock` |
| `400` 且无 body（反向代理后） | 重复的 `content-length`；只发一个 |
| 设备列表为空 | 确认 EasyTier 已起、端口 `17873` 可达、扫描子网正确 |
| `bundle.tgz` 401 | 配对码已轮换；重新取码 |
| 真机行为没变 | 核对 APK `lastUpdateTime`；改代码不等于已部署 |
