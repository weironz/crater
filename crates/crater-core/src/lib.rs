//! crater-core —— 部署引擎的基础设施层。
//!
//! 这里**只放"与管线无关"的东西**:传输、制品、机群规格、事实。五动词的
//! 语义(蓝图 IR、plan/apply/verify)在 `crater-ir`,命令面在 `crater-cli`。
//!
//! - [`spec`]     :inventory 的形状(主机 / 组 / 三层 vars / 凭据)
//! - [`executor`] :在目标上跑命令(Local / SSH)
//! - `store`      :本地 OCI store 与 registry 客户端（`oci` feature）
//! - [`bundle`]   :离线闭包的制品格式(内容寻址的 blob + manifest)
//! - `source`     :按 URL 取字节(带镜像回退，`http` feature)
//! - [`state`]    :部署记账(`~/.crater/state`)
//! - [`arch`]     :CPU 架构归一到 OCI 平台名
//! - [`os`]       :发行版族抽象(debian / rhel)
//! - [`dag`]      :依赖定序
//! - [`diagnose`] :离线规则诊断
//! - [`zip`]      :控制端解包(目标机零依赖,见 D-103)
//!
//! 旧 task 管线的 `engine` / `task` / `component` / `project` / `module` /
//! `ai` 已在 D-151 整块删除。

use std::path::PathBuf;
#[cfg(any(feature = "oci", feature = "http"))]
use std::time::Duration;

pub mod arch;
pub mod bundle;
pub mod dag;
pub mod diagnose;
pub mod diff;
pub mod executor;
pub mod os;
pub mod secret;
#[cfg(feature = "signing")]
pub mod signing;
#[cfg(feature = "http")]
pub mod source;
pub mod spec;
#[cfg(feature = "ssh")]
pub mod ssh_config;
pub mod state;
#[cfg(feature = "oci")]
pub mod store;
#[cfg(feature = "vault")]
pub mod vault;
pub mod zip;

/// Crate-wide result type.
pub use anyhow::Result;

/// Default TCP connect timeout shared across HTTP (`source`) and OCI (`store`) clients.
#[cfg(any(feature = "oci", feature = "http"))]
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Default idle read timeout shared across HTTP (`source`) and OCI (`store`) clients.
#[cfg(any(feature = "oci", feature = "http"))]
pub(crate) const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Cross-platform user home directory: `HOME` (Unix / Git Bash / explicit
/// override) → `USERPROFILE` (Windows) → `HOMEDRIVE` + `HOMEPATH`.
pub fn user_home_dir() -> Option<PathBuf> {
    if let Some(h) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(h));
    }
    if let Some(h) = std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(h));
    }
    if let (Some(drive), Some(path)) = (
        std::env::var_os("HOMEDRIVE").filter(|v| !v.is_empty()),
        std::env::var_os("HOMEPATH").filter(|v| !v.is_empty()),
    ) {
        let mut p = PathBuf::from(drive);
        p.push(path);
        return Some(p);
    }
    None
}

/// `$CRATER_HOME` or `~/.crater` (cross-platform: `HOME` / `USERPROFILE`).
pub fn crater_home() -> PathBuf {
    if let Some(h) = std::env::var_os("CRATER_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(h);
    }
    let home = user_home_dir().unwrap_or_else(std::env::temp_dir);
    home.join(".crater")
}
