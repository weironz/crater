//! Deployment state (D-051, Phase 1a). Two stores, by design:
//!
//! - **Per-target marker** (`/var/lib/crater/state/<task>.json`) — the AUTHORITATIVE
//!   record, written on the machine itself by `apply`, removed by `delete`. Any
//!   control machine can read it; survives control-side loss. Agentless: it's just
//!   a file the executor writes.
//! - **Control-side DB** (`TursoStore`, `~/.crater/state.db`) — an aggregate/cache
//!   of what THIS control machine has applied + a job-run history, feeding
//!   `crater task list/history` and the web UI without touching every host.
//!
//! The DB is behind the [`StateStore`] trait so it can be swapped (redb, etc.)
//! without touching call sites.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::executor::{sh_quote, Executor};

/// Where each target records what crater put on it.
pub const MARKER_DIR: &str = "/var/lib/crater/state";
/// Where per-target atomic lock directories live during `apply` / `procedure`.
pub const LOCK_DIR: &str = "/var/lib/crater/locks";
const MARKER_SEP: &str = "__CRATER_MARKER_BOUNDARY_7f9a2c__";

/// On-target deployment marker (one JSON file per task).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Marker {
    /// Task name (which recipe ran). Identifies the per-host fact.
    pub name: String,
    /// Optional deployment/grouping label (default = task name, D-052). Purely a
    /// reporting label so `task list` can distinguish independent rollouts of the
    /// same task (group A vs B); `apply`/`delete` never branch on it.
    #[serde(default)]
    pub deployment: String,
    pub version: String,
    /// What was applied: a task path, named task, or artifact ref.
    pub source: String,
    /// Unix epoch seconds when applied.
    pub applied_at: i64,
}

/// A deployment row in the control-side DB (= a marker + which host).
#[derive(Debug, Clone)]
pub struct Deployment {
    pub host: String,
    pub name: String,
    pub deployment: String,
    pub version: String,
    pub source: String,
    pub applied_at: i64,
    /// Last known drift status (D-055): "ok" | "drift" | "unknown". Set to "ok"
    /// on apply (apply runs the verify phase); refreshed by `--verify`.
    pub status: String,
    /// When `status` was last established (epoch secs; 0 = never).
    pub checked_at: i64,
}

/// One job-run history entry (apply or delete on a host) — the primary view.
#[derive(Debug, Clone)]
pub struct JobRun {
    pub ts: i64,
    pub action: String, // "apply" | "delete"
    pub task: String,
    pub deployment: String,
    pub host: String,
    pub result: String, // "ok" | "failed"
}

// ---- per-target markers (authoritative, written via the executor) -----------

/// Ensure marker/lock identifiers cannot traverse directories or break paths.
pub fn validate_marker_name(name: &str) -> crate::Result<()> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name.contains("..")
    {
        anyhow::bail!("非法的 state marker 名称 `{name}`");
    }
    Ok(())
}

/// Write the deployment marker on the target (apply success). Idempotent.
pub async fn write_marker(exec: &dyn Executor, m: &Marker) -> crate::Result<()> {
    validate_marker_name(&m.name)?;
    let q_dir = sh_quote(MARKER_DIR);
    let out = exec.run(&format!("mkdir -p {q_dir}")).await?;
    if !out.ok() {
        anyhow::bail!(
            "创建 marker 目录 {MARKER_DIR} 失败(code {}): {}",
            out.code,
            out.stderr.trim()
        );
    }
    let json = serde_json::to_vec_pretty(m)?;
    exec.write_file(&format!("{MARKER_DIR}/{}.json", m.name), &json)
        .await
}

/// Remove the marker on the target (delete success). Idempotent (`rm -f`).
pub async fn remove_marker(exec: &dyn Executor, task: &str) -> crate::Result<()> {
    validate_marker_name(task)?;
    let q_path = sh_quote(&format!("{MARKER_DIR}/{task}.json"));
    let out = exec.run(&format!("rm -f {q_path}")).await?;
    if !out.ok() {
        anyhow::bail!(
            "删除 marker {task} 失败(code {}): {}",
            out.code,
            out.stderr.trim()
        );
    }
    Ok(())
}

/// Read all markers on a target (authoritative `crater task list --host`).
///
/// Each file is framed independently so a single corrupted marker JSON is
/// logged and skipped instead of truncating the rest of the listing.
pub async fn read_markers(exec: &dyn Executor) -> crate::Result<Vec<Marker>> {
    let q_dir = sh_quote(MARKER_DIR);
    let q_sep = sh_quote(MARKER_SEP);
    let cmd = format!(
        "for f in {q_dir}/*.json; do [ -e \"$f\" ] && {{ printf '\\n%s\\n' {q_sep}; cat \"$f\"; printf '\\n'; }}; done"
    );
    let out = exec.run(&cmd).await?;
    Ok(parse_delimited_markers(&out.stdout))
}

fn parse_delimited_markers(raw: &str) -> Vec<Marker> {
    let mut markers = Vec::new();
    if raw.contains(MARKER_SEP) {
        for segment in raw.split(MARKER_SEP) {
            let trimmed = segment.trim();
            if trimmed.is_empty() {
                continue;
            }
            match serde_json::from_str::<Marker>(trimmed) {
                Ok(m) => markers.push(m),
                Err(e) => tracing::warn!("state: 跳过损坏的 marker 记录: {e}"),
            }
        }
        return markers;
    }

    // Legacy fallback for mocks/outputs that emit concatenated JSON objects.
    let de = serde_json::Deserializer::from_str(raw).into_iter::<Marker>();
    for m in de {
        match m {
            Ok(m) => markers.push(m),
            Err(e) if e.is_eof() => break,
            Err(e) => {
                tracing::warn!("state: 跳过无法解析的 marker 输出: {e}");
                break;
            }
        }
    }
    markers
}

// ---- fleet / target concurrency locks ---------------------------------------

/// Metadata written inside a lock file/directory for diagnostics & stale TTL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LockInfo {
    pub scope: String,
    pub holder: String,
    pub pid: u32,
    pub acquired_at: i64,
    /// Expiration epoch seconds (`0` = never expires unless explicitly removed).
    pub expires_at: i64,
}

impl LockInfo {
    pub fn new(scope: impl Into<String>, holder: impl Into<String>, ttl_secs: u64) -> Self {
        let now = now_epoch();
        Self {
            scope: scope.into(),
            holder: holder.into(),
            pid: std::process::id(),
            acquired_at: now,
            expires_at: if ttl_secs == 0 {
                0
            } else {
                now + ttl_secs as i64
            },
        }
    }

    pub fn is_expired(&self, now: i64) -> bool {
        self.expires_at > 0 && now >= self.expires_at
    }
}

/// Control-plane atomic file lock preventing concurrent runs against the same
/// fleet/scope from this machine (or a shared filesystem).
pub struct LocalFleetLock {
    path: std::path::PathBuf,
    info: LockInfo,
    released: bool,
}

impl LocalFleetLock {
    /// Acquire an exclusive lock at `path` with stale-lock TTL takeover.
    pub fn acquire(
        path: impl Into<std::path::PathBuf>,
        scope: &str,
        holder: &str,
        ttl_secs: u64,
    ) -> crate::Result<Self> {
        use std::io::Write;
        let path = path.into();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)?;
        }
        let info = LockInfo::new(scope, holder, ttl_secs);
        let body = serde_json::to_vec_pretty(&info)?;

        for attempt in 0..2 {
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
            {
                Ok(mut f) => {
                    f.write_all(&body)?;
                    f.sync_all()?;
                    return Ok(Self {
                        path,
                        info,
                        released: false,
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let existing = std::fs::read_to_string(&path)
                        .ok()
                        .and_then(|s| serde_json::from_str::<LockInfo>(&s).ok());
                    let now = now_epoch();
                    if attempt == 0 && existing.as_ref().is_some_and(|i| i.is_expired(now)) {
                        tracing::warn!(
                            "state: 接管过期的本地锁 {} (holder={:?})",
                            path.display(),
                            existing.as_ref().map(|i| i.holder.as_str())
                        );
                        let _ = std::fs::remove_file(&path);
                        continue;
                    }
                    let detail = existing
                        .map(|i| {
                            format!(
                                "holder={}, pid={}, acquired_at={}",
                                i.holder,
                                i.pid,
                                fmt_epoch(i.acquired_at)
                            )
                        })
                        .unwrap_or_else(|| "holder=unknown".to_string());
                    anyhow::bail!("机群锁 {} 已被占用 ({detail})", path.display());
                }
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("获取机群锁 {} 失败", path.display())
    }

    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn release(mut self) -> crate::Result<()> {
        self.released = true;
        match std::fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}

impl Drop for LocalFleetLock {
    fn drop(&mut self) {
        if !self.released {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Target-side atomic lock backed by `mkdir` (POSIX-atomic across local FS & SSH).
pub struct RemoteHostLock {
    dir: String,
    info: LockInfo,
}

impl RemoteHostLock {
    pub async fn acquire(
        exec: &dyn Executor,
        scope: &str,
        holder: &str,
        ttl_secs: u64,
    ) -> crate::Result<Self> {
        validate_marker_name(scope)?;
        let dir = format!("{LOCK_DIR}/{scope}");
        let q_parent = sh_quote(LOCK_DIR);
        let q_dir = sh_quote(&dir);
        let q_meta = sh_quote(&format!("{dir}/owner.json"));
        let info = LockInfo::new(scope, holder, ttl_secs);
        let now = now_epoch();

        for attempt in 0..2 {
            let out = exec
                .run(&format!("mkdir -p {q_parent} && mkdir {q_dir}"))
                .await?;
            if out.ok() {
                let json = serde_json::to_vec_pretty(&info)?;
                exec.write_file(&format!("{dir}/owner.json"), &json).await?;
                return Ok(Self { dir, info });
            }
            let existing = exec
                .run(&format!("cat {q_meta} 2>/dev/null || true"))
                .await
                .ok()
                .and_then(|o| serde_json::from_str::<LockInfo>(o.stdout.trim()).ok());
            if attempt == 0 && existing.as_ref().is_some_and(|i| i.is_expired(now)) {
                let _ = exec.run(&format!("rm -rf {q_dir}")).await;
                continue;
            }
            let detail = existing
                .map(|i| format!("holder={}, pid={}", i.holder, i.pid))
                .unwrap_or_else(|| out.stderr.trim().to_string());
            anyhow::bail!("目标机锁 {dir} 已被占用 ({detail})");
        }
        anyhow::bail!("获取目标机锁 {dir} 失败")
    }

    pub fn info(&self) -> &LockInfo {
        &self.info
    }

    pub async fn release(self, exec: &dyn Executor) -> crate::Result<()> {
        let q_dir = sh_quote(&self.dir);
        let out = exec.run(&format!("rm -rf {q_dir}")).await?;
        if !out.ok() {
            anyhow::bail!(
                "释放目标机锁 {} 失败(code {}): {}",
                self.dir,
                out.code,
                out.stderr.trim()
            );
        }
        Ok(())
    }
}

// ---- control-side aggregate DB ----------------------------------------------

/// Aggregate/cache + history store (swappable). Async to match the DB backend.
#[async_trait]
pub trait StateStore {
    async fn record_apply(&self, host: &str, m: &Marker) -> crate::Result<()>;
    async fn record_delete(&self, host: &str, task: &str, ts: i64) -> crate::Result<()>;
    /// Update a deployment's drift status (D-055), set by `--verify`. `ok`:
    /// Some(true)=ok, Some(false)=drift, None=unknown. No-op if the row is
    /// absent (the deployment was applied from another control machine).
    async fn record_verify(
        &self,
        host: &str,
        task: &str,
        ok: Option<bool>,
        checked_at: i64,
    ) -> crate::Result<()>;
    async fn list_deployments(&self) -> crate::Result<Vec<Deployment>>;
    async fn history(&self, limit: usize) -> crate::Result<Vec<JobRun>>;
}

/// Turso (pure-Rust SQLite) implementation, `~/.crater/state.db`.
#[cfg(feature = "state-turso")]
pub struct TursoStore {
    db: turso::Database,
}

#[cfg(feature = "state-turso")]
impl TursoStore {
    /// Open (creating if needed) the control-side state DB and ensure schema.
    /// Runs `init()` (a write) — use only from writers / startup, not from the
    /// read-only UI handlers (concurrent CREATE TABLE → "database is locked").
    pub async fn open() -> crate::Result<Self> {
        let store = Self::open_inner().await?;
        store.init().await?;
        Ok(store)
    }

    /// Open for **reads only** — does NOT run `init()`. Safe to call per request
    /// from concurrent UI handlers (no write lock). Assumes the schema already
    /// exists (created by `open()` at `serve()` startup or by a writer, D-056).
    pub async fn open_read() -> crate::Result<Self> {
        Self::open_inner().await
    }

    async fn open_inner() -> crate::Result<Self> {
        let dir = crate::crater_home();
        std::fs::create_dir_all(&dir)?;
        let path = dir.join("state.db");
        let db = turso::Builder::new_local(path.to_str().unwrap())
            .build()
            .await
            .map_err(|e| anyhow::anyhow!("open state db: {e}"))?;
        Ok(Self { db })
    }

    async fn init(&self) -> crate::Result<()> {
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("db connect: {e}"))?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS deployments(
                 host TEXT NOT NULL,
                 task TEXT NOT NULL,
                 deployment TEXT NOT NULL,
                 version TEXT NOT NULL,
                 source TEXT NOT NULL,
                 applied_at INTEGER NOT NULL,
                 status TEXT NOT NULL DEFAULT 'unknown',
                 checked_at INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY(host, task)
             );
             CREATE TABLE IF NOT EXISTS job_runs(
                 ts INTEGER NOT NULL,
                 action TEXT NOT NULL,
                 task TEXT NOT NULL,
                 deployment TEXT NOT NULL,
                 host TEXT NOT NULL,
                 result TEXT NOT NULL
             );",
        )
        .await
        .map_err(|e| anyhow::anyhow!("init schema: {e}"))?;
        Ok(())
    }
}

#[cfg(feature = "state-turso")]
#[async_trait]
impl StateStore for TursoStore {
    async fn record_apply(&self, host: &str, m: &Marker) -> crate::Result<()> {
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("db connect: {e}"))?;
        // apply runs the verify phase, so a successful apply ⇒ status ok.
        conn.execute(
            "INSERT INTO deployments(host, task, deployment, version, source, applied_at, status, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'ok', ?6)
             ON CONFLICT(host, task) DO UPDATE SET
                 deployment=excluded.deployment, version=excluded.version,
                 source=excluded.source, applied_at=excluded.applied_at,
                 status='ok', checked_at=excluded.applied_at",
            (host, m.name.clone(), m.deployment.clone(), m.version.clone(), m.source.clone(), m.applied_at),
        )
        .await
        .map_err(|e| anyhow::anyhow!("record apply: {e}"))?;
        conn.execute(
            "INSERT INTO job_runs(ts, action, task, deployment, host, result) VALUES (?1, 'apply', ?2, ?3, ?4, 'ok')",
            (m.applied_at, m.name.clone(), m.deployment.clone(), host),
        )
        .await
        .map_err(|e| anyhow::anyhow!("record job: {e}"))?;
        Ok(())
    }

    async fn record_delete(&self, host: &str, task: &str, ts: i64) -> crate::Result<()> {
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("db connect: {e}"))?;
        conn.execute(
            "DELETE FROM deployments WHERE host=?1 AND task=?2",
            (host, task),
        )
        .await
        .map_err(|e| anyhow::anyhow!("record delete: {e}"))?;
        conn.execute(
            "INSERT INTO job_runs(ts, action, task, deployment, host, result) VALUES (?1, 'delete', ?2, ?2, ?3, 'ok')",
            (ts, task, host),
        )
        .await
        .map_err(|e| anyhow::anyhow!("record job: {e}"))?;
        Ok(())
    }

    async fn record_verify(
        &self,
        host: &str,
        task: &str,
        ok: Option<bool>,
        checked_at: i64,
    ) -> crate::Result<()> {
        let status = match ok {
            Some(true) => "ok",
            Some(false) => "drift",
            None => "unknown",
        };
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("db connect: {e}"))?;
        conn.execute(
            "UPDATE deployments SET status=?1, checked_at=?2 WHERE host=?3 AND task=?4",
            (status, checked_at, host, task),
        )
        .await
        .map_err(|e| anyhow::anyhow!("record verify: {e}"))?;
        Ok(())
    }

    async fn list_deployments(&self) -> crate::Result<Vec<Deployment>> {
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("db connect: {e}"))?;
        let mut rows = conn
            .query(
                "SELECT host, task, deployment, version, source, applied_at, status, checked_at
                 FROM deployments ORDER BY host, task",
                (),
            )
            .await
            .map_err(|e| anyhow::anyhow!("list deployments: {e}"))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await.map_err(|e| anyhow::anyhow!("row: {e}"))? {
            out.push(Deployment {
                host: r
                    .get::<String>(0)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                name: r
                    .get::<String>(1)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                deployment: r
                    .get::<String>(2)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                version: r
                    .get::<String>(3)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                source: r
                    .get::<String>(4)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                applied_at: r.get::<i64>(5).map_err(|e| anyhow::anyhow!("col: {e}"))?,
                status: r
                    .get::<String>(6)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                checked_at: r.get::<i64>(7).map_err(|e| anyhow::anyhow!("col: {e}"))?,
            });
        }
        Ok(out)
    }

    async fn history(&self, limit: usize) -> crate::Result<Vec<JobRun>> {
        let conn = self
            .db
            .connect()
            .map_err(|e| anyhow::anyhow!("db connect: {e}"))?;
        let mut rows = conn
            .query(
                "SELECT ts, action, task, deployment, host, result FROM job_runs
                 ORDER BY ts DESC LIMIT ?1",
                (limit as i64,),
            )
            .await
            .map_err(|e| anyhow::anyhow!("history: {e}"))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next().await.map_err(|e| anyhow::anyhow!("row: {e}"))? {
            out.push(JobRun {
                ts: r.get::<i64>(0).map_err(|e| anyhow::anyhow!("col: {e}"))?,
                action: r
                    .get::<String>(1)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                task: r
                    .get::<String>(2)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                deployment: r
                    .get::<String>(3)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                host: r
                    .get::<String>(4)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
                result: r
                    .get::<String>(5)
                    .map_err(|e| anyhow::anyhow!("col: {e}"))?,
            });
        }
        Ok(out)
    }
}

/// Current Unix epoch seconds.
pub fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Format epoch seconds as `YYYY-MM-DD HH:MM:SS` (UTC), no chrono dependency
/// (Howard Hinnant's civil-from-days).
pub fn fmt_epoch(secs: i64) -> String {
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, mi, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    format!("{year:04}-{m:02}-{d:02} {h:02}:{mi:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::executor::CmdOutput;
    use std::sync::Mutex;

    struct FakeExec {
        cmds: Mutex<Vec<String>>,
        fail_mkdir: Mutex<bool>,
        owner_json: Mutex<String>,
    }

    #[async_trait]
    impl Executor for FakeExec {
        async fn run(&self, cmd: &str) -> crate::Result<CmdOutput> {
            self.cmds.lock().unwrap().push(cmd.to_string());
            if cmd.contains("&& mkdir ") {
                let mut fail = self.fail_mkdir.lock().unwrap();
                if *fail {
                    *fail = false;
                    return Ok(CmdOutput {
                        code: 1,
                        stdout: String::new(),
                        stderr: "File exists".into(),
                    });
                }
            }
            if cmd.contains("cat ") && cmd.contains("owner.json") {
                return Ok(CmdOutput {
                    code: 0,
                    stdout: self.owner_json.lock().unwrap().clone(),
                    stderr: String::new(),
                });
            }
            Ok(CmdOutput {
                code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        }

        async fn write_file(&self, _path: &str, content: &[u8]) -> crate::Result<()> {
            *self.owner_json.lock().unwrap() = String::from_utf8_lossy(content).into_owned();
            Ok(())
        }
    }

    #[test]
    fn validate_marker_name_rejects_traversal_and_separators() {
        assert!(validate_marker_name("k8s-core").is_ok());
        assert!(validate_marker_name("app.v1_prod").is_ok());
        for bad in ["", ".", "..", "../etc", "a/b", "a\\b", "foo..bar"] {
            assert!(validate_marker_name(bad).is_err(), "should reject `{bad}`");
        }
    }

    #[test]
    fn parse_delimited_markers_skips_corrupt_entry_and_keeps_valid_ones() {
        let good1 = r#"{"name":"a","deployment":"a","version":"1","source":"s","applied_at":1}"#;
        let bad = r#"{"name":"broken", not-json"#;
        let good2 = r#"{"name":"b","deployment":"b","version":"2","source":"s","applied_at":2}"#;
        let raw = format!("\n{MARKER_SEP}\n{good1}\n{MARKER_SEP}\n{bad}\n{MARKER_SEP}\n{good2}\n");
        let parsed = parse_delimited_markers(&raw);
        let names: Vec<_> = parsed.into_iter().map(|m| m.name).collect();
        assert_eq!(names, vec!["a", "b"]);
    }

    #[tokio::test]
    async fn remove_marker_quotes_path_safely() {
        let exec = FakeExec {
            cmds: Mutex::new(Vec::new()),
            fail_mkdir: Mutex::new(false),
            owner_json: Mutex::new(String::new()),
        };
        remove_marker(&exec, "my'task").await.unwrap();
        let cmds = exec.cmds.lock().unwrap();
        assert!(cmds[0].contains("'"), "must shell-quote path: {}", cmds[0]);
        assert!(cmds[0].contains("my'\\''task.json"), "{}", cmds[0]);
    }

    #[test]
    fn local_fleet_lock_enforces_exclusion_stale_takeover_and_drop_release() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("fleet.lock");

        let lock1 = LocalFleetLock::acquire(&path, "prod", "ci-1", 60).unwrap();
        assert!(LocalFleetLock::acquire(&path, "prod", "ci-2", 60).is_err());
        drop(lock1);
        assert!(!path.exists());

        // Write an expired lock and ensure acquire takes it over cleanly.
        let expired = LockInfo {
            scope: "prod".into(),
            holder: "dead-ci".into(),
            pid: 99999,
            acquired_at: 10,
            expires_at: 20,
        };
        std::fs::write(&path, serde_json::to_vec(&expired).unwrap()).unwrap();
        let lock2 = LocalFleetLock::acquire(&path, "prod", "ci-3", 60).unwrap();
        assert_eq!(lock2.info().holder, "ci-3");
        lock2.release().unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn remote_host_lock_takes_over_expired_lock_and_releases() {
        let expired = LockInfo {
            scope: "prod".into(),
            holder: "stale".into(),
            pid: 1,
            acquired_at: 1,
            expires_at: 2,
        };
        let exec = FakeExec {
            cmds: Mutex::new(Vec::new()),
            fail_mkdir: Mutex::new(true),
            owner_json: Mutex::new(serde_json::to_string(&expired).unwrap()),
        };
        let lock = RemoteHostLock::acquire(&exec, "prod", "runner-2", 120)
            .await
            .unwrap();
        assert_eq!(lock.info().holder, "runner-2");
        lock.release(&exec).await.unwrap();
        assert!(exec
            .cmds
            .lock()
            .unwrap()
            .iter()
            .any(|c| c.contains("rm -rf")));
    }
}
