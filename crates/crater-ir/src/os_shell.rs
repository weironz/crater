//! OS-aware shell helpers for cross-platform targets (Linux POSIX / Windows PowerShell).
//!
//! Keeps `crater-ir` free of `tokio` and network dependencies while giving builtins
//! and host integrations clean, tested primitives for Windows targets.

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
    fn windows_batched_script_emits_expected_prefixes() {
        let s = windows_batched_facts_script();
        assert!(s.contains(crate::facts::BATCH_PREFIX));
        assert!(s.contains("family=windows"));
    }
}
