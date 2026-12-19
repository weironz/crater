//! Pure-Rust encrypted secrets vault (AES-256-GCM + PBKDF2-HMAC-SHA256).
//!
//! Envelope format (Git-friendly UTF-8 text):
//! ```text
//! $CRATER_VAULT;1.0;AES256-GCM;PBKDF2-SHA256
//! {"salt":"<b64>","nonce":"<b64>","iters":210000,"ct":"<b64>"}
//! ```

use std::path::Path;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use sha2_11::Sha256;
use zeroize::Zeroizing;

/// Header prefix identifying a Crater vault-encrypted payload.
pub const VAULT_HEADER: &str = "$CRATER_VAULT;1.0;AES256-GCM;PBKDF2-SHA256";
/// OWASP-aligned default PBKDF2-HMAC-SHA256 iteration count.
pub const DEFAULT_PBKDF2_ITERS: u32 = 210_000;
const SALT_LEN: usize = 16;
const NONCE_LEN: usize = 12;

#[derive(Debug, Serialize, Deserialize)]
struct VaultPayload {
    salt: String,
    nonce: String,
    iters: u32,
    ct: String,
}

/// Return `true` when `text` starts with the Crater vault header.
pub fn is_vault_encrypted(text: &str) -> bool {
    text.trim_start_matches('\u{feff}')
        .trim_start()
        .starts_with(VAULT_HEADER)
}

fn derive_key(password: &str, salt: &[u8], iters: u32) -> Zeroizing<[u8; 32]> {
    let mut key = Zeroizing::new([0u8; 32]);
    pbkdf2::pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, iters, key.as_mut());
    key
}

/// Encrypt `plaintext` with `password` using a random salt/nonce and AES-256-GCM.
pub fn encrypt(plaintext: &[u8], password: &str) -> crate::Result<String> {
    encrypt_with_iters(plaintext, password, DEFAULT_PBKDF2_ITERS)
}

/// Encrypt `plaintext` with an explicit PBKDF2 iteration count (used by unit tests).
pub fn encrypt_with_iters(plaintext: &[u8], password: &str, iters: u32) -> crate::Result<String> {
    if password.is_empty() {
        anyhow::bail!("vault 密码不能为空");
    }
    if iters < 1_000 {
        anyhow::bail!("vault PBKDF2 迭代次数过低 ({iters})");
    }
    let mut salt = [0u8; SALT_LEN];
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut salt).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;
    getrandom::fill(&mut nonce_bytes).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;

    let key = derive_key(password, &salt, iters);
    let cipher = Aes256Gcm::new_from_slice(key.as_ref())
        .map_err(|e| anyhow::anyhow!("vault cipher init failed: {e}"))?;
    let nonce = Nonce::from(nonce_bytes);
    let ct = cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| anyhow::anyhow!("vault encrypt failed: {e}"))?;

    let payload = VaultPayload {
        salt: B64.encode(salt),
        nonce: B64.encode(nonce_bytes),
        iters,
        ct: B64.encode(ct),
    };
    let json = serde_json::to_string(&payload)?;
    Ok(format!("{VAULT_HEADER}\n{json}\n"))
}

/// Decrypt a Crater vault envelope, verifying header and GCM authentication tag.
pub fn decrypt(envelope: &str, password: &str) -> crate::Result<Zeroizing<Vec<u8>>> {
    if password.is_empty() {
        anyhow::bail!("vault 密码不能为空");
    }
    let clean = envelope.trim_start_matches('\u{feff}').trim();
    let Some((header, body)) = clean.split_once('\n') else {
        anyhow::bail!("无效 vault 格式: 缺少头部或密文主体");
    };
    if header.trim() != VAULT_HEADER {
        anyhow::bail!("不支持的 vault 头部: `{}`", header.trim());
    }
    let payload: VaultPayload = serde_json::from_str(body.trim())
        .map_err(|e| anyhow::anyhow!("无效 vault JSON 载荷: {e}"))?;
    if payload.iters < 1_000 {
        anyhow::bail!("vault 迭代参数无效 ({})", payload.iters);
    }

    let salt = B64
        .decode(payload.salt.trim())
        .map_err(|e| anyhow::anyhow!("vault salt 解码失败: {e}"))?;
    let nonce_vec = B64
        .decode(payload.nonce.trim())
        .map_err(|e| anyhow::anyhow!("vault nonce 解码失败: {e}"))?;
    let ct = B64
        .decode(payload.ct.trim())
        .map_err(|e| anyhow::anyhow!("vault 密文解码失败: {e}"))?;
    if salt.len() != SALT_LEN {
        anyhow::bail!("vault salt 长度无效");
    }
    let nonce_bytes: [u8; NONCE_LEN] = nonce_vec
        .try_into()
        .map_err(|_| anyhow::anyhow!("vault nonce 长度无效"))?;

    let key = derive_key(password, &salt, payload.iters);
    let cipher = Aes256Gcm::new_from_slice(key.as_ref())
        .map_err(|e| anyhow::anyhow!("vault cipher init failed: {e}"))?;
    let nonce = Nonce::from(nonce_bytes);
    let plaintext = cipher
        .decrypt(&nonce, ct.as_slice())
        .map_err(|_| anyhow::anyhow!("vault 解密失败（密码错误或密文已篡改）"))?;
    Ok(Zeroizing::new(plaintext))
}

/// Re-encrypt an existing vault envelope under a new password.
pub fn rekey(envelope: &str, old_password: &str, new_password: &str) -> crate::Result<String> {
    let pt = decrypt(envelope, old_password)?;
    encrypt(pt.as_slice(), new_password)
}

/// Encrypt a file on disk in place (atomically via sibling temp file).
pub fn encrypt_file(path: &Path, password: &str) -> crate::Result<()> {
    let data = std::fs::read(path)?;
    if let Ok(text) = std::str::from_utf8(&data) {
        if is_vault_encrypted(text) {
            anyhow::bail!("文件 {} 已经处于 vault 加密状态", path.display());
        }
    }
    let env = encrypt(&data, password)?;
    write_atomic(path, env.as_bytes())
}

/// Decrypt a vault-encrypted file on disk in place (atomically).
pub fn decrypt_file(path: &Path, password: &str) -> crate::Result<()> {
    let text = std::fs::read_to_string(path)?;
    let pt = decrypt(&text, password)?;
    write_atomic(path, pt.as_slice())
}

/// Read a password from explicit value, `CRATER_VAULT_PASSWORD`, or
/// `CRATER_VAULT_PASSWORD_FILE`.
pub fn resolve_vault_password(
    explicit: Option<&str>,
    password_file: Option<&Path>,
) -> crate::Result<String> {
    if let Some(p) = explicit {
        if !p.is_empty() {
            return Ok(p.to_string());
        }
    }
    if let Some(f) = password_file {
        let s = std::fs::read_to_string(f)
            .map_err(|e| anyhow::anyhow!("读 vault 密码文件 {} 失败: {e}", f.display()))?;
        let trimmed = s.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            anyhow::bail!("vault 密码文件 {} 为空", f.display());
        }
        return Ok(trimmed.to_string());
    }
    if let Ok(p) = std::env::var("CRATER_VAULT_PASSWORD") {
        if !p.is_empty() {
            return Ok(p);
        }
    }
    if let Ok(f) = std::env::var("CRATER_VAULT_PASSWORD_FILE") {
        if !f.is_empty() {
            return resolve_vault_password(None, Some(Path::new(&f)));
        }
    }
    anyhow::bail!(
        "缺少 vault 密码（请设置 CRATER_VAULT_PASSWORD / CRATER_VAULT_PASSWORD_FILE 或传 --vault-password-file）"
    )
}

fn write_atomic(path: &Path, bytes: &[u8]) -> crate::Result<()> {
    let tmp = path.with_extension("crater-vault.tmp");
    std::fs::write(&tmp, bytes)?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vault_round_trip_detects_wrong_password_and_tampering() {
        let secret = b"db_password: \"SuperSecret!123\"\n";
        let env = encrypt_with_iters(secret, "master-pw", 10_000).unwrap();
        assert!(is_vault_encrypted(&env));

        let pt = decrypt(&env, "master-pw").unwrap();
        assert_eq!(pt.as_slice(), secret);

        assert!(decrypt(&env, "wrong-pw").is_err());

        // Flip a character in the ciphertext payload.
        let mut tampered = env.clone();
        if let Some(pos) = tampered.find("\"ct\":\"") {
            let idx = pos + 6;
            let ch = if &tampered[idx..idx + 1] == "A" {
                "B"
            } else {
                "A"
            };
            tampered.replace_range(idx..idx + 1, ch);
        }
        assert!(decrypt(&tampered, "master-pw").is_err());
    }

    #[test]
    fn vault_file_encrypt_rekey_decrypt_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("secrets.yaml");
        std::fs::write(&p, "api_key: token-xyz\n").unwrap();

        encrypt_file(&p, "pw-1").unwrap();
        let encrypted = std::fs::read_to_string(&p).unwrap();
        assert!(is_vault_encrypted(&encrypted));
        assert!(!encrypted.contains("token-xyz"));

        let rekeyed = rekey(&encrypted, "pw-1", "pw-2").unwrap();
        assert!(decrypt(&rekeyed, "pw-1").is_err());
        std::fs::write(&p, rekeyed).unwrap();

        decrypt_file(&p, "pw-2").unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "api_key: token-xyz\n");
    }
}
