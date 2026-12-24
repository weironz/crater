//! 主机基线类内建:`hostname` / `swap` / `kernel_modules` / `sysctl` / `user` / `group`。
//!
//! 这一批全是**试金石逼出来的**(k8s 裁定 E):旧写法里它们各占 2 个 shell 步骤
//! 加一条手写 `check:`(`swapoff -a` + 改 fstab、`modprobe` + `/etc/modules-load.d/`、
//! `sysctl --system` + 探 `ip_forward`)。类型化之后,幂等与退役都是免费的。

use anyhow::Result;

use crate::builtins::file::run_ok;
use crate::eval::{ResolvedArgs, Yaml};
use crate::verbs::*;

/// 内部分隔符:值里不可能出现,用它拼多项比空格安全。
const SEP: &str = "\u{1}";

/// `hostname` —— 目标主机名。kubeadm 之类按 OS hostname 认节点,所以它是状态不是命令。
pub struct Hostname;

impl ResourceType for Hostname {
    fn name(&self) -> &'static str {
        "hostname"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("没有「原来的主机名」可以改回去")
    }
    fn observe(&self, ctx: &dyn Ctx, _args: &ResolvedArgs) -> Result<Observed> {
        let (_, out) = ctx.probe("hostname")?;
        Ok(Observed::present([("name", out.trim().to_string())]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let want = arg_str_opt(input.args, "name").unwrap_or_default();
        match input.observed.get("name") {
            Some(cur) if cur == want => Change::Ok,
            Some(cur) => Change::Update(vec![FieldDiff::change("name", cur, want)]),
            None => Change::Update(vec![FieldDiff::set("name", want)]),
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        run_ok(
            ctx,
            &format!("hostnamectl set-hostname {}", sh(arg_str(args, "name")?)),
        )?;
        Ok(Outcome::Changed)
    }
    fn destroy(&self, _ctx: &dyn Ctx, _args: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // 改回什么?没有"原来的名字"可言 —— 退役时不动主机名是唯一安全的选择。
        Ok(Outcome::Ok)
    }
}

/// `swap` —— k8s 的老朋友:关掉,并且**重启后仍然关着**。
pub struct Swap;

impl ResourceType for Swap {
    fn name(&self) -> &'static str {
        "swap"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("不擅自把 swap 开回来 —— 原来什么样我们并不知道")
    }
    fn observe(&self, ctx: &dyn Ctx, _args: &ResolvedArgs) -> Result<Observed> {
        let (_, active) = ctx.probe("swapon --show --noheadings 2>/dev/null | head -1")?;
        let (fstab, _) = ctx.probe("grep -Eq '^[^#].*[[:space:]]swap[[:space:]]' /etc/fstab")?;
        Ok(Observed::present([
            ("active", (!active.trim().is_empty()).to_string()),
            // fstab 里还有未注释的 swap 行 ⇒ 重启会自己回来。
            ("persisted", (fstab == 0).to_string()),
        ]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let want_off = arg_str_opt(input.args, "state").unwrap_or("disabled") == "disabled";
        let persist = arg_bool(input.args, "persist").unwrap_or(true);
        let active = input.observed.get("active") == Some("true");
        let in_fstab = input.observed.get("persisted") == Some("true");

        let mut fields = Vec::new();
        if want_off && active {
            fields.push(FieldDiff::change("active", "true", "false"));
        }
        if !want_off && !active {
            fields.push(FieldDiff::change("active", "false", "true"));
        }
        // 只关不改 fstab 是最常见的"重启后失效"陷阱 —— 类型化后它是可见的一项。
        if want_off && persist && in_fstab {
            fields.push(FieldDiff::change("fstab", "有 swap 条目", "注释掉"));
        }
        if fields.is_empty() {
            Change::Ok
        } else {
            Change::Update(fields)
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let off = arg_str_opt(args, "state").unwrap_or("disabled") == "disabled";
        if off {
            run_ok(ctx, "swapoff -a")?;
            if arg_bool(args, "persist").unwrap_or(true) {
                run_ok(ctx, r"sed -ri '/\sswap\s/s/^([^#])/#\1/' /etc/fstab")?;
            }
        } else {
            run_ok(ctx, "swapon -a")?;
        }
        Ok(Outcome::Changed)
    }
    fn destroy(&self, _ctx: &dyn Ctx, _args: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // 不擅自把 swap 打开:目标机原来什么样我们并不知道。
        Ok(Outcome::Ok)
    }
}

/// `kernel_modules` —— 加载内核模块,并可持久化到 `/etc/modules-load.d/`。
pub struct KernelModules;

const MODULES_CONF: &str = "/etc/modules-load.d/crater.conf";

/// 把连续空白折叠成单个空格 —— sysctl 的多字段值内核用制表符回读,
/// 人写的是空格,两者语义相同。
fn ws_norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl ResourceType for KernelModules {
    fn name(&self) -> &'static str {
        "kernel_modules"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let mods = list_of(args, "load");
        let (_, out) = ctx.probe("lsmod | awk 'NR>1 {print $1}'")?;
        let loaded: Vec<&str> = out.lines().map(str::trim).collect();
        let missing: Vec<String> = mods
            .iter()
            .filter(|m| !loaded.contains(&m.as_str()))
            .cloned()
            .collect();
        let (persisted, _) = ctx.probe(&format!("test -f {}", sh(MODULES_CONF)))?;
        Ok(Observed::present([
            ("missing", missing.join(",")),
            ("persisted", (persisted == 0).to_string()),
        ]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let missing = input.observed.get("missing").unwrap_or_default();
        let persist = arg_bool(input.args, "persist").unwrap_or(true);
        let persisted = input.observed.get("persisted") == Some("true");
        let mut fields = Vec::new();
        if !missing.is_empty() {
            fields.push(FieldDiff::set("load", missing));
        }
        if persist && !persisted {
            fields.push(FieldDiff::set("persist", MODULES_CONF));
        }
        if fields.is_empty() {
            Change::Ok
        } else {
            Change::Update(fields)
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let mods = list_of(args, "load");
        for m in &mods {
            run_ok(ctx, &format!("modprobe {}", sh(m)))?;
        }
        if arg_bool(args, "persist").unwrap_or(true) {
            ctx.write_file(MODULES_CONF, &format!("{}\n", mods.join("\n")))?;
        }
        Ok(Outcome::Changed)
    }
    /// 退役的痕迹只有那份 persist 配置(不 rmmod)。它没了就没什么可退役的。
    fn destroy_change(&self, observed: &Observed) -> Change {
        if observed.get("persisted") == Some("true") {
            Change::Destroy
        } else {
            Change::Ok
        }
    }
    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // 只撤掉持久化;不 rmmod —— 别的东西可能正用着这些模块。
        if arg_bool(args, "persist").unwrap_or(true) {
            run_ok(ctx, &format!("rm -f {}", sh(MODULES_CONF)))?;
            return Ok(Outcome::Changed);
        }
        Ok(Outcome::Ok)
    }
}

/// `sysctl` —— 内核参数。`set:` 直接给键值,或 `from_material:` 给一份配置文件。
pub struct Sysctl;

const SYSCTL_CONF: &str = "/etc/sysctl.d/99-crater.conf";

impl ResourceType for Sysctl {
    fn name(&self) -> &'static str {
        "sysctl"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let mut wrong = Vec::new();
        for (k, want) in pairs_of(args, "set") {
            let (code, out) = ctx.probe(&format!("sysctl -n {} 2>/dev/null", sh(&k)))?;
            // 探针失败 = 这个键在本机不存在(比如 br_netfilter 还没加载)。
            // 早期版本把 stderr 当成了"当前值",于是错误文本被塞进 diff 里刷屏。
            let current = if code == 0 { out.trim() } else { "(未设置)" };
            // 多字段的 sysctl(如 ip_local_port_range)内核回读用**制表符**分隔,
            // 而人写在蓝图里的是空格。不归一就会永久漂移:值其实一模一样,
            // verify 却天天报警 —— 这种"狼来了"比漏报更伤,报久了没人再看。
            let current = ws_norm(current);
            let want = ws_norm(&want);
            if current != want {
                wrong.push(format!("{k}: {current} → {want}"));
            }
        }
        // 退役的痕迹只有那份 drop-in(运行中的值不回滚)。单独记下来,
        // 好让 destroy 判断"还有没有可退役的东西"。
        let (conf, _) = ctx.probe(&format!("test -f {}", sh(SYSCTL_CONF)))?;
        // 用不可能出现在值里的分隔符,而不是空格 —— 值本身可以带空格。
        Ok(Observed::present([
            ("wrong", wrong.join(SEP)),
            ("conf", (conf == 0).to_string()),
        ]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        if arg_str_opt(input.args, "from_material").is_some() {
            // 文件内容要到执行期才知道 —— 不假装能预演。
            return if input.upstream_changed {
                Change::Update(vec![FieldDiff::set("from_material", "(重新应用)")])
            } else {
                Change::Unknown("`from_material` 的内容需在执行期才能与现实比对".into())
            };
        }
        let wrong = input.observed.get("wrong").unwrap_or_default();
        if wrong.is_empty() {
            Change::Ok
        } else {
            Change::Update(
                wrong
                    .split(SEP)
                    .map(|w| FieldDiff::set("sysctl", w))
                    .collect(),
            )
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        if let Some(m) = arg_str_opt(args, "from_material") {
            ctx.place_material(m, SYSCTL_CONF)?;
        } else {
            let body: String = pairs_of(args, "set")
                .iter()
                .map(|(k, v)| format!("{k} = {v}\n"))
                .collect();
            ctx.write_file(SYSCTL_CONF, &body)?;
        }
        run_ok(ctx, "sysctl --system")?;
        Ok(Outcome::Changed)
    }
    /// 痕迹只有那份 drop-in;它没了就没什么可退役的。
    fn destroy_change(&self, observed: &Observed) -> Change {
        if observed.get("conf") == Some("true") {
            Change::Destroy
        } else {
            Change::Ok
        }
    }
    fn destroy(&self, ctx: &dyn Ctx, _args: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        run_ok(ctx, &format!("rm -f {}", sh(SYSCTL_CONF)))?;
        // 不回滚运行中的值:重启即恢复,强行改回去可能打断正在跑的东西。
        Ok(Outcome::Changed)
    }
}

/// `user` —— 系统用户。
pub struct User;

impl ResourceType for User {
    fn name(&self) -> &'static str {
        "user"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let name = arg_str(args, "name")?;
        let (code, out) = ctx.probe(&format!(
            "getent passwd {} | cut -d: -f3,4,6,7 --output-delimiter='\u{1}'",
            sh(name)
        ))?;
        if code != 0 || out.trim().is_empty() {
            return Ok(Observed::absent());
        }
        let f: Vec<&str> = out.trim().split('\u{1}').collect();
        let g = |i: usize| f.get(i).copied().unwrap_or_default().to_string();
        // passwd 格式:name:x:uid:gid:gecos:home:shell —— 取的是 3,4,6,7 四段。
        // 主组以**组名**呈现(而非 gid),好与蓝图里写的 `group: appsvc` 直接比。
        let gname = {
            let (c, o) = ctx.probe(&format!("getent group {} | cut -d: -f1", sh(&g(1))))?;
            if c == 0 {
                o.trim().to_string()
            } else {
                g(1)
            }
        };
        Ok(Observed::present([
            ("uid", g(0)),
            ("group", gname),
            ("home", g(2)),
            ("shell", g(3)),
        ]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        presence_diff(input, &["uid", "group", "home", "shell"])
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, change: &Change) -> Result<Outcome> {
        let name = arg_str(args, "name")?;
        if matches!(change, Change::Destroy) {
            return self.destroy(ctx, args, &Observed::present([]));
        }
        let mut flags = String::new();
        if arg_bool(args, "system").unwrap_or(false) {
            flags.push_str(" --system");
        }
        for (k, flag) in [
            ("shell", "--shell"),
            ("home", "--home"),
            ("uid", "--uid"),
            ("group", "--gid"),
        ] {
            // arg_scalar_opt 而非 arg_str_opt:uid 常被写成 `type: int`,
            // 后者会返回 None 并静默省掉标志。
            if let Some(v) = arg_scalar_opt(args, k) {
                flags.push_str(&format!(" {flag} {}", sh(&v)));
            }
        }
        let groups = list_of(args, "groups");
        if !groups.is_empty() {
            flags.push_str(&format!(" --groups {}", sh(&groups.join(","))));
        }
        let verb = if matches!(change, Change::Create(_)) {
            "useradd"
        } else {
            "usermod"
        };
        run_ok(ctx, &format!("{verb}{flags} {}", sh(name)))?;
        Ok(Outcome::Changed)
    }
    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        run_ok(ctx, &format!("userdel {}", sh(arg_str(args, "name")?)))?;
        Ok(Outcome::Changed)
    }
}

/// `group` —— 系统组。
pub struct Group;

impl ResourceType for Group {
    fn name(&self) -> &'static str {
        "group"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let (code, out) = ctx.probe(&format!("getent group {}", sh(arg_str(args, "name")?)))?;
        Ok(if code == 0 && !out.trim().is_empty() {
            // getent 格式:name:x:gid:members —— 第三段是 gid。
            let gid = out.trim().split(':').nth(2).unwrap_or_default().to_string();
            Observed::present([("gid", gid)])
        } else {
            Observed::absent()
        })
    }
    fn diff(&self, input: &DiffInput) -> Change {
        presence_diff(input, &["gid"])
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, change: &Change) -> Result<Outcome> {
        if matches!(change, Change::Destroy) {
            return self.destroy(ctx, args, &Observed::present([]));
        }
        let sys = if arg_bool(args, "system").unwrap_or(false) {
            " --system"
        } else {
            ""
        };
        let gid = arg_scalar_opt(args, "gid")
            .map(|g| format!(" --gid {}", sh(&g)))
            .unwrap_or_default();
        // `-f` 让"已存在"不算错;但已存在时 groupadd 不会改 gid,
        // 所以 gid 不符要走 groupmod。
        let name = arg_str(args, "name")?;
        if matches!(change, Change::Update(_)) && !gid.is_empty() {
            run_ok(ctx, &format!("groupmod{gid} {}", sh(name)))?;
            return Ok(Outcome::Changed);
        }
        run_ok(ctx, &format!("groupadd -f{sys}{gid} {}", sh(name)))?;
        Ok(Outcome::Changed)
    }
    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        run_ok(ctx, &format!("groupdel {}", sh(arg_str(args, "name")?)))?;
        Ok(Outcome::Changed)
    }
}

/// present/absent 型资源的共用 diff。
fn presence_diff(input: &DiffInput, compare: &[&str]) -> Change {
    let want_present = arg_str_opt(input.args, "state").unwrap_or("present") == "present";
    match (want_present, input.observed.present) {
        (true, false) => Change::Create(vec![FieldDiff::set(
            "name",
            arg_str_opt(input.args, "name").unwrap_or_default(),
        )]),
        (false, true) => Change::Destroy,
        (false, false) => Change::Ok,
        (true, true) => {
            let fields: Vec<FieldDiff> = compare
                .iter()
                .filter_map(|k| {
                    let want = arg_str_opt(input.args, k)?;
                    let have = input.observed.get(k)?;
                    (want != have).then(|| FieldDiff::change(k, have, want))
                })
                .collect();
            if fields.is_empty() {
                Change::Ok
            } else {
                Change::Update(fields)
            }
        }
    }
}

fn list_of(args: &ResolvedArgs, key: &str) -> Vec<String> {
    match args.get(key) {
        Some(Yaml::Sequence(items)) => items.iter().map(crate::eval::scalar_to_string).collect(),
        Some(Yaml::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn pairs_of(args: &ResolvedArgs, key: &str) -> Vec<(String, String)> {
    match args.get(key) {
        Some(Yaml::Mapping(m)) => m
            .iter()
            .map(|(k, v)| {
                (
                    crate::eval::scalar_to_string(k),
                    crate::eval::scalar_to_string(v),
                )
            })
            .collect(),
        _ => Vec::new(),
    }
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
    fn swap_catches_the_classic_reboot_trap() {
        // 只 `swapoff -a` 不改 fstab —— 重启后 swap 自己回来,k8s 再次拒绝启动。
        // 类型化之后这一项在 plan 里是**看得见**的。
        let a = args(&[
            ("state", Yaml::from("disabled")),
            ("persist", Yaml::from(true)),
        ]);
        let obs = Observed::present([("active", "false".into()), ("persisted", "true".into())]);
        let c = diff(&Swap, &a, &obs);
        assert_eq!(c.fields()[0].to_string(), "fstab: 有 swap 条目 → 注释掉");
    }

    #[test]
    fn swap_already_off_and_persisted_is_a_noop() {
        let a = args(&[("state", Yaml::from("disabled"))]);
        let obs = Observed::present([("active", "false".into()), ("persisted", "false".into())]);
        assert_eq!(diff(&Swap, &a, &obs), Change::Ok);
    }

    #[test]
    fn swap_destroy_does_not_turn_swap_back_on() {
        // 目标机原来什么样我们并不知道 —— 擅自开回来是越权。
        let ctx = FakeCtx::new();
        assert_eq!(
            Swap.destroy(&ctx, &args(&[]), &Observed::present([]))
                .unwrap(),
            Outcome::Ok
        );
        assert!(ctx.calls().is_empty());
    }

    #[test]
    fn kernel_modules_reports_only_the_missing_ones() {
        let ctx = FakeCtx::new()
            .on("lsmod", 0, "overlay\nbr_netfilter\next4\n")
            .on("test -f", 0, "");
        let a = args(&[(
            "load",
            serde_yaml::from_str("[overlay, br_netfilter, nf_conntrack]").unwrap(),
        )]);
        let obs = KernelModules.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("missing"), Some("nf_conntrack"));
        let c = diff(&KernelModules, &a, &obs);
        assert_eq!(c.fields()[0].to_string(), "load: nf_conntrack");
    }

    #[test]
    fn kernel_modules_destroy_does_not_rmmod() {
        // 别的东西可能正用着这些模块。
        let ctx = FakeCtx::new().on("rm", 0, "");
        KernelModules
            .destroy(&ctx, &args(&[]), &Observed::present([]))
            .unwrap();
        let cmds: Vec<String> = ctx.calls().iter().map(|c| c.text().to_string()).collect();
        assert!(!cmds.iter().any(|c| c.contains("rmmod")), "{cmds:?}");
        assert!(cmds[0].contains("modules-load.d"), "{cmds:?}");
    }

    #[test]
    fn sysctl_reports_each_wrong_key_with_both_values() {
        let ctx = FakeCtx::new()
            .on("sysctl -n 'net.ipv4.ip_forward'", 0, "0\n")
            .on("sysctl -n", 0, "1\n");
        let a = args(&[(
            "set",
            serde_yaml::from_str("{net.ipv4.ip_forward: 1, net.bridge.bridge-nf-call-iptables: 1}")
                .unwrap(),
        )]);
        let obs = Sysctl.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("wrong"), Some("net.ipv4.ip_forward: 0 → 1"));
        assert!(!diff(&Sysctl, &a, &obs).is_noop());
    }

    #[test]
    fn a_kernel_key_that_does_not_exist_yet_reads_as_unset_not_as_an_error_message() {
        // br_netfilter 尚未加载时 `sysctl -n` 会往 stderr 吐一段话。
        // 早期版本把它当成"当前值",于是 diff 里刷出一堆碎片。
        let ctx = FakeCtx::new().on("sysctl -n", 1, "cannot stat /proc/sys/...: No such file");
        let a = args(&[(
            "set",
            serde_yaml::from_str("{net.bridge.bridge-nf-call-iptables: 1}").unwrap(),
        )]);
        let obs = Sysctl.observe(&ctx, &a).unwrap();
        assert_eq!(
            obs.get("wrong"),
            Some("net.bridge.bridge-nf-call-iptables: (未设置) → 1")
        );
        let c = diff(&Sysctl, &a, &obs);
        assert_eq!(c.fields().len(), 1, "一个键就该是一项:{:?}", c.fields());
    }

    #[test]
    fn multiple_wrong_keys_stay_one_line_each() {
        let ctx = FakeCtx::new().on("sysctl -n", 0, "0\n");
        let a = args(&[(
            "set",
            serde_yaml::from_str("{a.b: 1, c.d: 1, e.f: 1}").unwrap(),
        )]);
        let obs = Sysctl.observe(&ctx, &a).unwrap();
        assert_eq!(diff(&Sysctl, &a, &obs).fields().len(), 3);
    }

    #[test]
    fn sysctl_all_correct_is_a_noop() {
        let ctx = FakeCtx::new().on("sysctl -n", 0, "1\n");
        let a = args(&[(
            "set",
            serde_yaml::from_str("{net.ipv4.ip_forward: 1}").unwrap(),
        )]);
        let obs = Sysctl.observe(&ctx, &a).unwrap();
        assert_eq!(diff(&Sysctl, &a, &obs), Change::Ok);
    }

    #[test]
    fn hostname_compares_against_reality() {
        let a = args(&[("name", Yaml::from("n11"))]);
        assert_eq!(
            diff(&Hostname, &a, &Observed::present([("name", "n11".into())])),
            Change::Ok
        );
        let c = diff(
            &Hostname,
            &a,
            &Observed::present([("name", "ubuntu".into())]),
        );
        assert_eq!(c.fields()[0].to_string(), "name: ubuntu → n11");
    }

    #[test]
    fn hostname_destroy_leaves_the_machine_alone() {
        let ctx = FakeCtx::new();
        Hostname
            .destroy(&ctx, &args(&[]), &Observed::present([]))
            .unwrap();
        assert!(ctx.calls().is_empty(), "没有'原来的名字'可以改回去");
    }

    #[test]
    fn user_create_update_and_absent_are_all_expressible() {
        let a = args(&[
            ("name", Yaml::from("app")),
            ("shell", Yaml::from("/bin/bash")),
        ]);
        assert!(matches!(
            diff(&User, &a, &Observed::absent()),
            Change::Create(_)
        ));
        assert_eq!(
            diff(
                &User,
                &a,
                &Observed::present([("shell", "/bin/bash".into())])
            ),
            Change::Ok
        );
        let c = diff(
            &User,
            &a,
            &Observed::present([("shell", "/usr/sbin/nologin".into())]),
        );
        assert_eq!(
            c.fields()[0].to_string(),
            "shell: /usr/sbin/nologin → /bin/bash"
        );

        let absent = args(&[("name", Yaml::from("app")), ("state", Yaml::from("absent"))]);
        assert_eq!(
            diff(&User, &absent, &Observed::present([])),
            Change::Destroy
        );
        assert_eq!(diff(&User, &absent, &Observed::absent()), Change::Ok);
    }

    #[test]
    fn group_probes_getent_and_is_idempotent() {
        let ctx = FakeCtx::new().on("getent group", 0, "docker:x:999:\n");
        let a = args(&[("name", Yaml::from("docker"))]);
        let obs = Group.observe(&ctx, &a).unwrap();
        assert!(obs.present);
        assert_eq!(diff(&Group, &a, &obs), Change::Ok);
    }
}

// ============================================================ 时区与时钟

/// `timezone` —— 系统时区。
///
/// 时区只影响**显示**,不影响时间本身。但机群时区不一致会让"跨机对日志"变成
/// 苦差事:同一件事在三台机器上写着三个时刻,排查时先得在脑子里做减法。
/// 所以它值得是期望态,而不是一条 `timedatectl set-timezone`。
pub struct Timezone;

impl ResourceType for Timezone {
    fn name(&self) -> &'static str {
        "timezone"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("没有「原来的时区」可以改回去")
    }

    fn observe(&self, ctx: &dyn Ctx, _args: &ResolvedArgs) -> Result<Observed> {
        let (code, out) = ctx.probe("timedatectl show -p Timezone --value")?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        Ok(Observed::present([("name", out.trim().to_string())]))
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want = arg_str_opt(input.args, "name").unwrap_or_default();
        match input.observed.get("name") {
            Some(cur) if cur == want => Change::Ok,
            Some(cur) => Change::Update(vec![FieldDiff::change("name", cur, want)]),
            None => Change::Update(vec![FieldDiff::set("name", want)]),
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        run_ok(
            ctx,
            &format!("timedatectl set-timezone {}", sh(arg_str(args, "name")?)),
        )?;
        Ok(Outcome::Changed)
    }

    fn destroy(&self, _ctx: &dyn Ctx, _args: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // 与 hostname 同理:没有"原来的时区"可以改回去。
        Ok(Outcome::Ok)
    }
}

/// systemd-timesyncd 的配置落点。用 drop-in 而不是改主配置 ——
/// 主配置属于发行版,发行版升级时会与我们的改动打架。
const TIMESYNC_DROPIN: &str = "/etc/systemd/timesyncd.conf.d/99-crater.conf";

/// `time_sync` —— 时钟同步。
///
/// **"启用了同步"和"已经同步上"是两件事**,这里分别观察 `NTP` 与
/// `NTPSynchronized`。只看前者会让一台刚开机、时钟还差几百毫秒的机器显示为绿灯
/// —— 而 etcd 的仲裁和证书有效期恰恰吃这几百毫秒。跨主机比时间戳的一切判据,
/// 精度下限都是它(见 library/selftest 的实测:未收敛的虚机偏差 124ms)。
pub struct TimeSync;

impl ResourceType for TimeSync {
    fn name(&self) -> &'static str {
        "time_sync"
    }

    fn retire_note(&self) -> Option<&'static str> {
        Some("关掉时钟同步对这台机器上其它东西是纯粹的伤害")
    }

    fn observe(&self, ctx: &dyn Ctx, _args: &ResolvedArgs) -> Result<Observed> {
        let cmd = format!(
            "timedatectl show -p NTP --value; printf '{SEP}'; \
             timedatectl show -p NTPSynchronized --value; printf '{SEP}'; \
             cat {} 2>/dev/null | grep -i '^NTP=' | head -1 | cut -d= -f2-; printf '{SEP}'; \
             {{ timedatectl show-timesync -p SystemNTPServers --value 2>/dev/null \
                || chronyc -n sources 2>/dev/null | awk 'NR>2 {{print $2}}' | paste -sd' ' - \
                || true; }}",
            sh(TIMESYNC_DROPIN)
        );
        let (_, out) = ctx.probe(&cmd)?;
        let p: Vec<&str> = out.split(SEP).collect();
        let mut obs = Observed::present([
            ("enabled", p.first().unwrap_or(&"").trim().to_string()),
            ("synced", p.get(1).unwrap_or(&"").trim().to_string()),
            ("servers", p.get(2).unwrap_or(&"").trim().to_string()),
        ]);
        if let Some(rt) = p.get(3) {
            obs.fields
                .insert("runtime_servers".to_string(), rt.trim().to_string());
        }
        Ok(obs)
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_on = arg_bool(input.args, "enabled").unwrap_or(true);
        let want_servers = servers_of(input.args);
        let obs = input.observed;
        let is_on = obs.get("enabled") == Some("yes");
        let synced = obs.get("synced") == Some("yes");
        let have_servers = obs.get("servers").unwrap_or_default();

        let mut fields = Vec::new();
        if want_on != is_on {
            fields.push(FieldDiff::change(
                "enabled",
                is_on.to_string(),
                want_on.to_string(),
            ));
        }
        if !want_servers.is_empty() && have_servers != want_servers {
            fields.push(FieldDiff::change(
                "servers",
                if have_servers.is_empty() {
                    "(系统默认)"
                } else {
                    have_servers
                },
                &want_servers,
            ));
        }
        // 以服务实际加载的 NTP 源为准:即便 drop-in 文件内容对了,若文件权限为 0600
        // 导致 systemd-timesyncd 读不到或尚未重载,runtime_servers 会为空或不含期望源。
        if want_on && is_on && !want_servers.is_empty() && fields.is_empty() {
            if let Some(rt) = obs.get("runtime_servers") {
                let loaded: std::collections::BTreeSet<&str> = rt.split_whitespace().collect();
                let all_loaded = want_servers
                    .split_whitespace()
                    .all(|srv| loaded.contains(srv));
                if !all_loaded {
                    fields.push(FieldDiff::change(
                        "runtime_servers",
                        if rt.is_empty() {
                            "(未加载/系统默认)"
                        } else {
                            rt
                        },
                        &want_servers,
                    ));
                }
            }
        }
        // 已启用但**还没同步上**:这不是"配置不对",是"还没到位"。
        // 报出来而不是当绿灯 —— 否则跨主机计时的判据会建立在流沙上。
        if want_on && is_on && !synced && fields.is_empty() {
            return Change::Update(vec![FieldDiff::change("synced", "no", "yes(等待收敛)")]);
        }
        if fields.is_empty() {
            Change::Ok
        } else {
            Change::Update(fields)
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let want_on = arg_bool(args, "enabled").unwrap_or(true);
        let servers = servers_of(args);

        if !servers.is_empty() {
            run_ok(
                ctx,
                &format!("mkdir -p \"$(dirname {})\"", sh(TIMESYNC_DROPIN)),
            )?;
            ctx.write_file(TIMESYNC_DROPIN, &format!("[Time]\nNTP={servers}\n"))?;
            // 显式保证 0644:systemd-timesyncd 以非 root 用户运行,0600 会导致静默回退系统默认源。
            run_ok(ctx, &format!("chmod 0644 {}", sh(TIMESYNC_DROPIN)))?;
        }
        run_ok(
            ctx,
            &format!(
                "timedatectl set-ntp {}",
                if want_on { "true" } else { "false" }
            ),
        )?;
        if want_on {
            // 改了服务器就得重启守护进程,否则新配置要等下一次轮换才生效。
            // 仅当 systemd-timesyncd 存在时重启;用 chrony 的系统静默跳过。
            let _ = ctx.run(
                "if systemctl cat systemd-timesyncd >/dev/null 2>&1; then systemctl restart systemd-timesyncd; fi",
            )?;
        }

        if want_on && arg_bool(args, "wait").unwrap_or(false) {
            // 等**真的同步上**。不等的话,紧随其后的 kubeadm 可能拿着偏了几百毫秒
            // 的时钟去签证书 —— 那种失败发生在很久以后,且极难归因。
            let (code, _) = ctx.run(
                "for i in $(seq 1 60); do \
                   [ \"$(timedatectl show -p NTPSynchronized --value)\" = yes ] && exit 0; \
                   sleep 1; done; exit 1",
            )?;
            if code != 0 {
                // 软失败:同步不上通常是网络,不该让整个部署停摆,但必须留痕。
                return Ok(Outcome::Warn);
            }
        }
        Ok(Outcome::Changed)
    }

    fn destroy(&self, _ctx: &dyn Ctx, _args: &ResolvedArgs, _o: &Observed) -> Result<Outcome> {
        // 退役时不关时钟同步 —— 那对这台机器上**其它**东西是纯粹的伤害。
        Ok(Outcome::Ok)
    }
}

/// `servers:` 归一成 timesyncd 认的空格分隔串。
fn servers_of(args: &ResolvedArgs) -> String {
    match args.get("servers") {
        Some(crate::eval::Yaml::Sequence(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect::<Vec<_>>()
            .join(" "),
        Some(one) => one.as_str().unwrap_or_default().to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod time_tests {
    use super::*;
    use crate::ctx::FakeCtx;
    use crate::eval::Yaml;

    fn args(pairs: &[(&str, &str)]) -> ResolvedArgs {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Yaml::from(*v)))
            .collect()
    }
    fn diff_of(t: &dyn ResourceType, a: &ResolvedArgs, o: &Observed) -> Change {
        t.diff(&DiffInput {
            args: a,
            observed: o,
            upstream_changed: false,
        })
    }
    /// timedatectl 的三段应答:NTP / NTPSynchronized / drop-in 里的 servers
    fn ts(ntp: &str, synced: &str, servers: &str) -> FakeCtx {
        FakeCtx::new().on(
            "timedatectl show -p NTP",
            0,
            &format!("{ntp}{SEP}{synced}{SEP}{servers}"),
        )
    }

    // ---------------------------------------------------------- timezone

    #[test]
    fn a_multi_field_sysctl_does_not_drift_forever_on_whitespace() {
        // 内核回读 ip_local_port_range 用**制表符**,人写在蓝图里的是空格。
        // 不归一就会永久漂移:值一模一样,verify 却天天报警 ——
        // 这种"狼来了"比漏报更伤,报久了没人再看真的告警。
        let ctx = FakeCtx::new().on("sysctl -n", 0, "10000\t65000\n");
        let mut a = ResolvedArgs::new();
        a.insert(
            "set".into(),
            serde_yaml::from_str("{net.ipv4.ip_local_port_range: \"10000 65000\"}").unwrap(),
        );
        let obs = Sysctl.observe(&ctx, &a).unwrap();
        assert_eq!(obs.get("wrong"), Some(""), "空白差异被当成了漂移:{obs:?}");
    }

    #[test]
    fn a_real_sysctl_difference_is_still_caught() {
        // 别把归一扩大成"什么差异都忽略"。
        let ctx = FakeCtx::new().on("sysctl -n", 0, "10000\t60000\n");
        let mut a = ResolvedArgs::new();
        a.insert(
            "set".into(),
            serde_yaml::from_str("{net.ipv4.ip_local_port_range: \"10000 65000\"}").unwrap(),
        );
        let obs = Sysctl.observe(&ctx, &a).unwrap();
        assert!(obs.get("wrong").unwrap().contains("65000"), "{obs:?}");
    }

    #[test]
    fn a_matching_timezone_is_a_noop() {
        let ctx = FakeCtx::new().on("timedatectl show -p Timezone", 0, "Asia/Shanghai\n");
        let a = args(&[("name", "Asia/Shanghai")]);
        let obs = Timezone.observe(&ctx, &a).unwrap();
        assert_eq!(diff_of(&Timezone, &a, &obs), Change::Ok);
    }

    #[test]
    fn a_different_timezone_shows_both_sides() {
        let ctx = FakeCtx::new().on("timedatectl show -p Timezone", 0, "UTC\n");
        let a = args(&[("name", "Asia/Shanghai")]);
        let obs = Timezone.observe(&ctx, &a).unwrap();
        match diff_of(&Timezone, &a, &obs) {
            Change::Update(f) => assert_eq!(f[0].to_string(), "name: UTC → Asia/Shanghai"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn observing_a_timezone_writes_nothing() {
        let ctx = FakeCtx::new().on("timedatectl show -p Timezone", 0, "UTC\n");
        Timezone.observe(&ctx, &args(&[("name", "UTC")])).unwrap();
        assert!(ctx.writes().is_empty(), "{:?}", ctx.writes());
    }

    #[test]
    fn destroying_a_timezone_changes_nothing() {
        // 没有"原来的时区"可以改回去 —— 与 hostname 同理。
        let ctx = FakeCtx::new();
        assert_eq!(
            Timezone
                .destroy(&ctx, &args(&[("name", "UTC")]), &Observed::absent())
                .unwrap(),
            Outcome::Ok
        );
        assert!(ctx.calls().is_empty());
    }

    // ---------------------------------------------------------- time_sync

    #[test]
    fn enabled_but_not_yet_synced_is_not_a_green_light() {
        // 这是本类型存在的**全部理由**:一台刚开机、时钟还差几百毫秒的机器,
        // 只看 NTP=yes 会显示绿灯 —— 而 etcd 仲裁与证书有效期恰恰吃这几百毫秒。
        let ctx = ts("yes", "no", "");
        let a = ResolvedArgs::new();
        let obs = TimeSync.observe(&ctx, &a).unwrap();
        match diff_of(&TimeSync, &a, &obs) {
            Change::Update(f) => assert!(f[0].to_string().contains("synced"), "{f:?}"),
            other => panic!("已启用但没同步上,不该是 {other:?}"),
        }
    }

    #[test]
    fn enabled_and_synced_is_a_noop() {
        let ctx = ts("yes", "yes", "");
        let a = ResolvedArgs::new();
        let obs = TimeSync.observe(&ctx, &a).unwrap();
        assert_eq!(diff_of(&TimeSync, &a, &obs), Change::Ok);
    }

    #[test]
    fn a_disabled_clock_is_reported_as_such() {
        let ctx = ts("no", "no", "");
        let a = ResolvedArgs::new();
        let obs = TimeSync.observe(&ctx, &a).unwrap();
        match diff_of(&TimeSync, &a, &obs) {
            Change::Update(f) => assert_eq!(f[0].to_string(), "enabled: false → true"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn changed_servers_are_detected() {
        let ctx = ts("yes", "yes", "ntp.ubuntu.com");
        let mut a = ResolvedArgs::new();
        a.insert(
            "servers".into(),
            serde_yaml::from_str("[ntp.aliyun.com, cn.pool.ntp.org]").unwrap(),
        );
        let obs = TimeSync.observe(&ctx, &a).unwrap();
        match diff_of(&TimeSync, &a, &obs) {
            Change::Update(f) => assert_eq!(
                f[0].to_string(),
                "servers: ntp.ubuntu.com → ntp.aliyun.com cn.pool.ntp.org"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn matching_servers_are_a_noop_so_it_does_not_rewrite_every_run() {
        let ctx = ts("yes", "yes", "ntp.aliyun.com cn.pool.ntp.org");
        let mut a = ResolvedArgs::new();
        a.insert(
            "servers".into(),
            serde_yaml::from_str("[ntp.aliyun.com, cn.pool.ntp.org]").unwrap(),
        );
        let obs = TimeSync.observe(&ctx, &a).unwrap();
        assert_eq!(diff_of(&TimeSync, &a, &obs), Change::Ok);
    }

    #[test]
    fn servers_go_into_a_dropin_not_the_distro_config() {
        // 改发行版的主配置会在系统升级时打架;drop-in 才是可维护的落点。
        let ctx = FakeCtx::new().on("", 0, "");
        let mut a = ResolvedArgs::new();
        a.insert(
            "servers".into(),
            serde_yaml::from_str("[ntp.aliyun.com]").unwrap(),
        );
        TimeSync.apply(&ctx, &a, &Change::Update(vec![])).unwrap();
        let body = ctx.written_file(TIMESYNC_DROPIN).expect("应写 drop-in");
        assert_eq!(body, "[Time]\nNTP=ntp.aliyun.com\n");
        assert!(
            ctx.written_file("/etc/systemd/timesyncd.conf").is_none(),
            "不该动主配置"
        );
    }

    #[test]
    fn waiting_for_convergence_that_never_comes_is_a_warn_not_a_hard_failure() {
        // 同步不上通常是网络,不该让整个部署停摆 —— 但必须留痕。
        let ctx = FakeCtx::new()
            .on("timedatectl set-ntp", 0, "")
            .on("seq 1 60", 1, "");
        let mut a = ResolvedArgs::new();
        a.insert("wait".into(), Yaml::from(true));
        assert_eq!(
            TimeSync.apply(&ctx, &a, &Change::Update(vec![])).unwrap(),
            Outcome::Warn
        );
    }

    #[test]
    fn destroying_time_sync_leaves_the_clock_alone() {
        // 关掉同步对这台机器上**其它**东西是纯粹的伤害。
        let ctx = FakeCtx::new();
        assert_eq!(
            TimeSync
                .destroy(&ctx, &ResolvedArgs::new(), &Observed::absent())
                .unwrap(),
            Outcome::Ok
        );
        assert!(ctx.calls().is_empty());
    }

    #[test]
    fn observing_time_sync_writes_nothing() {
        let ctx = ts("yes", "yes", "");
        TimeSync.observe(&ctx, &ResolvedArgs::new()).unwrap();
        assert!(ctx.writes().is_empty(), "{:?}", ctx.writes());
    }

    #[test]
    fn time_sync_flags_unloaded_runtime_servers_even_when_dropin_matches() {
        let ctx = FakeCtx::new().on("timedatectl", 0, "yes\u{1}yes\u{1}10.0.0.1\u{1}");
        let mut a = ResolvedArgs::new();
        a.insert(
            "servers".into(),
            serde_yaml::from_str("[10.0.0.1]").unwrap(),
        );
        let obs = TimeSync.observe(&ctx, &a).unwrap();
        match diff_of(&TimeSync, &a, &obs) {
            Change::Update(fs) => {
                assert!(fs.iter().any(|f| f.field == "runtime_servers"), "{fs:?}");
            }
            other => panic!("expected runtime_servers drift, got {other:?}"),
        }
    }
}

// ================================================================ kernel_cmdline

const DEFAULT_GRUB_FILE: &str = "/etc/default/grub";

/// `kernel_cmdline` —— 内核启动参数(`GRUB_CMDLINE_LINUX`,如 `iommu=pt` / `intel_iommu=on`)。
///
/// `observe` 同时对比 GRUB 配置文件与 `/proc/cmdline`:配置已落盘但内核尚未重启生效时
/// 在观测字段中标注 `reboot_required=true`,而 `apply` 落盘后同样通过结构化事件上报。
pub struct KernelCmdline;

fn grub_file_of(args: &ResolvedArgs) -> &str {
    arg_str_opt(args, "grub_file").unwrap_or(DEFAULT_GRUB_FILE)
}

fn desired_cmdline_params(args: &ResolvedArgs) -> Vec<String> {
    match args.get("params") {
        Some(crate::eval::Yaml::Sequence(items)) => items
            .iter()
            .filter_map(|v| v.as_str().map(str::trim))
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        Some(crate::eval::Yaml::String(s)) => s.split_whitespace().map(str::to_string).collect(),
        _ => Vec::new(),
    }
}

fn parse_grub_var(content: &str, var: &str) -> Vec<String> {
    let prefix = format!("{var}=");
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(&prefix) {
            let unquoted = rest.trim().trim_matches('"').trim_matches('\'');
            return unquoted.split_whitespace().map(str::to_string).collect();
        }
    }
    Vec::new()
}

fn update_grub_cmdline_content(content: &str, params: &[String], want_present: bool) -> String {
    let mut existing = parse_grub_var(content, "GRUB_CMDLINE_LINUX");
    if want_present {
        for p in params {
            if !existing.iter().any(|e| e == p) {
                existing.push(p.clone());
            }
        }
    } else {
        existing.retain(|e| !params.iter().any(|p| p == e));
    }
    let new_line = format!("GRUB_CMDLINE_LINUX=\"{}\"", existing.join(" "));
    let mut found = false;
    let mut lines: Vec<String> = content
        .lines()
        .map(|l| {
            if l.trim_start().starts_with("GRUB_CMDLINE_LINUX=") {
                found = true;
                new_line.clone()
            } else {
                l.to_string()
            }
        })
        .collect();
    if !found {
        lines.push(new_line);
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

const REGEN_GRUB_CMD: &str = "\
if command -v update-grub >/dev/null 2>&1; then \
  update-grub; \
elif command -v grub2-mkconfig >/dev/null 2>&1; then \
  if [ -d /sys/firmware/efi ] && [ -f /boot/efi/EFI/redhat/grub.cfg ]; then \
    grub2-mkconfig -o /boot/efi/EFI/redhat/grub.cfg; \
  else \
    grub2-mkconfig -o /boot/grub2/grub.cfg; \
  fi; \
elif command -v grub-mkconfig >/dev/null 2>&1; then \
  grub-mkconfig -o /boot/grub/grub.cfg; \
fi";

impl ResourceType for KernelCmdline {
    fn name(&self) -> &'static str {
        "kernel_cmdline"
    }

    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let grub = grub_file_of(args);
        let cmd = format!(
            "cat {} 2>/dev/null; printf '{SEP}'; cat /proc/cmdline 2>/dev/null || true",
            sh(grub)
        );
        let (_, out) = ctx.probe(&cmd)?;
        let (grub_raw, active_raw) = out.split_once(SEP).unwrap_or((&out, ""));
        let configured = parse_grub_var(grub_raw, "GRUB_CMDLINE_LINUX");
        let mut configured_all = configured.clone();
        for tok in parse_grub_var(grub_raw, "GRUB_CMDLINE_LINUX_DEFAULT") {
            if !configured_all.contains(&tok) {
                configured_all.push(tok);
            }
        }
        let active: Vec<String> = active_raw.split_whitespace().map(str::to_string).collect();

        let want_present = arg_str_opt(args, "state").unwrap_or("present") != "absent";
        let desired = desired_cmdline_params(args);
        let active_matches = if want_present {
            desired.iter().all(|p| active.iter().any(|a| a == p))
        } else {
            desired.iter().all(|p| !active.iter().any(|a| a == p))
        };
        let config_matches = if want_present {
            desired
                .iter()
                .all(|p| configured_all.iter().any(|c| c == p))
        } else {
            desired.iter().all(|p| !configured.iter().any(|c| c == p))
        };
        let reboot_required = config_matches && !active_matches;

        Ok(Observed::present([
            ("configured", configured.join(" ")),
            ("configured_all", configured_all.join(" ")),
            ("active", active.join(" ")),
            ("reboot_required", reboot_required.to_string()),
        ]))
    }

    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") != "absent";
        let desired = desired_cmdline_params(input.args);
        if desired.is_empty() {
            return Change::Ok;
        }
        let configured_all: Vec<&str> = input
            .observed
            .get("configured_all")
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let configured: Vec<&str> = input
            .observed
            .get("configured")
            .unwrap_or_default()
            .split_whitespace()
            .collect();

        let mut fields = Vec::new();
        if want_present {
            let missing: Vec<&String> = desired
                .iter()
                .filter(|p| !configured_all.contains(&p.as_str()))
                .collect();
            if !missing.is_empty() {
                fields.push(FieldDiff::change(
                    "GRUB_CMDLINE_LINUX",
                    configured.join(" "),
                    format!(
                        "{} (重启后生效)",
                        missing
                            .iter()
                            .map(|s| format!("+{s}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                ));
            }
        } else {
            let present: Vec<&String> = desired
                .iter()
                .filter(|p| configured.contains(&p.as_str()))
                .collect();
            if !present.is_empty() {
                fields.push(FieldDiff::change(
                    "GRUB_CMDLINE_LINUX",
                    configured.join(" "),
                    format!(
                        "{} (重启后生效)",
                        present
                            .iter()
                            .map(|s| format!("-{s}"))
                            .collect::<Vec<_>>()
                            .join(" ")
                    ),
                ));
            }
        }

        if fields.is_empty() {
            Change::Ok
        } else {
            Change::Update(fields)
        }
    }

    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let grub = grub_file_of(args);
        let want_present = arg_str_opt(args, "state").unwrap_or("present") != "absent";
        let desired = desired_cmdline_params(args);
        let (_, current) = ctx.probe(&format!("cat {} 2>/dev/null || true", sh(grub)))?;
        let updated = update_grub_cmdline_content(&current, &desired, want_present);
        ctx.write_file(grub, &updated)?;
        run_ok(ctx, REGEN_GRUB_CMD)?;
        ctx.record_structured(crate::structured::StructuredResult {
            source: Some("kernel_cmdline".into()),
            warnings: vec![format!(
                "已更新 {grub} 启动参数({}),需重启主机后在 /proc/cmdline 生效",
                desired.join(" ")
            )],
            reboot_required: true,
            ..Default::default()
        });
        Ok(Outcome::Changed)
    }

    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        let desired = desired_cmdline_params(args);
        let configured: Vec<&str> = obs
            .get("configured")
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        if desired.iter().all(|p| !configured.contains(&p.as_str())) {
            return Ok(Outcome::Ok);
        }
        let grub = grub_file_of(args);
        let (_, current) = ctx.probe(&format!("cat {} 2>/dev/null || true", sh(grub)))?;
        let updated = update_grub_cmdline_content(&current, &desired, false);
        ctx.write_file(grub, &updated)?;
        run_ok(ctx, REGEN_GRUB_CMD)?;
        ctx.record_structured(crate::structured::StructuredResult {
            source: Some("kernel_cmdline".into()),
            warnings: vec![format!("已从 {grub} 移除启动参数,需重启后生效")],
            reboot_required: true,
            ..Default::default()
        });
        Ok(Outcome::Changed)
    }
}

#[cfg(test)]
mod kernel_cmdline_tests {
    use super::*;
    use crate::ctx::FakeCtx;

    #[test]
    fn adds_missing_params_regenerates_grub_and_marks_reboot_required() {
        let grub = "GRUB_DEFAULT=0\nGRUB_CMDLINE_LINUX=\"console=ttyS0\"\n";
        let proc_cmdline = "BOOT_IMAGE=/vmlinuz console=ttyS0\n";
        let ctx = FakeCtx::new()
            .on(
                "cat '/etc/default/grub'",
                0,
                &format!("{grub}{SEP}{proc_cmdline}"),
            )
            .on("update-grub", 0, "");
        let mut args = ResolvedArgs::new();
        args.insert(
            "params".into(),
            serde_yaml::from_str("[intel_iommu=on, iommu=pt]").unwrap(),
        );
        let obs = KernelCmdline.observe(&ctx, &args).unwrap();
        let diff = KernelCmdline.diff(&DiffInput {
            args: &args,
            observed: &obs,
            upstream_changed: false,
        });
        assert!(matches!(diff, Change::Update(_)), "{diff:?}");

        let apply_ctx =
            FakeCtx::new()
                .on("cat '/etc/default/grub'", 0, grub)
                .on("update-grub", 0, "");
        let outcome = KernelCmdline.apply(&apply_ctx, &args, &diff).unwrap();
        assert_eq!(outcome, Outcome::Changed);
        let written = apply_ctx.written_file("/etc/default/grub").unwrap();
        assert!(
            written.contains("GRUB_CMDLINE_LINUX=\"console=ttyS0 intel_iommu=on iommu=pt\""),
            "{written}"
        );
        let sr = apply_ctx.structured_results();
        assert_eq!(sr.len(), 1);
        assert!(sr[0].reboot_required);
    }

    #[test]
    fn configured_but_not_yet_booted_is_idempotent_with_reboot_required_flag() {
        let grub = "GRUB_CMDLINE_LINUX=\"intel_iommu=on iommu=pt\"\n";
        let proc_cmdline = "BOOT_IMAGE=/vmlinuz quiet\n";
        let ctx = FakeCtx::new().on(
            "cat '/etc/default/grub'",
            0,
            &format!("{grub}{SEP}{proc_cmdline}"),
        );
        let mut args = ResolvedArgs::new();
        args.insert("params".into(), serde_yaml::from_str("[iommu=pt]").unwrap());
        let obs = KernelCmdline.observe(&ctx, &args).unwrap();
        assert_eq!(obs.get("reboot_required"), Some("true"));
        let diff = KernelCmdline.diff(&DiffInput {
            args: &args,
            observed: &obs,
            upstream_changed: false,
        });
        assert_eq!(diff, Change::Ok);
    }
}

// ================================================================ limits

/// `limits` —— `/etc/security/limits.d/<name>.conf` 系统资源限制。
pub struct Limits;

fn limits_path(args: &ResolvedArgs) -> Result<String> {
    let name = arg_str(args, "name")?;
    let file = if name.ends_with(".conf") {
        name.to_string()
    } else {
        format!("{name}.conf")
    };
    Ok(format!("/etc/security/limits.d/{file}"))
}

fn render_limits_content(args: &ResolvedArgs) -> String {
    let mut lines = Vec::new();
    if let Some(crate::eval::Yaml::Sequence(rules)) = args.get("rules") {
        for r in rules {
            let s = crate::eval::scalar_to_string(r);
            if !s.trim().is_empty() {
                lines.push(s.trim().to_string());
            }
        }
    }
    if lines.is_empty() {
        let domain = arg_str_opt(args, "domain").unwrap_or("*");
        let kind = arg_str_opt(args, "type").unwrap_or("-");
        let item = arg_str_opt(args, "item").unwrap_or_default();
        let value = args
            .get("value")
            .map(crate::eval::scalar_to_string)
            .unwrap_or_default();
        if !item.is_empty() && !value.is_empty() {
            lines.push(format!("{domain} {kind} {item} {value}"));
        }
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

impl ResourceType for Limits {
    fn name(&self) -> &'static str {
        "limits"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let path = limits_path(args)?;
        let (code, out) = ctx.probe(&format!("cat {} 2>/dev/null", sh(&path)))?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        Ok(Observed::present([(
            "sha256",
            crate::builtins::copy::sha256_hex(&out),
        )]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") != "absent";
        if !want_present {
            return if input.observed.present {
                Change::Destroy
            } else {
                Change::Ok
            };
        }
        let body = render_limits_content(input.args);
        if !input.observed.present {
            return Change::Create(vec![FieldDiff::set("limits", body.trim())]);
        }
        let want = crate::builtins::copy::sha256_hex(&body);
        if input.observed.get("sha256") == Some(want.as_str()) {
            Change::Ok
        } else {
            Change::Update(vec![FieldDiff::set("limits", body.trim())])
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let path = limits_path(args)?;
        if arg_str_opt(args, "state").unwrap_or("present") == "absent" {
            run_ok(ctx, &format!("rm -f {}", sh(&path)))?;
            return Ok(Outcome::Changed);
        }
        run_ok(ctx, "mkdir -p /etc/security/limits.d")?;
        ctx.write_file(&path, &render_limits_content(args))?;
        Ok(Outcome::Changed)
    }
    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        run_ok(ctx, &format!("rm -f {}", sh(&limits_path(args)?)))?;
        Ok(Outcome::Changed)
    }
}

// ================================================================ modprobe_opts

/// `modprobe_opts` —— `/etc/modprobe.d/<name>.conf` 内核模块选项与黑名单。
pub struct ModprobeOpts;

fn modprobe_path(args: &ResolvedArgs) -> Result<String> {
    let name = arg_str(args, "name")?;
    let file = if name.ends_with(".conf") {
        name.to_string()
    } else {
        format!("{name}.conf")
    };
    Ok(format!("/etc/modprobe.d/{file}"))
}

fn render_modprobe_content(args: &ResolvedArgs) -> String {
    let mut lines = Vec::new();
    if let Some(crate::eval::Yaml::Sequence(bl)) = args.get("blacklist") {
        for m in bl {
            let s = crate::eval::scalar_to_string(m);
            let t = s.trim();
            if !t.is_empty() {
                lines.push(format!("blacklist {t}"));
            }
        }
    }
    if let Some(crate::eval::Yaml::Sequence(opts)) = args.get("options") {
        for o in opts {
            let s = crate::eval::scalar_to_string(o);
            let t = s.trim();
            if !t.is_empty() {
                if t.starts_with("options ") {
                    lines.push(t.to_string());
                } else {
                    lines.push(format!("options {t}"));
                }
            }
        }
    }
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

impl ResourceType for ModprobeOpts {
    fn name(&self) -> &'static str {
        "modprobe_opts"
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        let path = modprobe_path(args)?;
        let (code, out) = ctx.probe(&format!("cat {} 2>/dev/null", sh(&path)))?;
        if code != 0 {
            return Ok(Observed::absent());
        }
        Ok(Observed::present([(
            "sha256",
            crate::builtins::copy::sha256_hex(&out),
        )]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let want_present = arg_str_opt(input.args, "state").unwrap_or("present") != "absent";
        if !want_present {
            return if input.observed.present {
                Change::Destroy
            } else {
                Change::Ok
            };
        }
        let body = render_modprobe_content(input.args);
        if !input.observed.present {
            return Change::Create(vec![FieldDiff::set("modprobe", body.trim())]);
        }
        let want = crate::builtins::copy::sha256_hex(&body);
        if input.observed.get("sha256") == Some(want.as_str()) {
            Change::Ok
        } else {
            Change::Update(vec![FieldDiff::set("modprobe", body.trim())])
        }
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let path = modprobe_path(args)?;
        if arg_str_opt(args, "state").unwrap_or("present") == "absent" {
            run_ok(ctx, &format!("rm -f {}", sh(&path)))?;
            return Ok(Outcome::Changed);
        }
        run_ok(ctx, "mkdir -p /etc/modprobe.d")?;
        ctx.write_file(&path, &render_modprobe_content(args))?;
        Ok(Outcome::Changed)
    }
    fn destroy(&self, ctx: &dyn Ctx, args: &ResolvedArgs, obs: &Observed) -> Result<Outcome> {
        if !obs.present {
            return Ok(Outcome::Ok);
        }
        run_ok(ctx, &format!("rm -f {}", sh(&modprobe_path(args)?)))?;
        Ok(Outcome::Changed)
    }
}

// ================================================================ reboot

/// `reboot` —— 触发目标机重启并通过控制端轮询 `boot_id` 变化等待 SSH 恢复。
pub struct Reboot;

impl ResourceType for Reboot {
    fn name(&self) -> &'static str {
        "reboot"
    }
    fn retire_note(&self) -> Option<&'static str> {
        Some("重启没有逆操作")
    }
    fn observe(&self, ctx: &dyn Ctx, args: &ResolvedArgs) -> Result<Observed> {
        if arg_bool(args, "when_reboot_required").unwrap_or(false) {
            let (code, _) = ctx.probe(
                "test -f /var/run/reboot-required || (command -v needs-restarting >/dev/null 2>&1 && ! needs-restarting -r >/dev/null 2>&1)",
            )?;
            return Ok(Observed::present([(
                "reboot_needed",
                (code == 0).to_string(),
            )]));
        }
        Ok(Observed::present([("reboot_needed", "true".into())]))
    }
    fn diff(&self, input: &DiffInput) -> Change {
        let conditional = arg_bool(input.args, "when_reboot_required").unwrap_or(false);
        if conditional {
            let marker = input.observed.get("reboot_needed") == Some("true");
            if !marker && !input.upstream_changed {
                return Change::Ok;
            }
        }
        let timeout = input
            .args
            .get("timeout")
            .and_then(|v| v.as_u64())
            .unwrap_or(300);
        Change::Update(vec![FieldDiff::set(
            "reboot",
            format!("重启并等待恢复(timeout={timeout}s)"),
        )])
    }
    fn apply(&self, ctx: &dyn Ctx, args: &ResolvedArgs, _c: &Change) -> Result<Outcome> {
        let timeout = args.get("timeout").and_then(|v| v.as_u64()).unwrap_or(300);
        let cmd = arg_str_opt(args, "cmd");
        ctx.reboot_and_wait(timeout, cmd)?;
        Ok(Outcome::Changed)
    }
    fn destroy(&self, _ctx: &dyn Ctx, _args: &ResolvedArgs, _obs: &Observed) -> Result<Outcome> {
        Ok(Outcome::Ok)
    }
}

#[cfg(test)]
mod extra_host_tests {
    use super::*;
    use crate::ctx::FakeCtx;

    #[test]
    fn limits_and_modprobe_opts_write_idempotent_dropins() {
        let ctx = FakeCtx::new().on("mkdir -p", 0, "");
        let mut la = ResolvedArgs::new();
        la.insert("name".into(), crate::eval::Yaml::from("99-nofile"));
        la.insert(
            "rules".into(),
            serde_yaml::from_str("[\"* soft nofile 1048576\", \"* hard nofile 1048576\"]").unwrap(),
        );
        Limits.apply(&ctx, &la, &Change::Create(vec![])).unwrap();
        let body = ctx
            .written_file("/etc/security/limits.d/99-nofile.conf")
            .unwrap();
        assert!(body.contains("* hard nofile 1048576"));

        let mut ma = ResolvedArgs::new();
        ma.insert("name".into(), crate::eval::Yaml::from("gpu"));
        ma.insert(
            "blacklist".into(),
            serde_yaml::from_str("[nouveau]").unwrap(),
        );
        ma.insert(
            "options".into(),
            serde_yaml::from_str("[\"vfio-pci ids=10de:2684\"]").unwrap(),
        );
        ModprobeOpts
            .apply(&ctx, &ma, &Change::Create(vec![]))
            .unwrap();
        let mbody = ctx.written_file("/etc/modprobe.d/gpu.conf").unwrap();
        assert_eq!(mbody, "blacklist nouveau\noptions vfio-pci ids=10de:2684\n");
    }

    #[test]
    fn reboot_honors_when_reboot_required_and_calls_ctx_reboot_and_wait() {
        let ctx = FakeCtx::new().on("reboot-required", 1, "");
        let mut a = ResolvedArgs::new();
        a.insert("when_reboot_required".into(), crate::eval::Yaml::from(true));
        a.insert("timeout".into(), crate::eval::Yaml::from(180i64));
        let obs = Reboot.observe(&ctx, &a).unwrap();
        assert_eq!(
            Reboot.diff(&DiffInput {
                args: &a,
                observed: &obs,
                upstream_changed: false,
            }),
            Change::Ok
        );
        assert!(matches!(
            Reboot.diff(&DiffInput {
                args: &a,
                observed: &obs,
                upstream_changed: true,
            }),
            Change::Update(_)
        ));
        Reboot.apply(&ctx, &a, &Change::Update(vec![])).unwrap();
        assert!(ctx
            .calls()
            .iter()
            .any(|c| c.text().contains("reboot_and_wait timeout=180")));
    }
}
