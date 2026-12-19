//! End-to-end integration tests for `SshExecutor` against an in-process
//! `russh` + `russh-sftp` server.
//!
//! Runs natively on BOTH Windows and Linux without requiring an external
//! `sshd` daemon, verifying:
//! 1. Strict `known_hosts` enforcement (unknown refused, pre-pinned accepted).
//! 2. Streaming SFTP `put_file` + `fetch_file` multi-MiB binary round-trip.
//! 3. Prompt-driven `become` (`sudo -S -p`) password delivery, marker stripping,
//!    secret redaction, and fast abort on wrong password.
//! 4. Detached `run_async` polling, output retrieval, and cleanup.

use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};
use russh::server::{self, Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Data, FileAttributes, Handle, OpenFlags, SftpHandle, SftpString, Status, StatusCode,
};
use tokio::net::TcpListener;

use crater_core::bundle::sha256_file;
use crater_core::executor::{
    BecomeConfig, Executor, HostKeyPolicy, OutputStream, SshAuth, SshExecutor, SshJump, SshOptions,
};

// ---------------------------------------------------------------------------
// Minimal in-process SFTP server backed by a local tempdir
// ---------------------------------------------------------------------------

struct FsSftpHandler {
    root: PathBuf,
    next_id: u64,
    files: HashMap<SftpHandle, std::fs::File>,
}

impl FsSftpHandler {
    fn new(root: PathBuf) -> Self {
        Self {
            root,
            next_id: 1,
            files: HashMap::new(),
        }
    }

    fn resolve(&self, remote: &str) -> PathBuf {
        let stripped = remote.trim_start_matches('/');
        let mut p = self.root.clone();
        for comp in stripped.split('/').filter(|c| !c.is_empty() && *c != ".") {
            if comp != ".." {
                p.push(comp);
            }
        }
        p
    }
}

impl russh_sftp::server::Handler for FsSftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let path = self.resolve(filename.as_str());
        if pflags.contains(OpenFlags::CREATE) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(|_| StatusCode::Failure)?;
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.read(pflags.contains(OpenFlags::READ) || !pflags.contains(OpenFlags::WRITE))
            .write(pflags.contains(OpenFlags::WRITE))
            .create(pflags.contains(OpenFlags::CREATE))
            .truncate(pflags.contains(OpenFlags::TRUNCATE))
            .append(pflags.contains(OpenFlags::APPEND));
        let file = opts.open(&path).map_err(|_| StatusCode::NoSuchFile)?;
        let handle = SftpHandle::from(format!("h{}", self.next_id));
        self.next_id += 1;
        self.files.insert(handle.clone(), file);
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        self.files.remove(&handle);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let file = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = file.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let file = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        file.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let old = self.resolve(oldpath.as_str());
        let new = self.resolve(newpath.as_str());
        if let Some(parent) = new.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if new.exists() {
            let _ = std::fs::remove_file(&new);
        }
        std::fs::rename(&old, &new).map_err(|_| StatusCode::Failure)?;
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        })
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let path = self.resolve(filename.as_str());
        let _ = std::fs::remove_file(&path);
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".into(),
            language_tag: "en-US".into(),
        })
    }
}

// ---------------------------------------------------------------------------
// Minimal in-process SSH server supporting SFTP + simulated exec/sudo/async
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct MockState {
    root: PathBuf,
    expected_sudo_pw: String,
    async_polls: Arc<AtomicUsize>,
    exec_cmds: Arc<std::sync::Mutex<Vec<String>>>,
}

struct MockSshServer {
    state: MockState,
}

struct PendingSudo {
    prompt: String,
    cmd: String,
    buf: Vec<u8>,
    attempts: usize,
}

struct MockClientHandler {
    state: MockState,
    channels: HashMap<ChannelId, Channel<Msg>>,
    sudo_waiters: HashMap<ChannelId, PendingSudo>,
}

impl server::Server for MockSshServer {
    type Handler = MockClientHandler;

    fn new_client(&mut self, _peer_addr: Option<std::net::SocketAddr>) -> Self::Handler {
        MockClientHandler {
            state: self.state.clone(),
            channels: HashMap::new(),
            sudo_waiters: HashMap::new(),
        }
    }
}

fn finish_exec(
    session: &mut Session,
    channel: ChannelId,
    code: u32,
    stdout: &[u8],
    stderr: &[u8],
) -> Result<(), russh::Error> {
    if !stdout.is_empty() {
        session.data(channel, stdout.to_vec())?;
    }
    if !stderr.is_empty() {
        session.extended_data(channel, 1, stderr.to_vec())?;
    }
    session.exit_status_request(channel, code)?;
    session.eof(channel)?;
    session.close(channel)?;
    Ok(())
}

/// Extract the single-quoted prompt argument after `-p '` in `sudo -S -p '...'`.
fn extract_sudo_prompt(cmd: &str) -> Option<String> {
    let idx = cmd.find("sudo -S -p '")?;
    let rest = &cmd[idx + "sudo -S -p '".len()..];
    let end = rest.find('\'')?;
    Some(rest[..end].to_string())
}

/// Extract the `/tmp/.crater-async-...` job directory from a `nohup` command.
fn extract_async_dir(cmd: &str) -> Option<String> {
    let idx = cmd.find("/tmp/.crater-async-")?;
    let rest = &cmd[idx..];
    let end = rest.find(['\'', '"', ' ', ';']).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

impl server::Handler for MockClientHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if user == "ubuntu" && password == "test-ssh-pw" {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let addr = format!("{host_to_connect}:{port_to_connect}");
        let Ok(mut upstream) = tokio::net::TcpStream::connect(&addr).await else {
            return Ok(());
        };
        reply.accept().await;
        tokio::spawn(async move {
            let mut downstream = channel.into_stream();
            let _ = tokio::io::copy_bidirectional(&mut downstream, &mut upstream).await;
        });
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" {
            if let Some(ch) = self.channels.remove(&channel_id) {
                session.channel_success(channel_id)?;
                let handler = FsSftpHandler::new(self.state.root.clone());
                russh_sftp::server::run(ch.into_stream(), handler).await;
                return Ok(());
            }
        }
        session.channel_failure(channel_id)?;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let cmd = String::from_utf8_lossy(data).into_owned();
        self.state.exec_cmds.lock().unwrap().push(cmd.clone());
        session.channel_success(channel)?;

        // 1. Prompt-driven `sudo -S -p '<PROMPT>'` simulation.
        if let Some(prompt) = extract_sudo_prompt(&cmd) {
            session.extended_data(channel, 1, prompt.as_bytes().to_vec())?;
            self.sudo_waiters.insert(
                channel,
                PendingSudo {
                    prompt,
                    cmd,
                    buf: Vec::new(),
                    attempts: 0,
                },
            );
            return Ok(());
        }

        // 2. Detached async launch: pre-write stdout/stderr in mock root and return PID.
        if cmd.contains("nohup sh -c") {
            if let Some(job_dir) = extract_async_dir(&cmd) {
                let local_dir = FsSftpHandler::new(self.state.root.clone()).resolve(&job_dir);
                let _ = std::fs::create_dir_all(&local_dir);
                let _ = std::fs::write(local_dir.join("stdout"), b"backup completed\n");
                let _ = std::fs::write(local_dir.join("stderr"), b"");
            }
            return finish_exec(session, channel, 0, b"4242\n", b"");
        }

        // 3. Detached async poll: first poll RUNNING, second poll DONE:0.
        if cmd.contains("kill -0 4242") {
            let n = self.state.async_polls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return finish_exec(session, channel, 0, b"RUNNING\n", b"");
            } else {
                return finish_exec(session, channel, 0, b"DONE:0\n", b"");
            }
        }

        // 4. Streaming line-chunk demo (split lines + interleaved stderr + partial tail).
        if cmd == "stream-demo" {
            session.data(channel, b"step 1\nste".to_vec())?;
            session.extended_data(channel, 1, b"warn A\n".to_vec())?;
            session.data(channel, b"p 2\r\n".to_vec())?;
            session.extended_data(channel, 1, b"partial-tail".to_vec())?;
            return finish_exec(session, channel, 0, b"", b"");
        }

        // 4b. Slow command for `command_timeout` verification.
        if cmd == "slow-exec" {
            return Ok(());
        }

        // 5. Trivial filesystem helpers (`mkdir -p`, `chmod`, `rm -rf`).
        if cmd.starts_with("mkdir -p")
            || cmd.starts_with("chmod ")
            || cmd.starts_with("rm -rf ")
            || cmd.starts_with("rm -f ")
        {
            return finish_exec(session, channel, 0, b"", b"");
        }

        finish_exec(session, channel, 0, b"ok\n", b"")
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(waiter) = self.sudo_waiters.get_mut(&channel) else {
            return Ok(());
        };
        waiter.buf.extend_from_slice(data);
        if let Some(nl) = waiter.buf.iter().position(|&b| b == b'\n') {
            let supplied = String::from_utf8_lossy(&waiter.buf[..nl]).to_string();
            waiter.buf.drain(..=nl);
            waiter.attempts += 1;

            if supplied == self.state.expected_sudo_pw {
                let pending = self.sudo_waiters.remove(&channel).unwrap();
                // Simulate promoting `/tmp/.crater-stage-...` -> target inside mock root.
                if let Some((stage_rel, dst_rel)) = pending.cmd.find("mv -f ").and_then(|pos| {
                    let tail = pending.cmd[pos + "mv -f ".len()..].replace("'\\''", "'");
                    let (stage, rest) = tail.strip_prefix('\'')?.split_once("' '")?;
                    let (dst, _) = rest.split_once('\'')?;
                    Some((stage.to_string(), dst.to_string()))
                }) {
                    let fs = FsSftpHandler::new(self.state.root.clone());
                    let src_p = fs.resolve(&stage_rel);
                    let dst_p = fs.resolve(&dst_rel);
                    if let Some(parent) = dst_p.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = std::fs::rename(src_p, dst_p);
                }
                let leak_err = format!("notice: echoed {}\n", self.state.expected_sudo_pw);
                finish_exec(session, channel, 0, b"uid=0(root)\n", leak_err.as_bytes())?;
            } else {
                // Re-emit prompt marker — client MUST abort immediately without hanging.
                let prompt = waiter.prompt.clone();
                session.extended_data(channel, 1, prompt.into_bytes())?;
            }
        }
        Ok(())
    }
}

struct RunningServer {
    port: u16,
    pub_key: PublicKey,
    root: PathBuf,
    exec_cmds: Arc<std::sync::Mutex<Vec<String>>>,
    _tmp: tempfile::TempDir,
    _task: tokio::task::JoinHandle<()>,
}

async fn start_mock_server() -> RunningServer {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let keypair =
        PrivateKey::random(&mut russh::keys::key::safe_rng(), Algorithm::Ed25519).unwrap();
    let pub_key = keypair.public_key().clone();

    let config = Arc::new(server::Config {
        keys: vec![keypair],
        auth_rejection_time: Duration::from_millis(10),
        ..Default::default()
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let mut srv = MockSshServer {
        state: MockState {
            root: root.clone(),
            expected_sudo_pw: "s3cret-sudo-pw".into(),
            async_polls: Arc::new(AtomicUsize::new(0)),
            exec_cmds: Arc::new(std::sync::Mutex::new(Vec::new())),
        },
    };
    let exec_cmds = srv.state.exec_cmds.clone();
    let task = tokio::spawn(async move {
        let _ = srv.run_on_socket(config, &listener).await;
    });

    RunningServer {
        port,
        pub_key,
        root,
        exec_cmds,
        _tmp: tmp,
        _task: task,
    }
}

fn pin_host_key(port: u16, key: &PublicKey, dir: &Path) -> PathBuf {
    let kh = dir.join("known_hosts");
    russh::keys::known_hosts::learn_known_hosts_path("127.0.0.1", port, key, &kh).unwrap();
    kh
}

#[tokio::test]
async fn strict_known_hosts_refuses_unknown_and_accepts_pinned() {
    let srv = start_mock_server().await;
    let d = tempfile::tempdir().unwrap();
    let empty_kh = d.path().join("empty_known_hosts");
    std::fs::write(&empty_kh, "").unwrap();

    let auth = SshAuth::Password("test-ssh-pw".into());
    let strict_opts = SshOptions {
        host_key: HostKeyPolicy::Strict {
            path: empty_kh.clone(),
        },
        ..Default::default()
    };

    // Unknown host must be rejected in Strict mode, and known_hosts stays untouched.
    let err =
        SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, strict_opts)
            .await
            .err()
            .expect("strict mode must reject unknown host");
    assert!(!err.to_string().is_empty());
    assert_eq!(std::fs::read_to_string(&empty_kh).unwrap(), "");

    // Pin the host key, then Strict mode must succeed.
    let pinned_kh = pin_host_key(srv.port, &srv.pub_key, d.path());
    let ok_opts = SshOptions {
        host_key: HostKeyPolicy::Strict { path: pinned_kh },
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, ok_opts)
        .await
        .expect("strict mode should accept pre-pinned host");
    let out = exec.run("id").await.unwrap();
    assert!(out.ok());
}

#[tokio::test]
async fn streaming_sftp_put_and_fetch_round_trips_multi_mb_binary() {
    let srv = start_mock_server().await;
    let d = tempfile::tempdir().unwrap();
    let kh = pin_host_key(srv.port, &srv.pub_key, d.path());

    let auth = SshAuth::Password("test-ssh-pw".into());
    let opts = SshOptions {
        host_key: HostKeyPolicy::Strict { path: kh },
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, opts)
        .await
        .unwrap();

    // Create a 4 MiB deterministic binary payload (non-UTF-8 bytes, larger than
    // multiple 256 KiB SFTP streaming chunks).
    let local_src = d.path().join("images.tar.gz");
    let mut payload = Vec::with_capacity(4 * 1024 * 1024);
    for i in 0..(4 * 1024 * 1024usize) {
        payload.push(((i * 31 + 17) & 0xff) as u8);
    }
    std::fs::write(&local_src, &payload).unwrap();
    let expected_sha = sha256_file(&local_src).unwrap();

    // Stream upload via SFTP.
    exec.put_file(&local_src, "/opt/assay/images.tar.gz")
        .await
        .expect("put_file over SFTP");

    // Verify remote file bytes on server side.
    let remote_backing = srv.root.join("opt").join("assay").join("images.tar.gz");
    assert_eq!(sha256_file(&remote_backing).unwrap(), expected_sha);

    // Stream download back via SFTP.
    let local_dst = d.path().join("fetched").join("images.tar.gz");
    exec.fetch_file("/opt/assay/images.tar.gz", &local_dst)
        .await
        .expect("fetch_file over SFTP");
    assert_eq!(sha256_file(&local_dst).unwrap(), expected_sha);
}

#[tokio::test]
async fn become_delivers_sudo_password_on_prompt_strips_marker_and_aborts_on_wrong_pw() {
    let srv = start_mock_server().await;
    let d = tempfile::tempdir().unwrap();
    let kh = pin_host_key(srv.port, &srv.pub_key, d.path());
    let auth = SshAuth::Password("test-ssh-pw".into());

    // 1. Correct sudo password: delivered on prompt, marker stripped, stderr redacted.
    let opts = SshOptions {
        host_key: HostKeyPolicy::Strict { path: kh.clone() },
        become_cfg: Some(BecomeConfig::root(Some("s3cret-sudo-pw".into()))),
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, opts)
        .await
        .unwrap();
    let out = exec.run("id").await.unwrap();
    assert!(out.ok());
    assert_eq!(out.stdout, "uid=0(root)\n");
    assert!(
        !out.stderr.contains("CRATER_SUDO_PROMPT_"),
        "prompt marker leaked: {}",
        out.stderr
    );
    assert!(
        !out.stderr.contains("s3cret-sudo-pw"),
        "sudo password leaked: {}",
        out.stderr
    );
    assert!(out.stderr.contains("<redacted>"));

    // 2. Wrong sudo password: must abort immediately on second prompt without leaking secret.
    let bad_opts = SshOptions {
        host_key: HostKeyPolicy::Strict { path: kh },
        become_cfg: Some(BecomeConfig::root(Some("wrong-sudo-pw".into()))),
        ..Default::default()
    };
    let bad_exec =
        SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, bad_opts)
            .await
            .unwrap();
    let err = bad_exec
        .run("id")
        .await
        .expect_err("wrong sudo password must fail");
    let msg = err.to_string();
    assert!(msg.contains("sudo"), "unexpected error: {msg}");
    assert!(!msg.contains("wrong-sudo-pw"), "password leaked: {msg}");
}

#[tokio::test]
async fn run_async_polls_until_completion_and_returns_output() {
    let srv = start_mock_server().await;
    let d = tempfile::tempdir().unwrap();
    let kh = pin_host_key(srv.port, &srv.pub_key, d.path());
    let auth = SshAuth::Password("test-ssh-pw".into());
    let opts = SshOptions {
        host_key: HostKeyPolicy::Strict { path: kh },
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, opts)
        .await
        .unwrap();

    let out = exec.run_async("samba-backup", 30, 1).await.unwrap();
    assert!(out.ok());
    assert_eq!(out.stdout, "backup completed\n");
    assert_eq!(out.stderr, "");
}

#[tokio::test]
async fn become_put_file_and_write_file_converge_ownership_to_become_user() {
    let srv = start_mock_server().await;
    let d = tempfile::tempdir().unwrap();
    let kh = pin_host_key(srv.port, &srv.pub_key, d.path());
    // Also inject UTF-8 BOM + CRLF into known_hosts to test end-to-end SSH handshake!
    let kh_body = std::fs::read_to_string(&kh).unwrap().replace('\n', "\r\n");
    let mut bom_kh = b"\xEF\xBB\xBF".to_vec();
    bom_kh.extend_from_slice(kh_body.as_bytes());
    std::fs::write(&kh, &bom_kh).unwrap();

    let auth = SshAuth::Password("test-ssh-pw".into());
    let opts = SshOptions {
        host_key: HostKeyPolicy::Strict { path: kh.clone() },
        become_cfg: Some(BecomeConfig {
            user: "deploy".into(),
            password: Some("s3cret-sudo-pw".into()),
        }),
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, opts)
        .await
        .expect("BOM known_hosts must be accepted in Strict mode");

    let local_src = d.path().join("deploy.sh");
    std::fs::write(&local_src, b"#!/bin/sh\necho ok\n").unwrap();
    exec.put_file(&local_src, "/root/secure/deploy.sh")
        .await
        .expect("become put_file");
    exec.write_file("/root/secure/inline.conf", b"token=1\n")
        .await
        .expect("become write_file");

    assert_eq!(
        std::fs::read_to_string(srv.root.join("root/secure/deploy.sh")).unwrap(),
        "#!/bin/sh\necho ok\n"
    );
    assert_eq!(
        std::fs::read_to_string(srv.root.join("root/secure/inline.conf")).unwrap(),
        "token=1\n"
    );

    let cmds = srv.exec_cmds.lock().unwrap().clone();
    let promotes: Vec<&String> = cmds
        .iter()
        .filter(|c| c.contains("mv -f") && c.contains("/tmp/.crater-stage-"))
        .collect();
    assert_eq!(promotes.len(), 2, "{cmds:?}");
    for p in promotes {
        assert!(p.contains("-u 'deploy'"), "must run as become_user: {p}");
        assert!(
            p.contains("chown \"$(id -u):$(id -g)\""),
            "must converge owner+primary group to become_user: {p}"
        );
        let chown_i = p.find("chown").unwrap();
        let mv_i = p.find("mv -f").unwrap();
        assert!(chown_i < mv_i, "must chown before mv: {p}");
    }
}

#[tokio::test]
async fn custom_host_key_policy_accepts_pinned_sha256_and_rejects_mismatch() {
    let srv = start_mock_server().await;
    let expected_fp = srv.pub_key.fingerprint(HashAlg::Sha256).to_string();
    assert!(expected_fp.starts_with("SHA256:"));

    let auth = SshAuth::Password("test-ssh-pw".into());

    // 1. Custom callback rejection surfaces the verifier error message.
    let reject_opts = SshOptions {
        host_key: HostKeyPolicy::custom(|host, port, fp| {
            anyhow::bail!("db pinned mismatch for {host}:{port}: got {fp}")
        }),
        ..Default::default()
    };
    let err =
        SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, reject_opts)
            .await
            .err()
            .expect("custom rejection must abort handshake");
    let msg = err.to_string();
    assert!(
        msg.contains("db pinned mismatch") && msg.contains(&expected_fp),
        "unexpected error: {msg}"
    );

    // 2. Custom callback matching the pinned SHA-256 fingerprint connects cleanly
    //    without touching any `known_hosts` file on disk.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen);
    let expected_port = srv.port;
    let accept_opts = SshOptions {
        host_key: HostKeyPolicy::Custom(Arc::new(move |host, port, fp| {
            seen_cb
                .lock()
                .unwrap()
                .push((host.to_string(), port, fp.to_string()));
            if host == "127.0.0.1" && port == expected_port && fp == expected_fp {
                Ok(())
            } else {
                anyhow::bail!("unexpected host key")
            }
        })),
        ..Default::default()
    };
    let exec =
        SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, accept_opts)
            .await
            .expect("matching custom fingerprint should succeed");
    let out = exec.run("id").await.unwrap();
    assert!(out.ok());
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn run_streaming_emits_real_time_stdout_stderr_and_redacts_become_secret() {
    let srv = start_mock_server().await;
    let expected_fp = srv.pub_key.fingerprint(HashAlg::Sha256).to_string();
    let auth = SshAuth::Password("test-ssh-pw".into());

    // 1. Unprivileged streaming with split chunks, CRLF, interleaved stderr, and partial tail.
    let opts = SshOptions {
        host_key: HostKeyPolicy::custom({
            let expected_fp = expected_fp.clone();
            move |_, _, fp| {
                anyhow::ensure!(fp == expected_fp, "mismatch");
                Ok(())
            }
        }),
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, opts)
        .await
        .unwrap();

    let mut streamed = Vec::new();
    let out = exec
        .run_streaming("stream-demo", &mut |stream, line| {
            streamed.push((stream, line.to_string()));
        })
        .await
        .unwrap();
    assert!(out.ok());
    assert_eq!(out.stdout, "step 1\nstep 2\r\n");
    assert_eq!(out.stderr, "warn A\npartial-tail");
    assert_eq!(
        streamed,
        vec![
            (OutputStream::Stdout, "step 1".into()),
            (OutputStream::Stderr, "warn A".into()),
            (OutputStream::Stdout, "step 2".into()),
            (OutputStream::Stderr, "partial-tail".into()),
        ]
    );

    // 2. Privileged (`become`) streaming strips prompt marker and redacts secret in callbacks.
    let become_opts = SshOptions {
        host_key: HostKeyPolicy::custom(move |_, _, fp| {
            anyhow::ensure!(fp == expected_fp, "mismatch");
            Ok(())
        }),
        become_cfg: Some(BecomeConfig::root(Some("s3cret-sudo-pw".into()))),
        ..Default::default()
    };
    let sudo_exec =
        SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, become_opts)
            .await
            .unwrap();

    let mut sudo_lines = Vec::new();
    let sudo_out = sudo_exec
        .run_streaming("id", &mut |stream, line| {
            sudo_lines.push((stream, line.to_string()));
        })
        .await
        .unwrap();
    assert!(sudo_out.ok());
    assert_eq!(
        sudo_lines,
        vec![
            (OutputStream::Stdout, "uid=0(root)".into()),
            (OutputStream::Stderr, "notice: echoed <redacted>".into()),
        ]
    );
    for (_, line) in &sudo_lines {
        assert!(!line.contains("s3cret-sudo-pw"));
        assert!(!line.contains("CRATER_SUDO_PROMPT_"));
    }
}

#[tokio::test]
async fn proxy_jump_tunnels_ssh_exec_through_bastion_server() {
    let jump_srv = start_mock_server().await;
    let target_srv = start_mock_server().await;
    let jump_fp = jump_srv.pub_key.fingerprint(HashAlg::Sha256).to_string();
    let target_fp = target_srv.pub_key.fingerprint(HashAlg::Sha256).to_string();

    let auth = SshAuth::Password("test-ssh-pw".into());
    let opts = SshOptions {
        host_key: HostKeyPolicy::custom(move |_, _, fp| {
            anyhow::ensure!(fp == target_fp, "target key mismatch");
            Ok(())
        }),
        proxy_jump: vec![SshJump {
            host: "127.0.0.1".into(),
            port: jump_srv.port,
            user: "ubuntu".into(),
            auth: auth.clone(),
            host_key: HostKeyPolicy::custom(move |_, _, fp| {
                anyhow::ensure!(fp == jump_fp, "jump key mismatch");
                Ok(())
            }),
        }],
        connect_timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };

    let exec =
        SshExecutor::connect_with_options("127.0.0.1", target_srv.port, "ubuntu", &auth, opts)
            .await
            .expect("proxyjump connect must succeed");
    let out = exec.run("hostname").await.unwrap();
    assert!(out.ok());
    assert_eq!(out.stdout, "ok\n");
    assert!(
        target_srv
            .exec_cmds
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == "hostname"),
        "target server must receive the tunneled exec command"
    );
}

#[tokio::test]
async fn command_timeout_aborts_slow_exec() {
    let srv = start_mock_server().await;
    let target_fp = srv.pub_key.fingerprint(HashAlg::Sha256).to_string();
    let auth = SshAuth::Password("test-ssh-pw".into());
    let opts = SshOptions {
        host_key: HostKeyPolicy::custom(move |_, _, fp| {
            anyhow::ensure!(fp == target_fp, "key mismatch");
            Ok(())
        }),
        command_timeout: Some(Duration::from_millis(200)),
        ..Default::default()
    };
    let exec = SshExecutor::connect_with_options("127.0.0.1", srv.port, "ubuntu", &auth, opts)
        .await
        .unwrap();
    let err = exec
        .run("slow-exec")
        .await
        .expect_err("slow-exec must hit command_timeout");
    assert!(err.to_string().contains("超时"), "unexpected error: {err}");
}
