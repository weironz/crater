//! `fetch` —— 从目标机流式拉回文件到控制端本地路径(基于 SFTP,支持大体积备份/制品)。
//!
//! 幂等靠内容寻址(远端 sha256 vs 控制端本地 sha256):
//! - 本地已有同摘要文件 → `Change::Ok`,零传输;
//! - 远端文件尚不存在(可能由本轮前序步骤生成)→ `Change::Unknown`,converge 期复观察再拉;
//! - 拉回后默认校验远端与本地 sha256(可通过 `verify: false` 关闭),不符则删除半成品并报错。

use std::path::Path;

use anyhow::Result;

use crate::builtins::copy::sha256_file;
use crate::eval::ResolvedArgs;
use crate::verbs::*;

pub struct Fetch;

impl ResourceType for Fetch {
    fn name(&self) -> &'static str {
        "fetch"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("拉回控制端的本地文件(如备份/结果证明)不擅自删除")
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let src = arg_str(args, "src")?;
        let dest = arg_str(args, "dest")?;
        let cmd = if ctx.is_windows() {
            crate::os_shell::ps_copy_sha256_probe(src)
        } else {
            format!("test -f {s} && sha256sum {s} | cut -d' ' -f1", s = sh(src))
        };
        let (code, out) = ctx.probe(&cmd)?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        let remote_sha = out.lines().next().unwrap_or_default().trim().to_string();
        let mut fields = vec![("remote_sha256", remote_sha)];
        let local_path = Path::new(dest);
        if local_path.is_file() {
            if let Ok(local_sha) = sha256_file(local_path) {
                fields.push(("local_sha256", local_sha));
            }
        }
        Ok(Observed::present(fields))
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let obs = input.observed;
        let src = arg_str_opt(input.args, "src").unwrap_or("?");
        let dest = arg_str_opt(input.args, "dest").unwrap_or("?");

        if !obs.present {
            return Change::Unknown(format!("远端文件 `{src}` 尚不存在(可能由前序步骤产出)"));
        }
        let remote_sha = obs.get("remote_sha256").unwrap_or_default();
        match obs.get("local_sha256") {
            None => Change::Create(vec![FieldDiff::set("dest", dest)]),
            Some(local_sha) if !remote_sha.is_empty() && local_sha == remote_sha => Change::Ok,
            Some(local_sha) => Change::Update(vec![FieldDiff::change(
                "content",
                short(local_sha),
                short(remote_sha),
            )]),
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _change: &Change) -> Result<Outcome> {
        let src = arg_str(args, "src")?;
        let dest = arg_str(args, "dest")?;
        let dest_path = Path::new(dest);

        ctx.fetch_file(src, dest_path)?;

        #[cfg(unix)]
        if let Some(mode) = arg_str_opt(args, "mode") {
            use std::os::unix::fs::PermissionsExt;
            let parsed = u32::from_str_radix(mode.trim_start_matches("0o"), 8)
                .map_err(|e| anyhow::anyhow!("fetch 无效 mode `{mode}`:{e}"))?;
            std::fs::set_permissions(dest_path, std::fs::Permissions::from_mode(parsed))?;
        }

        let verify = arg_bool(args, "verify").unwrap_or(true);
        if verify {
            let probe_cmd = if ctx.is_windows() {
                crate::os_shell::ps_copy_sha256_probe(src)
            } else {
                format!("sha256sum {} | cut -d' ' -f1", sh(src))
            };
            let (code, out) = ctx.probe(&probe_cmd)?;
            let remote_sha = out.lines().next().unwrap_or_default().trim();
            if code == 0 && !remote_sha.is_empty() {
                let local_sha = sha256_file(dest_path)?;
                if local_sha != remote_sha {
                    let _ = std::fs::remove_file(dest_path);
                    anyhow::bail!(
                        "fetch `{src}` → `{dest}` 校验和不一致:远端 {remote_sha},本地 {local_sha}(已删除损坏文件)"
                    );
                }
            }
        }
        Ok(Outcome::Changed)
    }

    fn destroy(&self, _ctx: &dyn Ctx, _args: &ResolvedArgs, _obs: &Observed) -> Result<Outcome> {
        Ok(Outcome::Ok)
    }
}

fn short(sha: &str) -> String {
    sha.chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builtins::copy::sha256_hex;
    use crate::ctx::FakeCtx;
    use crate::eval::Yaml;

    fn args(pairs: &[(&str, &str)]) -> ResolvedArgs {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Yaml::from(*v)))
            .collect()
    }

    #[test]
    fn fetch_downloads_and_verifies_checksum_then_becomes_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("result.json");
        let body = "{\"ok\":true}\n";
        let sha = sha256_hex(body);

        let ctx = FakeCtx::new()
            .on("test -f", 0, &format!("{sha}\n"))
            .on("sha256sum", 0, &format!("{sha}\n"))
            .on("/var/tmp/result.json", 0, body);

        let a = args(&[
            ("src", "/var/tmp/result.json"),
            ("dest", local.to_str().unwrap()),
        ]);

        let obs1 = Fetch.observe(&ctx, &a).unwrap();
        let diff1 = Fetch.diff(&DiffInput {
            args: &a,
            observed: &obs1,
            upstream_changed: false,
        });
        assert!(matches!(diff1, Change::Create(_)));

        let oc = Fetch.apply(&ctx, &a, &diff1).unwrap();
        assert_eq!(oc, Outcome::Changed);
        assert_eq!(std::fs::read_to_string(&local).unwrap(), body);

        // Second observe/diff sees matching sha256 -> noop.
        let obs2 = Fetch.observe(&ctx, &a).unwrap();
        let diff2 = Fetch.diff(&DiffInput {
            args: &a,
            observed: &obs2,
            upstream_changed: false,
        });
        assert_eq!(diff2, Change::Ok);
    }

    #[test]
    fn fetch_removes_local_file_on_checksum_mismatch() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("corrupt.bin");
        let ctx = FakeCtx::new().on("sha256sum", 0, &"ff".repeat(32)).on(
            "/remote/file",
            0,
            "actual-bytes",
        );

        let a = args(&[("src", "/remote/file"), ("dest", local.to_str().unwrap())]);
        let err = Fetch.apply(&ctx, &a, &Change::Create(vec![])).unwrap_err();
        assert!(err.to_string().contains("校验和不一致"), "{err}");
        assert!(!local.exists(), "损坏文件必须被删除");
    }
}
