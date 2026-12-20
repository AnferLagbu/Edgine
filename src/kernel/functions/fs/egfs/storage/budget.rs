#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 资源预算配置与运行时统计.

use crate::functions::fs::egfs::arc::{HV_ARC_DEFAULT_BYTES, HV_ARC_MAX_BYTES};
use crate::functions::fs::egfs::snapshot::HV_SNAP_MAX;
use crate::functions::fs::egfs::zil::{EgfsZilRecord, HV_ZIL_DEFAULT_BYTES};

/// 默认元数据块缓存上限 (2 MiB).
pub const EGFS_DEFAULT_METADATA_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 默认未提交脏数据上限 (8 MiB).
pub const EGFS_DEFAULT_DIRTY_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 默认快照上限.
pub const EGFS_DEFAULT_SNAPSHOT_MAX: usize = HV_SNAP_MAX;

/// EGFS 资源预算配置.
///
/// 所有字段均按字节或条目计数显式约束, 避免只按条目数导致大块无限占用内存.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgfsBudget {
    /// ARC 数据与元数据块缓存的总字节上限.
    pub arc_max_bytes: usize,
    /// 元数据块缓存子预算上限, 不超过 `arc_max_bytes`.
    pub metadata_cache_max_bytes: usize,
    /// 未提交脏数据/元数据的字节上限.
    pub dirty_max_bytes: usize,
    /// 常驻 ZIL 未提交记录字节上限.
    pub zil_max_bytes: usize,
    /// 快照表条目上限, 不超过格式硬上限 [`HV_SNAP_MAX`].
    pub snapshot_max: usize,
}

impl Default for EgfsBudget {
    fn default() -> Self {
        Self {
            arc_max_bytes: HV_ARC_DEFAULT_BYTES,
            metadata_cache_max_bytes: EGFS_DEFAULT_METADATA_CACHE_MAX_BYTES
                .min(HV_ARC_DEFAULT_BYTES),
            dirty_max_bytes: EGFS_DEFAULT_DIRTY_MAX_BYTES,
            zil_max_bytes: HV_ZIL_DEFAULT_BYTES,
            snapshot_max: EGFS_DEFAULT_SNAPSHOT_MAX,
        }
    }
}

impl EgfsBudget {
    /// 构造预算配置并把越界值收敛到合法范围.
    #[must_use]
    pub fn new(
        arc_max_bytes: usize,
        metadata_cache_max_bytes: usize,
        dirty_max_bytes: usize,
        zil_max_bytes: usize,
        snapshot_max: usize,
    ) -> Self {
        Self {
            arc_max_bytes,
            metadata_cache_max_bytes,
            dirty_max_bytes,
            zil_max_bytes,
            snapshot_max,
        }
        .sanitized()
    }

    /// 将零值与越界字段规整为可用配置.
    #[must_use]
    pub fn sanitized(self) -> Self {
        let arc_max = if self.arc_max_bytes == 0 {
            HV_ARC_DEFAULT_BYTES
        } else {
            self.arc_max_bytes.min(HV_ARC_MAX_BYTES)
        };
        let metadata_default = EGFS_DEFAULT_METADATA_CACHE_MAX_BYTES.min(arc_max);
        let metadata_max = if self.metadata_cache_max_bytes == 0 {
            metadata_default
        } else {
            self.metadata_cache_max_bytes.min(arc_max)
        };
        let dirty_max = if self.dirty_max_bytes == 0 {
            EGFS_DEFAULT_DIRTY_MAX_BYTES
        } else {
            self.dirty_max_bytes
        };
        let record_min = core::mem::size_of::<EgfsZilRecord>();
        let zil_max = if self.zil_max_bytes == 0 {
            HV_ZIL_DEFAULT_BYTES
        } else {
            self.zil_max_bytes.max(record_min)
        };
        let snapshot_max = if self.snapshot_max == 0 {
            EGFS_DEFAULT_SNAPSHOT_MAX
        } else {
            self.snapshot_max.min(HV_SNAP_MAX)
        };
        Self {
            arc_max_bytes: arc_max,
            metadata_cache_max_bytes: metadata_max,
            dirty_max_bytes: dirty_max,
            zil_max_bytes: zil_max,
            snapshot_max,
        }
    }
}

/// EGFS 运行时资源占用快照与生效上限.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EgfsResourceStats {
    /// ARC 当前总字节数.
    pub arc_bytes: u64,
    /// ARC 中数据缓存字节数.
    pub arc_data_bytes: u64,
    /// ARC 中元数据缓存字节数.
    pub arc_metadata_bytes: u64,
    /// ARC 脏缓存字节数.
    pub arc_dirty_bytes: u64,
    /// ARC 累计淘汰次数.
    pub arc_evictions: u64,
    /// 当前未提交脏数据字节数.
    pub dirty_data_bytes: u64,
    /// 当前未提交脏元数据字节数.
    pub dirty_metadata_bytes: u64,
    /// 当前未提交脏字节总数 (数据 + 元数据).
    pub dirty_bytes: u64,
    /// 当前常驻 ZIL 记录字节数.
    pub zil_bytes: u64,
    /// 当前快照表条目数.
    pub snapshot_count: u64,
    /// 生效的 ARC 总字节上限.
    pub arc_max_bytes: u64,
    /// 生效的元数据块缓存字节上限.
    pub metadata_cache_max_bytes: u64,
    /// 生效的脏字节上限.
    pub dirty_max_bytes: u64,
    /// 生效的 ZIL 字节上限.
    pub zil_max_bytes: u64,
    /// 生效的快照数量上限.
    pub snapshot_max: u64,
}
