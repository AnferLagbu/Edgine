//! AHCI/SATA 驱动 (AHCI/SATA Driver)
//!
//! 提供AHCI (Advanced Host Controller Interface) SATA支持：
//! - **SATA接口**: 传统SATA SSD和HDD
//! - **DMA读写**: 通过PRDT进行DMA传输
//! - **多端口**: 支持多个SATA端口
//! - **LBA48**: 支持大容量磁盘
//!
//! ## 硬件规格
//!
//! ```text
//! AHCI Controller:
//! ├── HBA Memory (ABAR)
//! │   ├── Generic Host Control (GHC)
//! │   ├── Port Registers (0x100 + 0x80*n)
//! │   │   ├── PxCLB: 命令列表基地址
//! │   │   ├── PxFB: FIS基地址
//! │   │   ├── PxIS: 中断状态
//! │   │   ├── PxIE: 中断使能
//! │   │   ├── PxCMD: 命令和状态
//! │   │   ├── PxTFD: 任务文件数据
//! │   │   └── PxCI: 命令发布
//! │   └── ...
//! └── Command List & FIS Buffer (DMA)
//! ```
//!
//! # Safety
//! AHCI驱动涉及MMIO寄存器和DMA操作。

#![deny(missing_docs)]

// ============================================================================
// SATA 命令定义
// ============================================================================

/// ATA 命令码 — 驱动用到的 SATA/ATA 命令集 (含 LBA48 DMA 与 NCQ)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum AtaCommand {
    /// 读 DMA (LBA28) — 也用作 READ DMA EXT (LBA48)。
    ReadDma = 0x25,
    /// 写 DMA (LBA28) — 也用作 WRITE DMA EXT (LBA48)。
    WriteDma = 0x35,
    /// 读取设备识别信息。
    Identify = 0xEC,
    /// NCQ 队列读 (FPDMA QUEUED READ)。
    ReadFpdmaQueued = 0x60,
    /// NCQ 队列写 (FPDMA QUEUED WRITE)。
    WriteFpdmaQueued = 0x61,
}

// ============================================================================
// AHCI 数据结构
// ============================================================================

/// AHCI 命令头 (AHCI 1.3.1 §4.2.2, 32 字节)
///
/// 布局按规范固定: DW0 = CFL/W/PMP + PRDTL(高 16 位), DW1 = PRDBC,
/// DW2 = CTBA, DW3 = CTBAU, DW4-7 保留。PRDTL 不是独立 DW —— 布局错位
/// 会使硬件从 DW2 读到的 CTBA 为 0 (命令表指向物理地址 0), 设备静默
/// 丢弃命令 (首次带盘冒烟实证: 所有命令提交超时)。
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct AhciCommandHeader {
    /// DW0: CFL/A/W/P/R/B/C 标志位与高 16 位 PRDTL。
    pub dw0: u32,
    /// DW1: PRDT 已传输字节计数 (硬件维护, 软件清零)。
    pub prdbc: u32,
    /// DW2: 命令表基址低 32 位。
    pub ctba: u32,
    /// DW3: 命令表基址高 32 位。
    pub ctbau: u32,
    /// DW4-7: 规范保留字段。
    pub rsvd: [u32; 4],
}

impl Default for AhciCommandHeader {
    fn default() -> Self {
        Self::new()
    }
}

impl AhciCommandHeader {
    /// 构造全零的命令头。
    #[must_use]
    pub fn new() -> Self {
        Self {
            dw0: 0,
            prdbc: 0,
            ctba: 0,
            ctbau: 0,
            rsvd: [0; 4],
        }
    }
}

/// 物理区域描述符 (PRDT entry)
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct PhysicalRegionDescriptor {
    /// 数据基址低 32 位。
    pub dba: u32,
    /// 数据基址高 32 位。
    pub dbau: u32,
    /// 规范保留字段。
    pub rsvd: u32,
    /// 字节计数 (高 1 位 = 中断完成标记)。
    pub dbc: u32,
}

/// AHCI 命令表
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct AhciCommandTable {
    /// 命令 FIS (64 字节)。
    pub cfis: [u8; 64],
    /// ATAPI 命令 (16 字节)。
    pub acmd: [u8; 16],
    /// 规范保留字段。
    pub rsvd: [u8; 48],
    /// 物理区域描述符表。
    pub prdt: [PhysicalRegionDescriptor; 8],
}

// ============================================================================
// FIS 结构
// ============================================================================

/// 主机到设备FIS
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct H2dFis {
    /// FIS 类型 (H2D 固定为 0x27)。
    pub fis_type: u8,
    /// 标志位 (bit7 为写方向标记)。
    pub flags: u8,
    /// ATA 命令码。
    pub command: u8,
    /// 特性低字节。
    pub feature0: u8,
    /// LBA 第 0 字节。
    pub lba0: u8,
    /// LBA 第 1 字节。
    pub lba1: u8,
    /// LBA 第 2 字节。
    pub lba2: u8,
    /// 设备/头寄存器选择字节 (SATA H2D FIS 偏移 7).
    pub device: u8,
    /// LBA 第 3 字节 (SATA H2D FIS 偏移 8).
    pub lba3: u8,
    /// LBA 第 4 字节 (LBA48 高段)。
    pub lba4: u8,
    /// LBA 第 5 字节 (LBA48 高段)。
    pub lba5: u8,
    /// 特性高字节。
    pub feature1: u8,
    /// 扇区计数低字节。
    pub count0: u8,
    /// 扇区计数高字节。
    pub count1: u8,
    /// 命令完成中断控制字节。
    pub icc: u8,
    /// 控制寄存器字节。
    pub control: u8,
    /// 规范保留字段 (4 字节, 使整个 FIS 恰为 20 字节).
    pub rsvd: [u8; 4],
}

impl Default for H2dFis {
    fn default() -> Self {
        Self::new()
    }
}

impl H2dFis {
    /// 构造全零的主机到设备 FIS。
    #[must_use]
    pub fn new() -> Self {
        Self {
            fis_type: 0,
            flags: 0,
            command: 0,
            feature0: 0,
            feature1: 0,
            lba0: 0,
            lba1: 0,
            lba2: 0,
            lba3: 0,
            lba4: 0,
            lba5: 0,
            device: 0,
            count0: 0,
            count1: 0,
            icc: 0,
            control: 0,
            rsvd: [0; 4],
        }
    }

    /// 创建读DMA FIS (LBA48)
    #[must_use]
    pub fn read_dma(lba: u64, count: u16) -> Self {
        let mut fis = Self::new();
        fis.fis_type = 0x27; // H2D
        fis.flags = 0x80; // 写命令
        fis.command = 0x25; // READ DMA EXT
        fis.device = 0x40; // LBA 模式
        fis.lba0 = (lba & 0xFF) as u8;
        fis.lba1 = ((lba >> 8) & 0xFF) as u8;
        fis.lba2 = ((lba >> 16) & 0xFF) as u8;
        fis.lba3 = ((lba >> 24) & 0xFF) as u8;
        fis.lba4 = ((lba >> 32) & 0xFF) as u8;
        fis.lba5 = ((lba >> 40) & 0xFF) as u8;
        fis.count0 = (count & 0xFF) as u8;
        fis.count1 = ((count >> 8) & 0xFF) as u8;
        fis
    }

    /// 创建写DMA FIS (LBA48)
    #[must_use]
    pub fn write_dma(lba: u64, count: u16) -> Self {
        let mut fis = Self::new();
        fis.fis_type = 0x27;
        fis.flags = 0x80;
        fis.command = 0x35; // WRITE DMA EXT
        fis.device = 0x40;
        fis.lba0 = (lba & 0xFF) as u8;
        fis.lba1 = ((lba >> 8) & 0xFF) as u8;
        fis.lba2 = ((lba >> 16) & 0xFF) as u8;
        fis.lba3 = ((lba >> 24) & 0xFF) as u8;
        fis.lba4 = ((lba >> 32) & 0xFF) as u8;
        fis.lba5 = ((lba >> 40) & 0xFF) as u8;
        fis.count0 = (count & 0xFF) as u8;
        fis.count1 = ((count >> 8) & 0xFF) as u8;
        fis
    }

    /// 创建 NCQ 读 FIS (`READ FPDMA QUEUED`, 0x60).
    ///
    /// SATA NCQ 的 tag 放 `Sector Count[7:3]`, 扇区数放 `Features` 的
    /// 低/高字节 (16 位); `Sector Count[2:0]` 保留. 本实现单次最多
    /// 128 扇区, 仍按规范编码以便后续扩容.
    #[must_use]
    pub fn read_fpdma_queued(lba: u64, count: u16, tag: u8) -> Self {
        Self::fpdma_queued(0x60, lba, count, tag)
    }

    /// 创建 NCQ 写 FIS (`WRITE FPDMA QUEUED`, 0x61).
    #[must_use]
    pub fn write_fpdma_queued(lba: u64, count: u16, tag: u8) -> Self {
        Self::fpdma_queued(0x61, lba, count, tag)
    }

    fn fpdma_queued(command: u8, lba: u64, count: u16, tag: u8) -> Self {
        let mut fis = Self::new();
        fis.fis_type = 0x27;
        fis.flags = 0x80;
        fis.command = command;
        fis.device = 0x40;
        fis.lba0 = (lba & 0xFF) as u8;
        fis.lba1 = ((lba >> 8) & 0xFF) as u8;
        fis.lba2 = ((lba >> 16) & 0xFF) as u8;
        fis.lba3 = ((lba >> 24) & 0xFF) as u8;
        fis.lba4 = ((lba >> 32) & 0xFF) as u8;
        fis.lba5 = ((lba >> 40) & 0xFF) as u8;
        fis.feature0 = (count & 0xFF) as u8;
        fis.feature1 = ((count >> 8) & 0xFF) as u8;
        fis.count0 = (tag & 0x1F) << 3;
        fis
    }

    /// 创建 FLUSH CACHE FIS (无数据阶段).
    #[must_use]
    pub fn flush_cache() -> Self {
        let mut fis = Self::new();
        fis.fis_type = 0x27;
        fis.flags = 0x80;
        fis.command = 0xE7;
        fis.device = 0x40;
        fis
    }

    /// 创建Identify FIS
    #[must_use]
    pub fn identify() -> Self {
        let mut fis = Self::new();
        fis.fis_type = 0x27;
        fis.flags = 0x80;
        fis.command = 0xEC;
        fis.device = 0xA0;
        fis.count0 = 1;
        fis
    }
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_h2d_fis_layout() {
        // SATA 3.5a Register H2D FIS: device 在偏移 7, LBA3 在偏移 8.
        assert_eq!(core::mem::offset_of!(H2dFis, device), 7);
        assert_eq!(core::mem::offset_of!(H2dFis, lba3), 8);
        assert_eq!(core::mem::offset_of!(H2dFis, lba4), 9);
        assert_eq!(core::mem::offset_of!(H2dFis, feature1), 11);
        assert_eq!(core::mem::offset_of!(H2dFis, count0), 12);
        assert_eq!(core::mem::size_of::<H2dFis>(), 20);
    }

    #[test]
    fn test_h2d_fis_read() {
        let fis = H2dFis::read_dma(0x1000, 8);
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0x25);
        assert_eq!(fis.count0, 8);
    }

    #[test]
    fn test_h2d_fis_write() {
        let fis = H2dFis::write_dma(0x2000, 16);
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0x35);
        assert_eq!(fis.count0, 16);
    }

    #[test]
    fn test_h2d_fis_flush() {
        let fis = H2dFis::flush_cache();
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0xE7);
        assert_eq!(fis.count0, 0);
    }

    #[test]
    fn test_h2d_fis_ncq_tag_and_count() {
        let fis = H2dFis::read_fpdma_queued(0x1234_5678_9ABC, 128, 17);
        assert_eq!(fis.fis_type, 0x27);
        assert_eq!(fis.command, 0x60);
        assert_eq!(fis.feature0, 128);
        assert_eq!(fis.feature1, 0);
        assert_eq!(fis.count0, 17 << 3);
        assert_eq!(fis.count1, 0);
        assert_eq!(fis.lba0, 0xBC);
        assert_eq!(fis.lba5, 0x12);

        let fis = H2dFis::write_fpdma_queued(0, 8, 31);
        assert_eq!(fis.command, 0x61);
        assert_eq!(fis.feature0, 8);
        assert_eq!(fis.count0, 31 << 3);
    }

    #[test]
    fn test_cmd_header_structure() {
        assert_eq!(core::mem::size_of::<AhciCommandHeader>(), 32);
        assert_eq!(core::mem::size_of::<PhysicalRegionDescriptor>(), 16);
        assert_eq!(
            core::mem::size_of::<AhciCommandTable>(),
            64 + 16 + 48 + 8 * 16
        );
    }

    #[test]
    fn test_prdt_structure() {
        assert_eq!(core::mem::size_of::<PhysicalRegionDescriptor>(), 16);
    }
}
