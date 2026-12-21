#![deny(unsafe_code)]
//! 扩展属性 (xattr) 系统调用处理器
//!
//! 提供 `setxattr/getxattr/listxattr/removexattr` 及 `l*`/`f*` 变体的实现。
//! 路径入口在 VFS 层完成符号链接解析：普通入口跟随末级符号链接，`l*` 只解析
//! 中间分量、保留末级符号链接本身；`f*` 走打开文件 inode 身份，不依赖路径
//! 快照，因此在 rename/unlink 之后仍作用于已打开对象。

use crate::functions::fs::api::copy_user_cstr;
use crate::functions::fs::handle::vfs_fd_with_inode;
use crate::functions::fs::vfs_manager::VFS_MANAGER;
use crate::functions::fs::vfs_types::{
    FileSystem, KernelError, KernelResult, SubjectId, VFS_MAX_PATH, VfsFileType, VfsStat,
};
use crate::functions::syscall::types::Errno;
use crate::privileged::userptr::{UserReadPtr, UserWritePtr};

const MAX_SYMLINK_DEPTH: u32 = 40;
/// `XATTR_CREATE`: 仅当属性不存在时创建.
const XATTR_CREATE: u32 = 1;
/// `XATTR_REPLACE`: 仅当属性已存在时替换.
const XATTR_REPLACE: u32 = 2;

fn validate_xattr_flags(flags: u32) -> Result<(), Errno> {
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0
        || flags & (XATTR_CREATE | XATTR_REPLACE) == (XATTR_CREATE | XATTR_REPLACE)
    {
        Err(Errno::Einval)
    } else {
        Ok(())
    }
}

fn normalize_absolute(path: &str) -> alloc::string::String {
    let mut parts: alloc::vec::Vec<&str> = alloc::vec::Vec::new();
    for comp in path.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    let mut out = alloc::string::String::new();
    for part in parts {
        out.push('/');
        out.push_str(part);
    }
    if out.is_empty() {
        out.push('/');
    }
    out
}

fn stat_abs(abs: &str, pwm: u64) -> KernelResult<VfsStat> {
    let (mount_idx, _fs_type, fs_opt) = VFS_MANAGER
        .resolve_mount_fs(abs)
        .ok_or(KernelError::FileNotFound)?;
    let rel = VFS_MANAGER.get_relative_path(abs, mount_idx);
    fs_opt
        .ok_or(KernelError::NotSupported)?
        .fs_stat(rel, SubjectId::new(pwm))
}

fn readlink_abs(abs: &str, _pwm: u64) -> KernelResult<alloc::string::String> {
    let (mount_idx, _fs_type, fs_opt) = VFS_MANAGER
        .resolve_mount_fs(abs)
        .ok_or(KernelError::FileNotFound)?;
    let rel = VFS_MANAGER.get_relative_path(abs, mount_idx);
    let fs = fs_opt.ok_or(KernelError::NotSupported)?;
    let mut buf = [0u8; VFS_MAX_PATH];
    let n = fs.fs_readlink(rel, &mut buf)?;
    if n > buf.len() {
        return Err(KernelError::Io);
    }
    core::str::from_utf8(&buf[..n])
        .map(alloc::string::String::from)
        .map_err(|_| KernelError::Io)
}

fn resolve_components(
    abs: &str,
    follow_final: bool,
    pwm: u64,
    depth: u32,
) -> KernelResult<alloc::string::String> {
    if depth > MAX_SYMLINK_DEPTH {
        return Err(KernelError::Loop);
    }
    let comps: alloc::vec::Vec<&str> = abs
        .split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect();
    let mut current = alloc::string::String::new();
    for (idx, comp) in comps.iter().enumerate() {
        current.push('/');
        current.push_str(comp);
        let is_last = idx + 1 == comps.len();
        if is_last && !follow_final {
            break;
        }
        let st = stat_abs(&current, pwm)?;
        if VfsFileType::from_u8(st.file_type) == Some(VfsFileType::Symlink) {
            let target = readlink_abs(&current, pwm)?;
            let joined = if target.starts_with('/') {
                target
            } else {
                let parent = current.rfind('/').map_or("", |pos| &current[..pos]);
                alloc::format!("{parent}/{target}")
            };
            let mut next = normalize_absolute(&joined);
            for rem in &comps[idx + 1..] {
                if next != "/" {
                    next.push('/');
                }
                next.push_str(rem);
            }
            return resolve_components(&next, follow_final, pwm, depth + 1);
        }
    }
    if current.is_empty() {
        current.push('/');
    }
    Ok(current)
}

fn resolve_target(
    raw_path: &str,
    follow_final: bool,
    pwm: u64,
) -> KernelResult<(&'static dyn FileSystem, alloc::string::String)> {
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let abs = VFS_MANAGER
        .resolve_user_path(raw_path, &mut pbuf)
        .ok_or(KernelError::InvalidArgument)
        .map(alloc::string::String::from)?;
    let abs = resolve_components(&abs, follow_final, pwm, 0)?;
    let (mount_idx, _fs_type, fs_opt) = VFS_MANAGER
        .resolve_mount_fs(&abs)
        .ok_or(KernelError::FileNotFound)?;
    let rel = alloc::string::String::from(VFS_MANAGER.get_relative_path(&abs, mount_idx));
    let fs = fs_opt.ok_or(KernelError::NotSupported)?;
    Ok((fs, rel))
}

fn cstr_string(ptr: u64) -> Result<alloc::string::String, Errno> {
    let bytes = copy_user_cstr(ptr)?;
    // `copy_user_cstr` 返回含终止 NUL 的内核缓冲; 路径/属性名必须去掉尾 NUL,
    // 否则解析末级分量或构造 xattr key 时会带上 NUL 导致误判 ENOENT.
    let text = bytes.strip_suffix(&[0]).unwrap_or(&bytes);
    alloc::string::String::from_utf8(text.to_vec()).map_err(|_| Errno::Einval)
}

fn read_value_buffer(value_ptr: u64, value_len: usize) -> Result<Option<UserReadPtr>, Errno> {
    if value_len == 0 {
        return Ok(None);
    }
    if value_ptr == 0 {
        return Err(Errno::Efault);
    }
    UserReadPtr::checked_new(value_ptr as *const u8, value_len)
        .map(Some)
        .ok_or(Errno::Efault)
}

fn setxattr_impl(
    path_ptr: u64,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    flags: u32,
    pwm: u64,
    follow_final: bool,
) -> Result<usize, Errno> {
    if path_ptr == 0 || name_ptr == 0 {
        return Err(Errno::Efault);
    }
    validate_xattr_flags(flags)?;
    let path = cstr_string(path_ptr)?;
    let name = cstr_string(name_ptr)?;
    let value_buf = read_value_buffer(value_ptr, value_len)?;
    let value = value_buf.as_ref().map_or(&[][..], UserReadPtr::as_slice);
    let (fs, rel) = resolve_target(&path, follow_final, pwm).map_err(KernelError::as_errno)?;
    fs.fs_setxattr(&rel, &name, value, flags, SubjectId::new(pwm))
        .map_err(KernelError::as_errno)?;
    Ok(0)
}

fn getxattr_impl(
    path_ptr: u64,
    name_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
    follow_final: bool,
) -> Result<usize, Errno> {
    if path_ptr == 0 || name_ptr == 0 {
        return Err(Errno::Efault);
    }
    let path = cstr_string(path_ptr)?;
    let name = cstr_string(name_ptr)?;
    let mut buf_buf = if buf_len > 0 {
        if buf_ptr == 0 {
            return Err(Errno::Efault);
        }
        Some(UserWritePtr::checked_new(buf_ptr as *mut u8, buf_len).ok_or(Errno::Efault)?)
    } else {
        None
    };
    let (fs, rel) = resolve_target(&path, follow_final, pwm).map_err(KernelError::as_errno)?;
    let n = {
        let slice: &mut [u8] = buf_buf.as_mut().map_or(&mut [][..], |b| b.as_mut_slice());
        fs.fs_getxattr(&rel, &name, slice, SubjectId::new(pwm))
            .map_err(KernelError::as_errno)?
    };
    if buf_len == 0 {
        return Ok(n);
    }
    if n > buf_len {
        return Err(Errno::Erange);
    }
    let committed = buf_buf.is_some_and(|b| b.commit(n));
    if !committed {
        return Err(Errno::Efault);
    }
    Ok(n)
}

fn listxattr_impl(
    path_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
    follow_final: bool,
) -> Result<usize, Errno> {
    if path_ptr == 0 {
        return Err(Errno::Efault);
    }
    let path = cstr_string(path_ptr)?;
    let mut buf_buf = if buf_len > 0 {
        if buf_ptr == 0 {
            return Err(Errno::Efault);
        }
        Some(UserWritePtr::checked_new(buf_ptr as *mut u8, buf_len).ok_or(Errno::Efault)?)
    } else {
        None
    };
    let (fs, rel) = resolve_target(&path, follow_final, pwm).map_err(KernelError::as_errno)?;
    let n = {
        let slice: &mut [u8] = buf_buf.as_mut().map_or(&mut [][..], |b| b.as_mut_slice());
        fs.fs_listxattr(&rel, slice, SubjectId::new(pwm))
            .map_err(KernelError::as_errno)?
    };
    if buf_len == 0 {
        return Ok(n);
    }
    if n > buf_len {
        return Err(Errno::Erange);
    }
    let committed = buf_buf.is_some_and(|b| b.commit(n));
    if !committed {
        return Err(Errno::Efault);
    }
    Ok(n)
}

fn removexattr_impl(
    path_ptr: u64,
    name_ptr: u64,
    pwm: u64,
    follow_final: bool,
) -> Result<usize, Errno> {
    if path_ptr == 0 || name_ptr == 0 {
        return Err(Errno::Efault);
    }
    let path = cstr_string(path_ptr)?;
    let name = cstr_string(name_ptr)?;
    let (fs, rel) = resolve_target(&path, follow_final, pwm).map_err(KernelError::as_errno)?;
    fs.fs_removexattr(&rel, &name, SubjectId::new(pwm))
        .map_err(KernelError::as_errno)?;
    Ok(0)
}

fn fd_as_u32(fd: i32) -> Result<u32, Errno> {
    if fd < 0 {
        Err(Errno::Ebadf)
    } else {
        Ok(fd.cast_unsigned())
    }
}

/// 设置扩展属性
///
/// # Errors
/// 路径/名称/值指针非法返回 `EFAULT`; 其余错误 (如属性名过长、无权限等) 以对应的 `Errno` 返回.
pub fn setxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    flags: u32,
    pwm: u64,
) -> Result<usize, Errno> {
    setxattr_impl(path_ptr, name_ptr, value_ptr, value_len, flags, pwm, true)
}

/// 获取扩展属性
///
/// `buf_len == 0` 时只查询所需长度 (允许 `buf_ptr == 0`); 缓冲不足返回 `ERANGE`.
///
/// # Errors
/// 路径/名称指针非法或非空缓冲指针无效返回 `EFAULT`; 属性不存在返回 `ENODATA`; 其余以对应 `Errno` 返回.
pub fn getxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    getxattr_impl(path_ptr, name_ptr, buf_ptr, buf_len, pwm, true)
}

/// 列出扩展属性
///
/// `buf_len == 0` 时只查询所需长度 (允许 `buf_ptr == 0`); 缓冲不足返回 `ERANGE`.
///
/// # Errors
/// 路径指针非法或非空缓冲指针无效返回 `EFAULT`; 其余错误以对应的 `Errno` 返回.
pub fn listxattr_syscall(
    path_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    listxattr_impl(path_ptr, buf_ptr, buf_len, pwm, true)
}

/// 删除扩展属性
///
/// # Errors
/// 路径/名称指针非法返回 `EFAULT`; 属性不存在返回 `ENODATA`; 其余以对应的 `Errno` 返回.
pub fn removexattr_syscall(path_ptr: u64, name_ptr: u64, pwm: u64) -> Result<usize, Errno> {
    removexattr_impl(path_ptr, name_ptr, pwm, true)
}

// ============================================================================
// l* / f* 变体
// ============================================================================

/// `lsetxattr` — 不跟随末级符号链接, 直接操作链接本身.
///
/// # Errors
/// 同 [`setxattr_syscall`].
pub fn lsetxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    flags: u32,
    pwm: u64,
) -> Result<usize, Errno> {
    setxattr_impl(path_ptr, name_ptr, value_ptr, value_len, flags, pwm, false)
}

/// `lgetxattr` — 不跟随末级符号链接, 读取链接本身的扩展属性.
///
/// # Errors
/// 同 [`getxattr_syscall`].
pub fn lgetxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    getxattr_impl(path_ptr, name_ptr, buf_ptr, buf_len, pwm, false)
}

/// `llistxattr` — 不跟随末级符号链接, 列出链接本身的扩展属性.
///
/// # Errors
/// 同 [`listxattr_syscall`].
pub fn llistxattr_syscall(
    path_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    listxattr_impl(path_ptr, buf_ptr, buf_len, pwm, false)
}

/// `lremovexattr` — 不跟随末级符号链接, 删除链接本身的扩展属性.
///
/// # Errors
/// 同 [`removexattr_syscall`].
pub fn lremovexattr_syscall(path_ptr: u64, name_ptr: u64, pwm: u64) -> Result<usize, Errno> {
    removexattr_impl(path_ptr, name_ptr, pwm, false)
}

/// `fsetxattr(fd, name, value, size, flags)` — 按打开文件 inode 身份设置扩展属性.
///
/// # Errors
/// fd 无效或句柄无 inode 返回 `EBADF`; 名称/值非法返回 `EFAULT`; 其余同 [`setxattr_syscall`].
pub fn fsetxattr_syscall(
    fd: i32,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    flags: u32,
    pwm: u64,
) -> Result<usize, Errno> {
    validate_xattr_flags(flags)?;
    let fd = fd_as_u32(fd)?;
    if name_ptr == 0 {
        return Err(Errno::Efault);
    }
    let name = cstr_string(name_ptr)?;
    let value_buf = read_value_buffer(value_ptr, value_len)?;
    let value = value_buf.as_ref().map_or(&[][..], UserReadPtr::as_slice);
    vfs_fd_with_inode(fd, |inode| inode.setxattr(&name, value, flags, pwm))
        .map_err(KernelError::as_errno)?;
    Ok(0)
}

/// `fgetxattr(fd, name, value, size)` — 按打开文件 inode 身份获取扩展属性.
///
/// # Errors
/// fd 无效或句柄无 inode 返回 `EBADF`; 属性不存在返回 `ENODATA`; 缓冲不足返回 `ERANGE`.
pub fn fgetxattr_syscall(
    fd: i32,
    name_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    let fd = fd_as_u32(fd)?;
    if name_ptr == 0 {
        return Err(Errno::Efault);
    }
    let name = cstr_string(name_ptr)?;
    let mut buf_buf = if buf_len > 0 {
        if buf_ptr == 0 {
            return Err(Errno::Efault);
        }
        Some(UserWritePtr::checked_new(buf_ptr as *mut u8, buf_len).ok_or(Errno::Efault)?)
    } else {
        None
    };
    let n = vfs_fd_with_inode(fd, |inode| {
        let slice: &mut [u8] = buf_buf.as_mut().map_or(&mut [][..], |b| b.as_mut_slice());
        inode.getxattr(&name, slice, pwm)
    })
    .map_err(KernelError::as_errno)?;
    if buf_len == 0 {
        return Ok(n);
    }
    if n > buf_len {
        return Err(Errno::Erange);
    }
    let committed = buf_buf.is_some_and(|b| b.commit(n));
    if !committed {
        return Err(Errno::Efault);
    }
    Ok(n)
}

/// `flistxattr(fd, list, size)` — 按打开文件 inode 身份列出扩展属性.
///
/// # Errors
/// fd 无效或句柄无 inode 返回 `EBADF`; 缓冲不足返回 `ERANGE`.
pub fn flistxattr_syscall(fd: i32, buf_ptr: u64, buf_len: usize, pwm: u64) -> Result<usize, Errno> {
    let fd = fd_as_u32(fd)?;
    let mut buf_buf = if buf_len > 0 {
        if buf_ptr == 0 {
            return Err(Errno::Efault);
        }
        Some(UserWritePtr::checked_new(buf_ptr as *mut u8, buf_len).ok_or(Errno::Efault)?)
    } else {
        None
    };
    let n = vfs_fd_with_inode(fd, |inode| {
        let slice: &mut [u8] = buf_buf.as_mut().map_or(&mut [][..], |b| b.as_mut_slice());
        inode.listxattr(slice, pwm)
    })
    .map_err(KernelError::as_errno)?;
    if buf_len == 0 {
        return Ok(n);
    }
    if n > buf_len {
        return Err(Errno::Erange);
    }
    let committed = buf_buf.is_some_and(|b| b.commit(n));
    if !committed {
        return Err(Errno::Efault);
    }
    Ok(n)
}

/// `fremovexattr(fd, name)` — 按打开文件 inode 身份删除扩展属性.
///
/// # Errors
/// fd 无效或句柄无 inode 返回 `EBADF`; 属性不存在返回 `ENODATA`.
pub fn fremovexattr_syscall(fd: i32, name_ptr: u64, pwm: u64) -> Result<usize, Errno> {
    let fd = fd_as_u32(fd)?;
    if name_ptr == 0 {
        return Err(Errno::Efault);
    }
    let name = cstr_string(name_ptr)?;
    vfs_fd_with_inode(fd, |inode| inode.removexattr(&name, pwm)).map_err(KernelError::as_errno)?;
    Ok(0)
}
