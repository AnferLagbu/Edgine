#![deny(unsafe_code)]
#![deny(missing_docs)]
//! 信号等待/排队族系统调用 (`pause` / `rt_sigsuspend` / `rt_sigpending` /
//! `rt_sigtimedwait` / `rt_sigqueueinfo` / `rt_tgsigqueueinfo`) — functions 层策略.
//!
//! 阻塞等待统一复用 `privileged::syscall::wait_core::wait_until`，与
//! `poll`/`epoll_wait` 共享「置 Blocked → 复扫 → 入睡 → 收尾」次序，避免
//! 丢唤醒。信号集合采用 Linux 标准 `sigset_t` 位序：bit N = 信号 N+1
//! （与 `blocked_mask` / `pending_signals` 修正后的内部位序一致）。
//!
//! 边界：当前信号处理器仍以 `signal_pending` 位图投递，不向用户处理器传入
//! `siginfo_t` 第三参数；本文件排队的 siginfo 只供 `rt_sigtimedwait` 取回。

use crate::privileged::proc::{
    Pid, do_signal_queue_info, get_blocked_mask, process_get_current_pid, process_with,
    sanitize_blocked_mask, set_blocked_mask,
};
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api::{read_u64_from_user, write_u64_to_user};
use crate::privileged::syscall::wait_core::wait_until;

const SIGSET_SIZE: u64 = 8;
const SIGINFO_SIZE: usize = 128;

fn read_sigset(ptr: u64) -> Result<u64, Errno> {
    if ptr == 0 {
        return Err(Errno::Efault);
    }
    read_u64_from_user(ptr).ok_or(Errno::Efault)
}

fn signal_index_to_sig(bit: u32) -> Option<u8> {
    if bit >= 63 {
        None
    } else {
        u8::try_from(bit + 1).ok()
    }
}

fn lowest_signal_in_set(set: u64) -> Option<u8> {
    if set == 0 {
        return None;
    }
    signal_index_to_sig(set.trailing_zeros())
}

fn wait_for_signal_event() -> Result<(), Errno> {
    if process_get_current_pid() == 0 {
        return Err(Errno::Esrch);
    }
    wait_until(-1, true, || Ok(()), |_pid| 1, |_pid| {}, |()| false)?;
    Ok(())
}

/// `pause()` — 睡眠直到收到一个会打断等待的信号.
///
/// 总是返回 `Err(EINTR)`（Linux 语义：被捕获的信号打断后，调用方需自行检查
/// 是否捕获到信号；无捕获则返回 `-1/EINTR`）.
///
/// # Errors
/// 无当前进程返回 `ESRCH`; 被信号打断返回 `EINTR`.
pub fn pause_syscall() -> Result<usize, Errno> {
    if process_get_current_pid() == 0 {
        return Err(Errno::Esrch);
    }
    let _ = wait_until(-1, true, || Ok(()), |_| 1, |_| {}, |()| false);
    Err(Errno::Eintr)
}

/// `rt_sigsuspend(mask, sigsetsize)` — 临时替换屏蔽字并等待信号.
///
/// # Errors
/// `sigsetsize != 8` 返回 `EINVAL`; mask 指针非法返回 `EFAULT`; 被信号打断
/// 返回 `EINTR`（正常唤醒）；无当前进程返回 `ESRCH`.
pub fn rt_sigsuspend_syscall(mask_ptr: u64, sigsetsize: u64) -> Result<usize, Errno> {
    if sigsetsize != SIGSET_SIZE {
        return Err(Errno::Einval);
    }
    let mask = read_sigset(mask_ptr)?;
    let pid = process_get_current_pid();
    if pid == 0 {
        return Err(Errno::Esrch);
    }
    let old = get_blocked_mask(pid);
    set_blocked_mask(pid, sanitize_blocked_mask(mask));
    let result = wait_for_signal_event();
    set_blocked_mask(pid, old);
    match result {
        Ok(()) => Err(Errno::Eintr),
        Err(e) => Err(e),
    }
}

/// `rt_sigpending(set, sigsetsize)` — 返回当前被阻塞且挂起的信号集合.
///
/// # Errors
/// `sigsetsize != 8` 返回 `EINVAL`; 输出指针非法返回 `EFAULT`; 无当前进程
/// 返回 `ESRCH`.
pub fn rt_sigpending_syscall(set_ptr: u64, sigsetsize: u64) -> Result<usize, Errno> {
    if sigsetsize != SIGSET_SIZE {
        return Err(Errno::Einval);
    }
    let pid = process_get_current_pid();
    if pid == 0 {
        return Err(Errno::Esrch);
    }
    let mask = process_with(pid, |p| {
        p.signal_pending_get() & p.blocked_mask.load(core::sync::atomic::Ordering::Acquire)
    })
    .ok_or(Errno::Esrch)?;
    if !write_u64_to_user(set_ptr, mask) {
        return Err(Errno::Efault);
    }
    Ok(0)
}

fn read_timeout_ms(timeout_ptr: u64) -> Result<i32, Errno> {
    if timeout_ptr == 0 {
        return Ok(-1);
    }
    let sec = read_u64_from_user(timeout_ptr)
        .ok_or(Errno::Efault)?
        .cast_signed();
    let nsec = read_u64_from_user(timeout_ptr + 8)
        .ok_or(Errno::Efault)?
        .cast_signed();
    if sec < 0 || !(0..1_000_000_000).contains(&nsec) {
        return Err(Errno::Einval);
    }
    if sec == 0 && nsec == 0 {
        return Ok(0);
    }
    let ms = sec
        .cast_unsigned()
        .saturating_mul(1000)
        .saturating_add(nsec.cast_unsigned().div_ceil(1_000_000));
    Ok(i32::try_from(ms).unwrap_or(i32::MAX))
}

fn build_siginfo(sig: u8, pid: u32) -> [u8; SIGINFO_SIZE] {
    let mut raw = [0u8; SIGINFO_SIZE];
    raw[0..4].copy_from_slice(&i32::from(sig).to_ne_bytes());
    raw[4..8].copy_from_slice(&0i32.to_ne_bytes());
    raw[8..12].copy_from_slice(&0i32.to_ne_bytes()); // SI_USER
    raw[16..20].copy_from_slice(&i32::try_from(pid).unwrap_or(0).to_ne_bytes());
    raw
}

/// `rt_sigtimedwait(set, info, timeout, sigsetsize)` — 等待并消费集合内挂起信号.
///
/// 消费集合内优先级最低的挂起信号，清理 pending 位；若该信号带有排队
/// `siginfo` 则回填 `info`，否则合成 `SI_USER` 负载.
///
/// # Errors
/// 参数非法返回 `EINVAL`/`EFAULT`; 超时返回 `EAGAIN`; 被其他未屏蔽信号打断
/// 返回 `EINTR`; 无当前进程返回 `ESRCH`.
pub fn rt_sigtimedwait_syscall(
    set_ptr: u64,
    info_ptr: u64,
    timeout_ptr: u64,
    sigsetsize: u64,
) -> Result<usize, Errno> {
    if sigsetsize != SIGSET_SIZE {
        return Err(Errno::Einval);
    }
    let set = read_sigset(set_ptr)?;
    let pid = process_get_current_pid();
    if pid == 0 {
        return Err(Errno::Esrch);
    }
    let timeout_ms = read_timeout_ms(timeout_ptr)?;
    if info_ptr != 0 && !crate::functions::syscall::check_user_buf(info_ptr, SIGINFO_SIZE as u64) {
        return Err(Errno::Efault);
    }

    let scan = || {
        process_with(pid, |p| {
            let ready = p.signal_pending_get() & set;
            lowest_signal_in_set(ready)
        })
        .ok_or(Errno::Esrch)
    };
    let found = wait_until(
        timeout_ms,
        true,
        scan,
        |_pid| 1,
        |_pid| {},
        core::option::Option::is_some,
    )?;
    let Some(sig) = found else {
        return Err(Errno::Eagain);
    };

    // 消费 pending 位与排队 siginfo；若 info 写回失败则恢复 pending 位.
    let bit = 1u64 << (u64::from(sig) - 1);
    let queued = process_with(pid, |p| {
        p.signal_pending_clear(bit);
        let mut q = p.pending_siginfo.lock();
        q.iter()
            .position(|e| e.signo == sig)
            .map(|pos| q.remove(pos).raw)
    });
    let raw = queued.flatten().unwrap_or_else(|| build_siginfo(sig, pid));
    if info_ptr != 0
        && (!crate::functions::syscall::check_user_buf(info_ptr, SIGINFO_SIZE as u64)
            || crate::privileged::mm::copy_user::copy_to_user(info_ptr, &raw, SIGINFO_SIZE).ok()
                != Some(SIGINFO_SIZE))
    {
        let _ = process_with(pid, |p| p.signal_pending_set(u32::from(sig)));
        return Err(Errno::Efault);
    }
    Ok(usize::from(sig))
}

fn read_siginfo_for_queue(info_ptr: u64, sig: u8) -> Result<[u8; SIGINFO_SIZE], Errno> {
    if info_ptr == 0 || !crate::functions::syscall::check_user_buf(info_ptr, SIGINFO_SIZE as u64) {
        return Err(Errno::Efault);
    }
    let mut raw = [0u8; SIGINFO_SIZE];
    match crate::privileged::mm::copy_user::copy_from_user(&mut raw, info_ptr, SIGINFO_SIZE) {
        Ok(n) if n == SIGINFO_SIZE => {}
        _ => return Err(Errno::Efault),
    }
    let si_signo = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let si_code = i32::from_ne_bytes([raw[8], raw[9], raw[10], raw[11]]);
    if si_signo != i32::from(sig) || si_code > 0 || si_code == -6 {
        // SI_TKILL (-6) 仅允许内核 tgkill 产生；si_code > 0 来自内核事件.
        return Err(Errno::Eperm);
    }
    Ok(raw)
}

fn map_send_err(ret: i32) -> Errno {
    match ret {
        -1 => Errno::Einval,
        -2 | -3 => Errno::Esrch,
        _ => Errno::Eperm,
    }
}

/// `rt_sigqueueinfo(pid, sig, uinfo)` — 向进程发送带 siginfo 的信号.
///
/// # Errors
/// 信号/负载参数非法返回 `EINVAL`/`EPERM`; 目标不存在返回 `ESRCH`;
/// 负载指针非法返回 `EFAULT`.
pub fn rt_sigqueueinfo_syscall(pid: i32, sig: i32, info_ptr: u64) -> Result<usize, Errno> {
    if !(1..=63).contains(&sig) || pid <= 0 {
        return Err(Errno::Einval);
    }
    let sig_u8 = u8::try_from(sig).map_err(|_| Errno::Einval)?;
    let raw = read_siginfo_for_queue(info_ptr, sig_u8)?;
    do_signal_queue_info(pid.cast_unsigned(), sig_u8, raw).map_err(map_send_err)?;
    Ok(0)
}

/// `rt_tgsigqueueinfo(tgid, tid, sig, uinfo)` — 向指定线程发送带 siginfo 的信号.
///
/// # Errors
/// tgid/tid 非正或信号非法返回 `EINVAL`; 线程不属于该线程组返回 `ESRCH`;
/// 负载参数非法返回 `EPERM`/`EFAULT`.
pub fn rt_tgsigqueueinfo_syscall(
    group_id: i32,
    thread_id: i32,
    sig: i32,
    info_ptr: u64,
) -> Result<usize, Errno> {
    if group_id <= 0 || thread_id <= 0 || !(1..=63).contains(&sig) {
        return Err(Errno::Einval);
    }
    let target = thread_id.cast_unsigned();
    let owner = process_with(target, |p| p.group().tgid()).ok_or(Errno::Esrch)?;
    if owner != group_id.cast_unsigned() {
        return Err(Errno::Esrch);
    }
    let sig_u8 = u8::try_from(sig).map_err(|_| Errno::Einval)?;
    let raw = read_siginfo_for_queue(info_ptr, sig_u8)?;
    do_signal_queue_info(target as Pid, sig_u8, raw).map_err(map_send_err)?;
    Ok(0)
}
