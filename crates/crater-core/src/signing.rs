//! Pure-Rust Ed25519 detached signatures for offline closures and packages.
//!
//! Signatures are computed over the SHA-256 digest of the artifact bytes so
//! multi-GiB tarballs can be signed and verified in bounded memory.

use std::io::Read;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine as _;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const SECRET_KEY_PREFIX: &str = "crater-ed25519-sk-v1:";
pub const PUBLIC_KEY_PREFIX: &str = "crater-ed25519-pk-v1:";
pub const SIGNATURE_PREFIX: &str = "crater-ed25519-sig-v1:";

/// Generated Ed25519 keypair encoded as printable prefixed Base64 strings.
pub struct KeyPair {
    pub secret_key: Zeroizing<String>,
    pub public_key: String,
}

/// Generate a fresh Ed25519 signing/verifying keypair using the OS CSPRNG.
pub fn generate_keypair() -> crate::Result<KeyPair> {
    let mut seed = Zeroizing::new([0u8; 32]);
    getrandom::fill(seed.as_mut()).map_err(|e| anyhow::anyhow!("CSPRNG failed: {e}"))?;
    let sk = SigningKey::from_bytes(&seed);
    let vk = sk.verifying_key();
    Ok(KeyPair {
        secret_key: Zeroizing::new(format!("{SECRET_KEY_PREFIX}{}", B64.encode(sk.to_bytes()))),
        public_key: format!("{PUBLIC_KEY_PREFIX}{}", B64.encode(vk.to_bytes())),
    })
}

fn parse_prefixed_array<const N: usize>(
    raw: &str,
    prefix: &str,
    label: &str,
) -> crate::Result<[u8; N]> {
    let trimmed = raw.trim_start_matches('\u{feff}').trim();
    let body = trimmed
        .strip_prefix(prefix)
        .ok_or_else(|| anyhow::anyhow!("无效 {label}: 缺少前缀 `{prefix}`"))?;
    let bytes = B64
        .decode(body.trim())
        .map_err(|e| anyhow::anyhow!("无效 {label} Base64: {e}"))?;
    bytes
        .try_into()
        .map_err(|_| anyhow::anyhow!("无效 {label} 长度（期望 {N} 字节）"))
}

fn sha256_file_bytes(path: &Path) -> crate::Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)
        .map_err(|e| anyhow::anyhow!("打开待签名/校验文件 {} 失败: {e}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// Sign an arbitrary byte slice (over its SHA-256 digest).
pub fn sign_bytes(data: &[u8], secret_key_str: &str) -> crate::Result<String> {
    let digest: [u8; 32] = Sha256::digest(data).into();
    sign_digest(&digest, secret_key_str)
}

/// Verify a detached signature over an arbitrary byte slice.
pub fn verify_bytes(data: &[u8], sig_str: &str, public_key_str: &str) -> crate::Result<()> {
    let digest: [u8; 32] = Sha256::digest(data).into();
    verify_digest(&digest, sig_str, public_key_str)
}

/// Sign a file on disk using streaming SHA-256.
pub fn sign_file(path: &Path, secret_key_str: &str) -> crate::Result<String> {
    let digest = sha256_file_bytes(path)?;
    sign_digest(&digest, secret_key_str)
}

/// Verify a file's detached signature using streaming SHA-256.
pub fn verify_file(path: &Path, sig_str: &str, public_key_str: &str) -> crate::Result<()> {
    let digest = sha256_file_bytes(path)?;
    verify_digest(&digest, sig_str, public_key_str)
}

fn sign_digest(digest: &[u8; 32], secret_key_str: &str) -> crate::Result<String> {
    let sk_bytes = Zeroizing::new(parse_prefixed_array::<32>(
        secret_key_str,
        SECRET_KEY_PREFIX,
        "Ed25519 私钥",
    )?);
    let sk = SigningKey::from_bytes(&sk_bytes);
    let sig: Signature = sk.sign(digest);
    Ok(format!("{SIGNATURE_PREFIX}{}", B64.encode(sig.to_bytes())))
}

fn verify_digest(digest: &[u8; 32], sig_str: &str, public_key_str: &str) -> crate::Result<()> {
    let pk_bytes = parse_prefixed_array::<32>(public_key_str, PUBLIC_KEY_PREFIX, "Ed25519 公钥")?;
    let sig_bytes = parse_prefixed_array::<64>(sig_str, SIGNATURE_PREFIX, "Ed25519 签名")?;
    let vk = VerifyingKey::from_bytes(&pk_bytes)
        .map_err(|e| anyhow::anyhow!("无效 Ed25519 公钥: {e}"))?;
    let sig = Signature::from_bytes(&sig_bytes);
    vk.verify(digest, &sig)
        .map_err(|_| anyhow::anyhow!("制品 Ed25519 签名校验失败（文件被篡改或公钥不匹配）"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify_bytes_and_file_round_trip() {
        let kp = generate_keypair().unwrap();
        let other = generate_keypair().unwrap();

        let payload = b"crater offline closure payload";
        let sig = sign_bytes(payload, &kp.secret_key).unwrap();
        assert!(verify_bytes(payload, &sig, &kp.public_key).is_ok());
        assert!(verify_bytes(b"tampered", &sig, &kp.public_key).is_err());
        assert!(verify_bytes(payload, &sig, &other.public_key).is_err());

        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("closure.tar");
        std::fs::write(&f, payload).unwrap();
        let fsig = sign_file(&f, &kp.secret_key).unwrap();
        assert!(verify_file(&f, &fsig, &kp.public_key).is_ok());
        std::fs::write(&f, b"corrupted").unwrap();
        assert!(verify_file(&f, &fsig, &kp.public_key).is_err());
    }
}
