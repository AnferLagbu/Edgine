//! poll/ppoll 等待登记 — 对象级唤醒源共享表
//!
//! fs 侧 poll 策略入睡前把 `(pid, 对象)` 登记到本表; 对象状态变化时由事件
//! 产生方调用 [`wake_token`] 或 fd 通知回调 [`poll_fd_event`], 把等待者从
//! `Blocked` 拉回 `Ready`. 管道端点**不走本表**: pipe 自身的 `read_wait` /
//! `write_wait` 队列按端点跨进程唤醒 (见 `functions::ipc::pipe`)。
//!
//! # 契约
//!
//! - 表是定长数组 + `IrqSpinLock`, 唤醒入口可在中断上下文调用;
//! - 出队在锁内完成, `scheduler_unblock` 一律在锁外逐个调用 (持锁不调度);
//! - 唤醒入口允许并发重复投递: `Scheduler::unblock` 的"已在可运行记账"
//!   判据吸收重复项, 不会把同一 pid 重复入队;
//! - 等待方超时 / 被信号打断 / 正常返回时必须调用 [`unregister`] 撤销登记,
//!   否则队列会保留一个已回到用户态的 pid (陈旧项).

use crate::privileged::proc::{process_get_current_pid, scheduler_unblock};
use crate::privileged::sync::IrqSpinLock;

/// 单张表容量. 一次 poll 登记超出容量属于极端参数组合; 登记失败的等待方
/// 由调用方降级为定时轮询 (不进入永久睡眠).
const MAX_WAITERS: usize = 32;

/// token 型唤醒登记项 (`timerfd` 等以对象地址为身份的对象).
#[derive(Clone, Copy)]
struct TokenWaiter {
    token: u64,
    pid: u32,
}

/// fd 型唤醒登记项 (同一进程内按数值 fd 匹配).
#[derive(Clone, Copy)]
struct FdWaiter {
    fd: i32,
    pid: u32,
}

static TOKEN_WAITERS: IrqSpinLock<[Option<TokenWaiter>; MAX_WAITERS]> =
    IrqSpinLock::new([None; MAX_WAITERS]);

static FD_WAITERS: IrqSpinLock<[Option<FdWaiter>; MAX_WAITERS]> =
    IrqSpinLock::new([None; MAX_WAITERS]);

/// 登记 token 唤醒源; 同一 `(pid, token)` 重复登记幂等.
///
/// 返回 `false` = 参数非法或表满, 调用方不得依赖该唤醒源.
#[must_use]
pub fn register_token(pid: u32, token: u64) -> bool {
    if pid == 0 || token == 0 {
        return false;
    }
    let mut table = TOKEN_WAITERS.lock();
    for slot in table.iter() {
        if let Some(waiter) = *slot
            && waiter.pid == pid
            && waiter.token == token
        {
            return true;
        }
    }
    for slot in table.iter_mut() {
        if slot.is_none() {
            *slot = Some(TokenWaiter { token, pid });
            return true;
        }
    }
    false
}

/// 登记 fd 唤醒源 (仅在产生通知的进程与等待进程相同时有效).
///
/// 返回 `false` = 参数非法或表满.
#[must_use]
pub fn register_fd(pid: u32, fd: i32) -> bool {
    if pid == 0 || fd < 0 {
        return false;
    }
    let mut table = FD_WAITERS.lock();
    for slot in table.iter() {
        if let Some(waiter) = *slot
            && waiter.pid == pid
            && waiter.fd == fd
        {
            return true;
        }
    }
    for slot in table.iter_mut() {
        if slot.is_none() {
            *slot = Some(FdWaiter { fd, pid });
            return true;
        }
    }
    false
}

/// 撤销该 pid 的全部登记 (超时 / EINTR / 正常返回的统一回滚).
pub fn unregister(pid: u32) {
    if pid == 0 {
        return;
    }
    {
        let mut table = TOKEN_WAITERS.lock();
        for slot in table.iter_mut() {
            if (*slot).is_some_and(|waiter| waiter.pid == pid) {
                *slot = None;
            }
        }
    }
    {
        let mut table = FD_WAITERS.lock();
        for slot in table.iter_mut() {
            if (*slot).is_some_and(|waiter| waiter.pid == pid) {
                *slot = None;
            }
        }
    }
}

/// 唤醒所有等待该 token 的进程, 返回投递数 (中断上下文安全).
pub fn wake_token(token: u64) -> usize {
    if token == 0 {
        return 0;
    }
    let mut pids = [0u32; MAX_WAITERS];
    let mut count = 0;
    {
        let mut table = TOKEN_WAITERS.lock();
        for slot in table.iter_mut() {
            if let Some(waiter) = *slot
                && waiter.token == token
            {
                pids[count] = waiter.pid;
                count += 1;
                *slot = None;
            }
        }
    }
    for pid in &pids[..count] {
        scheduler_unblock(*pid);
    }
    count
}

/// `fd_notify` 第二槽回调: 唤醒同进程内等待该 fd 的 poll 者.
///
/// fd 编号是进程私有, 这里只匹配 `(当前进程, fd)`; 跨进程唤醒由管道端点
/// 队列与 token 型对象承担.
pub fn poll_fd_event(fd: i32) {
    wake_fd(process_get_current_pid(), fd);
}

/// 按 `(pid, fd)` 唤醒等待者, 返回投递数.
fn wake_fd(pid: u32, fd: i32) -> usize {
    if pid == 0 || fd < 0 {
        return 0;
    }
    let mut pids = [0u32; MAX_WAITERS];
    let mut count = 0;
    {
        let mut table = FD_WAITERS.lock();
        for slot in table.iter_mut() {
            if let Some(waiter) = *slot
                && waiter.pid == pid
                && waiter.fd == fd
            {
                pids[count] = waiter.pid;
                count += 1;
                *slot = None;
            }
        }
    }
    for pid in &pids[..count] {
        scheduler_unblock(*pid);
    }
    count
}
