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

// ---------------------------------------------------------------------------
// Shell-neutral wrappers: the same command string must survive a remote
// OpenSSH Server whose DefaultShell is `cmd.exe` (the Windows default),
// `powershell.exe`, or `pwsh`. OpenSSH hands the string to `<shell> /c` (cmd) or
// `-c` (PowerShell), so each layer re-parses `$`, `"`, `|`, `&`, `%` …
// ---------------------------------------------------------------------------

const POWERSHELL_PREFIX: &str = "powershell -NoProfile -NonInteractive -InputFormat None";

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        out.push(B64_ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(B64_ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64_ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// Base64 of the UTF-16LE bytes of `script` — the payload format of
/// `powershell -EncodedCommand`.
pub fn ps_encode_command(script: &str) -> String {
    let bytes: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    base64_encode(&bytes)
}

/// Wrap an arbitrary PowerShell script into a single command line that behaves
/// identically under `cmd.exe`, Windows PowerShell and `pwsh` as the remote
/// default shell: the payload is `-EncodedCommand` base64 (`[A-Za-z0-9+/=]` only),
/// so none of `$ " ' | & < > ^ % ; \`` is ever seen by an outer shell.
///
/// `$ProgressPreference` is silenced and `-InputFormat None` set so that SSH's
/// redirected stdin/stderr do not receive `#< CLIXML` progress noise.
pub fn ps_exec(script: &str) -> String {
    let full = format!("$ProgressPreference = 'SilentlyContinue'; {script}");
    format!(
        "{POWERSHELL_PREFIX} -EncodedCommand {}",
        ps_encode_command(&full)
    )
}

/// Idempotent [`ps_exec`]: commands already starting with `powershell ` are
/// returned unchanged, so dispatch layers can safely pass every Windows command
/// through it.
pub fn ps_cmd_safe(cmd: &str) -> String {
    if cmd.trim_start().starts_with("powershell ") {
        cmd.to_string()
    } else {
        ps_exec(cmd)
    }
}

/// Human-readable `-Command "<script>"` form for scripts that are *already*
/// shell-neutral: no `"`, `$`, backtick, `%`, `^`, `&`, `|`, `<`, `>`. Inside one
/// pair of double quotes `cmd.exe` leaves `; ( ) [ ] ' :` alone, and an outer
/// PowerShell sees a double-quoted string with nothing to expand. Falls back to
/// [`ps_exec`] when the script is not neutral, so it is always safe.
pub fn ps_command_inline(script: &str) -> String {
    const FORBIDDEN: &[char] = &['"', '$', '`', '%', '^', '&', '|', '<', '>', '\r', '\n'];
    if script.contains(FORBIDDEN) {
        return ps_exec(script);
    }
    format!("{POWERSHELL_PREFIX} -Command \"{script}\"")
}

/// Single-round-trip PowerShell script emitting `__CRATER_FACT__:<name>=<val>` lines
/// compatible with [`crate::facts::Facts::gather_all`].
///
/// Written without `$`, `"` or `%` so the resulting `-Command "..."` line is safe
/// under both `cmd.exe` and PowerShell as the remote default shell.
pub fn windows_batched_facts_script() -> String {
    let p = crate::facts::BATCH_PREFIX;
    let env = |n: &str| format!("[Environment]::GetEnvironmentVariable('{n}')");
    let lines = [
        format!("Write-Output ('{p}arch=' + {})", env("PROCESSOR_ARCHITECTURE")),
        format!("Write-Output ('{p}hostname=' + [Environment]::MachineName)"),
        format!("Write-Output '{p}family=windows'"),
        format!("Write-Output '{p}distro=windows'"),
        format!("Write-Output '{p}init=service'"),
        format!("Write-Output ('{p}kernel=' + [Environment]::OSVersion.Version.ToString())"),
        format!(
            "Write-Output ('{p}version=' + [Environment]::OSVersion.Version.Major.ToString() + '.' + [Environment]::OSVersion.Version.Minor.ToString())"
        ),
        format!("Write-Output ('{p}cpu_cores=' + [Environment]::ProcessorCount.ToString())"),
        format!(
            "Write-Output ('{p}mem_mb=' + [Math]::Floor((Get-CimInstance Win32_ComputerSystem).TotalPhysicalMemory / 1048576).ToString())"
        ),
        format!(
            "Write-Output ('{p}efi=' + (if ({} -eq 'UEFI') {{ 'true' }} else {{ 'false' }}))",
            env("firmware_type")
        ),
        format!(
            "Write-Output ('{p}virtualization=' + (if ((Get-CimInstance Win32_ComputerSystem).Model.ToLower().Contains('virtual')) {{ 'vm' }} else {{ 'none' }}))"
        ),
    ];
    ps_command_inline(&lines.join("; "))
}

/// Read a text file to stdout; exit 1 when missing. Used by `blockinfile` /
/// `hosts_entry` on Windows instead of POSIX `cat`.
pub fn ps_read_file(path: &str) -> String {
    let p = ps_quote(path);
    format!(
        "if (Test-Path -LiteralPath {p} -PathType Leaf) {{ \
            [Console]::Out.Write([System.IO.File]::ReadAllText((Resolve-Path -LiteralPath {p}).ProviderPath)) \
         }} else {{ exit 1 }}"
    )
}

pub fn ps_dir_exists(path: &str) -> String {
    let p = ps_quote(path);
    format!("if (Test-Path -LiteralPath {p} -PathType Container) {{ exit 0 }} else {{ exit 1 }}")
}

/// Mirror `src` into `dest` with `robocopy /E` (`/PURGE` when `delete`). Robocopy
/// exit codes 0–7 mean success, ≥ 8 failure.
pub fn ps_sync_dir_apply(src: &str, dest: &str, delete: bool) -> String {
    let s = ps_quote(src.trim_end_matches(['\\', '/']));
    let d = ps_quote(dest.trim_end_matches(['\\', '/']));
    let purge = if delete { " /PURGE" } else { "" };
    format!(
        "New-Item -ItemType Directory -Path {d} -Force | Out-Null; \
         robocopy {s} {d} /E /R:1 /W:1 /NFL /NDL /NJH /NJS /NP{purge} | Out-Null; \
         if ($LASTEXITCODE -ge 8) {{ exit $LASTEXITCODE }} else {{ exit 0 }}"
    )
}

pub fn ps_remove_tree(path: &str) -> String {
    let p = ps_quote(path);
    format!("if (Test-Path -LiteralPath {p}) {{ Remove-Item -LiteralPath {p} -Recurse -Force }}")
}

/// Test-only: invert [`ps_exec`] so tests can assert on the underlying script.
#[cfg(test)]
pub(crate) fn decode_ps_exec(cmd: &str) -> Option<String> {
    let b64 = cmd.split_once("-EncodedCommand ")?.1.trim();
    let mut bits = 0u32;
    let mut nbits = 0;
    let mut bytes = Vec::new();
    for c in b64.bytes().take_while(|&c| c != b'=') {
        let v = B64_ALPHABET.iter().position(|&a| a == c)? as u32;
        bits = (bits << 6) | v;
        nbits += 6;
        if nbits >= 8 {
            nbits -= 8;
            bytes.push((bits >> nbits) as u8);
            bits &= (1 << nbits) - 1;
        }
    }
    let units: Vec<u16> = bytes
        .chunks(2)
        .filter(|c| c.len() == 2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).ok()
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
    fn base64_matches_known_vectors() {
        assert_eq!(base64_encode(b"Man"), "TWFu");
        assert_eq!(base64_encode(b"Ma"), "TWE=");
        assert_eq!(base64_encode(b"M"), "TQ==");
        assert_eq!(base64_encode(b""), "");
        // UTF-16LE: 'A' = 41 00
        assert_eq!(ps_encode_command("A"), "QQA=");
    }

    #[test]
    fn ps_exec_is_cmd_and_powershell_neutral_and_round_trips() {
        let script = "$i = Get-Item -LiteralPath 'C:\\it''s' -Force; Write-Output \"$($i.Name)\" | Out-Null; 100%";
        let cmd = ps_exec(script);
        assert!(cmd.starts_with(
            "powershell -NoProfile -NonInteractive -InputFormat None -EncodedCommand "
        ));
        let payload = cmd.rsplit(' ').next().unwrap();
        assert!(
            payload
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')),
            "payload must contain nothing a shell could reinterpret: {payload}"
        );
        for bad in ['"', '$', '%', '|', '&', '<', '>', '^', '`', '\'', ';'] {
            assert!(!cmd.contains(bad), "{bad:?} leaked into {cmd}");
        }
        let decoded = decode_ps_exec(&cmd).unwrap();
        assert!(decoded.ends_with(script));
        assert!(decoded.starts_with("$ProgressPreference = 'SilentlyContinue';"));
        // non-ASCII survives the UTF-16 round trip
        assert!(decode_ps_exec(&ps_exec("Write-Output 'héllo 路径'"))
            .unwrap()
            .contains("héllo 路径"));
    }

    #[test]
    fn ps_cmd_safe_is_idempotent() {
        let once = ps_cmd_safe("Get-Service");
        assert!(once.starts_with("powershell "));
        assert_eq!(ps_cmd_safe(&once), once);
        let inline = windows_batched_facts_script();
        assert_eq!(ps_cmd_safe(&inline), inline);
    }

    #[test]
    fn ps_command_inline_falls_back_to_encoded_for_unsafe_scripts() {
        let safe = ps_command_inline("Write-Output 'hi'");
        assert_eq!(
            safe,
            "powershell -NoProfile -NonInteractive -InputFormat None -Command \"Write-Output 'hi'\""
        );
        for unsafe_script in ["Write-Output \"$x\"", "a | b", "echo 100%", "a & b", "a\nb"] {
            let cmd = ps_command_inline(unsafe_script);
            assert!(
                cmd.contains("-EncodedCommand"),
                "{unsafe_script:?} -> {cmd}"
            );
            assert!(!cmd.contains(unsafe_script));
        }
    }

    #[test]
    fn windows_facts_script_survives_cmd_exe_and_powershell_default_shells() {
        let cmd = windows_batched_facts_script();
        assert!(cmd.starts_with("powershell -NoProfile -NonInteractive"));
        assert!(cmd.contains("-Command \""));
        assert!(cmd.contains("family=windows"));
        // exactly one pair of double quotes (cmd.exe quote parity), nothing an
        // outer PowerShell double-quoted string would expand or cmd would split on.
        assert_eq!(cmd.matches('"').count(), 2, "{cmd}");
        for bad in ['$', '%', '`', '|', '&', '<', '>', '^', '\n', '\r'] {
            assert!(!cmd.contains(bad), "{bad:?} in {cmd}");
        }
        for name in [
            "arch", "hostname", "family", "distro", "init", "kernel", "version",
        ] {
            assert!(
                cmd.contains(&format!("{}{name}=", crate::facts::BATCH_PREFIX)),
                "missing fact {name}"
            );
        }
    }

    #[test]
    fn new_windows_builders_quote_and_target_the_right_cmdlets() {
        assert!(ps_read_file("C:\\it's.txt").contains("'C:\\it''s.txt'"));
        assert!(ps_read_file("C:\\a").contains("ReadAllText"));
        assert!(ps_dir_exists("C:\\d").contains("-PathType Container"));
        let sync = ps_sync_dir_apply("C:\\src dir\\", "D:\\it's\\", true);
        assert!(
            sync.contains("robocopy 'C:\\src dir' 'D:\\it''s' /E"),
            "{sync}"
        );
        assert!(sync.contains("/PURGE"));
        assert!(sync.contains("$LASTEXITCODE -ge 8"));
        assert!(!ps_sync_dir_apply("C:\\s", "C:\\d", false).contains("/PURGE"));
        assert!(
            ps_remove_tree("C:\\d").contains("Remove-Item -LiteralPath 'C:\\d' -Recurse -Force")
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
