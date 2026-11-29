//! hardlockup — aarch64 观测占位 (stub)
//!
//! x86_64 实现见同目录 `hardlockup.rs` (LAPIC 快照 / NMI 看门狗链路 / CR3 探针)。
//! aarch64 无 APIC、无 NMI、无 CR3 概念, 该硬件链路整体不存在, 因此本模块
//! 所有观测位返回中性缺省值 (0 / false / 空转) —— 这些恒零是真值语义:
//! 「没有安装硬锁看门狗」就是计数恒零、从未武装 (`is_armed() == false`)。
//!
//! 心跳自描述打印 (tick.rs) 双架构共用同一格式, 诊断解析须按架构区分字段语义
//! (aarch64 心跳的 c0/c1/nmi/ne/nx 等字段恒零 = 无此链路, 而非停摆)。
//!
//! 被挤占回归说明: 本文件随 `dda7b653` 的 `#[cfg]` 属性挤占修复一并引入,
//! 供共享代码 (tick.rs / scheduler.rs 等) 在 aarch64 下解析到同名模块。

/// 一帧 LAPIC 定时器读数 (取证) — aarch64 无 LAPIC, 恒为全零缺省帧。
#[derive(Clone, Copy, Default)]
pub struct TickSnap {
    pub lvt: u64,
    pub tcur: u64,
    pub tmict: u64,
    pub tpr: u64,
    pub isr0: u64,
    pub isr1: u64,
    pub seq: u64,
}

/// aarch64 无 LAPIC 当前计数寄存器, 恒 0。
#[must_use]
pub fn timer_count(_cpu: usize) -> u64 {
    0
}

/// aarch64 无 APIC 状态寄存器组, 恒 (0, 0, 0)。
#[must_use]
pub fn apic_snap(_cpu: usize) -> (u64, u64, u64) {
    (0, 0, 0)
}

/// aarch64 无中断入口 LAPIC 采样帧, 恒缺省帧。
#[must_use]
pub fn entry_snap(_cpu: usize) -> TickSnap {
    TickSnap::default()
}

/// aarch64 无装填尾部 LAPIC 采样帧, 恒缺省帧。
#[must_use]
pub fn tail_snap(_cpu: usize) -> TickSnap {
    TickSnap::default()
}

/// aarch64 无 LAPIC 尾部帧, 空转。
pub fn snap_tail(_cpu: usize) {}

/// aarch64 无 hlt 进出记账链路, 恒 (0, 0)。
#[must_use]
pub fn hlt_counts(_cpu: usize) -> (u64, u64) {
    (0, 0)
}

/// aarch64 无 hlt 记账, 空转。
pub fn hlt_enter() {}

/// aarch64 无 hlt 记账, 空转。
pub fn hlt_exit() {}

/// aarch64 无 RTC-IRQ8 ACK 链路, 空转。
pub fn ack_rtc() {}

/// aarch64 未安装硬锁看门狗, 恒 false。
#[must_use]
pub fn is_armed() -> bool {
    false
}

/// aarch64 无看门狗 tick 记账, 空转。
pub fn note_tick() {}

/// aarch64 无 GSI8 看门狗中断, 空转。
pub fn rearm_irq() {}

/// aarch64 无看门狗可武装, 恒 Err (fail-closed: 不谎报已武装)。
///
/// # Errors
///
/// 恒返回 `Err` —— aarch64 无 APIC/NMI 看门狗链路, 不存在成功武装的语义。
pub fn arm_disabled_ab() -> Result<(), &'static str> {
    Err("hardlockup watchdog is x86_64-only (no APIC/NMI on aarch64)")
}

/// aarch64 无看门狗可武装, 恒 Err。
///
/// # Errors
///
/// 恒返回 `Err` —— aarch64 无 APIC/NMI 看门狗链路, 不存在成功武装的语义。
pub fn arm_observe_only() -> Result<(), &'static str> {
    Err("hardlockup watchdog is x86_64-only (no APIC/NMI on aarch64)")
}

/// aarch64 无看门狗可武装, 恒 Err (fail-closed)。
///
/// # Errors
///
/// 恒返回 `Err` —— aarch64 无 APIC/NMI 看门狗链路, 不存在成功武装的语义。
pub fn arm() -> Result<(), &'static str> {
    Err("hardlockup watchdog is x86_64-only (no APIC/NMI on aarch64)")
}

/// aarch64 无 NMI 门计数, 恒 (0, 0)。
#[must_use]
pub fn nmi_gate(_cpu: usize) -> (u64, u64) {
    (0, 0)
}

/// aarch64 无 NMI, 空转。
pub fn nmi_enter(_cpu: usize) {}

/// aarch64 无 NMI, 空转。
pub fn nmi_exit(_cpu: usize) {}

/// aarch64 无 NMI, 累计计数恒 0。
#[must_use]
pub fn nmi_seen() -> u64 {
    0
}

/// aarch64 无 CR3, 页表归属探针恒 (0, 0, 0, 0, 0)。
#[must_use]
pub fn cr3_probe() -> (u64, u64, u64, u64, u64) {
    (0, 0, 0, 0, 0)
}

/// aarch64 无看门狗 tick 记账, 恒 0。
#[must_use]
pub fn ticks_of(_cpu: usize) -> u64 {
    0
}

/// aarch64 无看门狗, 无「该核停摆」判据, 恒 false。
#[must_use]
pub fn stalled(_cpu: usize) -> bool {
    false
}

/// aarch64 无看门狗自测靶, 空转。
pub fn selftest_spin(_ms: u64) {}
