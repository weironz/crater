//! Minimal, strict OpenSSH client config (`--ssh-config <FILE>`) resolver.
//!
//! Designed for compatibility with direct-connect `DEPLOY_SSH_CONFIG` files in
//! CI/automation while preserving crater's "fail loudly instead of silently
//! degrading" rule:
//! - Supports `Host` pattern blocks (glob `*`/`?` and `!` negation, first-match-wins),
//!   `HostName`, `User`, `Port`, `IdentityFile`, `UserKnownHostsFile`,
//!   `StrictHostKeyChecking`, `ServerAliveInterval`, `ServerAliveCountMax`,
//!   `PasswordAuthentication`, `PubkeyAuthentication`, and benign non-interactive
//!   directives (`IdentitiesOnly`, `BatchMode`, `ConnectTimeout`, etc.).
//! - Strips UTF-8 BOM (`\u{feff}`) automatically for Windows compatibility.
//! - Refuses unsupported transport/control directives (`ProxyJump`, `ProxyCommand`,
//!   `Match`, `Include`, forwarding, certificates, control sockets, unknown keys)
//!   with explicit boundary errors instead of silently bypassing them.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::spec::strip_utf8_bom;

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
    lines: Vec<String>,
}

impl SshConfig {
    pub fn from_file(path: &Path) -> crate::Result<Self> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("读 ssh_config {} 失败: {e}", path.display()))?;
        Ok(Self::from_str_with_source(
            &text,
            path.display().to_string(),
        ))
    }

    pub fn parse(text: &str) -> Self {
        Self::from_str_with_source(text, "<ssh_config>".to_string())
    }

    fn from_str_with_source(text: &str, source: String) -> Self {
        let clean = strip_utf8_bom(text);
        let lines = clean.lines().map(str::to_string).collect();
        Self { source, lines }
    }

    /// Resolve OpenSSH config options for `target_host` using OpenSSH
    /// first-match-wins semantics.
    pub fn resolve(
        &self,
        target_host: &str,
        home_dir: Option<&Path>,
    ) -> crate::Result<ResolvedSshConfig> {
        let mut out = ResolvedSshConfig::default();
        let mut active = true; // Global entries before the first `Host` apply to all hosts.
        let mut global_kh: Vec<PathBuf> = Vec::new();
        let mut raw_identity_files: Vec<String> = Vec::new();
        let mut raw_user_kh: Vec<String> = Vec::new();
        let mut raw_global_kh: Vec<String> = Vec::new();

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

            if key == "match" || key == "include" {
                anyhow::bail!(
                    "{} 第 {line_no} 行使用了暂不支持的 `{key_raw}` 指令\
                     （crater 当前仅支持显式 `Host` 块直连配置，暂不支持 `Match` / `Include`）",
                    self.source
                );
            }

            if key == "host" {
                let patterns = tokenize_args(rest).map_err(|e| {
                    anyhow::anyhow!("{} 第 {line_no} 行解析 `Host` 失败: {e}", self.source)
                })?;
                if patterns.is_empty() {
                    anyhow::bail!("{} 第 {line_no} 行 `Host` 缺少匹配模式", self.source);
                }
                active = host_patterns_match(target_host, &patterns);
                continue;
            }

            if !active {
                continue;
            }

            if is_hard_unsupported_directive(&key) {
                anyhow::bail!(
                    "{} 第 {line_no} 行在匹配主机 `{target_host}` 的配置中包含暂不支持的指令 `{key_raw}`：\
                     crater 基于 russh 直连 TCP，暂不支持跳板机（ProxyJump/ProxyCommand）、端口转发、\
                     证书认证或 ControlMaster 会话复用；请先建立隧道或改用直连参数 \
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
        "proxyjump"
            | "proxycommand"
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
            | "connecttimeout"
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
    fn negated_pattern_excludes_host_and_ignores_unrelated_proxyjump() {
        let cfg_text = r#"
Host bastion-only
  ProxyJump hop1

Host *.internal !db.internal
  HostName %h
  User deploy

Host *
  User fallback
"#;
        let cfg = SshConfig::parse(cfg_text);

        let web = cfg.resolve("web.internal", None).unwrap();
        assert_eq!(web.user.as_deref(), Some("deploy"));

        let db = cfg.resolve("db.internal", None).unwrap();
        assert_eq!(db.user.as_deref(), Some("fallback"));

        let err = cfg.resolve("bastion-only", None).unwrap_err().to_string();
        assert!(err.contains("ProxyJump"), "{err}");
        assert!(err.contains("第 3 行"), "{err}");
    }

    #[test]
    fn refuses_proxycommand_match_and_include_loudly() {
        for (snippet, expected) in [
            ("Host a\n  ProxyCommand ssh -W %h:%p jump\n", "ProxyCommand"),
            ("Match host a\n  User ubuntu\n", "Match"),
            ("Include conf.d/*.conf\n", "Include"),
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
