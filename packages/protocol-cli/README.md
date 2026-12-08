# dsh-ports

Standalone interface layer + CLI for the **DSH Host** wire protocol, implemented
from `dispatch/PROTOCOL-CONTRACT.md` without any `@deepseek-ai/*` dependency.
Zero npm dependencies, `type: module`, Node 22+ (`fetch`, global `WebSocket`).

Milestone 1 (previous round) closed the minimal loop against a live local Host:
exchange a launch token for a cookie, list sessions, read history, send a
prompt, follow one session's stream. Milestone 2 implements the contract's §8
steps 6–11 at the *interface* layer: session creation, the `session/control`
watch stream, a resumable `follow`, the §8 step-10 unary set (`session/state`,
`session/cancel`, `session/wait`, `session/modelCatalog`) and
`remoteAccess/follow`. Milestone 3 (this round) is about **breadth**: all 224
Remote endpoints are reachable through `raw`, several streams share **one**
`/api/remote.mux` socket (`follow a b c` / `--sessions a,b,c`), the `$events`
consumer answers waterfalls through `$events/result`, the `observe*` streams are
first-class (`state watch`, `projections watch`, `events observe`) and the
workspace registry gained a read surface (`workspaces`, `workspaces watch`). No
UI work, no phone involvement, no official package.

**Phase A (this round's second deliverable)** adds a *minimal compatible Host*:
the **official** Web shell loads from `bin/dsh-host.mjs` and is proxied to the
real Host through `src/client.mjs`. That proves the protocol understanding from
the earlier milestones is real - the UI cannot tell it is not an official Host.
See [Phase A: minimal compatible Host](#phase-a-minimal-compatible-host-阶段-a).

**Phase B (this round's third deliverable)** turns the hot path from
"forward the upstream answer" into a **local implementation**: the six boot
enumerations, the Workspace registry, the Session index, the shell/plugin assets
and the mux stream framing live in `src/host/state.mjs` +
`src/host/native.mjs` + `src/host/local-streams.mjs`, persisted under
`~/.dsh-ports/host-b/`. With the upstream port closed the official shell still
boots with its sidebar, workspace tree, session rows and composer. See
[Phase B: native hot path](#phase-b-native-hot-path-阶段-b).

**Phase C (this round)** makes the Host *complete enough to be indistinguishable
offline*: the shell document and `__DSH_BOOT__` are **composed locally** from a
client-module registry fixture (no "sync once" prerequisite), `/plugins/events`
is a real local HMR SSE channel, a **local turn pipeline** gives Sessions real
`seq`/`cursor` and an echo reply (`session/create` → `session/prompt` →
`session/follow` works with **no upstream at all**), the `workspace/*` writes and
the degraded panels are implemented, and the protocol gaps from A/B are closed
(official authority-bound v1 cookie, v2 `/connect` + PeerId, Host/Origin trust
fence, mux heartbeat + `permessage-deflate`, static `Range` + gzip). See
[Phase C: complete compatible Host](#phase-c-complete-compatible-host-阶段-c).

## Phase C: complete compatible Host (阶段 C)

Phase C has exactly one acceptance sentence: **with the upstream port closed, the
official UI must be zero-perception usable** - first screen, sidebar, panels,
and a real conversation. Phase A/B proved the wire; Phase C removes the last
upstream dependencies from the product path and fills the protocol holes.

```text
headless Chrome / official shell
  │ GET /                       ──> composeIndex(): official dist/index.html
  │                                  + __DSH_BOOT__ from fixtures/host-c/client-modules.json
  │                                  + boot style/configs/loader shim/preload/bootstrap
  │ GET /plugins/??<specs>      ──> ModuleRegistry: app.asar <id>/lib/client.js
  │                                  (fixture bundles for the four profile plugins)
  │ GET /plugins/events (SSE)   ──> local HMR hub: rebuilt / graph frames
  │ POST /api/<ns>/<method>     ──> native.mjs: enumerations, panels, workspace writes,
  │                                  settings overlay, local turn pipeline
  │                                  └─ upstream only when reachable AND not locally owned
  │ GET /api/remote.mux         ──> local-streams.mjs (heartbeat + permessage-deflate)
  │ GET /assets/*               ──> dist bytes: ETag/304, HEAD, Range, gzip
```

### Run

```console
$ node bin/dsh-host.mjs --state-dir ~/.dsh-ports/host-c
[host] listening 127.0.0.1:17901
[host] modules {"available":true,"modules":82,"batches":3,"asar":78,"fixtureBundles":4,"missing":0,"release":{"version":"0.2.2-rc.5","commit":"3f85d88"}}
[host] open http://127.0.0.1:17901/?token=<token>

$ node test/host-c-smoke.mjs   # 32 checks: the five Phase-C blocks, offline only
$ node test/host-c-ui.mjs      # 8 checks: official first screen + panels + local conversation
$ node test/probe-host-c.mjs   # shape probe: re-capture the live Host's panel/session shapes
```

New flags: `--fixture <client-modules.json>`, `--trusted-host <host[:port]>`
(repeatable), `--no-heartbeat`, `--no-deflate`. New environment variables are
listed under [Environment](#environment).

### 1. Self-built `__DSH_BOOT__` + local HMR

The shell document is **composed here**, from two local inputs:

1. `fixtures/host-c/client-modules.json` - the official Host's own module table
   (`rev`, `release`, `entries[]`, `batches[]`) plus the bundles of the four
   profile plugins that are not part of the official install (`dsh-plugin-devices`,
   `-voice-stream`, `-phone-bridge`, `-session-link`, ~139 KB inline). It is
   produced by `tools/capture-client-modules.mjs` (offline from a warm state
   directory, or `--live` against a running Host) and checked in.
2. The official `app.asar` - for the other 78 modules the registry reads
   `<id>/lib/client.js` (or `lib/client.browser.js`) **live out of the install**,
   so a DSH upgrade updates the bundles automatically.

`composeIndex()` injects, in the official order: `<base href="./">`, the boot
background `<style>`, `__DSH_CONTACT_CONFIG__`, `__DSH_ACCOUNT_NOTIFICATIONS_CONFIG__`,
the module-loader queue shim, one `<link rel=preload as=script>` per application
batch, the bootstrap `<script src>` (`dsh-client-modules`), the
`globalThis["__DSH_BOOT__"]` object, the trailing `__DSH_*` configs, and the
`<body>` scripts (theme preference + `__DSH_BOOT_READY__`).

Every `/plugins/??<id>/client.js[,<id>/client.js…][&rev=…]` URL is answered from
that registry. The composed artifacts are **byte-identical to the live Host's**
(document and all 82 bundles):

```console
$ node tools/compare-bundle-parity.mjs
[parity] index: live=43411 composed=43411 equal=true
[parity] modules: 82/82 byte-identical
```

That is the concrete meaning of "the UI cannot tell": the document it receives
and every client-module response it loads are the bytes the real Host would send.

`GET /plugins/events` is a local SSE channel (`text/event-stream`): it sends
`retry:`, keeps the stream open with comment heartbeats, and broadcasts the
frames the official `dsh-client-hmr` client parses - `{type:'rebuilt',id,rev}` and
`{type:'graph',graph}`. The rebuild driver is the non-official
`POST /__host/hmr/rebuild {"id": "…"}` (re-reads the bundle, bumps the rev,
broadcasts; `POST /__host/hmr/graph` reloads the module table). `GET /__host/modules`
exposes the registry snapshot for inspection.

### 2. Local `$events` + minimal turn pipeline

A Session created while the upstream is unreachable is **owned locally** and
never forwarded afterwards (the real Host never saw it). Its event log is
persisted in `state.json`:

| Call | Local answer |
|---|---|
| `session/create {request:{cwd?,workspaceId?,sessionId?,agentPreset?}}` | `{sessionId,agentPreset}`; opens the log with `permission/preset`, `sandbox/mode`, `approval/policy` (cursor 2) |
| `session/prompt {request:{requestId,sessionId,mode,content}}` | `{accepted:true}`; runs `agent/inbox/spliced` → `turn/start` → `inbox/spliced` → `step/start` → `user/message` → (180 ms) → `assistant/message` → `step/end` → `turn/end`; the reply is `【本地回显】<prompt>` |
| `session/events` / `session/page` | `{cursor, records:[{type:'event',event}], hasMore}`; `beforeSeq`/`maxMessages` page backwards |
| `session/state` | `{cursor,active:true,running,queue:[],pendingInput:[]}` |
| `session/wait` | `{reason:'idle',state,output:{records,truncated}}` as soon as the turn is done |
| `session/cancel` | `{accepted:true}`; a running turn ends with `turn/end{reason:{kind:'cancelled'}}` |
| `session/rename` | `{title,seq}`, updates the index row's `projections.title` |
| `session/follow` (mux) | `snapshot {header,projections,cursor,records,hasMore,assistantStream:{revision:0}}`, then one `event` frame per appended event; stays open |
| `session/control` (mux) | local `baseline {projections}` + `projection {sessionId,seq,changes}` frames |
| `$events` (mux) | local `ready` then `{type:'emit',event:'api-session/added',args:[SessionSummary]}` on create/update; a dead upstream does not close the channel |
| `$events/result` | accepted as a no-op when no upstream is reachable |

The wire events are the real ones: `surfaceOp:'append'` on `user/message` and
`assistant/message`, monotonic `seq`, epoch-ms `time`, and the snapshot carries the
full projection map the official `session/follow` client validates (including the
`assistantStream` opening baseline it requires when it opted in). An
index-only Session (created on the real Host, browsed offline) opens with an empty
local log; its first local prompt creates the first local turn - the real history
is **not** invented (deviation #55).

Routing: a conversation that is locally owned is always answered locally; one
that was created while the upstream was reachable is forwarded, exactly like
Phase B. This is what lets `session/create` work offline without breaking the
online parity of Phase A/B.

### 3. `workspace/*` write methods

The registry already emitted the six increment frames in Phase B; Phase C adds the
official write surface on top of it. Result shapes are taken from the live
`dsh-api-workspace-controller` typert descriptors (verified in
`test/probe-host-c.mjs`):

| Method | Arguments (`payload.args`) | Result | Frame emitted |
|---|---|---|---|
| `workspace/create` | `{request:{path,title?}}` | `{workspace,created}` | `upsert` (or none when the path exists) |
| `workspace/rename` | `{request:{workspaceId,title}}` | `{workspace}` | `upsert` |
| `workspace/delete` | `{request:{workspaceId}}` | `{deleted:true}` | `remove` |
| `workspace/insertBefore` | `{request:{workspaceId,beforeWorkspaceId?}}` | `{workspaceIds}` | `order` (complete ordered list) |
| `workspace/insertSessionBefore` | `{request:{workspaceId,sessionId,beforeSessionId?}}` | `{workspace}` | `upsert` |
| `workspace/archiveSession` | `{request:{sessionId,stopActivity?}}` | `{archivedSessionIds}` | `archived` |
| `workspace/unarchiveSession` | `{request:{sessionId}}` | `{archivedSessionIds}` | `archived` |
| `workspace/pinSession` | `{request:{sessionId}}` | `{pinnedSessionIds}` | `pinned` |
| `workspace/unpinSession` | `{request:{sessionId}}` | `{pinnedSessionIds}` | `pinned` |
| `workspace/initializeDefault` | `{}` | `{workspace}` or `undefined` | `upsert` only when it creates one |

Unknown ids answer `workspace/not-found`; a path that is not an existing
directory answers `workspace/invalid-path`. Writes are local by design (a later
explicit sync replaces the registry), so the UI's own context menu drives the same
state the sidebar reads (deviation #47).

### 4. Degraded panels, localized

Every panel endpoint the official shell opened in Phase A was localized with a
valid shape (captured from the live Host), so no panel receives
`gateway/method-unavailable` any more:

| Endpoint | Local answer |
|---|---|
| `commands/list {agentId}` | the real six command descriptors (`compact`, `export`, `feedback`, `goal`, `permission`, `plan`) |
| `skills/list {request:{sessionId}}` | the eight installed skill descriptors (names/descriptions; host paths omitted) |
| `llm/listProviders` | `[{id:'deepseek-official',name:'DeepSeek'},{id:'deepseek-account',name:'DeepSeek Account'}]` |
| `llm/listConfigurableProviders` | both declared routes with their `settingsNs`/`settingsPath` |
| `schedule/catalog` | `[]` |
| `dynamicCordisRunner/inventory` | `[]` |
| `dynamicCordisRunner/syncInspectManifest {providers}` | `null` |
| `account/watch` (stream) | one `snapshot` (`signed-out`, real usage/top-up links, `attempt:null`) then held open |
| `terminal/watch {sessionId}` (stream) | one empty set (`[]`) then held open |
| `job/list {request:{sessionId}}` (stream) | one `{type:'rows',jobs:[]}` then held open |
| `pluginInventory/list` | `{entries:[…82 modules…],agentPresets:[],managementAvailable:true}` |
| `pluginManager/listPlugins` / `listBundles` | the same module rows / one synthetic local bundle wrapping them |
| `settings/describe` + `settings/mutate` / `update` / `replace` | cached upstream document + a local **user-layer overlay** (this is what lets the first-run notice acknowledge itself offline) |

The static catalogues are the machine's real catalogues at capture time, not
invented content; the missing part is semantics (a local Host cannot run a
command, a job, a terminal or a model), which is exactly what a degraded panel is
for (deviation #49).

### 5. Protocol completeness

| Gap from A/B | Phase C |
|---|---|
| cookie name/signature/authority binding (§1) | official `dsh-auth-<b64url(sha256(authority))>`; `v1.<payload>` with `{version:1,authority,issuedAt,expiresAt}` + HMAC-SHA256; 32-byte secret persisted as `auth-secret` in the state dir; `Max-Age`/`Expires`/`HttpOnly`/`SameSite=Strict`; verified against the request `Host` (HTTP `host:port`, HTTPS `origin`) |
| v2 API credential (§1) | `GET /connect?token=` + `interactions=answer` (or `none`) → `302 ./api/remote.mux` + the same cookie name carrying `{version:2,id:'peer-…'}`; `/api/*` and the mux accept v1 **or** v2; a v2 Peer owns one mux socket (second upgrade → `409`) |
| trust fence (§1) | `client-connection/src/api-request-trust.ts` semantics before authentication: Host must be loopback / the bind literal / `--trusted-host`; `Sec-Fetch-Site: cross-site` refused; an attached Origin must be the exact same http(s) authority → `403 forbidden` |
| mux heartbeat (§4) | server Ping every 2 s (`--no-heartbeat`, `DSH_HOST_HEARTBEAT_MS`); no inbound activity for two periods → terminate (1006) |
| `permessage-deflate` (§4) | negotiated as `server_no_context_takeover; client_no_context_takeover`; downstream frames ≥1024 chars deflated with RSV1, inbound compressed messages inflated via raw DEFLATE + the RFC 7692 tail |
| static `Range`/gzip (§2) | `Range: bytes=…` → `206` + `content-range` (single range), invalid → `416`, `HEAD`, `accept-ranges`; gzip for text assets when `Accept-Encoding: gzip`; weak ETag + `If-None-Match` → `304` kept |

The compat `dsh-host-auth` cookie (same value) is still minted because the Phase-A/B
acceptance harness asserts that name; the official cookie is authoritative
(deviation #57).

### Offline matrix (Phase C, upstream port closed, fresh state directory)

| Surface | Offline behaviour |
|---|---|
| `GET /` | composed shell document with the local `__DSH_BOOT__`; no sync needed |
| `GET /plugins/??…`, `/plugins/events` | local registry / local SSE |
| `GET /assets/*` | dist bytes + ETag/304/Range/gzip |
| all six boot enumerations | cached value, else the built-in static default (model catalog included, so the model chip resolves) |
| `session/list` | local index; an empty index answers `{items:[]}` |
| `workspace/follow` + `workspace/*` writes | local registry + increment frames |
| `session/create`, `session/prompt`, `session/state`, `session/events`, `session/wait`, `session/cancel`, `session/rename` | local turn pipeline |
| `session/follow`, `session/control` | local streams (locally-owned log, or an empty snapshot for an index-only Session) |
| `$events`, `remoteAccess/follow`, `account/watch`, `terminal/watch`, `job/list` | local opening frames, held open |
| panels | local catalogues (see above) |
| anything outside the allowlist | `gateway/method-unavailable` |

### Evidence

```console
$ node test/host-c-smoke.mjs     # offline the whole time (upstream 127.0.0.1:1)
[c] PASS v1 cookie is the official authority-bound dsh-auth-<sha256(authority)> value
[c] PASS GET / composes __DSH_BOOT__ locally (no upstream sync)
[c] PASS every boot batch is served by the local client-module registry
[c] PASS a single-module combo answers the byte-exact official registration
[c] PASS /plugins/events is a local SSE HMR channel broadcasting rebuilt/graph
[c] PASS offline session/prompt runs a real local turn and streams it
[c] PASS workspace/create answers the official shape and emits upsert
[c] PASS degraded panels answer valid shapes, never method-unavailable
[c] PASS trust fence rejects a foreign Host, Origin and cross-site request with 403
[c] PASS GET /connect mints a v2 Peer credential and one socket owns it
[c] PASS mux heartbeat pings an idle socket and terminates one that never pongs
[c] PASS permessage-deflate is negotiated and large frames round-trip
[c] PASS static assets support If-None-Match, HEAD, Range and gzip
[c] PASS the local conversation survives a Host restart
[c] 32 passed, 0 failed

$ node test/host-c-ui.mjs        # official shell, no upstream, fresh state dir
[c-ui] first screen: {"title":"DeepSeek Harness","workspaceRows":1,"sessionRows":1,"model":true}
[c-ui] PASS the first-run notice acknowledges through the local settings writer
[c-ui] PASS the sidebar workspace expands to its local session rows
[c-ui] PASS the composer / panel lists local commands AND local skills
[c-ui] PASS the 插件 panel lists the local client-module registry
[c-ui] PASS a panel prompt is answered by the local turn pipeline
[c-ui] local reply observed after 265ms
[c-ui] 8 passed, 0 failed
```

- [`artifacts/host-c.png`](artifacts/host-c.png) - the official first screen with
  **no upstream**: workspace tree, the locally owned Session with its local echo,
  model/permission chrome and the composer.
- [`artifacts/host-c-conversation.png`](artifacts/host-c-conversation.png) - after
  a prompt typed into the panel (user message + `【本地回显】…` reply).
- [`artifacts/host-c-stats.json`](artifacts/host-c-stats.json) - the offline smoke's
  counters: `moduleBundles=4`, `moduleBundleEntries=83`, `moduleBundleBytes=7.95 MB`,
  `hmrConnections=1`, `fenceRejections=4`, `apiPeersMinted=1`, and **zero forwarded
  calls**.
- [`artifacts/host-c-ui-stats.json`](artifacts/host-c-ui-stats.json) - the UI boot's
  counters (every panel/conversation call `local`, `forwarded=0`).
- `artifacts/c-probe/shapes.json` is **not checked in**: `node test/probe-host-c.mjs`
  regenerates it (it contains live Session metadata, so treat it as a local debug
  artifact) and is how the static catalogues are re-captured after an upgrade.

**Test adjustments in Phase B (with reason).** Two Phase-B assertions described the
old boundary and are now calibrated to Phase C (both documented in the test
comments):

1. `host-b-smoke`'s offline check expected `host/upstream-unavailable` for
   `session/create|prompt|state|events|cancel` and for the `session/follow`/
   `session/control` mux streams. Phase C answers those locally, so the check now
   asserts the local turn pipeline (create → prompt → `assistant/message`) and the
   local streams (snapshot + control baseline), and the stats check asserts
   `local` counters instead of `errors`.
2. `host-b-ui` asserted that the offline session streams fail with an explicit
   code; it now asserts they are served locally (`local>=1`, `errors=0`). Because
   Phase C answers plugin bundles from the module registry, `host-b-smoke`'s
   "shell + plugin served offline" check accepts `x-host-module: registry` as the
   offline origin (the Phase-B plugin cache still counts when it answers).

Nothing else in A/B changed: the online paths still forward, and the Phase-A/B
suites stay green.

### Divergences worth knowing (Phase C)

- The local pipeline is **not an Agent Host**: the reply is a deterministic echo,
  there is no model call, no tool execution and no compaction. Contract §8 step 9
  explicitly allows fixed content.
- A locally-owned Session is never forwarded again; an index-only Session opened
  offline becomes locally owned, and its first local prompt starts a *new* local
  log (the real history is not replayed). Online parity for real conversations is
  unchanged.
- `workspace/*` writes are local. `POST /__host/sync` still replaces the registry
  from the upstream, so an explicit sync after local edits is a deliberate reset.
- The boot fixture is generation-time: a DSH upgrade that adds, removes or renames
  plugins needs `npm run fixture:host-c` (or `node tools/capture-client-modules.mjs
  --live`). Bundles of installed packages are read live, so their content does not
  go stale.
- HMR is driven by `POST /__host/hmr/rebuild` (and `hmr/graph`), not by a file
  watcher: the official install's bundles are immutable inside `app.asar`, and a
  real watcher for profile packages belongs to a dev-server mode.
- The degraded panels are static catalogues. They render correctly (that is the
  acceptance), but their actions are inert: a command becomes a chat message, a
  terminal/job/schedule list is empty, and the account is `signed-out`.
- `settings/mutate|update|replace` forward to the real Host when it is reachable
  (so online configuration edits still land there) and apply the local overlay
  offline. The overlay is not uploaded later, and `settings/describe` forces
  `writable/hasDocument = true` so the shell's own chrome can be acknowledged.
- Range support is single-range only; `If-Range` is not implemented, and a ranged
  response is never gzip-compressed.
- The mux relay still has no explicit backpressure budget (Phase A limit): a
  long-lived stream is stopped by closing the socket.

### Suggested Phase D order

1. **Turn it into a real Agent Host**: replace the echo with an actual model
   adapter (the `llm/*` contracts are already stubbed) and a tool runtime; then
   `session/prompt` becomes a real turn even offline (local provider).
2. **Complete the remaining 200 endpoints** the panels of installed plugins call
   (`pluginManager/*` writes, `pluginMarket/*`, `cuaAccess/*`, `speech/*`,
   `schedule/*`, `job/*`, `terminal/*`), with real semantics where cheap
   (schedules and jobs can be local).
3. **Backpressure + flow control on the mux relay**, then multipart/binary exact
   routes (`session/attachment`, `fileUploads/upload`) and the binary attachment
   form of `POST /api/*`.
4. **Hermetic acceptance**: replace the live-upstream parity phase with a
   deterministic fake Host, and commit the fixture state directory so the UI
   screenshot is reproducible on another machine.
5. **Package it**: a single `dsh-host` entry that can be installed as a profile
   bundle, so the official desktop app can point at this Host (instead of the
   reverse proxy).

## Phase A: minimal compatible Host (阶段 A)

`bin/dsh-host.mjs` is an **A-tier proxy Host**: the official shell loads from
it, while every unary call and mux stream is forwarded to the real Host through
our own `src/client.mjs`. It is deliberately not a product - it is the proof
that the wire contract is understood well enough to be re-hosted.

```text
headless Chrome / a browser
  │  GET /, /assets/*, /plugins/*       ──> 127.0.0.1:17901 (this Host)
  │  POST /api/<ns>/<method>            ──> DshClient.request ──> real Host
  │  GET /api/remote.mux (WebSocket)    ──> one MuxSocket      ──> real Host
```

- **Outward** the browser sees a real-ish Host: `GET /` (official index with
  the official `__DSH_BOOT__`), `/?token=` → `303` + `dsh-host-auth` cookie,
  `POST /api/<ns>/<method>` in the contract envelope, `/api/remote.mux` as a
  WebSocket, `/plugins/*` and static assets. `/__host/health` and
  `/__host/stats` are clearly namespaced non-official introspection routes.
- **Inward** `src/client.mjs` is the upstream client. Unary calls use
  `DshClient.request`; each browser mux socket gets **one** upstream
  `MuxSocket`, and each logical `open` becomes one upstream logical stream
  (`src/host/mux-relay.mjs`). Upstream error codes pass through unchanged; this
  process's own failures use the `host/` prefix.
- **Static assets** are read straight out of the official
  `@deepseek-ai/dsh-web-frontend/dist` **inside `app.asar`**
  (`src/host/dist.mjs`, the `distIndex` is
  `<install>/resources/app.asar/dsh/node_modules/@deepseek-ai/dsh-web-frontend/dist/index.html`).
  The assets keep the official weak-ETag / `304` / `cache-control: no-cache`
  semantics. `/plugins/*` cannot be read from that dist (plugin bundles are
  composed by the real Host) and is proxied.

### Run

```console
$ node bin/dsh-host.mjs
[host] listening 127.0.0.1:17901
[host] open http://127.0.0.1:17901/?token=<token>

$ node test/host-a-smoke.mjs     # 13 checks: 401/303/list/mux/method-unavailable/A-tier unary
$ node test/host-a-ui.mjs        # 7 checks: headless official shell + one real prompt
```

The upstream cookie comes from `DSH_HOST_UPSTREAM_COOKIE` / `DSH_COOKIE`, or
from the normal dsh-cli jar (`node bin/dsh-cli.mjs auth`). `--port`, `--host`,
`--upstream`, `--token`, `--dist-dir`, `--asar` and `--quiet` are supported.

### Routes and methods

| Route | Auth | Behaviour |
|---|---|---|
| `GET /?token=<t>` | token | exactly one `token`, equal → `303 Location: ./` + `Set-Cookie: dsh-host-auth=…; HttpOnly; SameSite=Strict` + `cache-control: no-store` |
| `GET /` / `/index.html` | cookie | official shell HTML (the upstream-injected document, including `__DSH_BOOT__`) |
| `POST /api/<ns>/<method>` | cookie | the contract's `{type:'client-request',rpcId,method,payload:{args}}` envelope; the response uses the **client's** `rpcId` |
| `GET /api/remote.mux` + Upgrade | cookie | browser WebSocket; one upstream `MuxSocket` per browser socket |
| `GET /assets/*`, other dist files | public | read from `app.asar`; weak ETag, `If-None-Match` → `304`, `HEAD` supported |
| `GET /plugins/*`, `/open-in-app/*`, … | public | proxied to the upstream Host (streamed, so the HMR SSE channel works) |
| `GET /connect?token=` | token | `302 ./api/remote.mux` + the same cookie (contract §1's route; **not** a v2 Peer credential - see deviations) |
| `GET /__host/health` | public | `{ok,upstream,uptimeMs}` |
| `GET /__host/stats` | cookie | call/stream counters observed by the proxy (deliverable #4) |

**A-tier unary** (`src/host/server.mjs` `A_TIER_UNARY`): `session/list`,
`session/events` (+ deprecated `session/page`), `session/prompt`,
`session/state`, `session/create`, `session/cancel`, `$events/result`.

**A-tier streams** (`A_TIER_STREAMS`): `session/follow`, `session/control`,
`workspace/follow`, `remoteAccess/follow`, `$events`.

**Boot-compat extension** (`BOOT_COMPAT_UNARY`, added after observing the real
shell boot): `settings/describe`, `agentPresets/list`, `permissionPresets/catalog`,
`credentials/describe`, `web/listProviders`. Without these the model,
permission and account chrome stays empty; the workspace grouping itself comes
from `workspace/follow` (an A-tier stream).

Anything else answers `gateway/method-unavailable` **without touching the
upstream Host** - both for unary calls (result envelope) and for streams (mux
`error` frame). Originals from the upstream keep their code
(`session/not-found`, …); proxy-local failures use `host/…`
(`host/upstream-auth`, `host/upstream-unreachable`, `host/upstream-timeout`,
`host/upstream-disconnected`, `host/proxy-failure`, `host/uplink-after-end`,
`host/malformed-frame`).

### Evidence (live Host `127.0.0.1:14856`, 2026-11-22)

```console
$ node test/host-a-smoke.mjs
[smoke] PASS startup prints [host] listening
[smoke] PASS GET / without cookie → 401
[smoke] PASS GET /?token=<right> → 303 + dsh-host-auth cookie
[smoke] PASS local dist asset served from app.asar with ETag/304
[smoke] PASS POST /api/session/list → >=100 sessions, same as the real Host
[smoke] PASS endpoint outside the Phase-A set → gateway/method-unavailable
[smoke] PASS mux accepts cookie, opens session/control and a session/follow stream
[smoke] 13 passed, 0 failed

$ node test/host-a-ui.mjs
[ui] session/list before UI: 187
[ui] PASS token exchange + official shell first screen
[ui] PASS official sidebar shows sessions (same data source as the real UI)
[ui] PASS session/list through the proxy has >=100 sessions (same as real Host)
[ui] PASS pre-created test session is active in the panel
[ui] first screen: {"title":"DeepSeek Harness","url":"http://127.0.0.1:12903/","rows":21,...}
[ui] prompt reply observed after 2030ms (user message first at 0ms); samples=[...]
[ui] PASS panel prompt receives a streamed reply
[ui] PASS proxy stats prove the prompt/follow path was forwarded
[ui] PASS official UI console has no fatal proxy errors
[ui] 7 passed, 0 failed
```

- [`artifacts/host-a.png`](artifacts/host-a.png) - official first screen through
  the proxy (title `DeepSeek Harness`, sidebar with sessions, composer).
- [`artifacts/host-a-prompt.png`](artifacts/host-a-prompt.png) - a prompt typed
  into the panel of a fresh, workspace-assigned session and the streamed reply
  `HOST-A-UI-9F3C` (the same session was created through
  `POST /api/session/create`, never a pre-existing/user session).
- [`artifacts/host-a-stats.json`](artifacts/host-a-stats.json) - the counters
  behind the table below.

**Why the screenshot shows ~21 rows and not 188:** the official sidebar does
not render `session/list` directly. It renders the workspace tree, hides
archived sessions and applies a 5-row watermark per group
(`SESSION_WATERMARK_BASE` in `dsh-client-ui-workspace`); the same real Host
shows the same subset. The `>=100 sessions` acceptance is therefore asserted on
the protocol data (`session/list` = 188, identical to the upstream Host) and
every rendered row id is checked to be a member of that list - not on a DOM row
count that the official UI never produces. See deviation #29.

### What the official UI actually calls (B-tier input)

Measured over one fresh boot + one prompt turn (the `session/list` item sum is
3 calls: setup, boot, post-boot):

| Direction | Member | Calls / items | Kept by Phase A |
|---|---|---|---|
| unary | `agentPresets/list` | 8 | forwarded |
| unary | `session/list` | 3 calls / 563 items | forwarded |
| unary | `credentials/describe` | 3 | forwarded |
| unary | `web/listProviders` | 3 | forwarded |
| unary | `session/create` | 2 | forwarded |
| unary | `settings/describe` | 2 | forwarded |
| unary | `session/modelCatalog` | 2 | forwarded |
| unary | `session/prompt` | 1 | forwarded |
| unary | `permissionPresets/catalog` | 1 | forwarded |
| unary | `dynamicCordisRunner/syncInspectManifest` | 2 | **blocked** |
| unary | `dynamicCordisRunner/inventory` | 2 | **blocked** |
| unary | `llm/listProviders` | 1 | **blocked** |
| unary | `llm/listConfigurableProviders` | 1 | **blocked** |
| unary | `schedule/catalog` | 1 | **blocked** |
| unary | `commands/list` | 1 | **blocked** |
| unary | `skills/list` | 1 | **blocked** |
| stream | `session/control` | 18 items | allowed |
| stream | `session/follow` | 140 items | allowed |
| stream | `$events` | 4 items | allowed |
| stream | `workspace/follow` | 1 baseline | allowed |
| stream | `remoteAccess/follow` | 1 baseline | allowed |
| stream | `account/watch` | - | **blocked** |
| stream | `terminal/watch` | - | **blocked** |
| stream | `job/list` | - | **blocked** |

Never called in this flow: `session/events`, `session/state`, `session/cancel`,
`$events/result`, `session/page`. That is the useful part for Phase B: the
first screen is dominated by **settings/presets/credentials/model-catalog**
unary calls plus **workspace/follow + session/control**, while a conversation
is **session/follow** (snapshot + events + assistant-stream) and a prompt is a
single **session/prompt** call. The stream endpoints the UI opens but Phase A
blocks are all *degradable* (account notifications, terminal panel, jobs, the
Cordis inspector), so they belong after the conversation core.


### Suggested Phase B order

1. **Own the hot path observed above.** Implement natively, in this order:
   `settings/describe`, `agentPresets/list`, `credentials/describe`,
   `web/listProviders`, `session/modelCatalog`, `permissionPresets/catalog`
   (boot chrome); `workspace/follow` baseline; `session/list`;
   `session/follow` (snapshot + `event` + `assistant-stream`),
   `session/control` (baseline + projection), `$events`; then
   `session/create`, `session/prompt`, `session/state`, `session/events`,
   `session/cancel` with a real turn pipeline and event log.
2. **Make the sidebar complete without the upstream `workspace/follow`**: a
   workspace registry + projection cache + event log is what
   `session/control`/`workspace/follow` are projections of.
3. **Add the degradable panels only after the conversation core**: `commands/list`
   + `skills/list` (composer slash/@ menus), `llm/listProviders` +
   `llm/listConfigurableProviders` (model settings), `schedule/catalog`
   (automation page), `dynamicCordisRunner/*` (Cordis inspector),
   `account/watch`, `terminal/watch` + `terminal/*`, `job/list` + `job/*`.
4. **Own `/plugins/*`**: serving combo/`:id/client.js` + `assets` + the HMR SSE
   (`/plugins/events`) requires a real client-module registry, not a proxy.
5. **Protocol completeness**: official v1 cookie format + authority binding,
   v2 `/connect` + `PeerId`, the trust fence, WebSocket heartbeat/compression,
   multipart/binary exact routes (`session/attachment`, file uploads), and
   backpressure/idle policy on the relay.
6. **Testability**: keep `test/host-a-ui.mjs` as the acceptance harness, but
   point the same assertions at a deterministic fake Host/model in CI; the live
   run stays the "real Host parity" evidence.

## Phase B: native hot path (阶段 B)

Phase A answered the hot path by forwarding it. Phase B answers it **here**:
the six boot enumerations, the Workspace registry, the Session index and the
stream framing are this Host's own data, persisted under
`~/.dsh-ports/host-b/` (override with `--state-dir`). The official shell still
loads, renders its sidebar, workspace tree, session rows, model/permission
chrome and composer **with the upstream port closed**; only conversation calls
(`session/create|prompt|state|events|cancel`, `session/follow`, `session/control`)
answer the explicit `host/upstream-unavailable` failure.

```text
browser (official shell)
  │  GET /, /assets/*, /plugins/*    ──> local dist + shell/index.html + shell/plugins/* (offline cache)
  │  POST /api/<ns>/<method>         ──> native.mjs ──> state.mjs (registry | index | enum cache)
  │                                        └─ only when it must: DshClient ──> real Host
  │  GET /api/remote.mux             ──> local-streams.mjs
  │                                        ├─ workspace/follow, $events, remoteAccess/follow: fully local
  │                                        └─ session/follow, session/control: local stream object,
  │                                           upstream events forwarded as content
```

### State directory

| Path | Contents |
|---|---|
| `state.json` | workspace registry (`items`/`archivedSessionIds`/`pinnedSessionIds`), the session index (verbatim upstream rows), the six boot enumerations, the `session/control` + `remoteAccess/follow` baselines, and the local event log |
| `shell/index.html` | the upstream shell document **including** `__DSH_BOOT__` (the official plugin list) |
| `shell/plugins/<sha1>.json` | one cached `/plugins/*` response per boot/preload URL (85 bundles in the captured run, ~21 MB) - without these the shell cannot start offline |

The file is written atomically and `chmod 0600` (POSIX); `credentials/describe`
is cached **with `masked` stripped**, so no key material (not even the masked
form) is persisted.

### Native vs passthrough (what Phase B localized)

| Method / stream | Phase A | Phase B | Evidence |
|---|---|---|---|
| `settings/describe` | forwarded | **local** (cache; background refresh, TTL 60s) | `stats.api[...].local=2, forwarded=0` offline |
| `agentPresets/list` | forwarded | **local** | `local=6, forwarded=0` |
| `credentials/describe` | forwarded | **local** (`refs` cache, masked scrubbed) | `local=3, forwarded=0` |
| `web/listProviders` | forwarded | **local** | `local=3, forwarded=0` |
| `session/modelCatalog` | forwarded | **local** | `local=2, forwarded=0` |
| `permissionPresets/catalog` | forwarded | **local** | `local=1, forwarded=0` |
| `session/list` | forwarded | **local index** (persisted; refreshed read-through when the upstream is reachable) | offline `local=2` calls, 203 rows, `forwarded=0` |
| `workspace/follow` | relayed | **local registry**: `baseline` from disk + local `upsert`/`remove`/`order`/`archived`/`pinned` frames | 5 frame types asserted in `host-b-smoke` |
| `session/control` | relayed | **local stream object**: upstream `baseline`/`projection` forwarded, local projections merged; offline `host/upstream-unavailable` | baseline asserted online, error frame offline |
| `session/follow` | relayed | **local stream object**: upstream `snapshot`/`event`/`assistant-stream` forwarded, `snapshot`-first guarantee; offline `host/upstream-unavailable` | snapshot header id asserted online, error frame offline |
| `$events` | relayed | **local `ready`** (client id + host home) then upstream emits; offline stays `ready` | `clientId` starts with `events-`, `host.home` present |
| `remoteAccess/follow` | relayed | **local cached baseline**, then upstream frames; offline baseline only | `owner:true` baseline |
| `session/create` | forwarded | forwarded **+ local bookkeeping**: index refresh, workspace `upsert` frame, event log | create → workspace upsert asserted |
| `session/prompt` | forwarded | forwarded **+ local audit log** and index refresh | event log recorded |
| `session/state`, `session/events`, `session/page`, `session/cancel`, `$events/result` | forwarded | forwarded with this Host's envelope/error mapping; `host/upstream-unavailable` offline | offline error asserted for all five |

**Counter semantics.** `/__host/stats` now reports `local` next to `forwarded`
for unary calls and streams. `local` means "answered by this Host's own
implementation"; an enumeration or `session/list` can still touch the upstream to
*fill* its cache while the answer itself is built here.

### Offline matrix (upstream port closed)

| Surface | Offline behaviour |
|---|---|
| `GET /` | cached shell document (with `__DSH_BOOT__`), `cache-control: no-store` |
| `GET /plugins/*` | cached bundle (`x-host-cache: plugin`); a miss answers the proxy error only if no upstream |
| `session/list` | last persisted index, same ids/count as the last online read |
| `workspace/follow` | persisted registry baseline, same counts as the last online read |
| 6 boot enumerations | cached values; cold cache answers a shape-correct built-in default |
| `$events`, `remoteAccess/follow` | local `ready` / cached baseline, stream stays open |
| `session/create|prompt|state|events|cancel` | `{ok:false,error:{code:'host/upstream-unavailable'}}` |
| `session/follow`, `session/control` | mux `{type:'error',code:'host/upstream-unavailable'}`; the browser socket survives |
| anything outside the allowlist | `gateway/method-unavailable` (unchanged from Phase A) |

### Run

```console
$ node bin/dsh-host.mjs --state-dir ~/.dsh-ports/host-b     # syncs once, then serves locally
[host] listening 127.0.0.1:17901
[host] open http://127.0.0.1:17901/?token=<token>
[host] local state sessions=203 workspaces=2 workspaceSessions=52 enums=6 shell=cached

$ node test/host-b-smoke.mjs     # 29 checks: online parity + the full offline matrix
$ node test/host-b-ui.mjs        # 5 checks: official first screen with --upstream 127.0.0.1:1
$ node test/probe-host-b.mjs     # shape probe: dumps the real Host's answers under artifacts/b-probe/
```

New flags/routes: `--state-dir <dir>`, `--no-sync`, `POST /__host/sync`
(re-run the upstream→disk sync), `POST /__host/registry/op` (apply one registry
mutation and observe its exact increment frame: `upsert`, `remove`, `order`,
`archived`, `pinned`, `replace`). The last two are non-official introspection
routes behind the cookie, like `/__host/health` and `/__host/stats`.

### Evidence

```console
$ node test/host-b-smoke.mjs
[b] state C:\Users\…\Temp\dsh-host-b-state-…
[b] host(online) http://127.0.0.1:8356
[b] PASS one-shot sync lands sessions, workspaces, enums and shell assets
[b] PASS local settings/describe answers with the real shape
… 6 enumerations …
[b] PASS boot enumerations are served locally (local counter, zero forwards)
[b] PASS session/list id set and count equal the upstream Host
[b] PASS session/list rows carry the upstream field set verbatim
[b] PASS workspace/follow baseline counts equal the upstream baseline
[b] PASS workspace/follow carries local upsert/remove/order/archived/pinned frames
[b] PASS session/control opens with a baseline, session/follow with a snapshot, $events with ready
[b] PASS session/create refreshes the local index and emits a workspace upsert
[b] --- upstream offline ---
[b] PASS offline: GET / serves the cached shell with __DSH_BOOT__ and its plugin list
[b] PASS offline: <each boot enumeration> still answers from cache
[b] PASS offline: session/list still answers from the local index (same ids)
[b] PASS offline: workspace/follow baseline still answers with the same counts
[b] PASS offline: $events still says ready (local frame)
[b] PASS offline: upstream-bound session/* answers host/upstream-unavailable
[b] PASS offline: session/control and session/follow answer a mux error frame, not a dead socket
[b] PASS offline: stats show cached/local answers, no forwards
[b] 29 passed, 0 failed

$ node test/host-b-ui.mjs
[b-ui] warm sessions=203 workspaces=2 enums=6 shell=ok plugins=85/85
[b-ui] host(offline) http://127.0.0.1:2999
[b-ui] composer form: textarea
[b-ui] PASS offline first screen: official title, composer and the workspace tree
[b-ui] PASS offline first screen: expanding a workspace reveals its session rows
[b-ui] PASS offline first screen: enumerations and the index were served locally
[b-ui] PASS offline first screen: session-bound streams fail with an explicit code
[b-ui] PASS offline first screen: no fatal boot error in the console
[b-ui] 5 passed, 0 failed
```

- [`artifacts/host-b.png`](artifacts/host-b.png) - the official first screen with
  `--upstream http://127.0.0.1:1` (closed): title, full sidebar (workspace groups
  `nearby-agent`/`workspace`/`未分组` expanded to their session rows), model and
  mode chrome, and the composer. The browser profile is fresh, so the workspace
  expansion is the test's click, not persisted UI state.
- [`artifacts/host-b-stats.json`](artifacts/host-b-stats.json) - the offline boot's
  counter table (`local` vs `forwarded`, shell/plugin cache hits).
- [`artifacts/host-b-online-stats.json`](artifacts/host-b-online-stats.json) - the
  same counters after the online phase of `host-b-smoke.mjs`.

### Measured parity with the real Host

| Claim | How it is checked |
|---|---|
| `session/list` returns the **same id set and count** | `host-b-smoke` compares against `DshClient.request('session/list')`; the index is refreshed read-through first |
| session rows are **field-for-field** the upstream rows | first 25 rows compared (`Object.keys` set + `updatedAt`/`origin`/`cwd`) |
| `workspace/follow` baseline counts match | workspace count, Σ`sessionIds`, archived count and pinned count compared with the upstream baseline |
| increment frame shapes | taken from `dsh-api-workspace-controller/client.js`: `baseline/replace{value}`, `upsert{workspace}`, `remove{workspaceId}`, `order{workspaceIds}`, `archived{archivedSessionIds}`, `pinned{pinnedSessionIds}` |
| `session/control` projection frames | `{type:'projection',sessionId,seq,changes:[{key,val}]}` (from `dsh-api-remotes`) |
| argument shapes | traced from the real shell (`test/probe-host-b.mjs`, `DSH_HOST_TRACE_FILE`): `settings/describe {}` (a `{request}` wrapper is **rejected** by the real Host), `credentials/describe {refs:[...]}`, everything else `{}` |
| archived sessions stay in their workspace | live registry observation (an id appears in both `sessionIds` and `archivedSessionIds`); the local `archived` op mirrors it |

### Divergences worth knowing

- Phase B caches `settings/describe` (94 KB) and `credentials/describe`. The
  settings view is therefore up to 60 s stale after a `settings/mutate`
  performed elsewhere; offline it is the last synced copy.
- `credentials/describe` answers with `masked: null` (the cache is scrubbed). The
  account page shows configured/source correctly but not the key fingerprint.
- Offline the composer is the placeholder (`textarea`, "选择一个工作区开始") rather
  than the rich contenteditable editor, because there is no current session to
  attach; the sidebar rows are still the local index (expand a workspace).
- `session/control` and `session/follow` deliberately answer
  `host/upstream-unavailable` offline instead of replaying a cached projection or
  an empty snapshot: a stale conversation would be worse than an honest error.

### Suggested Phase C order

1. **Local `$events` + a minimal turn pipeline** behind `session/create` /
   `session/prompt`: an in-process event log with real `seq`/`cursor`, so
   `session/state`, `session/events` and `session/follow` can answer for
   locally-owned sessions even with no upstream (the current round forwards
   them). This is what turns the browse-only offline UI into a usable one.
2. **Own the shell composition**: build `__DSH_BOOT__` from a local client-module
   registry instead of serving the cached upstream document - that removes the
   last "must have synced once" dependency and is the prerequisite for
   `/plugins/*` HMR (`/plugins/events` SSE).
3. **Workspace write methods** (`workspace/create|rename|delete|insertBefore|
   insertSessionBefore|archiveSession|unarchiveSession|pinSession|unpinSession|
   initializeDefault`) on top of the registry that already emits the increment
   frames, so the UI's own context menu drives local state.
4. **Degradable panels**: `commands/list`, `skills/list`, `llm/listProviders`,
   `llm/listConfigurableProviders`, `schedule/catalog`, `job/list`,
   `terminal/watch`, `account/watch` - local catalogues first, upstream
   forwarding second.
5. **Protocol completeness** (unchanged from the Phase-B list): official v1
   cookie + authority binding, v2 `/connect` + `PeerId`, the trust fence, mux
   heartbeat/compression, multipart/binary routes, backpressure policy.
6. **Hermetic acceptance**: replace the live-upstream dependency of the UI tests
   with a deterministic fake Host/model, keep the live run as parity evidence,
   and assert the offline screenshot against a committed fixture state directory.

> **Phase C superseded several Phase-B behaviours.** The local shell composition
> (item 2), the local turn pipeline (item 1), the workspace writes (item 3), the
> panels (item 4) and the protocol completeness items (item 5) are implemented in
> the Phase-C section above; items 5 (multipart/binary/backpressure) and 6 remain
> open. The Phase-B statements below ("offline composer is a placeholder",
> "session streams answer `host/upstream-unavailable` offline", "no local
> `__DSH_BOOT__` composition") describe that round only.


## Layout

| Path | One-line purpose |
|---|---|
| `bin/dsh-cli.mjs` | CLI front end: argument parsing, credential loading, human/JSON rendering, stream sinks (stdout + `--out`), SIGINT/SIGTERM handling, exit codes. No wire logic. |
| `src/client.mjs` | Portable Host client: unary `POST /api/<ns>/<method>` envelopes and `/api/remote.mux` WebSocket streams, including the `MuxSocket` that demultiplexes N logical streams over one socket by `streamId`. Only `fetch`/`WebSocket`/`AbortController`/`setTimeout`. |
| `src/commands.mjs` | One function per command, each owning the contract-accurate request/response shape for its endpoint, plus `follow`'s reconnect/resume policy, `followMany`'s shared-socket fan-out, the `$events` consumer and the workspace read model. |
| `src/creds.mjs` | Portable credential helpers: Set-Cookie parsing, Cookie-header composition, base-URL normalization, cookie description. |
| `src/creds-store.mjs` | Node-only credential jar (`~/.dsh-ports/creds.json`, mode 0600) - the only `src/` file besides `gateway-bridge.mjs` that touches the filesystem. |
| `src/endpoints.mjs` | Generated inventory of the Host's 224 typert Remote endpoints; used only by `raw --list` (nothing branches on it). |
| `src/errors.mjs` | Error classes and the contract error-code → process exit-code mapping. |
| `src/format.mjs` | Pure presentation helpers: tables, timestamps, frame lines (including the workspace frame family), message summarization, model rows. |
| `src/gateway-bridge.mjs` | Optional local-only bridge that mints a Host cookie via the in-process `mobile-gateway` shell proxy (Node `node:http`; used only when the launch token is unavailable). |
| `bin/dsh-host.mjs` | Host entry point: argument parsing (`--port/--host/--upstream/--token/--state-dir/--fixture/--trusted-host/--no-heartbeat/--no-deflate/--quiet`), upstream cookie resolution, one-shot sync, `[host] listening …` line. |
| `src/host/server.mjs` | Host HTTP surface: composed index/boot, token→cookie auth (v1 + v2), the Host/Origin trust fence, native-vs-forwarded unary routing, registry/cache/upstream `/plugins/*`, static assets (ETag/Range/gzip) and `/__host/*` introspection. |
| `src/host/auth.mjs` | Official authority-bound `dsh-auth-<sha256(authority)>` cookie (v1 + v2, HMAC-SHA256, persisted secret), the `/connect` Peer admission helper and the Host/Origin trust fence. |
| `src/host/dist.mjs` | Read-only reader for the official shell `dist/` **inside `app.asar`** (header parse, subtree index, bytes by offset) plus a directory fallback. |
| `src/host/modules.mjs` | Phase-C client-module registry: the fixture module table, `lib/client.js` lookup inside `app.asar`, combo (`/plugins/??…`) composition, `__DSH_BOOT__` document composition and the local HMR SSE hub. |
| `src/host/state.mjs` | Persisted state: workspace registry + increment frames, the `workspace/*` write helpers, session index, enum cache, stream baselines, local event log, local turns, settings overlay, shell/plugin cache, the persisted auth secret (atomic writes, `0600`). |
| `src/host/native.mjs` | Native unary router: six boot enumerations (with static defaults), `session/list`, the Phase-C panels, `workspace/*` writes, the settings overlay, plugin inventory and the local-turn fallback/forwarding rules. |
| `src/host/turns.mjs` | Phase-C local turn pipeline: persisted Session event log with real `seq`/`cursor`, the echo turn, `session/follow` snapshots + live events, `session/control` projections and `$events` emits. |
| `src/host/panels.mjs` | Phase-C degraded panel catalogues (commands, skills, providers, account/terminal/job streams) with the live Host's shapes. |
| `src/host/settings.mjs` | Phase-C local settings writer: the cached `settings/describe` document plus a path-addressed user-layer overlay for `settings/mutate`, `update` and `replace`. |
| `src/host/local-streams.mjs` | mux streams: local `workspace/follow` baseline+increments, the local `$events`/`remoteAccess/follow` openings, `session/follow`/`session/control` (local log or upstream forward with an offline fallback) and the panel watches. |
| `test/probe-host-b.mjs` | Shape probe: dumps the live Host's answers for the Phase-B methods to `artifacts/b-probe/`. |
| `test/host-b-smoke.mjs` | 29 checks: online parity (ids, baseline counts, frame shapes) and the offline matrix (Phase-C local conversation included). |
| `test/host-b-ui.mjs` | 5 checks: the official first screen with `--upstream 127.0.0.1:1` (closed) + `artifacts/host-b.png`. |
| `tools/capture-client-modules.mjs` | Generates `fixtures/host-c/client-modules.json` from a warm state dir or a live Host (`--live`): the module table + the four profile-plugin bundles + the injected config values. |
| `tools/compare-bundle-parity.mjs` | Compares the locally composed shell document and all 82 module bundles with the live Host, byte for byte (exit 0 only when everything matches). |
| `fixtures/host-c/client-modules.json` | The checked-in client-module registry fixture (~200 KB; 82 modules, 3 batches, 78 asar-backed + 4 inline bundles). |
| `test/probe-host-c.mjs` | Phase-C shape probe: re-captures the live Host's panel/session/workspace shapes into `artifacts/c-probe/`. |
| `test/host-c-smoke.mjs` | 32 checks: the five Phase-C blocks (boot/HMR, local turn pipeline, workspace writes, panels, protocol completeness) with no upstream at all. |
| `test/host-c-ui.mjs` | 8 checks: official first screen + notice ack + sidebar + `/` panel (commands & skills) + 插件 panel + a local conversation, offline. |
| `src/host/ws.mjs` | Server-side RFC 6455 for `/api/remote.mux` (handshake, masked-frame parser, fragment assembly, ping/pong/close) plus the Phase-C heartbeat and `permessage-deflate`. |
| `src/host/mux-relay.mjs` | One browser mux WebSocket → one upstream `MuxSocket`; maps logical `open/item/end/cancel` and upstream `item/error/end`; local stream factories take precedence. |
| `src/host/stats.mjs` | Counters behind deliverable #4 (`/__host/stats`, one log line per local/forwarded/blocked call) plus Phase-C module/HMR/fence/Peer counters. |
| `test/host-a-smoke.mjs` | 13-check Phase-A smoke test: 401, 303, index/boot, local asset ETag/304, `session/list` parity, A-tier unary, mux open, `method-unavailable`. |
| `test/host-a-ui.mjs` | 7-check Phase-A acceptance: headless official shell through the proxy, `session/list` parity, sidebar data, one real panel prompt + streamed reply, screenshots + stats. |
| `test/cli-smoke.mjs` | Repeatable end-to-end test: creates fresh `dsh-cli smoke <ts>` sessions, prompts one, then exercises every command and exit code. |
| `test/mock-mux-host.mjs` | In-process fake Host (hand-rolled RFC 6455 + `session/wait` + `$events`): proves `follow` survives a dropped mux socket, and that a waterfall answer is posted as the exact `$events/result` payload. No dependency. |
| `test/probe-waterfall.mjs` | Manual live-Host probe (not part of `smoke`): prompts a fresh Session to call `ask_user_question`, then proves the real `$events` waterfall is answered and settled by `$events/result`. |
| `test/win-sigint-check.ps1` | Windows-only helper that delivers a real console CTRL_C_EVENT to a running CLI (Node cannot deliver SIGINT to a child there). |
| `package.json` | ESM manifest, `bin` entry, `npm run smoke`. |

`src/` stays portable: the only `node:*` imports are `gateway-bridge.mjs` and
`creds-store.mjs` (the filesystem jar), plus `bin/`/`test/` which are allowed to
be Node-specific. `client.mjs`, `commands.mjs`, `format.mjs`, `errors.mjs`,
`creds.mjs` and `endpoints.mjs` use nothing but globals (`fetch`, `WebSocket`,
`setTimeout`, `AbortController`, `URL`) so a different front end can reuse them
as-is. `src/host/**` is Node-specific **on purpose** (a Host is `node:http`), but
it consumes the portable client rather than re-implementing the wire.

## Commands

```console
node bin/dsh-host.mjs [--port 17901] [--host 127.0.0.1] [--upstream <origin>]
                      [--token <launchToken>] [--upstream-cookie <cookie>]
                      [--dist-dir <dir> | --asar <app.asar>]
                      [--state-dir <dir>] [--fixture <client-modules.json>]
                      [--trusted-host <host[:port]>]... [--no-heartbeat] [--no-deflate]
                      [--no-sync] [--quiet]
node bin/dsh-cli.mjs auth [--token <launchToken>] [--url <origin>]
node bin/dsh-cli.mjs sessions list [--json]
node bin/dsh-cli.mjs sessions create --cwd <path> [--title <t>] [--preset <p>] [--json]
node bin/dsh-cli.mjs history <sessionId> [--before <seq>] [--limit <n>] [--json]
node bin/dsh-cli.mjs prompt <sessionId> --text "<text>" [--mode queue|steer] [--json]
node bin/dsh-cli.mjs state <sessionId> [--json]
node bin/dsh-cli.mjs state watch <sessionId> [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
node bin/dsh-cli.mjs projections watch <sessionId> [--idle-timeout <s>] [--max-frames <n>]
node bin/dsh-cli.mjs cancel <sessionId> [--json]
node bin/dsh-cli.mjs wait <sessionId> [--timeout <s>] [--after <seq>] [--max-messages <n>] [--json]
node bin/dsh-cli.mjs models [--json]
node bin/dsh-cli.mjs host info [--json]
node bin/dsh-cli.mjs workspaces [--json]
node bin/dsh-cli.mjs workspaces watch [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
node bin/dsh-cli.mjs follow <sessionId> [<sessionId> ...] [--sessions a,b,c] [--limit <n>]
                                   [--activate|--no-activate]
                                   [--assistant-stream|--no-assistant-stream]
                                   [--after <seq>] [--no-reconnect] [--max-retries <n>]
                                   [--idle-timeout <s>] [--max-frames <n>]
                                   [--jsonl] [--out <path>] [--json]
node bin/dsh-cli.mjs events watch [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
node bin/dsh-cli.mjs events observe <sessionId> [--idle-timeout <s>] [--max-frames <n>]
node bin/dsh-cli.mjs events feed [--answer none|next|allow|deny|result|reject] [--value <json>]
                                 [--code <code>] [--message <text>]
                                 [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
node bin/dsh-cli.mjs access watch [--idle-timeout <s>] [--max-frames <n>] [--jsonl] [--out <path>]
node bin/dsh-cli.mjs raw <namespace>/<method> [--args <json>|@file] [--args-file <path>]
                                              [--watch] [--json] [--jsonl] [--out <path>]
node bin/dsh-cli.mjs raw --list [--ns <namespace>] [--json]
```

Aliases accepted: `session list|create`, `session.state|cancel|wait|models`,
`session.observeState|observeProjections|observeEvent`, `events.watch|observe|feed`,
the bare `$events` alias of `events feed`, `workspace.list`, `workspaces.watch`,
`access.watch`, `remoteAccess.follow`, `host.info`. Internal helper verbs
`session.create` / `session.rename` remain for scripted setup.

Every command supports `--json`; for the streams `--jsonl` is the canonical
spelling (same bytes) and `--out <path>` additionally appends those lines to a
file. Human mode prints one line per stream frame (`<seq> <type>` for events, a
summary line for every other frame kind, the Session id in front for the
per-Session observe streams).

### `raw`: the universal fallback

`raw` reaches **any** of the contract's 224 Remote endpoints without a dedicated
command: it posts `payload.args` verbatim to `POST /api/<namespace>/<method>` and
prints the raw `result.value` (`--json`: one compact line; human: pretty JSON
after a `<endpoint> ok` line). With `--watch` the same endpoint is opened as a
mux logical stream instead, so streaming endpoints work too. Host error codes map
onto the same exit codes as every other command, and a malformed `--args` or an
endpoint that cannot be an `/api/` route is a usage error (exit 2) *before* any
request is made.

`--args` accepts inline JSON or `@<path>` (`--args-file <path>` is the same
thing). `raw --list` prints the generated inventory of the 224 endpoints with
their descriptor parameter lists; `--ns <namespace>` filters it and `--json`
returns `{count,total,endpoints}`. The inventory is a snapshot from the descriptor
probe of `dsh-desktop-runtime` 0.2.2-rc.5 (see `src/endpoints.mjs`) - the Host
stays the authority on which endpoints exist, which is why nothing branches on the
list.

### `workspaces` / `workspaces watch`

This build has no `workspace/list`: the `workspace` namespace is
create/rename/delete/insertBefore/insertSessionBefore/archiveSession/
unarchiveSession/pinSession/unpinSession/initializeDefault/follow. The read model
is therefore the **baseline frame** of `workspace/follow`,
`{type:'baseline',value:{items,archivedSessionIds,pinnedSessionIds}}`:
`workspaces` opens that stream, keeps the baseline, cancels, and prints a
`ID / TITLE / SESSIONS / PATH / UPDATED` table (JSON: the baseline value
verbatim); `workspaces watch` holds the stream and prints the increment frames
(`upsert`/`remove`/`order`/`archived`/`pinned`/`replace`).

### Observes: `state watch`, `projections watch`, `events observe`

Thin wrappers over the three `observe*` streams (all `request`-wrapped, unlike
`session/control`):

- `state watch <sid>` → `session/observeState` `{request:{sessionId}}`. Each frame
  is a **complete** `SessionState` **without a `type` discriminator** (not a
  `{type:'state',…}` envelope), so human mode renders it with `stateLine`.
- `projections watch <sid>` → `session/observeProjections`
  `{request:{sessionId}}`, `{type:'ready'}` then one `projection` per committed
  event (no baseline).
- `events observe <sid>` → `session/observeEvent`
  `{request:{address:{kind:'session',sessionId}}}`, `{type:'ready'}` then
  `event` frames and **no snapshot** (unlike `follow`).

### `events feed`: the complete `$events` consumer

`host info` already opened the `$events` logical stream for one frame; `events
feed` is the full consumer. It prints `ready` (`clientId`, `host.home`), `emit`
notifications, `waterfall` invocations and `cancel` retractions. With `--answer
<mode>` it also answers every waterfall through the **unary** `$events/result`
endpoint - the contract has no uplink `item` frame for answers:

| `--answer` | `outcome` posted |
|---|---|
| `none` (default) | nothing - read-only, the historical behaviour |
| `next` | `{kind:'next'}` - delegate to the next waterfall listener (usually the Host chain) |
| `allow` / `deny` | `{kind:'result',value:'allowed-once'}` / `{kind:'result',value:'rejected'}` - the two one-shot `approval/request` outcomes |
| `result --value <json>` | `{kind:'result',value}`; JSON parses first, otherwise the literal string is used (so `--value allowed-once` works) |
| `reject --code <c> [--message <m>]` | `{kind:'rejected',error:{name,message,code?}}` |

`$events/result` takes `payload.args = {clientId,eventId,outcome}` with **no
`request` wrapper** and answers `{ok:true,value:undefined}`. It is owner-only and
the `clientId` must be the one from this stream's `ready` frame. `raw
'$events/result' --args '{…}'` is the manual escape hatch and is exercised in the
smoke test too.

### `sessions create`

`session/create` takes `{workspaceId?,cwd?,sessionId?,agentPreset?}` and answers
`{sessionId,agentPreset?}`. The live descriptor *accepts* a `title` field but
does not apply it, so a requested title is applied with a second
`session/rename` call; the command therefore prints the id (human) or
`{ok:true,sessionId,agentPreset?,cwd,title?,seq?}` (JSON) only after both calls
succeed. `--cwd` is required.

### `state` / `cancel` / `wait` / `models`

- `state` → `session/state` `{cursor,active,running,queue,pendingInput}`.
  Human mode prints `session <id> cursor=… active=… running=… queue=… pendingInput=…`
  and the queue table when the queue is non-empty.
- `cancel` → `session/cancel`, which answers `{accepted:true}` even for an idle
  Session (nothing to interrupt), so `accepted` alone does not prove a turn
  was running.
- `wait` → `session/wait` `{reason:'idle'|'input-required'|'timeout',state,output:{records,truncated}}`.
  `--timeout` is in seconds and is optional; the Host rejects `timeoutMs:0`, so
  omitting it means "until the Session settles". A `timeout` reason is still a
  successful call but the CLI exits **7** so a shell can branch on it.
- `models` → `session/modelCatalog`, rendered as a provider/model/efforts table
  with the default selection on the first line.

### `host info`

The contract has no `host/*` namespace; host facts appear only in the `$events`
logical stream's first frame, `{type:'ready',clientId,host:{home}}`. `host info`
opens that stream, keeps the ready frame, cancels the stream, and prints
`host <origin>`, `home <path>`, `clientId <id>`.

### Streams: `follow`, `events watch`, `access watch`

- `events watch` is contract §8 step 7: `session/control` must answer one
  `{type:'baseline',value:{projections:{…}}}` frame and then **stay open**. The
  endpoint takes no `request` wrapper (`payload.args` must be `{}`), and every
  `{type:'projection',sessionId,seq,changes}` frame it later emits is Host-wide,
  not per Session.
- `access watch` is §8 step 11 (`remoteAccess/follow`): baseline is
  `{type:'baseline',owner:true}` on this build.
- None of these streams ends on its own, so the CLI exposes an **idle
  guard** (`--idle-timeout <s>`, `--timeout <s>` still accepted for `follow`) and
  a frame cap (`--max-frames <n>`). Idle expiry exits **7**; the TCP/WS
  keepalive is a WebSocket ping, which never reaches the frame loop, so a quiet
  Host legitimately trips this guard.
- `SIGINT`/`SIGTERM` stop a stream gracefully: the CLI aborts, sends the
  contract's `cancel` frame, closes the socket and exits **0**, with
  `(<command>: stopped on SIGINT after N frame(s))` on stderr.
- `--jsonl --out <path>` appends `path` in append mode (JSONL, one line per
  frame), so a long-running follow log survives restarts.

#### `follow` reconnect / resume

A mux socket that closes **without** a Host `end` frame is reported as
`cli/network` (the contract has no resume cursor, so the client must be able to
tell the two apart). `follow` then:

1. waits 1s → 2s → 4s → 8s (capped at 8s), up to `--max-retries` (default 8)
   attempts. The schedule resets only after a reattach has stayed up for the
   longest step (8s), so a Host that hands out a snapshot and immediately drops
   keeps escalating instead of being hammered at 1s forever;
2. backfills the gap with `session/wait {afterSeq:<lastSeq>,timeoutMs:5000,maxMessages:200}`
   and emits those records as ordinary `{type:'event',event}` frames;
3. re-opens `session/follow`, rewrites the new `snapshot` so only records with
   `seq > lastSeq` remain, and tags it `resumedFrom:<lastSeq>`;
4. keeps advancing `lastSeq` from `event.seq` and from the larger of the
   snapshot's `cursor` and newest record seq.

The result is one ordered, duplicate-free sequence. `--after <seq>` seeds
`lastSeq` at startup with the same semantics, and `--no-reconnect` (or
`--max-retries 0`) turns a drop into an exit-8 failure instead.

#### `follow a b c`: one socket, N Sessions

Contract §4 allows one `/api/remote.mux` WebSocket to carry many logical streams
keyed by the client-generated `streamId`. `follow` uses that: `follow a b c` (or
`--sessions a,b,c`) opens **one** socket and one `session/follow` logical stream
per Session (`MuxSocket` in `src/client.mjs`). Each Session keeps its own
snapshot, resume cursor, idle guard and reconnect budget, so the existing resume
logic applies per Session unchanged.

What is CLI-level transform, not wire data:

- every emitted frame is tagged `{sessionId, streamId, ...frame}` (the wire frame
  is untouched; the tags are added so two Sessions can never be confused);
- human mode prefixes each line with `[<sessionId>]`, and `--jsonl` carries the
  tags as JSON fields;
- stderr gets `(attach <sessionId> -> stream-…)` per (re)attachment and
  `(follow: multiplexing N sessions over one mux socket)` once;
- `--max-frames <n>` is **one budget across all Sessions** (the run aborts when
  the budget is spent), not per Session.

Frames for a stream whose `end` already arrived are dropped by the transport, so
a fast-ending Session never leaks frames into another Session's tag.

## Contract mapping (what the wire actually is)

| Command | Endpoint | Wire arguments |
|---|---|---|
| `auth` | `GET /?token=` | one `token` query parameter |
| `sessions list` | `session/list` | `{_request:{}}` — note the underscore and the empty object |
| `sessions create` | `session/create` then `session/rename` | `{request:{cwd,agentPreset?}}`, then `{request:{sessionId,title}}` |
| `history` | `session/events` | `{request:{address:{kind:'session',sessionId},beforeSeq?,maxMessages?}}` |
| `prompt` | `session/prompt` | `{request:{requestId,sessionId,mode:'queue'|'steer',content:[{type:'text',text}],clientTimeZone?}}` |
| `state` | `session/state` | `{request:{sessionId}}` |
| `state watch` | `session/observeState` (mux) | `{request:{sessionId}}` |
| `projections watch` | `session/observeProjections` (mux) | `{request:{sessionId}}` |
| `events observe` | `session/observeEvent` (mux) | `{request:{address:{kind:'session',sessionId}}}` |
| `cancel` | `session/cancel` | `{request:{sessionId}}` |
| `wait` | `session/wait` | `{request:{sessionId,timeoutMs?,afterSeq?,maxMessages?}}` |
| `models` | `session/modelCatalog` | `{}` (no arguments at all) |
| `host info` | `$events` (mux) | open `{endpoint:'$events',payload:{args:{}}}`, read `ready`, then `cancel` |
| `workspaces` | `workspace/follow` (mux) | `{}` → keep the `baseline` frame, then `cancel` |
| `workspaces watch` | `workspace/follow` (mux) | `{}` |
| `events feed` | `$events` (mux) | `{}` — `payload.args` must be exactly `{}` |
| `events feed --answer` | `$events/result` | `{clientId,eventId,outcome:{kind,value?,error?}}` — **no** `request` wrapper |
| `follow` | `session/follow` (mux) | `{request:{address:{kind:'session',sessionId},activate,assistantStream?,maxMessages?}}` |
| `follow a b c` | `session/follow` ×N on **one** mux socket | same request per logical `streamId` |
| `events watch` | `session/control` (mux) | `{}` — **no** `request` wrapper |
| `access watch` | `remoteAccess/follow` (mux) | `{}` |
| `raw` | `POST /api/<endpoint>` | caller's `--args` object verbatim |
| `raw --watch` | any stream endpoint (mux) | caller's `--args` object verbatim |
| `raw --list` | *(no call)* | generated 224-endpoint inventory |
| `follow` resume | `session/wait` | `{request:{sessionId,afterSeq,timeoutMs:5000,maxMessages:200}}` |

Unary envelope (contract §2): request
`{type:'client-request',rpcId,method,payload:{args:{...}}}`, response
`{type:'server-response',rpcId,result}` where `result` is `{ok:true,value}` or
`{ok:false,error:{code,message,details}}`. Content type must be
`application/json`.

Mux (§4): one `GET /api/remote.mux` WebSocket, `open`/`item`/`end`/`cancel` up,
`item`/`error`/`end` down, `streamId` server-echoed, already-ended streams
dropped.

## Auth

Two ways to become authenticated:

1. **Launch token** (the documented path): `GET /?token=<launchToken>` answers
   `303 Location: ./` plus `Set-Cookie: dsh-auth-<hash>=...`
   (`browser-auth.ts:263-289`). The CLI stores the cookie jar and prints only
   cookie names.
   ```console
   node bin/dsh-cli.mjs auth --url http://127.0.0.1:14856 --token <launchToken>
   ```
2. **Local bridge** (fallback when the per-process launch token is not on disk):
   this machine runs the desktop `mobile-gateway` plugin in the Host process and
   it reverse-proxies the official shell, injecting the launch token on `GET /`
   (`desktop-ui-proxy.js`). The bridge authenticates to that local proxy with the
   plugin token file, asks it for `GET /` with `Host: <Host authority>`, and takes
   the `303` + `dsh-auth-*` cookie it receives. Nothing is restarted, no official
   package is imported, and the proxy is loopback-only.
   ```console
   node bin/dsh-cli.mjs auth --gateway http://127.0.0.1:17872 \
     --gateway-token-file ~/.dsh/profiles/desktop/plugins/mobile-gateway/data/token
   ```
   `auth` with no flags selects bridge mode automatically when that token file
   exists (`DSH_GATEWAY_TOKEN_FILE` / `DSH_GATEWAY_URL` override).

Cookie values are never printed and never passed on the command line. The jar is
written to `~/.dsh-ports/creds.json` with mode `0600` (`DSH_PORTS_HOME` relocates
it). On Windows, `chmod` cannot express POSIX mode bits; the file inherits the
per-user profile ACL.

`DSH_COOKIE` overrides the jar entirely and is self-contained: the saved jar's
`baseUrl` is not required to match `--url`. That is what lets the smoke test
drive a fake Host on a random port without inventing credentials for it.

**The Phase-C Host** mints the same official cookie for its own listeners
(`dsh-auth-<b64url(sha256(authority))>`, authority-bound v1 payload, HMAC with a
secret persisted in the state directory) plus the legacy `dsh-host-auth` alias,
and `GET /connect` mints the v2 API credential. See
[Phase C §5](#5-protocol-completeness) and deviations #55–#57.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success (also: graceful SIGINT/SIGTERM stop of a stream) |
| 1 | Unclassified failure |
| 2 | CLI usage error, or Host `gateway/bad-request`/`input-invalid`/`arguments-invalid` |
| 3 | No/expired credential, or Host 401 |
| 4 | `*/not-found` (for example `session/not-found`), or an unrouted endpoint's bare HTTP 404 (`raw`) |
| 5 | `session/conflict`, `agent-busy`, `writer-held`, `migration-required` |
| 6 | `remote-access/denied`, Host 403 trust fence |
| 7 | `session/wait` reason `timeout`, `gateway/cancelled`, CLI stream idle timeout |
| 8 | Transport/protocol failure, `gateway/protocol`, connection refused, mux socket closed without `end` |
| 9 | `gateway/method-unavailable` |

Errors print to stderr (`{ok:false,error:{code,message,details}}` with `--json`),
so stdout stays machine-parseable.

## Environment

- `DSH_URL` — Host origin (default `http://127.0.0.1:14856`, or the saved jar)
- `DSH_TOKEN` — launch token for `auth` when `--token` is omitted
- `DSH_COOKIE` — Cookie header override (skips the jar; useful in CI and against mock Hosts)
- `DSH_PORTS_HOME` — credential jar directory (default `~/.dsh-ports`)
- `DSH_GATEWAY_URL` / `DSH_GATEWAY_TOKEN_FILE` — local bridge inputs
- `DSH_HOST_PORT` / `DSH_HOST_BIND` — Host listen port (default 17901) and address (default `127.0.0.1`)
- `DSH_HOST_STATE_DIR` — persisted state directory (default `~/.dsh-ports/host-b`; `--state-dir` overrides)
- `DSH_HOST_MODULES_FIXTURE` — Phase-C client-module fixture (default `fixtures/host-c/client-modules.json`; `--fixture` overrides)
- `DSH_HOST_TRUSTED_HOSTS` — comma-separated authorities accepted by the Host/Origin fence besides loopback and the bind address (`--trusted-host` adds one)
- `DSH_HOST_HEARTBEAT_MS` — mux Ping interval (default `2000`; `0` disables it via `--no-heartbeat`)
- `DSH_HOST_DEFLATE` — `0` refuses `permessage-deflate` (same as `--no-deflate`)
- `DSH_HOST_TRACE_FILE` — optional JSONL call trace (`method` + `args` per unary call / stream open), used by the Phase-B/C shape probes
- `DSH_UPSTREAM` (or `DSH_URL`) — upstream Host origin (default `http://127.0.0.1:14856`)
- `DSH_HOST_TOKEN` — launch token (random per process when unset)
- `DSH_HOST_UPSTREAM_COOKIE` (or `DSH_COOKIE`) — upstream Cookie header override
- `DSH_ASAR` / `DSH_WEB_DIST_DIR` — where the official shell dist is read from (default: locate `app.asar`)
- `CHROME_PATH` / `CHROME_DEBUG_PORT` — headless Chrome used by the UI tests (`host-a-ui` 9561, `host-b-ui` 9562, `host-c-ui` 9563)
- `DSH_PROBE_TIMEOUT_MS` — how long `test/probe-waterfall.mjs` waits for the Agent to ask (default 180000)

## Test

```console
node test/cli-smoke.mjs           # 70 checks, about 2.5 minutes
node test/cli-smoke.mjs --soak    # 71st check: 60s session/control keepalive
node test/probe-waterfall.mjs     # manual: live-Host $events waterfall + $events/result
node test/host-a-smoke.mjs        # Phase A: 13 protocol checks against a live Host
node test/host-a-ui.mjs           # Phase A: headless official UI + one real prompt
node test/host-b-smoke.mjs        # Phase B: 29 checks, online parity + offline matrix
node test/host-b-ui.mjs           # Phase B: 5 checks, official first screen with no upstream
node test/probe-host-b.mjs        # Phase B: dump the live Host's answer shapes
node test/host-c-smoke.mjs        # Phase C: 32 checks, the five blocks with no upstream at all
node test/host-c-ui.mjs           # Phase C: 8 checks, official first screen + panels + local conversation
node test/probe-host-c.mjs        # Phase C: dump the live shape catalogue behind the local answers
node tools/capture-client-modules.mjs --live   # regenerate fixtures/host-c/client-modules.json
```

Phase A + B + C = **94 checks** (13 + 7 + 29 + 5 + 32 + 8). The Phase-B Phase-C
suites are deterministic apart from the live-upstream parity phase: Phase B phase
2 and the whole of Phase C run against `--upstream http://127.0.0.1:1` (closed), so
the offline assertions cannot accidentally pass through the real Host. The Phase-C
UI test starts from a **brand-new** state directory, so "it only works because a
previous sync warmed the cache" is excluded by construction.

Two Phase-B assertions were re-calibrated for Phase C (both explained in the test
comments): the offline `session/*` calls and mux streams are no longer
`host/upstream-unavailable` (the local turn pipeline answers them), and plugin
bundles may now come from the module registry rather than the Phase-B plugin
cache. Everything else stayed as-is, including the online forwarding paths.

The test uses a throwaway credential jar, creates new sessions
(`dsh-cli smoke …`) with `session/create` + `session/rename` and with
`sessions create`, sends prompts, waits for the resulting `assistant/message` in
history, and exercises every command in both output modes plus the 3/2/4/7/8
exit-code paths. It never edits or deletes an existing session. The multiplexed
cases follow one fresh smoke Session plus one **pre-existing non-smoke Session**
read-only (`--no-activate`), and assert the two never share a frame: every frame's
tag matches its `snapshot.header.id`, the smoke Session's marker prompt never
appears under the other Session's tag, and a wrapper that counts `new WebSocket`
proves the two logical streams used **one** socket.

Behaviours a live Host will not produce on demand are covered against
`test/mock-mux-host.mjs`, an in-process fake Host (hand-rolled RFC 6455 server):

- a mux socket killed mid-stream: proves reconnect, the 1s backoff, the
  `session/wait afterSeq` backfill and a duplicate-free resume over seqs 1–6;
- every socket dropped: proves the 1s→2s→4s escalation and the give-up path
  after `--max-retries`, plus the exit-8 path without `--no-reconnect`;
- `$events`: a scripted `ready`/`emit`/`waterfall` sequence plus a strict
  validator for the `$events/result` payload (exactly one `args` field, exactly
  `{clientId,eventId,outcome}`, and one of the three documented outcome shapes -
  the same checks the real gateway runs at `api-gateway/src/index.ts:1251-1259`).
  That covers `--answer none|next|allow|result|reject` deterministically and also
  drives `raw '$events/result'`.

SIGINT is covered by raising the real `process.emit('SIGINT')` event in a
wrapper that imports the CLI, because on Windows `child.kill('SIGINT')`
terminates a process instead of delivering the event. The real console Ctrl+C was
additionally verified on Windows with `test/win-sigint-check.ps1`
(CTRL_C_EVENT through `AttachConsole` + `GenerateConsoleCtrlEvent`): exit 0,
baseline frame printed, `(events watch: stopped on SIGINT after 1 frame(s))` on
stderr.

### Live `$events` waterfall (`test/probe-waterfall.mjs`)

Observing a *forwarded* waterfall needs the Host to dispatch one, so it cannot be
a deterministic smoke assertion. This build forwards exactly two:
`approval/request` and `user-questions/request`
(`dsh-api-remotes/src/remote-events.ts:27-59`). Approvals are never dispatched in
these sessions because the desktop preset writes `approval/policy = never`
(verified in the probe's own session history), so the live probe drives the other
one:

1. start `events feed --answer reject …` and wait for its `ready` frame;
2. create a fresh Session and prompt it to call `ask_user_question` once;
3. the Host blocks that tool call on the answerer waterfall
   (`dsh-user-questions/src/index.ts:344-352`), the waterfall frame reaches
   `$events`, the CLI posts `$events/result`, and the Host settles the tool call.

The observed evidence (2026-11-22, Host `127.0.0.1:14856`):

```console
$ node test/probe-waterfall.mjs
$events ready: {"type":"ready","clientId":"f0b01…","host":{"home":"C:\\Users\\…"}}
prompt accepted: requestId=req-351f…
--- $events frames (6) ---
{"type":"emit","event":"api-session/added",…}
{"type":"emit","event":"api-session/status",…}
{"type":"waterfall","event":"user-questions/request","eventId":"4415925f-…","agentId":"session-f5fa6d5a-…","requestKeys":["questions"]}
--- answers (1) ---
(answered user-questions/request eventId=4415925f-… outcome={"kind":"rejected","error":{"name":"dsh-cli/event-rejected","message":"rejected by the dsh-cli waterfall probe (automated protocol check)","code":"dsh-cli/waterfall-probe"}})
--- session history after the probe (3 tool/approval record(s)) ---
2 approval/policy {"policy":"never"}
17 tool/call {"callId":"call_00_ET_…","name":"ask_user_question",…}
18 tool/result {"…","content":[{"type":"text","text":"Error: rejected by the dsh-cli waterfall probe (automated protocol check)"}],"isError":true}
OBSERVED 1 waterfall frame(s) and 1 $events/result answer(s) on the live Host.
```

The `tool/result` at seq 18 carrying our rejection message is the proof that the
Host was *waiting* for the answer and accepted ours: the `$events/result` outcome
`{kind:'rejected',error:{name,message,code}}` round-tripped into the tool call.
`--answer` is not required for the watch itself, so `events feed` without it stays
the read-only consumer it always was.

## Known deviations (已知偏差)

Accumulated from all rounds. "Contract" is `dispatch/PROTOCOL-CONTRACT.md`.
Rows 1–20 are the CLI/interface layer; rows 21–44 are the Phase-A/B minimal Host;
rows 45+ are Phase C (each one says what it supersedes).

| # | Contract says | Live Host / this CLI actually does |
|---|---|---|
| 1 | §5.1 `session/create` takes `{workspaceId?,cwd?,sessionId?,agentPreset?}` | The descriptor also **accepts** `title` but silently ignores it (the session stays blank/untitled). `sessions create --title` therefore does `session/create` + `session/rename`. |
| 2 | §5.1 `session/modelCatalog` returns `ModelCatalog{groups,default,failures}` | Live value is a superset: it adds a top-level `routableProviders` array and per-model `reasoning.efforts`/`defaultEffort` (`failures` is present but empty). |
| 3 | §5.1 `session/wait` `timeoutMs?` (no constraint stated) | `timeoutMs:0` is rejected with `gateway/bad-request` ("timeoutMs must be a positive supported timer delay"); omitting it means "wait until the session settles". |
| 4 | §6 lists `session/wait-timeout` as an error code | A bounded `session/wait` that elapses returns **success** `{reason:'timeout',…}`. The CLI maps that reason to exit 7 itself. |
| 5 | §5.1 `session/projections` → `{kind:'sequenced'|'migration-required'}|null` | Live returns `{kind:'sequenced',asOfSeq,values:{…}}` — the projection values are inlined in the same value. `raw session/projections` shows it verbatim. |
| 6 | §8 step 11 `remoteAccess/follow` baseline `{type:'baseline',owner:true,grants:…}` | Live baseline is `{type:'baseline',owner:true}` — no `grants` field. |
| 7 | §5.1 `session/control` has no documented arguments | Confirmed: it accepts **no** `request` wrapper. Sending `{request:{}}` fails with `gateway/arguments-invalid`; `payload.args` must be `{}`. Its `projection` frames are Host-wide, one per changed session, keyed by `sessionId`+`seq`. |
| 8 | §7 `SessionState.queue` may be `null` | Live returns `[]` for an idle session. The CLI prints `queue=-` unless the Host really sends an array (so `-` is the "unknown", never a fake `0`). |
| 9 | No resume cursor exists on `session/follow` (§5.1 `request{address,activate?,assistantStream?,maxMessages?,turnWindow?}`) | The CLI synthesises resume: snapshot records are filtered to `seq>lastSeq` (tagged `resumedFrom`) and the gap is backfilled through `session/wait {afterSeq}`. Contract-level gap: a follow resume needs either an `afterSeq` argument or a `session/events` forward page (`session/events` only pages backwards via `beforeSeq`). |
| 10 | §4 lists `end` as the normal terminator | A TCP/WS drop without `end` is indistinguishable from a clean end unless the client tracks it. `client.mjs` treats it as `cli/network`, which is what makes reconnect possible. A consumer that relied on "iteration ended = Host ended" must check the thrown error instead. |
| 11 | §1 v2 API cookie via `GET /connect` | Only the v1 browser cookie is implemented; it is accepted by both `/api/*` and `/api/remote.mux`. |
| 12 | WebSocket cookie auth | Relies on the runtime accepting `{ headers }` in the `WebSocket` constructor (Node 22+/undici, Bun). `DshClient.createSocket` is the seam for other runtimes. |
| 13 | `$events` (§4) | Confirmed as documented: first frame `{type:'ready',clientId,host:{home}}`, `payload.args` must be exactly `{}`, and only an **owner** Peer can answer a waterfall. `host info` uses the ready frame because no `host/*` namespace exists (§0). |
| 14 | §5.2 lists 11 `workspace` methods including `follow*`, and §9 implies a `workspace.list` shape | There is **no `workspace/list`** in the 224-endpoint inventory. The read model is `workspace/follow`'s `{type:'baseline',value:{items,archivedSessionIds,pinnedSessionIds}}`, which `workspaces` reads and `workspaces watch` holds. |
| 15 | §4: the waterfall answer is `POST /api/$events/result` with `payload={args:{clientId,eventId,outcome}}` | Confirmed, with two live details: the call answers `{ok:true,value:undefined}` (so `--json` prints `null`), and the result is **delivered to every answer-capable client**: the first `{kind:'result'}` or `{kind:'rejected'}` settles the Host waterfall for all of them, while `{kind:'next'}` only settles once no delivery remains (so a desktop UI that is also connected keeps a delegated waterfall open). |
| 16 | §8 step 4: unimplemented endpoints answer `gateway/method-unavailable` | An **unrouted** endpoint (`POST /api/nope/nothing`) answers a bare HTTP 404 with a plain-text body, before any envelope exists. `raw` maps that to `gateway/not-found` (exit 4) instead of the documented exit 9; `raw --list` is how you avoid guessing. |
| 17 | §9's CLI mapping names `events.watch` for the `$events` stream | In this CLI `events watch` is `session/control` (§8 step 7) and the `$events` consumer is `events feed` (alias `$events`). Both semantics are kept rather than renaming a shipped command. |
| 18 | §5.1 `session/observeState` frames `state*` | Each frame is a **complete `SessionState` with no `type` discriminator** (not `{type:'state',…}`). `frameLine` therefore renders a frame with `cursor`+`active`+`running` as a state line. `observeProjections`/`observeEvent` do start with `{type:'ready'}` and have no baseline. |
| 19 | §7 `WorkspaceView` (no field list given) | Live `WorkspaceView` is `{workspaceId,path,title,sessionIds,createdAt,updatedAt}` with ISO-string timestamps (not epoch millis like `SessionSummary.updatedAt`), which is why `workspaces` prints them verbatim. |
| 20 | §5.2: 224 endpoints, `invocation.kind` all `direct` | `src/endpoints.mjs` is a generated snapshot of that inventory (0.2.2-rc.5), used only by `raw --list`. It is discoverability data, not a capability probe: a different build can still be driven with `raw`, and an endpoint present in the list can still 404 on a Host that did not load its package. |
| 21 | §1 cookie `dsh-auth-<b64url(sha256(authority))>`, signed v1 value bound to the authority | The Phase-A Host mints its own `dsh-host-auth` cookie: `v1.<b64url(payload)>.<HMAC-SHA256>`, no authority binding, 24h lifetime. It is accepted by this Host's `/api/*` and mux upgrade, but it is meaningless to the real Host (and the real Host's cookie is never accepted by Phase A). |
| 22 | §1 v2 API credential via `GET /connect?token=&interactions=` → `302` + `v2` cookie with `id:PeerId` | Phase A answers `302 ./api/remote.mux` + the same browser cookie; there is no v2 Peer credential, no owner/grant model, and only the browser-cookie flow is exercised. |
| 23 | §3 the Host composes `__DSH_BOOT__` from its own loaded client modules | Phase A serves the **upstream-injected** index HTML verbatim (it already carries `<base href="./">` and origin-relative boot URLs) and reads non-plugin static files from the official `dist/` inside `app.asar`. If the upstream index cannot be fetched, the last good/cached copy is served; there is no local module composition. |
| 24 | §8 step 4: unimplemented endpoints answer `gateway/method-unavailable` | Phase A answers that code from its **own allowlist** (A-tier + boot-compat), before touching the upstream Host. A real Host implements many of these endpoints, so the code means "this proxy did not implement it", not "the package is not loaded". (This is the deliberate A-tier behaviour; it also papers over live deviation #16.) |
| 25 | §4: any stream endpoint can be opened | Phase A refuses streams outside `session/follow`, `session/control`, `workspace/follow`, `remoteAccess/follow`, `$events` with a mux `{type:'error',code:'gateway/method-unavailable'}`. In the captured run `account/watch`, `terminal/watch` and `job/list` were refused; the official UI degrades (notifications/terminal/jobs panels stay empty) while the conversation path works. |
| 26 | §4: frames are `open/item/end/cancel` ↔ `item/error/end`, one socket multiplexes streams | The relay re-encodes frames through `MuxSocket` (one browser socket = one upstream socket) instead of byte-piping: browser `open` → `MuxSocket.openStream`, upstream items/errors/ends → browser frames keyed by the browser's `streamId`. `MuxSocket` gained `sendItem/sendEnd/sendCancel` + an `opened` milestone for the uplink; `permessage-deflate` is not negotiated with the browser (upstream undici still negotiates its own). |
| 27 | §6 errors are `<namespace>/<slug>` with `{code,message,details}` | Upstream errors pass through verbatim. Failures of this proxy use a `host/` prefix the real Host never emits: `host/upstream-auth`, `host/upstream-forbidden`, `host/upstream-unreachable`, `host/upstream-timeout`, `host/upstream-disconnected`, `host/proxy-failure`, `host/uplink-after-end`, `host/malformed-frame`. |
| 28 | — (no such routes) | Phase A adds two non-official introspection routes: `GET /__host/health` (public) and `GET /__host/stats` (cookie). The official UI never calls them; they are how the acceptance captures deliverable #4. |
| 29 | §8/§9 imply the sidebar lists the Host's sessions | The official sidebar does **not** render `session/list` directly: it renders the workspace tree (`workspace/follow` baseline), hides archived sessions and applies a 5-row watermark per group (`SESSION_WATERMARK_BASE` in `dsh-client-ui-workspace`). In the captured run `session/list` = 187 but the sidebar rendered 21 rows; the real Host UI renders the same subset. Phase A's ">=100 sessions" acceptance is therefore asserted at the protocol level (`session/list` count and id set), and every rendered row is checked to be a member of that list. |
| 30 | §5.1 `session/create` takes `{workspaceId?,cwd?,sessionId?,agentPreset?}` | Live Host rejects both `workspaceId` and `cwd` together: `gateway/bad-request` "session.create accepts workspaceId or cwd, not both" (observed). Phase A forwards the rejection unchanged; `test/host-a-ui.mjs` creates its test session with `workspaceId` only. |
| 31 | §1 trust fence: Host/Origin allowlist, 403 before cookie | Phase A has no trust fence: it binds `127.0.0.1` only and authenticates its own cookie. Any loopback process that knows the printed token can authenticate. |
| 32 | §2 static: index carries no cache headers; assets have weak ETag + `no-cache` + `If-None-Match` → 304 | Mirrored for the files Phase A serves from `dist/`; no `Range` support and no gzip/br variants. `/plugins/*` and everything outside the dist are proxied byte-for-byte (headers included). |
| 33 | §4 Host sends WebSocket Ping heartbeats | Phase A does not ping the browser. The upstream Host's pings are handled and answered by undici inside `MuxSocket`, so they are neither forwarded nor needed; an idle browser socket stays open because nothing terminates it. |
| 34 | §1 launch token is per-process and printed only in the `dsh web:` URL | `bin/dsh-host.mjs` prints the token (and the ready-to-open `/?token=` URL) at startup on purpose. It lives only in memory and dies with the process. |
| 35 | §3 the Host composes its own boot document | Phase B serves the **cached upstream** boot document, not a locally composed one: it needs the official `__DSH_BOOT__` plugin list, and only that. The plugin *bundles* are cached too (85 in the captured run), including the `client-modules` preload script that is **not** in the boot entry list. |
| 36 | §8 step 4: unimplemented endpoints answer `gateway/method-unavailable` | Phase B keeps Phase A's allowlist, so `commands/list`, `skills/list`, `llm/listProviders`, `schedule/catalog`, `dynamicCordisRunner/*` (and the blocked streams `account/watch`, `terminal/watch`, `job/list`) still answer `gateway/method-unavailable` even though the real Host implements them. The official UI degrades those panels. |
| 37 | §6 error taxonomy has no "host unavailable" code | Phase B answers `host/upstream-unavailable` for upstream-bound calls with no reachable Agent Host, and **renamed** Phase A's `host/upstream-unreachable` to it. `host/upstream-disconnected` remains for a relayed stream that drops mid-flight. |
| 38 | §5.1 `settings/describe` takes no arguments | The real Host rejects a `{request:{}}` wrapper with `gateway/arguments-invalid`; the Phase-B cache is filled with `{}` and the local answer ignores a wrapper instead of rejecting it (more forgiving than the real Host). |
| 39 | §5.1 `credentials/describe` is `refs`-only | Observed args are `{refs:["DEEPSEEK_API_KEY"]}` (three times per boot). Phase B caches with `masked: null`; the real Host returns a masked fingerprint. |
| 40 | — (no such behaviour) | Phase B's `session/control` and `session/follow` are **local stream objects** that still forward upstream content: the opening `baseline`/`snapshot` is guaranteed (synthesized locally if the source ever opens otherwise), `projection`/`event`/`assistant-stream` frames pass through. Offline they error rather than replay a cache. |
| 41 | §5.2 `workspace/follow` increments | Phase B implements all six frame shapes (`baseline`, `replace`, `upsert`, `remove`, `order`, `archived`, `pinned`) taken from `dsh-api-workspace-controller/client.js`; only `baseline` is exercised by the official UI in this round. The `order` frame is always the complete ordered id list, not a partial delta. |
| 42 | — (no such routes) | Phase B adds two non-official cookie-protected routes: `POST /__host/sync` (re-run the upstream→disk sync) and `POST /__host/registry/op` (apply one registry mutation and observe its increment frame). The official UI never calls them; `host-b-smoke` uses the second to prove the local frame family without a workspace-mutating UI. |
| 43 | §1/§8: session rows are Host data | Offline the official sidebar is complete (workspace groups expand to the locally indexed session rows) but selecting a session cannot open it: `session/follow` answers `host/upstream-unavailable`, so the conversation panel shows the failure instead of history. That is the deliberate boundary of this round. |
| 44 | — (no such budget) | The one-shot sync fetches the shell + 85 plugin bundles; with a warm state directory the offline start is instant, but the first online start pays that download (a few seconds over loopback). `--no-sync` skips it and serves whatever was already cached. |
| 45 | §3 the Host composes `__DSH_BOOT__` from its own loaded client modules | Phase C **does** compose it locally (supersedes #23/#35): the module table is a checked-in fixture (`fixtures/host-c/client-modules.json`, 82 modules/3 batches) and the bundles are read live from `app.asar`. A DSH upgrade that adds/removes/renames plugins requires `npm run fixture:host-c`; installed-package *content* never goes stale. |
| 46 | §8 step 9: `session/prompt` produces `turn/start` → `user/message` → `assistant/message` → `turn/end`; content may be fixed | Confirmed and implemented, but the local reply is a deterministic `【本地回显】<prompt>` (180 ms fake delay, no model, no tools, no `assistant-stream` chunks). It is a protocol-complete turn, not an Agent turn. |
| 47 | §1/§8: the Host's Session log is authoritative | A locally-owned Session is never forwarded again; an index-only Session opened offline becomes locally owned on first touch and starts a new local log. Its real history is **not** replayed, and after the upstream comes back the two logs are separate (supersedes #43's failure mode with an honest empty snapshot). |
| 48 | §5.2 `workspace/*` writes are Host-side | Phase C's writes are **local only**: they update the registry and emit the increment frames (the UI reacts), but the upstream Host is not told. `POST /__host/sync` (or a restart with sync enabled) replaces the registry from the upstream, so an explicit sync is a deliberate reset. |
| 49 | §5.1 `settings/mutate`, `settings/update`, `settings/replace` | Forwarded to the real Host when it is reachable; offline the local overlay applies the official set/unset path edits and answers the namespace view. `settings/describe` forces `writable/hasDocument=true` and merges the overlay; the overlay is never uploaded later, and the schema/value of a namespace with no cached upstream document is a minimal `{type:'object',dict:{}}`. |
| 50 | §2/§5.2 the panels are backed by Host data | Phase C's `commands/list`, `skills/list`, `llm/*`, `schedule/catalog`, `dynamicCordisRunner/*` and the account/terminal/job watches return **static catalogues** with the live shapes (captured by `test/probe-host-c.mjs`). They render and never `method-unavailable` (supersedes #36), but their semantics are inert: a command becomes a chat message, the lists are empty. |
| 51 | §5.2 `pluginInventory/list`, `pluginManager/listPlugins`, `listBundles` | The inventory is one row per boot client module (82) with `managementAvailable:true`; `listBundles` invents a single `host-c/local-client-modules` bundle wrapping those rows. The real Host reports ~220 profile rows, 24 bundles and per-preset rows; install/enable/disable are inert (`readOnlyReason:'management-required'`). |
| 52 | §1/§4 boot revisions | The fixture's entry/batch `rev` values are the upstream Host's own. A `POST /__host/hmr/rebuild` computes a new rev as the first 12 hex of SHA-1 over the bundle bytes, which is *not* the upstream's rev scheme (the shell only needs an opaque, unique string). |
| 53 | HMR is a Host file watcher | Phase C's HMR channel is `GET /plugins/events` SSE as documented, but rebuilds are driven by the non-official `POST /__host/hmr/rebuild` (and `hmr/graph`), not by watching files: `app.asar` is immutable and a profile-package watcher belongs to a dev-server mode. |
| 54 | — (no such routes) | Phase C adds non-official cookie-protected routes `GET /__host/modules`, `POST /__host/hmr/rebuild`, `POST /__host/hmr/graph`, and non-official response headers `x-host-module`/`x-host-modules` on combo bundles. The official UI never calls them. |
| 55 | §1 v1 cookie: `dsh-auth-<b64url(sha256(authority))>`, v1 payload bound to the authority, persistent secret | Implemented as documented (HTTP `host:port`, HTTPS `origin`, `{version,authority,issuedAt,expiresAt}`, HMAC-SHA256, `Max-Age`/`Expires`/`HttpOnly`/`SameSite=Strict`, 24 h, `auth-secret` persisted in the state dir). Differences: the secret lives in the state dir rather than the real `client-connection/browser-session` credential store, and the legacy `dsh-host-auth` alias is still minted (same value) for the Phase-A/B harness. Supersedes #21. |
| 56 | §1 v2 API credential + Peer model | `GET /connect?token=` with `interactions=answer` or `none` mints the v2 cookie (`{version:2,id:'peer-<uuid>'}`) and a Peer owns at most one mux socket (`409` on the second). But the Peer has no real lifecycle (no dispose on identity loss), the `interactions` declaration is not enforced on waterfall answers, and every minted Peer is `owner`. Supersedes #22. |
| 57 | §1 trust fence executed before the cookie | Implemented (`api-request-trust.ts` semantics): Host must be loopback / bind literal / `--trusted-host`, `Sec-Fetch-Site: cross-site` refused, an attached Origin must equal the request authority, rejection is `403 forbidden` before auth. No persistence/UI for the allowlist (env + flags only). Supersedes #31. |
| 58 | §4 mux heartbeat + `permessage-deflate` | Implemented: Ping every 2 s, terminate after two quiet periods, `permessage-deflate; server_no_context_takeover; client_no_context_takeover`, downstream frames ≥1024 chars compressed (RSV1), inbound compressed messages inflated. No backpressure budget (same as Phase A), and the heartbeat can be disabled with `--no-heartbeat`. Supersedes #33 and the deflate half of #26. |
| 59 | §2 static `Range`/gzip | Implemented for dist assets and composed bundle responses: single-range `206` + `content-range`, `416` for an unsatisfiable range, `HEAD`, `accept-ranges: bytes`, gzip for text types when accepted (`vary: accept-encoding`). `If-Range` is not implemented, ranged responses are not gzipped, and the index stays `no-store` without an ETag. Supersedes #32. |
| 60 | §5.1 `session/wait` waits for work | The local pipeline's `wait` returns as soon as the turn is idle (it never blocks on a model); a bounded `timeoutMs` therefore almost always answers `idle`, and the local queue is always `[]` (no steering/queue semantics). |
| 61 | §5.1 `session/events` paging | Local `hasMore` is computed from the filtered page (`events.length < log.length`), so `hasMore` can be true without an older page boundary; `cursor` is the newest seq, as on the real Host. |
| 62 | §4 `$events` carries Host events | The local `$events` emits only `api-session/added` (on local create/update); it forwards upstream `emit`/`waterfall` frames when reachable and keeps the channel open when not. `$events/result` is accepted as a no-op offline (there is no local waterfall to answer). |
| 63 | §4 `session/follow` carries `assistant-stream` | The local snapshot includes the required `assistantStream:{revision:0}` baseline, but no live chunks are emitted (the local turn commits one `assistant/message`). If a future local model adapter streams, revision increments must follow the official rule. |
| 64 | §2 method-unavailable is the only unknown answer | Every panel endpoint the official shell calls is implemented, so the UI sees no `method-unavailable` during the captured flows. Endpoints outside the Phase-C allowlist still answer it (`session/observeState` is the stream the A-smoke now uses to prove that path). |

## Known limits

- `history` intentionally prints only message-ish events; the full record page is
  available verbatim with `--json`.
- `follow`'s output is a CLI-level transform of the wire: reconnect snapshots are
  rewritten (records filtered, `resumedFrom` added) and backfilled records are
  emitted as `{type:'event',event}` frames. `--jsonl` therefore is not a byte
  dump of mux frames; it is a normalised frame stream.
- `follow a b c` adds `sessionId`/`streamId` tags to every frame and makes
  `--max-frames` a shared budget; that is CLI bookkeeping, not wire data.
- `assistant-stream` frames cannot be deduplicated after a reconnect (they carry
  no log seq); a resume suppresses snapshot records and events only.
- `session/control` and `remoteAccess/follow` have no documented `end`; both
  commands are meant to be stopped by SIGINT, `--max-frames` or `--idle-timeout`.
- `raw` does no result-shape validation by design: it is the escape hatch, so a
  success exit only means the Host answered `{ok:true,value}`. Use a dedicated
  command when you want the shape asserted.
- `events feed --answer` answers *every* waterfall with the same outcome. It is a
  protocol probe / automation valve, not a policy engine: `--answer allow`
  would happily allow a second approval too. Stop it with `--max-frames` or
  SIGINT when you only want one answer.
- `test/probe-waterfall.mjs` depends on a real model turn calling
  `ask_user_question`; the script exits 7 with `未观测到 watercall` when the model
  does not comply, which is a probe limitation, not a protocol failure.
- Phase A is a **proxy**, not an implementation: it cannot serve the shell when
  the upstream Host is down (except for the already-fetched index/html and the
  local dist assets), and every A-tier call still costs a round trip to the real
  Host. `/__host/stats` is process-local and resets on restart.
- Phase B's local state is a **cache + index**, not a second Agent Host: with the
  upstream down the UI browses history rows but cannot open a conversation,
  create a session or prompt. The turn pipeline (model calls, tool execution,
  event log compaction) still belongs to the real Host.
- The Phase-B state directory holds the session index (titles, cwds, timestamps)
  and the redacted settings document. It is atomically written and `0600`, but
  it is *not* encrypted; treat `~/.dsh-ports/host-b/` as private as the
  credential jar.
- `settings/describe` is cached with a 60 s TTL and refreshed in the background;
  a settings change made elsewhere can therefore lag by up to a minute. There is
  no invalidation push (the real Host has none either; it re-reads on demand).
- Phase B has no `workspace/*` write methods: `upsert`/`remove`/`order`/
  `archived`/`pinned` frames are emitted for locally applied mutations (session
  creation, and the `/__host/registry/op` driver), not for upstream-driven
  workspace edits, which arrive only on the next sync.
- The offline bootstrap depends on the previous online sync. A brand-new state
  directory with no upstream cannot boot the shell at all (there is no local
  `__DSH_BOOT__` composition yet); the six enumerations and `session/list` still
  answer their shape-correct defaults.
- `test/host-b-smoke.mjs` and `test/host-b-ui.mjs` create real sessions on the
  upstream during phase 1 (3-4 per run, `session-host-b-smoke-*`) because
  `session/create` is exercised end to end; they never prompt or mutate a
  pre-existing/user session.
- Phase A's mux relay has no backpressure budget or idle guard: a browser that
  opens a stream and then goes silent keeps its upstream stream open until the
  socket closes. `session/follow`/`session/control`/`$events` are long-lived by
  design, so this is the same "stop it with the socket" model as the CLI.
- Phase A does not forward browser `item` frames for a stream whose upstream
  `open` has not completed; they are queued and flushed on the `opened`
  milestone, and a stream that fails before `open` drops its queue.
- The headless UI test creates one fresh blank `session-host-a-ui-<runId>`
  session per run (and `test/host-a-smoke.mjs` one `session-host-a-smoke-*`
  session) because the protocol has no delete-session path in the Phase-A set.
  It never prompts a pre-existing/user session.
- The Phase-A UI test depends on the local Chrome path
  (`C:\Program Files\Google\Chrome\Application\chrome.exe`, override with
  `CHROME_PATH`) and on a live upstream Host with a saved cookie; it is an
  acceptance run, not a hermetic CI unit test.
- Phase C's local turn pipeline is a **protocol model**, not an Agent Host: the
  reply is a fixed echo and every local turn costs 180 ms of fake latency. Do not
  benchmark it, and do not expect tools, compaction or model selection to work.
- The Phase-C state directory additionally holds the local turn logs, the settings
  overlay and the cookie-signing secret (`auth-secret`). It is atomically written
  and `0600`, but not encrypted; treat `~/.dsh-ports/host-c/` as private as the
  credential jar.
- `fixtures/host-c/client-modules.json` is a build-time snapshot (~200 KB). The
  four inline plugin bundles make it machine-generation-specific: after upgrading
  DSH, regenerate it, or the composed shell can name modules the install no longer
  has (the registry answers `404` for those, which the module loader reports as a
  failed boot module).
- A locally-owned Session and the upstream Session with the same id can diverge
  after the upstream comes back (two event logs). The UI only ever sees the local
  one; there is no merge.
- Phase-C UI acceptance is still a headless-Chrome run (same local Chrome
  dependency as Phase A) but it needs **no upstream and no cookie**: it starts its
  own Host over a brand-new state directory with `--upstream 127.0.0.1:1`.
- The local settings overlay only stores the user layer. A namespace the cached
  `settings/describe` never described renders with a minimal schema, so its form
  is empty; the first-run notice and ordinary chrome state work because they are
  simple scalar paths.
