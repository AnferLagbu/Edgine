//! clockevent — aarch64 Generic Timer 的周期/单次装填机制
//!
//! ## 为什么 aarch64 也需要这一层
//!
//! 旧实现把 aarch64 的 tick 续期写死在 `arch::aarch64::exception` 的 timer
//! 分支里：每个 PPI 30 无条件 `reload(interval)`。这使 tickless 在 aarch64
//! 只能“软件记账停 tick”——硬件仍周期发中断，`NO_HZ_IDLE` 没有实际收益。
//! DP-3 把“到期后是否自动续周期”收进本模块的每核 `AUTO_CONTINUE`：
//!
//! - `arm_periodic` / `arm_local`：置真，ISR 尾部继续 `reload`；
//! - `program_oneshot_ns`：置假，ISR 只处理本次到期，不再续周期；
//! - tickless 退出再用 `arm_periodic` 恢复。
//!
//! 硬件访问仍委托 `arch::aarch64::timer`（`CNTP_TVAL/CTL/CVAL` 系统寄存器
//! 原语），本模块只做模式与每核装填状态，不直接内联 `asm!`。

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::privileged::arch::aarch64::timer;
use crate::privileged::config::MAX_CPUS;
use crate::privileged::timer::tick;

/// 每核“本次到期后是否继续按周期 tick”（与 x86 LAPIC clockevent 同语义）.
static AUTO_CONTINUE: [AtomicBool; MAX_CPUS] = [const { AtomicBool::new(true) }; MAX_CPUS];

/// 每核上一次装填的绝对比较值（`CNTPCT` 域），仅供诊断.
static EXPIRY: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

#[inline]
fn local_slot() -> usize {
    (crate::privileged::smp::current_cpu_index() as usize) % MAX_CPUS
}

/// aarch64 Generic Timer 是否可用（`CNTFRQ_EL0` 非 0）.
#[must_use]
pub fn is_ready() -> bool {
    timer::read_frequency() != 0
}

/// 取证: 工作模式标签（aarch64 固定 3，区别于 x86 的 deadline/count）.
#[must_use]
pub fn mode_tag() -> u64 {
    3
}

/// 取证: 本核“下一个到期 - 当前计数”的差值.
#[must_use]
pub fn expiry_delta(cpu: usize) -> u64 {
    let expiry = EXPIRY[cpu.min(MAX_CPUS - 1)].load(Ordering::Relaxed);
    expiry.saturating_sub(timer::read_count())
}

/// 该核到期后是否会自动续周期 tick.
#[must_use]
pub fn auto_continue(cpu: usize) -> bool {
    cpu < MAX_CPUS && AUTO_CONTINUE[cpu].load(Ordering::Acquire)
}

/// 启动期装配（Generic Timer 由 arch 层初始化；此处只确认可用）.
pub fn setup() {}

/// 按当前 `TIMER_INTERVAL_TICKS` 装填本核周期 tick.
pub fn arm_local() {
    let interval = periodic_interval();
    timer::set_timer(interval);
    timer::enable();
    let slot = local_slot();
    AUTO_CONTINUE[slot].store(true, Ordering::Release);
    EXPIRY[slot].store(
        timer::read_count().saturating_add(interval),
        Ordering::Release,
    );
}

/// tick ISR 尾部续期：仅当本核仍处于周期模式时重装，否则丢弃续期.
pub fn rearm_local() {
    let slot = local_slot();
    if !AUTO_CONTINUE[slot].load(Ordering::Acquire) {
        // Generic Timer 的到期条件是**电平**：单发到期后若不再写 TVAL/CTL，
        // ISTATUS 会保持有效并持续拉高 PPI 30，形成中断风暴。但这里不能
        // 无条件 `disable`：进入 tickless 时可能还有一个**旧周期 tick 的
        // IRQ 已在途**，它会在新 one-shot 尚未到期时执行本函数，把刚装填
        // 的 one-shot 直接取消。仅当 ISTATUS=1（本次中断确为到期）才关表
        // 撤电平；未到期说明是旧 tick，保留 one-shot 继续倒计时。
        if timer::read_control() & (1 << 2) != 0 {
            timer::disable();
        }
        return;
    }
    let interval = periodic_interval();
    timer::set_timer(interval);
    timer::enable();
    EXPIRY[slot].store(
        timer::read_count().saturating_add(interval),
        Ordering::Release,
    );
}

/// 把本核下一个到期改为 `delta_ns` 的单次装填（tickless 进入）.
pub fn program_oneshot_ns(delta_ns: u64) -> bool {
    if !is_ready() {
        return false;
    }
    let freq = timer::read_frequency();
    let ticks = mul_div_saturating(delta_ns, freq, 1_000_000_000).max(1);
    timer::set_timer(ticks);
    timer::enable();
    let slot = local_slot();
    AUTO_CONTINUE[slot].store(false, Ordering::Release);
    EXPIRY[slot].store(timer::read_count().saturating_add(ticks), Ordering::Release);
    true
}

/// 按 `hz` 恢复本核周期 tick（tickless 退出）.
///
/// # Errors
///
/// `hz` 与时基簿记频率不一致，或 Generic Timer 频率不可读时返回 `Err`。
pub fn arm_periodic(hz: u32) -> Result<(), &'static str> {
    if hz != tick::get_frequency() {
        return Err("tick rate must equal timebase bookkeeping frequency");
    }
    if !is_ready() {
        return Err("aarch64 Generic Timer frequency unavailable");
    }
    arm_local();
    Ok(())
}

fn periodic_interval() -> u64 {
    let boot_interval =
        crate::privileged::arch::aarch64::exception::TIMER_INTERVAL_TICKS.load(Ordering::Acquire);
    if boot_interval != 0 {
        return boot_interval;
    }
    let freq = timer::read_frequency();
    let hz = u64::from(tick::get_frequency().max(1));
    (freq / hz).max(1)
}

fn mul_div_saturating(value: u64, mul: u64, div: u64) -> u64 {
    if div == 0 {
        return u64::MAX;
    }
    let product = u128::from(value).saturating_mul(u128::from(mul));
    let result = product / u128::from(div);
    u64::try_from(result).unwrap_or(u64::MAX)
}
