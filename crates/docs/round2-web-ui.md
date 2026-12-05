# 第 2 轮：官方 DSH Web UI 直连 Rust Host

> 第 3 轮已完成持久化、`activeAttempt` 回放、approval/compaction 与 `workspaceFiles/list|stat|read`，
> 见 `docs/round3-persistence.md`；本文保留第 2 轮的实现与验收记录。

本轮目标：**让官方 DSH Web UI（`app.asar` 里的 `@deepseek-ai/dsh-web-frontend` + 82 个客户端模块）
直接连上 `dsh-rust-host` 并正常工作**——首屏、侧栏、composer、真模型流式回复全部由 Rust Host 提供，
不经过任何 JS Host / 上游 Agent Host。

验收结论（本机实测，2026-11-22）：`cargo test` **78 passed / 0 failed**；
headless Chrome 打开 `http://127.0.0.1:47830/?token=uitoken`，**6/6 断言通过**，
真模型（DeepSeek Flash，Anthropic Messages 协议）的回复以 `assistant-stream` 帧流式写入 DOM。

截图：`artifacts/rust-host-ui.png`（首屏）、`artifacts/rust-host-conversation.png`（真模型两轮对话），
断言与统计：`artifacts/rust-host-ui-stats.json`，Host 日志：`artifacts/rust-host.log`。

---

## 1. 改动清单

| 文件 | 类型 | 内容 |
|---|---|---|
| `crates/host/src/asar.rs` | 新增 | 只读 `app.asar` 读卡器（pickle 头 → 文件树 → 直读字节）+ `DistSource`（asar 子树 / 内存）+ 官方安装探测（`DSH_ASAR`、`LOCALAPPDATA`、`ProgramFiles`）；3 个单测 |
| `crates/host/src/modules.rs` | 新增 | 客户端模块表（`assets/client-modules.json`，官方 boot 输出，82 模块）+ `/plugins/??<spec>` combo 解析与拼装 + 官方 shell 文档合成（`<base>`、boot 背景、`__DSH_*` 配置、模块 loader shim、preload、bootstrap script、`__DSH_BOOT__`、`<body>` 脚本）+ 模块资源（`/plugins/<id>/assets/…`）+ 插件面板数据；5 个单测 |
| `crates/host/src/hmr.rs` | 新增 | `GET /plugins/events`：SSE 握手、`retry: 2000`、15s 注释心跳、广播通道；1 个单测 |
| `crates/host/src/state.rs` | 新增 | Workspace 注册表（baseline/upsert/remove/order/archived/pinned）+ `session/control`、`$events` 订阅通道 + `settings/*` 本地覆盖层（`set`/`unset` 路径编辑、深合并、revision）；4 个单测 |
| `crates/host/src/streams.rs` | 新增 | mux 各端点的帧生产者：`workspace/follow`、`session/control`、`session/follow`（**`assistant/chunk` → 官方 `assistant-stream` start/chunk/end**）、`$events`（ready + `api-session/added`）、`account/watch`、`terminal/watch`、`job/list`、`remoteAccess/follow` |
| `crates/host/src/mux.rs` | 重写 | 多路复用中继：每流独立生产者 + 统一发送队列、`open/item/end/cancel` 分发、错误帧、`assistant-stream` 计数；保留 RFC6455 解析与 3 个单测 |
| `crates/host/src/api.rs` | 扩展 | 方法表：会话 9 个 + `workspace/*` 10 个 + 6 个 boot 枚举 + `settings/*` 4 个 + 面板 7 个 + 插件 3 个 + `$events/result`；其余 `gateway/method-unavailable`；每调用计数/日志；3 个单测 |
| `crates/host/src/server.rs` | 扩展 | 路由：组合后的 shell 文档、`dist/` 静态资源、`/plugins/??` combo、`/plugins/<id>/assets`、`/plugins/events` SSE、`/open-in-app/apps`、`/__host/{health,modules,stats}`、API、mux |
| `crates/host/src/lib.rs` | 扩展 | `HostContext`（kernel + state + modules + hmr + 统计） |
| `crates/host/src/http.rs` | 调整 | `Request::raw_query` 保留未解码 search（combo 的 `??…&rev=…` 不能被 query map 规范化掉） |
| `crates/host/src/crypto.rs` | 调整 | 标准 base64 解码（内嵌模块 bundle） |
| `crates/host/assets/client-modules.json` | 新增 | 官方 boot 模块表（82 entries / 3 batches / 8 configs / 4 个 profile 插件 bundle），来自官方 Host 自身 boot 输出 |
| `crates/kernel/src/pipeline.rs` | 修复 | `tool/result` 带 `surfaceOp:"append"`；tool message 增加 `source:{kind:'tool',callId}`；assistant tool-call 块补 `id` |
| `crates/kernel/src/session.rs` | 新增 | `Session::rename`（`session/rename` → `{title,seq}`） |
| `crates/kernel/tests/turn_pipeline.rs` | 扩展 | 断言 UI 读取的字段（`message.source.callId`、tool-call 块的 `id`） |
| `crates/host/tests/protocol.rs` | 扩展 | +9 个测试：shell 文档/静态资源/combo、无安装时占位页、SSE、`session/control` baseline+projection、workspace baseline+upsert、`$events` ready+emit、未实现方法、`session/wait`；mux 测试扩展到 `assistant-stream` 帧（revision 连续、end 的 settled seq） |
| `crates/host/src/main.rs` | 调整 | 构造 `HostContext`、打印模块/工作区诊断 |
| `tools/ui-acceptance.mjs` | 新增 | headless Chrome（CDP）验收：首屏、notice 确认、composer、侧栏会话、真模型流式回复、console/网络断言 |
| `tools/ui-in-container.sh` | 新增 | 容器内启动 Host（`--bind 0.0.0.0`，`DSH_ASAR` 指向只读挂载的官方安装） |

---

## 2. 实现要点

### 2.1 自建 `__DSH_BOOT__`（不依赖先同步真 Host）

组合顺序与官方 Host 完全一致（`packages/protocol-cli/src/host/modules.mjs` 逐字节对齐的那套注入）：

```
<base href="./">
<style>{BOOT_STYLE}</style>                      ← 首屏主题背景，避免白闪
<script>globalThis["__DSH_CONTACT_CONFIG__"] = …</script>
<script>globalThis["__DSH_ACCOUNT_NOTIFICATIONS_CONFIG__"] = …</script>
<script>{MODULE_LOADER_SHIM}</script>             ← __ModuleLoader__ 队列 shim
<link rel="preload" as="script" href="plugins/??…">   ← application batch ×2
<script src="plugins/??@deepseek-ai/dsh-client-modules/client.js&rev=…"></script>  ← bootstrap batch
<script>globalThis["__DSH_BOOT__"] = {rev,release,entries,batches}</script>
<script>… __DSH_SHORTCUTS_CONFIG__ / DOCUMENT_PREVIEW / MODELS_ONBOARDING / REMOTE_ACCESS / CONNECTION_RECOVERY / DEVICES_BOOT</script>
<body> → 主题偏好脚本 + (globalThis.__DSH_BOOT_READY__ ??= Promise.withResolvers()).resolve()
```

- 模块表在 Rust 里**内嵌**（`include_str!("../assets/client-modules.json")`），不是运行时去问真 Host；
- 模块字节**实时从官方 `app.asar` 读**（`<id>/lib/client.js` 或 `client.browser.js`），DSH 升级自动生效；
- 4 个不在安装里的 profile 插件（voice-stream / session-link / phone-bridge / devices）从表里的 base64 提供；
- 每个 bundle 的 sourceMappingURL 按官方 combo composer 的形状重写（`??<id>/client.js.map&rev=…`）。
- `GET /plugins/??<id>/client.js&rev=…,<id2>/client.js…` 一次响应拼接多个模块；`/plugins/<id>/assets/<file>`
  单独服务模块自带资源（例如 `dsh-client-ui-chat` 的 `running-whale@2x-….png`）。

实测：82 个模块（78 来自 asar + 4 内嵌），`missing=0`，3 个 batch 全部 200，shell 入口 `assets/index-Ciz7DZxv.js`
（1.09 MB）与 vendor/css 全部来自 asar。

### 2.2 mux 流

| 端点 | 首帧 | 之后 |
|---|---|---|
| `session/follow` | 本地 `snapshot`（kernel 快照：header/projections/records/`assistantStream.revision=0`） | 每条日志一条 `{type:'event',event}`；`assistant/chunk` 另外翻译成官方 `assistant-stream` |
| `session/control` | `{type:'baseline',value:{projections:{sessionId:{kind:'sequenced',asOfSeq,values}}}}` | `{type:'projection',sessionId,seq,changes:[{key:'sessionListMetadata',val}]}` |
| `workspace/follow` | `{type:'baseline',value:{items,archivedSessionIds,pinnedSessionIds}}`（默认 workspace = kernel cwd） | `upsert/remove/order/archived/pinned` |
| `$events` | `{type:'ready',clientId:'events-…',host:{home}}` | `{type:'emit',event:'api-session/added',args:[summary]}`（会话创建、改名、每轮 `turn/end`） |
| `account/watch` / `terminal/watch` / `job/list` / `remoteAccess/follow` | 一条降级整集帧 | 长挂（心跳由 mux 循环维持） |

`assistant-stream` 形状（`@deepseek-ai/dsh-api-session-controller/lib/client.js` 的硬约束）：

```jsonc
{"type":"assistant-stream","frame":{"revision":1,"type":"start","attemptId":"attempt-…","startedAfterSeq":7,"turn":1,"step":1}}
{"type":"assistant-stream","frame":{"revision":2,"type":"chunk","attemptId":"attempt-…","index":0,"time":…,"chunk":{"type":"text-delta","index":0,"text":"OK"}}}
{"type":"assistant-stream","frame":{"revision":3,"type":"end","attemptId":"attempt-…","index":1,"outcome":{"kind":"settled","seq":12,"eventType":"assistant/message"}}}
```

实现约束（都已满足并测试）：

- `revision` 从快照 baseline（0）起每帧 +1，不能跳号；
- settled 的 `end` 必须在**durable `assistant/message` 之后**发送（客户端把它放进 pending 等 end 认领），
  `index` 必须等于已发 chunk 数；
- 被取消的 attempt 在 `step/end`/`turn/end` 之前发 `outcome:{kind:'abandoned'}`；
- kernel 的 `assistant/chunk` **仍作为 durable event 转发**，否则客户端 journal 的 `seq+1` 连续性判断会触发整页 re-fetch；
- 官方 chat 模块只从 `assistant-stream` 渲染“正在生成”的文本，所以这一步是流式可见的关键。

### 2.3 官方 UI 修复的两个报文形状偏差

| 事件 | 旧（第 1 轮） | 现（对齐官方 UI 读取路径） | 后果 |
|---|---|---|---|
| `tool/result` | 无 `surfaceOp` | `surfaceOp:"append"` | 客户端 `surfaceOpOf()` 对 surface-eligible 类型强制要求 marker，否则**整段历史加载失败**（`gateway/internal`） |
| `tool/result.message` | `{role,toolCallId,content,isError}` | 额外 `source:{kind:'tool',callId}` | chat/trajectory/deliverables/schedule 读 `message.source.callId`，缺失即 `TypeError: Cannot read properties of undefined (reading 'callId')` |
| `assistant/message` tool-call 块 | `{type:'tool-call',callId,name,arguments}` | 额外 `id` | `toAssistantBlock` 读 `block.id`（`String(block.id)`），旧形状会渲染成 `arguments` 丢失的 tool-call |

### 2.4 一元 API 覆盖（官方首屏实测调用 = 全部已答）

`session/create|prompt|state|events|page|cancel|wait|rename|list`、`workspace/create|rename|delete|insertBefore|insertSessionBefore|archiveSession|unarchiveSession|pinSession|unpinSession|initializeDefault`、
`settings/describe|mutate|update|replace`、`agentPresets/list`、`credentials/describe`、`web/listProviders`、
`session/modelCatalog`、`permissionPresets/catalog`、`commands/list`、`skills/list`、`llm/listProviders`、
`llm/listConfigurableProviders`、`schedule/catalog`、`dynamicCordisRunner/inventory`、`dynamicCordisRunner/syncInspectManifest`、
`pluginInventory/list`、`pluginManager/listPlugins`、`pluginManager/listBundles`、`$events/result`。
其余方法一律 `gateway/method-unavailable`（不 404、不挂起）。

实测首屏（`/__host/stats.apiCalls`）：`settings/describe 2`、`agentPresets/list 5`、`session/modelCatalog 3`、
`credentials/describe 3`、`session/list 1`、`permissionPresets/catalog 1`、`commands/list 2`、`skills/list 2`、
`settings/mutate 1`、`session/create 1`、`session/prompt 1` …，`apiErrors = {}`（**零** method-unavailable / 参数错误）。

---

## 3. 验收证据

### 3.1 `cargo test --offline`（rust:slim 容器）

```
crates/host    lib                   30 passed
crates/host    tests/protocol         15 passed
crates/kernel  lib                    12 passed
crates/kernel  tests/anthropic_sse     5 passed
crates/kernel  tests/llm_sse           6 passed
crates/kernel  tests/turn_pipeline    10 passed
合计 78 passed; 0 failed
```

新增覆盖：boot 文档注入顺序/内容、combo 解析与拼接、无安装占位页、`/plugins/events` SSE 头、
`session/control` baseline + projection、`workspace/follow` baseline + 新会话 upsert、`$events` ready + `api-session/added`、
`session/wait`、未实现方法码、mux 的 `assistant-stream` 帧（revision 连续、chunk 计数、settled seq、取消路径）。

### 3.2 headless Chrome（官方 UI，真模型）

启动：

```powershell
wslc run -d --name dsh-rust-ui --rm -p 47830:47830 `
  -v "${PWD}\crates:/work" `
  -v "$env:USERPROFILE\AppData\Local\Programs\DeepSeek Harness\resources:/dsh-install:ro" `
  -e DSH_ASAR=/dsh-install/app.asar -e DEEPSEEK_API_KEY -w /work `
  rust:slim sh /work/tools/ui-in-container.sh
node crates\tools\ui-acceptance.mjs --url http://127.0.0.1:47830 --token uitoken
```

```
[rust-ui] PASS official shell boots: title and a workspace row
[rust-ui] PASS the first-run notice acknowledges through the local settings writer
[rust-ui] first screen: {"title":"DeepSeek Harness","url":"http://127.0.0.1:47830/","workspaceRows":1,"sessionRows":2,"model":true}
[rust-ui] PASS the composer is the rich editor and the model chip resolves
[rust-ui] PASS the sidebar expands to the wire-created session row
[rust-ui] streaming samples: [{"at":2,"count":1,"length":119},{"at":56,"count":1,"length":149},…]
[rust-ui] growth steps: 3, intermediate: 2, final length=191
[rust-ui] PASS a composer prompt is answered by the real model, streaming into the DOM
[rust-ui] PASS the console carries no fatal error and no failed request
[rust-ui] assertions: 6 passed, 0 failed
```

`/__host/stats`（同一次运行）：

```json
{"assistantStreamFrames":13,
 "apiErrors":{},
 "apiCalls":{"settings/mutate":1,"session/prompt":2,"session/create":2,"settings/describe":2,
              "session/modelCatalog":3,"credentials/describe":3,"agentPresets/list":5, …},
 "streamOpens":{"session/follow":2,"session/control":1,"workspace/follow":1,"$events":1,
                "account/watch":1,"terminal/watch":1,"job/list":1,"remoteAccess/follow":1},
 "modules":{"available":true,"modules":82,"asar":78,"fixtureBundles":4,"missing":0,
            "dist":"/dsh-install/app.asar!dsh/node_modules/@deepseek-ai/dsh-web-frontend/dist/",
            "release":{"version":"0.2.2-rc.5","commit":"3f85d88"}}}
```

首屏一键确认（`settings/mutate` 的真实入参，Host 日志）：

```
[api] settings/mutate ok args={"ns":"ui-settings-general","ops":[{"op":"set","path":["welcomeNoticeVersion"],"value":"2026-09-28.1"}]}
```

即：官方 UI 的“预览版说明”通过本地 settings 写入层确认成功并消失（不再出现“暂时无法保存确认状态”）。

---

## 4. 偏差表

### 4.1 vs JS 参考实现（`packages/protocol-cli/src/host/`，host-c）

| 方面 | JS host-c | Rust host | 影响 |
|---|---|---|---|
| 模块表来源 | `fixtures/host-c/client-modules.json`（运行时读文件） | 同一张表**内嵌**进二进制 | 部署少一个文件；DSH 升级后表需重新生成（可加 `--modules` 覆盖） |
| 模块字节 | asar 实时读 | asar 实时读（缓存到内存） | 一致 |
| 模块资源 `/plugins/<id>/assets/*` | 未实现（落到上游/502） | 从 asar 读并服务 | 更完整：修掉 `running-whale@2x.png` 的 404 |
| HMR | 文件监听 + `rebuilt`/`graph` 广播 | 只有 SSE 握手/`retry`/心跳 + 广播 API | 编辑模块不会自动热更（本轮范围外） |
| `session/follow` 流式 | 本地 echo，一次性 `assistant/message`，不发 `assistant-stream` | 真 kernel 流式 + 完整 `assistant-stream` start/chunk/end | 比 JS 更接近官方 Host；这是“真模型流式”的关键 |
| `session/control` | 上游 baseline 或本地 `turns.control` | 本地 baseline（kernel summary projections）+ watcher 增量 | 无上游概念 |
| `workspace/follow` | 持久化 registry（`state.json`）+ 上游同步 | 内存 registry，启动时用 kernel cwd 初始化 | **重启后侧栏不保留**（下一轮补持久化） |
| `$events` | 转上游 emit + 本地 `api-session/added` | 只有 `ready` + 本地 `api-session/added` | 官方 UI 首屏/会话通知足够；账号类通知无 |
| 静态资源/未知路径 | 本地无 → 代理上游（SPA/插件缓存） | 本地无 → 404（`/plugins/*` 明确 404） | 无上游模式；JS 的代理回退未实现 |
| `/open-in-app/apps` | 代理上游 | 显式 `{"apps":[]}` | 修掉唯一一个 UI 失败请求 |
| 认证 | v1 cookie + v2 API peer + Host/Origin fence | 仅 v1 `dsh-auth-*` cookie | 浏览器 UI 不受影响；CLI/API peer 未实现 |
| `settings/*` | 磁盘持久化 overlay | 内存 overlay | 重启丢失（下一轮补） |
| 面板/枚举 | 静态 shape + 上游缓存 | 静态 shape（无上游缓存） | 一致 |
| 插件面板 | `host-c/local-client-modules` | `rust-host/local-client-modules`（同一 82 模块） | 命名差异 |

### 4.2 vs 官方 Host（语义以官方 UI 实测为准）

| 方面 | 官方 Host | Rust host | 说明 |
|---|---|---|---|
| `__DSH_BOOT__` | 运行时由插件图生成 | 内嵌表 + 实时 bundle | 表内容与官方 boot 输出同源（82 模块/3 batch） |
| `assistant-stream` | 完整协议（含 snapshot `activeAttempt` 回放） | start/chunk/end 已做；snapshot 只给 `{revision:0}` | 中途加入时，已完成的 chunk 以 durable `assistant/chunk` 事件存在，但不会回放成 live 文本；从下一个 chunk 起恢复 |
| 会话日志 | 不记录 raw chunk | 记录 `assistant/chunk`（durable） | 为保持 `seq+1` 连续，客户端对未知类型容忍；`session/events` 因此多出 chunk 事件 |
| `tool/result` | `surfaceOp:'append'` + `message.source.callId` | 已对齐（并保留 `toolCallId`） | 见 §2.3 |
| `assistant/message` tool-call 块 | `{type:'tool-call',id,name,arguments}` | 已对齐（并保留 `callId`） | 见 §2.3 |
| 模型 | 真 Agent Host（system prompt、preset、审批、compaction、subagent…） | 真 DeepSeek Flash（Anthropic Messages），无 system prompt / preset / 审批 / compaction | 对话可用；长任务、计划、审批、子代理属于下一轮 |
| 会话持久化 | 磁盘（`session/events` 可回溯历史） | 内存 | 重启丢会话 |
| 工作区同步 | 文件系统 watcher + 多 workspace | 单个默认 workspace + `workspace/*` 写入 | 可建/删/改名，不监听磁盘 |
| `account/watch` 等 | 真账号/终端/任务 | 降级整集帧（signed-out / 空） | 与 JS host-c 一致 |

---

## 5. 下一轮建议

1. **持久化**：`workspace` 注册表、会话索引、`settings` overlay、会话事件日志落盘（对齐 JS 的 `state.json`），
   重启后侧栏/设置/历史仍在；`session/events` 支持 `beforeSeq` 跨重启分页。
2. **中途加入的 live 文本**：snapshot 的 `assistantStream` 增加 `activeAttempt{attemptId,startedAfterSeq,turn,step,nextIndex,stream}`，
   用已记录的 chunk 事件回放 `text-chunks`/`chunk` 记录，使“打开正在生成的会话”直接看到半截文本。
3. **HMR 文件监听**：监听 `assets/client-modules.json` 与 asar 落盘模块，广播 `{type:'rebuilt',id,rev}` / `{type:'graph',graph}`。
4. **上游/本地双模**：把 JS host-c 的“代理回退”补上（`workspaceFiles/*`、`fileUploads/*`、`resources/*`、`terminal/*`），
   无上游时仍 404/降级，有上游时直接转发——这样文件面板、图片附件也能用。
5. **更多端点**：`fileUploads/upload`、`workspaceFiles/stat|read|list`、`session/search`、`terminal/*`、`jobs/*`、
   `deliverables/*`、`goal/*`、`schedule/*`、`account/*`，以及 `$events` 的 `waterfall` 语义。
6. **Agent Host 语义**：system prompt + `agentPreset` 注入、审批策略（`approval/asked|decided`）、上下文压缩、子代理，
   让“标准模式”与官方一致（本轮模型在无 system prompt 时容易连续调工具，需要 preset/提示约束）。
7. **v2 API 凭据**：`GET /connect?token=&interactions=` → `version:2` cookie + peer 语义，CLI/远端客户端可用同一 mux。
8. **形状回归**：把 `tools/compare-shapes.mjs` 扩到 mux 帧层（`assistant-stream` 序列、`session/control` 增量），
   并把官方 Host 的真实 trace 固化成 fixture（像 JS 版的 `fixtures/host-c`）。
