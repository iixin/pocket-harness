# dsh-ports — Agent 入口

## 这是什么

零依赖的 DSH Host 协议实现：`src/client.mjs`（HTTP + `/api/remote.mux`）、
`bin/dsh-cli.mjs`（224 端点 CLI）、`bin/dsh-host.mjs` + `src/host/**`（最小兼容 Host；
Phase C 可离线跑官方 shell）。Node 22+，`type: module`，没有 npm 依赖，也没有构建步骤。

## 常用命令

- 起兼容 Host：`node bin/dsh-host.mjs --state-dir ~/.dsh-ports/host-c`；首屏地址是启动时
  打印的 `http://127.0.0.1:17901/?token=<token>`。
- 离线冒烟：`node test/host-c-smoke.mjs`（32 项）；官方 UI：
  `node test/host-c-ui.mjs`（8 项，需要 Chrome）。**后台 job**。
- Phase A/B：`npm run smoke:host-a`、`ui:host-a`、`smoke:host-b`、`ui:host-b`
  （online parity 需要真实 Host；离线跑用 host-c）。
- CLI 冒烟：`node test/cli-smoke.mjs`（约 2.5 分钟；只创建新 session，不改/不删已有会话）。
  **后台 job**。
- 重建 boot fixture：`npm run fixture:host-c`（DSH 升级增删插件后）；
  字节对照 `npm run parity:host-c`。
- 前台命令 ≤30s；长测试用 `run_in_background`，`job_output` 用 `wait:false`。

## 禁区

- 不 `npm install`（零依赖）、不引入第三方包。
- 不重启/不改桌面 DeepSeek Harness；只读它的 `app.asar`。
- 不打印 cookie/token；凭据在 `~/.dsh-ports/creds.json`（0600），`DSH_COOKIE` 只走环境。
- 不删 `~/.dsh-ports/host-*` 状态目录（里面有会话和证据）。
- 不把 `fixtures/host-c/client-modules.json` 当稳定 API；DSH 升级后按上方重建。
- UI 测试固定占用 devtools 端口 9561/9562/9563，不要并行开同一套件。

## 已知坑

- Phase A/B 的 online 断言必须有真 Host；没有时用 `--upstream http://127.0.0.1:1`
  或直接跑 host-c 套件。
- UI 测试找不到 Chrome：设 `CHROME_PATH`；端口冲突时用 `CHROME_DEBUG_PORT`。
- Host 的 trust fence 默认只信 loopback/绑定地址；从别的 host 访问要
  `--trusted-host <host:port>`，否则 `403 forbidden`。
- 端口冲突先换 `--port`，不要杀进程——可能是桌面 App。
- `artifacts/b-probe/`、`artifacts/c-probe/` 含真实会话元数据，按本机调试产物对待，
  不要提交。
- 没有 `workspace/list` 端点；工作区读模型是 `workspace/follow` 的 `baseline` 帧。
- 状态目录默认 `~/.dsh-ports/host-b`（`DSH_HOST_STATE_DIR` 可改）；跨机器复现时显式传
  `--state-dir`。
