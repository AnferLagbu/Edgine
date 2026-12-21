#![deny(unsafe_code)]
//! 文件模式/目录系统调用 — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe,纯类型安全
//! - 委托 `privileged/fs/vfs::api` 完成

use crate::functions::fs::api as fw;
use crate::privileged::proc::DEFAULT_UMASK;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;
use core::sync::atomic::{AtomicU32, Ordering};

// ============================================================================
// umask
// ============================================================================

use super::subject;
/// 无进程上下文 (host 单测 / 早期启动) 时的 umask 缺省.
///
/// 有进程上下文时权威值在 `Process::fs_context` (K-03: `CLONE_FS` 线程共享);
/// 无进程上下文时回落本全局值, 与历史单全局语义等价.
static FALLBACK_UMASK: AtomicU32 = AtomicU32::new(DEFAULT_UMASK);

/// umask(mask) — 设置文件创建掩码,返回旧值
///
/// 简化: 0o777 范围 mask, 0 是合法参数。
///
/// # Errors
/// 当 `mask` 超过 0o777 (超出 9 bit) 时返回 `EINVAL`.
pub fn umask_syscall(mask: u32) -> Result<usize, Errno> {
    // mask 范围 0..=0o777 (9 bit)
    if mask > 0o777 {
        return Err(Errno::Einval);
    }
    let old = crate::privileged::proc::with_current_fs_context(|ctx| ctx.set_umask(mask))
        .unwrap_or_else(|| FALLBACK_UMASK.swap(mask, Ordering::SeqCst));
    Ok(old as usize)
}

// ============================================================================
// mkdir
// ============================================================================

/// mkdir(path, mode) — 创建目录
///
/// # Errors
/// 当 `path_ptr` 为空或不在用户可访问范围内时返回 `EFAULT`;
/// 其余错误 (如路径已存在、无权限等) 以对应的 `Errno` 返回.
pub fn mkdir_syscall(path_ptr: u64, _mode: i32) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    let pwm = current_pwm();
    let path = fw::copy_user_cstr(path_ptr)?;
    let r = fw::vfs_mkdir(path.as_ptr(), pwm);
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(crate::functions::intcast::usize_from_i32(r))
    }
}

// ============================================================================
// rmdir
// ============================================================================

/// rmdir(path) — 删除目录
///
/// # Errors
/// 当 `path_ptr` 为空或不在用户可访问范围内时返回 `EFAULT`;
/// 其余错误 (如目录不存在、非空、无权限等) 以对应的 `Errno` 返回.
pub fn rmdir_syscall(path_ptr: u64) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    let pwm = current_pwm();
    let path = fw::copy_user_cstr(path_ptr)?;
    let r = fw::vfs_rmdir(path.as_ptr(), pwm);
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(crate::functions::intcast::usize_from_i32(r))
    }
}

// ============================================================================
// chmod
// ============================================================================

/// chmod(path, mode) — 改变文件权限
///
/// # Errors
/// 当 `path_ptr` 为空或不在用户可访问范围内时返回 `EFAULT`;
/// 当 `mode` 超过 0o7777 (超出权限位范围) 时返回 `EINVAL`;
/// 其余错误 (如无权限等) 以对应的 `Errno` 返回.
pub fn chmod_syscall(path_ptr: u64, mode: u32) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    // mode 9 bit 合法
    if mode > 0o7777 {
        return Err(Errno::Einval);
    }
    let pwm = current_pwm();
    let path = fw::copy_user_cstr(path_ptr)?;
    let r = fw::vfs_chmod(
        path.as_ptr(),
        crate::functions::intcast::low_u16_from_u32(mode),
        pwm,
    );
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(crate::functions::intcast::usize_from_i32(r))
    }
}

/// fchmodat2(dirfd, path, mode, flags) — 相对目录 fd 的 chmod (带 flags).
///
/// SIMPLIFIED: 仅支持 `flags == 0`; `AT_SYMLINK_NOFOLLOW` / `AT_EMPTY_PATH`
/// 未接线, 非零 flags 返回 `ENOTSUP`; 需要符号链接或空路径语义时扩展本入口.
///
/// # Errors
/// - `flags != 0` → `ENOTSUP`
/// - 其余错误与 [`chmod_syscall`] 相同.
pub fn fchmodat2_syscall(
    _dirfd: i32,
    path_ptr: u64,
    mode: u32,
    flags: i32,
) -> Result<usize, Errno> {
    if flags != 0 {
        return Err(Errno::Enotsup);
    }
    chmod_syscall(path_ptr, mode)
}

// ============================================================================
// fchmod
// ============================================================================

/// fchmod(fd, mode) — 按 FD 改变权限
///
/// # Errors
/// 当 `fd` 为负数时返回 `EBADF`; 当 `mode` 超过 0o7777 时返回 `EINVAL`;
/// 其余错误以对应的 `Errno` 返回.
pub fn fchmod_syscall(fd: i32, mode: u32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if mode > 0o7777 {
        return Err(Errno::Einval);
    }
    let r = fw::vfs_fchmod(
        fd.cast_unsigned(),
        crate::functions::intcast::low_u16_from_u32(mode),
    );
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(crate::functions::intcast::usize_from_i32(r))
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
mod dp2_mode_tests {
    use super::fchmodat2_syscall;
    use crate::privileged::syscall::Errno;

    /// fchmodat2 的未知 flags 必须明确 ENOTSUP.
    #[test]
    fn fchmodat2_rejects_unknown_flags() {
        assert!(matches!(fchmodat2_syscall(0, 0, 0, 1), Err(Errno::Enotsup)));
    }
}

// ============================================================================
// mknod / mknodat
// ============================================================================

use crate::functions::fs::VfsFileType;

const MKNOD_S_IFMT: u32 = 0o170_000;
const MKNOD_S_IFREG: u32 = 0o100_000;
const MKNOD_S_IFIFO: u32 = 0o010_000;
const MKNOD_S_IFCHR: u32 = 0o020_000;
const MKNOD_S_IFBLK: u32 = 0o060_000;
const MKNOD_S_IFSOCK: u32 = 0o140_000;
const AT_FDCWD: i32 = -100;

/// 当前进程 umask（无进程上下文回落全局值）.
fn current_umask() -> u32 {
    crate::privileged::proc::with_current_fs_context(crate::privileged::proc::FsContext::umask)
        .unwrap_or_else(|| FALLBACK_UMASK.load(Ordering::Acquire))
}

fn mknod_common(path_ptr: u64, dirfd: i32, mode: u32, dev: u64) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    let kind = match mode & MKNOD_S_IFMT {
        0 | MKNOD_S_IFREG => VfsFileType::File,
        MKNOD_S_IFIFO => VfsFileType::Fifo,
        MKNOD_S_IFCHR => VfsFileType::Dev,
        MKNOD_S_IFBLK => VfsFileType::BlockDev,
        MKNOD_S_IFSOCK => VfsFileType::Socket,
        _ => return Err(Errno::Einval),
    };
    let perm = crate::functions::intcast::low_u16_from_u32((mode & 0o7777) & !current_umask());
    let rdev = if matches!(kind, VfsFileType::Dev | VfsFileType::BlockDev) {
        crate::functions::intcast::low_u32_from_u64(dev)
    } else {
        0
    };
    let pwm = current_pwm();
    let path = fw::copy_user_cstr(path_ptr)?;
    let path_len = path.iter().position(|&b| b == 0).unwrap_or(path.len());
    let path_str = core::str::from_utf8(&path[..path_len]).map_err(|_| Errno::Einval)?;

    if dirfd != AT_FDCWD && !path_str.starts_with('/') {
        let dir_path = fw::vfs_fd_dir_path(dirfd.cast_unsigned())
            .map_err(|e| Errno::from_ret(i64::from(e.as_i32())))?;
        let combined = if dir_path == "/" {
            alloc::format!("/{path_str}")
        } else {
            alloc::format!("{dir_path}/{path_str}")
        };
        fw::vfs_mknod_core_path(&combined, kind, perm, rdev, pwm)
            .map(|()| 0)
            .map_err(|e| Errno::from_ret(i64::from(e.as_i32())))
    } else {
        fw::vfs_mknod_core_result(path.as_ptr(), kind, perm, rdev, pwm)
            .map(|()| 0)
            .map_err(|e| Errno::from_ret(i64::from(e.as_i32())))
    }
}

/// mknod(path, mode, dev) — 创建普通文件、FIFO、字符/块设备或 socket 节点.
///
/// `mode` 的类型位选择节点类型并接收权限位（应用当前 umask）；`dev` 仅在
/// `S_IFCHR` / `S_IFBLK` 时写入设备号并可由 `stat.st_rdev` 读回.
///
/// # Errors
/// 路径指针无效返回 `EFAULT`; 类型位非法返回 `EINVAL`; 其余按 VFS 错误返回.
pub fn mknod_syscall(path_ptr: u64, mode: u32, dev: u64) -> Result<usize, Errno> {
    mknod_common(path_ptr, AT_FDCWD, mode, dev)
}

/// mknodat(dirfd, path, mode, dev) — 相对目录 fd 创建特殊文件节点.
///
/// 相对路径基于目录 fd 打开时的路径快照拼接（`AT_FDCWD` 或绝对路径走常规
/// 用户路径解析），节点类型与权限/设备号语义同 [`mknod_syscall`].
///
/// # Errors
/// `dirfd` 无效或非目录返回对应错误; 其余同 [`mknod_syscall`].
pub fn mknodat_syscall(dirfd: i32, path_ptr: u64, mode: u32, dev: u64) -> Result<usize, Errno> {
    mknod_common(path_ptr, dirfd, mode, dev)
}
