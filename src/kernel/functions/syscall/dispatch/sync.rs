#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 同步与事件轮询子系统 syscall 分发。

use super::as_ret;
use crate::privileged::syscall::Errno;

/// 同步原语相关系统调用
fn eventfd_dispatch(args: [u64; 6]) -> i64 {
    as_ret(crate::functions::fs::eventfd::eventfd_syscall(
        args[0],
        crate::functions::intcast::low_i32_from_u64(args[1]),
    ))
}

fn signalfd_dispatch(args: [u64; 6]) -> i64 {
    as_ret(crate::functions::fs::signalfd::signalfd_syscall(
        crate::functions::intcast::low_i32_from_u64(args[0]),
        args[1],
        crate::functions::intcast::low_i32_from_u64(args[2]),
    ))
}

/// 同步原语相关系统调用
pub(super) fn dispatch_sync(num: u64, args: [u64; 6]) -> Option<i64> {
    #[cfg(target_arch = "x86_64")]
    use crate::functions::syscall::types::{
        SYS_EPOLL_CREATE, SYS_EPOLL_WAIT, SYS_EVENTFD, SYS_SIGNALFD,
    };
    use crate::functions::syscall::types::{
        SYS_EPOLL_CREATE1, SYS_EPOLL_CTL, SYS_EPOLL_PWAIT, SYS_EPOLL_PWAIT2, SYS_EVENTFD2,
        SYS_FUTEX, SYS_SIGNALFD4, SYS_TIMERFD_CREATE, SYS_TIMERFD_GETTIME, SYS_TIMERFD_SETTIME,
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
        #[cfg(target_arch = "x86_64")]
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
        #[cfg(target_arch = "x86_64")]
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

        // eventfd (aarch64 仅 eventfd2)
        #[cfg(target_arch = "x86_64")]
        SYS_EVENTFD => eventfd_dispatch(args),
        SYS_EVENTFD2 => eventfd_dispatch(args),

        // signalfd (aarch64 仅 signalfd4)
        #[cfg(target_arch = "x86_64")]
        SYS_SIGNALFD => signalfd_dispatch(args),
        SYS_SIGNALFD4 => signalfd_dispatch(args),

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
