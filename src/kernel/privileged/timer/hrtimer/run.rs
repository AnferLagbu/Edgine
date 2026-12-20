//! 到期队列处理、回调分发与计数查询。

use super::{
    BaseState, HRTIMER_READY, HrTimer, HrTimerCallback, HrTimerRestart, HrTimerState, Ordering,
    RbTree, StartOutcome, TIMER_BASES, TimerKey, base_for_cpu, hrtimer_clock_read, hrtimer_start,
    timer_from_node,
};

/// 处理指定 CPU 上已到期的定时器
///
/// 在定时器中断处理程序中调用。只处理 `cpu` 自己的 base；回调在释放 base 锁后
/// 执行，允许回调内重挂。
///
/// # Safety
///
/// - 必须在中断上下文调用 (或中断禁用状态)
/// - 不可递归调用
pub fn hrtimer_run_queues(cpu: u32) {
    const MAX_EXPIRED_PER_RUN: usize = 64;
    if !HRTIMER_READY.load(Ordering::Acquire) {
        return;
    }
    let Some(base) = base_for_cpu(cpu) else {
        return;
    };

    for _ in 0..MAX_EXPIRED_PER_RUN {
        let now_ns = hrtimer_clock_read();

        // 在 base 锁内摘掉一个到期节点并置 Running/in_flight; 锁外执行回调.
        let collected = {
            let mut inner = base.base_lock.lock();
            if inner.state != BaseState::Online {
                break;
            }

            let mut found = None;
            // SAFETY: 本处持有 base 锁, 树结构不会被并发修改.
            let mut cursor = unsafe { inner.tree.first() };
            while let Some(node) = cursor {
                // SAFETY: 树中节点都由存活的 `HrTimer` 提供, 且 `node` 是首字段.
                let timer = unsafe { timer_from_node(node) };
                // SAFETY: 节点在树中即 timer 存活; 只读原子字段.
                let timer = unsafe { timer.as_ref() };
                let state = timer.state();
                if state == HrTimerState::Pending
                    && !timer.in_flight.load(Ordering::Acquire)
                    && !timer.migrating.load(Ordering::Acquire)
                    && timer.expiry_ns() <= now_ns
                {
                    let seq = timer.activation_seq();
                    let cb = timer.callback_fn();
                    found = Some((node, timer, cb, seq));
                    break;
                }
                // SAFETY: 同上.
                cursor = unsafe { RbTree::<TimerKey>::next(node) };
            }

            if let Some((node, timer, cb, seq)) = found {
                // SAFETY: `node` 刚由本 base 树返回, 仍在树中; timer 由其首字段反推.
                unsafe { inner.tree.remove(node) };
                timer.in_flight.store(true, Ordering::Release);
                timer.set_state(HrTimerState::Running);
                inner.running = inner.running.saturating_add(1);
                // SAFETY: 节点在树中 ⇒ timer 内存有效; 回调在锁外执行, 调用方契约
                // 要求回调前 timer 不释放.
                let timer_ptr = core::ptr::NonNull::from(timer);
                Some((timer_ptr, cb, seq))
            } else {
                None
            }
        };

        let Some((timer_ptr, callback, seq)) = collected else {
            break;
        };

        // SAFETY: 收集时节点仍在树中, 证明 timer 内存有效; 调用方契约保证回调
        // 期间不释放. 回调在 base 锁外执行, 允许回调内重挂/取消.
        let timer = unsafe { timer_ptr.as_ref() };
        dispatch_expired(timer, callback, seq, now_ns);

        let mut inner = base.base_lock.lock();
        inner.running = inner.running.saturating_sub(1);
    }
}

/// 查询指定 CPU 上最近的到期时间
///
/// 只扫描该 CPU 的 base；tickless 必须按 CPU 调用，不能返回全局最小值。
#[must_use]
pub fn hrtimer_next_expiry(cpu: u32) -> Option<u64> {
    let base = base_for_cpu(cpu)?;
    let inner = base.base_lock.lock();
    if inner.state != BaseState::Online {
        return None;
    }
    // SAFETY: 本处持有 base 锁.
    let mut cursor = unsafe { inner.tree.first() };
    while let Some(node) = cursor {
        // SAFETY: 节点在树中 ⇒ timer 存活; `node` 是首字段.
        let timer = unsafe { timer_from_node(node) };
        // SAFETY: `node` 由 base 树返回 ⇒ timer 存活; 只读原子状态.
        let timer = unsafe { timer.as_ref() };
        if timer.state() == HrTimerState::Pending
            && !timer.in_flight.load(Ordering::Acquire)
            && !timer.migrating.load(Ordering::Acquire)
        {
            return Some(timer.expiry_ns());
        }
        // SAFETY: 同上.
        cursor = unsafe { RbTree::<TimerKey>::next(node) };
    }
    None
}

/// 当前在所有 per-CPU base 中处于 Pending 的定时器数量.
///
/// 仅用于诊断/测试；热路径不应调用 (最坏 O(`MAX_CPUS`) 次加锁)。
#[must_use]
pub fn hrtimer_pending_count() -> usize {
    let mut total = 0;
    for base in &TIMER_BASES {
        total += base.base_lock.lock().tree.len();
    }
    total
}

/// 执行单个已到期条目的回调, 并收敛其状态.
///
/// 收集与执行之间定时器可能已被取消 (`queue_seq = 0`) 或重新入队 (新序号),
/// 此时条目的激活序号已失效 — 不得执行回调, 否则迟到回调会触碰已被复用/
/// 重新编排的状态 (timerfd 槽位复用场景下的真实缺陷). 回调内自行 `hrtimer_start`
/// 重挂时, 保留回调写入的 Pending 状态, 不被 `OneShot` 收敛覆盖.
/// 把仍属本次激活的 `Running` 收敛回 `Inactive`; 必须与 `hrtimer_start` 的
/// 「Pending 插入」在同一把 base 锁下互斥.
///
/// 锁外裸写的问题见 [`dispatch_expired`] 的 `OneShot` 分支: 另一 CPU 可能已把同一
/// timer 重挂为 Pending 并插入树, 此时再把状态覆盖为 Inactive 会留下"树中有节点、
/// 状态说未入队"的分裂态, 下一次 start 就会把同一节点插第二次。
pub(super) fn collapse_running_to_inactive(timer: &HrTimer, seq: u64) {
    let Some(base_id) = timer.base_id() else {
        // 无 base 时 start 恒 NotReady, 不存在并发插入; 直接按 seq 复核后收敛.
        if timer.state() == HrTimerState::Running && timer.activation_seq() == seq {
            timer.set_state(HrTimerState::Inactive);
            timer.queue_seq.store(0, Ordering::Release);
        }
        return;
    };
    let Some(base) = base_for_cpu(base_id) else {
        return;
    };
    let _inner = base.base_lock.lock();
    if timer.base_id() != Some(base_id) {
        return;
    }
    if timer.state() == HrTimerState::Running && timer.activation_seq() == seq {
        timer.set_state(HrTimerState::Inactive);
        timer.queue_seq.store(0, Ordering::Release);
    }
}

pub(super) fn dispatch_expired(timer: &HrTimer, callback: HrTimerCallback, seq: u64, now_ns: u64) {
    if timer.activation_seq() != seq {
        // 迟到激活. 若因取消而失效 (序号为 0), 把收集阶段置上的 Running 收敛回
        // Inactive; 若已重新入队 (序号非 0), 新激活的状态归其所有, 本处不得覆盖.
        if timer.activation_seq() == 0 && timer.state() == HrTimerState::Running {
            timer.set_state(HrTimerState::Inactive);
        }
        timer.in_flight.store(false, Ordering::Release);
        return;
    }

    // shutdown 已置关闭状态: 不再执行回调, 保持 Shutdown 并放行等待方.
    if timer.state() == HrTimerState::Shutdown {
        timer.queue_seq.store(0, Ordering::Release);
        timer.in_flight.store(false, Ordering::Release);
        return;
    }

    let restart = callback(timer, seq);

    match restart {
        HrTimerRestart::OneShot => {
            // 回调内可能已自行重挂: 仅收敛仍处于 Running 的定时器.
            //
            // 收敛必须在 base 锁内按 `(Running, seq)` 复核: 回调返回后到本处之间,
            // 另一 CPU 可经 `hrtimer_start` 把同一 timer 重新置为 Pending 并**已插入**
            // 对应 base 树。锁外无条件写 Inactive 会把新激活覆盖成"未入队", 但节点
            // 仍在树中; 下一次 start 走 Inactive 路径再插同一节点 ⇒ 树内自环
            // (`rb insert fixup cycle`, UEFI 线程压力下实测)。
            collapse_running_to_inactive(timer, seq);
        }
        HrTimerRestart::Periodic => {
            // 取消可能恰在回调执行期间发生 (置 Inactive): 此时不得重挂, 否则已取消
            // 的定时器会被回调复活. 回调自行重挂后状态为 Pending, 同样不得覆盖.
            if timer.state() == HrTimerState::Running {
                let interval = timer.interval_ns.load(Ordering::Acquire);
                if interval > 0 {
                    let old_expiry = timer.expiry_ns.load(Ordering::Acquire);
                    let new_expiry = old_expiry.saturating_add(interval);
                    // 如果已严重过期, 从当前时间开始
                    let next = if new_expiry <= now_ns {
                        now_ns.saturating_add(interval)
                    } else {
                        new_expiry
                    };
                    match hrtimer_start(timer, next) {
                        // Started: 已重挂. Shutdown: 保持 Shutdown，不得覆盖回 Inactive.
                        StartOutcome::Started(_) | StartOutcome::Shutdown => {}
                        // 框架未就绪/定时器未就绪: 本次重挂失败, 收敛回 Inactive;
                        // 迟到的 queue_seq 清零, 避免等待方误判仍 Pending.
                        StartOutcome::NotReady | StartOutcome::NotInitialized => {
                            collapse_running_to_inactive(timer, seq);
                        }
                    }
                } else {
                    collapse_running_to_inactive(timer, seq);
                }
            }
        }
    }

    // 所有路径统一放行等待方; 必须在状态收敛/重挂写入之后 (Release).
    timer.in_flight.store(false, Ordering::Release);
}
