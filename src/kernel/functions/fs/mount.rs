#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! 挂载/卸载系统调用 — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe, 纯类型安全
//! - 委托 `privileged/fs/vfs::api` 完成
//! - mount 需 `CAP_SYS_ADMIN` 能力
//!
//! ## Framekernel 简化
//!
//! - [`mount_syscall`] target 必须非空, fstype 必须在已知列表
//! - [`umount2_syscall`] target 必须非空, 需 `CAP_SYS_ADMIN`

use crate::functions::fs::api as fw;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

// ============================================================================
// mount
// ============================================================================

use super::authorize;
use super::subject;
use super::vfs_types::SubjectId;
/// mount(source, target, fstype) — 挂载文件系统
///
/// 需 `CAP_SYS_ADMIN` (capability 0x01) 才能挂载.
/// Framekernel 简化: 仅支持 5 种内置 FS (ramfs/egfs/tmpfs/procfs/devfs),
/// 校验先于 privileged 调用, 失败一律 ENODEV.
///
/// # Errors
/// 当 `target_ptr` 为空/越界、`fstype_ptr` 为空或越界、`source_ptr` 越界时返回 `EFAULT` 或 `EINVAL`;
/// 当缺少 `CAP_SYS_ADMIN` 能力时返回 `EACCES`; 其余错误以对应的 `Errno` 返回.
pub fn mount_syscall(source_ptr: u64, target_ptr: u64, fstype_ptr: u64) -> Result<usize, Errno> {
    if target_ptr == 0 {
        return Err(Errno::Efault);
    }
    if fstype_ptr == 0 {
        return Err(Errno::Einval);
    }
    if !api::validate_user_ptr(target_ptr) {
        return Err(Errno::Efault);
    }
    if !api::validate_user_buf(fstype_ptr, 1) {
        return Err(Errno::Efault);
    }
    if source_ptr != 0 && !api::validate_user_ptr(source_ptr) {
        return Err(Errno::Efault);
    }

    let pwm = current_pwm();
    if authorize::require_system_admin(SubjectId::new(pwm)).is_err() {
        return Err(Errno::Eacces);
    }

    // 框架端会解析 fstype; 校验则委托 privileged 内置白名单 (ramfs/egfs/...).
    // 两个用户串都在边界复制为内核 C 串.
    let target = fw::copy_user_cstr(target_ptr)?;
    let fstype = fw::copy_user_cstr(fstype_ptr)?;
    let r = fw::vfs_mount(target.as_ptr(), fstype.as_ptr());
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

// ============================================================================
// umount2
// ============================================================================

/// umount2(target, flags) — 卸载文件系统
///
/// Framekernel 简化: 暂不解析 flags (`MNT_FORCE` 等), 仅按 path 卸载.
/// 需 `CAP_SYS_ADMIN`.
///
/// # Errors
/// 当 `target_ptr` 为空或越界时返回 `EFAULT`; 当缺少 `CAP_SYS_ADMIN` 能力时返回 `EACCES`;
/// 其余错误 (如挂载点不存在等) 以对应的 `Errno` 返回.
pub fn umount2_syscall(target_ptr: u64, flags: i32) -> Result<usize, Errno> {
    if target_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(target_ptr) {
        return Err(Errno::Efault);
    }

    let pwm = current_pwm();
    if authorize::require_system_admin(SubjectId::new(pwm)).is_err() {
        return Err(Errno::Eacces);
    }

    let target = fw::copy_user_cstr(target_ptr)?;
    let r = fw::vfs_umount(target.as_ptr(), flags);
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

// ============================================================================
// 内部辅助
// ============================================================================

/// 取当前进程凭证 (历史硬编码 `TEST_PWM` 路径已弃用)。
///
/// mount/umount2 在调用前还需 `pwm_has_capability(..., CAP_SYS_ADMIN)` 检查,
/// 这里仅返回原始凭证,真正权限决策交给 capability 模块。
fn current_pwm() -> u64 {
    subject::current_raw()
}
