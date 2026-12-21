//! VFS 路径 / 目录 / 链接 / 元数据 / cwd 操作 — 从 `api.rs` 拆出的物理子模块
//!
//! 归属: 路径相关函数 (mkdir/rmdir/unlink/link/symlink/readlink/rename/
//! chmod/chown/utimensat/stat/cwd) 及其 safe 包装. `api.rs` 通过
//! `pub use vfs_path::*;` 保持对外调用路径不变.

#![deny(missing_docs)]

use super::KernelError;
use super::api::{ptr_to_str, split_parent_name, with_cstr};
use super::vfs_manager::VFS_MANAGER;
use super::vfs_types::{SubjectId, VFS_MAX_PATH, VfsFileType, VfsStat};
use crate::privileged::userptr::{UserReadPtr, UserWritePtr};

// ============================================================================
// 用户路径归一化 (chroot / pivot_root 根语义的统一入口)
//
// 所有接受用户路径的 VFS 入口先经 `resolve_user_path` 转真实路径, 再做
// 挂载解析. 归一化失败按各入口既有失败码返回 (不引入新错误语义).
// ============================================================================

// ============================================================================
// VFS 核心接口 (内部)
// ============================================================================

use super::subject;
/// 删除目录项 — VFS 核心实现.
///
/// 删除前记录 inode 号, 成功后释放该 inode 上的 POSIX 锁并发 inotify
/// `IN_DELETE` / `IN_DELETE_SELF`. 成功返回 0, 失败返回 `-1`.
pub extern "C" fn vfs_unlink_internal(path: *const u8, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return KernelError::FileNotFound.as_i32();
    };
    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return KernelError::FileNotFound.as_i32();
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    // 在删除前获取 inode 号, 用于删除后释放 POSIX 锁
    let ino_before = fs_opt.and_then(|fs| fs.fs_resolve_path(rel_path));

    let result = fs_opt.map_or(KernelError::NotSupported.as_i32(), |fs| {
        match fs.fs_unlink(rel_path, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(e) => e.as_i32(),
        }
    });

    // 文件删除成功后, 释放该 inode 上的 POSIX 锁 + inotify 通知
    if result == 0
        && let Some(ino) = ino_before
    {
        crate::functions::fs::flock::posix_lock_release_inode(ino);
        let (parent_path, name) = split_parent_name(rel_path);
        // 父目录解析失败时不发事件 (0 不是「无父目录」的合法键)
        if let Some(parent_ino) = fs_opt.and_then(|fs| fs.fs_resolve_path(parent_path)) {
            super::inotify::inotify_notify(parent_ino, super::inotify::IN_DELETE, name, false);
        }
        super::inotify::inotify_notify(ino, super::inotify::IN_DELETE_SELF, "", false);
    }

    result
}

// ============================================================================
// link / symlink / readlink — 见 functions/fs/link.rs, 在 ramfs/egfs
// 真正实现 link/symlink 前, 暂时由 dispatch 直接返回 ENOSYS.
// 保留 privileged API 的需求: 一旦 ramfs/egfs 支持, functions 不变, 仅
// 调整 privileged 实现即可. 当前未保留 stub, 避免假实现.
// ============================================================================

/// 创建目录 — VFS 核心实现.
///
/// 成功后向父目录发 inotify `IN_CREATE`; 成功返回 0, 失败返回 `-1`.
pub extern "C" fn vfs_mkdir_internal(path: *const u8, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return KernelError::FileNotFound.as_i32();
    };

    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return KernelError::FileNotFound.as_i32();
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    let (parent_path, name) = split_parent_name(rel_path);
    if name.is_empty() {
        return -1;
    }

    // E6-4: trait object 分发
    fs_opt.map_or(KernelError::NotSupported.as_i32(), |fs| {
        match fs.fs_mkdir(rel_path, SubjectId::new(pwm)) {
            Ok(()) => {
                // 父目录解析失败时不发事件 (0 不是「无父目录」的合法键)
                if let Some(parent_ino) = fs.fs_resolve_path(parent_path) {
                    super::inotify::inotify_notify(
                        parent_ino,
                        super::inotify::IN_CREATE,
                        name,
                        true,
                    );
                }
                0
            }
            Err(e) => e.as_i32(),
        }
    })
}

/// `mknod` / `mknodat` 核心 — 在父目录下创建常规文件或 FIFO 标记节点.
///
/// `file_type` 只接受 `File` 与 `Fifo`；设备节点/Socket 返回 `NotSupported`.
/// 创建权限位沿用文件系统默认值（与 `mkdir` 的 mode 处理一致）。
///
/// # Errors
/// 路径解析失败 `FileNotFound`; 挂载点无后端 `NotSupported`; 其余按后端错误返回.
pub(crate) fn vfs_mknod_core_result(
    path: *const u8,
    file_type: VfsFileType,
    pwm: u64,
) -> Result<(), KernelError> {
    if !matches!(file_type, VfsFileType::File | VfsFileType::Fifo) {
        return Err(KernelError::NotSupported);
    }
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let path = VFS_MANAGER
        .resolve_user_path(path, &mut pbuf)
        .ok_or(KernelError::FileNotFound)?;
    let (mount_idx, _fs_type, fs_opt) = VFS_MANAGER
        .resolve_mount_fs(path)
        .ok_or(KernelError::FileNotFound)?;
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);
    let (parent_path, name) = split_parent_name(rel_path);
    if name.is_empty() {
        return Err(KernelError::InvalidArgument);
    }
    let fs = fs_opt.ok_or(KernelError::NotSupported)?;
    fs.fs_mknod(parent_path, name, file_type, SubjectId::new(pwm))?;
    if let Some(parent_ino) = fs.fs_resolve_path(parent_path) {
        super::inotify::inotify_notify(
            parent_ino,
            super::inotify::IN_CREATE,
            name,
            file_type == VfsFileType::Fifo,
        );
    }
    Ok(())
}

/// 删除空目录 — VFS 核心实现.
///
/// 成功返回 0, 失败返回 `-1`.
pub extern "C" fn vfs_rmdir_internal(path: *const u8, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return KernelError::FileNotFound.as_i32();
    };
    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return KernelError::FileNotFound.as_i32();
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    // E6-4: trait object 分发
    fs_opt.map_or(KernelError::NotSupported.as_i32(), |fs| {
        match fs.fs_rmdir(rel_path, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(e) => e.as_i32(),
        }
    })
}

/// 计算 `stat` 结果 — 路径解析 + 挂载分发 + SGEG 身份映射, **不触用户内存**.
///
/// 内核内部调用方 (syscall 策略层 / `execve` 可执行性判定 / `chroot` 前置校验)
/// 一律用本函数; 面向用户态的写回只在 [`vfs_stat_internal`] 末尾发生 (I4).
///
/// 单独拆出的原因: `vfs_stat_safe` 曾复用 `vfs_stat_internal` 并传入栈上
/// `VfsStat` 作为输出, 而后者按用户指针经安全代理写回 —— 内核栈/堆地址高于
/// `USER_ADDR_MAX`, 代理必然拒绝, 于是内核侧 stat 恒失败 (静默 -1).
///
/// # Errors
///
/// 路径无法解析返回 `FileNotFound`; 挂载点无文件系统返回 `NotSupported`;
/// 文件系统自身的 stat 失败按原 `KernelError` 返回.
pub(crate) fn vfs_stat_core_result(
    path: *const u8,
    pwm: u64,
) -> Result<VfsStat, super::KernelError> {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let path = VFS_MANAGER
        .resolve_user_path(path, &mut pbuf)
        .ok_or(super::KernelError::FileNotFound)?;
    let (mount_idx, _fs_type, fs_opt) = VFS_MANAGER
        .resolve_mount_fs(path)
        .ok_or(super::KernelError::FileNotFound)?;
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);
    let mut stat = fs_opt
        .ok_or(super::KernelError::NotSupported)?
        .fs_stat(rel_path, SubjectId::new(pwm))?;

    stat.uid = subject::uid_of(SubjectId::new(stat.owner_pwm));
    stat.gid = subject::gid_of(SubjectId::new(stat.group_pwm));
    if stat.gid == 0xFFFF_FFFF {
        stat.gid = stat.uid;
    }
    Ok(stat)
}

/// `statfs` 核心 — 按路径取挂载文件系统统计, 不写用户内存.
///
/// # Errors
/// 路径无法解析返回 `FileNotFound`; 挂载点无文件系统返回 `NotSupported`;
/// 后端统计失败按原 `KernelError` 返回.
pub(crate) fn vfs_statfs_core_result(
    path: *const u8,
    _pwm: u64,
) -> Result<super::VfsStatFs, super::KernelError> {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let path = VFS_MANAGER
        .resolve_user_path(path, &mut pbuf)
        .ok_or(super::KernelError::FileNotFound)?;
    let (mount_idx, _fs_type, fs_opt) = VFS_MANAGER
        .resolve_mount_fs(path)
        .ok_or(super::KernelError::FileNotFound)?;
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);
    // 只验证路径落在一个已挂载后端上；统计由后端提供。
    let _ = rel_path;
    fs_opt.ok_or(super::KernelError::NotSupported)?.fs_statfs()
}

/// 安全包装: 按路径取文件系统统计.
///
/// # Errors
/// 空指针/路径解析失败/后端失败按 `KernelError` 返回.
pub fn vfs_statfs_result_safe(
    path: *const u8,
    pwm: u64,
) -> Result<super::VfsStatFs, super::KernelError> {
    if path.is_null() {
        return Err(super::KernelError::FileNotFound);
    }
    vfs_statfs_core_result(path, pwm)
}

/// 兼容内核内部只需要 `Option` 的调用方；错误码版本见
/// [`vfs_stat_core_result`].
#[must_use]
pub(crate) fn vfs_stat_core(path: *const u8, pwm: u64) -> Option<VfsStat> {
    vfs_stat_core_result(path, pwm).ok()
}

/// `stat(2)` — 按路径取文件属性并写入用户空间.
///
/// uid/gid 经 SGEG 身份表映射后经安全代理写入 (I4); 成功返回 0,
/// 失败返回 `-1`.
pub extern "C" fn vfs_stat_internal(path: *const u8, st: *mut VfsStat, pwm: u64) -> i32 {
    if st.is_null() {
        return -1;
    }
    let Some(stat) = vfs_stat_core(path, pwm) else {
        return -1;
    };
    if crate::privileged::userptr::write_struct_to_user(st as u64, &stat) {
        0
    } else {
        -1
    }
}

/// 设置当前工作目录 (chroot 视图路径).
///
/// 归一化失败 (超长 / 非 UTF-8) 时静默保持原 cwd — FFI 无返回值可上报.
pub extern "C" fn vfs_set_cwd_internal(path: *const u8) {
    let path = ptr_to_str(path);
    // cwd 保存视图路径 (归一化但不加根前缀): 相对路径解析须以视图为基准,
    // 且 `..` 已在此钳制在视图根内.
    let mut pbuf = [0u8; VFS_MAX_PATH];
    // SIMPLIFIED: 归一化失败 (超长/非 UTF-8) 时静默保持原 cwd — FFI 无返回值
    // 可上报; 影响面: `chdir` 失败对用户不可见; 何时需扩展: 需要 ENAMETOOLONG
    // 上报时改签名为 i32.
    if let Some(view) = VFS_MANAGER.resolve_view_path(path, &mut pbuf) {
        VFS_MANAGER.set_current_cwd(view);
    }
}

/// 取当前工作目录并写入用户缓冲 (含 NUL 结尾).
///
/// 成功返回写入字节数 (不含 NUL), 参数非法返回 `-1`.
pub extern "C" fn vfs_get_cwd_internal(buf: *mut u8, size: u32) -> i32 {
    if buf.is_null() || size == 0 {
        return -1;
    }
    let cwd = VFS_MANAGER.current_cwd();
    let bytes = cwd.as_bytes();
    let len = bytes.len().min((size - 1) as usize);
    // I4: 用户内存经 privileged 安全代理 (可写预检 + 单页直射/跨页暂存窗口)
    let Some(mut user_buf) = UserWritePtr::checked_new(buf, size as usize) else {
        return -1;
    };
    let slice = user_buf.as_mut_slice();
    slice[..len].copy_from_slice(&bytes[..len]);
    slice[len] = 0;
    // 暂存形态在此一次性写回用户内存 (含 NUL); 直射形态数据已就位.
    if !user_buf.commit(len + 1) {
        return -1;
    }
    crate::functions::intcast::low_i32_from_usize(len)
}

// ============================================================================
// 公共 VFS API (safe 包装)
// ============================================================================

/// Safe 包装: `vfs_mkdir` (接受 &str 路径)
#[must_use]
pub fn vfs_mkdir_safe(path: &str, pwm: u64) -> i32 {
    with_cstr(path, |ptr| vfs_mkdir_internal(ptr, pwm))
}

/// Safe 包装: `vfs_unlink` (接受 &str 路径)
#[must_use]
pub fn vfs_unlink_safe(path: &str, pwm: u64) -> i32 {
    with_cstr(path, |ptr| vfs_unlink_internal(ptr, pwm))
}

/// Safe 包装: `vfs_utimensat` (接受 &str 路径)
#[must_use]
pub fn vfs_utimensat_safe(path: &str, atime: u64, mtime: u64, pwm: u64) -> i32 {
    with_cstr(path, |ptr| vfs_utimensat(ptr, atime, mtime, pwm))
}

/// `stat(2)` 入口 — 转 [`vfs_stat_internal`].
pub extern "C" fn vfs_stat(path: *const u8, st: *mut VfsStat, pwm: u64) -> i32 {
    vfs_stat_internal(path, st, pwm)
}

/// Safe 包装: functions 层用, 返回 `VfsStat` 而非 raw pointer.
///
/// 直接走内核侧 `vfs_stat_core` (不经用户写回): 输出结构体位于内核栈,
/// 通过 `write_struct_to_user` 写回会因地址不在用户区间而失败.
#[must_use]
pub fn vfs_stat_safe(path: *const u8, pwm: u64) -> Option<VfsStat> {
    if path.is_null() {
        return None;
    }
    vfs_stat_core(path, pwm)
}

/// 保留失败原因的 stat 包装，供 syscall 边界把 `ENOENT`/`EACCES` 与
/// 真正的 I/O 失败区分开；用户态 `stat` 族不能把“文件不存在”统一压成 EIO。
///
/// # Errors
///
/// 空指针或路径解析失败返回 `FileNotFound`; 其余错误透传
/// `vfs_stat_core_result` 的 `KernelError`.
pub fn vfs_stat_result_safe(path: *const u8, pwm: u64) -> Result<VfsStat, super::KernelError> {
    if path.is_null() {
        return Err(super::KernelError::FileNotFound);
    }
    vfs_stat_core_result(path, pwm)
}

/// `mkdir(2)` 入口 — 转 [`vfs_mkdir_internal`].
#[must_use]
pub extern "C" fn vfs_mkdir(path: *const u8, pwm: u64) -> i32 {
    vfs_mkdir_internal(path, pwm)
}

/// `chmod(2)` — 按路径修改文件权限位.
///
/// 成功返回 0, 失败返回 `-1`.
pub extern "C" fn vfs_chmod(path: *const u8, mode: u16, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -1;
    };
    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -1;
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    // E6-4: trait object 分发
    fs_opt.map_or(-1, |fs| {
        match fs.fs_chmod(rel_path, mode, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    })
}

/// `chown(2)` — 按路径修改文件所有者 (不修改所属组).
#[must_use]
pub extern "C" fn vfs_chown(path: *const u8, owner_pwm: u64, pwm: u64) -> i32 {
    vfs_chown_ext(path, owner_pwm, 0, pwm)
}

/// `chown(2)` 扩展形式 — 同时指定所有者与所属组.
///
/// 成功返回 0, 失败返回 `-1`.
pub extern "C" fn vfs_chown_ext(path: *const u8, owner_pwm: u64, group_pwm: u64, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -1;
    };
    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -1;
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    // E6-4: trait object 分发
    fs_opt.map_or(-1, |fs| {
        match fs.fs_chown(
            rel_path,
            SubjectId::new(owner_pwm),
            SubjectId::new(group_pwm),
            SubjectId::new(pwm),
        ) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    })
}

/// 设置文件时间戳 (utimensat)
///
/// - `path`: 文件路径
/// - `atime`: 访问时间 (纳秒), `u64::MAX` 表示不修改
/// - `mtime`: 修改时间 (纳秒), `u64::MAX` 表示不修改
/// - `pwm`: 权限凭证
pub extern "C" fn vfs_utimensat(path: *const u8, atime: u64, mtime: u64, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return KernelError::FileNotFound.as_i32();
    };
    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return KernelError::FileNotFound.as_i32();
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    fs_opt.map_or(KernelError::NotSupported.as_i32(), |fs| {
        match fs.fs_utimensat(rel_path, atime, mtime, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(e) => e.as_i32(),
        }
    })
}

/// `unlink(2)` 入口 — 转 [`vfs_unlink_internal`].
#[must_use]
pub extern "C" fn vfs_unlink(path: *const u8, pwm: u64) -> i32 {
    vfs_unlink_internal(path, pwm)
}

/// link(oldpath, newpath) — 创建硬链接.
/// E6-5: 通过 trait object 分发
pub extern "C" fn vfs_link(oldpath: *const u8, newpath: *const u8, pwm: u64) -> i32 {
    let old_path = ptr_to_str(oldpath);
    let new_path = ptr_to_str(newpath);
    if old_path.is_empty() || new_path.is_empty() {
        return -22;
    }
    let mut old_buf = [0u8; VFS_MAX_PATH];
    let mut new_buf = [0u8; VFS_MAX_PATH];
    let (Some(old_path), Some(new_path)) = (
        VFS_MANAGER.resolve_user_path(old_path, &mut old_buf),
        VFS_MANAGER.resolve_user_path(new_path, &mut new_buf),
    ) else {
        return -2;
    };
    let pwm_eff = pwm;

    let Some((_, _, fs_opt)) = VFS_MANAGER.resolve_mount_fs(old_path) else {
        return -2;
    };
    fs_opt.map_or(-1, |fs| {
        match fs.fs_link(old_path, new_path, SubjectId::new(pwm_eff)) {
            Ok(()) => 0,
            Err(e) => e.as_i32(),
        }
    })
}

/// symlink(target, linkpath) — 创建符号链接.
/// E6-5: 通过 trait object 分发
pub extern "C" fn vfs_symlink(target: *const u8, linkpath: *const u8, pwm: u64) -> i32 {
    let tgt = ptr_to_str(target);
    let link_path = ptr_to_str(linkpath);
    if tgt.is_empty() || link_path.is_empty() || tgt.len() >= 128 {
        return -22;
    }
    // 仅 linkpath 是路径 (target 是链接内容, 不参与解析)
    let mut link_buf = [0u8; VFS_MAX_PATH];
    let Some(link_path) = VFS_MANAGER.resolve_user_path(link_path, &mut link_buf) else {
        return -2;
    };
    let pwm_eff = pwm;

    let Some((_, _, fs_opt)) = VFS_MANAGER.resolve_mount_fs(link_path) else {
        return -2;
    };
    fs_opt.map_or(-1, |fs| {
        match fs.fs_symlink(tgt, link_path, SubjectId::new(pwm_eff)) {
            Ok(()) => 0,
            Err(e) => e.as_i32(),
        }
    })
}

/// readlink(path, buf, bufsiz) — 读取符号链接目标.
/// E6-5: 通过 trait object 分发
pub extern "C" fn vfs_readlink(path: *const u8, buf: *mut u8, bufsiz: u64, pwm: u64) -> i32 {
    let _ = pwm;
    let p = ptr_to_str(path);
    if p.is_empty() {
        return -22;
    }
    if buf.is_null() || bufsiz == 0 {
        return -22;
    }
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(p) = VFS_MANAGER.resolve_user_path(p, &mut pbuf) else {
        return -2;
    };

    let Some((_, _, fs_opt)) = VFS_MANAGER.resolve_mount_fs(p) else {
        return -2;
    };
    fs_opt.map_or(-1, |fs| {
        // I4: 用户内存经 privileged 安全代理 (可写预检 + 单页直射/跨页暂存窗口)
        let Some(mut user_buf) =
            UserWritePtr::checked_new(buf, crate::functions::intcast::usize_from_u64(bufsiz))
        else {
            return -1;
        };
        let ret = match fs.fs_readlink(p, user_buf.as_mut_slice()) {
            Ok(n) => crate::functions::intcast::low_i32_from_usize(n),
            Err(e) => return e.as_i32(),
        };
        // 暂存形态在此一次性写回用户内存; 直射形态数据已就位.
        if !user_buf.commit(crate::functions::intcast::usize_from_i32(ret)) {
            return -1;
        }
        ret
    })
}

/// `rename(2)` — 同卷内重命名 (跨挂载点返回 `-EXDEV`).
///
/// 成功返回 0, 路径解析或后端失败返回负值.
pub extern "C" fn vfs_rename(old: *const u8, new: *const u8, pwm: u64) -> i32 {
    let old_path = ptr_to_str(old);
    let new_path = ptr_to_str(new);
    let mut old_buf = [0u8; VFS_MAX_PATH];
    let mut new_buf = [0u8; VFS_MAX_PATH];
    let (Some(old_path), Some(new_path)) = (
        VFS_MANAGER.resolve_user_path(old_path, &mut old_buf),
        VFS_MANAGER.resolve_user_path(new_path, &mut new_buf),
    ) else {
        return -1;
    };

    let Some((old_mount_idx, _old_fs_type, old_fs_opt)) = VFS_MANAGER.resolve_mount_fs(old_path)
    else {
        return -1;
    };
    let Some((new_mount_idx, _new_fs_type, _)) = VFS_MANAGER.resolve_mount_fs(new_path) else {
        return -1;
    };

    // rename 跨卷不支持 (简化)
    if old_mount_idx != new_mount_idx {
        return -22;
    }

    let old_rel = VFS_MANAGER.get_relative_path(old_path, old_mount_idx);
    let new_rel = VFS_MANAGER.get_relative_path(new_path, new_mount_idx);

    // E6-4: trait object 分发
    old_fs_opt.map_or(-1, |fs| {
        match fs.fs_rename(old_rel, new_rel, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    })
}

/// `rmdir(2)` 入口 — 转 [`vfs_rmdir_internal`].
#[must_use]
pub extern "C" fn vfs_rmdir(path: *const u8, pwm: u64) -> i32 {
    vfs_rmdir_internal(path, pwm)
}

/// `getcwd(2)` 入口 — 转 [`vfs_get_cwd_internal`].
pub extern "C" fn vfs_get_cwd(buf: *mut u8, size: u32) -> i32 {
    vfs_get_cwd_internal(buf, size)
}

/// `chdir(2)` 入口 — 转 [`vfs_set_cwd_internal`].
pub extern "C" fn vfs_set_cwd(path: *const u8) {
    vfs_set_cwd_internal(path);
}

// ============================================================================
// 扩展属性 (xattr) — privileged 层
// ============================================================================

/// 设置扩展属性
pub extern "C" fn vfs_setxattr_internal(
    path: *const u8,
    name: *const u8,
    value: *const u8,
    size: u32,
    pwm: u64,
) -> i32 {
    let path = ptr_to_str(path);
    let name = ptr_to_str(name);
    // I4: 用户内存经 privileged 安全代理 (范围校验后构造只读视图)
    let value_buf = if !value.is_null() && size > 0 {
        match UserReadPtr::checked_new(value, size as usize) {
            Some(p) => Some(p),
            None => return -2, // EINVAL: 非法用户缓冲
        }
    } else {
        None
    };
    let value: &[u8] = value_buf.as_ref().map_or(&[], UserReadPtr::as_slice);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -2;
    };

    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -2; // ENOENT
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    fs_opt.map_or(-38, |fs| {
        match fs.fs_setxattr(rel_path, name, value, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    })
}

/// 获取扩展属性
pub extern "C" fn vfs_getxattr_internal(
    path: *const u8,
    name: *const u8,
    value: *mut u8,
    size: u32,
    pwm: u64,
) -> i32 {
    let path = ptr_to_str(path);
    let name = ptr_to_str(name);

    if value.is_null() || size == 0 {
        return -1;
    }

    // I4: 用户内存经 privileged 安全代理 (可写预检 + 单页直射/跨页暂存窗口)
    let Some(mut value_buf) = UserWritePtr::checked_new(value, size as usize) else {
        return -1;
    };

    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -2;
    };

    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -2; // ENOENT
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    let ret = fs_opt.map_or(-38, |fs| {
        fs.fs_getxattr(
            rel_path,
            name,
            value_buf.as_mut_slice(),
            SubjectId::new(pwm),
        )
        .map_or(-1, crate::functions::intcast::low_i32_from_usize)
    });
    if ret < 0 {
        return ret;
    }
    // 暂存形态在此一次性写回用户内存; 直射形态数据已就位.
    if !value_buf.commit(crate::functions::intcast::usize_from_i32(ret)) {
        return -1;
    }
    ret
}

/// 列出扩展属性
pub extern "C" fn vfs_listxattr_internal(
    path: *const u8,
    list: *mut u8,
    size: u32,
    pwm: u64,
) -> i32 {
    let path = ptr_to_str(path);

    if list.is_null() || size == 0 {
        return -1;
    }

    // I4: 用户内存经 privileged 安全代理 (可写预检 + 单页直射/跨页暂存窗口)
    let Some(mut list_buf) = UserWritePtr::checked_new(list, size as usize) else {
        return -1;
    };

    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -2;
    };

    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -2; // ENOENT
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    let ret = fs_opt.map_or(-38, |fs| {
        fs.fs_listxattr(rel_path, list_buf.as_mut_slice(), SubjectId::new(pwm))
            .map_or(-1, crate::functions::intcast::low_i32_from_usize)
    });
    if ret < 0 {
        return ret;
    }
    // 暂存形态在此一次性写回用户内存; 直射形态数据已就位.
    if !list_buf.commit(crate::functions::intcast::usize_from_i32(ret)) {
        return -1;
    }
    ret
}

/// 删除扩展属性
pub extern "C" fn vfs_removexattr_internal(path: *const u8, name: *const u8, pwm: u64) -> i32 {
    let path = ptr_to_str(path);
    let name = ptr_to_str(name);

    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -2;
    };

    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -2; // ENOENT
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    fs_opt.map_or(-38, |fs| {
        match fs.fs_removexattr(rel_path, name, SubjectId::new(pwm)) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    })
}
