# Changelog

## 0.1.1 — 2026-12-12

多设备场景的修复：设备身份、代理鉴权、重复行。

- **设备身份**：`identity.json` 持久 UUID 取代主机名派生 id；分发包不再写死 `peersName`
  （此前所有电脑共用同一 id，手机按 id 去重只显示一台）。
- **代理鉴权**：配对设备访问 `/api/*` 时网关改用 `/connect` 换取的 operator cookie 转发，
  不再透传设备 Bearer（官方 shell 只认自己的 cookie，表现为 401/502）。
- **同地址合并**：扫描时把同 `host:port` 的旧身份并入在线身份并迁移 token；两个在线身份标
  `identityConflict`，无法归属的保留并标 `needsRepair`。
- 设备面板、协议字段（`addressKey`/`identityConflict`/`needsRepair`/`identityMigration`）与
  文档同步；新增 Rust/JS 合并与代理用例。

## 0.1.0 — 2026-12-10

第一个可运行版本：手机在应用进程内跑 DSH 兼容内核与 Host，桌面通过 bundle/设备面接入，mesh 上
的设备互为设备。

- **基础**：monorepo 布局、MIT 许可、第三方声明（官方 Web UI 资产 / zxing / EasyTier）、
  架构与协议文档。
- **内核**：带真实 `seq` 的事件日志、turn pipeline、`fs_read`/`fs_write`/`shell` 工具运行时、
  Anthropic Messages 与 OpenAI 兼容客户端、取消与上下文预算。
- **Host**：官方 Web shell 组合与模块装载、`POST /api/*` 一元信封、mux 流、`/dist/*` 分发、
  `/voice-stream/*`、配对 cookie 与逐设备控制授权。
- **Android**：Gradle 壳 + WebView、进程内 Rust Host（JNI）、设置/设备桥、构建脚本。
- **设备面**：Shizuku/无障碍工具、屏幕/通知/分享/语音入口、远程 SSH（exec + SFTP）。
- **互连**：手机「设备」面板、`mobile-bridge` 桌面 bundle、零依赖协议参考实现。
- **发布**：构建脚本、CI 定义、退出/版本号与完整历史整理。
