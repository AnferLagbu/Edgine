//! 设备驱动子系统 (Driver Subsystem)
//!
//! 提供完整的硬件驱动支持，按功能模块化组织：
//! - **统一框架**: Driver Trait 和设备管理
//! - **总线驱动**: PCI、PCIe等总线支持
//! - **字符设备**: 串口、VGA等字符设备
//! - **输入设备**: 键盘、鼠标等输入设备
//! - **存储设备**: NVMe、AHCI、ATA等存储设备
//! - **显示设备**: HDMI、DisplayPort等显示接口
//!
//! ## 依赖声明
//!
//! privileged 内部依赖: sync, mm, io, egdf, pci, net, timer, tests
//! functions 依赖: `functions::driver` (安全代理)
//!
//! ## 架构设计
//!
//! ```text
//! Driver Subsystem
//! ├── infra.rs   # 统一接口和基础设施
//! ├── bus/           # 总线驱动
//! │   └── pci.rs     # PCI总线驱动
//! ├── char/          # 字符设备驱动
//! │   ├── serial.rs  # 串口驱动
//! │   └── vga.rs     # VGA驱动
//! ├── input/         # 输入设备驱动
//! │   └── keyboard.rs # 键盘驱动
//! ├── storage/       # 存储设备驱动
//! │   ├── nvme.rs    # NVMe 机制 (wire 类型/safe wrapper)
//! │   └── ahci.rs    # AHCI/SATA 机制 (DMA fill 原语)
//! ├── display/       # 显示设备驱动
//! │   ├── hdmi.rs    # HDMI驱动
//! │   └── dp.rs      # DisplayPort驱动
//! ```
//!
//! ## 使用示例
//!
//! ```rust,no_run
//! // 初始化所有驱动
//! driver::init_all();
//!
//! // 使用块设备读取数据 (控制器业务在 functions, privileged 提供安全代理)
//! let mut buf = [0u8; 512];
//! driver::hdd_read_sector(0, 0, &mut buf);
//!
//! // 从键盘读取字符
//! if input::keyboard::keyboard_has_char() > 0 {
//!     let ch = input::keyboard::keyboard_read_char();
//!     println!("Key: {}", ch);
//! }
//! ```

// ============================================================================
// 子模块声明
// ============================================================================

/// 统一驱动框架 (Trait, IO 操作, 错误码)
pub mod infra;

/// 总线驱动子系统
pub mod bus;

/// 字符设备驱动子系统
pub mod char;

/// 输入设备驱动子系统
pub mod input;

/// 存储设备驱动子系统
pub mod storage;

/// 显示设备驱动子系统
pub mod display;

/// 网络设备驱动
pub mod net;

/// VirtIO 驱动框架 (跨架构，MMIO transport)
pub mod virtio;

/// 块设备抽象层 (BlockDevice trait + 全局注册表)
pub mod block;

/// 热插拔管理器 (设备插入/移除事件分发)
pub mod hotplug;
/// D10: kexec (直接内核引导)
pub mod kexec;
/// D5: 电源管理 (CpuIdle/CpuFreq/Suspend)
pub mod power;
/// D11: UEFI 运行时服务
pub mod uefi;

// ============================================================================
// 公共 API 导出 (便捷访问)
// ============================================================================

// --- 框架导出 ---
pub use infra::{DeviceInfo, DeviceType, Driver, DriverError, Result as DriverResult, inb, outb};

// --- 块设备导出 ---
pub use block::{
    BlockDevice, block_device_count, block_device_info, block_device_list, block_device_name,
    block_device_state, hdd_is_present, hdd_read_sector, hdd_total_sectors, hdd_write_sector,
};

// --- 显示设备导出 ---
pub use display::font::Font;
pub use display::framebuffer::{Color, Framebuffer, PixelFormat, Rect, colors};
pub use display::{FB_PHYS_ADDR, FB_PHYS_SIZE, display_init, get_framebuffer, try_get_framebuffer};
// §6.3 绘图策略下沉: 契约 trait + 注册表 (functions 实现, privileged 调用)
pub use display::{FramebufferOps, PixelCanvas, current_framebuffer_ops, register_framebuffer_ops};
// MIG-008 接线补齐: 显示控制器工厂槽 (DECISION-K 单向注册契约) re-export
pub use display::{display_probe_controllers, register_display_controller_factory};

// --- 总线驱动导出 ---
#[cfg(target_arch = "x86_64")]
pub use bus::pci;

// --- 字符设备导出 ---
// §6.4 直接方案 B (2026-09-12): 字符设备业务已整体迁 functions/driver/char,
// privileged 仅保留 aarch64 PL011 早期控制台机制 (arch::uart) 与基址安全面。
#[cfg(target_arch = "aarch64")]
pub use char::pl011_phys_base;

// --- 网络设备导出 ---
// 批次 Z ④: 旧 privileged virtio-net 驱动 (net.rs + virtio_net_* FFI) 已删除,
// virtio-net 权威在 functions (impl NetDeviceOps 经 NetOps 安全桥接入)。
// framekernel 阶段 3: e1000 业务/FFI 面亦已迁 functions::driver::net::e1000,
// privileged 仅保留环机制 (TxRing/RxRing), 无对外 re-export。

// --- 输入设备导出 ---
#[cfg(target_arch = "x86_64")]
pub use input::keyboard;

// --- 存储设备导出 (DECISION-H 3 号子步: 控制器业务已迁 functions, 仅 wire 类型) ---
pub use storage::{H2dFis, NvmeCommand, NvmeCompletion};

// --- power/kexec/uefi 公共接口 re-export ---
pub use kexec::*;
pub use power::*;
pub use uefi::*;

// ============================================================================
// 初始化函数
// ============================================================================

/// 初始化所有设备驱动
///
/// 按照依赖顺序初始化各个子系统并注册到 EGDF 全局设备表：
/// 1. 字符设备 (VGA、串口)
/// 2. 总线驱动 (PCI)
/// 3. 输入设备 (键盘)
/// 4. 显示设备 (HDMI、DP)
/// 5. 组合虚拟设备 (RAID0/RAID1)
///
/// 存储设备控制器 (PCI AHCI/NVMe + ATA PIO) 探测/初始化/注册已整体下沉
/// functions (`functions::driver::storage::storage_init`), 由 crate root
/// lib.rs 编排调用; privileged 侧不再持有 `storage_init`。
pub fn init_all() {
    #[cfg(target_arch = "x86_64")]
    {
        // §6.4 直接方案 B: x86_64 字符设备 (vga/serial) 由 functions::driver::char::char_init
        // 注册 (crate root lib.rs 编排), 此处不再调用 privileged char_init.
        if let Err(e) = bus::bus_init() {
            crate::klog_warn!(Driver, "bus init failed: {}", e);
        }
    }
    // 输入设备初始化: x86_64 为 PS/2 键盘/鼠标, aarch64 为 virtio-input.
    input::input_init();
    // MIG-003: aarch64 字符设备 (pl011) 亦已下沉 functions::driver::char::char_init,
    // 由 crate root lib.rs 统一编排; privileged 侧不再持有 char_init.

    if let Err(e) = display::display_init() {
        crate::klog_warn!(Driver, "display init failed: {}", e);
    }
    // 2-D USB 整体下沉: USB (xHCI/枚举/类驱动) 权威实装已迁 functions::driver::usb,
    // 探测/注册由 crate root lib.rs 调用 functions usb_init 接管, privileged 侧无 usb 模块。

    hotplug::hotplug_init();

    // EGFS 热插拔监听器注册已反转至 functions::fs::init (DECISION-K 项 6:
    // 注册点前置, privileged driver 不再反向调用 functions egfs)

    let _ = crate::privileged::egdf::devtree_probe_composites();

    // 注册 Block softirq 处理程序
    crate::privileged::irq::open_softirq(
        crate::privileged::irq::SoftirqVec::Block,
        block_softirq_handler,
    );
}

/// Block softirq 处理程序 — 块设备 IO 完成延迟处理
fn block_softirq_handler() {
    // AHCI MSI 完成中断只 raise 本 softirq; 这里在 softirq 上下文唤醒
    // 登记在 AHCI 完成等待表上的进程. 同步 VFS → EGFS 路径本身不消费
    // 此 handler, 故无设备 ack/MMIO 访问.
    crate::privileged::driver::storage::ahci_irq_softirq();
}

/// 关闭所有设备驱动
///
/// 通过 EGDF 框架统一关闭所有注册的设备。
pub fn shutdown_all() {
    crate::privileged::egdf::egdf_shutdown_all();
}

/// 获取系统已检测到的设备列表 (从 EGDF + BlockDevice 读取)
///
/// 返回格式化的设备信息字符串。
#[cfg(feature = "alloc")]
pub fn list_devices() -> alloc::string::String {
    use alloc::format;
    let mut info = alloc::string::String::from("=== EGDF Device Registry ===\n\n");

    let egdf_devs = crate::privileged::egdf::egdf_list();
    if egdf_devs.is_empty() {
        info.push_str("  (no devices)\n");
    } else {
        let mut block = Vec::new();
        let mut input = Vec::new();
        let mut net = Vec::new();
        let mut char_dev = Vec::new();
        let mut other = Vec::new();

        for (id, name, proto, state) in &egdf_devs {
            let st = format!("{:?}", state);
            let line = format!("  [id={}] {} proto={:?} state={}", id, name, proto, st);
            match proto {
                crate::privileged::egdf::EGDFProto::Block => block.push(line),
                crate::privileged::egdf::EGDFProto::Input => input.push(line),
                crate::privileged::egdf::EGDFProto::Net => net.push(line),
                crate::privileged::egdf::EGDFProto::Char => char_dev.push(line),
                _ => other.push(line),
            }
        }

        if !block.is_empty() {
            info.push_str("Block:\n");
            for s in &block {
                info.push_str(s);
                info.push('\n');
            }
        }
        if !char_dev.is_empty() {
            info.push_str("Char:\n");
            for s in &char_dev {
                info.push_str(s);
                info.push('\n');
            }
        }
        if !net.is_empty() {
            info.push_str("Net:\n");
            for s in &net {
                info.push_str(s);
                info.push('\n');
            }
        }
        if !input.is_empty() {
            info.push_str("Input:\n");
            for s in &input {
                info.push_str(s);
                info.push('\n');
            }
        }
        if !other.is_empty() {
            info.push_str("Other:\n");
            for s in &other {
                info.push_str(s);
                info.push('\n');
            }
        }
    }

    let blk_count = block::block_device_count();
    if blk_count > 0 {
        let bds = block::block_device_list();
        info.push_str(&format!(
            "\nBlock Device Registry: {} device(s)\n",
            blk_count
        ));
        for (id, name, sectors) in &bds {
            info.push_str(&format!(
                "  [id={}] {} sectors={} size={}MB\n",
                id,
                name,
                sectors,
                *sectors as u64 * 512 / (1024 * 1024)
            ));
        }
    }

    info.push('\n');
    info
}

// ============================================================================
// FFI 兼容层 (C 接口)
// ============================================================================

/// C 兼容的初始化函数
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn driver_init() {
    let () = init_all();
}

/// C 兼容的关闭函数
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn driver_shutdown() {
    let () = shutdown_all();
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::driver::input::KeyboardDriver;
    use alloc::vec;
    use alloc::vec::Vec;

    /// 测试用字符设备驱动.
    ///
    /// x86_64 的字符设备业务 (serial/vga) 已下沉 functions, privileged 不再持有
    /// 可供测试的 Char 驱动实例 (见 `privileged/driver/char/mod.rs` 顶部说明);
    /// privileged 测试不得反向依赖 functions, 故此处以本地 mock 覆盖
    /// `DeviceType::Char` 的 trait 分发路径.
    struct MockCharDriver;

    impl Driver for MockCharDriver {
        fn name(&self) -> &'static str {
            "mock-char"
        }
        fn device_type(&self) -> DeviceType {
            DeviceType::Char
        }
        fn init(&mut self) -> DriverResult<()> {
            Ok(())
        }
        fn shutdown(&mut self) -> DriverResult<()> {
            Ok(())
        }
    }

    /// 测试用块设备驱动.
    ///
    /// privileged 存储控制器业务 (AHCI/NVMe/ATA) 已整体下沉 functions
    /// (`functions::driver::storage`), privileged 不再持有可供测试的 Block 驱动
    /// 实例; privileged 测试不得反向依赖 functions, 故此处以本地 mock 覆盖
    /// `DeviceType::Block` 的 trait 分发路径.
    struct MockBlockDriver;

    impl Driver for MockBlockDriver {
        fn name(&self) -> &'static str {
            "mock-block"
        }
        fn device_type(&self) -> DeviceType {
            DeviceType::Block
        }
        fn init(&mut self) -> DriverResult<()> {
            Ok(())
        }
        fn shutdown(&mut self) -> DriverResult<()> {
            Ok(())
        }
    }

    #[test]
    fn test_module_structure() {
        assert_eq!(DeviceType::Block.to_string(), "Block");
        assert_eq!(DeviceType::Char.to_string(), "Char");

        let _controller = MockBlockDriver;

        let _driver = KeyboardDriver::new();

        let char_driver = MockCharDriver;
        assert_eq!(char_driver.device_type(), DeviceType::Char);
    }

    #[test]
    fn test_driver_trait_polymorphism() {
        let blk = MockBlockDriver;
        let kb = KeyboardDriver::new();
        let com = MockCharDriver;

        let drivers: Vec<&dyn Driver> = vec![&blk, &kb, &com];

        for driver in &drivers {
            assert!(driver.name().len() > 0);
            assert!(matches!(
                driver.device_type(),
                DeviceType::Block | DeviceType::Input | DeviceType::Char
            ));
        }
    }

    #[test]
    fn test_error_handling() {
        let err = DriverError::InvalidParameter;
        let result: DriverResult<u32> = Err(err);

        assert!(result.is_err());
        assert_eq!(result.unwrap_err().to_string(), "Invalid parameter");
    }

    #[test]
    fn test_device_info_creation() {
        let info = DeviceInfo::new("test", DeviceType::Other);

        assert!(info.id > 0);
        assert_eq!(info.name, "test");
        assert_eq!(info.device_type, DeviceType::Other);
        assert!(!info.initialized);
    }
}
