# 第 3 轮：持久化 / `activeAttempt` 回放 / Agent 语义 / 文件面板

本轮目标：把第 2 轮「重启即丢」的 Host 变成**可持久化**的服务，并补齐三个
官方 UI 真正会用到的面：

1. **持久化**：workspace 注册表、会话索引、settings overlay、会话事件日志落盘
   （`--state-dir`，默认 `%LOCALAPPDATA%/dsh-rust/state` / 容器内 `/data`）；
   重启后侧栏、会话、历史、设置保持一致；原子写；损坏降级为空 + 日志。
2. **snapshot `assistantStream.activeAttempt` 回放**：中途加入 `session/follow`
   能拿到正在流式输出的半截文本，后续 chunk 从 `nextIndex` 继续。
3. **Agent 语义**：system prompt（preset 可配，默认精简版）、`approval/policy`
   与 `approval/asked`/`approval/decided`、上下文预算与超长截断（简单摘要 compaction）。
4. **`workspaceFiles/list|stat|read`**：文件面板可以列出/读取与会话 cwd 相关的目录。

验收结论（本机实测，2026-11-22）：

* `cargo test --offline`：**96 passed / 0 failed**（第 2 轮 78 → +18）；
* 容器内 Host 先 seed 一个会话与一轮对话，然后**重启两次**（3 个 host 生命周期）：
  第 1/2 次重启都恢复 **1 个会话、15 条历史、settings overlay**，seed 的 prompt 仍在；
* 重启后的 Host 上跑 headless Chrome（官方 shell + 真 `app.asar`）：
  **6/6 断言通过**，截图 `artifacts/rust-host-restart.png`；
* 中途加入：seed 一个慢速流式 prompt，**300 ms 后**开 `session/follow`，快照里
  `activeAttempt` 已有 **8 个 chunk / 48 字符**，`revision=9`、`nextIndex=8`，
  之后的 chunk 从 index 8 继续（`artifacts/activeattempt-evidence.txt`）。

---

## 1. 改动清单

| 文件 | 类型 | 内容 |
|---|---|---|
| `crates/kernel/src/assistant.rs` | 新增 | **会话级 assistant stream 状态机**：吸收 durable 事件 → `start`/`chunk`/`end` 帧；`baseline_value()` 生成官方 `{revision, activeAttempt:{attemptId,startedAfterSeq,turn,step,nextIndex,stream}}`（`stream` 用官方 `text-chunks` 压缩记录：`time0/dt/texts`）；`replay(events, keep_trailing)` 用于恢复；3 个单测 |
| `crates/kernel/src/agent.rs` | 新增 | Agent preset（`standard`/`minimal`/`none`）+ system prompt 生成 + `preset_catalog()`；`ApprovalPolicy { never, ask }`、`requires_approval`、`approval_reason`；1 个单测 |
| `crates/kernel/src/event.rs` | 扩展 | `Journal` trait（durable sink）+ `EventLog::from_events`（保留 seq、重启不复用序号、沿用有界裁剪） |
| `crates/kernel/src/session.rs` | 扩展 | `KernelConfig` 增加 `system_prompt`/`approval_policy`/`context_budget_tokens`；`SessionSettings`；`Session` 持有 assistant 状态、`append_lock`（append 与 snapshot 的原子配对）、journal；**`Kernel::restore`**；`messages_from_events` 从 `user/message`/`assistant/message`/`tool/result` 重建模型历史；`follow_opening()`；`compact_if_needed()`（`chars/3+8` 估算、保留最近半预算、不切断 tool-result） |
| `crates/kernel/src/pipeline.rs` | 扩展 | 请求注入 system prompt；每 step 前做 context budget 检查并写 `compaction/start|summary|end`；`tool/call` 后按 `ask` 策略写 `approval/asked` + `approval/decided` |
| `crates/kernel/src/llm.rs` | 扩展 | `ChatMessage::system` |
| `crates/kernel/src/lib.rs` | 扩展 | 导出 `agent`/`assistant`/`Journal`/`RestoreRecord` 等 |
| `crates/host/src/store.rs` | 新增 | **状态目录**：`workspaces.json` / `sessions.json` / `settings.json` / `sessions/<id>-<hash>.jsonl`；原子写（临时文件 + rename，Windows 先删后 rename）；损坏快照→空 + 日志，坏 JSONL 行→跳过计数；`Journal for Store`；`default_state_dir()`；3 个单测 |
| `crates/host/src/state.rs` | 扩展 | `HostState::restore`（registry/settings/session index 反序列化 + 会话重新挂回 workspace）；每次 registry/settings 写入都落盘；`record_session(s)`；`relink_sessions` |
| `crates/host/src/streams.rs` | 重写 `session/follow` | 先 subscribe 再 `follow_opening()`（snapshot + assistant 状态原子读）；按 `seq` 跳过快照已覆盖的事件；帧序保持（chunk/settled 先 durable 后帧，`step/end`/`turn/end` 先 abandoned 帧后 durable） |
| `crates/host/src/api.rs` | 扩展 | `session/create` 先解析 workspace 再写索引；`persist_session` 在 create/prompt/rename/turn end 写 `sessions.json`；`agentPresets/list` 用真 preset 目录；新增 `workspaceFiles/list|stat|read` 分派与 `gateway/lookup-not-found` |
| `crates/host/src/files.rs` | 新增 | 官方 wire 形状的只读文件面：`workspaceFileScopeId`→Session cwd；`list` 限定在 cwd 内；`stat`/`read` 接受绝对/相对路径、拒绝末端 symlink；`workspace-file/*` 错误码；2 个单测 |
| `crates/host/src/lib.rs` | 扩展 | `HostContext::with_state`、`start_watchers`（恢复的会话也接上 watcher）；`/__host/stats` 增加 `stateDir` |
| `crates/host/src/main.rs` | 扩展 | `--state-dir`、`--mock-delay-ms`、`--agent-preset`、`--system-prompt`、`--approval-policy never|ask`、`--context-budget-tokens`；启动流程 = 打开 store → journal kernel → 恢复会话 → 恢复 HostState → 起 watcher；打印 `[host] state: … (restored sessions=N…)` |
| `crates/host/tests/protocol.rs` | 扩展 | +3 集成测试：**两次重启**（workspace/session/history/settings/follow 基线/mux 续流）、**300 ms 中途加入**（`activeAttempt` 半截文本 + 索引继续）、**workspaceFiles** list/stat/read + 错误码 |
| `crates/kernel/tests/turn_pipeline.rs` | 扩展 | +5 测试：system prompt（preset/override/none）、approval 审计对、compaction 三元组、restore（崩溃尾巴、seq 续号、历史重建）、`follow_opening` 半截文本 |
| `crates/cli/src/main.rs` | 扩展 | `raw <ns>/<method> --args <json>`（验收脚本写 settings 用） |
| `tools/restart-in-container.sh` | 新增 | 容器内 seed → 重启 #1 → 重启 #2 的断言脚本；状态目录在 bind mount 内可检查 |
| `tools/restart-acceptance.mjs` | 新增 | headless Chrome：重启后侧栏有会话、历史可读、发消息仍流式、截图 |
| `artifacts/` | 新增证据 | `rust-host-restart.png`、`rust-host-restart-stats.json`、`rust-host-restart.log`、`restart-state-*.json`、`restart-session.jsonl`、`cargo-test.log`、`activeattempt-evidence.txt` |

---

## 2. 状态目录与恢复语义

```text
<state-dir>/
├─ workspaces.json      {version, items:[{workspaceId,path,title,sessionIds,createdAt,updatedAt}],
│                         archivedSessionIds, pinnedSessionIds}
├─ sessions.json        {version, sessions:[{session_id,cwd,agent_preset,workspace_id,title,
│                                            created_at,updated_at,last_prompt_at,blank,turn}]}
├─ settings.json        {version, namespaces:{ "<ns>": {revision, value} }}
└─ sessions/<sanitized-id>-<sha256-prefix>.jsonl   一行一个 SessionWireEvent
```

* **原子写**：三个快照都写同目录临时文件 → `fsync` → `rename`。Windows 不允许
  rename 覆盖已存在文件，所以失败时先 `remove_file` 再 rename（进程崩溃窗口内最多丢一次
  快照，事件日志不受影响）。
* **损坏降级**：快照 JSON 解析失败 → 打日志、返回空（workspace 会重新 initializeDefault，
  settings/session index 为空）；JSONL 坏行跳过并计数（`skipped event lines`）。
* **事件日志 append-only**：每个事件一行、写完 flush；Session 的 `append_lock` 保证
  同一会话的写入顺序与 `seq` 一致。恢复时按 `seq` 排序去重、交给 `EventLog::from_events`
  保留序号（重启后从最大 seq + 1 继续，不复用）。
* **模型历史重建**：不额外持久化 messages，而是从 `user/message`、`assistant/message`
  （text + tool-call 块）、`tool/result` 反序列化；重启后下一轮请求的上下文与重启前一致。
* **崩溃尾巴**：恢复时 `AssistantStreamState::replay(events, keep_trailing=false)`，
  上半场没等到 `assistant/message` 的 attempt 不会在快照里伪装成 live（其 turn 线程已随
  进程消失）；durable 的 chunk 仍留在历史里。
* **workspace 重新挂回**：`sessions.json` 的 `workspace_id` 与恢复的 registry 对不上
  （旧版本/手工改过）时，启动时把 session 插回该 workspace 并回写，避免侧栏少行。
* **默认目录**：`--state-dir` > `DSH_RUST_STATE_DIR` > `%LOCALAPPDATA%/dsh-rust/state`
  > `/data`（存在时，容器）> `$HOME/.local/share/dsh-rust/state` > `./.dsh-rust-state`。
  目录打不开时 Host 以内存模式继续运行并打印警告（不拒绝启动）。

启动日志示例（容器内第 2 次重启）：

```text
[host] state: /work/.restart-state (restored sessions=1, skipped event lines=0, settings namespaces=1)
```

---

## 3. `assistantStream.activeAttempt` 回放

第 2 轮的 snapshot 只有 `"assistantStream":{"revision":0}`：中途打开一个正在生成的会话，
已经产出的 chunk 只以 durable 事件存在，官方 chat 模块不会把它们当“正在生成”的文本。
本轮把 assistant 状态放到 **Session 内**（`AssistantStreamState`），snapshot 与 live 帧
由同一个状态机产生：

```jsonc
"assistantStream": {
  "revision": 9,
  "activeAttempt": {
    "attemptId": "attempt-…",
    "startedAfterSeq": 7,
    "turn": 1, "step": 1,
    "nextIndex": 8,
    "stream": [{ "type": "text-chunks", "time0": 1795…, "index": 0,
                 "dt": [2,1,3,…], "texts": ["MIDJO","IN-012",…] }]
  }
}
```

关键点：

* **原子配对**：`Session::follow_opening()` 在 `append_lock` 内同时取 snapshot 与
  assistant 状态，避免“快照的 cursor 已含某 chunk、baseline 还没有”的撕裂。
* **先订阅再快照**：follow 先 `subscribe()`，再 `follow_opening()`；两者之间到达的事件
  已在快照 cursor 内，按 `event.seq <= cursor` 跳过，所以不会重复发帧，也不会漏。
* **revision 连续**：一个会话的 revision 单调递增（start/chunk/end 各 +1）。新 follower
  的下一帧 = snapshot.revision + 1；已 active 的 attempt **不会重发 start**，chunk 的
  `index` 从 `activeAttempt.nextIndex` 继续（官方 client 的 `acceptFrame` 硬约束）。
* **settled 在 durable 之后**：`assistant/message` 事件帧先发，`end{settled,seq}` 后发；
  `step/end`/`turn/end` 的 `abandoned` 帧在 durable 事件之前发（与第 2 轮一致）。
* **重启后的半截 attempt**：不会回放为 live；snapshot 只保留 revision，客户端从下一条
  新 turn 的 start 重新开始。

实测（`artifacts/activeattempt-evidence.txt`，host 集成测试）：

```text
MIDJOIN activeAttempt: {"revision":9,"attemptId":"attempt-dd2125f3-…","nextIndex":8,
  "chunks":8,"textChars":48,
  "prefix":"MIDJOIN-0123456789abcdef0123456789abcdef01234567"}
```

即 prompt 后 300 ms 打开 follow，snapshot 已带 48 字符半截文本；后续只收到 index 8 起的
chunk，end 的 `index` 等于总 chunk 数。

---

## 4. Agent 语义

### 4.1 system prompt / preset

| preset | prompt |
|---|---|
| `standard`（默认） | 说明 DSH 是 coding agent、用 `fs_read`/`fs_write`/`shell`、先读后写、验证、失败时不要重复同一调用、用用户语言回答，并附加 `Workspace root: <cwd>` |
| `minimal` | 一句精简版 |
| `none` | 不注入 system message |

* 选择顺序：`--system-prompt` > `--agent-preset`（`standard|minimal|none`）> 默认 `standard`。
* prompt **只在该次请求中注入**（`[system] + 重建的 messages`），不写入事件、不进入
  `sessions.json`，因此重启不会重复注入。
* `agentPresets/list` 现在返回真实的三个 preset（`order`/`isDefault`）。

### 4.2 approval

* 会话创建时写 `approval/policy {policy:"never"|"ask"}`（可配置，默认 `never`）。
* `--approval-policy ask` 时，每个敏感工具（`fs_write`/`shell` 及别名）在 `tool/call`
  之后写：

```jsonc
{"type":"approval/asked","data":{"id":"approval-…","toolName":"fs_write","callId":"call-…","reason":"write access to the workspace"}}
{"type":"approval/decided","data":{"id":"approval-…","outcome":"allowed-once"}}
```

* 两者同 `id` 成对、都只进日志（无 `surfaceOp`），顺序为
  `tool/call → approval/asked → approval/decided → tool/result`。
* **偏差**：官方在 `ask` 且没有 answerer 时 fail-closed 为 `unavailable`；本 Host 没有
  人工审批通道，内置一个本地 auto-answerer，对**这一次**调用返回 `allowed-once`（审计
  事件完整保留）。真交互审批（UI 弹窗回传）属于下一轮。

### 4.3 context budget / compaction

* `KernelConfig.context_budget_tokens`（默认 **24 000**，`0` 关闭）；每 step 请求前用
  `chars/3 + 8/条` 估算。
* 超预算时保留最近约一半预算的消息；**不把保留窗口起点切在 `tool` 消息上**（否则会
  出现只有 tool result、没有对应 assistant tool-call 的非法历史）。
* 被丢掉的消息压成一条 `system` 摘要（角色计数 + 首/末 user 消息的前 160 字符），并写
  官方 `compaction/*` 审计三元组：

```jsonc
{"type":"compaction/start","data":{"compactionId":"compaction-…","turn":2}}
{"type":"compaction/summary","data":{"compactionId":"compaction-…","turn":2,
  "summary":[{"type":"text","text":"[compaction] Earlier conversation summarised: …"}],
  "rawOutput":[…],"shadowedRange":{"start":0,"end":…},"shadowedSeqs":[],
  "shadowedTokenCount":…,"provider":"kernel","model":"truncate-summary"}}
{"type":"compaction/end","data":{"compactionId":"compaction-…","turn":2}}
```

* 这是**抽取式**摘要，不是模型写的；也没有官方用来可视化 checkpoint 的
  `user/message` 替换表面事件（下一轮补）。

---

## 5. `workspaceFiles/*`

官方文件面板（`dsh-client-ui-sidebar-files` + `dsh-api-workspace-files`）按下列 wire 形状调用：

| 方法 | 入参（`payload.args.request`） | 返回 |
|---|---|---|
| `workspaceFiles/list` | `{workspaceFileScopeId, path}` | `{path, entries:[{name,type:'file'|'directory'|'other',size?}], truncated}` |
| `workspaceFiles/stat` | `{workspaceFileScopeId, path}` | `{absolutePath, version, bytes}` |
| `workspaceFiles/read` | `{workspaceFileScopeId, path, range:{offset?,limit?}}` | stat + `{offset, text, lines, eof}` |

* `workspaceFileScopeId` 是 Session id；根 = Session 的 `cwd`（canonicalize）。
* `list` 只允许 cwd 内的目录（`..` 逃逸 → `workspace-file/outside-workspace`），
  条目按 name 排序、上限 2 000；`path` 返回相对 cwd 的 `/` 路径（根为 `""`）。
* `stat`/`read` 接受绝对路径或相对 cwd 的路径（与官方一致，允许 workspace 外，
  因为本 host 是 `danger-full-access`）；拒绝末端 symlink；`read` 拒绝 NUL/非 UTF-8，
  文本上限 4 MiB、页行数默认 400/最大 2 000。
* 失败码对齐官方：`workspace-file/not-found`、`not-regular-file`（带 `kind`）、
  `not-directory`、`outside-workspace`、`not-text`、`too-large`；无法解析 scope 时
  `gateway/lookup-not-found`。`readBytes`/`search`/`changes` 仍返回
  `gateway/method-unavailable`（下一轮）。

---

## 6. 验收

### 6.1 测试

```text
crates/host    lib                  36 passed
crates/host    tests/protocol        18 passed
crates/kernel  lib                   16 passed
crates/kernel  tests/anthropic_sse    5 passed
crates/kernel  tests/llm_sse          6 passed
crates/kernel  tests/turn_pipeline   15 passed
合计 96 passed / 0 failed
```

新增 18 个用例：

* kernel lib：assistant 3（帧/revision/回放）、agent 1（preset/prompt/approval 枚举）；
* kernel turn_pipeline：system prompt、approval 审计对、compaction、restore、follow_opening；
* host lib：store 3（跨实例、损坏降级、默认目录）、files 2（路径归一、version）、state 1（恢复会话找不到 workspace 时回退到首个 workspace）；
* host protocol：两次重启、300 ms 中途加入、workspaceFiles 三方法 + 错误码。

### 6.2 重启前后对比（容器内，`tools/restart-in-container.sh`）

| 阶段 | host 日志 | 断言 |
|---|---|---|
| 重启前（host A） | `restored sessions=0` | 创建 1 个会话、跑完 1 轮；落盘 `workspaces.json`/`sessions.json`/`settings.json`/`sessions/<id>.jsonl`（2 511 B） |
| 重启 #1（host B） | `restored sessions=1, skipped event lines=0, settings namespaces=1` | `sessions list` 仍有该会话；`events --max 500` 得到 15 条记录、含 `user/message`/`turn/end`、seed prompt 仍在；`settings/describe` 仍有 overlay |
| 重启 #2（host C） | 同上 | 同上（说明**连续两次**重启都稳定），随后保持运行给 Chrome |

容器日志：`artifacts/rust-host-restart.log`；落盘快照：`artifacts/restart-state-*.json`、
`artifacts/restart-session.jsonl`。

### 6.3 重启后的官方 UI（headless Chrome，mock 模型）

```text
[restart-ui] restored session session-72cfacf3-… cwd=/work/.restart-work title=null
[restart-ui] restored records=15, historyBytes=18
[restart-ui] PASS official shell boots on the restarted Host
[restart-ui] PASS the first-run notice acknowledges through the restored settings
[restart-ui] PASS the restored Session is in the sidebar
[restart-ui] PASS opening it shows the restored history
[restart-ui] PASS a new prompt still streams after the restart
[restart-ui] PASS no fatal console error and no failed request
[restart-ui] assertions: 6 passed, 0 failed
[restart-ui] growth steps: 5, intermediate: 4, final length=245
```

截图 `artifacts/rust-host-restart.png`：侧栏 `.restart-work` 下是恢复的会话；对话区上方是
重启前的 `BEFORE-RESTART-7C1` 历史，下方是重启后新 prompt 的流式回复；模型 chip、
「完全权限」、usage 都在。断言与 `/__host/stats`：`artifacts/rust-host-restart-stats.json`
（恢复的 `workspaces=1`、`stateDir=/work/.restart-state`、`assistantStreamFrames` 从 0 增长到 8、
`apiErrors={}`；`sessions=2` 是因为官方 shell 启动时自己创建了一个空白草稿会话，带历史的是恢复会话）。

> 本轮 Windows 会话没有 `DEEPSEEK_API_KEY`，所以 UI 验收用确定性 mock +
> `--mock-delay-ms 30`；真模型路径第 2 轮已验收（`docs/round2-web-ui.md`），本轮改动
> 不碰模型客户端协议。

---

## 7. 与官方实现的偏差（本轮新增）

1. **approval 本地 auto-answerer**：`ask` 策略下没有人工通道，本地直接
   `allowed-once`，而不是官方的 `unavailable`（fail-closed）。审计对完整。
2. **compaction 是抽取式**，`shadowedSeqs` 为空、`shadowedRange.end` 取当前 cursor；
   没有模型的 summarize 调用，也没有替换表面事件，所以官方 UI 不会渲染 compaction
   checkpoint（事件本身可读）。
3. **workspaceFiles 只有 3/6 方法**；`stat`/`read` 允许 workspace 外路径（官方在
   `danger-full-access` 下同样允许，但本实现的“拒绝末端 symlink”比官方略严）。
4. **工具运行时根**仍是 host 启动的 `cwd`（历史偏差），不随 `session/create.cwd` 改变；
   `workspaceFiles` 用的是 Session cwd。手机/多工作区前需要统一。
5. **会话索引落盘时机**：create/prompt/rename/`turn/end` 时整表原子写；如果进程在
   `turn/end` 的 watcher 落盘前崩溃，`updated_at`/`turn` 可能滞后一轮（事件日志不丢）。

---

## 8. 下一轮建议

1. **审批真通道**：把 `approval/asked` 暴露给 `session/state.pendingInput` + 一个
   `session/answerApproval`（或对齐官方 `userQuestions/answer`），在 UI 里批准/拒绝，
   没有回答者时 fail-closed；补 `approval/decided` 的 rejected/unavailable 用例。
2. **compaction 对齐**：模型写摘要 + 官方 `compaction/summary` 全字段 + 紧随的
   `user/message` 替换表面事件 + `compaction/prune`；再上 token meter 与
   `contextPressure` 投影。
3. **文件面补齐**：`workspaceFiles/readBytes|search|changes`、`fileUploads/upload`、
   `resources` 提供者；文件面板的搜索/预览/变更刷新。
4. **持久化增强**：崩溃尾巴修复（恢复时补 `turn/end {cancelled}` 或标记
   interrupted）、按会话分目录的 workspace root、会话 fork/迁移、日志轮转与压缩。
5. **HMR**：`/plugins/events` 的 `rebuilt`/`graph` 广播与模块表失效。
6. **v2 API**：`/connect` + v2 cookie/peer，给移动端/CLI 的建连路径。
7. **形状回归**：把本轮 mux 帧（activeAttempt/compaction/approval）固化进
   `compare-shapes.mjs` 的 fixture。

### 8.1 「装进手机」前置清单

| 类别 | 前置项 | 说明 |
|---|---|---|
| 目标架构 | `aarch64-linux-android` 构建 + `rust-android-builder` 镜像 | kernel/host 交叉编译已 `cargo check` 通过；需要 JNI/`cdylib` 包装或独立可执行文件（Termux）两条路线二选一 |
| 宿主形态 | Host 跑在 App 内（JNI/子进程）还是 Termux 独立进程 | 决定生命周期、端口、文件权限；App 私有目录不可被 WebView 之外访问 |
| 状态目录 | `--state-dir` 指向 App files/cache 目录 | Android 没有 `%LOCALAPPDATA%`/`/data` 可写假设；恢复逻辑已与路径无关 |
| 网络/配对 | `/connect` v2、设备 token/QR、Cookie/SameSite 在 WebView 的语义 | 官方手机端走 v2 peer；沿用 `?token=` 303 只适合本机 WebView 调试 |
| 传输安全 | 本机回环 或 TLS/局域网鉴权 | 手机 WebView 与 Host 同进程时可用 loopback；跨设备必须配对 + 认证 |
| 生命周期 | 前台服务/唤醒锁、WS 重连退避、网络切换重订阅 | 现有 mux 是长连接，Android 后台会杀进程；需要 reconnect + journal |
| 凭据 | 只从 Android Keystore/环境注入，不落仓库 | 现有代码已无字面量；App 端要接 Keystore 而不是 shell env |
| UI 适配 | 手机视口截图 + 触控 composer/侧栏 | 官方 Web shell 的响应式需实测；`rust-host-restart.png` 是 1440×900 桌面基线 |
| 打包 | Gradle + APK 签名 + `android-image/` 上下文 | 本机 SDK 在 Windows，容器内用 `rust-android-builder` + NDK；产物放 `apk-share/` |
| 验收 | 模拟器/真机安装 → 起 Host → WebView 打开 → 发消息流式 → 杀进程重开仍见会话 | 复用 `tools/restart-acceptance.mjs` 的断言，改成 WebView/设备驱动 |
