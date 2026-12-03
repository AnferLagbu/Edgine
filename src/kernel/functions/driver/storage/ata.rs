#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! ATA/IDE 磁盘驱动 — functions 层真实 PIO 实现 (framekernel 阶段 3)
//!
//! 由 privileged 层回迁的完整 PIO 驱动逻辑: 端口 I/O 全部经 privileged 提供的
//! safe 代理 `IoPort` (in/out 指令封装), functions 侧保持 0 unsafe。
//!
//! ## 设计原则
//!
//! - **零 unsafe**: 端口访问只走 `IoPort` safe API
//! - **functions 权威**: 控制器实例存于 `ATA_CONTROLLERS` 注册表 (父模块),
//!   块设备适配器 `AtaBlockDevice` 经注册表查找控制器
//! - **仅注册块设备**: 只向 EGDF 注册 `ata0-3` 块设备, 不注册控制器设备
//! - **LBA 位宽一致**: 容量按 IDENTIFY 的 LBA48 能力选择口径; I/O 在
//!   `>= 2^28` 扇区时切 `READ/WRITE SECTORS EXT` (LBA48), 不静默回绕。
//!
//! ## 硬件架构
//!
//! ```text
//! ATA 子系统
//! ├── Primary Channel (IO: 0x1F0-0x1F7, Ctrl: 0x3F6)
//! │   ├── Master (Drive 0)
//! │   └── Slave  (Drive 1)
//! └── Secondary Channel (IO: 0x170-0x177, Ctrl: 0x376)
//!     ├── Master (Drive 2)
//!     └── Slave  (Drive 3)
//! ```

use crate::privileged::driver::BlockDevice;
use crate::privileged::error::KernelError;
use crate::privileged::ioport::IoPort;

use super::ATA_CONTROLLERS;

/// ATA 扇区读写失败
///
/// 涵盖: 驱动器不存在、缓冲区小于 512 字节、设备忙/故障/超时。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtaError;

// ============================================================================
// ATA 硬件常量定义
// ============================================================================

/// Primary 通道 I/O 基地址
pub const ATA_PRIMARY_IO: u16 = 0x1F0;
/// Primary 通道控制寄存器基址
pub const ATA_PRIMARY_CTRL: u16 = 0x3F6;
/// Secondary 通道 I/O 基地址
pub const ATA_SECONDARY_IO: u16 = 0x170;
/// Secondary 通道控制寄存器基址
pub const ATA_SECONDARY_CTRL: u16 = 0x376;

/// I/O 寄存器偏移量
pub const ATA_DATA: u16 = 0;
/// Error 寄存器 (读) / Features 寄存器 (写)
pub const ATA_ERROR: u16 = 1;
/// 扇区计数寄存器
pub const ATA_SECTOR_COUNT: u16 = 2;
/// LBA 低 8 位寄存器 (或 CHS 扇区号)
pub const ATA_SECTOR_NUM: u16 = 3;
/// LBA 中 8 位寄存器 (或 CHS 柱面号低 8 位)
pub const ATA_CYLINDER_LOW: u16 = 4;
/// LBA 高 8 位寄存器 (或 CHS 柱面号高 8 位)
pub const ATA_CYLINDER_HIGH: u16 = 5;
/// 驱动器/磁头选择寄存器
pub const ATA_DRIVE_HEAD: u16 = 6;
/// 状态寄存器 (读)
pub const ATA_STATUS: u16 = 7;
/// 命令寄存器 (写)
pub const ATA_COMMAND: u16 = 7;

/// 控制端口块偏移: 替代状态寄存器 (读) / 设备控制寄存器 (写)
const ATA_CTRL_ALT_STATUS: u16 = 0;

/// 状态寄存器标志位
pub const ATA_STATUS_BSY: u8 = 0x80;
/// 驱动器就绪 (Device Ready)
pub const ATA_STATUS_DRDY: u8 = 0x40;
/// 驱动器故障 (Device Fault)
pub const ATA_STATUS_DF: u8 = 0x20;
/// 数据请求就绪 (Data Request)
pub const ATA_STATUS_DRQ: u8 = 0x08;
/// 上一次命令出错 (Error)
pub const ATA_STATUS_ERR: u8 = 0x01;

/// ATA 命令集
pub const ATA_CMD_IDENTIFY: u8 = 0xEC;
/// 读扇区 (LBA28)
pub const ATA_CMD_READ_SECTORS: u8 = 0x20;
/// 写扇区 (LBA28)
pub const ATA_CMD_WRITE_SECTORS: u8 = 0x30;
/// 读扇区 (LBA48)
pub const ATA_CMD_READ_SECTORS_EXT: u8 = 0x24;
/// 写扇区 (LBA48)
pub const ATA_CMD_WRITE_SECTORS_EXT: u8 = 0x34;
/// 刷新写缓存
pub const ATA_CMD_FLUSH_CACHE: u8 = 0xE7;

/// LBA28 可寻址扇区上限 (2^28)
pub const LBA28_SECTOR_LIMIT: u64 = 1 << 28;

/// 扇区大小
pub const SECTOR_SIZE: usize = 512;
/// 每个扇区的字数 (256 × 16bit = 512 bytes)
pub const WORDS_PER_SECTOR: usize = 256;
/// 最大支持设备数量 (2通道 × 2驱动器)
pub const MAX_ATA_DEVICES: usize = 4;
/// 单次 PIO 批量命令的最大扇区数.
///
/// LBA28 的扇区计数寄存器只有 8 位 (0 表示 256), 这里取保守值 128,
/// 同时覆盖 LBA28/LBA48 路径并限制单次 PIO 占用时间.
pub const ATA_MAX_SECTORS_PER_CMD: u16 = 128;

/// 轮询超时的迭代上限 (时基不可用时的回退; 墙钟预算见 `ATA_TIMEOUT_MS`)
const ATA_TIMEOUT: u32 = 100_000;

/// 轮询超时的墙钟预算 (毫秒)
const ATA_TIMEOUT_MS: u64 = 1_000;

// ============================================================================
// 设备状态结构体
// ============================================================================

/// ATA 介质旋转类型 (IDENTIFY word 217).
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum AtaRotation {
    /// 旋转介质 (机械盘或未报告).
    Rotational,
    /// 非旋转介质 (SSD).
    NonRotational,
}

/// ATA 驱动器状态
#[derive(Debug, Clone, Copy)]
pub struct AtaDevice {
    /// 是否存在
    pub present: bool,
    /// 是否为主驱动器 (Master)
    pub is_master: bool,
    /// 所属通道 (0=Primary, 1=Secondary)
    pub channel: u8,
    /// 容量 (512 字节扇区数), IDENTIFY 探测结果
    pub total_sectors: u64,
    /// IDENTIFY 是否声明支持 LBA48 寻址
    pub lba48: bool,
    /// 介质旋转类型 (IDENTIFY word 217 == 1 表示非旋转)
    pub rotation: AtaRotation,
}

impl Default for AtaDevice {
    fn default() -> Self {
        Self {
            present: false,
            is_master: true,
            channel: 0,
            total_sectors: 0,
            lba48: false,
            rotation: AtaRotation::Rotational,
        }
    }
}

// ============================================================================
// 底层辅助函数 (safe 端口 I/O)
// ============================================================================

/// ATA 延时函数 (读取替代状态寄存器 4 次, 满足 400ns 规范)
fn ata_delay(ctrl: &IoPort) {
    for _ in 0..4 {
        let _ = ctrl.read_u8(ATA_CTRL_ALT_STATUS);
    }
}

/// 读取替代状态寄存器 (读操作不清除中断)
#[inline]
fn read_alt_status(ctrl: &IoPort) -> u8 {
    ctrl.read_u8(ATA_CTRL_ALT_STATUS)
}

/// 等待 BSY 位清除 (墙钟 1 s 超时; 每轮保留 400ns 规范延时)
fn wait_bsy(io: &IoPort, ctrl: &IoPort) -> Result<(), AtaError> {
    let mut deadline = crate::privileged::timer::Deadline::after_ms(ATA_TIMEOUT_MS, ATA_TIMEOUT);

    loop {
        if io.read_u8(ATA_STATUS) & ATA_STATUS_BSY == 0 {
            return Ok(());
        }
        if deadline.expired() {
            return Err(AtaError);
        }
        ata_delay(ctrl);
    }
}

/// 等待 DRQ 置位且 BSY 清除 (墙钟 1 s 超时; 每轮保留 400ns 规范延时)
fn wait_drq(io: &IoPort, ctrl: &IoPort) -> Result<(), AtaError> {
    let mut deadline = crate::privileged::timer::Deadline::after_ms(ATA_TIMEOUT_MS, ATA_TIMEOUT);

    loop {
        let status = io.read_u8(ATA_STATUS);

        if status & ATA_STATUS_DF != 0 {
            return Err(AtaError);
        }

        if status & ATA_STATUS_ERR != 0 {
            let _ = io.read_u8(ATA_ERROR);
            return Err(AtaError);
        }

        if status & (ATA_STATUS_DRQ | ATA_STATUS_BSY) == ATA_STATUS_DRQ {
            return Ok(());
        }
        if deadline.expired() {
            return Err(AtaError);
        }
        ata_delay(ctrl);
    }
}

/// 选择驱动器 (Master/Slave)
fn select_drive(io: &IoPort, ctrl: &IoPort, slave: bool) -> Result<(), AtaError> {
    io.write_u8(ATA_DRIVE_HEAD, 0xA0 | (u8::from(slave) << 4));
    ata_delay(ctrl);

    wait_bsy(io, ctrl)
}

/// 写入 LBA28 地址寄存器组
fn write_lba28(io: &IoPort, ctrl: &IoPort, slave: bool, lba: u32, count: u8) {
    io.write_u8(ATA_SECTOR_COUNT, count);
    io.write_u8(ATA_SECTOR_NUM, (lba & 0xFF) as u8);
    io.write_u8(ATA_CYLINDER_LOW, ((lba >> 8) & 0xFF) as u8);
    io.write_u8(ATA_CYLINDER_HIGH, ((lba >> 16) & 0xFF) as u8);
    io.write_u8(
        ATA_DRIVE_HEAD,
        0xE0 | (u8::from(slave) << 4) | ((lba >> 24) & 0x0F) as u8,
    );
    ata_delay(ctrl);
}

/// 提取 LBA48 地址的高 24 位 (LBA 24-47), 供高字节寄存器写入。
fn lba48_high_bytes(lba: u64) -> [u8; 3] {
    [
        ((lba >> 24) & 0xFF) as u8,
        ((lba >> 32) & 0xFF) as u8,
        ((lba >> 40) & 0xFF) as u8,
    ]
}

/// 写入 LBA48 地址寄存器组
///
/// LBA48 先写高 8 位地址寄存器 (扇区计数高字节 + LBA 24-47), 再写低 24 位;
/// 驱动器/磁头寄存器固定使用 LBA 模式位 (0x40), 不携带地址位.
fn write_lba48(io: &IoPort, ctrl: &IoPort, slave: bool, lba: u64, count: u16) {
    let high = lba48_high_bytes(lba);
    io.write_u8(ATA_SECTOR_COUNT, (count >> 8) as u8);
    io.write_u8(ATA_SECTOR_NUM, high[0]);
    io.write_u8(ATA_CYLINDER_LOW, high[1]);
    io.write_u8(ATA_CYLINDER_HIGH, high[2]);
    io.write_u8(ATA_SECTOR_COUNT, (count & 0xFF) as u8);
    io.write_u8(ATA_SECTOR_NUM, (lba & 0xFF) as u8);
    io.write_u8(ATA_CYLINDER_LOW, ((lba >> 8) & 0xFF) as u8);
    io.write_u8(ATA_CYLINDER_HIGH, ((lba >> 16) & 0xFF) as u8);
    io.write_u8(ATA_DRIVE_HEAD, 0x40 | (u8::from(slave) << 4));
    ata_delay(ctrl);
}

/// 按 LBA 与扇区数选择读命令: 结束地址越过 2^28 时必须使用 READ SECTORS EXT。
fn read_command(lba: u64, count: u16) -> u8 {
    if lba >= LBA28_SECTOR_LIMIT || lba + u64::from(count) > LBA28_SECTOR_LIMIT {
        ATA_CMD_READ_SECTORS_EXT
    } else {
        ATA_CMD_READ_SECTORS
    }
}

/// 按 LBA 与扇区数选择写命令: 结束地址越过 2^28 时必须使用 WRITE SECTORS EXT。
fn write_command(lba: u64, count: u16) -> u8 {
    if lba >= LBA28_SECTOR_LIMIT || lba + u64::from(count) > LBA28_SECTOR_LIMIT {
        ATA_CMD_WRITE_SECTORS_EXT
    } else {
        ATA_CMD_WRITE_SECTORS
    }
}

/// 刷新 ATA 写缓存并等待命令完成.
fn flush_cache(io: &IoPort, ctrl: &IoPort) -> Result<(), AtaError> {
    // 命令寄存器在 BSY=1 时写入会被设备忽略, 必须先等上一批 PIO 写完.
    wait_bsy(io, ctrl)?;
    io.write_u8(ATA_COMMAND, ATA_CMD_FLUSH_CACHE);
    ata_delay(ctrl);
    wait_bsy(io, ctrl)
}

/// 从 IDENTIFY DEVICE 返回的 256 字数据解析容量 (512 字节扇区数)
///
/// 设备声明支持 LBA48 时取 word 100-103 (48 位), 为 0 时回落 word 60-61;
/// 未声明 LBA48 时只信 word 60-61 (LBA28), 避免把高字寄存器中的非容量字段
/// 当成可寻址容量上报。
fn identify_capacity(words: &[u16; WORDS_PER_SECTOR], lba48_supported: bool) -> u64 {
    if lba48_supported {
        let lba48 = u64::from(words[100])
            | (u64::from(words[101]) << 16)
            | (u64::from(words[102]) << 32)
            | (u64::from(words[103]) << 48);
        if lba48 > 0 {
            return lba48;
        }
    }
    u64::from(words[60]) | (u64::from(words[61]) << 16)
}

/// IDENTIFY word 83 bit 10: 设备支持 48-bit Address feature set。
fn identify_lba48_supported(words: &[u16; WORDS_PER_SECTOR]) -> bool {
    words[83] & (1 << 10) != 0
}

/// IDENTIFY word 217: `1` 表示非旋转介质 (SSD); 未报告 (0) 按旋转盘保守处理.
fn identify_rotation(words: &[u16; WORDS_PER_SECTOR]) -> AtaRotation {
    if words[216] == 1 {
        AtaRotation::NonRotational
    } else {
        AtaRotation::Rotational
    }
}

/// 探测单个驱动器 (IDENTIFY DEVICE), 返回其状态与容量
fn probe_drive(io: &IoPort, ctrl: &IoPort, slave: bool, channel: u8) -> AtaDevice {
    let mut device = AtaDevice {
        present: false,
        is_master: !slave,
        channel,
        total_sectors: 0,
        lba48: false,
        rotation: AtaRotation::Rotational,
    };

    if select_drive(io, ctrl, slave).is_err() {
        return device;
    }

    if io.read_u8(ATA_STATUS) & ATA_STATUS_DRDY == 0 {
        return device;
    }

    // 设置参数为 0 (IDENTIFY 前置条件)
    io.write_u8(ATA_SECTOR_COUNT, 0);
    io.write_u8(ATA_SECTOR_NUM, 0);
    io.write_u8(ATA_CYLINDER_LOW, 0);
    io.write_u8(ATA_CYLINDER_HIGH, 0);

    io.write_u8(ATA_COMMAND, ATA_CMD_IDENTIFY);
    ata_delay(ctrl);

    // 状态为 0 说明该位置无设备
    if io.read_u8(ATA_STATUS) == 0 {
        return device;
    }
    if wait_bsy(io, ctrl).is_err() {
        return device;
    }
    if io.read_u8(ATA_STATUS) & ATA_STATUS_ERR != 0 {
        return device;
    }
    if wait_drq(io, ctrl).is_err() {
        return device;
    }

    // 读取 IDENTIFY 数据 (256 字)
    let mut words = [0u16; WORDS_PER_SECTOR];
    for word in &mut words {
        *word = io.read_u16(ATA_DATA);
    }

    device.lba48 = identify_lba48_supported(&words);
    device.total_sectors = identify_capacity(&words, device.lba48);
    device.rotation = identify_rotation(&words);
    device.present = true;
    device
}

/// 探测一个通道 (软件复位 + 签名回读), 返回 (通道存在, [Master, Slave])
fn probe_channel(io: &IoPort, ctrl: &IoPort, channel: u8) -> (bool, [AtaDevice; 2]) {
    // Software Reset
    ctrl.write_u8(ATA_CTRL_ALT_STATUS, 0x04);
    ata_delay(ctrl);
    ctrl.write_u8(ATA_CTRL_ALT_STATUS, 0x00);

    // ATA 规范 9.2: 轮询替代状态等待 BSY 清除 (400ns minimum; 墙钟 10 ms 上限)
    let _ = crate::privileged::timer::poll_until_ms(10, 1_000, || {
        read_alt_status(ctrl) & ATA_STATUS_BSY == 0
    });

    // 写入签名值回读检测通道是否存在
    io.write_u8(ATA_SECTOR_COUNT, 0x55);
    io.write_u8(ATA_SECTOR_NUM, 0xAA);
    let count = io.read_u8(ATA_SECTOR_COUNT);
    let num = io.read_u8(ATA_SECTOR_NUM);
    if count != 0x55 || num != 0xAA {
        return (false, [AtaDevice::default(); 2]);
    }

    (
        true,
        [
            probe_drive(io, ctrl, false, channel),
            probe_drive(io, ctrl, true, channel),
        ],
    )
}

// ============================================================================
// ATA 控制器
// ============================================================================

/// ATA 控制器 (functions 权威)
///
/// 持有 4 个 `IoPort` (Primary/Secondary 的 I/O 与控制端口), 端口 I/O 全部
/// 经 privileged safe 代理, 无 unsafe 块。
pub struct AtaController {
    /// Primary 通道是否存在
    pub primary_present: bool,
    /// Secondary 通道是否存在
    pub secondary_present: bool,
    /// 驱动器列表 [Primary-Master, Primary-Slave, Secondary-Master, Secondary-Slave]
    pub devices: [AtaDevice; MAX_ATA_DEVICES],
    /// 是否已初始化
    initialized: bool,
    /// Primary I/O 端口 (0x1F0-0x1F7)
    primary_io: IoPort,
    /// Primary 控制端口 (0x3F6)
    primary_ctrl: IoPort,
    /// Secondary I/O 端口 (0x170-0x177)
    secondary_io: IoPort,
    /// Secondary 控制端口 (0x376)
    secondary_ctrl: IoPort,
}

impl AtaController {
    /// 创建 ATA 控制器实例 (构造端口句柄, 不做硬件访问)
    ///
    /// 端口范围非法时返回 `None`。
    #[must_use]
    pub fn new() -> Option<Self> {
        // 端口范围来自 PC 规范 (Primary: 0x1F0/0x3F6, Secondary: 0x170/0x376),
        // 不与其他 IoPort 实例重叠 — 契约由调用方保证 (IoPort::new_safe)。
        Some(Self {
            primary_present: false,
            secondary_present: false,
            devices: [AtaDevice::default(); MAX_ATA_DEVICES],
            initialized: false,
            primary_io: IoPort::new_safe(ATA_PRIMARY_IO, 8, "ata-pio").ok()?,
            primary_ctrl: IoPort::new_safe(ATA_PRIMARY_CTRL, 2, "ata-pctrl").ok()?,
            secondary_io: IoPort::new_safe(ATA_SECONDARY_IO, 8, "ata-sio").ok()?,
            secondary_ctrl: IoPort::new_safe(ATA_SECONDARY_CTRL, 2, "ata-sctrl").ok()?,
        })
    }

    /// 初始化控制器: 双通道软件复位 + 驱动器探测
    ///
    /// 返回是否检测到至少一个驱动器。`false` 同时表示初始化失败
    /// (控制器可能不存在或通道无设备)。
    pub fn init(&mut self) -> bool {
        self.primary_present = false;
        self.secondary_present = false;
        for device in &mut self.devices {
            *device = AtaDevice::default();
        }
        self.initialized = false;

        let (primary_present, primary_devices) =
            probe_channel(&self.primary_io, &self.primary_ctrl, 0);
        self.primary_present = primary_present;
        self.devices[0] = primary_devices[0];
        self.devices[1] = primary_devices[1];

        let (secondary_present, secondary_devices) =
            probe_channel(&self.secondary_io, &self.secondary_ctrl, 1);
        self.secondary_present = secondary_present;
        self.devices[2] = secondary_devices[0];
        self.devices[3] = secondary_devices[1];

        self.initialized = true;
        self.detected_device_count() > 0
    }

    /// 控制器是否已初始化
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// 检查指定驱动器是否存在
    ///
    /// `drive` 超出 0-3 范围时返回 `false`。
    #[must_use]
    pub fn disk_present(&self, drive: u8) -> bool {
        self.devices
            .get(drive as usize)
            .is_some_and(|device| device.present)
    }

    /// 获取已检测到的驱动器数量
    #[must_use]
    pub fn detected_device_count(&self) -> usize {
        self.devices.iter().filter(|d| d.present).count()
    }

    /// 获取指定驱动器的容量 (512 字节扇区数), 不存在时返回 0
    #[must_use]
    pub fn total_sectors(&self, drive: u8) -> u64 {
        self.devices
            .get(drive as usize)
            .map_or(0, |device| device.total_sectors)
    }

    /// 获取指定驱动器的 I/O 和控制端口引用
    fn ports_for_drive(&self, drive: u8) -> (&IoPort, &IoPort) {
        if drive < 2 {
            (&self.primary_io, &self.primary_ctrl)
        } else {
            (&self.secondary_io, &self.secondary_ctrl)
        }
    }

    /// 校验一次扇区访问的驱动器状态、批量上限与 LBA 边界
    ///
    /// 拒绝不存在的驱动器、越过 `total_sectors` 的访问、超过单次 PIO 上限的
    /// 请求, 以及无 LBA48 能力却访问 `>= 2^28` 扇区的请求。后者若放过,
    /// LBA28 寄存器会丢弃高位并静默回绕到盘头。
    fn device_for_io(&self, drive: u8, lba: u64, count: u16) -> Result<AtaDevice, AtaError> {
        if count == 0 || count > ATA_MAX_SECTORS_PER_CMD {
            return Err(AtaError);
        }
        let device = *self.devices.get(drive as usize).ok_or(AtaError)?;
        let end = lba.checked_add(u64::from(count)).ok_or(AtaError)?;
        if !device.present || end > device.total_sectors {
            return Err(AtaError);
        }
        if end > LBA28_SECTOR_LIMIT && !device.lba48 {
            return Err(AtaError);
        }
        Ok(device)
    }

    /// 刷新指定驱动器的写缓存 (FLUSH CACHE).
    ///
    /// 只校验驱动器在位, 不涉及 LBA; 命令失败/超时返回 `Err`.
    /// # Errors
    /// 驱动器不存在或设备忙/故障/超时时返回 `Err`.
    pub fn flush(&self, drive: u8) -> Result<(), AtaError> {
        let device = self.devices.get(drive as usize).ok_or(AtaError)?;
        if !device.present {
            return Err(AtaError);
        }
        let (io, ctrl) = self.ports_for_drive(drive);
        select_drive(io, ctrl, (drive & 0x01) != 0)?;
        flush_cache(io, ctrl)
    }

    /// 读取多个连续扇区 (每扇区 512 字节)
    ///
    /// LBA 与结束地址都小于 2^28 时走 LBA28 命令, 否则走 LBA48; 设备未声明
    /// LBA48 时跨越高位地址的请求直接拒绝。
    /// # Errors
    /// 驱动器不存在、LBA 越界、扇区数为 0/超过单次上限、缓冲区不足、或设备
    /// 忙/故障/超时时返回 `Err`。
    pub fn read_sectors(
        &self,
        drive: u8,
        lba: u64,
        count: u16,
        buffer: &mut [u8],
    ) -> Result<(), AtaError> {
        self.device_for_io(drive, lba, count)?;
        if buffer.len() < usize::from(count) * SECTOR_SIZE {
            return Err(AtaError);
        }

        let (io, ctrl) = self.ports_for_drive(drive);
        let slave = (drive & 0x01) != 0;
        let lba48 = lba >= LBA28_SECTOR_LIMIT || lba + u64::from(count) > LBA28_SECTOR_LIMIT;

        select_drive(io, ctrl, slave)?;
        if lba48 {
            write_lba48(io, ctrl, slave, lba, count);
        } else {
            write_lba28(
                io,
                ctrl,
                slave,
                crate::functions::intcast::low_u32_from_u64(lba),
                crate::functions::intcast::low_u8_from_u16(count),
            );
        }
        io.write_u8(ATA_COMMAND, read_command(lba, count));
        ata_delay(ctrl);

        for sector in 0..count {
            wait_drq(io, ctrl)?;
            let base = usize::from(sector) * SECTOR_SIZE;
            for i in 0..WORDS_PER_SECTOR {
                let word = io.read_u16(ATA_DATA);
                buffer[base + i * 2] = (word & 0xFF) as u8;
                buffer[base + i * 2 + 1] = (word >> 8) as u8;
            }
        }

        Ok(())
    }

    /// 读取单个扇区 (512 字节)
    ///
    /// 保留旧单扇区入口的语义, 内部转调 [`AtaController::read_sectors`].
    /// # Errors
    /// 同 [`AtaController::read_sectors`].
    pub fn read_sector(&self, drive: u8, lba: u64, buffer: &mut [u8]) -> Result<(), AtaError> {
        self.read_sectors(drive, lba, 1, buffer)
    }

    /// 写入多个连续扇区 (每扇区 512 字节)
    ///
    /// LBA 与结束地址都小于 2^28 时走 LBA28 命令, 否则走 LBA48; 设备未声明
    /// LBA48 时跨越高位地址的请求直接拒绝。整批写完后只发一次 `FLUSH CACHE`.
    /// # Errors
    /// 驱动器不存在、LBA 越界、扇区数为 0/超过单次上限、缓冲区不足、或设备
    /// 忙/故障/超时时返回 `Err`。
    pub fn write_sectors(
        &self,
        drive: u8,
        lba: u64,
        count: u16,
        buffer: &[u8],
    ) -> Result<(), AtaError> {
        self.device_for_io(drive, lba, count)?;
        if buffer.len() < usize::from(count) * SECTOR_SIZE {
            return Err(AtaError);
        }

        let (io, ctrl) = self.ports_for_drive(drive);
        let slave = (drive & 0x01) != 0;
        let lba48 = lba >= LBA28_SECTOR_LIMIT || lba + u64::from(count) > LBA28_SECTOR_LIMIT;

        select_drive(io, ctrl, slave)?;
        if lba48 {
            write_lba48(io, ctrl, slave, lba, count);
        } else {
            write_lba28(
                io,
                ctrl,
                slave,
                crate::functions::intcast::low_u32_from_u64(lba),
                crate::functions::intcast::low_u8_from_u16(count),
            );
        }
        io.write_u8(ATA_COMMAND, write_command(lba, count));
        ata_delay(ctrl);

        for sector in 0..count {
            wait_drq(io, ctrl)?;
            let base = usize::from(sector) * SECTOR_SIZE;
            for i in 0..WORDS_PER_SECTOR {
                let word =
                    (u16::from(buffer[base + i * 2 + 1]) << 8) | u16::from(buffer[base + i * 2]);
                io.write_u16(ATA_DATA, word);
            }
        }

        // 整批写完只刷新一次写缓存
        flush_cache(io, ctrl)
    }

    /// 写入单个扇区 (512 字节)
    ///
    /// 保留旧单扇区入口的语义, 内部转调 [`AtaController::write_sectors`].
    /// # Errors
    /// 同 [`AtaController::write_sectors`].
    pub fn write_sector(&self, drive: u8, lba: u64, buffer: &[u8]) -> Result<(), AtaError> {
        self.write_sectors(drive, lba, 1, buffer)
    }
}

// ============================================================================
// BlockDevice 适配器 (仅注册块设备 ata0-3)
// ============================================================================

/// ATA 驱动器的 `BlockDevice` 适配器
///
/// 不直接持有控制器, 经 `drive` 编号在 functions 全局 `ATA_CONTROLLERS`
/// 注册表中查找。仅含 `u8`/`u64` 纯数据字段, `Send + Sync` 自动派生, 0 unsafe。
pub struct AtaBlockDevice {
    /// 驱动器编号 (0-3)
    drive: u8,
    /// 缓存的磁盘容量 (512 字节扇区数)
    total_sectors: u64,
    /// IDENTIFY 判定的旋转介质
    rotational: bool,
}

impl AtaBlockDevice {
    /// 为指定驱动器创建适配器
    ///
    /// 驱动器不存在或容量探测为 0 时返回 `None`。
    pub fn new(drive: u8) -> Option<Self> {
        let (total_sectors, rotational) = {
            let controllers = ATA_CONTROLLERS.lock();
            let controller = controllers.first()?;
            if !controller.disk_present(drive) {
                return None;
            }
            let rotational = controller
                .devices
                .get(drive as usize)
                .is_some_and(|device| device.rotation == AtaRotation::Rotational);
            (controller.total_sectors(drive), rotational)
        };

        if total_sectors == 0 {
            return None;
        }

        Some(Self {
            drive,
            total_sectors,
            rotational,
        })
    }
}

/// 单扇区入口的缓冲区契约: 至少 512 字节且为 512 的整数倍.
fn valid_sector_buf(len: usize) -> bool {
    len >= SECTOR_SIZE && len.is_multiple_of(SECTOR_SIZE)
}

impl BlockDevice for AtaBlockDevice {
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        if !valid_sector_buf(buf.len()) {
            return KernelError::InvalidArgument.as_i32();
        }
        if sector >= self.total_sectors {
            return -1;
        }
        let controllers = ATA_CONTROLLERS.lock();
        let Some(controller) = controllers.first() else {
            return -1;
        };
        match controller.read_sector(self.drive, sector, buf) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
        if !valid_sector_buf(buf.len()) {
            return KernelError::InvalidArgument.as_i32();
        }
        if sector >= self.total_sectors {
            return -1;
        }
        let controllers = ATA_CONTROLLERS.lock();
        let Some(controller) = controllers.first() else {
            return -1;
        };
        match controller.write_sector(self.drive, sector, buf) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    }

    fn blk_max_sectors(&self) -> u16 {
        ATA_MAX_SECTORS_PER_CMD
    }

    fn blk_read_multi(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        let count = match ata_batch_count(buf.len()) {
            Ok(count) => count,
            Err(err) => return err.as_i32(),
        };
        let Some(end) = sector.checked_add(u64::from(count)) else {
            return KernelError::InvalidArgument.as_i32();
        };
        if end > self.total_sectors {
            return KernelError::InvalidArgument.as_i32();
        }
        let controllers = ATA_CONTROLLERS.lock();
        let Some(controller) = controllers.first() else {
            return KernelError::Io.as_i32();
        };
        match controller.read_sectors(self.drive, sector, count, buf) {
            Ok(()) => 0,
            Err(_) => KernelError::Io.as_i32(),
        }
    }

    fn blk_write_multi(&mut self, sector: u64, buf: &[u8]) -> i32 {
        let count = match ata_batch_count(buf.len()) {
            Ok(count) => count,
            Err(err) => return err.as_i32(),
        };
        let Some(end) = sector.checked_add(u64::from(count)) else {
            return KernelError::InvalidArgument.as_i32();
        };
        if end > self.total_sectors {
            return KernelError::InvalidArgument.as_i32();
        }
        let controllers = ATA_CONTROLLERS.lock();
        let Some(controller) = controllers.first() else {
            return KernelError::Io.as_i32();
        };
        match controller.write_sectors(self.drive, sector, count, buf) {
            Ok(()) => 0,
            Err(_) => KernelError::Io.as_i32(),
        }
    }

    fn blk_is_present(&self) -> bool {
        let controllers = ATA_CONTROLLERS.lock();
        controllers
            .first()
            .is_some_and(|controller| controller.disk_present(self.drive))
    }

    fn blk_flush(&mut self) -> i32 {
        let controllers = ATA_CONTROLLERS.lock();
        let Some(controller) = controllers.first() else {
            return KernelError::Io.as_i32();
        };
        match controller.flush(self.drive) {
            Ok(()) => 0,
            Err(_) => KernelError::Io.as_i32(),
        }
    }

    fn blk_total_sectors(&self) -> u64 {
        self.total_sectors
    }

    fn blk_is_rotational(&self) -> bool {
        self.rotational
    }
}

/// 校验 ATA 批量缓冲区长度并返回扇区数.
fn ata_batch_count(len: usize) -> Result<u16, KernelError> {
    if len == 0 || !len.is_multiple_of(SECTOR_SIZE) {
        return Err(KernelError::InvalidArgument);
    }
    let count = len / SECTOR_SIZE;
    let max = usize::from(ATA_MAX_SECTORS_PER_CMD);
    if count > max {
        return Err(KernelError::InvalidArgument);
    }
    Ok(crate::functions::intcast::low_u16_from_usize(count))
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_constants() {
        assert_eq!(ATA_PRIMARY_IO, 0x1F0);
        assert_eq!(ATA_SECONDARY_IO, 0x170);
        assert_eq!(SECTOR_SIZE, 512);
        assert_eq!(WORDS_PER_SECTOR, 256);
        assert_eq!(MAX_ATA_DEVICES, 4);
        assert_eq!(ATA_MAX_SECTORS_PER_CMD, 128);
    }

    #[test]
    fn test_device_default_state() {
        let device = AtaDevice::default();
        assert!(!device.present);
        assert!(device.is_master);
        assert_eq!(device.channel, 0);
        assert_eq!(device.total_sectors, 0);
        assert!(!device.lba48);
    }

    #[test]
    fn test_controller_creation() {
        let controller = AtaController::new().expect("IoPort 构造应成功");
        assert!(!controller.primary_present);
        assert!(!controller.secondary_present);
        assert_eq!(controller.detected_device_count(), 0);
        assert!(!controller.is_initialized());
    }

    #[test]
    fn test_disk_present_bounds() {
        let controller = AtaController::new().expect("IoPort 构造应成功");

        // 未初始化时所有设备都不存在
        assert!(!controller.disk_present(0));
        assert!(!controller.disk_present(3));

        // 超出范围应该返回 false
        assert!(!controller.disk_present(4));
        assert!(!controller.disk_present(255));
        assert_eq!(controller.total_sectors(4), 0);
    }

    #[test]
    fn test_identify_capacity() {
        // LBA48 支持: word 100-103 拼 48 位, word100 为最低 16 位
        let mut words = [0u16; WORDS_PER_SECTOR];
        words[83] = 1 << 10;
        words[100] = 0x1234;
        words[101] = 0x5678;
        words[102] = 0x0001;
        words[103] = 0x0002;
        assert!(identify_lba48_supported(&words));
        assert_eq!(identify_capacity(&words, true), 0x0002_0001_5678_1234);

        // 未声明 LBA48 时只信 LBA28 (word 60-61), 不把 word 100-103 当容量
        let mut words = [0u16; WORDS_PER_SECTOR];
        words[60] = 0x0000;
        words[61] = 0x0020;
        words[100] = 0xFFFF;
        words[103] = 0xFFFF;
        assert!(!identify_lba48_supported(&words));
        assert_eq!(identify_capacity(&words, false), 0x0020_0000);

        // LBA48 声明但容量字为 0 时回落 LBA28
        let mut words = [0u16; WORDS_PER_SECTOR];
        words[83] = 1 << 10;
        words[60] = 0x0000;
        words[61] = 0x1000;
        assert_eq!(identify_capacity(&words, true), 0x1000_0000);
    }

    #[test]
    fn test_identify_rotational_word() {
        let mut words = [0u16; WORDS_PER_SECTOR];
        assert!(
            identify_rotation(&words) == AtaRotation::Rotational,
            "word 217 未报告时按机械盘保守处理"
        );
        words[216] = 1;
        assert_eq!(
            identify_rotation(&words),
            AtaRotation::NonRotational,
            "word 217 == 1 表示非旋转介质"
        );
        words[216] = 7200;
        assert_eq!(
            identify_rotation(&words),
            AtaRotation::Rotational,
            "转速值表示旋转介质"
        );
    }

    #[test]
    fn test_lba48_high_bytes() {
        assert_eq!(lba48_high_bytes(0x0000_0123_4567_89AB), [0x45, 0x23, 0x01]);
        assert_eq!(lba48_high_bytes(0x0000_FFFF_FFFF_FFFF), [0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn test_lba_command_boundary() {
        assert_eq!(
            read_command(LBA28_SECTOR_LIMIT - 1, 1),
            ATA_CMD_READ_SECTORS
        );
        assert_eq!(
            read_command(LBA28_SECTOR_LIMIT, 1),
            ATA_CMD_READ_SECTORS_EXT
        );
        assert_eq!(
            read_command(LBA28_SECTOR_LIMIT - 1, 2),
            ATA_CMD_READ_SECTORS_EXT,
            "跨 2^28 边界的批量读必须切 LBA48"
        );
        assert_eq!(
            write_command(LBA28_SECTOR_LIMIT - 1, 1),
            ATA_CMD_WRITE_SECTORS
        );
        assert_eq!(
            write_command(LBA28_SECTOR_LIMIT, 1),
            ATA_CMD_WRITE_SECTORS_EXT
        );
        assert_eq!(
            write_command(LBA28_SECTOR_LIMIT - 1, 2),
            ATA_CMD_WRITE_SECTORS_EXT,
            "跨 2^28 边界的批量写必须切 LBA48"
        );
    }

    #[test]
    fn test_device_for_io_rejects_lba28_overflow_without_lba48() {
        let mut controller = AtaController::new().expect("IoPort 构造应成功");
        controller.devices[0] = AtaDevice {
            present: true,
            is_master: true,
            channel: 0,
            total_sectors: LBA28_SECTOR_LIMIT + 1,
            lba48: false,
            rotation: AtaRotation::Rotational,
        };

        // 容量内但超过 LBA28 寻址范围: 无 LBA48 必须拒绝, 不能回绕
        assert!(
            controller.device_for_io(0, LBA28_SECTOR_LIMIT, 1).is_err(),
            "无 LBA48 时 2^28 扇区必须拒绝"
        );
        assert!(
            controller
                .device_for_io(0, LBA28_SECTOR_LIMIT - 1, 1)
                .is_ok()
        );
        assert!(
            controller
                .device_for_io(0, LBA28_SECTOR_LIMIT - 1, 2)
                .is_err(),
            "无 LBA48 时跨 2^28 边界的批量访问必须拒绝"
        );

        // 有 LBA48 时同一地址合法
        controller.devices[0].lba48 = true;
        assert!(
            controller
                .device_for_io(0, LBA28_SECTOR_LIMIT - 1, 2)
                .is_ok()
        );
        assert!(controller.device_for_io(0, LBA28_SECTOR_LIMIT, 1).is_ok());

        // 越过总容量仍拒绝
        assert!(
            controller
                .device_for_io(0, LBA28_SECTOR_LIMIT + 1, 1)
                .is_err(),
            "越过 total_sectors 必须拒绝"
        );
        assert!(
            controller.device_for_io(0, 0, 0).is_err(),
            "零扇区请求必须拒绝"
        );
        assert!(
            controller
                .device_for_io(0, 0, ATA_MAX_SECTORS_PER_CMD + 1)
                .is_err(),
            "超过单次 PIO 上限必须拒绝"
        );
    }

    #[test]
    fn test_ata_batch_count_contract() {
        assert_eq!(ata_batch_count(512), Ok(1));
        assert_eq!(ata_batch_count(512 * 2), Ok(2));
        assert_eq!(
            ata_batch_count(usize::from(ATA_MAX_SECTORS_PER_CMD) * 512),
            Ok(ATA_MAX_SECTORS_PER_CMD)
        );
        assert_eq!(ata_batch_count(0), Err(KernelError::InvalidArgument));
        assert_eq!(ata_batch_count(513), Err(KernelError::InvalidArgument));
        assert_eq!(
            ata_batch_count((usize::from(ATA_MAX_SECTORS_PER_CMD) + 1) * 512),
            Err(KernelError::InvalidArgument)
        );
    }

    #[test]
    fn test_block_device_absent_controller() {
        // 注册表为空时适配器构造应返回 None (不 panic)
        assert!(AtaBlockDevice::new(0).is_none());
    }

    #[test]
    fn test_valid_sector_buf_contract() {
        assert!(valid_sector_buf(512));
        assert!(valid_sector_buf(1024));
        assert!(!valid_sector_buf(0));
        assert!(!valid_sector_buf(256));
        assert!(!valid_sector_buf(513));
    }
}
