#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! 文件访问系统调用 — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe, 纯类型安全
//! - 委托 `privileged/fs/vfs::api` 完成
//!
//! ## POSIX 语义
//!
//! - [`access_syscall`] 检查可访问性 (`R_OK/W_OK/X_OK/F_OK`)
//! - [`unlink_syscall`] 解除链接 (删除文件)

use crate::functions::fs::api as fw;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

// ============================================================================
// 权限位
// ============================================================================

use super::authorize;
use super::authorize::{FS_CAP_EXECUTE, FS_CAP_READ, FS_CAP_WRITE};
use super::subject;
use super::vfs_types::SubjectId;
/// `F_OK` - 文件存在性检查
pub const F_OK: i32 = 0;
/// `R_OK` - 可读
pub const R_OK: i32 = 4;
/// `W_OK` - 可写
pub const W_OK: i32 = 2;
/// `X_OK` - 可执行
pub const X_OK: i32 = 1;

// ============================================================================
// access
// ============================================================================

/// access(path, mode) — 检查当前用户对路径的访问权
///
/// mode 是 `R_OK/W_OK/X_OK` 的位或, `F_OK` 表示存在性检查.
/// 权限语义 (DECISION-077 方案 A): 复用能力制 — `R_OK/W_OK/X_OK` 映射到
/// FS 能力域位 (`FS_CAP_READ/WRITE/EXECUTE`), 与 open/read/write 路径
/// (ramfs/egfs `check_permission`) 一致; `F_OK` 仅做存在性检查.
///
/// # Errors
/// 当 `path_ptr` 为空指针或不在用户可访问范围内时返回 `EFAULT`;
/// 当 `mode` 超出合法范围 (`0..=0o7`) 时返回 `EINVAL`;
/// 当路径不存在或进程缺少对应 FS 能力时返回 `EACCES`.
pub fn access_syscall(path_ptr: u64, mode: i32) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    // mode 仅取低 6 位 (POSIX R|W|X|F)
    if !(0..=0o7).contains(&mode) {
        return Err(Errno::Einval);
    }
    let pwm = current_pwm();
    // DECISION-077 方案 A: 能力制校验 — mode 位映射到 FS 能力域位.
    // 与 open/read/write 路径的 check_permission (ramfs/egfs) 语义一致:
    // R_OK 对应 `FS_CAP_READ`, W_OK 对应 `FS_CAP_WRITE`, X_OK 对应 `FS_CAP_EXECUTE`.
    // F_OK (mode=0) 不要求任何能力, 仅做存在性检查.
    let mut required_caps: u64 = 0;
    if mode & R_OK != 0 {
        required_caps |= FS_CAP_READ;
    }
    if mode & W_OK != 0 {
        required_caps |= FS_CAP_WRITE;
    }
    if mode & X_OK != 0 {
        required_caps |= FS_CAP_EXECUTE;
    }
    if required_caps != 0 && !authorize::has_fs_capability(SubjectId::new(pwm), required_caps) {
        return Err(Errno::Eacces);
    }
    // 用户路径先复制到内核缓冲, VFS 不再扫描用户 VA.
    let path = fw::copy_user_cstr(path_ptr)?;
    // 调用 vfs_stat_safe 验证存在性; 不需要 VfsStat 内容.
    let _stat = fw::vfs_stat_safe(path.as_ptr(), pwm).ok_or(Errno::Eacces)?;
    Ok(0)
}

// ============================================================================
// faccessat (简化: 同 access)
// ============================================================================

/// faccessat(dirfd, path, mode, flags) — 相对目录 fd 的 access.
///
/// Framekernel 简化: 不支持 `AT_EACCESS/AT_SYMLINK_NOFOLLOW`, 行为同 access.
///
/// # Errors
/// 错误条件与 [`access_syscall`] 相同, 参见其 `# Errors` 段.
pub fn faccessat_syscall(
    _dirfd: i32,
    path_ptr: u64,
    mode: i32,
    _flags: i32,
) -> Result<usize, Errno> {
    access_syscall(path_ptr, mode)
}

/// faccessat2(dirfd, path, mode, flags) — 相对目录 fd 的 access (带 flags).
///
/// SIMPLIFIED: 仅支持 `flags == 0`; `AT_EACCESS` / `AT_SYMLINK_NOFOLLOW` 未接线,
/// 非零 flags 返回 `ENOTSUP`; 需要额外凭证或符号链接语义时扩展本入口.
///
/// # Errors
/// - `flags != 0` → `ENOTSUP`
/// - 其余错误与 [`faccessat_syscall`] 相同.
pub fn faccessat2_syscall(
    dirfd: i32,
    path_ptr: u64,
    mode: i32,
    flags: i32,
) -> Result<usize, Errno> {
    if flags != 0 {
        return Err(Errno::Enotsup);
    }
    faccessat_syscall(dirfd, path_ptr, mode, 0)
}

// ============================================================================
// unlink
// ============================================================================

/// unlink(path) — 删除一个名称到 inode 的链接
///
/// 若为最后链接且无进程打开该文件, 则删除文件.
///
/// # Errors
/// 当 `path_ptr` 为空指针或不在用户可访问范围内时返回 `EFAULT`;
/// 其余错误 (如路径不存在、无权限、目录非空等) 以对应的 `Errno` 返回.
pub fn unlink_syscall(path_ptr: u64) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    let pwm = current_pwm();
    let path = fw::copy_user_cstr(path_ptr)?;
    let r = fw::vfs_unlink(path.as_ptr(), pwm);
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

/// `unlinkat(dirfd, path, flags)` — 带 flags 的解除链接.
///
/// `flags == 0` 删除文件链接；`flags == AT_REMOVEDIR(0x200)` 删除空目录；
/// 其余 flags 返回 `EINVAL`.
///
/// SIMPLIFIED: 当前 VFS 仅支持 `AT_FDCWD` 语义, 不解析 `dirfd`;
/// 其他 `*at` 封装沿用同一简化口径;
/// 需要相对目录 fd 语义时扩展本入口与公共路径解析.
///
/// # Errors
/// 未知 flags → `EINVAL`；其余错误与 [`unlink_syscall`] / `mode::rmdir_syscall` 相同.
pub fn unlinkat_syscall(_dirfd: i32, path_ptr: u64, flags: i32) -> Result<usize, Errno> {
    const AT_REMOVEDIR: i32 = 0x200;
    match flags {
        0 => unlink_syscall(path_ptr),
        AT_REMOVEDIR => crate::functions::fs::mode::rmdir_syscall(path_ptr),
        _ => Err(Errno::Einval),
    }
}

// ============================================================================
// 内部辅助
// ============================================================================

/// 取当前进程凭证 (历史硬编码 `TEST_PWM` 路径已弃用)。
fn current_pwm() -> u64 {
    subject::current_raw()
}

#[cfg(test)]
mod dp2_access_tests {
    use super::{faccessat2_syscall, unlinkat_syscall};
    use crate::privileged::syscall::Errno;

    /// faccessat2 的未知 flags 必须明确 ENOTSUP, 不静默退化为 faccessat.
    #[test]
    fn faccessat2_rejects_unknown_flags() {
        assert!(matches!(
            faccessat2_syscall(0, 0, 0, 1),
            Err(Errno::Enotsup)
        ));
    }

    /// unlinkat 只接受 0 与 AT_REMOVEDIR(0x200); 其他位组合必须 EINVAL.
    #[test]
    fn unlinkat_rejects_unknown_flags() {
        for bad in [1, 0x100, 0x400, 0x201, -1] {
            assert!(
                matches!(unlinkat_syscall(-100, 0, bad), Err(Errno::Einval)),
                "flags={bad:#x}"
            );
        }
    }
}
