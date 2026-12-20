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

mod fs;
mod mm;
mod net;
mod other;
mod proc;
mod sgeg;
mod sync;

use self::fs::dispatch_fs;
use self::mm::dispatch_mm;
use self::net::dispatch_net;
use self::other::dispatch_other;
use self::proc::dispatch_proc;
use self::sgeg::dispatch_sgeg;
use self::sync::dispatch_sync;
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

#[cfg(test)]
mod ns4_tests {
    use super::*;
    use crate::functions::syscall::types::{
        SYS_MKDIRAT, SYS_OPENAT, SYS_RT_SIGRETURN, SYS_UNLINKAT,
    };

    /// 原生号关键分发臂可达: *at 臂返回真实错误而非 ENOSYS, rt_sigreturn 留给入口特判.
    #[test]
    fn native_dispatch_arms_are_reachable_and_not_enosys() {
        let dispatch = |num: u64, args: [u64; 6]| {
            <FunctionsSyscallDispatch as SyscallDispatch>::dispatch(
                &FunctionsSyscallDispatch,
                num,
                args,
            )
        };
        assert_eq!(
            dispatch(SYS_UNLINKAT, [0, 0, 1, 0, 0, 0]),
            Errno::Einval.as_ret(),
            "unlinkat 非法 flags 必须到达 `*at` 分发臂并返回 EINVAL"
        );
        assert_eq!(
            dispatch(SYS_MKDIRAT, [0, 0, 0o755, 0, 0, 0]),
            Errno::Efault.as_ret(),
            "mkdirat 空路径必须到达 *at 分发臂并返回 EFAULT"
        );
        assert_eq!(
            dispatch(SYS_OPENAT, [0, 0, 0, 0, 0, 0]),
            Errno::Efault.as_ret(),
            "openat 空路径必须到达 *at 分发臂并返回 EFAULT"
        );
        assert_eq!(
            dispatch(SYS_RT_SIGRETURN, [0; 6]),
            crate::functions::syscall::types::ENOSYS_RET,
            "rt_sigreturn 由入口在进入共享分发前特判"
        );
        assert_eq!(
            dispatch(u64::MAX, [0; 6]),
            crate::functions::syscall::types::ENOSYS_RET,
            "未知号必须回落 ENOSYS"
        );
    }
}
