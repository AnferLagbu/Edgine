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

pub mod font;
pub mod framebuffer;
/// 帧缓冲绘图策略契约与注册表 (functions 实现, privileged 调用)
pub mod framebuffer_ops;
/// 帧缓冲自检: 初始化后校验绘制、滚动与像素读写的基本功能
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
// 像素格式推断
// ============================================================================

/// 根据 Multiboot2 `FramebufferInfo` 中的 bpp 和 RGB 字段位置推断像素格式
fn infer_pixel_format(bpp: u8, red_pos: u8, green_pos: u8, blue_pos: u8) -> PixelFormat {
    match bpp {
        32 => {
            if red_pos == 16 && green_pos == 8 && blue_pos == 0 {
                PixelFormat::Argb8888
            } else {
                PixelFormat::Bgra8888
            }
        }
        24 => {
            if blue_pos == 0 {
                PixelFormat::Bgr888
            } else {
                PixelFormat::Rgb888
            }
        }
        16 => PixelFormat::Rgb565,
        _ => PixelFormat::Bgra8888,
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

#[cfg(target_arch = "x86_64")]
#[derive(Debug, Clone, Copy)]
struct VgaFbInfo {
    addr: u64,
    pitch: u32,
    width: u32,
    height: u32,
    bpp: u8,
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

/// 通过 PCI 探测 VGA 设备 BAR0 获取帧缓冲信息
#[cfg(target_arch = "x86_64")]
fn probe_vga_fb_via_pci() -> Option<VgaFbInfo> {
    let devices = crate::privileged::pci::find_by_class(crate::privileged::pci::CLASS_DISPLAY);
    for dev in &devices {
        if dev.subclass_code != 0x00 {
            crate::klog_info!(
                Driver,
                "[DISPLAY] skipping non-VGA display dev {:04X}:{:04X} subclass {:02X}",
                dev.vendor_id,
                dev.device_id,
                dev.subclass_code
            );
            continue;
        }
        if dev.bar_count == 0 {
            continue;
        }
        let bar0 = &dev.bars[0];
        if bar0.base_addr == 0 {
            continue;
        }

        // 优先 MMIO 路径 (避免 port I/O 开销)
        let mode = if bar0.base_addr != 0 {
            // SAFETY: bar0.base_addr 是 PCI BAR0 物理地址, 已通过 PCI 枚举验证.
            // MMIO 偏移 VBE_DISPI_MMIO_BASE 在 BAR0 范围内.
            unsafe { read_bochs_disp_mode_mmio(bar0.base_addr) }
        } else {
            None
        };
        // 回退到 port I/O 路径
        let (width, height, bpp) = mode
            .or_else(read_bochs_disp_mode)
            .unwrap_or((1024, 768, 32));

        let pitch = width * (u32::from(bpp) / 8);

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

        return Some(VgaFbInfo {
            addr: bar0.base_addr,
            pitch,
            width,
            height,
            bpp,
        });
    }
    None
}

// ============================================================================
// 初始化函数
// ============================================================================

/// 初始化显示子系统
///
/// Phase G1: 连接真实 LFB，在 QEMU GTK 窗口显示蓝色像素。
///
/// 流程:
/// 1. 首先尝试从 Multiboot2 获取帧缓冲信息（GRUB 启动时可用）
/// 2. 若不可用，回退到 PCI + Bochs DISPI 探测（QEMU -kernel 启动）
/// 3. 将物理地址映射到内核虚拟地址空间
/// 4. 推断像素格式
/// 5. 创建 Framebuffer 实例并自检
/// # Errors
/// 未找到可用帧缓冲或创建 Framebuffer 失败时返回 Err。
pub fn display_init() -> infra::Result<()> {
    crate::klog_boot_info!("[DISPLAY] display_init: probing framebuffer");

    // ── 方案 A: Multiboot2 tag 8 (GRUB boot) ──
    let fb_info = match crate::privileged::boot::multiboot2_fb::get_framebuffer_info() {
        Some(info) if info.is_valid() => {
            crate::klog_boot_info!(
                "[DISPLAY] got framebuffer from Multiboot2: {}x{}x{} @ 0x{:X}",
                info.width,
                info.height,
                info.bpp,
                info.addr
            );
            Some((info.addr, info.width, info.height, info.bpp, info.pitch))
        }
        _ => {
            crate::klog_drv_warn!(
                "[DISPLAY] no Multiboot2 framebuffer tag, falling back to PCI probe"
            );
            None
        }
    };

    // ── 方案 B: PCI VGA BAR0 probing (QEMU -kernel boot, x86 only) ──
    // Multiboot2 tag 缺失时 x86_64 回落到 PCI 探测; aarch64 无该来源.
    #[cfg(target_arch = "x86_64")]
    let fb_info = match fb_info {
        Some(info) => Some(info),
        None => probe_vga_fb_via_pci()
            .map(|info| (info.addr, info.width, info.height, info.bpp, info.pitch)),
    };

    #[cfg(target_arch = "x86_64")]
    let Some((fb_addr, width, height, bpp, pitch)) = fb_info else {
        crate::klog_drv_warn!("[DISPLAY] no VGA device found via PCI");
        return Ok(());
    };
    #[cfg(not(target_arch = "x86_64"))]
    let Some((fb_addr, width, height, bpp, pitch)) = fb_info else {
        crate::klog_drv_warn!("[DISPLAY] no framebuffer info on non-x86 platform");
        return Ok(());
    };

    let fb_size = u64::from(pitch) * u64::from(height);

    FB_PHYS_ADDR.store(fb_addr, core::sync::atomic::Ordering::Release);
    FB_PHYS_SIZE.store(fb_size, core::sync::atomic::Ordering::Release);

    let _virt_addr = crate::privileged::mm::map_framebuffer(fb_addr, fb_size);

    let format = infer_pixel_format(bpp, 16, 8, 0);

    // SAFETY: 帧缓冲物理地址来自 bootloader, 已由 map_framebuffer 建高半区直射区别名
    let fb_iomem = unsafe {
        IoMem::new(
            PhysAddr(fb_addr),
            crate::privileged::glue::usize_from_u64(fb_size),
            "fb",
        )
        .map_err(|_| DriverError::HardwareError)?
    };

    let font = font::default_font();
    let self_test_failures = GLOBAL_FRAMEBUFFER.with_mut(|opt| {
        let mut fb = Framebuffer::new(fb_iomem, width, height, pitch, format);
        let _ = fb.init();
        let failures = self_test::framebuffer_self_test(&mut fb, font);
        *opt = Some(fb);
        failures
    });

    crate::klog_info!(
        Driver,
        "[DISPLAY] OK: {}x{}x{} @ 0x{:X}",
        width,
        height,
        bpp,
        fb_addr
    );
    if self_test_failures == 0 {
        crate::klog_info!(Driver, "[DISPLAY] self-test: ALL PASSED");
    } else {
        crate::klog_drv_warn!("[DISPLAY] self-test: {} FAILURES", self_test_failures);
    }

    // 控制台必须在帧缓冲锁外初始化: klog 的图形输出会获取该锁, 若仍在
    // `GLOBAL_FRAMEBUFFER.with_mut` 内初始化并打日志, 会形成同核自旋死锁.
    let console = alloc::boxed::Box::new(crate::privileged::console::gfx_console::GfxConsole::new(
        width, height, font,
    ));
    crate::privileged::console::gfx_console_init(alloc::boxed::Box::leak(console));
    crate::klog_info!(Driver, "[DISPLAY] GfxConsole initialized");

    crate::privileged::egdf::egdf_register_driver(
        "vga-display",
        crate::privileged::egdf::EGDFProto::Other,
        Some(fb_addr),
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
