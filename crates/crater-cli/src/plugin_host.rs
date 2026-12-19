//! Subprocess stdio JSON-line host and directory discovery for Crater L3 plugins.
//!
//! Discovers executable plugins in:
//! 1. Blueprint-adjacent `plugins/` directory (passed as `extra_dirs`)
//! 2. `$CRATER_PLUGIN_DIR` (OS path-list separated)
//! 3. `$CRATER_HOME/plugins` (`~/.crater/plugins`)
//!
//! Each candidate is probed with [`PluginRequest::Describe`]; compatible plugins
//! matching [`PLUGIN_PROTOCOL_VERSION`] are registered into `crater_ir::plugin`
//! so `plan` / `converge` / `verify` / `destroy` / `procedure` resolve them transparently.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use crater_ir::plugin::{
    register_plugin, PluginRequest, PluginResponse, PluginTransport, PLUGIN_PROTOCOL_VERSION,
};

/// Launches an external executable speaking the Crater L3 JSON-line protocol.
pub struct SubprocessPluginTransport {
    program: PathBuf,
    args: Vec<String>,
}

impl SubprocessPluginTransport {
    pub fn new(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
        }
    }
}

impl PluginTransport for SubprocessPluginTransport {
    fn call(&self, req: &PluginRequest) -> Result<PluginResponse> {
        let mut child = Command::new(&self.program)
            .args(&self.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("启动插件 {} 失败", self.program.display()))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("插件 {} stdin 不可用", self.program.display()))?;
        let line = serde_json::to_string(req)?;
        writeln!(stdin, "{line}")?;
        stdin.flush()?;
        drop(stdin);

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("插件 {} stdout 不可用", self.program.display()))?;
        let mut reader = BufReader::new(stdout);
        let mut resp_line = String::new();
        reader.read_line(&mut resp_line)?;

        let status = child.wait()?;
        if !status.success() {
            let mut err_text = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = std::io::Read::read_to_string(&mut err, &mut err_text);
            }
            anyhow::bail!(
                "插件 {} 退出异常 ({:?}): {}",
                self.program.display(),
                status.code(),
                err_text.trim()
            );
        }
        let resp: PluginResponse = serde_json::from_str(resp_line.trim()).with_context(|| {
            format!(
                "解析插件 {} 返回 JSON 失败: `{}`",
                self.program.display(),
                resp_line.trim()
            )
        })?;
        Ok(resp)
    }
}

fn is_plugin_candidate(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !name.starts_with("crater-plugin-") {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.permissions().mode() & 0o111 != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Discover and register all valid `crater-plugin-*` executables found in
/// `extra_dirs`, `$CRATER_PLUGIN_DIR`, and `~/.crater/plugins`.
/// Returns how many plugins were newly registered/refreshed.
pub fn discover_and_register(extra_dirs: &[PathBuf]) -> usize {
    let mut dirs: Vec<PathBuf> = extra_dirs.to_vec();
    if let Some(env_dirs) = std::env::var_os("CRATER_PLUGIN_DIR") {
        dirs.extend(std::env::split_paths(&env_dirs));
    }
    dirs.push(crater_core::crater_home().join("plugins"));

    let mut count = 0usize;
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        entries.sort();
        for path in entries {
            if !is_plugin_candidate(&path) {
                continue;
            }
            let transport = SubprocessPluginTransport::new(&path, Vec::new());
            match transport.call(&PluginRequest::Describe) {
                Ok(PluginResponse::Described {
                    protocol,
                    name,
                    doc: _,
                }) if protocol == PLUGIN_PROTOCOL_VERSION && !name.trim().is_empty() => {
                    tracing::debug!(
                        "plugin: registered L3 plugin `{name}` from {}",
                        path.display()
                    );
                    register_plugin(name, Box::new(transport));
                    count += 1;
                }
                Ok(other) => {
                    tracing::warn!(
                        "plugin: ignoring incompatible plugin {} ({other:?})",
                        path.display()
                    );
                }
                Err(e) => {
                    tracing::warn!("plugin: describe failed for {}: {e}", path.display());
                }
            }
        }
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discover_ignores_missing_and_non_plugin_files() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("README.txt"), "not a plugin").unwrap();
        let count = discover_and_register(&[d.path().to_path_buf(), d.path().join("missing")]);
        assert_eq!(count, 0);
    }

    #[test]
    fn subprocess_plugin_transport_handles_json_describe_round_trip() {
        let (program, args) = if cfg!(windows) {
            (
                "powershell".to_string(),
                vec![
                    "-NoProfile".to_string(),
                    "-Command".to_string(),
                    "[Console]::In.ReadLine() | Out-Null; Write-Output '{\"status\":\"described\",\"protocol\":1,\"name\":\"demo_plugin\",\"doc\":\"test\"}'"
                        .to_string(),
                ],
            )
        } else {
            (
                "sh".to_string(),
                vec![
                    "-c".to_string(),
                    "read _; printf '%s\\n' '{\"status\":\"described\",\"protocol\":1,\"name\":\"demo_plugin\",\"doc\":\"test\"}'"
                        .to_string(),
                ],
            )
        };
        let t = SubprocessPluginTransport::new(program, args);
        let resp = t.call(&PluginRequest::Describe).unwrap();
        match resp {
            PluginResponse::Described { protocol, name, .. } => {
                assert_eq!(protocol, PLUGIN_PROTOCOL_VERSION);
                assert_eq!(name, "demo_plugin");
            }
            other => panic!("unexpected response: {other:?}"),
        }
    }
}
