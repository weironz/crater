//! 结构化执行事件流(NDJSON)与 JUnit XML 报告出口。
//!
//! 通道用环境变量 `CRATER_EVENTS=<path>` 打开(UI→CLI 机器契约)。
//! 自动附加 `ts` 与 `trace_id`(支持 W3C `TRACEPARENT` 环境变量关联)，
//! 并在落盘前经 `crater_core::secret::global_secrets()` 统一脱敏。

use std::io::Write;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

static SINK: Mutex<Option<std::fs::File>> = Mutex::new(None);
static TRACE_ID: OnceLock<String> = OnceLock::new();

fn resolve_trace_id() -> &'static str {
    TRACE_ID
        .get_or_init(|| {
            if let Ok(tp) = std::env::var("TRACEPARENT") {
                // W3C format: 00-<32-hex-trace-id>-<16-hex-span-id>-<flags>
                let parts: Vec<&str> = tp.split('-').collect();
                if parts.len() >= 4 && parts[1].len() == 32 {
                    return parts[1].to_string();
                }
            }
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{ts:024x}{:08x}", std::process::id())
        })
        .as_str()
}

/// 进程启动时调一次;通道打不开就静默作罢(事件流是增益,不是依赖)。
pub fn init_from_env() {
    let Ok(p) = std::env::var("CRATER_EVENTS") else {
        return;
    };
    init_file(Path::new(&p));
}

/// Explicitly open an NDJSON event sink at `path`.
pub fn init_file(path: &Path) {
    if let Ok(f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        if let Ok(mut g) = SINK.lock() {
            *g = Some(f);
        }
    }
}

/// 发一条事件,自动盖时间戳与 `trace_id`,并对全局敏感值脱敏。**逐条 flush**。
pub fn emit(mut v: serde_json::Value) {
    let Ok(mut g) = SINK.lock() else { return };
    let Some(f) = g.as_mut() else { return };
    if let Some(o) = v.as_object_mut() {
        o.insert(
            "ts".into(),
            serde_json::json!(std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)),
        );
        o.entry("trace_id")
            .or_insert_with(|| serde_json::json!(resolve_trace_id()));
    }
    let line = crater_core::secret::global_secrets().redact(&v.to_string());
    let _ = writeln!(f, "{line}");
    let _ = f.flush();
}

/// Single test/check case entry for CI JUnit XML reporting.
#[derive(Debug, Clone)]
pub struct JUnitCase {
    pub classname: String,
    pub name: String,
    pub duration_secs: f64,
    pub failure: Option<String>,
}

/// Render a minimal, CI-compatible JUnit XML report with secret redaction.
pub fn render_junit_xml(suite_name: &str, cases: &[JUnitCase]) -> String {
    let failures = cases.iter().filter(|c| c.failure.is_some()).count();
    let total_time: f64 = cases.iter().map(|c| c.duration_secs).sum();
    let mut xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <testsuite name=\"{}\" tests=\"{}\" failures=\"{}\" time=\"{:.3}\">\n",
        xml_escape(suite_name),
        cases.len(),
        failures,
        total_time
    );
    for c in cases {
        let cls = xml_escape(&c.classname);
        let name = xml_escape(&c.name);
        if let Some(msg) = &c.failure {
            let masked = crater_core::secret::global_secrets().redact(msg);
            xml.push_str(&format!(
                "  <testcase classname=\"{cls}\" name=\"{name}\" time=\"{:.3}\">\n\
                     <failure message=\"{}\">{}</failure>\n\
                   </testcase>\n",
                c.duration_secs,
                xml_escape(&masked),
                xml_escape(&masked)
            ));
        } else {
            xml.push_str(&format!(
                "  <testcase classname=\"{cls}\" name=\"{name}\" time=\"{:.3}\" />\n",
                c.duration_secs
            ));
        }
    }
    xml.push_str("</testsuite>\n");
    xml
}

pub fn write_junit_xml(path: &Path, suite_name: &str, cases: &[JUnitCase]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, render_junit_xml(suite_name, cases))?;
    Ok(())
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junit_xml_escapes_and_redacts_failures() {
        crater_core::secret::global_secrets().register("junit-secret-pw");
        let xml = render_junit_xml(
            "crater-verify",
            &[
                JUnitCase {
                    classname: "web1".into(),
                    name: "service:nginx".into(),
                    duration_secs: 0.25,
                    failure: None,
                },
                JUnitCase {
                    classname: "db1".into(),
                    name: "file:/etc/db".into(),
                    duration_secs: 0.5,
                    failure: Some("drift <x> pw=junit-secret-pw".into()),
                },
            ],
        );
        assert!(xml.contains("tests=\"2\" failures=\"1\""), "{xml}");
        assert!(xml.contains("&lt;x&gt;"), "{xml}");
        assert!(xml.contains("&lt;redacted&gt;"), "{xml}");
        assert!(!xml.contains("junit-secret-pw"), "{xml}");
    }
}
