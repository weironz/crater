//! Subprocess stdio JSON-line host for Crater L3 external resource plugins.
//!
//! Spawns a plugin binary per request (or reuses a simple request/response line
//! exchange) speaking [`crater_ir::plugin::PluginRequest`] /
//! [`crater_ir::plugin::PluginResponse`].

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};
use crater_ir::plugin::{PluginRequest, PluginResponse, PluginTransport};

/// Launches an external executable speaking the Crater L3 JSON-line protocol.
#[allow(dead_code)]
pub struct SubprocessPluginTransport {
    program: PathBuf,
    args: Vec<String>,
}

#[allow(dead_code)]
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
