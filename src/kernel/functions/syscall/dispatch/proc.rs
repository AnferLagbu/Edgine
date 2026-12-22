#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 进程与信号子系统 syscall 分发。

use super::as_ret;
use crate::privileged::syscall::Errno;

/// 进程相关系统调用
///
/// M4-proc: 按语义阶段拆分为若干私有 helper, 依次尝试并在首个命中处返回;
/// 全部未命中返回 None.
pub(super) fn dispatch_proc(num: u64, args: [u64; 6]) -> Option<i64> {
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
        SYS_RSEQ, SYS_SECCOMP, SYS_SET_TID_ADDRESS, SYS_SETPGID, SYS_SETSID,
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
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{SYS_ARCH_PRCTL, SYS_PAUSE};
    use crate::functions::syscall::types::{
        SYS_KILL, SYS_RT_SIGACTION, SYS_RT_SIGPENDING, SYS_RT_SIGPROCMASK, SYS_RT_SIGQUEUEINFO,
        SYS_RT_SIGSUSPEND, SYS_RT_SIGTIMEDWAIT, SYS_RT_TGSIGQUEUEINFO, SYS_SETNS, SYS_SIGALTSTACK,
        SYS_TGKILL, SYS_UNSHARE,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // namespace (T2 批 4, syscall-followup)
        SYS_UNSHARE => crate::functions::proc::namespace::unshare_syscall(a0),
        SYS_SETNS => crate::functions::proc::namespace::setns_syscall(a0, a1),

        // 信号
        SYS_RT_SIGACTION => as_ret(crate::functions::proc::signal::rt_sigaction_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            a3,
        )),
        SYS_RT_SIGPROCMASK => as_ret(crate::functions::proc::signal::rt_sigprocmask_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_RT_SIGPENDING => as_ret(crate::functions::proc::signal_wait::rt_sigpending_syscall(
            a0, a1,
        )),
        SYS_RT_SIGTIMEDWAIT => {
            as_ret(crate::functions::proc::signal_wait::rt_sigtimedwait_syscall(a0, a1, a2, a3))
        }
        SYS_RT_SIGQUEUEINFO => as_ret(
            crate::functions::proc::signal_wait::rt_sigqueueinfo_syscall(
                crate::functions::intcast::low_i32_from_u64(a0),
                crate::functions::intcast::low_i32_from_u64(a1),
                a2,
            ),
        ),
        SYS_RT_TGSIGQUEUEINFO => as_ret(
            crate::functions::proc::signal_wait::rt_tgsigqueueinfo_syscall(
                crate::functions::intcast::low_i32_from_u64(a0),
                crate::functions::intcast::low_i32_from_u64(a1),
                crate::functions::intcast::low_i32_from_u64(a2),
                a3,
            ),
        ),
        SYS_RT_SIGSUSPEND => as_ret(crate::functions::proc::signal_wait::rt_sigsuspend_syscall(
            a0, a1,
        )),
        #[cfg(target_arch = "x86_64")]
        SYS_PAUSE => as_ret(crate::functions::proc::signal_wait::pause_syscall()),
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

        // 线程本地存储 (分册 9 批次 3; aarch64 用户态直接读写 TPIDR_EL0)
        #[cfg(target_arch = "x86_64")]
        SYS_ARCH_PRCTL => as_ret(crate::functions::proc::clone::arch_prctl_syscall(a0, a1)),

        _ => return None,
    })
}

/// 进程优先级与 CPU 亲和性系统调用
fn dispatch_proc_sched(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETPRIORITY, SYS_SCHED_GETAFFINITY, SYS_SCHED_GETATTR, SYS_SCHED_GETSCHEDULER,
        SYS_SCHED_SETAFFINITY, SYS_SCHED_SETATTR, SYS_SCHED_SETSCHEDULER, SYS_SETPRIORITY,
        SYS_SGEG_SCHED_SNAPSHOT,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // 进程优先级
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
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::SYS_FORK;
    use crate::functions::syscall::types::{
        SYS_ADJTIMEX, SYS_CLOCK_NANOSLEEP, SYS_CLOCK_SETTIME, SYS_EXECVE, SYS_EXECVEAT, SYS_EXIT,
        SYS_EXIT_GROUP, SYS_GETRLIMIT, SYS_GETRUSAGE, SYS_GETTIMEOFDAY, SYS_NANOSLEEP,
        SYS_SCHED_YIELD, SYS_SETRLIMIT, SYS_SETTIMEOFDAY, SYS_SYSINFO, SYS_UNAME,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // 进程生命周期
        #[cfg(target_arch = "x86_64")]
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

/// clone3 的完整字段视图（前 64 字节基础字段 + 扩展字段）.
#[derive(Copy, Clone, Default)]
struct Clone3Fields {
    base: CloneArgs,
    set_tid: u64,
    set_tid_size: u64,
    cgroup: u64,
}

/// 按 `size` 分级读取 clone3 参数；扩展字段只读到已定义上限（88 字节）。
///
/// `size < 64` 拒绝；缺失的扩展字段按零值处理。
fn read_clone3_args(arg: u64, size: u64) -> Result<Clone3Fields, Errno> {
    if size < 64 {
        return Err(Errno::Einval);
    }
    let mut base = CloneArgs::default();
    if !crate::privileged::syscall::api::read_struct_from_user(arg, &mut base) {
        return Err(Errno::Efault);
    }

    let mut fields = Clone3Fields {
        base,
        ..Clone3Fields::default()
    };
    if size >= 72 {
        let addr = arg.checked_add(64).ok_or(Errno::Efault)?;
        fields.set_tid =
            crate::privileged::syscall::api::read_u64_from_user(addr).ok_or(Errno::Efault)?;
    }
    if size >= 80 {
        let addr = arg.checked_add(72).ok_or(Errno::Efault)?;
        fields.set_tid_size =
            crate::privileged::syscall::api::read_u64_from_user(addr).ok_or(Errno::Efault)?;
    }
    if size >= 88 {
        let addr = arg.checked_add(80).ok_or(Errno::Efault)?;
        fields.cgroup =
            crate::privileged::syscall::api::read_u64_from_user(addr).ok_or(Errno::Efault)?;
    }
    Ok(fields)
}

/// 解析 clone3 `set_tid`（根 PID namespace，仅支持 size=1）.
fn clone3_requested_pid(fields: &Clone3Fields) -> Result<u32, Errno> {
    if fields.set_tid_size == 0 {
        return Ok(0);
    }
    if fields.set_tid_size > 1 || fields.set_tid == 0 {
        return Err(Errno::Einval);
    }
    let mut tid = 0i32;
    if !crate::privileged::syscall::api::read_struct_from_user(fields.set_tid, &mut tid) {
        return Err(Errno::Efault);
    }
    if tid <= 0 {
        return Err(Errno::Einval);
    }
    let pid = u32::try_from(tid).map_err(|_| Errno::Einval)?;
    if pid as usize >= crate::privileged::config::MAX_PROCESSES {
        return Err(Errno::Einval);
    }
    Ok(pid)
}

/// 解析 clone3 `cgroup`：`CLONE_INTO_CGROUP` 时字段是 cgroupfs 目录 fd.
///
/// 错误码口径：
/// - 未置标志且字段非零 → `EINVAL`；
/// - fd 越界/未打开/不是 inode 对象，或目录不属于 cgroupfs → `EBADF`；
/// - fd 指向普通文件等非目录对象 → `ENOTDIR`；
/// - fd 指向的 cgroupfs 目录所代表的 cgroup 已被删除 → `ENOENT`.
fn clone3_target_cgroup(fields: &Clone3Fields) -> Result<u64, Errno> {
    let into_cgroup = fields.base.flags & crate::functions::syscall::types::CLONE_INTO_CGROUP != 0;
    if !into_cgroup {
        return if fields.cgroup == 0 {
            Ok(0)
        } else {
            Err(Errno::Einval)
        };
    }
    let fd = usize::try_from(fields.cgroup).map_err(|_| Errno::Ebadf)?;
    let handle = crate::functions::fs::vfs_get_fd_handle(fd).ok_or(Errno::Ebadf)?;
    let cgroup_id = crate::functions::fs::OPEN_FILE_TABLE
        .with_file(handle, |open_file| {
            let Some(inode) = open_file.as_inode() else {
                return Err(Errno::Ebadf);
            };
            if !inode.is_dir() {
                return Err(Errno::Enotdir);
            }
            inode.cgroup_id().ok_or(Errno::Ebadf)
        })
        .unwrap_or(Err(Errno::Ebadf))?;
    if !crate::functions::proc::cgroup::cgroup_is_initialized()
        || crate::functions::proc::cgroup::cgroup_subsystem()
            .find(cgroup_id)
            .is_none()
    {
        return Err(Errno::Enoent);
    }
    Ok(cgroup_id)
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

/// clone3(2) 分发：读取 `clone_args`、校验扩展字段并创建子进程/安装 pidfd.
fn dispatch_clone3(arg: u64, size: u64) -> Result<i64, Errno> {
    let fields = read_clone3_args(arg, size)?;
    let base = fields.base;
    let requested_pid = clone3_requested_pid(&fields)?;
    let cgroup_id = clone3_target_cgroup(&fields)?;

    // CLONE_PIDFD: 在创建子进程前验证写回地址，避免“子进程已创建但
    // 参数非法”。fd 的实际安装留在子进程创建成功之后。
    let pidfd_requested = base.flags & crate::functions::syscall::types::CLONE_PIDFD != 0;
    if pidfd_requested {
        if base.pidfd == 0 {
            return Err(Errno::Einval);
        }
        if !crate::privileged::syscall::api::validate_user_buf(base.pidfd, 4) {
            return Err(Errno::Efault);
        }
    }

    // clone3 的 `stack` 是栈底、`stack_size` 是大小；clone(2) 的
    // `child_stack` 是初始 RSP（栈顶）。栈底直接当 RSP 会让 glibc
    // pthread 首次压栈落进 guard page，pthread_create 只能退回 clone(2)。
    let child_stack = crate::functions::proc::clone::clone3_stack_top(base.stack, base.stack_size)?;
    // clone3 带 CLONE_VM 时必须有显式栈；不能像 fork 一样继承父栈。
    if base.flags & crate::functions::syscall::types::CLONE_VM != 0 && child_stack == 0 {
        return Err(Errno::Einval);
    }
    let child = crate::functions::proc::clone::clone3_syscall(
        base.flags,
        child_stack,
        base.parent_tid,
        base.child_tid,
        base.tls,
        base.exit_signal,
        crate::functions::proc::clone::CloneExtras {
            requested_pid,
            cgroup_id,
        },
    )?;

    if pidfd_requested {
        let fd = crate::functions::proc::pidfd::pidfd_open(
            crate::functions::intcast::low_u32_from_usize(child),
            0,
        )?;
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
            return Err(Errno::Efault);
        }
    }

    Ok(crate::functions::intcast::i64_from_usize(child))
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
        SYS_CLONE3 => match dispatch_clone3(a0, a1) {
            Ok(value) => value,
            Err(errno) => errno.as_ret(),
        },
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
