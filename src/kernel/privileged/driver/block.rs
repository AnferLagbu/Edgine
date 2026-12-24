//! 块设备抽象层
//!
//! 提供统一的 `BlockDevice` trait, 由所有存储驱动 (ATA, AHCI, NVMe, virtio-blk) 实现.
//!
//! ## EGDF 统一架构
//!
//! EGDF 是唯一的设备驱动框架. 块设备通过 `proto_block::register_block_device`
//! 注册到 EGDF, EGFS 通过 `egdf_blk_read/write` 直接 I/O.
//!
//! `BlockDevice` trait 定义在 egdf (设备框架) 中, 本模块 re-export.
//! `hdd_*` 函数提供向后兼容的 EGDF 代理.

use alloc::vec::Vec;

use crate::privileged::egdf::block_queue::BlockHandle;

// ── BlockDevice Trait (定义在 egdf, 此处 re-export) ──

pub use crate::privileged::egdf::BlockDevice;

// ── EGFS bridge (EGDF 代理) ──
//
// 所有 hdd_* 函数现在委托给 EGDF 统一 I/O 路径。
// 这确保 EGFS 的所有块设备访问都经过 EGDF。

/// 从指定块设备读取一个扇区到缓冲区, 返回 0 表示成功
pub fn hdd_read_sector(drive: u8, sector: u64, buf: &mut [u8]) -> i32 {
    crate::privileged::egdf::egdf_blk_read(drive, sector, buf)
}

/// 向指定块设备写入一个扇区, 返回 0 表示成功
#[must_use]
pub fn hdd_write_sector(drive: u8, sector: u64, buf: &[u8]) -> i32 {
    crate::privileged::egdf::egdf_blk_write(drive, sector, buf)
}

/// 向指定块设备连续写入多个扇区, 返回 0 表示成功
///
/// `buf.len()` 必须是 512 的整数倍; 底层按设备单次请求上限分块提交。
#[must_use]
pub fn hdd_write_sectors(drive: u8, sector: u64, buf: &[u8]) -> i32 {
    if buf.is_empty() || !buf.len().is_multiple_of(512) {
        return crate::privileged::error::KernelError::InvalidArgument.as_i32();
    }
    let Ok(count) = u32::try_from(buf.len() / 512) else {
        return crate::privileged::error::KernelError::InvalidArgument.as_i32();
    };
    match crate::privileged::egdf::egdf_blk_write_sectors(drive, sector, count, buf) {
        Ok(()) => 0,
        Err(error) => error.as_i32(),
    }
}

/// 向指定块设备下发持久化屏障, 返回 0 表示成功
#[must_use]
pub fn hdd_flush(drive: u8) -> i32 {
    crate::privileged::egdf::egdf_blk_flush(drive)
}

/// 查询指定块设备是否在位
#[must_use]
pub fn hdd_is_present(drive: u8) -> bool {
    crate::privileged::egdf::egdf_blk_is_present(drive)
}

/// 查询指定块设备的总扇区数
#[must_use]
pub fn hdd_total_sectors(drive: u8) -> u64 {
    crate::privileged::egdf::egdf_blk_total_sectors(drive)
}

/// 查询指定块设备的名称; 设备不存在时返回 `None`
#[must_use]
pub fn block_device_name(drive: u8) -> Option<&'static str> {
    crate::privileged::egdf::egdf_blk_name(drive)
}

/// 查询指定块设备的 (名称, 是否在位, 总扇区数)
#[must_use]
pub fn block_device_info(drive: u8) -> (&'static str, bool, u64) {
    crate::privileged::egdf::egdf_blk_info(drive)
}

/// 查询当前已注册的块设备数量
#[must_use]
pub fn block_device_count() -> usize {
    crate::privileged::egdf::egdf_blk_count()
}

/// 列出所有块设备, 每项为 (设备索引, 名称, 总扇区数)
pub fn block_device_list() -> Vec<(usize, &'static str, u64)> {
    // 注册表锁内只克隆句柄/名称, 容量查询在锁外完成 (D9: 注册表锁不跨 I/O).
    let devices: Vec<(usize, &'static str, alloc::sync::Arc<BlockHandle>)> = {
        let devices = crate::privileged::egdf::EGDF_DEVICES.lock();
        devices
            .iter()
            .enumerate()
            .filter(|(_, d)| d.proto == crate::privileged::egdf::EGDFProto::Block)
            .filter_map(|(i, d)| d.block.clone().map(|block| (i, d.name, block)))
            .collect()
    };
    devices
        .into_iter()
        .map(|(i, name, block)| (i, name, block.total_sectors()))
        .collect()
}

/// 查询块设备状态 (热插拔 syscall ABI)。
///
/// 返回 `(present, removing, io_count)`:
/// - `present`: 该索引处存在 `Ready` 的块设备且硬件在位
/// - `removing`: 该索引处的块设备已被墓碑化移除
/// - `io_count`: 当前未完成请求数 (待执行 + 在飞); 队列空闲时为 0
#[must_use]
pub fn block_device_state(drive: u8) -> (bool, bool, u32) {
    let present = hdd_is_present(drive);
    let removing = crate::privileged::egdf::egdf_blk_is_removed(drive);
    let io_count = crate::privileged::egdf::egdf_blk_outstanding(drive);
    (present, removing, io_count)
}
