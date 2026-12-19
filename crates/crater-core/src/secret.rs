//! Global and scoped sensitive-value registry for defense-in-depth redaction
//! across streamed logs, command outputs, diffs, and error messages.

use std::sync::{OnceLock, RwLock};

/// Thread-safe registry of secret values to mask as `<redacted>`.
#[derive(Debug, Default)]
pub struct SecretRegistry {
    secrets: RwLock<Vec<String>>,
}

impl SecretRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a secret string (ignores empty values and deduplicates).
    /// Keeps entries sorted longest-first so compound secrets are redacted cleanly
    /// before any shorter substring.
    pub fn register(&self, secret: impl Into<String>) {
        let s = secret.into();
        if s.is_empty() {
            return;
        }
        let Ok(mut guard) = self.secrets.write() else {
            return;
        };
        if !guard.iter().any(|existing| existing == &s) {
            guard.push(s);
            guard.sort_by_key(|a| std::cmp::Reverse(a.len()));
        }
    }

    /// Replace every registered secret occurrence in `text` with `<redacted>`.
    pub fn redact(&self, text: &str) -> String {
        let Ok(guard) = self.secrets.read() else {
            return text.to_string();
        };
        if guard.is_empty() {
            return text.to_string();
        }
        let mut out = text.to_string();
        for s in guard.iter() {
            if out.contains(s.as_str()) {
                out = out.replace(s.as_str(), "<redacted>");
            }
        }
        out
    }

    pub fn len(&self) -> usize {
        self.secrets.read().map(|g| g.len()).unwrap_or(0)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Process-wide secret registry used by CLI runners, stream loggers, and diffs.
pub fn global_secrets() -> &'static SecretRegistry {
    static GLOBAL: OnceLock<SecretRegistry> = OnceLock::new();
    GLOBAL.get_or_init(SecretRegistry::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn longest_secret_redacts_before_substring_and_ignores_empty() {
        let reg = SecretRegistry::new();
        reg.register("");
        reg.register("secret");
        reg.register("super-secret-token");
        reg.register("secret");
        assert_eq!(reg.len(), 2);

        let masked = reg.redact("a=super-secret-token b=secret");
        assert_eq!(masked, "a=<redacted> b=<redacted>");
    }
}
