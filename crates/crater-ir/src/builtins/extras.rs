//! High-frequency system builtin resource types closing the practical gap with
//! Ansible:
//! - `symlink`     : idempotent POSIX symbolic links
//! - `blockinfile` : marker-delimited managed configuration blocks
//! - `hosts_entry` : managed `/etc/hosts` entries
//! - `repo`        : apt / yum package repository sources (+ optional GPG key)
//! - `firewall`    : ufw / firewalld / nftables port rules
//! - `sync_dir`    : recursive directory synchronization (rsync or tar fallback)

use anyhow::Result;

use crate::builtins::file::run_ok;
use crate::eval::{ResolvedArgs, Yaml};
use crate::verbs::*;

fn arg_list(args: &ResolvedArgs, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        Some(Yaml::Sequence(items)) => Ok(items
            .iter()
            .filter_map(|v| match v {
                Yaml::String(s) => Some(s.clone()),
                Yaml::Number(n) => Some(n.to_string()),
                Yaml::Bool(b) => Some(b.to_string()),
                _ => None,
            })
            .collect()),
        Some(Yaml::String(s)) => Ok(s.split_whitespace().map(str::to_string).collect()),
        _ => anyhow::bail!("缺少列表参数 `{key}`"),
    }
}

fn arg_int(args: &ResolvedArgs, key: &str) -> Result<i64> {
    match args.get(key) {
        Some(Yaml::Number(n)) => n
            .as_i64()
            .ok_or_else(|| anyhow::anyhow!("参数 `{key}` 必须是整数")),
        Some(Yaml::String(s)) => s
            .trim()
            .parse::<i64>()
            .map_err(|_| anyhow::anyhow!("参数 `{key}` 必须是整数")),
        _ => anyhow::bail!("缺少整数参数 `{key}`"),
    }
}

// ---------------------------------------------------------------------------
// symlink
// ---------------------------------------------------------------------------

pub struct Symlink;

impl ResourceType for Symlink {
    fn name(&self) -> &'static str {
        "symlink"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let path = arg_str(args, "path")?;
        let probe_cmd = if ctx.is_windows() {
            crate::os_shell::ps_symlink_observe(path)
        } else {
            format!(
                "if [ -L {p} ]; then printf 'link\\t'; readlink {p}; elif [ -e {p} ]; then echo 'exists'; else exit 1; fi",
                p = sh(path)
            )
        };
        let (code, out) = ctx.probe(&probe_cmd)?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        let s = out.trim_end_matches(['\r', '\n']);
        if let Some(target) = s.strip_prefix("link\t") {
            Ok(Observed::present([
                ("kind", "symlink".into()),
                ("target", target.to_string()),
            ]))
        } else {
            Ok(Observed::present([("kind", "other".into())]))
        }
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") == "present";
        if !want_present {
            return if input.observed.present {
                Change::Destroy
            } else {
                Change::Ok
            };
        }
        let want_target = arg_str_opt(input.args, "target").unwrap_or_default();
        if !input.observed.present {
            return Change::Create(vec![FieldDiff::set("target", want_target)]);
        }
        if input.observed.get("kind") != Some("symlink") {
            return Change::Update(vec![FieldDiff::change(
                "kind",
                input.observed.get("kind").unwrap_or("other"),
                "symlink",
            )]);
        }
        let got = input.observed.get("target").unwrap_or_default();
        if got != want_target {
            Change::Update(vec![FieldDiff::change("target", got, want_target)])
        } else {
            Change::Ok
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _change: &Change) -> Result<Outcome> {
        let path = arg_str(args, "path")?;
        let want_present = arg_str_opt(args, "state").unwrap_or("present") == "present";
        if ctx.is_windows() {
            let target = if want_present {
                arg_str(args, "target")?
            } else {
                ""
            };
            let force = arg_bool(args, "force").unwrap_or(true);
            run_ok(
                ctx,
                &crate::os_shell::ps_symlink_apply(path, target, want_present, force),
            )?;
            return Ok(Outcome::Changed);
        }
        if !want_present {
            run_ok(ctx, &format!("rm -f {}", sh(path)))?;
            return Ok(Outcome::Changed);
        }
        let target = arg_str(args, "target")?;
        let force = arg_bool(args, "force").unwrap_or(true);
        let cmd = if force {
            format!(
                "mkdir -p \"$(dirname {p})\" && ln -sfn {t} {p}",
                p = sh(path),
                t = sh(target)
            )
        } else {
            format!(
                "mkdir -p \"$(dirname {p})\" && ln -s {t} {p}",
                p = sh(path),
                t = sh(target)
            )
        };
        run_ok(ctx, &cmd)?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        run_ok(ctx, &format!("rm -f {}", sh(arg_str(args, "path")?)))?;
        Ok(Outcome::Changed)
    }
}

// ---------------------------------------------------------------------------
// blockinfile
// ---------------------------------------------------------------------------

pub struct BlockInFile;

fn block_markers(marker: &str) -> (String, String) {
    (format!("# BEGIN {marker}"), format!("# END {marker}"))
}

/// Command that prints a text file (exit ≠ 0 when missing): POSIX `cat`, or a
/// shell-neutral encoded PowerShell read on Windows targets (works whether the
/// remote OpenSSH default shell is `cmd.exe` or PowerShell).
fn read_file_cmd(ctx: &dyn Ctx, path: &str) -> String {
    if ctx.is_windows() {
        crate::os_shell::ps_exec(&crate::os_shell::ps_read_file(path))
    } else {
        format!("cat {}", sh(path))
    }
}

fn extract_block(content: &str, begin: &str, end: &str) -> Option<String> {
    let mut inside = false;
    let mut lines = Vec::new();
    for line in content.lines() {
        if line == begin {
            inside = true;
            lines.clear();
            continue;
        }
        if inside && line == end {
            return Some(lines.join("\n"));
        }
        if inside {
            lines.push(line);
        }
    }
    None
}

impl ResourceType for BlockInFile {
    fn name(&self) -> &'static str {
        "blockinfile"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let path = arg_str(args, "path")?;
        let marker = arg_str_opt(args, "marker").unwrap_or("CRATER MANAGED BLOCK");
        let (begin, end) = block_markers(marker);
        let (code, out) = ctx.probe(&read_file_cmd(ctx, path))?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        match extract_block(&out, &begin, &end) {
            Some(block) => Ok(Observed::present([
                ("block_present", "true".into()),
                ("block", block),
            ])),
            None => Ok(Observed::present([("block_present", "false".into())])),
        }
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") == "present";
        let has_block = input.observed.get("block_present") == Some("true");
        if !want_present {
            return if has_block {
                Change::Destroy
            } else {
                Change::Ok
            };
        }
        let want = arg_str_opt(input.args, "block")
            .unwrap_or_default()
            .trim_end_matches('\n');
        if !input.observed.present {
            return if arg_bool(input.args, "create").unwrap_or(false) {
                Change::Create(vec![FieldDiff::set("block", want)])
            } else {
                Change::Unknown("目标文件不存在且未设置 create: true".into())
            };
        }
        if !has_block {
            return Change::Update(vec![FieldDiff::set("block", want)]);
        }
        let got = input.observed.get("block").unwrap_or_default();
        if got != want {
            Change::Update(vec![FieldDiff::change("block", got, want)])
        } else {
            Change::Ok
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _change: &Change) -> Result<Outcome> {
        let path = arg_str(args, "path")?;
        let marker = arg_str_opt(args, "marker").unwrap_or("CRATER MANAGED BLOCK");
        let (begin, end) = block_markers(marker);
        let want_present = arg_str_opt(args, "state").unwrap_or("present") == "present";

        let existing = match ctx.probe(&read_file_cmd(ctx, path))? {
            (0, s) => s,
            _ if want_present && arg_bool(args, "create").unwrap_or(false) => String::new(),
            _ if !want_present => return Ok(Outcome::Ok),
            _ => anyhow::bail!("blockinfile 目标文件 {path} 不存在（可设置 create: true）"),
        };

        let mut kept: Vec<&str> = Vec::new();
        let mut skipping = false;
        for line in existing.lines() {
            if line == begin {
                skipping = true;
                continue;
            }
            if skipping && line == end {
                skipping = false;
                continue;
            }
            if !skipping {
                kept.push(line);
            }
        }
        let mut next = kept.join("\n");
        if want_present {
            let block = arg_str_opt(args, "block")
                .unwrap_or_default()
                .trim_end_matches('\n');
            if !next.is_empty() {
                next.push('\n');
            }
            next.push_str(&begin);
            next.push('\n');
            if !block.is_empty() {
                next.push_str(block);
                next.push('\n');
            }
            next.push_str(&end);
            next.push('\n');
        } else if !next.is_empty() {
            next.push('\n');
        }
        if ctx.is_windows() {
            // Windows text files (notably `hosts`) are CRLF.
            next = next.replace('\n', "\r\n");
        }
        crate::builtins::copy::write_validated_file(ctx, path, &next, args)?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if obs.get("block_present") != Some("true") {
            return Ok(Outcome::Ok);
        }
        let mut a = args.clone();
        a.insert("state".into(), crate::eval::Yaml::from("absent"));
        self.apply(ctx, &a, &Change::Destroy)
    }
}

// ---------------------------------------------------------------------------
// hosts_entry
// ---------------------------------------------------------------------------

pub struct HostsEntry;

const POSIX_HOSTS_PATH: &str = "/etc/hosts";
const WINDOWS_HOSTS_PATH: &str = "C:\\Windows\\System32\\drivers\\etc\\hosts";

fn hosts_path(ctx: &dyn Ctx) -> &'static str {
    if ctx.is_windows() {
        WINDOWS_HOSTS_PATH
    } else {
        POSIX_HOSTS_PATH
    }
}

fn hosts_line(args: &ResolvedArgs) -> Result<String> {
    let ip = arg_str(args, "ip")?;
    let hostnames = arg_list(args, "hostnames")?;
    if hostnames.is_empty() {
        anyhow::bail!("hosts_entry 缺少 hostnames");
    }
    Ok(format!("{ip} {}", hostnames.join(" ")))
}

impl ResourceType for HostsEntry {
    fn name(&self) -> &'static str {
        "hosts_entry"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let marker = format!("crater:hosts:{}", arg_str(args, "ip")?);
        let mut a = ResolvedArgs::new();
        a.insert("path".into(), crate::eval::Yaml::from(hosts_path(ctx)));
        a.insert("marker".into(), crate::eval::Yaml::from(marker));
        BlockInFile.observe(ctx, &a)
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") == "present";
        if !want_present {
            return if input.observed.get("block_present") == Some("true") {
                Change::Destroy
            } else {
                Change::Ok
            };
        }
        let want = hosts_line(input.args).unwrap_or_default();
        let got = input.observed.get("block").unwrap_or_default();
        if input.observed.get("block_present") != Some("true") {
            Change::Create(vec![FieldDiff::set("entry", want)])
        } else if got != want {
            Change::Update(vec![FieldDiff::change("entry", got, want)])
        } else {
            Change::Ok
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, change: &Change) -> Result<Outcome> {
        let marker = format!("crater:hosts:{}", arg_str(args, "ip")?);
        let mut a = ResolvedArgs::new();
        a.insert("path".into(), crate::eval::Yaml::from(hosts_path(ctx)));
        a.insert("marker".into(), crate::eval::Yaml::from(marker));
        a.insert("create".into(), crate::eval::Yaml::from(true));
        if let Some(st) = arg_str_opt(args, "state") {
            a.insert("state".into(), crate::eval::Yaml::from(st));
        }
        if arg_str_opt(args, "state").unwrap_or("present") == "present" {
            a.insert("block".into(), crate::eval::Yaml::from(hosts_line(args)?));
        }
        BlockInFile.apply(ctx, &a, change)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        let marker = format!("crater:hosts:{}", arg_str(args, "ip")?);
        let mut a = ResolvedArgs::new();
        a.insert("path".into(), crate::eval::Yaml::from(hosts_path(ctx)));
        a.insert("marker".into(), crate::eval::Yaml::from(marker));
        BlockInFile.destroy(ctx, &a, obs)
    }
}

// ---------------------------------------------------------------------------
// repo (apt / yum repository source + optional GPG key)
// ---------------------------------------------------------------------------

pub struct Repo;

fn repo_file_path(kind: &str, name: &str) -> String {
    if kind == "rhel" || kind == "yum" {
        format!("/etc/yum.repos.d/{name}.repo")
    } else {
        format!("/etc/apt/sources.list.d/{name}.list")
    }
}

fn detect_repo_kind(ctx: &dyn Ctx, args: &ResolvedArgs) -> String {
    match arg_str_opt(args, "kind").unwrap_or("auto") {
        "apt" | "debian" => "apt".into(),
        "yum" | "dnf" | "rhel" => "yum".into(),
        _ => match ctx.probe("command -v apt-get >/dev/null 2>&1 && echo apt || echo yum") {
            Ok((0, s)) if s.trim() == "apt" => "apt".into(),
            _ => "yum".into(),
        },
    }
}

impl ResourceType for Repo {
    fn name(&self) -> &'static str {
        "repo"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let name = arg_str(args, "name")?;
        let kind = detect_repo_kind(ctx, args);
        let path = repo_file_path(&kind, name);
        let (code, out) = ctx.probe(&format!("cat {}", sh(&path)))?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        Ok(Observed::present([
            ("kind", kind),
            ("path", path),
            ("content", out.trim().to_string()),
        ]))
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") == "present";
        if !want_present {
            return if input.observed.present {
                Change::Destroy
            } else {
                Change::Ok
            };
        }
        let want = arg_str_opt(input.args, "content")
            .unwrap_or_default()
            .trim();
        if !input.observed.present {
            Change::Create(vec![FieldDiff::set("content", want)])
        } else {
            let got = input.observed.get("content").unwrap_or_default();
            if got != want {
                Change::Update(vec![FieldDiff::change("content", got, want)])
            } else {
                Change::Ok
            }
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _change: &Change) -> Result<Outcome> {
        let name = arg_str(args, "name")?;
        let kind = detect_repo_kind(ctx, args);
        let path = repo_file_path(&kind, name);
        let want_present = arg_str_opt(args, "state").unwrap_or("present") == "present";
        if !want_present {
            run_ok(ctx, &format!("rm -f {}", sh(&path)))?;
            return Ok(Outcome::Changed);
        }
        if let Some(gpg_url) = arg_str_opt(args, "gpg_key") {
            if kind == "apt" {
                let key_path = format!("/etc/apt/keyrings/{name}.gpg");
                run_ok(
                    ctx,
                    &format!(
                        "mkdir -p /etc/apt/keyrings && curl -fsSL {} -o {}",
                        sh(gpg_url),
                        sh(&key_path)
                    ),
                )?;
            } else {
                run_ok(ctx, &format!("rpm --import {}", sh(gpg_url)))?;
            }
        }
        let content = format!("{}\n", arg_str(args, "content")?.trim_end_matches('\n'));
        ctx.write_file(&path, &content)?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        let kind = obs
            .get("kind")
            .map(str::to_string)
            .unwrap_or_else(|| detect_repo_kind(ctx, args));
        let path = repo_file_path(&kind, arg_str(args, "name")?);
        run_ok(ctx, &format!("rm -f {}", sh(&path)))?;
        Ok(Outcome::Changed)
    }
}

// ---------------------------------------------------------------------------
// firewall (ufw / firewalld)
// ---------------------------------------------------------------------------

pub struct Firewall;

fn firewall_backend(ctx: &dyn Ctx, args: &ResolvedArgs) -> String {
    match arg_str_opt(args, "backend").unwrap_or("auto") {
        "ufw" => "ufw".into(),
        "firewalld" => "firewalld".into(),
        _ => match ctx.probe("if command -v ufw >/dev/null 2>&1; then echo ufw; elif command -v firewall-cmd >/dev/null 2>&1; then echo firewalld; else echo none; fi") {
            Ok((0, s)) => s.trim().to_string(),
            _ => "none".into(),
        },
    }
}

impl ResourceType for Firewall {
    fn name(&self) -> &'static str {
        "firewall"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let port = arg_int(args, "port")?;
        let proto = arg_str_opt(args, "proto").unwrap_or("tcp");
        let action = arg_str_opt(args, "action").unwrap_or("allow");
        if ctx.is_windows() {
            let (code, _) =
                ctx.probe(&crate::os_shell::ps_firewall_observe(port, proto, action))?;
            return if code == 0 {
                Ok(Observed::present([
                    ("backend", "windows".into()),
                    ("port", format!("{port}/{proto}")),
                ]))
            } else {
                let mut obs = Observed::absent();
                obs.fields.insert("backend".into(), "windows".into());
                Ok(obs)
            };
        }
        let backend = firewall_backend(ctx, args);
        let probe_cmd = match backend.as_str() {
            "ufw" => format!("ufw status | grep -qE '\\b{port}/{proto}\\b'"),
            "firewalld" => format!("firewall-cmd --query-port={port}/{proto}"),
            _ => return Ok(Observed::default()),
        };
        let (code, _) = ctx.probe(&probe_cmd)?;
        if code == 0 {
            Ok(Observed::present([
                ("backend", backend),
                ("port", format!("{port}/{proto}")),
            ]))
        } else {
            let mut obs = Observed::absent();
            obs.fields.insert("backend".into(), backend);
            Ok(obs)
        }
    }

    fn diff(&self, input: &DiffInput) -> Change {
        if input.observed.get("backend") == Some("none") {
            return Change::Unknown("目标机未检测到 ufw 或 firewalld".into());
        }
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") == "present";
        if want_present {
            if input.observed.present {
                Change::Ok
            } else {
                let port = arg_int(input.args, "port").unwrap_or(0);
                let proto = arg_str_opt(input.args, "proto").unwrap_or("tcp");
                Change::Create(vec![FieldDiff::set("rule", format!("{port}/{proto}"))])
            }
        } else if input.observed.present {
            Change::Destroy
        } else {
            Change::Ok
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _change: &Change) -> Result<Outcome> {
        let port = arg_int(args, "port")?;
        let proto = arg_str_opt(args, "proto").unwrap_or("tcp");
        let action = arg_str_opt(args, "action").unwrap_or("allow");
        let want_present = arg_str_opt(args, "state").unwrap_or("present") == "present";
        if ctx.is_windows() {
            run_ok(
                ctx,
                &crate::os_shell::ps_firewall_apply(port, proto, action, want_present),
            )?;
            return Ok(Outcome::Changed);
        }
        let backend = firewall_backend(ctx, args);
        let cmd = match (backend.as_str(), want_present) {
            ("ufw", true) => {
                if let Some(src) = arg_str_opt(args, "source") {
                    format!(
                        "ufw {action} from {} to any port {port} proto {proto}",
                        sh(src)
                    )
                } else {
                    format!("ufw {action} {port}/{proto}")
                }
            }
            ("ufw", false) => format!("ufw --force delete {action} {port}/{proto}"),
            ("firewalld", true) => {
                format!(
                    "firewall-cmd --permanent --add-port={port}/{proto} && firewall-cmd --reload"
                )
            }
            ("firewalld", false) => {
                format!("firewall-cmd --permanent --remove-port={port}/{proto} && firewall-cmd --reload")
            }
            _ => anyhow::bail!("目标机不支持 firewall 管理（未检测到 ufw / firewalld）"),
        };
        run_ok(ctx, &cmd)?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        let mut a = args.clone();
        a.insert("state".into(), crate::eval::Yaml::from("absent"));
        self.apply(ctx, &a, &Change::Destroy)
    }
}

// ---------------------------------------------------------------------------
// sync_dir
// ---------------------------------------------------------------------------

pub struct SyncDir;

impl ResourceType for SyncDir {
    fn name(&self) -> &'static str {
        "sync_dir"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let dest = arg_str(args, "dest")?;
        let probe_cmd = if ctx.is_windows() {
            crate::os_shell::ps_exec(&crate::os_shell::ps_dir_exists(dest))
        } else {
            format!("test -d {}", sh(dest))
        };
        let (code, _) = ctx.probe(&probe_cmd)?;
        if code == 0 {
            Ok(Observed::present([("dest", dest.to_string())]))
        } else {
            Ok(Observed::absent())
        }
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let dest = arg_str_opt(input.args, "dest").unwrap_or_default();
        if !input.observed.present {
            Change::Create(vec![FieldDiff::set("dest", dest)])
        } else {
            Change::Unknown("目录同步将在 apply 期间执行增量比对".into())
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _change: &Change) -> Result<Outcome> {
        let src = arg_str(args, "src")?;
        let dest = arg_str(args, "dest")?;
        let delete = arg_bool(args, "delete").unwrap_or(false);
        if ctx.is_windows() {
            run_ok(
                ctx,
                &crate::os_shell::ps_exec(&crate::os_shell::ps_sync_dir_apply(src, dest, delete)),
            )?;
            return Ok(Outcome::Changed);
        }
        let del_flag = if delete { " --delete" } else { "" };
        let cmd = format!(
            "mkdir -p {d} && if command -v rsync >/dev/null 2>&1; then rsync -a{del_flag} {s}/ {d}/; else cp -a {s}/. {d}/; fi",
            s = sh(src.trim_end_matches('/')),
            d = sh(dest.trim_end_matches('/')),
        );
        run_ok(ctx, &cmd)?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        let dest = arg_str(args, "dest")?;
        if ctx.is_windows() {
            run_ok(
                ctx,
                &crate::os_shell::ps_exec(&crate::os_shell::ps_remove_tree(dest)),
            )?;
            return Ok(Outcome::Changed);
        }
        run_ok(ctx, &format!("rm -rf {}", sh(dest)))?;
        Ok(Outcome::Changed)
    }
}

// ---------------------------------------------------------------------------
// 7. authorized_key (Linux ~/.ssh/authorized_keys & Windows OpenSSH)
// ---------------------------------------------------------------------------

pub struct AuthorizedKey;

fn authorized_key_path_windows(args: &ResolvedArgs) -> Result<String> {
    if let Some(p) = arg_str_opt(args, "path") {
        return Ok(p.to_string());
    }
    let user = arg_str(args, "user")?;
    if user.eq_ignore_ascii_case("administrators") || user.eq_ignore_ascii_case("administrator") {
        Ok("C:\\ProgramData\\ssh\\administrators_authorized_keys".to_string())
    } else {
        Ok(format!("C:\\Users\\{user}\\.ssh\\authorized_keys"))
    }
}

impl ResourceType for AuthorizedKey {
    fn name(&self) -> &'static str {
        "authorized_key"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let key = arg_str(args, "key")?.trim();
        if ctx.is_windows() {
            let path = authorized_key_path_windows(args)?;
            let p = crate::os_shell::ps_quote(&path);
            let k = crate::os_shell::ps_quote(key);
            let (code, _) = ctx.probe(&format!(
                "if ((Test-Path -LiteralPath {p}) -and ((Get-Content -LiteralPath {p} -ErrorAction SilentlyContinue) -contains {k})) {{ exit 0 }} else {{ exit 1 }}"
            ))?;
            return Ok(if code == 0 {
                Observed::present([("key_present", "true".into())])
            } else {
                Observed::absent()
            });
        }
        let user = arg_str(args, "user")?;
        let path_expr = match arg_str_opt(args, "path") {
            Some(p) => sh(p),
            None => format!(
                "\"$(getent passwd {u} | cut -d: -f6)/.ssh/authorized_keys\"",
                u = sh(user)
            ),
        };
        let (code, _) = ctx.probe(&format!(
            "test -f {path_expr} && grep -qxF {} {path_expr}",
            sh(key)
        ))?;
        Ok(if code == 0 {
            Observed::present([("key_present", "true".into())])
        } else {
            Observed::absent()
        })
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") != "absent";
        match (want_present, input.observed.present) {
            (true, true) | (false, false) => Change::Ok,
            (true, false) => Change::Create(vec![FieldDiff::set(
                "authorized_key",
                arg_str_opt(input.args, "user").unwrap_or("?"),
            )]),
            (false, true) => Change::Destroy,
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let key = arg_str(args, "key")?.trim();
        let want_present = arg_str_opt(args, "state").unwrap_or("present") != "absent";
        if ctx.is_windows() {
            let path = authorized_key_path_windows(args)?;
            let p = crate::os_shell::ps_quote(&path);
            let k = crate::os_shell::ps_quote(key);
            if !want_present {
                run_ok(
                    ctx,
                    &format!(
                        "if (Test-Path -LiteralPath {p}) {{ \
                           $lines = Get-Content -LiteralPath {p} | Where-Object {{ $_ -ne {k} }}; \
                           Set-Content -LiteralPath {p} -Value $lines -Encoding UTF8 \
                         }}"
                    ),
                )?;
                return Ok(Outcome::Changed);
            }
            let acl = if path
                .to_ascii_lowercase()
                .contains("administrators_authorized_keys")
            {
                format!(
                    "icacls.exe {p} /inheritance:r /grant 'Administrators:F' /grant 'SYSTEM:F' | Out-Null"
                )
            } else {
                let u = arg_str(args, "user")?;
                let grant = crate::os_shell::ps_quote(&format!("{u}:F"));
                format!("icacls.exe {p} /inheritance:r /grant {grant} /grant 'SYSTEM:F' | Out-Null")
            };
            run_ok(
                ctx,
                &format!(
                    "$d = Split-Path -Parent {p}; if ($d) {{ New-Item -ItemType Directory -Force -Path $d | Out-Null }}; \
                     $lines = @(Get-Content -LiteralPath {p} -ErrorAction SilentlyContinue); \
                     if ($lines -notcontains {k}) {{ Add-Content -LiteralPath {p} -Value {k} -Encoding UTF8 }}; \
                     {acl}"
                ),
            )?;
            return Ok(Outcome::Changed);
        }

        let user = arg_str(args, "user")?;
        let q_user = sh(user);
        let q_key = sh(key);
        let path_init = match arg_str_opt(args, "path") {
            Some(p) => format!("AK={}", sh(p)),
            None => format!(
                "HOME_DIR=$(getent passwd {q_user} | cut -d: -f6); \
                 [ -n \"$HOME_DIR\" ] || {{ echo 'unknown user' >&2; exit 1; }}; \
                 AK=\"$HOME_DIR/.ssh/authorized_keys\""
            ),
        };
        if !want_present {
            run_ok(
                ctx,
                &format!(
                    "{path_init}; \
                     if [ -f \"$AK\" ]; then \
                       grep -vxF {q_key} \"$AK\" > \"$AK.tmp\" || true; \
                       mv -f \"$AK.tmp\" \"$AK\"; \
                     fi"
                ),
            )?;
            return Ok(Outcome::Changed);
        }
        run_ok(
            ctx,
            &format!(
                "{path_init}; \
                 SSH_DIR=$(dirname \"$AK\"); \
                 mkdir -p \"$SSH_DIR\" && chmod 700 \"$SSH_DIR\" && \
                 touch \"$AK\" && chmod 600 \"$AK\" && \
                 (grep -qxF {q_key} \"$AK\" || printf '%s\\n' {q_key} >> \"$AK\") && \
                 chown -R \"$(id -u {q_user}):$(id -g {q_user})\" \"$SSH_DIR\""
            ),
        )?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        let mut a = args.clone();
        a.insert("state".into(), crate::eval::Yaml::from("absent"));
        self.apply(ctx, &a, &Change::Destroy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::FakeCtx;
    use crate::eval::Yaml;

    fn args(pairs: &[(&str, Yaml)]) -> ResolvedArgs {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn symlink_observe_diff_and_apply_round_trip() {
        let ctx = FakeCtx::new()
            .on("readlink", 0, "link\t/opt/app-v1\n")
            .on("ln -sfn", 0, "");
        let a = args(&[
            ("path", Yaml::from("/usr/local/bin/app")),
            ("target", Yaml::from("/opt/app-v2")),
        ]);
        let obs = Symlink.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("target"), Some("/opt/app-v1"));
        let diff = Symlink.diff(&DiffInput {
            args: &a,
            observed: &obs,
            upstream_changed: false,
        });
        assert!(matches!(diff, Change::Update(_)), "{diff:?}");
        assert_eq!(Symlink.apply(&ctx, &a, &diff).unwrap(), Outcome::Changed);
    }

    #[test]
    fn blockinfile_is_idempotent_and_destroys_cleanly() {
        let existing = "alpha=1\n# BEGIN MY_BLOCK\nk=v\n# END MY_BLOCK\nbeta=2\n";
        let ctx = FakeCtx::new().on("cat ", 0, existing);
        let a = args(&[
            ("path", Yaml::from("/etc/app.conf")),
            ("marker", Yaml::from("MY_BLOCK")),
            ("block", Yaml::from("k=v")),
        ]);
        let obs = BlockInFile.observe(&ctx, &a).unwrap();
        assert_eq!(
            BlockInFile.diff(&DiffInput {
                args: &a,
                observed: &obs,
                upstream_changed: false,
            }),
            Change::Ok
        );
        BlockInFile.destroy(&ctx, &a, &obs).unwrap();
        let written = ctx.written_file("/etc/app.conf").unwrap();
        assert_eq!(written, "alpha=1\nbeta=2\n");
    }

    fn decoded_calls(ctx: &FakeCtx) -> Vec<String> {
        ctx.calls()
            .iter()
            .map(|c| crate::os_shell::decode_ps_exec(c.text()).unwrap_or_else(|| c.text().into()))
            .collect()
    }

    #[test]
    fn windows_blockinfile_reads_with_powershell_and_writes_crlf() {
        let existing = "alpha=1\r\n# BEGIN MY_BLOCK\r\nk=old\r\n# END MY_BLOCK\r\nbeta=2\r\n";
        let ctx = FakeCtx::new().windows().on("-EncodedCommand", 0, existing);
        let path = "C:\\app\\app.conf";
        let a = args(&[
            ("path", Yaml::from(path)),
            ("marker", Yaml::from("MY_BLOCK")),
            ("block", Yaml::from("k=new")),
        ]);
        let obs = BlockInFile.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("block"), Some("k=old"), "CRLF 必须被剥掉");
        let diff = BlockInFile.diff(&DiffInput {
            args: &a,
            observed: &obs,
            upstream_changed: false,
        });
        assert!(matches!(diff, Change::Update(_)), "{diff:?}");
        BlockInFile.apply(&ctx, &a, &diff).unwrap();
        assert_eq!(
            ctx.written_file(path).unwrap(),
            "alpha=1\r\nbeta=2\r\n# BEGIN MY_BLOCK\r\nk=new\r\n# END MY_BLOCK\r\n"
        );
        let calls = decoded_calls(&ctx);
        assert!(calls[0].contains("Test-Path -LiteralPath 'C:\\app\\app.conf'"));
        assert!(calls.iter().all(|c| !c.contains("cat ")), "{calls:?}");
        assert!(ctx
            .calls()
            .iter()
            .filter(|c| !matches!(c, crate::ctx::Call::Write(_)))
            .all(|c| c.text().starts_with("powershell -NoProfile")));
    }

    #[test]
    fn windows_blockinfile_missing_file_needs_create() {
        let ctx = FakeCtx::new().windows(); // 未注册 → exit 1
        let a = args(&[
            ("path", Yaml::from("C:\\nope.conf")),
            ("block", Yaml::from("x=1")),
        ]);
        let obs = BlockInFile.observe(&ctx, &a).unwrap();
        assert!(!obs.present);
        assert!(BlockInFile.apply(&ctx, &a, &Change::Ok).is_err());
        let mut c = a.clone();
        c.insert("create".into(), Yaml::from(true));
        BlockInFile.apply(&ctx, &c, &Change::Ok).unwrap();
        assert!(ctx
            .written_file("C:\\nope.conf")
            .unwrap()
            .contains("x=1\r\n"));
    }

    #[test]
    fn windows_hosts_entry_targets_drivers_etc_hosts() {
        const HOSTS: &str = "C:\\Windows\\System32\\drivers\\etc\\hosts";
        let existing = "127.0.0.1 localhost\r\n";
        let ctx = FakeCtx::new().windows().on("-EncodedCommand", 0, existing);
        let a = args(&[
            ("ip", Yaml::from("10.0.0.5")),
            (
                "hostnames",
                Yaml::Sequence(vec![Yaml::from("db"), Yaml::from("db.local")]),
            ),
        ]);
        let obs = HostsEntry.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("block_present"), Some("false"));
        assert!(decoded_calls(&ctx)[0].contains(HOSTS));
        HostsEntry.apply(&ctx, &a, &Change::Ok).unwrap();
        assert_eq!(
            ctx.written_file(HOSTS).unwrap(),
            "127.0.0.1 localhost\r\n# BEGIN crater:hosts:10.0.0.5\r\n10.0.0.5 db db.local\r\n# END crater:hosts:10.0.0.5\r\n"
        );
        assert!(ctx.written_file("/etc/hosts").is_none());
    }

    #[test]
    fn windows_hosts_entry_destroy_removes_only_the_managed_block() {
        const HOSTS: &str = "C:\\Windows\\System32\\drivers\\etc\\hosts";
        let existing = "127.0.0.1 localhost\r\n# BEGIN crater:hosts:10.0.0.5\r\n10.0.0.5 db\r\n# END crater:hosts:10.0.0.5\r\n";
        let ctx = FakeCtx::new().windows().on("-EncodedCommand", 0, existing);
        let a = args(&[("ip", Yaml::from("10.0.0.5"))]);
        let obs = HostsEntry.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("block_present"), Some("true"));
        HostsEntry.destroy(&ctx, &a, &obs).unwrap();
        assert_eq!(ctx.written_file(HOSTS).unwrap(), "127.0.0.1 localhost\r\n");
    }

    #[test]
    fn windows_sync_dir_observe_apply_destroy_use_robocopy_via_encoded_powershell() {
        let ctx = FakeCtx::new().windows().on("-EncodedCommand", 0, "");
        let a = args(&[
            ("src", Yaml::from("C:\\stage\\app\\")),
            ("dest", Yaml::from("C:\\srv\\app")),
            ("delete", Yaml::from(true)),
        ]);
        let obs = SyncDir.observe(&ctx, &a).unwrap();
        assert!(obs.present);
        assert_eq!(
            SyncDir
                .apply(&ctx, &a, &Change::Create(vec![FieldDiff::set("dest", "x")]))
                .unwrap(),
            Outcome::Changed
        );
        assert_eq!(SyncDir.destroy(&ctx, &a, &obs).unwrap(), Outcome::Changed);
        let calls = decoded_calls(&ctx);
        assert!(calls[0].contains("Test-Path -LiteralPath 'C:\\srv\\app' -PathType Container"));
        assert!(
            calls[1].contains("robocopy 'C:\\stage\\app' 'C:\\srv\\app' /E"),
            "{}",
            calls[1]
        );
        assert!(calls[1].contains("/PURGE"));
        assert!(calls[2].contains("Remove-Item -LiteralPath 'C:\\srv\\app' -Recurse -Force"));
        for c in ctx.calls() {
            assert!(c
                .text()
                .starts_with("powershell -NoProfile -NonInteractive"));
            assert!(!c.text().contains("mkdir") && !c.text().contains("rm -rf"));
        }
    }

    #[test]
    fn posix_extras_commands_are_unchanged() {
        let ctx = FakeCtx::new()
            .on("test -d", 0, "")
            .on("mkdir -p", 0, "")
            .on("cat ", 0, "");
        let a = args(&[("dest", Yaml::from("/srv/app")), ("src", Yaml::from("/s"))]);
        SyncDir.observe(&ctx, &a).unwrap();
        SyncDir.apply(&ctx, &a, &Change::Ok).unwrap();
        let calls = ctx.calls();
        assert_eq!(calls[0].text(), "test -d '/srv/app'");
        assert!(calls[1]
            .text()
            .starts_with("mkdir -p '/srv/app' && if command -v rsync"));
        let hosts = args(&[("ip", Yaml::from("1.1.1.1"))]);
        ctx.reset_log();
        HostsEntry.observe(&ctx, &hosts).unwrap();
        assert_eq!(ctx.calls()[0].text(), "cat '/etc/hosts'");
    }

    #[test]
    fn firewall_detects_ufw_rule_and_plans_noop_when_present() {
        let ctx = FakeCtx::new()
            .on("command -v ufw", 0, "ufw\n")
            .on("ufw status", 0, "");
        let a = args(&[("port", Yaml::from(443i64)), ("proto", Yaml::from("tcp"))]);
        let obs = Firewall.observe(&ctx, &a).unwrap();
        assert_eq!(
            Firewall.diff(&DiffInput {
                args: &a,
                observed: &obs,
                upstream_changed: false,
            }),
            Change::Ok
        );
    }

    #[test]
    fn authorized_key_manages_linux_and_windows_admin_keys() {
        let key = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAITestKey ops@crater";
        let ctx = FakeCtx::new().on("", 0, "");
        let a = args(&[("user", Yaml::from("ubuntu")), ("key", Yaml::from(key))]);
        AuthorizedKey
            .apply(&ctx, &a, &Change::Create(vec![]))
            .unwrap();
        assert!(
            ctx.calls().iter().any(|c| c.text().contains("chmod 600")),
            "{:?}",
            ctx.calls()
        );

        let wctx = FakeCtx::new().windows().on("", 0, "");
        let wa = args(&[
            ("user", Yaml::from("administrators")),
            ("key", Yaml::from(key)),
        ]);
        AuthorizedKey
            .apply(&wctx, &wa, &Change::Create(vec![]))
            .unwrap();
        assert!(
            wctx.calls()
                .iter()
                .any(|c| c.text().contains("administrators_authorized_keys")
                    && c.text().contains("icacls")),
            "{:?}",
            wctx.calls()
        );
    }
}
