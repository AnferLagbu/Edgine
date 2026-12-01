//! forensic — aarch64 取证占位 (stub)
//!
//! x86_64 实现见同目录 `forensic.rs` (静默抖动取证: 心跳环 / NMI 取样 / fault 环 /
//! CR3 归属快照 / 停摆判据)。aarch64 无 NMI、无 CR3、无 IDT 中断帧概念, 对应
//! 硬件链路不存在, 因此本模块为占位实现:
//!
//! - 纯观测函数空转 / 恒零 (`ckpt` / `nmi_*` / `stall_watch` / 心跳环等);
//! - `field` 保留真打印 —— `kernel_panic` 用它输出 vec/rip 等现场字段,
//!   aarch64 panic 诊断不应丢失这些字段;
//! - `fatal*` 终止序列保留「打印 + wfi 死循环」语义 (与 x86_64 的
//!   「打印 + cli + hlt」同构), 不谎报恢复;
//! - [`panic_snapshot`] 打一行显式标记, 表明 CR3 归属快照在 aarch64 不适用
//!   (预期缺失, 而非取证被丢弃)。
//!
//! 被挤占回归说明: 本文件随 `dda7b653` 的 `#[cfg]` 属性挤占修复一并引入,
//! 供共享代码 (tick.rs / table.rs / `proc_ops.rs` / scheduler.rs) 在 aarch64
//! 下解析到同名模块。
#![cfg(target_arch = "aarch64")]

use super::InterruptFrame;
use crate::privileged::klog::serial_write_bytes;
use crate::privileged::proc::types::ProcessContext;

/// 心跳环帧宽 — 与 x86_64 实现同值 (调用方签名依赖)。
const HB_RING_F: usize = 8;

/// 十六进制打印 (与 x86_64 `forensic::field` 同构的最小实现)。
fn hex(v: u64) {
    let mut buf = [0u8; 16];
    for (i, slot) in buf.iter_mut().enumerate() {
        let nib = ((v >> (60 - 4 * i)) & 0xF) as u8;
        *slot = if nib < 10 {
            b'0' + nib
        } else {
            b'a' + (nib - 10)
        };
    }
    serial_write_bytes(b"0x");
    serial_write_bytes(&buf);
}

/// 现场字段打印 — `kernel_panic` 的 vec/rip 等诊断字段在 aarch64 不丢失。
pub(crate) fn field(name: &[u8], v: u64) {
    serial_write_bytes(b" ");
    serial_write_bytes(name);
    serial_write_bytes(b"=");
    hex(v);
}

/// aarch64 无上下文切换取证环, 空转。
pub fn record_switch_target(_pid: u64) {}

/// aarch64 无 NMI, 空转。
pub fn nmi_report(_frame: &InterruptFrame) {}

/// aarch64 stub 恒 0 (x86_64 版读 RSP 取证)。
#[must_use]
pub fn read_rsp() -> u64 {
    0
}

/// aarch64 无检查点环, 空转。
pub fn ckpt(_tag: u32) {}

/// aarch64 无检查点环, 空转。
pub fn dump_ckpt() {}

/// 终止序列: 打印现场标记后 wfi 死循环 (与 x86_64 的 cli+hlt 同构)。
pub fn fatal(stage: &[u8], f: &InterruptFrame) -> ! {
    let _ = f;
    serial_write_bytes(b"\n[FATAL] ");
    serial_write_bytes(stage);
    loop {
        // SAFETY: wfi 仅等待中断, Ring 0 合法, 不改内存.
        unsafe { core::arch::asm!("wfi") }
    }
}

/// 终止序列: 打印 tag/pid 后 wfi 死循环。
pub fn fatal_context(tag: &[u8], pid: u64, c: &ProcessContext) -> ! {
    let _ = c;
    serial_write_bytes(b"\n[FATAL] ");
    serial_write_bytes(tag);
    field(b"pid", pid);
    loop {
        // SAFETY: 同 [`fatal`].
        unsafe { core::arch::asm!("wfi") }
    }
}

/// 终止序列: 打印异常标记后 wfi 死循环。
pub fn fatal_exception(stage: &[u8], f: &InterruptFrame) -> ! {
    fatal(stage, f)
}

/// 终止序列: 打印区间标记后 wfi 死循环。
pub fn fatal_kstack_copy(dst: u64, src: u64, size: u64) -> ! {
    field(b"dst", dst);
    field(b"src", src);
    field(b"size", size);
    loop {
        // SAFETY: 同 [`fatal`].
        unsafe { core::arch::asm!("wfi") }
    }
}

/// aarch64 无 IDT 中断帧校验语义, 空转。
pub fn validate_irq_frame(_stage: &[u8], _f: &InterruptFrame) {}

/// aarch64 无 x86 进程上下文帧校验语义, 空转。
pub fn validate_process_context(_pid: u64, _c: &ProcessContext) {}

/// aarch64 无心跳取证环, 空转。
pub fn hb_record(_f: [u64; HB_RING_F]) {}

/// CR3 归属快照为 x86_64 专属 (aarch64 无 CR3): 打显式标记表示预期缺失。
pub fn panic_snapshot() {
    serial_write_bytes(b" [snap: n/a on aarch64]");
}

/// aarch64 无 fault 取证环 (调用点均在 x86_64 cfg 内), 空转。
pub fn fault_record(_vector: u64, _err: u64, _rip: u64, _cr2: u64) {}

/// aarch64 无 fault 取证环, 空转。
pub fn fault_ring_dump() {}

/// aarch64 无 syscall 现场取证槽, 空转。
pub fn syscall_note(_pid: u64, _nr: u64, _rip: u64, _rsp: u64) {}

/// aarch64 无 CLEARTID 取证槽, 空转。
pub fn clear_tid_note(_pid: u64, _clear_tid: u64) {}

/// aarch64 无 P8 用户 #PF 取证, 空转。
pub fn p8_dump(_frame: &InterruptFrame) {}

/// aarch64 无停摆判据链路 (P13 判据为 x86_64 syscall 窗口语义), 空转。
pub fn stall_watch(_tick: u64) {}

/// aarch64 无 NMI 取样槽, 空转。
pub fn nmi_sample_record(_frame: &InterruptFrame) {}

/// aarch64 无 NMI 取样, 空转。
pub fn nmi_sample_watch() {}

/// aarch64 无 P15 看门狗自测链路, 空转。
pub fn p15_selftest() {}
