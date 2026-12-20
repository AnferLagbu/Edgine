//! 模块 `char_io`。

use super::registry::EGDF_DEVICES;
use super::{Box, DeviceState, EGDFProto};

/// 通过 EGDF 从第一个就绪字符设备读取字节
pub fn egdf_char_read(buf: &mut [u8]) -> usize {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Char {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.char_ops() {
            return ops.read(dev.driver_data, buf);
        }
    }
    0
}

// ── 输入设备 I/O (统一入口) ──

/// 通过 EGDF 从第一个就绪输入设备读取一个字符
pub fn egdf_input_read() -> Option<u8> {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Input {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.input_ops() {
            return ops.read_char(dev.driver_data);
        }
    }
    None
}

/// 通过 EGDF 检查第一个就绪输入设备是否有数据
pub fn egdf_input_has_data() -> bool {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Input {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.input_ops() {
            return ops.has_char(dev.driver_data);
        }
    }
    false
}

// ── 工具 ──

/// 将 `Box` 转换为裸指针 (`Box::into_raw`) 并擦除类型, 所有权移交调用方.
#[must_use]
pub fn box_to_raw<T: ?Sized>(b: Box<T>) -> *mut u8 {
    Box::into_raw(b).cast::<u8>()
}
