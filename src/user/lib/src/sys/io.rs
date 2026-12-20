//! 模块 `io`。

use super::{
    EPOLL_CTL_ADD, EpollEvent, FdSet, PollFd, SYS_EPOLL_CREATE1, SYS_EPOLL_CTL, SYS_FCNTL,
    SYS_PSELECT6, Timespec, Timeval, arg_bits, ret_i32, sys1, sys3, sys4, sys5, sys6,
};
#[cfg(target_arch = "aarch64")]
use super::{SYS_EPOLL_PWAIT, SYS_PPOLL};
#[cfg(target_arch = "x86_64")]
use super::{SYS_EPOLL_WAIT, SYS_POLL, SYS_SELECT};

/// `fcntl(fd, cmd, arg)` — 对 socket fd `F_SETFL | O_NONBLOCK` 使其 recv/recvfrom
/// 立即返回 `-EAGAIN` (非阻塞轮询语义), 供有界重试探针使用.
#[must_use]
pub fn fcntl(fd: i32, cmd: i32, arg: u64) -> i32 {
    // SAFETY: S 类 — 本 wrapper 的既有消费者只用 F_SETFL, 此时 arg 是标志值
    // (O_NONBLOCK) 而非指针; F_GETFD / F_SETFD 的 arg 同为数值. 门只搬运值,
    // 内核 fcntl_syscall 按 cmd 改 fd 表 / per-slot 阻塞标志, 不解引用用户内存.
    unsafe {
        ret_i32(sys3(
            SYS_FCNTL,
            arg_bits(i64::from(fd)),
            arg_bits(i64::from(cmd)),
            arg,
        ))
    }
}

/// `poll(fds, nfds, timeout)` — 内核当前为单次扫描非阻塞语义 (timeout 不生效,
/// 归 P5 阻塞睡眠), 就绪计数即时返回.
pub fn poll(fds: &mut [PollFd], timeout: i32) -> i32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: B 类 + T 类 — 指针与元素数同取自 fds 这一个活借用, PollFd 是
    // repr(C) 定长 8 字节 (与内核 poll_syscall 内的同名结构同布局); 内核按
    // nfds × 8 逐条 read_struct_from_user / write_struct_to_user 校验并读写,
    // 上界即借用长度, 借用存活至返回. timeout 是数值 (内核当前忽略它).
    unsafe {
        ret_i32(sys3(
            SYS_POLL,
            fds.as_mut_ptr() as u64,
            fds.len() as u64,
            arg_bits(i64::from(timeout)),
        ))
    }
    #[cfg(target_arch = "aarch64")]
    {
        // aarch64 无 poll，以 ppoll 表达：负超时传 NULL，否则把毫秒换算为
        // Timespec；无临时信号屏蔽字.
        let ts = Timespec {
            tv_sec: i64::from(timeout / 1000),
            tv_nsec: i64::from(timeout % 1000) * 1_000_000,
        };
        let ts_ptr = if timeout < 0 {
            0
        } else {
            core::ptr::from_ref(&ts) as u64
        };
        // SAFETY: B 类 + T 类 — fds 为活借用，ts 为本栈帧局部量且在 syscall
        // 期间存活；内核按 nfds×8 校验并读写 fds，超时指针可空.
        unsafe {
            ret_i32(sys5(
                SYS_PPOLL,
                fds.as_mut_ptr() as u64,
                fds.len() as u64,
                ts_ptr,
                0,
                0,
            ))
        }
    }
}

/// `select(nfds, readfds, NULL, NULL, timeval)` — 只关心读集合的封装.
#[must_use]
pub fn select_read(nfds: i32, read_set: &mut FdSet, timeout: &mut Timeval) -> i32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: T 类 — read_set 是 128 字节定长借用, timeout 是 16 字节 repr(C)
    // 借用; 内核按 nfds ≤ 1024 只读写前 (nfds+63)/64 个字并就地写回位图.
    unsafe {
        ret_i32(sys5(
            SYS_SELECT,
            arg_bits(i64::from(nfds)),
            read_set.as_mut_ptr() as u64,
            0,
            0,
            core::ptr::from_mut(timeout).cast::<u8>() as u64,
        ))
    }
    #[cfg(target_arch = "aarch64")]
    {
        // aarch64 无 select，以 pselect6 表达：把 Timeval 换算成 Timespec.
        let ts = Timespec {
            tv_sec: timeout.tv_sec,
            tv_nsec: timeout.tv_usec * 1000,
        };
        // SAFETY: T 类 — read_set 为活借用，ts 为本栈帧局部量；内核按 nfds
        // 只读写位图前若干字，第 6 参为 NULL 信号掩码二元组.
        unsafe {
            ret_i32(sys6(
                SYS_PSELECT6,
                arg_bits(i64::from(nfds)),
                read_set.as_mut_ptr() as u64,
                0,
                0,
                core::ptr::from_ref(&ts).cast::<u8>() as u64,
                0,
            ))
        }
    }
}

/// `pselect6(nfds, readfds, NULL, NULL, timespec, NULL)` — 无临时信号掩码.
#[must_use]
pub fn pselect6_read(nfds: i32, read_set: &mut FdSet, timeout: &Timespec) -> i32 {
    // SAFETY: T 类 — 同 `select_read`; timespec 是 16 字节 repr(C) 借用,
    // 第 6 参为 NULL 二元组 (不替换屏蔽字).
    unsafe {
        ret_i32(sys6(
            SYS_PSELECT6,
            arg_bits(i64::from(nfds)),
            read_set.as_mut_ptr() as u64,
            0,
            0,
            core::ptr::from_ref(timeout).cast::<u8>() as u64,
            0,
        ))
    }
}

/// `epoll_create1(flags)` — 返回 epoll 实例 fd.
#[must_use]
pub fn epoll_create1(flags: i32) -> i32 {
    // SAFETY: S 类 — 只有标志标量.
    unsafe { ret_i32(sys1(SYS_EPOLL_CREATE1, arg_bits(i64::from(flags)))) }
}

/// `epoll_ctl(epfd, EPOLL_CTL_ADD, fd, event)` — 注册关注项.
#[must_use]
pub fn epoll_ctl_add(epfd: i32, fd: i32, event: &EpollEvent) -> i32 {
    // SAFETY: T 类 — event 是 12 字节 packed repr(C) 借用, 内核按同布局读;
    // 借用在 syscall 返回前一直存活.
    unsafe {
        ret_i32(sys4(
            SYS_EPOLL_CTL,
            arg_bits(i64::from(epfd)),
            arg_bits(i64::from(EPOLL_CTL_ADD)),
            arg_bits(i64::from(fd)),
            core::ptr::from_ref(event).cast::<u8>() as u64,
        ))
    }
}

/// `epoll_wait(epfd, events, maxevents, timeout)` — `timeout` 毫秒.
pub fn epoll_wait(epfd: i32, events: &mut [EpollEvent], timeout: i32) -> i32 {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: B 类 — 指针与元素数同取自 events 这一个活借用; 内核按 12 字节
    // 步进逐项 write_struct_to_user 校验用户区间, 上界即借用长度.
    unsafe {
        ret_i32(sys4(
            SYS_EPOLL_WAIT,
            arg_bits(i64::from(epfd)),
            events.as_mut_ptr().cast::<u8>() as u64,
            events.len() as u64,
            arg_bits(i64::from(timeout)),
        ))
    }
    #[cfg(target_arch = "aarch64")]
    // SAFETY: B 类 — aarch64 走 epoll_pwait，同 events 活借用；第 5/6 参为
    // NULL 信号屏蔽字与其大小.
    unsafe {
        ret_i32(sys6(
            SYS_EPOLL_PWAIT,
            arg_bits(i64::from(epfd)),
            events.as_mut_ptr().cast::<u8>() as u64,
            events.len() as u64,
            arg_bits(i64::from(timeout)),
            0,
            0,
        ))
    }
}
