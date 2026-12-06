//! 输入设备驱动子系统 (Input Device Driver Subsystem)
//!
//! 提供输入设备支持：
//! - **键盘**: PS/2键盘驱动
//! - **鼠标**: PS/2鼠标驱动 (未来)
//! - **游戏手柄**: 游戏控制器 (未来)
//!
//! ## 架构
//!
//! ```text
//! Input Device Subsystem
//! ├── keyboard.rs  # 键盘驱动
//! ├── mouse.rs    # 鼠标驱动 (未来)
//! └── joystick.rs # 游戏手柄 (未来)
//! ```

#![deny(missing_docs)]

#[cfg(target_arch = "x86_64")]
use crate::privileged::irq::{self, SoftirqVec};
use core::sync::atomic::{AtomicU8, Ordering};

/// IRQ 侧记录的目标 VT — 0 表示没有待处理切换.
///
/// 键盘 IRQ 只写这里并 raise softirq, 真正的搬屏在 `SoftirqVec::Console`
/// 处理程序里执行, 避免在关中断上下文搬整屏帧缓冲.
static PENDING_VT: AtomicU8 = AtomicU8::new(0);

/// 循环切换请求: 上一个 / 下一个 VT (不占用 1..=16 的目标号空间).
pub(crate) const VT_CYCLE_PREV: u8 = 0xFE;
/// 循环切换请求: 下一个 VT.
pub(crate) const VT_CYCLE_NEXT: u8 = 0xFF;

/// 请求切换到目标 VT (IRQ/任意上下文均可调用).
#[cfg(target_arch = "x86_64")]
pub(crate) fn request_vt_switch(vt: u8) {
    PENDING_VT.store(vt, Ordering::Release);
    irq::raise_softirq(SoftirqVec::Console);
}

/// 请求按方向循环切换 VT; 目标号由 softirq 侧按 active 快照计算.
#[cfg(target_arch = "x86_64")]
pub(crate) fn request_vt_cycle(delta: i8) {
    let request = if delta < 0 {
        VT_CYCLE_PREV
    } else {
        VT_CYCLE_NEXT
    };
    PENDING_VT.store(request, Ordering::Release);
    irq::raise_softirq(SoftirqVec::Console);
}

/// 取走待处理的目标 VT; 0 表示没有.
pub(crate) fn take_pending_vt() -> Option<u8> {
    match PENDING_VT.swap(0, Ordering::AcqRel) {
        0 => None,
        vt => Some(vt),
    }
}

#[cfg(target_arch = "x86_64")]
pub mod keyboard;

#[cfg(target_arch = "x86_64")]
pub use keyboard::KeyboardDriver;

/// 初始化输入设备子系统 (x86_64: 经 `keyboard_init` 注册 PS/2 键盘并绑定 IRQ1)
#[cfg(target_arch = "x86_64")]
pub fn input_init() {
    // 键盘注册唯一入口: `keyboard_init()` 内经 `egdf_register_with_ops` 注册
    // `ps2_keyboard` (携带 `InputOps` + IRQ1), 并持有驱动实例供 IRQ 处理使用。
    // 原此处的二次 `egdf_register_driver("ps2_keyboard", ...)` 为历史遗留:
    // EGDF 注册表不按名去重, 重复注册会产生同名设备节点, 且对新建实例再跑一次
    // `init()` 会重复触发 PS/2 自检与扫描码协商 (硬件副作用)。
    keyboard::keyboard_init();
}

/// `AArch64` 输入初始化 (暂无 PS/2 设备)。
#[cfg(not(target_arch = "x86_64"))]
pub fn input_init() {}
