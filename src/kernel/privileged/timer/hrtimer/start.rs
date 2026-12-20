//! 定时器启动与首次/周期入队。

use super::{
    BaseState, HRTIMER_READY, HrTimer, HrTimerState, NO_BASE, NO_CPU, Ordering, StartOutcome,
    TIMER_INIT_LOCK, TimerBase, base_for_cpu, current_cpu_for_timer, hrtimer_clock_read,
    next_activation_seq,
};

/// 启动定时器 (绝对时间)
///
/// - `Inactive`: 绑定**当前 CPU** 的 base 并入树
/// - `Pending` / `Running`: 使用已有 `base_id`, 不跨 CPU 搬迁
/// - `Uninit` / `Shutdown`: 分别返回 `NotInitialized` / `Shutdown`
///
/// 成功返回 [`StartOutcome::Started`] 及本次激活的序号；失败返回明确原因。
///
/// # Arguments
/// * `timer` - 定时器对象 (必须已 init)
/// * `expiry_ns` - 绝对到期时间 (纳秒)
///
/// # Safety
///
/// - `timer` 在回调触发前保持有效内存
/// - 回调在 base 锁释放后执行, 允许在回调内调用本函数 (timerfd 周期路径)
pub fn hrtimer_start(timer: &HrTimer, expiry_ns: u64) -> StartOutcome {
    start_with_ready(timer, expiry_ns, HRTIMER_READY.load(Ordering::Acquire))
}

/// `hrtimer_start` 的框架就绪维单点实现
///
/// `ready` 显式传入，便于 host 测试覆盖 `NotReady` 而不改写全局就绪位
/// (全局位被并行用例共享，翻转会误伤其它测试).
pub(super) fn start_with_ready(timer: &HrTimer, expiry_ns: u64, ready: bool) -> StartOutcome {
    if !ready {
        return StartOutcome::NotReady;
    }
    match timer.state() {
        HrTimerState::Uninit => StartOutcome::NotInitialized,
        HrTimerState::Shutdown => StartOutcome::Shutdown,
        HrTimerState::Inactive => start_inactive(timer, expiry_ns),
        HrTimerState::Pending | HrTimerState::Running => start_bound(timer, expiry_ns),
    }
}

/// `Inactive -> Pending`: 取 `TIMER_INIT_LOCK` 串行化首次绑定。
pub(super) fn start_inactive(timer: &HrTimer, expiry_ns: u64) -> StartOutcome {
    let Some(cpu) = current_cpu_for_timer() else {
        return StartOutcome::NotReady;
    };
    start_inactive_on(timer, expiry_ns, cpu)
}

/// 解析 `Inactive` 定时器的实际落点：源 base `Quiescing`/`Offline` 时改绑
/// `quiesce_target`；没有可用目标返回 `None`。只在源/目标 base 锁内各看一眼，
/// 不双持两把 base 锁。
pub(super) fn resolve_start_cpu(cpu: u32) -> Option<u32> {
    let base = base_for_cpu(cpu)?;
    let (state, target) = {
        let inner = base.base_lock.lock();
        (inner.state, inner.quiesce_target)
    };
    match state {
        BaseState::Online => Some(cpu),
        BaseState::Quiescing => {
            let target = u32::from(target);
            if target == u32::from(NO_CPU) || target == cpu {
                return None;
            }
            let target_base = base_for_cpu(target)?;
            if target_base.base_lock.lock().state == BaseState::Online {
                Some(target)
            } else {
                None
            }
        }
        BaseState::Offline => None,
    }
}

/// `start_inactive` 的显式 CPU 版本 (host 测试用它覆盖多 base 隔离).
pub(super) fn start_inactive_on(timer: &HrTimer, expiry_ns: u64, cpu: u32) -> StartOutcome {
    let Some(cpu) = resolve_start_cpu(cpu) else {
        return StartOutcome::NotReady;
    };
    let _init = TIMER_INIT_LOCK.lock();
    match timer.state() {
        HrTimerState::Inactive => {}
        HrTimerState::Uninit => return StartOutcome::NotInitialized,
        HrTimerState::Shutdown => return StartOutcome::Shutdown,
        HrTimerState::Pending | HrTimerState::Running => return StartOutcome::NotReady,
    }

    let Some(base) = base_for_cpu(cpu) else {
        return StartOutcome::NotReady;
    };
    let mut inner = base.base_lock.lock();
    if inner.state != BaseState::Online || timer.state() != HrTimerState::Inactive {
        return StartOutcome::NotReady;
    }

    let seq = next_activation_seq();
    timer.base_id.store(cpu, Ordering::Release);
    timer.expiry_ns.store(expiry_ns, Ordering::Release);
    timer.queue_seq.store(seq, Ordering::Release);
    timer.set_node_key(expiry_ns, seq);
    timer.set_state(HrTimerState::Pending);
    // SAFETY: `timer` 是 `&HrTimer`, 地址非空; 节点存活由 `hrtimer_start` 的 `# Safety` 契约承担.
    unsafe { inner.tree.insert(timer.node_ptr()) };
    StartOutcome::Started(seq)
}

/// `Pending` / `Running` 的重挂: 只取已有 base 锁。
///
/// 源 base 处于 `Quiescing` 时（CPU offline 或回调内 Periodic 续期），把 timer
/// 从源树摘下、置 `migrating`，释放源锁后再插 `quiesce_target`；全程不双持
/// 两把 base 锁。`Pending` 的旧节点按原键摘除，新激活分配新 `seq`。
pub(super) fn start_bound(timer: &HrTimer, expiry_ns: u64) -> StartOutcome {
    let Some(base_id) = timer.base_id() else {
        return StartOutcome::NotReady;
    };
    let Some(base) = base_for_cpu(base_id) else {
        return StartOutcome::NotReady;
    };
    let mut inner = base.base_lock.lock();

    match timer.state() {
        HrTimerState::Uninit => return StartOutcome::NotInitialized,
        HrTimerState::Shutdown => return StartOutcome::Shutdown,
        HrTimerState::Inactive => return StartOutcome::NotReady,
        HrTimerState::Pending | HrTimerState::Running => {}
    }
    if timer.migrating.load(Ordering::Acquire) {
        return StartOutcome::NotReady;
    }
    if timer.base_id() != Some(base_id) {
        return StartOutcome::NotReady;
    }

    let old_state = timer.state();
    match inner.state {
        BaseState::Online => {
            if old_state == HrTimerState::Pending {
                // SAFETY: Pending 的节点必在该 base 树中; 移除后节点即将以新键重新插入.
                unsafe { inner.tree.remove(timer.node_ptr()) };
            }

            let seq = next_activation_seq();
            timer.expiry_ns.store(expiry_ns, Ordering::Release);
            timer.queue_seq.store(seq, Ordering::Release);
            timer.set_node_key(expiry_ns, seq);
            timer.set_state(HrTimerState::Pending);
            // SAFETY: 同上; 两种入口都保证 timer 内存在回调前有效.
            unsafe { inner.tree.insert(timer.node_ptr()) };
            StartOutcome::Started(seq)
        }
        BaseState::Quiescing => {
            let target = u32::from(inner.quiesce_target);
            if target == u32::from(NO_CPU) || target == base_id {
                return StartOutcome::NotReady;
            }
            if old_state == HrTimerState::Pending {
                // SAFETY: Pending 的节点必在该 base 树中; 本处摘下后由目标 base 重插.
                unsafe { inner.tree.remove(timer.node_ptr()) };
            }
            inner.migrations = inner.migrations.saturating_add(1);
            timer.migrating.store(true, Ordering::Release);
            drop(inner);
            start_bound_on_target(timer, expiry_ns, target, base)
        }
        BaseState::Offline => StartOutcome::NotReady,
    }
}

/// 把 `start_bound` 从 `Quiescing` 源 base 摘下的 timer 插入目标 base。
///
/// 目标 base 已由 quiesce 协议保证在线；本处只锁目标 base，不同时持源锁。
pub(super) fn start_bound_on_target(
    timer: &HrTimer,
    expiry_ns: u64,
    target: u32,
    source: &'static TimerBase,
) -> StartOutcome {
    let Some(base) = base_for_cpu(target) else {
        // 协议上 quiesce_target 必为有效在线索引; 防御性回滚, 不把半迁移的
        // timer 留在源 base 之外 (否则 quiesce 的 migrations 永远不归零).
        timer.migrating.store(false, Ordering::Release);
        timer.base_id.store(NO_BASE, Ordering::Release);
        timer.set_state(HrTimerState::Inactive);
        let mut source_inner = source.base_lock.lock();
        source_inner.migrations = source_inner.migrations.saturating_sub(1);
        return StartOutcome::NotReady;
    };
    let mut inner = base.base_lock.lock();
    debug_assert_eq!(
        inner.state,
        BaseState::Online,
        "quiesce_target 必须在迁移期间保持在线"
    );

    let seq = next_activation_seq();
    timer.base_id.store(target, Ordering::Release);
    timer.expiry_ns.store(expiry_ns, Ordering::Release);
    timer.queue_seq.store(seq, Ordering::Release);
    timer.set_node_key(expiry_ns, seq);
    timer.set_state(HrTimerState::Pending);
    // SAFETY: 节点已从源树摘下且 timer 存活; 目标树锁内插入, 不与源锁双持.
    unsafe { inner.tree.insert(timer.node_ptr()) };
    timer.migrating.store(false, Ordering::Release);
    drop(inner);
    // 迁移计数在目标插入后回落: quiesce 只有看到它归零才会把源 base 置 Offline.
    let mut source_inner = source.base_lock.lock();
    source_inner.migrations = source_inner.migrations.saturating_sub(1);
    StartOutcome::Started(seq)
}

/// 启动定时器 (相对时间)
///
/// 便捷接口: 从当前时间起延迟 `delay_ns` 纳秒后触发。
/// 未入队时返回 [`StartOutcome`] 的失败原因。
pub fn hrtimer_start_rel(timer: &HrTimer, delay_ns: u64) -> StartOutcome {
    let now = hrtimer_clock_read();
    hrtimer_start(timer, now.saturating_add(delay_ns))
}

/// 启动周期定时器
///
/// 首次在 `delay_ns` 纳秒后触发, 之后每 `interval_ns` 纳秒触发一次。
/// 未入队时返回 [`StartOutcome`] 的失败原因。
pub fn hrtimer_start_periodic(timer: &HrTimer, delay_ns: u64, interval_ns: u64) -> StartOutcome {
    timer.interval_ns.store(interval_ns, Ordering::Release);
    hrtimer_start_rel(timer, delay_ns)
}
