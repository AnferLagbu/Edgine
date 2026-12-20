//! 每 CPU timer base 初始化、上线/下线与待触发迁移。

use super::{
    BaseState, HRTIMER_READY, HrTimerState, NO_BASE, NO_CPU, ONLINE_BASE_COUNT, Ordering, RbTree,
    TIMER_BASES, TIMER_INIT_LOCK, TimerBase, TimerKey, base_for_cpu, current_cpu_for_timer, smp,
    timer_from_node,
};

// ============================================================================
// 公共 API
// ============================================================================

/// 初始化 hrtimer 框架
///
/// 在内核启动早期调用一次。按 `smp::is_cpu_online` (BSP 自身始终视为在线)
/// 复位各 base：在线 CPU 置 `Online`，未上线 CPU 保持 `Offline`。AP 在本核
/// 开始调度前调用 [`hrtimer_cpu_online`] 上线自己的 base。
///
/// 本函数只能在无活动定时器时调用。
pub fn hrtimer_init() {
    let _init = TIMER_INIT_LOCK.lock();
    let current = current_cpu_for_timer();
    let mut online_count = 0u32;
    for (cpu, base) in TIMER_BASES.iter().enumerate() {
        let mut inner = base.base_lock.lock();
        inner.tree.clear();
        inner.running = 0;
        inner.migrations = 0;
        inner.quiesce_target = NO_CPU;
        let cpu_id = u32::try_from(cpu).unwrap_or(NO_BASE);
        let online = current == Some(cpu_id) || smp::is_cpu_online(cpu_id);
        inner.state = if online {
            online_count = online_count.saturating_add(1);
            BaseState::Online
        } else {
            BaseState::Offline
        };
    }
    ONLINE_BASE_COUNT.store(online_count, Ordering::Release);
    HRTIMER_READY.store(true, Ordering::Release);
}

/// 检查 hrtimer 框架是否已初始化
pub fn is_hrtimer_ready() -> bool {
    HRTIMER_READY.load(Ordering::Acquire)
}

/// timer 侧 CPU 上下线错误
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuTimerError {
    /// 目标 CPU 不存在、等于源 CPU，或目标 base 不处于 `Online`
    NoOnlineTarget,
    /// 源 CPU 是最后一个在线 CPU，不允许下线
    LastOnlineCpu,
    /// 源 base 已在 quiesce，或迁移状态冲突
    Busy,
}

/// CPU 上线时复位本核 base
///
/// 平台在本核开始调度前调用。若 base 已 `Online` 则幂等；`Offline` 则清空树、
/// 复位 `running` 并置 `Online`。**不做反向迁移**：原先迁走的 timer 不自动搬回，
/// 新 `start` 才按当前 CPU 绑定。
pub fn hrtimer_cpu_online(cpu: u32) {
    let Some(base) = base_for_cpu(cpu) else {
        return;
    };
    // 与 `hrtimer_init` 的全 base 复位串行: AP 上线不能和 boot 的"按实际在线
    // CPU 重置"交错, 否则在线计数会被两边各加一次. 锁序同 init: INIT -> BASE.
    let _init = TIMER_INIT_LOCK.lock();
    let mut inner = base.base_lock.lock();
    if inner.state == BaseState::Online {
        return;
    }
    debug_assert!(
        inner.tree.is_empty(),
        "CPU online 时 base 树非空: quiesce 未完成或平台协议违约"
    );
    inner.tree.clear();
    inner.running = 0;
    inner.migrations = 0;
    inner.quiesce_target = NO_CPU;
    inner.state = BaseState::Online;
    ONLINE_BASE_COUNT.fetch_add(1, Ordering::AcqRel);
}

/// CPU 下线前 quiesce 本核 timer base，并把 Pending timer 迁到 `target`
///
/// 调用约束：必须由平台 offline 线程在进程上下文调用，且不得在源 CPU 上等待；
/// `target` 在 quiesce 期间保持在线；同一时刻只有一个 CPU 执行 quiesce。
///
/// 流程：源 base 置 `Quiescing` 并记录 `quiesce_target` → 逐个把 Pending 节点
/// 离源、插目标（迁移保留 `expiry_ns`/`seq`，置 `migrating` 瞬态）→ 等待源
/// `running` 归零 → 置 `Offline`。迁移不双持源/目标 base 锁；`start` 在迁移中
/// 返回 `NotReady`，`try_cancel` 返回 `Busy`，`cancel` 等待瞬态清零后重试。
///
/// # Errors
///
/// - [`CpuTimerError::NoOnlineTarget`]：目标非法/离线
/// - [`CpuTimerError::LastOnlineCpu`]：源是最后一个在线 CPU
/// - [`CpuTimerError::Busy`]：源 base 已在 quiesce 或不在 `Online`
pub fn hrtimer_cpu_quiesce(cpu: u32, target: u32) -> Result<(), CpuTimerError> {
    if cpu == target {
        return Err(CpuTimerError::NoOnlineTarget);
    }
    let Some(source) = base_for_cpu(cpu) else {
        return Err(CpuTimerError::NoOnlineTarget);
    };
    let Some(target_base) = base_for_cpu(target) else {
        return Err(CpuTimerError::NoOnlineTarget);
    };
    if ONLINE_BASE_COUNT.load(Ordering::Acquire) <= 1 {
        // 只剩当前 CPU: 没有其它在线 CPU 可承接, 先报"最后一个在线 CPU"
        // (此时 target 即便索引有效也必然离线, 不把协议错误报成 NoOnlineTarget).
        return Err(CpuTimerError::LastOnlineCpu);
    }
    if target_base.base_lock.lock().state != BaseState::Online {
        return Err(CpuTimerError::NoOnlineTarget);
    }
    {
        let mut inner = source.base_lock.lock();
        if inner.state != BaseState::Online {
            return Err(CpuTimerError::Busy);
        }
        inner.state = BaseState::Quiescing;
        inner.quiesce_target = u16::try_from(target).unwrap_or(NO_CPU);
    }

    loop {
        if migrate_one_pending(source, target_base, target) {
            continue;
        }
        let done = {
            let inner = source.base_lock.lock();
            debug_assert!(
                inner.tree.is_empty(),
                "Quiescing base 树非空但没有可迁移的 Pending 节点"
            );
            inner.tree.is_empty() && inner.running == 0 && inner.migrations == 0
        };
        if done {
            break;
        }
        core::hint::spin_loop();
    }

    {
        let mut inner = source.base_lock.lock();
        debug_assert!(
            inner.tree.is_empty() && inner.running == 0 && inner.migrations == 0,
            "quiesce 收敛时源 base 仍有活动条目"
        );
        inner.state = BaseState::Offline;
        inner.quiesce_target = NO_CPU;
    }
    ONLINE_BASE_COUNT.fetch_sub(1, Ordering::AcqRel);
    Ok(())
}

/// 从源 base 摘一个 Pending timer，以原 `expiry_ns`/`seq` 插入目标 base.
///
/// 返回 `false` 表示当前没有可迁移节点（可能正有回调在途，由调用方继续等）。
/// 源锁与目标锁不重叠：摘除并置 `migrating` 后释放源锁，再锁目标插入。
pub(super) fn migrate_one_pending(
    source: &'static TimerBase,
    target_base: &'static TimerBase,
    target: u32,
) -> bool {
    let Some((timer_ptr, expiry_ns, seq)) = ({
        let mut inner = source.base_lock.lock();
        // SAFETY: 本处持源 base 锁, 树结构不会被并发修改.
        let mut cursor = unsafe { inner.tree.first() };
        let mut found = None;
        while let Some(node) = cursor {
            // SAFETY: 树中节点由存活 `HrTimer` 提供; node 是首字段.
            let timer = unsafe { timer_from_node(node) };
            // SAFETY: 节点在树中 ⇒ timer 存活; 只读原子字段.
            let timer = unsafe { timer.as_ref() };
            if timer.state() == HrTimerState::Pending && !timer.migrating.load(Ordering::Acquire) {
                let expiry_ns = timer.expiry_ns();
                let seq = timer.activation_seq();
                found = Some((node, timer, expiry_ns, seq));
                break;
            }
            // SAFETY: 同上.
            cursor = unsafe { RbTree::<TimerKey>::next(node) };
        }
        if let Some((node, timer, expiry_ns, seq)) = found {
            // SAFETY: node 刚由源树返回, 仍在树中; 摘除后由目标树重插.
            unsafe { inner.tree.remove(node) };
            inner.migrations = inner.migrations.saturating_add(1);
            timer.migrating.store(true, Ordering::Release);
            let timer_ptr = core::ptr::NonNull::from(timer);
            Some((timer_ptr, expiry_ns, seq))
        } else {
            None
        }
    }) else {
        return false;
    };

    // SAFETY: 摘除源树后 timer 尚未被释放 (hrtimer_cancel 返回/超时前保持其存活);
    // migrating=true 阻止取消/重挂.
    let timer = unsafe { timer_ptr.as_ref() };
    let mut inner = target_base.base_lock.lock();
    debug_assert_eq!(
        inner.state,
        BaseState::Online,
        "quiesce_target 必须在迁移期间保持在线"
    );
    timer.base_id.store(target, Ordering::Release);
    timer.expiry_ns.store(expiry_ns, Ordering::Release);
    timer.queue_seq.store(seq, Ordering::Release);
    timer.set_node_key(expiry_ns, seq);
    timer.set_state(HrTimerState::Pending);
    // SAFETY: 已离源树, timer 存活; 目标锁内插入, 不与源锁双持.
    unsafe { inner.tree.insert(timer.node_ptr()) };
    timer.migrating.store(false, Ordering::Release);
    drop(inner);
    // 目标插入完成后才回落源迁移计数; 期间 quiesce 不会宣告源 base Offline.
    let mut source_inner = source.base_lock.lock();
    source_inner.migrations = source_inner.migrations.saturating_sub(1);
    true
}
