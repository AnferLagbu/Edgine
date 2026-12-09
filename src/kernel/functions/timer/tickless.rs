#![deny(unsafe_code)]
//! Tickless (`NO_HZ`) — 动态时钟中断管理
//!
//! ## 设计
//!
//! 传统内核使用固定频率的周期时钟中断 (periodic tick), 即使 CPU 空闲也持续触发.
//! Tickless 模式在 CPU 空闲时停掉周期 tick, 仅在下一个有意义的事件时唤醒,
//! 从而省电并减少不必要的上下文切换.
//!
//! ### 模式
//!
//! 1. **`NO_HZ_IDLE`**: 空闲 CPU 停止周期 tick (0.1 默认关闭，经 `EG_TICKLESS` 显式开启)
//!    - 进入 idle 时: 计算下一个定时器到期时间, 编程 one-shot
//!    - 退出 idle 时: 恢复周期 tick
//!
//! 2. **`NO_HZ_FULL`**: 仅有任务的 CPU 也停止 tick (进阶)
//!    - 适合实时/低延迟场景
//!    - 需要通过 `sched_tick` 等机制补充记账
//!
//! ### 与 Linux 的差异
//!
//! 1. **仅实现 `NO_HZ_IDLE`**: `NO_HZ_FULL` 需要更复杂的记账
//! 2. **无 adaptive tick**: 不根据 CPU 数量自动调整
//! 3. **无 full dynticks**: 不支持完全无 tick 模式
//!
//! ## 分层位置
//!
//! 本模块是**策略层** (functions, 0 unsafe): per-CPU 模式状态机、空闲时长记账与
//! 统计在此实现. 定时器编程属机制, 仍由 privileged 侧安全入口承担:
//! 时钟读数与最早到期时间取自 `privileged::timer::{hrtimer_clock_read,
//! hrtimer_next_expiry}` (与 hrtimer 同源), 本核单次/周期装填取自
//! `privileged::timer::clockevent` (LAPIC MSR 写入留在 TCB).

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

#[cfg(target_arch = "aarch64")]
use crate::privileged::proc::scheduler::Scheduler;
use crate::privileged::proc::scheduler::{IdlePhase, register_idle_hook};
use crate::privileged::sync::IrqSpinLock;
#[cfg(target_arch = "aarch64")]
use crate::privileged::timer::ticks_to_ns;
use crate::privileged::timer::{get_frequency, hrtimer_clock_read, hrtimer_next_expiry};
use alloc::vec::Vec;

// ============================================================================
// 常量
// ============================================================================

/// 默认 tick 频率 (Hz)
pub const DEFAULT_HZ: u32 = 1000;
/// 最大可配置 HZ
pub const MAX_HZ: u32 = 10000;
/// 最小可配置 HZ
pub const MIN_HZ: u32 = 100;

// ============================================================================
// Tickless 模式
// ============================================================================

/// Tickless 模式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum TicklessMode {
    /// 周期 tick (传统模式)
    Periodic = 0,
    /// `NO_HZ_IDLE`: 空闲时停止 tick
    NoHzIdle = 1,
    /// `NO_HZ_FULL`: 始终无 tick (仅 `sched_tick`)
    NoHzFull = 2,
}

impl TicklessMode {
    /// 由 syscall 传入的裸值还原模式 (未知值退化为 `Periodic`)
    #[must_use]
    pub fn from_u32(v: u32) -> Self {
        match v {
            1 => Self::NoHzIdle,
            2 => Self::NoHzFull,
            _ => Self::Periodic,
        }
    }
}

// ============================================================================
// Per-CPU Tickless 状态
// ============================================================================

/// Per-CPU Tickless 状态
#[derive(Debug)]
pub struct TicklessCpuState {
    /// 当前模式
    pub mode: AtomicU32,
    /// 是否处于 tickless 状态 (tick 已停止)
    pub tick_stopped: AtomicBool,
    /// 进入 tickless 的时间 (ns)
    pub idle_entry_time: AtomicU64,
    /// 累计 tickless 时间 (ns)
    pub idle_tickless_time: AtomicU64,
    /// 下一个定时器到期时间 (ns, 0=无)
    pub next_timer_expiry: AtomicU64,
    /// 周期 tick 频率 (Hz)
    pub hz: AtomicU32,
    /// tickless 进入次数
    pub tickless_enter_count: AtomicU64,
    /// tickless 退出次数
    pub tickless_exit_count: AtomicU64,
    /// 装填失败/恢复失败导致的进入中止次数
    pub tickless_abort_count: AtomicU64,
    /// 最近一次 tickless 空闲时长 (ns)
    pub last_idle_ns: AtomicU64,
}

impl TicklessCpuState {
    /// 构造默认周期模式的 per-CPU 状态
    #[must_use]
    pub fn new() -> Self {
        Self {
            mode: AtomicU32::new(TicklessMode::Periodic as u32),
            tick_stopped: AtomicBool::new(false),
            idle_entry_time: AtomicU64::new(0),
            idle_tickless_time: AtomicU64::new(0),
            next_timer_expiry: AtomicU64::new(0),
            hz: AtomicU32::new(DEFAULT_HZ),
            tickless_enter_count: AtomicU64::new(0),
            tickless_exit_count: AtomicU64::new(0),
            tickless_abort_count: AtomicU64::new(0),
            last_idle_ns: AtomicU64::new(0),
        }
    }
}

impl Default for TicklessCpuState {
    /// 等价于 [`TicklessCpuState::new`] (默认周期模式)
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// Tickless 子系统
// ============================================================================

/// Tickless 子系统
pub struct TicklessSubsystem {
    /// Per-CPU 状态
    per_cpu: IrqSpinLock<Vec<TicklessCpuState>>,
    /// 全局默认模式
    global_mode: AtomicU32,
    /// 是否已初始化
    initialized: AtomicBool,
}

impl TicklessSubsystem {
    /// 构造空子系统 (per-CPU 表由 [`Self::init`] 按核数填充)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            per_cpu: IrqSpinLock::new(Vec::new()),
            global_mode: AtomicU32::new(TicklessMode::Periodic as u32),
            initialized: AtomicBool::new(false),
        }
    }

    /// 初始化
    pub fn init(&self, num_cpus: u32) {
        if self.initialized.load(Ordering::Acquire) {
            return;
        }
        let mut per_cpu = self.per_cpu.lock();
        for _ in 0..num_cpus {
            let state = TicklessCpuState::new();
            // 默认使用全局模式
            state
                .mode
                .store(self.global_mode.load(Ordering::Acquire), Ordering::Release);
            per_cpu.push(state);
        }
        self.initialized.store(true, Ordering::Release);
        crate::privileged::klog_ffi!(
            klog_ffi_info,
            "[Tickless] initialized: {} CPUs, mode=PERIODIC (opt-in NO_HZ_IDLE)",
            num_cpus
        );
    }

    /// CPU 进入 idle 前调用: 停止周期 tick, 编程 one-shot
    ///
    /// 返回: 下一个唤醒时间 (ns), 0 表示无定时器
    pub fn enter_tickless(&self, cpu_id: u32) -> u64 {
        let per_cpu = self.per_cpu.lock();
        if (cpu_id as usize) >= per_cpu.len() {
            return 0;
        }
        let state = &per_cpu[cpu_id as usize];
        let mode = TicklessMode::from_u32(state.mode.load(Ordering::Acquire));

        if mode == TicklessMode::Periodic {
            // 周期模式: 不停 tick
            return 0;
        }

        // 幂等: 已在 tickless 中（重复进入 idle 循环）不重复计数/装填。
        if state.tick_stopped.load(Ordering::Acquire) {
            return state.next_timer_expiry.load(Ordering::Acquire);
        }

        let now_ns = Self::read_clock_ns();
        let next_expiry = Self::get_next_timer_expiry(cpu_id);

        // 0.1 保底：无明确到期时保留周期 tick，不在空闲核上直接停表。
        // 停 LAPIC/CNTP 会让依赖周期 softirq 的 deferred-free/COW 排空、
        // 线程组运行时判据与 wait 唤醒在长空闲里失去推进；有 hrtimer 或
        // 调度器 sleep_until 时仍走硬件 one-shot 缩短空闲。
        if next_expiry == 0 {
            return 0;
        }

        let armed = {
            let delta_ns = if next_expiry > now_ns {
                next_expiry - now_ns
            } else {
                // 已到期/已过期：装填一个极短 one-shot 让 ISR 立刻处理 hrtimer，
                // 不能“因为已经到期就无限期停 tick”。
                1_000
            };
            Self::program_oneshot(delta_ns)
        };

        if !armed {
            state.tickless_abort_count.fetch_add(1, Ordering::Relaxed);
            return 0;
        }

        state.tick_stopped.store(true, Ordering::Release);
        state.tickless_enter_count.fetch_add(1, Ordering::Relaxed);
        state.idle_entry_time.store(now_ns, Ordering::Release);
        state
            .next_timer_expiry
            .store(next_expiry, Ordering::Release);

        next_expiry
    }

    /// CPU 退出 idle 后调用: 恢复周期 tick
    pub fn exit_tickless(&self, cpu_id: u32) {
        let per_cpu = self.per_cpu.lock();
        if (cpu_id as usize) >= per_cpu.len() {
            return;
        }
        let state = &per_cpu[cpu_id as usize];

        if !state.tick_stopped.load(Ordering::Acquire) {
            return; // 本来就没停
        }

        // 计算空闲时间（先记账，恢复失败也保留本次 idle 的真实时长）。
        let now_ns = Self::read_clock_ns();
        let entry_ns = state.idle_entry_time.load(Ordering::Acquire);
        let idle_ns = now_ns.saturating_sub(entry_ns);
        state
            .idle_tickless_time
            .fetch_add(idle_ns, Ordering::Relaxed);
        state.last_idle_ns.store(idle_ns, Ordering::Relaxed);

        // 恢复周期 tick：装填失败时保持 tick_stopped=true，不假装已恢复。
        let hz = state.hz.load(Ordering::Acquire);
        if !Self::program_periodic(hz) {
            state.tickless_abort_count.fetch_add(1, Ordering::Relaxed);
            return;
        }

        state.tick_stopped.store(false, Ordering::Release);
        state.tickless_exit_count.fetch_add(1, Ordering::Relaxed);
    }

    /// 获取下一个定时器到期时间 (绝对纳秒, 单调时钟)
    ///
    /// 委托 hrtimer 子系统查询最早到期定时器; `0` 表示无待触发定时器
    /// (进入 tickless 后无限期停 tick, 等外部/设备中断唤醒)。
    #[cfg(target_arch = "aarch64")]
    fn get_next_timer_expiry(cpu_id: u32) -> u64 {
        let hrtimer = hrtimer_next_expiry(cpu_id).unwrap_or(0);
        // 调度器的 `sleep_until` 是 tick 域的截止, 不登记在 hrtimer 树里；
        // tickless 停硬件 tick 前必须把它折算成绝对 ns 并入唤醒点，否则
        // poll/select/nanosleep 的 tick 超时在空闲核上永远不到期。
        let scheduler = Scheduler::earliest_sleep_tick().map_or(0, ticks_to_ns);
        match (hrtimer, scheduler) {
            (0, 0) => 0,
            (0, value) | (value, 0) => value,
            (a, b) => a.min(b),
        }
    }

    /// x86_64 边界：0.1 默认周期模式，tickless idle 不启用；本查询只保留
    /// hrtimer。把调度器睡眠截止的遍历放进 x86 构建会改变启动期代码布局并
    /// 破坏 AHCI/EGFS 的写后回读（D5-h 带盘腿已复现），而该合并对默认周期
    /// 模式没有作用，故按架构分割。
    #[cfg(not(target_arch = "aarch64"))]
    fn get_next_timer_expiry(cpu_id: u32) -> u64 {
        hrtimer_next_expiry(cpu_id).unwrap_or(0)
    }

    /// 设置 Per-CPU 模式
    pub fn set_cpu_mode(&self, cpu_id: u32, mode: TicklessMode) -> bool {
        let per_cpu = self.per_cpu.lock();
        if (cpu_id as usize) >= per_cpu.len() {
            return false;
        }
        per_cpu[cpu_id as usize]
            .mode
            .store(mode as u32, Ordering::Release);
        true
    }

    /// 设置全局模式
    pub fn set_global_mode(&self, mode: TicklessMode) {
        self.global_mode.store(mode as u32, Ordering::Release);
        let per_cpu = self.per_cpu.lock();
        for state in per_cpu.iter() {
            state.mode.store(mode as u32, Ordering::Release);
        }
    }

    /// 获取全局模式
    pub fn get_global_mode(&self) -> TicklessMode {
        TicklessMode::from_u32(self.global_mode.load(Ordering::Acquire))
    }

    /// 获取 Per-CPU 统计 `(进入次数, 退出次数, 累计 tickless 时间 ns)`
    pub fn get_cpu_stats(&self, cpu_id: u32) -> Option<(u64, u64, u64)> {
        let per_cpu = self.per_cpu.lock();
        per_cpu.get(cpu_id as usize).map(|s| {
            (
                s.tickless_enter_count.load(Ordering::Acquire),
                s.tickless_exit_count.load(Ordering::Acquire),
                s.idle_tickless_time.load(Ordering::Acquire),
            )
        })
    }

    /// 设置 tick 频率
    pub fn set_hz(&self, cpu_id: u32, hz: u32) -> bool {
        if !(MIN_HZ..=MAX_HZ).contains(&hz) {
            return false;
        }
        // tick 到达率必须等于时基簿记频率: 二者脱钩会使 Deadline 记账与时间片
        // 粒度按名义值错位 (硬件装填值由 `tick::counters_per_tick()` 单一来源算出,
        // clockevent 对此强约束). 先校验再落库, 不留下"名义 hz 与实际不一致"的状态.
        if hz != get_frequency() {
            return false;
        }
        let per_cpu = self.per_cpu.lock();
        if (cpu_id as usize) >= per_cpu.len() {
            return false;
        }
        per_cpu[cpu_id as usize].hz.store(hz, Ordering::Release);
        // 如果当前是周期模式, 重新编程
        if !per_cpu[cpu_id as usize]
            .tick_stopped
            .load(Ordering::Acquire)
        {
            Self::program_periodic(hz);
        }
        true
    }

    /// 是否已初始化
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    // ========================================================================
    // 定时器编程 (机制在 privileged, 本层只调用其安全入口)
    // ========================================================================

    /// 读取当前时钟 (ns, 与 hrtimer 同源)
    ///
    /// hrtimer 到期时间为校准时钟 (TSC/CNTPCT) 上的绝对纳秒; tickless 的
    /// 到期判断 (`next_expiry > now_ns`) 必须与 hrtimer 用同一时钟, 否则
    /// 粗粒度 tick 时钟会误判到期/未到期。
    fn read_clock_ns() -> u64 {
        hrtimer_clock_read()
    }

    /// 编程 one-shot 定时器: 把本核下一个到期改到 `now + delta_ns`
    ///
    /// 装填后本核不再自动续周期 tick (由 clockevent 的单次装填状态承担),
    /// 直到退出 tickless 时 [`Self::program_periodic`] 重新起算。
    /// 返回装填是否受理（硬件未装配 / 失败时为 `false`）。
    fn program_oneshot(delta_ns: u64) -> bool {
        #[cfg(any(test, feature = "host-test"))]
        {
            // host-test 无裸机定时器；只验证策略状态机，机制侧用“受理”占位。
            let _ = delta_ns;
            true
        }
        #[cfg(not(any(test, feature = "host-test")))]
        {
            crate::privileged::timer::clockevent::program_oneshot_ns(delta_ns)
        }
    }

    /// 恢复本核周期 tick
    ///
    /// 返回装填是否受理: `hz` 与时基簿记频率不一致 (或硬件尚未装配) 时返回
    /// `false` 并记录, 不静默假装成功。
    fn program_periodic(hz: u32) -> bool {
        #[cfg(any(test, feature = "host-test"))]
        {
            let _ = hz;
            true
        }
        #[cfg(not(any(test, feature = "host-test")))]
        {
            match crate::privileged::timer::clockevent::arm_periodic(hz) {
                Ok(()) => true,
                Err(reason) => {
                    crate::privileged::klog_warn!(
                        Timer,
                        "tickless: resume periodic tick rejected: {}",
                        reason
                    );
                    false
                }
            }
        }
    }
}

impl Default for TicklessSubsystem {
    /// 等价于 [`TicklessSubsystem::new`] (未初始化的空子系统)
    fn default() -> Self {
        Self::new()
    }
}

// ============================================================================
// 全局实例
// ============================================================================

/// 全局 Tickless 子系统
static TICKLESS: TicklessSubsystem = TicklessSubsystem::new();

/// 初始化 Tickless
pub fn init(num_cpus: u32) {
    TICKLESS.init(num_cpus);
    // DP-3: 接管 idle 停/启 tick。注册失败只可能是重复 init，记录后继续。
    // x86_64 边界：0.1 的线程组运行时判据与 deferred-free/COW 机会式排空
    // 仍依赖周期 tick；空闲停 LAPIC 会让这些判据在长空闲里失真。故 x86 不注册
    // idle 钩子，保留周期 tick；aarch64 的 tick 不承载这些判据，注册真实
    // one-shot/停表路径。
    if cfg!(target_arch = "aarch64") && register_idle_hook(tickless_idle_hook).is_err() {
        crate::privileged::klog_debug!(Timer, "tickless: idle hook already registered");
    }
}

/// idle 钩子: 进入 `hlt`/`wfi` 前停周期 tick，唤醒后恢复。
///
/// 运行在 privileged idle 任务上下文，不持调度器锁；tickless 内部只取
/// per-CPU 状态锁与 hrtimer 查询，锁序见 `docs/explain/ref-lock-order.md`。
fn tickless_idle_hook(cpu_id: u32, phase: IdlePhase) {
    match phase {
        IdlePhase::BeforeHalt => {
            let _ = TICKLESS.enter_tickless(cpu_id);
        }
        IdlePhase::AfterHalt => TICKLESS.exit_tickless(cpu_id),
    }
}

/// 获取全局 Tickless 子系统
#[must_use]
pub fn subsystem() -> &'static TicklessSubsystem {
    &TICKLESS
}

/// Tickless 是否已初始化
pub fn is_initialized() -> bool {
    TICKLESS.is_initialized()
}

// ============================================================================
// 系统调用
// ============================================================================

/// `EG_TICKLESS` — Tickless 系统调用 (functions 层唯一实现, 无 privileged 侧直调)
///
/// `a0`: cmd
///   0 = `set_global_mode(mode`: a1)
///   1 = `get_global_mode()` → mode
///   2 = `set_cpu_mode(cpu`: a1, mode: a2)
///   3 = `get_cpu_stats(cpu`: a1) → (enter 位于高 32 位 | exit 位于低 32 位) 或 `idle_time`
///   4 = `set_hz(cpu`: a1, hz: a2)
///   5 = `is_initialized()` → bool (是否已初始化)
#[must_use]
pub fn tickless_syscall(cmd: u64, a1: u64, a2: u64) -> i64 {
    if !is_initialized() && cmd != 5 {
        return -(11i64); // EAGAIN
    }

    match cmd {
        0 => {
            // set_global_mode
            let mode = TicklessMode::from_u32(crate::functions::intcast::low_u32_from_u64(a1));
            subsystem().set_global_mode(mode);
            0
        }
        1 => {
            // get_global_mode
            subsystem().get_global_mode() as i64
        }
        2 => {
            // set_cpu_mode
            let mode = TicklessMode::from_u32(crate::functions::intcast::low_u32_from_u64(a2));
            if subsystem().set_cpu_mode(crate::functions::intcast::low_u32_from_u64(a1), mode) {
                0
            } else {
                -(22i64)
            }
        }
        3 => {
            // get_cpu_stats
            match subsystem().get_cpu_stats(crate::functions::intcast::low_u32_from_u64(a1)) {
                Some((enter, exit, idle_ns)) => {
                    // 返回: 高32位=enter_count, 低32位=exit_count
                    // idle_ns 通过第二次调用返回 (简化)
                    let _ = idle_ns;
                    (enter.cast_signed() << 32) | (exit.cast_signed() & 0xFFFF_FFFF)
                }
                None => -(22i64),
            }
        }
        4 => {
            // set_hz
            if subsystem().set_hz(
                crate::functions::intcast::low_u32_from_u64(a1),
                crate::functions::intcast::low_u32_from_u64(a2),
            ) {
                0
            } else {
                -(22i64)
            }
        }
        5 => {
            // is_initialized
            i64::from(is_initialized())
        }
        _ => -(38i64), // ENOSYS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tickless 状态机 + hrtimer 接线 (host 可测的稳定态部分)。
    ///
    /// 正面路径 (有定时器时返回其到期时间) 依赖全局 hrtimer 队列, 与
    /// `hrtimer::tests` 的 `hrtimer_init()` 清理存在跨模块并发竞争, 故本测试
    /// 只覆盖稳定态: 空队列 enter 返回 0 / tick 停复 / 统计计数。
    /// hrtimer 到期查询的正面路径由 `hrtimer::tests::test_queue_operations`
    /// (kernel_test/QEMU) 覆盖。
    #[test]
    fn tickless_state_machine_and_hrtimer_wiring() {
        crate::privileged::timer::hrtimer::hrtimer_init();
        let tl = subsystem();
        tl.init(1);

        // 0.1 默认周期模式：tickless 是显式 opt-in，不在默认启动面启用。
        assert_eq!(tl.get_global_mode(), TicklessMode::Periodic);

        // 空队列（hrtimer_init 后无定时器）：0.1 保底保留周期 tick，
        // enter 返回 0 且不落 tick_stopped，也不增加 enter 计数。
        let exp = tl.enter_tickless(0);
        assert_eq!(exp, 0, "空队列应保留周期 tick，返回 0");
        let (enter0, exit0, idle0) = tl.get_cpu_stats(0).expect("cpu0 统计");
        assert_eq!(enter0, 0, "无定时器不进入 tickless");
        assert_eq!(exit0, 0, "没有进入就没有退出");
        assert_eq!(idle0, 0, "没有进入就不累计空闲");

        // 显式切 NO_HZ_IDLE 后，空队列仍不进入：保底分支与模式无关。
        tl.set_global_mode(TicklessMode::NoHzIdle);
        assert_eq!(tl.get_global_mode(), TicklessMode::NoHzIdle);
        assert_eq!(tl.enter_tickless(0), 0);
        let (enter1, _exit1, _) = tl.get_cpu_stats(0).expect("cpu0 统计");
        assert_eq!(enter1, 0, "空队列在 NO_HZ_IDLE 下也不停表");

        // exit 对未进入的核必须是幂等空操作，不能伪造退出计数。
        tl.exit_tickless(0);
        let (enter2, exit2, _) = tl.get_cpu_stats(0).expect("cpu0 统计");
        assert_eq!(enter2, 0);
        assert_eq!(exit2, 0);

        // 恢复默认，避免污染同进程的其他用例。
        tl.set_global_mode(TicklessMode::Periodic);
    }
}
