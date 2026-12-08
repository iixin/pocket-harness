# 跨平台可移植性（Windows / macOS / Linux）

本文件记录 `dsh-mobile-bridge` 桌面 bundle 与手机侧 Rust 分发端点的审计结论、
已修正项、以及**只在真机/真 OS 上才能验证**的项。平台模拟单测只证明“路径与
默认值按平台推导正确”，不证明系统 API 行为。

## 1. 审计表

| # | 检查点 | 结论 | 处理 |
|---|---|---|---|
| 1 | 硬编码 `C:\`、`%LOCALAPPDATA%`、`\\` | **无**。`lib/`、`src/client/`、Rust host 都没有盘符或注册表式路径。所有文件路径都由 `node:path` 的 `join/resolve/dirname` 或 Rust `Path/PathBuf` 构造。 | 保持；默认数据目录改为按平台推导（见下）。 |
| 2 | 默认数据目录 | 原来固定 `<bundle>/data`。在只读安装目录（macOS `/Applications`、Linux 系统包目录）里不可写。 | 新增 `lib/platform.js` → `resolveDefaultDataDir()`：Win `%LOCALAPPDATA%\dsh-mobile-bridge`、mac `~/Library/Application Support/dsh-mobile-bridge`、Linux `$XDG_DATA_HOME`/`~/.local/share`。**兼容**：已有 `<bundle>/data` 或显式 `dataDir` 时行为不变；`DSH_MOBILE_BRIDGE_DATA_DIR` 可覆盖。 |
| 3 | 路径分隔符 | 代码里没有手写 `\` 或 `/` 拼路径；`isInside()` 用 `path.relative` + `isAbsolute`，Windows 盘符与 UNC 也能正确拒绝越界。 | 保持。单测覆盖 posix/win32 期望值。 |
| 4 | `child_process` / `cmd /C` / PowerShell | bundle **完全不用** `child_process`：没有 `spawn`/`exec`/`cmd /C`/`powershell`，因此没有命令注入与引号问题。端口/文件操作都用 Node 内建模块。 | 保持；`test/platforms.test.mjs` 扫源码锁死“零 child_process”。 |
| 5 | 行尾（CRLF） | 生成物（`pairing.json`、`pairing.log`、`devices.json`、`mkdir` 临时文件、`/dist/install.md`、`manifest.json`）全部用 `\n` 写出；Rust 侧同样只用 `\n`。 | 保持；单测断言模板与生成文件不含 `\r\n`。 |
| 6 | 文件名大小写 | 全部小写（`pairing.json`、`devices.json`、`pair-code.json`、`peers.json`、`token`）；没有仅大小写不同的文件，大小写不敏感的 macOS/Windows 不会互相覆盖。 | 单测扫描 `lib/`、`docs/`、`locale/` 的文件名，断言大小写折叠后无冲突。 |
| 7 | 权限位 0600 | POSIX 上 `writeFileSync(..., {mode:0o600})` 只在**新建**文件时生效；旧安装复制来的 0644 文件不会被收紧。Windows 忽略 `mode`，安全性来自每用户目录 ACL。 | 新增 `hardenFileModeSync()`：POSIX 上对 `token`、`pairing.json`、`pairing.log`、`devices.json` 显式 `chmod 0600`；Windows 返回 `false` 不假装成功。 |
| 8 | 端口绑定 | 网关 `127.0.0.1:17872`、设备中转 `127.0.0.1:17874` 默认只监听回环；mesh 身份 `0.0.0.0:17873` 与手机 `DistServer` 默认 `0.0.0.0` 是**有意**的（跨设备发现/分发），日志会打印 “not loopback” 警告。 | 保持；文档写明如何用 `peersListenHost`/`DSH_DIST_BIND` 收紧。 |
| 9 | `SO_REUSEADDR` | Node 的 `net.Server` 默认尽力复用本地端口；Rust `TcpListener::bind` 在 Unix 设置 `SO_REUSEADDR`，Windows 走默认独占语义。影响的是**重启瞬间**能否立刻重绑同一端口，不是功能差异。 | 不引入额外依赖；在“未验证项”里列真 OS 重启测试。 |
| 10 | 原生依赖 | **零 npm 依赖**（`package.json` 无 `dependencies`，`dsh.client` 无 external）。只用 Node 20+ 内建模块。 | 保持；单测扫描 `package.json`。 |
| 11 | Rust 分发端点路径 | `dist.rs` 用 `state_root.join("dist")`、`Path/PathBuf`；`paircode.rs`/`peers.rs` 同样。没有字符串拼 `/`。 | 保持。 |
| 12 | Rust 分发端点权限 | `pair-code.json`/`pair-code.txt` 原来用默认 `OpenOptions`（受 umask 影响，可能 0644）；`peers.json` 原本就显式 0600。 | `atomic_write` 在 Unix 上 `OpenOptionsExt::mode(0o600)`；`peers.json` 保持 0600；`peers.log` 追加时也收紧到 0600；Windows 忽略 mode。 |
| 13 | Rust 监听 | `HostServer` 由 JNI 传入 `bind`（手机为 `127.0.0.1`）；`DistServer` 默认 `0.0.0.0:17875`（可用 `DSH_DIST_BIND=127.0.0.1` 收紧）。 | 保持；文档写明。 |
| 14 | 卸载/退出 | Node `server.close()` + `closeAllConnections()`；Rust `Drop` 关闭 accept/ticker。Windows 上 `closeAllConnections` 是 Node 18.2+ API，engines 要求 Node 20+。 | 保持。 |

## 2. 本次修正清单

1. `lib/platform.js`（新增）：平台注入式默认数据目录、`PRIVATE_FILE_MODE`、
   `hardenFileModeSync`、`hasCrlf`。
2. `lib/index.js`：未配置 `dataDir` 时用平台默认目录；显式 `./data` 的旧 profile
   行为不变。
3. `lib/pairing.js`、`lib/gateway.js`、`lib/devices/config.js`、`lib/devices/store.js`：
   POSIX 权限收紧（含已存在文件），Windows 不做假的 chmod。
4. `lib/gateway.js`：`/pair` 页面提示、`revokeAll` 语义、吊销时关闭已打开的 SSE。
5. `dist/install.md.tpl`：补 macOS/Linux bash 安装命令、`sha256sum`/`shasum`
   差异、平台默认目录表、CRLF/权限 FAQ。
6. Rust `dsh-host`：`atomic_write` 0600、`peers.json` 0600、`peers.clear_all()`、
   `Auth` 的 cookie 吊销代际（见任务 2）。
7. 测试：`test/platforms.test.mjs`（平台模拟）、`test/pairing-revoke.test.mjs`
   （桌面吊销 HTTP 行为）。

## 3. 已支持 / 未验证

**已支持（代码路径 + 单测）**

- Windows 10/11 x64（当前运行环境）：桌面 bundle 的路径、回环监听、文件持久化。
- Linux x64（CI/容器）：平台推导单测、Rust host 单测（`cargo test -p dsh-host`）。
- macOS：平台推导单测覆盖 `~/Library/Application Support`，但没有真机运行。

**未验证（必须真 OS / 真机）**

- **macOS Keychain**：手机端 `SettingsStore` 用 Android Keystore；桌面 bundle 不碰
  系统钥匙串。macOS 上 DSH Desktop 自身的凭据存储未在本仓库验证。
- **Linux XDG 目录的真实创建**：单测只验证字符串；没有在真实 `$XDG_DATA_HOME`
  下跑过安装/升级。
- **Windows ACL 继承**：`%LOCALAPPDATA%\dsh-mobile-bridge` 的每用户 ACL 依赖
  系统策略；没有用 `icacls` 实测。
- **macOS/Linux 端口重启**：`SO_REUSEADDR` 在真实内核上的 TIME_WAIT 行为未测。
- **Android `DistServer` 的 `0.0.0.0` 暴露面**：真机 EasyTier 网段可达性已测；
  其他网卡/防火墙策略未测。
- **大小写不敏感文件系统**：只在 Windows NTFS（不敏感）与本机源码树（敏感）上
  检查过文件名，没有在 macOS APFS 默认卷上安装。
- **CRLF**：单测验证生成物不含 CRLF；没有在 Windows 记事本/旧版 Git 配置下做
  人工打开测试。

## 4. 平台默认目录

| 系统 | 默认数据目录 | 权限 |
|---|---|---|
| Windows | `%LOCALAPPDATA%\dsh-mobile-bridge` | 继承每用户 ACL；`mode` 被忽略 |
| macOS | `~/Library/Application Support/dsh-mobile-bridge` | `0700` 目录 + `0600` 文件（显式 chmod） |
| Linux | `$XDG_DATA_HOME/dsh-mobile-bridge`，否则 `~/.local/share/dsh-mobile-bridge` | `0700` 目录 + `0600` 文件（显式 chmod） |

覆盖顺序：`DSH_MOBILE_BRIDGE_DATA_DIR` > profile 的 `dataDir` > 已存在的
`<bundle>/data`（旧布局）> 上表平台默认。

## 5. 安装命令差异（摘要）

Windows PowerShell：

```powershell
curl.exe -fL -H "Authorization: Bearer $PHONE_CODE" -o bundle.tgz "$PHONE/dist/bundle.tgz"
(Get-FileHash .\bundle.tgz -Algorithm SHA256).Hash.ToLower()
dsh plugin --profile desktop add .\bundle.tgz
```

macOS / Linux：

```bash
curl -fL -H "Authorization: Bearer $PHONE_CODE" -o bundle.tgz "$PHONE/dist/bundle.tgz"
sha256sum bundle.tgz        # Linux；macOS 用 shasum -a 256 bundle.tgz
dsh plugin --profile desktop add ./bundle.tgz
```

`tar -xzf`、`curl`、`dsh plugin add` 的参数在两端一致，差异只在哈希工具、
`curl.exe` 名称和路径分隔符（`.\` vs `./`）。
