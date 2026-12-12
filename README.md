# pocket-harness

[![CI](https://github.com/iixin/pocket-harness/actions/workflows/ci.yml/badge.svg)](https://github.com/iixin/pocket-harness/actions/workflows/ci.yml)
[![release](https://img.shields.io/github/v/release/iixin/pocket-harness?label=release)](https://github.com/iixin/pocket-harness/releases)
[![license](https://img.shields.io/github/license/iixin/pocket-harness)](LICENSE)

English | [简体中文](README.zh-CN.md)

**A DSH-compatible kernel and Host that run inside the Android app process, so a phone and a desktop can be devices for each other.**

pocket-harness is a monorepo. A Rust Host — event kernel, turn pipeline, tool runtime, model clients — runs inside the Android application process; a WebView shell renders the official DeepSeek Harness Web UI against that Host; a mesh runtime on the phone and a desktop bundle let the phone and a desktop discover each other, pair, and work on the same sessions. The wire protocol follows the DeepSeek Harness Host protocol, but the implementation is written from scratch: no `@deepseek-ai/*` npm dependency, no forked official code. The official Web UI is extracted at build time from the locally installed `app.asar` into APK assets and is never committed.

> DeepSeek Harness is an MIT-licensed project by DeepSeek. This repository is not an official DeepSeek project and is not endorsed by it. It follows the protocol and reuses the official UI assets at build time; see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## 1. What this is

- **A DSH-compatible kernel and Host in Rust.** Event log with real `seq`, turn pipeline, tool runtime (`fs_read`/`fs_write`/`shell`/`device_*`/`remote_*`), Anthropic Messages and OpenAI-compatible model clients, cancellation, compaction.
- **The same kernel on two hosts.** A desktop binary from `crates/`, and `libdsh_host_android.so` compiled into the Android app process. Event shapes, endpoints and boot logic are one implementation, not a phone-specific protocol.
- **The official Web UI, unmodified, inside the phone.** The Host composes the `__DSH_BOOT__` document and serves modules read from the build-time-extracted assets; the WebView talks to the in-process Host over loopback.
- **A mesh runtime on the phone** (`agentd`, `libagentd.so`): the EasyTier device face on `:17873`, the pairing store, and phone-side tools.
- **A desktop bundle** (`packages/mobile-bridge`) and a client panel (`packages/peers-panel`) that make the desktop and the phone peers rather than a client of each other.

Three deployables are coupled by protocol, not by a shared process: the desktop Host (`crates/`), the Android APK (`apps/android/`), and the desktop DSH bundle (`packages/mobile-bridge/`).

## 2. Why this exists

"Phone as a terminal" is the common shortcut: the phone shows a remote session and the work happens elsewhere. That has three costs. It needs an always-on computer. It treats the browser as a display for a backend that lives on someone else's machine. And every action pays a network round trip even when the work is local.

pocket-harness takes the other route: the phone runs the kernel, the Host, the event log and the UI itself.

- **The phone is a first-class device, not a client.** Sessions start and survive on the phone; the same phone can be the device that executes.
- **The agent loop does not depend on a desktop.** The `:agent` foreground service keeps the Host alive while the WebView is backgrounded or frozen.
- **Peers instead of a master.** When a desktop is present, either side can look at the other's sessions and drive them; neither is the other's backend.
- **Local by default, remote when asked.** Official UI assets come from the local install, so the first screen works without network; heavier work goes out over SSH or to another node on the mesh.

This is not a fork of DeepSeek Harness and not a plugin marketplace: it is an independent Host implementation that the official UI can drive, plus the glue that lets devices be devices for each other.

## 3. What works today

- **In-process Rust Host on the phone.** Event log with monotonic `seq`, `turn/start` → `turn/end` pipeline, tool runtime, model clients, cancellation, context budget/compaction. Served over loopback (`127.0.0.1:18080`) to the WebView.
- **The official DSH Web UI runs as-is in the phone's WebView.** The shell and client modules are extracted during the APK build from the locally installed `app.asar`; they are not part of the repository, and a build without an install has no UI.
- **Device discovery.** The phone scans the EasyTier mesh (`10.144.0.0/24`, port `17873` by default) and can also probe LAN/`adb reverse` addresses; the desktop bundle scans for phones on the same mesh.
- **Two-way pairing with a 6-digit code**, exchanged for a signed cookie; the code carries the address.
- **Per-device control authorization.** Pairing is not authorization: a paired device still needs this phone to allow control, the default is no control, and the check is enforced in the Host (the control surface stays on the phone).
- **Phone ↔ desktop, both directions.** The desktop bundle lists the phone in its sidebar, opens its sessions, sends prompts, and proxies the other side's UI through the same origin; the phone's "Devices" panel lists mesh peers the same way.
- **The phone as a distribution source.** `GET /dist/manifest.json`, `GET /dist/bundle.tgz`, `GET /dist/install.md` and `GET /llms.txt` on `:17875` let a new computer install the desktop plugin from the phone; the bundle is packed from `packages/mobile-bridge` and only the tgz needs the pairing code.
- **Device control** through Shizuku or the accessibility service: screen, notifications, text sharing, input; the backend is chosen and recorded in Rust.
- **Remote execution** over plain SSH (`russh` exec + SFTP), host-key TOFU, credentials in app-private storage only; the remote machine needs nothing installed.
- **Voice input** through DashScope Realtime ASR (`/voice-stream/*`), API key held in memory only.
- **Image input** in prompts (PNG/JPEG/WebP/GIF), stored durably with per-image and per-message caps.

## 4. Repository layout

```text
pocket-harness/
├─ apps/android/            Android app (Gradle) and PowerShell build scripts
│  ├─ app/                  Java/JNI shell, WebView activity, foreground service
│  └─ agentd/               legacy mesh runtime, separate cargo workspace → libagentd.so
├─ crates/                  Rust workspace
│  ├─ crates/kernel/        event log, turn pipeline, tools, model clients
│  ├─ crates/host/          official shell, /api/*, mux, /dist/*, auth, peers
│  ├─ crates/cli/           headless CLI for acceptance runs
│  ├─ crates/android-jni/   JNI entry to the in-process Host
│  ├─ tools/                shape comparison, container acceptance, voice probes
│  └─ docs/                 per-round implementation notes
├─ packages/
│  ├─ mobile-bridge/        desktop DSH bundle (host half + client half)
│  ├─ peers-panel/          "Devices" panel mounted into the official UI
│  └─ protocol-cli/         zero-dependency protocol reference + minimal Host
├─ docs/                    architecture, protocol, remote tools, build guide
└─ LICENSE  THIRD_PARTY_NOTICES.md  AGENTS.md  Makefile  VERSION
```

- `apps/android/app` — the actual APK: WebView, `:agent` service, JNI, device/voice entries.
- `apps/android/agentd` — the mesh runtime imported from the older single-repo layout; it is its own cargo workspace and produces `libagentd.so`.
- `crates/crates/kernel` — everything that decides what a turn does; no transport.
- `crates/crates/host` — everything that speaks the wire protocol: shell, unary envelope, mux, dist, auth, peers.
- `packages/mobile-bridge` — the desktop half: session gateway, pairing, device sidebar.
- `packages/peers-panel` — the client module that adds the "Devices" list to the official UI.
- `packages/protocol-cli` — a second, dependency-free implementation used to compare protocol shapes.
- `docs/` — architecture and protocol reference; `crates/docs/` keeps per-round notes.

## 5. Quick start

Prerequisites: Rust 1.82+ and Node 20+ (22+ for `protocol-cli`); on Windows the builds run through wslc images (`rust:slim`, `rust-android-builder:latest`); for Android, a local DeepSeek Harness installation that provides `resources/app.asar`.

```powershell
# 1. Build: extract official assets → pack the dist bundle → both .so → APK
apps\android\scripts\build-apk.ps1 -Abi arm64

# path self-check only (no container, no cargo):
apps\android\scripts\build-rust.ps1 -WhatIf

# 2. Install and launch on a connected device
apps\android\scripts\install.ps1 -Serial <device-serial>

# 3. Tests
cd crates; cargo test --workspace --offline
npm test --prefix packages/mobile-bridge
```

Pairing: on the phone open **Settings → 本机 Host** and read the 6-digit code; on the desktop open `http://<phone>:17875/` and follow `install.md`, or install the bundle directly:

```powershell
dsh plugin --profile <profile> add .\dsh-mobile-bridge-0.1.1.tgz
```

Mesh is optional and external: install EasyTier yourself, join the same network (`tun1`, `10.144.0.0/24`, port `17873`). The app neither bundles nor configures a VPN.

## 6. Protocol and compatibility

- **Aligned with the DSH Host wire protocol**: unary `POST /api/<ns>/<method>` with `{result}` / `{error:{code,message}}`; mux `GET /api/remote.mux` (`open`/`item`/`end`/`cancel`) carrying `session/follow`, `session/control`, `workspace/follow`, `$events`; official shell `GET /`, `/assets/*`, `/plugins/??<specs>`, `/plugins/events`; `/dist/*`; `/voice-stream/*`.
- **Not covered**: the remaining official endpoints return `gateway/method-unavailable`; upstream proxy fallback; HMR file watching; full `/connect` v2 peer semantics. Differences are tracked in [docs/PROTOCOL.md](docs/PROTOCOL.md).
- **No dependency on official npm packages.** `packages/protocol-cli` is a zero-dependency reference implementation; `crates/tools/compare-shapes.mjs` compares event shapes mechanically instead of by memory.
- **Official UI only at build time.** Nothing from the official install is vendored; the APK build extracts it, and redistributing an APK that contains those assets requires keeping the MIT notice.

## 7. A note on git history

The history was rewritten for the public release to remove machine-specific paths and other sensitive details; authorship and timeline are preserved.

## 8. License

MIT — see [LICENSE](LICENSE). Third-party components keep their own licenses, listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md): the official DeepSeek Harness Web UI assets (MIT, Copyright (c) 2026 DeepSeek), `zxing-core` (Apache-2.0), and EasyTier (an external program with its own license; it is not bundled).

## 9. Status

`v0.1.1`. Verified on a real Android arm64 phone plus a Windows desktop: APK build and install, in-process Host, official UI, mesh pairing, desktop bundle, `/dist` install path. Not verified on macOS or Linux real machines. Known limits: panel mounting needs the official Electron shell, so the Android WebView shell cannot mount desktop panels; official Host endpoints outside the list above are unavailable; HMR file watching is not implemented; voice input needs a DashScope key.
