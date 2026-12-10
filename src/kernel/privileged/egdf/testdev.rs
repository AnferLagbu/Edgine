//! EGDF 用户态驱动 E2E 测试设备：QEMU `edu` PCI 设备.
//!
//! 仅在 `egdf-testdev` feature + x86_64 下编译。把 QEMU `edu`
//! (`1234:11e8`) 的 BAR0/INTx 注册为 EGDF 可接管节点，供用户态探针验证
//! 枚举、绑定、MMIO、真实 IRQ 与 ACK。不进入出货构建。

use crate::klog_info;
use crate::klog_warn;
use crate::privileged::egdf::{EGDFProto, devtree_find_by_device_id, egdf_register};
use crate::privileged::mm::PAGE_SIZE;
use crate::privileged::pci::{BarType, find_device};

const EDU_VENDOR_ID: u16 = 0x1234;
const EDU_DEVICE_ID: u16 = 0x11e8;
/// QEMU edu 的寄存器窗口；BAR0 本身是 1 MiB，但实际寄存器只在首 4 KiB.
const EDU_MMIO_WINDOW: u64 = PAGE_SIZE;

/// 注册测试节点；找不到 edu 或资源不合法时只打印警告并跳过.
pub fn init() {
    let Some(dev) = find_device(EDU_VENDOR_ID, EDU_DEVICE_ID) else {
        klog_warn!(Driver, "[EGDF-TEST] QEMU edu not found");
        return;
    };

    if dev.command & 0x2 == 0 {
        klog_warn!(Driver, "[EGDF-TEST] edu memory decode disabled");
        return;
    }

    let bar = &dev.bars[0];
    if !matches!(bar.bar_type, BarType::Memory32 | BarType::Memory64) {
        klog_warn!(Driver, "[EGDF-TEST] edu BAR0 is not MMIO");
        return;
    }
    if bar.base_addr == 0 || bar.base_addr % PAGE_SIZE != 0 || bar.size < EDU_MMIO_WINDOW {
        klog_warn!(
            Driver,
            "[EGDF-TEST] edu BAR0 invalid base=0x{:X} size={}",
            bar.base_addr,
            bar.size
        );
        return;
    }
    if !(1..16).contains(&dev.interrupt_line) {
        klog_warn!(
            Driver,
            "[EGDF-TEST] edu IRQ {} is not a legacy line",
            dev.interrupt_line
        );
        return;
    }

    let device_id = egdf_register(
        "egdf-test-edu",
        EGDFProto::Other,
        Some(bar.base_addr),
        Some(dev.interrupt_line),
        core::ptr::null_mut(),
    );
    let Some(node_id) = devtree_find_by_device_id(device_id) else {
        klog_warn!(
            Driver,
            "[EGDF-TEST] devtree node missing for device {device_id}"
        );
        return;
    };

    crate::privileged::egdf::devtree_set_mmio_size(node_id, EDU_MMIO_WINDOW);
    crate::privileged::egdf::devtree_set_user_driver_capable(node_id, true);
    klog_info!(
        Driver,
        "[EGDF-TEST] edu node={} device={} mmio=0x{:X}+{} irq={}",
        node_id,
        device_id,
        bar.base_addr,
        EDU_MMIO_WINDOW,
        dev.interrupt_line
    );
}
