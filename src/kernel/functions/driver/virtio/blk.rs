#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! `VirtIO` 块设备驱动 — functions 层 (Phase 2.1.3)
//!
//! 通过 [`crate::privileged::driver::virtio::VirtioMmioDevice`] (privileged
//! transport 机制) 提供 100% safe 的块设备初始化与配置路径。
//! `VirtQueue` 操作通过 privileged 层安全 API 完成。
//!
//! ## 设计原则
//!
//! - **零 unsafe**: 所有 MMIO 读/写通过 privileged `VirtioMmioDevice` 安全代理
//! - **请求格式**: 定义 `BlkRequest` / 状态码 / 配置偏移, 供 privileged I/O 路径使用
//! - **初始化序列**: Reset → Ack → Driver → Feature Negotiate → `Features_OK` → Queue Setup → `Driver_OK`
//!
//! ## 与 privileged 的分工
//!
//! - **functions (本文件)**: 初始化序列, 特性协商, 配置空间读取, 请求格式定义
//! - **privileged**: `VirtioMmioDevice` (MMIO transport 机制) + `VirtQueue` 分配与 DMA 缓冲区管理
//!
//! 评估日期: 2026-06-04
//! Phase 2.1.3 任务: VirtIO-blk 块设备迁移

use crate::privileged::driver::virtio::queue::{DmaBuffer, VQ_SIZE, VirtQueue};
use crate::privileged::driver::virtio::{VIRTIO_F_VERSION_1, VIRTIO_ID_BLOCK, VirtioMmioDevice};
use crate::slog_info;
use crate::slog_warn;

/// `VirtIO` 块设备扇区读写失败
///
/// 涵盖: 缓冲区小于扇区大小、DMA 缓冲区分配失败、描述符耗尽、
/// 设备返回非 `VIRTIO_BLK_S_OK` 状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtioBlkError;

// ============================================================================
// VirtIO-blk 常量
// ============================================================================

/// 块设备扇区大小 (字节)
pub const BLK_SECTOR_SIZE: usize = 512;

/// 请求完成等待的墙钟预算
const VIRTIO_BLK_TIMEOUT_MS: u64 = 5_000;
/// 请求完成等待的迭代回退上限 (时基未建立时使用)
const VIRTIO_BLK_TIMEOUT_ROUNDS: u32 = 5_000_000;

// ── Feature bits ──

/// `VIRTIO_BLK_F_SIZE_MAX`: 驱动可指定最大缓冲区大小
pub const VIRTIO_BLK_F_SIZE_MAX: u64 = 1 << 1;
/// `VIRTIO_BLK_F_SEG_MAX`: 最大 scatter-gather 段数
pub const VIRTIO_BLK_F_SEG_MAX: u64 = 1 << 2;
/// `VIRTIO_BLK_F_GEOMETRY`: 几何信息 (cylinders/heads/sectors)
pub const VIRTIO_BLK_F_GEOMETRY: u64 = 1 << 4;
/// `VIRTIO_BLK_F_BLK_SIZE`: 块大小可配置
pub const VIRTIO_BLK_F_BLK_SIZE: u64 = 1 << 6;
/// `VIRTIO_BLK_F_TOPOLOGY`: 拓扑信息 (topology, aligned I/O)
pub const VIRTIO_BLK_F_TOPOLOGY: u64 = 1 << 10;
/// `VIRTIO_BLK_F_CONFIG_WCE`: 可配置 write-back 缓存
pub const VIRTIO_BLK_F_CONFIG_WCE: u64 = 1 << 11;

// ── 请求类型 ──

/// 读请求 (设备 → 驱动)
pub const VIRTIO_BLK_T_IN: u32 = 0;
/// 写请求 (驱动 → 设备)
pub const VIRTIO_BLK_T_OUT: u32 = 1;
/// 刷新请求
pub const VIRTIO_BLK_T_FLUSH: u32 = 4;

// ── 状态码 ──

/// 请求成功
pub const VIRTIO_BLK_S_OK: u8 = 0;
/// I/O 错误
pub const VIRTIO_BLK_S_IOERR: u8 = 1;
/// 不支持的请求
pub const VIRTIO_BLK_S_UNSUPP: u8 = 2;

// ── 配置空间偏移 (相对于 0x100) ──

/// `capacity_lo`: 容量低 32 位 (512 字节扇区)
pub const BLK_CONFIG_CAPACITY_LO: usize = 0x00;
/// `capacity_hi`: 容量高 32 位
pub const BLK_CONFIG_CAPACITY_HI: usize = 0x04;
/// `size_max`: 最大缓冲区大小
pub const BLK_CONFIG_SIZE_MAX: usize = 0x08;
/// `seg_max`: 最大段数
pub const BLK_CONFIG_SEG_MAX: usize = 0x0C;
/// `geometry_cylinders`: 几何 — 偏移 0x10 包含 cylinders(u16) + heads(u8) + sectors(u8)
pub const BLK_CONFIG_GEOM_CYL: usize = 0x10;
/// `blk_size`: 块大小
pub const BLK_CONFIG_BLK_SIZE: usize = 0x14;

// ============================================================================
// 请求结构体
// ============================================================================

/// `VirtIO` 块请求头 (小端, 与设备 DMA 格式一致).
///
/// 描述符链布局:
///   desc`[0]`: `BlkRequest` (8 字节, 设备读)
///   desc`[1]`: 数据缓冲区 (IN 时设备写, OUT 时设备读)
///   desc`[2]`: 状态字节 (1 字节, 设备写)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct BlkRequest {
    /// 请求类型: 0=读, 1=写
    pub req_type: u32,
    /// 保留字段
    pub reserved: u32,
    /// LBA 扇区号 (小端)
    pub sector: u64,
}

impl BlkRequest {
    /// 创建读请求
    #[must_use]
    pub fn read(lba: u64) -> Self {
        Self {
            req_type: VIRTIO_BLK_T_IN.to_le(),
            reserved: 0,
            sector: lba.to_le(),
        }
    }

    /// 创建写请求
    #[must_use]
    pub fn write(lba: u64) -> Self {
        Self {
            req_type: VIRTIO_BLK_T_OUT.to_le(),
            reserved: 0,
            sector: lba.to_le(),
        }
    }

    /// 创建刷新请求
    #[must_use]
    pub fn flush() -> Self {
        Self {
            req_type: VIRTIO_BLK_T_FLUSH.to_le(),
            reserved: 0,
            sector: 0,
        }
    }

    /// 请求头大小 (字节)
    #[must_use]
    pub const fn header_size() -> usize {
        core::mem::size_of::<Self>()
    }
}

// ============================================================================
// 安全驱动逻辑
// ============================================================================

/// `VirtIO` 块设备安全驱动 (functions 层, 0 unsafe)。
///
/// 封装 `VirtIO` 块设备的初始化序列与配置读取, 通过 privileged `VirtioMmioDevice`
/// 安全代理访问 MMIO。DMA 缓冲区管理与 `VirtQueue` 操作保留在 privileged 层。
///
/// ## 初始化流程
///
/// 1. `VirtioBlkDriver::new(device)` — 验证设备 ID, 执行初始化序列
/// 2. 读取配置空间获取容量信息
/// 3. privileged: 分配 `VirtQueue` 并配置
/// 4. `set_driver_ok()` — 设备进入 live 状态
pub struct VirtioBlkDriver {
    /// MMIO 设备传输代理 (privileged transport 机制)
    device: VirtioMmioDevice,
    /// 以 512 字节扇区为单位的总容量
    capacity_sectors: u64,
    /// 设备支持的特性位
    negotiated_features: u64,
    /// `VirtQueue` (单请求队列, 块设备通常仅 vq0)
    vq: VirtQueue,
}

impl VirtioBlkDriver {
    /// 创建并初始化 `VirtIO` 块设备驱动。
    ///
    /// 验证设备 ID 为块设备, 执行完整初始化序列 (Reset → Ack → Driver → Feature → `Features_OK`)。
    /// 返回 `Some(VirtioBlkDriver)` 表示设备就绪, 可继续配置 `VirtQueue`。
    ///
    /// # 参数
    /// - `device`: 已探测到的 `VirtIO` 设备 (`device_id` 必须为 `VIRTIO_ID_BLOCK`)
    #[must_use]
    pub fn new(device: VirtioMmioDevice) -> Option<Self> {
        if device.device_id() != VIRTIO_ID_BLOCK {
            slog_warn!(
                Driver,
                "virtio-blk: 期望 device_id={}, 实际={}",
                VIRTIO_ID_BLOCK,
                device.device_id()
            );
            return None;
        }

        slog_info!(
            Driver,
            "virtio-blk: 初始化 at {:#x} (version={})",
            device.mmio_base(),
            device.version()
        );

        // Step 1: Reset
        device.reset();

        // Step 2: ACKNOWLEDGE
        device.ack();

        // Step 3: DRIVER
        device.set_driver();

        // Step 4: 特性协商
        let dev_features = device.device_features();
        slog_info!(Driver, "virtio-blk: 设备特性={:#018x}", dev_features);

        // 驱动请求的特性: VERSION_1 + 基础块设备特性
        let mut driver_features = VIRTIO_F_VERSION_1;
        // 可选: 协商 blk_size 如果设备支持
        if dev_features & VIRTIO_BLK_F_BLK_SIZE != 0 {
            driver_features |= VIRTIO_BLK_F_BLK_SIZE;
        }
        // 可选: 协商 TOPOLOGY 如果设备支持
        if dev_features & VIRTIO_BLK_F_TOPOLOGY != 0 {
            driver_features |= VIRTIO_BLK_F_TOPOLOGY;
        }

        device.set_driver_features(driver_features);
        slog_info!(Driver, "virtio-blk: 驱动特性={:#018x}", driver_features);

        // Step 5: FEATURES_OK
        if !device.features_ok() {
            slog_warn!(Driver, "virtio-blk: FEATURES_OK 被拒绝");
            return None;
        }

        // 分配 VirtQueue (块设备通常仅 vq0)
        // 队列寄存器形态锚定传输层版本 (P-31 同范式): legacy 走 PFN 路径, modern 走三段地址+Ready.
        let is_legacy = device.is_legacy();
        let vq = VirtQueue::new(is_legacy, VQ_SIZE)?;

        // legacy 设备: GuestPageSize 必须在首次写 QueuePFN 之前设置 (P-31 virtio-net 同范式;
        // 不写则设备按 2^0 移位误读 PFN → vring 地址错 → 请求永不完成).
        if is_legacy {
            device.set_guest_page_size(4096);
        }

        // 读取配置空间: 容量
        let cap_lo = u64::from(device.read_config32(BLK_CONFIG_CAPACITY_LO));
        let cap_hi = u64::from(device.read_config32(BLK_CONFIG_CAPACITY_HI));
        let capacity = cap_lo | (cap_hi << 32);

        slog_info!(
            Driver,
            "virtio-blk: 容量={} 扇区 ({} MB)",
            capacity,
            // 整数除法 (消除内核侧浮点, 见 docs/plan/archive/aarch64-kernel-fp-free.md)
            capacity * 512 / (1024 * 1024)
        );

        Some(Self {
            device,
            capacity_sectors: capacity,
            negotiated_features: driver_features,
            vq,
        })
    }

    /// 设置 `DRIVER_OK` (设备进入 live 状态).
    ///
    /// 必须在所有 virtqueue 配置完成后调用.
    pub fn set_driver_ok(&self) {
        self.device.set_driver_ok();
        slog_info!(Driver, "virtio-blk: DRIVER_OK 已设置");
    }

    /// 完成设备初始化并进入 live (§6.4 直接方案 B: 注册前调用).
    ///
    /// 等价于 privileged `VirtioBlk::new` 的收尾: 配置 vq0 MMIO 寄存器
    /// (desc/avail/used 物理地址) + 设置 `DRIVER_OK`.
    pub fn finalize(&mut self) {
        let vq_index = 0u16;
        self.device.select_queue(vq_index);
        self.device.set_queue_num(self.vq.num);
        if self.device.is_legacy() {
            // 传统模式: 范式序 QueueNum → QueueAlign(4096) → QueuePFN(vring 基址).
            // legacy 无 QueueReady —— 0x040 即 QueuePFN, PFN 写入本身即激活队列.
            self.device.set_queue_align(4096);
            self.device.setup_queue_legacy(self.vq.desc_paddr());
        } else {
            // 现代模式: QueueNum → 地址三段 → Ready.
            self.device.setup_queue_addrs(
                self.vq.desc_paddr(),
                self.vq.avail_paddr(),
                self.vq.used_paddr(),
            );
            self.device.set_queue_ready();
        }
        self.set_driver_ok();
    }

    /// 获取 MMIO 设备引用 (用于 `VirtQueue` 配置).
    #[must_use]
    pub fn device(&self) -> &VirtioMmioDevice {
        &self.device
    }

    /// 获取以扇区为单位的总容量.
    #[must_use]
    pub fn capacity_sectors(&self) -> u64 {
        self.capacity_sectors
    }

    /// 获取协商后的特性位.
    #[must_use]
    pub fn negotiated_features(&self) -> u64 {
        self.negotiated_features
    }

    /// 检查是否协商了指定特性.
    #[must_use]
    pub fn has_feature(&self, feature: u64) -> bool {
        self.negotiated_features & feature != 0
    }

    // ── 配置空间读取 (安全, 通过 VirtioMmioDevice) ──

    /// 读取块大小 (仅当 `VIRTIO_BLK_F_BLK_SIZE` 被协商时有效).
    #[must_use]
    pub fn block_size(&self) -> u32 {
        self.device.read_config32(BLK_CONFIG_BLK_SIZE)
    }

    /// 读取最大缓冲区大小 (仅当 `VIRTIO_BLK_F_SIZE_MAX` 被协商时有效).
    #[must_use]
    pub fn size_max(&self) -> u32 {
        self.device.read_config32(BLK_CONFIG_SIZE_MAX)
    }

    /// 读取最大 scatter-gather 段数 (仅当 `VIRTIO_BLK_F_SEG_MAX` 被协商时有效).
    #[must_use]
    pub fn seg_max(&self) -> u32 {
        self.device.read_config32(BLK_CONFIG_SEG_MAX)
    }

    /// 读取几何信息 (cylinders, heads, sectors).
    ///
    /// VirtIO-blk 配置空间偏移 0x10: cylinders(u16) + heads(u8) + sectors(u8)
    /// 通过 `read_config32` 读取对齐的 32 位, 再拆分.
    #[must_use]
    pub fn geometry(&self) -> BlkGeometry {
        // 偏移 0x10 包含 cylinders(u16) + heads(u8) + sectors(u8), 共 4 字节
        let raw = self.device.read_config32(BLK_CONFIG_GEOM_CYL);
        let cylinders = (raw & 0xFFFF) as u16;
        let heads = ((raw >> 16) & 0xFF) as u8;
        let sectors = ((raw >> 24) & 0xFF) as u8;
        BlkGeometry {
            cylinders,
            heads,
            sectors,
        }
    }

    // ── 中断处理 ──

    /// 读取并应答中断状态 (写 1 清除).
    #[must_use]
    pub fn ack_interrupt(&self) -> u32 {
        let status = self.device.interrupt_status();
        if status != 0 {
            self.device.ack_interrupt_mask(status);
        }
        status
    }

    // ── 队列配置辅助 (通过 VirtioMmioDevice MMIO) ──

    /// 配置指定 virtqueue 的 MMIO 寄存器.
    ///
    /// # 参数
    /// - `vq_index`: virtqueue 索引 (blk 通常为 0)
    /// - `num`: 队列尺寸 (经 `QueueNum` 协商写入, 须与 `VirtQueue` 实际布局一致)
    /// - `desc_paddr`: 描述符表物理地址
    /// - `avail_paddr`: available ring 物理地址
    /// - `used_paddr`: used ring 物理地址
    ///
    /// 返回队列最大尺寸.
    #[must_use]
    pub fn setup_queue(
        &self,
        vq_index: u16,
        num: u16,
        desc_paddr: u64,
        avail_paddr: u64,
        used_paddr: u64,
    ) -> u32 {
        self.device.select_queue(vq_index);
        let max_size = self.device.queue_num_max();
        slog_info!(Driver, "virtio-blk: vq{} max_size={}", vq_index, max_size);
        self.device.set_queue_num(num);
        self.device
            .setup_queue_addrs(desc_paddr, avail_paddr, used_paddr);
        self.device.set_queue_ready();
        slog_info!(Driver, "virtio-blk: vq{} ready", vq_index);
        max_size
    }

    /// 通知设备: 指定队列有新描述符.
    pub fn notify(&self, vq_index: u16) {
        self.device.notify_queue(vq_index);
    }

    // ── 数据路径: 块读写 ──

    /// 读取单个扇区 (512 字节) 到调用方缓冲区.
    ///
    /// 使用链式描述符: 请求头 → 数据缓冲区 → 状态字节.
    /// DMA 缓冲区通过 privileged `DmaBuffer` 分配.
    ///
    /// # Errors
    /// 当 `buf` 长度小于扇区大小 (`BLK_SECTOR_SIZE`) 或不是其整数倍,
    /// 或底层 I/O 执行失败时返回 [`VirtioBlkError`].
    pub fn read_sector(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), VirtioBlkError> {
        if buf.len() < BLK_SECTOR_SIZE || !buf.len().is_multiple_of(BLK_SECTOR_SIZE) {
            return Err(VirtioBlkError);
        }
        self.do_sector_io(lba, VIRTIO_BLK_T_IN, buf)
    }

    /// 从调用方缓冲区写入单个扇区 (512 字节).
    ///
    /// # Errors
    /// 当 `buf` 长度小于扇区大小 (`BLK_SECTOR_SIZE`) 或不是其整数倍,
    /// 或底层 I/O 执行失败时返回 [`VirtioBlkError`].
    pub fn write_sector(&mut self, lba: u64, buf: &[u8]) -> Result<(), VirtioBlkError> {
        if buf.len() < BLK_SECTOR_SIZE || !buf.len().is_multiple_of(BLK_SECTOR_SIZE) {
            return Err(VirtioBlkError);
        }
        // 写操作: 将数据拷贝到 DMA, 设备读取
        self.do_sector_io_write(lba, buf)
    }

    /// 下发 `VIRTIO_BLK_T_FLUSH`, 等待设备刷新写缓存.
    ///
    /// Flush 请求没有数据段, 描述符链只有请求头与状态字节两段.
    ///
    /// # Errors
    /// DMA 分配失败、描述符耗尽、设备超时/报错或返回非 `OK` 状态时.
    pub fn flush(&mut self) -> Result<(), VirtioBlkError> {
        let req_size = BlkRequest::header_size();
        let status_size = 1;
        let total_dma = req_size + status_size;

        let Some(mut dma) = DmaBuffer::new(total_dma) else {
            slog_warn!(Driver, "virtio-blk: Flush DMA 缓冲区分配失败");
            return Err(VirtioBlkError);
        };
        let dma_phys = dma.phys_addr();
        let request = BlkRequest::flush();
        dma.write_u32(0, request.req_type);
        dma.write_u32(4, request.reserved);
        dma.write_u64(8, request.sector);

        let desc_req = self.vq.prepare_desc(
            dma_phys,
            crate::functions::intcast::low_u32_from_usize(req_size),
            false,
        );
        let desc_status = self.vq.prepare_desc(
            dma_phys + req_size as u64,
            crate::functions::intcast::low_u32_from_usize(status_size),
            true,
        );
        if desc_req == 0xFFFF || desc_status == 0xFFFF {
            if desc_status != 0xFFFF {
                self.vq.reclaim_desc(desc_status);
            }
            if desc_req != 0xFFFF {
                self.vq.reclaim_desc(desc_req);
            }
            slog_warn!(Driver, "virtio-blk: Flush 描述符耗尽");
            return Err(VirtioBlkError);
        }

        self.vq.link_desc(desc_req, desc_status);
        self.vq.submit(desc_req);
        self.vq.commit_and_kick();
        self.device.notify_queue(0);

        let completed = crate::privileged::timer::poll_until_ms(
            VIRTIO_BLK_TIMEOUT_MS,
            VIRTIO_BLK_TIMEOUT_ROUNDS,
            || self.vq.pop_used().is_some(),
        );
        if !completed {
            dma.abandon();
            self.vq.reclaim_desc(desc_status);
            self.vq.reclaim_desc(desc_req);
            slog_warn!(Driver, "virtio-blk: Flush 请求超时");
            return Err(VirtioBlkError);
        }

        let status = dma.read_byte(req_size);
        self.vq.reclaim_desc(desc_status);
        self.vq.reclaim_desc(desc_req);

        if status != VIRTIO_BLK_S_OK {
            if status == VIRTIO_BLK_S_IOERR {
                slog_warn!(Driver, "virtio-blk: Flush I/O 错误");
            }
            return Err(VirtioBlkError);
        }
        Ok(())
    }

    /// 执行读扇区 I/O (设备 → DMA → buf).
    fn do_sector_io(
        &mut self,
        lba: u64,
        req_type: u32,
        buf: &mut [u8],
    ) -> Result<(), VirtioBlkError> {
        let req_size = BlkRequest::header_size();
        let data_size = BLK_SECTOR_SIZE;
        let status_size = 1;
        let total_dma = req_size + data_size + status_size;

        let Some(mut dma) = DmaBuffer::new(total_dma) else {
            slog_warn!(Driver, "virtio-blk: DMA 缓冲区分配失败");
            return Err(VirtioBlkError);
        };
        let dma_phys = dma.phys_addr();

        // 构造请求头
        dma.write_u32(0, req_type.to_le());
        dma.write_u32(4, 0);
        dma.write_u64(8, lba.to_le());

        self.submit_and_wait(
            dma_phys,
            req_size,
            data_size,
            status_size,
            req_type,
            &mut dma,
        )?;

        // 读操作: 从 DMA 缓冲区拷贝到调用方
        let mut tmp = [0u8; BLK_SECTOR_SIZE];
        dma.read_slice(req_size, &mut tmp);
        let copy_len = BLK_SECTOR_SIZE.min(buf.len());
        buf[..copy_len].copy_from_slice(&tmp[..copy_len]);
        Ok(())
    }

    /// 执行写扇区 I/O (buf → DMA → 设备).
    fn do_sector_io_write(&mut self, lba: u64, buf: &[u8]) -> Result<(), VirtioBlkError> {
        let req_size = BlkRequest::header_size();
        let data_size = BLK_SECTOR_SIZE;
        let status_size = 1;
        let total_dma = req_size + data_size + status_size;

        let Some(mut dma) = DmaBuffer::new(total_dma) else {
            slog_warn!(Driver, "virtio-blk: DMA 缓冲区分配失败");
            return Err(VirtioBlkError);
        };
        let dma_phys = dma.phys_addr();

        // 构造请求头
        dma.write_u32(0, VIRTIO_BLK_T_OUT.to_le());
        dma.write_u32(4, 0);
        dma.write_u64(8, lba.to_le());

        // 复制写入数据到 DMA 缓冲区
        let copy_len = data_size.min(buf.len());
        dma.write_slice(req_size, &buf[..copy_len]);

        self.submit_and_wait(
            dma_phys,
            req_size,
            data_size,
            status_size,
            VIRTIO_BLK_T_OUT,
            &mut dma,
        )
    }

    /// 提交描述符链并等待设备完成.
    ///
    /// 描述符链: [请求头] → [数据] → [状态字节].
    /// 返回 Ok(status) 或 `Err(status_byte)`.
    fn submit_and_wait(
        &mut self,
        dma_phys: u64,
        req_size: usize,
        data_size: usize,
        status_size: usize,
        req_type: u32,
        dma: &mut DmaBuffer,
    ) -> Result<(), VirtioBlkError> {
        // ── 准备描述符链 ──
        let desc_req = self.vq.prepare_desc(
            dma_phys,
            crate::functions::intcast::low_u32_from_usize(req_size),
            false,
        );
        let desc_data = self.vq.prepare_desc(
            dma_phys + req_size as u64,
            crate::functions::intcast::low_u32_from_usize(data_size),
            req_type == VIRTIO_BLK_T_IN,
        );
        let desc_status = self.vq.prepare_desc(
            dma_phys + (req_size + data_size) as u64,
            crate::functions::intcast::low_u32_from_usize(status_size),
            true,
        );

        if desc_req == 0xFFFF || desc_data == 0xFFFF || desc_status == 0xFFFF {
            if desc_status != 0xFFFF {
                self.vq.reclaim_desc(desc_status);
            }
            if desc_data != 0xFFFF {
                self.vq.reclaim_desc(desc_data);
            }
            if desc_req != 0xFFFF {
                self.vq.reclaim_desc(desc_req);
            }
            slog_warn!(Driver, "virtio-blk: 描述符耗尽");
            return Err(VirtioBlkError);
        }

        // 链接: req → data → status
        self.vq.link_desc(desc_req, desc_data);
        self.vq.link_desc(desc_data, desc_status);

        // 提交并通知设备
        self.vq.submit(desc_req);
        self.vq.commit_and_kick();
        self.device.notify_queue(0);

        // ── 等待完成 (轮询 used ring) ──
        let completed = crate::privileged::timer::poll_until_ms(
            VIRTIO_BLK_TIMEOUT_MS,
            VIRTIO_BLK_TIMEOUT_ROUNDS,
            || self.vq.pop_used().is_some(),
        );
        if !completed {
            dma.abandon();
            self.vq.reclaim_desc(desc_status);
            self.vq.reclaim_desc(desc_data);
            self.vq.reclaim_desc(desc_req);
            slog_warn!(Driver, "virtio-blk: 请求超时");
            return Err(VirtioBlkError);
        }

        let status = dma.read_byte(req_size + data_size);

        self.vq.reclaim_desc(desc_status);
        self.vq.reclaim_desc(desc_data);
        self.vq.reclaim_desc(desc_req);

        if status != VIRTIO_BLK_S_OK {
            if status == VIRTIO_BLK_S_IOERR {
                slog_warn!(Driver, "virtio-blk: I/O 错误");
            }
            return Err(VirtioBlkError);
        }
        Ok(())
    }
}

/// 块设备几何信息.
#[derive(Debug, Clone, Copy)]
pub struct BlkGeometry {
    /// 柱面数
    pub cylinders: u16,
    /// 磁头数
    pub heads: u8,
    /// 每磁道扇区数
    pub sectors: u8,
}

// ============================================================================
// BlockDevice trait 实现 (§6.4 直接方案 B: functions 权威注册)
// ============================================================================

impl crate::privileged::egdf::BlockDevice for VirtioBlkDriver {
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        match self.read_sector(sector, buf) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
        match self.write_sector(sector, buf) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_is_present(&self) -> bool {
        true
    }

    fn blk_flush(&mut self) -> i32 {
        match self.flush() {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_total_sectors(&self) -> u64 {
        self.capacity_sectors
    }
}
