#![deny(unsafe_code)]
//! 路径/工作目录系统调用 — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe,纯类型安全
//! - 委托 `privileged/fs/vfs::api` 完成
//!
//! ## POSIX 语义
//!
//! - [`chdir_syscall`] 切换当前工作目录
//! - [`getcwd_syscall`] 取当前工作目录到用户缓冲
//! - [`chroot_syscall`] 切换进程视图根 (需 `CAP_SYS_ADMIN`)
//! - [`pivot_root_syscall`] 替换视图根并校验 `new_root`/`put_old` 关系
//!
//! ## 根语义 (T1 G7)
//!
//! `chroot` / `pivot_root` 通过 `VfsManager` 的根前缀实现: 所有用户路径在
//! `resolve_user_path` 中先做视图归一化 (`..` 钳制在视图根内), 再拼接根前缀
//! 得到真实路径. 默认根 "/" 时行为与改造前等价.

use crate::functions::fs::api as fw;
use crate::functions::fs::vfs_manager::VFS_MANAGER;
use crate::functions::fs::vfs_types::{VFS_MAX_PATH, VfsFileType};
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

// ============================================================================
// chdir
// ============================================================================

use super::authorize;
use super::vfs_types::SubjectId;
/// chdir(path) — 切换工作目录
///
/// # 参数
/// - `path_ptr`: 用户空间 NUL 终止 C 字符串地址
///
/// # Errors
/// 当 `path_ptr` 为空或不在用户可访问范围内时返回 `EFAULT`.
pub fn chdir_syscall(path_ptr: u64) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(path_ptr) {
        return Err(Errno::Efault);
    }
    // 用户路径在边界复制为内核 C 串; VFS 不再扫描用户 VA.
    let path = fw::copy_user_cstr(path_ptr)?;
    fw::vfs_set_cwd(path.as_ptr());
    Ok(0)
}

/// fchdir(fd) — 切换工作目录到目录 fd 打开时的路径.
///
/// # Errors
/// `fd < 0` 返回 `EBADF`; fd 非目录返回 `ENOTDIR`; 没有路径快照
/// （句柄重开/匿名对象）返回 `ENOTSUP`.
pub fn fchdir_syscall(fd: i32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let pwm = crate::functions::fs::subject::current_raw();
    match fw::vfs_fchdir_safe(fd.cast_unsigned(), pwm) {
        Ok(()) => Ok(0),
        Err(e) => Err(Errno::from_ret(i64::from(e.as_i32()))),
    }
}

// ============================================================================
// getcwd
// ============================================================================

/// getcwd(buf, size) — 取当前工作目录到用户缓冲
///
/// # 参数
/// - `buf_ptr`:  用户空间缓冲地址
/// - `size`:     缓冲长度
///
/// # Errors
/// 当 `buf_ptr` 为空或 `size` 为 0 时返回 `EINVAL`; 当缓冲区越界时返回 `EFAULT`;
/// 其余错误以对应的 `Errno` 返回.
pub fn getcwd_syscall(buf_ptr: u64, size: u64) -> Result<usize, Errno> {
    if buf_ptr == 0 || size == 0 {
        return Err(Errno::Einval);
    }
    if !api::validate_user_buf(buf_ptr, size) {
        return Err(Errno::Efault);
    }
    // SAFETY: buf_ptr 由 check_user_buf 验证为可写
    let buf = buf_ptr as *mut u8;
    let n = fw::vfs_get_cwd(buf, crate::functions::intcast::low_u32_from_u64(size));
    if n < 0 {
        Err(Errno::from_ret(i64::from(n)))
    } else {
        Ok(crate::functions::intcast::usize_from_i32(n))
    }
}

// ============================================================================
// chroot / pivot_root (T1 G7)
// ============================================================================

/// 取当前凭证 + 校验 `CAP_SYS_ADMIN` (SYSTEM 域 bit0).
///
/// 与 `mount`/`umount2`/`open_by_handle_at` 先例一致 (functions/fs/mount.rs:52).
fn require_sys_admin() -> Result<u64, Errno> {
    let pwm = crate::functions::fs::subject::current_raw();
    if authorize::require_system_admin(SubjectId::new(pwm)).is_err() {
        return Err(Errno::Eacces);
    }
    Ok(pwm)
}

/// 复制用户路径并转成内核 `String`.
fn checked_user_path(ptr: u64) -> Result<alloc::string::String, Errno> {
    let buf = fw::copy_user_cstr(ptr)?;
    // `copy_user_cstr` 末尾固定追加 NUL, 去掉后再校验非空.
    let Ok(path) = core::str::from_utf8(&buf[..buf.len() - 1]) else {
        return Err(Errno::Enoent);
    };
    if path.is_empty() {
        return Err(Errno::Enoent);
    }
    Ok(alloc::string::String::from(path))
}

/// 校验路径存在且为目录 (`chroot/pivot_root` 的共同前置).
fn require_directory(path: &str, pwm: u64) -> Result<(), Errno> {
    let Some(st) = fw::with_cstr(path, |ptr| fw::vfs_stat_safe(ptr, pwm)) else {
        return Err(Errno::Enoent);
    };
    if VfsFileType::from_u8(st.file_type) != Some(VfsFileType::Dir) {
        return Err(Errno::Enotdir);
    }
    Ok(())
}

/// chroot(path) — 切换进程视图根.
///
/// K-03: 根前缀存于进程 FS 上下文 (`CLONE_FS` 线程共享), 只影响本进程.
///
// SIMPLIFIED: 仅切根 + 重置 cwd, 不做挂载表/已打开 fd 的根可达性校验 (Linux
// 亦不强制); 影响面: 已打开 fd 仍可访问旧根之外的对象; 何时需扩展: 需要
// Linux `pivot_root` 的 "旧根不可达" 强语义时补充 fd 遍历校验.
///
/// # Errors
/// 指针为空/越界返回 `EFAULT`; 缺少 `CAP_SYS_ADMIN` 返回 `EACCES`;
/// 路径不存在返回 `ENOENT`; 非目录返回 `ENOTDIR`; 路径超长返回 `ENAMETOOLONG`.
pub fn chroot_syscall(path_ptr: u64) -> Result<usize, Errno> {
    let path = checked_user_path(path_ptr)?;
    let pwm = require_sys_admin()?;
    require_directory(&path, pwm)?;

    let mut buf = [0u8; VFS_MAX_PATH];
    let Some(real_root) = VFS_MANAGER.resolve_user_path(&path, &mut buf) else {
        return Err(Errno::Enametoolong);
    };
    VFS_MANAGER.set_current_root(real_root);
    Ok(0)
}

/// `pivot_root` 关系校验 (纯逻辑, 便于直接验证).
///
/// 校验项 (对齐 Linux `pivot_root(2)`):
/// - `new_root` 等于当前根 → `EBUSY` (不可 pivot 到自身)
/// - `put_old` 与 `new_root` 相同或不在 `new_root` 之下 → `EINVAL`
///
/// 入参均为**真实路径** (已归一化).
///
/// P-71: functions 独立成 crate 后, 跨层测试载体 (`kernel_tests`) 不再共享
/// `pub(crate)` 可见域, 故本函数提升为 `pub`.
///
/// # Errors
/// `new_root` 等于当前根返回 `EBUSY`; `put_old` 与 `new_root` 相同或不在其下
/// 返回 `EINVAL`.
pub fn pivot_root_plan(
    new_root_real: &str,
    put_old_real: &str,
    current_root: &str,
) -> Result<(), Errno> {
    if new_root_real == current_root {
        return Err(Errno::Ebusy);
    }
    if !is_strictly_under(put_old_real, new_root_real) {
        return Err(Errno::Einval);
    }
    Ok(())
}

/// `child` 是否严格位于 `parent` 之下 (路径边界感知, 不含相等情形)
fn is_strictly_under(child: &str, parent: &str) -> bool {
    if parent == "/" {
        return child.len() > 1 && child.starts_with('/');
    }
    child.len() > parent.len()
        && child.starts_with(parent)
        && child.as_bytes().get(parent.len()) == Some(&b'/')
}

/// `pivot_root(new_root`, `put_old`) — 把当前根挂载搬到 `put_old` 并切换视图根.
///
/// K-03: 根前缀存于进程 FS 上下文 (`CLONE_FS` 线程共享); 旧根挂载搬移与挂载表
/// 更新是全局的 (无 mount namespace), 见下方简化说明.
///
// SIMPLIFIED: 挂载表全局共享 (无 per-process mount namespace), 旧根搬移到
// `put_old` 与根前缀切换对所有进程可见; 影响面: 无命名空间隔离, 多进程并发
// 使用 pivot_root 时以最后一次全局切换为准; 何时需扩展: 引入 mount namespace.
///
/// # Errors
/// 指针为空/越界返回 `EFAULT`; 缺少 `CAP_SYS_ADMIN` 返回 `EACCES`;
/// 路径不存在返回 `ENOENT`; 非目录返回 `ENOTDIR`; 关系非法、`new_root` 不是
/// 挂载点或当前根不是挂载点返回 `EINVAL`; `new_root` 即当前根返回 `EBUSY`.
pub fn pivot_root_syscall(new_root_ptr: u64, put_old_ptr: u64) -> Result<usize, Errno> {
    let new_view = checked_user_path(new_root_ptr)?;
    let old_view = checked_user_path(put_old_ptr)?;
    let pwm = require_sys_admin()?;
    require_directory(&new_view, pwm)?;
    require_directory(&old_view, pwm)?;

    let mut new_buf = [0u8; VFS_MAX_PATH];
    let mut old_buf = [0u8; VFS_MAX_PATH];
    let (Some(new_real), Some(old_real)) = (
        VFS_MANAGER.resolve_user_path(&new_view, &mut new_buf),
        VFS_MANAGER.resolve_user_path(&old_view, &mut old_buf),
    ) else {
        return Err(Errno::Enametoolong);
    };

    let current_root = VFS_MANAGER.current_root_string();
    pivot_root_plan(new_real, old_real, &current_root)?;
    if !VFS_MANAGER.is_mount_point(new_real) {
        return Err(Errno::Einval);
    }
    // 先把旧根挂载搬到 put_old 再切前缀: 搬移失败即整体失败, 不留下"根已切但
    // 旧根丢失/仍占用 /" 的半完成态; 旧根在 put_old 下可持续到调用方卸载.
    VFS_MANAGER
        .move_mount(&current_root, old_real)
        .map_err(|_| Errno::Einval)?;
    VFS_MANAGER.set_current_root(new_real);
    Ok(0)
}
