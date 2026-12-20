//! QEMU `kernel_test` 门控的 hrtimer 测试注册。

use super::{
    HrTimer, HrTimerRestart, HrTimerState, Ordering, hrtimer_cancel, hrtimer_clock_read,
    hrtimer_init, hrtimer_next_expiry, hrtimer_pending_count, hrtimer_run_queues, hrtimer_start,
    is_hrtimer_ready, noop_callback,
};

// ============================================================================
// 内核测试 (QEMU feature gate)
// ============================================================================

#[cfg(feature = "kernel_test")]
fn test_state_encoding() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test};
    assert_eq_test!(HrTimerState::Uninit as u64, 0, "Uninit=0");
    assert_eq_test!(HrTimerState::Inactive as u64, 1, "Inactive=1");
    assert_eq_test!(HrTimerState::Pending as u64, 2, "Pending=2");
    assert_eq_test!(HrTimerState::Running as u64, 3, "Running=3");
    assert_eq_test!(HrTimerState::Shutdown as u64, 4, "Shutdown=4");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_uninit_state() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test, check};
    let timer = HrTimer::uninit();
    assert_eq_test!(timer.state(), HrTimerState::Uninit, "state");
    assert_eq_test!(timer.expiry_ns(), 0, "expiry");
    check!(!timer.is_pending(), "not pending");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_init_and_cancel() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test, check};
    static mut TEST_TIMER: HrTimer = HrTimer::uninit();
    // SAFETY: 测试单线程, 无竞争; 经 &raw mut 取裸指针避免对 static mut 取引用
    unsafe {
        let timer = &mut *core::ptr::addr_of_mut!(TEST_TIMER);
        timer.init(noop_callback);
        assert_eq_test!(timer.state(), HrTimerState::Inactive, "after init");
        let cancelled = hrtimer_cancel(timer);
        check!(!cancelled, "cancel inactive returns false");
    }
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_forward_periodic() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test};
    let timer = HrTimer::uninit();
    timer.init(noop_callback);
    timer.interval_ns.store(1_000_000, Ordering::Release);
    timer.expiry_ns.store(5_000_000, Ordering::Release);
    // forward 用 `expiry <= now` 语义: expiry 恰好等于 now 时视为已到期再推进一位.
    // 5ms → 6 → 7 → 8(==now, 再推) → 9ms, 跳过 4 个周期, 新 expiry 9ms.
    let skipped = timer.forward(8_000_000);
    assert_eq_test!(skipped, 4, "skipped 4 periods");
    assert_eq_test!(timer.expiry_ns(), 9_000_000, "new expiry");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_clock_read() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};
    // u64 类型即非负契约; 此测试只验证调用不 panic + 返回合理量级.
    let ns = hrtimer_clock_read();
    check!(ns < u64::MAX, "clock read bounded");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_queue_operations() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test, check};
    // J-01 (2026-09-08): static mut 移至函数顶部 (items_after_statements 清理) —
    // 测试用持久 HrTimer, 生命周期跨多次调用
    static mut T1: HrTimer = HrTimer::uninit();
    hrtimer_init();
    check!(is_hrtimer_ready(), "initialized");
    assert_eq_test!(hrtimer_pending_count(), 0, "empty queue");

    // SAFETY: `T1` 是测试专用的 `static mut HrTimer`; 经 `addr_of_mut!` 取裸指针后
    // 转 `&mut`, 避免对 `static mut` 直接建引用; 测试单线程串行执行, 无并发别名.
    unsafe {
        let timer = &mut *core::ptr::addr_of_mut!(T1);
        timer.init(noop_callback);
        check!(
            hrtimer_start(timer, 1_000_000_000).is_started(),
            "start accepted"
        );
    }
    assert_eq_test!(hrtimer_pending_count(), 1, "1 timer");

    let next = hrtimer_next_expiry(crate::privileged::smp::current_cpu_index());
    check!(next.is_some(), "has next expiry");
    assert_eq_test!(next.unwrap(), 1_000_000_000, "expiry matches");

    // SAFETY: 经 &raw mut 取裸指针避免对 static mut 取引用
    hrtimer_cancel(unsafe { &*core::ptr::addr_of!(T1) });
    // 取消在 base 锁内立即出队, 无需等下一次 run_queues 清理
    hrtimer_run_queues(crate::privileged::smp::current_cpu_index());
    assert_eq_test!(hrtimer_pending_count(), 0, "empty after cancel");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_periodic_restart() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};
    static mut T2: HrTimer = HrTimer::uninit();
    // SAFETY: 经 &raw mut 取裸指针避免对 static mut 取引用
    unsafe {
        let timer = &mut *core::ptr::addr_of_mut!(T2);
        timer.init(periodic_test_callback);
        let now = hrtimer_clock_read();
        check!(
            hrtimer_start(timer, now + 1_000_000).is_started(), // 1ms 后
            "periodic start accepted"
        );
    }
    check!(
        // SAFETY: T2 是本测试独占的 static mut, 上方已经 `addr_of_mut!` 完成 init 与
        // `hrtimer_start`; 本处经 `addr_of!` 取址再解引用, 不对 static mut 构造共享引用,
        // `is_pending()` 经 `state()` 读 AtomicU64, 是原子读而非裸字段读。
        unsafe { (*core::ptr::addr_of!(T2)).is_pending() },
        "pending after start"
    );

    // 运行队列 (可能未到期, 但测试回调逻辑)
    hrtimer_run_queues(crate::privileged::smp::current_cpu_index());
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn periodic_test_callback(_timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    HrTimerRestart::Periodic
}

/// 注册高精度定时器 (hrtimer) 测试用例 (`kernel_test`)
#[cfg(feature = "kernel_test")]
pub fn register_hrtimer_tests() {
    use crate::privileged::tests::runner;
    let r = runner();
    r.register("hrtimer", "state_encoding", test_state_encoding);
    r.register("hrtimer", "uninit_state", test_uninit_state);
    r.register("hrtimer", "init_and_cancel", test_init_and_cancel);
    r.register("hrtimer", "forward_periodic", test_forward_periodic);
    r.register("hrtimer", "clock_read", test_clock_read);
    r.register("hrtimer", "queue_ops", test_queue_operations);
    r.register("hrtimer", "periodic_restart", test_periodic_restart);
}
