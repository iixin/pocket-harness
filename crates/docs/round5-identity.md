# Round 5：设备身份改为持久 UUID（两台电脑只显示一台）

## 现象

手机「设备」面板只显示一台桌面。真机 `3B15AJ01UBZ00000`（PLK110）在线，桌面
`10.144.0.2`；本机起第二个 bundle 实例（同 hostname、同显示名、不同 `dataDir`/端口）后，
手机仍只列出一台。

## 根因

`/api/device` 的 id 由**显示名**派生：

```text
id = desktop-${slug(name)}-${sha1(name)[0..6]}
```

而分发的 `cordis.patch.yml` 写死了 `peersName: yixin`，于是每台装完都自报 `name=yixin`，
id 都是 `desktop-yixin-72ac43`。手机的 `Peers::devices()` 按 id 去重，两台机器塌成一行。
同一个派生规则还有第二个 bug：改主机名/显示名会换 id，旧配对全部作废。

## 设计

| 字段 | 含义 | 来源 |
|---|---|---|
| `id` | 设备身份，永久稳定 | 首次启动生成 UUID v4 → `<dataDir>/identity.json`（0600，原子写，之后只读） |
| `name` | 显示名 | `hostname()`，可被 `peersName` 覆盖；改它不动 id |
| `address` | 地址 | 扫描得到的 `host:port`，**不是**身份 |
| 去重键 | 兜底防撞 | 优先 `id`；同 id 不同 address 视为两台（键 `id@address`）并告警 |

- `lib/device-identity.js`（新）：读写/创建 `identity.json`、按 dataDir 共享实例、旧 id 迁移。
- `peers-identity.js`：`createPeersIdentityServer` 默认 id 来自该文件；保留 `options.id`。
- `devices/identity.js`：自身排除比对持久 id；`identityId` 仍是显式覆盖。
- `devices/scan.js`：结果按 id 归并，冲突时 `addressKey = id@host:port` + `identityConflict:true`。
- `devices/server.js`：面板合并键同步；`resolveDevice/pair` 接受 `addressKey`。
- `gateway.js`：`/peers/api/self` 返回持久 id（与 `/api/device` 一致）。
- `crates/host/src/peers.rs`：`devices()` 同 id 不同地址两行并列 + `addressKey`；旧
  `desktop-*` 配对按名字+地址迁到新 id（`identityMigration.remapped`）；映射不了的进
  `needsRepair` 并写 `peers.log`（明确要求重新配对）；额外扫描目标可来自
  `DSH_PEERS_EXTRA` / `<stateDir>/peers-targets.txt`（模拟器与转发测试用）。
- 分发 patch：删除 `peersName: yixin`，默认回落 `hostname()`；本机 profile 保留 `peersName: yixin`
  作为**本机覆盖**并在注释里写明。

## 验收（真机）

- 改前：两个桌面实例都可达（`10.144.0.2:17873` 与 adb reverse 的 `127.0.0.1:17873`），
  `/api/device` 各自都返回 `id=desktop-yixin-72ac43`；手机 `/peers/api/devices` 只有 1 行。
- 改后：两个实例 → `95ffb4ac-…` / `31826f94-…`，手机列出 **2 台**；每行带 `addressKey`。
- 迁移：手机 `peers.json` 旧键 `desktop-yixin-72ac43` 迁到 `95ffb4ac-…`（name+address
  匹配），token 保留；`identityMigration.remapped` 记录；`/peers/api/proxy/<uuid>/api/health`
  在桌面网关重启前后都是 200。
- `identity.json` 改 name → id 不变；重启网关 id 不变。
- 单测：`packages/mobile-bridge/test/identity.test.mjs`（7）、`peers::tests` 新增 5 个；
  全量 `npm test` 31 通过、`cargo test -p dsh-host` 98 + 19 通过。

## 注意

- 删除/替换 `identity.json` = 换新设备，手机需要重新配对。
- 分发 patch 里不要再写死 `peersName`；那是每台机器同一个名字、同一个 id 的来源。
