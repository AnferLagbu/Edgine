//! CPU 层面架构抽象封装
//!
//! `Arch` trait 方法的薄封装, 用于 CPU 级操作.
//! 所有对 `Arch` trait 的调用集中在此文件，方便未来多架构移植.
//!
//! ## Phase 1 状态
//! - [x] `cpu_id()` — 获取当前 CPU ID
//! - [x] `timestamp()` — 高精度时间戳
//!
//! ## 设计原则
//! - 零开销: 所有调用通过 `arch!()` 宏展开为静态分发
//! - 零依赖: 不引入额外的 trait 或抽象层
//! - 可替换: Phase 2/3 只需更新 Arch impl，此处无需改动

use crate::privileged::arch::Arch;
use crate::privileged::config::MAX_CPUS;

/// 获取当前 CPU ID (APIC ID / `MPIDR_EL1`)。
#[inline]
#[must_use]
pub fn cpu_id() -> u32 {
    <crate::privileged::arch::CurrentArch as Arch>::cpu_id()
}

/// 获取高精度时间戳 (rdtsc / `CNTVCT_EL0`)。
#[inline]
#[must_use]
pub fn timestamp() -> u64 {
    <crate::privileged::arch::CurrentArch as Arch>::timestamp()
}

/// CPU 暂停直到中断 (hlt / wfi)。
#[inline]
pub fn halt() {
    <crate::privileged::arch::CurrentArch as Arch>::halt();
}

/// 发送核间中断到目标 CPU。
///
/// # B03-20 修复
/// 添加 `target_cpu < MAX_CPUS` 越界校验。越界 IPI 会发送到不存在的 CPU,
/// 静默丢失 (无错误返回)。校验后越界直接返回, 调用方需检查返回值或
/// 在传入前确保索引有效。
#[inline]
pub fn send_ipi(target_cpu: u32, vector: u8) {
    if target_cpu as usize >= MAX_CPUS {
        // 越界: 静默丢弃 (与原行为一致, 但显式校验避免 silently 失败)
        return;
    }
    <crate::privileged::arch::CurrentArch as Arch>::send_ipi(target_cpu, vector);
}

/// 广播核间中断到所有 CPU。
#[inline]
pub fn broadcast_ipi(vector: u8) {
    <crate::privileged::arch::CurrentArch as Arch>::broadcast_ipi(vector);
}

/// 设置当前 CPU 的**任务内核栈**指针 —— x86_64 上只更新 `SyscallPerCpu.kernel_rsp`.
///
/// `x86_64`:
/// - `SyscallPerCpu.kernel_rsp`: `syscall` 指令入口读取的栈顶 (`boot/isr.asm`),
///   由调度器在任务切换时更新为当前任务内核栈顶;
/// - `TSS.RSP0`: **不再由本函数更新**. 自 B 批起 TSS.RSP0 固定指向 per-CPU
///   `entry_stack` (见 `gdt::init_stack_tops`), 用户态中断/异常先落 entry stack,
///   入口汇编再把帧搬到任务内核栈; 任务切换只改变 `kernel_rsp`.
///
/// 只写 `TSS.RSP0` 会让 syscall 落到每 CPU 共享的 `entry_stack`: 任务在
/// syscall 中让出 CPU 后, 其内核栈帧被同一核上后续任务的 syscall 覆盖, 恢复时
/// 局部量与返回地址失真 (D5 缺陷).
/// aarch64: 无操作 — `SP_EL1` 由上下文切换直接管理。
#[inline]
pub fn set_kernel_stack(stack: u64) {
    #[cfg(target_arch = "x86_64")]
    {
        crate::privileged::arch::gdt::gdt_set_kernel_rsp(stack);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = stack;
    }
}
