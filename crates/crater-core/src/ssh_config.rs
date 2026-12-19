//! Minimal, strict OpenSSH client config (`--ssh-config <FILE>`) resolver.
//!
//! Designed for compatibility with direct-connect `DEPLOY_SSH_CONFIG` files in
//! CI/automation while preserving crater's "fail loudly instead of silently
//! degrading" rule:
//! - Supports `Host` pattern blocks (glob `*`/`?` and `!` negation, first-match-wins),
//!   `Include` (relative/glob with cycle detection), `ProxyJump` (single or chained hops),
//!   `ConnectTimeout`, `HostName`, `User`, `Port`, `IdentityFile`, `UserKnownHostsFile`,
//!   `StrictHostKeyChecking`, `ServerAliveInterval`, `ServerAliveCountMax`,
//!   `PasswordAuthentication`, `PubkeyAuthentication`, and benign non-interactive
//!   directives (`IdentitiesOnly`, `BatchMode`, etc.).
//! - Strips UTF-8 BOM (`\u{feff}`) automatically for Windows compatibility.
//! - Refuses unsupported transport/control directives (`ProxyCommand`, `Match`,
//!   forwarding, certificates, control sockets, unknown keys) with explicit boundary errors.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::spec::strip_utf8_bom;

const MAX_INCLUDE_DEPTH: usize = 8;

/// A single jump hop parsed from OpenSSH `ProxyJump` (`[user@]host[:port]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JumpHop {
    pub user: Option<String>,
    pub host: String,
    pub port: Option<u16>,
}

impl JumpHop {
    /// Parse a single jump hop (`host`, `host:port`, `user@host`, `user@host:port`,
    /// `[::1]:2222`, or `user@[::1]:2222`).
    pub fn parse(spec: &str) -> crate::Result<Self> {
        let raw = spec.trim();
        if raw.is_empty() {
            anyhow::bail!("ProxyJump 跳板地址不能为空");
        }
        let (user, rest) = match raw.split_once('@') {
            Some((u, r)) => {
                if u.is_empty() {
                    anyhow::bail!("ProxyJump 跳板 `{raw}` 的用户名为空");
                }
                (Some(u.to_string()), r)
            }
            None => (None, raw),
        };
        let (host, port) = if let Some(after_open) = rest.strip_prefix('[') {
            let Some((ipv6, tail)) = after_open.split_once(']') else {
                anyhow::bail!("ProxyJump 跳板 `{raw}` 缺少右括号 `]`");
            };
            let port = if tail.is_empty() {
                None
            } else if let Some(p_str) = tail.strip_prefix(':') {
                let p: u16 = p_str
                    .parse()
                    .map_err(|_| anyhow::anyhow!("ProxyJump 跳板 `{raw}` 端口无效: `{p_str}`"))?;
                if p == 0 {
                    anyhow::bail!("ProxyJump 跳板 `{raw}` 端口不能为 0");
                }
                Some(p)
            } else {
                anyhow::bail!("ProxyJump 跳板 `{raw}` 语法无效");
            };
            (ipv6.to_string(), port)
        } else if let Some((h, p_str)) = rest.rsplit_once(':') {
            let p: u16 = p_str
                .parse()
                .map_err(|_| anyhow::anyhow!("ProxyJump 跳板 `{raw}` 端口无效: `{p_str}`"))?;
            if p == 0 {
                anyhow::bail!("ProxyJump 跳板 `{raw}` 端口不能为 0");
            }
            (h.to_string(), Some(p))
        } else {
            (rest.to_string(), None)
        };
        if host.is_empty() {
            anyhow::bail!("ProxyJump 跳板 `{raw}` 的主机名为空");
        }
        Ok(Self { user, host, port })
    }

    /// Parse a comma-separated `ProxyJump` chain (`none` yields an empty `Vec`).
    pub fn parse_chain(spec: &str) -> crate::Result<Vec<Self>> {
        let trimmed = spec.trim();
        if trimmed.is_empty() || is_none_keyword(trimmed) {
            return Ok(Vec::new());
        }
        trimmed.split(',').map(Self::parse).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictHostKeySetting {
    Strict,
    AcceptNew,
    Disable,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolvedSshConfig {
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_files: Vec<PathBuf>,
    pub user_known_hosts_files: Vec<PathBuf>,
    pub known_hosts_disabled: bool,
    pub strict_host_key: Option<StrictHostKeySetting>,
    pub server_alive_interval: Option<Option<Duration>>,
    pub server_alive_count_max: Option<usize>,
    pub connect_timeout: Option<Duration>,
    pub proxy_jump: Vec<JumpHop>,
    pub password_auth: Option<bool>,
    pub pubkey_auth: Option<bool>,
}

impl ResolvedSshConfig {
    /// Pick the first existing `IdentityFile`, falling back to the first declared
    /// path so missing-key errors still report the exact configured file.
    pub fn primary_identity_file(&self) -> Option<PathBuf> {
        self.identity_files
            .iter()
            .find(|p| p.is_file())
            .cloned()
            .or_else(|| self.identity_files.first().cloned())
    }

    /// Pick the first existing `UserKnownHostsFile`, falling back to the first
    /// declared path.
    pub fn primary_known_hosts_file(&self) -> Option<PathBuf> {
        self.user_known_hosts_files
            .iter()
            .find(|p| p.is_file())
            .cloned()
            .or_else(|| self.user_known_hosts_files.first().cloned())
    }
}

#[derive(Debug, Clone)]
pub struct SshConfig {
    source: String,
    base_dir: Option<PathBuf>,
    lines: Vec<String>,
}

impl SshConfig {
    pub fn from_file(path: &Path) -> crate::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("读 ssh_config {} 失败: {e}", path.display()))?;
        Ok(Self {
            source: path.display().to_string(),
            base_dir: path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf),
            lines: strip_utf8_bom(&text).lines().map(str::to_string).collect(),
        })
    }

    pub fn parse(text: &str) -> Self {
        Self {
            source: "<ssh_config>".to_string(),
            base_dir: None,
            lines: strip_utf8_bom(text).lines().map(str::to_string).collect(),
        }
    }

    /// Resolve OpenSSH config options for `target_host` using OpenSSH
    /// first-match-wins semantics (including `Include` with cycle detection).
    pub fn resolve(
        &self,
        target_host: &str,
        home_dir: Option<&Path>,
    ) -> crate::Result<ResolvedSshConfig> {
        let mut out = ResolvedSshConfig::default();
        let mut global_kh: Vec<PathBuf> = Vec::new();
        let mut raw_identity_files: Vec<String> = Vec::new();
        let mut raw_user_kh: Vec<String> = Vec::new();
        let mut raw_global_kh: Vec<String> = Vec::new();
        let mut proxy_jump_set = false;
        let mut visited: HashSet<PathBuf> = HashSet::new();
        if self.base_dir.is_some() {
            let p = Path::new(&self.source);
            if p.is_file() {
                if let Ok(canon) = std::fs::canonicalize(p) {
                    visited.insert(canon);
                }
            }
        }

        let mut active = true;
        self.resolve_into(
            target_host,
            home_dir,
            &mut active,
            &mut out,
            &mut proxy_jump_set,
            &mut raw_identity_files,
            &mut raw_user_kh,
            &mut raw_global_kh,
            &mut visited,
            0,
        )?;

        let effective_host = out.hostname.as_deref().unwrap_or(target_host);
        let effective_user = out.user.as_deref().unwrap_or("root");
        let effective_port = out.port.unwrap_or(22);

        out.identity_files = raw_identity_files
            .into_iter()
            .map(|p| {
                expand_ssh_path(
                    &p,
                    effective_host,
                    target_host,
                    effective_user,
                    effective_port,
                    home_dir,
                )
            })
            .collect();
        out.user_known_hosts_files = raw_user_kh
            .into_iter()
            .map(|p| {
                expand_ssh_path(
                    &p,
                    effective_host,
                    target_host,
                    effective_user,
                    effective_port,
                    home_dir,
                )
            })
            .collect();
        global_kh.extend(raw_global_kh.into_iter().map(|p| {
            expand_ssh_path(
                &p,
                effective_host,
                target_host,
                effective_user,
                effective_port,
                home_dir,
            )
        }));
        if out.user_known_hosts_files.is_empty()
            && !out.known_hosts_disabled
            && !global_kh.is_empty()
        {
            out.user_known_hosts_files = global_kh;
        }

        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn resolve_into(
        &self,
        target_host: &str,
        home_dir: Option<&Path>,
        active: &mut bool,
        out: &mut ResolvedSshConfig,
        proxy_jump_set: &mut bool,
        raw_identity_files: &mut Vec<String>,
        raw_user_kh: &mut Vec<String>,
        raw_global_kh: &mut Vec<String>,
        visited: &mut HashSet<PathBuf>,
        depth: usize,
    ) -> crate::Result<()> {
        for (idx, raw_line) in self.lines.iter().enumerate() {
            let line_no = idx + 1;
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key_raw, rest)) = split_keyword_and_rest(trimmed) else {
                anyhow::bail!("{} 第 {line_no} 行语法无效: `{trimmed}`", self.source);
            };
            let key = key_raw.to_ascii_lowercase();

            if key == "match" {
                anyhow::bail!(
                    "{} 第 {line_no} 行使用了暂不支持的 `{key_raw}` 指令\
                     （crater 当前仅支持显式 `Host` 块与 `Include`）",
                    self.source
                );
            }

            if key == "include" {
                if depth >= MAX_INCLUDE_DEPTH {
                    anyhow::bail!(
                        "{} 第 {line_no} 行 `Include` 嵌套超过最大深度 ({MAX_INCLUDE_DEPTH})",
                        self.source
                    );
                }
                let args = tokenize_args(rest).map_err(|e| {
                    anyhow::anyhow!("{} 第 {line_no} 行解析 `Include` 失败: {e}", self.source)
                })?;
                if args.is_empty() {
                    anyhow::bail!("{} 第 {line_no} 行 `Include` 缺少路径", self.source);
                }
                let base = self.base_dir.as_deref().ok_or_else(|| {
                    anyhow::anyhow!(
                        "{} 第 {line_no} 行 `Include` 需要通过 `SshConfig::from_file` 加载配置文件",
                        self.source
                    )
                })?;
                for pat in args {
                    for inc_path in expand_include_pattern(&pat, base, home_dir) {
                        let canon =
                            std::fs::canonicalize(&inc_path).unwrap_or_else(|_| inc_path.clone());
                        if !visited.insert(canon.clone()) {
                            continue;
                        }
                        let inc_cfg = SshConfig::from_file(&inc_path)?;
                        inc_cfg.resolve_into(
                            target_host,
                            home_dir,
                            active,
                            out,
                            proxy_jump_set,
                            raw_identity_files,
                            raw_user_kh,
                            raw_global_kh,
                            visited,
                            depth + 1,
                        )?;
                    }
                }
                continue;
            }

            if key == "host" {
                let patterns = tokenize_args(rest).map_err(|e| {
                    anyhow::anyhow!("{} 第 {line_no} 行解析 `Host` 失败: {e}", self.source)
                })?;
                if patterns.is_empty() {
                    anyhow::bail!("{} 第 {line_no} 行 `Host` 缺少匹配模式", self.source);
                }
                *active = host_patterns_match(target_host, &patterns);
                continue;
            }

            if !*active {
                continue;
            }

            if is_hard_unsupported_directive(&key) {
                anyhow::bail!(
                    "{} 第 {line_no} 行在匹配主机 `{target_host}` 的配置中包含暂不支持的指令 `{key_raw}`：\
                     crater 基于 russh 直连/ProxyJump 隧道，暂不支持 ProxyCommand、端口转发、\
                     证书认证或 ControlMaster 会话复用；请改用 `ProxyJump` 或直连参数 \
                     `--host`/`--user`/`--port`/`--key`/`--known-hosts`。",
                    self.source
                );
            }

            let args = tokenize_args(rest).map_err(|e| {
                anyhow::anyhow!("{} 第 {line_no} 行解析 `{key_raw}` 失败: {e}", self.source)
            })?;
            let first_val = args.first().map(String::as_str).unwrap_or("");
            if first_val.is_empty() {
                anyhow::bail!("{} 第 {line_no} 行 `{key_raw}` 缺少配置值", self.source);
            }

            match key.as_str() {
                "hostname" => {
                    if out.hostname.is_none() {
                        out.hostname = Some(first_val.replace("%h", target_host));
                    }
                }
                "user" => {
                    if out.user.is_none() {
                        out.user = Some(first_val.to_string());
                    }
                }
                "port" => {
                    if out.port.is_none() {
                        let p: u16 = first_val.parse().map_err(|_| {
                            anyhow::anyhow!(
                                "{} 第 {line_no} 行无效端口 `Port {first_val}`",
                                self.source
                            )
                        })?;
                        if p == 0 {
                            anyhow::bail!("{} 第 {line_no} 行端口不能为 0", self.source);
                        }
                        out.port = Some(p);
                    }
                }
                "proxyjump" => {
                    if !*proxy_jump_set {
                        out.proxy_jump = JumpHop::parse_chain(first_val).map_err(|e| {
                            anyhow::anyhow!(
                                "{} 第 {line_no} 行解析 `ProxyJump` 失败: {e}",
                                self.source
                            )
                        })?;
                        *proxy_jump_set = true;
                    }
                }
                "connecttimeout" => {
                    if out.connect_timeout.is_none() {
                        let secs: u64 = first_val.parse().map_err(|_| {
                            anyhow::anyhow!(
                                "{} 第 {line_no} 行无效 ConnectTimeout `{first_val}`",
                                self.source
                            )
                        })?;
                        if secs > 0 {
                            out.connect_timeout = Some(Duration::from_secs(secs));
                        }
                    }
                }
                "identityfile" => {
                    if !is_none_keyword(first_val) {
                        raw_identity_files.push(first_val.to_string());
                    }
                }
                "userknownhostsfile" => {
                    if raw_user_kh.is_empty() && !out.known_hosts_disabled {
                        if args.len() == 1 && is_disabled_kh(first_val) {
                            out.known_hosts_disabled = true;
                        } else {
                            for a in &args {
                                if !is_disabled_kh(a) {
                                    raw_user_kh.push(a.clone());
                                }
                            }
                            if raw_user_kh.is_empty() {
                                out.known_hosts_disabled = true;
                            }
                        }
                    }
                }
                "globalknownhostsfile" => {
                    if raw_global_kh.is_empty() {
                        for a in &args {
                            if !is_disabled_kh(a) {
                                raw_global_kh.push(a.clone());
                            }
                        }
                    }
                }
                "stricthostkeychecking" => {
                    if out.strict_host_key.is_none() {
                        out.strict_host_key = Some(match first_val.to_ascii_lowercase().as_str() {
                            "yes" | "true" | "on" => StrictHostKeySetting::Strict,
                            "accept-new" => StrictHostKeySetting::AcceptNew,
                            "no" | "off" | "false" => StrictHostKeySetting::Disable,
                            "ask" => anyhow::bail!(
                                "{} 第 {line_no} 行 `StrictHostKeyChecking ask` 不可用：\
                                 crater 为非交互式工具，请改为 `yes` 或 `accept-new`",
                                self.source
                            ),
                            other => anyhow::bail!(
                                "{} 第 {line_no} 行未知 StrictHostKeyChecking 值 `{other}`",
                                self.source
                            ),
                        });
                    }
                }
                "serveraliveinterval" => {
                    if out.server_alive_interval.is_none() {
                        let secs: u64 = first_val.parse().map_err(|_| {
                            anyhow::anyhow!(
                                "{} 第 {line_no} 行无效 ServerAliveInterval `{first_val}`",
                                self.source
                            )
                        })?;
                        out.server_alive_interval = Some(if secs == 0 {
                            None
                        } else {
                            Some(Duration::from_secs(secs))
                        });
                    }
                }
                "serveralivecountmax" => {
                    if out.server_alive_count_max.is_none() {
                        let cnt: usize = first_val.parse().map_err(|_| {
                            anyhow::anyhow!(
                                "{} 第 {line_no} 行无效 ServerAliveCountMax `{first_val}`",
                                self.source
                            )
                        })?;
                        out.server_alive_count_max = Some(cnt);
                    }
                }
                "passwordauthentication" => {
                    if out.password_auth.is_none() {
                        out.password_auth =
                            Some(parse_yes_no(first_val, &self.source, line_no, key_raw)?);
                    }
                }
                "pubkeyauthentication" => {
                    if out.pubkey_auth.is_none() {
                        out.pubkey_auth =
                            Some(parse_yes_no(first_val, &self.source, line_no, key_raw)?);
                    }
                }
                other if is_benign_directive(other) => {}
                _ => {
                    anyhow::bail!(
                        "{} 第 {line_no} 行包含 crater 暂不支持或未识别的指令 `{key_raw}`（匹配主机 `{target_host}`）",
                        self.source
                    );
                }
            }
        }
        Ok(())
    }
}

fn expand_include_pattern(raw: &str, base_dir: &Path, home_dir: Option<&Path>) -> Vec<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        match home_dir {
            Some(h) => h.join(rest),
            None => PathBuf::from(raw),
        }
    } else {
        let p = PathBuf::from(raw);
        if p.is_absolute() {
            p
        } else {
            base_dir.join(p)
        }
    };

    let s = expanded.to_string_lossy();
    if !s.contains('*') && !s.contains('?') {
        return if expanded.is_file() {
            vec![expanded]
        } else {
            Vec::new()
        };
    }

    let Some(parent) = expanded.parent() else {
        return Vec::new();
    };
    let Some(file_pat) = expanded
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
    else {
        return Vec::new();
    };
    let Ok(rd) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut matches: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.file_name()
                    .map(|n| glob_match(&file_pat, &n.to_string_lossy()))
                    .unwrap_or(false)
        })
        .collect();
    matches.sort();
    matches
}

fn is_none_keyword(v: &str) -> bool {
    v.eq_ignore_ascii_case("none")
}

fn is_disabled_kh(v: &str) -> bool {
    v.eq_ignore_ascii_case("none") || v == "/dev/null"
}

fn parse_yes_no(v: &str, source: &str, line_no: usize, key: &str) -> crate::Result<bool> {
    match v.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" => Ok(true),
        "no" | "false" | "off" => Ok(false),
        other => anyhow::bail!("{source} 第 {line_no} 行 `{key}` 需要 yes/no，收到 `{other}`"),
    }
}

fn is_hard_unsupported_directive(key: &str) -> bool {
    matches!(
        key,
        "proxycommand"
            | "proxyusefdpass"
            | "localcommand"
            | "remotecommand"
            | "localforward"
            | "remoteforward"
            | "dynamicforward"
            | "tunnel"
            | "forwardagent"
            | "certificatefile"
            | "hostkeyalias"
            | "controlmaster"
            | "controlpath"
            | "controlpersist"
            | "pkcs11provider"
            | "securitykeyprovider"
            | "identityagent"
            | "canonicalizehostname"
            | "canonicaldomains"
    )
}

fn is_benign_directive(key: &str) -> bool {
    matches!(
        key,
        "identitiesonly"
            | "batchmode"
            | "connectionattempts"
            | "tcpkeepalive"
            | "checkhostip"
            | "hashknownhosts"
            | "addkeystoagent"
            | "loglevel"
            | "compression"
            | "visualhostkey"
            | "preferredauthentications"
            | "addressfamily"
            | "bindaddress"
            | "ciphers"
            | "macs"
            | "kexalgorithms"
            | "hostkeyalgorithms"
            | "pubkeyacceptedalgorithms"
            | "pubkeyacceptedkeytypes"
            | "kbdinteractiveauthentication"
            | "challengeresponseauthentication"
            | "gssapiauthentication"
            | "forwardx11"
            | "x11forwarding"
            | "sendenv"
            | "setenv"
    )
}

/// Split `Key Value` or `Key = Value` into `(key, rest)`.
fn split_keyword_and_rest(line: &str) -> Option<(&str, &str)> {
    let mut chars = line.char_indices();
    let mut split_at = None;
    for (i, c) in &mut chars {
        if c.is_ascii_whitespace() || c == '=' {
            split_at = Some(i);
            break;
        }
    }
    let idx = split_at?;
    let key = &line[..idx];
    if key.is_empty() {
        return None;
    }
    let mut rest = line[idx..].trim_start();
    if let Some(after_eq) = rest.strip_prefix('=') {
        rest = after_eq.trim_start();
    }
    Some((key, rest))
}

/// Tokenize arguments preserving double-quoted segments without treating Windows
/// backslashes as escape characters.
fn tokenize_args(input: &str) -> std::result::Result<Vec<String>, &'static str> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut in_quotes = false;

    for c in input.chars() {
        if in_quotes {
            if c == '"' {
                in_quotes = false;
            } else {
                cur.push(c);
            }
            continue;
        }
        match c {
            '"' => {
                in_quotes = true;
                in_token = true;
            }
            '#' if !in_token => break,
            c if c.is_ascii_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }

    if in_quotes {
        return Err("引号未闭合");
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

/// OpenSSH `Host` pattern list evaluation:
/// any matching `!negated` pattern disqualifies the block; otherwise at least one
/// positive pattern must match.
fn host_patterns_match(host: &str, patterns: &[String]) -> bool {
    let mut matched = false;
    for pat in patterns {
        if let Some(neg) = pat.strip_prefix('!') {
            if glob_match(neg, host) {
                return false;
            }
        } else if glob_match(pat, host) {
            matched = true;
        }
    }
    matched
}

/// Simple OpenSSH glob matching (`*` and `?`).
fn glob_match(pat: &str, text: &str) -> bool {
    let p: Vec<char> = pat.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_pi, mut star_ti) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn expand_ssh_path(
    raw: &str,
    host: &str,
    alias: &str,
    user: &str,
    port: u16,
    home_dir: Option<&Path>,
) -> PathBuf {
    let mut expanded = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '%' {
            match chars.next() {
                Some('%') => expanded.push('%'),
                Some('h') => expanded.push_str(host),
                Some('n') => expanded.push_str(alias),
                Some('r') => expanded.push_str(user),
                Some('p') => expanded.push_str(&port.to_string()),
                Some('d') => {
                    if let Some(h) = home_dir {
                        expanded.push_str(&h.to_string_lossy());
                    } else {
                        expanded.push_str("%d");
                    }
                }
                Some(other) => {
                    expanded.push('%');
                    expanded.push(other);
                }
                None => expanded.push('%'),
            }
        } else {
            expanded.push(c);
        }
    }

    if let Some(rest) = expanded
        .strip_prefix("~/")
        .or_else(|| expanded.strip_prefix("~\\"))
    {
        if let Some(h) = home_dir {
            return h.join(rest);
        }
    } else if expanded == "~" {
        if let Some(h) = home_dir {
            return h.to_path_buf();
        }
    }
    PathBuf::from(expanded)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_direct_host_with_first_match_wins_and_bom() {
        let cfg_text = "\u{feff}# generated DEPLOY_SSH_CONFIG\r\n\
Host prod-db\r\n\
  HostName 192.168.10.225\r\n\
  User ubuntu\r\n\
  Port=2222\r\n\
  IdentityFile \"C:\\Users\\ops\\.ssh\\id_ed25519\"\r\n\
  UserKnownHostsFile ~/.ssh/known_hosts\r\n\
  StrictHostKeyChecking yes\r\n\
  IdentitiesOnly yes\r\n\
  BatchMode yes\r\n\
  ServerAliveInterval 15\r\n\
  ServerAliveCountMax 4\r\n\
\r\n\
Host *\r\n\
  User root\r\n\
  Port 22\r\n\
  StrictHostKeyChecking no\r\n";

        let cfg = SshConfig::parse(cfg_text);
        let home = Path::new("/home/tester");
        let resolved = cfg.resolve("prod-db", Some(home)).unwrap();
        assert_eq!(resolved.hostname.as_deref(), Some("192.168.10.225"));
        assert_eq!(resolved.user.as_deref(), Some("ubuntu"));
        assert_eq!(resolved.port, Some(2222));
        assert_eq!(
            resolved.primary_identity_file().as_deref(),
            Some(Path::new("C:\\Users\\ops\\.ssh\\id_ed25519"))
        );
        assert_eq!(
            resolved.primary_known_hosts_file().as_deref(),
            Some(home.join(".ssh/known_hosts").as_path())
        );
        assert_eq!(resolved.strict_host_key, Some(StrictHostKeySetting::Strict));
        assert_eq!(
            resolved.server_alive_interval,
            Some(Some(Duration::from_secs(15)))
        );
        assert_eq!(resolved.server_alive_count_max, Some(4));
    }

    #[test]
    fn negated_pattern_excludes_host_and_parses_proxyjump_chain() {
        let cfg_text = r#"
Host bastion-only
  ProxyJump ops@hop1:2222,hop2
  ConnectTimeout 7

Host *.internal !db.internal
  HostName %h
  User deploy

Host *
  User fallback
"#;
        let cfg = SshConfig::parse(cfg_text);

        let web = cfg.resolve("web.internal", None).unwrap();
        assert_eq!(web.user.as_deref(), Some("deploy"));
        assert!(web.proxy_jump.is_empty());

        let db = cfg.resolve("db.internal", None).unwrap();
        assert_eq!(db.user.as_deref(), Some("fallback"));

        let hop = cfg.resolve("bastion-only", None).unwrap();
        assert_eq!(hop.connect_timeout, Some(Duration::from_secs(7)));
        assert_eq!(
            hop.proxy_jump,
            vec![
                JumpHop {
                    user: Some("ops".into()),
                    host: "hop1".into(),
                    port: Some(2222),
                },
                JumpHop {
                    user: None,
                    host: "hop2".into(),
                    port: None,
                },
            ]
        );
    }

    #[test]
    fn include_resolves_glob_and_stops_cycles() {
        let d = tempfile::tempdir().unwrap();
        let conf_d = d.path().join("conf.d");
        std::fs::create_dir_all(&conf_d).unwrap();
        let root_cfg = d.path().join("config");
        std::fs::write(&root_cfg, "Include conf.d/*.conf\nHost *\n  Port 2200\n").unwrap();
        std::fs::write(
            conf_d.join("10-app.conf"),
            "Include ../config\nHost app\n  HostName 10.1.2.3\n  User alice\n",
        )
        .unwrap();

        let cfg = SshConfig::from_file(&root_cfg).unwrap();
        let r = cfg.resolve("app", None).unwrap();
        assert_eq!(r.hostname.as_deref(), Some("10.1.2.3"));
        assert_eq!(r.user.as_deref(), Some("alice"));
        assert_eq!(r.port, Some(2200));
    }

    #[test]
    fn refuses_proxycommand_match_and_inline_include_loudly() {
        for (snippet, expected) in [
            ("Host a\n  ProxyCommand ssh -W %h:%p jump\n", "ProxyCommand"),
            ("Match host a\n  User ubuntu\n", "Match"),
            ("Include conf.d/*.conf\n", "from_file"),
            ("Host a\n  StrictHostKeyChecking ask\n", "ask"),
        ] {
            let cfg = SshConfig::parse(snippet);
            let err = cfg.resolve("a", None).unwrap_err().to_string();
            assert!(err.contains(expected), "expected `{expected}` in: {err}");
        }
    }

    #[test]
    fn token_expansion_works_for_identity_and_known_hosts() {
        let cfg = SshConfig::parse(
            "Host app\n  HostName 10.0.0.8\n  User svc\n  IdentityFile %d/.ssh/%r_%n\n",
        );
        let home = Path::new("/home/op");
        let r = cfg.resolve("app", Some(home)).unwrap();
        assert_eq!(
            r.primary_identity_file().as_deref(),
            Some(Path::new("/home/op/.ssh/svc_app"))
        );
    }
}
