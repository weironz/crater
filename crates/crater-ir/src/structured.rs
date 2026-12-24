//! Structured result protocol for procedural/host resources (`shell`, `kernel_cmdline`, etc.).
//!
//! Scripts or commands can emit machine-readable lines prefixed with `CRATER_RESULT:`
//! (or `#crater:`) to report warnings, blocking reasons, numeric/typed metrics,
//! key-value facts, or `reboot_required` without fragile ad-hoc stdout scraping:
//!
//! ```text
//! CRATER_RESULT: {"warning":"IOMMU group shared","reboot_required":true,"metrics":{"latency_ms":12.5},"facts":{"nic":"bond0"}}
//! CRATER_RESULT: warning=NTP using fallback pool
//! CRATER_RESULT: blocked=NIC link down on eth0
//! CRATER_RESULT: reboot_required=true
//! CRATER_RESULT: metric.rtt_ms=1.42
//! CRATER_RESULT: fact.driver=mlx5_core
//! ```

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Prefix recognized on stdout/stderr lines emitted by scripts/commands.
pub const RESULT_PREFIX: &str = "CRATER_RESULT:";
/// Alternate shell-comment-friendly prefix (`#crater:`).
pub const COMMENT_PREFIX: &str = "#crater:";

/// Aggregated structured payload emitted during a single resource execution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StructuredResult {
    /// Optional resource label/type that produced this result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Non-fatal operator notices / warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Fatal blocking reason (causes `shell` apply to fail loudly with this message).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<String>,
    /// Typed metrics (numbers, booleans, strings) for observability or host UIs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, serde_json::Value>,
    /// String key-value facts reported by the step.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub facts: BTreeMap<String, String>,
    /// Indicates changes were written on disk and require a host reboot to take effect.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reboot_required: bool,
}

impl StructuredResult {
    pub fn is_empty(&self) -> bool {
        self.warnings.is_empty()
            && self.blocked.is_none()
            && self.metrics.is_empty()
            && self.facts.is_empty()
            && !self.reboot_required
    }

    pub fn with_source(mut self, source: impl Into<String>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// Merge another structured payload into `self`.
    pub fn merge(&mut self, other: StructuredResult) {
        if self.source.is_none() {
            self.source = other.source;
        }
        self.warnings.extend(other.warnings);
        if other.blocked.is_some() {
            self.blocked = other.blocked;
        }
        self.metrics.extend(other.metrics);
        self.facts.extend(other.facts);
        self.reboot_required |= other.reboot_required;
    }
}

#[derive(Debug, Deserialize)]
struct JsonLinePayload {
    #[serde(default)]
    warning: Option<String>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    blocked: Option<String>,
    #[serde(default)]
    metrics: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    facts: BTreeMap<String, String>,
    #[serde(default)]
    reboot_required: bool,
}

/// Parse all `CRATER_RESULT:` / `#crater:` lines from command output.
/// Unrecognized or malformed lines are ignored so normal script logs never fail parsing.
pub fn parse_structured_output(output: &str) -> StructuredResult {
    let mut out = StructuredResult::default();
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        let payload = trimmed
            .strip_prefix(RESULT_PREFIX)
            .or_else(|| trimmed.strip_prefix(COMMENT_PREFIX));
        let Some(payload) = payload.map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };

        if payload.starts_with('{') {
            if let Ok(parsed) = serde_json::from_str::<JsonLinePayload>(payload) {
                if let Some(w) = parsed.warning.filter(|s| !s.is_empty()) {
                    out.warnings.push(w);
                }
                out.warnings
                    .extend(parsed.warnings.into_iter().filter(|s| !s.is_empty()));
                if let Some(b) = parsed.blocked.filter(|s| !s.is_empty()) {
                    out.blocked = Some(b);
                }
                out.metrics.extend(parsed.metrics);
                out.facts.extend(parsed.facts);
                out.reboot_required |= parsed.reboot_required;
            }
            continue;
        }

        if let Some((k, v)) = payload.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key == "warning" || key == "warn" {
                if !val.is_empty() {
                    out.warnings.push(val.to_string());
                }
            } else if key == "blocked" || key == "block" {
                if !val.is_empty() {
                    out.blocked = Some(val.to_string());
                }
            } else if key == "reboot_required" {
                out.reboot_required |=
                    matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
            } else if let Some(metric_name) = key.strip_prefix("metric.") {
                if !metric_name.is_empty() {
                    let jv = serde_json::from_str::<serde_json::Value>(val)
                        .unwrap_or_else(|_| serde_json::Value::String(val.to_string()));
                    out.metrics.insert(metric_name.to_string(), jv);
                }
            } else if let Some(fact_name) = key.strip_prefix("fact.") {
                if !fact_name.is_empty() {
                    out.facts.insert(fact_name.to_string(), val.to_string());
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_and_kv_structured_lines() {
        let out = "\
normal log line\n\
CRATER_RESULT: {\"warning\":\"low entropy\",\"metrics\":{\"rtt_ms\":1.5},\"facts\":{\"bond\":\"bond0\"}}\n\
#crater: warning=fallback ntp\n\
#crater: metric.links_up=2\n\
#crater: fact.driver=mlx5_core\n\
CRATER_RESULT: reboot_required=true\n\
CRATER_RESULT: {not valid json}\n";
        let res = parse_structured_output(out);
        assert_eq!(res.warnings, vec!["low entropy", "fallback ntp"]);
        assert_eq!(res.blocked, None);
        assert!(res.reboot_required);
        assert_eq!(res.metrics["rtt_ms"], serde_json::json!(1.5));
        assert_eq!(res.metrics["links_up"], serde_json::json!(2));
        assert_eq!(res.facts["bond"], "bond0");
        assert_eq!(res.facts["driver"], "mlx5_core");
    }

    #[test]
    fn parses_blocked_reason_and_empty_detection() {
        assert!(parse_structured_output("just plain stdout\n").is_empty());
        let res = parse_structured_output("#crater: blocked=link down on eth0\n");
        assert!(!res.is_empty());
        assert_eq!(res.blocked.as_deref(), Some("link down on eth0"));
    }
}
