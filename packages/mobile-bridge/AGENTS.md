# dsh-mobile-bridge — Agent 入口

## 这是什么

一个 DSH 桌面 bundle，合并原来的 4 个 profile 插件（`mobile-gateway`、`devices`、
`phone-bridge`、`session-link`）：Host 侧 `:17872` 会话网关、`:17873` mesh 身份、
`:17874` 设备中转；客户端侧「设备」面板、两个 Android composer 按钮、`?session=` 深链。
只在 Electron Desktop 进程挂载（`process.versions.electron`）；手机经
`GET /dist/bundle.tgz` 安装它。

## 常用命令

- 测试：`npm test`（= `node --test test/bundle-smoke.mjs test/client-bundle.mjs
  test/platforms.test.mjs test/pairing-revoke.test.mjs`）。**后台 job**。
- 改 `src/client/**` 后重生成客户端 bundle：`npm run build:client`。
- 打进手机 APK：在仓库根跑 `apps\android\scripts\build-apk.ps1`（`pack-bundle.ps1`
  已自动调用）。
- 装机：`dsh plugin --profile desktop add .\dsh-mobile-bridge-0.1.0.tgz`，随后
  **完全退出并重开** Desktop（Host 插件要新进程）。
- 分发端到端：`..\..\apps\android\scripts\e2e-dist.ps1 -Serial emulator-5554`。
- 前台命令 ≤30s；打包/安装/测试用后台 job，`job_output` 用 `wait:false`。

## 禁区

- 不重启桌面 App；客户端改动页面重载即生效，只有 Host 插件改动才需要重启。
- 不提交 `data/`（`token`、`pairing.json`、`devices.json`、`pairing.log`）。
- 不打印 pairing code / token；日志里只允许 `installed (redacted)`。
- 不手工编辑 `lib/client.js`（生成物）：改 `src/client/**` 后 `npm run build:client`。
- 不改 profile 的 `cordis.patch.yml` 历史备份；回滚用备份文件。
- bundle 不使用 `child_process`，不引入 npm 依赖或原生依赖。
- 不删旧 `data/`：首次挂载会把旧 `mobile-gateway`/`devices` 的 token/pairing 迁过来。

## 已知坑

- 网关/设备中转只监听 `127.0.0.1:17872`/`:17874`，`:17873` 是 `0.0.0.0`；模拟器用
  `adb forward tcp:17872`、`tcp:17873`、`tcp:17874`。
- 桌面 profile 的 `--dump-config` 被 Electron 独占，运行中的 App 不能用来验证组合；
  用临时 profile。
- `dsh plugin install` 只是 pnpm 安装/修复；新增并启用 bundle 用 `add`。
- 升级安装前先完全退出 Desktop：运行中会占用 `node_modules`，`add` 会失败。
- `webRoot`/`./web/dist` 只在 `desktopUiProxy:false` 时使用；bundle 不带 SPA，别设错。
- 设备发现依赖 EasyTier mesh；真机可达 `10.144.0.0/24`，模拟器只能靠 `adb forward`。
- 改完插件/Host 代码**必须部署**才算完成：`src`/`lib` → 逐个文件复制到
  `~/.dsh/profiles/desktop/plugins/mobile-bridge/`（按文件复制，别整目录递归，否则出现
  `lib/lib`）→ `plugin_manager` disable/enable 热重载 → 核对部署副本的 mtime 与关键字符串。
  只改源码、只跑 `npm test` 都不算生效；已连续两轮「代码对但没部署」，用户以为没改。
- **设备 id 是持久随机 UUID，不是主机名派生**：首次启动生成 `<dataDir>/identity.json`
  （0600，只读），`id` 由它决定；`name` 只是显示名（默认 `hostname()`，可被 `peersName`
  覆盖）。所以两台机器同 name/同 hostname 但不同 `dataDir` 是**两个**设备；改 name 不换 id；
  删/换 `identity.json` 等于换新设备，手机要重新配对。**分发 patch 里绝不能写死
  `peersName`**：历史版本写过 `peersName: yixin`，每台装完都自报 yixin，id 又由 name 派生，
  于是所有电脑同一个 id，手机按 id 去重只显示一台（本 bug 的根因）。旧 id
  `desktop-<name>-<hash>` 的配对记录会按「名字+地址」迁移到新 UUID；映射不了的会在
  `GET /peers/api/devices` 的 `identityMigration.needsRepair` 和 `peers.log` 里明确报
  「需要重新配对」，不会静默丢。

- 配对设备请求 /api/* 时不能用设备 Bearer 直接转发官方 shell（官方只认绑定 host:port 的 cookie）：网关要先换 operator cookie、去掉 authorization 再转发，门禁仍在代理之前判定。详见根 AGENTS.md。
