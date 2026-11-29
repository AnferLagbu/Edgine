//! clockevent — aarch64 观测占位 (stub)
//!
//! x86_64 实现见同目录 `clockevent.rs` (LAPIC tick 装填 / 单次-周期模式 / 续期状态)。
//! aarch64 的 tick 由 `arch::aarch64::timer` (Generic Timer) 每核自装配, 不存在
//! LAPIC clockevent 链路, 因此本模块为中性空转占位: 观测位恒零/恒 false,
//! 装填类函数空转 —— 共享代码 (tick.rs 心跳自描述) 在 aarch64 下解析到同名模块。
//!
//! 诊断语义: aarch64 心跳的 ac0/ac1/ed0/md 字段恒零 = 无此链路, 而非 tick 停摆。
//!
//! 被挤占回归说明: `dda7b653` 插入 `pub mod hardlockup;` 时把 `#[cfg(target_arch =
//! "x86_64")]` 属性从 `pub mod clockevent;` 挤走, 导致本文件的 x86_64 实现被
//! aarch64 误编译 (25 errors)。修复 = 恢复双路径声明 + 本 stub。

/// aarch64 无 LAPIC 单次装填状态, 恒 0。
#[must_use]
pub fn expiry_delta(_cpu: usize) -> u64 {
    0
}

/// aarch64 无 LAPIC 装填模式, 恒 0。
#[must_use]
pub fn mode_tag() -> u64 {
    0
}

/// aarch64 无 LAPIC 周期自动续装状态, 恒 false。
#[must_use]
pub fn auto_continue(_cpu: usize) -> bool {
    false
}

/// aarch64 无 LAPIC clockevent, 恒 false。
#[must_use]
pub fn is_ready() -> bool {
    false
}

/// aarch64 无 LAPIC clockevent, 空转 (Generic Timer 由 arch 层自装配)。
pub fn setup() {}

/// aarch64 无每核 LAPIC 装填, 空转。
pub fn arm_local() {}

/// aarch64 无每核 LAPIC 装填, 空转。
pub fn rearm_local() {}

/// aarch64 无 LAPIC 单次装填, 空转 (tickless 的 aarch64 分支走 Generic Timer)。
pub fn program_oneshot_ns(_delta_ns: u64) {}

/// aarch64 无 LAPIC 周期装填, 恒 Err (fail-closed: 不静默假装成功, 对齐
/// tickless「装填不受理即报 false」契约; aarch64 分支不调用本函数)。
///
/// # Errors
///
/// 恒返回 `Err` —— aarch64 无 LAPIC clockevent, 不存在成功装填的语义。
pub fn arm_periodic(_hz: u32) -> Result<(), &'static str> {
    Err("clockevent periodic arming is x86_64-only (no LAPIC on aarch64)")
}
