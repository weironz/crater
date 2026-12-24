//! 包与容器类内建:`package` / `image_present`,过程性原语 `shell` / `wait`,
//! 以及 `health:` 段用的只读探针(`http` / `port_open` / `service_active` / `cmd`)。

use anyhow::Result;

use crate::builtins::file::run_ok;
use crate::eval::{ResolvedArgs, Yaml};
use crate::verbs::*;

/// `package` —— OS 包。`packages:` 按 family(debian/rhel)分叉:
/// 引擎只懂"怎么装",**装什么是数据**(D-017)。
pub struct Package;

impl ResourceType for Package {
    fn name(&self) -> &'static str {
        "package"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let pkgs = packages_for(ctx, args)?;
        if pkgs.is_empty() {
            return Ok(Observed::default());
        }
        let mut missing = Vec::new();
        for p in &pkgs {
            let (code, _) = ctx.probe(&format!(
                "dpkg -s {p} >/dev/null 2>&1 || rpm -q {p} >/dev/null 2>&1",
                p = sh(p)
            ))?;
            if code != 0 {
                missing.push(p.clone());
            }
        }
        let mut obs = Observed::present([
            ("missing", missing.join(",")),
            ("declared", pkgs.len().to_string()),
        ]);
        if arg_bool(args, "hold").is_some() {
            let mut unheld = Vec::new();
            let mut held = Vec::new();
            for p in &pkgs {
                let (code, _) = ctx.probe(&format!(
                    "if command -v apt-mark >/dev/null 2>&1; then apt-mark showhold | grep -qxF {p}; \
                     elif command -v dnf >/dev/null 2>&1; then dnf versionlock list 2>/dev/null | grep -qF {p}; \
                     else exit 1; fi",
                    p = sh(p)
                ))?;
                if code == 0 {
                    held.push(p.clone());
                } else {
                    unheld.push(p.clone());
                }
            }
            obs.fields.insert("held".into(), held.join(","));
            obs.fields.insert("unheld".into(), unheld.join(","));
        }
        Ok(obs)
    }
    fn diff(&self, input: &DiffInput) -> Change {
        if !input.observed.present {
            return Change::Unknown("未针对本机 family 声明包名".into());
        }
        let state = arg_str_opt(input.args, "state").unwrap_or("present");
        let missing = input.observed.get("missing").unwrap_or_default();
        if state == "absent" {
            let declared: usize = input
                .observed
                .get("declared")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let missing_n = if missing.is_empty() {
                0
            } else {
                missing.split(',').count()
            };
            return if declared > 0 && missing_n >= declared {
                Change::Ok
            } else {
                Change::Destroy
            };
        }
        let mut fields = Vec::new();
        if !missing.is_empty() {
            fields.push(FieldDiff::set("install", missing));
        } else if state == "latest" {
            fields.push(FieldDiff::set("upgrade", "latest"));
        }
        if let Some(want_hold) = arg_bool(input.args, "hold") {
            if want_hold {
                let unheld = input.observed.get("unheld").unwrap_or_default();
                if !unheld.is_empty() {
                    fields.push(FieldDiff::set("hold", unheld));
                }
            } else {
                let held = input.observed.get("held").unwrap_or_default();
                if !held.is_empty() {
                    fields.push(FieldDiff::set("unhold", held));
                }
            }
        }
        if fields.is_empty() {
            Change::Ok
        } else {
            Change::Update(fields)
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let pkgs = packages_for(ctx, args)?;
        if pkgs.is_empty() {
            anyhow::bail!("package:没有适配本机 family 的包名");
        }
        let state = arg_str_opt(args, "state").unwrap_or("present");
        if state == "absent" {
            run_ok(ctx, &pkg_cmd(false, &pkgs))?;
            return Ok(Outcome::Changed);
        }
        if let Some(name) = arg_str_opt(args, "material") {
            let dir = "/tmp/crater-ospkg";
            ctx.place_material(name, dir)?;
            let cmd = local_pkg_cmd(dir);
            let (code, out) = ctx.run(&cmd)?;
            let _ = ctx.run(&format!("rm -rf {}", sh(dir)));
            if code != 0 {
                anyhow::bail!("从闭包装包失败(exit {code}):{}", out.trim());
            }
        } else {
            if state == "latest" {
                run_ok(ctx, refresh_cmd())?;
            }
            let install_cmd = if state == "latest" {
                pkg_latest_cmd(&pkgs)
            } else {
                pkg_cmd(true, &pkgs)
            };
            let (code, out) = ctx.run(&install_cmd)?;
            if code != 0 {
                run_ok(ctx, refresh_cmd())?;
                let (code2, out2) = ctx.run(&install_cmd)?;
                if code2 != 0 {
                    anyhow::bail!(
                        "装包失败(刷新索引后重试仍失败,exit {code2}):{}\n\
                         首次失败输出:\n{}\n重试输出:\n{}",
                        pkgs.join(" "),
                        out.trim(),
                        out2.trim()
                    );
                }
            }
        }
        if let Some(want_hold) = arg_bool(args, "hold") {
            run_ok(ctx, &pkg_hold_cmd(want_hold, &pkgs))?;
        }
        Ok(Outcome::Changed)
    }
    /// 全都不在了就没什么可卸的 —— 否则重跑 destroy 会永远显示"还有活干"。
    fn destroy_change(&self, observed: &Observed) -> Change {
        if !observed.present {
            return Change::Ok;
        }
        let declared: usize = observed
            .get("declared")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let missing = observed.get("missing").unwrap_or_default();
        let missing_n = if missing.is_empty() {
            0
        } else {
            missing.split(',').count()
        };
        if declared > 0 && missing_n >= declared {
            Change::Ok
        } else {
            Change::Destroy
        }
    }
    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        let pkgs = packages_for(ctx, args)?;
        if pkgs.is_empty() {
            return Ok(Outcome::Ok);
        }
        run_ok(ctx, &pkg_cmd(false, &pkgs))?;
        Ok(Outcome::Changed)
    }
}

/// 生成**目标机上**要跑的包管理命令。`install=true` 装,否则卸。
/// 刷新包索引。`|| true` 收口:索引里有个别源不可达是常态,不该因此让
/// 整条安装路径失败 —— 真正的判据是紧随其后的安装成不成功。
fn refresh_cmd() -> &'static str {
    "if command -v apt-get >/dev/null 2>&1; then apt-get -o DPkg::Lock::Timeout=300 update -qq || true; \
     elif command -v dnf >/dev/null 2>&1; then dnf makecache -q || true; \
     else yum makecache -q || true; fi"
}

/// 从一个目录里的本地包文件安装,依赖也在同一个目录里。
///
/// apt 认 `./*.deb` 这种路径写法并会在**同目录内**解依赖 —— 这正是把本体与
/// 依赖一起烤进闭包的意义。缺了哪一个它会明说,而不是装一半就算成功。
fn local_pkg_cmd(dir: &str) -> String {
    let d = sh(dir);
    format!(
        "set -e; cd {d}; \
         if command -v apt-get >/dev/null 2>&1; then \
           DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=300 \
             -o Debug::pkgProblemResolver=true install -y --no-download --fix-broken ./*.deb \
           || DEBIAN_FRONTEND=noninteractive dpkg -i ./*.deb; \
         elif command -v dnf >/dev/null 2>&1; then dnf install -y ./*.rpm; \
         else yum install -y ./*.rpm; fi"
    )
}

fn pkg_latest_cmd(pkgs: &[String]) -> String {
    let list = pkgs.iter().map(|p| sh(p)).collect::<Vec<_>>().join(" ");
    format!(
        "if command -v apt-get >/dev/null 2>&1; then \
           DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=300 install -y --only-upgrade {list} \
           || DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=300 install -y {list}; \
         elif command -v dnf >/dev/null 2>&1; then dnf upgrade -y {list} || dnf install -y {list}; \
         else yum update -y {list} || yum install -y {list}; fi"
    )
}

fn pkg_hold_cmd(hold: bool, pkgs: &[String]) -> String {
    let list = pkgs.iter().map(|p| sh(p)).collect::<Vec<_>>().join(" ");
    let (apt_op, dnf_op) = if hold {
        ("hold", "add")
    } else {
        ("unhold", "delete")
    };
    format!(
        "if command -v apt-mark >/dev/null 2>&1; then apt-mark {apt_op} {list}; \
         elif command -v dnf >/dev/null 2>&1; then dnf versionlock {dnf_op} {list}; \
         elif command -v yum >/dev/null 2>&1; then yum versionlock {dnf_op} {list}; \
         else exit 0; fi"
    )
}

fn pkg_cmd(install: bool, pkgs: &[String]) -> String {
    let list = pkgs.iter().map(|p| sh(p)).collect::<Vec<_>>().join(" ");
    let (apt_op, rpm_op) = if install {
        ("install -y", "install -y")
    } else {
        ("purge -y", "remove -y")
    };
    // `DPkg::Lock::Timeout` 让 apt **等锁**而不是当场失败。
    //
    // Ubuntu 默认开着 unattended-upgrades,它随时可能持有 dpkg 锁 ——
    // 真机上销毁 5 台就撞上了一台。这类冲突纯属时机问题、几十秒后自然消失,
    // 让整次部署为它失败是不划算的。apt 自己就支持等,不必我们写重试。
    format!(
        "if command -v apt-get >/dev/null 2>&1; then \
           DEBIAN_FRONTEND=noninteractive apt-get -o DPkg::Lock::Timeout=300 {apt_op} {list}; \
         elif command -v dnf >/dev/null 2>&1; then dnf {rpm_op} {list}; \
         else yum {rpm_op} {list}; fi"
    )
}

/// 按目标 family 取包名列表。`packages: {debian: [...], rhel: [...]}`。
/// 目标机属于哪个包管理家族。
///
/// 按**有哪个命令**判定,不按 `/etc/os-release` 的发行版名 —— 派生发行版
/// (Kylin、UOS、Anolis)的名字五花八门,而"有没有 apt-get"是稳定事实。
///
/// 公开是因为物料层要用同一句:`os_package` 物料按家族分包名表,两处各写
/// 一遍判定迟早会漂,而漂了之后的表现是"装了另一族的包名"。
pub const FAMILY_PROBE: &str = "if command -v apt-get >/dev/null 2>&1; then echo debian; \
     elif command -v dnf >/dev/null 2>&1 || command -v yum >/dev/null 2>&1; then echo rhel; \
     else echo unknown; fi";

fn packages_for(ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Vec<String>> {
    // `material:` 写法:包名表在**物料**里,由执行层按本机家族挑好后交回来
    // (D-132)。判定用名字、安装用字节,两者出自同一份声明,不会各说各话。
    if let Some(name) = arg_str_opt(args, "material") {
        return Ok(match ctx.material_source(name)? {
            Some(list) if !list.is_empty() => list.split(',').map(str::to_string).collect(),
            _ => Vec::new(),
        });
    }
    let Some(Yaml::Mapping(by_family)) = args.get("packages") else {
        return Ok(Vec::new());
    };
    let (_, family) = ctx.probe(FAMILY_PROBE)?;
    let key = Yaml::String(family.trim().to_string());
    Ok(match by_family.get(&key) {
        Some(Yaml::Sequence(items)) => items.iter().map(crate::eval::scalar_to_string).collect(),
        _ => Vec::new(),
    })
}

/// `runtime` 与 `namespace` 两个参数的默认值,一处定义。
fn runtime_of(args: &ResolvedArgs) -> (&str, Option<&str>) {
    (
        arg_str_opt(args, "runtime").unwrap_or("docker"),
        arg_str_opt(args, "namespace"),
    )
}

/// `material:` 与 `materials:` 两种写法归一成一串名字。
fn material_names(args: &ResolvedArgs) -> Vec<String> {
    if let Some(one) = arg_str_opt(args, "material") {
        return vec![one.to_string()];
    }
    args.get("materials")
        .and_then(Yaml::as_sequence)
        .map(|xs| {
            xs.iter()
                .filter_map(|x| x.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// 列出目标运行时里的镜像 ref,一行一个。
///
/// 三种运行时的写法不同,而 `docker images` 默认输出是带表头的宽表 ——
/// 早先那版数的是行数,回答不了"我要的那几个在不在"。
fn list_images_cmd(runtime: &str, ns: Option<&str>) -> String {
    let n = ns.map(|x| format!(" -n {}", sh(x))).unwrap_or_default();
    match runtime {
        "ctr" => format!("ctr{n} images ls -q 2>/dev/null"),
        "nerdctl" => {
            format!("nerdctl{n} images --format '{{{{.Repository}}}}:{{{{.Tag}}}}' 2>/dev/null")
        }
        other => format!("{other} images --format '{{{{.Repository}}}}:{{{{.Tag}}}}' 2>/dev/null"),
    }
}

fn import_cmd(runtime: &str, ns: Option<&str>, tar: &str) -> String {
    let n = ns.map(|x| format!(" -n {}", sh(x))).unwrap_or_default();
    match runtime {
        "ctr" => format!("ctr{n} images import --all-platforms {}", sh(tar)),
        "nerdctl" => format!("nerdctl{n} load -i {}", sh(tar)),
        other => format!("{other} load -i {}", sh(tar)),
    }
}

/// 两个 ref 指不指同一个镜像。
///
/// 目标机上的写法未必与蓝图里逐字相同:docker 会把 `docker.io/library/x:1`
/// 显示成 `x:1`,ctr 则保留全名。按后缀比对而不是逐字相等 —— 逐字比会让
/// 每次 apply 都重新导入一遍(而且看起来"成功了")。
fn same_image(have: &str, want: &str) -> bool {
    if have == want {
        return true;
    }
    let norm = |s: &str| {
        s.trim_start_matches("docker.io/")
            .trim_start_matches("library/")
            .to_string()
    };
    norm(have) == norm(want)
}

/// ref → 可用作文件名的字符串。
fn sanitize(reference: &str) -> String {
    reference
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// `image_present` —— 容器镜像在目标运行时里在不在。
pub struct ImagePresent;

impl ResourceType for ImagePresent {
    fn name(&self) -> &'static str {
        "image_present"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("镜像可能被别的东西用着,不擅自删")
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let (runtime, ns) = runtime_of(args);
        let (code, out) = ctx.probe(&list_images_cmd(runtime, ns))?;
        if code != 0 {
            return Ok(Observed::default()); // 运行时都没有 —— 说不清
        }
        let have: Vec<&str> = out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();

        // 期望的是**镜像 ref**,而蓝图里写的是物料名 —— 映射要靠作用域求值,
        // 只有执行层答得出来(D-131)。答不出来时如实报"说不清",不猜。
        let mut missing = Vec::new();
        let mut unresolved = 0usize;
        for name in material_names(args) {
            match ctx.material_source(&name)? {
                Some(r) => {
                    if !have.iter().any(|h| same_image(h, &r)) {
                        missing.push(r);
                    }
                }
                None => unresolved += 1,
            }
        }
        if unresolved > 0 {
            return Ok(Observed::present([("unresolved", unresolved.to_string())]));
        }
        Ok(Observed::present([
            ("missing", missing.join(",")),
            ("count", have.len().to_string()),
        ]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        if !input.observed.present {
            return Change::Unknown("目标上没有可用的容器运行时".into());
        }
        if let Some(n) = input.observed.get("unresolved") {
            return Change::Unknown(format!("{n} 个镜像物料解析不出 ref —— 说不清"));
        }
        match input.observed.get("missing") {
            Some(m) if !m.is_empty() => Change::Update(
                m.split(',')
                    .map(|r| FieldDiff::set("image", r.to_string()))
                    .collect(),
            ),
            _ => Change::Ok,
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let (runtime, ns) = runtime_of(args);
        let mut done = 0usize;
        for name in material_names(args) {
            let Some(reference) = ctx.material_source(&name)? else {
                anyhow::bail!("镜像物料 `{name}`:解析不出 ref");
            };
            // 已经在目标上就跳过 —— 幂等,而且导入一个 GB 级镜像不便宜。
            let (code, out) = ctx.probe(&list_images_cmd(runtime, ns))?;
            if code == 0 && out.lines().any(|h| same_image(h.trim(), &reference)) {
                continue;
            }
            // 落一个 archive 再导入。路径带 pid 免得两次并发 apply 互相踩。
            let tar = format!("/tmp/crater-image-{}.tar", sanitize(&reference));
            ctx.place_material(&name, &tar)?;
            let cmd = import_cmd(runtime, ns, &tar);
            let (code, out) = ctx.run(&cmd)?;
            // 无论成败都清掉临时文件:GB 级的 tar 留在 /tmp 里,几次部署就把
            // 磁盘吃光,而那时的表现是**别的**东西失败。
            let _ = ctx.run(&format!("rm -f {}", sh(&tar)));
            if code != 0 {
                anyhow::bail!("导入镜像 {reference} 失败(exit {code}):{}", out.trim());
            }
            done += 1;
        }
        Ok(if done > 0 {
            Outcome::Changed
        } else {
            Outcome::Ok
        })
    }
    fn destroy(&self, _c: &dyn Ctx, _a: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // 不删镜像:别的负载可能正用着,而且重新拉取代价高。
        Ok(Outcome::Ok)
    }
}

/// `wait` —— 等端口 / 路径达到某状态。**只读**:它改变不了任何东西。
pub struct Wait;

impl ResourceType for Wait {
    fn name(&self) -> &'static str {
        "wait"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("等待没有逆操作")
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let cmd = if ctx.is_windows() {
            ps_wait_probe(args)
        } else {
            wait_probe(args)
        };
        let (code, _) = ctx.probe(&cmd)?;
        Ok(Observed::present([("satisfied", (code == 0).to_string())]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let want_positive = !matches!(
            arg_str_opt(input.args, "state"),
            Some("stopped") | Some("absent")
        );
        let satisfied = input.observed.get("satisfied") == Some("true");
        if satisfied == want_positive {
            Change::Ok
        } else {
            Change::Update(vec![FieldDiff::set("wait", "条件尚未满足")])
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let timeout = args.get("timeout").and_then(Yaml::as_u64).unwrap_or(30);
        let delay = args.get("delay").and_then(Yaml::as_u64).unwrap_or(0);
        let want_positive = !matches!(arg_str_opt(args, "state"), Some("stopped") | Some("absent"));
        if ctx.is_windows() {
            let probe = ps_wait_probe_expr(args);
            let cond = if want_positive {
                probe
            } else {
                format!("-not ({probe})")
            };
            let cmd = format!(
                "if ({delay} -gt 0) {{ Start-Sleep -Seconds {delay} }}; \
                 for ($i = 0; $i -lt {timeout}; $i++) {{ \
                   if ({cond}) {{ exit 0 }}; \
                   Start-Sleep -Seconds 1 \
                 }}; \
                 Write-Error 'wait timed out after {timeout}s'; exit 1"
            );
            run_ok(ctx, &cmd)?;
            return Ok(Outcome::Ok);
        }
        let probe = wait_probe(args);
        let neg = if want_positive { "" } else { "! " };
        let cmd = format!(
            "sleep {delay}; for _ in $(seq 1 {timeout}); do if {neg}{{ {probe} ; }} >/dev/null 2>&1; \
             then exit 0; fi; sleep 1; done; echo 'wait timed out after {timeout}s' >&2; exit 1"
        );
        run_ok(ctx, &cmd)?;
        // 等待成功不算"改变了什么" —— 它是只读的。
        Ok(Outcome::Ok)
    }
    fn destroy(&self, _c: &dyn Ctx, _a: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        Ok(Outcome::Ok)
    }
}

fn ps_wait_probe_expr(args: &ResolvedArgs) -> String {
    if let Some(path) = arg_str_opt(args, "path") {
        return format!("Test-Path -LiteralPath {}", crate::os_shell::ps_quote(path));
    }
    let port = args
        .get("port")
        .map(crate::eval::scalar_to_string)
        .unwrap_or_default();
    let host = crate::os_shell::ps_quote(arg_str_opt(args, "host").unwrap_or("127.0.0.1"));
    format!(
        "$(try {{ $c = New-Object System.Net.Sockets.TcpClient; $ar = $c.BeginConnect({host}, {port}, $null, $null); $ok = $ar.AsyncWaitHandle.WaitOne(1500, $false) -and $c.Connected; $c.Close(); $ok }} catch {{ $false }})"
    )
}

fn ps_wait_probe(args: &ResolvedArgs) -> String {
    format!(
        "if ({}) {{ exit 0 }} else {{ exit 1 }}",
        ps_wait_probe_expr(args)
    )
}

fn wait_probe(args: &ResolvedArgs) -> String {
    if let Some(path) = arg_str_opt(args, "path") {
        return format!("test -e {}", sh(path));
    }
    let port = args
        .get("port")
        .map(crate::eval::scalar_to_string)
        .unwrap_or_default();
    let host = arg_str_opt(args, "host").unwrap_or("127.0.0.1");
    // nc → bash /dev/tcp,覆盖主流与 busybox。
    format!(
        "if command -v nc >/dev/null 2>&1; then nc -z {host} {port}; \
         else timeout 2 bash -c 'echo > /dev/tcp/{host}/{port}'; fi"
    )
}

/// `shell` —— 逃生舱。有 `check:` 就有幂等,没有就在 plan 里显示 `?`
/// 并计入模型化欠债:**接住,不羞辱,但可见**。
pub struct Shell;

impl ResourceType for Shell {
    fn name(&self) -> &'static str {
        "shell"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        // `creates:` 是 `check:` 的常见特例("这个路径在就算做过了")。
        // 它一直登记在类型卡上,却从没被实现 —— 于是写了 creates 的 shell
        // 仍被判为"说不清",连带整步被跳过。文档承诺过的字段必须真的管用。
        if let Some(path) = arg_str_opt(args, "creates") {
            let (code, _) = ctx.probe(&format!("test -e {}", sh(path)))?;
            if code == 0 {
                return Ok(Observed::present([("creates", "exists".into())]));
            }
            // 路径不在:若还写了 check,继续按 check 判;否则就是"没做过"。
            if arg_str_opt(args, "check").is_none() {
                return Ok(Observed::absent());
            }
        }
        let Some(check) = arg_str_opt(args, "check") else {
            return Ok(Observed::default());
        };
        // `check:` 与 `cmd:` 共享同一套 env —— 否则 `KUBECONFIG` 只对其中一个生效,
        // 探针会因为"看不到集群"而永远判定"没做过"。
        let (code, _) = ctx.probe(&with_env(args, check))?;
        Ok(if code == 0 {
            Observed::present([("check", "satisfied".into())])
        } else {
            Observed::absent()
        })
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let probe = arg_str_opt(input.args, "check").or_else(|| arg_str_opt(input.args, "creates"));
        match probe {
            None => Change::Unknown("裸 shell 没有 `check:` 或 `creates:`,无法预演".into()),
            Some(_) if input.observed.present => Change::Ok,
            Some(_) => {
                if let Some(script) = arg_str_opt(input.args, "script") {
                    Change::Create(vec![FieldDiff::set("script", truncate(script))])
                } else {
                    Change::Create(vec![FieldDiff::set(
                        "cmd",
                        truncate(arg_str_opt(input.args, "cmd").unwrap_or_default()),
                    )])
                }
            }
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let command = if let Some(script) = arg_str_opt(args, "script") {
            let tok = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let remote_tmp = if ctx.is_windows() {
                format!("C:\\Windows\\Temp\\.crater-script-{tok:x}.ps1")
            } else {
                format!("/tmp/.crater-script-{tok:x}.sh")
            };
            ctx.place_script(script, &remote_tmp)?;
            if ctx.is_windows() {
                let p = crate::os_shell::ps_quote(&remote_tmp);
                let cd = match arg_str_opt(args, "chdir") {
                    Some(d) => format!(
                        "Set-Location -LiteralPath {}; ",
                        crate::os_shell::ps_quote(d)
                    ),
                    None => String::new(),
                };
                format!(
                    "$__rc = 0; try {{ {cd}& {p}; if ($LASTEXITCODE) {{ $__rc = $LASTEXITCODE }} }} catch {{ Write-Error $_; $__rc = 1 }} finally {{ Remove-Item -LiteralPath {p} -Force -ErrorAction SilentlyContinue }}; exit $__rc"
                )
            } else {
                let q_tmp = sh(&remote_tmp);
                let inner = format!(
                    "chmod +x {q_tmp} && if head -n1 {q_tmp} | grep -q '^#!'; then {q_tmp}; else sh {q_tmp}; fi"
                );
                let full = match arg_str_opt(args, "chdir") {
                    Some(d) => format!("cd {} && {{ {inner}; }}", sh(d)),
                    None => inner,
                };
                let with_e = with_env(args, &full);
                format!("_rc=0; {{ {with_e}; }} || _rc=$?; rm -f {q_tmp}; exit $_rc")
            }
        } else {
            let cmd = arg_str(args, "cmd")?;
            let full = match arg_str_opt(args, "chdir") {
                Some(d) => format!("cd {} && {cmd}", sh(d)),
                None => cmd.to_string(),
            };
            with_env(args, &full)
        };

        if let Some(rollback_cmd) = arg_str_opt(args, "rollback_cmd") {
            let confirm_secs = args
                .get("confirm_timeout")
                .and_then(Yaml::as_u64)
                .unwrap_or(60);
            let verify_secs = args
                .get("verify_timeout")
                .and_then(Yaml::as_u64)
                .unwrap_or(30);
            let verify_cmd = arg_str_opt(args, "verify_cmd");
            ctx.commit_confirmed(
                &command,
                rollback_cmd,
                confirm_secs,
                verify_secs,
                verify_cmd,
            )?;
            return Ok(Outcome::Changed);
        }

        let (code, out) =
            if let Some(timeout) = args.get("async").and_then(Yaml::as_u64).filter(|&t| t > 0) {
                let poll = args.get("poll").and_then(Yaml::as_u64).unwrap_or(10).max(1);
                ctx.run_async(&command, timeout, poll)?
            } else {
                ctx.run(&command)?
            };
        let structured = crate::structured::parse_structured_output(&out).with_source("shell");
        if !structured.is_empty() {
            ctx.record_structured(structured.clone());
        }
        if let Some(reason) = structured.blocked {
            anyhow::bail!("shell 报告阻断: {reason}");
        }
        if code != 0 {
            anyhow::bail!("命令失败(exit {code}):{command}\n{}", out.trim());
        }
        if !structured.warnings.is_empty() {
            return Ok(Outcome::Warn);
        }
        Ok(Outcome::Changed)
    }
    fn destroy(&self, _c: &dyn Ctx, _a: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // shell 没有逆操作 —— 想要退役行为就写进 blueprint 的 procedure。
        Ok(Outcome::Warn)
    }
}

/// 给命令加上 `env:` 前缀。
///
/// 早期版本接受 `env:` 却**从未使用**它 —— 于是 `KUBECONFIG=…` 被静默丢弃,
/// blueprint 里每个 kubectl 都会失败。与 `on:` 同一类 bug:声明了却不生效。
fn with_env(args: &ResolvedArgs, cmd: &str) -> String {
    let Some(Yaml::Mapping(env)) = args.get("env") else {
        return cmd.to_string();
    };
    if env.is_empty() {
        return cmd.to_string();
    }
    let prefix: Vec<String> = env
        .iter()
        .map(|(k, v)| {
            format!(
                "{}={}",
                crate::eval::scalar_to_string(k),
                sh(&crate::eval::scalar_to_string(v))
            )
        })
        .collect();
    format!("{} {cmd}", prefix.join(" "))
}

fn truncate(s: &str) -> String {
    if s.chars().count() <= 60 {
        return s.to_string();
    }
    format!("{}…", s.chars().take(59).collect::<String>())
}

// ---------------------------------------------------------------- 健康探针
//
// `health:` 段用的类型。全部只读:apply 就是"再探一次",destroy 无意义。

macro_rules! probe_type {
    ($name:ident, $key:literal, $build:expr) => {
        pub struct $name;
        impl ResourceType for $name {
            fn name(&self) -> &'static str {
                $key
            }
            fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
                let build: fn(&ResolvedArgs) -> String = $build;
                let (code, out) = ctx.probe(&build(args))?;
                Ok(Observed::present([
                    ("healthy", (code == 0).to_string()),
                    ("detail", out.trim().to_string()),
                ]))
            }
            fn diff(&self, input: &DiffInput) -> Change {
                if input.observed.get("healthy") == Some("true") {
                    Change::Ok
                } else {
                    Change::Update(vec![FieldDiff::set(
                        "health",
                        input.observed.get("detail").unwrap_or("探测失败"),
                    )])
                }
            }
            fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
                // 探针改变不了世界:只能再看一眼,不健康就如实失败。
                let observed = self.observe(ctx, args)?;
                if observed.get("healthy") == Some("true") {
                    Ok(Outcome::Ok)
                } else {
                    anyhow::bail!(
                        "健康探针 `{}` 未通过:{}",
                        $key,
                        observed.get("detail").unwrap_or("(无输出)")
                    )
                }
            }
            fn destroy(&self, _c: &dyn Ctx, _a: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
                Ok(Outcome::Ok)
            }
        }
    };
}

probe_type!(Http, "http", |a| {
    let url = arg_str_opt(a, "url").unwrap_or_default();
    let want = a.get("status").and_then(Yaml::as_u64).unwrap_or(200);
    format!(
        "code=$(curl -s -o /dev/null -w '%{{http_code}}' {}); echo \"$code\"; test \"$code\" = '{want}'",
        sh(url)
    )
});

probe_type!(PortOpen, "port_open", |a| {
    let port = a
        .get("port")
        .map(crate::eval::scalar_to_string)
        .unwrap_or_default();
    let host = arg_str_opt(a, "host").unwrap_or("127.0.0.1");
    format!(
        "if command -v nc >/dev/null 2>&1; then nc -z {host} {port}; \
         else timeout 2 bash -c 'echo > /dev/tcp/{host}/{port}'; fi"
    )
});

probe_type!(ServiceActive, "service_active", |a| {
    format!(
        "systemctl is-active --quiet {}",
        sh(arg_str_opt(a, "name").unwrap_or_default())
    )
});

/// `cmd` —— 结构化命令(`argv`+`flags` 或只读探针 `run`)。
///
/// 支持 `creates:` 幂等、`env:`、`chdir:`、`expect:` 期望退出码,以及
/// `async:`/`poll:` 超长任务远端后台轮询;不带 `creates`/`async` 时保持
/// `health:` 只读探针语义。
pub struct CmdProbe;

impl CmdProbe {
    fn full_command(args: &ResolvedArgs) -> String {
        let raw = render_cmd(args);
        let with_dir = match arg_str_opt(args, "chdir") {
            Some(d) => format!("cd {} && {raw}", sh(d)),
            None => raw,
        };
        with_env(args, &with_dir)
    }

    fn expected_code(args: &ResolvedArgs) -> i32 {
        args.get("expect").and_then(Yaml::as_i64).unwrap_or(0) as i32
    }

    fn async_cfg(args: &ResolvedArgs) -> Option<(u64, u64)> {
        let timeout = args
            .get("async")
            .and_then(Yaml::as_u64)
            .filter(|&t| t > 0)?;
        let poll = args.get("poll").and_then(Yaml::as_u64).unwrap_or(10).max(1);
        Some((timeout, poll))
    }
}

impl ResourceType for CmdProbe {
    fn name(&self) -> &'static str {
        "cmd"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        if let Some(path) = arg_str_opt(args, "creates") {
            let (code, _) = ctx.probe(&format!("test -e {}", sh(path)))?;
            return Ok(if code == 0 {
                Observed::present([("creates", "exists".into())])
            } else {
                Observed::absent()
            });
        }
        if Self::async_cfg(args).is_some() {
            // 异步长任务绝不能在 plan/observe 期偷偷执行。
            return Ok(Observed::default());
        }
        let expect = Self::expected_code(args);
        let (code, out) = ctx.probe(&Self::full_command(args))?;
        Ok(Observed::present([
            ("healthy", (code == expect).to_string()),
            ("detail", out.trim().to_string()),
        ]))
    }

    fn diff(&self, input: &DiffInput) -> Change {
        if arg_str_opt(input.args, "creates").is_some() {
            return if input.observed.present {
                Change::Ok
            } else {
                Change::Create(vec![FieldDiff::set(
                    "cmd",
                    truncate(&render_cmd(input.args)),
                )])
            };
        }
        if Self::async_cfg(input.args).is_some() {
            return Change::Unknown("异步 cmd 未声明 `creates:`,无法预演".into());
        }
        if input.observed.get("healthy") == Some("true") {
            Change::Ok
        } else {
            Change::Update(vec![FieldDiff::set(
                "health",
                input.observed.get("detail").unwrap_or("探测失败"),
            )])
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let expect = Self::expected_code(args);
        let command = Self::full_command(args);
        if let Some((timeout, poll)) = Self::async_cfg(args) {
            let (code, out) = ctx.run_async(&command, timeout, poll)?;
            if code != expect {
                anyhow::bail!(
                    "异步命令失败(exit {code}, 期望 {expect}):{command}\n{}",
                    out.trim()
                );
            }
            return Ok(Outcome::Changed);
        }
        if arg_str_opt(args, "creates").is_some() {
            let (code, out) = ctx.run(&command)?;
            if code != expect {
                anyhow::bail!(
                    "命令失败(exit {code}, 期望 {expect}):{command}\n{}",
                    out.trim()
                );
            }
            return Ok(Outcome::Changed);
        }
        let observed = self.observe(ctx, args)?;
        if observed.get("healthy") == Some("true") {
            Ok(Outcome::Ok)
        } else {
            anyhow::bail!(
                "健康探针 `cmd` 未通过:{}",
                observed.get("detail").unwrap_or("(无输出)")
            )
        }
    }

    fn destroy(&self, _c: &dyn Ctx, _a: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        Ok(Outcome::Ok)
    }
}

/// 把 `cmd` 渲染成一条可执行命令行。
///
/// 两种形态:
/// - `run: "自由字符串"` —— 只读探针位的便利写法(过 shell,可用管道);
/// - `argv: [...]` + `flags: [...]` —— **动作位的正规写法**:每个 token 独立引用,
///   直达 execve 语义,注入与引号事故根治;条件是 flag 条目的属性(见 ir::Flag)。
///
/// 关键:`flags` 里 `when` 为假的条目**根本不出现在命令行上** —— 作者不必写
/// `${cond ? "--x" : ""}` 这种空串占位,也就没有把逻辑塞进字符串的动机。
/// 条件求值发生在**解析后、渲染前**,由调用方在 resolve_args 阶段完成;
/// 到这里时 args 里的 flags 已是**筛选过**的最终列表。
pub(crate) fn render_cmd(a: &ResolvedArgs) -> String {
    if let Some(run) = arg_str_opt(a, "run") {
        return run.to_string();
    }
    let mut parts: Vec<String> = match a.get("argv") {
        Some(Yaml::Sequence(items)) => items
            .iter()
            .map(|v| sh(&crate::eval::scalar_to_string(v)))
            .collect(),
        _ => Vec::new(),
    };
    // flags 已在求值期按 when 筛选;这里只负责拼接与转义。
    if let Some(Yaml::Sequence(flags)) = a.get("flags") {
        for f in flags {
            let Some(m) = f.as_mapping() else { continue };
            if let Some(name) = m.get(Yaml::from("name")).and_then(Yaml::as_str) {
                parts.push(sh(name));
            }
            if let Some(v) = m.get(Yaml::from("value")) {
                parts.push(sh(&crate::eval::scalar_to_string(v)));
            }
        }
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::FakeCtx;

    fn args(pairs: &[(&str, Yaml)]) -> ResolvedArgs {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }
    fn diff<T: ResourceType>(t: &T, a: &ResolvedArgs, o: &Observed) -> Change {
        t.diff(&DiffInput {
            args: a,
            observed: o,
            upstream_changed: false,
        })
    }

    #[test]
    fn package_picks_the_list_for_the_targets_family() {
        // 引擎只懂"怎么装";"装什么"是数据(D-017)。
        let ctx = FakeCtx::new()
            .on("echo debian", 0, "debian\n")
            .on("dpkg -s", 1, "");
        let a = args(&[(
            "packages",
            serde_yaml::from_str("{debian: [socat, conntrack], rhel: [socat]}").unwrap(),
        )]);
        let obs = Package.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("missing"), Some("socat,conntrack"));
        assert_eq!(
            diff(&Package, &a, &obs).fields()[0].to_string(),
            "install: socat,conntrack"
        );
    }

    #[test]
    fn package_all_installed_is_a_noop() {
        let ctx = FakeCtx::new()
            .on("echo debian", 0, "debian\n")
            .on("dpkg -s", 0, "");
        let a = args(&[(
            "packages",
            serde_yaml::from_str("{debian: [socat]}").unwrap(),
        )]);
        let obs = Package.observe(&ctx, &a).unwrap();
        assert_eq!(diff(&Package, &a, &obs), Change::Ok);
    }

    #[test]
    fn package_without_a_list_for_this_family_says_so() {
        let ctx = FakeCtx::new().on("echo debian", 0, "debian\n");
        let a = args(&[("packages", serde_yaml::from_str("{rhel: [socat]}").unwrap())]);
        let obs = Package.observe(&ctx, &a).unwrap();
        assert!(matches!(diff(&Package, &a, &obs), Change::Unknown(_)));
    }

    #[test]
    fn shell_with_a_check_becomes_idempotent() {
        let a = args(&[
            ("cmd", Yaml::from("kubeadm init")),
            ("check", Yaml::from("test -f /x")),
        ]);
        assert_eq!(
            diff(
                &Shell,
                &a,
                &Observed::present([("check", "satisfied".into())])
            ),
            Change::Ok
        );
        assert!(matches!(
            diff(&Shell, &a, &Observed::absent()),
            Change::Create(_)
        ));
    }

    #[test]
    fn a_bare_shell_is_unknown_and_its_command_is_truncated_in_the_plan() {
        let long = "x".repeat(200);
        let a = args(&[("cmd", Yaml::from(long.as_str()))]);
        assert!(matches!(
            diff(&Shell, &a, &Observed::default()),
            Change::Unknown(_)
        ));
        assert!(truncate(&long).chars().count() <= 60);
    }

    #[test]
    fn shell_env_reaches_both_the_command_and_its_check() {
        // 曾经的真 bug:`env:` 被接受但从不使用,blueprint 里每个 kubectl 都会失败。
        let ctx = FakeCtx::new().on("", 0, "");
        let mut a = args(&[
            ("cmd", Yaml::from("kubectl get nodes")),
            ("check", Yaml::from("kubectl get ds/x")),
        ]);
        a.insert(
            "env".into(),
            serde_yaml::from_str("{KUBECONFIG: /etc/kubernetes/admin.conf}").unwrap(),
        );
        Shell.observe(&ctx, &a).unwrap();
        Shell.apply(&ctx, &a, &Change::Create(vec![])).unwrap();
        let cmds: Vec<String> = ctx.calls().iter().map(|c| c.text().to_string()).collect();
        assert_eq!(cmds.len(), 2);
        for c in &cmds {
            assert!(
                c.starts_with("KUBECONFIG='/etc/kubernetes/admin.conf' kubectl"),
                "探针与命令都要带上 env:{c}"
            );
        }
    }

    #[test]
    fn shell_without_env_is_left_untouched() {
        let ctx = FakeCtx::new().on("", 0, "");
        let a = args(&[("cmd", Yaml::from("echo hi"))]);
        Shell.apply(&ctx, &a, &Change::Create(vec![])).unwrap();
        assert_eq!(ctx.calls()[0].text(), "echo hi");
    }

    #[test]
    fn shell_destroy_warns_because_there_is_no_inverse() {
        let ctx = FakeCtx::new();
        assert_eq!(
            Shell
                .destroy(&ctx, &args(&[]), &Observed::present([]))
                .unwrap(),
            Outcome::Warn
        );
    }

    #[test]
    fn wait_is_read_only_even_when_it_succeeds() {
        let ctx = FakeCtx::new().on("", 0, "");
        let a = args(&[("port", Yaml::from(9000))]);
        let obs = Wait.observe(&ctx, &a).unwrap();
        assert_eq!(diff(&Wait, &a, &obs), Change::Ok);
        // 即便执行,也报 ok 而不是 changed:它没改变任何东西。
        assert_eq!(Wait.apply(&ctx, &a, &Change::Ok).unwrap(), Outcome::Ok);
    }

    #[test]
    fn wait_stopped_inverts_the_condition() {
        let a = args(&[("port", Yaml::from(9000)), ("state", Yaml::from("stopped"))]);
        let obs = Observed::present([("satisfied", "true".into())]);
        assert!(
            !diff(&Wait, &a, &obs).is_noop(),
            "端口开着但期望关着 → 要等"
        );
    }

    #[test]
    fn wait_probe_falls_back_from_nc_to_dev_tcp() {
        let a = args(&[("port", Yaml::from(9000))]);
        let probe = wait_probe(&a);
        assert!(
            probe.contains("nc -z") && probe.contains("/dev/tcp"),
            "{probe}"
        );
    }

    #[test]
    fn health_probes_fail_loudly_rather_than_reporting_ok() {
        let ctx = FakeCtx::new().on("systemctl is-active", 1, "");
        let a = args(&[("name", Yaml::from("rustfs"))]);
        let obs = ServiceActive.observe(&ctx, &a).unwrap();
        assert!(!diff(&ServiceActive, &a, &obs).is_noop());
        assert!(ServiceActive.apply(&ctx, &a, &Change::Ok).is_err());
    }

    #[test]
    fn http_probe_compares_the_status_code() {
        let a = args(&[
            ("url", Yaml::from("http://x/health")),
            ("status", Yaml::from(200)),
        ]);
        let ctx = FakeCtx::new().on("curl", 0, "200\n");
        let obs = Http.observe(&ctx, &a).unwrap();
        assert_eq!(diff(&Http, &a, &obs), Change::Ok);
        assert!(ctx.calls()[0].text().contains("'200'"), "{:?}", ctx.calls());
    }

    #[test]
    fn structured_cmd_renders_argv_and_flags_with_each_token_quoted() {
        // 每个 token 独立转义 —— 带空格的值不会把命令拆散,注入无从下手。
        let a: ResolvedArgs = serde_yaml::from_str(
            "argv: [kubeadm, init]\nflags:\n  - {name: --pod-network-cidr, value: 10.244.0.0/16}\n  - {name: --upload-certs}\n",
        )
        .unwrap();
        assert_eq!(
            render_cmd(&a),
            "'kubeadm' 'init' '--pod-network-cidr' '10.244.0.0/16' '--upload-certs'"
        );
    }

    #[test]
    fn a_flag_filtered_out_upstream_simply_is_not_there() {
        // 这是"没有地方写三元"的另一半:条件为假的 flag **根本不出现**,
        // 作者不需要用空字符串占位,也就没有把逻辑塞进字符串的动机。
        let a: ResolvedArgs = serde_yaml::from_str(
            "argv: [kubeadm, init]\nflags: [{name: --pod-network-cidr, value: x}]\n",
        )
        .unwrap();
        let rendered = render_cmd(&a);
        assert!(!rendered.contains("upload-certs"), "{rendered}");
        assert!(!rendered.contains("''"), "不该留下空串占位:{rendered}");
    }

    #[test]
    fn a_value_with_spaces_survives_as_one_token() {
        let a: ResolvedArgs =
            serde_yaml::from_str("argv: [echo]\nflags: [{name: --msg, value: \"hello world\"}]\n")
                .unwrap();
        assert_eq!(render_cmd(&a), "'echo' '--msg' 'hello world'");
    }

    #[test]
    fn the_free_form_run_shorthand_still_works_for_probes() {
        // 只读探针位仍可写自由字符串(要管道):限权针对的是**值里的逻辑**,
        // 不是禁止一切 shell。
        let a: ResolvedArgs = serde_yaml::from_str("run: \"kubectl get nodes | wc -l\"\n").unwrap();
        assert_eq!(render_cmd(&a), "kubectl get nodes | wc -l");
    }

    #[test]
    fn image_present_refuses_to_pretend_without_a_closure() {
        let ctx = FakeCtx::new();
        let a = args(&[("material", Yaml::from("img-apiserver"))]);
        assert!(ImagePresent.apply(&ctx, &a, &Change::Ok).is_err());
    }

    #[test]
    fn shell_and_cmd_route_async_tasks_through_run_async() {
        let ctx = FakeCtx::new().on("maintenance.py", 0, "done");
        let a = args(&[
            ("cmd", Yaml::from("python3 maintenance.py")),
            ("async", Yaml::from(10800)),
            ("poll", Yaml::from(10)),
        ]);
        Shell.apply(&ctx, &a, &Change::Create(vec![])).unwrap();
        assert_eq!(
            ctx.calls(),
            vec![crate::ctx::Call::RunAsync(
                "python3 maintenance.py".into(),
                10800,
                10
            )]
        );

        let ctx2 = FakeCtx::new().on("maintenance.py", 0, "ok");
        let a2: ResolvedArgs =
            serde_yaml::from_str("argv: [python3, maintenance.py]\nasync: 3600\npoll: 5\n")
                .unwrap();
        // Async cmd must NEVER execute during observe/plan.
        let obs = CmdProbe.observe(&ctx2, &a2).unwrap();
        assert!(ctx2.calls().is_empty(), "async cmd 不应在 observe 期执行");
        assert!(matches!(diff(&CmdProbe, &a2, &obs), Change::Unknown(_)));

        CmdProbe.apply(&ctx2, &a2, &Change::Create(vec![])).unwrap();
        assert_eq!(
            ctx2.calls(),
            vec![crate::ctx::Call::RunAsync(
                "'python3' 'maintenance.py'".into(),
                3600,
                5
            )]
        );
    }

    #[test]
    fn shell_raw_flag_preserves_bash_parameter_expansion_verbatim() {
        let bp = crate::parse::blueprint_from_str(
            "name: raw-demo\nresources:\n  - shell:\n      raw: true\n      cmd: 'echo ${FOO:-default} $$'\n      check: 'test -n \"${BAR:-ok}\"'\n",
        )
        .unwrap();
        assert!(crate::lint::errors(&crate::lint::lint(&bp)).is_empty());
        let resolved = crate::eval::Scope::default()
            .resolve_args(&bp.resources[0].args)
            .unwrap();
        assert_eq!(
            resolved.get("cmd").and_then(Yaml::as_str),
            Some("echo ${FOO:-default} $$")
        );
        assert_eq!(
            resolved.get("check").and_then(Yaml::as_str),
            Some("test -n \"${BAR:-ok}\"")
        );
    }

    #[test]
    fn shell_script_places_executes_cleans_up_and_records_structured_output() {
        let ctx = FakeCtx::new().on(
            "chmod +x",
            0,
            "done\nCRATER_RESULT: {\"warning\":\"check nic\",\"metrics\":{\"gbps\":100}}\n",
        );
        let a = args(&[
            ("script", Yaml::from("scripts/tune.sh")),
            ("check", Yaml::from("test -f /var/run/tuned")),
        ]);
        let outcome = Shell.apply(&ctx, &a, &Change::Create(vec![])).unwrap();
        assert_eq!(outcome, Outcome::Warn);
        let calls = ctx.calls();
        assert!(
            matches!(&calls[0], crate::ctx::Call::Place(spec, dest) if spec == "scripts/tune.sh" && dest.starts_with("/tmp/.crater-script-")),
            "{calls:?}"
        );
        assert!(
            calls[1].text().contains("rm -f '/tmp/.crater-script-"),
            "{calls:?}"
        );
        let sr = ctx.structured_results();
        assert_eq!(sr.len(), 1);
        assert_eq!(sr[0].warnings, vec!["check nic"]);
        assert_eq!(sr[0].metrics["gbps"], serde_json::json!(100));
    }

    #[test]
    fn shell_structured_blocked_fails_apply_loudly() {
        let ctx = FakeCtx::new().on("echo", 0, "#crater: blocked=peer link down\n");
        let a = args(&[("cmd", Yaml::from("echo hi"))]);
        let err = Shell.apply(&ctx, &a, &Change::Create(vec![])).unwrap_err();
        assert!(err.to_string().contains("peer link down"), "{err}");
    }
}
