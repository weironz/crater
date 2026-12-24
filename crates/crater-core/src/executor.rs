//! Command executors. Control-plane → target execution over local shell or
//! agentless SSH/SFTP (`russh` 0.65 + `russh-sftp` 4.0).
//!
//! Capabilities:
//! - [`LocalExecutor`]: runs on the local machine.
//! - [`SshExecutor`]: pure-Rust SSH/SFTP executor supporting:
//!   - Streaming SFTP upload ([`Executor::put_file`]) & download ([`Executor::fetch_file`])
//!     with bounded memory and atomic temp-file rename (plus streaming SSH exec fallback);
//!   - Configurable [`HostKeyPolicy`]: TOFU (`AcceptNew`, D-094), strict pre-verified
//!     `known_hosts` (`Strict`, refuses unknown hosts), or explicit opt-out;
//!   - Safe non-interactive `sudo` privilege escalation ([`BecomeConfig`]) with
//!     prompt-driven stdin password delivery and secret redaction;
//!   - SSH transport keepalive + detached remote async execution with polling and
//!     automatic SSH reconnection ([`Executor::run_async`]).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;

static UNIQUE_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique_token() -> String {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = UNIQUE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{}-{ts}-{seq}", std::process::id())
}

/// POSIX single-quote escaping for remote shell paths and arguments.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Defense-in-depth redaction: strip any accidental occurrence of `secret` from text.
pub fn redact_secret(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        return text.to_string();
    }
    text.replace(secret, "<redacted>")
}

#[derive(Debug, Clone)]
pub struct CmdOutput {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl CmdOutput {
    pub fn ok(&self) -> bool {
        self.code == 0
    }
}

/// Which standard stream produced a streamed line in [`Executor::run_streaming`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

/// Remove all occurrences of `marker` bytes from `buf`, returning how many
/// occurrences were found.
fn strip_prompt_marker(buf: &mut Vec<u8>, marker: &[u8]) -> usize {
    if marker.is_empty() || buf.len() < marker.len() {
        return 0;
    }
    let mut count = 0usize;
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0usize;
    while i < buf.len() {
        if i + marker.len() <= buf.len() && &buf[i..i + marker.len()] == marker {
            count += 1;
            i += marker.len();
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    if count > 0 {
        *buf = out;
    }
    count
}

type LineCallback<'cb> = &'cb mut (dyn for<'a> FnMut(OutputStream, &'a str) + Send);

fn emit_complete_lines(stream: OutputStream, text: &str, on_line: LineCallback<'_>) {
    for line in text.lines() {
        on_line(stream, line);
    }
}

/// Byte-buffered line accumulator preserving multi-byte UTF-8 boundaries,
/// stripping optional `become` prompt markers before line dispatch, and
/// redacting secrets from streamed lines and final output.
struct StreamAccumulator {
    stream: OutputStream,
    pending: Vec<u8>,
    full: Vec<u8>,
}

impl StreamAccumulator {
    fn new(stream: OutputStream) -> Self {
        Self {
            stream,
            pending: Vec::new(),
            full: Vec::new(),
        }
    }

    fn emit_line(
        &self,
        raw_line: &[u8],
        secret: Option<&str>,
        on_line: &mut Option<LineCallback<'_>>,
    ) {
        if let Some(cb) = on_line.as_mut() {
            let trimmed = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
            let decoded = String::from_utf8_lossy(trimmed);
            match secret {
                Some(pw) if !pw.is_empty() => {
                    let redacted = redact_secret(&decoded, pw);
                    cb(self.stream, &redacted);
                }
                _ => cb(self.stream, &decoded),
            }
        }
    }

    fn push(
        &mut self,
        chunk: &[u8],
        marker: Option<&[u8]>,
        secret: Option<&str>,
        on_line: &mut Option<LineCallback<'_>>,
    ) -> usize {
        self.pending.extend_from_slice(chunk);
        let hits = match marker {
            Some(m) => strip_prompt_marker(&mut self.pending, m),
            None => 0,
        };
        while let Some(nl) = self.pending.iter().position(|&b| b == b'\n') {
            self.emit_line(&self.pending[..nl], secret, on_line);
            self.full.extend_from_slice(&self.pending[..=nl]);
            self.pending.drain(..=nl);
        }
        hits
    }

    fn finish(mut self, secret: Option<&str>, on_line: &mut Option<LineCallback<'_>>) -> String {
        if !self.pending.is_empty() {
            self.emit_line(&self.pending, secret, on_line);
            self.full.extend_from_slice(&self.pending);
        }
        let out = String::from_utf8_lossy(&self.full).into_owned();
        match secret {
            Some(pw) => redact_secret(&out, pw),
            None => out,
        }
    }
}

#[async_trait]
pub trait Executor: Send + Sync {
    /// Run a shell command on the target, capturing output and exit code.
    async fn run(&self, cmd: &str) -> crate::Result<CmdOutput>;

    /// Execute a command on the target while streaming stdout/stderr lines
    /// to `on_line` (trailing `\n` / `\r\n` stripped; any partial tail is
    /// flushed on EOF). Returns the aggregated [`CmdOutput`].
    ///
    /// Default implementation falls back to [`Executor::run`] and replays
    /// captured stdout then stderr lines after completion.
    async fn run_streaming(
        &self,
        cmd: &str,
        on_line: &mut (dyn for<'a> FnMut(OutputStream, &'a str) + Send),
    ) -> crate::Result<CmdOutput> {
        let out = self.run(cmd).await?;
        emit_complete_lines(OutputStream::Stdout, &out.stdout, on_line);
        emit_complete_lines(OutputStream::Stderr, &out.stderr, on_line);
        Ok(out)
    }

    /// Run a long-running command asynchronously on the target with detached
    /// execution and periodic polling (`timeout_secs` = max wall time,
    /// `poll_secs` = polling interval).
    ///
    /// Default impl delegates to [`Executor::run`] (for mocks/simple executors).
    async fn run_async(
        &self,
        cmd: &str,
        _timeout_secs: u64,
        _poll_secs: u64,
    ) -> crate::Result<CmdOutput> {
        self.run(cmd).await
    }

    /// Trigger a target reboot and wait until a fresh connection observes a new `boot_id`.
    async fn reboot_and_wait(&self, _timeout_secs: u64, _cmd: Option<&str>) -> crate::Result<()> {
        anyhow::bail!("此执行器不支持远端重启等待(reboot_and_wait)")
    }

    /// Transactional `commit confirmed` execution: arm auto-rollback timer, apply, verify
    /// fresh reachability, then cancel rollback.
    async fn commit_confirmed(
        &self,
        _apply_cmd: &str,
        _rollback_cmd: &str,
        _confirm_secs: u64,
        _verify_secs: u64,
        _verify_cmd: Option<&str>,
    ) -> crate::Result<()> {
        anyhow::bail!("此执行器不支持 commit_confirmed 断连自动回滚")
    }

    /// Write bytes to a file on the target. Default impl streams the content
    /// base64-encoded through `run`, so it works for mocks and minimal targets
    /// without an extra file-transfer channel.
    async fn write_file(&self, path: &str, content: &[u8]) -> crate::Result<()> {
        // **分块**,而不是把整份 base64 拼成一条命令。
        // 块大小 2 MiB 原始数据 ≈ 2.7 MiB 命令,避免单请求过大导致传输层退化。
        const CHUNK: usize = 2 * 1024 * 1024;
        let q = sh_quote(path);

        // 先建目录并清空目标 —— 后续块一律追加,所以第一步必须是截断。
        let head = format!("mkdir -p \"$(dirname {q})\" && : > {q}");
        let out = self.run(&head).await?;
        if !out.ok() {
            anyhow::bail!(
                "write_file {path}:建目录/清空失败(code {}):{}",
                out.code,
                out.stderr.trim()
            );
        }

        // base64 字母表不含单引号,可直接放进单引号里。
        for (i, part) in content.chunks(CHUNK).enumerate() {
            let b64 = base64::engine::general_purpose::STANDARD.encode(part);
            let cmd = format!("printf %s '{b64}' | base64 -d >> {q}");
            let out = self.run(&cmd).await?;
            if !out.ok() {
                anyhow::bail!(
                    "write_file {path}:第 {} 块(共 {} 块)写入失败(code {}):{}",
                    i + 1,
                    content.len().div_ceil(CHUNK),
                    out.code,
                    out.stderr.trim()
                );
            }
        }
        Ok(())
    }

    /// Stream a local file on the control machine to `remote` on the target
    /// with bounded memory.
    async fn put_file(&self, local: &Path, remote: &str) -> crate::Result<()> {
        let bytes = tokio::fs::read(local)
            .await
            .map_err(|e| anyhow::anyhow!("read local {}: {e}", local.display()))?;
        self.write_file(remote, &bytes).await
    }

    /// Stream a remote file on the target back to `local` on the control
    /// machine with bounded memory and atomic replacement.
    async fn fetch_file(&self, remote: &str, local: &Path) -> crate::Result<()> {
        let bytes = self.read_file(remote).await?;
        if let Some(parent) = local.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = local_temp_sibling(local);
        tokio::fs::write(&tmp, &bytes).await?;
        if let Err(e) = tokio::fs::rename(&tmp, local).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(anyhow::anyhow!(
                "fetch_file rename {} -> {}: {e}",
                tmp.display(),
                local.display()
            ));
        }
        Ok(())
    }

    /// Read a remote file into memory (intended for small structured files such
    /// as completion proof JSON; use [`Executor::fetch_file`] for large blobs).
    async fn read_file(&self, remote: &str) -> crate::Result<Vec<u8>> {
        let q = sh_quote(remote);
        let out = self.run(&format!("base64 {q} | tr -d '\\r\\n'")).await?;
        if !out.ok() {
            anyhow::bail!(
                "read_file {remote} failed (code {}): {}",
                out.code,
                out.stderr.trim()
            );
        }
        base64::engine::general_purpose::STANDARD
            .decode(out.stdout.trim())
            .map_err(|e| anyhow::anyhow!("read_file {remote} base64 decode failed: {e}"))
    }

    /// Human-readable label for logging (e.g. `root@host:22` or `local`).
    fn label(&self) -> &str {
        "local"
    }
}

fn local_temp_sibling(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_string());
    let tmp_name = format!(".{name}.crater-tmp.{}", unique_token());
    match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

/// Executes on the local machine.
pub struct LocalExecutor;

#[async_trait]
impl Executor for LocalExecutor {
    async fn run(&self, cmd: &str) -> crate::Result<CmdOutput> {
        use tokio::process::Command;
        let out = if cfg!(windows) {
            Command::new("powershell")
                .args(["-NoProfile", "-Command", cmd])
                .output()
                .await?
        } else {
            Command::new("sh").args(["-c", cmd]).output().await?
        };
        Ok(CmdOutput {
            code: out.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    async fn run_streaming(
        &self,
        cmd: &str,
        on_line: &mut (dyn for<'a> FnMut(OutputStream, &'a str) + Send),
    ) -> crate::Result<CmdOutput> {
        use std::process::Stdio;
        use tokio::io::AsyncReadExt;
        use tokio::process::Command;

        let mut command = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-Command", cmd]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", cmd]);
            c
        };
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        let mut out_acc = StreamAccumulator::new(OutputStream::Stdout);
        let mut err_acc = StreamAccumulator::new(OutputStream::Stderr);
        let mut out_buf = [0u8; 8192];
        let mut err_buf = [0u8; 8192];
        let mut out_done = stdout.is_none();
        let mut err_done = stderr.is_none();
        let mut cb = Some(on_line);

        while !out_done || !err_done {
            tokio::select! {
                res = async {
                    match stdout.as_mut() {
                        Some(s) => s.read(&mut out_buf).await,
                        None => std::future::pending().await,
                    }
                }, if !out_done => {
                    let n = res?;
                    if n == 0 {
                        out_done = true;
                    } else {
                        out_acc.push(&out_buf[..n], None, None, &mut cb);
                    }
                }
                res = async {
                    match stderr.as_mut() {
                        Some(s) => s.read(&mut err_buf).await,
                        None => std::future::pending().await,
                    }
                }, if !err_done => {
                    let n = res?;
                    if n == 0 {
                        err_done = true;
                    } else {
                        err_acc.push(&err_buf[..n], None, None, &mut cb);
                    }
                }
            }
        }

        let status = child.wait().await?;
        let out_str = out_acc.finish(None, &mut cb);
        let err_str = err_acc.finish(None, &mut cb);
        Ok(CmdOutput {
            code: status.code().unwrap_or(-1),
            stdout: out_str,
            stderr: err_str,
        })
    }

    async fn run_async(
        &self,
        cmd: &str,
        timeout_secs: u64,
        _poll_secs: u64,
    ) -> crate::Result<CmdOutput> {
        if timeout_secs == 0 {
            return self.run(cmd).await;
        }
        tokio::time::timeout(Duration::from_secs(timeout_secs), self.run(cmd))
            .await
            .map_err(|_| anyhow::anyhow!("本地异步任务超时({timeout_secs}s)"))?
    }

    /// Write directly to the local filesystem — bypassing the trait's
    /// shell-base64 default, which would blow `MAX_ARG_STRLEN` on large blobs.
    async fn write_file(&self, path: &str, content: &[u8]) -> crate::Result<()> {
        if let Some(parent) = Path::new(path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::write(path, content)
            .await
            .map_err(|e| anyhow::anyhow!("write_file {path} failed: {e}"))?;
        Ok(())
    }

    async fn put_file(&self, local: &Path, remote: &str) -> crate::Result<()> {
        let dest = Path::new(remote);
        if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        tokio::fs::copy(local, dest)
            .await
            .map_err(|e| anyhow::anyhow!("put_file {} -> {remote}: {e}", local.display()))?;
        Ok(())
    }

    async fn fetch_file(&self, remote: &str, local: &Path) -> crate::Result<()> {
        if let Some(parent) = local.parent().filter(|p| !p.as_os_str().is_empty()) {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = local_temp_sibling(local);
        tokio::fs::copy(remote, &tmp)
            .await
            .map_err(|e| anyhow::anyhow!("fetch_file {remote} -> {}: {e}", local.display()))?;
        if let Err(e) = tokio::fs::rename(&tmp, local).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(anyhow::anyhow!(
                "fetch_file rename {} -> {}: {e}",
                tmp.display(),
                local.display()
            ));
        }
        Ok(())
    }

    async fn read_file(&self, remote: &str) -> crate::Result<Vec<u8>> {
        tokio::fs::read(remote)
            .await
            .map_err(|e| anyhow::anyhow!("read_file {remote} failed: {e}"))
    }
}

// ---------------------------------------------------------------------------
// SSH host-key verification policy & SSH executor (`ssh` feature)
// ---------------------------------------------------------------------------

#[cfg(feature = "ssh")]
mod ssh {
    use std::fmt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use async_trait::async_trait;
    use russh::client;
    use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
    use russh::ChannelMsg;
    use russh_sftp::client::SftpSession;
    use russh_sftp::protocol::{FileAttributes, OpenFlags};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::RwLock;

    use super::{
        local_temp_sibling, redact_secret, sh_quote, strip_prompt_marker, unique_token, CmdOutput,
        Executor, LineCallback, OutputStream, StreamAccumulator,
    };

    /// Bounded buffer size for streaming SFTP / SSH file transfers (256 KiB).
    const STREAM_CHUNK: usize = 256 * 1024;
    /// Default SSH keepalive interval (seconds) to prevent NAT/firewall idle drops.
    const DEFAULT_KEEPALIVE_SECS: u64 = 30;
    /// Default maximum missed keepalive replies before closing the SSH session.
    const DEFAULT_KEEPALIVE_MAX: usize = 6;
    /// Default SFTP per-request timeout (seconds) for large/slow WAN transfers.
    const SFTP_REQUEST_TIMEOUT_SECS: u64 = 60;

    /// Custom host-key verifier callback: `(host, port, sha256_fingerprint) -> Result<()>`.
    ///
    /// `sha256_fingerprint` uses standard OpenSSH SHA-256 display format
    /// (`"SHA256:<base64>"`). Returning `Ok(())` accepts the host key; returning
    /// `Err(_)` rejects the handshake and surfaces the error message.
    pub type HostKeyVerifier = Arc<dyn Fn(&str, u16, &str) -> crate::Result<()> + Send + Sync>;

    /// SSH server host-key verification policy.
    #[derive(Clone)]
    pub enum HostKeyPolicy {
        /// Default (D-094): TOFU (`accept-new`), pinning first-seen host keys in `path`.
        AcceptNew { path: PathBuf },
        /// Strict verification: `path` MUST exist and already contain a matching
        /// key for `(host, port)`. Unknown hosts and changed keys are both refused,
        /// and `path` is never modified.
        Strict { path: PathBuf },
        /// Explicitly disabled (`CRATER_HOST_KEY_CHECKING=0|false|no|off`), intended
        /// only for ephemeral test VMs. Cannot override an explicit `strict = true`.
        InsecureDisable,
        /// Embedded-host callback for database/programmatic fingerprint pinning
        /// without writing a temporary `known_hosts` file.
        Custom(HostKeyVerifier),
    }

    impl fmt::Debug for HostKeyPolicy {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::AcceptNew { path } => {
                    f.debug_struct("AcceptNew").field("path", path).finish()
                }
                Self::Strict { path } => f.debug_struct("Strict").field("path", path).finish(),
                Self::InsecureDisable => f.write_str("InsecureDisable"),
                Self::Custom(_) => f.write_str("Custom(<verifier>)"),
            }
        }
    }

    impl PartialEq for HostKeyPolicy {
        fn eq(&self, other: &Self) -> bool {
            match (self, other) {
                (Self::AcceptNew { path: a }, Self::AcceptNew { path: b }) => a == b,
                (Self::Strict { path: a }, Self::Strict { path: b }) => a == b,
                (Self::InsecureDisable, Self::InsecureDisable) => true,
                (Self::Custom(a), Self::Custom(b)) => {
                    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
                }
                _ => false,
            }
        }
    }

    impl Eq for HostKeyPolicy {}

    impl HostKeyPolicy {
        /// Default policy from environment variables (`CRATER_KNOWN_HOSTS`,
        /// `CRATER_HOST_KEY_CHECKING`).
        pub fn from_env() -> crate::Result<Self> {
            Self::from_env_and_opts(None, false)
        }

        /// Resolve host-key policy from explicit options + environment variables.
        ///
        /// Security boundary: when `strict` is `true`, a weakened
        /// `CRATER_HOST_KEY_CHECKING=0` environment variable is IGNORED (cannot
        /// downgrade explicit strict verification).
        pub fn from_env_and_opts(
            known_hosts: Option<PathBuf>,
            strict: bool,
        ) -> crate::Result<Self> {
            let path = known_hosts
                .or_else(|| {
                    std::env::var_os("CRATER_KNOWN_HOSTS")
                        .filter(|v| !v.is_empty())
                        .map(PathBuf::from)
                })
                .unwrap_or_else(|| crate::crater_home().join("known_hosts"));

            if strict {
                return Ok(HostKeyPolicy::Strict { path });
            }

            if let Ok(raw) = std::env::var("CRATER_HOST_KEY_CHECKING") {
                let v = raw.trim().to_ascii_lowercase();
                if !v.is_empty() {
                    return match v.as_str() {
                        "0" | "false" | "no" | "off" => Ok(HostKeyPolicy::InsecureDisable),
                        "strict" | "yes" | "true" | "1" => Ok(HostKeyPolicy::Strict { path }),
                        "accept-new" | "tofu" => Ok(HostKeyPolicy::AcceptNew { path }),
                        other => anyhow::bail!(
                            "未知 CRATER_HOST_KEY_CHECKING 值 `{other}`\
                         (支持: strict / accept-new / 0)"
                        ),
                    };
                }
            }

            Ok(HostKeyPolicy::AcceptNew { path })
        }

        /// Pre-flight check before dialing SSH so missing strict `known_hosts`
        /// fails with an actionable error instead of a generic handshake refusal.
        pub fn validate_before_connect(&self) -> crate::Result<()> {
            if let HostKeyPolicy::Strict { path } = self {
                if !path.is_file() {
                    anyhow::bail!(
                    "严格 host key 校验已启用,但 known_hosts 文件不存在:{}\n\
                     请先预验证主机公钥并写入该文件,或通过 --known-hosts / CRATER_KNOWN_HOSTS 指定正确路径。",
                    path.display()
                );
                }
            }
            Ok(())
        }

        /// Construct a [`HostKeyPolicy::Custom`] from any `Send + Sync` verifier closure.
        pub fn custom<F>(verifier: F) -> Self
        where
            F: Fn(&str, u16, &str) -> crate::Result<()> + Send + Sync + 'static,
        {
            Self::Custom(Arc::new(verifier))
        }
    }

    impl Default for HostKeyPolicy {
        fn default() -> Self {
            Self::from_env().unwrap_or_else(|_| HostKeyPolicy::AcceptNew {
                path: crate::crater_home().join("known_hosts"),
            })
        }
    }

    fn check_host_key(
        host: &str,
        port: u16,
        key: &PublicKey,
        policy: &HostKeyPolicy,
    ) -> crate::Result<bool> {
        match policy {
            HostKeyPolicy::InsecureDisable => Ok(true),
            HostKeyPolicy::AcceptNew { path } => {
                Ok(verify_host_key_at(host, port, key, path, false))
            }
            HostKeyPolicy::Strict { path } => Ok(verify_host_key_at(host, port, key, path, true)),
            HostKeyPolicy::Custom(verifier) => {
                let fp = key.fingerprint(HashAlg::Sha256).to_string();
                match verifier(host, port, &fp) {
                    Ok(()) => Ok(true),
                    Err(e) => {
                        tracing::error!(
                            "ssh: 自定义 host key 校验拒绝 {host}:{port}(指纹 {fp}): {e}"
                        );
                        Err(e)
                    }
                }
            }
        }
    }

    /// Evaluate a server public key against a [`HostKeyPolicy`].
    pub fn verify_host_key_with_policy(
        host: &str,
        port: u16,
        key: &PublicKey,
        policy: &HostKeyPolicy,
    ) -> bool {
        check_host_key(host, port, key, policy).unwrap_or(false)
    }

    /// Check `known_hosts` at `path`, stripping any leading UTF-8 BOM (`\xEF\xBB\xBF`
    /// often written by Windows PowerShell 5.1) into a transient file without
    /// mutating the original `known_hosts` on disk.
    fn check_known_hosts_path_bom_safe(
        host: &str,
        port: u16,
        key: &PublicKey,
        path: &Path,
    ) -> Result<bool, russh::keys::Error> {
        if let Ok(bytes) = std::fs::read(path) {
            let mut rest = bytes.as_slice();
            while let Some(after) = rest.strip_prefix(b"\xEF\xBB\xBF") {
                rest = after;
            }
            if rest.len() != bytes.len() {
                struct TempCleanup(PathBuf);
                impl Drop for TempCleanup {
                    fn drop(&mut self) {
                        let _ = std::fs::remove_file(&self.0);
                    }
                }
                let tmp = std::env::temp_dir().join(format!(".crater-kh-{}.tmp", unique_token()));
                std::fs::write(&tmp, rest)?;
                let _guard = TempCleanup(tmp.clone());
                return russh::keys::check_known_hosts_path(host, port, key, &tmp);
            }
        }
        russh::keys::check_known_hosts_path(host, port, key, path)
    }

    /// Testable core of host-key checking against an explicit `known_hosts` file.
    fn verify_host_key_at(
        host: &str,
        port: u16,
        key: &PublicKey,
        path: &Path,
        strict: bool,
    ) -> bool {
        use russh::keys::Error as KeyError;

        if strict && !path.is_file() {
            tracing::error!(
                "ssh: 严格校验模式下 known_hosts 文件 {} 不存在,拒绝连接 {host}:{port}",
                path.display()
            );
            return false;
        }

        match check_known_hosts_path_bom_safe(host, port, key, path) {
            Ok(true) => true,
            Ok(false) if strict => {
                tracing::error!(
                    "ssh: 严格校验模式拒绝未知主机 {host}:{port}(指纹 {},未在 {} 中预验证)",
                    key.fingerprint(HashAlg::Sha256),
                    path.display()
                );
                false
            }
            // Unknown host (or no file yet) in AcceptNew mode → TOFU: pin it and proceed.
            Ok(false) => {
                match russh::keys::known_hosts::learn_known_hosts_path(host, port, key, path) {
                    Ok(()) => {
                        tracing::info!(
                            "ssh: 首次连接 {host}:{port},已钉其 host key({},记录于 {})",
                            key.fingerprint(HashAlg::Sha256),
                            path.display()
                        );
                        true
                    }
                    Err(e) => {
                        tracing::warn!(
                            "ssh: 无法记录 {host}:{port} 的 host key 到 {}:{e}(本次仍继续)",
                            path.display()
                        );
                        true
                    }
                }
            }
            Err(KeyError::KeyChanged { line }) => {
                tracing::error!(
                    "ssh: {host}:{port} 的 HOST KEY 已变化!现指纹 {},与 {} 第 {line} 行不符 \
                 —— 可能是中间人攻击,也可能主机重装过。确认无误后更新该行再重连。",
                    key.fingerprint(HashAlg::Sha256),
                    path.display()
                );
                false
            }
            Err(e) => {
                tracing::error!("ssh: 读 known_hosts {} 失败:{e}(拒绝连接)", path.display());
                false
            }
        }
    }

    // ---------------------------------------------------------------------------
    // Privilege escalation (`become` / sudo) & SSH options
    // ---------------------------------------------------------------------------

    /// Non-interactive `sudo` privilege escalation configuration.
    #[derive(Clone)]
    pub struct BecomeConfig {
        /// Target user to escalate to (defaults to `"root"`).
        pub user: String,
        /// Optional `sudo` password (supplied over stdin ONLY when sudo prompts;
        /// never placed on command line, never logged).
        pub password: Option<String>,
    }

    impl BecomeConfig {
        pub fn root(password: Option<String>) -> Self {
            Self {
                user: "root".to_string(),
                password,
            }
        }
    }

    impl fmt::Debug for BecomeConfig {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("BecomeConfig")
                .field("user", &self.user)
                .field("password", &self.password.as_ref().map(|_| "<redacted>"))
                .finish()
        }
    }

    /// SSH authentication method: password, private-key file (with optional
    /// passphrase), or OS SSH agent (`SSH_AUTH_SOCK` on Unix; OpenSSH named pipe
    /// / Pageant on Windows).
    #[derive(Clone)]
    pub enum SshAuth {
        Password(String),
        Key {
            path: PathBuf,
            passphrase: Option<String>,
        },
        Agent,
    }

    impl fmt::Debug for SshAuth {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                SshAuth::Password(_) => f.write_str("SshAuth::Password(<redacted>)"),
                SshAuth::Key { path, passphrase } => f
                    .debug_struct("SshAuth::Key")
                    .field("path", path)
                    .field("passphrase", &passphrase.as_ref().map(|_| "<redacted>"))
                    .finish(),
                SshAuth::Agent => f.write_str("SshAuth::Agent"),
            }
        }
    }

    /// A single jump/bastion hop for native pure-Rust `ProxyJump` tunneling.
    #[derive(Debug, Clone)]
    pub struct SshJump {
        pub host: String,
        pub port: u16,
        pub user: String,
        pub auth: SshAuth,
        pub host_key: HostKeyPolicy,
    }

    /// Exponential backoff retry policy for transient SSH connection failures.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct RetryPolicy {
        pub max_retries: usize,
        pub initial_delay: Duration,
        pub max_delay: Duration,
    }

    impl Default for RetryPolicy {
        fn default() -> Self {
            Self {
                max_retries: 0,
                initial_delay: Duration::from_millis(500),
                max_delay: Duration::from_secs(10),
            }
        }
    }

    impl RetryPolicy {
        pub fn exponential(
            max_retries: usize,
            initial_delay: Duration,
            max_delay: Duration,
        ) -> Self {
            Self {
                max_retries,
                initial_delay,
                max_delay,
            }
        }

        pub fn delay_for(&self, attempt: usize) -> Duration {
            let factor = 1u32.checked_shl(attempt.min(16) as u32).unwrap_or(u32::MAX);
            self.initial_delay
                .saturating_mul(factor)
                .min(self.max_delay)
        }
    }

    /// Connection & execution options for [`SshExecutor`].
    #[derive(Debug, Clone)]
    pub struct SshOptions {
        pub host_key: HostKeyPolicy,
        pub become_cfg: Option<BecomeConfig>,
        /// Periodic SSH keepalive interval. `None` disables keepalive.
        pub keepalive_interval: Option<Duration>,
        /// Max unacknowledged keepalive probes before disconnecting.
        pub keepalive_max: usize,
        /// Optional ordered `ProxyJump` chain (`hop1`, `hop2`, ... -> target).
        pub proxy_jump: Vec<SshJump>,
        /// Optional TCP + SSH handshake timeout per connection attempt.
        pub connect_timeout: Option<Duration>,
        /// Optional wall-clock timeout per remote command execution.
        pub command_timeout: Option<Duration>,
        /// Optional retry policy for transient connection errors.
        pub connect_retries: RetryPolicy,
    }

    impl Default for SshOptions {
        fn default() -> Self {
            let keepalive_secs = std::env::var("CRATER_SSH_KEEPALIVE_SECS")
                .ok()
                .and_then(|v| v.trim().parse::<u64>().ok())
                .unwrap_or(DEFAULT_KEEPALIVE_SECS);
            let keepalive_interval = if keepalive_secs == 0 {
                None
            } else {
                Some(Duration::from_secs(keepalive_secs))
            };
            Self {
                host_key: HostKeyPolicy::default(),
                become_cfg: None,
                keepalive_interval,
                keepalive_max: DEFAULT_KEEPALIVE_MAX,
                proxy_jump: Vec::new(),
                connect_timeout: None,
                command_timeout: None,
                connect_retries: RetryPolicy::default(),
            }
        }
    }

    // ---------------------------------------------------------------------------
    // SSH executor (russh 0.65 + russh-sftp 4.0)
    // ---------------------------------------------------------------------------

    struct ClientHandler {
        host: String,
        port: u16,
        policy: HostKeyPolicy,
        rejection_reason: Arc<std::sync::Mutex<Option<String>>>,
    }

    impl client::Handler for ClientHandler {
        type Error = russh::Error;

        // russh 0.65: `check_server_key` receives `PublicKeyOrCertificate`.
        async fn check_server_key(
            &mut self,
            server_public_key: &PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            let PublicKeyOrCertificate::PublicKey { key, .. } = server_public_key else {
                return Ok(false);
            };
            match check_host_key(&self.host, self.port, key, &self.policy) {
                Ok(accepted) => Ok(accepted),
                Err(e) => {
                    *self.rejection_reason.lock().unwrap() = Some(e.to_string());
                    Ok(false)
                }
            }
        }
    }

    #[derive(Clone)]
    struct SshEndpoint {
        host: String,
        port: u16,
        user: String,
        auth: SshAuth,
        options: SshOptions,
    }

    struct SshSession {
        handle: client::Handle<ClientHandler>,
        /// Keeps upstream `ProxyJump` handles alive for the target stream lifetime.
        _jumps: Vec<client::Handle<ClientHandler>>,
    }

    /// Agentless executor: drives a remote target over SSH/SFTP.
    pub struct SshExecutor {
        session: RwLock<SshSession>,
        endpoint: SshEndpoint,
        label: String,
    }

    /// Build the wrapped remote command when `become` is enabled.
    /// Returns `(command_to_exec, optional_prompt_marker)`.
    fn wrap_become_command(cmd: &str, become_cfg: &BecomeConfig) -> (String, Option<String>) {
        let target_user = if become_cfg.user.trim().is_empty() {
            "root"
        } else {
            become_cfg.user.trim()
        };
        let uq = sh_quote(target_user);
        let cq = sh_quote(cmd);
        if become_cfg.password.is_some() {
            let prompt = format!("CRATER_SUDO_PROMPT_{}:", unique_token());
            let pq = sh_quote(&prompt);
            // `-S` reads password from stdin only when sudo requires authentication;
            // `-p` emits our unique marker on stderr so we deliver the password
            // strictly on demand (never leaking into child stdin if NOPASSWD).
            let wrapped = format!("sudo -S -p {pq} -u {uq} -- sh -c {cq}");
            (wrapped, Some(prompt))
        } else {
            let wrapped = format!("sudo -n -u {uq} -- sh -c {cq}");
            (wrapped, None)
        }
    }

    /// Build the elevated promote command that creates target parent directories,
    /// restores readable default permissions (`0644` for new files, preserving the
    /// existing mode when overwriting an existing file — since the `/tmp` staging
    /// file is uploaded `0600` to keep secrets private), converges file ownership
    /// to `--become-user` and its primary group *before* moving into place, and
    /// atomically replaces `dest`.
    fn build_become_promote_cmd(stage: &str, dest: &str) -> String {
        let q_stage = sh_quote(stage);
        let q_dest = sh_quote(dest);
        format!(
            "mkdir -p \"$(dirname {q_dest})\" && \
             if [ -e {q_dest} ]; then \
               m=$(stat -c '%a' {q_dest} 2>/dev/null || stat -f '%Lp' {q_dest} 2>/dev/null || echo 644); \
               chmod \"$m\" {q_stage}; \
             else \
               chmod 0644 {q_stage}; \
             fi && \
             chown \"$(id -u):$(id -g)\" {q_stage} && \
             mv -f {q_stage} {q_dest}"
        )
    }

    impl SshExecutor {
        /// Connect with a password using default options (kept for call-site stability).
        pub async fn connect(
            host: &str,
            port: u16,
            user: &str,
            password: &str,
        ) -> crate::Result<Self> {
            Self::connect_auth(host, port, user, &SshAuth::Password(password.to_string())).await
        }

        /// Connect with an explicit auth method and default options.
        pub async fn connect_auth(
            host: &str,
            port: u16,
            user: &str,
            auth: &SshAuth,
        ) -> crate::Result<Self> {
            Self::connect_with_options(host, port, user, auth, SshOptions::default()).await
        }

        /// Connect with explicit auth method and full [`SshOptions`] (strict
        /// `known_hosts`, `become`, keepalive).
        pub async fn connect_with_options(
            host: &str,
            port: u16,
            user: &str,
            auth: &SshAuth,
            options: SshOptions,
        ) -> crate::Result<Self> {
            options.host_key.validate_before_connect()?;
            let endpoint = SshEndpoint {
                host: host.to_string(),
                port,
                user: user.to_string(),
                auth: auth.clone(),
                options,
            };
            let session = Self::dial(&endpoint).await?;
            Ok(Self {
                session: RwLock::new(session),
                endpoint,
                label: format!("{user}@{host}:{port}"),
            })
        }

        async fn authenticate_handle(
            handle: &mut client::Handle<ClientHandler>,
            host: &str,
            user: &str,
            auth: &SshAuth,
        ) -> crate::Result<()> {
            let auth_res = match auth {
                SshAuth::Password(pw) => {
                    handle.authenticate_password(user, pw).await.map_err(|e| {
                        anyhow::anyhow!(
                            "ssh auth error for {user}@{host}: {}",
                            redact_secret(&e.to_string(), pw)
                        )
                    })?
                }
                SshAuth::Key { path, passphrase } => {
                    let key = russh::keys::load_secret_key(path, passphrase.as_deref())
                        .map_err(|e| anyhow::anyhow!("load ssh key {}: {e}", path.display()))?;
                    let hash_alg = if key.algorithm().is_rsa() {
                        handle
                            .best_supported_rsa_hash()
                            .await
                            .ok()
                            .flatten()
                            .flatten()
                    } else {
                        None
                    };
                    let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg);
                    handle
                        .authenticate_publickey(user, key_with_alg)
                        .await
                        .map_err(|e| anyhow::anyhow!("ssh key auth error for {user}@{host}: {e}"))?
                }
                SshAuth::Agent => {
                    return Self::authenticate_via_agent(handle, host, user).await;
                }
            };
            if !auth_res.success() {
                anyhow::bail!("ssh authentication failed for {user}@{host} (check password/key)");
            }
            Ok(())
        }

        async fn authenticate_via_agent(
            handle: &mut client::Handle<ClientHandler>,
            host: &str,
            user: &str,
        ) -> crate::Result<()> {
            struct AgentSigner<S: russh::keys::agent::client::AgentStream>(
                russh::keys::agent::client::AgentClient<S>,
            );

            #[derive(Debug)]
            struct AgentSignErr(String);

            impl fmt::Display for AgentSignErr {
                fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(&self.0)
                }
            }

            impl std::error::Error for AgentSignErr {}

            impl From<russh::SendError> for AgentSignErr {
                fn from(e: russh::SendError) -> Self {
                    Self(e.to_string())
                }
            }

            impl<S> russh::Signer for AgentSigner<S>
            where
                S: russh::keys::agent::client::AgentStream + Send + Unpin,
            {
                type Error = AgentSignErr;

                async fn auth_sign(
                    &mut self,
                    key: &russh::keys::agent::AgentIdentity,
                    hash_alg: Option<HashAlg>,
                    to_sign: Vec<u8>,
                ) -> Result<Vec<u8>, Self::Error> {
                    self.0
                        .sign_request(key, hash_alg, to_sign)
                        .await
                        .map_err(|e| AgentSignErr(e.to_string()))
                }
            }

            async fn try_identities<S>(
                handle: &mut client::Handle<ClientHandler>,
                user: &str,
                mut client: russh::keys::agent::client::AgentClient<S>,
            ) -> crate::Result<bool>
            where
                S: russh::keys::agent::client::AgentStream + Send + Unpin,
            {
                let identities = client
                    .request_identities()
                    .await
                    .map_err(|e| anyhow::anyhow!("ssh-agent list identities failed: {e}"))?;
                let mut signer = AgentSigner(client);
                for id in identities {
                    let is_rsa = id.public_key().algorithm().is_rsa();
                    let hash_alg = if is_rsa {
                        handle
                            .best_supported_rsa_hash()
                            .await
                            .ok()
                            .flatten()
                            .flatten()
                    } else {
                        None
                    };
                    let res = match id {
                        russh::keys::agent::AgentIdentity::PublicKey { key, .. } => {
                            handle
                                .authenticate_publickey_with(user, key, hash_alg, &mut signer)
                                .await?
                        }
                        russh::keys::agent::AgentIdentity::Certificate { certificate, .. } => {
                            handle
                                .authenticate_certificate_with(
                                    user,
                                    certificate,
                                    hash_alg,
                                    &mut signer,
                                )
                                .await?
                        }
                    };
                    if res.success() {
                        return Ok(true);
                    }
                }
                Ok(false)
            }

            #[cfg(unix)]
            let authed = {
                let client = russh::keys::agent::client::AgentClient::connect_env()
                    .await
                    .map_err(|e| anyhow::anyhow!("connect SSH agent (SSH_AUTH_SOCK): {e}"))?;
                try_identities(handle, user, client).await?
            };

            #[cfg(windows)]
            let authed = {
                match russh::keys::agent::client::AgentClient::connect_named_pipe(
                    r"\\.\pipe\openssh-ssh-agent",
                )
                .await
                {
                    Ok(client) => try_identities(handle, user, client).await?,
                    Err(pipe_err) => {
                        let client = russh::keys::agent::client::AgentClient::connect_pageant()
                            .await
                            .map_err(|p_err| {
                                anyhow::anyhow!(
                                    "connect SSH agent failed (openssh pipe: {pipe_err}; pageant: {p_err})"
                                )
                            })?;
                        try_identities(handle, user, client).await?
                    }
                }
            };

            #[cfg(not(any(unix, windows)))]
            let authed = {
                let _ = (handle, user);
                anyhow::bail!("SSH agent authentication is not supported on this platform");
            };

            if !authed {
                anyhow::bail!("ssh-agent authentication failed for {user}@{host}");
            }
            Ok(())
        }

        async fn dial_once(ep: &SshEndpoint) -> crate::Result<SshSession> {
            let make_config = || {
                Arc::new(client::Config {
                    keepalive_interval: ep.options.keepalive_interval,
                    keepalive_max: ep.options.keepalive_max,
                    ..client::Config::default()
                })
            };

            async fn connect_tcp_handle(
                config: Arc<client::Config>,
                host: &str,
                port: u16,
                policy: &HostKeyPolicy,
            ) -> crate::Result<client::Handle<ClientHandler>> {
                policy.validate_before_connect()?;
                let rejection_reason = Arc::new(std::sync::Mutex::new(None));
                let handler = ClientHandler {
                    host: host.to_string(),
                    port,
                    policy: policy.clone(),
                    rejection_reason: Arc::clone(&rejection_reason),
                };
                client::connect(config, (host, port), handler)
                    .await
                    .map_err(|e| {
                        if let Some(reason) = rejection_reason.lock().unwrap().take() {
                            anyhow::anyhow!("ssh connect {host}:{port} failed: {reason}")
                        } else {
                            anyhow::anyhow!("ssh connect {host}:{port} failed: {e}")
                        }
                    })
            }

            async fn connect_tunneled_handle(
                config: Arc<client::Config>,
                jump: &client::Handle<ClientHandler>,
                host: &str,
                port: u16,
                policy: &HostKeyPolicy,
            ) -> crate::Result<client::Handle<ClientHandler>> {
                policy.validate_before_connect()?;
                let ch = jump
                    .channel_open_direct_tcpip(host, port as u32, "127.0.0.1", 0)
                    .await
                    .map_err(|e| {
                        anyhow::anyhow!("proxyjump direct-tcpip to {host}:{port} failed: {e}")
                    })?;
                let rejection_reason = Arc::new(std::sync::Mutex::new(None));
                let handler = ClientHandler {
                    host: host.to_string(),
                    port,
                    policy: policy.clone(),
                    rejection_reason: Arc::clone(&rejection_reason),
                };
                client::connect_stream(config, ch.into_stream(), handler)
                    .await
                    .map_err(|e| {
                        if let Some(reason) = rejection_reason.lock().unwrap().take() {
                            anyhow::anyhow!(
                                "ssh connect via proxyjump {host}:{port} failed: {reason}"
                            )
                        } else {
                            anyhow::anyhow!("ssh connect via proxyjump {host}:{port} failed: {e}")
                        }
                    })
            }

            let mut jumps = Vec::with_capacity(ep.options.proxy_jump.len());
            for hop in &ep.options.proxy_jump {
                let mut h = match jumps.last() {
                    None => {
                        connect_tcp_handle(make_config(), &hop.host, hop.port, &hop.host_key)
                            .await?
                    }
                    Some(prev) => {
                        connect_tunneled_handle(
                            make_config(),
                            prev,
                            &hop.host,
                            hop.port,
                            &hop.host_key,
                        )
                        .await?
                    }
                };
                Self::authenticate_handle(&mut h, &hop.host, &hop.user, &hop.auth).await?;
                jumps.push(h);
            }

            let mut target_handle = match jumps.last() {
                None => {
                    connect_tcp_handle(make_config(), &ep.host, ep.port, &ep.options.host_key)
                        .await?
                }
                Some(prev) => {
                    connect_tunneled_handle(
                        make_config(),
                        prev,
                        &ep.host,
                        ep.port,
                        &ep.options.host_key,
                    )
                    .await?
                }
            };
            Self::authenticate_handle(&mut target_handle, &ep.host, &ep.user, &ep.auth).await?;
            Ok(SshSession {
                handle: target_handle,
                _jumps: jumps,
            })
        }

        async fn dial(ep: &SshEndpoint) -> crate::Result<SshSession> {
            let policy = ep.options.connect_retries;
            let mut attempt = 0usize;
            loop {
                let res = match ep.options.connect_timeout {
                    Some(dur) => tokio::time::timeout(dur, Self::dial_once(ep))
                        .await
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "ssh connect {}:{} timed out after {}s",
                                ep.host,
                                ep.port,
                                dur.as_secs()
                            )
                        })?,
                    None => Self::dial_once(ep).await,
                };
                match res {
                    Ok(session) => return Ok(session),
                    Err(e) => {
                        let msg = e.to_string();
                        let fatal_security_or_auth = msg.contains("authentication failed")
                            || msg.contains("host key")
                            || msg.contains("known_hosts")
                            || msg.contains("UnknownKey")
                            || msg.contains("pinned");
                        if fatal_security_or_auth || attempt >= policy.max_retries {
                            return Err(e);
                        }
                        let delay = policy.delay_for(attempt);
                        tracing::warn!(
                            "ssh: 连接 {}:{} 失败 ({msg}), {}ms 后重试 ({}/{})",
                            ep.host,
                            ep.port,
                            delay.as_millis(),
                            attempt + 1,
                            policy.max_retries
                        );
                        tokio::time::sleep(delay).await;
                        attempt += 1;
                    }
                }
            }
        }

        /// Re-establish the SSH session after a transient network drop.
        async fn reconnect(&self) -> crate::Result<()> {
            let mut guard = self.session.write().await;
            if !guard.handle.is_closed() {
                // Another concurrent caller may already have reconnected; double-check
                // by attempting to open and close nothing only if still closed.
            }
            let fresh = Self::dial(&self.endpoint).await?;
            *guard = fresh;
            tracing::info!("ssh: 已重新连接到 {}", self.label);
            Ok(())
        }

        async fn open_session_channel(&self) -> crate::Result<russh::Channel<client::Msg>> {
            let guard = self.session.read().await;
            guard
                .handle
                .channel_open_session()
                .await
                .map_err(|e| anyhow::anyhow!("ssh channel open failed on {}: {e}", self.label))
        }

        async fn open_sftp(&self) -> crate::Result<SftpSession> {
            let channel = self.open_session_channel().await?;
            channel
                .request_subsystem(true, "sftp")
                .await
                .map_err(|e| anyhow::anyhow!("sftp subsystem request failed: {e}"))?;
            let cfg = russh_sftp::client::Config {
                request_timeout_secs: SFTP_REQUEST_TIMEOUT_SECS,
                ..Default::default()
            };
            SftpSession::new_with_config(channel.into_stream(), cfg)
                .await
                .map_err(|e| anyhow::anyhow!("sftp session init failed: {e}"))
        }

        /// Run a command directly as the SSH login user (never wrapped with `sudo`).
        async fn exec_unprivileged(&self, cmd: &str) -> crate::Result<CmdOutput> {
            self.exec_channel(cmd, None, None).await
        }

        /// Execute a command over an SSH exec channel with optional `become`
        /// privilege escalation and optional real-time line streaming.
        async fn exec_channel(
            &self,
            cmd: &str,
            become_cfg: Option<&BecomeConfig>,
            mut on_line: Option<LineCallback<'_>>,
        ) -> crate::Result<CmdOutput> {
            let (wire_cmd, prompt_marker) = match become_cfg {
                Some(cfg) => wrap_become_command(cmd, cfg),
                None => (cmd.to_string(), None),
            };
            let secret = become_cfg.and_then(|c| c.password.as_deref());
            let marker_bytes = prompt_marker.as_deref().map(str::as_bytes);

            let mut channel = self.open_session_channel().await?;
            channel.exec(true, wire_cmd.as_str()).await?;

            let mut code: Option<i32> = None;
            let mut out_acc = StreamAccumulator::new(OutputStream::Stdout);
            let mut err_acc = StreamAccumulator::new(OutputStream::Stderr);
            let mut pw_sent = false;

            let pump = async {
                while let Some(msg) = channel.wait().await {
                    match msg {
                        ChannelMsg::Data { ref data } => {
                            out_acc.push(data, None, secret, &mut on_line);
                        }
                        ChannelMsg::ExtendedData { ref data, ext: 1 } => {
                            let hits = err_acc.push(data, marker_bytes, secret, &mut on_line);
                            if hits > 0 {
                                if let Some(pw) = secret {
                                    if pw_sent {
                                        let _ = channel.eof().await;
                                        let _ = channel.close().await;
                                        anyhow::bail!(
                                            "sudo 提权认证失败(请检查 --become-password / become_password)"
                                        );
                                    }
                                    let mut line = Vec::with_capacity(pw.len() + 1);
                                    line.extend_from_slice(pw.as_bytes());
                                    line.push(b'\n');
                                    channel.data(&line[..]).await.map_err(|e| {
                                        anyhow::anyhow!("sudo 密码写入 stdin 失败: {e}")
                                    })?;
                                    pw_sent = true;
                                }
                            }
                        }
                        ChannelMsg::ExtendedData { ref data, .. } => {
                            out_acc.push(data, None, secret, &mut on_line);
                        }
                        ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status as i32),
                        _ => {}
                    }
                }
                Ok::<(), anyhow::Error>(())
            };

            match self.endpoint.options.command_timeout {
                Some(dur) => match tokio::time::timeout(dur, pump).await {
                    Ok(res) => res?,
                    Err(_) => {
                        let _ = channel.eof().await;
                        let _ = channel.close().await;
                        anyhow::bail!("ssh 命令执行超时({}s) on {}", dur.as_secs(), self.label);
                    }
                },
                None => pump.await?,
            }

            Ok(CmdOutput {
                code: code.unwrap_or(-1),
                stdout: out_acc.finish(secret, &mut on_line),
                stderr: err_acc.finish(secret, &mut on_line),
            })
        }

        /// Upload an arbitrary `AsyncRead` stream via SFTP to `remote_dest` (created
        /// with `attrs`), flushing and closing cleanly.
        async fn sftp_stream_upload<R: tokio::io::AsyncRead + Unpin>(
            &self,
            sftp: &SftpSession,
            mut reader: R,
            remote_dest: &str,
            attrs: FileAttributes,
        ) -> crate::Result<()> {
            let mut file = sftp
                .open_with_flags_and_attributes(
                    remote_dest,
                    OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                    attrs,
                )
                .await
                .map_err(|e| anyhow::anyhow!("sftp open {remote_dest} for write failed: {e}"))?;
            let mut buf = vec![0u8; STREAM_CHUNK];
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n])
                    .await
                    .map_err(|e| anyhow::anyhow!("sftp write {remote_dest} failed: {e}"))?;
            }
            file.flush()
                .await
                .map_err(|e| anyhow::anyhow!("sftp flush {remote_dest} failed: {e}"))?;
            file.shutdown()
                .await
                .map_err(|e| anyhow::anyhow!("sftp close {remote_dest} failed: {e}"))?;
            Ok(())
        }

        /// Streaming fallback upload over a single SSH exec channel (`cat > dest`),
        /// sending 256 KiB chunks so memory stays bounded even without SFTP.
        async fn exec_stream_upload<R: tokio::io::AsyncRead + Unpin>(
            &self,
            mut reader: R,
            remote_dest: &str,
            private_mode: bool,
        ) -> crate::Result<()> {
            let q = sh_quote(remote_dest);
            let cmd = if private_mode {
                format!("umask 077 && mkdir -p \"$(dirname {q})\" && cat > {q}")
            } else {
                format!("mkdir -p \"$(dirname {q})\" && cat > {q}")
            };
            let mut channel = self.open_session_channel().await?;
            channel.exec(true, cmd.as_str()).await?;

            let mut buf = vec![0u8; STREAM_CHUNK];
            loop {
                let n = reader.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                channel
                    .data(&buf[..n])
                    .await
                    .map_err(|e| anyhow::anyhow!("ssh stream to {remote_dest} failed: {e}"))?;
            }
            channel.eof().await?;

            let mut code: Option<i32> = None;
            let mut stderr: Vec<u8> = Vec::new();
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::ExtendedData { ref data, ext: 1 } => stderr.extend_from_slice(data),
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status as i32),
                    _ => {}
                }
            }
            let code = code.unwrap_or(-1);
            if code != 0 {
                let _ = self.exec_unprivileged(&format!("rm -f {q}")).await;
                anyhow::bail!(
                    "write_file {remote_dest} failed (code {code}): {}",
                    String::from_utf8_lossy(&stderr).trim()
                );
            }
            Ok(())
        }

        fn is_windows_remote_path(path: &str) -> bool {
            let b = path.as_bytes();
            (b.len() >= 3
                && b[0].is_ascii_alphabetic()
                && b[1] == b':'
                && (b[2] == b'\\' || b[2] == b'/'))
                || path.starts_with("\\\\")
        }

        fn ps_literal(s: &str) -> String {
            format!("'{}'", s.replace('\'', "''"))
        }

        fn mkdir_parent_cmd(path: &str) -> String {
            if Self::is_windows_remote_path(path) {
                let p = Self::ps_literal(path);
                format!(
                    "$d = Split-Path -Parent {p}; if ($d) {{ New-Item -ItemType Directory -Path $d -Force | Out-Null }}"
                )
            } else {
                format!("mkdir -p \"$(dirname {})\"", sh_quote(path))
            }
        }

        fn replace_file_cmd(tmp: &str, dest: &str) -> String {
            if Self::is_windows_remote_path(dest) {
                format!(
                    "Move-Item -LiteralPath {} -Destination {} -Force",
                    Self::ps_literal(tmp),
                    Self::ps_literal(dest)
                )
            } else {
                format!("mv -f {} {}", sh_quote(tmp), sh_quote(dest))
            }
        }

        fn remove_file_cmd(path: &str) -> String {
            if Self::is_windows_remote_path(path) {
                format!(
                    "Remove-Item -LiteralPath {} -Force -ErrorAction SilentlyContinue",
                    Self::ps_literal(path)
                )
            } else {
                format!("rm -f {}", sh_quote(path))
            }
        }

        /// Core streaming upload used by both `put_file` (from disk) and
        /// `write_file` (from memory slice).
        async fn upload_reader<R: tokio::io::AsyncRead + Unpin>(
            &self,
            reader: R,
            path: &str,
        ) -> crate::Result<()> {
            let tok = unique_token();

            if self.endpoint.options.become_cfg.is_some() {
                // Privileged destination may be inside a root-only 0700 directory:
                // stream to a private 0600 staging file as the SSH login user via
                // SFTP (or streaming cat fallback), then atomically move via sudo.
                let stage = format!("/tmp/.crater-stage-{tok}");
                let q_stage = sh_quote(&stage);
                let attrs = FileAttributes {
                    permissions: Some(0o600),
                    ..FileAttributes::empty()
                };
                match self.open_sftp().await {
                    Ok(sftp) => {
                        let res = self.sftp_stream_upload(&sftp, reader, &stage, attrs).await;
                        let _ = sftp.close().await;
                        if let Err(e) = res {
                            let _ = self.exec_unprivileged(&format!("rm -f {q_stage}")).await;
                            return Err(e);
                        }
                    }
                    Err(_) => {
                        self.exec_stream_upload(reader, &stage, true).await?;
                    }
                }
                let promote = self.run(&build_become_promote_cmd(&stage, path)).await;
                match promote {
                    Ok(out) if out.ok() => Ok(()),
                    Ok(out) => {
                        self.cleanup_stage_file(&q_stage).await;
                        anyhow::bail!(
                            "write_file {path}:提权落位失败(code {}):{}",
                            out.code,
                            out.stderr.trim()
                        );
                    }
                    Err(e) => {
                        self.cleanup_stage_file(&q_stage).await;
                        Err(e)
                    }
                }
            } else {
                // Unprivileged destination: ensure parent dir, stream to sibling
                // temp file via SFTP, then atomically rename into place (avoids
                // ETXTBSY on running binaries and partial writes on failure).
                let tmp = format!("{path}.crater-tmp.{tok}");
                match self.open_sftp().await {
                    Ok(sftp) => {
                        let mk = self
                            .exec_unprivileged(&Self::mkdir_parent_cmd(path))
                            .await?;
                        if !mk.ok() {
                            let _ = sftp.close().await;
                            anyhow::bail!(
                                "write_file {path}:创建父目录失败(code {}):{}",
                                mk.code,
                                mk.stderr.trim()
                            );
                        }
                        if let Err(e) = self
                            .sftp_stream_upload(&sftp, reader, &tmp, FileAttributes::empty())
                            .await
                        {
                            let _ = sftp.remove_file(&tmp).await;
                            let _ = sftp.close().await;
                            return Err(e);
                        }
                        // Try SFTP rename first (uses posix-rename@openssh.com when
                        // available); fall back to OS-aware force-replace if the server
                        // refuses overwriting existing files.
                        let renamed = sftp.rename(&tmp, path).await.is_ok();
                        let _ = sftp.close().await;
                        if !renamed {
                            let mv = self
                                .exec_unprivileged(&Self::replace_file_cmd(&tmp, path))
                                .await?;
                            if !mv.ok() {
                                let _ = self.exec_unprivileged(&Self::remove_file_cmd(&tmp)).await;
                                anyhow::bail!(
                                    "write_file {path}:临时文件重命名失败(code {}):{}",
                                    mv.code,
                                    mv.stderr.trim()
                                );
                            }
                        }
                        Ok(())
                    }
                    Err(_) => {
                        self.exec_stream_upload(reader, &tmp, false).await?;
                        let mv = self
                            .exec_unprivileged(&Self::replace_file_cmd(&tmp, path))
                            .await?;
                        if !mv.ok() {
                            let _ = self.exec_unprivileged(&Self::remove_file_cmd(&tmp)).await;
                            anyhow::bail!(
                                "write_file {path}:临时文件重命名失败(code {}):{}",
                                mv.code,
                                mv.stderr.trim()
                            );
                        }
                        Ok(())
                    }
                }
            }
        }

        async fn cleanup_stage_file(&self, q_stage: &str) {
            let rm_cmd = format!("rm -f {q_stage}");
            let unpriv = self.exec_unprivileged(&rm_cmd).await;
            if !matches!(unpriv, Ok(ref o) if o.ok()) {
                let _ = self.run(&rm_cmd).await;
            }
        }

        /// Download a remote file over SFTP into an `AsyncWrite` sink in bounded chunks.
        async fn sftp_stream_download<W: tokio::io::AsyncWrite + Unpin>(
            sftp: &SftpSession,
            remote: &str,
            mut writer: W,
        ) -> crate::Result<()> {
            let mut file = sftp
                .open(remote)
                .await
                .map_err(|e| anyhow::anyhow!("sftp open {remote} for read failed: {e}"))?;
            let mut buf = vec![0u8; STREAM_CHUNK];
            loop {
                let n = file
                    .read(&mut buf)
                    .await
                    .map_err(|e| anyhow::anyhow!("sftp read {remote} failed: {e}"))?;
                if n == 0 {
                    break;
                }
                writer.write_all(&buf[..n]).await?;
            }
            writer.flush().await?;
            Ok(())
        }

        /// Fallback streaming download over SSH exec (`cat <remote>`) when SFTP
        /// subsystem is unavailable.
        async fn exec_stream_download<W: tokio::io::AsyncWrite + Unpin>(
            &self,
            remote: &str,
            mut writer: W,
        ) -> crate::Result<()> {
            let q = sh_quote(remote);
            let base_cmd = format!("cat {q}");
            let (exec_cmd, prompt_marker, become_pw) = match &self.endpoint.options.become_cfg {
                Some(cfg) => {
                    let (w, p) = wrap_become_command(&base_cmd, cfg);
                    (w, p, cfg.password.clone())
                }
                None => (base_cmd, None, None),
            };
            let mut channel = self.open_session_channel().await?;
            channel.exec(true, exec_cmd.as_str()).await?;

            let mut code: Option<i32> = None;
            let mut stderr: Vec<u8> = Vec::new();
            let mut pw_sent = false;
            let marker_bytes = prompt_marker.as_deref().map(str::as_bytes);

            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { ref data } => writer.write_all(data).await?,
                    ChannelMsg::ExtendedData { ref data, ext: 1 } => {
                        stderr.extend_from_slice(data);
                        if let (Some(marker), Some(pw)) = (marker_bytes, become_pw.as_deref()) {
                            let hits = strip_prompt_marker(&mut stderr, marker);
                            if hits > 0 {
                                if pw_sent {
                                    let _ = channel.eof().await;
                                    let _ = channel.close().await;
                                    anyhow::bail!(
                                    "sudo 提权认证失败(请检查 --become-password / become_password)"
                                );
                                }
                                let mut line = Vec::with_capacity(pw.len() + 1);
                                line.extend_from_slice(pw.as_bytes());
                                line.push(b'\n');
                                channel.data(&line[..]).await?;
                                pw_sent = true;
                            }
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => code = Some(exit_status as i32),
                    _ => {}
                }
            }
            writer.flush().await?;
            let code = code.unwrap_or(-1);
            if code != 0 {
                let mut err_s = String::from_utf8_lossy(&stderr).into_owned();
                if let Some(pw) = become_pw.as_deref() {
                    err_s = redact_secret(&err_s, pw);
                }
                anyhow::bail!("fetch_file {remote} failed (code {code}): {}", err_s.trim());
            }
            Ok(())
        }
    }

    /// Configuration for [`SshExecutor::reboot_and_wait`].
    #[derive(Debug, Clone)]
    pub struct RebootOptions {
        /// Maximum time to wait for host to return with a new `boot_id` (default 300s).
        pub timeout: Duration,
        /// Initial grace delay after issuing reboot before polling reconnect (default 5s).
        pub post_reboot_delay: Duration,
        /// Interval between reconnect attempts (default 3s).
        pub poll_interval: Duration,
        /// Optional custom reboot command (defaults to detached `systemctl reboot`/`reboot`).
        pub reboot_cmd: Option<String>,
    }

    impl Default for RebootOptions {
        fn default() -> Self {
            Self {
                timeout: Duration::from_secs(300),
                post_reboot_delay: Duration::from_secs(5),
                poll_interval: Duration::from_secs(3),
                reboot_cmd: None,
            }
        }
    }

    /// Result returned by [`SshExecutor::reboot_and_wait`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct RebootReport {
        pub old_boot_id: String,
        pub new_boot_id: String,
        pub elapsed: Duration,
    }

    /// Configuration for [`SshExecutor::commit_confirmed`].
    #[derive(Debug, Clone)]
    pub struct CommitConfirmedOptions {
        /// Seconds before the target automatically runs `rollback_cmd` if unconfirmed (default 60s).
        pub confirm_timeout: Duration,
        /// Seconds the controller keeps probing a fresh SSH session before giving up (default 30s).
        pub verify_timeout: Duration,
        /// Interval between fresh-SSH verification probes (default 2s).
        pub poll_interval: Duration,
        /// Optional post-reconnect verification command that must exit 0 before confirming.
        pub verify_cmd: Option<String>,
    }

    impl Default for CommitConfirmedOptions {
        fn default() -> Self {
            Self {
                confirm_timeout: Duration::from_secs(60),
                verify_timeout: Duration::from_secs(30),
                poll_interval: Duration::from_secs(2),
                verify_cmd: None,
            }
        }
    }

    /// Result returned by [`SshExecutor::commit_confirmed`].
    #[derive(Debug, Clone)]
    pub struct CommitConfirmedReport {
        pub confirmed: bool,
        pub apply_output: Option<CmdOutput>,
        pub elapsed: Duration,
    }

    const BOOT_ID_PROBE_CMD: &str =
        "cat /proc/sys/kernel/random/boot_id 2>/dev/null || uptime -s 2>/dev/null || hostname";

    fn build_detached_reboot_cmd(custom: Option<&str>) -> String {
        let inner = custom
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("systemctl reboot || reboot || shutdown -r now");
        format!(
            "nohup sh -c {} >/dev/null 2>&1 </dev/null &",
            sh_quote(&format!("sleep 1; {inner}"))
        )
    }

    fn build_commit_confirmed_arm_cmd(
        sentinel: &str,
        rollback_cmd: &str,
        confirm_secs: u64,
    ) -> String {
        let q_sentinel = sh_quote(sentinel);
        let timer_body = format!(
            "sleep {confirm_secs}; if [ ! -f {q_sentinel} ]; then {rollback_cmd}; fi; rm -f {q_sentinel}"
        );
        format!(
            "rm -f {q_sentinel} && nohup sh -c {} >/dev/null 2>&1 </dev/null &",
            sh_quote(&timer_body)
        )
    }

    /// Run `self.run(cmd)`, automatically reconnecting if the SSH session
    /// dropped during a long-running async poll loop.
    impl SshExecutor {
        /// Trigger a target reboot and wait until a fresh SSH session observes a
        /// different `boot_id` (proving the host actually rebooted and came back).
        pub async fn reboot_and_wait(&self, opts: RebootOptions) -> crate::Result<RebootReport> {
            let started = std::time::Instant::now();
            let old_out = self.run(BOOT_ID_PROBE_CMD).await?;
            let old_boot_id = old_out.stdout.trim().to_string();
            if old_boot_id.is_empty() {
                anyhow::bail!("reboot_and_wait: 无法读取目标机当前 boot_id");
            }

            let reboot_cmd = build_detached_reboot_cmd(opts.reboot_cmd.as_deref());
            // The reboot command itself may sever the SSH channel; ignore transport drop.
            let _ = self.run(&reboot_cmd).await;

            if !opts.post_reboot_delay.is_zero() {
                tokio::time::sleep(opts.post_reboot_delay).await;
            }

            let deadline = started + opts.timeout;
            let poll = opts.poll_interval.max(Duration::from_millis(200));
            loop {
                if self.reconnect().await.is_ok() {
                    if let Ok(out) = self.run(BOOT_ID_PROBE_CMD).await {
                        let new_boot_id = out.stdout.trim().to_string();
                        if !new_boot_id.is_empty() && new_boot_id != old_boot_id {
                            return Ok(RebootReport {
                                old_boot_id,
                                new_boot_id,
                                elapsed: started.elapsed(),
                            });
                        }
                    }
                }
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "reboot_and_wait 超时({}s):目标机未恢复或 boot_id 未变化({old_boot_id})",
                        opts.timeout.as_secs()
                    );
                }
                tokio::time::sleep(poll).await;
            }
        }

        /// Transactional `commit confirmed` helper for risky network/firewall/SSH changes:
        /// 1. Arms a detached target-side timer that executes `rollback_cmd` after `confirm_timeout`
        ///    unless a sentinel file is touched.
        /// 2. Runs `apply_cmd` (a mid-apply SSH drop is tolerated).
        /// 3. Establishes a **fresh** SSH connection (plus optional `verify_cmd`) within
        ///    `verify_timeout`, and touches the sentinel to cancel rollback.
        pub async fn commit_confirmed(
            &self,
            opts: CommitConfirmedOptions,
            apply_cmd: &str,
            rollback_cmd: &str,
        ) -> crate::Result<CommitConfirmedReport> {
            let started = std::time::Instant::now();
            let tok = unique_token();
            let sentinel = format!("/tmp/.crater-confirm-{tok}");
            let confirm_secs = opts.confirm_timeout.as_secs().max(5);

            let arm = self
                .run(&build_commit_confirmed_arm_cmd(
                    &sentinel,
                    rollback_cmd,
                    confirm_secs,
                ))
                .await?;
            if !arm.ok() {
                anyhow::bail!(
                    "commit_confirmed: 挂载自动回滚定时器失败(code {}):{}",
                    arm.code,
                    arm.stderr.trim()
                );
            }

            // Network/SSH/firewall apply may legitimately drop the current connection.
            let apply_output = self.run(apply_cmd).await.ok();

            let deadline = started + opts.verify_timeout;
            let poll = opts.poll_interval.max(Duration::from_millis(200));
            let q_sentinel = sh_quote(&sentinel);
            loop {
                if let Ok(fresh) = Self::connect_with_options(
                    &self.endpoint.host,
                    self.endpoint.port,
                    &self.endpoint.user,
                    &self.endpoint.auth,
                    self.endpoint.options.clone(),
                )
                .await
                {
                    let verify_ok = match opts.verify_cmd.as_deref() {
                        Some(vcmd) => fresh.run(vcmd).await.map(|o| o.ok()).unwrap_or(false),
                        None => true,
                    };
                    if verify_ok {
                        let confirm = fresh.run(&format!("touch {q_sentinel}")).await;
                        if confirm.map(|o| o.ok()).unwrap_or(false) {
                            let _ = self.reconnect().await;
                            return Ok(CommitConfirmedReport {
                                confirmed: true,
                                apply_output,
                                elapsed: started.elapsed(),
                            });
                        }
                    }
                }
                if std::time::Instant::now() >= deadline {
                    anyhow::bail!(
                        "commit_confirmed 验活超时({}s):无法建立新 SSH 连接或校验未通过,目标机将在约 {confirm_secs}s 后自动执行回滚",
                        opts.verify_timeout.as_secs()
                    );
                }
                tokio::time::sleep(poll).await;
            }
        }
    }

    impl SshExecutor {
        async fn run_with_reconnect(
            &self,
            cmd: &str,
            max_retries: usize,
        ) -> crate::Result<CmdOutput> {
            let mut attempts = 0usize;
            loop {
                match self.run(cmd).await {
                    Ok(out) => return Ok(out),
                    Err(e) => {
                        attempts += 1;
                        if attempts > max_retries {
                            return Err(e);
                        }
                        let backoff = Duration::from_secs((attempts as u64 * 2).min(10));
                        tracing::warn!(
                        "ssh: 轮询连接中断({e}),{}s 后尝试第 {attempts}/{max_retries} 次重连...",
                        backoff.as_secs()
                    );
                        tokio::time::sleep(backoff).await;
                        let _ = self.reconnect().await;
                    }
                }
            }
        }
    }

    #[async_trait]
    impl Executor for SshExecutor {
        async fn run(&self, cmd: &str) -> crate::Result<CmdOutput> {
            self.exec_channel(cmd, self.endpoint.options.become_cfg.as_ref(), None)
                .await
        }

        async fn run_streaming(
            &self,
            cmd: &str,
            on_line: &mut (dyn for<'a> FnMut(OutputStream, &'a str) + Send),
        ) -> crate::Result<CmdOutput> {
            self.exec_channel(
                cmd,
                self.endpoint.options.become_cfg.as_ref(),
                Some(on_line),
            )
            .await
        }

        async fn reboot_and_wait(&self, timeout_secs: u64, cmd: Option<&str>) -> crate::Result<()> {
            let opts = RebootOptions {
                timeout: Duration::from_secs(timeout_secs.max(10)),
                reboot_cmd: cmd.map(str::to_string),
                ..RebootOptions::default()
            };
            SshExecutor::reboot_and_wait(self, opts).await?;
            Ok(())
        }

        async fn commit_confirmed(
            &self,
            apply_cmd: &str,
            rollback_cmd: &str,
            confirm_secs: u64,
            verify_secs: u64,
            verify_cmd: Option<&str>,
        ) -> crate::Result<()> {
            let opts = CommitConfirmedOptions {
                confirm_timeout: Duration::from_secs(confirm_secs.max(5)),
                verify_timeout: Duration::from_secs(verify_secs.max(5)),
                verify_cmd: verify_cmd.map(str::to_string),
                ..CommitConfirmedOptions::default()
            };
            SshExecutor::commit_confirmed(self, opts, apply_cmd, rollback_cmd).await?;
            Ok(())
        }

        /// Remote detached async execution + periodic polling + automatic SSH
        /// reconnect, designed for multi-hour tasks (e.g. `samba:backup`,
        /// 83k-file `samba:policy`, large DB dumps).
        async fn run_async(
            &self,
            cmd: &str,
            timeout_secs: u64,
            poll_secs: u64,
        ) -> crate::Result<CmdOutput> {
            let tok = unique_token();
            let job_dir = format!("/tmp/.crater-async-{tok}");
            let script_path = format!("{job_dir}/run.sh");
            let q_dir = sh_quote(&job_dir);

            // 1. Create private job directory and upload script verbatim (no shell
            //    double-escaping issues with quotes/newlines in `cmd`).
            let mk = self
                .run(&format!("mkdir -p {q_dir} && chmod 700 {q_dir}"))
                .await?;
            if !mk.ok() {
                anyhow::bail!(
                    "run_async:创建远端作业目录失败(code {}):{}",
                    mk.code,
                    mk.stderr.trim()
                );
            }
            self.write_file(&script_path, cmd.as_bytes()).await?;
            let ch = self
                .run(&format!("chmod 700 {}", sh_quote(&script_path)))
                .await?;
            if !ch.ok() {
                let _ = self.run(&format!("rm -rf {q_dir}")).await;
                anyhow::bail!(
                    "run_async:设置脚本权限失败(code {}):{}",
                    ch.code,
                    ch.stderr.trim()
                );
            }

            // 2. Launch detached background process that atomically writes `rc` on
            //    completion. Stdin/stdout/stderr are completely detached from SSH.
            let launch_cmd = format!(
                "d={q_dir}; \
             nohup sh -c 'd=\"$1\"; sh \"$d/run.sh\" >\"$d/stdout\" 2>\"$d/stderr\" </dev/null; \
               rc=$?; printf \"%d\\n\" \"$rc\" >\"$d/rc.tmp\"; mv -f \"$d/rc.tmp\" \"$d/rc\"' \
               _ \"$d\" </dev/null >/dev/null 2>&1 & \
             pid=$!; printf '%d\\n' \"$pid\" >\"$d/pid\"; printf '%d\\n' \"$pid\""
            );
            let launch = self.run(&launch_cmd).await?;
            if !launch.ok() {
                let _ = self.run(&format!("rm -rf {q_dir}")).await;
                anyhow::bail!(
                    "run_async:启动远端后台任务失败(code {}):{}",
                    launch.code,
                    launch.stderr.trim()
                );
            }
            let pid = launch.stdout.trim().to_string();
            if pid.is_empty() || !pid.chars().all(|c| c.is_ascii_digit()) {
                let _ = self.run(&format!("rm -rf {q_dir}")).await;
                anyhow::bail!("run_async:未能获取有效的远端 PID(输出:`{pid}`)");
            }

            // 3. Poll until `rc` appears, process dies unexpectedly, or timeout fires.
            let started = Instant::now();
            let poll_interval = Duration::from_secs(poll_secs.max(1));
            let poll_cmd = format!(
                "d={q_dir}; \
             if [ -f \"$d/rc\" ]; then printf 'DONE:%s\\n' \"$(cat \"$d/rc\")\"; \
             elif kill -0 {pid} 2>/dev/null; then printf 'RUNNING\\n'; \
             elif [ -f \"$d/rc\" ]; then printf 'DONE:%s\\n' \"$(cat \"$d/rc\")\"; \
             else printf 'GONE\\n'; fi"
            );

            let exit_code: i32 = loop {
                let status = self.run_with_reconnect(&poll_cmd, 6).await?;
                let state = status.stdout.trim();
                if let Some(rc_str) = state.strip_prefix("DONE:") {
                    break rc_str.trim().parse::<i32>().unwrap_or(-1);
                }
                if state == "GONE" {
                    let _ = self.run(&format!("rm -rf {q_dir}")).await;
                    anyhow::bail!("远端异步任务进程(PID {pid})异常退出且未写出退出码");
                }
                if timeout_secs > 0 && started.elapsed() >= Duration::from_secs(timeout_secs) {
                    let _ = self
                        .run_with_reconnect(
                            &format!(
                                "kill -TERM {pid} 2>/dev/null || true; sleep 1; \
                             kill -KILL {pid} 2>/dev/null || true; rm -rf {q_dir}"
                            ),
                            2,
                        )
                        .await;
                    anyhow::bail!("远端异步任务超时({timeout_secs}s,PID {pid} 已终止)");
                }
                tokio::time::sleep(poll_interval).await;
            };

            // 4. Collect stdout & stderr and clean up remote job dir.
            let stdout_bytes = self
                .read_file(&format!("{job_dir}/stdout"))
                .await
                .unwrap_or_default();
            let stderr_bytes = self
                .read_file(&format!("{job_dir}/stderr"))
                .await
                .unwrap_or_default();
            let _ = self.run_with_reconnect(&format!("rm -rf {q_dir}"), 2).await;

            let mut stdout = String::from_utf8_lossy(&stdout_bytes).into_owned();
            let mut stderr = String::from_utf8_lossy(&stderr_bytes).into_owned();
            if let Some(pw) = self
                .endpoint
                .options
                .become_cfg
                .as_ref()
                .and_then(|b| b.password.as_deref())
            {
                stdout = redact_secret(&stdout, pw);
                stderr = redact_secret(&stderr, pw);
            }

            Ok(CmdOutput {
                code: exit_code,
                stdout,
                stderr,
            })
        }

        async fn write_file(&self, path: &str, content: &[u8]) -> crate::Result<()> {
            self.upload_reader(std::io::Cursor::new(content), path)
                .await
        }

        async fn put_file(&self, local: &Path, remote: &str) -> crate::Result<()> {
            let file = tokio::fs::File::open(local)
                .await
                .map_err(|e| anyhow::anyhow!("open local {}: {e}", local.display()))?;
            self.upload_reader(file, remote).await
        }

        async fn fetch_file(&self, remote: &str, local: &Path) -> crate::Result<()> {
            if let Some(parent) = local.parent().filter(|p| !p.as_os_str().is_empty()) {
                tokio::fs::create_dir_all(parent).await?;
            }
            let tmp = local_temp_sibling(local);

            let download_res = async {
            let mut out_file = tokio::fs::File::create(&tmp)
                .await
                .map_err(|e| anyhow::anyhow!("create local temp {}: {e}", tmp.display()))?;

            match self.open_sftp().await {
                Ok(sftp) => {
                    // 1. Try direct SFTP read first.
                    let direct = Self::sftp_stream_download(&sftp, remote, &mut out_file).await;
                    match direct {
                        Ok(()) => {
                            let _ = sftp.close().await;
                            Ok(())
                        }
                        Err(direct_err) if self.endpoint.options.become_cfg.is_some() => {
                            // 2. When `become` is active and the file lives in a
                            //    root-only directory (e.g. 0700 backup dir),
                            //    stage a private 0600 copy owned by the SSH user,
                            //    stream it over SFTP, and ALWAYS clean it up.
                            let _ = sftp.close().await;
                            let tok = unique_token();
                            let stage = format!("/tmp/.crater-fetch-{tok}");
                            let q_remote = sh_quote(remote);
                            let q_stage = sh_quote(&stage);
                            let q_user = sh_quote(&self.endpoint.user);

                            let stage_res = self
                                .run(&format!(
                                    "cp -f {q_remote} {q_stage} && chown {q_user} {q_stage} && chmod 0600 {q_stage}"
                                ))
                                .await?;
                            if !stage_res.ok() {
                                let _ = self.run(&format!("rm -f {q_stage}")).await;
                                return Err(anyhow::anyhow!(
                                    "fetch_file {remote}:直接 SFTP 失败({direct_err}),提权暂存也失败(code {}):{}",
                                    stage_res.code,
                                    stage_res.stderr.trim()
                                ));
                            }

                            // Truncate local temp before retrying from staged file.
                            drop(out_file);
                            let mut fresh_file = tokio::fs::File::create(&tmp).await?;
                            let sftp2 = self.open_sftp().await?;
                            let staged_dl =
                                Self::sftp_stream_download(&sftp2, &stage, &mut fresh_file).await;
                            let _ = sftp2.close().await;
                            let _ = self.exec_unprivileged(&format!("rm -f {q_stage}")).await;
                            staged_dl
                        }
                        Err(e) => {
                            let _ = sftp.close().await;
                            Err(e)
                        }
                    }
                }
                Err(_) => {
                    // SFTP subsystem unavailable: fall back to streaming `cat`.
                    self.exec_stream_download(remote, &mut out_file).await
                }
            }
        }
        .await;

            if let Err(e) = download_res {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(e);
            }

            if let Err(e) = tokio::fs::rename(&tmp, local).await {
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(anyhow::anyhow!(
                    "fetch_file rename {} -> {}: {e}",
                    tmp.display(),
                    local.display()
                ));
            }
            Ok(())
        }

        async fn read_file(&self, remote: &str) -> crate::Result<Vec<u8>> {
            let mut buf = Vec::new();
            match self.open_sftp().await {
                Ok(sftp) => {
                    let direct = Self::sftp_stream_download(&sftp, remote, &mut buf).await;
                    let _ = sftp.close().await;
                    match direct {
                        Ok(()) => Ok(buf),
                        Err(_) if self.endpoint.options.become_cfg.is_some() => {
                            buf.clear();
                            self.exec_stream_download(remote, &mut buf).await?;
                            Ok(buf)
                        }
                        Err(e) => Err(e),
                    }
                }
                Err(_) => {
                    self.exec_stream_download(remote, &mut buf).await?;
                    Ok(buf)
                }
            }
        }

        fn label(&self) -> &str {
            &self.label
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn gen_key() -> PublicKey {
            russh::keys::PrivateKey::random(
                &mut russh::keys::key::safe_rng(),
                russh::keys::Algorithm::Ed25519,
            )
            .expect("ed25519 keygen")
            .public_key()
            .clone()
        }

        /// D-094 TOFU round-trip: unknown host → pinned (file written) → match;
        /// a DIFFERENT key for the same host:port → refused (KeyChanged).
        #[test]
        fn host_key_tofu_pin_then_refuse_changed() {
            let dir = std::env::temp_dir().join(format!("crater-kh-test-{}", unique_token()));
            let _ = std::fs::remove_dir_all(&dir);
            let path = dir.join("known_hosts");

            let key = gen_key();
            assert!(verify_host_key_at("192.0.2.7", 22, &key, &path, false));
            assert!(path.is_file(), "first use must pin the key");
            assert!(verify_host_key_at("192.0.2.7", 22, &key, &path, false));

            let other = gen_key();
            assert!(!verify_host_key_at("192.0.2.7", 22, &other, &path, false));
            assert!(verify_host_key_at("192.0.2.7", 2222, &other, &path, false));

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// Strict host-key mode: refuses missing file, refuses unknown hosts without
        /// mutating the file, accepts pre-verified hosts (including CRLF files),
        /// and refuses changed keys.
        #[test]
        fn strict_host_key_refuses_unknown_and_never_modifies_file() {
            let dir = std::env::temp_dir().join(format!("crater-kh-strict-{}", unique_token()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("known_hosts");

            let key = gen_key();
            // Missing file -> refused, validate_before_connect fails.
            let strict_policy = HostKeyPolicy::Strict { path: path.clone() };
            assert!(strict_policy.validate_before_connect().is_err());
            assert!(!verify_host_key_with_policy(
                "192.0.2.9",
                22,
                &key,
                &strict_policy
            ));
            assert!(!path.exists(), "strict mode must never create known_hosts");

            // Pre-populate with a different host (with Windows CRLF line endings).
            let pinned_other_host = gen_key();
            russh::keys::known_hosts::learn_known_hosts_path(
                "192.0.2.10",
                22,
                &pinned_other_host,
                &path,
            )
            .unwrap();
            let crlf = std::fs::read_to_string(&path)
                .unwrap()
                .replace('\n', "\r\n");
            std::fs::write(&path, &crlf).unwrap();
            let before = std::fs::read(&path).unwrap();

            assert!(strict_policy.validate_before_connect().is_ok());
            // Pre-verified host succeeds even with CRLF line endings.
            assert!(verify_host_key_with_policy(
                "192.0.2.10",
                22,
                &pinned_other_host,
                &strict_policy
            ));
            // Unknown host is refused and file is untouched.
            assert!(!verify_host_key_with_policy(
                "192.0.2.9",
                22,
                &key,
                &strict_policy
            ));
            assert_eq!(std::fs::read(&path).unwrap(), before);
            // Changed key for known host is refused.
            assert!(!verify_host_key_with_policy(
                "192.0.2.10",
                22,
                &key,
                &strict_policy
            ));

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn explicit_strict_cannot_be_weakened_by_env() {
            std::env::set_var("CRATER_HOST_KEY_CHECKING", "0");
            let p = PathBuf::from("/tmp/preverified_known_hosts");
            let policy = HostKeyPolicy::from_env_and_opts(Some(p.clone()), true).unwrap();
            assert_eq!(policy, HostKeyPolicy::Strict { path: p });
            std::env::remove_var("CRATER_HOST_KEY_CHECKING");
        }

        #[test]
        fn become_and_auth_debug_never_leak_passwords() {
            let b = BecomeConfig::root(Some("SuperSecretSudo!99".into()));
            let a = SshAuth::Password("SuperSecretSsh!88".into());
            let b_dbg = format!("{b:?}");
            let a_dbg = format!("{a:?}");
            assert!(!b_dbg.contains("SuperSecretSudo!99"), "{b_dbg}");
            assert!(!a_dbg.contains("SuperSecretSsh!88"), "{a_dbg}");
            assert!(b_dbg.contains("<redacted>"));
            assert!(a_dbg.contains("<redacted>"));
        }

        #[test]
        fn wrap_become_uses_non_interactive_or_prompt_marker() {
            let no_pw = BecomeConfig::root(None);
            let (cmd1, marker1) = wrap_become_command("id && echo 'hi'", &no_pw);
            assert!(cmd1.starts_with("sudo -n -u 'root' -- sh -c "), "{cmd1}");
            assert!(marker1.is_none());

            let with_pw = BecomeConfig {
                user: "admin".into(),
                password: Some("s3cr3t".into()),
            };
            let (cmd2, marker2) = wrap_become_command("whoami", &with_pw);
            assert!(
                cmd2.starts_with("sudo -S -p 'CRATER_SUDO_PROMPT_"),
                "{cmd2}"
            );
            assert!(!cmd2.contains("s3cr3t"), "password must never enter argv");
            assert!(marker2.is_some());
        }

        #[test]
        fn strip_prompt_marker_removes_all_occurrences_cleanly() {
            let marker = b"CRATER_SUDO_PROMPT_1:";
            let mut buf = b"CRATER_SUDO_PROMPT_1:real stderr line\nCRATER_SUDO_PROMPT_1:".to_vec();
            let hits = strip_prompt_marker(&mut buf, marker);
            assert_eq!(hits, 2);
            assert_eq!(buf, b"real stderr line\n");
        }

        #[test]
        fn strict_known_hosts_accepts_utf8_bom_without_modifying_file() {
            let dir = std::env::temp_dir().join(format!("crater-kh-bom-{}", unique_token()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("known_hosts");

            let pinned = gen_key();
            russh::keys::known_hosts::learn_known_hosts_path("192.168.10.225", 22, &pinned, &path)
                .unwrap();
            let body = std::fs::read_to_string(&path)
                .unwrap()
                .replace('\n', "\r\n");
            let mut bom_bytes = b"\xEF\xBB\xBF".to_vec();
            bom_bytes.extend_from_slice(body.as_bytes());
            std::fs::write(&path, &bom_bytes).unwrap();
            let before = std::fs::read(&path).unwrap();

            let policy = HostKeyPolicy::Strict { path: path.clone() };
            assert!(verify_host_key_with_policy(
                "192.168.10.225",
                22,
                &pinned,
                &policy
            ));
            // Wrong key on line 1 must still be refused cleanly.
            let other = gen_key();
            assert!(!verify_host_key_with_policy(
                "192.168.10.225",
                22,
                &other,
                &policy
            ));
            assert_eq!(std::fs::read(&path).unwrap(), before);

            let _ = std::fs::remove_dir_all(&dir);
        }

        #[test]
        fn become_promote_cmd_converges_owner_and_group_before_move() {
            let cmd = build_become_promote_cmd("/tmp/.crater-stage-1", "/root/app dir/run's.sh");
            let chmod_idx = cmd.find("chmod 0644").unwrap();
            let chown_idx = cmd.find("chown \"$(id -u):$(id -g)\"").unwrap();
            let mv_idx = cmd.find("mv -f").unwrap();
            assert!(chmod_idx < chown_idx, "must set mode before chown: {cmd}");
            assert!(chown_idx < mv_idx, "must chown before mv: {cmd}");
            assert!(
                cmd.contains("if [ -e '/root/app dir/run'\\''s.sh' ]"),
                "must preserve existing file mode when overwriting: {cmd}"
            );
            assert!(
                cmd.contains("mkdir -p \"$(dirname '/root/app dir/run'\\''s.sh')\""),
                "{cmd}"
            );
            assert!(cmd.contains("'/tmp/.crater-stage-1'"), "{cmd}");
        }

        #[test]
        fn custom_host_key_policy_passes_sha256_fingerprint_and_supports_debug_eq() {
            let expected = gen_key();
            let unexpected = gen_key();
            let expected_fp = expected.fingerprint(HashAlg::Sha256).to_string();
            assert!(expected_fp.starts_with("SHA256:"));

            let policy = HostKeyPolicy::custom({
                let expected_fp = expected_fp.clone();
                move |host, port, fp| {
                    if host == "10.0.0.5" && port == 2222 && fp == expected_fp {
                        Ok(())
                    } else {
                        anyhow::bail!("unexpected fingerprint {fp} for {host}:{port}")
                    }
                }
            });

            assert_eq!(format!("{policy:?}"), "Custom(<verifier>)");
            assert_eq!(policy, policy.clone());
            assert_ne!(policy, HostKeyPolicy::custom(|_, _, _| Ok(())));
            assert_ne!(policy, HostKeyPolicy::InsecureDisable);

            assert!(check_host_key("10.0.0.5", 2222, &expected, &policy).unwrap());
            assert!(verify_host_key_with_policy(
                "10.0.0.5", 2222, &expected, &policy
            ));

            let err = check_host_key("10.0.0.5", 2222, &unexpected, &policy).unwrap_err();
            assert!(err.to_string().contains("unexpected fingerprint"));
            assert!(!verify_host_key_with_policy(
                "10.0.0.5",
                2222,
                &unexpected,
                &policy
            ));
            assert!(!verify_host_key_with_policy(
                "10.0.0.99",
                2222,
                &expected,
                &policy
            ));
        }
        #[test]
        fn reboot_and_commit_confirmed_builders_detach_and_quote_cleanly() {
            let rb = build_detached_reboot_cmd(None);
            assert!(rb.starts_with("nohup sh -c "), "{rb}");
            assert!(rb.contains("systemctl reboot"), "{rb}");
            assert!(rb.ends_with(" &"), "{rb}");

            let arm = build_commit_confirmed_arm_cmd(
                "/tmp/.crater-confirm-1",
                "nmcli con up 'bond0'",
                45,
            );
            assert!(arm.contains("rm -f '/tmp/.crater-confirm-1'"), "{arm}");
            assert!(arm.contains("sleep 45;"), "{arm}");
            assert!(arm.contains("nmcli con up"), "{arm}");
            assert!(arm.ends_with(" &"), "{arm}");
        }
    }
}

#[cfg(feature = "ssh")]
pub use ssh::{
    verify_host_key_with_policy, BecomeConfig, CommitConfirmedOptions, CommitConfirmedReport,
    HostKeyPolicy, HostKeyVerifier, RebootOptions, RebootReport, RetryPolicy, SshAuth, SshExecutor,
    SshJump, SshOptions,
};

#[cfg(test)]
mod write_file_tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn redact_secret_masks_all_occurrences() {
        let out = redact_secret("failed with pw=TopSecret1 and TopSecret1", "TopSecret1");
        assert_eq!(out, "failed with pw=<redacted> and <redacted>");
    }

    /// 记录每条命令的假 Executor —— 用来断言"分块"这件事真的发生了。
    struct Recorder {
        cmds: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl Executor for Recorder {
        async fn run(&self, cmd: &str) -> crate::Result<CmdOutput> {
            self.cmds.lock().unwrap().push(cmd.to_string());
            Ok(CmdOutput {
                code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    #[tokio::test]
    async fn a_large_file_is_written_in_bounded_chunks() {
        let r = Recorder {
            cmds: Mutex::new(Vec::new()),
        };
        let content = vec![0xABu8; 5 * 1024 * 1024]; // 5 MiB
        r.write_file("/opt/big.bin", &content).await.unwrap();

        let cmds = r.cmds.lock().unwrap().clone();
        assert!(
            cmds[0].contains(": > '/opt/big.bin'"),
            "第一条应清空目标:{}",
            &cmds[0][..60.min(cmds[0].len())]
        );
        assert_eq!(cmds.len(), 1 + 3, "5MiB / 2MiB → 3 块:{}", cmds.len());
        for c in &cmds {
            assert!(c.len() < 6 * 1024 * 1024, "有命令过大:{} 字节", c.len());
        }
    }

    #[tokio::test]
    async fn the_first_chunk_truncates_and_the_rest_append() {
        let r = Recorder {
            cmds: Mutex::new(Vec::new()),
        };
        r.write_file("/opt/x", &vec![1u8; 3 * 1024 * 1024])
            .await
            .unwrap();
        let cmds = r.cmds.lock().unwrap().clone();
        assert!(cmds[0].contains(": >"), "首条截断");
        for c in &cmds[1..] {
            assert!(c.contains(">> '/opt/x'"), "其余追加:{c}");
            assert!(!c.contains("> '/opt/x'") || c.contains(">> '/opt/x'"));
        }
    }

    #[tokio::test]
    async fn a_small_file_still_takes_one_chunk() {
        let r = Recorder {
            cmds: Mutex::new(Vec::new()),
        };
        r.write_file("/etc/small.conf", b"hello").await.unwrap();
        assert_eq!(r.cmds.lock().unwrap().len(), 2, "清空 + 一块");
    }

    #[tokio::test]
    async fn an_empty_file_is_created_and_left_empty() {
        let r = Recorder {
            cmds: Mutex::new(Vec::new()),
        };
        r.write_file("/etc/empty", b"").await.unwrap();
        let cmds = r.cmds.lock().unwrap().clone();
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].contains(": > '/etc/empty'"));
    }

    #[tokio::test]
    async fn default_run_streaming_falls_back_to_run_and_emits_lines() {
        struct CannedExecutor;

        #[async_trait]
        impl Executor for CannedExecutor {
            async fn run(&self, _cmd: &str) -> crate::Result<CmdOutput> {
                Ok(CmdOutput {
                    code: 0,
                    stdout: "alpha\r\nbeta\n".into(),
                    stderr: "warn 1\npartial err".into(),
                })
            }
        }

        let exec = CannedExecutor;
        let mut lines = Vec::new();
        let out = exec
            .run_streaming("echo test", &mut |stream, line| {
                lines.push((stream, line.to_string()));
            })
            .await
            .unwrap();
        assert!(out.ok());
        assert_eq!(
            lines,
            vec![
                (OutputStream::Stdout, "alpha".into()),
                (OutputStream::Stdout, "beta".into()),
                (OutputStream::Stderr, "warn 1".into()),
                (OutputStream::Stderr, "partial err".into()),
            ]
        );
    }

    #[tokio::test]
    async fn local_executor_run_streaming_captures_stdout_stderr_and_partial_tail() {
        let exec = LocalExecutor;
        let mut lines = Vec::new();
        let cmd = if cfg!(windows) {
            "Write-Output 'local-out-1'; Write-Output 'local-out-2'; [Console]::Error.Write('local-err-partial')"
        } else {
            "printf 'local-out-1\\nlocal-out-2\\n'; printf 'local-err-partial' >&2"
        };
        let out = exec
            .run_streaming(cmd, &mut |stream, line| {
                lines.push((stream, line.to_string()));
            })
            .await
            .unwrap();
        assert!(out.ok());
        assert!(lines.contains(&(OutputStream::Stdout, "local-out-1".into())));
        assert!(lines.contains(&(OutputStream::Stdout, "local-out-2".into())));
        assert!(lines.contains(&(OutputStream::Stderr, "local-err-partial".into())));
    }

    #[test]
    fn stream_accumulator_handles_split_utf8_prompt_markers_and_redaction() {
        let mut lines = Vec::new();
        let mut acc = StreamAccumulator::new(OutputStream::Stderr);
        let mut push_chunk = |chunk: &[u8]| {
            let mut cb_fn = |stream: OutputStream, line: &str| {
                lines.push((stream, line.to_string()));
            };
            let mut cb: Option<LineCallback<'_>> = Some(&mut cb_fn);
            acc.push(
                chunk,
                Some(b"CRATER_SUDO_PROMPT_1:"),
                Some("s3cr3t"),
                &mut cb,
            )
        };

        // Split prompt marker, multi-byte UTF-8 ("你好"), AND secret across packets.
        assert_eq!(push_chunk(b"CRATER_SUDO_"), 0);
        assert_eq!(push_chunk(b"PROMPT_1:\xE4\xBD"), 1);
        assert_eq!(push_chunk(b"\xA0\xE5\xA5\xBD s3c"), 0);
        assert_eq!(push_chunk(b"r3t\r\ntail"), 0);

        let mut finish_fn = |stream: OutputStream, line: &str| {
            lines.push((stream, line.to_string()));
        };
        let mut cb: Option<LineCallback<'_>> = Some(&mut finish_fn);
        let full = acc.finish(Some("s3cr3t"), &mut cb);

        assert_eq!(
            lines,
            vec![
                (OutputStream::Stderr, "你好 <redacted>".into()),
                (OutputStream::Stderr, "tail".into()),
            ]
        );
        assert_eq!(full, "你好 <redacted>\r\ntail");
    }
}
