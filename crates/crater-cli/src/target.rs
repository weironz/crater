//! Target selection & connection: the TargetOpts six-tuple (CLI 重构 1/3),
//! inventory/--host/local resolution (D-084), executor construction, and the
//! `crater create inventory` starter template.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use tracing::info;

use crater_core::executor::{Executor, LocalExecutor, SshExecutor};
use crater_core::spec::{CraterSpec, SshOverrides};
use crater_core::ssh_config::{SshConfig, StrictHostKeySetting};

/// The connection / target-selection six-tuple shared by every fleet command
/// (`apply`/`delete`/`task list`/`task show`). `#[command(flatten)]` keeps each
/// subcommand's surface identical while defining the flags + resolver once.
#[derive(clap::Args, Clone)]
pub(crate) struct TargetOpts {
    /// 机群文件(它的 `inventory:` 列出主机)—— 大机群用这个,每台可以有
    /// 各自的凭据。`crater create inventory` 生成一份骨架
    #[arg(short = 'i', long, value_name = "FILE")]
    pub(crate) inventory: Option<PathBuf>,
    /// 目标机,逗号分隔 —— 少量机器共用一套凭据时用它:
    /// `--host 10.0.0.5,10.0.0.6`。既不给它也不给 `-i` 就是装在本机
    #[arg(long, value_name = "HOST")]
    pub(crate) host: Option<String>,
    /// SSH 用户(默认 root)
    #[arg(long, value_name = "USER")]
    pub(crate) user: Option<String>,
    /// SSH 密码(也可通过 `CRATER_SSH_PASSWORD` 传入;与 `--key` 二选一)
    #[arg(long, env = "CRATER_SSH_PASSWORD", hide_env_values = true)]
    pub(crate) password: Option<String>,
    /// SSH 私钥文件(`--password` 的替代),所有 `--host` 共用
    #[arg(long, value_name = "FILE")]
    pub(crate) key: Option<PathBuf>,
    /// SSH 端口(默认 22)
    #[arg(long, value_name = "PORT")]
    pub(crate) port: Option<u16>,
    /// 指定 OpenSSH 客户端配置文件(兼容直接连接场景:Host/HostName/User/Port/IdentityFile/UserKnownHostsFile/StrictHostKeyChecking/ServerAlive*;不支持 ProxyJump/ProxyCommand/Match/Include)
    #[arg(long, value_name = "FILE")]
    pub(crate) ssh_config: Option<PathBuf>,
    /// 指定预验证的 SSH `known_hosts` 文件(也可通过 `CRATER_KNOWN_HOSTS` 设置)
    #[arg(long, env = "CRATER_KNOWN_HOSTS", value_name = "FILE")]
    pub(crate) known_hosts: Option<PathBuf>,
    /// 严格校验 SSH 主机公钥:未知主机直接拒绝(不自动 TOFU 写入 known_hosts)
    #[arg(long)]
    pub(crate) strict_host_key: bool,
    /// 使用 OS SSH Agent 认证(`SSH_AUTH_SOCK` 或 Windows OpenSSH Agent)
    #[arg(long)]
    pub(crate) ssh_agent: bool,
    /// SSH ProxyJump 跳板链(`user@host:port,hop2`)
    #[arg(long, value_name = "HOPS")]
    pub(crate) proxy_jump: Option<String>,
    /// SSH 连接/握手超时秒数
    #[arg(long, value_name = "SECS")]
    pub(crate) connect_timeout: Option<u64>,
    /// 单条远程命令超时秒数
    #[arg(long, value_name = "SECS")]
    pub(crate) command_timeout: Option<u64>,
    /// 使用 `sudo` 提权执行远程命令(适用于非 root SSH 账号)
    #[arg(long = "become")]
    pub(crate) become_root: bool,
    /// `sudo` 提权目标用户(默认 root)
    #[arg(long, default_value = "root", value_name = "USER")]
    pub(crate) become_user: String,
    /// `sudo` 提权密码(也可通过 `CRATER_BECOME_PASSWORD` 传入;绝不写入日志或命令行参数)
    #[arg(
        long,
        env = "CRATER_BECOME_PASSWORD",
        hide_env_values = true,
        value_name = "PASS"
    )]
    pub(crate) become_password: Option<String>,
    /// 从本地文件读取 `sudo` 提权密码(与 `--become-password` 二选一)
    #[arg(long, value_name = "FILE")]
    pub(crate) become_password_file: Option<PathBuf>,
    /// 离线闭包(`crater build -f <蓝图> -o closure.tar` 烤出来的)。物料从这
    /// 份预取好的字节推过去,目标机不下载任何东西 —— 气隙机群必须给它
    #[arg(long, value_name = "FILE")]
    pub(crate) closure: Option<PathBuf>,
    /// 机群并发:同一步里最多几台同时动。默认 1(串行)。
    /// 单步自己的 `throttle` 只能把这个数**压得更低**,不能放大
    #[arg(long, default_value_t = 1, value_name = "N")]
    pub(crate) parallel: usize,
    /// 只对 inventory 里的一部分执行:主机名 / 组名,逗号分隔
    /// (`--limit n3` / `--limit lb,db`)。机群契约仍按整份 inventory 成立。
    #[arg(long, value_name = "NAMES")]
    pub(crate) limit: Option<String>,
    /// 执行顺序。
    ///
    /// `host`(默认):一台机器跑完全部资源,再下一台。排障时最顺手 ——
    /// 一台机器的来龙去脉连在一起。
    ///
    /// `linear`:一个资源在全机群跑完,再下一个(ansible 的 linear)。
    /// 滚动升级时要的就是它:每一步做完立刻知道**所有机器**成没成,
    /// 而不是等最后一台跑完才发现第三步在第二台上就炸了。
    #[arg(long, value_enum, default_value_t = Strategy::Host)]
    pub(crate) strategy: Strategy,
    /// 分批滚动:每批多少台(`--serial 1` / `--serial 25%`)。
    ///
    /// 一批**整批做完**再下一批;**任一批失败就停**,后面的机器根本不碰 ——
    /// 这才是滚动升级的意义:出事时还剩大半个机群是好的。
    /// 不给则一次过全部(现有行为)。
    #[arg(long, value_name = "N|N%")]
    pub(crate) serial: Option<String>,
    /// 最大允许失败主机百分比(0..=100),超出则停止后续批次
    #[arg(long, value_name = "PCT")]
    pub(crate) max_fail_percentage: Option<u8>,
    /// 失败时写入重试主机清单文件(可配合 `--limit @<FILE>` 重跑)
    #[arg(long, value_name = "FILE")]
    pub(crate) retry_file: Option<PathBuf>,
    /// 输出 CI 兼容的 JUnit XML 执行报告
    #[arg(long, value_name = "FILE")]
    pub(crate) junit_xml: Option<PathBuf>,
    /// 在 plan/apply 预览中输出脱敏后的行级 unified diff
    #[arg(long)]
    pub(crate) diff: bool,
    /// 使用 Ed25519 公钥校验离线闭包/制品签名(也可通过 `CRATER_VERIFY_PUBKEY` 指定)
    #[arg(long, env = "CRATER_VERIFY_PUBKEY", value_name = "FILE")]
    pub(crate) verify_pubkey: Option<PathBuf>,
    /// 离线闭包分离签名文件路径(默认 `<closure>.sig`)
    #[arg(long, value_name = "FILE")]
    pub(crate) closure_sig: Option<PathBuf>,
    /// 仅执行带有指定标签的资源(逗号分隔,如 `--tags ntp,grub`)
    #[arg(long, value_name = "TAGS")]
    pub(crate) tags: Option<String>,
    /// 跳过带有指定标签的资源(逗号分隔,如 `--skip-tags reboot`)
    #[arg(long, value_name = "TAGS")]
    pub(crate) skip_tags: Option<String>,
}

impl fmt::Debug for TargetOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TargetOpts")
            .field("inventory", &self.inventory)
            .field("host", &self.host)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("key", &self.key)
            .field("port", &self.port)
            .field("ssh_config", &self.ssh_config)
            .field("known_hosts", &self.known_hosts)
            .field("strict_host_key", &self.strict_host_key)
            .field("become_root", &self.become_root)
            .field("become_user", &self.become_user)
            .field(
                "become_password",
                &self.become_password.as_ref().map(|_| "<redacted>"),
            )
            .field("become_password_file", &self.become_password_file)
            .field("closure", &self.closure)
            .field("parallel", &self.parallel)
            .field("limit", &self.limit)
            .field("strategy", &self.strategy)
            .field("serial", &self.serial)
            .finish()
    }
}

/// Single-host SSH connection + privilege flags shared by ad-hoc commands
/// (`crater run`, `crater cp`, `crater fetch`).
#[derive(clap::Args, Clone)]
pub(crate) struct SshConnOpts {
    /// 目标机地址
    #[arg(long)]
    pub(crate) host: String,
    /// SSH 用户(默认 root)
    #[arg(long, value_name = "USER")]
    pub(crate) user: Option<String>,
    /// SSH 密码(也可通过 `CRATER_SSH_PASSWORD` 传入;与 `--key` 二选一)
    #[arg(long, env = "CRATER_SSH_PASSWORD", hide_env_values = true)]
    pub(crate) password: Option<String>,
    /// SSH 私钥文件(`--password` 的替代)
    #[arg(long, value_name = "FILE")]
    pub(crate) key: Option<PathBuf>,
    /// SSH 端口(默认 22)
    #[arg(long, value_name = "PORT")]
    pub(crate) port: Option<u16>,
    /// 指定 OpenSSH 客户端配置文件(仅支持直连配置;不支持 ProxyJump/ProxyCommand/Match/Include)
    #[arg(long, value_name = "FILE")]
    pub(crate) ssh_config: Option<PathBuf>,
    /// 指定预验证的 SSH `known_hosts` 文件(也可通过 `CRATER_KNOWN_HOSTS` 设置)
    #[arg(long, env = "CRATER_KNOWN_HOSTS", value_name = "FILE")]
    pub(crate) known_hosts: Option<PathBuf>,
    /// 严格校验 SSH 主机公钥:未知主机直接拒绝(不自动 TOFU 写入 known_hosts)
    #[arg(long)]
    pub(crate) strict_host_key: bool,
    /// 使用 OS SSH Agent 认证(`SSH_AUTH_SOCK` 或 Windows OpenSSH Agent)
    #[arg(long)]
    pub(crate) ssh_agent: bool,
    /// SSH ProxyJump 跳板链(`user@host:port,hop2`)
    #[arg(long, value_name = "HOPS")]
    pub(crate) proxy_jump: Option<String>,
    /// SSH 连接/握手超时秒数
    #[arg(long, value_name = "SECS")]
    pub(crate) connect_timeout: Option<u64>,
    /// 单条远程命令超时秒数
    #[arg(long, value_name = "SECS")]
    pub(crate) command_timeout: Option<u64>,
    /// 使用 `sudo` 提权执行远程命令
    #[arg(long = "become")]
    pub(crate) become_root: bool,
    /// `sudo` 提权目标用户(默认 root)
    #[arg(long, default_value = "root", value_name = "USER")]
    pub(crate) become_user: String,
    /// `sudo` 提权密码(也可通过 `CRATER_BECOME_PASSWORD` 传入)
    #[arg(
        long,
        env = "CRATER_BECOME_PASSWORD",
        hide_env_values = true,
        value_name = "PASS"
    )]
    pub(crate) become_password: Option<String>,
    /// 从本地文件读取 `sudo` 提权密码
    #[arg(long, value_name = "FILE")]
    pub(crate) become_password_file: Option<PathBuf>,
}

impl fmt::Debug for SshConnOpts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshConnOpts")
            .field("host", &self.host)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("key", &self.key)
            .field("port", &self.port)
            .field("ssh_config", &self.ssh_config)
            .field("known_hosts", &self.known_hosts)
            .field("strict_host_key", &self.strict_host_key)
            .field("become_root", &self.become_root)
            .field("become_user", &self.become_user)
            .field(
                "become_password",
                &self.become_password.as_ref().map(|_| "<redacted>"),
            )
            .field("become_password_file", &self.become_password_file)
            .finish()
    }
}

impl SshConnOpts {
    pub(crate) fn resolved_host(&self) -> Result<crater_core::spec::Host> {
        let mut host = crater_core::spec::Host {
            name: self.host.clone(),
            address: self.host.clone(),
            user: self.user.clone().unwrap_or_else(|| "root".to_string()),
            port: self.port.unwrap_or(22),
            password: self.password.clone(),
            password_file: None,
            key: self.key.clone(),
            become_root: self.become_root,
            become_user: Some(self.become_user.clone()),
            become_password: self.become_password.clone(),
            become_password_file: self.become_password_file.clone(),
            known_hosts: self.known_hosts.clone(),
            strict_host_key: if self.strict_host_key {
                Some(true)
            } else {
                None
            },
            roles: vec![],
            vars: BTreeMap::new(),
            ssh_overrides: SshOverrides::default(),
        };
        if let Some(cfg_path) = &self.ssh_config {
            let cfg = SshConfig::from_file(&expand_tilde(cfg_path))?;
            apply_ssh_config_to_host(
                &cfg,
                &mut host,
                self.user.is_some(),
                self.port.is_some(),
                self.key.is_some(),
                self.known_hosts.is_some(),
                self.strict_host_key,
            )?;
        }
        let mut list = vec![host];
        resolve_secrets(&mut list)?;
        Ok(list.remove(0))
    }

    /// Connect an [`SshExecutor`] honoring key/password, strict `known_hosts`,
    /// `become`, `--ssh-config`, and SSH keepalive.
    pub(crate) async fn connect(&self) -> Result<SshExecutor> {
        let host = self.resolved_host()?;
        connect_ssh_host(&host).await
    }
}

/// 执行顺序策略。
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub(crate) enum Strategy {
    /// 逐台:一台跑完全部资源再下一台。
    Host,
    /// 逐资源:一个资源在全机群跑完再下一个(ansible 的 linear)。
    Linear,
}

/// 把执行目标切成批次。`spec` 是 `N` 或 `N%`;空/无效 → 一批到底。
///
/// 百分比向上取整且至少 1 台 —— `--serial 10%` 在 5 台上得到 1,
/// 而不是 0(那会让整条命令什么都不做,还看不出是为什么)。
pub(crate) fn batches(
    hosts: &[crater_core::spec::Host],
    spec: Option<&str>,
) -> Result<Vec<Vec<crater_core::spec::Host>>> {
    let Some(spec) = spec.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(vec![hosts.to_vec()]);
    };
    let size = if let Some(pct) = spec.strip_suffix('%') {
        let pct: usize = pct
            .trim()
            .parse()
            .map_err(|_| anyhow::anyhow!("--serial 百分比要写成整数,如 25%:{spec}"))?;
        if pct == 0 || pct > 100 {
            anyhow::bail!("--serial 百分比要在 1..=100:{spec}");
        }
        ((hosts.len() * pct) as f64 / 100.0).ceil() as usize
    } else {
        spec.parse::<usize>()
            .map_err(|_| anyhow::anyhow!("--serial 要写成台数或百分比:{spec}"))?
    };
    let size = size.max(1);
    Ok(hosts.chunks(size).map(|c| c.to_vec()).collect())
}

impl TargetOpts {
    /// True iff the user explicitly named targets (`-i` / `--host`) — for
    /// commands like `gc` where the localhost fallback would be wrong.
    pub(crate) fn has_explicit_targets(&self) -> bool {
        self.inventory.is_some() || self.host.is_some()
    }

    /// 这次真正要动的目标(`--limit` 过滤后)。求计划、连接、记账都走它。
    pub(crate) fn exec_hosts(&self) -> Result<Vec<crater_core::spec::Host>> {
        apply_limit(&self.hosts()?, self.limit.as_deref())
    }

    /// Read the declarative platform used for offline Seed selection. Do not
    /// call `hosts()` here: that path resolves credentials and is deliberately
    /// an execution concern, while `pull --offline`/`prepare` must work before
    /// the deployment network is reachable.
    pub(crate) fn offline_platform(&self) -> Result<crater_core::spec::Platform> {
        let path = self.inventory.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "离线 Site Seed 需要 `-i inventory.yaml` 中的静态 platform 声明。\n\
                 例如:\n  inventory:\n    platform: {{ os: ubuntu, version: \"24.04\", arch: amd64 }}"
            )
        })?;
        offline_platform_from_inventory(path)
    }

    /// inventory **显式声明**的组名(含空组)。
    ///
    /// 空组是合法拓扑(单节点的 `worker: { hosts: [] }`),必须与"拼错的组名"
    /// 分得开 —— 后者要报错,前者只是选不中任何人。
    pub(crate) fn declared_groups(&self) -> Vec<String> {
        let Some(path) = self.inventory.as_deref() else {
            return Vec::new();
        };
        crater_core::spec::CraterSpec::from_yaml_file(path)
            .map(|spec| spec.inventory.groups.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// 解析出具体的主机清单,三层优先级:
    /// `-i inventory.yaml` > `--host a,b,c` > 本机。
    ///
    /// 这段说明原先粘在 `declared_groups` 头上 —— 它描述的函数搬走之后,
    /// 注释留在了原地(D-152)。**文档注释比代码更容易在搬家时掉队,因为
    /// 编译器不检查它**;掉队之后它比没有更糟:读的人会拿它当真。
    pub(crate) fn hosts(&self) -> Result<Vec<crater_core::spec::Host>> {
        if self.ssh_config.is_some() && !self.has_explicit_targets() {
            anyhow::bail!("--ssh-config 需要配合 --host <主机> 或 -i <inventory> 使用");
        }
        let from_inventory = self.inventory.is_some();
        let mut hosts = target_hosts(
            self.inventory.as_deref(),
            self.host.clone(),
            self.user.as_deref().unwrap_or("root"),
            self.password.clone(),
            self.key.clone(),
            self.port.unwrap_or(22),
        )?;
        let ssh_cfg = match &self.ssh_config {
            Some(p) => Some(SshConfig::from_file(&expand_tilde(p))?),
            None => None,
        };
        // CLI flags overlay onto resolved inventory/--host targets.
        for h in &mut hosts {
            if self.known_hosts.is_some() {
                h.known_hosts = self.known_hosts.clone();
            }
            if self.strict_host_key {
                h.strict_host_key = Some(true);
            }
            if self.become_root {
                h.become_root = true;
            }
            if self.become_user != "root" || (self.become_root && h.become_user.is_none()) {
                h.become_user = Some(self.become_user.clone());
            }
            if self.become_password.is_some() {
                h.become_password = self.become_password.clone();
                h.become_password_file = None;
            } else if self.become_password_file.is_some() {
                h.become_password_file = self.become_password_file.clone();
                h.become_password = None;
            }
            if self.ssh_agent {
                h.key = None;
                h.password = None;
                h.password_file = None;
                h.ssh_overrides.use_ssh_agent = true;
            }
            if let Some(ref pj) = self.proxy_jump {
                h.ssh_overrides.proxy_jump = pj
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect();
            }
            if let Some(secs) = self.connect_timeout {
                h.ssh_overrides.connect_timeout = Some(std::time::Duration::from_secs(secs));
            }
            if let Some(secs) = self.command_timeout {
                h.ssh_overrides.command_timeout = Some(std::time::Duration::from_secs(secs));
            }
            if let Some(cfg) = &ssh_cfg {
                if !h.is_local() {
                    apply_ssh_config_to_host(
                        cfg,
                        h,
                        from_inventory || self.user.is_some(),
                        from_inventory || self.port.is_some(),
                        h.key.is_some() || self.key.is_some(),
                        h.known_hosts.is_some() || self.known_hosts.is_some(),
                        self.strict_host_key || h.strict_host_key == Some(true),
                    )?;
                }
            }
        }
        resolve_secrets(&mut hosts)?;
        Ok(hosts)
    }
}

/// Parse only the static offline profile from an inventory. Kept separate from
/// `target_hosts`: downloading a Seed must not resolve secrets or reach hosts.
pub(crate) fn offline_platform_from_inventory(path: &Path) -> Result<crater_core::spec::Platform> {
    let spec = CraterSpec::from_yaml_file(path)?;
    let platform = spec.inventory.platform.ok_or_else(|| {
        anyhow::anyhow!(
            "{} 缺少 inventory.platform；离线包不能靠 SSH 探测目标画像。\n\
             添加:\n  inventory:\n    platform: {{ os: ubuntu, version: \"24.04\", arch: amd64 }}",
            path.display()
        )
    })?;
    platform.validate()?;
    Ok(platform)
}

/// Starter inventory written by `crater create inventory`. Comments document
/// every field; password/key are mutually exclusive (key wins, `~` expands).
pub(crate) const INVENTORY_TEMPLATE: &str = r#"# crater inventory —— 部署目标主机清单。
# 用法:crater apply <动作> -i <此文件>(大量机器、每台各自凭据)。
#
# 每台主机至少 name + address;认证用 password 或 key(二选一,key 优先)。
# user 默认 root,port 默认 22。
#
# 角色/成员由 groups 决定(仿 kubekey/Ansible):每个组列 hosts:(主机名)
# 和/或 groups:(嵌套子组),可嵌套。host 的角色 = 所属组(含嵌套向上传播),
# 不在 host 上重复写。task 的 when_role/hosts 按组名匹配。
#
# 三级 vars(全局 inventory.vars < 组 groups.<g>.vars < 主机 hosts[].vars),
# 覆盖 task 的 params 默认 —— 环境配置(vip/网段等)放这里,让 OCI 与环境无关。
inventory:
  # 离线 Site Seed 的静态选择键。prepare/pull --offline 不 SSH 探测目标；
  # apply --offline 时才校验真实机器是否与它匹配。
  # platform: { os: ubuntu, version: "24.04", arch: amd64 }
  # vars:                 # 全局(对所有主机生效)
  #   vip: "192.168.1.100"
  hosts:
    # ① 密码认证
    - name: web1
      address: 192.168.1.11
      user: root
      port: 22
      password: "changeme"

    # ② SSH 私钥认证(适合禁用密码登录的机群;~ 会自动展开为 $HOME)
    - name: web2
      address: 192.168.1.12
      user: ubuntu
      key: ~/.ssh/id_rsa

    # ③ 再一台
    - name: db1
      address: 192.168.1.20
      password: "changeme"

  groups:
    # 组成员 = 主机名;run_once 步骤取组内首台(如 k8s init 节点)。
    web:
      hosts: [web1, web2]
      # vars:               # 组级 vars(覆盖全局,被主机 vars 覆盖)
      #   listen_port: "8080"
    db:
      hosts: [db1]
    # 嵌套:组也能包含其他组,角色向上传播(web1 同时拥有 app 角色)。
    app:
      groups: [web, db]
"#;

/// `crater create inventory [path]`: write a sample inventory for the user to
/// edit. Refuses to clobber an existing file unless `--force`.
pub(crate) fn create_inventory(path: &Path, force: bool) -> Result<()> {
    if path.exists() && !force {
        anyhow::bail!("{} 已存在(加 --force 覆盖)", path.display());
    }
    std::fs::write(path, INVENTORY_TEMPLATE)?;
    info!(
        "已生成 {} —— 编辑主机后用:crater apply <动作> -i {}",
        path.display(),
        path.display()
    );
    Ok(())
}

/// Expand a leading `~` to the user home directory (std::fs / russh don't do
/// shell expansion), so an inventory `key: ~/.ssh/id_rsa` or `--key ~/...`
/// works on Linux, macOS, and Windows.
pub(crate) fn expand_tilde(p: &Path) -> PathBuf {
    if let Ok(rest) = p.strip_prefix("~") {
        if let Some(home) = crater_core::store::user_home_dir() {
            return home.join(rest);
        }
    }
    p.to_path_buf()
}

/// Overlay parsed `--ssh-config` settings onto a `Host` while honoring CLI /
/// inventory precedence and refusing security-weakening overrides.
fn apply_ssh_config_to_host(
    cfg: &SshConfig,
    host: &mut crater_core::spec::Host,
    user_locked: bool,
    port_locked: bool,
    key_locked: bool,
    kh_locked: bool,
    strict_locked: bool,
) -> Result<()> {
    let home = crater_core::store::user_home_dir();
    let lookup = host.address.clone();
    let resolved = cfg.resolve(&lookup, home.as_deref())?;

    if let Some(ref hn) = resolved.hostname {
        host.address = hn.clone();
    }
    if !user_locked {
        if let Some(ref u) = resolved.user {
            host.user = u.clone();
        }
    }
    if !port_locked {
        if let Some(p) = resolved.port {
            host.port = p;
        }
    }
    if !key_locked {
        if let Some(k) = resolved.primary_identity_file() {
            host.key = Some(k);
        }
    }
    let env_kh_set = std::env::var_os("CRATER_KNOWN_HOSTS")
        .filter(|v| !v.is_empty())
        .is_some();
    if !kh_locked && !env_kh_set {
        if let Some(kh) = resolved.primary_known_hosts_file() {
            host.known_hosts = Some(kh);
        }
    }
    if !strict_locked {
        match resolved.strict_host_key {
            Some(StrictHostKeySetting::Strict) => {
                host.strict_host_key = Some(true);
                host.ssh_overrides.strict_host_key_disable = false;
            }
            Some(StrictHostKeySetting::AcceptNew) if host.strict_host_key.is_none() => {
                host.strict_host_key = Some(false);
            }
            Some(StrictHostKeySetting::Disable) if host.strict_host_key.is_none() => {
                host.ssh_overrides.strict_host_key_disable = true;
            }
            Some(StrictHostKeySetting::AcceptNew | StrictHostKeySetting::Disable) | None => {}
        }
    }
    host.ssh_overrides.keepalive_interval = resolved.server_alive_interval;
    host.ssh_overrides.keepalive_max = resolved.server_alive_count_max;
    if host.ssh_overrides.connect_timeout.is_none() {
        host.ssh_overrides.connect_timeout = resolved.connect_timeout;
    }
    if host.ssh_overrides.proxy_jump.is_empty() && !resolved.proxy_jump.is_empty() {
        host.ssh_overrides.proxy_jump = resolved
            .proxy_jump
            .iter()
            .map(|h| match (&h.user, h.port) {
                (Some(u), Some(p)) => format!("{u}@{}:{p}", h.host),
                (Some(u), None) => format!("{u}@{}", h.host),
                (None, Some(p)) => format!("{}:{p}", h.host),
                (None, None) => h.host.clone(),
            })
            .collect();
    }
    host.ssh_overrides.allow_password_auth = resolved.password_auth;
    host.ssh_overrides.allow_pubkey_auth = resolved.pubkey_auth;
    Ok(())
}

/// Build an [`SshExecutor`] for a remote host with full SSH options (auth,
/// strict/TOFU `known_hosts`, safe `become`, `--ssh-config`, `ProxyJump`, and keepalive).
pub(crate) async fn connect_ssh_host(host: &crater_core::spec::Host) -> Result<SshExecutor> {
    let auth = if let Some(keypath) = &host.key {
        if host.ssh_overrides.allow_pubkey_auth == Some(false) {
            anyhow::bail!(
                "host {}: ssh_config 禁用了 PubkeyAuthentication，但当前配置了私钥认证",
                host.name
            );
        }
        crater_core::executor::SshAuth::Key {
            path: expand_tilde(keypath),
            passphrase: None,
        }
    } else if let Some(pw) = host.password.as_deref().filter(|s| !s.is_empty()) {
        if host.ssh_overrides.allow_password_auth == Some(false) {
            anyhow::bail!(
                "host {}: ssh_config 禁用了 PasswordAuthentication，请改用 --key 或 IdentityFile",
                host.name
            );
        }
        crater_core::executor::SshAuth::Password(pw.to_string())
    } else if host.ssh_overrides.use_ssh_agent {
        crater_core::executor::SshAuth::Agent
    } else {
        anyhow::bail!(
            "host {} needs --password or --key (or --ssh-agent)",
            host.name
        )
    };

    let host_key =
        if host.strict_host_key != Some(true) && host.ssh_overrides.strict_host_key_disable {
            crater_core::executor::HostKeyPolicy::InsecureDisable
        } else {
            crater_core::executor::HostKeyPolicy::from_env_and_opts(
                host.known_hosts.as_deref().map(expand_tilde),
                host.strict_host_key.unwrap_or(false),
            )?
        };
    let become_cfg = if host.become_root {
        Some(crater_core::executor::BecomeConfig {
            user: host
                .become_user
                .clone()
                .filter(|u| !u.trim().is_empty())
                .unwrap_or_else(|| "root".to_string()),
            password: host.become_password.clone().filter(|p| !p.is_empty()),
        })
    } else {
        None
    };
    let mut options = crater_core::executor::SshOptions {
        host_key,
        become_cfg,
        connect_timeout: host.ssh_overrides.connect_timeout,
        command_timeout: host.ssh_overrides.command_timeout,
        ..crater_core::executor::SshOptions::default()
    };
    for hop_str in &host.ssh_overrides.proxy_jump {
        let hop = crater_core::ssh_config::JumpHop::parse(hop_str)?;
        options.proxy_jump.push(crater_core::executor::SshJump {
            host: hop.host,
            port: hop.port.unwrap_or(22),
            user: hop.user.unwrap_or_else(|| host.user.clone()),
            auth: auth.clone(),
            host_key: options.host_key.clone(),
        });
    }
    if let Some(ka) = host.ssh_overrides.keepalive_interval {
        options.keepalive_interval = ka;
    }
    if let Some(max) = host.ssh_overrides.keepalive_max {
        options.keepalive_max = max;
    }
    SshExecutor::connect_with_options(&host.address, host.port, &host.user, &auth, options).await
}

/// Build an executor for a host: local (dry-run or `@local`), SSH key, or SSH
/// password. Shared by component (`run_host`) and task (`run_task_on_host`).
pub(crate) async fn connect_executor(
    host: &crater_core::spec::Host,
    do_apply: bool,
) -> Result<Box<dyn Executor>> {
    if !do_apply || host.is_local() {
        return Ok(Box::new(LocalExecutor));
    }
    Ok(Box::new(connect_ssh_host(host).await?))
}

/// `--limit`:在 inventory 里挑一部分**执行目标**(主机名或组名)。
///
/// 语义与 ansible 的 `--limit` 一致,而且必须一致:机群契约、cast/exports
/// 仍按**整份 inventory** 成立 —— 限定的是"这次动谁",不是"机群变小了"。
/// 否则想对一台机器重跑一次 apply,就会被"控制面至少 3 台"的契约拦下来。
pub(crate) fn apply_limit(
    all: &[crater_core::spec::Host],
    limit: Option<&str>,
) -> Result<Vec<crater_core::spec::Host>> {
    let Some(spec_raw) = limit.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(all.to_vec());
    };
    // Support Ansible-style `@retry_file` syntax for re-running failed hosts.
    let owned_spec;
    let spec = if let Some(file_path) = spec_raw.strip_prefix('@') {
        owned_spec = std::fs::read_to_string(file_path)
            .with_context(|| format!("读取 --limit 列表文件 {file_path} 失败"))?;
        owned_spec.as_str()
    } else {
        spec_raw
    };
    let wanted: Vec<&str> = spec
        .split([',', '\n', '\r'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    // 组名靠 host.roles 匹配 —— roles 由组成员关系派生(D-077),已经是传递闭包。
    let picked: Vec<crater_core::spec::Host> = all
        .iter()
        .filter(|h| {
            wanted
                .iter()
                .any(|w| h.name == *w || h.roles.iter().any(|r| r == w))
        })
        .cloned()
        .collect();
    if picked.is_empty() {
        // 报错要**把可选项列出来**:打错一个组名与"这组本来就空"是两回事,
        // 而只说"没选中"会让人反复猜。
        let names: Vec<&str> = all.iter().map(|h| h.name.as_str()).collect();
        let mut groups: Vec<&str> = all
            .iter()
            .flat_map(|h| h.roles.iter().map(|r| r.as_str()))
            .collect();
        groups.sort_unstable();
        groups.dedup();
        anyhow::bail!(
            "--limit `{spec}` 没选中任何主机\n  可选主机:{}\n  可选组:{}",
            names.join(", "),
            if groups.is_empty() {
                "(inventory 没有分组)".into()
            } else {
                groups.join(", ")
            }
        );
    }
    Ok(picked)
}

/// 把 `${env:VAR}` 与 `password_file:` 解成真值。
///
/// 只认 `${env:NAME}` 这一种形式,不做通用插值 —— 凭据字段上支持任意表达式
/// 只会让"这个口令到底从哪来"变成一道谜题,而那正是出事时最不想面对的谜题。
fn resolve_secrets(hosts: &mut [crater_core::spec::Host]) -> Result<()> {
    for h in hosts.iter_mut() {
        if let Some(pw) = h.password.take() {
            let resolved = expand_env(&pw).with_context(|| format!("主机 {}", h.name))?;
            crater_core::secret::global_secrets().register(&resolved);
            h.password = Some(resolved);
        }
        if let Some(pf) = h.password_file.take() {
            let path = expand_tilde(&pf);
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("主机 {}:读口令文件 {}", h.name, path.display()))?;
            if h.password.is_some() {
                anyhow::bail!(
                    "主机 {}:password 与 password_file 同时给了 —— 哪个生效不该靠猜",
                    h.name
                );
            }
            // 末尾换行是 `echo secret > f` 的必然产物,不该被当成口令的一部分。
            let resolved = raw.trim_end_matches(['\n', '\r']).to_string();
            crater_core::secret::global_secrets().register(&resolved);
            h.password = Some(resolved);
        }
        if let Some(k) = h.key.take() {
            let expanded =
                expand_env(&k.to_string_lossy()).with_context(|| format!("主机 {}", h.name))?;
            h.key = Some(PathBuf::from(expanded));
        }
        if let Some(bpw) = h.become_password.take() {
            let resolved = expand_env(&bpw).with_context(|| format!("主机 {}", h.name))?;
            crater_core::secret::global_secrets().register(&resolved);
            h.become_password = Some(resolved);
        }
        if let Some(bpf) = h.become_password_file.take() {
            let path = expand_tilde(&bpf);
            let raw = std::fs::read_to_string(&path)
                .with_context(|| format!("主机 {}:读提权口令文件 {}", h.name, path.display()))?;
            if h.become_password.is_some() {
                anyhow::bail!(
                    "主机 {}:become_password 与 become_password_file 同时给了 —— 哪个生效不该靠猜",
                    h.name
                );
            }
            let resolved = raw.trim_end_matches(['\n', '\r']).to_string();
            crater_core::secret::global_secrets().register(&resolved);
            h.become_password = Some(resolved);
        }
        if let Some(kh) = h.known_hosts.take() {
            let expanded =
                expand_env(&kh.to_string_lossy()).with_context(|| format!("主机 {}", h.name))?;
            h.known_hosts = Some(PathBuf::from(expanded));
        }
    }
    Ok(())
}

/// `${env:NAME}` → 环境变量。变量缺失是**硬错误**:悄悄替成空串,
/// 表现出来是"认证失败",而真因(忘了 export)要查很久。
fn expand_env(s: &str) -> Result<String> {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("${env:") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 6..];
        let Some(j) = after.find('}') else {
            anyhow::bail!("`${{env:` 没有闭合的 `}}`:{s}");
        };
        let name = &after[..j];
        let v = std::env::var(name).map_err(|_| {
            anyhow::anyhow!("环境变量 `{name}` 没设(inventory 里引用了 ${{env:{name}}})")
        })?;
        out.push_str(&v);
        rest = &after[j + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// 字面口令的提醒。**只提醒一次、只在有字面口令时** —— 每次 apply 都刷一屏
/// 警告,结果只会是所有人都学会无视它。
fn warn_literal_passwords(hosts: &[crater_core::spec::Host], path: &Path) {
    let n = hosts
        .iter()
        .filter(|h| {
            !h.is_local()
                && ((h.password.is_some() && h.password_file.is_none())
                    || (h.become_password.is_some() && h.become_password_file.is_none()))
        })
        .count();
    if n == 0 {
        return;
    }
    // 已经在 git 里的才提醒:不在版本库的 inventory 里写明文,是本地的事。
    let in_git = std::process::Command::new("git")
        .args(["ls-files", "--error-unmatch"])
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !in_git {
        return;
    }
    // 同一条命令里 hosts() 会被调用不止一次(hosts / exec_hosts),
    // 不去重就把同一句刷两遍 —— 重复的告警是最快被无视的那一种。
    static WARNED: std::sync::OnceLock<std::sync::Mutex<std::collections::BTreeSet<PathBuf>>> =
        std::sync::OnceLock::new();
    if let Ok(mut set) = WARNED.get_or_init(Default::default).lock() {
        if !set.insert(path.to_path_buf()) {
            return;
        }
    }
    eprintln!(
        "提醒:{} 已被 git 跟踪,其中 {n} 台写着字面口令 —— git 历史删不掉。",
        path.display()
    );
    eprintln!("      改用 `key:`、`password_file:` 或 `password: \"${{env:VAR}}\"`。");
}

/// 三层目标解析的实现:
///
/// - `-i inventory.yaml` —— 机群,**每台各自的凭据**(来自文件);
/// - `--host a,b,c` —— 小机群,**共用一份凭据**(user + password|key);
/// - 两者都没有 —— 单台**本机**(在控制端跑)。
///
/// 异物凭据(每台不同)**刻意不能**用 `--host` 表达 —— 它只有一份凭据。
/// 要那个就写 inventory 文件。
pub(crate) fn target_hosts(
    inv: Option<&Path>,
    host: Option<String>,
    user: &str,
    password: Option<String>,
    key: Option<PathBuf>,
    port: u16,
) -> Result<Vec<crater_core::spec::Host>> {
    if let Some(p) = inv {
        let p_str = p.to_string_lossy();
        let spec = if p_str.starts_with("http://") || p_str.starts_with("https://") {
            let url = p_str.to_string();
            let rt = tokio::runtime::Handle::try_current();
            if rt.is_ok() {
                std::thread::spawn(move || {
                    tokio::runtime::Runtime::new()
                        .unwrap()
                        .block_on(CraterSpec::from_http_url(&url))
                })
                .join()
                .map_err(|_| anyhow::anyhow!("dynamic HTTP inventory thread panicked"))??
            } else {
                tokio::runtime::Runtime::new()?.block_on(CraterSpec::from_http_url(&url))?
            }
        } else if is_dynamic_inventory_script(p) {
            CraterSpec::from_dynamic_script(p)?
        } else {
            CraterSpec::from_yaml_file(p)?
        };
        let mut inv = spec.inventory;
        if inv.hosts.is_empty() {
            anyhow::bail!("inventory {} has no hosts", p.display());
        }
        // Derive roles from groups (D-077) + merge the three var levels into each
        // host (D-082: global ⊕ group ⊕ host).
        inv.resolve();
        // 凭据在**执行前**才解成真值。
        //
        // 刻意不在 from_yaml_file 里做:UI 的读取路径也走那条,而那条不该
        // 看见明文 —— 解析得越晚,明文在进程里活得越短、泄进日志/接口的
        // 机会越少。
        let mut hosts = inv.hosts;
        resolve_secrets(&mut hosts)?;
        warn_literal_passwords(&hosts, p);
        Ok(hosts)
    } else if let Some(h) = host {
        let hosts: Vec<_> = h
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|addr| crater_core::spec::Host {
                name: addr.to_string(),
                address: addr.to_string(),
                user: user.to_string(),
                port,
                password: password.clone(),
                password_file: None, // --host 是命令行直给,没有文件那一层
                key: key.clone(),
                become_root: false,
                become_user: None,
                become_password: None,
                become_password_file: None,
                known_hosts: None,
                strict_host_key: None,
                roles: vec![],
                vars: BTreeMap::new(),
                ssh_overrides: SshOverrides::default(),
            })
            .collect();
        if hosts.is_empty() {
            anyhow::bail!("--host given but no addresses parsed");
        }
        Ok(hosts)
    } else {
        // No target → local install on the control machine.
        Ok(vec![crater_core::spec::Host::local()])
    }
}

fn is_dynamic_inventory_script(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    if matches!(ext.as_deref(), Some("yaml" | "yml" | "json")) {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            return meta.permissions().mode() & 0o111 != 0;
        }
    }
    matches!(ext.as_deref(), Some("py" | "sh" | "ps1" | "exe"))
}

#[allow(dead_code)]
pub(crate) fn exceeds_max_fail_percentage(
    failed: usize,
    total: usize,
    max_pct: Option<u8>,
) -> bool {
    let Some(pct) = max_pct else {
        return failed > 0;
    };
    if total == 0 {
        return false;
    }
    (failed * 100) > (total * usize::from(pct.min(100)))
}

#[allow(dead_code)]
pub(crate) fn write_retry_file(path: &Path, failed_hosts: &[String]) -> Result<()> {
    if failed_hosts.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{}\n", failed_hosts.join("\n")))?;
    Ok(())
}

#[cfg(test)]
mod batch_tests {
    use super::batches;
    use crater_core::spec::Host;

    fn hosts(n: usize) -> Vec<Host> {
        (0..n)
            .map(|i| Host {
                name: format!("n{i}"),
                ..Host::local()
            })
            .collect()
    }

    #[test]
    fn no_serial_means_one_batch() {
        assert_eq!(batches(&hosts(5), None).unwrap().len(), 1);
        assert_eq!(batches(&hosts(5), Some("")).unwrap().len(), 1);
    }

    #[test]
    fn count_splits_with_a_short_last_batch() {
        let b = batches(&hosts(5), Some("2")).unwrap();
        assert_eq!(b.iter().map(|c| c.len()).collect::<Vec<_>>(), vec![2, 2, 1]);
    }

    /// 百分比向上取整、且至少 1 台 —— 向下取整会得到 0,
    /// 那会让整条命令什么都不做,而且看不出是为什么。
    #[test]
    fn percentage_rounds_up_and_never_yields_an_empty_batch() {
        assert_eq!(batches(&hosts(5), Some("40%")).unwrap().len(), 3); // 每批 2
        let b = batches(&hosts(5), Some("10%")).unwrap();
        assert_eq!(b.len(), 5, "10% of 5 → 1 台一批,不是 0");
        assert!(b.iter().all(|c| !c.is_empty()));
    }

    #[test]
    fn bad_specs_are_refused_not_guessed() {
        assert!(batches(&hosts(3), Some("abc")).is_err());
        assert!(batches(&hosts(3), Some("0%")).is_err());
        assert!(batches(&hosts(3), Some("101%")).is_err());
    }

    #[test]
    fn a_batch_larger_than_the_fleet_is_just_one_batch() {
        assert_eq!(batches(&hosts(3), Some("99")).unwrap().len(), 1);
    }
}

#[cfg(test)]
mod secret_tests {
    use super::{expand_env, resolve_secrets};
    use crater_core::spec::Host;

    fn host() -> Host {
        Host {
            name: "n1".into(),
            address: "10.0.0.1".into(),
            ..Host::local()
        }
    }

    #[test]
    fn env_refs_expand_in_place() {
        std::env::set_var("CRATER_TEST_PW", "s3cret");
        assert_eq!(expand_env("${env:CRATER_TEST_PW}").unwrap(), "s3cret");
        // 前后缀保留:`${env:X}` 只是值的一部分也算数。
        assert_eq!(
            expand_env("pre-${env:CRATER_TEST_PW}-post").unwrap(),
            "pre-s3cret-post"
        );
        assert_eq!(expand_env("没有引用").unwrap(), "没有引用");
    }

    /// 变量缺失必须**硬失败**。悄悄替成空串,表现出来是"认证失败",
    /// 而真因(忘了 export)要查很久。
    #[test]
    fn a_missing_variable_is_an_error_not_an_empty_string() {
        let e = expand_env("${env:CRATER_TEST_DEFINITELY_UNSET}").unwrap_err();
        assert!(
            e.to_string().contains("CRATER_TEST_DEFINITELY_UNSET"),
            "{e}"
        );
    }

    #[test]
    fn an_unclosed_reference_is_refused() {
        assert!(expand_env("${env:OPEN").is_err());
    }

    #[test]
    fn password_file_is_read_and_trailing_newline_stripped() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("pw");
        // `echo secret > f` 的必然产物 —— 换行不该被当成口令的一部分。
        std::fs::write(&f, "s3cret\n").unwrap();
        let mut hs = vec![Host {
            password_file: Some(f),
            ..host()
        }];
        resolve_secrets(&mut hs).unwrap();
        assert_eq!(hs[0].password.as_deref(), Some("s3cret"));
    }

    /// 两个都给时不许猜 —— "哪个生效"靠猜,是最难复现的一类故障。
    #[test]
    fn password_and_password_file_together_are_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("pw");
        std::fs::write(&f, "x").unwrap();
        let mut hs = vec![Host {
            password: Some("y".into()),
            password_file: Some(f),
            ..host()
        }];
        assert!(resolve_secrets(&mut hs).is_err());
    }

    #[test]
    fn become_password_file_is_read_and_conflicts_refused() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("sudo_pw");
        std::fs::write(&f, "sudo-s3cret\r\n").unwrap();

        let mut hs = vec![Host {
            become_root: true,
            become_password_file: Some(f.clone()),
            ..host()
        }];
        resolve_secrets(&mut hs).unwrap();
        assert_eq!(hs[0].become_password.as_deref(), Some("sudo-s3cret"));

        let mut conflict = vec![Host {
            become_root: true,
            become_password: Some("inline".into()),
            become_password_file: Some(f),
            ..host()
        }];
        assert!(resolve_secrets(&mut conflict).is_err());
    }

    #[test]
    fn become_password_and_known_hosts_expand_env_vars() {
        std::env::set_var("CRATER_TEST_BECOME_PW", "root-pass");
        std::env::set_var("CRATER_TEST_KH_PATH", "/etc/crater/known_hosts");
        let mut hs = vec![Host {
            become_root: true,
            become_password: Some("${env:CRATER_TEST_BECOME_PW}".into()),
            known_hosts: Some(std::path::PathBuf::from("${env:CRATER_TEST_KH_PATH}")),
            ..host()
        }];
        resolve_secrets(&mut hs).unwrap();
        assert_eq!(hs[0].become_password.as_deref(), Some("root-pass"));
        assert_eq!(
            hs[0].known_hosts.as_deref(),
            Some(std::path::Path::new("/etc/crater/known_hosts"))
        );
    }

    #[test]
    fn inventory_known_hosts_and_strict_propagate_to_hosts() {
        let yaml = r#"
inventory:
  known_hosts: /etc/ssh/known_hosts
  strict_host_key: true
  hosts:
    - name: prod1
      address: 192.168.10.225
      user: ubuntu
      become: true
    - name: prod2
      address: 192.168.10.226
      user: ubuntu
      strict_host_key: false
"#;
        let mut spec: crater_core::spec::CraterSpec = serde_yaml::from_str(yaml).unwrap();
        spec.inventory.resolve();
        assert_eq!(
            spec.inventory.hosts[0].known_hosts.as_deref(),
            Some(std::path::Path::new("/etc/ssh/known_hosts"))
        );
        assert_eq!(spec.inventory.hosts[0].strict_host_key, Some(true));
        assert!(spec.inventory.hosts[0].become_root);
        // Host-level override takes precedence.
        assert_eq!(spec.inventory.hosts[1].strict_host_key, Some(false));
    }

    #[test]
    fn target_opts_and_ssh_conn_opts_debug_redact_passwords() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct W {
            #[command(flatten)]
            t: super::TargetOpts,
        }
        #[derive(clap::Parser)]
        struct S {
            #[command(flatten)]
            c: super::SshConnOpts,
        }
        let t = W::parse_from([
            "x",
            "--host",
            "192.168.10.225",
            "--password",
            "CliSshPw!1",
            "--become-password",
            "CliBecomePw!2",
        ])
        .t;
        let td = format!("{t:?}");
        assert!(!td.contains("CliSshPw!1"), "{td}");
        assert!(!td.contains("CliBecomePw!2"), "{td}");
        assert!(td.contains("<redacted>"));

        let c = S::parse_from([
            "x",
            "--host",
            "192.168.10.225",
            "--password",
            "ConnSshPw!3",
            "--become-password",
            "ConnBecomePw!4",
        ])
        .c;
        let cd = format!("{c:?}");
        assert!(!cd.contains("ConnSshPw!3"), "{cd}");
        assert!(!cd.contains("ConnBecomePw!4"), "{cd}");
        assert!(cd.contains("<redacted>"));
    }

    #[test]
    fn ssh_config_resolves_host_and_cli_overrides_win() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("ssh_config");
        let kh = d.path().join("known_hosts");
        let key = d.path().join("id_ed25519");
        std::fs::write(&kh, "").unwrap();
        std::fs::write(&key, "").unwrap();
        std::fs::write(
            &cfg,
            format!(
                "\u{feff}Host prod\n\
                   HostName 192.168.10.225\n\
                   User ubuntu\n\
                   Port 2222\n\
                   IdentityFile \"{}\"\n\
                   UserKnownHostsFile \"{}\"\n\
                   StrictHostKeyChecking yes\n",
                key.display(),
                kh.display()
            ),
        )
        .unwrap();

        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct W {
            #[command(flatten)]
            t: super::TargetOpts,
        }
        let opts = W::parse_from(["x", "--host", "prod", "--ssh-config", cfg.to_str().unwrap()]).t;
        let hs = opts.hosts().unwrap();
        assert_eq!(hs.len(), 1);
        assert_eq!(hs[0].name, "prod");
        assert_eq!(hs[0].address, "192.168.10.225");
        assert_eq!(hs[0].user, "ubuntu");
        assert_eq!(hs[0].port, 2222);
        assert_eq!(hs[0].key.as_deref(), Some(key.as_path()));
        assert_eq!(hs[0].known_hosts.as_deref(), Some(kh.as_path()));
        assert_eq!(hs[0].strict_host_key, Some(true));

        // Explicit CLI --user and --port override ssh_config values.
        let opts2 = W::parse_from([
            "x",
            "--host",
            "prod",
            "--user",
            "ops",
            "--port",
            "2200",
            "--ssh-config",
            cfg.to_str().unwrap(),
        ])
        .t;
        let hs2 = opts2.hosts().unwrap();
        assert_eq!(hs2[0].user, "ops");
        assert_eq!(hs2[0].port, 2200);
    }

    #[test]
    fn ssh_config_strict_cli_flag_cannot_be_downgraded() {
        let d = tempfile::tempdir().unwrap();
        let cfg = d.path().join("ssh_config");
        std::fs::write(&cfg, "Host p\n  StrictHostKeyChecking no\n").unwrap();

        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct W {
            #[command(flatten)]
            t: super::TargetOpts,
        }
        let opts = W::parse_from([
            "x",
            "--host",
            "p",
            "--strict-host-key",
            "--ssh-config",
            cfg.to_str().unwrap(),
        ])
        .t;
        let hs = opts.hosts().unwrap();
        assert_eq!(hs[0].strict_host_key, Some(true));
        assert!(!hs[0].ssh_overrides.strict_host_key_disable);
    }
}
