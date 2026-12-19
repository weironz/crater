//! OS-aware shell helpers for cross-platform targets (Linux POSIX / Windows PowerShell).
//!
//! Keeps `crater-ir` pure (zero `tokio`, zero network, zero DB) while giving
//! builtins tested native PowerShell command builders for Windows targets.

use crate::eval::Scope;

/// Returns `true` when the target host's gathered `substrate.family` is `"windows"`.
pub fn is_windows(scope: &Scope) -> bool {
    scope
        .substrate
        .get("family")
        .and_then(|v| v.as_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("windows"))
}

/// PowerShell single-quoted literal escaping (`'` → `''`).
pub fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Single-round-trip PowerShell script emitting `__CRATER_FACT__:<name>=<val>` lines
/// compatible with [`crate::facts::Facts::gather_all`].
pub fn windows_batched_facts_script() -> String {
    let prefix = crate::facts::BATCH_PREFIX;
    format!(
        "Write-Output \"{prefix}arch=$env:PROCESSOR_ARCHITECTURE\"; \
         Write-Output \"{prefix}hostname=$env:COMPUTERNAME\"; \
         Write-Output \"{prefix}family=windows\"; \
         Write-Output \"{prefix}distro=windows\"; \
         Write-Output \"{prefix}init=service\"; \
         Write-Output \"{prefix}kernel=$([Environment]::OSVersion.Version.ToString())\"; \
         Write-Output \"{prefix}version=$([Environment]::OSVersion.Version.Major).$([Environment]::OSVersion.Version.Minor)\""
    )
}

// ---------------------------------------------------------------------------
// Native PowerShell command builders for core builtins
// ---------------------------------------------------------------------------

pub fn ps_file_observe(path: &str, sep: &str) -> String {
    let p = ps_quote(path);
    format!(
        "if (Test-Path -LiteralPath {p}) {{ \
            $i = Get-Item -LiteralPath {p} -Force; \
            $k = if ($i.PSIsContainer) {{ 'directory' }} else {{ 'regular file' }}; \
            $o = (Get-Acl -LiteralPath {p}).Owner; \
            Write-Output \"$k{sep}0{sep}$o{sep}$o\" \
         }} else {{ exit 1 }}"
    )
}

pub fn ps_file_apply(path: &str, state: &str) -> String {
    let p = ps_quote(path);
    match state {
        "absent" => format!(
            "if (Test-Path -LiteralPath {p}) {{ Remove-Item -LiteralPath {p} -Recurse -Force }}"
        ),
        "directory" => format!("New-Item -ItemType Directory -Path {p} -Force | Out-Null"),
        "touch" => format!(
            "if (-not (Test-Path -LiteralPath {p})) {{ \
                $dir = Split-Path -Parent {p}; \
                if ($dir) {{ New-Item -ItemType Directory -Path $dir -Force | Out-Null }}; \
                New-Item -ItemType File -Path {p} -Force | Out-Null \
             }} else {{ (Get-Item -LiteralPath {p}).LastWriteTime = Get-Date }}"
        ),
        _ => format!("New-Item -ItemType Directory -Path {p} -Force | Out-Null"),
    }
}

pub fn ps_copy_sha256_probe(path: &str) -> String {
    let p = ps_quote(path);
    format!(
        "if (Test-Path -LiteralPath {p} -PathType Leaf) {{ \
            (Get-FileHash -LiteralPath {p} -Algorithm SHA256).Hash.ToLower() \
         }} else {{ exit 1 }}"
    )
}

pub fn ps_service_observe(name: &str, sep: &str) -> String {
    let n = ps_quote(name);
    format!(
        "$s = Get-Service -Name {n} -ErrorAction SilentlyContinue; \
         if ($null -eq $s) {{ Write-Output '{sep}not-found{sep}'; exit 0 }}; \
         $act = if ($s.Status -eq 'Running') {{ 'active' }} else {{ 'inactive' }}; \
         $en = if ($s.StartType -eq 'Automatic') {{ 'enabled' }} else {{ 'disabled' }}; \
         Write-Output \"$act{sep}$en{sep}$($s.Name)\""
    )
}

pub fn ps_service_apply(name: &str, verb: &str, enabled: Option<bool>) -> String {
    let n = ps_quote(name);
    let mut cmds = vec![match verb {
        "stop" => format!("Stop-Service -Name {n} -Force -ErrorAction Stop"),
        "restart" => format!("Restart-Service -Name {n} -Force -ErrorAction Stop"),
        _ => format!("Start-Service -Name {n} -ErrorAction Stop"),
    }];
    if let Some(en) = enabled {
        let mode = if en { "Automatic" } else { "Manual" };
        cmds.push(format!(
            "Set-Service -Name {n} -StartupType {mode} -ErrorAction Stop"
        ));
    }
    cmds.join("; ")
}

pub fn ps_symlink_observe(path: &str) -> String {
    let p = ps_quote(path);
    format!(
        "if (Test-Path -LiteralPath {p}) {{ \
            $i = Get-Item -LiteralPath {p} -Force; \
            if ($i.LinkType -eq 'SymbolicLink') {{ Write-Output \"link`t$($i.Target)\" }} \
            else {{ Write-Output 'exists' }} \
         }} else {{ exit 1 }}"
    )
}

pub fn ps_symlink_apply(path: &str, target: &str, want_present: bool, force: bool) -> String {
    let p = ps_quote(path);
    let t = ps_quote(target);
    if !want_present {
        return format!(
            "if (Test-Path -LiteralPath {p}) {{ Remove-Item -LiteralPath {p} -Force }}"
        );
    }
    let f = if force { " -Force" } else { "" };
    format!(
        "$dir = Split-Path -Parent {p}; \
         if ($dir) {{ New-Item -ItemType Directory -Path $dir -Force | Out-Null }}; \
         New-Item -ItemType SymbolicLink -Path {p} -Target {t}{f} | Out-Null"
    )
}

pub fn ps_firewall_rule_name(port: i64, proto: &str, action: &str) -> String {
    format!("Crater-{action}-{proto}-{port}")
}

pub fn ps_firewall_observe(port: i64, proto: &str, action: &str) -> String {
    let rule = ps_quote(&ps_firewall_rule_name(port, proto, action));
    format!("if (Get-NetFirewallRule -DisplayName {rule} -ErrorAction SilentlyContinue) {{ exit 0 }} else {{ exit 1 }}")
}

pub fn ps_firewall_apply(port: i64, proto: &str, action: &str, want_present: bool) -> String {
    let rule = ps_quote(&ps_firewall_rule_name(port, proto, action));
    if !want_present {
        return format!("Remove-NetFirewallRule -DisplayName {rule} -ErrorAction SilentlyContinue");
    }
    let ps_action = if action == "deny" { "Block" } else { "Allow" };
    let ps_proto = if proto.eq_ignore_ascii_case("udp") {
        "UDP"
    } else {
        "TCP"
    };
    format!(
        "if (-not (Get-NetFirewallRule -DisplayName {rule} -ErrorAction SilentlyContinue)) {{ \
            New-NetFirewallRule -DisplayName {rule} -Direction Inbound -Protocol {ps_proto} -LocalPort {port} -Action {ps_action} | Out-Null \
         }}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::eval::Yaml;

    #[test]
    fn ps_quote_doubles_single_quotes() {
        assert_eq!(
            ps_quote("C:\\app dir\\it's.conf"),
            "'C:\\app dir\\it''s.conf'"
        );
    }

    #[test]
    fn is_windows_checks_substrate_family_case_insensitively() {
        let mut scope = Scope::default();
        assert!(!is_windows(&scope));
        scope
            .substrate
            .insert("family".into(), Yaml::from("debian"));
        assert!(!is_windows(&scope));
        scope
            .substrate
            .insert("family".into(), Yaml::from("Windows"));
        assert!(is_windows(&scope));
    }

    #[test]
    fn windows_powershell_builders_escape_paths_and_emit_expected_cmdlets() {
        assert!(windows_batched_facts_script().contains("family=windows"));
        assert!(ps_file_observe("C:\\it's", "\u{1}").contains("'C:\\it''s'"));
        assert!(ps_file_apply("C:\\data", "directory").contains("New-Item -ItemType Directory"));
        assert!(ps_copy_sha256_probe("C:\\a.txt").contains("Get-FileHash"));
        assert!(ps_service_observe("W32Time", "\u{1}").contains("Get-Service"));
        assert!(ps_service_apply("W32Time", "restart", Some(true)).contains("Automatic"));
        assert!(ps_symlink_apply("C:\\l", "C:\\t", true, true).contains("SymbolicLink"));
        assert!(ps_firewall_apply(443, "tcp", "allow", true).contains("New-NetFirewallRule"));
    }

    #[test]
    fn windows_builtins_dispatch_native_powershell_via_fake_ctx() {
        use crate::builtins;
        use crate::ctx::FakeCtx;
        use crate::eval::ResolvedArgs;
        use crate::verbs::{Change, DiffInput, ResourceType};

        let ctx = FakeCtx::new()
            .windows()
            .on("Get-Service", 0, "active\u{1}enabled\u{1}W32Time")
            .on("Get-NetFirewallRule", 0, "")
            .on("Test-Path", 1, "");

        let mut svc_args = ResolvedArgs::new();
        svc_args.insert("name".into(), Yaml::from("W32Time"));
        svc_args.insert("state".into(), Yaml::from("started"));
        let obs = builtins::service::Service.observe(&ctx, &svc_args).unwrap();
        assert!(obs.present);
        assert_eq!(obs.get("active"), Some("active"));
        let diff = builtins::service::Service.diff(&DiffInput {
            args: &svc_args,
            observed: &obs,
            upstream_changed: false,
        });
        assert_eq!(diff, Change::Ok);

        let mut fw_args = ResolvedArgs::new();
        fw_args.insert("port".into(), Yaml::from(443i64));
        fw_args.insert("proto".into(), Yaml::from("tcp"));
        let fw_obs = builtins::extras::Firewall.observe(&ctx, &fw_args).unwrap();
        assert!(fw_obs.present);
        assert_eq!(fw_obs.get("backend"), Some("windows"));
    }
}
