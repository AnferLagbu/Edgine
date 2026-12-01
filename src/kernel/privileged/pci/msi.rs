//! MSI/MSI-X — PCI 消息信号中断
//!
//! 实现 MSI 和 MSI-X 中断机制, 替代传统 `INTx` 引脚中断.
//!
//! ## MSI vs MSI-X
//!
//! | 特性 | MSI | MSI-X |
//! |------|-----|-------|
//! | 最大向量数 | 1/2/4/8/16/32 | 2048 |
//! | 地址/数据 | 配置空间内 | MMIO Table |
//! | 向量掩码 | 全局 | 每向量 |
//! | Capability ID | 0x05 | 0x11 |
//!
//! ## MSI Capability 结构 (PCI 配置空间)
//!
//! ```text
//! Offset  Field
//! 0x00    Capability ID (0x05) + Next Ptr
//! 0x02    Message Control (16-bit)
//! 0x04    Message Address (32-bit, 低32位)
//! 0x08    Message Upper Address (32-bit, 高32位, 64-bit capable)
//! 0x0C    Message Data (16-bit)
//! 0x0E    Mask Bits (32-bit, 可选, per-vector masking)
//! 0x12    Pending Bits (32-bit, 可选)
//! ```
//!
//! ## MSI-X Capability 结构
//!
//! ```text
//! Offset  Field
//! 0x00    Capability ID (0x11) + Next Ptr
//! 0x02    Message Control (16-bit)
//! 0x04    Table Offset + BAR Indicator (32-bit)
//! 0x08    PBA Offset + BAR Indicator (32-bit)
//! ```
//!
//! ## 与 `IrqLine` 统一
//!
//! MSI 向量注册到 IDT, 复用 IRQ 分发框架.
//! 驱动通过 `msi_alloc_vector()` 获取向量, 再注册 ISR.
//!
//! # Safety
//!
//! - PCI 配置空间访问使用 MMIO/Port I/O (unsafe)
//! - MSI-X Table/PBA 通过 MMIO 访问 (需要映射)

// MSI-X 实现占位, 待中断路由重构后启用。
// MSI/MSI-X 中断基础设施
// msi_alloc_vector/msi_free_vector 已被 functions/driver/acpi.rs 使用
// MsixTable/MsixEntry 等类型待 NVMe/VirtIO 驱动接入后使用

use core::sync::atomic::{AtomicU64, Ordering};

use crate::privileged::pci;

// ============================================================================
// Capability ID 常量
// ============================================================================

/// MSI Capability ID
const PCI_CAP_ID_MSI: u8 = 0x05;
/// MSI-X Capability ID
const PCI_CAP_ID_MSIX: u8 = 0x11;

// ============================================================================
// MSI Message Control 位
// ============================================================================

/// MSI Enable
const MSI_CTRL_ENABLE: u16 = 1 << 0;
/// 64-bit 地址能力
const MSI_CTRL_64BIT: u16 = 0x0080;

// ============================================================================
// MSI-X Message Control 位
// ============================================================================

/// MSI-X Enable
const MSIX_CTRL_ENABLE: u16 = 1 << 15;
/// MSI-X Function Mask (bit 14). 当为 1 时, 所有 vector 视为 masked.
const MSIX_CTRL_MASKALL: u16 = 1 << 14;
/// MSI-X Table Size (bits 0-10)
const MSIX_CTRL_TSIZE: u16 = 0x07FF;

// ============================================================================
// MSI 向量分配
// ============================================================================

/// MSI 向量分配起始 (避免与 IRQ 0-31 异常冲突)
pub(crate) const MSI_VECTOR_BASE: u8 = 0x40;
/// MSI 向量池大小 (vector 0x40-0x9F = 96 vectors, irq32-irq127)
///
/// 约束链: IDT MSI stub 只编程 vector 0x40-0x9F (= 本常量), `register_msi_irq`
/// 校验 irq ∈ [32,128) (idt.rs)。vector = 0x40 + bit, 若 bit ≥ 96 则 vector ≥ 0xA0
/// → irq ≥ 128 → `register_msi_irq` 拒绝, 分配出的 vector 不可用。
/// 故 COUNT 必须 ≤ 96 (与 IDT stub 精确一致)。
pub(crate) const MSI_VECTOR_COUNT: u8 = 96;

/// 位图字数: 96 位 = 2 × u64.
///
/// 原实现用单个 `AtomicU32` 存 96 个位 —— **实测复现** (2026-11-29, `/tmp/msi_probe.rs`):
/// 复刻原分配循环后, 前 32 次正常交出 0x40-0x5F, **第 33 次直接返回 None**
/// (位图已是 0xffffffff); 带 `overflow-checks` 则在同一位置 panic
/// "attempt to shift left with overflow"。
/// 即池子真实容量只有 32 个, 0x60-0x9F 这 64 个永远发不出去。
const MSI_WORDS: usize = 2;

/// 保留向量 (相对 BASE 的位号): 0x80 → bit 0x40, 0x82 → bit 0x42.
///
/// `0x80` 是已删的 `int 0x80` 旧门 (系统调用只走 `syscall` 指令);
/// `0x82` 是 FREG 恢复门 (`int 0x82`), 其门由 `IdtManager::init` 安装,
/// `init_msi_idt` 跳过该向量。
/// 两者**永不分配给设备**: 0x80 误用落空描述符, 0x82 只会进 FREG 路径,
/// 不会悄悄调用某个设备处理器。
const MSI_RESERVED_BITS: [usize; 2] = [0x40, 0x42];

/// 位图的初始字: 保留位置 1, 超出 COUNT 的位也置 1 (永不分配).
const fn initial_word(w: usize) -> u64 {
    let mut v = 0u64;
    // 96 位 = 字0 全 64 位 + 字1 低 32 位; 字1 高 32 位永久占用.
    if MSI_VECTOR_COUNT as usize > 64 && w == 1 {
        v |= u64::MAX << (MSI_VECTOR_COUNT as usize - 64);
    }
    let mut k = 0;
    while k < MSI_RESERVED_BITS.len() {
        let idx = MSI_RESERVED_BITS[k];
        if idx / 64 == w {
            v |= 1u64 << (idx % 64);
        }
        k += 1;
    }
    v
}

/// 全局 MSI 向量分配位图 (96 位, 低位字在前).
static MSI_VECTORS: [AtomicU64; MSI_WORDS] = [
    AtomicU64::new(initial_word(0)),
    AtomicU64::new(initial_word(1)),
];

/// 分配一个 MSI 向量
///
/// 返回分配的向量号, 或 None (向量耗尽).
/// 保留向量 `0x80/0x82` 被初始位图占住, 因此永远不会返回.
pub fn msi_alloc_vector() -> Option<u8> {
    let mut w = 0;
    while w < MSI_WORDS {
        loop {
            let cur = MSI_VECTORS[w].load(Ordering::Acquire);
            let free = !cur;
            if free == 0 {
                break;
            }
            let bit = free.trailing_zeros() as usize;
            let idx = w * 64 + bit;
            if idx >= usize::from(MSI_VECTOR_COUNT) {
                break;
            }
            let next = cur | (1u64 << bit);
            if MSI_VECTORS[w]
                .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                let vector = MSI_VECTOR_BASE + crate::privileged::glue::low_u8_from_usize(idx);
                crate::klog_debug!(Driver, "[MSI] Allocated vector {}", vector);
                return Some(vector);
            }
        }
        w += 1;
    }
    None
}

/// 释放一个 MSI 向量
///
/// 保留向量拒绝释放: 一旦释放, 设备就可能拿到 `0x80/0x82`, 重新引入
/// 「设备 MSI 与 int 0x80 语义撞车」的隐患.
pub fn msi_free_vector(vector: u8) {
    if vector < MSI_VECTOR_BASE {
        return;
    }
    let idx = usize::from(vector - MSI_VECTOR_BASE);
    if idx >= usize::from(MSI_VECTOR_COUNT) {
        return;
    }
    if MSI_RESERVED_BITS.contains(&idx) {
        crate::klog_warn!(Driver, "[MSI] Refuse to free reserved vector {}", vector);
        return;
    }
    let w = idx / 64;
    let bit = idx % 64;
    MSI_VECTORS[w].fetch_and(!(1u64 << bit), Ordering::AcqRel);
    crate::klog_debug!(Driver, "[MSI] Freed vector {}", vector);
}

// ============================================================================
// PCI Capability 链遍历
// ============================================================================

/// 查找 PCI 设备的指定 Capability
///
/// 遍历 Capability 链表, 返回 Capability 的配置空间偏移.
/// 返回 None 表示未找到.
#[must_use]
pub fn pci_find_capability(dev: &pci::PciDevice, cap_id: u8) -> Option<u8> {
    if dev.capabilities_ptr == 0 {
        return None;
    }

    let mut offset = dev.capabilities_ptr;
    let mut iterations = 0;

    while offset != 0 && iterations < 48 {
        let cap = pci::read_config_word(dev.bus, dev.device, dev.function, offset);
        let id = (cap & 0xFF) as u8;
        let next = ((cap >> 8) & 0xFF) as u8;

        if id == cap_id {
            return Some(offset);
        }

        offset = next;
        iterations += 1;
    }

    None
}

// ============================================================================
// MSI 配置
// ============================================================================

/// MSI 配置结果
#[derive(Debug, Clone, Copy)]
pub struct MsiConfig {
    /// 分配的中断向量
    pub vector: u8,
    /// Capability 偏移
    pub cap_offset: u8,
    /// 是否 64-bit 地址能力
    pub is_64bit: bool,
}

/// 为 PCI 设备启用 MSI
///
/// 1. 查找 MSI Capability
/// 2. 分配中断向量
/// 3. 配置 Message Address/Data
/// 4. 启用 MSI
///
/// 返回 MSI 配置, 或 None (无 MSI 能力/向量耗尽).
#[must_use]
pub fn msi_enable(dev: &pci::PciDevice) -> Option<MsiConfig> {
    let cap_offset = pci_find_capability(dev, PCI_CAP_ID_MSI)?;

    // 读取 Message Control
    let ctrl = pci::read_config_word(dev.bus, dev.device, dev.function, cap_offset + 0x02);
    let is_64bit = (ctrl & MSI_CTRL_64BIT) != 0;

    // 分配向量
    let vector = msi_alloc_vector()?;

    // 配置 Message Address
    // x86_64: LAPIC 地址 = 0xFEE00000, 目标 CPU = 0
    // 格式: [31:20] = 0xFEE, [19:12] = Destination ID, [11:0] = 0
    #[cfg(target_arch = "x86_64")]
    let msg_addr: u32 = 0xFEE0_0000; // CPU 0

    #[cfg(target_arch = "aarch64")]
    let msg_addr: u32 = 0; // ARM GIC ITS: 后续集成

    // 配置 Message Data
    // x86_64: [7:0] = Vector, [10:8] = Delivery Mode (000=fixed), [14:13] = 触发模式
    let msg_data = u32::from(vector);

    // 写入 Message Address (低32位)
    pci::write_config_dword(
        dev.bus,
        dev.device,
        dev.function,
        cap_offset + 0x04,
        msg_addr,
    );

    // 写入 Message Upper Address (64-bit capable)
    if is_64bit {
        pci::write_config_dword(dev.bus, dev.device, dev.function, cap_offset + 0x08, 0);
    }

    // 写入 Message Data
    let data_offset = if is_64bit { 0x0C } else { 0x08 };
    pci::write_config_word(
        dev.bus,
        dev.device,
        dev.function,
        cap_offset + data_offset,
        crate::privileged::glue::low_u16_from_u32(msg_data),
    );

    // 启用 MSI (设置 Enable 位)
    let new_ctrl = ctrl | MSI_CTRL_ENABLE;
    pci::write_config_word(
        dev.bus,
        dev.device,
        dev.function,
        cap_offset + 0x02,
        new_ctrl,
    );

    // 禁用 INTx (PCI 命令寄存器)
    let cmd = pci::read_config_word(dev.bus, dev.device, dev.function, 0x04);
    pci::write_config_word(dev.bus, dev.device, dev.function, 0x04, cmd | 0x0400);

    crate::klog_info!(
        Driver,
        "[MSI] Enabled for {:02x}:{:02x}.{:01x} vector={}",
        dev.bus,
        dev.device,
        dev.function,
        vector
    );

    Some(MsiConfig {
        vector,
        cap_offset,
        is_64bit,
    })
}

/// 禁用 MSI
pub fn msi_disable(dev: &pci::PciDevice, config: MsiConfig) {
    let ctrl = pci::read_config_word(dev.bus, dev.device, dev.function, config.cap_offset + 0x02);
    let new_ctrl = ctrl & !MSI_CTRL_ENABLE;
    pci::write_config_word(
        dev.bus,
        dev.device,
        dev.function,
        config.cap_offset + 0x02,
        new_ctrl,
    );

    msi_free_vector(config.vector);

    crate::klog_info!(
        Driver,
        "[MSI] Disabled for {:02x}:{:02x}.{:01x}",
        dev.bus,
        dev.device,
        dev.function
    );
}

// ============================================================================
// MSI-X 配置
// ============================================================================

/// MSI-X Table Entry (MMIO)
///
/// 每个条目 16 字节:
/// - Offset 0: Message Address (低32位)
/// - Offset 4: Message Upper Address (高32位)
/// - Offset 8: Message Data (32位)
/// - Offset 12: Vector Control (32 位, bit 0 = mask)
#[repr(C)]
struct MsixTableEntry {
    msg_addr_lo: u32,
    msg_addr_hi: u32,
    msg_data: u32,
    vector_ctrl: u32,
}

/// MSI-X 配置结果
#[derive(Debug, Clone, Copy)]
pub struct MsixConfig {
    /// 分配的起始向量
    pub base_vector: u8,
    /// MSI-X Table BAR 索引
    pub table_bar: u8,
    /// MSI-X Table 偏移
    pub table_offset: u32,
    /// MSI-X PBA BAR 索引
    pub pba_bar: u8,
    /// MSI-X PBA 偏移
    pub pba_offset: u32,
    /// 向量数
    pub num_vectors: u16,
    /// Capability 偏移
    pub cap_offset: u8,
}

/// 为 PCI 设备启用 MSI-X
///
/// 1. 查找 MSI-X Capability
/// 2. 解析 Table/PBA 位置
/// 3. 分配向量
/// 4. 配置 Table Entry
/// 5. 启用 MSI-X
#[must_use]
pub fn msix_enable(dev: &pci::PciDevice, num_vectors: u16) -> Option<MsixConfig> {
    let cap_offset = pci_find_capability(dev, PCI_CAP_ID_MSIX)?;

    // 读取 Message Control
    let ctrl = pci::read_config_word(dev.bus, dev.device, dev.function, cap_offset + 0x02);
    let table_size = (ctrl & MSIX_CTRL_TSIZE) + 1;
    let actual_vectors = num_vectors.min(table_size);

    // 解析 Table Offset/BAR
    let table_info = pci::read_config_dword(dev.bus, dev.device, dev.function, cap_offset + 0x04);
    let table_bar = (table_info & 0x07) as u8;
    let table_offset = table_info & !0x07;

    // 解析 PBA Offset/BAR
    let pba_info = pci::read_config_dword(dev.bus, dev.device, dev.function, cap_offset + 0x08);
    let pba_bar = (pba_info & 0x07) as u8;
    let pba_offset = pba_info & !0x07;

    // 分配向量
    let base_vector = msi_alloc_vector()?;

    // 配置 MSI-X Table Entry (第一个向量)
    // 需要映射 Table BAR 的 MMIO 区域
    if (table_bar as usize) < dev.bar_count {
        let bar = &dev.bars[table_bar as usize];
        if bar.bar_type == pci::BarType::Memory32 || bar.bar_type == pci::BarType::Memory64 {
            // K-1e: runtime 低半区恒等已退役, BAR MMIO 必须经高半区直射区别名.
            let table_virt =
                crate::privileged::mm::phys_to_virt(bar.base_addr + u64::from(table_offset))
                    as *mut MsixTableEntry;

            // SAFETY: table_virt 指向 MSI-X Table 的高半区 MMIO 别名
            unsafe {
                // 写入第一个 entry
                let entry = &mut *table_virt;
                #[cfg(target_arch = "x86_64")]
                {
                    // MSIX-03 修复: MSI-X addr 应含 destination 字段 (bits 19:12 = LAPIC ID).
                    // 此前硬编码 0xFEE00000 (dest=0) 在多 LAPIC 系统上不投递 (QEMU 默认
                    // LAPIC ID=0x01000000 拆 bits 19:12 = 0x10, dest=0 无法匹配任何 CPU).
                    let lapic_id = crate::privileged::arch::apic::get_id();
                    entry.msg_addr_lo = 0xFEE0_0000 | ((lapic_id & 0xFF) << 12);
                    entry.msg_addr_hi = 0;
                }
                #[cfg(target_arch = "aarch64")]
                {
                    entry.msg_addr_lo = 0;
                    entry.msg_addr_hi = 0;
                }
                entry.msg_data = u32::from(base_vector);
                entry.vector_ctrl = 0; // Unmask
            }
        }
    }

    // 启用 MSI-X: 清除 MASKALL (bit14) 同时设 ENABLE (bit15).
    // QEMU 默认 msix_mask_all 把 vector_ctrl maskbit 全置 1, function_masked=true.
    // 我们已写 Table entry vector_ctrl=0 (unmask), 若不清 MASKALL, QEMU 仍视为 function masked
    // → msix_notify 跳过投递. 必须 ENABLE=1 且 MASKALL=0.
    let new_ctrl = (ctrl | MSIX_CTRL_ENABLE) & !MSIX_CTRL_MASKALL;
    pci::write_config_word(
        dev.bus,
        dev.device,
        dev.function,
        cap_offset + 0x02,
        new_ctrl,
    );

    // 禁用 INTx
    let cmd = pci::read_config_word(dev.bus, dev.device, dev.function, 0x04);
    pci::write_config_word(dev.bus, dev.device, dev.function, 0x04, cmd | 0x0400);

    crate::klog_info!(
        Driver,
        "[MSI-X] Enabled for {:02x}:{:02x}.{:01x} vectors={}/{} base_vec={}",
        dev.bus,
        dev.device,
        dev.function,
        actual_vectors,
        table_size,
        base_vector
    );

    Some(MsixConfig {
        base_vector,
        table_bar,
        table_offset,
        pba_bar,
        pba_offset,
        num_vectors: actual_vectors,
        cap_offset,
    })
}

/// 禁用 MSI-X
pub fn msix_disable(dev: &pci::PciDevice, config: MsixConfig) {
    let ctrl = pci::read_config_word(dev.bus, dev.device, dev.function, config.cap_offset + 0x02);
    let new_ctrl = ctrl & !MSIX_CTRL_ENABLE;
    pci::write_config_word(
        dev.bus,
        dev.device,
        dev.function,
        config.cap_offset + 0x02,
        new_ctrl,
    );

    msi_free_vector(config.base_vector);

    crate::klog_info!(
        Driver,
        "[MSI-X] Disabled for {:02x}:{:02x}.{:01x}",
        dev.bus,
        dev.device,
        dev.function
    );
}

/// 屏蔽 MSI-X 向量
pub fn msix_mask_vector(dev: &pci::PciDevice, config: &MsixConfig, index: u16) {
    if index >= config.num_vectors {
        return;
    }
    if (config.table_bar as usize) < dev.bar_count {
        let bar = &dev.bars[config.table_bar as usize];
        if bar.bar_type == pci::BarType::Memory32 || bar.bar_type == pci::BarType::Memory64 {
            let table_virt =
                crate::privileged::mm::phys_to_virt(bar.base_addr + u64::from(config.table_offset))
                    as *mut MsixTableEntry;
            // SAFETY: 经高半区直射区别名访问 MSI-X Table MMIO
            unsafe {
                let entry = &mut *table_virt.add(index as usize);
                entry.vector_ctrl |= 1; // Mask
            }
        }
    }
}

/// 解除屏蔽 MSI-X 向量
pub fn msix_unmask_vector(dev: &pci::PciDevice, config: &MsixConfig, index: u16) {
    if index >= config.num_vectors {
        return;
    }
    if (config.table_bar as usize) < dev.bar_count {
        let bar = &dev.bars[config.table_bar as usize];
        if bar.bar_type == pci::BarType::Memory32 || bar.bar_type == pci::BarType::Memory64 {
            let table_virt =
                crate::privileged::mm::phys_to_virt(bar.base_addr + u64::from(config.table_offset))
                    as *mut MsixTableEntry;
            // SAFETY: 经高半区直射区别名访问 MSI-X Table MMIO
            unsafe {
                let entry = &mut *table_virt.add(index as usize);
                entry.vector_ctrl &= !1; // Unmask
            }
        }
    }
}

// ============================================================================
// 内核测试
// ============================================================================

#[cfg(feature = "kernel_test")]
fn reset_msi_bitmap_for_test() {
    let mut w = 0;
    while w < MSI_WORDS {
        MSI_VECTORS[w].store(initial_word(w), Ordering::SeqCst);
        w += 1;
    }
}

/// 全池耗尽测试: 证明 96 位位图真的覆盖全部 96 个槽位, 且保留向量不被发出.
///
/// 这条测试原本会失败 (旧实现 u32 位图 + COUNT=96: release 下第 33 次分配
/// 直接返回 None ⇒ count == 32; overflow-checks 下 `1u32 << 32` panic).
#[cfg(feature = "kernel_test")]
fn test_msi_vector_exhaustion() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};

    reset_msi_bitmap_for_test();

    let mut seen = [false; 256];
    let mut count = 0usize;
    let mut last = 0u8;
    while let Some(v) = msi_alloc_vector() {
        check!(!seen[v as usize], "vector 重复发出");
        seen[v as usize] = true;
        last = v;
        count += 1;
        if count > 200 {
            break; // 防御: 分配器若能无限发, 这条测试必须红
        }
    }
    // 96 个槽位 - 2 个保留 (0x80/0x82) = 94
    check!(count == 94, "可分配向量数应为 94");
    check!(!seen[0x80], "保留向量 0x80 不应被分配");
    check!(!seen[0x82], "保留向量 0x82 不应被分配");
    check!(last == 0x9F, "最后一个可用向量应为 0x9F");
    check!(msi_alloc_vector().is_none(), "耗尽后应返回 None");

    reset_msi_bitmap_for_test();
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_msi_vector_alloc_free() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};

    // 重置位图: 必须回到 initial_word (保留位/越界位为 1), 不能存 0 ——
    // 存 0 会让 0x80/0x82 变成可分配, 也会让越界位看起来空闲.
    reset_msi_bitmap_for_test();

    let v1 = msi_alloc_vector();
    check!(v1.is_some(), "alloc v1");
    check!(v1.unwrap() == MSI_VECTOR_BASE, "v1 == base");

    let v2 = msi_alloc_vector();
    check!(v2.is_some(), "alloc v2");
    check!(v2.unwrap() == MSI_VECTOR_BASE + 1, "v2 == base+1");

    msi_free_vector(v1.unwrap());
    let v3 = msi_alloc_vector();
    check!(v3.is_some(), "alloc v3 after free");
    check!(v3.unwrap() == MSI_VECTOR_BASE, "v3 reuses freed");

    msi_free_vector(v2.unwrap());
    msi_free_vector(v3.unwrap());

    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_msi_ctrl_bits() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test};

    assert_eq_test!(MSI_CTRL_ENABLE, 0x0001, "MSI enable bit");
    assert_eq_test!(MSI_CTRL_64BIT, 0x0080, "MSI 64-bit bit");
    assert_eq_test!(MSIX_CTRL_ENABLE, 0x8000, "MSI-X enable bit");
    assert_eq_test!(MSIX_CTRL_TSIZE, 0x07FF, "MSI-X table size mask");

    TestResult::Pass
}

/// 注册 MSI 子系统的内核测试用例 (仅 `kernel_test` 模式).
#[cfg(feature = "kernel_test")]
pub fn register_msi_tests() {
    use crate::privileged::tests::runner;
    let r = runner();
    r.register("msi", "vector_alloc_free", test_msi_vector_alloc_free);
    r.register("msi", "vector_exhaustion", test_msi_vector_exhaustion);
    r.register("msi", "ctrl_bits", test_msi_ctrl_bits);
}
