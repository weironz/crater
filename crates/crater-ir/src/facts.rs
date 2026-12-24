//! 目标侧探测事实(k8s 试金石裁定 C)—— CEL 里 `substrate.*` 的来源。
//!
//! 三条纪律:
//! 1. **封闭白名单**:能探的就这几项,不做 ansible 式的全量 `setup`(那是一次
//!    几百个变量的往返,绝大多数没人用);
//! 2. **惰性 + 缓存**:一次连接内每项最多探一次;
//! 3. **只读**:全部走 [`Ctx::probe`],与 plan 的"零写入"承诺同源。
//!
//! 有了它,物料的多架构变体(`when: substrate.arch == 'arm64'`)才能在**目标机上**
//! 判定,而不是让作者在控制端猜。

use std::cell::RefCell;
use std::collections::BTreeMap;

use crate::eval::Yaml;
use crate::verbs::Ctx;

/// 一项可探测事实:名字 + 取值命令 + 归一化 + 一句人话。
///
/// `doc` 与定义放在一起,是为了让 `crater facts` 能把它印出来 ——
/// 此前白名单只存在于源码里,作者要知道 `substrate.` 下有什么,只能读这个
/// 文件或者猜。类型的字段是可发现的,事实却不是,这在同一个项目里说不通。
pub struct FactSpec {
    pub name: &'static str,
    pub cmd: &'static str,
    pub doc: &'static str,
    normalize: fn(&str) -> String,
}

/// 白名单本身 —— `crater facts` 与将来的编辑器补全都读它。
pub fn catalog() -> &'static [FactSpec] {
    FACTS
}

const FACTS: &[FactSpec] = &[
    FactSpec {
        name: "arch",
        cmd: "uname -m",
        doc: "CPU 架构,已归一到 OCI 平台名(amd64/arm64/arm)—— 物料 URL 可直接拼",
        normalize: normalize_arch,
    },
    FactSpec { name: "kernel", cmd: "uname -r", doc: "内核版本", normalize: trim },
    FactSpec {
        name: "hostname",
        cmd: "hostname",
        doc: "机器自报的主机名。注意与 substrate.name 不同 —— 后者是 inventory 里的名字",
        normalize: trim,
    },
    FactSpec {
        name: "distro",
        cmd: ". /etc/os-release 2>/dev/null && echo \"$ID\"",
        doc: "发行版 ID(ubuntu/debian/rocky…);容器里可能探不到,那时是空串",
        normalize: trim,
    },
    FactSpec {
        name: "version",
        cmd: ". /etc/os-release 2>/dev/null && echo \"$VERSION_ID\"",
        doc: "发行版版本号(24.04 / 9.4…)",
        normalize: trim,
    },
    FactSpec {
        name: "family",
        doc: "包管理器族:debian / rhel / unknown —— 决定包名表走哪一支",
        cmd: "if command -v apt-get >/dev/null 2>&1; then echo debian; \
              elif command -v dnf >/dev/null 2>&1 || command -v yum >/dev/null 2>&1; then echo rhel; \
              else echo unknown; fi",
        normalize: trim,
    },
    FactSpec {
        name: "init",
        cmd: "if command -v systemctl >/dev/null 2>&1; then echo systemd; else echo none; fi",
        doc: "init 系统:systemd / none(容器里常是 none)",
        normalize: trim,
    },
    FactSpec {
        name: "ip",
        doc: "主地址:按**默认路由**选出的那个。不用 `hostname -I` 的第一个 —— \
              有 docker0/cni0 的机器上那会给出网桥地址,拿它配 apiserver 后端\
              会得到一个别人连不上的集群",
        cmd: "ip -4 route get 1.1.1.1 2>/dev/null | grep -oE 'src [0-9.]+' | awk '{print $2}' | head -1",
        normalize: |s| s.trim().to_string(),
    },
    FactSpec {
        name: "iface",
        doc: "默认路由所在网卡。keepalived 的 VIP 必须绑在它上面 —— \
              写死 eth0 在 ens18/enp0s3 这类命名下会直接失效",
        cmd: "ip -4 route show default 2>/dev/null | grep -oE 'dev [^ ]+' | awk '{print $2}' | head -1",
        normalize: |s| s.trim().to_string(),
    },
    FactSpec {
        name: "cpu_cores",
        doc: "逻辑 CPU 核数(用于按规格调参)",
        cmd: "nproc 2>/dev/null || getconf _NPROCESSORS_ONLN 2>/dev/null || echo 1",
        normalize: trim,
    },
    FactSpec {
        name: "mem_mb",
        doc: "物理内存总量(MiB)",
        cmd: "awk '/^MemTotal:/ {printf \"%d\", $2/1024}' /proc/meminfo 2>/dev/null || true",
        normalize: trim,
    },
    FactSpec {
        name: "efi",
        doc: "是否 UEFI 引导(true / false)",
        cmd: "if [ -d /sys/firmware/efi ]; then echo true; else echo false; fi",
        normalize: trim,
    },
    FactSpec {
        name: "virtualization",
        doc: "虚拟化环境(none / kvm / vmware / docker / container…)",
        cmd: "systemd-detect-virt 2>/dev/null || echo none",
        normalize: trim,
    },
];

fn trim(s: &str) -> String {
    s.trim().to_string()
}

/// `uname -m` / PowerShell `$env:PROCESSOR_ARCHITECTURE` 的方言归一到 OCI 平台名 ——
/// 物料变体条件写 `arm64` 就够,不必让每个作者都记住 `aarch64`/`x86_64`/`AMD64` 这些别名。
fn normalize_arch(s: &str) -> String {
    match s.trim().to_ascii_lowercase().as_str() {
        "x86_64" | "amd64" => "amd64",
        "aarch64" | "arm64" => "arm64",
        "armv7l" => "arm",
        _ => return s.trim().to_string(),
    }
    .to_string()
}

/// 惰性事实表:按需探测并缓存。
pub struct Facts<'a> {
    ctx: &'a dyn Ctx,
    cache: RefCell<BTreeMap<String, Yaml>>,
}

pub(crate) const BATCH_PREFIX: &str = "__CRATER_FACT__:";

/// Build a single read-only shell probe that collects every whitelisted fact
/// in one SSH round-trip instead of N sequential channel execs.
pub fn batched_probe_script() -> String {
    let mut s = String::new();
    for spec in FACTS {
        s.push_str(&format!(
            "printf '{BATCH_PREFIX}%s=%s\\n' '{}' \"$( ({}) 2>/dev/null | tr '\\r\\n' '  ' )\"; ",
            spec.name, spec.cmd
        ));
    }
    s
}

fn parse_batched_facts(output: &str) -> Option<BTreeMap<String, String>> {
    let mut found = BTreeMap::new();
    for line in output.lines() {
        let Some(rest) = line.strip_prefix(BATCH_PREFIX) else {
            continue;
        };
        if let Some((name, val)) = rest.split_once('=') {
            found.insert(name.trim().to_string(), val.to_string());
        }
    }
    if found.is_empty() {
        None
    } else {
        Some(found)
    }
}

impl<'a> Facts<'a> {
    pub fn new(ctx: &'a dyn Ctx) -> Self {
        Facts {
            ctx,
            cache: RefCell::new(BTreeMap::new()),
        }
    }

    /// 白名单里的全部事实名。
    pub fn names() -> Vec<&'static str> {
        FACTS.iter().map(|f| f.name).collect()
    }

    /// 一次性把白名单探全 —— plan 之前优先用单次批量探针（一次 SSH 往返），
    /// POSIX 批量失败时再尝试 Windows PowerShell 批量探针，仍不兼容则回退逐项探测。
    pub fn gather_all(&self) -> anyhow::Result<BTreeMap<String, Yaml>> {
        if self.cache.borrow().is_empty() {
            for probe_cmd in [
                batched_probe_script(),
                crate::os_shell::windows_batched_facts_script(),
            ] {
                if let Ok((0, out)) = self.ctx.probe(&probe_cmd) {
                    if let Some(parsed) = parse_batched_facts(&out) {
                        let mut cache = self.cache.borrow_mut();
                        for spec in FACTS {
                            let raw = parsed.get(spec.name).map(String::as_str).unwrap_or("");
                            let value = (spec.normalize)(raw);
                            cache.insert(spec.name.to_string(), Yaml::String(value));
                        }
                        return Ok(cache.clone());
                    }
                }
            }
        }
        for spec in FACTS {
            self.get(spec.name)?;
        }
        Ok(self.cache.borrow().clone())
    }

    /// 取一项(已缓存则不再探)。未知名字返回 `None` —— 白名单之外一律不探,
    /// 免得 `substrate.` 变成一个可以夹带任意命令的口子。
    pub fn get(&self, name: &str) -> anyhow::Result<Option<Yaml>> {
        if let Some(v) = self.cache.borrow().get(name) {
            return Ok(Some(v.clone()));
        }
        let Some(spec) = FACTS.iter().find(|f| f.name == name) else {
            return Ok(None);
        };
        let (code, out) = self.ctx.probe(spec.cmd)?;
        // 探不到不是错误(容器里可能没有 /etc/os-release):记空串,
        // 让 `when:` 条件自然不成立,而不是整个 plan 崩掉。
        let value = if code == 0 {
            (spec.normalize)(&out)
        } else {
            String::new()
        };
        let y = Yaml::String(value);
        self.cache.borrow_mut().insert(name.to_string(), y.clone());
        Ok(Some(y))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ctx::FakeCtx;
    #[cfg(unix)]
    use crate::ctx::LocalCtx;

    #[test]
    fn arch_aliases_normalize_to_oci_names() {
        assert_eq!(normalize_arch("x86_64"), "amd64");
        assert_eq!(normalize_arch("aarch64\n"), "arm64");
        assert_eq!(normalize_arch("riscv64"), "riscv64", "未知架构原样透传");
    }

    #[test]
    fn facts_are_probed_once_and_cached() {
        let ctx = FakeCtx::new().on("uname -m", 0, "aarch64\n");
        let facts = Facts::new(&ctx);
        assert_eq!(facts.get("arch").unwrap(), Some(Yaml::from("arm64")));
        assert_eq!(facts.get("arch").unwrap(), Some(Yaml::from("arm64")));
        assert_eq!(ctx.calls().len(), 1, "第二次取值不该再发往返");
    }

    #[test]
    fn gathering_is_read_only() {
        let ctx = FakeCtx::new().on("", 0, "x86_64");
        Facts::new(&ctx).gather_all().unwrap();
        assert!(
            ctx.writes().is_empty(),
            "事实采集期间发生了写:{:?}",
            ctx.writes()
        );
    }

    #[test]
    fn names_outside_the_whitelist_are_never_probed() {
        // `substrate.` 不能变成夹带任意命令的口子。
        let ctx = FakeCtx::new();
        assert_eq!(Facts::new(&ctx).get("rm -rf /").unwrap(), None);
        assert!(ctx.calls().is_empty());
    }

    #[test]
    fn a_failing_probe_yields_an_empty_value_not_an_error() {
        // 容器里常常没有 /etc/os-release —— 条件自然不成立即可,不该整盘崩。
        let ctx = FakeCtx::new(); // 一切未注册 → 退出码 1
        assert_eq!(
            Facts::new(&ctx).get("distro").unwrap(),
            Some(Yaml::from(""))
        );
    }

    #[test]
    #[cfg(unix)]
    fn real_host_reports_a_plausible_arch() {
        let facts = Facts::new(&LocalCtx);
        let arch = facts.get("arch").unwrap().unwrap();
        assert!(
            ["amd64", "arm64", "arm"].contains(&arch.as_str().unwrap()),
            "本机架构探测异常:{arch:?}"
        );
    }

    #[test]
    fn gather_all_falls_back_to_cmd_exe_safe_windows_probe() {
        // POSIX batch fails on a Windows host (cmd.exe / PowerShell have no printf);
        // the second round trip is the shell-neutral `powershell -Command "..."` probe.
        let out = format!(
            "{BATCH_PREFIX}arch=AMD64\r\n\
             {BATCH_PREFIX}hostname=WIN-1\r\n\
             {BATCH_PREFIX}family=windows\r\n\
             {BATCH_PREFIX}distro=windows\r\n\
             {BATCH_PREFIX}init=service\r\n\
             {BATCH_PREFIX}kernel=10.0.20348.0\r\n\
             {BATCH_PREFIX}version=10.0\r\n"
        );
        let ctx = FakeCtx::new().on("powershell -NoProfile -NonInteractive", 0, &out);
        let got = Facts::new(&ctx).gather_all().unwrap();
        let calls = ctx.calls();
        assert_eq!(
            calls.len(),
            2,
            "POSIX 失败后只再多一次 Windows 往返: {calls:?}"
        );
        assert!(calls[0].text().contains("printf"));
        assert!(calls[1]
            .text()
            .starts_with("powershell -NoProfile -NonInteractive"));
        assert_eq!(got.get("arch"), Some(&Yaml::from("amd64")));
        assert_eq!(got.get("family"), Some(&Yaml::from("windows")));
        assert_eq!(got.get("hostname"), Some(&Yaml::from("WIN-1")));
        assert_eq!(got.get("version"), Some(&Yaml::from("10.0")));
        assert!(ctx.writes().is_empty());
    }

    #[test]
    fn gather_all_uses_single_batched_probe_when_supported() {
        let out = format!(
            "{BATCH_PREFIX}arch=aarch64\n\
             {BATCH_PREFIX}family=debian\n\
             {BATCH_PREFIX}hostname=node-1\n"
        );
        let ctx = FakeCtx::new().on(BATCH_PREFIX, 0, &out);
        let got = Facts::new(&ctx).gather_all().unwrap();
        assert_eq!(ctx.calls().len(), 1, "批量探测应只有一次往返");
        assert_eq!(got.get("arch"), Some(&Yaml::from("arm64")));
        assert_eq!(got.get("family"), Some(&Yaml::from("debian")));
        assert_eq!(got.get("hostname"), Some(&Yaml::from("node-1")));
        assert_eq!(got.get("distro"), Some(&Yaml::from("")));
    }
}
