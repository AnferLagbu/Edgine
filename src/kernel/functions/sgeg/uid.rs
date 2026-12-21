#![deny(unsafe_code)]
//! UID/GID 系统调用 — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe,纯类型安全
//! - 委托 privileged/sgeg/session 实际完成
//!
//! ## POSIX 语义
//!
//! - getuid/getgid/geteuid/getegid: 取当前真实/有效 ID
//! - setuid/setgid/seteuid/setegid: 设置 ID,失败 -EPERM
//! - setreuid/setregid: 同时设置真实与有效 ID
//!
//! ## Framekernel 简化
//!
//! root 拥有特权,可任意设置;非 root 仅可设置为自己/euid,否则 EPERM。

use crate::privileged::sgeg::session as fw;
use crate::privileged::syscall::Errno;

// ============================================================================
// 读类
// ============================================================================

/// `getuid()` — 取真实 UID
#[must_use]
pub fn getuid_syscall() -> usize {
    fw::get_current_uid() as usize
}

/// `getgid()` — 取真实 GID
#[must_use]
pub fn getgid_syscall() -> usize {
    fw::get_current_gid() as usize
}

/// `geteuid()` — 取有效 UID
#[must_use]
pub fn geteuid_syscall() -> usize {
    fw::get_euid() as usize
}

/// `getegid()` — 取有效 GID
#[must_use]
pub fn getegid_syscall() -> usize {
    fw::get_egid() as usize
}

// ============================================================================
// 写类
// ============================================================================

/// setuid(uid) — 设置 UID
///
/// # Errors
/// 当 `uid` 不是当前真实/有效/保存的 UID 且 `try_setuid` 失败时, 返回 `Errno::Eperm`.
pub fn setuid_syscall(uid: u32) -> Result<usize, Errno> {
    if uid == fw::get_current_uid() || uid == fw::get_euid() || uid == fw::get_saved_euid() {
        return Ok(0);
    }
    if fw::try_setuid(uid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

/// setgid(gid) — 设置 GID
///
/// # Errors
/// 当 `gid` 不是当前真实/有效/保存的 GID 且 `try_setgid` 失败时, 返回 `Errno::Eperm`.
pub fn setgid_syscall(gid: u32) -> Result<usize, Errno> {
    if gid == fw::get_current_gid() || gid == fw::get_egid() || gid == fw::get_saved_egid() {
        return Ok(0);
    }
    if fw::try_setgid(gid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

/// seteuid(euid) — 设置有效 UID
///
/// # Errors
/// 当 `euid` 不是当前真实/有效/保存的 UID 且 `try_seteuid` 失败时, 返回 `Errno::Eperm`.
pub fn seteuid_syscall(euid: u32) -> Result<usize, Errno> {
    if euid == fw::get_current_uid() || euid == fw::get_euid() || euid == fw::get_saved_euid() {
        return Ok(0);
    }
    if fw::try_seteuid(euid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

/// setegid(egid) — 设置有效 GID
///
/// # Errors
/// 当 `egid` 不是当前真实/有效/保存的 GID 且 `try_setegid` 失败时, 返回 `Errno::Eperm`.
pub fn setegid_syscall(egid: u32) -> Result<usize, Errno> {
    if egid == fw::get_current_gid() || egid == fw::get_egid() || egid == fw::get_saved_egid() {
        return Ok(0);
    }
    if fw::try_setegid(egid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

/// setreuid(ruid, euid) — 同时设置真实与有效 UID
///
/// POSIX 允许 ruid/euid 之一为 (uid_t)-1 表示不变。
///
/// # Errors
/// 当 `try_setreuid` 失败 (无特权) 时返回 `Errno::Eperm`.
pub fn setreuid_syscall(ruid: u32, euid: u32) -> Result<usize, Errno> {
    if fw::try_setreuid(ruid, euid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

/// setregid(rgid, egid) — 同时设置真实与有效 GID
///
/// # Errors
/// 当 `try_setregid` 失败 (无特权) 时返回 `Errno::Eperm`.
pub fn setregid_syscall(rgid: u32, egid: u32) -> Result<usize, Errno> {
    if fw::try_setregid(rgid, egid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

// ============================================================================
// 三值 real/effective/saved 读写 (getresuid/setresuid/getresgid/setresgid)
// ============================================================================

/// `getresuid(ruid, euid, suid)` — 读取当前进程三个 UID 槽位
///
/// # Errors
/// 任一输出指针不可写返回 `Errno::Efault`.
pub fn getresuid_syscall(ruid_ptr: u64, euid_ptr: u64, suid_ptr: u64) -> Result<usize, Errno> {
    if ruid_ptr == 0 || euid_ptr == 0 || suid_ptr == 0 {
        return Err(Errno::Efault);
    }
    let r = fw::get_current_uid();
    let e = fw::get_euid();
    let s = fw::get_saved_euid();
    if !crate::privileged::syscall::api::write_struct_to_user(ruid_ptr, &r)
        || !crate::privileged::syscall::api::write_struct_to_user(euid_ptr, &e)
        || !crate::privileged::syscall::api::write_struct_to_user(suid_ptr, &s)
    {
        return Err(Errno::Efault);
    }
    Ok(0)
}

/// `setresuid(ruid, euid, suid)` — 原子设置三个 UID 槽位
///
/// # Errors
/// 权限不足返回 `Errno::Eperm`.
pub fn setresuid_syscall(ruid: u32, euid: u32, suid: u32) -> Result<usize, Errno> {
    if fw::try_setresuid(ruid, euid, suid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

/// `getresgid(rgid, egid, sgid)` — 读取当前进程三个 GID 槽位
///
/// # Errors
/// 任一输出指针不可写返回 `Errno::Efault`.
pub fn getresgid_syscall(rgid_ptr: u64, egid_ptr: u64, sgid_ptr: u64) -> Result<usize, Errno> {
    if rgid_ptr == 0 || egid_ptr == 0 || sgid_ptr == 0 {
        return Err(Errno::Efault);
    }
    let r = fw::get_current_gid();
    let e = fw::get_egid();
    let s = fw::get_saved_egid();
    if !crate::privileged::syscall::api::write_struct_to_user(rgid_ptr, &r)
        || !crate::privileged::syscall::api::write_struct_to_user(egid_ptr, &e)
        || !crate::privileged::syscall::api::write_struct_to_user(sgid_ptr, &s)
    {
        return Err(Errno::Efault);
    }
    Ok(0)
}

/// `setresgid(rgid, egid, sgid)` — 原子设置三个 GID 槽位
///
/// # Errors
/// 权限不足返回 `Errno::Eperm`.
pub fn setresgid_syscall(rgid: u32, egid: u32, sgid: u32) -> Result<usize, Errno> {
    if fw::try_setresgid(rgid, egid, sgid) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}

// ============================================================================
// 附加组 (getgroups/setgroups)
// ============================================================================

/// Linux `NGROUPS_MAX` 上界（数组元素个数）.
const NGROUPS_MAX: usize = 65_536;

/// `getgroups(size, list)` — 读取附加组列表
///
/// `size == 0` 只返回组数量；`size` 小于实际数量返回 `EINVAL`；
/// `list == NULL` 且 `size > 0` 返回 `EFAULT`.
///
/// # Errors
/// `size` 为负或小于组数返回 `Errno::Einval`; 缓冲区不可写返回 `Errno::Efault`.
pub fn getgroups_syscall(size: i32, list_ptr: u64) -> Result<usize, Errno> {
    if size < 0 {
        return Err(Errno::Einval);
    }
    let groups = crate::privileged::proc::process_get_current_groups();
    if size == 0 {
        return Ok(groups.len());
    }
    let cap = usize::try_from(size).map_err(|_| Errno::Einval)?;
    if cap < groups.len() {
        return Err(Errno::Einval);
    }
    if list_ptr == 0 {
        return Err(Errno::Efault);
    }
    let bytes = groups.len() * 4;
    if bytes == 0 {
        return Ok(0);
    }
    if !crate::functions::syscall::check_user_buf(list_ptr, bytes as u64) {
        return Err(Errno::Efault);
    }
    let mut raw = alloc::vec![0u8; bytes];
    for (i, g) in groups.iter().enumerate() {
        raw[i * 4..(i + 1) * 4].copy_from_slice(&g.to_ne_bytes());
    }
    match crate::privileged::mm::copy_user::copy_to_user(list_ptr, &raw, bytes) {
        Ok(n) if n == bytes => Ok(groups.len()),
        _ => Err(Errno::Efault),
    }
}

/// `setgroups(size, list)` — 覆盖附加组列表
///
/// 当前实现按 euid==0 判定特权；非 root 返回 `EPERM`.
///
/// # Errors
/// `size` 超界返回 `Errno::Einval`; 非特权返回 `Errno::Eperm`;
/// 用户列表不可读返回 `Errno::Efault`.
pub fn setgroups_syscall(size: i32, list_ptr: u64) -> Result<usize, Errno> {
    let n = usize::try_from(size).map_err(|_| Errno::Einval)?;
    if n > NGROUPS_MAX {
        return Err(Errno::Einval);
    }
    if fw::get_euid() != 0 {
        return Err(Errno::Eperm);
    }
    let mut groups = alloc::vec::Vec::with_capacity(n);
    if n > 0 {
        if list_ptr == 0 {
            return Err(Errno::Efault);
        }
        let bytes = n * 4;
        if !crate::functions::syscall::check_user_buf(list_ptr, bytes as u64) {
            return Err(Errno::Efault);
        }
        let mut raw = alloc::vec![0u8; bytes];
        match crate::privileged::mm::copy_user::copy_from_user(&mut raw, list_ptr, bytes) {
            Ok(k) if k == bytes => {}
            _ => return Err(Errno::Efault),
        }
        for i in 0..n {
            let v =
                u32::from_ne_bytes([raw[i * 4], raw[i * 4 + 1], raw[i * 4 + 2], raw[i * 4 + 3]]);
            groups.push(v);
        }
    }
    if crate::privileged::proc::process_set_current_groups(groups) {
        Ok(0)
    } else {
        Err(Errno::Eperm)
    }
}
