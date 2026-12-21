#![deny(unsafe_code)]
//! 扩展属性 (xattr) 系统调用处理器
//!
//! 提供 setxattr/getxattr/listxattr/removexattr 系统调用的实现。
//! 调用 privileged 层的 vfs_*_internal 函数处理指针转换。

use crate::functions::syscall::types::Errno;

/// 设置扩展属性
///
/// # Errors
/// 当 `path_ptr` 或 `name_ptr` 为空时返回 `EFAULT`; 其余错误 (如属性名过长、无权限等) 以对应的 `Errno` 返回.
pub fn setxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    if path_ptr == 0 || name_ptr == 0 {
        return Err(Errno::Efault);
    }

    let path = crate::functions::fs::api::copy_user_cstr(path_ptr)?;
    let name = crate::functions::fs::api::copy_user_cstr(name_ptr)?;
    let r = crate::functions::fs::api::vfs_setxattr_internal(
        path.as_ptr(),
        name.as_ptr(),
        value_ptr as *const u8,
        crate::functions::intcast::low_u32_from_usize(value_len),
        pwm,
    );

    if r >= 0 {
        Ok(crate::functions::intcast::usize_from_i32(r))
    } else {
        Err(Errno::from_ret(i64::from(r)))
    }
}

/// 获取扩展属性
///
/// # Errors
/// 当 `path_ptr`/`name_ptr`/`buf_ptr` 为空时返回 `EFAULT`; 其余错误 (如属性不存在等) 以对应的 `Errno` 返回.
pub fn getxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    if path_ptr == 0 || name_ptr == 0 || buf_ptr == 0 {
        return Err(Errno::Efault);
    }

    let path = crate::functions::fs::api::copy_user_cstr(path_ptr)?;
    let name = crate::functions::fs::api::copy_user_cstr(name_ptr)?;
    let r = crate::functions::fs::api::vfs_getxattr_internal(
        path.as_ptr(),
        name.as_ptr(),
        buf_ptr as *mut u8,
        crate::functions::intcast::low_u32_from_usize(buf_len),
        pwm,
    );

    if r >= 0 {
        Ok(crate::functions::intcast::usize_from_i32(r))
    } else {
        Err(Errno::from_ret(i64::from(r)))
    }
}

/// 列出扩展属性
///
/// # Errors
/// 当 `path_ptr` 或 `buf_ptr` 为空时返回 `EFAULT`; 其余错误以对应的 `Errno` 返回.
pub fn listxattr_syscall(
    path_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    if path_ptr == 0 || buf_ptr == 0 {
        return Err(Errno::Efault);
    }

    let path = crate::functions::fs::api::copy_user_cstr(path_ptr)?;
    let r = crate::functions::fs::api::vfs_listxattr_internal(
        path.as_ptr(),
        buf_ptr as *mut u8,
        crate::functions::intcast::low_u32_from_usize(buf_len),
        pwm,
    );

    if r >= 0 {
        Ok(crate::functions::intcast::usize_from_i32(r))
    } else {
        Err(Errno::from_ret(i64::from(r)))
    }
}

/// 删除扩展属性
///
/// # Errors
/// 当 `path_ptr` 或 `name_ptr` 为空时返回 `EFAULT`; 其余错误 (如属性不存在等) 以对应的 `Errno` 返回.
pub fn removexattr_syscall(path_ptr: u64, name_ptr: u64, pwm: u64) -> Result<usize, Errno> {
    if path_ptr == 0 || name_ptr == 0 {
        return Err(Errno::Efault);
    }

    let path = crate::functions::fs::api::copy_user_cstr(path_ptr)?;
    let name = crate::functions::fs::api::copy_user_cstr(name_ptr)?;
    let r = crate::functions::fs::api::vfs_removexattr_internal(path.as_ptr(), name.as_ptr(), pwm);

    if r >= 0 {
        Ok(crate::functions::intcast::usize_from_i32(r))
    } else {
        Err(Errno::from_ret(i64::from(r)))
    }
}

// ============================================================================
// l* / f* 变体
// ============================================================================

/// `lsetxattr` — 路径语义与 `setxattr` 相同.
///
/// # SIMPLIFIED
/// VFS `resolve_user_path` 当前不解析末级符号链接，因此 `l*` 与路径入口
/// 行为一致；影响面为依赖「修改符号链接本身 xattr」的程序；扩展条件 =
/// 路径解析层引入 `nofollow` 标志后透传给后端.
///
/// # Errors
/// 同 [`setxattr_syscall`].
pub fn lsetxattr_syscall(
    path_ptr: u64,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    setxattr_syscall(path_ptr, name_ptr, value_ptr, value_len, pwm)
}

/// `lgetxattr` — 同 [`lsetxattr_syscall`] 的路径解析简化.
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
    getxattr_syscall(path_ptr, name_ptr, buf_ptr, buf_len, pwm)
}

/// `llistxattr` — 同 [`lsetxattr_syscall`] 的路径解析简化.
///
/// # Errors
/// 同 [`listxattr_syscall`].
pub fn llistxattr_syscall(
    path_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    listxattr_syscall(path_ptr, buf_ptr, buf_len, pwm)
}

/// `lremovexattr` — 同 [`lsetxattr_syscall`] 的路径解析简化.
///
/// # Errors
/// 同 [`removexattr_syscall`].
pub fn lremovexattr_syscall(path_ptr: u64, name_ptr: u64, pwm: u64) -> Result<usize, Errno> {
    removexattr_syscall(path_ptr, name_ptr, pwm)
}

fn fd_path_for_xattr(fd: i32) -> Result<alloc::vec::Vec<u8>, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let path =
        crate::functions::fs::api::vfs_fd_open_path(fd.cast_unsigned()).ok_or(Errno::Ebadf)?;
    let mut c = path.into_bytes();
    c.push(0);
    Ok(c)
}

/// `fsetxattr(fd, name, value, size, flags)` — 按 fd 设置扩展属性.
///
/// 通过 fd 打开时记录的路径快照委派到路径后端；对已 unlink 仍打开的文件
/// 不保证生效（当前 EGFS 以路径为键）。
///
/// # Errors
/// fd 无效/无路径快照返回 `EBADF`; 其余同 [`setxattr_syscall`].
pub fn fsetxattr_syscall(
    fd: i32,
    name_ptr: u64,
    value_ptr: u64,
    value_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    let path = fd_path_for_xattr(fd)?;
    setxattr_syscall(path.as_ptr() as u64, name_ptr, value_ptr, value_len, pwm)
}

/// `fgetxattr(fd, name, value, size)` — 按 fd 获取扩展属性.
///
/// # Errors
/// fd 无效/无路径快照返回 `EBADF`; 其余同 [`getxattr_syscall`].
pub fn fgetxattr_syscall(
    fd: i32,
    name_ptr: u64,
    buf_ptr: u64,
    buf_len: usize,
    pwm: u64,
) -> Result<usize, Errno> {
    let path = fd_path_for_xattr(fd)?;
    getxattr_syscall(path.as_ptr() as u64, name_ptr, buf_ptr, buf_len, pwm)
}

/// `flistxattr(fd, list, size)` — 按 fd 列出扩展属性.
///
/// # Errors
/// fd 无效/无路径快照返回 `EBADF`; 其余同 [`listxattr_syscall`].
pub fn flistxattr_syscall(fd: i32, buf_ptr: u64, buf_len: usize, pwm: u64) -> Result<usize, Errno> {
    let path = fd_path_for_xattr(fd)?;
    listxattr_syscall(path.as_ptr() as u64, buf_ptr, buf_len, pwm)
}

/// `fremovexattr(fd, name)` — 按 fd 删除扩展属性.
///
/// # Errors
/// fd 无效/无路径快照返回 `EBADF`; 其余同 [`removexattr_syscall`].
pub fn fremovexattr_syscall(fd: i32, name_ptr: u64, pwm: u64) -> Result<usize, Errno> {
    let path = fd_path_for_xattr(fd)?;
    removexattr_syscall(path.as_ptr() as u64, name_ptr, pwm)
}
