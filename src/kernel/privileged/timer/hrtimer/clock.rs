//! hrtimer 时钟源读取与高精度 sleep。

use super::{
    AtomicBool, HRTIMER_READY, HrTimer, HrTimerRestart, KernelError, Ordering, StartOutcome,
    hrtimer_cancel, hrtimer_start_rel,
};

// ============================================================================
// 时钟源
// ============================================================================

/// 读取当前时间 (纳秒, 单调递增)
///
/// 直接取 `tick` 的纳秒视图 —— 全内核只有一个时基 (同一个锚点 + 同一个自由
/// 计数器), hrtimer 不另开一条换算路径 (旧形态: 已校准走 `cycles × 1e9 / freq`,
/// 未校准走 `ticks_to_ns(get_ticks())`, 两条路径的历元与粒度并不一致).
///
/// # 精度
///
/// - 硬件时基已建立 (`x86_64`: TSC, aarch64: `CNTPCT_EL0`): 计数器粒度 (亚 tick)
/// - 未建立: tick 粒度 (毫秒级)
#[must_use]
pub fn hrtimer_clock_read() -> u64 {
    crate::privileged::timer::tick::get_uptime_ns()
}

// ============================================================================
// I-50: hrtimer_sleep — 高精度 sleep 公共 API
// ============================================================================

/// 高精度 sleep (纳秒)
///
/// 用 hrtimer 机制 sleep 指定时长, 由 `hrtimer_run_queues()` 在 tick handler
/// 中统一触发 (见 `tick::on_timer_interrupt`). 精度高于 `timer_sleep(ms)` (毫秒级).
///
/// # 阻塞模型
///
/// 当前实现是 **busy-wait** (spin on atomic flag), 不让出 CPU. 适用于:
/// - 短延时 (< 1ms, 让出 CPU 调度开销更大)
/// - 中断上下文外
/// - 精度敏感场景 (网络超时, 设备探测重试)
///
/// # 后续优化 (后续阶段, 本 fix 不阻塞)
/// - 阻塞式 sleep: 注册定时器后调 `scheduler_yield`, 定时器 ISR 唤醒
/// - per-CPU timer 队列已由条目 3 落地 (`TimerBase`)
///
/// # Arguments
/// * `delay_ns` - 延迟时长 (纳秒, 0 = 立即返回)
///
/// # Returns
/// * `Ok(())`  - sleep 成功
/// * `Err(KernelError::NotInitialized)` - hrtimer 框架未初始化 (`hrtimer_init()` 未调用)
///
/// # Errors
/// 当 hrtimer 框架尚未初始化 (`HRTIMER_READY == false`) 时返回 `Err(KernelError::NotInitialized)`.
pub fn hrtimer_sleep(delay_ns: u64) -> Result<(), KernelError> {
    static SLEEP_FLAG: AtomicBool = AtomicBool::new(false);
    const SLEEP_WAIT_BOUND: u32 = 1_000_000_000; // ~1s @ 1GHz spin_loop
    if delay_ns == 0 {
        return Ok(());
    }
    if !HRTIMER_READY.load(Ordering::Acquire) {
        return Err(KernelError::NotInitialized);
    }

    // 闭包用 static 状态在 ISR (hrtimer 回调) 与调用方 (本函数) 之间传递完成信号.
    // SAFETY: SLEEP_FLAG 仅为本函数独占, 不会跨调用并发 (单线程执行模型).

    let timer = HrTimer::uninit();
    timer.init(|_t, _seq| {
        // SLEEP_FLAG 为原子量, 回调仅 store true.
        SLEEP_FLAG.store(true, Ordering::Release);
        HrTimerRestart::OneShot
    });

    match hrtimer_start_rel(&timer, delay_ns) {
        StartOutcome::Started(_) => {}
        StartOutcome::NotReady => return Err(KernelError::NotReady),
        StartOutcome::NotInitialized => return Err(KernelError::NotInitialized),
        StartOutcome::Shutdown => return Err(KernelError::InvalidArgument),
    }

    // 自旋等待. hrtimer_run_queues 会在下一个 tick (或下次硬件定时器中断)
    // 处理到期定时器, 触发回调 set SLEEP_FLAG=true.
    let mut spins: u32 = 0;
    while !SLEEP_FLAG.load(Ordering::Acquire) {
        core::hint::spin_loop();
        spins = spins.saturating_add(1);
        if spins >= SLEEP_WAIT_BOUND {
            // 兜底: 超时仍按已完成返回, 不让进程卡死
            break;
        }
    }
    SLEEP_FLAG.store(false, Ordering::Release);
    // 契约 (见模块 Safety): timer 内存必须在 Pending/Running 期间有效. 本函数的
    // timer 在栈上, 返回前必须确保它不再留在队列中 —— 超时退路下它仍是 Pending.
    let _ = hrtimer_cancel(&timer);
    Ok(())
}
