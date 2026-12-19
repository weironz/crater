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
- `crater-ir` 保持零 `tokio` / 零网络 / 零数据库 / 同步 `Ctx` 的纯净边界。
