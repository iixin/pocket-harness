# agentd — legacy mesh 运行时（已收编）

这是旧单仓 `nearby-agent/agent` 的 `agentd` crate，整棵导入 monorepo，
让 APK 能从仓库完整构建（此前缺它，只能拿一份外部的 `libagentd.so`）。

## 职责

- EasyTier mesh `:17873` 设备面：`GET /api/device`、`POST /api/pair/claim`，
  其余路径转发到本机 Host（`127.0.0.1:18080`）。
- 配对存储与配对码（`pairing_store.rs` / `paircode.rs`），逐设备控制授权。
- 手机侧工具：`store`（会话/工作区）、`ssh`（`russh` exec / SFTP / 跳板）、`remote`、
  `llm` 客户端、`events`、`tools`、`control_policy`。
- Android 入口在 `android.rs`（JNI，`android_logger`），产物 `libagentd.so`。

与进程内 DSH Host（`crates/` 的 `dsh-android-jni` → `libdsh_host_android.so`）**互不依赖**：
Host 跑会话/工具/语音/SSH 的 HTTP 面，agentd 只剩 mesh 设备面。

## 构建

不要直接 `cargo ndk`，走脚本（固定 wslc session、超时与镜像预检都在里面）：

```powershell
apps/android/scripts/build-rust.ps1 -Abi arm64            # libagentd.so + libdsh_host_android.so
apps/android/scripts/build-rust.ps1 -Abi arm64 -SkipHost   # 只出 agentd
apps/android/scripts/build-rust.ps1 -WhatIf                # 路径自检
```

产物落在 `apps/android/app/src/main/jniLibs/<abi>/libagentd.so`（不入库）。

## 约束

- 独立的 cargo workspace：**不要**把 `apps/android/agentd` 加进 `crates/Cargo.toml` 的
  members。它有自己的 `Cargo.lock`（`edition = 2024`、`russh` / `rusqlite` 版本与
  `crates/` 不同），混进 workspace 会改掉锁文件并牵连 Host 的构建。
- 不手改 `Cargo.lock`；升级依赖时在 `apps/android/agentd` 里独立做。
- 导入时只对 `examples/mac_tunnel.rs` 的默认用户名做了一行脱敏（`WIN_USER` 缺省值改为 `user`），
  其余内容与旧单仓 `nearby-agent/agent` 逐字节一致。
- 重装 APK 或换 `.so` 后必须 `am force-stop com.nearby.agent` 再启动：JNI 库不会热替换。
