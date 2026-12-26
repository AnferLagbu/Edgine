//! PS/2 鼠标驱动 (x86_64).
//!
//! 使用共享 PS/2 端口层的辅助设备通道 (IRQ12):
//! - 初始化: 打开 aux 端口、置控制器命令字节 aux IRQ 位、设置默认值并使能上报;
//! - 中断: 仅消费 status 中 `AUX_DATA` 置位的数据, 不抢键盘字节;
//! - 解释: 3 字节标准包 (按钮 + 带符号 dx/dy), PS/2 Y 向上为正, 转成 evdev
//!   `REL_Y` 向下为正; 按钮变化投递 `BTN_LEFT/RIGHT/MIDDLE`;
//! - 同步: 每个有效报文 (有位移或按钮变化) 以 `EV_SYN/SYN_REPORT` 结束.

#![deny(missing_docs)]

use super::capabilities::{MOUSE_BUTTONS, MOUSE_RELS};
use super::evdev;
use super::ps2;
use crate::privileged::driver::{DeviceInfo, DeviceType, Driver, DriverError, DriverResult};
use crate::privileged::sync::IrqSpinLock as Mutex;
use alloc::boxed::Box;
use edgine_abi::input::{BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, BUS_I8042, EV_KEY, EV_REL, REL_X, REL_Y};

/// 解码后的标准 3 字节 PS/2 鼠标报文.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MousePacket {
    /// X 方向位移 (向右为正).
    pub dx: i32,
    /// Y 方向位移 (evdev 口径: 向下为正).
    pub dy: i32,
    /// 按钮位: bit0 左 / bit1 右 / bit2 中.
    pub buttons: u8,
}

/// 3 字节标准鼠标包解析器 (纯状态机, host 可测).
#[derive(Debug, Clone, Copy)]
pub struct MouseParser {
    packet: [u8; 3],
    index: u8,
}

impl Default for MouseParser {
    fn default() -> Self {
        Self::new()
    }
}

impl MouseParser {
    /// 创建空解析器.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            packet: [0; 3],
            index: 0,
        }
    }

    /// 灌入一字节; 凑满 3 字节时返回一个完整报文.
    ///
    /// 首字节必须含 bit3 (`0x08`, 3 字节包同步标志); 不含则视为失步并丢弃,
    /// 等待下一次同步字节. 位移符号扩展取首字节 bit4/bit5.
    pub fn feed(&mut self, byte: u8) -> Option<MousePacket> {
        if self.index == 0 && (byte & 0x08) == 0 {
            return None;
        }
        self.packet[usize::from(self.index)] = byte;
        self.index += 1;
        if self.index < 3 {
            return None;
        }
        self.index = 0;
        let flags = self.packet[0];
        let mut dx = i32::from(self.packet[1]);
        let mut dy = i32::from(self.packet[2]);
        if flags & 0x10 != 0 {
            dx -= 256;
        }
        if flags & 0x20 != 0 {
            dy -= 256;
        }
        // PS/2 向上为正, evdev REL_Y 向下为正.
        dy = -dy;
        Some(MousePacket {
            dx,
            dy,
            buttons: flags & 0x07,
        })
    }
}

/// PS/2 鼠标驱动器.
pub struct MouseDriver {
    /// 设备信息.
    info: DeviceInfo,
    /// 是否已初始化.
    initialized: bool,
    /// 报文解析状态机.
    parser: MouseParser,
    /// 上一次按钮状态 (用于只上报变化的按钮).
    buttons: u8,
    /// evdev 设备号.
    evdev_id: Option<u8>,
}

impl Driver for MouseDriver {
    fn name(&self) -> &'static str {
        "PS/2 Mouse"
    }

    fn device_type(&self) -> DeviceType {
        DeviceType::Input
    }

    fn init(&mut self) -> DriverResult<()> {
        ps2::drain_output();
        // 1. 打开 aux (鼠标) 端口.
        if !ps2::send_command(0xA8) {
            return Err(DriverError::HardwareError);
        }
        // 2. 读控制器命令字节, 置 aux IRQ 位 (bit1) 并保持键盘 IRQ (bit0).
        let command = ps2::read_controller_command().ok_or(DriverError::HardwareError)?;
        if !ps2::write_controller_command(command | 0x02 | 0x01) {
            return Err(DriverError::HardwareError);
        }
        // 3. 设置默认值 + 使能数据上报.
        if !ps2::send_aux_data(0xF6) || !ps2::send_aux_data(0xF4) {
            return Err(DriverError::HardwareError);
        }
        self.initialized = true;
        Ok(())
    }

    fn shutdown(&mut self) -> DriverResult<()> {
        self.initialized = false;
        Ok(())
    }

    fn is_ready(&self) -> bool {
        self.initialized
    }

    fn status(&self) -> &'static str {
        if self.initialized {
            "Ready"
        } else {
            "Not initialized"
        }
    }
}

impl Default for MouseDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl MouseDriver {
    /// 创建新鼠标驱动实例 (不触碰硬件).
    #[must_use]
    pub fn new() -> Self {
        Self {
            info: DeviceInfo::new("ps2_mouse", DeviceType::Input),
            initialized: false,
            parser: MouseParser::new(),
            buttons: 0,
            evdev_id: None,
        }
    }

    /// 绑定 evdev 设备号.
    fn bind_evdev(&mut self, id: Option<u8>) {
        self.evdev_id = id;
    }

    /// 发布一个完整报文到 evdev.
    fn publish_packet(&mut self, packet: MousePacket) {
        if let Some(id) = self.evdev_id {
            let mut changed = false;
            if packet.dx != 0 {
                evdev::emit(id, EV_REL, REL_X, packet.dx);
                changed = true;
            }
            if packet.dy != 0 {
                evdev::emit(id, EV_REL, REL_Y, packet.dy);
                changed = true;
            }
            let button_map = [(0x01, BTN_LEFT), (0x02, BTN_RIGHT), (0x04, BTN_MIDDLE)];
            for (bit, code) in button_map {
                let was = self.buttons & bit != 0;
                let now = packet.buttons & bit != 0;
                if was != now {
                    evdev::emit(id, EV_KEY, code, i32::from(now));
                    changed = true;
                }
            }
            if changed {
                evdev::emit_sync(id);
            }
        }
        self.buttons = packet.buttons;
    }

    /// 处理 IRQ12: 只读取带 `AUX_DATA` 标记的字节.
    pub fn handle_interrupt(&mut self) -> bool {
        let Some(status) = ps2::read_status() else {
            return false;
        };
        if status & ps2::PS2_STATUS_OUTPUT_FULL == 0 || status & ps2::PS2_STATUS_AUX_DATA == 0 {
            return false;
        }
        let Some(byte) = ps2::read_data_now() else {
            return false;
        };
        if let Some(packet) = self.parser.feed(byte) {
            self.publish_packet(packet);
            return true;
        }
        false
    }

    /// 获取设备信息.
    #[must_use]
    pub fn get_info(&self) -> &DeviceInfo {
        &self.info
    }
}

/// 全局鼠标驱动实例.
static MOUSE_DEVICE: Mutex<Option<Box<MouseDriver>>> = Mutex::new(None);

/// 注册 IRQ12 并接通 IOAPIC 路由.
#[cfg(target_arch = "x86_64")]
fn register_mouse_irq() {
    use crate::privileged::idt::{IRQ_BASE, IdtManager};

    extern "C" fn entry(_frame: *mut crate::privileged::idt::InterruptFrame) {
        mouse_irq_handler();
    }

    if IdtManager::instance()
        .register_irq(12, entry, "ps2-mouse", 0)
        .is_err()
    {
        crate::klog_warn!(Driver, "mouse: IRQ12 IDT 注册失败, 鼠标不可用");
        return;
    }
    let apic_id = crate::privileged::glue::low_u8_from_u32(crate::privileged::arch::apic::get_id());
    if crate::privileged::arch::ioapic::route_intx_irq(12, IRQ_BASE + 12, apic_id).is_err() {
        crate::klog_warn!(Driver, "mouse: IRQ12 IOAPIC 路由失败, 鼠标不可用");
        return;
    }
    IdtManager::enable_irq(12);
}

/// 处理鼠标中断.
extern "C" fn mouse_irq_handler() {
    if let Some(mut guard) = MOUSE_DEVICE.try_lock()
        && let Some(ref mut driver) = *guard
    {
        driver.handle_interrupt();
    }
}

/// 初始化 PS/2 鼠标 (供 `super::input_init` 调用).
pub(crate) fn mouse_init() {
    if ps2::init_ports().is_err() {
        crate::klog_warn!(Driver, "mouse: PS/2 端口初始化失败");
        return;
    }
    let mut driver = Box::new(MouseDriver::new());
    if let Err(e) = driver.init() {
        crate::klog_warn!(Driver, "mouse: driver init failed: {}", e);
        return;
    }
    let evdev_id = evdev::register_device(
        "edgine-ps2-mouse",
        BUS_I8042,
        0x0002,
        0x0002,
        0x0100,
        MOUSE_BUTTONS,
        MOUSE_RELS,
    );
    driver.bind_evdev(evdev_id);
    *MOUSE_DEVICE.lock() = Some(driver);
}

/// 打开 IRQ12 路由 (在 i8042 全部初始化完成后调用).
pub(crate) fn mouse_enable_irq() {
    register_mouse_irq();
    crate::klog_info!(Driver, "mouse: PS/2 mouse initialized");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_decodes_standard_packet_with_sign_and_y_flip() {
        let mut parser = MouseParser::new();
        // p0: bit3 sync + bit5 Y sign + left button; dx=+1; p2=0xFE (-2) -> evdev dy=+2.
        assert_eq!(parser.feed(0x29), None);
        assert_eq!(parser.feed(0x01), None);
        let packet = parser.feed(0xFE).expect("packet");
        assert_eq!(
            packet,
            MousePacket {
                dx: 1,
                dy: 2,
                buttons: 0x01,
            }
        );
    }

    #[test]
    fn parser_resync_drops_byte_without_sync_bit() {
        let mut parser = MouseParser::new();
        assert_eq!(parser.feed(0x00), None);
        // p0 = 0x08|0x10 => bit3 sync + bit4 X sign; dx=0xFE (-2); dy=0x01 -> evdev -1.
        assert_eq!(parser.feed(0x18), None);
        assert_eq!(parser.feed(0xFE), None);
        let packet = parser.feed(0x01).expect("packet");
        assert_eq!(packet.dx, -2);
        assert_eq!(packet.dy, -1);
        assert_eq!(packet.buttons, 0);
    }

    #[test]
    fn mouse_driver_metadata() {
        let driver = MouseDriver::new();
        assert_eq!(driver.name(), "PS/2 Mouse");
        assert_eq!(driver.device_type(), DeviceType::Input);
        assert!(!driver.is_ready());
    }
}
