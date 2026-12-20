//! 定时器取消、等待在途回调与 shutdown。

use super::{
    CancelOutcome, HrTimer, HrTimerState, NO_BASE, Ordering, TIMER_INIT_LOCK, base_for_cpu,
};

/// 非阻塞取消定时器
///
/// 在所属 base 锁内摘除该定时器的 Pending 节点:
/// - `Cancelled`: 确实摘除了 Pending 激活, 返回即可释放 timer 内存
/// - `NotPending`: 没有待取消的激活
/// - `Busy`: 回调已被收集/正在执行, 不能安全释放; 等 `in_flight` 清零后重试,
///   或改用阻塞版 [`hrtimer_cancel`]
///
/// 与 `hrtimer_run_queues` 的收集互斥: 取消成功后 base 树不再持有该 timer 的
/// 节点地址, 调用方不会在下次 `run_queues` 时被踩到悬垂指针.
pub fn hrtimer_try_cancel(timer: &HrTimer) -> CancelOutcome {
    if timer.in_flight.load(Ordering::Acquire) || timer.migrating.load(Ordering::Acquire) {
        return CancelOutcome::Busy;
    }
    match timer.state() {
        HrTimerState::Pending => {}
        HrTimerState::Running => return CancelOutcome::Busy,
        HrTimerState::Uninit | HrTimerState::Inactive | HrTimerState::Shutdown => {
            return CancelOutcome::NotPending;
        }
    }

    let Some(base_id) = timer.base_id() else {
        return CancelOutcome::NotPending;
    };
    let Some(base) = base_for_cpu(base_id) else {
        return CancelOutcome::NotPending;
    };
    let mut inner = base.base_lock.lock();

    if timer.in_flight.load(Ordering::Acquire) || timer.migrating.load(Ordering::Acquire) {
        return CancelOutcome::Busy;
    }
    if timer.state() != HrTimerState::Pending {
        return CancelOutcome::NotPending;
    }
    if timer.base_id() != Some(base_id) {
        // 迁移刚把 base_id 改到目标, 调用方必须重试目标 base; 不能误报 NotPending
        // 让调用方释放仍挂在目标树中的 timer.
        return CancelOutcome::Busy;
    }
    // SAFETY: Pending 节点的节点地址在所属 base 树中, Pending 状态隐含 timer 存活.
    unsafe { inner.tree.remove(timer.node_ptr()) };
    timer.set_state(HrTimerState::Inactive);
    timer.queue_seq.store(0, Ordering::Release);
    timer.base_id.store(NO_BASE, Ordering::Release);
    CancelOutcome::Cancelled
}

/// 等待 `timer` 的在途回调退出且强制迁移完成.
///
/// 调用方必须保证当前上下文允许该回调推进 (不持有回调所需锁、中断已开启)。
pub(super) fn wait_in_flight(timer: &HrTimer) {
    while timer.in_flight.load(Ordering::Acquire) || timer.migrating.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
}

/// 阻塞取消定时器
///
/// 摘除 Pending 激活; 若回调已被收集/正在执行, 先等待其在途回调退出, 再重试。
/// 返回 `true` 表示最终摘除了一个 Pending 激活 (返回即可释放 timer 内存);
/// `false` 表示取消时本来就没有待取消的激活。
///
/// # 锁域约束
///
/// 等待期间不持 base 锁, 但调用方不得持有回调所需的锁 —— 否则回调无法前进,
/// 形成死锁。不得在自身回调内、中断上下文或关中断上下文调用; 这些场景用
/// [`hrtimer_try_cancel`]。
pub fn hrtimer_cancel(timer: &HrTimer) -> bool {
    loop {
        match hrtimer_try_cancel(timer) {
            CancelOutcome::Cancelled => return true,
            CancelOutcome::NotPending => return false,
            CancelOutcome::Busy => wait_in_flight(timer),
        }
    }
}

/// 关闭定时器: 置 `Shutdown` 状态、摘除 Pending 节点并等待在途回调退出.
///
/// `Shutdown` 状态使回调内的自重挂与框架 `Periodic` 重挂都不再入队; 返回后 timer
/// 可安全释放或复用 (`init` 会把它转回 `Inactive`)。与 `hrtimer_cancel` 相同的
/// 锁域/上下文约束.
pub fn hrtimer_shutdown(timer: &HrTimer) {
    loop {
        // 迁移先把节点离源、再插目标; 此时 base_id 不可信, 必须等瞬态结束.
        wait_in_flight(timer);
        let _init = TIMER_INIT_LOCK.lock();
        if timer.migrating.load(Ordering::Acquire) {
            // 等待期间迁移被重新拉起: 放掉 init 锁后重来, 不在错误 base 上摘节点.
            continue;
        }
        let state = timer.state();
        match state {
            HrTimerState::Pending | HrTimerState::Running => {
                if let Some(base_id) = timer.base_id() {
                    if let Some(base) = base_for_cpu(base_id) {
                        let mut inner = base.base_lock.lock();
                        if timer.migrating.load(Ordering::Acquire) {
                            drop(inner);
                            continue;
                        }
                        timer.set_state(HrTimerState::Shutdown);
                        timer.queue_seq.store(0, Ordering::Release);
                        if state == HrTimerState::Pending {
                            // SAFETY: Pending 节点地址属于该 base 树, Pending 状态隐含 timer 存活.
                            unsafe { inner.tree.remove(timer.node_ptr()) };
                            timer.base_id.store(NO_BASE, Ordering::Release);
                        }
                    } else {
                        timer.set_state(HrTimerState::Shutdown);
                        timer.queue_seq.store(0, Ordering::Release);
                    }
                } else {
                    timer.set_state(HrTimerState::Shutdown);
                    timer.queue_seq.store(0, Ordering::Release);
                }
            }
            HrTimerState::Uninit | HrTimerState::Inactive | HrTimerState::Shutdown => {
                timer.set_state(HrTimerState::Shutdown);
                timer.queue_seq.store(0, Ordering::Release);
                timer.base_id.store(NO_BASE, Ordering::Release);
                // SAFETY: 非 Pending/Running 不在树中; 清链接避免复用时带入旧指针.
                unsafe { (*timer.node.get()).reset() };
            }
        }
        break;
    }
    wait_in_flight(timer);
    if timer.state() == HrTimerState::Shutdown {
        timer.base_id.store(NO_BASE, Ordering::Release);
    }
}
