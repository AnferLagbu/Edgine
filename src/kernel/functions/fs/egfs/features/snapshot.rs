#![deny(unsafe_code)]
#![deny(missing_docs)]
use crate::functions::fs::egfs::bp::{EgfsBlockPointer, EgfsCksumType};
use crate::functions::fs::egfs::checksum::EgfsChecksum;
use crate::functions::fs::egfs::dataset::EgfsDataset;
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

/// 单个数据集允许保留的快照数量上限.
pub const HV_SNAP_MAX: usize = 64;
/// 快照表编码魔力字.
pub const HV_SNAP_TABLE_MAGIC: &[u8; 4] = b"ESNP";
/// 快照表编码版本.
pub const HV_SNAP_TABLE_VERSION: u32 = 1;
/// 快照表头部字节数.
pub const HV_SNAP_TABLE_HEADER_BYTES: usize = 24;
/// 单条快照记录字节数.
pub const HV_SNAP_RECORD_BYTES: usize = 300;

/// 快照记录状态.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EgfsSnapshotState {
    /// 正常存活.
    Live = 0,
    /// 已标记销毁, 等待回收 (掉电后挂载时补完).
    Deleting = 1,
}

/// 快照操作错误.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgfsSnapshotError {
    /// 快照名非法 (空、超长或含 NUL).
    InvalidName,
    /// 同一数据集内已有同名快照.
    AlreadyExists,
    /// 快照表已满.
    TableFull,
    /// 快照不存在或已处于删除流程.
    NotFound,
    /// 快照仍被克隆引用.
    Busy,
    /// 快照不属于目标数据集.
    DatasetMismatch,
}

/// 快照管理器 (快照表 + 单调递增的 ID 分配器)
pub struct EgfsSnapshotManager {
    /// 全部已登记快照
    pub snapshots: Mutex<Vec<EgfsSnapshot>>,
    /// 下一个可用的快照 ID
    pub next_snap_id: AtomicU64,
    /// 配置的快照数量上限 (不超过格式硬上限).
    pub max_snapshots: AtomicU64,
}

// SAFETY (Framekernel P2.2.2): EgfsSnapshotManager 全部字段 (Mutex<T>, AtomicU64) 自动 Send + Sync。

/// 快照记录 (ID / 归属数据集 / 根块指针 / 出生事务组).
#[derive(Debug, Clone)]
pub struct EgfsSnapshot {
    /// 快照唯一标识.
    pub snap_id: u64,
    /// 所属数据集标识.
    pub ds_id: u64,
    /// 快照名称 (NUL 结尾, 最长 127 字节).
    pub name: [u8; 128],
    /// 快照时数据集根块指针.
    pub root_bp: EgfsBlockPointer,
    /// 创建快照时的事务组号.
    pub birth_txg: u64,
    /// 快照时数据集已用空间.
    pub used_space: u64,
    /// 引用计数 (克隆会增加).
    pub ref_count: u64,
    /// 该快照是否由克隆产生.
    pub is_clone: bool,
    /// 克隆来源快照的 ID.
    pub origin_snap: Option<u64>,
    /// 快照记录状态.
    pub state: EgfsSnapshotState,
    /// 快照标志位 (bit0 = clone).
    pub flags: u32,
    /// 盘上记录校验和 (内存新建时为 0, 解码后保留原值).
    pub checksum: u32,
}

impl EgfsSnapshot {
    /// 构造快照记录 (名称超长截断, 引用计数初始为 1)
    #[must_use]
    pub fn new(snap_id: u64, ds_id: u64, name: &str, root_bp: EgfsBlockPointer, txg: u64) -> Self {
        let mut n = [0u8; 128];
        let b = name.as_bytes();
        let len = b.len().min(127);
        n[..len].copy_from_slice(&b[..len]);
        Self {
            snap_id,
            ds_id,
            name: n,
            root_bp,
            birth_txg: txg,
            used_space: 0,
            ref_count: 1,
            is_clone: false,
            origin_snap: None,
            state: EgfsSnapshotState::Live,
            flags: 0,
            checksum: 0,
        }
    }

    /// 读取快照名称 (非 UTF-8 时返回空串)
    #[must_use]
    pub fn get_name(&self) -> &str {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(128);
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}

impl EgfsSnapshotManager {
    /// 构造空快照管理器 (ID 从 1 开始分配)
    #[must_use]
    pub fn new() -> Self {
        Self {
            snapshots: Mutex::new(Vec::new()),
            next_snap_id: AtomicU64::new(1),
            max_snapshots: AtomicU64::new(crate::functions::intcast::u64_from_usize(HV_SNAP_MAX)),
        }
    }

    /// 设置快照数量上限 (裁剪到 `1..=HV_SNAP_MAX`).
    pub fn set_max_snapshots(&self, max_snapshots: usize) {
        let clamped = max_snapshots.clamp(1, HV_SNAP_MAX);
        self.max_snapshots.store(
            crate::functions::intcast::u64_from_usize(clamped),
            Ordering::Release,
        );
    }

    /// 当前快照数量上限.
    #[must_use]
    pub fn max_snapshots(&self) -> usize {
        crate::functions::intcast::usize_from_u64(self.max_snapshots.load(Ordering::Acquire))
            .min(HV_SNAP_MAX)
    }

    /// 清空快照表并把 ID 分配器复位到 1.
    pub fn reset(&self) {
        self.snapshots.lock().clear();
        self.next_snap_id.store(1, Ordering::Release);
    }

    /// 校验快照名: 非空、最长 127 字节且不含 NUL.
    ///
    /// # Errors
    /// 名称为空、超过 127 字节或含 NUL 时返回 [`EgfsSnapshotError::InvalidName`].
    pub fn validate_name(name: &str) -> Result<(), EgfsSnapshotError> {
        if name.is_empty() || name.len() > 127 || name.as_bytes().contains(&0) {
            return Err(EgfsSnapshotError::InvalidName);
        }
        Ok(())
    }

    /// 为数据集创建快照并返回新快照 ID.
    ///
    /// # Errors
    /// 名称非法、同数据集重名或表满时返回对应 [`EgfsSnapshotError`].
    pub fn create_snapshot_checked(
        &self,
        ds: &EgfsDataset,
        name: &str,
        txg: u64,
    ) -> Result<u64, EgfsSnapshotError> {
        Self::validate_name(name)?;
        let mut snaps = self.snapshots.lock();
        if snaps
            .iter()
            .any(|s| s.ds_id == ds.ds_id && s.get_name() == name)
        {
            return Err(EgfsSnapshotError::AlreadyExists);
        }
        if snaps.len() >= self.max_snapshots() {
            return Err(EgfsSnapshotError::TableFull);
        }
        let snap_id = self.next_snap_id.fetch_add(1, Ordering::AcqRel);
        let root_bp = *ds.root_bp.lock();
        let mut snap = EgfsSnapshot::new(snap_id, ds.ds_id, name, root_bp, txg);
        snap.used_space = ds.get_used();
        snaps.push(snap);
        Ok(snap_id)
    }

    /// 为数据集创建快照并返回新快照 ID; 失败返回 0.
    pub fn create_snapshot(&self, ds: &EgfsDataset, name: &str, txg: u64) -> u64 {
        self.create_snapshot_checked(ds, name, txg).unwrap_or(0)
    }

    /// 第一阶段销毁: 按归属校验并把快照标记为 DELETING.
    ///
    /// # Errors
    /// 快照不存在/已处于删除流程、归属不符或仍有克隆引用时返回对应错误.
    pub fn mark_deleting(&self, snap_id: u64, ds_id: u64) -> Result<(), EgfsSnapshotError> {
        let mut snaps = self.snapshots.lock();
        let Some(snap) = snaps.iter_mut().find(|s| s.snap_id == snap_id) else {
            return Err(EgfsSnapshotError::NotFound);
        };
        if snap.ds_id != ds_id {
            return Err(EgfsSnapshotError::DatasetMismatch);
        }
        if snap.state == EgfsSnapshotState::Deleting {
            return Err(EgfsSnapshotError::NotFound);
        }
        if snap.ref_count > 1 {
            return Err(EgfsSnapshotError::Busy);
        }
        snap.state = EgfsSnapshotState::Deleting;
        Ok(())
    }

    /// 第二阶段销毁: 回收所有 DELETING 且无克隆引用的快照记录.
    pub fn reclaim_deleting(&self) -> usize {
        let mut snaps = self.snapshots.lock();
        let before = snaps.len();
        snaps.retain(|s| s.state != EgfsSnapshotState::Deleting || s.ref_count > 1);
        before - snaps.len()
    }

    /// 两阶段销毁快照.
    ///
    /// # Errors
    /// 快照不存在、归属不符或仍被克隆引用时返回对应错误.
    pub fn destroy_snapshot_checked(
        &self,
        snap_id: u64,
        ds_id: u64,
    ) -> Result<(), EgfsSnapshotError> {
        self.mark_deleting(snap_id, ds_id)?;
        self.reclaim_deleting();
        Ok(())
    }

    /// 销毁快照; 不存在或仍被克隆引用时返回 `false`.
    pub fn destroy_snapshot(&self, snap_id: u64) -> bool {
        let ds_id = {
            let snaps = self.snapshots.lock();
            match snaps.iter().find(|s| s.snap_id == snap_id) {
                Some(snap) => snap.ds_id,
                None => return false,
            }
        };
        self.destroy_snapshot_checked(snap_id, ds_id).is_ok()
    }

    /// 以存活快照为源创建可写克隆数据集, 并增加源快照引用计数.
    pub fn create_clone(
        &self,
        snap_id: u64,
        ds_id: u64,
        name: &str,
        txg: u64,
    ) -> Option<EgfsDataset> {
        let mut snaps = self.snapshots.lock();
        let snap = snaps
            .iter_mut()
            .find(|s| s.snap_id == snap_id && s.state == EgfsSnapshotState::Live)?;
        let root_bp = snap.root_bp;
        let mut ds = EgfsDataset::new(ds_id, name, 0);
        *ds.root_bp.lock() = root_bp;
        ds.birth_txg.store(txg, Ordering::Release);
        ds.is_snapshot = false;
        ds.snapshot_origin = Some(snap_id);
        ds.writeable = true;
        snap.ref_count += 1;
        Some(ds)
    }

    /// 按 ID 读取存活快照副本.
    pub fn get_snapshot(&self, snap_id: u64) -> Option<EgfsSnapshot> {
        self.snapshots
            .lock()
            .iter()
            .find(|s| s.snap_id == snap_id && s.state == EgfsSnapshotState::Live)
            .cloned()
    }

    /// 列出指定数据集的全部存活快照副本.
    pub fn list_snapshots(&self, ds_id: u64) -> Vec<EgfsSnapshot> {
        self.snapshots
            .lock()
            .iter()
            .filter(|s| s.ds_id == ds_id && s.state == EgfsSnapshotState::Live)
            .cloned()
            .collect()
    }

    /// 将数据集回滚到指定快照; 快照不存在、状态非存活或归属不符时返回 `false`.
    pub fn rollback(&self, snap_id: u64, ds: &EgfsDataset) -> bool {
        let snaps = self.snapshots.lock();
        let Some(snap) = snaps
            .iter()
            .find(|s| s.snap_id == snap_id && s.state == EgfsSnapshotState::Live)
        else {
            return false;
        };
        if snap.ds_id != ds.ds_id {
            return false;
        }
        *ds.root_bp.lock() = snap.root_bp;
        ds.used_space.store(snap.used_space, Ordering::Release);
        true
    }

    /// 当前登记的存活快照总数.
    pub fn snapshot_count(&self) -> usize {
        self.snapshots
            .lock()
            .iter()
            .filter(|s| s.state == EgfsSnapshotState::Live)
            .count()
    }

    /// 估算当前快照表编码后的字节长度.
    #[must_use]
    pub fn encoded_len(&self) -> usize {
        let count = self.snapshots.lock().len();
        HV_SNAP_TABLE_HEADER_BYTES.saturating_add(count.saturating_mul(HV_SNAP_RECORD_BYTES))
    }

    /// 编码快照表 (表头 + 记录) 为可落盘字节流.
    #[must_use]
    pub fn encode_table(&self) -> Option<Vec<u8>> {
        let snaps = self.snapshots.lock();
        let count = u32::try_from(snaps.len()).ok()?;
        let total = HV_SNAP_TABLE_HEADER_BYTES
            .checked_add(snaps.len().checked_mul(HV_SNAP_RECORD_BYTES)?)?;
        let mut buf = Vec::with_capacity(total);
        let next_id = self.next_snap_id.load(Ordering::Acquire);
        encode_table_header(&mut buf, next_id, count);
        for snap in snaps.iter() {
            encode_record(&mut buf, snap)?;
        }
        Some(buf)
    }

    /// 解码快照表; 返回 (记录列表, `next_snap_id`), 格式或校验和非法返回 `None`.
    #[must_use]
    pub fn decode_table(bytes: &[u8]) -> Option<(Vec<EgfsSnapshot>, u64)> {
        if bytes.len() < HV_SNAP_TABLE_HEADER_BYTES || &bytes[..4] != HV_SNAP_TABLE_MAGIC {
            return None;
        }
        let version = get_u32(bytes, 4)?;
        if version != HV_SNAP_TABLE_VERSION {
            return None;
        }
        let next_id = get_u64(bytes, 8)?;
        let count = usize::try_from(get_u32(bytes, 16)?).ok()?;
        if count > HV_SNAP_MAX || next_id == 0 {
            return None;
        }
        let expected_len =
            HV_SNAP_TABLE_HEADER_BYTES.checked_add(count.checked_mul(HV_SNAP_RECORD_BYTES)?)?;
        if bytes.len() != expected_len {
            return None;
        }
        verify_table_checksum(bytes)?;
        let mut snaps = Vec::with_capacity(count);
        let mut off = HV_SNAP_TABLE_HEADER_BYTES;
        for _ in 0..count {
            let snap = decode_record(&bytes[off..off + HV_SNAP_RECORD_BYTES])?;
            snaps.push(snap);
            off += HV_SNAP_RECORD_BYTES;
        }
        Some((snaps, next_id))
    }

    /// 用已解码快照表替换当前状态, 并自动回收 DELETING 记录; 返回回收条数.
    pub fn install_decoded(&self, snaps: Vec<EgfsSnapshot>, next_id: u64) -> usize {
        let max_id = snaps.iter().map(|s| s.snap_id).max().unwrap_or(0);
        let before = snaps.len();
        let live: Vec<EgfsSnapshot> = snaps
            .into_iter()
            .filter(|s| s.state != EgfsSnapshotState::Deleting)
            .collect();
        let purged = before.saturating_sub(live.len());
        *self.snapshots.lock() = live;
        let resolved_next = next_id.max(max_id.saturating_add(1)).max(1);
        self.next_snap_id.store(resolved_next, Ordering::Release);
        purged
    }
}

impl Default for EgfsSnapshotManager {
    /// 委托 [`EgfsSnapshotManager::new`] 构造空快照管理器.
    fn default() -> Self {
        Self::new()
    }
}

fn encode_table_header(buf: &mut Vec<u8>, next_id: u64, count: u32) {
    buf.extend_from_slice(HV_SNAP_TABLE_MAGIC);
    buf.extend_from_slice(&HV_SNAP_TABLE_VERSION.to_le_bytes());
    buf.extend_from_slice(&next_id.to_le_bytes());
    buf.extend_from_slice(&count.to_le_bytes());
    buf.extend_from_slice(&[0u8; 4]);
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &buf[..20]);
    buf[20..24]
        .copy_from_slice(&crate::functions::intcast::low_u32_from_u64(ck.value[0]).to_le_bytes());
}

fn verify_table_checksum(bytes: &[u8]) -> Option<()> {
    let expected = get_u32(bytes, 20)?;
    let mut head = [0u8; 20];
    head.copy_from_slice(&bytes[..20]);
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &head);
    (crate::functions::intcast::low_u32_from_u64(ck.value[0]) == expected).then_some(())
}

fn encode_record(buf: &mut Vec<u8>, snap: &EgfsSnapshot) -> Option<()> {
    let start = buf.len();
    buf.extend_from_slice(&snap.snap_id.to_le_bytes());
    buf.extend_from_slice(&snap.ds_id.to_le_bytes());
    buf.extend_from_slice(&snap.name);
    buf.extend_from_slice(snap.root_bp.as_bytes());
    buf.extend_from_slice(&snap.birth_txg.to_le_bytes());
    buf.extend_from_slice(&snap.used_space.to_le_bytes());
    buf.extend_from_slice(&snap.ref_count.to_le_bytes());
    buf.extend_from_slice(&snap.origin_snap.unwrap_or(0).to_le_bytes());
    let flags = snap.flags | u32::from(snap.is_clone);
    buf.extend_from_slice(&flags.to_le_bytes());
    buf.push(snap.state as u8);
    buf.extend_from_slice(&[0u8; 3]);
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &buf[start..]);
    buf.extend_from_slice(&crate::functions::intcast::low_u32_from_u64(ck.value[0]).to_le_bytes());
    ((buf.len() - start) == HV_SNAP_RECORD_BYTES).then_some(())
}

fn decode_record(rec: &[u8]) -> Option<EgfsSnapshot> {
    if rec.len() != HV_SNAP_RECORD_BYTES {
        return None;
    }
    let expected = get_u32(rec, 296)?;
    let ck = EgfsChecksum::compute(EgfsCksumType::Fletcher4, &rec[..296]);
    if crate::functions::intcast::low_u32_from_u64(ck.value[0]) != expected {
        return None;
    }
    let mut name = [0u8; 128];
    name.copy_from_slice(&rec[16..144]);
    let end = name.iter().position(|&b| b == 0).unwrap_or(128);
    core::str::from_utf8(&name[..end]).ok()?;
    if name[end..].iter().any(|&b| b != 0) {
        return None;
    }
    let root_bp = EgfsBlockPointer::from_bytes(&rec[144..256])?;
    let origin = get_u64(rec, 280)?;
    let flags = get_u32(rec, 288)?;
    let state = match rec[292] {
        0 => EgfsSnapshotState::Live,
        1 => EgfsSnapshotState::Deleting,
        _ => return None,
    };
    if rec[293..296].iter().any(|&b| b != 0) {
        return None;
    }
    Some(EgfsSnapshot {
        snap_id: get_u64(rec, 0)?,
        ds_id: get_u64(rec, 8)?,
        name,
        root_bp,
        birth_txg: get_u64(rec, 256)?,
        used_space: get_u64(rec, 264)?,
        ref_count: get_u64(rec, 272)?,
        is_clone: flags & 1 != 0,
        origin_snap: (origin != 0).then_some(origin),
        state,
        flags,
        checksum: expected,
    })
}

fn get_u32(buf: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(buf.get(off..off + 4)?.try_into().ok()?))
}

fn get_u64(buf: &[u8], off: usize) -> Option<u64> {
    Some(u64::from_le_bytes(buf.get(off..off + 8)?.try_into().ok()?))
}

// DECISION-080: 快照纯逻辑断言以本文件源侧 #[cfg(test)] 为唯一归属
// (host 可编译, 不再占用 kernel_test 注册表轨).
#[cfg(test)]
mod tests {
    use super::*;

    /// 构造快照后应能读回名称.
    #[test]
    fn test_snapshot_create() {
        let snap = EgfsSnapshot::new(1, 10, "test-snap", EgfsBlockPointer::null(), 5);
        assert_eq!(snap.get_name(), "test-snap", "snapshot name mismatch");
    }

    /// 新建快照管理器应无任何快照.
    #[test]
    fn test_snapshot_manager() {
        let mgr = EgfsSnapshotManager::new();
        assert_eq!(
            mgr.snapshot_count(),
            0,
            "new manager should have 0 snapshots"
        );
    }

    /// 表编码往返与 DELETING 记录挂载回收.
    #[test]
    fn snapshot_table_roundtrip_reclaims_deleting() {
        let ds = EgfsDataset::new(0, "root", 0);
        ds.init(0);
        let mgr = EgfsSnapshotManager::new();
        let a = mgr.create_snapshot(&ds, "a", 1);
        let b = mgr.create_snapshot(&ds, "b", 2);
        assert!(a > 0 && b > a);
        assert_eq!(mgr.mark_deleting(b, 0), Ok(()));
        let table = mgr.encode_table().expect("table encode");
        let (snaps, next_id) = EgfsSnapshotManager::decode_table(&table).expect("table decode");
        assert_eq!(snaps.len(), 2);
        assert_eq!(snaps[1].state, EgfsSnapshotState::Deleting);
        let restored = EgfsSnapshotManager::new();
        assert_eq!(restored.install_decoded(snaps, next_id), 1);
        assert_eq!(restored.snapshot_count(), 1);
        assert_eq!(
            restored.get_snapshot(a).expect("a survives").get_name(),
            "a"
        );
        assert!(restored.get_snapshot(b).is_none());
    }

    /// 快照名重名、超长与引用保护.
    #[test]
    fn snapshot_validation_and_clone_refcount() {
        let ds = EgfsDataset::new(0, "root", 0);
        ds.init(0);
        let mgr = EgfsSnapshotManager::new();
        assert_eq!(
            mgr.create_snapshot_checked(&ds, "", 1),
            Err(EgfsSnapshotError::InvalidName)
        );
        let id = mgr
            .create_snapshot_checked(&ds, "s1", 1)
            .expect("create s1");
        assert_eq!(
            mgr.create_snapshot_checked(&ds, "s1", 2),
            Err(EgfsSnapshotError::AlreadyExists)
        );
        assert!(mgr.create_clone(id, 1, "clone", 2).is_some());
        assert_eq!(
            mgr.destroy_snapshot_checked(id, 0),
            Err(EgfsSnapshotError::Busy)
        );
    }
}
