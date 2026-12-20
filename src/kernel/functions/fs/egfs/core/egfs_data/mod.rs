#![deny(unsafe_code)]
#![deny(missing_docs)]

use crate::functions::fs::KernelError;
use crate::functions::fs::egfs::arc::{EgfsArcBufType, EgfsArcKey};
use crate::functions::fs::egfs::block_tree::{self, HV_BTREE_BLOCK_BYTES};
use crate::functions::fs::egfs::bp::{EgfsBlockPointer, EgfsCksumType, EgfsCompType, EgfsDva};
use crate::functions::fs::egfs::budget::{EgfsBudget, EgfsResourceStats};
use crate::functions::fs::egfs::dataset::{EgfsDataset, HV_DS_MAX_DATASETS};
use crate::functions::fs::egfs::dmu::{
    EgfsDmuObject, EgfsObjType, HV_DMU_OBJ_META, HV_DMU_OBJ_ROOT,
};
use crate::functions::fs::egfs::meta_lazy::{
    self, EgfsLazyMeta, EgfsLazyStream, HV_META_OBJ_RECORD_BYTES,
};
use crate::functions::fs::egfs::metadata::{
    EgfsCloneDatasetRecord, EgfsMetadataHeaderV2, HV_DS_RECORD_BYTES, HV_DS_TABLE_HEADER_BYTES,
    HV_META_HEADER_BYTES, HV_META_MAGIC_V1, HV_META_MAGIC_V2, decode_clone_datasets,
    encode_clone_datasets,
};
use crate::functions::fs::egfs::portable::block::{EgfsBlockDevice, EgfsFailPoint};
use crate::functions::fs::egfs::scrub::{EgfsFsckReport, EgfsScrubReport, verify_bp_tree};
use crate::functions::fs::egfs::snapshot::{
    EgfsSnapshot, EgfsSnapshotError, EgfsSnapshotManager, EgfsSnapshotState, HV_SNAP_RECORD_BYTES,
};
use crate::functions::fs::egfs::spa::{EgfsPoolState, EgfsSpa, EgfsUberblock, HV_POOL_BLOCK_SIZE};
use crate::functions::fs::egfs::txg::EgfsTxgGroup;
use crate::functions::fs::egfs::zap::EgfsZap;
use crate::functions::fs::egfs::zil::{EgfsZil, EgfsZilRecord, HV_ZIL_BLOCK_SIZE};
use crate::functions::fs::egfs::zil_persist::{EgfsZilPersist, ZIL_RECORD_CAPACITY};
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// 打开文件描述符表容量.
pub const EGFS_MAX_FDS: usize = 256;

#[derive(Debug, Clone, Copy)]
/// 打开文件描述符: 关联对象、数据集、偏移与标志.
pub struct EgfsFd {
    /// 描述符编号.
    pub fd: u32,
    /// 关联对象编号.
    pub obj_id: u64,
    /// 所属数据集编号.
    pub ds_id: u64,
    /// 当前读写偏移.
    pub offset: u64,
    /// 打开标志.
    pub flags: u32,
    /// 槽位是否占用.
    pub used: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
/// EGFS 运行模式: 纯内存或真实磁盘.
pub enum EgfsMode {
    /// 纯内存模式.
    Memory = 0,
    /// 磁盘模式.
    Disk = 1,
}

/// EGFS 核心实例状态: 存储池、事务组、数据集、快照、意图日志与描述符表.
///
/// SIMPLIFIED: 本 FS 层不自带访问判定 (与 ramfs 同口径), `pwm` 只用于记录对象属主;
/// 影响面: SGEG v2 落地前 EGFS 无访问控制, 任何身份可读写改他人对象;
/// 何时需扩展: v2 把判定收敛到唯一出口后由该出口承担, 不再回到各 FS 内部散落检查点
/// (见 `docs/design/sgeg-design.md` 的出口收敛前置工程).
pub struct EgfsData {
    /// 存储池抽象.
    pub spa: EgfsSpa,
    /// 当前事务组 (仅在打开期间存在).
    pub txg_group: Mutex<Option<EgfsTxgGroup>>,
    /// 已注册数据集列表.
    pub datasets: Mutex<Vec<EgfsDataset>>,
    /// 快照管理器.
    pub snap_mgr: EgfsSnapshotManager,
    /// 意图日志.
    pub zil: EgfsZil,
    /// 描述符表.
    pub fds: Mutex<[EgfsFd; EGFS_MAX_FDS]>,
    /// 下一个待分配的描述符编号.
    pub next_fd: AtomicU32,
    /// 当前工作目录对象编号.
    pub current_dir: AtomicU64,
    /// 是否已挂载.
    pub mounted: AtomicBool,
    /// 是否已初始化.
    pub initialized: AtomicBool,
    /// 根数据集编号.
    pub root_ds_id: AtomicU64,
    /// 当前运行模式 (`EgfsMode` 编码).
    pub mode: AtomicU8,
    /// 当前盘上元数据格式版本 (0=未格式化, 1=HVM1, 2=HVM2).
    pub format_version: AtomicU32,
    /// 当前是否只读挂载.
    pub read_only: AtomicBool,
    /// 资源预算配置.
    pub budget: Mutex<EgfsBudget>,
    /// 当前未提交脏数据字节数 (数据块写入).
    pub dirty_data_bytes: AtomicU64,
    /// 当前未提交脏元数据字节数.
    pub dirty_metadata_bytes: AtomicU64,
    /// 当前未提交脏字节总数 (脏数据 + 脏元数据).
    pub dirty_bytes: AtomicU64,
    /// 元数据脏组件精细追踪 (对象编号集合与各组件编码长度).
    dirty_meta: Mutex<EgfsDirtyMetaState>,
}

/// 单次元数据变更的脏预算投影 (替换对应组件后的规模与待标记对象).
#[derive(Default)]
struct EgfsMetaProjection {
    object_id: Option<u64>,
    new_objects: usize,
    dir_bytes: Option<usize>,
    xattr_bytes: Option<usize>,
    snapshot_bytes: Option<usize>,
    clone_bytes: Option<usize>,
}

/// 元数据脏组件追踪: 同一对象/组件重复修改只计一次, 按当前编码规模估算.
#[derive(Default)]
struct EgfsDirtyMetaState {
    object_ids: BTreeSet<u64>,
    dir_bytes: Option<usize>,
    xattr_bytes: Option<usize>,
    snapshot_bytes: Option<usize>,
    clone_bytes: Option<usize>,
}

impl EgfsDirtyMetaState {
    fn total_bytes(&self) -> usize {
        let objects = self
            .object_ids
            .len()
            .saturating_mul(HV_META_OBJ_RECORD_BYTES);
        objects
            .saturating_add(self.dir_bytes.unwrap_or(0))
            .saturating_add(self.xattr_bytes.unwrap_or(0))
            .saturating_add(self.snapshot_bytes.unwrap_or(0))
            .saturating_add(self.clone_bytes.unwrap_or(0))
    }

    fn clear(&mut self) {
        self.object_ids.clear();
        self.dir_bytes = None;
        self.xattr_bytes = None;
        self.snapshot_bytes = None;
        self.clone_bytes = None;
    }
}

// SAFETY (Framekernel P2.2.2): EgfsData 全部字段 (Mutex<T>, Atomic*, EgfsSpa/EgfsZil/EgfsSnapshotManager)
// 都自动实现 Send + Sync, 无需 unsafe impl。

/// 待序列化的数据集元数据快照: 对象清单、目录 ZAP 编码、目录条目数与下一个对象编号.
struct SerializeSnapshot {
    objects: Vec<EgfsDmuObject>,
    dir_encoded: Vec<u8>,
    xattr_encoded: Vec<u8>,
    entry_count: u32,
    xattr_count: u32,
    snap_table: Vec<u8>,
    snap_count: u32,
    dataset_table: Vec<u8>,
    dataset_count: u32,
    next_id: u64,
}

/// 单次元数据解析结果: 数据集内容、快照表原始字节与挂载策略.
struct ParsedMetadata {
    objects: Vec<EgfsDmuObject>,
    dir_zap: EgfsZap,
    xattr_zap: EgfsZap,
    next_obj_id: u64,
    read_only: bool,
    snapshots: Option<(Vec<EgfsSnapshot>, u64)>,
    clone_datasets: Vec<EgfsCloneDatasetRecord>,
}

impl Default for EgfsData {
    fn default() -> Self {
        Self::new()
    }
}

impl EgfsData {
    /// 创建独立的 EGFS 状态实例, 不依赖全局单例或任何块设备.
    #[must_use]
    pub fn new() -> Self {
        Self::new_with_budget(EgfsBudget::default())
    }

    /// 以指定资源预算创建独立的 EGFS 状态实例.
    pub fn new_with_budget(budget: EgfsBudget) -> Self {
        let budget = budget.sanitized();
        let data = EgfsData {
            spa: EgfsSpa::new(),
            txg_group: Mutex::new(None),
            datasets: Mutex::new(Vec::new()),
            snap_mgr: EgfsSnapshotManager::new(),
            zil: EgfsZil::new(),
            fds: Mutex::new(
                [EgfsFd {
                    fd: 0,
                    obj_id: 0,
                    ds_id: 0,
                    offset: 0,
                    flags: 0,
                    used: false,
                }; EGFS_MAX_FDS],
            ),
            next_fd: AtomicU32::new(0),
            current_dir: AtomicU64::new(HV_DMU_OBJ_ROOT),
            mounted: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            root_ds_id: AtomicU64::new(0),
            mode: AtomicU8::new(EgfsMode::Memory as u8),
            format_version: AtomicU32::new(0),
            read_only: AtomicBool::new(false),
            budget: Mutex::new(budget),
            dirty_data_bytes: AtomicU64::new(0),
            dirty_metadata_bytes: AtomicU64::new(0),
            dirty_bytes: AtomicU64::new(0),
            dirty_meta: Mutex::new(EgfsDirtyMetaState::default()),
        };
        data.apply_budget_limits();
        data
    }

    /// 返回当前资源预算配置.
    #[must_use]
    pub fn budget(&self) -> EgfsBudget {
        *self.budget.lock()
    }

    /// 更新资源预算并立即把生效上限应用到 ARC/ZIL/快照管理器.
    ///
    /// ARC 超限部分会按淘汰策略收缩; ZIL 与快照上限作用于后续写入/创建.
    pub fn set_budget(&self, budget: EgfsBudget) {
        let budget = budget.sanitized();
        *self.budget.lock() = budget;
        self.apply_budget_limits();
    }

    /// 把预算配置同步到各资源管理器.
    pub(crate) fn apply_budget_limits(&self) {
        let budget = *self.budget.lock();
        self.spa
            .arc
            .configure_limits(budget.arc_max_bytes, budget.metadata_cache_max_bytes);
        self.zil.set_max_bytes(budget.zil_max_bytes);
        self.snap_mgr.set_max_snapshots(budget.snapshot_max);
    }

    /// 采集当前资源占用与生效预算.
    #[must_use]
    pub fn resource_stats(&self) -> EgfsResourceStats {
        let budget = *self.budget.lock();
        let snapshot_count = self.snap_mgr.snapshots.lock().len() as u64;
        EgfsResourceStats {
            arc_bytes: self.spa.arc.current_size(),
            arc_data_bytes: self.spa.arc.data_bytes(),
            arc_metadata_bytes: self.spa.arc.metadata_bytes(),
            arc_dirty_bytes: self.spa.arc.dirty_bytes(),
            arc_evictions: self.spa.arc.evict_count(),
            dirty_data_bytes: self.dirty_data_bytes.load(Ordering::Acquire),
            dirty_metadata_bytes: self.dirty_metadata_bytes.load(Ordering::Acquire),
            dirty_bytes: self.dirty_bytes.load(Ordering::Acquire),
            zil_bytes: self.zil.pending_bytes() as u64,
            snapshot_count,
            arc_max_bytes: self.spa.arc.max_bytes(),
            metadata_cache_max_bytes: self.spa.arc.max_metadata_bytes(),
            dirty_max_bytes: budget.dirty_max_bytes as u64,
            zil_max_bytes: budget.zil_max_bytes as u64,
            snapshot_max: budget.snapshot_max as u64,
        }
    }

    /// 内存压力入口: 为 `need_bytes` 新缓存腾出空间, 返回释放的 ARC 字节数.
    pub fn shrink_arc(&self, need_bytes: usize) -> u64 {
        self.spa.arc.shrink(need_bytes)
    }

    /// 内存压力入口: 将 ARC 收缩到低水位, 返回释放字节数.
    pub fn shrink_arc_to_low_watermark(&self) -> u64 {
        self.spa.arc.shrink_to_low_watermark()
    }

    /// 把脏数据字节累计进追踪器并刷新总数原子值.
    fn add_dirty_data(&self, bytes: usize) {
        let state = self.dirty_meta.lock();
        let data = self
            .dirty_data_bytes
            .fetch_add(
                crate::functions::intcast::u64_from_usize(bytes),
                Ordering::AcqRel,
            )
            .saturating_add(crate::functions::intcast::u64_from_usize(bytes));
        self.publish_dirty_total(&state, data);
    }

    fn publish_dirty_total(&self, state: &EgfsDirtyMetaState, data: u64) {
        let meta = crate::functions::intcast::u64_from_usize(state.total_bytes());
        self.dirty_metadata_bytes.store(meta, Ordering::Release);
        self.dirty_bytes
            .store(data.saturating_add(meta), Ordering::Release);
    }

    fn touch_dirty_meta(&self, update: impl FnOnce(&mut EgfsDirtyMetaState)) {
        let mut state = self.dirty_meta.lock();
        update(&mut state);
        let data = self.dirty_data_bytes.load(Ordering::Acquire);
        self.publish_dirty_total(&state, data);
    }

    /// 标记单个对象记录为脏 (同一对象重复修改去重).
    fn mark_meta_object(&self, obj_id: u64) {
        self.touch_dirty_meta(|state| {
            state.object_ids.insert(obj_id);
        });
    }

    /// 标记目录组件为脏, 记录当前目录编码长度.
    fn mark_meta_dir(&self, encoded_len: usize) {
        self.touch_dirty_meta(|state| {
            state.dir_bytes = Some(encoded_len);
        });
    }

    /// 标记 xattr 组件为脏, 记录当前编码长度.
    fn mark_meta_xattr(&self, encoded_len: usize) {
        self.touch_dirty_meta(|state| {
            state.xattr_bytes = Some(encoded_len);
        });
    }

    /// 标记快照表为脏, 记录当前编码长度.
    fn mark_meta_snapshot(&self, encoded_len: usize) {
        self.touch_dirty_meta(|state| {
            state.snapshot_bytes = Some(encoded_len);
        });
    }

    /// 标记克隆数据集表为脏, 记录当前编码长度.
    fn mark_meta_clone(&self, encoded_len: usize) {
        self.touch_dirty_meta(|state| {
            state.clone_bytes = Some(encoded_len);
        });
    }

    /// 以当前数据集内存态把全部已物化元数据登记为脏 (修复/回滚等批量改动).
    fn mark_all_metadata_dirty(&self) {
        let (object_ids, dir_bytes, xattr_bytes, clone_entries) = {
            let datasets = self.datasets.lock();
            let mut ids = Vec::new();
            let mut dir_bytes = 0usize;
            let mut xattr_bytes = 0usize;
            for ds in datasets.iter() {
                for obj_id in ds.objset.objects.lock().keys() {
                    ids.push(*obj_id);
                }
                dir_bytes = dir_bytes.saturating_add(ds.dir_zap.encoded_len());
                xattr_bytes = xattr_bytes.saturating_add(ds.xattr_zap.encoded_len());
            }
            (
                ids,
                dir_bytes,
                xattr_bytes,
                datasets.len().saturating_sub(1),
            )
        };
        let snap_len = self.snap_mgr.encoded_len();
        let clone_len = Self::clone_table_len(clone_entries);
        self.touch_dirty_meta(|state| {
            state.object_ids.extend(object_ids);
            state.dir_bytes = Some(dir_bytes);
            state.xattr_bytes = Some(xattr_bytes);
            state.snapshot_bytes = Some(snap_len);
            state.clone_bytes = Some(clone_len);
        });
    }

    fn clone_table_len(count: usize) -> usize {
        HV_DS_TABLE_HEADER_BYTES.saturating_add(count.saturating_mul(HV_DS_RECORD_BYTES))
    }

    /// 清空脏数据/脏元数据追踪并在原子计数中归零.
    fn clear_dirty_tracking(&self) {
        let mut state = self.dirty_meta.lock();
        state.clear();
        self.dirty_data_bytes.store(0, Ordering::Release);
        self.dirty_metadata_bytes.store(0, Ordering::Release);
        self.dirty_bytes.store(0, Ordering::Release);
    }

    fn dir_len_estimate(&self) -> usize {
        let datasets = self.datasets.lock();
        datasets[0].dir_len_estimate()
    }

    fn xattr_len_estimate(&self) -> usize {
        let datasets = self.datasets.lock();
        datasets[0].xattr_len_estimate()
    }

    fn dir_entry_len(name: &str) -> usize {
        name.len().saturating_add(14)
    }

    fn projected_meta_dirty(&self, projection: &EgfsMetaProjection) -> usize {
        let state = self.dirty_meta.lock();
        let mut object_count = state.object_ids.len();
        if let Some(obj_id) = projection.object_id
            && !state.object_ids.contains(&obj_id)
        {
            object_count = object_count.saturating_add(1);
        }
        object_count = object_count.saturating_add(projection.new_objects);
        let dir = projection.dir_bytes.or(state.dir_bytes).unwrap_or(0);
        let xattr = projection.xattr_bytes.or(state.xattr_bytes).unwrap_or(0);
        let snapshot = projection
            .snapshot_bytes
            .or(state.snapshot_bytes)
            .unwrap_or(0);
        let clone = projection.clone_bytes.or(state.clone_bytes).unwrap_or(0);
        object_count
            .saturating_mul(HV_META_OBJ_RECORD_BYTES)
            .saturating_add(dir)
            .saturating_add(xattr)
            .saturating_add(snapshot)
            .saturating_add(clone)
    }

    fn prepare_dirty_budget(
        &self,
        projection: &EgfsMetaProjection,
        extra_data_bytes: usize,
    ) -> i32 {
        let record_bytes = core::mem::size_of::<EgfsZilRecord>();
        let budget = *self.budget.lock();
        if record_bytes > budget.zil_max_bytes || extra_data_bytes > budget.dirty_max_bytes {
            return KernelError::NoSpace.as_i32();
        }
        let mut synced = false;
        loop {
            let projected_meta = self.projected_meta_dirty(projection);
            let data_used = crate::functions::intcast::usize_from_u64(
                self.dirty_data_bytes.load(Ordering::Acquire),
            );
            let dirty_over = data_used
                .saturating_add(extra_data_bytes)
                .saturating_add(projected_meta)
                > budget.dirty_max_bytes;
            let zil_over =
                self.zil.pending_bytes().saturating_add(record_bytes) > budget.zil_max_bytes;
            if !dirty_over && !zil_over {
                return 0;
            }
            if synced {
                return KernelError::NoSpace.as_i32();
            }
            let rc = self.sync();
            if rc != 0 {
                return rc;
            }
            synced = true;
        }
    }

    fn prepare_metadata_budget(&self, projection: &EgfsMetaProjection) -> i32 {
        self.prepare_dirty_budget(projection, 0)
    }

    fn prepare_write_budget(&self, obj_id: u64, extra_dirty: usize) -> i32 {
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            ..EgfsMetaProjection::default()
        };
        self.prepare_dirty_budget(&projection, extra_dirty)
    }

    fn reject_if_read_only(&self) -> Option<i32> {
        self.is_read_only()
            .then(|| KernelError::ReadOnlyFilesystem.as_i32())
    }

    fn alloc_fd(&self) -> Option<usize> {
        let mut fds = self.fds.lock();
        for i in 0..EGFS_MAX_FDS {
            if !fds[i].used {
                let fd = self.next_fd.fetch_add(1, Ordering::AcqRel);
                fds[i].fd = fd;
                fds[i].used = true;
                return Some(i);
            }
        }
        None
    }
}

mod mount;

mod file_ops;

mod dir_ops;

mod xattr_ops;

mod commit;

mod scrub_ops;

mod meta_io;

mod snapshot_ops;
