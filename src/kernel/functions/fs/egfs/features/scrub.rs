#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 块树校验遍历: 为 scrub 与 fsck 提供逐块校验和验证.

use crate::functions::fs::egfs::block_tree::{
    HV_BTREE_BLOCK_BYTES, HV_BTREE_FANOUT, HV_BTREE_MAX_LEVEL,
};
use crate::functions::fs::egfs::bp::EgfsBlockPointer;
use crate::functions::fs::egfs::spa::EgfsSpa;
use alloc::vec;
use alloc::vec::Vec;

/// scrub 结果: 已验证块数、损坏块数与损坏块物理偏移.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgfsScrubReport {
    /// 通过校验的块数量.
    pub blocks_verified: u64,
    /// 校验失败的块数量.
    pub blocks_corrupt: u64,
    /// 损坏块的物理偏移列表 (按发现顺序).
    pub corrupt_offsets: Vec<u64>,
    /// 根元数据头部与流解析是否通过.
    pub metadata_ok: bool,
}

impl EgfsScrubReport {
    /// scrub 是否无损坏且元数据可解析.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.blocks_corrupt == 0 && self.metadata_ok
    }
}

/// fsck 引用一致性与 ZIL 尾部检查结果.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EgfsFsckChecks {
    /// 目录项、对象表、xattr 与快照/克隆引用计数是否一致.
    pub references_ok: bool,
    /// ZIL 提交链尾部是否完整可读.
    pub zil_ok: bool,
}

/// fsck 结果: uberblock 有效性、元数据一致性与 scrub 报告.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EgfsFsckReport {
    /// uberblock 魔数与校验和是否有效.
    pub uberblock_ok: bool,
    /// 根元数据与块树是否完整可解析.
    pub metadata_ok: bool,
    /// 引用一致性与 ZIL 尾部检查结果.
    pub checks: EgfsFsckChecks,
    /// 块级 scrub 结果.
    pub scrub: EgfsScrubReport,
    /// 发现的结构性错误描述.
    pub errors: Vec<alloc::string::String>,
}

impl EgfsFsckReport {
    /// 是否未发现任何错误.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.uberblock_ok
            && self.metadata_ok
            && self.checks.references_ok
            && self.checks.zil_ok
            && self.scrub.is_clean()
            && self.errors.is_empty()
    }
}

fn record_corrupt(report: &mut EgfsScrubReport, bp: &EgfsBlockPointer) {
    report.blocks_corrupt = report.blocks_corrupt.saturating_add(1);
    if let Some(dva) = bp.get_dva(0) {
        report.corrupt_offsets.push(dva.offset);
    } else {
        report.corrupt_offsets.push(0);
    }
}

fn walk_tree(spa: &EgfsSpa, bp: &EgfsBlockPointer, report: &mut EgfsScrubReport, depth: usize) {
    if bp.is_null() || bp.is_hole() {
        return;
    }
    if depth > usize::from(HV_BTREE_MAX_LEVEL) + 1 {
        record_corrupt(report, bp);
        return;
    }
    let mut buf = vec![0u8; HV_BTREE_BLOCK_BYTES];
    if spa.read_bp(bp, &mut buf) != 0 {
        record_corrupt(report, bp);
        return;
    }
    let logical = usize::try_from(bp.logical_size()).unwrap_or(0);
    let check_len = if logical == 0 || logical > buf.len() {
        buf.len()
    } else {
        logical
    };
    if !bp.verify_checksum(&buf[..check_len]) {
        record_corrupt(report, bp);
        return;
    }
    report.blocks_verified = report.blocks_verified.saturating_add(1);

    if bp.prop.level > 0 {
        if bp.prop.level > HV_BTREE_MAX_LEVEL {
            record_corrupt(report, bp);
            return;
        }
        for i in 0..HV_BTREE_FANOUT {
            let off = i * EgfsBlockPointer::BYTES;
            let Some(child) =
                EgfsBlockPointer::from_bytes(&buf[off..off + EgfsBlockPointer::BYTES])
            else {
                record_corrupt(report, bp);
                return;
            };
            walk_tree(spa, &child, report, depth + 1);
        }
    }
}

/// 校验一棵块树及其全部子块的校验和; 从根开始递归遍历.
pub fn verify_bp_tree(spa: &EgfsSpa, bp: &EgfsBlockPointer, report: &mut EgfsScrubReport) {
    walk_tree(spa, bp, report, 0);
}
