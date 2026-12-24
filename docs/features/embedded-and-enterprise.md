# 嵌入式集成与企业级能力速查

本文档汇总 `crater` 面向生产内网、CI/CD 与宿主嵌入（如 ZeroRack）的新增能力。

## 1. SSH 跳板机、Agent、超时与重试

- **原生纯 Rust `ProxyJump`**（无需系统 `ssh` 二进制）：
  ```bash
  crater run --proxy-jump ops@bastion:2222 --host 10.0.1.50 --key ~/.ssh/id_ed25519 -- uname -a
  ```
  `--ssh-config` 同步支持多跳 `ProxyJump`、`Include`（相对路径与 `*` 通配符，内置循环检测）和 `ConnectTimeout`；仍显式拒绝 `ProxyCommand`、`Match` 与 `StrictHostKeyChecking ask`。
- **SSH Agent 认证**：传 `--ssh-agent` 自动连接 Unix `SSH_AUTH_SOCK` 或 Windows OpenSSH Named Pipe / Pageant（未显式传 `--ssh-agent` 时仍要求 `--password` 或 `--key`）。
- **连接/命令超时**：`--connect-timeout <SECS>`、`--command-timeout <SECS>`。
- **实时流日志**：`crater run` 默认走 `Executor::run_streaming`，实时逐行输出 stdout/stderr 并经全局脱敏注册表打码。

## 2. 加密机密库（`crater vault`）与全局脱敏

基于纯 Rust `AES-256-GCM` + `PBKDF2-HMAC-SHA256`（信封格式 `$CRATER_VAULT;1.0;AES256-GCM;PBKDF2-SHA256`）：

```bash
# 通过环境变量 CRATER_VAULT_PASSWORD 或 --password-file 传主口令
crater vault encrypt secrets.yaml --password-file ~/.vault.pass
crater vault view secrets.yaml --password-file ~/.vault.pass
crater vault rekey secrets.yaml --old-password-file old.pass --new-password-file new.pass
crater vault decrypt secrets.yaml --password-file ~/.vault.pass
```

`inventory` 与同级 `group_vars/`、`host_vars/` 检测到 vault 信封时会自动解密；运行期解析出的口令会自动登记进 `crater_core::secret::global_secrets()`，在流日志、NDJSON 事件、JUnit XML 与 `plan --diff` 中统一替换为 `<redacted>`。

## 3. 制品供应链签名（`crater sign`）

基于纯 Rust `Ed25519`（流式 SHA-256，大体积离线包低内存开销）：

```bash
crater sign keygen --out release
crater sign sign app.closure.tar --key release.sk
crater sign verify app.closure.tar --pubkey release.pk
```

自动验签闸门：
- `crater apply -f app.blueprint.yaml --closure app.closure.tar --verify-pubkey release.pk`（可选 `--closure-sig`，或通过环境变量 `CRATER_VERIFY_PUBKEY` 指定）。
- `crater pull <ref> --into <file> --verify-pubkey release.pk`（可选 `--sig`）。

## 4. `plan --diff`、失败控制、JUnit XML 与 Webhook 告警

```bash
# 预览行级 unified diff（支持 template / copy / blockinfile 等多行变更，自动脱敏）
crater plan -f web.blueprint.yaml -i inventory.yaml --diff

# 滚动发布：容忍最多 25% 失败，落盘重试清单并导出 JUnit XML
crater apply -f web.blueprint.yaml -i inventory.yaml \
  --serial 2 --max-fail-percentage 25 \
  --retry-file failed.retry --junit-xml report.xml

# 仅重跑失败主机
crater apply -f web.blueprint.yaml -i inventory.yaml --limit @failed.retry

# 漂移巡检 + 仅在漂移/异常时发送脱敏 JSON Webhook
crater verify -f web.blueprint.yaml -i inventory.yaml \
  --json verify.json --notify-url https://hooks.example.com/crater
```

- `Mode::Apply` 默认获取本地原子机群锁（`$CRATER_HOME/locks/*.lock`，支持过期 TTL 接管）并监听 `Ctrl-C` 协作取消。
- `CRATER_EVENTS=<path>` 导出的 NDJSON 事件自动附带 W3C `TRACEPARENT` / `trace_id` 并脱敏。

## 5. Dynamic Inventory、`group_vars/` / `host_vars/` 与批量 Facts

- 加载静态 `-i inventory.yaml` 时自动合并同级 `group_vars/all.yaml`、`group_vars/<group>.yaml` 与 `host_vars/<host>.yaml`（`.yaml`/`.yml`，支持 vault 加密，优先级：`all < group < host < inline`）。
- `-i` 也支持：
  - **可执行脚本**（如 `./inv.py`）：调用 `--list` 并解析原生 Crater JSON/YAML 或 Ansible `_meta.hostvars` JSON。
  - **HTTP(S) URL**（如 `https://cmdb.internal/api/inventory`）。
- `substrate.*` 事实优先单次批量探针采集（一次 SSH 往返），Linux 失败后自动尝试 Windows PowerShell 批量探测。

## 6. 新增内建资源类型与 Windows 目标基础支持

- 新增 6 个高频内建类型（已同步登记 `crater types` / JSON Schema / UI 表单）：
  - `symlink`（符号链接）、`blockinfile`（BEGIN/END 受管块）、`hosts_entry`（`/etc/hosts`）、`repo`（apt/yum 源及 GPG 密钥）、`firewall`（ufw/firewalld/Windows Firewall）、`sync_dir`（目录递归同步）。
- `crater-ir` 通过 `os_shell.rs` 与 `Ctx::is_windows()` 为 `file` / `copy` / `service` / `symlink` / `firewall` 提供原生 PowerShell 命令分支（保持 `crater-ir` 纯同步、零 `tokio`/网络依赖）。

## 7. L3 外部插件协议（stdio JSON 行）

在蓝图同级 `plugins/`、`$CRATER_PLUGIN_DIR` 或 `$CRATER_HOME/plugins` 下放置 `crater-plugin-*` 可执行文件即可自动发现注册（无需重新编译 `crater`）。

协议为单行 JSON stdin → 单行 JSON stdout，请求包含 `describe`、`observe`、`diff`、`apply`、`destroy`：

```json
// request
{"op":"describe"}
// response
{"status":"described","protocol":1,"name":"my_resource","doc":"自定义资源"}
```

## 8. Rust 嵌入集成（`crater-core` Feature 矩阵）

默认全开：`default = ["ssh", "oci", "http", "state-turso", "vault", "signing"]`。宿主（如 ZeroRack）可按需裁剪，例如关闭 `state-turso` 自备 SQLite `StateStore`：

```toml
crater-core = { version = "0.3.8", default-features = false, features = ["ssh", "oci", "http"] }
```

- `crater-core::executor::HostKeyPolicy::Custom` / `HostKeyPolicy::custom(...)`：回调接收 `(host, port, "SHA256:<base64>")` 直连数据库钉扎指纹。
- `crater-core::executor::Executor::run_streaming`：实时逐行回调 `OutputStream::{Stdout, Stderr}`。
- `crater-core::executor::SshExecutor::reboot_and_wait`：触发远端重启并轮询等待 `boot_id` 变化与 SSH 恢复。
- `crater-core::executor::SshExecutor::commit_confirmed`：面向网络/防火墙/SSH 变更的定时自回滚事务（先挂目标端回滚定时器，变更后新建 SSH 连接验活成功再取消回滚）。
- `crater-ir` 保持零 `tokio` / 零网络 / 零数据库 / 同步 `Ctx` 的纯净边界。

## 8.1 脚本原样传递、结构化输出、`systemd_unit.content` 与 `kernel_cmdline`

- **`${}` 转义与 `raw: true`**：模板字符串中可用 `$${` 转义出字面 `${`（`$$` 折叠为单个 `$`）。若内联脚本包含大量 Shell 参数展开（如 `${x:-default}`、`$$`），可直接在 `shell` / `copy` / `systemd_unit` 上声明 `raw: true` 跳过 `${}` 解析。
- **`shell.script`**：支持指定相对蓝图目录的本地脚本或已声明的 `material:` 名（自动打入离线闭包），控制端原样推送到远端临时路径执行并清理，不走 `${}` 插值。
- **结构化结果协议**：`shell` 输出行以 `CRATER_RESULT:` 或 `#crater:` 开头（支持 JSON 或 `warning=` / `blocked=` / `reboot_required=true` / `metric.<k>=<v>` / `fact.<k>=<v>`）时，会通过 `Ctx::record_structured` 与 `CRATER_EVENTS` 事件流上报；`blocked=` 会立即阻断失败，`warning=` 返回 `Outcome::Warn`。
- **`systemd_unit.content`**：支持直接内联整段 unit 文本，按 SHA-256 幂等比对、接入 `plan --diff`，并自动 `systemctl daemon-reload`。
- **`kernel_cmdline`**：管理 `/etc/default/grub` 的 `GRUB_CMDLINE_LINUX`（如 `intel_iommu=on`、`iommu=pt`）并重新生成 GRUB 配置；`observe` 同时核对 `/proc/cmdline`，配置已就位但尚未重启时标注 `reboot_required=true`。
- **精准依赖图（`deps:`）、资源级重试与标签过滤**：
  - 声明 `deps: [id]` 时，`lint` 自动校验缺失 id 与循环依赖，`plan`/`converge` 自动按依赖拓扑排序并只对显式依赖传播 `upstream_changed`（避免无关资源变动误触发服务重启）。
  - 资源支持 `retries` / `retry_delay` 重试，以及 `tags:` 配合 CLI `--tags` / `--skip-tags` 按标签筛选执行。
- **写前语法校验（`validate:`）与覆盖前备份（`backup: true`）**：`copy` / `template` / `lineinfile` / `blockinfile` / `systemd_unit` 均支持先落临时文件跑校验命令（`%s` 替换为临时路径）通过后再原子替换，并可保留带时间戳备份。
- **`template` 完整来源**：除 `material:` 外，现已完整支持 `src:`（控制端本地模板）与 `content:`（内联模板），并接入 `plan --diff`。
- **蓝图层 `reboot` 与 `shell.rollback_cmd`（`commit_confirmed`）**：`reboot` 原语与 `shell` 的 `rollback_cmd` / `confirm_timeout` / `verify_cmd` 通过 `Ctx` → `Executor` 直连 `SshExecutor::reboot_and_wait` / `commit_confirmed`。
- **高频基线原语与硬件 Facts**：新增 `authorized_key`（支持 Linux 与 Windows OpenSSH 管理员公钥+ACL）、`limits`（`/etc/security/limits.d`）、`modprobe_opts`（`/etc/modprobe.d`）、`package` `state: latest` + `hold: true`；`substrate.*` 事实新增 `cpu_cores`、`mem_mb`、`efi`、`virtualization`。

## 9. Windows OpenSSH 目标前置条件

`crater` 通过 SSH 管理 Windows 目标时，目标机需先装好并启动 `OpenSSH Server`（`sshd`）。事实采集会先走 POSIX 批量探针，失败后自动回退到 Windows PowerShell 批量探针（见第 5 节）。

### 9.1 `DefaultShell`：`cmd.exe` 还是 PowerShell

`sshd` 默认用 `cmd.exe` 执行远端命令。`crater` 的 Windows 内建资源生成的是 PowerShell 命令（`Get-Service`、`New-Item` 等），**推荐把 `DefaultShell` 设为 PowerShell**，避免命令在 `cmd.exe` 下被二次解析（引号、`|`、`;`、`$` 的转义规则不同）：

```powershell
# 管理员 PowerShell；Windows PowerShell 5.1（也可改成 pwsh.exe 的路径）
New-ItemProperty -Path 'HKLM:\SOFTWARE\OpenSSH' -Name DefaultShell `
  -Value 'C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe' `
  -PropertyType String -Force
Restart-Service sshd
```

- 保持默认 `cmd.exe`：`crater` 的 Windows 调度层（`MaterialCtx`）会自动通过 `ps_cmd_safe`（`powershell -NoProfile -NonInteractive -InputFormat None -EncodedCommand ...`）封装命令，因此事实采集、`file` / `service` / `copy` / `symlink` / `firewall` / `blockinfile` / `hosts_entry` / `sync_dir` 以及经蓝图调度的 `shell` 资源在 `cmd.exe` 和 PowerShell 两种 `DefaultShell` 下均以 PowerShell 语义运行。若使用 `crater run` 直接发即席命令，仍按目标机 `DefaultShell` 解析。
- `Restart-Service sshd` 之后新建的会话才会使用新的 `DefaultShell`。

### 9.2 公钥路径与 ACL

**属于本机 `Administrators` 组的账户**（默认 `sshd_config` 里 `Match Group administrators` 生效）读取的是全局文件，而不是 `~/.ssh/authorized_keys`：

```powershell
$f = "$env:ProgramData\ssh\administrators_authorized_keys"   # C:\ProgramData\ssh\administrators_authorized_keys
Add-Content -Path $f -Value 'ssh-ed25519 AAAA... ops@crater'
# 只允许 Administrators 与 SYSTEM 访问，并去掉继承；ACL 不对 sshd 会直接忽略该文件
icacls.exe $f /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F'
```

**普通（非管理员）用户**使用其用户目录下的 `~/.ssh/authorized_keys`（即 `C:\Users\<用户>\.ssh\authorized_keys`）：

```powershell
$f = "$env:USERPROFILE\.ssh\authorized_keys"
New-Item -ItemType Directory -Force "$env:USERPROFILE\.ssh" | Out-Null
Add-Content -Path $f -Value 'ssh-ed25519 AAAA... ops@crater'
icacls.exe $f /inheritance:r /grant "${env:USERNAME}:F" /grant 'SYSTEM:F'
```

之后用 `crater run --host <ip> --user <用户> --key ~/.ssh/id_ed25519 -- hostname` 验证；也可以用 `--ssh-agent`（Windows OpenSSH Named Pipe / Pageant）。

### 9.3 当前 Windows 内建资源覆盖

下表以本仓库源码为准：凡是资源里存在 `ctx.is_windows()`（`substrate.family=windows`）分支的才算原生支持。

| 资源类型 | Windows 目标 | 说明 |
| --- | --- | --- |
| `file` | 支持 | `state: directory` / `touch` / `absent`（`New-Item` / `Remove-Item`）；`mode` / `owner` / `group` 在 Windows 上不生效 |
| `copy` | 支持 | 观测走 `Get-FileHash`（SHA-256），写入经 SFTP/物料通道，`destroy` 走 `Remove-Item`；`mode`/`owner`/`group` 在 Windows 上跳过 |
| `lineinfile` / `unarchive` / `fetch` / `wait` | 支持 | 均已接入 PowerShell 原生实现（`Select-String`/`Set-Content`、`Expand-Archive`/`tar.exe`、`Get-FileHash`、`TcpClient`） |
| `authorized_key` | 支持 | 支持 Linux `~/.ssh/authorized_keys` 与 Windows `C:\ProgramData\ssh\administrators_authorized_keys`（自动配 `icacls` ACL） |
| `service` | 支持 | `Get-Service` / `Start-Service` / `Stop-Service` / `Restart-Service` / `Set-Service`（启停与开机自启） |
| `symlink` | 支持 | 创建符号链接通常需要管理员权限或开启开发者模式 |
| `firewall` | 支持 | Windows 防火墙入站规则（`New-NetFirewallRule`，名称 `Crater-<action>-<proto>-<port>`），按端口/协议/允许或拒绝 |
| `blockinfile` | 支持 | 读取走 PowerShell，写回经 `write_file`（CRLF 换行） |
| `hosts_entry` | 支持 | 操作 `C:\Windows\System32\drivers\etc\hosts` |
| `sync_dir` | 支持 | 通过 `robocopy /E`（`purge` 时 `/PURGE`）同步，退出码 ≥ 8 视为失败 |
| `shell` | 支持（蓝图经 `MaterialCtx` 统一走 PowerShell 包装） | 蓝图 `shell` 命令在 Windows 目标上按 PowerShell 语法执行；`crater run` 即席命令按 `DefaultShell` 解析 |
| `repo` 及包/运行时/主机类等其余资源 | **不支持** | 源码中无 Windows 分支，仍面向 Linux（apt/yum、`systemd` 等）；Windows 目标请改用 `shell` 或 L3 插件 |

> 判定依据：资源实现里存在 `ctx.is_windows()` 分支；未在表中列出的资源一律视为不支持 Windows。变更记录见 [`CHANGELOG.md`](../../CHANGELOG.md)。
