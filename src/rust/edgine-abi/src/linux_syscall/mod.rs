//! Linux syscall 架构原生编号表与共享私有号空间.
//!
//! 每架构各自持有一份原生 Linux 编号表（[`x86_64`] / [`aarch64`]），当前
//! 目标架构的常量经 `cfg(target_arch)` 在模块根部导出；EG/SGEG 私有号
//! 跨架构同号，集中在 [`private`]。
//!
//! 过渡期保留 [`compat`] 翻译壳，供尚未迁移的内核入口与用户库使用；
//! NS-2 / NS-3 完成调用点切换后删除。

pub mod aarch64;
pub mod private;
pub mod x86_64;

#[cfg(target_arch = "aarch64")]
pub use aarch64::*;
#[cfg(target_arch = "x86_64")]
pub use x86_64::*;

pub use private::{PRIVATE_BASE, PRIVATE_END};

/// 过渡期兼容翻译壳（NS-1 暂留，调用点迁完后删除）.
#[doc(hidden)]
pub mod compat;

#[doc(hidden)]
pub use compat::{PRIVATE_LEGACY_BASE, UNKNOWN, aarch64_to_canonical, canonical_to_aarch64};
