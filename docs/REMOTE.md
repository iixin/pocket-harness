# 远程电脑（SSH）

手机是控制器。`device_*` 操作**这台手机**（Shizuku / 无障碍），`remote_*` 操作**另一台电脑**
（普通 SSH）。远端不需要安装本项目、不需要 agent、不需要开放额外端口。

## 工具

| 工具 | 作用 |
|---|---|
| `remote_machines` | 列出配置的电脑，以及凭据/主机密钥/TCP 可达状态 |
| `remote_exec` | 执行一条命令，返回 stdout / stderr / exit code |
| `remote_read` | 经 SFTP 读远端文件（有上限） |
| `remote_write` | 经 SFTP 覆盖写远端文件（有上限） |
| `remote_list` | 经 SFTP 列远端目录 |

单次输出截断到 8 KiB（保留头尾并标注），单文件读写上限 512 KiB。所有失败都给出原因和下一步
（检查地址/端口、凭据、主机密钥、或确认远端 sshd 已启动）。

## 配置从哪里来

App 把「远程电脑（SSH）」设置存成 Keystore 加密的 `sshMachines` JSON，经 JNI 交给 Host；
Host 启动 kernel 时用 `RemoteConfig::from_settings` 解析。形状：

```jsonc
{
  "strictHostKeys": false,
  "machines": [
    {
      "id": "build-box",
      "name": "Build Box",
      "user": "dev",
      "current": true,
      "workspace": "~/work",
      "hosts": [
        { "host": "10.144.0.12", "port": 22 },
        { "host": "build-box.lan", "port": 22 }
      ],
      "keyRef": "build-box.key",        // 相对 secrets 目录
      "passwordRef": ""                  // 与 keyRef 二选一
    }
  ]
}
```

- `id` / `name` 用于工具参数 `machine`；不传时用 `current`，否则第一台。
- 私钥与密码**只**存在于 App 私有 `.secrets/` 目录，Host 按需读取，不缓存明文、不返回、不打印。
- Host 密钥按 TOFU：首次连接记录指纹，之后不一致直接拒绝。`strictHostKeys: true` 时未知主机
  也拒绝。已知主机文件由 `known_hosts_for(state_dir)` 决定位置。
- 畸形 JSON 退化为「没有配置的电脑」，不会阻止 Host 启动。

## 示例

```text
remote_machines {}
→ build-box (10.144.0.12:22) 可达，主机密钥已记录，凭据：key build-box.key

remote_exec {"machine": "build-box", "command": "git status --short && cargo test -q"}
→ 退出码 0；stdout/stderr 截断到 8 KiB
```

手工冒烟（不随 App 发布）：

```powershell
cd crates
cargo run --offline --example remote_smoke -- <machines.json> <secrets-dir>
```

## 安全边界

- Host 不应绑定非 loopback 地址；`remote_*` 的能力等同于本机用户的 SSH 客户端。
- 工具输出会进入事件日志，因此输出里不会包含密钥；命令本身由模型给出，日志按会话留存。
- 连接失败、主机密钥变化、权限不足都走可读错误，不静默重试成死循环。
- 端口转发/跳板属于后续工作；当前只覆盖 exec 与 SFTP 五个工具。
