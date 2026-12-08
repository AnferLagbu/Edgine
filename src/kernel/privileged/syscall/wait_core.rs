//! 可中断等待的统一次序 — `poll`/`ppoll` 与 `epoll_wait` 共用
//!
//! 单点持有"置 Blocked → 登记唤醒源 → 权威复扫 → 入睡 → 收尾"这条次序,
//! 避免两套多路复用实现各自演化出不同的丢唤醒窗口。
//!
//! # 为什么 `prepare` 先于登记
//!
//! `poll`/`epoll_wait` 同时等多个对象, 无法把所有唤醒源的锁纳入同一锁域。
//! 若先登记再置 Blocked, 落在两步之间的唤醒会被 `Scheduler::unblock` 的
//! Running 判据丢弃 (线程仍在核上跑), 等待项却已被消费 ⇒ 永久睡眠。
//! 置 Blocked 提前后, 任何登记之后的唤醒都能投送成功; 登记之前到达的事件
//! 由"置 Blocked 后的权威复扫"兜住, 复扫仍无事件才真正切走。
//!
//! # EINTR
//!
//! 醒来先看事件 (POSIX: 有事件就报就绪数), 再看 `signal_interrupts_wait`
//! (剔除 `SIG_IGN`/默认忽略, 与 Linux `sig_ignored` 同义), 最后看截止 tick。

use crate::privileged::proc::{
    BlockReason, process_block_finish, process_block_prepare, process_get_current_pid,
    process_sleep_until_clear, process_unblock, process_with, signal_interrupts_wait,
};
use crate::privileged::sync::in_irq_context;
use crate::privileged::syscall::Errno;
use crate::privileged::timer::{get_ticks, ms_to_ticks};

/// 没有任何可登记唤醒源时的降级轮询周期 (ms).
///
/// "无源 + 无限等待"若照常入睡就是永久睡眠; 这类参数组合下宁可每 10ms 重扫.
const NO_SOURCE_RETRY_MS: u64 = 10;

/// 等待"扫描出现事件 / 超时到期 / 信号到达", 返回最后一次扫描结果.
///
/// - `timeout_ms < 0` 无限等待; `0` 只扫一遍; `> 0` 等到截止 tick.
/// - `scan` 必须非阻塞、可重复调用; `register` 只做登记 (返回成功登记数).
/// - `rollback` 撤销该 pid 的全部登记 (超时/EINTR/正常返回统一走这里);
///   调度器侧的 `unblock` 与残留截止清理由本函数负责。
/// - `is_ready` 判定扫描结果是否满足返回条件。
/// - `has_source == false` 时不允许无限睡, 退化为 10ms 周期重扫。
///
/// # Errors
///
/// 扫描阶段的错误原样上抛 (如 `EFAULT`); 被未屏蔽的可投递信号打断返回 `EINTR`.
pub fn wait_until<R, S, G, C, P>(
    timeout_ms: i32,
    has_source: bool,
    mut scan: S,
    mut register: G,
    mut rollback: C,
    is_ready: P,
) -> Result<R, Errno>
where
    S: FnMut() -> Result<R, Errno>,
    G: FnMut(u32) -> usize,
    C: FnMut(u32),
    P: Fn(&R) -> bool,
{
    let first = scan()?;
    if is_ready(&first) {
        return Ok(first);
    }
    if timeout_ms == 0 {
        return Ok(first);
    }

    let pid = process_get_current_pid();
    if pid == 0 || in_irq_context() {
        // 无进程上下文 / 中断上下文: 不能真实阻塞, 保持立即返回语义.
        return Ok(first);
    }

    let deadline = if timeout_ms > 0 {
        let ticks = ms_to_ticks(u64::from(timeout_ms.cast_unsigned()));
        if ticks == 0 {
            return Ok(first);
        }
        get_ticks().saturating_add(ticks)
    } else {
        0
    };

    loop {
        let sleep_until = if deadline != 0 {
            if get_ticks() >= deadline {
                return Ok(first);
            }
            deadline
        } else if has_source {
            0
        } else {
            get_ticks().saturating_add(ms_to_ticks(NO_SOURCE_RETRY_MS))
        };

        let reason = if sleep_until == 0 {
            BlockReason::WaitingForIo
        } else {
            BlockReason::Sleeping
        };
        if !process_block_prepare(pid, reason, sleep_until) {
            return Ok(first);
        }

        let registered = register(pid);
        if has_source && registered == 0 {
            // 队列满/实例已销毁: 没有能唤醒我们的登记, 照常入睡就是永久睡眠.
            // 先撤销 Blocked, 再按无源周期重扫 (下一轮可能就有空位).
            settle(pid, &mut rollback);
            let _ = crate::privileged::timer::sleep::timer_sleep(NO_SOURCE_RETRY_MS);
            continue;
        }

        let scanned = match scan() {
            Ok(value) => value,
            Err(errno) => {
                settle(pid, &mut rollback);
                return Err(errno);
            }
        };
        if is_ready(&scanned) {
            settle(pid, &mut rollback);
            return Ok(scanned);
        }
        if process_with(pid, signal_interrupts_wait).unwrap_or(false) {
            settle(pid, &mut rollback);
            return Err(Errno::Eintr);
        }
        if sleep_until != 0 && get_ticks() >= sleep_until {
            settle(pid, &mut rollback);
            return Ok(scanned);
        }

        process_block_finish(pid);
        settle(pid, &mut rollback);
        if process_with(pid, signal_interrupts_wait).unwrap_or(false) {
            return Err(Errno::Eintr);
        }
    }
}

/// 撤销登记 + 取消 Blocked + 清残留超时截止.
///
/// `process_unblock` 对已完成 `process_block_finish` 的 Running 任务是空操作,
/// 因此"入睡前反悔"与"醒后清理"共用同一个收尾.
fn settle<C: FnMut(u32)>(pid: u32, rollback: &mut C) {
    rollback(pid);
    process_unblock(pid);
    process_sleep_until_clear(pid);
}
