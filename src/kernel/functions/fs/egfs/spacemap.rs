#![deny(unsafe_code)]
#![deny(missing_docs)]
//! 持久化 spacemap: 将每个 vdev 的 metaslab 空闲位图按双槽快照写入保留区.
//!
//! 保留区位于 vdev 标签区之后、首个 metaslab 之前, 不参与块分配, 因此写入
//! spacemap 本身不会再改变位图. 每个槽带递增 `seq` 与 Fletcher4 校验和; 挂载时
//! 选择 `txg` 不大于 uberblock 且 `(txg, seq)` 最大的有效槽.

use crate::functions::fs::egfs::bp::EgfsCksumType;
use crate::functions::fs::egfs::checksum::EgfsChecksum;
use crate::functions::fs::egfs::metaslab::{EgfsMetaslab, HV_MS_BLOCK_SIZE};
use crate::functions::fs::egfs::spa::{HV_POOL_METASLAB_SIZE, HV_VDEV_LABEL_SIZE};
use alloc::vec;
use alloc::vec::Vec;

/// spacemap 槽魔数 (小端 "ESM1").
pub const HV_SPACEMAP_MAGIC: u32 = 0x314D_5345;
/// spacemap 槽格式版本.
pub const HV_SPACEMAP_VERSION: u16 = 1;
/// 单个槽的固定头部字节数.
pub const HV_SPACEMAP_HEADER_BYTES: usize = 128;
/// 头部内校验和字段偏移.
pub const HV_SPACEMAP_CHECKSUM_OFF: usize = 48;
/// 单条 metaslab 记录固定头部字节数.
pub const HV_SPACEMAP_RECORD_HEADER_BYTES: usize = 32;
/// 每个 vdev 保留的 spacemap 槽位数 (双槽原子切换).
pub const HV_SPACEMAP_SLOTS: u64 = 2;

/// 单个 vdev 的 spacemap 保留区布局.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgfsSpacemapLayout {
    /// 第一个槽在 vdev 内的字节偏移.
    pub area_offset: u64,
    /// 单个槽的字节数 (4 KiB 对齐, 等于扇区整数倍).
    pub slot_bytes: u64,
    /// 首个 metaslab 的起始字节偏移.
    pub metaslab_start: u64,
}

/// 根据 vdev 容量推导 spacemap 保留区布局; 容量不足以容纳保留区时返回 `None`.
#[must_use]
pub fn spacemap_layout(asize: u64) -> Option<EgfsSpacemapLayout> {
    let usable = asize.checked_sub(HV_VDEV_LABEL_SIZE)?;
    if usable == 0 {
        return None;
    }
    let max_ms = usize::try_from(usable.div_ceil(HV_POOL_METASLAB_SIZE)).ok()?;
    let max_blocks = usize::try_from(HV_POOL_METASLAB_SIZE / HV_MS_BLOCK_SIZE).ok()?;
    let max_words = max_blocks.div_ceil(64);
    let max_record = HV_SPACEMAP_RECORD_HEADER_BYTES.checked_add(max_words.checked_mul(8)?)?;
    let raw_slot = HV_SPACEMAP_HEADER_BYTES.checked_add(max_ms.checked_mul(max_record)?)?;
    let slot_bytes = align_up_4k(raw_slot as u64)?;
    let reserve = slot_bytes.checked_mul(HV_SPACEMAP_SLOTS)?;
    let metaslab_start = HV_VDEV_LABEL_SIZE.checked_add(reserve)?;
    if metaslab_start >= asize {
        return None;
    }
    Some(EgfsSpacemapLayout {
        area_offset: HV_VDEV_LABEL_SIZE,
        slot_bytes,
        metaslab_start,
    })
}

fn align_up_4k(value: u64) -> Option<u64> {
    let aligned = value.checked_add(4095)? & !4095u64;
    (aligned >= value).then_some(aligned)
}

/// 单条 metaslab 位图记录.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpacemapRecord {
    /// 所属 vdev 编号.
    pub vdev_id: u16,
    /// metaslab 起始字节偏移.
    pub start: u64,
    /// metaslab 字节数.
    pub size: u64,
    /// 位图覆盖的块数.
    pub max_block: u32,
    /// 位图字数组 (1 表示空闲).
    pub bitmap: Vec<u64>,
}

/// 解码后的 spacemap 快照.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgfsSpacemapSnapshot {
    /// 所属事务组.
    pub txg: u64,
    /// 同一 txg 内的写入序号 (提交后回收写使 seq 更大).
    pub seq: u64,
    /// 池 GUID.
    pub pool_guid: u64,
    /// vdev 编号.
    pub vdev_id: u16,
    /// 该 vdev 的 metaslab 记录.
    pub records: Vec<SpacemapRecord>,
}

/// 从 metaslab 列表提取指定 vdev 的持久化记录.
#[must_use]
pub fn collect_records(metaslabs: &[EgfsMetaslab], vdev_id: u16) -> Vec<SpacemapRecord> {
    metaslabs
        .iter()
        .filter(|ms| ms.vdev_id == vdev_id)
        .map(|ms| SpacemapRecord {
            vdev_id: ms.vdev_id,
            start: ms.start,
            size: ms.size,
            max_block: ms.max_block,
            bitmap: ms.bitmap.clone(),
        })
        .collect()
}

/// 编码一个 vdev 的 spacemap 槽; 容量不足或字段溢出返回 `None`.
#[must_use]
pub fn encode_spacemap(
    vdev_id: u16,
    pool_guid: u64,
    txg: u64,
    seq: u64,
    records: &[SpacemapRecord],
    slot_bytes: usize,
) -> Option<Vec<u8>> {
    if slot_bytes < HV_SPACEMAP_HEADER_BYTES
        || !slot_bytes.is_multiple_of(512)
        || records.len() > u32::MAX as usize
    {
        return None;
    }
    let mut payload = Vec::new();
    for record in records {
        let bitmap_bytes = record.bitmap.len().checked_mul(8)?;
        let bitmap_len = u32::try_from(bitmap_bytes).ok()?;
        if record.vdev_id != vdev_id {
            return None;
        }
        let rec_len = HV_SPACEMAP_RECORD_HEADER_BYTES.checked_add(bitmap_bytes)?;
        if HV_SPACEMAP_HEADER_BYTES
            .checked_add(payload.len())?
            .checked_add(rec_len)?
            > slot_bytes
        {
            return None;
        }
        payload.extend_from_slice(&record.vdev_id.to_le_bytes());
        payload.extend_from_slice(&0u16.to_le_bytes());
        payload.extend_from_slice(&record.start.to_le_bytes());
        payload.extend_from_slice(&record.size.to_le_bytes());
        payload.extend_from_slice(&record.max_block.to_le_bytes());
        payload.extend_from_slice(&bitmap_len.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        for word in &record.bitmap {
            payload.extend_from_slice(&word.to_le_bytes());
        }
    }
    let payload_len = u32::try_from(payload.len()).ok()?;
    let total_len = HV_SPACEMAP_HEADER_BYTES.checked_add(payload.len())?;
    if total_len > slot_bytes {
        return None;
    }
    let mut slot = vec![0u8; slot_bytes];
    slot[0..4].copy_from_slice(&HV_SPACEMAP_MAGIC.to_le_bytes());
    slot[4..6].copy_from_slice(&HV_SPACEMAP_VERSION.to_le_bytes());
    slot[6..8].copy_from_slice(&u16::try_from(HV_SPACEMAP_HEADER_BYTES).ok()?.to_le_bytes());
    slot[8..16].copy_from_slice(&txg.to_le_bytes());
    slot[16..24].copy_from_slice(&seq.to_le_bytes());
    slot[24..32].copy_from_slice(&pool_guid.to_le_bytes());
    slot[32..34].copy_from_slice(&vdev_id.to_le_bytes());
    slot[36..40].copy_from_slice(&u32::try_from(records.len()).ok()?.to_le_bytes());
    slot[40..44].copy_from_slice(&payload_len.to_le_bytes());
    slot[HV_SPACEMAP_HEADER_BYTES..total_len].copy_from_slice(&payload);
    let checksum = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &slot[..total_len]);
    slot[HV_SPACEMAP_CHECKSUM_OFF..HV_SPACEMAP_CHECKSUM_OFF + 32]
        .copy_from_slice(&checksum.value.map(u64::to_le_bytes).concat());
    Some(slot)
}

/// 解码并校验一个 spacemap 槽; 魔数/版本/长度/校验和非法返回 `None`.
#[must_use]
pub fn decode_spacemap(slot: &[u8]) -> Option<EgfsSpacemapSnapshot> {
    if slot.len() < HV_SPACEMAP_HEADER_BYTES {
        return None;
    }
    let magic = u32::from_le_bytes(slot[0..4].try_into().ok()?);
    let version = u16::from_le_bytes(slot[4..6].try_into().ok()?);
    let header_bytes = usize::from(u16::from_le_bytes(slot[6..8].try_into().ok()?));
    if magic != HV_SPACEMAP_MAGIC
        || version != HV_SPACEMAP_VERSION
        || header_bytes != HV_SPACEMAP_HEADER_BYTES
    {
        return None;
    }
    let txg = u64::from_le_bytes(slot[8..16].try_into().ok()?);
    let seq = u64::from_le_bytes(slot[16..24].try_into().ok()?);
    let pool_guid = u64::from_le_bytes(slot[24..32].try_into().ok()?);
    let vdev_id = u16::from_le_bytes(slot[32..34].try_into().ok()?);
    let ms_count = u32::from_le_bytes(slot[36..40].try_into().ok()?) as usize;
    let payload_len = usize::try_from(u32::from_le_bytes(slot[40..44].try_into().ok()?)).ok()?;
    let total_len = HV_SPACEMAP_HEADER_BYTES.checked_add(payload_len)?;
    if total_len > slot.len() || ms_count > 1_000_000 {
        return None;
    }
    let mut check_buf = slot[..total_len].to_vec();
    let stored = &slot[HV_SPACEMAP_CHECKSUM_OFF..HV_SPACEMAP_CHECKSUM_OFF + 32];
    check_buf[HV_SPACEMAP_CHECKSUM_OFF..HV_SPACEMAP_CHECKSUM_OFF + 32].fill(0);
    let computed = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &check_buf);
    if computed.value.map(u64::to_le_bytes).concat().as_slice() != stored {
        return None;
    }
    let mut records = Vec::with_capacity(ms_count.min(64));
    let mut off = HV_SPACEMAP_HEADER_BYTES;
    for _ in 0..ms_count {
        if off.checked_add(HV_SPACEMAP_RECORD_HEADER_BYTES)? > total_len {
            return None;
        }
        let rec_vdev = u16::from_le_bytes(slot[off..off + 2].try_into().ok()?);
        let start = u64::from_le_bytes(slot[off + 4..off + 12].try_into().ok()?);
        let size = u64::from_le_bytes(slot[off + 12..off + 20].try_into().ok()?);
        let max_block = u32::from_le_bytes(slot[off + 20..off + 24].try_into().ok()?);
        let bitmap_bytes = usize::try_from(u32::from_le_bytes(
            slot[off + 24..off + 28].try_into().ok()?,
        ))
        .ok()?;
        if !bitmap_bytes.is_multiple_of(8) || rec_vdev != vdev_id {
            return None;
        }
        off += HV_SPACEMAP_RECORD_HEADER_BYTES;
        let end = off.checked_add(bitmap_bytes)?;
        if end > total_len {
            return None;
        }
        let mut bitmap = Vec::with_capacity(bitmap_bytes / 8);
        for chunk in slot[off..end].as_chunks::<8>().0 {
            bitmap.push(u64::from_le_bytes(*chunk));
        }
        off = end;
        records.push(SpacemapRecord {
            vdev_id: rec_vdev,
            start,
            size,
            max_block,
            bitmap,
        });
    }
    if off != total_len {
        return None;
    }
    Some(EgfsSpacemapSnapshot {
        txg,
        seq,
        pool_guid,
        vdev_id,
        records,
    })
}

const _: () = assert!(HV_SPACEMAP_CHECKSUM_OFF + 32 < HV_SPACEMAP_HEADER_BYTES);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_spacemap_layout_reserves_area_before_metaslabs() {
        let layout = spacemap_layout(16 * 1024 * 1024).expect("16MiB 应可布局");
        assert!(layout.area_offset >= HV_VDEV_LABEL_SIZE);
        assert!(layout.slot_bytes >= 512 && layout.slot_bytes.is_multiple_of(4096));
        assert!(
            layout.metaslab_start >= layout.area_offset + layout.slot_bytes * HV_SPACEMAP_SLOTS
        );
    }

    #[test]
    fn test_spacemap_roundtrip_and_corruption() {
        let layout = spacemap_layout(16 * 1024 * 1024).expect("布局失败");
        let slot_bytes = usize::try_from(layout.slot_bytes).expect("slot 长度应收窄");
        let record = SpacemapRecord {
            vdev_id: 0,
            start: layout.metaslab_start,
            size: 1024 * 1024,
            max_block: 256,
            bitmap: vec![0x0F0F_0F0F_FFFF_FFFF; 4],
        };
        let mut encoded =
            encode_spacemap(0, 0xABCD, 7, 3, &[record.clone()], slot_bytes).expect("编码失败");
        let decoded = decode_spacemap(&encoded).expect("解码失败");
        assert_eq!(decoded.txg, 7);
        assert_eq!(decoded.seq, 3);
        assert_eq!(decoded.pool_guid, 0xABCD);
        assert_eq!(decoded.records, vec![record]);
        encoded[100] ^= 0x5A;
        assert!(decode_spacemap(&encoded).is_none(), "篡改载荷后校验应失败");
        assert!(decode_spacemap(&encoded[..64]).is_none(), "截断槽应拒绝");
    }
}
