# pocket-harness

[![CI](https://github.com/iixin/pocket-harness/actions/workflows/ci.yml/badge.svg)](https://github.com/iixin/pocket-harness/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/iixin/pocket-harness?label=release)](https://github.com/iixin/pocket-harness/releases)
[![license](https://img.shields.io/github/license/iixin/pocket-harness)](LICENSE)

[English](README.md) | 简体中文

**在 Android 应用进程里跑一套 DSH 兼容内核与 Host，让手机和电脑互为设备、协作开发。**

pocket-harness 是一棵 monorepo：一个能在 Android 应用进程内运行的 Rust Host（事件内核、turn
pipeline、工具运行时、模型客户端）驱动一个加载官方 DeepSeek Harness Web UI 的 WebView 壳；
手机上的 mesh 运行时与桌面 bundle 让手机和电脑互相发现、配对，并在同一批会话上协作。线协议对齐
DeepSeek Harness 的 Host 协议，但实现是从头写的：不依赖 `@deepseek-ai/*` npm 包，不 fork 官方
代码。官方 Web UI 只在构建期从本机安装的 `app.asar` 抽取进 APK 资产，不进入版本库。

> DeepSeek Harness 是 DeepSeek 的 MIT 许可开源项目。本仓库不是官方项目，也不代表 DeepSeek；
> 它对齐协议、在构建期复用官方 UI 资产，第三方声明见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。

## 1. 这是什么

- **用 Rust 重写的一套 DSH 兼容内核与 Host。** 带真实 `seq` 的事件日志、turn pipeline、工具运行时
  （`fs_read`/`fs_write`/`shell`/`device_*`/`remote_*`）、Anthropic Messages 与 OpenAI 兼容的
  模型客户端、取消、上下文压缩。
- **同一份内核，两种宿主。** `crates/` 出桌面二进制，`libdsh_host_android.so` 装进 Android 应用
  进程；事件形状、端点与引导逻辑只有一套实现，没有手机特供协议。
- **官方 Web UI 原样跑在手机里。** Host 组合 `__DSH_BOOT__` 文档，从构建期抽取的资产里按需读模块，
  WebView 通过回环访问进程内的 Host。
- **手机上的 mesh 运行时**（`agentd`，出 `libagentd.so`）：EasyTier 设备面 `:17873`、配对存储与
  手机侧工具。
- **桌面 bundle**（`packages/mobile-bridge`）与**设备面板**（`packages/peers-panel`）：让桌面和
  手机互为设备，而不是一方当另一方的客户端。

三个可独立部署的产物靠协议耦合，不共享进程：桌面 Host（`crates/`）、Android APK（`apps/android/`）、
桌面 DSH bundle（`packages/mobile-bridge/`）。

## 2. 动机与定位

「手机当终端」是常见捷径：手机只显示远端会话，活都在别处干。这有三重代价——需要一台常开的电脑；
把浏览器当成别处后端的显示器；即使活在本机，每个动作也要付一次网络往返。

pocket-harness 走另一条路：内核、Host、事件日志与 UI 都跑在手机上。

- **手机是一等设备，不是客户端。** 会话在手机上开始并持续存在，同一台手机也可以是执行的那一端。
- **agent 循环不依赖桌面。** `:agent` 前台服务保证 WebView 退到后台或被冻结时 Host 仍在跑。
- **对等，而不是主从。** 有桌面时，两端都能看并驱动对方的会话；谁都不是对方的后端。
- **默认本地，按需向外。** 官方 UI 资产来自本机安装，首屏不需要网络；重活通过 SSH 或 mesh 上的
  另一端执行。

它既不是 DeepSeek Harness 的分支，也不是插件市场：它是一套能被官方 UI 驱动的独立 Host 实现，
加上让设备互为设备的那层胶水。

## 3. 已实现的能力

- **手机进程内 Rust Host。** 单调 `seq` 的事件日志、`turn/start` → `turn/end` 的 pipeline、工具
  运行时、模型客户端、取消、上下文预算与压缩；通过回环（`127.0.0.1:18080`）服务 WebView。
- **官方 DSH Web UI 在手机 WebView 里原样运行。** shell 与客户端模块在 APK 构建期从本机
  `app.asar` 抽取，不进仓库；没有本机安装时构建出的包没有 UI。
- **设备发现。** 手机扫描 EasyTier mesh（`10.144.0.0/24`，默认端口 `17873`），也能探测局域网与
  `adb reverse` 地址；桌面 bundle 扫描同一 mesh 上的手机。
- **双向配对，6 位码换签名 cookie**，地址信息随配对码一起传递。
- **逐设备控制许可。** 配对不等于授权：配过的设备仍需要本机允许控制，默认拒绝，检查在 Host 里
  强制执行（控制面留在手机上）。
- **手机 ↔ 桌面双向。** 桌面 bundle 在侧栏列出手机、打开它的会话、发送 prompt，并经同源代理打开
  对方界面；手机的「设备」面板以同样方式列出 mesh 上的对端。
- **手机作为分发源。** `:17875` 上的 `GET /dist/manifest.json`、`GET /dist/bundle.tgz`、
  `GET /dist/install.md` 与 `GET /llms.txt` 让新电脑直接从手机装桌面插件；bundle 由
  `packages/mobile-bridge` 现打，只有 tgz 需要配对码。
- **设备操控**：Shizuku 或无障碍服务，覆盖屏幕、通知、文本分享与输入；后端路由在 Rust 决定并记录。
- **远程执行**：普通 SSH（`russh` exec + SFTP），主机密钥 TOFU，凭据只放 App 私有目录；远端
  不需要装任何东西。
- **语音输入**：DashScope Realtime ASR（`/voice-stream/*`），API key 只在内存里。
- **图片输入**：prompt 支持 PNG/JPEG/WebP/GIF，图片先落盘为持久引用，并有单图/单消息上限。

## 4. 项目结构

```text
pocket-harness/
├─ apps/android/            Android 工程（Gradle）与 PowerShell 构建脚本
│  ├─ app/                  Java/JNI 壳、WebView Activity、前台服务
│  └─ agentd/               legacy mesh 运行时，独立 cargo workspace → libagentd.so
├─ crates/                  Rust workspace
│  ├─ crates/kernel/        事件日志、turn pipeline、工具、模型客户端
│  ├─ crates/host/          官方 shell、/api/*、mux、/dist/*、鉴权、peers
│  ├─ crates/cli/           无浏览器的验收 CLI
│  ├─ crates/android-jni/   进程内 Host 的 JNI 入口
│  ├─ tools/                形状对照、容器验收、语音探针
│  └─ docs/                 每轮实现记录
├─ packages/
│  ├─ mobile-bridge/        桌面 DSH bundle（Host 半 + 客户端半）
│  ├─ peers-panel/          挂进官方 UI 的「设备」面板
│  └─ protocol-cli/         零依赖协议参考实现 + 最小兼容 Host
├─ docs/                    架构、协议、远程工具、构建指南
└─ LICENSE  THIRD_PARTY_NOTICES.md  AGENTS.md  Makefile  VERSION
```

- `apps/android/app` — 真正的 APK：WebView、`:agent` 服务、JNI、设备与语音入口。
- `apps/android/agentd` — 从旧单仓布局收编的 mesh 运行时，独立 cargo workspace，出 `libagentd.so`。
- `crates/crates/kernel` — 决定「一轮要做什么」的全部逻辑，不含传输层。
- `crates/crates/host` — 说协议的全部逻辑：官方 shell、一元信封、mux、dist、鉴权、peers。
- `packages/mobile-bridge` — 桌面那一半：会话网关、配对、设备侧栏。
- `packages/peers-panel` — 给官方 UI 增加「设备」列表的客户端模块。
- `packages/protocol-cli` — 第二套零依赖实现，用来做协议形状对照。
- `docs/` — 架构与协议基准；`crates/docs/` 保存每轮记录。

## 5. 快速开始

前置：Rust 1.82+、Node 20+（`protocol-cli` 需要 22+）；Windows 上用 wslc 镜像（`rust:slim`、
`rust-android-builder:latest`）构建；Android 侧需要本机装过 DeepSeek Harness（提供
`resources/app.asar`）。

```powershell
# 1. 构建：抽取官方资产 → 打包分发 bundle → 两个 .so → APK
apps\android\scripts\build-apk.ps1 -Abi arm64

# 只做路径自检（不起容器、不跑 cargo）：
apps\android\scripts\build-rust.ps1 -WhatIf

# 2. 安装并在已连接设备上启动
apps\android\scripts\install.ps1 -Serial <device-serial>

# 3. 测试
cd crates; cargo test --workspace --offline
npm test --prefix packages/mobile-bridge
```

配对：手机打开 **设置 → 本机 Host**，读出 6 位配对码；桌面打开 `http://<手机>:17875/` 按
`install.md` 安装，或直接装 bundle：

```powershell
dsh plugin --profile <profile> add .\dsh-mobile-bridge-0.1.1.tgz
```

mesh 是可选项，且由用户自备：自行安装 EasyTier 并加入同一网络（`tun1`、`10.144.0.0/24`、端口
`17873`）。App 既不捆绑也不配置 VPN。

## 6. 协议与兼容性

- **对齐 DSH Host wire protocol**：一元 `POST /api/<ns>/<method>` 与 `{result}` / `{error:{code,message}}`
  信封；mux `GET /api/remote.mux`（`open`/`item`/`end`/`cancel`）承载 `session/follow`、
  `session/control`、`workspace/follow`、`$events`；官方 shell `GET /`、`/assets/*`、
  `/plugins/??<specs>`、`/plugins/events`；`/dist/*`；`/voice-stream/*`。
- **未覆盖**：官方 Host 的其余端点返回 `gateway/method-unavailable`；上游代理回退；HMR 文件监听；
  `/connect` 的完整 v2 peer 语义。差异登记在 [docs/PROTOCOL.md](docs/PROTOCOL.md)。
- **不依赖官方 npm 包。** `packages/protocol-cli` 是零依赖参考实现；`crates/tools/compare-shapes.mjs`
  用机器对照事件形状，而不是靠记忆。
- **官方 UI 只在构建期存在。** 官方安装里没有任何文件入库；APK 构建时才抽取，含这些资产再分发时
  必须同时保留 MIT 声明。

## 7. Git 历史说明

为公开发布，历史已重写以清除本机路径等敏感信息；作者与时间线保留。

## 8. 许可

MIT，见 [LICENSE](LICENSE)。第三方组件保留各自许可，列在
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)：官方 DeepSeek Harness Web UI 资产（MIT，
Copyright (c) 2026 DeepSeek）、`zxing-core`（Apache-2.0）、EasyTier（外部程序，遵循其自身许可，
不随仓库分发）。

## 9. 状态

`v0.1.1`。已在真实 Android arm64 手机 + Windows 桌面上验证：APK 构建与安装、进程内 Host、
官方 UI、mesh 配对、桌面 bundle、`/dist` 安装链路。未在 macOS/Linux 实机验证。已知限制：面板挂载
依赖官方 Electron 外壳，Android WebView 壳无法挂载桌面面板；上述列表之外的官方 Host 端点不可用；
HMR 文件监听未实现；语音输入需要 DashScope key。
