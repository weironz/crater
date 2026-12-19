//! `crater sign` —— Ed25519 密钥生成与离线闭包/制品分离签名校验。

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub(crate) enum SignCmd {
    /// 生成 Ed25519 签名密钥对（私钥 + 公钥）
    Keygen {
        /// 输出前缀（生成 `<out>.sk` 与 `<out>.pk`）
        #[arg(long, default_value = "crater-signing")]
        out: PathBuf,
    },
    /// 为离线闭包/制品文件生成 `<file>.sig` 分离签名
    Sign {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        key: PathBuf,
        #[arg(long, value_name = "FILE")]
        sig: Option<PathBuf>,
    },
    /// 校验离线闭包/制品文件的 Ed25519 分离签名
    Verify {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        pubkey: PathBuf,
        #[arg(long, value_name = "FILE")]
        sig: Option<PathBuf>,
    },
}

fn default_sig_path(file: &std::path::Path) -> PathBuf {
    let mut s = file.as_os_str().to_os_string();
    s.push(".sig");
    PathBuf::from(s)
}

pub(crate) fn run(cmd: SignCmd) -> Result<()> {
    match cmd {
        SignCmd::Keygen { out } => {
            let kp = crater_core::signing::generate_keypair()?;
            let sk_path = out.with_extension("sk");
            let pk_path = out.with_extension("pk");
            std::fs::write(&sk_path, format!("{}\n", *kp.secret_key))?;
            std::fs::write(&pk_path, format!("{}\n", kp.public_key))?;
            println!("私钥已写入 {}", sk_path.display());
            println!("公钥已写入 {}", pk_path.display());
            Ok(())
        }
        SignCmd::Sign { file, key, sig } => {
            let sk = std::fs::read_to_string(&key)?;
            let signature = crater_core::signing::sign_file(&file, &sk)?;
            let sig_path = sig.unwrap_or_else(|| default_sig_path(&file));
            std::fs::write(&sig_path, format!("{signature}\n"))?;
            println!("签名已写入 {}", sig_path.display());
            Ok(())
        }
        SignCmd::Verify { file, pubkey, sig } => {
            let pk = std::fs::read_to_string(&pubkey)?;
            let sig_path = sig.unwrap_or_else(|| default_sig_path(&file));
            let signature = std::fs::read_to_string(&sig_path)?;
            crater_core::signing::verify_file(&file, &signature, &pk)?;
            println!("✓ 签名校验通过: {}", file.display());
            Ok(())
        }
    }
}
