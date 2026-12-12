#![deny(unsafe_code)]
//! 系统调用分发策略 — functions 层
//!
//! T5-1: 将 syscall 号 → 处理函数映射表 (分发策略) 从 privileged 提取到 functions.
//! privileged 仅保留入口汇编 + unsafe 边界, functions 拥有完整的分发映射.
//!
//! ## 架构
//!
//! ```text
//! 用户态 → privileged 入口 (syscall/sysret 汇编)
//!        → privileged::syscall_dispatch_from_frame (unsafe 边界)
//!        → functions::syscall::dispatch::FunctionsSyscallDispatch::dispatch (策略)
//!        → privileged 回退 (未迁移的 syscall)
//! ```
//!
//! ## 迁移状态
//!
//! - 已迁移: 文件 I/O (含 read/write, sendfile, splice), 文件系统, 内存管理,
//!   进程 (含 execve, setrlimit, seccomp, prctl, tcgetpgrp, tcsetpgrp,
//!   unshare, setns, tgkill, waitid, `robust_list`), 信号, 网络, 凭证, 同步,
//!   定时器, 事件轮询,
//!   eventfd/signalfd/timerfd, `io_uring` (setup/enter) 与 eBPF (bpf),
//!   kexec (`kexec_load`) 等, SGEG 私有 syscall (含 `disk_install/hotplug`),
//!   帧缓冲 (`fb_open/fb_mmap/fb_release`), 存储设备, inotify,
//!   内存建议与锁定, 进程创建/等待, 系统信息, CPU 亲和性, 进程优先级,
//!   设备固件 (`fw_load/fw_get/fw_get_info/fw_detach`),
//!   内核调试跟踪 (`ftrace_enable/disable/read/stat`, `kgdb_enter`),
//!   cgroup (`cgroup_create/destroy/attach/set_limit/get_stat`, P-09.2)
//! - 待迁移: NUMA, PM, TPM,
//!   CET, tickless, timesync, UEFI 等
//!
//! 评估日期: 2026-06-19

use crate::functions::error::AlreadyRegistered;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::dispatch_trait::{SyscallDispatch, register_syscall_dispatch};

// ============================================================================
// 辅助函数
// ============================================================================

/// 将 functions 层 Result 转为 i64 返回码
#[inline]
fn as_ret(r: Result<usize, Errno>) -> i64 {
    match r {
        Ok(v) => crate::functions::intcast::i64_from_usize(v),
        Err(e) => e.as_ret(),
    }
}

// ============================================================================
// functions 层系统调用分发策略
// ============================================================================

/// functions 层系统调用分发策略
///
/// L-01: 已从 privileged 迁移的 syscall 分支在此分发.
/// 返回 -ENOSYS (-38) 表示未处理, privileged 回退处理.
pub struct FunctionsSyscallDispatch;

impl SyscallDispatch for FunctionsSyscallDispatch {
    fn dispatch(&self, num: u64, args: [u64; 6]) -> i64 {
        // M4: 按子系统拆分巨型 match，提高可读性和可维护性
        // 尝试各子系统分发函数，返回第一个匹配的结果
        if let Some(ret) = dispatch_fs(num, args) {
            return ret;
        }
        if let Some(ret) = dispatch_proc(num, args) {
            return ret;
        }
        if let Some(ret) = dispatch_net(num, args) {
            return ret;
        }
        if let Some(ret) = dispatch_mm(num, args) {
            return ret;
        }
        if let Some(ret) = dispatch_sync(num, args) {
            return ret;
        }
        if let Some(ret) = dispatch_sgeg(num, args) {
            return ret;
        }
        if let Some(ret) = dispatch_other(num, args) {
            return ret;
        }

        // 未匹配的 syscall — 返回 -ENOSYS 让 privileged 回退处理
        crate::functions::syscall::types::ENOSYS_RET
    }
}

// ============================================================================
// 子系统分发函数
// ============================================================================

/// 文件系统相关系统调用
///
/// M4-fs: 按语义阶段拆分为若干私有 helper, 依次尝试并在首个命中处返回;
/// 全部未命中返回 None, 交由下一个子系统分发函数处理.
fn dispatch_fs(num: u64, args: [u64; 6]) -> Option<i64> {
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
        SYS_CLOSE, SYS_CREAT, SYS_FSTAT, SYS_LSTAT, SYS_OPEN, SYS_STAT, SYS_STATX, SYS_UTIMENSAT,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        SYS_OPEN => as_ret(crate::functions::fs::open::open_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_CLOSE => as_ret(crate::functions::fs::open::close_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        SYS_STAT => as_ret(crate::functions::fs::stat::stat_syscall(a0, a1)),
        SYS_FSTAT => as_ret(crate::functions::fs::stat::fstat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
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
        SYS_CREAT => as_ret(crate::functions::fs::open::creat_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),

        _ => return None,
    })
}

/// 文件系统操作类系统调用 (目录/权限/链接/重命名)
fn dispatch_fs_fsops(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_ACCESS, SYS_CHMOD, SYS_FCHMOD, SYS_LINK, SYS_MKDIR, SYS_READLINK, SYS_RENAME,
        SYS_RMDIR, SYS_SYMLINK, SYS_UMASK, SYS_UNLINK,
    };
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        // 文件系统操作
        SYS_MKDIR => as_ret(crate::functions::fs::mode::mkdir_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_RMDIR => as_ret(crate::functions::fs::mode::rmdir_syscall(a0)),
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
        SYS_ACCESS => as_ret(crate::functions::fs::access::access_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_UNLINK => as_ret(crate::functions::fs::access::unlink_syscall(a0)),
        SYS_RENAME => as_ret(crate::functions::fs::misc::rename_syscall(a0, a1)),
        SYS_SYMLINK => as_ret(crate::functions::fs::link::symlink_syscall(a0, a1)),
        SYS_READLINK => as_ret(crate::functions::fs::link::readlink_syscall(a0, a1, a2)),
        SYS_LINK => as_ret(crate::functions::fs::link::link_syscall(a0, a1)),

        _ => return None,
    })
}

/// `*at()` 系列与文件所有者相关系统调用
fn dispatch_fs_at(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_FACCESSAT, SYS_FACCESSAT2, SYS_FCHMODAT, SYS_FCHMODAT2, SYS_FCHOWN, SYS_FCHOWNAT,
        SYS_LINKAT, SYS_NEWFSTATAT, SYS_OPENAT, SYS_OPENAT2, SYS_READLINKAT, SYS_RENAMEAT,
        SYS_RENAMEAT2, SYS_SYMLINKAT, SYS_UNLINKAT,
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
        SYS_UNLINKAT => as_ret(crate::functions::fs::access::unlink_syscall(a1)),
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
        SYS_CHDIR, SYS_CHROOT, SYS_DUP, SYS_DUP2, SYS_DUP3, SYS_FCNTL, SYS_FDATASYNC, SYS_FSYNC,
        SYS_GETCWD, SYS_MOUNT, SYS_PIPE, SYS_PIPE2, SYS_PIVOT_ROOT, SYS_SYNC, SYS_UMOUNT2,
    };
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
        // chroot/pivot_root (T1 G7): 切换视图根, 根前缀经 resolve_user_path 生效
        SYS_CHROOT => as_ret(crate::functions::fs::path::chroot_syscall(a0)),
        SYS_PIVOT_ROOT => as_ret(crate::functions::fs::path::pivot_root_syscall(a0, a1)),

        // 文件描述符操作
        SYS_PIPE => as_ret(crate::functions::fs::io::pipe_syscall(a0)),
        SYS_PIPE2 => as_ret(crate::functions::fs::io::pipe2_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_DUP => as_ret(crate::functions::fs::io::dup_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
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
    use crate::functions::syscall::types::{
        SYS_CHOWN, SYS_FALLOCATE, SYS_FLOCK, SYS_FTRUNCATE, SYS_GETDENTS, SYS_GETDENTS64,
        SYS_IOCTL, SYS_LSEEK, SYS_POLL, SYS_PPOLL, SYS_PSELECT6, SYS_SELECT, SYS_TRUNCATE,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 文件操作
        SYS_IOCTL => crate::functions::fs::file_ops::ioctl_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        ),
        SYS_POLL => crate::functions::fs::file_ops::poll_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        ),
        // select 分发: 描述符数量 + 三组集合 + 超时值指针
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
    use crate::functions::syscall::types::{
        SYS_ALARM, SYS_CLOCK_GETTIME, SYS_GETITIMER, SYS_INOTIFY_ADD_WATCH, SYS_INOTIFY_INIT,
        SYS_INOTIFY_INIT1, SYS_INOTIFY_RM_WATCH, SYS_SETITIMER, SYS_TIME, SYS_TIMES,
    };
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        // inotify
        SYS_INOTIFY_INIT1 => crate::functions::fs::inotify::sys_inotify_init1(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        // inotify_init (T1 G5 实装): 遗留接口, 等价 inotify_init1(0)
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
        SYS_TIME => as_ret(crate::functions::fs::misc::time_syscall(a0)),
        SYS_GETITIMER => as_ret(crate::functions::fs::misc::getitimer_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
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
        EG_SNAPSHOT_CLONE, EG_SNAPSHOT_CREATE, EG_SNAPSHOT_DESTROY, EG_SNAPSHOT_ROLLBACK,
        SYS_GETXATTR, SYS_LISTXATTR, SYS_REMOVEXATTR, SYS_SETXATTR,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 扩展属性 (B09-17: EG_SETXATTR 890 → SYS_SETXATTR 188, Linux 编号空间归位)
        SYS_SETXATTR => as_ret(crate::functions::fs::xattr::setxattr_syscall(
            a0,
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            a5,
        )),
        SYS_GETXATTR => as_ret(crate::functions::fs::xattr::getxattr_syscall(
            a0,
            a1,
            a2,
            crate::functions::intcast::usize_from_u64(a3),
            a5,
        )),
        SYS_LISTXATTR => as_ret(crate::functions::fs::xattr::listxattr_syscall(
            a0,
            a1,
            crate::functions::intcast::usize_from_u64(a2),
            a4,
        )),
        SYS_REMOVEXATTR => as_ret(crate::functions::fs::xattr::removexattr_syscall(a0, a1, a4)),

        // 快照
        EG_SNAPSHOT_CREATE => as_ret(crate::functions::fs::snapshot::snapshot_create_syscall(a0)),
        EG_SNAPSHOT_DESTROY => as_ret(crate::functions::fs::snapshot::snapshot_destroy_syscall(a0)),
        EG_SNAPSHOT_ROLLBACK => as_ret(crate::functions::fs::snapshot::snapshot_rollback_syscall(
            a0,
        )),
        EG_SNAPSHOT_CLONE => as_ret(crate::functions::fs::snapshot::snapshot_clone_syscall(
            a0, a1,
        )),

        _ => return None,
    })
}

/// 进程相关系统调用
///
/// M4-proc: 按语义阶段拆分为若干私有 helper, 依次尝试并在首个命中处返回;
/// 全部未命中返回 None.
fn dispatch_proc(num: u64, args: [u64; 6]) -> Option<i64> {
    if let Some(ret) = dispatch_proc_info(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_proc_ns_signal(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_proc_sched(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_proc_lifecycle(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_proc_create(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_proc_cgroup(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_proc_misc(num, args) {
        return Some(ret);
    }
    None
}

/// 进程信息与安全属性 (pid/session 与 seccomp/prctl) 系统调用
fn dispatch_proc_info(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETPGID, SYS_GETPID, SYS_GETPPID, SYS_GETSID, SYS_GETTID, SYS_PRCTL, SYS_PRLIMIT64,
        SYS_RSEQ, SYS_SECCOMP, SYS_SET_TID_ADDRESS, SYS_SETPGID, SYS_SETSID, SYS_TCGETPGRP,
        SYS_TCSETPGRP,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // 进程信息
        SYS_GETPID => {
            crate::functions::intcast::i64_from_usize(crate::functions::proc::info::getpid_syscall())
        }
        SYS_GETPPID => crate::functions::intcast::i64_from_usize(
            crate::functions::proc::info::getppid_syscall(),
        ),
        SYS_GETPGID => as_ret(crate::functions::proc::info::getpgid_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        SYS_GETTID => {
            crate::functions::intcast::i64_from_usize(crate::functions::proc::info::gettid_syscall())
        }
        SYS_SET_TID_ADDRESS => crate::functions::proc::info::set_tid_address_syscall(a0),
        SYS_PRLIMIT64 => crate::functions::proc::sysinfo::prlimit64_syscall(
            a0.cast_signed(),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
            a3,
        ),
        SYS_RSEQ => as_ret(crate::functions::proc::rseq::rseq_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
        )),
        SYS_SETSID => crate::functions::proc::session::proc_setsid(),
        SYS_GETSID => crate::functions::proc::session::proc_getsid(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_SETPGID => crate::functions::proc::session::proc_setpgid(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        ),
        SYS_TCGETPGRP => crate::functions::proc::session::tcgetpgrp_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_TCSETPGRP => crate::functions::proc::session::tcsetpgrp_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        ),

        // seccomp / prctl (T2 批 2, syscall-followup)
        SYS_SECCOMP => crate::functions::proc::seccomp::seccomp_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        ),
        SYS_PRCTL => {
            crate::functions::proc::seccomp::prctl_syscall(a0.cast_signed(), a1, a2, a3, a4)
        }

        _ => return None,
    })
}

/// namespace/信号/线程本地存储类系统调用
fn dispatch_proc_ns_signal(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_ARCH_PRCTL, SYS_KILL, SYS_RT_SIGACTION, SYS_RT_SIGPROCMASK, SYS_SETNS, SYS_SIGALTSTACK,
        SYS_TGKILL, SYS_UNSHARE,
    };
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        // namespace (T2 批 4, syscall-followup)
        SYS_UNSHARE => crate::functions::proc::namespace::unshare_syscall(a0),
        SYS_SETNS => crate::functions::proc::namespace::setns_syscall(a0, a1),

        // 信号
        SYS_RT_SIGACTION => as_ret(crate::functions::proc::signal::rt_sigaction_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_RT_SIGPROCMASK => as_ret(crate::functions::proc::signal::rt_sigprocmask_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_KILL => as_ret(crate::functions::proc::signal::kill_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_TGKILL => as_ret(crate::functions::proc::signal::tgkill_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        // sigaltstack (分册 9 批次 3): 替代栈注册/查询, 委托 privileged TCB
        SYS_SIGALTSTACK => as_ret(crate::functions::proc::signal::sigaltstack_syscall(a0, a1)),

        // 线程本地存储 (分册 9 批次 3)
        SYS_ARCH_PRCTL => as_ret(crate::functions::proc::clone::arch_prctl_syscall(a0, a1)),

        _ => return None,
    })
}

/// 进程优先级与 CPU 亲和性系统调用
fn dispatch_proc_sched(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETPRIORITY, SYS_NICE, SYS_SCHED_GETAFFINITY, SYS_SCHED_GETATTR,
        SYS_SCHED_GETSCHEDULER, SYS_SCHED_SETAFFINITY, SYS_SCHED_SETATTR, SYS_SCHED_SETSCHEDULER,
        SYS_SETPRIORITY, SYS_SGEG_SCHED_SNAPSHOT,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // 进程优先级
        SYS_NICE => crate::functions::proc::priority::nice_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_GETPRIORITY => crate::functions::proc::priority::getpriority_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SETPRIORITY => crate::functions::proc::priority::setpriority_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        ),

        // CPU 亲和性
        SYS_SCHED_SETAFFINITY => crate::functions::proc::affinity::sched_setaffinity_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        ),
        SYS_SCHED_GETAFFINITY => crate::functions::proc::affinity::sched_getaffinity_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        ),

        // 调度策略与属性 (E-06 / D9③)
        SYS_SCHED_SETSCHEDULER => crate::functions::proc::sched_attr::sched_setscheduler_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        ),
        SYS_SCHED_GETSCHEDULER => crate::functions::proc::sched_attr::sched_getscheduler_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_SCHED_SETATTR => crate::functions::proc::sched_attr::sched_setattr_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
        ),
        SYS_SCHED_GETATTR => crate::functions::proc::sched_attr::sched_getattr_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
        ),

        // EEVDF 运行期观测快照 (K-07b 批3, SGEG 私有): 只读账目走串口导出
        SYS_SGEG_SCHED_SNAPSHOT => crate::functions::proc::sched::sched_snapshot_syscall(),

        _ => return None,
    })
}

/// 进程生命周期/系统信息/时钟相关系统调用
fn dispatch_proc_lifecycle(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_ADJTIMEX, SYS_CLOCK_NANOSLEEP, SYS_CLOCK_SETTIME, SYS_EXECVE, SYS_EXECVEAT, SYS_EXIT,
        SYS_EXIT_GROUP, SYS_FORK, SYS_GETRLIMIT, SYS_GETRUSAGE, SYS_GETTIMEOFDAY, SYS_NANOSLEEP,
        SYS_SCHED_YIELD, SYS_SETRLIMIT, SYS_SETTIMEOFDAY, SYS_SYSINFO, SYS_UNAME,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // 进程生命周期
        SYS_FORK => crate::functions::proc::lifecycle::fork_syscall(),
        // execve: 进程替换 (path/argv 为用户指针, envp 当前忽略)
        SYS_EXECVE => as_ret(crate::functions::proc::exec::execve_syscall(a0, a1, a2)),
        // execveat (T1 G7): execve 的目录 fd 相对版本 (仅 AT_FDCWD)
        SYS_EXECVEAT => as_ret(crate::functions::proc::exec::execveat_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            a3,
            crate::functions::intcast::low_i32_from_u64(a4),
        )),
        SYS_EXIT => crate::functions::proc::lifecycle::exit_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_EXIT_GROUP => crate::functions::proc::lifecycle::exit_group_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_SCHED_YIELD => crate::functions::proc::lifecycle::sched_yield_syscall(),

        // 系统信息
        SYS_GETRUSAGE => crate::functions::proc::sysinfo::getrusage_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        ),
        SYS_SYSINFO => crate::functions::proc::sysinfo::sysinfo_syscall(a0),
        SYS_GETRLIMIT => crate::functions::proc::sysinfo::getrlimit_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        ),
        SYS_SETRLIMIT => crate::functions::proc::sysinfo::setrlimit_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        ),
        SYS_UNAME => as_ret(crate::functions::proc::info::uname_syscall(a0)),
        SYS_GETTIMEOFDAY => as_ret(crate::functions::timer::clock::gettimeofday_syscall(a0)),
        // T1 G6: 时间组 — 墙钟设置 / 时钟调整 / 带时钟源的睡眠
        SYS_SETTIMEOFDAY => as_ret(crate::functions::timer::clock::settimeofday_syscall(a0, a1)),
        SYS_CLOCK_SETTIME => as_ret(crate::functions::timer::clock::clock_settime_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
        SYS_ADJTIMEX => crate::functions::timer::clock::adjtimex_syscall(a0),
        SYS_CLOCK_NANOSLEEP => as_ret(crate::functions::timer::clock::clock_nanosleep_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
            a3,
        )),

        // 定时器
        SYS_NANOSLEEP => as_ret(crate::functions::timer::sleep::nanosleep_syscall(a0, a1)),

        _ => return None,
    })
}

/// clone3 `struct clone_args` 的基础 8 字段（前 64 字节）。
#[derive(Copy, Clone, Default)]
struct CloneArgs {
    flags: u64,
    pidfd: u64,
    child_tid: u64,
    parent_tid: u64,
    exit_signal: u64,
    stack: u64,
    stack_size: u64,
    tls: u64,
}

/// 按 `size` 分级读取 clone3 参数；扩展字段只读到已定义上限（88 字节）。
///
/// `size < 64` 拒绝；`set_tid`/`set_tid_size`/`cgroup` 当前无内核语义，
/// 解析后由调用方显式 `ENOSYS`。
fn read_clone3_args(arg: u64, size: u64) -> Result<CloneArgs, Errno> {
    if size < 64 {
        return Err(Errno::Einval);
    }
    let mut base = CloneArgs::default();
    if !crate::privileged::syscall::api::read_struct_from_user(arg, &mut base) {
        return Err(Errno::Efault);
    }

    let mut set_tid = 0u64;
    let mut set_tid_size = 0u64;
    let mut cgroup = 0u64;
    if size >= 72 {
        let addr = arg.checked_add(64).ok_or(Errno::Efault)?;
        set_tid = crate::privileged::syscall::api::read_u64_from_user(addr).ok_or(Errno::Efault)?;
    }
    if size >= 80 {
        let addr = arg.checked_add(72).ok_or(Errno::Efault)?;
        set_tid_size =
            crate::privileged::syscall::api::read_u64_from_user(addr).ok_or(Errno::Efault)?;
    }
    if size >= 88 {
        let addr = arg.checked_add(80).ok_or(Errno::Efault)?;
        cgroup = crate::privileged::syscall::api::read_u64_from_user(addr).ok_or(Errno::Efault)?;
    }
    if set_tid != 0 || set_tid_size != 0 {
        return Err(Errno::Enosys);
    }
    if cgroup != 0 || base.flags & crate::functions::syscall::types::CLONE_INTO_CGROUP != 0 {
        return Err(Errno::Enosys);
    }
    Ok(base)
}

/// 进程创建/等待与 robust list 系统调用
/// 还原旧式 `clone` 第 4/5 个架构参数的槽位顺序.
///
/// aarch64 旧式 ABI 顺序为 `(标志, 栈, 父 TID 槽, TLS 基址, 子 TID 槽)`,
/// x86_64 为 `(标志, 栈, 父 TID 槽, 子 TID 槽, TLS 基址)`. musl 的 aarch64
/// `__clone` 把 TLS 放 x3、ctid 放 x4; 若统一按 x86 顺序解释, 会把 ctid
/// 指针当成 TLS 基址写进 `TPIDR_EL0`, 子线程首次访问 TSD 即空指针翻译故障.
#[must_use]
fn legacy_clone_tid_tls(a3: u64, a4: u64) -> (u64, u64) {
    #[cfg(target_arch = "aarch64")]
    {
        (a4, a3)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        (a3, a4)
    }
}

fn dispatch_proc_create(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_CLONE, SYS_CLONE3, SYS_GET_ROBUST_LIST, SYS_SET_ROBUST_LIST, SYS_WAIT4, SYS_WAITID,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // 进程创建/等待
        SYS_CLONE => {
            // clone3 专属的高级标志不能经 legacy clone 静默丢弃；当前无
            // pidfd/cgroup 语义，显式拒绝，避免“成功创建但参数被忽略”。
            if a0 & crate::functions::syscall::types::CLONE_PIDFD != 0
                || a0 & crate::functions::syscall::types::CLONE_INTO_CGROUP != 0
            {
                return Some(Errno::Einval.as_ret());
            }
            let signal = a0 & 0xff;
            let (child_tidptr, tls) = legacy_clone_tid_tls(a3, a4);
            as_ret(crate::functions::proc::clone::clone_syscall(
                a0,
                a1,
                a2,
                child_tidptr,
                tls,
                signal,
            ))
        }
        SYS_CLONE3 => {
            // clone3(2): `a0` 指向用户 `struct clone_args`，`a1` 为 size。
            let base = match read_clone3_args(a0, a1) {
                Ok(base) => base,
                Err(errno) => return Some(errno.as_ret()),
            };

            // CLONE_PIDFD: 在创建子进程前验证写回地址，避免“子进程已创建但
            // 参数非法”。fd 的实际安装留在子进程创建成功之后。
            let pidfd_requested = base.flags & crate::functions::syscall::types::CLONE_PIDFD != 0;
            if pidfd_requested {
                if base.pidfd == 0 {
                    return Some(Errno::Einval.as_ret());
                }
                if !crate::privileged::syscall::api::validate_user_buf(base.pidfd, 4) {
                    return Some(Errno::Efault.as_ret());
                }
            }

            // clone3 的 `stack` 是栈底、`stack_size` 是大小；clone(2) 的
            // `child_stack` 是初始 RSP（栈顶）。栈底直接当 RSP 会让 glibc
            // pthread 首次压栈落进 guard page，pthread_create 只能退回 clone(2)。
            let child_stack = match crate::functions::proc::clone::clone3_stack_top(
                base.stack,
                base.stack_size,
            ) {
                Ok(top) => top,
                Err(errno) => return Some(errno.as_ret()),
            };
            // clone3 带 CLONE_VM 时必须有显式栈；不能像 fork 一样继承父栈。
            if base.flags & crate::functions::syscall::types::CLONE_VM != 0 && child_stack == 0 {
                return Some(Errno::Einval.as_ret());
            }
            let child = match crate::functions::proc::clone::clone_syscall(
                base.flags,
                child_stack,
                base.parent_tid,
                base.child_tid,
                base.tls,
                base.exit_signal,
            ) {
                Ok(child) => child,
                Err(errno) => return Some(errno.as_ret()),
            };

            if pidfd_requested {
                let fd = match crate::functions::proc::pidfd::pidfd_open(
                    crate::functions::intcast::low_u32_from_usize(child),
                    0,
                ) {
                    Ok(fd) => fd,
                    Err(errno) => return Some(errno.as_ret()),
                };
                // clone3 返回的 pidfd 带 close-on-exec (Linux 语义).
                let _ = crate::privileged::proc::with_current_fd_table(|t| {
                    t.set_cloexec(fd, true);
                });
                let fd_i32 = crate::functions::intcast::low_i32_from_usize(fd);
                if !crate::privileged::syscall::api::write_struct_to_user(base.pidfd, &fd_i32) {
                    // 写回失败只可能发生在验证后地址被并发解映射；关闭已安装的
                    // pidfd，避免描述符泄漏。子进程本身保持已创建状态。
                    let _ = crate::functions::fs::vfs_close_safe(
                        crate::functions::intcast::low_u32_from_usize(fd),
                    );
                    return Some(Errno::Efault.as_ret());
                }
            }

            crate::functions::intcast::i64_from_usize(child)
        }
        SYS_WAIT4 => as_ret(crate::functions::proc::wait4::wait4_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_WAITID => as_ret(crate::functions::proc::wait4::waitid_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_SET_ROBUST_LIST => as_ret(crate::functions::proc::clone::set_robust_list_syscall(
            a0, a1,
        )),
        SYS_GET_ROBUST_LIST => as_ret(crate::functions::proc::clone::get_robust_list_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),

        _ => return None,
    })
}

/// cgroup 资源控制与统计系统调用
///
/// P-09.2: 五个 `EG_CGROUP_*` 的参数解释与返回码策略在
/// `functions::proc::cgroup`；privileged 只保留层级/成员/控制器状态。
fn dispatch_proc_cgroup(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        EG_CGROUP_ATTACH, EG_CGROUP_CREATE, EG_CGROUP_DESTROY, EG_CGROUP_GET_STAT,
        EG_CGROUP_SET_LIMIT,
    };
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        EG_CGROUP_CREATE => crate::functions::proc::cgroup::sys_cgroup_create(a0, a1, a2),
        EG_CGROUP_DESTROY => crate::functions::proc::cgroup::sys_cgroup_destroy(a0),
        EG_CGROUP_ATTACH => crate::functions::proc::cgroup::sys_cgroup_attach(a0, a1),
        EG_CGROUP_SET_LIMIT => crate::functions::proc::cgroup::sys_cgroup_set_limit(a0, a1, a2),
        EG_CGROUP_GET_STAT => crate::functions::proc::cgroup::sys_cgroup_get_stat(a0, a1),
        _ => return None,
    })
}

/// 进程杂项系统调用 (`reboot/hostname/memfd/process_vm/pidfd`)
fn dispatch_proc_misc(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_MEMFD_CREATE, SYS_PIDFD_GETFD, SYS_PIDFD_OPEN, SYS_PIDFD_SEND_SIGNAL,
        SYS_PROCESS_VM_READV, SYS_PROCESS_VM_WRITEV, SYS_REBOOT, SYS_SETDOMAINNAME,
        SYS_SETHOSTNAME,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 系统信息
        SYS_REBOOT => crate::functions::proc::sysinfo::reboot_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_SETHOSTNAME => crate::functions::proc::sysinfo::sethostname_syscall(a0, a1),
        // setdomainname (T1 G7): 与 sethostname 同构, 写入当前进程 UTS namespace
        SYS_SETDOMAINNAME => crate::functions::proc::sysinfo::setdomainname_syscall(a0, a1),

        // memfd
        SYS_MEMFD_CREATE => as_ret(crate::functions::proc::memfd::memfd_create_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        )),

        // process_vm (T1 G2): 跨进程用户内存向量读写
        SYS_PROCESS_VM_READV => as_ret(
            crate::functions::proc::process_vm::process_vm_readv_syscall(
                crate::functions::intcast::low_i32_from_u64(a0),
                a1,
                a2,
                a3,
                a4,
                a5,
            ),
        ),
        SYS_PROCESS_VM_WRITEV => as_ret(
            crate::functions::proc::process_vm::process_vm_writev_syscall(
                crate::functions::intcast::low_i32_from_u64(a0),
                a1,
                a2,
                a3,
                a4,
                a5,
            ),
        ),

        // pidfd
        SYS_PIDFD_OPEN => as_ret(crate::functions::proc::pidfd::pidfd_open(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_PIDFD_SEND_SIGNAL => as_ret(crate::functions::proc::pidfd::pidfd_send_signal(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
            crate::functions::intcast::low_u32_from_u64(a3),
        )),
        SYS_PIDFD_GETFD => as_ret(crate::functions::proc::pidfd::pidfd_getfd(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_u32_from_u64(a2),
        )),

        _ => return None,
    })
}

/// 网络相关系统调用
///
/// M4-net: 前段 (连接/收发 UDS 单条消息) 与后段 (批量收发/套接字选项/地址查询)
/// 各自由私有 helper 承担, 全部未命中返回 None.
fn dispatch_net(num: u64, args: [u64; 6]) -> Option<i64> {
    if let Some(ret) = dispatch_net_socket(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_net_msg(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_net_policy(num, args) {
        return Some(ret);
    }
    #[cfg(not(feature = "kernel_test"))]
    if let Some(ret) = dispatch_net_dns(num, args) {
        return Some(ret);
    }
    #[cfg(not(feature = "kernel_test"))]
    if let Some(ret) = dispatch_net_dhcpv6(num, args) {
        return Some(ret);
    }
    None
}

/// 路由表 / Netfilter 策略系统调用 — P-05 从 privileged dispatch 迁入.
///
/// 这些分支只做参数解码与纯安全策略 (路由表 CRUD/CIDR、规则链管理),
/// smoltcp 路由同步仍经 `privileged::net::route` 的机制薄层。
fn dispatch_net_policy(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        EG_NF_ADD_RULE, EG_NF_DEL_RULE, EG_ROUTE_ADD, EG_ROUTE_DEL, EG_ROUTE_QUERY,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        EG_ROUTE_ADD => crate::functions::net::route::sys_route_add(a0, a1, a2),
        EG_ROUTE_DEL => crate::functions::net::route::sys_route_del(a0, a1, a2),
        EG_ROUTE_QUERY => crate::functions::net::route::sys_route_query(a0),
        EG_NF_ADD_RULE => crate::functions::net::netfilter::sys_nf_add_rule(a0, a1, a2, a3, a4, a5),
        EG_NF_DEL_RULE => crate::functions::net::netfilter::sys_nf_del_rule(a0, a1),
        _ => return None,
    })
}

/// 网络地址解析 (DNS) 系统调用 — `EG_GETADDRINFO` (DNS 双栈 E1)
///
/// `kernel_test` 下 `dns_resolve` 被 cfg 过滤 (无真实网络), 故本 helper 同步 gate.
#[cfg(not(feature = "kernel_test"))]
fn dispatch_net_dns(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::EG_GETADDRINFO;
    let [a0, a1, a2, _, _, _] = args;
    Some(match num {
        EG_GETADDRINFO => as_ret(crate::functions::net::syscall::getaddrinfo_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        )),
        _ => return None,
    })
}

/// `DHCPv6` 运行时策略配置系统调用 — `EG_DHCPV6_SET_POLICY` / `EG_DHCPV6_GET_POLICY` (#298)
///
/// `kernel_test` 下 `dhcpv6::driver` 被 cfg 过滤 (依赖 privileged `Dhcpv6PollCtx`),
/// 故本 helper 同步 gate. 单指针参数 (`policy_ptr`), 配置读写与校验在 functions 代理层.
#[cfg(not(feature = "kernel_test"))]
fn dispatch_net_dhcpv6(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{EG_DHCPV6_GET_POLICY, EG_DHCPV6_SET_POLICY};
    let [a0, _, _, _, _, _] = args;
    Some(match num {
        EG_DHCPV6_SET_POLICY => as_ret(crate::functions::net::syscall::dhcpv6_set_policy_syscall(
            a0,
        )),
        EG_DHCPV6_GET_POLICY => as_ret(crate::functions::net::syscall::dhcpv6_get_policy_syscall(
            a0,
        )),
        _ => return None,
    })
}

/// 套接字创建/连接/单条消息收发系统调用
fn dispatch_net_socket(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_ACCEPT, SYS_ACCEPT4, SYS_BIND, SYS_CONNECT, SYS_LISTEN, SYS_RECVFROM, SYS_RECVMSG,
        SYS_SENDMSG, SYS_SENDTO, SYS_SHUTDOWN, SYS_SOCKET,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        SYS_SOCKET => as_ret(crate::functions::net::syscall::socket_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_CONNECT => as_ret(crate::functions::net::syscall::connect_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        SYS_ACCEPT => as_ret(crate::functions::net::syscall::accept_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_ACCEPT4 => as_ret(crate::functions::net::syscall::accept4_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_SENDTO => as_ret(crate::functions::net::syscall::sendto_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            a4,
            crate::functions::intcast::low_u32_from_u64(a5),
        )),
        SYS_RECVFROM => as_ret(crate::functions::net::syscall::recvfrom_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            a4,
            a5,
        )),
        SYS_SHUTDOWN => as_ret(crate::functions::net::syscall::shutdown_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_BIND => as_ret(crate::functions::net::syscall::bind_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        SYS_LISTEN => as_ret(crate::functions::net::syscall::listen_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_SENDMSG => as_ret(crate::functions::net::syscall::sendmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_RECVMSG => as_ret(crate::functions::net::syscall::recvmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),

        _ => return None,
    })
}

/// 批量收发/套接字选项/地址查询系统调用
fn dispatch_net_msg(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETPEERNAME, SYS_GETSOCKNAME, SYS_GETSOCKOPT, SYS_RECVMMSG, SYS_SENDMMSG,
        SYS_SETSOCKOPT, SYS_SOCKETPAIR,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // recvmmsg/sendmmsg/socketpair (T1 G3 实装): UDS 分流在 functions 层
        SYS_RECVMMSG => as_ret(crate::functions::net::syscall::recvmmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
            a4,
        )),
        SYS_SENDMMSG => as_ret(crate::functions::net::syscall::sendmmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
        )),
        SYS_SOCKETPAIR => as_ret(crate::functions::net::syscall::socketpair_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
        )),
        SYS_SETSOCKOPT => as_ret(crate::functions::net::syscall::setsockopt_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            crate::functions::intcast::low_u32_from_u64(a4),
        )),
        SYS_GETSOCKOPT => as_ret(crate::functions::net::syscall::getsockopt_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            a4,
        )),
        SYS_GETSOCKNAME => as_ret(crate::functions::net::syscall::getsockname_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_GETPEERNAME => as_ret(crate::functions::net::syscall::getpeername_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),

        _ => return None,
    })
}

/// 内存管理相关系统调用
fn dispatch_mm(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_BRK, SYS_GET_MEMPOLICY, SYS_GETCPU, SYS_MADVISE, SYS_MBIND, SYS_MIGRATE_PAGES,
        SYS_MINCORE, SYS_MLOCK, SYS_MLOCKALL, SYS_MMAP, SYS_MPROTECT, SYS_MREMAP, SYS_MSYNC,
        SYS_MUNLOCK, SYS_MUNLOCKALL, SYS_MUNMAP, SYS_SET_MEMPOLICY, SYS_USERFAULTFD,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 基础内存管理
        SYS_MPROTECT => as_ret(crate::functions::mm::mprotect::mprotect_syscall(
            a0,
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_BRK => as_ret(crate::functions::mm::brk::brk_syscall(a0)),

        // mmap 系列
        SYS_MMAP => crate::functions::mm::mmap::mmap_syscall_entry(
            a0,
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            crate::functions::intcast::low_i32_from_u64(a4),
            a5,
        ),
        SYS_MUNMAP => crate::functions::mm::mmap::munmap_syscall_entry(a0, a1),
        SYS_MSYNC => crate::functions::mm::mmap::msync_syscall_entry(a0, a1, a2),
        SYS_MREMAP => {
            // mremap (DECISION-J 第十八批: 自 privileged dispatch 迁入, 策略主体本就在 functions)
            use crate::privileged::mm::vma_get_current_mm;
            match vma_get_current_mm() {
                Some(mm) => match i32::try_from(a3) {
                    Ok(flags) => {
                        match crate::functions::mm::mremap::mremap_syscall(mm, a0, a1, a2, flags) {
                            Ok(addr) => crate::functions::intcast::i64_from_usize(addr),
                            Err(e) => e.as_ret(),
                        }
                    }
                    Err(_) => Errno::Einval.as_ret(),
                },
                None => -1,
            }
        }

        // 内存建议与锁定
        SYS_MADVISE => crate::functions::mm::madvise_mlock::sys_madvise(a0, a1, a2),
        SYS_MLOCK => crate::functions::mm::madvise_mlock::sys_mlock(a0, a1),
        SYS_MUNLOCK => crate::functions::mm::madvise_mlock::sys_munlock(a0, a1),
        SYS_MLOCKALL => crate::functions::mm::madvise_mlock::sys_mlockall(a0),
        SYS_MUNLOCKALL => crate::functions::mm::madvise_mlock::sys_munlockall(),
        SYS_MINCORE => crate::functions::mm::madvise_mlock::sys_mincore(a0, a1, a2),

        // NUMA
        // mbind (T1 G4 实装): 地址范围级 NUMA 策略 (VMA 级落地)
        SYS_MBIND => crate::functions::mm::numa::mbind_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            a3,
            a4,
            crate::functions::intcast::low_u32_from_u64(a5),
        ),
        SYS_GET_MEMPOLICY => crate::functions::mm::numa::sys_get_mempolicy(a0, a1, a2, a3, a4),
        SYS_SET_MEMPOLICY => crate::functions::mm::numa::sys_set_mempolicy(a0, a1, a2),
        SYS_MIGRATE_PAGES => crate::functions::mm::numa::sys_migrate_pages(a0, a1, a2, a3),
        SYS_GETCPU => crate::functions::mm::numa::sys_getcpu(a0, a1, a2),

        // userfaultfd (T1 G4 实装): 用户态缺页处理 fd (ioctl/read 由 fd 路由分发)
        SYS_USERFAULTFD => crate::functions::fs::uffd::userfaultfd_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        ),

        _ => return None,
    })
}

/// 同步原语相关系统调用
fn dispatch_sync(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_EPOLL_CREATE, SYS_EPOLL_CREATE1, SYS_EPOLL_CTL, SYS_EPOLL_PWAIT, SYS_EPOLL_PWAIT2,
        SYS_EPOLL_WAIT, SYS_EVENTFD, SYS_EVENTFD2, SYS_FUTEX, SYS_SIGNALFD, SYS_SIGNALFD4,
        SYS_TIMERFD_CREATE, SYS_TIMERFD_GETTIME, SYS_TIMERFD_SETTIME,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // futex
        SYS_FUTEX => {
            match crate::functions::sync::futex::futex_syscall(
                a0,
                crate::functions::intcast::low_i32_from_u64(a1),
                crate::functions::intcast::low_i32_from_u64(a2),
                a3,
                crate::functions::intcast::low_u32_from_u64(a4),
            ) {
                Ok(
                    crate::functions::sync::futex::FutexResult::Woken
                    | crate::functions::sync::futex::FutexResult::Pending,
                ) => 0,
                Ok(crate::functions::sync::futex::FutexResult::WokenCount(n)) => i64::from(n),
                Ok(crate::functions::sync::futex::FutexResult::Requeued { woken, .. }) => {
                    i64::from(woken)
                }
                Err(e) => e.as_ret(),
            }
        }

        // epoll: `epoll_create(size)` 的 size 仅需 > 0; `epoll_create1(flags)`
        // 的 flags 目前只支持 0 (EPOLL_CLOEXEC 未接线), 不能拿 flags 当 size.
        SYS_EPOLL_CREATE => as_ret(crate::functions::sync::epoll::epoll_create_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        )),
        SYS_EPOLL_CREATE1 => {
            if crate::functions::intcast::low_i32_from_u64(a0) == 0 {
                as_ret(crate::functions::sync::epoll::epoll_create_syscall(1))
            } else {
                Errno::Einval.as_ret()
            }
        }
        SYS_EPOLL_CTL => as_ret(crate::functions::sync::epoll::epoll_ctl_syscall(
            a0.cast_signed(),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
        )),
        SYS_EPOLL_WAIT => as_ret(crate::functions::sync::epoll::epoll_wait_syscall(
            a0.cast_signed(),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        // epoll_pwait (T1 G5 实装): epoll_wait + 临时信号屏蔽字 (a4/a5)
        SYS_EPOLL_PWAIT => as_ret(crate::functions::sync::epoll::epoll_pwait_syscall(
            a0.cast_signed(),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            a4,
            a5,
        )),
        SYS_EPOLL_PWAIT2 => as_ret(crate::functions::sync::epoll::epoll_pwait2_syscall(
            a0.cast_signed(),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            a4,
            a5,
        )),

        // eventfd
        SYS_EVENTFD | SYS_EVENTFD2 => as_ret(crate::functions::fs::eventfd::eventfd_syscall(
            a0,
            crate::functions::intcast::low_i32_from_u64(a1),
        )),

        // signalfd
        SYS_SIGNALFD | SYS_SIGNALFD4 => as_ret(crate::functions::fs::signalfd::signalfd_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),

        // timerfd
        SYS_TIMERFD_CREATE => as_ret(crate::functions::fs::timerfd::timerfd_create_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_TIMERFD_SETTIME => as_ret(crate::functions::fs::timerfd::timerfd_settime_syscall(
            i64::from(crate::functions::intcast::low_i32_from_u64(a0)),
            crate::functions::intcast::low_i32_from_u64(a1),
            a2,
            a3,
        )),
        SYS_TIMERFD_GETTIME => as_ret(crate::functions::fs::timerfd::timerfd_gettime_syscall(
            i64::from(crate::functions::intcast::low_i32_from_u64(a0)),
            a1,
        )),

        _ => return None,
    })
}

/// SGEG 私有系统调用
///
/// M4-sgeg: 按凭证/认证/系统信息/存储设备四段拆分为私有 helper,
/// 依次尝试并在首个命中处返回; 全部未命中返回 None.
fn dispatch_sgeg(num: u64, args: [u64; 6]) -> Option<i64> {
    if let Some(ret) = dispatch_sgeg_cred(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_sgeg_auth(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_sgeg_info(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_sgeg_storage(num, args) {
        return Some(ret);
    }
    None
}

/// 凭证 (UID/GID) 相关系统调用
fn dispatch_sgeg_cred(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETEGID, SYS_GETEUID, SYS_GETGID, SYS_GETUID, SYS_SETEGID, SYS_SETEUID, SYS_SETGID,
        SYS_SETREGID, SYS_SETREUID, SYS_SETUID,
    };
    let [a0, a1, _a2, _a3, _a4, _a5] = args;

    Some(match num {
        // 凭证 - UID/GID
        SYS_GETUID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::getuid_syscall())
        }
        SYS_GETGID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::getgid_syscall())
        }
        SYS_SETUID => as_ret(crate::functions::sgeg::uid::setuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_SETGID => as_ret(crate::functions::sgeg::uid::setgid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_GETEUID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::geteuid_syscall())
        }
        SYS_GETEGID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::getegid_syscall())
        }
        SYS_SETEUID => as_ret(crate::functions::sgeg::uid::seteuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_SETEGID => as_ret(crate::functions::sgeg::uid::setegid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_SETREUID => as_ret(crate::functions::sgeg::uid::setreuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_SETREGID => as_ret(crate::functions::sgeg::uid::setregid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        )),

        _ => return None,
    })
}

/// SGEG 认证/能力/域门控系统调用
fn dispatch_sgeg_auth(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_CAPGET, SYS_CAPSET, SYS_SGEG_CHANGE_PASSWORD, SYS_SGEG_CHECK_CAP,
        SYS_SGEG_CREATE_FIRST, SYS_SGEG_CREATE_IDENTITY, SYS_SGEG_DELETE_IDENTITY,
        SYS_SGEG_GET_CAPS, SYS_SGEG_GET_DOMAIN_FLAGS, SYS_SGEG_GET_PWM, SYS_SGEG_GRANT,
        SYS_SGEG_IDENTITY_INFO, SYS_SGEG_LOGIN, SYS_SGEG_LOGOUT, SYS_SGEG_REVOKE,
        SYS_SGEG_SET_DOMAIN_FLAGS, SYS_SGEG_SET_PWM, SYS_SGEG_VERIFY_PASSWORD,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // SGEG 认证
        SYS_SGEG_LOGIN => crate::functions::sgeg::auth::auth_login_syscall(a0, a1),
        SYS_SGEG_LOGOUT => crate::functions::sgeg::auth::auth_logout_syscall(),
        SYS_SGEG_CREATE_IDENTITY => crate::functions::sgeg::auth::auth_create_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u8_from_u64(a2),
        ),
        SYS_SGEG_DELETE_IDENTITY => crate::functions::sgeg::auth::auth_delete_syscall(a0),
        SYS_SGEG_IDENTITY_INFO => crate::functions::sgeg::auth::auth_info_syscall(a0),
        SYS_SGEG_CHANGE_PASSWORD => crate::functions::sgeg::auth::auth_changepw_syscall(a0, a1),
        SYS_SGEG_VERIFY_PASSWORD => crate::functions::sgeg::auth::auth_verify_syscall(a0),
        SYS_SGEG_CREATE_FIRST => crate::functions::sgeg::auth::auth_create_first_syscall(a0),
        SYS_SGEG_GRANT => crate::functions::sgeg::auth::auth_grant_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u16_from_u64(a2),
            a3,
        ),
        SYS_SGEG_REVOKE => crate::functions::sgeg::auth::auth_revoke_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u16_from_u64(a2),
            a3,
        ),
        SYS_SGEG_CHECK_CAP => crate::functions::sgeg::auth::auth_check_cap_syscall(
            a0,
            crate::functions::intcast::low_u16_from_u64(a1),
            a2,
        ),
        SYS_SGEG_GET_CAPS => crate::functions::sgeg::auth::auth_get_caps_syscall(
            a0,
            crate::functions::intcast::low_u16_from_u64(a1),
        ),
        SYS_SGEG_GET_PWM => crate::functions::sgeg::auth::pwm_get_syscall(),
        SYS_SGEG_SET_PWM => crate::functions::sgeg::auth::pwm_set_syscall(a0),

        // 分册 9 批次 4: 域级行为门控 (DomainFlags) — 查询/设置当前进程
        SYS_SGEG_GET_DOMAIN_FLAGS => crate::functions::sgeg::domain::domain_flags_get_syscall(),
        SYS_SGEG_SET_DOMAIN_FLAGS => crate::functions::sgeg::domain::domain_flags_set_syscall(a0),

        // Linux capability ABI 映射 (分册 9 批次 3): 导出/写回 SYSTEM 域能力
        SYS_CAPGET => crate::functions::sgeg::auth::capget_syscall(a0, a1),
        SYS_CAPSET => crate::functions::sgeg::auth::capset_syscall(a0, a1),

        _ => return None,
    })
}

/// SGEG 系统信息与进程管理类系统调用
fn dispatch_sgeg_info(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_SGEG_BOOT_CHECK, SYS_SGEG_GETHOSTNAME, SYS_SGEG_PROC_CPUTIME, SYS_SGEG_PROC_LIST,
        SYS_SGEG_PROC_SETPRI, SYS_SGEG_PROC_SLEEP, SYS_SGEG_REBOOT, SYS_SGEG_SETHOSTNAME,
    };
    let [a0, a1, _a2, _a3, _a4, _a5] = args;

    Some(match num {
        // SGEG 系统信息
        SYS_SGEG_GETHOSTNAME => crate::functions::proc::sysinfo::gethostname_syscall(a0, a1),
        SYS_SGEG_SETHOSTNAME => crate::functions::proc::sysinfo::sethostname_syscall(a0, a1),
        SYS_SGEG_BOOT_CHECK => crate::functions::proc::sysinfo::boot_check_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_SGEG_PROC_LIST => crate::functions::proc::proc_mgmt::proc_list_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SGEG_PROC_SETPRI => crate::functions::proc::proc_mgmt::proc_setpri_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SGEG_PROC_CPUTIME => crate::functions::proc::proc_mgmt::sgeg_proc_cputime_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        ),
        SYS_SGEG_PROC_SLEEP => {
            // 单位约定: 输入为毫秒 (SGEG 策略), 底层 nanosleep 为纳秒.
            const MS_TO_NS: u64 = 1_000_000;
            let ns = a0 * MS_TO_NS;
            as_ret(crate::functions::timer::sleep::nanosleep_syscall(ns, a1))
        }
        SYS_SGEG_REBOOT => crate::functions::proc::sysinfo::reboot_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),

        _ => return None,
    })
}

/// SGEG 存储设备管理与格式化系统调用
fn dispatch_sgeg_storage(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_SGEG_DISK_FORMAT, SYS_SGEG_DISK_INFO, SYS_SGEG_DISK_LIST, SYS_SGEG_DISK_PARTITION,
        SYS_SGEG_FAT_FORMAT, SYS_SGEG_HOTPLUG_STATUS,
    };
    // SYS_SGEG_DISK_INSTALL 仅 x86_64 (非 kernel_test) 或 kernel_test 模式使用
    // (aarch64 生产构建走 `_ =>` 兜底 ENOSYS, 与迁移前 privileged cfg 语义一致)
    #[cfg(any(feature = "kernel_test", target_arch = "x86_64"))]
    use crate::functions::syscall::types::SYS_SGEG_DISK_INSTALL;
    let [a0, a1, _a2, _a3, _a4, _a5] = args;

    Some(match num {
        // 存储设备
        SYS_SGEG_DISK_LIST => as_ret(crate::functions::sgeg::storage::disk::disk_list(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_SGEG_DISK_INFO => {
            match crate::functions::sgeg::storage::disk::disk_info(
                crate::functions::intcast::low_u32_from_u64(a0),
                a1,
            ) {
                Ok(()) => 0,
                Err(e) => e.as_ret(),
            }
        }
        SYS_SGEG_DISK_FORMAT => {
            match crate::functions::sgeg::storage::disk::disk_format(
                crate::functions::intcast::low_u32_from_u64(a0),
                a1,
            ) {
                Ok(()) => 0,
                Err(e) => e.as_ret(),
            }
        }
        SYS_SGEG_DISK_PARTITION => {
            match crate::functions::sgeg::storage::disk::disk_partition(
                crate::functions::intcast::low_u32_from_u64(a0),
                a1,
            ) {
                Ok(()) => 0,
                Err(e) => e.as_ret(),
            }
        }
        // T2 批 5: 引导安装 / 热插拔状态 自 privileged 回退层迁移
        // (委托 privileged 机制 sys_boot_install / sys_hotplug_status)
        #[cfg(all(not(feature = "kernel_test"), target_arch = "x86_64"))]
        SYS_SGEG_DISK_INSTALL => crate::functions::sgeg::storage::disk::boot_install_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        ),
        #[cfg(feature = "kernel_test")]
        SYS_SGEG_DISK_INSTALL => Errno::Enosys.as_ret(),
        SYS_SGEG_HOTPLUG_STATUS => crate::functions::sgeg::storage::disk::hotplug_status_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SGEG_FAT_FORMAT => match crate::functions::sgeg::storage::disk::fat_format(
            crate::functions::intcast::low_u32_from_u64(a0),
        ) {
            Ok(()) => 0,
            Err(e) => e.as_ret(),
        },

        _ => return None,
    })
}

/// B-04.2 诊断: 取最后一块 AHCI 盘及其注册名.
#[cfg(feature = "ahci-wake")]
fn ahci_diag_last() -> Option<(u8, &'static str)> {
    let mut target = None;
    for drive in 0..8u8 {
        if let Some(name) = crate::privileged::egdf::egdf_blk_name(drive) {
            if name.starts_with("ahci") {
                target = Some((drive, name));
            }
        }
    }
    target
}

/// B-04.2 诊断: 取最后两块 AHCI 盘; 不足两块返回 `None`.
#[cfg(feature = "ahci-wake-fault")]
fn ahci_diag_last_two() -> Option<(u8, u8)> {
    let mut disks = [0u8; 8];
    let mut count = 0usize;
    for drive in 0..8u8 {
        if let Some(name) = crate::privileged::egdf::egdf_blk_name(drive) {
            if name.starts_with("ahci") && count < disks.len() {
                disks[count] = drive;
                count += 1;
            }
        }
    }
    (count >= 2).then(|| (disks[count - 2], disks[count - 1]))
}

/// B-04.2 诊断: 用户上下文对最后一块 AHCI 盘做 `count` 次单扇区读.
#[cfg(feature = "ahci-wake")]
fn ahci_diag_wake(count: u32) -> i64 {
    crate::slog_info!(Driver, "[AHCI-QD] wake syscall count={}", count);
    let Some((drive, name)) = ahci_diag_last() else {
        return 0;
    };
    crate::slog_info!(
        Driver,
        "[AHCI-QD] wake drive={} name={} removed={} outstanding={} pid={} irq={}",
        drive,
        name,
        crate::privileged::egdf::egdf_blk_is_removed(drive),
        crate::privileged::egdf::egdf_blk_outstanding(drive),
        crate::privileged::proc::process_get_current_pid(),
        crate::privileged::sync::in_irq_context()
    );
    crate::slog_info!(
        Driver,
        "[AHCI-QD] wake cpu={}",
        crate::privileged::smp::get_current_cpu()
    );
    let total = crate::privileged::egdf::egdf_blk_total_sectors(drive);
    let mut buf = [0u8; 512];
    let mut done = 0i64;
    for index in 0..u64::from(count) {
        // 一次 syscall 内多次阻塞 I/O: 定时 IRQ 可能再次泄漏嵌套深度.
        crate::privileged::sync::lockdep::irq_reset_process_context();
        let sector = total.saturating_sub(u64::from(count) + 1) + index;
        let rc = crate::privileged::egdf::egdf_blk_read(drive, sector, &mut buf);
        crate::slog_info!(Driver, "[AHCI-QD] read lba={} rc={}", sector, rc);
        if rc != 0 {
            break;
        }
        done += 1;
    }
    crate::slog_info!(Driver, "[AHCI-QD] wake done={}", done);
    done
}

/// B-04.2 负控制: 完成后超时注入, 返回该次读的 `-EIO`.
#[cfg(feature = "ahci-wake-fault")]
fn ahci_diag_fault() -> i64 {
    let Some((_, drive)) = ahci_diag_last_two() else {
        return -38;
    };
    crate::privileged::sync::lockdep::irq_reset_process_context();
    let total = crate::privileged::egdf::egdf_blk_total_sectors(drive);
    let mut buf = [0u8; 512];
    crate::functions::driver::storage::ahci::ahci_force_post_completion_fault_once();
    let rc = crate::privileged::egdf::egdf_blk_read(drive, total.saturating_sub(1), &mut buf);
    crate::slog_info!(Driver, "[AHCI-QD] fault drive={} rc={}", drive, rc);
    i64::from(rc)
}

/// B-04.2 负控制: 完成竞态注入, 返回该次读的结果.
#[cfg(feature = "ahci-wake-fault")]
fn ahci_diag_race() -> i64 {
    let Some((_, drive)) = ahci_diag_last_two() else {
        return -38;
    };
    crate::privileged::sync::lockdep::irq_reset_process_context();
    let total = crate::privileged::egdf::egdf_blk_total_sectors(drive);
    let mut buf = [0u8; 512];
    crate::functions::driver::storage::ahci::ahci_force_completion_race_once();
    let rc = crate::privileged::egdf::egdf_blk_read(drive, total.saturating_sub(2), &mut buf);
    crate::slog_info!(Driver, "[AHCI-QD] race drive={} rc={}", drive, rc);
    i64::from(rc)
}

/// B-04.2 诊断 syscall 入口; 仅诊断 feature 编译.
#[cfg(feature = "ahci-wake")]
fn ahci_diag_dispatch(num: u64, a0: u64) -> Option<i64> {
    use crate::functions::syscall::types::{SYS_AHCI_QD_FAULT, SYS_AHCI_QD_RACE, SYS_AHCI_QD_WAKE};
    Some(match num {
        SYS_AHCI_QD_WAKE => {
            ahci_diag_wake(u32::from(crate::functions::intcast::low_u16_from_u64(a0)).max(1))
        }
        #[cfg(feature = "ahci-wake-fault")]
        SYS_AHCI_QD_FAULT => ahci_diag_fault(),
        #[cfg(feature = "ahci-wake-fault")]
        SYS_AHCI_QD_RACE => ahci_diag_race(),
        _ => return None,
    })
}

/// 其他系统调用 (POSIX Timer, 熵源等)
fn dispatch_other(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        EG_CET, EG_EGDF_DRIVER, EG_FTRACE_DISABLE, EG_FTRACE_ENABLE, EG_FTRACE_READ,
        EG_FTRACE_STAT, EG_FW_DETACH, EG_FW_GET, EG_FW_GET_INFO, EG_FW_LOAD, EG_GET_CANARY,
        EG_KGDB_ENTER, EG_TICKLESS, EG_TIMESYNC, EG_UEFI, SYS_BPF, SYS_CLOCK_GETRES, SYS_FB_MMAP,
        SYS_FB_OPEN, SYS_FB_RELEASE, SYS_GETRANDOM, SYS_IO_URING_ENTER, SYS_IO_URING_SETUP,
        SYS_KEXEC_LOAD, SYS_TIMER_CREATE, SYS_TIMER_DELETE, SYS_TIMER_GETOVERRUN,
        SYS_TIMER_GETTIME, SYS_TIMER_SETTIME,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // POSIX Timer (从 privileged 回退迁移, §6.1 下沉 functions/syscall/posix_timer)
        SYS_TIMER_CREATE => crate::functions::syscall::posix_timer::sys_timer_create(a0, a1, a2),
        SYS_TIMER_SETTIME => {
            crate::functions::syscall::posix_timer::sys_timer_settime(a0, a1, a2, a3)
        }
        SYS_TIMER_GETTIME => crate::functions::syscall::posix_timer::sys_timer_gettime(a0, a1),
        SYS_TIMER_DELETE => crate::functions::syscall::posix_timer::sys_timer_delete(a0),
        SYS_TIMER_GETOVERRUN => crate::functions::syscall::posix_timer::sys_timer_getoverrun(a0),
        SYS_CLOCK_GETRES => crate::functions::syscall::posix_timer::sys_clock_getres(a0, a1),

        // io_uring 异步 I/O (T2 批 3, syscall-followup): 委托 privileged 机制
        // (IoUring 实例表), functions 仅参数转换 + 错误码映射
        SYS_IO_URING_SETUP => crate::functions::io::iouring::io_uring_setup_syscall(a0),
        SYS_IO_URING_ENTER => crate::functions::io::iouring::io_uring_enter_syscall(a0, a1, a2),

        // eBPF / kexec (T2 批 4, syscall-followup): 既有安全代理接线,
        // 委托 privileged 机制 (debug::sys_bpf / driver::sys_kexec)
        SYS_BPF => crate::functions::debug::ebpf::bpf_syscall(a0, a1, a2),
        SYS_KEXEC_LOAD => crate::functions::driver::kexec::kexec_syscall(a0, a1, a2, a3),

        // P-8 门面收口: D7 CET / D8 Tickless / D9 TimeSync / D11 UEFI 四臂自 privileged
        // 回退层迁至此处, 改经各自 functions 安全门面 (shadow_stack / tickless /
        // time_sync / uefi 的 `*_syscall`). 迁前这 4 个门面的 `init()` 由 kernel_init
        // 编排调用而 `*_syscall()` 无任何调用者, 形成「门面 + privileged 直调」双路径;
        // 收口后门面成为访问该机制的唯一入口 (AGENTS.md §4.1).
        // 行为差异: 原 privileged `dispatch!` 宏会额外输出一行 klog 调试轨迹, 与
        // 已迁移的 EG_SNAPSHOT_* / SYS_KEXEC_LOAD 一致不再保留.
        EG_CET => crate::functions::proc::shadow_stack::cet_syscall(a0, a1, a2),
        EG_TICKLESS => crate::functions::timer::tickless::tickless_syscall(a0, a1, a2),
        EG_TIMESYNC => crate::functions::timer::time_sync::timesync_syscall(a0, a1, a2),
        EG_UEFI => crate::functions::driver::uefi::uefi_syscall(a0, a1, a2),
        // DP-3: 用户态设备驱动 ABI（节点枚举/绑定/MMIO 生命周期/IRQ 查询）
        EG_EGDF_DRIVER => crate::functions::egdf::user_driver::egdf_driver_syscall(a0, a1, a2, a3),

        // 帧缓冲 (T2 批 5, syscall-followup): 委托 privileged 机制
        // (机制函数: sys_fb_open / sys_fb_mmap / sys_fb_release)
        SYS_FB_OPEN => crate::functions::driver::fb::fb_open_syscall(a0, a1),
        SYS_FB_MMAP => crate::functions::driver::fb::fb_mmap_syscall(a0, a1, a2),
        SYS_FB_RELEASE => crate::functions::driver::fb::fb_release_syscall(a0),

        // 熵源 / Stack Canary (§6.1 下沉 functions/syscall/canary)
        SYS_GETRANDOM => crate::functions::syscall::canary::sys_getrandom(a0, a1, a2),
        EG_GET_CANARY => crate::functions::syscall::canary::sys_get_canary(a0, a1),

        // 设备固件加载 (§6.2 下沉 functions/syscall/firmware)
        EG_FW_LOAD => crate::functions::syscall::firmware::sys_fw_load(a0, a1, a2, a3),
        EG_FW_GET => crate::functions::syscall::firmware::sys_fw_get(a0, a1, a2, a3),
        EG_FW_GET_INFO => crate::functions::syscall::firmware::sys_fw_get_info(a0, a1),
        EG_FW_DETACH => crate::functions::syscall::firmware::sys_fw_detach(a0),

        // 内核调试 / 跟踪 (§6.2 下沉 functions/syscall/ftrace)
        EG_FTRACE_ENABLE => crate::functions::syscall::ftrace::sys_ftrace_enable(),
        EG_FTRACE_DISABLE => crate::functions::syscall::ftrace::sys_ftrace_disable(),
        EG_FTRACE_READ => crate::functions::syscall::ftrace::sys_ftrace_read(a0),
        EG_FTRACE_STAT => crate::functions::syscall::ftrace::sys_ftrace_stat(a0),
        EG_KGDB_ENTER => crate::functions::syscall::ftrace::sys_kgdb_enter(),

        _ => return None,
    })
}

// ============================================================================
// 注册
// ============================================================================

/// 注册 functions 层分发策略到 privileged
///
/// # Errors
///
/// 当分发策略已被注册时返回 `Err(AlreadyRegistered)`.
pub fn register_functions_dispatch() -> Result<(), AlreadyRegistered> {
    static POLICY: FunctionsSyscallDispatch = FunctionsSyscallDispatch;
    let r = register_syscall_dispatch(&POLICY);
    crate::privileged::klog::log_info(
        crate::privileged::klog::LogCategory::Boot,
        format_args!(
            "[SYSCALL] register_functions_dispatch result={}",
            if r.is_ok() { "OK" } else { "ERR" }
        ),
    );
    r.map_err(|_| AlreadyRegistered)
}
