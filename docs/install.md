# 安装 crater

crater 是一个 **agentless 的纯 Rust 单文件二进制**（基于 `russh` + `russh-sftp`），没有运行时依赖 —— 不需要 Python、不需要装模块库、目标机上什么都不用预装。装它就是把一个可执行文件放进 `PATH`。

## 一行装好（Windows）

在 PowerShell 中执行（支持 Windows PowerShell 5.1 与 PowerShell 7+，**无需 WSL、无需管理员权限**）：

```powershell
powershell -ExecutionPolicy ByPass -c "irm https://raw.githubusercontent.com/weironz/crater/main/scripts/install.ps1 | iex"
```

默认装到 `%USERPROFILE%\.local\bin\crater.exe`，自动核对 `SHA256SUMS`，并把该目录幂等写入当前用户的 `PATH`（当前窗口与新开终端均立即可用），装完会跑一次 `crater --version` 自检。

钉住指定版本，或安装到自定义目录：

```powershell
# 钉住版本（生产环境建议固定版本，不跟着 latest 漂）
powershell -ExecutionPolicy ByPass -c "$env:CRATER_VERSION='v0.3.5'; irm https://raw.githubusercontent.com/weironz/crater/main/scripts/install.ps1 | iex"

# 自定义安装目录
powershell -ExecutionPolicy ByPass -c "$env:CRATER_PREFIX='C:\tools\crater'; irm https://raw.githubusercontent.com/weironz/crater/main/scripts/install.ps1 | iex"
```

### 不想用管道（Windows）

先下载审阅脚本再运行：

```powershell
irm https://raw.githubusercontent.com/weironz/crater/main/scripts/install.ps1 -OutFile install.ps1
Get-Content install.ps1
powershell -ExecutionPolicy ByPass -File .\install.ps1
# 支持传参: powershell -ExecutionPolicy ByPass -File .\install.ps1 -Version v0.3.5 -Prefix C:\tools\crater
```

### 手动安装（Windows，不跑任何脚本）

```powershell
$ver = "v0.3.5"
$asset = "crater-x86_64-pc-windows-msvc.zip"
$base = "https://github.com/weironz/crater/releases/download/$ver"

Invoke-WebRequest "$base/$asset" -OutFile $asset
Invoke-WebRequest "$base/SHA256SUMS" -OutFile SHA256SUMS

# 核对 SHA256（必须与 SHA256SUMS 中对应行一致）
(Get-FileHash $asset -Algorithm SHA256).Hash.ToLower()
Select-String -Path SHA256SUMS -Pattern $asset

Expand-Archive $asset -DestinationPath "$env:USERPROFILE\.local\bin" -Force
& "$env:USERPROFILE\.local\bin\crater.exe" --version
```

> 说明：Windows 控制端面向远程 Linux 目标机（通过 `-i inventory.yaml` 或 `--host`），内置 POSIX 资源类型（`file` / `service` / `package` 等）均通过 SSH/SFTP 在远程 Linux 目标机上执行；本地状态与配置默认位于 `%USERPROFILE%\.crater`（可用 `CRATER_HOME` 覆盖）。

## 一行装好（Linux / macOS）

```bash
curl -fsSL https://raw.githubusercontent.com/weironz/crater/main/scripts/install.sh | sh
```

默认装到 `~/.local/bin/crater`，**不需要 sudo**。装完会自己跑一次 `crater --version` 确认能用；如果 `~/.local/bin` 不在你的 `PATH` 里，脚本会把该加的那一行打出来。

装到别处、或者钉住某一版：

```bash
# 装到系统目录（这一步才需要 sudo）
curl -fsSL https://raw.githubusercontent.com/weironz/crater/main/scripts/install.sh | sudo sh -s -- --prefix /usr/local/bin

# 钉住版本（生产环境建议这样，别跟着 latest 漂）
curl -fsSL https://raw.githubusercontent.com/weironz/crater/main/scripts/install.sh | sh -s -- --version v0.3.5
```

### 发布产物一览

| 平台 | Release 产物 | 说明 |
| --- | --- | --- |
| Linux x86_64 / ARM64 | `crater-{x86_64,aarch64}-unknown-linux-musl.tar.gz` | 静态 musl，控制端与本机目标均支持（含鲲鹏 / 飞腾 / Graviton / 树莓派） |
| macOS Apple Silicon / Intel | `crater-{aarch64,x86_64}-apple-darwin.tar.gz` | 原生控制端 |
| Windows x86_64 | `crater-x86_64-pc-windows-msvc.zip` / `.tar.gz` | 原生控制端（无需 WSL；ARM64 Windows 可兼容运行） |

### 安装脚本做了什么

管道执行一个网上的脚本，你有权知道它到底干了什么。四步，没有别的：

1. 识别平台与架构（Linux / macOS 走 `install.sh`，Windows 走 `install.ps1`）；
2. 从 GitHub Release 拉取对应归档与 `SHA256SUMS`；
3. **核对摘要** —— 对不上就立刻退出，什么都不装；
4. 解包、原子替换写入可执行文件，再跑一次 `--version` 自检。

- `install.sh` **不**碰 shell 配置文件、**不**往家目录以外写、默认**不**要 root；
- `install.ps1` 默认装到 `%USERPROFILE%\.local\bin`（无需管理员），仅在未包含时把该目录追加到当前用户的 `PATH`。

### 摘要校验没有关闭开关

这是有意的。安装脚本从网上取一个二进制并让你执行它 —— 跳过校验等于把“信道没被动过”当成理所当然。发版流程本来就产出 `SHA256SUMS`，校验成本为零，所以没有 `--no-verify`。

摘要对不上时脚本会打出期望值与实得值然后**以非零退出码退出**，不会“先装上再说”。

### 不想用管道（Linux / macOS）

```bash
curl -fsSLO https://raw.githubusercontent.com/weironz/crater/main/scripts/install.sh
less install.sh          # 看完再决定
sh install.sh
```

### 手动装（Linux / macOS，不跑任何脚本）

```bash
ver=v0.3.5
target=x86_64-unknown-linux-musl        # 或 aarch64-unknown-linux-musl / aarch64-apple-darwin / x86_64-apple-darwin
base=https://github.com/weironz/crater/releases/download/$ver

curl -fsSLO $base/crater-$target.tar.gz
curl -fsSLO $base/SHA256SUMS
grep " crater-$target.tar.gz\$" SHA256SUMS | sha256sum -c -   # 必须 OK
tar -xzf crater-$target.tar.gz
install -m 0755 crater ~/.local/bin/crater
```

## 升级：`crater update`

装好之后，以后升级不用再回来找安装脚本（Linux / macOS / Windows 均支持）：

```bash
crater update                    # 换成最新版
crater update --check            # 只看有没有新版，不换
crater update --version v0.3.5   # 换到指定版本（也能降级）
```

它和安装脚本**是同一套规矩**：同样从 GitHub Release 取对应平台归档、同样核对 `SHA256SUMS`、同样原子替换。三点值得知道：

- **装在哪就换哪。** 它换的是 `current_exe()` 那个文件，不猜 `PATH`。你同时有 `~/.local/bin/crater` 和 `/usr/local/bin/crater` 的话，换的是你刚才敲的那一个。装在系统目录里就需要 `sudo crater update`。
- **换完立刻自检。** 换上去马上跑一次 `--version`，避免换成损坏的二进制直到下次使用时才发现。
- **安全原子替换。** Linux/macOS 先写同目录临时文件再 `rename`；Windows 先将运行中的 `crater.exe` 改名为 `.exe.old` 再把新文件 `rename` 就位，中途失败自动回滚。

> 注：`v0.2.0` 及更早版本尚未内置 `crater update`，从旧版本升级请重新运行上方一键安装命令直接覆盖。

## 从源码构建

### Linux / macOS

```bash
git clone https://github.com/weironz/crater && cd crater
cargo build --release -p crater-cli    # → target/release/crater
just app                               # 构建并安装到 /usr/local/bin/crater
scripts/build-musl.sh all              # 双架构 musl 静态 → dist/
```

### Windows

```powershell
git clone https://github.com/weironz/crater
cd crater
just build-windows                     # 构建并打包 dist/crater-x86_64-pc-windows-msvc.{zip,tar.gz}
just app                               # 构建并安装到 %USERPROFILE%\.local\bin\crater.exe
# 或直接用 cargo:
cargo build --release -p crater-cli
.\target\release\crater.exe --version
```

## 装完之后

```bash
crater types                       # 查看全部内置资源类型（含 fetch / copy / shell 等）
crater lint <蓝图>                 # 静态检查，不连机器
crater plan -f <蓝图> -i <机群>    # 零写入预演：会变什么，先看清楚
```

## 卸载

### Windows

```powershell
Remove-Item "$env:USERPROFILE\.local\bin\crater.exe" -Force
Remove-Item "$env:USERPROFILE\.crater" -Recurse -Force   # 缓存、仓库索引、装好的包（想留就别删）
```

### Linux / macOS

```bash
rm ~/.local/bin/crater             # 或者你装的那个路径
rm -rf ~/.crater                   # 缓存、仓库索引、装好的包（想留就别删）
```

---

## 给维护者：三处规矩，改一处要改三处

`scripts/install.sh`、`scripts/install.ps1` 与 `crates/crater-cli/src/update.rs` 实现的是**同一套规矩**（取 Release 归档 → 核对 `SHA256SUMS` → 安全原子替换 → `--version` 自检），只是入口不同：前两个面向“还没有 crater 的机器”，最后一个面向“已经装了 crater 的机器”。

改动任何一条发布约定（产物命名、压缩格式、摘要校验规则）时，三处实现以及本页文档需要同步更新。
