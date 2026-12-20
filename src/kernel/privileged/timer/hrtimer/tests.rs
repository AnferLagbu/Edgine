use super::*;
use alloc::boxed::Box;
use core::sync::atomic::AtomicU32;

/// `TIMER_BASES` 是进程级单例: 队列相关用例串行执行, 避免并行测试互相清空/入队.
///
/// 用 AtomicBool 自旋而非 `std::sync::Mutex`: 本文件属生产模块, 引入一把仅测试
/// 使用的锁会污染 `audit_deadlock_matrix` 的锁类表 (该腿不区分 `cfg(test)`).
static QUEUE_TEST_BUSY: AtomicBool = AtomicBool::new(false);

struct QueueTestGuard;

impl QueueTestGuard {
    fn acquire() -> Self {
        while QUEUE_TEST_BUSY.swap(true, Ordering::Acquire) {
            std::thread::yield_now();
        }
        Self
    }
}

impl Drop for QueueTestGuard {
    fn drop(&mut self) {
        QUEUE_TEST_BUSY.store(false, Ordering::Release);
    }
}

fn serialize_queue_tests() -> QueueTestGuard {
    QueueTestGuard::acquire()
}

/// 该 timer 所属 base 的树是否仍持有其节点 (只比较指针, 不解引用).
fn queue_contains(timer: &HrTimer) -> bool {
    let Some(base_id) = timer.base_id() else {
        return false;
    };
    let Some(base) = base_for_cpu(base_id) else {
        return false;
    };
    let inner = base.base_lock.lock();
    // SAFETY: 本处持有 base 锁, 测试串行访问树.
    let mut cursor = unsafe { inner.tree.first() };
    while let Some(node) = cursor {
        // SAFETY: 节点在树中 ⇒ timer 存活.
        let candidate = unsafe { timer_from_node(node) };
        if core::ptr::eq(candidate.as_ptr(), timer) {
            return true;
        }
        // SAFETY: 同上.
        cursor = unsafe { RbTree::<TimerKey>::next(node) };
    }
    false
}

fn current_cpu() -> u32 {
    smp::current_cpu_index()
}

/// 模拟 `run_queues` 的收集动作: 从所属 base 树摘节点、置 Running/in_flight.
fn simulate_collected(timer: &HrTimer) {
    let base_id = timer.base_id().expect("Pending 定时器必须已绑定 base");
    let base = base_for_cpu(base_id).expect("base 必须存在");
    let mut inner = base.base_lock.lock();
    // SAFETY: Pending 节点在树中; 测试串行且 timer 存活.
    unsafe { inner.tree.remove(timer.node_ptr()) };
    inner.running = inner.running.saturating_add(1);
    timer.in_flight.store(true, Ordering::Release);
    timer.set_state(HrTimerState::Running);
}

/// 断言启动成功并返回非零入队序号.
fn expect_started(outcome: StartOutcome) -> u64 {
    match outcome {
        StartOutcome::Started(seq) => {
            assert_ne!(seq, 0, "Started 必须携带非零序号");
            seq
        }
        StartOutcome::NotReady | StartOutcome::NotInitialized | StartOutcome::Shutdown => {
            panic!("定时器未入队: {outcome:?}")
        }
    }
}

#[test]
fn test_base_inner_stays_within_image_budget() {
    // K-08: `TIMER_BASES` 是 MAX_CPUS=1024 个常驻 base; `BaseInner` 超过
    // 24 字节会把 x86 内核镜像重新顶过 `USER_CODE_BASE`. 本断言锁住预算.
    assert!(
        core::mem::size_of::<BaseInner>() <= 24,
        "BaseInner 超预算: {} bytes",
        core::mem::size_of::<BaseInner>()
    );
}

#[test]
fn test_hrtimer_state_encoding() {
    assert_eq!(HrTimerState::Uninit as u64, 0);
    assert_eq!(HrTimerState::Inactive as u64, 1);
    assert_eq!(HrTimerState::Pending as u64, 2);
    assert_eq!(HrTimerState::Running as u64, 3);
    assert_eq!(HrTimerState::Shutdown as u64, 4);
}

#[test]
fn test_hrtimer_uninit() {
    let timer = HrTimer::uninit();
    assert_eq!(timer.state(), HrTimerState::Uninit);
    assert_eq!(timer.expiry_ns(), 0);
    assert_eq!(timer.interval_ns(), 0);
    assert!(!timer.is_pending());
}

#[test]
fn test_hrtimer_init() {
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    assert_eq!(timer.state(), HrTimerState::Inactive);
}

#[test]
fn test_start_uninit_is_rejected() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    assert_eq!(
        hrtimer_start(&timer, hrtimer_clock_read().saturating_add(1_000_000_000)),
        StartOutcome::NotInitialized
    );
    assert!(!queue_contains(&timer));
    assert_eq!(timer.state(), HrTimerState::Uninit);
}

#[test]
fn test_start_outcome_reports_not_ready() {
    let _serial = serialize_queue_tests();
    let timer = HrTimer::uninit();
    assert_eq!(
        start_with_ready(
            &timer,
            hrtimer_clock_read().saturating_add(1_000_000_000),
            false
        ),
        StartOutcome::NotReady
    );
}

#[test]
fn test_init_rejects_active_timer() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));
    assert_eq!(timer.try_init(noop_callback), Err(InitError::Pending));

    // Running 也必须拒绝 (按真实收集语义先摘树).
    simulate_collected(&timer);
    assert_eq!(timer.try_init(noop_callback), Err(InitError::Running));

    // 模拟回调在途但状态已收敛: in_flight 非零也必须拒绝初始化.
    timer.set_state(HrTimerState::Inactive);
    timer.in_flight.store(true, Ordering::Release);
    assert_eq!(timer.try_init(noop_callback), Err(InitError::InFlight));
    timer.in_flight.store(false, Ordering::Release);
    let _ = hrtimer_try_cancel(&timer);
}

#[test]
fn test_hrtimer_forward() {
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    timer.interval_ns.store(1_000_000, Ordering::Release); // 1ms
    timer.expiry_ns.store(5_000_000, Ordering::Release); // 5ms

    // 当前时间 8ms: 自 5ms 起按 1ms 推进, 到期时间须 > 当前时间,
    // 故 5→6→7→8→9 共跳过 4 个周期 (2026-09-24 UT-06 实测修正原断言 3/8ms).
    let skipped = timer.forward(8_000_000);
    assert_eq!(skipped, 4);
    assert_eq!(timer.expiry_ns(), 9_000_000);

    // 当前时间 7ms, 未超过到期时间, 不跳过
    let skipped = timer.forward(7_000_000);
    assert_eq!(skipped, 0);
}

#[test]
fn test_hrtimer_forward_zero_interval() {
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    timer.expiry_ns.store(5_000_000, Ordering::Release);
    let skipped = timer.forward(10_000_000);
    assert_eq!(skipped, 0);
}

#[test]
fn test_hrtimer_clock_read_monotonic() {
    // 单一时基: 时钟读数取自 `tick` 纳秒视图, 两次读取不得回退.
    let t1 = hrtimer_clock_read();
    let t2 = hrtimer_clock_read();
    assert!(t2 >= t1, "clock must not rewind");
}

#[test]
fn test_cancel_while_inactive() {
    let _serial = serialize_queue_tests();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    let cancelled = hrtimer_cancel(&timer);
    assert!(!cancelled); // 未入队, 取消返回 false
}

#[test]
fn test_per_cpu_base_isolation() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    hrtimer_cpu_online(1);

    let timer0 = HrTimer::uninit();
    timer0.init(noop_callback);
    let timer1 = HrTimer::uninit();
    timer1.init(noop_callback);

    expect_started(start_inactive_on(&timer0, 0, 0));
    expect_started(start_inactive_on(&timer1, 0, 1));
    assert_eq!(timer0.base_id(), Some(0));
    assert_eq!(timer1.base_id(), Some(1));
    assert_eq!(hrtimer_pending_count(), 2);
    assert_eq!(hrtimer_next_expiry(0), Some(0));
    assert_eq!(hrtimer_next_expiry(1), Some(0));

    // CPU0 分发只摘自己的树, CPU1 的定时器保持 Pending.
    hrtimer_run_queues(0);
    assert_eq!(timer0.state(), HrTimerState::Inactive);
    assert_eq!(timer1.state(), HrTimerState::Pending);
    assert_eq!(hrtimer_pending_count(), 1);

    hrtimer_run_queues(1);
    assert_eq!(timer1.state(), HrTimerState::Inactive);
    assert_eq!(hrtimer_pending_count(), 0);
    hrtimer_init();
}

#[test]
fn test_offline_or_invalid_cpu_has_no_fallback() {
    let _serial = serialize_queue_tests();
    hrtimer_init();

    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    {
        let mut inner = base_for_cpu(0).expect("base0").base_lock.lock();
        inner.state = BaseState::Offline;
    }
    assert_eq!(
        start_inactive_on(&timer, 0, 0),
        StartOutcome::NotReady,
        "离线 base 必须拒绝, 不得落到全局后备队列"
    );
    assert_eq!(timer.state(), HrTimerState::Inactive);
    assert_eq!(timer.base_id(), None);
    assert_eq!(hrtimer_pending_count(), 0);

    assert_eq!(
        start_inactive_on(&timer, 0, MAX_CPUS as u32),
        StartOutcome::NotReady,
        "超出容量的 CPU 索引必须拒绝"
    );
    hrtimer_init(); // 恢复 base0 状态
}

#[test]
fn test_next_expiry_empty() {
    // UT-06 (2026-09-24): 先 hrtimer_init() 清空所有 base 使断言与环境无关;
    // TIMER_BASES 是进程级单例, 本用例与其它队列用例经 QUEUE_TEST_LOCK 串行.
    let _serial = serialize_queue_tests();
    hrtimer_init();
    assert!(hrtimer_next_expiry(current_cpu()).is_none());
}

#[test]
fn test_pending_count_empty() {
    // UT-06 (2026-09-24): 同上, 清空队列后待触发数必为 0.
    let _serial = serialize_queue_tests();
    hrtimer_init();
    assert_eq!(hrtimer_pending_count(), 0);
}

#[test]
fn test_cancel_removes_timer_from_queue() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));
    assert!(queue_contains(&timer), "启动后队列必须持有该 timer");

    assert!(hrtimer_cancel(&timer));
    assert!(
        !queue_contains(&timer),
        "取消必须在 base 锁内真出队 —— 否则调用方释放 timer 后树持悬垂 NonNull"
    );
}

#[test]
fn test_try_cancel_pending_and_busy() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));

    assert_eq!(
        hrtimer_try_cancel(&timer),
        CancelOutcome::Cancelled,
        "Pending 激活必须被 try_cancel 摘除"
    );
    assert!(!queue_contains(&timer));
    assert_eq!(timer.state(), HrTimerState::Inactive);

    // 模拟 run_queues 已收集、回调在途: try_cancel 必须报 Busy 且不摘队列.
    timer.init(noop_callback);
    expect_started(hrtimer_start(&timer, 0));
    simulate_collected(&timer);
    assert_eq!(
        hrtimer_try_cancel(&timer),
        CancelOutcome::Busy,
        "在途回调未退出前不得承诺可释放"
    );
    timer.in_flight.store(false, Ordering::Release);
    timer.set_state(HrTimerState::Inactive);
    timer.queue_seq.store(0, Ordering::Release);
    let _ = hrtimer_try_cancel(&timer);
}

#[test]
fn test_shutdown_rejects_restart_until_init() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));
    assert!(queue_contains(&timer));

    hrtimer_shutdown(&timer);
    assert!(!queue_contains(&timer), "shutdown 后队列不得再持有该 timer");
    assert_eq!(timer.state(), HrTimerState::Shutdown);
    assert_eq!(hrtimer_pending_count(), 0);

    // Shutdown 状态: 直接 start 不得复活.
    assert_eq!(
        hrtimer_start(&timer, hrtimer_clock_read().saturating_add(1_000_000_000)),
        StartOutcome::Shutdown
    );
    assert_eq!(hrtimer_pending_count(), 0, "shutdown 后 start 必须被拒绝");

    // init 清除 Shutdown 后可重新使用.
    timer.init(noop_callback);
    assert_eq!(timer.state(), HrTimerState::Inactive);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));
    assert!(hrtimer_cancel(&timer));
    assert_eq!(hrtimer_pending_count(), 0);
}

#[test]
fn test_blocking_cancel_waits_for_in_flight() {
    use std::time::{Duration, Instant};

    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));
    // 模拟 run_queues 已收集、回调在途.
    simulate_collected(&timer);

    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            timer.in_flight.store(false, Ordering::Release);
            timer.set_state(HrTimerState::Inactive);
            timer.queue_seq.store(0, Ordering::Release);
        });
        // Busy → 等 in_flight 清零 → 重试; 回调已自行收敛为 Inactive.
        assert!(!hrtimer_cancel(&timer));
    });
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "cancel 必须等到在途回调退出, 不得提前返回"
    );
    assert!(!queue_contains(&timer));
}

#[test]
fn test_shutdown_waits_for_migration_before_unlink() {
    use std::time::{Duration, Instant};

    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(hrtimer_start(
        &timer,
        hrtimer_clock_read().saturating_add(1_000_000_000),
    ));
    timer.migrating.store(true, Ordering::Release);

    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(50));
            timer.migrating.store(false, Ordering::Release);
        });
        hrtimer_shutdown(&timer);
    });
    assert!(
        started.elapsed() >= Duration::from_millis(40),
        "shutdown 必须等迁移瞬态结束, 不得在错误 base 上摘节点"
    );
    assert_eq!(timer.state(), HrTimerState::Shutdown);
    assert!(!queue_contains(&timer));
}

#[test]
fn test_cancel_then_drop_leaves_nothing_to_dispatch() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = Box::new(HrTimer::uninit());
    timer.init(cancelled_timer_callback);
    // 已到期: 若取消未出队, 下一次 run_queues 会踩释放后的内存.
    expect_started(hrtimer_start(&timer, 0));
    assert!(hrtimer_cancel(&timer));
    assert!(!queue_contains(&timer), "取消后队列不得再持有该 timer");
    drop(timer);

    hrtimer_run_queues(current_cpu());
    assert_eq!(
        CANCELLED_CALLS.load(Ordering::Relaxed),
        0,
        "已取消并释放的 timer 不得再被调度"
    );
}

#[test]
fn test_init_through_shared_ref_replaces_callback() {
    // init 只接收 &self: 回调指针经原子量替换, 跨核读取不会撕裂/无需 &mut 别名.
    let timer = HrTimer::uninit();
    let shared: &HrTimer = &timer;
    assert!(core::ptr::fn_addr_eq(
        shared.callback_fn(),
        noop_callback as HrTimerCallback
    ));
    shared.init(stale_guard_callback);
    assert!(
        core::ptr::fn_addr_eq(
            shared.callback_fn(),
            stale_guard_callback as HrTimerCallback
        ),
        "共享引用上 init 必须替换回调"
    );
}

// I-50: hrtimer_sleep 公共 API host-test
#[test]
fn test_hrtimer_sleep_zero() {
    // 0 纳秒应立即返回 Ok
    assert!(hrtimer_sleep(0).is_ok());
}

#[test]
fn test_hrtimer_sleep_init() {
    let _serial = serialize_queue_tests();
    // 初始化后, 短延时 sleep 应成功 (实际精度由硬件 tick 决定, 此处只验 API 通路)
    hrtimer_init();
    // 1ms = 1_000_000 ns, 在 host 环境下无 tick 中断, 走 SLEEP_WAIT_BOUND 退路,
    // 仍返回 Ok (不卡死, 不 panic); 返回前 cancel 保证栈上 timer 不留在队列.
    assert!(hrtimer_sleep(1_000_000).is_ok());
    assert_eq!(hrtimer_pending_count(), 0, "sleep 返回后队列必须为空");
}

static STALE_CALLS: AtomicU32 = AtomicU32::new(0);
static REARM_CALLS: AtomicU32 = AtomicU32::new(0);
static CANCELLED_CALLS: AtomicU32 = AtomicU32::new(0);

fn cancelled_timer_callback(_timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    CANCELLED_CALLS.fetch_add(1, Ordering::Relaxed);
    HrTimerRestart::OneShot
}

fn stale_guard_callback(_timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    STALE_CALLS.fetch_add(1, Ordering::Relaxed);
    HrTimerRestart::OneShot
}

fn self_rearm_callback(timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    REARM_CALLS.fetch_add(1, Ordering::Relaxed);
    // 模拟 timerfd 周期路径: 回调内自行重挂 (新激活序号 + Pending).
    timer.queue_seq.store(99, Ordering::Release);
    timer.set_state(HrTimerState::Pending);
    HrTimerRestart::OneShot
}

#[test]
fn test_dispatch_skips_stale_activation() {
    let timer = HrTimer::uninit();
    timer.init(stale_guard_callback);
    timer.set_state(HrTimerState::Running);
    timer.queue_seq.store(5, Ordering::Release);
    STALE_CALLS.store(0, Ordering::Relaxed);

    // 收集后定时器已被重新入队 (序号 5), 旧条目 (序号 4) 不得执行回调.
    dispatch_expired(&timer, stale_guard_callback, 4, 0);
    assert_eq!(
        STALE_CALLS.load(Ordering::Relaxed),
        0,
        "迟到激活不得执行回调"
    );
    // 当前激活正常执行并收敛到 Inactive.
    dispatch_expired(&timer, stale_guard_callback, 5, 0);
    assert_eq!(STALE_CALLS.load(Ordering::Relaxed), 1, "当前激活应执行回调");
    assert_eq!(timer.state(), HrTimerState::Inactive);
}

#[test]
fn test_dispatch_preserves_callback_rearm() {
    let timer = HrTimer::uninit();
    timer.init(self_rearm_callback);
    timer.set_state(HrTimerState::Running);
    timer.queue_seq.store(7, Ordering::Release);
    REARM_CALLS.store(0, Ordering::Relaxed);

    dispatch_expired(&timer, self_rearm_callback, 7, 0);
    assert_eq!(REARM_CALLS.load(Ordering::Relaxed), 1);
    // 回调内自行重挂后返回 OneShot: 框架不得覆盖回调写入的 Pending.
    assert_eq!(
        timer.state(),
        HrTimerState::Pending,
        "回调内重挂的 Pending 不得被覆盖"
    );
    assert_eq!(timer.activation_seq(), 99);
}

/// OneShot 收尾不得覆盖"回调返回后由另一 CPU 重挂"的新激活.
///
/// 旧实现在 base 锁外直接 `if state == Running { set Inactive; queue_seq=0 }`:
/// 外部 start 已把状态置 Pending 并插入树后, 这次覆盖会留下"树中有节点、状态
/// 说未入队"的分裂态; 下一次 start 走 Inactive 路径二次插入同一节点 ⇒
/// `rb insert fixup cycle` (UEFI 线程压力下实测). 收敛必须持 base 锁并按
/// `(Running, seq)` 复核.
#[test]
fn test_one_shot_collapse_preserves_external_rearm() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(stale_guard_callback);
    let seq = expect_started(start_inactive_on(&timer, hrtimer_clock_read(), 0));
    simulate_collected(&timer);

    // 回调返回后、框架收尾前, 外部 start 已重挂: 状态 Pending + 新序号.
    timer.queue_seq.store(99, Ordering::Release);
    timer.set_state(HrTimerState::Pending);
    collapse_running_to_inactive(&timer, seq);

    assert_eq!(
        timer.state(),
        HrTimerState::Pending,
        "外部重挂的新激活不得被 OneShot 收尾覆盖成 Inactive"
    );
    assert_eq!(timer.activation_seq(), 99);
    // 该用例中的新激活未真插入树 (只模拟状态互斥), 清干净后重建框架.
    timer.set_state(HrTimerState::Inactive);
    timer.queue_seq.store(0, Ordering::Release);
    timer.base_id.store(NO_BASE, Ordering::Release);
    hrtimer_init();
}

#[test]
fn test_dispatch_stale_after_cancel_converges_running() {
    let timer = HrTimer::uninit();
    timer.init(stale_guard_callback);
    timer.set_state(HrTimerState::Running);
    // 取消已把激活序号清零, 但回调在取消前已被收集.
    timer.queue_seq.store(0, Ordering::Release);
    STALE_CALLS.store(0, Ordering::Relaxed);

    dispatch_expired(&timer, stale_guard_callback, 9, 0);

    assert_eq!(
        STALE_CALLS.load(Ordering::Relaxed),
        0,
        "已取消的激活不得执行回调"
    );
    assert_eq!(
        timer.state(),
        HrTimerState::Inactive,
        "取消后迟到的收集结果必须把 Running 收敛回 Inactive"
    );
}

/// 模拟取消恰在回调执行期间发生 (由取消方置 Inactive + 序号清零).
fn cancel_during_callback(timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    timer.set_state(HrTimerState::Inactive);
    timer.queue_seq.store(0, Ordering::Release);
    HrTimerRestart::Periodic
}

#[test]
fn test_periodic_dispatch_does_not_rearm_after_cancel() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(cancel_during_callback);
    timer.interval_ns.store(1_000_000, Ordering::Release);
    timer.set_state(HrTimerState::Running);
    timer.queue_seq.store(7, Ordering::Release);

    dispatch_expired(&timer, cancel_during_callback, 7, 0);

    assert_eq!(
        timer.state(),
        HrTimerState::Inactive,
        "取消后 Periodic 回调不得把定时器复活"
    );
    assert!(!queue_contains(&timer), "已取消的定时器不得被重新入队");
}

#[test]
fn test_init_rejects_migrating_timer() {
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    timer.migrating.store(true, Ordering::Release);
    assert_eq!(timer.try_init(noop_callback), Err(InitError::Migrating));
    timer.migrating.store(false, Ordering::Release);
}

#[test]
fn test_cpu_quiesce_migrates_pending_preserving_seq() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    hrtimer_cpu_online(1);

    let timer0 = HrTimer::uninit();
    timer0.init(noop_callback);
    let timer1 = HrTimer::uninit();
    timer1.init(noop_callback);
    let expiry_ns = 42_000_000;
    let seq0 = expect_started(start_inactive_on(&timer0, expiry_ns, 0));
    let seq1 = expect_started(start_inactive_on(&timer1, expiry_ns, 0));
    assert_eq!(timer0.base_id(), Some(0));
    assert_eq!(timer1.base_id(), Some(0));

    assert_eq!(hrtimer_cpu_quiesce(0, 1), Ok(()));

    assert_eq!(timer0.base_id(), Some(1), "Pending 必须迁到目标 base");
    assert_eq!(timer1.base_id(), Some(1));
    assert_eq!(timer0.state(), HrTimerState::Pending);
    assert_eq!(timer1.state(), HrTimerState::Pending);
    assert_eq!(timer0.activation_seq(), seq0, "迁移保留激活序号");
    assert_eq!(timer1.activation_seq(), seq1);
    assert_eq!(hrtimer_next_expiry(0), None, "源 base 已 Offline");
    assert_eq!(hrtimer_next_expiry(1), Some(expiry_ns));
    assert_eq!(hrtimer_pending_count(), 2);

    assert!(hrtimer_cancel(&timer0));
    assert!(hrtimer_cancel(&timer1));
    hrtimer_init();
}

#[test]
fn test_cpu_quiesce_rejects_last_online_cpu() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    assert_eq!(hrtimer_cpu_quiesce(0, 1), Err(CpuTimerError::LastOnlineCpu));
}

#[test]
fn test_cpu_quiesce_rejects_offline_target() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    hrtimer_cpu_online(1);
    hrtimer_cpu_online(2);
    assert_eq!(hrtimer_cpu_quiesce(2, 1), Ok(()));
    // CPU2 已 Offline; CPU0 仍 Online, 但目标不在线.
    assert_eq!(
        hrtimer_cpu_quiesce(0, 2),
        Err(CpuTimerError::NoOnlineTarget)
    );
    hrtimer_init();
}

#[test]
fn test_cpu_quiesce_rejects_busy_source() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    hrtimer_cpu_online(1);
    {
        let mut inner = base_for_cpu(0).expect("base0").base_lock.lock();
        inner.state = BaseState::Quiescing;
        inner.quiesce_target = 1;
    }
    assert_eq!(hrtimer_cpu_quiesce(0, 1), Err(CpuTimerError::Busy));
    hrtimer_init();
}

#[test]
fn test_inactive_start_during_quiesce_uses_target() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    hrtimer_cpu_online(1);
    {
        let mut inner = base_for_cpu(0).expect("base0").base_lock.lock();
        inner.state = BaseState::Quiescing;
        inner.quiesce_target = 1;
    }

    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(start_inactive_on(&timer, 7, 0));
    assert_eq!(
        timer.base_id(),
        Some(1),
        "Quiescing 源上的新激活改绑 target"
    );
    assert_eq!(timer.state(), HrTimerState::Pending);
    assert_eq!(hrtimer_next_expiry(0), None);
    assert_eq!(hrtimer_next_expiry(1), Some(7));
    assert!(hrtimer_cancel(&timer));
    hrtimer_init();
}

#[test]
fn test_migrating_timer_rejects_cancel_and_start() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    expect_started(start_inactive_on(&timer, 9, 0));

    timer.migrating.store(true, Ordering::Release);
    assert_eq!(
        hrtimer_try_cancel(&timer),
        CancelOutcome::Busy,
        "迁移瞬态中的取消必须 Busy"
    );
    assert_eq!(
        hrtimer_start(&timer, 11),
        StartOutcome::NotReady,
        "迁移瞬态中的 start 必须 NotReady"
    );
    assert_eq!(timer.base_id(), Some(0), "迁移未完成不得改 base_id");
    timer.migrating.store(false, Ordering::Release);
    assert!(hrtimer_cancel(&timer));
    hrtimer_init();
}

fn periodic_rehang_callback(_timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    HrTimerRestart::Periodic
}

#[test]
fn test_periodic_callback_rehangs_to_quiesce_target() {
    let _serial = serialize_queue_tests();
    hrtimer_init();
    hrtimer_cpu_online(1);

    let timer = HrTimer::uninit();
    timer.init(periodic_rehang_callback);
    timer.interval_ns.store(1_000_000, Ordering::Release);
    let seq = expect_started(start_inactive_on(&timer, hrtimer_clock_read(), 0));
    simulate_collected(&timer);
    {
        let mut inner = base_for_cpu(0).expect("base0").base_lock.lock();
        inner.state = BaseState::Quiescing;
        inner.quiesce_target = 1;
    }

    dispatch_expired(&timer, periodic_rehang_callback, seq, hrtimer_clock_read());

    assert_eq!(
        timer.base_id(),
        Some(1),
        "Periodic 续期必须落到 quiesce_target, 不回源 base"
    );
    assert_eq!(timer.state(), HrTimerState::Pending);
    assert!(!timer.in_flight.load(Ordering::Acquire));
    assert_eq!(hrtimer_next_expiry(0), None);
    assert!(hrtimer_next_expiry(1).is_some());
    {
        let inner = base_for_cpu(0).expect("base0").base_lock.lock();
        assert_eq!(inner.migrations, 0, "target 插入后迁移计数必须归零");
    }
    assert!(hrtimer_cancel(&timer));
    hrtimer_init();
}
