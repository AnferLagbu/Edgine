//! 模块 `block_io`。

use super::registry::{EGDF_DEVICES, egdf_count_by_proto, lookup_block_handle};
use super::{
    Arc, BLOCK_SECTOR_SIZE, BlockHandle, DeviceState, EGDFProto, KernelError, KernelResult, Vec,
};

/// 把批量入口的 "缺少句柄" 映射为旧语义的 `Io` (其余错误原样保留).
pub(super) fn lookup_block_handle_for_batch(drive: u8) -> KernelResult<Arc<BlockHandle>> {
    lookup_block_handle(drive).map_err(|error| {
        if error == KernelError::NotSupported {
            KernelError::Io
        } else {
            error
        }
    })
}

/// 通过 EGDF 读取块设备单个扇区.
///
/// `drive` 是设备在 `EGDF_DEVICES` 中的索引。仅对 `EGDFProto::Block`
/// 且携带块设备句柄的条目有效。`buf` 长度必须恰好为 512 字节; 多扇区
/// 读取使用 [`egdf_blk_read_sectors`]。
///
/// B-02 起同步块 I/O 可能睡眠等待队列轮次, 只能在进程上下文调用;
/// 中断上下文返回 `Busy` (不再在 `EGDF_DEVICES` 锁内直接做 I/O)。
///
/// 返回值遵循 POSIX 约定: `0` = 成功, `-errno` = 失败 (与
/// `privileged::error::KernelError` 对齐)。
pub fn egdf_blk_read(drive: u8, sector: u64, buf: &mut [u8]) -> i32 {
    if buf.len() != BLOCK_SECTOR_SIZE {
        return KernelError::InvalidArgument.as_i32();
    }
    let block = match lookup_block_handle(drive) {
        Ok(block) => block,
        Err(error) => return error.as_i32(),
    };
    block.read(sector, buf)
}

/// 通过 EGDF 写入块设备单个扇区.
///
/// 缓冲区契约同 [`egdf_blk_read`]: 长度必须恰好为 512 字节, 多扇区写入
/// 使用 [`egdf_blk_write_sectors`]。
#[must_use]
pub fn egdf_blk_write(drive: u8, sector: u64, buf: &[u8]) -> i32 {
    if buf.len() != BLOCK_SECTOR_SIZE {
        return KernelError::InvalidArgument.as_i32();
    }
    let block = match lookup_block_handle(drive) {
        Ok(block) => block,
        Err(error) => return error.as_i32(),
    };
    block.write(sector, buf)
}

/// 通过 EGDF 下发块设备持久化屏障.
///
/// 队列保证调用前已提交的写先完成, 且屏障完成前不放行其后提交的请求;
/// 是否真正下发设备 FLUSH 由 `BlockDevice::blk_flush` 决定.
#[must_use]
pub fn egdf_blk_flush(drive: u8) -> i32 {
    let block = match lookup_block_handle(drive) {
        Ok(block) => block,
        Err(error) => return error.as_i32(),
    };
    block.flush()
}

/// 通过 EGDF 连续读取多个扇区 (每扇区 512 字节)。
///
/// 查找句柄后立即释放 `EGDF_DEVICES` 锁, 再按 `BlockHandle::max_sectors()`
/// 分块提交请求并等待完成。设备在分块之间被墓碑化时, 后续块返回 `Busy`;
/// 已完成的块不会回滚, 与旧路径 "失败即停" 的可见前缀语义一致, 但不再
/// 保证整段读取在同一临界区内原子完成。
///
/// # Errors
/// `count` 为 0、`buf` 长度不是 512 的整数倍或不足以容纳 `count` 个扇区时
/// 返回 `InvalidArgument`; `drive` 越界 / 非块设备 / 缺少块设备实现时返回
/// `Io`; 设备处于非 `Ready` 状态 (已墓碑化) 或队列满时返回 `Busy`; 底层
/// 设备任一扇区读取失败时返回 `Io`。
pub fn egdf_blk_read_sectors(
    drive: u8,
    start: u64,
    count: u32,
    buf: &mut [u8],
) -> KernelResult<()> {
    let _ = checked_block_bytes(count, buf.len())?;
    if start.checked_add(u64::from(count)).is_none() {
        return Err(KernelError::InvalidArgument);
    }
    let block = lookup_block_handle_for_batch(drive)?;
    block.read_sectors(start, count, buf)
}

/// 通过 EGDF 连续写入多个扇区 (每扇区 512 字节)。
///
/// 语义与 [`egdf_blk_read_sectors`] 对称: 查找句柄后释放注册表锁, 再按
/// `BlockHandle::max_sectors()` 分块提交并等待。
///
/// # Errors
/// `count` 为 0、`buf` 长度不是 512 的整数倍或不足以提供 `count` 个扇区时
/// 返回 `InvalidArgument`; `drive` 越界 / 非块设备 / 缺少块设备实现时返回
/// `Io`; 设备处于非 `Ready` 状态 (已墓碑化) 或队列满时返回 `Busy`; 底层
/// 设备任一扇区写入失败时返回 `Io`。
pub fn egdf_blk_write_sectors(drive: u8, start: u64, count: u32, buf: &[u8]) -> KernelResult<()> {
    let _ = checked_block_bytes(count, buf.len())?;
    if start.checked_add(u64::from(count)).is_none() {
        return Err(KernelError::InvalidArgument);
    }
    let block = lookup_block_handle_for_batch(drive)?;
    block.write_sectors(start, count, buf)
}

/// 校验块请求的 `count` 与缓冲区长度, 返回请求字节数.
pub(super) fn checked_block_bytes(count: u32, buf_len: usize) -> KernelResult<usize> {
    if count == 0 || !buf_len.is_multiple_of(BLOCK_SECTOR_SIZE) {
        return Err(KernelError::InvalidArgument);
    }
    let bytes = (count as usize)
        .checked_mul(BLOCK_SECTOR_SIZE)
        .ok_or(KernelError::InvalidArgument)?;
    if buf_len < bytes {
        return Err(KernelError::InvalidArgument);
    }
    Ok(bytes)
}

/// 启动期块队列 QD 探针 (仅 `ahci-qd-probe` 诊断 feature).
///
/// 一次性向设备队列提交 `count` 个单扇区读, 由 runner 按硬件队列深度
/// 批量下发, 返回 `(提交数, 成功完成数)`. 仅用于 QEMU AHCI 腿取证;
/// 日常构建不编译.
#[cfg(feature = "ahci-qd-probe")]
#[must_use]
pub fn egdf_blk_qd_probe(drive: u8, count: u16) -> (u32, u32) {
    match lookup_block_handle_for_batch(drive) {
        Ok(block) => block.qd_probe(count),
        Err(_) => (0, 0),
    }
}

/// 通过 EGDF 检查块设备是否存在.
#[must_use]
pub fn egdf_blk_is_present(drive: u8) -> bool {
    let Ok(block) = lookup_block_handle(drive) else {
        return false;
    };
    block.is_present()
}

/// 通过 EGDF 获取块设备总扇区数.
#[must_use]
pub fn egdf_blk_total_sectors(drive: u8) -> u64 {
    match lookup_block_handle(drive) {
        Ok(block) => block.total_sectors(),
        Err(_) => 0,
    }
}

/// 获取指定块设备当前未完成请求数 (待执行 + 在飞).
///
/// 用于热插拔状态 ABI 的 `io_count`; 设备墓碑化后仍可读取在飞计数,
/// 直到 `Arc` 句柄最后一个调用方返回.
#[must_use]
pub fn egdf_blk_outstanding(drive: u8) -> u32 {
    let block = {
        let devices = EGDF_DEVICES.lock();
        let idx = drive as usize;
        if idx >= devices.len() || devices[idx].proto != EGDFProto::Block {
            return 0;
        }
        devices[idx].block.clone()
    };
    block.map_or(0, |block| block.outstanding())
}

/// 获取块设备名称
pub fn egdf_blk_name(drive: u8) -> Option<&'static str> {
    let devices = EGDF_DEVICES.lock();
    let idx = drive as usize;
    if idx >= devices.len() {
        return None;
    }
    if devices[idx].proto != EGDFProto::Block {
        return None;
    }
    Some(devices[idx].name)
}

/// 获取块设备综合信息 (name, `is_present`, `total_sectors`)
#[must_use]
pub fn egdf_blk_info(drive: u8) -> (&'static str, bool, u64) {
    let name = egdf_blk_name(drive).unwrap_or("unknown");
    let present = egdf_blk_is_present(drive);
    let sectors = egdf_blk_total_sectors(drive);
    (name, present, sectors)
}

/// 获取块设备数量
#[must_use]
pub fn egdf_blk_count() -> usize {
    egdf_count_by_proto(EGDFProto::Block)
}

/// 枚举所有块设备在 `EGDF_DEVICES` 中的索引 (含已墓碑化的设备)。
///
/// 用于向热插拔状态上报逐设备状态: `drive` 必须与 `egdf_blk_read/write`
/// 使用的索引一致, 因此按全局下标返回而非按块设备重新编号。
pub fn egdf_blk_drives() -> Vec<u8> {
    EGDF_DEVICES
        .lock()
        .iter()
        .enumerate()
        .filter(|(_, d)| d.proto == EGDFProto::Block)
        .map(|(i, _)| crate::privileged::glue::low_u8_from_usize(i))
        .collect()
}

/// 查询块设备是否已被墓碑化移除。
pub fn egdf_blk_is_removed(drive: u8) -> bool {
    let devices = EGDF_DEVICES.lock();
    let idx = drive as usize;
    if idx >= devices.len() {
        return false;
    }
    let dev = &devices[idx];
    dev.proto == EGDFProto::Block && dev.state == DeviceState::Removed
}

// ── 字符设备 I/O (统一入口) ──

/// 通过 EGDF 向第一个就绪字符设备写入字节
///
/// 遍历 `EGDF_DEVICES` 查找第一个 proto=Char+Ready 且携带 `CharOps` 的设备,
/// 通过其 write 函数指针输出数据。用于内核日志串口输出等。
pub fn egdf_char_write(data: &[u8]) {
    let devices = EGDF_DEVICES.lock();
    for dev in devices.iter() {
        if dev.proto != EGDFProto::Char {
            continue;
        }
        if dev.state != DeviceState::Ready {
            continue;
        }
        if let Some(ops) = dev.char_ops() {
            ops.write(dev.driver_data, data);
            return;
        }
    }
}
