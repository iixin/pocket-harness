# Round 6：同一台 Mac 在手机「设备」里出现两次（UUID → UUID 迁移）

## 现象

真机 `3B15AJ01UBZ00000`（PLK110，EasyTier `10.144.0.3`）的 `/peers/api/devices` 里，
同一台 Mac（`10.144.0.250:17873`）出现两行：

```text
80426693-…  MSXs-MacBook-Air.local  10.144.0.250:17873  paired=true  online=false  ← 旧配对记录
bfac0b3b-…  MSXs-MacBook-Air.local  10.144.0.250:17873  paired=false online=true   ← Mac 当前 identity.json 的 id
```

## 根因

Mac 的持久 id 变过一次：先有 `80426693-…`，之后持久化修复（round 5）生成了 `bfac0b3b-…`。
手机 `files/rhost/peers.json` 里仍留着 `80426693-…` 的配对行（带 token），而扫描只能看到
`bfac0b3b-…`，于是：

- 在线行按 id 找不到配对 → `paired=false`；
- 旧配对行没人应答 → 作为 `source=stored` 的离线行继续列出；
- 两行 `baseUrl` 相同、id 不同，`devices()` 既没合并也没告警。

round 5 的迁移只处理 `desktop-<name>-<hash>` → UUID，**没有覆盖「UUID → UUID」**：两个 id
都是 UUID，名字和地址也都相同，唯一能证明「同一台机器」的事实就是 `host:port` 没变。

## 改法

### 1. 手机 Host：`crates/crates/host/src/peers.rs`

`devices()` 的扫描合并阶段现在跑两步迁移（`migrate_pair_identities`）：

1. `remap_legacy_pairs`：round 5 的 `desktop-*` → UUID（不变）；
2. `merge_same_address_pairs`（新）：按 **`host:port`** 把 `found` 里的在线身份与
   `peers.json` 里同地址的其它 id 配对行分组：
   - 该地址只有 **一个** 在线 id，其余同地址行是配对的旧身份 →
     把旧行 token 迁到在线 id（`adopt_identity`，在线行已存在时只补空字段，
     即“后写的更新”），删除旧行，落盘 `peers.json`（0600 原子写），
     日志 `[peers] identity migrated id=old→new addr=…`（`peers.log` + stderr/logcat）；
   - 同地址 **两个都在线** → 两条都保留，行上 `identityConflict:true` +
     `addressConflict:true`（面板显示「地址冲突」），一个 token 都不动；
   - 无法判定归属（旧行 name 与占用该地址的身份不一致）→ 旧行保留、标
     `needsRepair:true`，`identityMigration.needsRepair[{id,name,reason}]` 说明原因，
     绝不删行、绝不猜 token。
3. 行级标记：`device_json` 现在恒定带 `identityConflict/addressConflict/needsRepair`，
   由 `devices()` 统一改写（`addressKey` 仍是 `id@host:port`，同 id 多地址行为不变）。

同 id 多地址（NAT/多网卡、`adb reverse` 回环）**仍然**是每个地址一行 + `identityConflict`，
本轮没有改它的语义。

### 2. 桌面面板：`packages/mobile-bridge`

- `lib/devices/scan.js`：抽出 `markIdentityConflicts()`，同地址出现多个 id 时同时标
  `addressConflict`（并兼容地也标 `identityConflict`）。
- `lib/devices/identity-merge.js`（新）：`mergeSameAddressStore()` 用同一套规则把
  `data/devices.json` 里同地址的旧 id 行折到在线 id（token 迁移、落盘、日志同手机），
  无法归属 → `needsRepair` 保留。
- `lib/devices/server.js`：`collectDevices()` 先跑合并再出行；行上带
  `addressConflict/needsRepair`；`/mesh/api/devices` 与 `/mesh/api/scan` 返回
  `identityMigration{remapped,needsRepair}`。
- UI：手机面板（`packages/peers-panel`）与桌面面板（`src/client/devices.js`）显示
  「地址冲突 / 身份冲突 / 需要重新配对」徽标，行 key 改用 `addressKey`。

## 单测

- `crates/host/src/peers.rs` 新增 3 个：
  `a_second_identity_at_one_address_adopts_the_old_token`（合并 + token + `peers.json` +
  日志行）、`two_online_identities_at_one_address_are_flagged_as_an_address_conflict`、
  `an_unattributable_same_address_row_is_flagged_not_deleted`。
- `packages/mobile-bridge/test/identity-merge.test.mjs` 新增 7 个：合并/保留新 token/
  两个在线冲突/无法归属/scan 冲突标记/桌面面板 e2e/id 地址解析。
- `cargo test -p dsh-host`：**101 + 19** 全过；`npm test`（mobile-bridge）：**44** 全过。

## 验收

### 1. 手机扫描：Mac 只出现一条，共 2 条

改前（旧 Host，`/peers/api/devices`，3 行）：

```
80426693-ab66-402b-b70a-3b4c122d11d6  10.144.0.250:17873  paired=true  online=false  source=stored
95ffb4ac-0206-4fc6-bd18-139bdf0e124c  10.144.0.2:17873    paired=true  online=true   source=mesh   (yixin)
bfac0b3b-4c88-4e23-8bc9-16d8c25b2147  10.144.0.250:17873  paired=false online=true   source=mesh   (Mac 当前 id)
```

改后（新 APK 装好并重启后，第一次 `GET /peers/api/devices`）：

```json
{"cached":false,"devices":[
 {"addressConflict":false,"addressKey":"95ffb4ac-0206-4fc6-bd18-139bdf0e124c@10.144.0.2:17873",
  "needsRepair":false,"online":true,"paired":true,"name":"yixin","host":"10.144.0.2","port":17873},
 {"addressConflict":false,"addressKey":"bfac0b3b-4c88-4e23-8bc9-16d8c25b2147@10.144.0.250:17873",
  "needsRepair":false,"online":true,"paired":true,"name":"MSXs-MacBook-Air.local","host":"10.144.0.250","port":17873}],
 "identityMigration":{"needsRepair":[],"remapped":[
   {"address":"10.144.0.250:17873","from":"80426693-ab66-402b-b70a-3b4c122d11d6",
    "name":"MSXs-MacBook-Air.local","to":"bfac0b3b-4c88-4e23-8bc9-16d8c25b2147"}]},
 "scannedAt":1797058948147,"selfId":"dsh-android-9d8cfa22b6b3"}
```

→ **2 条**：Mac 只剩 `bfac0b3b-…`（`paired=true, online=true`），yixin 一条。面板「我的设备 **2 台**」，
Mac 行显示「在线 / 已配对」。

### 2. 迁移落盘 + 日志 + 直接点开 Mac

`files/rhost/peers.json`（token 已脱敏）只剩两条，`bfac0b3b-…` **带 token** 且
`paired_at` 沿用旧行的 `1797051366279`：

```json
{"version":1,"devices":{
  "95ffb4ac-…":{"name":"yixin","base_url":"http://10.144.0.2:17873","token":"REDACTED",...},
  "bfac0b3b-…":{"name":"MSXs-MacBook-Air.local","base_url":"http://10.144.0.250:17873",
                "token":"REDACTED","paired_at":1797051366279}}}
```

`files/rhost/peers.log` 末行：

```text
1797058948150 [peers] identity migrated id=80426693-ab66-402b-b70a-3b4c122d11d6→bfac0b3b-4c88-4e23-8bc9-16d8c25b2147 addr=10.144.0.250:17873 name=MSXs-MacBook-Air.local
```

代理（不重新配对）：

```text
GET /peers/api/proxy/bfac0b3b-4c88-4e23-8bc9-16d8c25b2147/api/health
→ HTTP 200  {"ok":true,"value":{"ok":true},"version":"0.1.0"}
```

面板里点 Mac 的「查看界面」直接进到 Mac 自己的官方 UI（标题 `MSXs-MacBook-Air.local`、
`http://10.144.0.250:17873`、徽标「已配对」，工作区 `AI-Tutor` / `PTC 模式`），没有跳配对流程。

### 3. 单测

- `cargo test -p dsh-host`（wslc `rust:slim`）：lib **101 passed**、`tests/protocol.rs`
  **19 passed**，0 failed；其中新增 3 个（见上）。
- `npm test`（`packages/mobile-bridge`）：**44 passed / 0 failed**；其中
  `test/identity-merge.test.mjs` 新增 7 个（合并+token、旧行不覆盖新 token、两个在线 →
  addressConflict、无法归属 → needsRepair 保留、scan 标记、面板 e2e、地址解析）。

### 4. 部署

- **手机**：`apps/android/scripts/build-apk.ps1 -Abi arm64` → `app-debug.apk` 149 MB，
  `assets/dist/bundle.tgz sha256=6902bb8daa7e1ec9c91a02e3c58cce36c2663c73c25751a7b682e4c2bbc8d3a9`
  （与本次 pack 一致，脚本自带校验通过）。签名用的是
  `apps/android/.android/debug.keystore`（SHA-256 `28:14:2F:F7:…:DC:E7:E2:A6`），**与已安装 APK 的
  签名一致**（`dumpsys package` 里 `28142FF7…2A6`），所以直接 `adb install -r` 成功、应用数据保留
  （会话 + `peers.json` 都在），随后 `am force-stop` + `am start` 让新 `.so` 生效。
  面板 bundle 已 `node packages/peers-panel/tools/embed.mjs` 重新嵌入
  `crates/crates/host/assets/client-modules.json`（rev `ac7940f647c4`，解码后含「地址冲突」）。
- **桌面**：`lib/devices/scan.js`、`lib/devices/server.js`、`lib/devices/identity-merge.js`、
  `lib/client.js`、`package.json` 逐文件复制到
  `~/.dsh/profiles/desktop/plugins/mobile-bridge/`（5 个文件 sha256 全一致）→
  `plugin_manager set_plugin include:mobile-bridge` disable→enable（`applied`）→ 验证：
  `/mesh/api/health` uptime 重置、identity `95ffb4ac-…`；`POST /mesh/api/scan` 返回
  `identityMigration{remapped:[],needsRepair:[]}`，行上已有 `addressConflict/needsRepair` 字段，
  手机仍 `paired=true`（桌面 `data/devices.json` 未被误动）。

## 注意

- 迁移只在「同 `host:port` 上恰好一个在线身份」时发生；两个在线身份（真的两个进程，或复制了
  `identity.json`）只会被标 `addressConflict`，**不会**动 token。
- 名字对不上（旧行 name 与占用该地址的身份不一致）→ `needsRepair:true`，行保留、token 保留，
  需要用户重新配对；日志写 `needs re-pairing`。
- 控制授权（`control-policy.json`）是**按 id 的运行时开关**，不在本轮迁移范围内：旧 id 上如果有
  过授权，新 id 默认仍是「未授权」，在面板里重新打开即可（不是令牌，不会丢会话）。
- 分发 patch 里的 `peersName` 仍必须留空（round 5 的教训），本机 profile 的 `peersName: yixin`
  只是本机覆盖。
