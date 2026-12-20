#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 元数据头部格式与版本/特性位校验.
//!
//! v1 使用旧 `HVM1` 头部；v2 使用 `HVM2` 固定长度头部，承载对象表、目录表、
//! xattr 表与快照表的根块指针，并通过 `feature_*` 与头部校验和约束兼容性判断.

use crate::functions::fs::egfs::bp::{EgfsBlockPointer, EgfsCksumType};
use crate::functions::fs::egfs::checksum::EgfsChecksum;
use crate::functions::fs::egfs::dataset::{HV_DS_MAX_DATASETS, HV_DS_MAX_NAME};
use alloc::vec::Vec;

/// v1 元数据魔力字.
pub const HV_META_MAGIC_V1: &[u8; 4] = b"HVM1";
/// v2 元数据魔力字.
pub const HV_META_MAGIC_V2: &[u8; 4] = b"HVM2";
/// 当前 v2 元数据格式版本.
pub const HV_META_VERSION_V2: u16 = 2;
/// 固定小端序标记 (端序诊断用).
pub const HV_META_ENDIAN_LITTLE: u32 = 0x0102_0304;
/// v2 固定头部字节数 (含五根块指针: 对象/目录/xattr/快照/克隆数据集).
pub const HV_META_HEADER_BYTES: usize = 656;

/// 当前实现支持的 compat 特性位 (无).
pub const HV_META_FEAT_COMPAT_SUPPORTED: u64 = 0;
/// 当前实现支持的 `ro_compat` 特性位 (无).
pub const HV_META_FEAT_RO_COMPAT_SUPPORTED: u64 = 0;
/// 当前实现支持的 incompat 特性位 (无).
pub const HV_META_FEAT_INCOMPAT_SUPPORTED: u64 = 0;

const OFF_VERSION: usize = 4;
const OFF_CKSUM_TYPE: usize = 6;
const OFF_ENDIAN: usize = 8;
const OFF_HEADER_CKSUM: usize = 12;
const OFF_OBJ_COUNT: usize = 16;
const OFF_ENTRY_COUNT: usize = 20;
const OFF_NEXT_OBJ_ID: usize = 24;
const OFF_OBJ_LEN: usize = 32;
const OFF_DIR_LEN: usize = 36;
const OFF_XATTR_LEN: usize = 40;
const OFF_SNAP_LEN: usize = 44;
const OFF_FEAT_COMPAT: usize = 48;
const OFF_FEAT_RO_COMPAT: usize = 56;
const OFF_FEAT_INCOMPAT: usize = 64;
const OFF_XATTR_COUNT: usize = 72;
const OFF_SNAP_COUNT: usize = 76;
const OFF_DS_COUNT: usize = 80;
const OFF_DS_LEN: usize = 84;
const OFF_OBJ_BP: usize = 96;
const OFF_DIR_BP: usize = OFF_OBJ_BP + EgfsBlockPointer::BYTES;
const OFF_XATTR_BP: usize = OFF_DIR_BP + EgfsBlockPointer::BYTES;
const OFF_SNAP_BP: usize = OFF_XATTR_BP + EgfsBlockPointer::BYTES;
const OFF_DS_BP: usize = OFF_SNAP_BP + EgfsBlockPointer::BYTES;

/// v2 元数据头部字段.
#[derive(Debug, Clone)]
pub struct EgfsMetadataHeaderV2 {
    /// 格式版本 (当前固定 2).
    pub format_version: u16,
    /// 校验和算法编号 (Fletcher4 = 2).
    pub checksum_type: u16,
    /// 端序诊断标记.
    pub endianness: u32,
    /// 头部校验和 (编码时自动计算).
    pub header_checksum: u32,
    /// 对象记录数量.
    pub obj_count: u32,
    /// 目录条目数量.
    pub entry_count: u32,
    /// 下一个待分配对象编号.
    pub next_obj_id: u64,
    /// 对象表流字节数.
    pub obj_len: u32,
    /// 目录表流字节数.
    pub dir_len: u32,
    /// xattr 表流字节数.
    pub xattr_len: u32,
    /// 快照表流字节数.
    pub snap_len: u32,
    /// 向后兼容特性位.
    pub feature_compat: u64,
    /// 只读兼容特性位.
    pub feature_ro_compat: u64,
    /// 不兼容特性位.
    pub feature_incompat: u64,
    /// xattr 条目数量.
    pub xattr_count: u32,
    /// 快照条目数量.
    pub snap_count: u32,
    /// 克隆数据集描述数量.
    pub dataset_count: u32,
    /// 克隆数据集表流字节数.
    pub dataset_len: u32,
    /// 对象表根块指针.
    pub obj_bp: EgfsBlockPointer,
    /// 目录表根块指针.
    pub dir_bp: EgfsBlockPointer,
    /// xattr 表根块指针.
    pub xattr_bp: EgfsBlockPointer,
    /// 快照表根块指针.
    pub snap_bp: EgfsBlockPointer,
    /// 克隆数据集表根块指针.
    pub dataset_bp: EgfsBlockPointer,
}

impl EgfsMetadataHeaderV2 {
    /// 构造带当前版本与端序标记的空 v2 头部.
    #[must_use]
    pub fn new() -> Self {
        Self {
            format_version: HV_META_VERSION_V2,
            checksum_type: EgfsCksumType::Fletcher4 as u16,
            endianness: HV_META_ENDIAN_LITTLE,
            header_checksum: 0,
            obj_count: 0,
            entry_count: 0,
            next_obj_id: 0,
            obj_len: 0,
            dir_len: 0,
            xattr_len: 0,
            snap_len: 0,
            feature_compat: HV_META_FEAT_COMPAT_SUPPORTED,
            feature_ro_compat: HV_META_FEAT_RO_COMPAT_SUPPORTED,
            feature_incompat: HV_META_FEAT_INCOMPAT_SUPPORTED,
            xattr_count: 0,
            snap_count: 0,
            dataset_count: 0,
            dataset_len: 0,
            obj_bp: EgfsBlockPointer::null(),
            dir_bp: EgfsBlockPointer::null(),
            xattr_bp: EgfsBlockPointer::null(),
            snap_bp: EgfsBlockPointer::null(),
            dataset_bp: EgfsBlockPointer::null(),
        }
    }

    /// 编码 v2 头部到 `buf` 起始的固定长度区域并写入校验和.
    #[must_use]
    pub fn encode_into(&self, buf: &mut [u8]) -> bool {
        if buf.len() < HV_META_HEADER_BYTES {
            return false;
        }
        buf[..HV_META_HEADER_BYTES].fill(0);
        buf[..4].copy_from_slice(HV_META_MAGIC_V2);
        let ok = put_u16(buf, OFF_VERSION, self.format_version)
            && put_u16(buf, OFF_CKSUM_TYPE, self.checksum_type)
            && put_u32(buf, OFF_ENDIAN, self.endianness)
            && put_u32(buf, OFF_OBJ_COUNT, self.obj_count)
            && put_u32(buf, OFF_ENTRY_COUNT, self.entry_count)
            && put_u64(buf, OFF_NEXT_OBJ_ID, self.next_obj_id)
            && put_u32(buf, OFF_OBJ_LEN, self.obj_len)
            && put_u32(buf, OFF_DIR_LEN, self.dir_len)
            && put_u32(buf, OFF_XATTR_LEN, self.xattr_len)
            && put_u32(buf, OFF_SNAP_LEN, self.snap_len)
            && put_u64(buf, OFF_FEAT_COMPAT, self.feature_compat)
            && put_u64(buf, OFF_FEAT_RO_COMPAT, self.feature_ro_compat)
            && put_u64(buf, OFF_FEAT_INCOMPAT, self.feature_incompat)
            && put_u32(buf, OFF_XATTR_COUNT, self.xattr_count)
            && put_u32(buf, OFF_SNAP_COUNT, self.snap_count)
            && put_u32(buf, OFF_DS_COUNT, self.dataset_count)
            && put_u32(buf, OFF_DS_LEN, self.dataset_len);
        if !ok {
            return false;
        }
        buf[OFF_OBJ_BP..OFF_DIR_BP].copy_from_slice(self.obj_bp.as_bytes());
        buf[OFF_DIR_BP..OFF_XATTR_BP].copy_from_slice(self.dir_bp.as_bytes());
        buf[OFF_XATTR_BP..OFF_SNAP_BP].copy_from_slice(self.xattr_bp.as_bytes());
        buf[OFF_SNAP_BP..OFF_DS_BP].copy_from_slice(self.snap_bp.as_bytes());
        buf[OFF_DS_BP..HV_META_HEADER_BYTES].copy_from_slice(self.dataset_bp.as_bytes());
        let checksum =
            EgfsChecksum::compute(EgfsCksumType::Fletcher4, &buf[..HV_META_HEADER_BYTES]);
        put_u32(
            buf,
            OFF_HEADER_CKSUM,
            crate::functions::intcast::low_u32_from_u64(checksum.value[0]),
        )
    }

    /// 从 `buf` 解析并校验 v2 头部; 格式、版本、端序、算法或校验和非法时返回 `None`.
    #[must_use]
    pub fn decode(buf: &[u8]) -> Option<Self> {
        if buf.len() < HV_META_HEADER_BYTES || &buf[..4] != HV_META_MAGIC_V2 {
            return None;
        }
        let format_version = get_u16(buf, OFF_VERSION)?;
        let checksum_type = get_u16(buf, OFF_CKSUM_TYPE)?;
        let endianness = get_u32(buf, OFF_ENDIAN)?;
        if format_version != HV_META_VERSION_V2
            || endianness != HV_META_ENDIAN_LITTLE
            || checksum_type != EgfsCksumType::Fletcher4 as u16
        {
            return None;
        }
        let header_checksum = get_u32(buf, OFF_HEADER_CKSUM)?;
        if !verify_header_checksum(buf, header_checksum) {
            return None;
        }
        let header = Self {
            format_version,
            checksum_type,
            endianness,
            header_checksum,
            obj_count: get_u32(buf, OFF_OBJ_COUNT)?,
            entry_count: get_u32(buf, OFF_ENTRY_COUNT)?,
            next_obj_id: get_u64(buf, OFF_NEXT_OBJ_ID)?,
            obj_len: get_u32(buf, OFF_OBJ_LEN)?,
            dir_len: get_u32(buf, OFF_DIR_LEN)?,
            xattr_len: get_u32(buf, OFF_XATTR_LEN)?,
            snap_len: get_u32(buf, OFF_SNAP_LEN)?,
            feature_compat: get_u64(buf, OFF_FEAT_COMPAT)?,
            feature_ro_compat: get_u64(buf, OFF_FEAT_RO_COMPAT)?,
            feature_incompat: get_u64(buf, OFF_FEAT_INCOMPAT)?,
            xattr_count: get_u32(buf, OFF_XATTR_COUNT)?,
            snap_count: get_u32(buf, OFF_SNAP_COUNT)?,
            dataset_count: get_u32(buf, OFF_DS_COUNT)?,
            dataset_len: get_u32(buf, OFF_DS_LEN)?,
            obj_bp: EgfsBlockPointer::from_bytes(&buf[OFF_OBJ_BP..OFF_DIR_BP])?,
            dir_bp: EgfsBlockPointer::from_bytes(&buf[OFF_DIR_BP..OFF_XATTR_BP])?,
            xattr_bp: EgfsBlockPointer::from_bytes(&buf[OFF_XATTR_BP..OFF_SNAP_BP])?,
            snap_bp: EgfsBlockPointer::from_bytes(&buf[OFF_SNAP_BP..OFF_DS_BP])?,
            dataset_bp: EgfsBlockPointer::from_bytes(&buf[OFF_DS_BP..HV_META_HEADER_BYTES])?,
        };
        Some(header)
    }

    /// 是否包含当前实现不支持的 incompat 特性位.
    #[must_use]
    pub fn has_unknown_incompat(&self) -> bool {
        (self.feature_incompat & !HV_META_FEAT_INCOMPAT_SUPPORTED) != 0
    }

    /// 是否应因未知 `ro_compat` 特性位而以只读方式挂载.
    #[must_use]
    pub fn needs_read_only_mount(&self) -> bool {
        (self.feature_ro_compat & !HV_META_FEAT_RO_COMPAT_SUPPORTED) != 0
    }
}

impl Default for EgfsMetadataHeaderV2 {
    fn default() -> Self {
        Self::new()
    }
}

/// 克隆数据集表编码魔力字.
pub const HV_DS_TABLE_MAGIC: &[u8; 4] = b"EDST";
/// 克隆数据集表编码版本.
pub const HV_DS_TABLE_VERSION: u32 = 1;
/// 克隆数据集表头部字节数.
pub const HV_DS_TABLE_HEADER_BYTES: usize = 24;
/// 单条克隆数据集记录字节数.
pub const HV_DS_RECORD_BYTES: usize = 288;

/// 克隆数据集持久化记录 (源数据集的根元数据由单独 `root_bp` 表达).
#[derive(Debug, Clone)]
pub struct EgfsCloneDatasetRecord {
    /// 数据集编号 (非 0).
    pub ds_id: u64,
    /// 数据集名 (NUL 填充, 最长 127 字节).
    pub name: [u8; HV_DS_MAX_NAME],
    /// 数据集根元数据块指针.
    pub root_bp: EgfsBlockPointer,
    /// 克隆来源快照 ID (0 表示非克隆).
    pub origin_snap: u64,
    /// 出生事务组号.
    pub birth_txg: u64,
    /// 创建时统计的已用空间.
    pub used_space: u64,
    /// 是否允许写入.
    pub writeable: bool,
}

impl EgfsCloneDatasetRecord {
    /// 以 UTF-8 返回数据集名 (非法编码返回空串).
    #[must_use]
    pub fn get_name(&self) -> &str {
        let end = self
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(HV_DS_MAX_NAME);
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}

/// 编码克隆数据集表为可落盘字节流.
#[must_use]
pub fn encode_clone_datasets(records: &[EgfsCloneDatasetRecord]) -> Option<Vec<u8>> {
    if records.len() >= HV_DS_MAX_DATASETS {
        return None;
    }
    let count = u32::try_from(records.len()).ok()?;
    let total =
        HV_DS_TABLE_HEADER_BYTES.checked_add(records.len().checked_mul(HV_DS_RECORD_BYTES)?)?;
    let mut buf = Vec::with_capacity(total);
    buf.extend_from_slice(HV_DS_TABLE_MAGIC);
    buf.extend_from_slice(&HV_DS_TABLE_VERSION.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&[0u8; 8]);
    buf.extend_from_slice(&[0u8; 4]);
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &buf[..20]);
    buf[20..24]
        .copy_from_slice(&crate::functions::intcast::low_u32_from_u64(ck.value[0]).to_le_bytes());
    for record in records {
        let start = buf.len();
        buf.extend_from_slice(&record.ds_id.to_le_bytes());
        buf.extend_from_slice(&record.name);
        buf.extend_from_slice(record.root_bp.as_bytes());
        buf.extend_from_slice(&record.origin_snap.to_le_bytes());
        buf.extend_from_slice(&record.birth_txg.to_le_bytes());
        buf.extend_from_slice(&record.used_space.to_le_bytes());
        buf.extend_from_slice(&u32::from(record.writeable).to_le_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &buf[start..]);
        buf.extend_from_slice(
            &crate::functions::intcast::low_u32_from_u64(ck.value[0]).to_le_bytes(),
        );
        buf.extend_from_slice(&[0u8; 4]);
        if buf.len() - start != HV_DS_RECORD_BYTES {
            return None;
        }
    }
    Some(buf)
}

/// 解码克隆数据集表; 魔力/版本/校验和/记录字段非法返回 `None`.
#[must_use]
pub fn decode_clone_datasets(bytes: &[u8]) -> Option<Vec<EgfsCloneDatasetRecord>> {
    if bytes.len() < HV_DS_TABLE_HEADER_BYTES || &bytes[..4] != HV_DS_TABLE_MAGIC {
        return None;
    }
    if get_u32(bytes, 4)? != HV_DS_TABLE_VERSION {
        return None;
    }
    let count = usize::try_from(get_u32(bytes, 8)?).ok()?;
    if count >= HV_DS_MAX_DATASETS {
        return None;
    }
    let expected_len =
        HV_DS_TABLE_HEADER_BYTES.checked_add(count.checked_mul(HV_DS_RECORD_BYTES)?)?;
    if bytes.len() != expected_len {
        return None;
    }
    let mut head = [0u8; 20];
    head.copy_from_slice(&bytes[..20]);
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &head);
    if crate::functions::intcast::low_u32_from_u64(ck.value[0]) != get_u32(bytes, 20)? {
        return None;
    }
    let mut records = Vec::with_capacity(count);
    let mut off = HV_DS_TABLE_HEADER_BYTES;
    for _ in 0..count {
        let rec = &bytes[off..off + HV_DS_RECORD_BYTES];
        let expected = get_u32(rec, 280)?;
        let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &rec[..280]);
        if crate::functions::intcast::low_u32_from_u64(ck.value[0]) != expected {
            return None;
        }
        if rec[284..288].iter().any(|&b| b != 0) {
            return None;
        }
        let ds_id = get_u64(rec, 0)?;
        if ds_id == 0
            || records
                .iter()
                .any(|r: &EgfsCloneDatasetRecord| r.ds_id == ds_id)
        {
            return None;
        }
        let mut name = [0u8; HV_DS_MAX_NAME];
        name.copy_from_slice(&rec[8..8 + HV_DS_MAX_NAME]);
        let end = name.iter().position(|&b| b == 0).unwrap_or(HV_DS_MAX_NAME);
        core::str::from_utf8(&name[..end]).ok()?;
        if name[end..].iter().any(|&b| b != 0) {
            return None;
        }
        let bp_start = 8 + HV_DS_MAX_NAME;
        let root_bp =
            EgfsBlockPointer::from_bytes(&rec[bp_start..bp_start + EgfsBlockPointer::BYTES])?;
        if root_bp.is_null() {
            return None;
        }
        let field = bp_start + EgfsBlockPointer::BYTES;
        let origin_snap = get_u64(rec, field)?;
        let birth_txg = get_u64(rec, field + 8)?;
        let used_space = get_u64(rec, field + 16)?;
        let flags = get_u32(rec, field + 24)?;
        if flags & !1 != 0 {
            return None;
        }
        records.push(EgfsCloneDatasetRecord {
            ds_id,
            name,
            root_bp,
            origin_snap,
            birth_txg,
            used_space,
            writeable: flags & 1 != 0,
        });
        off += HV_DS_RECORD_BYTES;
    }
    Some(records)
}

fn verify_header_checksum(buf: &[u8], expected: u32) -> bool {
    let mut copy = [0u8; HV_META_HEADER_BYTES];
    copy.copy_from_slice(&buf[..HV_META_HEADER_BYTES]);
    copy[OFF_HEADER_CKSUM..OFF_HEADER_CKSUM + 4].fill(0);
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &copy);
    crate::functions::intcast::low_u32_from_u64(ck.value[0]) == expected
}

fn put_u16(buf: &mut [u8], off: usize, v: u16) -> bool {
    if off + 2 > buf.len() {
        return false;
    }
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    true
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) -> bool {
    if off + 4 > buf.len() {
        return false;
    }
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    true
}

fn put_u64(buf: &mut [u8], off: usize, v: u64) -> bool {
    if off + 8 > buf.len() {
        return false;
    }
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    true
}

fn get_u16(buf: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(buf.get(off..off + 2)?.try_into().ok()?))
}

fn get_u32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn get_u64(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_header_roundtrip_and_feature_policy() {
        let mut header = EgfsMetadataHeaderV2::new();
        header.obj_count = 7;
        header.next_obj_id = 99;
        header.feature_compat = 0x10;
        let mut buf = [0u8; HV_META_HEADER_BYTES];
        assert!(header.encode_into(&mut buf));
        let decoded = EgfsMetadataHeaderV2::decode(&buf).expect("v2 头部应可解析");
        assert_eq!(decoded.obj_count, 7);
        assert_eq!(decoded.next_obj_id, 99);
        assert!(!decoded.has_unknown_incompat());
        assert!(!decoded.needs_read_only_mount());

        header.feature_incompat = 1;
        assert!(header.encode_into(&mut buf));
        assert!(
            EgfsMetadataHeaderV2::decode(&buf)
                .expect("未知 incompat 仍应解码给挂载策略判断")
                .has_unknown_incompat()
        );
        header.feature_incompat = 0;
        header.feature_ro_compat = 2;
        assert!(header.encode_into(&mut buf));
        assert!(
            EgfsMetadataHeaderV2::decode(&buf)
                .expect("未知 ro_compat 应可解析")
                .needs_read_only_mount()
        );
        buf[OFF_HEADER_CKSUM] ^= 0xFF;
        assert!(EgfsMetadataHeaderV2::decode(&buf).is_none());
    }
}
