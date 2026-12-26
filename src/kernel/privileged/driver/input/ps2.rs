//! PS/2 控制器共享端口层 (x86_64).
//!
//! 键盘与鼠标共用 i8042 的两个 I/O 端口 (`0x60` 数据 / `0x64` 状态与命令).
//! `IoPort` 的 SAFETY 契约要求同一端口区间不得有两个实例, 故端口在此集中
//! 初始化一次, 驱动侧只通过本模块的短临界区原语访问.
//!
//! 原语分两层:
//! - `read_status` / `read_data_now` / `write_data_raw` / `write_cmd_raw`:
//!   单次端口访问, 供 IRQ 路径按状态位直接取数, 不做忙等;
//! - `send_data` / `send_command` / `read_data`: 带 100ms 有界等待的
//!   初始化与命令序列原语.

#![deny(missing_docs)]

use crate::privileged::ioport::IoPort;
use crate::privileged::sync::IrqSpinLock;

/// PS/2 数据端口.
const PS2_DATA_PORT: u16 = 0x60;
/// PS/2 状态/命令端口.
const PS2_CMD_PORT: u16 = 0x64;

/// 状态寄存器: 输出缓冲区满.
pub(crate) const PS2_STATUS_OUTPUT_FULL: u8 = 0x01;
/// 状态寄存器: 输入缓冲区满.
pub(crate) const PS2_STATUS_INPUT_FULL: u8 = 0x02;
/// 状态寄存器: 数据来自辅助设备 (鼠标).
pub(crate) const PS2_STATUS_AUX_DATA: u8 = 0x20;

/// PS/2 控制器缓冲区等待的墙钟预算.
const PS2_IO_TIMEOUT_MS: u64 = 100;
/// PS/2 缓冲区等待的迭代回退上限 (时基未建立时使用).
const PS2_IO_TIMEOUT_ROUNDS: u32 = 100_000;

/// 两个 PS/2 端口的独占句柄.
struct Ps2Ports {
    data: IoPort,
    cmd: IoPort,
}

/// 全局端口表; `None` 表示尚未初始化 (host 单测不触碰端口).
static PS2_PORTS: IrqSpinLock<Option<Ps2Ports>> = IrqSpinLock::new(None);

/// 初始化 PS/2 端口 (幂等).
///
/// # Errors
/// 端口构造失败 (理论上端口号常量不会失败) 返回错误字符串.
pub(crate) fn init_ports() -> Result<(), &'static str> {
    let mut ports = PS2_PORTS.lock();
    if ports.is_some() {
        return Ok(());
    }
    // 安全说明: `new_safe` 的契约要求端口范围合法且全仓不重叠.
    // 0x60 与 0x64 是 i8042 固定端口, 长度均为 1 不重叠; 本模块是全仓
    // 唯一持有这两个 IoPort 的位置, 键盘/鼠标共享同一实例.
    let data = IoPort::new_safe(PS2_DATA_PORT, 1, "ps2-data")?;
    let cmd = IoPort::new_safe(PS2_CMD_PORT, 1, "ps2-cmd")?;
    *ports = Some(Ps2Ports { data, cmd });
    Ok(())
}

/// 在端口表已初始化时执行一次短访问.
fn with_ports<R>(f: impl FnOnce(&Ps2Ports) -> R) -> Option<R> {
    let ports = PS2_PORTS.lock();
    ports.as_ref().map(f)
}

/// 读取状态寄存器; 未初始化返回 `None`.
pub(crate) fn read_status() -> Option<u8> {
    with_ports(|p| p.cmd.read_u8(0))
}

/// 从数据端口读取一个字节 (调用方确认输出缓冲区已满).
pub(crate) fn read_data_now() -> Option<u8> {
    with_ports(|p| p.data.read_u8(0))
}

/// 向数据端口直接写一个字节 (调用方已等待输入缓冲区空).
fn write_data_raw(value: u8) -> bool {
    with_ports(|p| p.data.write_u8(0, value)).is_some()
}

/// 向命令端口直接写一个字节 (调用方已等待输入缓冲区空).
fn write_cmd_raw(value: u8) -> bool {
    with_ports(|p| p.cmd.write_u8(0, value)).is_some()
}

/// 等待输入缓冲区为空 (超时按尽力而为继续).
fn wait_input_buffer_empty() {
    let _ =
        crate::privileged::timer::poll_until_ms(PS2_IO_TIMEOUT_MS, PS2_IO_TIMEOUT_ROUNDS, || {
            read_status().is_some_and(|status| status & PS2_STATUS_INPUT_FULL == 0)
        });
}

/// 等待输出缓冲区满; 超时返回 `false`.
fn wait_output_buffer_full() -> bool {
    crate::privileged::timer::poll_until_ms(PS2_IO_TIMEOUT_MS, PS2_IO_TIMEOUT_ROUNDS, || {
        read_status().is_some_and(|status| status & PS2_STATUS_OUTPUT_FULL != 0)
    })
}

/// 向键盘/辅助设备数据端口发送字节 (带输入缓冲区等待).
pub(crate) fn send_data(value: u8) -> bool {
    wait_input_buffer_empty();
    write_data_raw(value)
}

/// 向控制器命令端口发送字节 (带输入缓冲区等待).
pub(crate) fn send_command(value: u8) -> bool {
    wait_input_buffer_empty();
    write_cmd_raw(value)
}

/// 从数据端口读取字节 (带输出缓冲区等待; 超时返回 `None`).
pub(crate) fn read_data() -> Option<u8> {
    if !wait_output_buffer_full() {
        return None;
    }
    read_data_now()
}

/// 丢弃输出缓冲区中已存在的字节 (最多 32 次, 避免异常硬件死循环).
pub(crate) fn drain_output() {
    for _ in 0..32 {
        match read_status() {
            Some(status) if status & PS2_STATUS_OUTPUT_FULL != 0 => {
                let _ = read_data_now();
            }
            _ => break,
        }
    }
}

/// 读取控制器命令字节 (命令 0x20).
pub(crate) fn read_controller_command() -> Option<u8> {
    if !send_command(0x20) {
        return None;
    }
    read_data()
}

/// 写控制器命令字节 (命令 0x60).
pub(crate) fn write_controller_command(value: u8) -> bool {
    send_command(0x60) && send_data(value)
}

/// 向辅助设备 (鼠标) 发送一个字节 (命令 0xD4 后写数据口) 并等待 ACK.
pub(crate) fn send_aux_data(value: u8) -> bool {
    if !send_command(0xD4) {
        return false;
    }
    if !send_data(value) {
        return false;
    }
    matches!(read_data(), Some(0xFA))
}
