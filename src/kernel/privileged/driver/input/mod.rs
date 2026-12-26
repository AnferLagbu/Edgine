//! 输入设备驱动子系统 (Input Device Driver Subsystem)
//!
//! 提供输入设备支持：
//! - **键盘**: PS/2 键盘驱动 (Set 1 扫描码 → Linux keycode / evdev 事件)
//! - **鼠标**: PS/2 鼠标驱动 (3 字节标准包 → `EV_REL` / 按钮事件)
//! - **共享机制**: `ps2` 集中持有 i8042 端口, `evdev` 提供到 functions
//!   输入核心的回调契约 (注册设备 + 发布事件).
//!
//! ## 架构
//!
//! ```text
//! Input Device Subsystem
//! ├── ps2.rs       # 共享 PS/2 端口层 (0x60/0x64 唯一 IoPort 持有者)
//! ├── evdev.rs     # functions 输入核心回调契约
//! ├── keyboard.rs # PS/2 键盘驱动
//! └── mouse.rs    # PS/2 鼠标驱动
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

mod capabilities;
mod evdev;
#[cfg(target_arch = "x86_64")]
pub mod keyboard;
#[cfg(target_arch = "x86_64")]
mod mouse;
#[cfg(target_arch = "x86_64")]
mod ps2;
#[cfg(target_arch = "aarch64")]
mod virtio_input;

pub use evdev::{InputSink, register_input_sink};
#[cfg(target_arch = "x86_64")]
pub use keyboard::KeyboardDriver;
#[cfg(target_arch = "x86_64")]
pub use mouse::MouseDriver;

/// 初始化输入设备子系统 (x86_64: PS/2 键盘 + 鼠标).
#[cfg(target_arch = "x86_64")]
pub fn input_init() {
    // 键盘注册唯一入口: `keyboard_init()` 内经 `egdf_register_with_ops` 注册
    // `ps2_keyboard` (携带 `InputOps`), 并持有驱动实例供 IRQ 处理使用.
    // 两条 IRQ 都必须等键盘与鼠标的 i8042 握手全部结束后再打开: 提前开 IRQ1
    // 会让后续鼠标控制命令的应答字节被键盘中断读走.
    keyboard::keyboard_init();
    // 鼠标共享同一 i8042 控制器: 键盘完成自检与扫描码协商后再打开 aux 端口.
    mouse::mouse_init();
    keyboard::keyboard_enable_irq();
    mouse::mouse_enable_irq();
}

/// `AArch64` 输入初始化 (virtio-input over virtio-mmio).
///
/// 探测 QEMU virt 的 virtio-mmio 槽位 (设备 ID 18); 有 `virtio-keyboard-device`
/// / `virtio-mouse-device` 时注册 `edgine-virtio-keyboard` / `edgine-virtio-mouse`
/// 并经 GIC SPI 接收事件; 无设备时 `/dev/input` 为空目录, eventN open 返回 ENOENT.
#[cfg(target_arch = "aarch64")]
pub fn input_init() {
    virtio_input::init();
}

/// 其他非 x86_64 架构无输入设备接入.
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub fn input_init() {}
