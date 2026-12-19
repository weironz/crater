//! `crater vault` —— 加密/解密/查看/轮换入库的敏感变量或密钥文件。

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub(crate) enum VaultCmd {
    /// 原地加密文件（AES-256-GCM + PBKDF2-SHA256）
    Encrypt {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        password_file: Option<PathBuf>,
    },
    /// 原地解密 vault 文件
    Decrypt {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        password_file: Option<PathBuf>,
    },
    /// 在标准输出查看解密内容（不修改磁盘文件）
    View {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        password_file: Option<PathBuf>,
    },
    /// 使用新密码重新加密 vault 文件
    Rekey {
        file: PathBuf,
        #[arg(long, value_name = "FILE")]
        old_password_file: Option<PathBuf>,
        #[arg(long, value_name = "FILE")]
        new_password_file: PathBuf,
    },
}

pub(crate) fn run(cmd: VaultCmd) -> Result<()> {
    match cmd {
        VaultCmd::Encrypt {
            file,
            password_file,
        } => {
            let pw = crater_core::vault::resolve_vault_password(None, password_file.as_deref())?;
            crater_core::secret::global_secrets().register(&pw);
            crater_core::vault::encrypt_file(&file, &pw)?;
            println!("已加密 {}", file.display());
            Ok(())
        }
        VaultCmd::Decrypt {
            file,
            password_file,
        } => {
            let pw = crater_core::vault::resolve_vault_password(None, password_file.as_deref())?;
            crater_core::secret::global_secrets().register(&pw);
            crater_core::vault::decrypt_file(&file, &pw)?;
            println!("已解密 {}", file.display());
            Ok(())
        }
        VaultCmd::View {
            file,
            password_file,
        } => {
            let pw = crater_core::vault::resolve_vault_password(None, password_file.as_deref())?;
            crater_core::secret::global_secrets().register(&pw);
            let raw = std::fs::read_to_string(&file)?;
            let pt = crater_core::vault::decrypt(&raw, &pw)?;
            print!("{}", String::from_utf8_lossy(pt.as_slice()));
            Ok(())
        }
        VaultCmd::Rekey {
            file,
            old_password_file,
            new_password_file,
        } => {
            let old_pw =
                crater_core::vault::resolve_vault_password(None, old_password_file.as_deref())?;
            let new_pw =
                crater_core::vault::resolve_vault_password(None, Some(&new_password_file))?;
            crater_core::secret::global_secrets().register(&old_pw);
            crater_core::secret::global_secrets().register(&new_pw);
            let raw = std::fs::read_to_string(&file)?;
            let next = crater_core::vault::rekey(&raw, &old_pw, &new_pw)?;
            std::fs::write(&file, next)?;
            println!("已完成密码轮换 {}", file.display());
            Ok(())
        }
    }
}
