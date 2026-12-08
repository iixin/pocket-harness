# 从手机安装 DSH 桌面插件 `dsh-mobile-bridge`

本页由手机上的 DSH Rust Host 直接提供，手机就是分发源，**不需要联网**。

- 插件包：`dsh-mobile-bridge`
- 版本：`0.1.0`
- 文件：`dsh-mobile-bridge-0.1.0.tgz`（83778 字节）
- SHA-256：`cba7c194b9d02dff03c6d5bb7fc422e74807b19004873c401e6c6f6bbf4bc858`
- 支持的 DSH：`>=0.2.2-rc.5 <0.3.0`
- 地址：`http://<phone-mesh-ip>:17875`

---

## 1. 准备

1. **先完全退出 DeepSeek Harness Desktop**（安装会改 profile 的 `node_modules`，
   运行中的进程会占用文件）。装完再重新打开。
2. 这台电脑已安装 **DeepSeek Harness 0.2.2-rc.5 或更新**（`dsh --version`）。
3. 手机与电脑在同一个 EasyTier mesh（默认 `10.144.0.0/24`），手机 App 的
   「本机 Host」已开启。
4. 从手机设置页拿到 **6 位配对码**（只显示在手机上，不要发到聊天里）。

先在电脑上确认能读到清单（**不需要配对**；Windows 的 `curl.exe` 与 macOS/Linux 的 `curl` 参数相同）：

```powershell
curl.exe -fsS http://<phone-mesh-ip>:17875/dist/manifest.json
```

同时可以检查安装指南：

```powershell
curl.exe -fsS http://<phone-mesh-ip>:17875/dist/install.md
```

> 模拟器没有 mesh 时，用 ADB 转发同一端口即可：
> `adb forward tcp:17875 tcp:17875`，然后把 `http://<phone-mesh-ip>:17875` 换成 `http://127.0.0.1:17875`。

## 2. 一条命令拉取 + 校验 + 安装

### Windows（PowerShell 5.1+ / 7+）

把下面整段复制进 PowerShell（只替换一个变量）：

```powershell
$PHONE = 'http://<phone-mesh-ip>:17875'
$PHONE_CODE = Read-Host -AsSecureString '手机配对码'
$PHONE_CODE = [Runtime.InteropServices.Marshal]::PtrToStringAuto(
  [Runtime.InteropServices.Marshal]::SecureStringToBSTR($PHONE_CODE))
$m = Invoke-RestMethod "$PHONE/dist/manifest.json"
curl.exe -fL -H "Authorization: Bearer $PHONE_CODE" -o $m.bundle.file "$PHONE/dist/bundle.tgz"
if ((Get-FileHash ".\$($m.bundle.file)" -Algorithm SHA256).Hash.ToLower() -ne $m.bundle.sha256) {
  throw "sha256 mismatch"
}
dsh plugin --profile desktop add ".\$($m.bundle.file)"
```

### macOS / Linux（bash / zsh）

同样的四步，密码输入不回显；`sha256sum` 不存在时自动用 macOS 自带的
`shasum -a 256`：

```bash
export PHONE='http://<phone-mesh-ip>:17875'
printf '手机配对码: '; read -rs PHONE_CODE; printf '\n'
curl -fL -H "Authorization: Bearer $PHONE_CODE" \
  -o dsh-mobile-bridge-0.1.0.tgz "$PHONE/dist/bundle.tgz"
if command -v sha256sum >/dev/null 2>&1; then
  actual=$(sha256sum dsh-mobile-bridge-0.1.0.tgz | awk '{print $1}')
else
  actual=$(shasum -a 256 dsh-mobile-bridge-0.1.0.tgz | awk '{print $1}')
fi
[ "$actual" = "cba7c194b9d02dff03c6d5bb7fc422e74807b19004873c401e6c6f6bbf4bc858" ] || { echo "sha256 mismatch" >&2; exit 1; }
dsh plugin --profile desktop add ./dsh-mobile-bridge-0.1.0.tgz
```

> macOS / Linux 的 `dsh` 若不在 `PATH` 中，用 Desktop 安装目录里的可执行文件，
> 或先 `export PATH="$PATH:/Applications/DeepSeek Harness.app/Contents/MacOS"`。

下面是同一流程的分步说明。

把配对码放进环境变量（PowerShell 不会把它写进命令历史输出）：

```powershell
$PHONE_CODE = Read-Host -AsSecureString '手机配对码'
$PHONE_CODE = [Runtime.InteropServices.Marshal]::PtrToStringAuto(
  [Runtime.InteropServices.Marshal]::SecureStringToBSTR($PHONE_CODE))
```

macOS / Linux：

```bash
printf '手机配对码: '; read -rs PHONE_CODE; printf '\n'
```

拉取 bundle（未配对会得到 **401**，并且只有 bundle 被拒）：

```powershell
curl.exe -fL -H "Authorization: Bearer $PHONE_CODE" `
  -o dsh-mobile-bridge-0.1.0.tgz http://<phone-mesh-ip>:17875/dist/bundle.tgz
```

```bash
curl -fL -H "Authorization: Bearer $PHONE_CODE" \
  -o dsh-mobile-bridge-0.1.0.tgz http://<phone-mesh-ip>:17875/dist/bundle.tgz
```

校验 SHA-256（必须与上面清单一致）：

```powershell
(Get-FileHash .\dsh-mobile-bridge-0.1.0.tgz -Algorithm SHA256).Hash.ToLower()
# 期望：cba7c194b9d02dff03c6d5bb7fc422e74807b19004873c401e6c6f6bbf4bc858
```

```bash
sha256sum dsh-mobile-bridge-0.1.0.tgz          # Linux
shasum -a 256 dsh-mobile-bridge-0.1.0.tgz      # macOS
# 期望：cba7c194b9d02dff03c6d5bb7fc422e74807b19004873c401e6c6f6bbf4bc858
```

安装到一个 profile（`add` 会同时启用 bundle；不写 `--profile` 时用当前 profile）：

```powershell
dsh plugin --profile desktop add .\dsh-mobile-bridge-0.1.0.tgz
```

```bash
dsh plugin --profile desktop add ./dsh-mobile-bridge-0.1.0.tgz
```

安装完成后**完全退出并重新打开** DeepSeek Harness Desktop（新的 Host 插件需要新进程）。
确认 bundle 已经被组合进 profile：

```powershell
dsh --profile desktop --dump-config | Select-String dsh-mobile-bridge
```

> `dsh plugin install` 只负责按 `package.json` 安装/修复依赖（例如手工解包后
> `node_modules` 损坏）。要新增并启用这个 bundle，请用上面的 `add`。
> 如果 `add` 因网络/版本问题回滚，修复命令是 `dsh plugin --profile desktop install`。

### 手工安装（离线解包）

```powershell
tar -xzf .\dsh-mobile-bridge-0.1.0.tgz          # 得到 package/
dsh plugin --profile desktop add .\package
```

```bash
tar -xzf ./dsh-mobile-bridge-0.1.0.tgz          # 得到 package/
dsh plugin --profile desktop add ./package
```

### 安装位置与权限

| 系统 | 未配置 `dataDir` 时的默认数据目录 | 权限来源 |
|---|---|---|
| Windows | `%LOCALAPPDATA%\dsh-mobile-bridge` | 目录 ACL 继承；Node 的 `mode` 被忽略 |
| macOS | `~/Library/Application Support/dsh-mobile-bridge` | `chmod 0600`（token / pairing.json / devices.json） |
| Linux | `$XDG_DATA_HOME/dsh-mobile-bridge` 或 `~/.local/share/dsh-mobile-bridge` | `chmod 0600` |

设置 `DSH_MOBILE_BRIDGE_DATA_DIR` 可覆盖默认目录。若 `<bundle>/data` 已存在
（本仓库桌面 profile 的旧布局），它优先，升级不会搬走 token 和配对记录。
详情见包内 `docs/PLATFORMS.md`。

## 3. 配对

1. 在 **手机** 上打开「设置 → 本机 Host」，记下 6 位配对码。
2. 在 **电脑** 上打开 DSH 左侧栏的「设备」，等扫描完成后选中手机，输入配对码。
3. 配对成功后，同一台手机可以：
   - 在「设备」面板里浏览/进入会话、发消息、看实时回复；
   - 用手机浏览器打开 `http://<电脑mesh地址>:17873/auth?t=<配对码>` 直接使用桌面 UI。
4. 分发端点的 `Authorization: Bearer <配对码>` 与上面的配对码是同一个秘密；
   桌面 bundle 安装完成后，手机上的 `/dist/*` 仍用这个码保护 bundle。
5. **吊销**：桌面 `/pair` 页的「吊销全部」（`POST /pair/revoke`）或手机设置页的
   「解除配对所有设备」会清空配对记录并轮换秘密。已发出的长期 token 立刻失效：
   同一 token 访问桌面 `/api/*`、`/dist/*` 与手机 `/dist/bundle.tgz` 都返回 **401**，
   必须重新配对才能拿到新 token。

## 4. 端点

| 方法 | 路径 | 鉴权 | 说明 |
|---|---|---|---|
| GET | `/` | 无 | 列出下面三样的页面 |
| GET | `/dist/manifest.json` | 无 | 名称、版本、sha256、大小、DSH 范围、配对方式 |
| GET | `/dist/install.md` | 无 | 本指南 |
| GET | `/dist/bundle.tgz` | `Bearer <配对码>` | 插件包本体 |
| GET | `/__host/health` | 无 | Host 存活探测 |

## 5. 常见问题

**`/dist/bundle.tgz` 返回 401。**
配对码不对或没带 `Authorization`。确认手机设置页当前显示的是最新配对码；
`manifest.json` 与 `install.md` 不校验配对码，只有 bundle 需要。

**SHA-256 不一致。**
文件下载不完整。删掉重下，并比较 `Content-Length` 与清单里的 `size`。

**`dsh plugin ... add` 报 `pnpm was not found`。**
Desktop 自带 pnpm 时会自动使用；如果是裸 CLI，先 `npm i -g pnpm` 再重试。

**安装后「设备」没有出现。**
bundle 只在 Electron Desktop 进程里挂载（`process.versions.electron`）。确认是在
DeepSeek Harness Desktop 里，而不是 headless `dsh`；并完全重启一次应用。

**端口被占用。**
默认 `17872`（网关）、`17873`（mesh 身份）、`17874`（设备中转）、`17875`（手机分发，
仅手机侧）。在 profile 的 `cordis.patch.yml` 中改对应端口即可。

**模拟器上怎么验证？**
```powershell
adb forward tcp:17875 tcp:17875
curl.exe -fsS http://127.0.0.1:17875/dist/manifest.json
```

**它会不会把我的 token 打出来？**
不会。手机 Host 不记录、不回显 Bearer 值；本指南也只让你在本地环境变量里使用它。

**Windows 上 `pairing.json` 的 0600 权限有效吗？**
POSIX 模式在 Windows 上由 ACL 取代：数据目录位于 `%LOCALAPPDATA%`（每用户），
文件继承该目录 ACL。macOS/Linux 上 bundle 会显式 `chmod 0600`（含已存在的旧文件）。

**生成的 `.md` / `.json` 是 CRLF 吗？**
不是。所有生成的 markdown、JSON 与审计日志都用 `\n`；在 Windows/Linux/macOS
上均可直接读取，不依赖 CRLF。详见 `docs/PLATFORMS.md`。
