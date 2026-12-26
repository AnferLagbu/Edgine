//! Bochs/QEMU VBE DISPI 最小 KMS 硬件机制.
//!
//! 只对已知 Bochs/QEMU 兼容 VGA (`0x1234:0x1111` / `0x80EE:0xBEEF`) 生效:
//! - 通过 DISPI 端口寄存器切换 `800x600/1024x768/1280x720` 32bpp 模式
//! - 用 `VIRT_WIDTH/VIRT_HEIGHT/X_OFFSET/Y_OFFSET` 把 VRAM 区间映射为扫描输出
//! - 用 VGA 输入状态寄存器轮询 vblank，并提供有界节拍兜底防止无显示设备时卡死
//!
//! 本模块不实现合成/模式策略: 所有权与模式校验由 functions 层 KMS 核心负责,
//! 显存块通过 `Framebuffer::write_vram_block` 的 `IoMem` 边界检查写入.

use crate::privileged::driver::display::Framebuffer;
use crate::privileged::mm::{PAGE_SIZE, PhysAddr};
use crate::privileged::sync::OnceLock;
use core::sync::atomic::{AtomicU32, Ordering};

/// Bochs KMS 后端探测结果（供 functions 层后端构造）.
#[derive(Clone, Copy, Debug)]
pub struct BochsKmsInfo {
    /// BAR0 暴露的线性 VRAM 总字节数.
    pub vram_size: u64,
}

/// 引导阶段保存的原始 DISPI 模式（GUI 释放/VT 切换恢复用）.
#[derive(Clone, Copy, Debug)]
struct BootMode {
    width: u32,
    height: u32,
    bpp: u8,
    pitch: u32,
}

/// Bochs KMS 设备状态（只写一次，之后只读）.
static KMS_INFO: OnceLock<BochsKmsInfo> = OnceLock::new();
/// 启动模式快照.
static BOOT_MODE: OnceLock<BootMode> = OnceLock::new();
/// 软件 vblank 序号（仅 Bochs KMS 使用）.
static VBLANK_SEQ: AtomicU32 = AtomicU32::new(0);

/// DISPI 索引/数据端口基址与长度.
///
/// 索引口在 `0x1CE`, 数据口在相邻的奇端口 `0x1CF`; DISPI 规定两者都用
/// 16 位端口访问, 因此数据口 `write_u16(1)` 的端口字节范围是 `0x1CF..0x1D1`,
/// 本对象保留 `0x1D0` 作为越界检查余量 (3 个端口字节).
const DISPI_PORT_BASE: u16 = 0x01CE;
const DISPI_PORT_LEN: u16 = 3;
/// DISPI 数据寄存器相对索引口偏移.
const DISPI_DATA_OFFSET: u16 = 1;
/// VGA 输入状态寄存器 1（读 bit3 为垂直回扫状态）.
const VGA_INPUT_STATUS_1_PORT: u16 = 0x03DA;
/// DISPI 寄存器索引.
const IDX_ID: u16 = 0;
const IDX_XRES: u16 = 1;
const IDX_YRES: u16 = 2;
const IDX_BPP: u16 = 3;
const IDX_ENABLE: u16 = 4;
const IDX_VIRT_WIDTH: u16 = 6;
const IDX_VIRT_HEIGHT: u16 = 7;
const IDX_X_OFFSET: u16 = 8;
const IDX_Y_OFFSET: u16 = 9;
/// 最低支持的 DISPI ID（ID5 = 0xB0C5）.
const DISPI_ID5: u16 = 0xB0C5;
/// `ENABLE` 位: 图形模式 / 线性帧缓冲 / 不清除显存.
const ENABLE_GRAPHICS: u16 = 0x01;
const ENABLE_LFB: u16 = 0x40;
const ENABLE_NOCLEARMEM: u16 = 0x80;
const ENABLE_KMS: u16 = ENABLE_GRAPHICS | ENABLE_LFB | ENABLE_NOCLEARMEM;
/// 单次 vblank 轮询上限（毫秒）; 超时按一个软件节拍计数，避免无头 QEMU 卡死.
const VBLANK_POLL_TIMEOUT_MS: u64 = 20;
/// 线性 VRAM 最小容量: 最大支持模式 `1280x720x32` 一帧.
#[cfg(target_arch = "x86_64")]
const MIN_VRAM_BYTES: u64 = 1280 * 720 * 4;

/// 获取 Bochs DISPI 端口句柄（固定合法端口，端口号不重叠）.
fn dispi_port() -> Option<crate::privileged::ioport::IoPort> {
    crate::privileged::ioport::IoPort::new_safe(DISPI_PORT_BASE, DISPI_PORT_LEN, "vbe-dispi").ok()
}

/// 读取 DISPI 寄存器.
fn dispi_read(port: &crate::privileged::ioport::IoPort, index: u16) -> u16 {
    port.write_u16(0, index);
    port.read_u16(DISPI_DATA_OFFSET)
}

/// 写入 DISPI 寄存器.
fn dispi_write(port: &crate::privileged::ioport::IoPort, index: u16, value: u16) {
    port.write_u16(0, index);
    port.write_u16(DISPI_DATA_OFFSET, value);
}

/// 启动时探测线性帧缓冲背后的 PCI Bochs VGA 并登记 KMS 信息.
///
/// 返回需要映射的 BAR0 字节数（供 `display_init` 完整映射 VRAM）; 非 Bochs、
/// 地址不匹配或 DISPI 不可用返回 `None`（调用方继续 simpledrm）.
#[cfg(target_arch = "x86_64")]
#[must_use]
pub fn init_probe(fb_addr: u64, width: u32, height: u32, bpp: u8, pitch: u32) -> Option<u64> {
    if KMS_INFO.get().is_some() {
        return KMS_INFO.get().map(|info| info.vram_size);
    }
    let port = dispi_port()?;
    if dispi_read(&port, IDX_ID) < DISPI_ID5 {
        return None;
    }
    let devices = crate::privileged::pci::find_by_class(crate::privileged::pci::CLASS_DISPLAY);
    let dev = devices.iter().find(|dev| {
        dev.subclass_code == 0x00
            && is_bochs_device(dev.vendor_id, dev.device_id)
            && dev.bar_count > 0
            && dev.bars[0].base_addr == fb_addr
    })?;
    let bar0 = &dev.bars[0];
    if !matches!(
        bar0.bar_type,
        crate::privileged::pci::BarType::Memory32 | crate::privileged::pci::BarType::Memory64
    ) || bar0.size < MIN_VRAM_BYTES
    {
        return None;
    }
    let boot_mode = BootMode {
        width,
        height,
        bpp,
        pitch,
    };
    let _ = BOOT_MODE.set(boot_mode);
    let info = BochsKmsInfo {
        vram_size: bar0.size,
    };
    let _ = KMS_INFO.set(info);
    crate::klog_info!(
        Driver,
        "[DISPLAY] Bochs KMS ready: {}x{}x{} BAR0=0x{:X} VRAM=0x{:X}",
        width,
        height,
        bpp,
        fb_addr,
        bar0.size
    );
    Some(bar0.size)
}

/// 非 x86_64 架构不启用 Bochs KMS（首轮 aarch64 保持 simpledrm）.
#[cfg(not(target_arch = "x86_64"))]
#[must_use]
pub fn init_probe(_fb_addr: u64, _width: u32, _height: u32, _bpp: u8, _pitch: u32) -> Option<u64> {
    None
}

/// 判断 PCI ID 是否为 Bochs/QEMU 兼容 VGA.
#[cfg(target_arch = "x86_64")]
fn is_bochs_device(vendor_id: u16, device_id: u16) -> bool {
    matches!((vendor_id, device_id), (0x1234, 0x1111) | (0x80EE, 0xBEEF))
}

/// 读取已探测到的 Bochs KMS 信息; 未启用返回 `None`.
#[must_use]
pub fn kms_info() -> Option<BochsKmsInfo> {
    KMS_INFO.get().copied()
}

/// 判断 Bochs KMS 是否已启用.
#[must_use]
pub fn is_active() -> bool {
    KMS_INFO.get().is_some()
}

/// 判断请求几何是否为后端支持的 32bpp 模式.
fn is_supported_mode(width: u32, height: u32, bpp: u32) -> bool {
    bpp == 32 && matches!((width, height), (800, 600) | (1024, 768) | (1280, 720))
}

/// 按 DISPI 端口寄存器配置一次完整图形模式（含虚拟页尺寸与起始偏移）.
fn program_mode(width: u32, height: u32, bpp: u32, pitch: u32, vram_offset: u64) -> Option<()> {
    let port = dispi_port()?;
    if dispi_read(&port, IDX_ID) < DISPI_ID5 {
        return None;
    }
    let virt_width_u32 = pitch.checked_mul(8)?.checked_div(bpp)?;
    let vram_size = KMS_INFO.get()?.vram_size;
    let virt_height = vram_size.checked_div(u64::from(pitch))?;
    let virt_width = u16::try_from(virt_width_u32).ok()?;
    let virt_height_u16 = u16::try_from(virt_height).ok()?;
    let xres = u16::try_from(width).ok()?;
    let yres = u16::try_from(height).ok()?;
    let bpp_u16 = u16::try_from(bpp).ok()?;
    let y_offset = vram_offset.checked_div(u64::from(pitch))?;
    let y_offset_u16 = u16::try_from(y_offset).ok()?;
    dispi_write(&port, IDX_ENABLE, 0);
    dispi_write(&port, IDX_XRES, xres);
    dispi_write(&port, IDX_YRES, yres);
    dispi_write(&port, IDX_BPP, bpp_u16);
    dispi_write(&port, IDX_VIRT_WIDTH, virt_width);
    dispi_write(&port, IDX_VIRT_HEIGHT, virt_height_u16);
    dispi_write(&port, IDX_X_OFFSET, 0);
    dispi_write(&port, IDX_Y_OFFSET, y_offset_u16);
    dispi_write(&port, IDX_ENABLE, ENABLE_KMS);
    // QEMU 的 VBE 在 ENABLE 从 0 切到 1 后会按寄存器的当前值重算扫描起点,
    // 但部分版本会在此刻把预先写入的偏移清零；启用后再写一次偏移, 保证
    // SETCRTC 首次进入非零页偏移时扫描缓冲区正确.
    dispi_write(&port, IDX_X_OFFSET, 0);
    dispi_write(&port, IDX_Y_OFFSET, y_offset_u16);
    Some(())
}

/// 在已启用模式下直接改写扫描起始偏移（硬件 page flip）.
fn set_scan_offset(pitch: u32, vram_offset: u64) -> Option<()> {
    let port = dispi_port()?;
    let lines = vram_offset.checked_div(u64::from(pitch))?;
    let lines_u16 = u16::try_from(lines).ok()?;
    dispi_write(&port, IDX_X_OFFSET, 0);
    dispi_write(&port, IDX_Y_OFFSET, lines_u16);
    Some(())
}

/// 将 `pages` 指向的完整扫描帧拷入 VRAM 并执行模式设置或硬件翻页.
///
/// 调用方已持有 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER` 锁与 GUI 显示权令牌，
/// 这里只做边界校验、显存块拷贝与 DISPI 编程，不分配内存.
#[must_use]
pub fn present_kms(
    fb: &mut Framebuffer,
    width: u32,
    height: u32,
    pitch: u32,
    vram_offset: u64,
    pages: &[PhysAddr],
    modeset: bool,
) -> bool {
    const CHUNK: usize = 512;
    let Some(info) = KMS_INFO.get() else {
        return false;
    };
    if !is_supported_mode(width, height, 32) || pitch != width.saturating_mul(4) {
        return false;
    }
    let Ok(row_bytes) = usize::try_from(pitch) else {
        return false;
    };
    let Ok(height_usize) = usize::try_from(height) else {
        return false;
    };
    let Some(size) = row_bytes.checked_mul(height_usize) else {
        return false;
    };
    let Ok(size_u64) = u64::try_from(size) else {
        return false;
    };
    let Some(end) = vram_offset.checked_add(size_u64) else {
        return false;
    };
    if end > info.vram_size || !vram_offset.is_multiple_of(u64::from(pitch)) {
        return false;
    }
    let Ok(page_bytes) = usize::try_from(PAGE_SIZE) else {
        return false;
    };
    let Some(buf_bytes) = pages.len().checked_mul(page_bytes) else {
        return false;
    };
    if size > buf_bytes {
        return false;
    }
    let mut buf = [0u8; CHUNK];
    let mut copied = 0usize;
    while copied < size {
        let chunk_len = (size - copied).min(CHUNK);
        if !crate::privileged::mm::anon_shared::copy_pages_to_slice(
            pages,
            copied,
            &mut buf[..chunk_len],
        ) {
            return false;
        }
        let Ok(offset) = u64::try_from(copied).map(|v| vram_offset + v) else {
            return false;
        };
        if !fb.write_vram_block(offset, &buf[..chunk_len]) {
            return false;
        }
        copied += chunk_len;
    }
    if modeset {
        program_mode(width, height, 32, pitch, vram_offset).is_some()
    } else {
        set_scan_offset(pitch, vram_offset).is_some()
    }
}

/// 恢复启动阶段保存的 DISPI 模式（`offset=0`），供释放 GUI/VT 切换恢复控制台.
///
/// 不触碰 `GLOBAL_FRAMEBUFFER` 内容; 控制台随后 `resume` 重绘.
pub fn restore_boot_mode() -> bool {
    let Some(boot) = BOOT_MODE.get().copied() else {
        return false;
    };
    if KMS_INFO.get().is_none() {
        return false;
    }
    let bpp_bits = u32::from(boot.bpp);
    program_mode(boot.width, boot.height, bpp_bits, boot.pitch, 0).is_some()
}

/// 读取当前 vblank 计数（Bochs KMS 启用后可用）.
#[must_use]
pub fn current_vblank() -> Option<u32> {
    KMS_INFO.get()?;
    Some(VBLANK_SEQ.load(Ordering::Acquire))
}

/// 等待下一次垂直回扫并返回递增后的 vblank 计数.
///
/// 优先轮询 VGA 输入状态寄存器 bit3 的翻转; 若 QEMU 无头模式不推进该位，
/// 则在 `VBLANK_POLL_TIMEOUT_MS` 到期后按软件节拍返回下一个序号，保证
/// `WAIT_VBLANK` 有界返回且计数严格递增.
#[must_use]
pub fn wait_vblank() -> Option<u32> {
    KMS_INFO.get()?;
    let port = crate::privileged::ioport::IoPort::new_safe(
        VGA_INPUT_STATUS_1_PORT,
        1,
        "vga-input-status-1",
    )
    .ok()?;
    let start_ms = crate::privileged::timer::get_uptime_ms();
    let initial = (port.read_u8(0) & 0x08) != 0;
    loop {
        let current = (port.read_u8(0) & 0x08) != 0;
        let elapsed_ms = crate::privileged::timer::get_uptime_ms().saturating_sub(start_ms);
        if current != initial || elapsed_ms >= VBLANK_POLL_TIMEOUT_MS {
            break;
        }
        // 进程上下文可睡眠: 用 1ms 粒度让出 CPU, 不持任何驱动锁.
        let _ = crate::privileged::timer::sleep::timer_sleep(1);
    }
    let next = VBLANK_SEQ.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    Some(next)
}
