# 协议笔记

pocket-harness 只承诺对齐 DSH Host 的 **wire protocol**，不承诺内部实现一致。本文记录已经实现
的面、帧形状与已知差异，作为 `crates/host` 与 `packages/protocol-cli` 的共同基准。

## 1. 基准

- 形状来源：`packages/protocol-cli` 的 `src/host/*.mjs`（从真实 Host 抓取并离线复现）。
- 机器对照：`crates/tools/compare-shapes.mjs` 对比 JS 参考与 Rust 侧的事件序列、字段树与值；
  `js-reference-shapes.mjs` 直接 import 参考实现，跑同一段脚本。
- 版本：官方 Host `0.2.2-rc.5` 的 `session/*`、`workspace/*`、mux 与 shell 引导面。

## 2. 鉴权

| 场景 | 机制 |
|---|---|
| 浏览器打开 Host | `GET /?token=<6 位配对码>` → `303 Location: ./` + `Set-Cookie: dsh-auth-<b64url(sha256(authority))>=…`，`cache-control: no-store` |
| 后续请求 | 校验 cookie；cookie 名绑定 authority，换端口/主机即失效 |
| 分发 bundle | `Authorization: Bearer <配对码>`，常量时间比较 + 限速；清单与安装页公开 |
| mesh 设备面 | `GET /api/device` 免 token；`POST /api/pair/claim` 需要配对码；其余转发本机 Host |
| 远程设备代理 | Host 侧按设备保存 cookie jar，浏览器自己的 `dsh-auth-*` 不下发 |

配对码一次性、可轮换；轮换后旧的 `/dist` Bearer 与旧 cookie 同时失效。码只在本机 UI/日志之外
存在，不写入事件、不写入响应体。

## 3. 一元调用

```text
→ { "type": "client-request", "rpcId": "…", "method": "session/prompt",
    "payload": { "args": { "request": { "sessionId": "…", "content": "…" } } } }
← { "type": "server-response", "rpcId": "…",
    "result": { "ok": true, "value": { … } } }
← { "type": "server-response", "rpcId": "…",
    "result": { "ok": false, "error": { "code": "…", "message": "…", "details": {} } } }
```

已实现的方法族：

| 族 | 方法 |
|---|---|
| 会话 | `session/create` `session/list` `session/prompt` `session/cancel` `session/rename` `session/events`（别名 `session/page`）`session/state` `session/wait` `session/attachment` `session/modelCatalog` |
| 工作区 | `workspace/create` `workspace/initializeDefault` `workspace/rename` `workspace/delete` `workspace/insertBefore` `workspace/insertSessionBefore` `workspace/archiveSession` `workspace/unarchiveSession` `workspace/pinSession` `workspace/unpinSession` |
| 设置 | `settings/describe` `settings/mutate` `settings/update` `settings/replace` |
| 枚举/面板/插件 | boot 枚举（`commands/list`、`skills/list`、`llm/listProviders` 等）、面板目录、`pluginInventory/list`、`pluginManager/listPlugins|listBundles` |
| 文件 | `workspaceFiles/list` `workspaceFiles/stat` `workspaceFiles/read` |
| 附件 | `fileUploads/upload`；二进制上传端点 `POST /api/session/uploadFileBinary` |

错误码是 `gateway/*` 与 `session/*` 命名空间：`gateway/bad-request`、
`gateway/arguments-invalid`、`gateway/method-unavailable`、`gateway/lookup-not-found`、
`session/not-found`。未实现的方法返回 `gateway/method-unavailable`，UI 渲染为降级面板而不是
404/挂起。

## 4. 多路流（mux）

```text
GET /api/remote.mux   (WebSocket)
→ { "type": "open", "id": "<client stream id>", "stream": "session/follow", "params": { … } }
← { "type": "item", "id": "…", "item": { "type": "snapshot", … } }
← { "type": "item", "id": "…", "item": { "type": "event", "event": { … } } }
← { "type": "item", "id": "…", "item": { "type": "assistant-stream", "frame": { … } } }
→ { "type": "cancel", "id": "…" }
← { "type": "end", "id": "…" }
← { "type": "error", "id": "…", "error": { "code": "…", "message": "…", "details": {} } }
```

流名：

| 流 | 内容 |
|---|---|
| `session/follow` | `snapshot`（header/projections/cursor/records/assistantStream）→ 追加 `event` → `assistant-stream` |
| `session/control` | `baseline`（projections 快照）+ 状态变化 |
| `workspace/follow` | `baseline`（items / archivedSessionIds / pinnedSessionIds）+ 变更 |
| `$events` | 连接时 `{"type":"ready","clientId","host":{"home"}}`，之后 `{"type":"emit",…}`；支持 `$events/result` 回填 |
| `remoteAccess/follow` | `baseline` + 设备面事件 |
| 面板流 | 面板目录与降级数据 |

`session/follow` 的 `assistant-stream` 帧是“当前 attempt 的增量文本”，与最终 `assistant/message`
事件并存：前者用于打字机效果与中途加入，后者是持久化事实。

## 5. 事件

```jsonc
{ "type": "turn/start", "seq": 3, "time": 1760000000000, "data": { "turn": 1 } }
{ "type": "user/message", "seq": 7, "time": 0, "data": { "content": [{ "type": "text", "text": "…" }],
  "source": { "kind": "user", "rpcId": "…" }, "role": "user", "id": "msg-…" }, "surfaceOp": "append" }
{ "type": "assistant/chunk", "seq": 8, "time": 0, "data": { "turn": 1, "step": 1,
  "attemptId": "attempt-…", "revision": 1, "delta": { "type": "text", "text": "…" } } }
{ "type": "tool/call", "seq": 9, "time": 0, "data": { "turn": 1, "step": 1, "callId": "call-…",
  "name": "fs_read", "arguments": "{\"path\":\"a.txt\"}" } }
{ "type": "tool/result", "seq": 10, "time": 0, "surfaceOp": "append",
  "data": { "turn": 1, "step": 1, "message": { "role": "tool", "source": { "kind": "tool", "callId": "…" },
  "toolCallId": "…", "content": [{ "type": "text", "text": "…" }], "isError": false }, "meta": { "durationMs": 1 } } }
{ "type": "assistant/message", "seq": 11, "time": 0, "surfaceOp": "append",
  "data": { "turn": 1, "step": 1, "message": { … }, "usage": { … }, "stream": [] } }
{ "type": "turn/end", "seq": 12, "time": 0, "data": { "turn": 1, "reason": { "kind": "completed" } } }
```

- 字段名是 `time` 而不是 `ts`；`surfaceOp` 只出现在 surface-eligible 的事件上。
- `tool/result.message.source.callId` 与 `assistant/message` 里的
  `{type:"tool-call",id,name,arguments}` 块是官方 UI 的读取路径，不能改名。
- 其它已实现事件：`step/start|end`、`approval/asked|decided`、`compaction/start|summary|end`、
  `agent/inbox/spliced`、`permission/preset`、`sandbox/mode`、`approval/policy`。
- `seq` 在会话内单调递增；Journal 落盘后重启继续递增，不回绕。

## 6. 官方 shell

```text
GET /                    组合后的官方文档（cookie 必需）
GET /assets/*            官方 dist 静态文件
GET /plugins/??a,b       模块 combo（`app.asar` 或 fixture）
GET /plugins/events      HMR SSE（retry + 心跳 + graph 帧）
```

组合文档由 `__DSH_BOOT__`（clientId、模块表、entries、serverUrl 等）、`<base>`、boot 样式与
loader shim 构成。模块表在 `crates/host/assets/client-modules.json`，固化了官方 boot 的模块
id/url/rev 与内嵌面板 bundle。

## 7. 语音

```text
GET /voice-stream/config  → { "available": true, "model": "…", … }
GET /voice-stream/ws      → WebSocket，帧代理到 DashScope Realtime ASR
```

key 由 App 通过 JNI `nativeSetAsrKey` 交给 Host，只放内存；`/voice-stream/*` 不校验 cookie
（与桌面插件一致），因此 Host 不应绑定到非 loopback 地址。

## 8. 分发

```text
GET /dist/manifest.json     版本、sha256、字节数、baseUrl
GET /dist/bundle.tgz        Bearer 配对码；bundle 本体
GET /dist/install.md        安装指南（模板 + 实时 baseUrl）
GET /dist/                    安装页
GET /llms.txt                面向代理的入口说明
```

`bundle.tgz` 由 `packages/mobile-bridge` 打出，桌面端 `dsh plugin install` 直接消费。
`sha256` / 字节数用于下载后校验，避免半截包。

## 9. 设备面

```text
GET  /api/device              本机身份（无 token）
POST /api/pair/claim          { code, … } → 长期 token
GET  /peers/api/devices       已发现/已配对设备
POST /peers/api/scan          强制扫描 10.144.0.0/24:17873
POST /peers/api/pair|unpair   记录/忘记配对
GET  /peers/api/self          被查询设备的身份
POST /peers/api/allow         逐设备控制授权
GET  /peers/api/sessions|history|prompt   设备会话转发
GET  /peers/api/proxy/<id>/   同源反代对方 UI
```

扫描按 48 并发、300 ms 连接超时、结果缓存 30 秒；代理只重写前缀，转发原 `Host` 头，并在
Host 侧维护每设备 cookie jar。

`/api/device` 的 `id` 是桌面端持久随机 UUID（`<dataDir>/identity.json`），**不是**主机名
派生；`name` 只是显示名。因此同 name/同 hostname 的两台桌面是两个设备。`/peers/api/devices`
的每一行是 `id,name,host,port,paired,online`，另外新增（向后兼容的纯增量字段）：

| 字段 | 含义 |
|---|---|
| `addressKey` | `id@host:port`；`id` 或地址冲突时行/面板/配对的兜底键 |
| `identityConflict` | 同一 `id` 在两个不同地址上出现（旧版 id 派生 / 复制了 `identity.json`），或同一地址上出现两个 `id`；为 `true` 时两行都要显示，不能按 id 去重 |
| `addressConflict` | 同一 `host:port` 上有两个 `id` 同时在应答（真的两个进程）→ 两行都保留并显示「地址冲突」 |
| `needsRepair` | 这一行的旧身份无法自动归属（名字与占用该地址的身份不一致）；令牌**保留未删**，需要重新配对 |
| `identityMigration` | 响应顶层：`remapped[{from,to,name,address}]`（旧 `desktop-<name>-<hash>` 配对按名字+地址迁到新 UUID；以及同地址换 id 后把旧令牌迁到在线 id）、`needsRepair[{id,name,reason}]`（映射不了时明确要求重新配对） |

同地址换身份（先有 `80426693-…`、之后持久化修复生成 `bfac0b3b-…`）：一条在线 + 其余同
`host:port` 的 `paired` 且离线行 → 视为同一台机器的旧身份，令牌迁到在线 id、只留在线那行，
并写 `[peers] identity migrated id=old→new addr=…`（`peers.log` + stderr）。迁移落盘到
`files/rhost/peers.json`（手机）与 `data/devices.json`（桌面面板）。同 id 多地址（NAT/多网卡）
仍按 `addressKey=id@host:port` 保留多行。

扫描的额外目标来自 `127.0.0.1:17873`（模拟器 `adb reverse` 回退）、`DSH_PEERS_EXTRA`
与 `<stateDir>/peers-targets.txt`（每行 `host:port`；测试机/转发场景用，纯发现输入）。


## 10. 已知差异与未实现

| 项 | 状态 |
|---|---|
| 官方其余 ~200 个端点 | 返回 `gateway/method-unavailable` |
| 上游代理回退 | 未实现；本地方法覆盖不到时不透传 |
| HMR 文件监听 | 只有本地 SSE 与 graph 帧，无文件系统 watcher |
| `/connect` v2 peer | 只覆盖设备面需要的子集 |
| compaction 摘要 | 规则截断 + 三元组事件，模型写摘要未实现 |
| `thinking` 块 | 入 transcript 的部分未实现 |
| 语音 | 仅 DashScope Realtime ASR；TTS 未接 |
