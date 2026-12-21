#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 文件系统子系统 syscall 分发。

use super::as_ret;
#[cfg(feature = "ahci-wake")]
use super::other::ahci_diag_dispatch;
use crate::privileged::syscall::Errno;

/// 文件系统相关系统调用
///
/// M4-fs: 按语义阶段拆分为若干私有 helper, 依次尝试并在首个命中处返回;
/// 全部未命中返回 None, 交由下一个子系统分发函数处理.
pub(super) fn dispatch_fs(num: u64, args: [u64; 6]) -> Option<i64> {
    if let Some(ret) = dispatch_fs_io(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_open(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_fsops(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_at(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_sync_fd(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_fileops(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_inotify_time(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_adv(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_fs_xattr_snapshot(num, args) {
        return Some(ret);
    }
    None
}

/// 文件 I/O 基础系统调用 (read/write 与向量 I/O)
fn dispatch_fs_io(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_CLOSE_RANGE, SYS_PREAD64, SYS_PREADV, SYS_PREADV2, SYS_PWRITE64, SYS_PWRITEV,
        SYS_PWRITEV2, SYS_READ, SYS_READV, SYS_WRITE, SYS_WRITEV,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    #[cfg(feature = "ahci-wake")]
    if let Some(rc) = ahci_diag_dispatch(num, a0) {
        return Some(rc);
    }

    Some(match num {
        // 文件 I/O
        // read/write: fd 严格校验 (用户态可传任意 u64, try_from 失败返回 -EINVAL)
        SYS_READ => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::read_syscall(fd, a1, a2)),
            Err(_) => Errno::Einval.as_ret(),
        },
        SYS_WRITE => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::write_syscall(fd, a1, a2)),
            Err(_) => Errno::Einval.as_ret(),
        },
        // readv/writev (T1 G1 实装): 向量 I/O, 逐 iovec 段委托 read/write
        SYS_READV => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::readv_syscall(fd, a1, a2)),
            Err(_) => Errno::Einval.as_ret(),
        },
        SYS_WRITEV => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::writev_syscall(fd, a1, a2)),
            Err(_) => Errno::Einval.as_ret(),
        },
        // close_range (T1 G1 实装): 批量关闭 fd
        SYS_CLOSE_RANGE => as_ret(crate::functions::fs::io::close_range_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        // pread64 (D7 L1): glibc dlopen 用 pread64 读取第二共享对象的 ELF 头；
        // 补齐 Linux ABI 入口后 loader 才能走正常的文件映射/重定位路径。
        SYS_PREAD64 => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::pread64_syscall(
                fd,
                a1,
                a2,
                a3.cast_signed(),
            )),
            Err(_) => Errno::Einval.as_ret(),
        },
        // pwrite64 (DP-2): 与 pread64 同构的显式偏移写; 补齐 Linux ABI 第 18 号.
        SYS_PWRITE64 => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::pwrite64_syscall(
                fd,
                a1,
                a2,
                a3.cast_signed(),
            )),
            Err(_) => Errno::Einval.as_ret(),
        },
        // preadv/pwritev (T1 G1 实装): 显式偏移向量 I/O (pos 为负时 -EINVAL)
        SYS_PREADV => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::preadv_syscall(
                fd,
                a1,
                a2,
                a3.cast_signed(),
            )),
            Err(_) => Errno::Einval.as_ret(),
        },
        SYS_PWRITEV => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::pwritev_syscall(
                fd,
                a1,
                a2,
                a3.cast_signed(),
            )),
            Err(_) => Errno::Einval.as_ret(),
        },
        // preadv2/pwritev2 (DP-2): flags 未接线时返回 ENOTSUP, 不静默忽略.
        SYS_PREADV2 => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::preadv2_syscall(
                fd,
                a1,
                a2,
                a3.cast_signed(),
                crate::functions::intcast::low_i32_from_u64(a4),
            )),
            Err(_) => Errno::Einval.as_ret(),
        },
        SYS_PWRITEV2 => match i32::try_from(a0) {
            Ok(fd) => as_ret(crate::functions::fs::io::pwritev2_syscall(
                fd,
                a1,
                a2,
                a3.cast_signed(),
                crate::functions::intcast::low_i32_from_u64(a4),
            )),
            Err(_) => Errno::Einval.as_ret(),
        },

        _ => return None,
    })
}

/// open/close 与文件状态 (stat 系列) 系统调用
fn dispatch_fs_open(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_CLOSE, SYS_FSTAT, SYS_FSTATFS, SYS_STATFS, SYS_STATX, SYS_UTIMENSAT,
    };
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{SYS_CREAT, SYS_LSTAT, SYS_OPEN, SYS_STAT};
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        #[cfg(target_arch = "x86_64")]
        SYS_OPEN => as_ret(crate::functions::fs::open::open_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_CLOSE => as_ret(crate::functions::fs::open::close_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_STAT => as_ret(crate::functions::fs::stat::stat_syscall(a0, a1)),
        SYS_FSTAT => as_ret(crate::functions::fs::stat::fstat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_LSTAT => as_ret(crate::functions::fs::stat::lstat_syscall(a0, a1)),
        // statx (T1 G1 实装): 扩展文件状态 (Linux struct statx)
        SYS_STATX => as_ret(crate::functions::fs::stat::statx_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
            a4,
        )),
        // utimensat (T1 G1 实装): 设置文件时间戳 (仅 AT_FDCWD)
        SYS_UTIMENSAT => crate::functions::fs::stat::utimensat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::low_i32_from_u64(a3),
        ),
        SYS_STATFS => as_ret(crate::functions::fs::stat::statfs_syscall(a0, a1)),
        SYS_FSTATFS => as_ret(crate::functions::fs::stat::fstatfs_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_CREAT => as_ret(crate::functions::fs::open::creat_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),

        _ => return None,
    })
}

/// 文件系统操作类系统调用 (目录/权限/链接/重命名)
fn dispatch_fs_fsops(num: u64, args: [u64; 6]) -> Option<i64> {
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{
        SYS_ACCESS, SYS_CHMOD, SYS_LINK, SYS_MKDIR, SYS_MKNOD, SYS_READLINK, SYS_RENAME, SYS_RMDIR,
        SYS_SYMLINK, SYS_UNLINK,
    };
    use crate::functions::syscall::types::{SYS_FCHMOD, SYS_UMASK};
    let [a0, a1, a2, _a3, _a4, _a5] = args;
    #[cfg(target_arch = "aarch64")]
    let _ = a2;

    Some(match num {
        // 文件系统操作
        #[cfg(target_arch = "x86_64")]
        SYS_MKDIR => as_ret(crate::functions::fs::mode::mkdir_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_RMDIR => as_ret(crate::functions::fs::mode::rmdir_syscall(a0)),
        #[cfg(target_arch = "x86_64")]
        SYS_CHMOD => as_ret(crate::functions::fs::mode::chmod_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_FCHMOD => as_ret(crate::functions::fs::mode::fchmod_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_UMASK => as_ret(crate::functions::fs::mode::umask_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_ACCESS => as_ret(crate::functions::fs::access::access_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_UNLINK => as_ret(crate::functions::fs::access::unlink_syscall(a0)),
        #[cfg(target_arch = "x86_64")]
        SYS_RENAME => as_ret(crate::functions::fs::misc::rename_syscall(a0, a1)),
        #[cfg(target_arch = "x86_64")]
        SYS_SYMLINK => as_ret(crate::functions::fs::link::symlink_syscall(a0, a1)),
        #[cfg(target_arch = "x86_64")]
        SYS_READLINK => as_ret(crate::functions::fs::link::readlink_syscall(a0, a1, a2)),
        #[cfg(target_arch = "x86_64")]
        SYS_LINK => as_ret(crate::functions::fs::link::link_syscall(a0, a1)),
        #[cfg(target_arch = "x86_64")]
        SYS_MKNOD => as_ret(crate::functions::fs::mode::mknod_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        )),

        _ => return None,
    })
}

/// `*at()` 系列与文件所有者相关系统调用
fn dispatch_fs_at(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_FACCESSAT, SYS_FACCESSAT2, SYS_FCHMODAT, SYS_FCHMODAT2, SYS_FCHOWN, SYS_FCHOWNAT,
        SYS_LINKAT, SYS_MKDIRAT, SYS_MKNODAT, SYS_NEWFSTATAT, SYS_OPENAT, SYS_OPENAT2,
        SYS_READLINKAT, SYS_RENAMEAT, SYS_RENAMEAT2, SYS_SYMLINKAT, SYS_UNLINKAT,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // *at() 系列
        SYS_OPENAT => as_ret(crate::functions::fs::open::open_syscall(
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_OPENAT2 => as_ret(crate::functions::fs::open::openat2_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            a3,
        )),
        SYS_NEWFSTATAT => as_ret(crate::functions::fs::stat::newfstatat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::low_u32_from_u64(a3),
        )),
        SYS_MKDIRAT => as_ret(crate::functions::fs::mode::mkdir_syscall(
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_MKNODAT => as_ret(crate::functions::fs::mode::mknodat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            a3,
        )),
        SYS_UNLINKAT => as_ret(crate::functions::fs::access::unlinkat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_RENAMEAT => as_ret(crate::functions::fs::misc::rename_syscall(a1, a3)),
        SYS_RENAMEAT2 => as_ret(crate::functions::fs::misc::renameat2_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            crate::functions::intcast::low_i32_from_u64(a4),
        )),
        SYS_LINKAT => as_ret(crate::functions::fs::link::link_syscall(a1, a3)),
        SYS_SYMLINKAT => as_ret(crate::functions::fs::link::symlink_syscall(a0, a2)),
        SYS_READLINKAT => as_ret(crate::functions::fs::link::readlink_syscall(a1, a2, a3)),
        SYS_FCHMODAT => as_ret(crate::functions::fs::mode::chmod_syscall(
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        SYS_FCHMODAT2 => as_ret(crate::functions::fs::mode::fchmodat2_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_FACCESSAT => as_ret(crate::functions::fs::access::faccessat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_FACCESSAT2 => as_ret(crate::functions::fs::access::faccessat2_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_FCHOWN => as_ret(crate::functions::fs::misc::fchown_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        // fchownat (T1 G1 实装): dirfd 相对路径 (当前仅 AT_FDCWD)
        SYS_FCHOWNAT => crate::functions::fs::file_ops::fchownat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
            crate::functions::intcast::low_i32_from_u64(a4),
        ),

        _ => return None,
    })
}

/// 同步/挂载/路径与文件描述符操作系统调用
fn dispatch_fs_sync_fd(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_CHDIR, SYS_CHROOT, SYS_DUP, SYS_DUP3, SYS_FCHDIR, SYS_FCNTL, SYS_FDATASYNC, SYS_FSYNC,
        SYS_GETCWD, SYS_MOUNT, SYS_PIPE2, SYS_PIVOT_ROOT, SYS_SYNC, SYS_UMOUNT2,
    };
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{SYS_DUP2, SYS_PIPE};
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        // 同步与挂载
        SYS_SYNC => as_ret(crate::functions::fs::misc::sync_syscall()),
        // fdatasync (分册 9 批次 3): 与 fsync 同语义复用 (VFS 整体同步, 无数据/元数据区分)
        SYS_FSYNC | SYS_FDATASYNC => as_ret(crate::functions::fs::misc::fsync_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        SYS_MOUNT => as_ret(crate::functions::fs::mount::mount_syscall(a0, a1, a2)),
        SYS_UMOUNT2 => as_ret(crate::functions::fs::mount::umount2_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),

        // 路径
        SYS_GETCWD => as_ret(crate::functions::fs::path::getcwd_syscall(a0, a1)),
        SYS_CHDIR => as_ret(crate::functions::fs::path::chdir_syscall(a0)),
        SYS_FCHDIR => as_ret(crate::functions::fs::path::fchdir_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        // chroot/pivot_root (T1 G7): 切换视图根, 根前缀经 resolve_user_path 生效
        SYS_CHROOT => as_ret(crate::functions::fs::path::chroot_syscall(a0)),
        SYS_PIVOT_ROOT => as_ret(crate::functions::fs::path::pivot_root_syscall(a0, a1)),

        // 文件描述符操作
        #[cfg(target_arch = "x86_64")]
        SYS_PIPE => as_ret(crate::functions::fs::io::pipe_syscall(a0)),
        SYS_PIPE2 => as_ret(crate::functions::fs::io::pipe2_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_DUP => as_ret(crate::functions::fs::io::dup_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_DUP2 => as_ret(crate::functions::fs::io::dup2_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_DUP3 => as_ret(crate::functions::fs::io::dup3_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_FCNTL => as_ret(crate::functions::fs::io::fcntl_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
        )),

        _ => return None,
    })
}

/// 文件操作类系统调用 (ioctl/poll/truncate/flock/lseek/getdents)
fn dispatch_fs_fileops(num: u64, args: [u64; 6]) -> Option<i64> {
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{SYS_CHOWN, SYS_GETDENTS, SYS_POLL, SYS_SELECT};
    use crate::functions::syscall::types::{
        SYS_FALLOCATE, SYS_FLOCK, SYS_FTRUNCATE, SYS_GETDENTS64, SYS_IOCTL, SYS_LSEEK, SYS_PPOLL,
        SYS_PSELECT6, SYS_TRUNCATE,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 文件操作
        SYS_IOCTL => crate::functions::fs::file_ops::ioctl_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        ),
        #[cfg(target_arch = "x86_64")]
        SYS_POLL => crate::functions::fs::file_ops::poll_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        ),
        // select 分发: 描述符数量 + 三组集合 + 超时值指针
        #[cfg(target_arch = "x86_64")]
        SYS_SELECT => crate::functions::fs::select::select_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            a3,
            a4,
        ),
        // pselect6 分发: select 布局 + 纳秒超时指针 + 掩码二元组指针
        SYS_PSELECT6 => crate::functions::fs::select::pselect6_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            a3,
            a4,
            a5,
        ),
        // ppoll (T1 G5 实装): poll + timespec 超时 + 临时信号屏蔽字
        SYS_PPOLL => crate::functions::fs::file_ops::ppoll_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
            a3,
            a4,
        ),
        #[cfg(target_arch = "x86_64")]
        SYS_CHOWN => crate::functions::fs::file_ops::chown_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_u32_from_u64(a2),
        ),
        SYS_TRUNCATE => crate::functions::fs::file_ops::truncate_syscall(a0, a1.cast_signed()),
        SYS_FTRUNCATE => crate::functions::fs::file_ops::ftruncate_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1.cast_signed(),
        ),
        // fallocate (T1 G1 实装): 预分配 (仅 mode=0, 扩展文件大小)
        SYS_FALLOCATE => crate::functions::fs::file_ops::fallocate_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
            a3,
        ),
        SYS_FLOCK => crate::functions::fs::file_ops::flock_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        ),
        SYS_LSEEK => crate::functions::fs::dir_ops::lseek_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1.cast_signed(),
            crate::functions::intcast::low_i32_from_u64(a2),
        ),
        // 78 是 Edgine 旧 `UserDirEntry` 结构 ABI，保留给 `userlib::fs_readdir`；
        // 217 才是 Linux `getdents64`，按 `struct linux_dirent64` 打包。
        #[cfg(target_arch = "x86_64")]
        SYS_GETDENTS => i64::from(crate::functions::fs::vfs_readdir(
            crate::functions::intcast::low_i32_from_u64(a0).cast_unsigned(),
            a1 as *mut crate::functions::fs::VfsDirEntry,
        )),
        SYS_GETDENTS64 => crate::functions::fs::dir_ops::getdents_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        ),

        _ => return None,
    })
}

/// inotify 与时间/统计类系统调用
fn dispatch_fs_inotify_time(num: u64, args: [u64; 6]) -> Option<i64> {
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{SYS_ALARM, SYS_INOTIFY_INIT, SYS_TIME};
    use crate::functions::syscall::types::{
        SYS_CLOCK_GETTIME, SYS_GETITIMER, SYS_INOTIFY_ADD_WATCH, SYS_INOTIFY_INIT1,
        SYS_INOTIFY_RM_WATCH, SYS_SETITIMER, SYS_TIMES,
    };
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        // inotify
        SYS_INOTIFY_INIT1 => crate::functions::fs::inotify::sys_inotify_init1(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        // inotify_init (T1 G5 实装): 遗留接口, 等价 inotify_init1(0)
        #[cfg(target_arch = "x86_64")]
        SYS_INOTIFY_INIT => crate::functions::fs::inotify::sys_inotify_init1(0),
        SYS_INOTIFY_ADD_WATCH => crate::functions::fs::inotify::sys_inotify_add_watch(
            a0.cast_signed(),
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_u32_from_u64(a2),
        ),
        SYS_INOTIFY_RM_WATCH => crate::functions::fs::inotify::sys_inotify_rm_watch(
            a0.cast_signed(),
            crate::functions::intcast::low_i32_from_u64(a1),
        ),

        // 时间与统计
        SYS_CLOCK_GETTIME => crate::functions::timer::clock::clock_gettime_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        ),
        SYS_TIMES => as_ret(crate::functions::fs::misc::times_syscall(a0)),
        #[cfg(target_arch = "x86_64")]
        SYS_TIME => as_ret(crate::functions::fs::misc::time_syscall(a0)),
        SYS_GETITIMER => as_ret(crate::functions::fs::misc::getitimer_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_ALARM => {
            crate::functions::intcast::i64_from_usize(crate::functions::fs::misc::alarm_syscall(
                crate::functions::intcast::low_u32_from_u64(a0),
            ))
        }
        SYS_SETITIMER => as_ret(crate::functions::fs::misc::setitimer_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),

        _ => return None,
    })
}

/// 高级文件操作 (`copy_file_range/sendfile/splice` 与 file handle) 系统调用
fn dispatch_fs_adv(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_COPY_FILE_RANGE, SYS_NAME_TO_HANDLE_AT, SYS_OPEN_BY_HANDLE_AT, SYS_SENDFILE, SYS_SPLICE,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 高级文件操作
        SYS_COPY_FILE_RANGE => as_ret(crate::functions::fs::io::copy_file_range_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            crate::functions::intcast::usize_from_u64(a4),
        )),
        // sendfile / splice (T2 批 3, syscall-followup; 阶段 2-A framekernel):
        // 零拷贝数据传输, 权威实现已完整下沉 functions::fs::sendfile (0 unsafe),
        // 用户指针经 privileged 安全 API, VFS/IPC 经 privileged 公开 safe API.
        SYS_SENDFILE => crate::functions::fs::sendfile::sys_sendfile(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
            crate::functions::intcast::usize_from_u64(a3),
        ),
        SYS_SPLICE => crate::functions::fs::sendfile::sys_splice(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            crate::functions::intcast::usize_from_u64(a4),
            crate::functions::intcast::low_u32_from_u64(a5),
        ),
        SYS_NAME_TO_HANDLE_AT => {
            // 显式错误透传: 具体 Errno 而非通用负值 (B05-41 返工)
            match crate::functions::fs::file_handle::name_to_handle_at_syscall(
                crate::functions::intcast::low_i32_from_u64(a0),
                a1,
                crate::functions::intcast::low_i32_from_u64(a2),
                a3,
                a4,
                crate::functions::intcast::low_u32_from_u64(a5),
            ) {
                Ok(v) => v,
                Err(e) => e.as_ret(),
            }
        }
        SYS_OPEN_BY_HANDLE_AT => {
            // 显式错误透传: 具体 Errno 而非通用负值 (B05-41 返工)
            match crate::functions::fs::file_handle::open_by_handle_at_syscall(
                crate::functions::intcast::low_i32_from_u64(a0),
                a1,
                crate::functions::intcast::low_i32_from_u64(a2),
                crate::functions::intcast::low_u32_from_u64(a3),
            ) {
                Ok(v) => v,
                Err(e) => e.as_ret(),
            }
        }

        _ => return None,
    })
}

/// 扩展属性与快照类系统调用
fn dispatch_fs_xattr_snapshot(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_FGETXATTR, SYS_FLISTXATTR, SYS_FREMOVEXATTR, SYS_FSETXATTR, SYS_GETXATTR,
        SYS_LGETXATTR, SYS_LISTXATTR, SYS_LLISTXATTR, SYS_LREMOVEXATTR, SYS_LSETXATTR,
        SYS_REMOVEXATTR, SYS_SETXATTR,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;
    let pwm = crate::functions::fs::subject::current_raw();

    Some(match num {
        // 扩展属性 (B09-17: EG_SETXATTR 890 → SYS_SETXATTR 188, Linux 编号空间归位)
        SYS_SETXATTR => as_ret(crate::functions::fs::xattr::setxattr_syscall(
            a0,
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            crate::functions::intcast::low_u32_from_u64(a4),
            pwm,
        )),
        SYS_GETXATTR => as_ret(crate::functions::fs::xattr::getxattr_syscall(
            a0,
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            pwm,
        )),
        SYS_LISTXATTR => as_ret(crate::functions::fs::xattr::listxattr_syscall(
            a0,
            a1,
            crate::functions::intcast::usize_from_u64(a2),
            pwm,
        )),
        SYS_REMOVEXATTR => as_ret(crate::functions::fs::xattr::removexattr_syscall(
            a0, a1, pwm,
        )),
        SYS_LSETXATTR => as_ret(crate::functions::fs::xattr::lsetxattr_syscall(
            a0,
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            crate::functions::intcast::low_u32_from_u64(a4),
            pwm,
        )),
        SYS_LGETXATTR => as_ret(crate::functions::fs::xattr::lgetxattr_syscall(
            a0,
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            pwm,
        )),
        SYS_LLISTXATTR => as_ret(crate::functions::fs::xattr::llistxattr_syscall(
            a0,
            a1,
            crate::functions::intcast::usize_from_u64(a2),
            pwm,
        )),
        SYS_LREMOVEXATTR => as_ret(crate::functions::fs::xattr::lremovexattr_syscall(
            a0, a1, pwm,
        )),
        SYS_FSETXATTR => as_ret(crate::functions::fs::xattr::fsetxattr_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            crate::functions::intcast::low_u32_from_u64(a4),
            pwm,
        )),
        SYS_FGETXATTR => as_ret(crate::functions::fs::xattr::fgetxattr_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            pwm,
        )),
        SYS_FLISTXATTR => as_ret(crate::functions::fs::xattr::flistxattr_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::usize_from_u64(a2),
            pwm,
        )),
        SYS_FREMOVEXATTR => as_ret(crate::functions::fs::xattr::fremovexattr_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            pwm,
        )),

        _ => return None,
    })
}
