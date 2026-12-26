//! 显示子系统 (Display Subsystem)
//!
//! 提供完整的显示支持：
//! - **Framebuffer**: 帧缓冲驱动
//! - **VBE 原语**: 显示模式探测与帧缓冲映射
//!
//! ## 架构
//!
//! ```text
//! Display Subsystem
//! └── framebuffer.rs  # Framebuffer驱动
//! ```
//!
//! 显示控制器管理策略 (`controller.rs`) 已于 2-E 批次迁至
//! `functions::driver::display::controller`; framebuffer 的**绘图算法**已按
//! `docs/plan/framekernel-paradigm-enforcement.md` §6.3 下沉
//! `functions::driver::display::framebuffer_ops`, 此处仅保留像素格式转换、
//! MMIO 读写与滚动机制原语 (font 因被 gfx_console 机制直接绑定而保留)。

#![deny(missing_docs)]

/// Bochs/QEMU VBE DISPI 最小 KMS 硬件机制（模式切换、VRAM 翻页、vblank）.
pub mod bochs;
pub mod font;
pub mod framebuffer;
/// 帧缓冲绘图策略契约与注册表 (functions 实现, privileged 调用)
pub mod framebuffer_ops;
/// 帧缓冲 MTRR/Write-Combining 策略 (x86_64)
#[cfg(target_arch = "x86_64")]
pub mod mtrr;
/// 帧缓冲自检: 初始化后校验绘制、滚动与像素读写的基本功能（仅自测构建编入）
#[cfg(feature = "kernel_selftest")]
pub mod self_test;

// 导出Framebuffer类型
pub use framebuffer::{Color, Framebuffer, PixelFormat, Point, Rect, colors};
// 绘图策略契约与注册表 (functions 实现, privileged 调用)
pub use framebuffer_ops::{
    FramebufferOps, PixelCanvas, current_framebuffer_ops, register_framebuffer_ops,
};

use super::infra;
use super::infra::{Driver, DriverError};
use crate::privileged::iomem::IoMem;
#[cfg(target_arch = "x86_64")]
use crate::privileged::ioport::IoPort;
use crate::privileged::mm::PhysAddr;
use crate::privileged::sync::IrqSpinLock;

struct DisplayDriver;

impl Driver for DisplayDriver {
    fn name(&self) -> &'static str {
        "display"
    }
    fn device_type(&self) -> infra::DeviceType {
        infra::DeviceType::Other
    }
    fn init(&mut self) -> infra::Result<()> {
        Ok(())
    }
    fn shutdown(&mut self) -> infra::Result<()> {
        Ok(())
    }
    fn is_ready(&self) -> bool {
        true
    }
}

// ============================================================================
// 全局帧缓冲实例
// ============================================================================

/// 全局帧缓冲 — 在 `display_init()` 中初始化，之后只读访问
static GLOBAL_FRAMEBUFFER: IrqSpinLock<Option<Framebuffer>> = IrqSpinLock::new(None);

/// 帧缓冲物理地址 — 供 `sys_fb_mmap` 映射到用户空间
pub static FB_PHYS_ADDR: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 帧缓冲物理大小 — 供 `sys_fb_mmap` 校验
pub static FB_PHYS_SIZE: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 获取全局帧缓冲的锁守卫
///
/// 返回 `IrqSpinLockGuard` 持有锁期间访问帧缓冲。
/// 调用方通过 `.as_ref()` 获取 `Option<&Framebuffer>`。
pub fn get_framebuffer()
-> Option<crate::privileged::sync::IrqSpinLockGuard<'static, Option<Framebuffer>>> {
    let guard = GLOBAL_FRAMEBUFFER.lock();
    if guard.is_some() { Some(guard) } else { None }
}

/// 以非阻塞方式获取全局帧缓冲的锁守卫
///
/// 供 panic 上下文使用: panic 可能发生在已持有帧缓冲锁的路径内, 阻塞获取会
/// 同核自旋死锁, 故锁被占用时返回 `None`, 由调用方跳过图形输出.
pub fn try_get_framebuffer()
-> Option<crate::privileged::sync::IrqSpinLockGuard<'static, Option<Framebuffer>>> {
    let guard = GLOBAL_FRAMEBUFFER.try_lock()?;
    if guard.is_some() { Some(guard) } else { None }
}

// ============================================================================
// MTRR / WC 与写吞吐探针 (x86_64)
// ============================================================================

/// 读 TSC (以 `lfence` 保证不越过前面的存储).
#[cfg(all(feature = "kernel_selftest", target_arch = "x86_64"))]
fn read_tsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: `rdtsc` 只读时间戳计数器, 无操作数; `lfence` 是顺序屏障.
    unsafe {
        core::arch::asm!("lfence; rdtsc", out("eax") low, out("edx") high, options(nomem, nostack));
    }
    (u64::from(high) << 32) | u64::from(low)
}

/// 用 `write_row_raw` 写屏底 8 行, 返回 `(耗时 TSC 周期, 写入字节数)`.
///
/// MTRR 改成 WC 前后各测一次, 用周期比值判断带宽是否真的提升. 这里直接
/// 走控制台热路径的同一个写函数, 测的就是真实重绘代价. 仅 `kernel_selftest`
/// 构建编入: 默认镜像不做写探针, 也不再加 WC 前后的额外写屏.
#[cfg(all(feature = "kernel_selftest", target_arch = "x86_64"))]
fn probe_framebuffer_write() -> Option<(u64, u64)> {
    /// 探针源数据: 全零, 只关心写带宽.
    static ROW: [u8; 8192] = [0; 8192];
    GLOBAL_FRAMEBUFFER.with_mut(|opt| -> Option<(u64, u64)> {
        let framebuffer = opt.as_mut()?;
        let row_len = (framebuffer.pitch() as usize).min(ROW.len());
        if row_len == 0 {
            return None;
        }
        let rows = 8u32.min(framebuffer.height());
        let start = framebuffer.height() - rows;
        let begin = read_tsc();
        let mut bytes = 0u64;
        for y in start..framebuffer.height() {
            framebuffer.write_row_raw(y, &ROW[..row_len]);
            bytes += row_len as u64;
        }
        // SAFETY: `sfence` 只做存储顺序屏障, 无操作数; WC 缓冲在此排空.
        unsafe {
            core::arch::asm!("sfence", options(nomem, nostack));
        }
        Some((read_tsc().wrapping_sub(begin), bytes))
    })
}

/// 尝试把帧缓冲置为 WC, 并用前后写探针量化收益.
///
/// 任何无法证明安全的情况都保持原状 (fail-closed), 只记录原因.
#[cfg(target_arch = "x86_64")]
fn setup_framebuffer_wc(phys: u64, size: u64) {
    mtrr::log_state();
    #[cfg(feature = "kernel_selftest")]
    let before = probe_framebuffer_write();
    let outcome = mtrr::enable_wc_for_framebuffer(phys, size);
    #[cfg(feature = "kernel_selftest")]
    let after = probe_framebuffer_write();

    crate::klog_info!(
        Driver,
        "[DISPLAY] MTRR WC: applied={} reason={} cover=0x{:X}+0x{:X}",
        u8::from(outcome.applied),
        outcome.reason,
        outcome.cover.0,
        outcome.cover.1
    );
    #[cfg(feature = "kernel_selftest")]
    match (before, after) {
        (Some((pre_cycles, pre_bytes)), Some((post_cycles, _))) => {
            let permille = post_cycles.saturating_mul(1000) / pre_cycles.max(1);
            crate::klog_info!(
                Driver,
                "[DISPLAY] fb write probe: {} B {} -> {} cycles (after={}/1000 of before)",
                pre_bytes,
                pre_cycles,
                post_cycles,
                permille
            );
        }
        _ => crate::klog_drv_warn!("[DISPLAY] fb write probe unavailable"),
    }
}

// ============================================================================
// 像素格式推断
// ============================================================================

/// 根据 Multiboot2 `FramebufferInfo` 中的 bpp 和 RGB 字段位置推断像素格式
///
/// 只接受字节对齐的常见布局 (32 位四种通道排列、24 位两种、16 位 5-6-5);
/// 其余布局返回 `None`, 由调用方 fail-closed, 避免按错误通道写入显存.
fn infer_pixel_format(
    bpp: u8,
    red_pos: u8,
    green_pos: u8,
    blue_pos: u8,
    red_size: u8,
    green_size: u8,
    blue_size: u8,
) -> Option<PixelFormat> {
    match bpp {
        32 if red_size == 8 && green_size == 8 && blue_size == 8 => {
            match (red_pos, green_pos, blue_pos) {
                (16, 8, 0) => Some(PixelFormat::Argb8888),
                (8, 16, 24) => Some(PixelFormat::Bgra8888),
                (0, 8, 16) => Some(PixelFormat::Rgbx8888),
                (24, 16, 8) => Some(PixelFormat::Xbgr8888),
                _ => None,
            }
        }
        24 if red_size == 8 && green_size == 8 && blue_size == 8 => {
            match (red_pos, green_pos, blue_pos) {
                (0, 8, 16) => Some(PixelFormat::Rgb888),
                (16, 8, 0) => Some(PixelFormat::Bgr888),
                _ => None,
            }
        }
        16 if red_pos == 11
            && green_pos == 5
            && blue_pos == 0
            && red_size == 5
            && green_size == 6
            && blue_size == 5 =>
        {
            Some(PixelFormat::Rgb565)
        }
        _ => None,
    }
}

/// 已校验的引导器帧缓冲描述 (统一 MB2 / DTB simple-framebuffer / PCI DISPI)
#[derive(Debug, Clone, Copy)]
struct BootFb {
    /// 物理起始地址
    addr: u64,
    /// 水平像素数
    width: u32,
    /// 垂直像素数
    height: u32,
    /// 每像素位深
    bpp: u8,
    /// 每行字节数
    pitch: u32,
    /// 已推断的像素格式
    format: PixelFormat,
}

impl BootFb {
    /// 从 Multiboot2 tag 8 构造; 非 RGB 或布局/行距不合法时返回 `None`
    fn from_mb2(info: &crate::privileged::boot::multiboot2_fb::FramebufferInfo) -> Option<Self> {
        if info.fb_type != 1 {
            return None;
        }
        let format = infer_pixel_format(
            info.bpp,
            info.red_field_position,
            info.green_field_position,
            info.blue_field_position,
            info.red_mask_size,
            info.green_mask_size,
            info.blue_mask_size,
        )?;
        let min_pitch = info
            .width
            .checked_mul(u32::from(info.bpp) / 8)
            .filter(|pitch| *pitch > 0)?;
        if info.pitch < min_pitch || info.size().is_none() {
            return None;
        }
        Some(Self {
            addr: info.addr,
            width: info.width,
            height: info.height,
            bpp: info.bpp,
            pitch: info.pitch,
            format,
        })
    }

    /// 从设备树 `/chosen/simple-framebuffer` 构造; 格式在解析阶段已校验
    fn from_dtb(fb: &crate::privileged::dtb::SimpleFramebuffer) -> Option<Self> {
        use crate::privileged::dtb::SimpleFbFormat;

        let format = match fb.format {
            SimpleFbFormat::R5G6B5 => PixelFormat::Rgb565,
            SimpleFbFormat::A8B8G8R8 => PixelFormat::Rgbx8888,
            SimpleFbFormat::X8R8G8B8 | SimpleFbFormat::A8R8G8B8 => PixelFormat::Argb8888,
            SimpleFbFormat::R8G8B8 => PixelFormat::Rgb888,
            SimpleFbFormat::B8G8R8 => PixelFormat::Bgr888,
        };
        Some(Self {
            addr: fb.addr,
            width: fb.width,
            height: fb.height,
            bpp: u8::try_from(fb.format.bytes_per_pixel() * 8).ok()?,
            pitch: fb.stride,
            format,
        })
    }

    /// 实际扫描区字节数
    fn size(&self) -> Option<u64> {
        u64::from(self.pitch).checked_mul(u64::from(self.height))
    }
}

// ============================================================================
// PCI VGA 帧缓冲探测（QEMU -kernel 启动时的回退方案, x86_64 专用）
// ============================================================================

#[cfg(target_arch = "x86_64")]
/// Bochs VBE DISPI MMIO 寄存器偏移（相对于 BAR0）
const VBE_DISPI_MMIO_BASE: u64 = 0x500;

/// Bochs VBE DISPI 端口 I/O 地址
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_PORT_INDEX: u16 = 0x01CE;
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_PORT_DATA: u16 = 0x01CF;
/// 数据口相对 DISPI 端口句柄基址 (索引口) 的偏移
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_DATA_OFFSET: u16 = VBE_DISPI_PORT_DATA - VBE_DISPI_PORT_INDEX;

/// Bochs VBE DISPI 寄存器索引
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_INDEX_ID: u16 = 0;
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_INDEX_XRES: u16 = 1;
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_INDEX_YRES: u16 = 2;
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_INDEX_BPP: u16 = 3;
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_INDEX_ENABLE: u16 = 4;

/// Bochs VBE DISPI ID 值
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_ID5: u16 = 0xB0C5;
/// Bochs DISPI `ENABLE` 位: 启用图形模式
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_ENABLED: u16 = 0x01;
/// Bochs DISPI `ENABLE` 位: 启用线性帧缓冲
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_LFB_ENABLED: u16 = 0x40;
/// 无引导器模式信息时，Bochs/QEMU 回退模式
#[cfg(target_arch = "x86_64")]
const BOCHS_FALLBACK_WIDTH: u32 = 1024;
#[cfg(target_arch = "x86_64")]
const BOCHS_FALLBACK_HEIGHT: u32 = 768;
#[cfg(target_arch = "x86_64")]
const BOCHS_FALLBACK_BPP: u8 = 32;

/// Bochs VBE DISPI MMIO 寄存器区最小长度 (ID..ENABLE 共 5 个 16 位寄存器)
#[cfg(target_arch = "x86_64")]
const VBE_DISPI_MMIO_SIZE: u64 = VBE_DISPI_MMIO_BASE + 5 * 2;

/// 判断是否为已知的 Bochs/QEMU 兼容 VGA (避免在真实 GPU 上探 DISPI 端口)
#[cfg(target_arch = "x86_64")]
fn is_bochs_compatible(vendor_id: u16, device_id: u16) -> bool {
    matches!((vendor_id, device_id), (0x1234, 0x1111) | (0x80EE, 0xBEEF))
}

/// 通过 Bochs DISPI 端口读取 VGA 帧缓冲分辨率
#[cfg(target_arch = "x86_64")]
fn read_bochs_disp_mode() -> Option<(u32, u32, u8)> {
    // SAFETY: 0x01CE..0x01D0 (索引口 0x01CE / 数据口 0x01CF) 是 Bochs VBE DISPI 的
    // 专用 16 位 PIO 区间; 16 位 in/out 各跨 2 个字节端口, 故句柄长度取 3 才能同时
    // 容纳偏移 0 (索引口) 与偏移 1 (数据口). 全仓无第二个使用者, 独占与配对依据见
    // 文件末「unsafe 依据单源」段.
    let port = unsafe { IoPort::new(VBE_DISPI_PORT_INDEX, 3, "vbe-dispi") }.ok()?;
    port.write_u16(0, VBE_DISPI_INDEX_ID);
    let id = port.read_u16(VBE_DISPI_DATA_OFFSET);
    if id < VBE_DISPI_ID5 {
        // Bochs DISPI 不存在或版本太老 (< 0xB0C5)
        return None;
    }
    port.write_u16(0, VBE_DISPI_INDEX_ENABLE);
    let enabled = port.read_u16(VBE_DISPI_DATA_OFFSET);
    if enabled == 0 {
        return None;
    }
    port.write_u16(0, VBE_DISPI_INDEX_XRES);
    let xres = u32::from(port.read_u16(VBE_DISPI_DATA_OFFSET));
    port.write_u16(0, VBE_DISPI_INDEX_YRES);
    let yres = u32::from(port.read_u16(VBE_DISPI_DATA_OFFSET));
    port.write_u16(0, VBE_DISPI_INDEX_BPP);
    let bpp = crate::privileged::glue::low_u8_from_u16(port.read_u16(VBE_DISPI_DATA_OFFSET));
    if xres == 0 || yres == 0 || bpp == 0 {
        return None;
    }
    Some((xres, yres, bpp))
}

/// 通过 MMIO 读取 Bochs DISPI 寄存器 (替代 port I/O)
///
/// # Safety
///
/// - `mmio_base` 必须是有效的 VGA BAR0 映射地址
/// - 偏移计算: `VBE_DISPI_MMIO_BASE` + reg * 2 (每寄存器 2 字节间距)
#[cfg(target_arch = "x86_64")]
unsafe fn read_bochs_disp_mode_mmio(mmio_base: u64) -> Option<(u32, u32, u8)> {
    // K-1e: runtime 低半区恒等已退役, MMIO 必须经 `phys_to_virt` 高半区别名.
    // SAFETY: mmio_base 是 VGA BAR0 物理地址且已由启动页表覆盖; 本处按 DISPI
    // 寄存器布局做 volatile 读, 最高偏移 = 0x500 + 4*2 = 0x508, 落在 BAR0 内.
    unsafe {
        let base = crate::privileged::mm::phys_to_virt(mmio_base) + VBE_DISPI_MMIO_BASE;
        let read_reg = |reg: u16| -> u16 {
            core::ptr::read_volatile((base + u64::from(reg) * 2) as *const u16)
        };
        let id = read_reg(VBE_DISPI_INDEX_ID);
        if id < VBE_DISPI_ID5 {
            return None;
        }
        let enabled = read_reg(VBE_DISPI_INDEX_ENABLE);
        if enabled == 0 {
            return None;
        }
        let xres = u32::from(read_reg(VBE_DISPI_INDEX_XRES));
        let yres = u32::from(read_reg(VBE_DISPI_INDEX_YRES));
        let bpp = crate::privileged::glue::low_u8_from_u16(read_reg(VBE_DISPI_INDEX_BPP));
        if xres == 0 || yres == 0 || bpp == 0 {
            return None;
        }
        Some((xres, yres, bpp))
    }
}

/// 通过 MMIO 编程 Bochs DISPI 为指定图形模式 (仅在引导器未设模式时使用)
///
/// # Safety
///
/// - `mmio_base` 必须是已知 Bochs/QEMU VGA 的 BAR0 映射地址
/// - 调用方必须保证 BAR0 覆盖 `VBE_DISPI_MMIO_SIZE`
#[cfg(target_arch = "x86_64")]
unsafe fn program_bochs_disp_mode_mmio(
    mmio_base: u64,
    width: u32,
    height: u32,
    bpp: u8,
) -> Option<()> {
    // SAFETY: mmio_base 来自 read_or_program_disp_mode, 已限定为已知
    // Bochs/QEMU VGA 的 BAR0 基址且尺寸覆盖 VBE_DISPI_MMIO_SIZE; 下面只读写
    // XRES/YRES/BPP/ENABLE, 最高偏移 0x508 + 2 字节, 不越过 BAR0.
    unsafe {
        let base = crate::privileged::mm::phys_to_virt(mmio_base) + VBE_DISPI_MMIO_BASE;
        let read_reg = |reg: u16| -> u16 {
            core::ptr::read_volatile((base + u64::from(reg) * 2) as *const u16)
        };
        let write_reg = |reg: u16, value: u16| {
            core::ptr::write_volatile((base + u64::from(reg) * 2) as *mut u16, value);
        };
        if read_reg(VBE_DISPI_INDEX_ID) < VBE_DISPI_ID5 {
            return None;
        }
        write_reg(
            VBE_DISPI_INDEX_XRES,
            crate::privileged::glue::low_u16_from_u32(width),
        );
        write_reg(
            VBE_DISPI_INDEX_YRES,
            crate::privileged::glue::low_u16_from_u32(height),
        );
        write_reg(VBE_DISPI_INDEX_BPP, u16::from(bpp));
        write_reg(
            VBE_DISPI_INDEX_ENABLE,
            VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED,
        );
        Some(())
    }
}

/// 通过 port I/O 编程 Bochs DISPI 为指定图形模式
#[cfg(target_arch = "x86_64")]
fn program_bochs_disp_mode(width: u32, height: u32, bpp: u8) -> Option<()> {
    // SAFETY: 端口区间与 `read_bochs_disp_mode` 同源; 独占性与配对依据见文件末
    // 「unsafe 依据单源」段.
    let port = unsafe { IoPort::new(VBE_DISPI_PORT_INDEX, 3, "vbe-dispi") }.ok()?;
    port.write_u16(0, VBE_DISPI_INDEX_ID);
    if port.read_u16(VBE_DISPI_DATA_OFFSET) < VBE_DISPI_ID5 {
        return None;
    }
    port.write_u16(0, VBE_DISPI_INDEX_XRES);
    port.write_u16(
        VBE_DISPI_DATA_OFFSET,
        crate::privileged::glue::low_u16_from_u32(width),
    );
    port.write_u16(0, VBE_DISPI_INDEX_YRES);
    port.write_u16(
        VBE_DISPI_DATA_OFFSET,
        crate::privileged::glue::low_u16_from_u32(height),
    );
    port.write_u16(0, VBE_DISPI_INDEX_BPP);
    port.write_u16(VBE_DISPI_DATA_OFFSET, u16::from(bpp));
    port.write_u16(0, VBE_DISPI_INDEX_ENABLE);
    port.write_u16(
        VBE_DISPI_DATA_OFFSET,
        VBE_DISPI_ENABLED | VBE_DISPI_LFB_ENABLED,
    );
    Some(())
}

/// 通过 PCI 探测 VGA 设备 BAR0 获取帧缓冲信息
///
/// 只接受已知 Bochs/QEMU 兼容 VGA; DISPI 未命中时返回 `None` (不再假定
/// 1024x768x32), 并校验 BAR0 为内存 BAR 且容量覆盖实际扫描区, 避免把真实
/// GPU 的 MMIO/VRAM 当线性帧缓冲写入.
#[cfg(target_arch = "x86_64")]
fn probe_vga_fb_via_pci() -> Option<BootFb> {
    let devices = crate::privileged::pci::find_by_class(crate::privileged::pci::CLASS_DISPLAY);
    devices.iter().find_map(probe_bochs_vga_device)
}

/// 探测单个显示设备: 只接受已知 Bochs/QEMU VGA, 其余记录原因后跳过.
#[cfg(target_arch = "x86_64")]
fn probe_bochs_vga_device(dev: &crate::privileged::pci::PciDevice) -> Option<BootFb> {
    if dev.subclass_code != 0x00 {
        crate::klog_info!(
            Driver,
            "[DISPLAY] skipping non-VGA display dev {:04X}:{:04X} subclass {:02X}",
            dev.vendor_id,
            dev.device_id,
            dev.subclass_code
        );
        return None;
    }
    if !is_bochs_compatible(dev.vendor_id, dev.device_id) {
        crate::klog_info!(
            Driver,
            "[DISPLAY] skipping non-Bochs display dev {:04X}:{:04X}",
            dev.vendor_id,
            dev.device_id
        );
        return None;
    }
    if dev.bar_count == 0 {
        return None;
    }
    let bar0 = &dev.bars[0];
    if bar0.base_addr == 0
        || !matches!(
            bar0.bar_type,
            crate::privileged::pci::BarType::Memory32 | crate::privileged::pci::BarType::Memory64
        )
    {
        return None;
    }

    // 优先 MMIO 路径; BAR 太小时不读, 避免越过映射区. 标准 QEMU VGA 的
    // DISPI 寄存器只在 port I/O 暴露, MMIO 窗口不一定实现, 故两条路径互为回退.
    let mmio_ok = bar0.size >= VBE_DISPI_MMIO_SIZE;
    let (width, height, bpp, programmed) = read_or_program_disp_mode(dev, bar0.base_addr, mmio_ok)?;
    if programmed {
        crate::klog_info!(
            Driver,
            "VGA via PCI DISPI programmed to {}x{}x{}",
            width,
            height,
            bpp
        );
    }
    let (pitch, format) = validate_vga_mode(bar0, width, height, bpp)?;

    crate::klog_info!(
        Driver,
        "VGA via PCI {:02X}:{:02X}.{} BAR0=0x{:X} size=0x{:X} {}x{}x{}",
        dev.bus,
        dev.device,
        dev.function,
        bar0.base_addr,
        bar0.size,
        width,
        height,
        bpp
    );

    Some(BootFb {
        addr: bar0.base_addr,
        width,
        height,
        bpp,
        pitch,
        format,
    })
}

/// 读取当前 DISPI 模式; 引导器未设模式时按 Bochs 约定编程一个安全模式.
///
/// 返回 `(width, height, bpp, programmed)`; 未编程或回读失败返回 `None`.
/// 这不是 GPU 驱动: 只对已知 Bochs/QEMU 兼容设备生效.
#[cfg(target_arch = "x86_64")]
fn read_or_program_disp_mode(
    dev: &crate::privileged::pci::PciDevice,
    bar0_base: u64,
    mmio_ok: bool,
) -> Option<(u32, u32, u8, bool)> {
    let mode = if mmio_ok {
        // SAFETY: bar0_base 是已知 Bochs/QEMU VGA 的内存 BAR0 物理地址,
        // 且 BAR0 尺寸已覆盖 DISPI 寄存器区 (最高偏移 0x508 + 2 字节).
        unsafe { read_bochs_disp_mode_mmio(bar0_base) }
    } else {
        None
    };
    if let Some(mode) = mode.or_else(read_bochs_disp_mode) {
        return Some((mode.0, mode.1, mode.2, false));
    }

    let programmed = if mmio_ok {
        // SAFETY: bar0_base 是已知 Bochs/QEMU VGA 的 BAR0 物理基址, 且
        // mmio_ok 已保证 BAR0 尺寸覆盖 DISPI 寄存器区; 写入不越过 0x50A.
        unsafe {
            program_bochs_disp_mode_mmio(
                bar0_base,
                BOCHS_FALLBACK_WIDTH,
                BOCHS_FALLBACK_HEIGHT,
                BOCHS_FALLBACK_BPP,
            )
        }
    } else {
        None
    };
    let programmed = programmed.or_else(|| {
        program_bochs_disp_mode(
            BOCHS_FALLBACK_WIDTH,
            BOCHS_FALLBACK_HEIGHT,
            BOCHS_FALLBACK_BPP,
        )
    });
    if programmed.is_none() {
        crate::klog_drv_warn!(
            "[DISPLAY] Bochs DISPI not programmable on {:04X}:{:04X}; skipping",
            dev.vendor_id,
            dev.device_id
        );
        return None;
    }

    let readback = if mmio_ok {
        // SAFETY: bar0_base 是已知 Bochs/QEMU VGA 的 BAR0 物理基址, 且
        // mmio_ok 已保证 BAR0 尺寸覆盖 DISPI 寄存器区; 只读取 0x50A 以内.
        unsafe { read_bochs_disp_mode_mmio(bar0_base) }
    } else {
        None
    };
    if let Some((width, height, bpp)) = readback.or_else(read_bochs_disp_mode) {
        Some((width, height, bpp, true))
    } else {
        crate::klog_drv_warn!(
            "[DISPLAY] Bochs DISPI mode readback failed on {:04X}:{:04X}; skipping",
            dev.vendor_id,
            dev.device_id
        );
        None
    }
}

/// 校验 DISPI 模式的 BAR 容量与像素布局, 返回 `(pitch, format)`.
#[cfg(target_arch = "x86_64")]
fn validate_vga_mode(
    bar0: &crate::privileged::pci::PciBar,
    width: u32,
    height: u32,
    bpp: u8,
) -> Option<(u32, PixelFormat)> {
    if !bpp.is_multiple_of(8) {
        return None;
    }
    let pitch = width.checked_mul(u32::from(bpp) / 8)?;
    let fb_size = u64::from(pitch).checked_mul(u64::from(height))?;
    if bar0.size < fb_size || bar0.base_addr.checked_add(fb_size).is_none() {
        crate::klog_drv_warn!(
            "[DISPLAY] BAR0 too small for {}x{}x{}: size=0x{:X} need=0x{:X}",
            width,
            height,
            bpp,
            bar0.size,
            fb_size
        );
        return None;
    }
    infer_pixel_format(bpp, 16, 8, 0, 8, 8, 8).map(|format| (pitch, format))
}

// ============================================================================
// 初始化函数
// ============================================================================

/// 来源 1: Multiboot2 tag 8 (x86_64 GRUB boot).
fn probe_mb2_framebuffer() -> Option<BootFb> {
    let info = crate::privileged::boot::multiboot2_fb::get_framebuffer_info()?;
    if !info.is_valid() {
        return None;
    }
    if let Some(fb) = BootFb::from_mb2(info) {
        crate::klog_boot_info!(
            "[DISPLAY] got framebuffer from Multiboot2: {}x{}x{} @ 0x{:X}",
            fb.width,
            fb.height,
            fb.bpp,
            fb.addr
        );
        Some(fb)
    } else {
        crate::klog_drv_warn!(
            "[DISPLAY] Multiboot2 framebuffer layout unsupported ({}x{}x{}, RGB {}/{}/{}); skipping",
            info.width,
            info.height,
            info.bpp,
            info.red_field_position,
            info.green_field_position,
            info.blue_field_position
        );
        None
    }
}

/// 来源 2: DTB `/chosen/simple-framebuffer` (aarch64 U-Boot boot).
fn probe_dtb_framebuffer() -> Option<BootFb> {
    let info = crate::privileged::dtb::framebuffer()?;
    if let Some(fb) = BootFb::from_dtb(&info) {
        crate::klog_boot_info!(
            "[DISPLAY] got framebuffer from DTB simple-framebuffer: {}x{}x{} @ 0x{:X} stride={}",
            fb.width,
            fb.height,
            fb.bpp,
            fb.addr,
            fb.pitch
        );
        Some(fb)
    } else {
        crate::klog_drv_warn!(
            "[DISPLAY] DTB simple-framebuffer unsupported format {:?}; skipping",
            info.format
        );
        None
    }
}

/// 来源 3: PCI Bochs/QEMU DISPI (x86_64 `-kernel` boot).
#[cfg(target_arch = "x86_64")]
fn probe_pci_framebuffer() -> Option<BootFb> {
    let fb = probe_vga_fb_via_pci()?;
    crate::klog_boot_info!(
        "[DISPLAY] got framebuffer from PCI DISPI: {}x{}x{} @ 0x{:X}",
        fb.width,
        fb.height,
        fb.bpp,
        fb.addr
    );
    Some(fb)
}

/// 按优先级选择引导器交接的帧缓冲.
fn probe_boot_framebuffer() -> Option<BootFb> {
    #[cfg(target_arch = "x86_64")]
    let fb = probe_mb2_framebuffer()
        .or_else(probe_dtb_framebuffer)
        .or_else(probe_pci_framebuffer);
    #[cfg(not(target_arch = "x86_64"))]
    let fb = probe_mb2_framebuffer().or_else(probe_dtb_framebuffer);
    fb
}

/// 跑帧缓冲整屏自检（仅 `kernel_selftest` 构建编入）
#[cfg(feature = "kernel_selftest")]
fn run_framebuffer_self_test(framebuffer: &mut Framebuffer, font: &font::Font) -> usize {
    self_test::framebuffer_self_test(framebuffer, font)
}

/// 默认构建不做整屏自检: 恒定返回 0, 调用点与后续流程保持一致
#[cfg(not(feature = "kernel_selftest"))]
fn run_framebuffer_self_test(_framebuffer: &mut Framebuffer, _font: &font::Font) -> usize {
    0
}

/// 输出自检结论（须在帧缓冲锁外调用, 避免 klog 重入自旋锁）
#[cfg(feature = "kernel_selftest")]
fn report_framebuffer_self_test(failures: usize) {
    if failures == 0 {
        crate::klog_info!(Driver, "[DISPLAY] self-test: ALL PASSED");
    } else {
        crate::klog_drv_warn!("[DISPLAY] self-test: {} FAILURES", failures);
    }
}

/// 默认构建无自检结论可报
#[cfg(not(feature = "kernel_selftest"))]
fn report_framebuffer_self_test(_failures: usize) {}

/// 初始化显示子系统
///
/// 按以下优先级消费引导器已经设置好的线性帧缓冲:
/// 1. Multiboot2 tag 8 (x86_64 GRUB/UEFI GOP 或 VBE 交接)
/// 2. 设备树 `/chosen/simple-framebuffer` (aarch64 U-Boot/UEFI GOP 交接)
/// 3. PCI Bochs/QEMU DISPI 探测 (x86_64 `-kernel` 启动回退)
///
/// 内核不初始化显示控制器, 只校验描述、映射显存并创建 `Framebuffer`/`GfxConsole`.
///
/// # Errors
/// 未找到可用帧缓冲或创建 `Framebuffer` 失败时返回 `Err`.
pub fn display_init() -> infra::Result<()> {
    crate::klog_boot_info!("[DISPLAY] display_init: probing framebuffer");

    let Some(fb) = probe_boot_framebuffer() else {
        crate::klog_drv_warn!("[DISPLAY] no usable framebuffer from MB2/DTB/PCI; display disabled");
        return Ok(());
    };
    let Some(fb_size) = fb.size() else {
        crate::klog_drv_warn!("[DISPLAY] framebuffer size overflow; display disabled");
        return Ok(());
    };
    if fb.addr.checked_add(fb_size).is_none() {
        crate::klog_drv_warn!("[DISPLAY] framebuffer address overflow; display disabled");
        return Ok(());
    }

    FB_PHYS_ADDR.store(fb.addr, core::sync::atomic::Ordering::Release);
    FB_PHYS_SIZE.store(fb_size, core::sync::atomic::Ordering::Release);

    // Bochs KMS 需要访问完整 BAR0 VRAM；在引导帧缓冲地址匹配 Bochs VGA 时
    // 登记 KMS 信息并把映射/`IoMem` 边界扩到 BAR0 大小（旧 FB_PHYS_SIZE 语义
    // 仍保持启动帧大小不变，避免 legacy fb mmap 权限扩大）.
    let map_size = crate::privileged::driver::display::bochs::init_probe(
        fb.addr, fb.width, fb.height, fb.bpp, fb.pitch,
    )
    .unwrap_or(fb_size);
    if fb.addr.checked_add(map_size).is_none() {
        crate::klog_drv_warn!("[DISPLAY] framebuffer KMS map size overflow; display disabled");
        return Ok(());
    }

    let _virt_addr = crate::privileged::mm::map_framebuffer(fb.addr, map_size);

    // SAFETY: 帧缓冲物理地址来自 bootloader, 已由 map_framebuffer 建高半区直射区别名
    let fb_iomem = unsafe {
        IoMem::new(
            PhysAddr(fb.addr),
            crate::privileged::glue::usize_from_u64(map_size),
            "fb",
        )
        .map_err(|_| DriverError::HardwareError)?
    };

    let font = font::default_font();
    let self_test_failures = GLOBAL_FRAMEBUFFER.with_mut(|opt| {
        let mut framebuffer = Framebuffer::new(fb_iomem, fb.width, fb.height, fb.pitch, fb.format);
        // 忽略理由：Framebuffer::init 当前恒返回 Ok，硬件可写性由紧随的自检覆盖。
        let _ = framebuffer.init();
        let failures = run_framebuffer_self_test(&mut framebuffer, font);
        *opt = Some(framebuffer);
        failures
    });

    crate::klog_info!(
        Driver,
        "[DISPLAY] OK: {}x{}x{} @ 0x{:X}",
        fb.width,
        fb.height,
        fb.bpp,
        fb.addr
    );
    report_framebuffer_self_test(self_test_failures);

    // 自检完成后再改 MTRR: 自检保持原有 UC 语义, 随后的控制台回放才吃 WC 带宽.
    #[cfg(target_arch = "x86_64")]
    setup_framebuffer_wc(fb.addr, fb_size);

    // 控制台必须在帧缓冲锁外初始化: klog 的图形输出会获取该锁, 若仍在
    // `GLOBAL_FRAMEBUFFER.with_mut` 内初始化并打日志, 会形成同核自旋死锁.
    let console =
        crate::privileged::console::gfx_console::GfxConsole::new(fb.width, fb.height, font);
    // 控制台接管成功才回放历史: 接管失败时 `mirror_line` 会退回文本控制台,
    // 那里已经实时显示过这些行, 回放会造成整段重复.
    if crate::privileged::console::gfx_console_init(console) {
        crate::privileged::klog::replay_to_console();
    }
    crate::klog_info!(Driver, "[DISPLAY] GfxConsole initialized");

    crate::privileged::egdf::egdf_register_driver(
        "vga-display",
        crate::privileged::egdf::EGDFProto::Other,
        Some(fb.addr),
        None,
        alloc::boxed::Box::new(DisplayDriver),
    );

    Ok(())
}

// ============================================================================
// DECISION-K 单向注册契约: 显示控制器工厂槽 (MIG-008)
// ============================================================================

/// functions 层显示控制器工厂回调槽 (DECISION-K 模式)
///
/// MIG-008 接线补齐: privileged 持有本槽 + [`display_probe_controllers`] 机制,
/// functions 注册无捕获工厂函数指针 (在 functions 侧构造 HDMI/DP/DisplayManager
/// 并经 EGDF 注册)。未注册时 [`display_probe_controllers`] fail-quiet 跳过。
static DISPLAY_CONTROLLER_FACTORY: crate::privileged::sync::OnceLock<fn()> =
    crate::privileged::sync::OnceLock::new();

/// 注册 functions 层显示控制器工厂回调 (functions 可调用的 0 unsafe 入口)
///
/// # Errors
///
/// 回调槽已被占用 (重复注册) 时返回 `Err(已注册回调)`.
pub fn register_display_controller_factory(factory: fn()) -> core::result::Result<(), fn()> {
    DISPLAY_CONTROLLER_FACTORY.set(factory)
}

/// 单向拉取 functions 注册的显示控制器工厂 (crate root lib.rs 编排调用)
///
/// MIG-008: 帧缓冲初始化 ([`display_init`]) 完成后由 crate root 调用本函数,
/// 触发 functions 侧 HDMI/DP/DisplayManager 注册 (functions→privileged 注册槽,
/// privileged→functions 单向拉取, 见 DECISION-K)。
pub fn display_probe_controllers() {
    if let Some(factory) = DISPLAY_CONTROLLER_FACTORY.get() {
        factory();
    }
}

// ============================================================================
// 端口 I/O 依据 (x86_64 专用)
// ============================================================================

// === unsafe 依据单源 (display 端口 I/O) ===
//
// 类别「DISPI 端口句柄」— `read_bochs_disp_mode()` 以 `privileged::ioport::IoPort`
// 安全代理访问 Bochs VBE DISPI 索引口 (VBE_DISPI_PORT_INDEX = 0x01CE) 与数据口
// (VBE_DISPI_PORT_DATA = 0x01CF). 依据:
// - 区间: 16 位 in/out 各跨 2 个字节端口, 故句柄长度取 3 (0x01CE..0x01D0) 才能同时
//   容纳偏移 0 (索引口) 与偏移 1 (数据口) 的 16 位访问; 偏移均为编译期常量,
//   `IoPort::check_offset` 的越界 panic 分支不可达;
// - 独占性: 索引→数据是两次独立 I/O, 非原子. 唯一消费者 read_bochs_disp_mode()
//   只被 probe_vga_fb_via_pci() 在 MMIO 路径失败后的回退分支调用 (该函数又只在
//   display_init() 的 Multiboot2 帧缓冲不可用分支被调, 遍历 CLASS_DISPLAY 中
//   subclass=0x00 的 VGA 设备并在首个成功探测处返回), 全仓无第二个 0x01CE/0x01CF
//   使用者, 故句柄不与其它 IoPort 重叠、配对期间不会被另一路径插入改索引. 注意 SMP 已在
//   boot_interrupt_timer_init 阶段完成 secondary_cpu_bringup(), 互斥依据是
//   「唯一消费者 + 仅 BSP 启动期探测」而非「单核」.
// (R11) 本地 port_outw/port_inw 原语已删除, 端口访问统一经 IoPort 代理.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infer_32bpp_channel_layouts() {
        assert_eq!(
            infer_pixel_format(32, 16, 8, 0, 8, 8, 8),
            Some(PixelFormat::Argb8888)
        );
        assert_eq!(
            infer_pixel_format(32, 8, 16, 24, 8, 8, 8),
            Some(PixelFormat::Bgra8888)
        );
        assert_eq!(
            infer_pixel_format(32, 0, 8, 16, 8, 8, 8),
            Some(PixelFormat::Rgbx8888)
        );
        assert_eq!(
            infer_pixel_format(32, 24, 16, 8, 8, 8, 8),
            Some(PixelFormat::Xbgr8888)
        );
    }

    #[test]
    fn infer_24bpp_and_16bpp_layouts() {
        assert_eq!(
            infer_pixel_format(24, 0, 8, 16, 8, 8, 8),
            Some(PixelFormat::Rgb888)
        );
        assert_eq!(
            infer_pixel_format(24, 16, 8, 0, 8, 8, 8),
            Some(PixelFormat::Bgr888)
        );
        assert_eq!(
            infer_pixel_format(16, 11, 5, 0, 5, 6, 5),
            Some(PixelFormat::Rgb565)
        );
    }

    #[test]
    fn infer_rejects_unaligned_or_unknown_layouts() {
        // 32bpp 但通道位置不是字节对齐的常见排列
        assert_eq!(infer_pixel_format(32, 8, 16, 24, 10, 10, 10), None);
        // 24bpp 红蓝互换之外的非常见排列
        assert_eq!(infer_pixel_format(24, 8, 16, 0, 8, 8, 8), None);
        // 16bpp 非 5-6-5
        assert_eq!(infer_pixel_format(16, 10, 5, 0, 5, 5, 5), None);
        // 未支持的位深
        assert_eq!(infer_pixel_format(8, 0, 0, 0, 8, 8, 8), None);
    }
}
