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

    /// J-03 (2026-09-08, G-10 方案 C): 显式重建 objset — 供FREG恢复钩子
    /// (`egfs_reset` 硬重置 / `egfs_restore` 域恢复) 调用.
    ///
    /// 与幂等化后的 `init()` 不同, `reset()` 是**显式意图**的重建:
    /// 清空数据集后重新初始化 SPA/ZIL/objset. 仅恢复路径调用, 正常挂载
    /// (重复 init) 不再触发重建, 消除"重复 init 静默清空数据" (G-10).
    pub fn reset(&self) {
        crate::slog_warn!(FS, "[EGFS] Hard reset: rebuilding objset (explicit)");
        self.initialized.store(false, Ordering::Release);
        self.mounted.store(false, Ordering::Release);
        self.format_version.store(0, Ordering::Release);
        self.read_only.store(false, Ordering::Release);
        self.snap_mgr.reset();
        self.spa.init("edgine-pool");
        self.apply_budget_limits();
        self.clear_dirty_tracking();
        {
            let mut datasets = self.datasets.lock();
            datasets.clear();
        }
        self.setup_zil_datasets();
        self.root_ds_id.store(0, Ordering::Release);
        self.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
        self.mounted.store(true, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
        crate::slog_info!(FS, "[EGFS] Reset complete: objset rebuilt");
    }

    pub(crate) fn setup_zil_datasets(&self) {
        {
            let mut txg_guard = self.txg_group.lock();
            let mut txg_group = EgfsTxgGroup::new();
            txg_group.init(1);
            *txg_guard = Some(txg_group);
        }
        self.zil.init();
        self.apply_budget_limits();
        self.clear_dirty_tracking();
        {
            let mut datasets = self.datasets.lock();
            let root_ds = EgfsDataset::new(0, "root", 0);
            datasets.push(root_ds);
        }
        let ub_copy = *self.spa.uberblock.lock();
        // deserialize → restore_metadata 自取 datasets 锁, 而 IrqSpinLock 不可重入:
        // 持锁期间调用会在同一核上自旋死等 (二启恢复路径挂死的根因).
        let has_persisted =
            !ub_copy.root_bp.is_null() && self.deserialize_dataset_metadata(&ub_copy.root_bp);
        if !has_persisted {
            let datasets = self.datasets.lock();
            datasets[0].init(0);
        }
    }

    /// 以注入块设备格式化新实例 (可移植核心入口, 分区从 LBA 0 开始).
    ///
    /// 成功后实例已挂载并可直接进行文件读写; 失败返回 `false`.
    pub fn format_with_device(&self, device: Arc<dyn EgfsBlockDevice>) -> bool {
        let asize = device.sector_count().saturating_mul(512);
        self.spa.init("egfs-core");
        if !self.format_on_device(device, 0, 0, asize) {
            return false;
        }
        self.format_version.store(2, Ordering::Release);
        self.read_only.store(false, Ordering::Release);
        self.snap_mgr.reset();
        self.setup_zil_datasets();
        self.root_ds_id.store(0, Ordering::Release);
        self.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
        self.clear_dirty_tracking();
        self.mounted.store(true, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
        true
    }

    pub(crate) fn format_on_device(
        &self,
        device: Arc<dyn EgfsBlockDevice>,
        drive_id: u8,
        part_start: u32,
        asize: u64,
    ) -> bool {
        if device.sector_count() == 0 {
            crate::slog_warn!(FS, "[EGFS] FORMAT: No disk present");
            self.spa.disk_present.store(false, Ordering::Release);
            self.spa.formatted.store(false, Ordering::Release);
            return false;
        }
        self.apply_budget_limits();
        crate::slog_info!(
            FS,
            "[EGFS] FORMAT: Writing fresh EGFS v2 to disk (partition @LBA {})...",
            part_start
        );
        self.spa.disk_present.store(true, Ordering::Release);
        let mut vdev_cfg = crate::functions::fs::egfs::vdev::EgfsVdevConfig::new_disk(
            u16::from(drive_id),
            "disk",
            12,
        );
        vdev_cfg.asize = asize;
        vdev_cfg.partition_start = part_start;
        self.spa.add_vdev_with_device(vdev_cfg, device);
        self.mode.store(EgfsMode::Disk as u8, Ordering::Release);
        let clear_rc = self.spa.clear_uberblock_ring();
        if clear_rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] FORMAT: 清理旧 uberblock 槽位失败 rc={}, 池不可持久化",
                clear_rc
            );
            self.spa.formatted.store(false, Ordering::Release);
            return false;
        }
        let map_rc = self.spa.write_spacemaps_to_disk(1, 2);
        if map_rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] FORMAT: 初始 spacemap 落盘失败 rc={}, 池不可持久化",
                map_rc
            );
            self.spa.formatted.store(false, Ordering::Release);
            return false;
        }
        let rc = self.spa.write_uberblock_to_disk();
        if rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] FORMAT: uberblock 落盘失败 rc={}, 池不可持久化",
                rc
            );
            self.spa.formatted.store(false, Ordering::Release);
            return false;
        }
        self.spa.formatted.store(true, Ordering::Release);
        crate::slog_info!(FS, "[EGFS] FORMAT: Complete");
        true
    }

    /// 以注入块设备挂载实例 (可移植核心入口, 分区从 LBA 0 开始).
    ///
    /// 需要设备上已有有效 uberblock; 无有效 uberblock 返回 `false`.
    pub fn mount_with_device(&self, device: Arc<dyn EgfsBlockDevice>) -> bool {
        let asize = device.sector_count().saturating_mul(512);
        self.spa.init("egfs-core");
        self.mount_on_device(device, 0, 0, asize)
    }

    pub(crate) fn mount_on_device(
        &self,
        device: Arc<dyn EgfsBlockDevice>,
        drive_id: u8,
        part_start: u32,
        asize: u64,
    ) -> bool {
        if device.sector_count() == 0 {
            return false;
        }
        self.apply_budget_limits();
        // vdev 必须先于 uberblock 读注册: SPA 扇区 I/O 的 drive 唯一权威来源是 vdev 列表,
        // 未注册即无 drive ⇒ 128 个槽位全读失败 → 每次启动误判空盘并重新格式化.
        let mut vdev_cfg = crate::functions::fs::egfs::vdev::EgfsVdevConfig::new_disk(
            u16::from(drive_id),
            "disk",
            12,
        );
        vdev_cfg.asize = asize;
        vdev_cfg.partition_start = part_start;
        self.spa.add_vdev_with_device(vdev_cfg, device);
        crate::slog_info!(
            FS,
            "[EGFS] MOUNT: Reading uberblock from disk (partition @LBA {})...",
            part_start
        );
        let Some(mut ub) = self.spa.read_uberblock_from_disk() else {
            crate::slog_warn!(FS, "[EGFS] MOUNT: No valid uberblock found");
            return false;
        };
        let replayed = self.replay_zil_commit(&mut ub);
        if replayed {
            crate::slog_info!(
                FS,
                "[EGFS] MOUNT: ZIL 回放恢复 txg={}, root_bp!=null",
                ub.txg
            );
        }
        crate::slog_info!(FS, "[EGFS] MOUNT: Valid uberblock found (txg={})", ub.txg);
        {
            let mut stored = self.spa.uberblock.lock();
            *stored = ub;
        }
        self.spa.txg_current.store(ub.txg, Ordering::Release);
        // 优先用与 uberblock 同 txg 的持久 spacemap 精确恢复位图; 仅当盘上
        // 旧格式没有 spacemap (或 ZIL 回放抬升了 txg 而快照缺失) 时回退水位模式.
        let map_restored = self.spa.load_spacemaps_from_disk(ub.txg, ub.pool_guid);
        if map_restored {
            self.spa
                .alloc_watermark
                .store(ub.alloc_watermark, Ordering::Release);
        } else {
            self.spa.restore_alloc_watermark(ub.alloc_watermark);
        }
        self.finish_mount(&ub, replayed)
    }

    /// 完成挂载收尾: 恢复 txg/ZIL/数据集状态, 必要时持久化 ZIL 回放结果并置位就绪.
    fn finish_mount(&self, ub: &EgfsUberblock, replayed: bool) -> bool {
        self.spa.formatted.store(true, Ordering::Release);
        self.spa.disk_present.store(true, Ordering::Release);
        self.mode.store(EgfsMode::Disk as u8, Ordering::Release);
        {
            let mut txg_guard = self.txg_group.lock();
            let mut txg_group = EgfsTxgGroup::new();
            txg_group.init(ub.txg);
            *txg_guard = Some(txg_group);
        }
        self.zil.init();
        *self.zil.log_bp.lock() = ub.zil_head_bp;
        self.snap_mgr.reset();
        {
            let mut datasets = self.datasets.lock();
            let root_ds = EgfsDataset::new(0, "root", 0);
            datasets.push(root_ds);
        }
        {
            let root_bp = { self.spa.uberblock.lock().root_bp };
            if root_bp.is_null() {
                let datasets = self.datasets.lock();
                datasets[0].init(0);
                drop(datasets);
                self.format_version.store(2, Ordering::Release);
                self.read_only.store(false, Ordering::Release);
            } else if self.deserialize_dataset_metadata(&root_bp) {
                crate::slog_info!(FS, "[EGFS] MOUNT: Restored dataset from uberblock");
            } else {
                crate::slog_err!(FS, "[EGFS] MOUNT: 元数据解析失败或特性位不兼容, 拒绝挂载");
                return false;
            }
        }
        self.root_ds_id.store(0, Ordering::Release);
        self.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
        if replayed && !self.is_read_only() && self.is_disk_mode() {
            let post_seq = ub.txg.saturating_mul(2).saturating_add(1);
            let map_rc = self.spa.write_spacemaps_to_disk(ub.txg, post_seq);
            if map_rc != 0 {
                crate::slog_warn!(
                    FS,
                    "[EGFS] MOUNT: ZIL 回放后 spacemap 落盘失败 rc={}, 挂载继续",
                    map_rc
                );
            }
            if self.spa.write_uberblock_to_disk() != 0 {
                crate::slog_warn!(FS, "[EGFS] MOUNT: ZIL 回放结果落盘失败, 挂载继续");
            }
        }
        self.clear_dirty_tracking();
        self.mounted.store(true, Ordering::Release);
        self.initialized.store(true, Ordering::Release);
        self.spa
            .state
            .store(EgfsPoolState::Active as u8, Ordering::Release);
        crate::slog_info!(
            FS,
            "[EGFS] MOUNT: Ready (pool_guid={})",
            self.spa.config.lock().guid
        );
        true
    }

    /// 挂载时从 uberblock 的 ZIL head 链寻找未提交的元数据提交记录并恢复根指针.
    fn replay_zil_commit(&self, ub: &mut EgfsUberblock) -> bool {
        let Some(head_dva) = ub.zil_head_bp.get_dva(0).copied() else {
            return false;
        };
        let mut cur_off = head_dva.offset;
        for _ in 0..64 {
            let mut tmp = EgfsBlockPointer::null();
            tmp.set_dva(
                0,
                EgfsDva::new(
                    head_dva.vdev_id,
                    cur_off,
                    crate::functions::intcast::low_u32_from_usize(HV_ZIL_BLOCK_SIZE),
                ),
            );
            let mut buf = vec![0u8; HV_ZIL_BLOCK_SIZE];
            if self.spa.read_bp(&tmp, &mut buf) != 0 {
                break;
            }
            let Some((header, records)) = EgfsZilPersist::read_zil_block(&buf) else {
                break;
            };
            if header.txg < ub.txg {
                break;
            }
            let mut found = None;
            for record in &records {
                if record.txg < ub.txg {
                    continue;
                }
                if let Some((bp, watermark)) = record.decode_commit()
                    && !bp.is_null()
                    && (record.txg > ub.txg || bp.as_bytes() != ub.root_bp.as_bytes())
                {
                    found = Some((record.txg, bp, watermark));
                    break;
                }
            }
            if let Some((txg, bp, watermark)) = found {
                ub.txg = txg;
                ub.root_bp = bp;
                ub.alloc_watermark = ub.alloc_watermark.max(watermark);
                return true;
            }
            if header.next_block == 0 || header.txg <= ub.txg {
                break;
            }
            cur_off = header.next_block;
        }
        false
    }

    /// 是否已初始化.
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// 当前是否运行于磁盘模式.
    pub fn is_disk_mode(&self) -> bool {
        self.mode.load(Ordering::Acquire) == EgfsMode::Disk as u8
    }

    /// 当前盘上元数据格式版本 (0=未格式化, 1=HVM1, 2=HVM2).
    pub fn format_version(&self) -> u32 {
        self.format_version.load(Ordering::Acquire)
    }

    /// 当前挂载是否只读.
    pub fn is_read_only(&self) -> bool {
        self.read_only.load(Ordering::Acquire)
    }

    /// 是否为旧版 v1 (HVM1) 只读挂载.
    pub fn is_legacy_v1(&self) -> bool {
        self.format_version() == 1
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

    /// 打开 egfs 中的对象并分配文件描述符.
    ///
    /// `pwm` 仅在新建对象时记为属主 (`owner_subject`), 不参与放行判定.
    ///
    /// # Errors
    /// 未初始化时返回 `NotInitialized`; 对象不存在时返回 `FileNotFound`;
    /// fd 表满时返回 `NoSpace`.
    pub fn open(&self, path: &str, flags: u32, pwm: u64) -> Result<i32, KernelError> {
        if !self.is_initialized() {
            return Err(KernelError::NotInitialized);
        }
        if flags & 0x0100 != 0
            && let Some(code) = self.reject_if_read_only()
        {
            return Err(KernelError::from_i32(-code));
        }
        let name = path.trim_start_matches('/');
        let existing = {
            let datasets = self.datasets.lock();
            if name.is_empty() {
                // 平坦命名空间无 "" 目录项, 挂载根对应数据集根对象.
                datasets[0].get_root_lazy(&self.spa).map(|obj| obj.obj_id)
            } else {
                datasets[0].lookup_lazy(&self.spa, name)
            }
        };
        let obj_id = if let Some(id) = existing {
            let budget_rc = self.prepare_metadata_budget(&EgfsMetaProjection::default());
            if budget_rc != 0 {
                return Err(KernelError::from_i32(-budget_rc));
            }
            id
        } else {
            if flags & 0x0100 == 0 {
                return Err(KernelError::FileNotFound);
            }
            let dir_projected = self
                .dir_len_estimate()
                .saturating_add(Self::dir_entry_len(name));
            let projection = EgfsMetaProjection {
                new_objects: 1,
                dir_bytes: Some(dir_projected),
                ..EgfsMetaProjection::default()
            };
            let budget_rc = self.prepare_metadata_budget(&projection);
            if budget_rc != 0 {
                return Err(KernelError::from_i32(-budget_rc));
            }
            let datasets = self.datasets.lock();
            let ds = &datasets[0];
            if let Some(id) = ds.lookup_lazy(&self.spa, name) {
                id
            } else {
                let Some(id) = ds.create_file_lazy(&self.spa, name, pwm) else {
                    return Err(KernelError::FileNotFound);
                };
                self.mark_meta_object(id);
                self.mark_meta_dir(ds.dir_zap.encoded_len());
                id
            }
        };
        let obj = {
            let datasets = self.datasets.lock();
            datasets[0].get_obj_lazy(&self.spa, obj_id)
        };
        let Some(obj) = obj else {
            return Err(KernelError::FileNotFound);
        };
        let Some(fd_idx) = self.alloc_fd() else {
            return Err(KernelError::NoSpace);
        };
        {
            let mut fds = self.fds.lock();
            fds[fd_idx].obj_id = obj_id;
            fds[fd_idx].ds_id = self.root_ds_id.load(Ordering::Acquire);
            fds[fd_idx].offset = if flags & 0x0400 != 0 { obj.size } else { 0 };
            fds[fd_idx].flags = flags;
        }
        if !name.is_empty() {
            self.zil.add_record(EgfsZilRecord::new_create(0, 0, name));
        }
        Ok(crate::functions::intcast::low_i32_from_usize(fd_idx))
    }

    /// 关闭描述符并释放槽位, 成功返回 0.
    pub fn close(&self, fd: u32) -> i32 {
        let idx = fd as usize;
        if idx >= EGFS_MAX_FDS {
            return KernelError::InvalidArgument.as_i32();
        }
        // TD-03: 原子 claim-and-clear — 锁内同时检查 used 并清零, 杜绝双 close 穿透
        // 与 alloc_fd 之间的 TOCTOU 竞态.
        {
            let mut fds = self.fds.lock();
            if !fds[idx].used {
                return KernelError::InvalidArgument.as_i32();
            }
            fds[idx].used = false;
            fds[idx].offset = 0;
        }
        0
    }

    /// 从描述符当前偏移读取数据并推进偏移, 返回实际读取字节数.
    ///
    /// 按 4 KiB 逻辑块经间接块树定位, 每块从 ARC 或盘上读取后只复制所需子区间.
    pub fn read(&self, fd: u32, buf: &mut [u8], count: u32) -> i32 {
        let (obj_id, offset) = {
            let fds = self.fds.lock();
            let idx = fd as usize;
            if idx >= EGFS_MAX_FDS || !fds[idx].used {
                return KernelError::InvalidArgument.as_i32();
            }
            (fds[idx].obj_id, fds[idx].offset)
        };
        let Some(obj) = self.object_lazy(obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };
        let available = if offset < obj.size {
            crate::functions::intcast::usize_from_u64(obj.size - offset)
        } else {
            0
        };
        let to_read = (count as usize).min(available).min(buf.len());
        if to_read == 0 {
            return 0;
        }
        let block_size = HV_BTREE_BLOCK_BYTES;
        let mut done = 0usize;
        while done < to_read {
            let cur = offset + done as u64;
            let logical = cur / HV_POOL_BLOCK_SIZE;
            let block_offset = logical * HV_POOL_BLOCK_SIZE;
            let intra = crate::functions::intcast::usize_from_u64(cur - block_offset);
            let chunk = (to_read - done).min(block_size.saturating_sub(intra));
            let block_key = Self::data_arc_key(obj_id, logical);
            buf[done..done + chunk].fill(0);
            if let Some(data) = self.spa.arc.lookup_slice(&block_key) {
                let src_end = intra.saturating_add(chunk).min(data.len());
                let copied = src_end.saturating_sub(intra);
                if copied > 0 {
                    buf[done..done + copied].copy_from_slice(&data[intra..src_end]);
                }
            } else if self.is_disk_mode()
                && !obj.bp.is_null()
                && let Some(data_bp) = block_tree::lookup_block(&self.spa, &obj.bp, logical)
            {
                let mut disk_buf = vec![0u8; block_size];
                if self.spa.read_bp(&data_bp, &mut disk_buf) == 0 {
                    let src_end = intra.saturating_add(chunk).min(disk_buf.len());
                    let copied = src_end.saturating_sub(intra);
                    if copied > 0 {
                        buf[done..done + copied].copy_from_slice(&disk_buf[intra..src_end]);
                    }
                    self.spa
                        .arc
                        .insert(block_key, &disk_buf, EgfsArcBufType::Data);
                }
            }
            done += chunk;
        }
        {
            let mut fds = self.fds.lock();
            fds[fd as usize].offset += to_read as u64;
        }
        crate::functions::intcast::low_i32_from_usize(to_read)
    }

    /// 构造文件数据块的 ARC 键 (数据块以 4 KiB 对齐, 键跨写入稳定).
    fn data_arc_key(obj_id: u64, logical: u64) -> EgfsArcKey {
        // 低 28 位给逻辑块号 (单文件 1 TiB), 高位给对象号; 出生 txg 固定 0 使覆盖写命中同一键.
        EgfsArcKey::new(0, (obj_id << 28) | (logical & 0x0FFF_FFFF), 0)
    }

    /// 向描述符当前偏移写入数据并推进偏移, 返回实际写入字节数.
    ///
    /// 磁盘模式按 4 KiB 逻辑块拆分: 部分块先读旧数据做读改写, 再沿间接块树 COW
    /// 替换根指针; 支持跨块写入、稀疏高位偏移与多级间接块.
    pub fn write(&self, fd: u32, buf: &[u8], count: u32) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let (obj_id, offset, flags) = {
            let fds = self.fds.lock();
            let idx = fd as usize;
            if idx >= EGFS_MAX_FDS || !fds[idx].used {
                return KernelError::InvalidArgument.as_i32();
            }
            (fds[idx].obj_id, fds[idx].offset, fds[idx].flags)
        };
        if flags & 0x0001 != 0 && flags & 0x0002 == 0 {
            return KernelError::PermissionDenied.as_i32();
        }
        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].get_obj_lazy(&self.spa, obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        let to_write = (count as usize).min(buf.len());
        if to_write == 0 {
            return 0;
        }
        let budget_rc = self.prepare_write_budget(obj_id, to_write);
        if budget_rc != 0 {
            return budget_rc;
        }
        let txg = self.spa.current_txg();
        let block_size = HV_BTREE_BLOCK_BYTES;
        let mut new_root = obj.bp;
        let mut new_nblocks = obj.nblocks;
        let mut done = 0usize;
        // 新文件首写走整块树直写快路径: 顺序写全部叶子再自底向上建间接层,
        // 避免逐 4 KiB 块 COW 重复复制路径造成的 O(深度) 写放大与临时空间膨胀.
        if self.is_disk_mode() && new_root.is_null() && offset == 0 {
            let Some(root) = block_tree::write_stream(&self.spa, &buf[..to_write], txg) else {
                return KernelError::NoSpace.as_i32();
            };
            new_root = root;
            new_nblocks = (to_write as u64).div_ceil(HV_POOL_BLOCK_SIZE);
            done = to_write;
        }
        while done < to_write {
            let cur = offset + done as u64;
            let logical = cur / HV_POOL_BLOCK_SIZE;
            let intra = crate::functions::intcast::usize_from_u64(cur % HV_POOL_BLOCK_SIZE);
            let chunk = (to_write - done).min(block_size - intra);
            let key = Self::data_arc_key(obj_id, logical);
            let mut block_buf = vec![0u8; block_size];
            let full_overwrite = intra == 0 && chunk == block_size;
            if self.is_disk_mode() {
                let existing = if new_root.is_null() {
                    None
                } else {
                    block_tree::lookup_block(&self.spa, &new_root, logical)
                };
                if let Some(bp) = existing {
                    if !full_overwrite && self.spa.read_bp(&bp, &mut block_buf) != 0 {
                        return KernelError::Io.as_i32();
                    }
                } else {
                    new_nblocks = new_nblocks.saturating_add(1);
                }
                block_buf[intra..intra + chunk].copy_from_slice(&buf[done..done + chunk]);
                let Some(updated) =
                    block_tree::write_block(&self.spa, &new_root, logical, &block_buf, txg)
                else {
                    return KernelError::NoSpace.as_i32();
                };
                new_root = updated;
                self.spa.arc.insert(key, &block_buf, EgfsArcBufType::Data);
            } else {
                if let Some(cached) = self.spa.arc.lookup_slice(&key) {
                    let n = cached.len().min(block_size);
                    block_buf[..n].copy_from_slice(&cached[..n]);
                } else {
                    new_nblocks = new_nblocks.saturating_add(1);
                }
                block_buf[intra..intra + chunk].copy_from_slice(&buf[done..done + chunk]);
                self.spa.arc.insert(key, &block_buf, EgfsArcBufType::Data);
            }
            done += chunk;
        }
        if self.is_disk_mode() {
            let fp = self.spa.failpoint(EgfsFailPoint::DataWriteAfter);
            if fp != 0 {
                return fp;
            }
        }
        self.finish_write(fd, obj, new_root, new_nblocks, txg, (offset, to_write));
        crate::functions::intcast::low_i32_from_usize(to_write)
    }

    /// 读取对象元数据的惰性副本, 不存在时返回 None.
    fn object_lazy(&self, obj_id: u64) -> Option<EgfsDmuObject> {
        let datasets = self.datasets.lock();
        datasets[0].get_obj_lazy(&self.spa, obj_id)
    }

    /// 把对象元数据写回数据集对象表.
    fn save_object_meta(&self, obj: &EgfsDmuObject) {
        let datasets = self.datasets.lock();
        datasets[0].objset.put_obj(obj);
    }

    /// 把对象块指针登记到当前打开的事务组脏列表.
    fn add_dirty_to_open_txg(&self, bp: EgfsBlockPointer) {
        let txg_guard = self.txg_group.lock();
        if let Some(ref txg_group) = *txg_guard {
            txg_group.add_dirty_to_open(bp);
        }
    }

    /// 提交一次写入后的对象元数据、事务组脏记录与文件偏移推进.
    fn finish_write(
        &self,
        fd: u32,
        mut obj: EgfsDmuObject,
        new_root: EgfsBlockPointer,
        new_nblocks: u64,
        txg: u64,
        range: (u64, usize),
    ) {
        let (offset, to_write) = range;
        if self.is_disk_mode() {
            obj.cow_bp(new_root, txg);
        } else {
            obj.birth_txg = txg;
            obj.dirty = true;
        }
        obj.nblocks = new_nblocks;
        obj.size = (offset + to_write as u64).max(obj.size);
        // Framekernel P2.2.2: 使用 safe timestamp() 替代 extern "C" timer_get_ticks
        obj.mtime = crate::arch!(timestamp());
        self.save_object_meta(&obj);
        self.add_dirty_data(to_write);
        self.mark_meta_object(obj.obj_id);
        self.add_dirty_to_open_txg(obj.bp);
        self.zil.add_record(EgfsZilRecord::new_write(
            txg,
            obj.obj_id,
            offset,
            crate::functions::intcast::low_u32_from_usize(to_write),
        ));
        {
            let mut fds = self.fds.lock();
            fds[fd as usize].offset += to_write as u64;
        }
    }

    /// 截断或扩展文件到 `new_size` 字节, 成功返回 0.
    ///
    /// 扩展到更大尺寸按稀疏空洞处理; 缩小时重建前缀块树并延迟回收旧树,
    /// 最后一个部分块尾部清零, 保证越界字节读为零.
    pub fn truncate(&self, path: &str, new_size: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let Ok(obj_id) = self.resolve_existing_object(path) else {
            return KernelError::FileNotFound.as_i32();
        };
        let Some(mut obj) = self.object_lazy(obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };
        if obj.obj_type == EgfsObjType::Dir {
            return KernelError::IsDirectory.as_i32();
        }
        if obj.obj_type != EgfsObjType::File {
            return KernelError::InvalidArgument.as_i32();
        }
        if obj.size == new_size {
            return 0;
        }
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let txg = self.spa.current_txg();
        let old_root = obj.bp;
        if new_size == 0 {
            if !old_root.is_null() {
                self.spa.defer_free_tree(&old_root);
            }
            obj.cow_bp(EgfsBlockPointer::null(), txg);
            obj.nblocks = 0;
        } else if new_size < obj.size {
            let mut new_root = EgfsBlockPointer::null();
            let mut new_nblocks = 0u64;
            let blocks = new_size.div_ceil(HV_POOL_BLOCK_SIZE);
            let tail = new_size % HV_POOL_BLOCK_SIZE;
            for logical in 0..blocks {
                let Some(bp) = block_tree::lookup_block(&self.spa, &old_root, logical) else {
                    continue;
                };
                let mut block = vec![0u8; HV_BTREE_BLOCK_BYTES];
                if self.spa.read_bp(&bp, &mut block) != 0 {
                    return KernelError::Io.as_i32();
                }
                if logical + 1 == blocks && tail != 0 {
                    let tail = crate::functions::intcast::usize_from_u64(tail);
                    block[tail..].fill(0);
                }
                let Some(updated) =
                    block_tree::write_block(&self.spa, &new_root, logical, &block, txg)
                else {
                    return KernelError::NoSpace.as_i32();
                };
                new_root = updated;
                new_nblocks = new_nblocks.saturating_add(1);
                self.spa.arc.insert(
                    Self::data_arc_key(obj_id, logical),
                    &block,
                    EgfsArcBufType::Data,
                );
            }
            if !old_root.is_null() {
                self.spa.defer_free_tree(&old_root);
            }
            obj.cow_bp(new_root, txg);
            obj.nblocks = new_nblocks;
        } else {
            obj.cow_bp(old_root, txg);
        }
        obj.size = new_size;
        obj.mtime = crate::arch!(timestamp());
        self.save_object_meta(&obj);
        self.mark_meta_object(obj_id);
        self.add_dirty_to_open_txg(obj.bp);
        self.zil.add_record(EgfsZilRecord::new_setattr(txg, obj_id));
        0
    }

    /// 创建目录, 成功返回 0.
    pub fn mkdir(&self, path: &str, pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let name = path.trim_start_matches('/');
        let dir_projected = self
            .dir_len_estimate()
            .saturating_add(Self::dir_entry_len(name));
        let projection = EgfsMetaProjection {
            new_objects: 1,
            dir_bytes: Some(dir_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        ds.create_dir_lazy(&self.spa, name, pwm).map_or_else(
            || KernelError::Io.as_i32(),
            |obj_id| {
                self.mark_meta_object(obj_id);
                self.mark_meta_dir(ds.dir_zap.encoded_len());
                let txg = self.spa.current_txg();
                self.zil.add_record(EgfsZilRecord::new_mkdir(txg, 0, name));
                // 返回对象号会被 fs_mkdir 适配器读成失败 (它只认 0), 而目录其实已建:
                // 查返回码的调用方 (init 切根前建 put_old) 因此恒判 mkdir 失败.
                0
            },
        )
    }

    /// 删除文件或目录项, 成功返回 0.
    pub fn unlink(&self, path: &str, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let name = path.trim_start_matches('/');
        let obj_id = {
            let datasets = self.datasets.lock();
            datasets[0].lookup_lazy(&self.spa, name)
        };
        let Some(obj_id) = obj_id else {
            return KernelError::FileNotFound.as_i32();
        };
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            dir_bytes: Some(self.dir_len_estimate()),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let mut obj = {
            let datasets = self.datasets.lock();
            match datasets[0].get_obj_lazy(&self.spa, obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        let free_tree = {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];
            let free_tree = if obj.link_count > 1 && obj.obj_type != EgfsObjType::Dir {
                obj.link_count -= 1;
                obj.dirty = true;
                if !ds.objset.put_obj(&obj) {
                    return KernelError::Io.as_i32();
                }
                if !ds.ensure_dir_loaded(&self.spa) || !ds.dir_zap.remove(name) {
                    return KernelError::Io.as_i32();
                }
                false
            } else {
                if !ds.unlink_lazy(&self.spa, name) {
                    return KernelError::Io.as_i32();
                }
                !obj.bp.is_null()
            };
            self.mark_meta_object(obj_id);
            self.mark_meta_dir(ds.dir_zap.encoded_len());
            free_tree
        };
        let txg = self.spa.current_txg();
        if free_tree {
            // 旧块树延迟到提交成功后再回收; 有快照/克隆引用时由 sync 保留队列.
            self.spa.defer_free_tree(&obj.bp);
        }
        self.zil.add_record(EgfsZilRecord::new_remove(txg, 0, name));
        0
    }

    /// 查询路径对应对象元数据, 不存在时返回 None.
    pub fn stat(&self, path: &str, _pwm: u64) -> Option<EgfsDmuObject> {
        if !self.is_initialized() {
            return None;
        }
        let name = path.trim_start_matches('/');
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        // 平坦命名空间里没有 "" 这个 ZAP 键, 但挂载根 "/" 必须可 stat:
        // pivot_root 的 require_directory 判的就是新根 (挂载点) 本身.
        if name.is_empty() {
            return ds.get_root_lazy(&self.spa);
        }
        let obj_id = ds.lookup_lazy(&self.spa, name)?;
        ds.get_obj_lazy(&self.spa, obj_id)
    }

    /// 修改文件权限位, 成功返回 0.
    pub fn chmod(&self, path: &str, mode: u16, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let Ok(obj_id) = self.resolve_existing_object(path) else {
            return KernelError::FileNotFound.as_i32();
        };
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }

        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];

        let Some(mut obj) = ds.get_obj_lazy(&self.spa, obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };

        obj.access_bits = mode;
        // Framekernel P2.2.2: 安全时间戳
        obj.ctime = crate::arch!(timestamp());
        obj.dirty = true;

        if ds.objset.put_obj(&obj) {
            self.mark_meta_object(obj_id);
            return 0;
        }

        KernelError::Io.as_i32()
    }

    /// 修改文件属主, 成功返回 0.
    pub fn chown(&self, path: &str, owner_subject: u64, pwm: u64) -> i32 {
        self.chown_ext(path, owner_subject, 0, pwm)
    }

    /// 同时修改文件属主与属组, 成功返回 0.
    pub fn chown_ext(&self, path: &str, owner_subject: u64, group_subject: u64, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let Ok(obj_id) = self.resolve_existing_object(path) else {
            return KernelError::FileNotFound.as_i32();
        };
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }

        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];

        let Some(mut obj) = ds.get_obj_lazy(&self.spa, obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };

        obj.owner_subject = owner_subject;
        if group_subject != 0 {
            obj.group_subject = group_subject;
        }
        // Framekernel P2.2.2: 安全时间戳
        obj.ctime = crate::arch!(timestamp());
        obj.dirty = true;

        if ds.objset.put_obj(&obj) {
            self.mark_meta_object(obj_id);
            return 0;
        }

        KernelError::Io.as_i32()
    }

    /// 设置文件时间戳 (utimensat, POSIX 语义)
    ///
    /// `atime` / `mtime` 为 `u64::MAX` 时表示该字段不修改 (对应 utimensat 的
    /// `UTIME_OMIT` 语义).
    ///
    /// # Errors
    /// 未初始化时返回 `NotInitialized`; 路径不存在返回 `FileNotFound`;
    /// 元数据落盘失败返回 `Io`.
    pub fn set_times(
        &self,
        path: &str,
        atime: u64,
        mtime: u64,
        _pwm: u64,
    ) -> Result<(), KernelError> {
        if !self.is_initialized() {
            return Err(KernelError::NotInitialized);
        }
        if let Some(code) = self.reject_if_read_only() {
            return Err(KernelError::from_i32(-code));
        }
        let Ok(obj_id) = self.resolve_existing_object(path) else {
            return Err(KernelError::FileNotFound);
        };
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return Err(KernelError::from_i32(-budget_rc));
        }

        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];

        let Some(mut obj) = ds.get_obj_lazy(&self.spa, obj_id) else {
            return Err(KernelError::FileNotFound);
        };

        if atime != u64::MAX {
            obj.atime = atime;
        }
        if mtime != u64::MAX {
            obj.mtime = mtime;
        }
        obj.ctime = crate::arch!(timestamp());
        obj.dirty = true;

        if ds.objset.put_obj(&obj) {
            self.mark_meta_object(obj_id);
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    /// 重命名文件或目录, 成功返回 0.
    pub fn rename(&self, old_path: &str, new_path: &str, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let old_name = old_path.trim_start_matches('/');
        let new_name = new_path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup_lazy(&self.spa, old_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        {
            let datasets = self.datasets.lock();
            if datasets[0].lookup_lazy(&self.spa, new_name).is_some() {
                return KernelError::AlreadyExists.as_i32();
            }
        }
        let dir_projected = self
            .dir_len_estimate()
            .saturating_add(Self::dir_entry_len(new_name));
        let projection = EgfsMetaProjection {
            dir_bytes: Some(dir_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }

        {
            let datasets = self.datasets.lock();
            let ds = &datasets[0];
            if !ds.ensure_dir_loaded(&self.spa) {
                return KernelError::Io.as_i32();
            }
            if !ds.dir_zap.remove(old_name) {
                return KernelError::FileNotFound.as_i32();
            }
            if !ds.dir_zap.insert_u64(new_name, obj_id) {
                return KernelError::NoSpace.as_i32();
            }
            self.mark_meta_dir(ds.dir_zap.encoded_len());
        }

        let txg = self.spa.current_txg();
        self.zil
            .add_record(EgfsZilRecord::new_rename(txg, 0, old_name, new_name));

        0
    }

    /// 创建符号链接, 成功返回 0.
    pub fn symlink(&self, target: &str, linkpath: &str, pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let link_name = linkpath.trim_start_matches('/');
        {
            let datasets = self.datasets.lock();
            if datasets[0].lookup_lazy(&self.spa, link_name).is_some() {
                return KernelError::AlreadyExists.as_i32();
            }
        }
        let dir_projected = self
            .dir_len_estimate()
            .saturating_add(Self::dir_entry_len(link_name));
        let projection = EgfsMetaProjection {
            new_objects: 1,
            dir_bytes: Some(dir_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }

        let obj_id = {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];

            match ds.objset.alloc_obj(EgfsObjType::Symlink, pwm) {
                Some(id) => id,
                None => return KernelError::NoSpace.as_i32(),
            }
        };

        {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];

            if let Some(mut obj) = ds.objset.get_obj(obj_id) {
                obj.obj_type = EgfsObjType::Symlink;
                obj.size = target.len() as u64;
                obj.dirty = true;
                ds.objset.put_obj(&obj);
            }

            let target_bytes = target.as_bytes();
            let txg = self.spa.current_txg();
            let cksum_type = EgfsCksumType::Fletcher4;
            let comp_type = EgfsCompType::Off;

            if let Some(new_bp) =
                self.spa
                    .allocate(target_bytes.len() as u64, cksum_type, comp_type, txg)
                && let Some(mut obj) = ds.objset.get_obj(obj_id)
            {
                obj.bp = new_bp;
                ds.objset.put_obj(&obj);
            }

            if !ds.link_lazy(&self.spa, link_name, obj_id) {
                return KernelError::Io.as_i32();
            }
            self.mark_meta_object(obj_id);
            self.mark_meta_dir(ds.dir_zap.encoded_len());
        }

        let txg = self.spa.current_txg();
        self.zil
            .add_record(EgfsZilRecord::new_symlink(txg, 0, link_name, target));

        0
    }

    /// 创建硬链接, 成功返回 0.
    pub fn link(&self, old_path: &str, new_path: &str, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let old_name = old_path.trim_start_matches('/');
        let new_name = new_path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup_lazy(&self.spa, old_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].get_obj_lazy(&self.spa, obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        if obj.obj_type == EgfsObjType::Dir {
            return KernelError::IsDirectory.as_i32();
        }

        {
            let datasets = self.datasets.lock();
            if datasets[0].lookup_lazy(&self.spa, new_name).is_some() {
                return KernelError::AlreadyExists.as_i32();
            }
        }
        let dir_projected = self
            .dir_len_estimate()
            .saturating_add(Self::dir_entry_len(new_name));
        let projection = EgfsMetaProjection {
            object_id: Some(obj_id),
            dir_bytes: Some(dir_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }

        {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];

            if let Some(mut obj) = ds.get_obj_lazy(&self.spa, obj_id) {
                obj.link_count += 1;
                obj.dirty = true;
                ds.objset.put_obj(&obj);
            }

            if !ds.link_lazy(&self.spa, new_name, obj_id) {
                return KernelError::Io.as_i32();
            }
            self.mark_meta_object(obj_id);
            self.mark_meta_dir(ds.dir_zap.encoded_len());
        }

        let txg = self.spa.current_txg();
        self.zil
            .add_record(EgfsZilRecord::new_link(txg, 0, new_name, obj_id));

        0
    }

    /// 读取符号链接目标, 返回写入缓冲区的字节数.
    pub fn readlink(&self, path: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let name = path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup_lazy(&self.spa, name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].get_obj_lazy(&self.spa, obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        if obj.obj_type != EgfsObjType::Symlink {
            return KernelError::InvalidArgument.as_i32();
        }

        if obj.bp.is_null() {
            return 0;
        }

        let target_len = crate::functions::intcast::usize_from_u64(obj.size);
        let to_read = target_len.min(buf.len());

        let block_key = EgfsArcKey::new(0, 0, obj.birth_txg);
        if let Some(data) = self.spa.arc.lookup_slice(&block_key) {
            let n = to_read.min(data.len());
            buf[..n].copy_from_slice(&data[..n]);
            // 缓存条目短于请求长度时, 尾部按稀疏块补零.
            buf[n..to_read].fill(0);
            return crate::functions::intcast::low_i32_from_usize(to_read);
        }

        KernelError::Io.as_i32()
    }

    /// 解析已存在的路径到对象编号.
    fn resolve_existing_object(&self, path: &str) -> Result<u64, KernelError> {
        if !self.is_initialized() {
            return Err(KernelError::NotInitialized);
        }
        let obj_name = path.trim_start_matches('/');
        let datasets = self.datasets.lock();
        let obj_id = datasets[0]
            .lookup_lazy(&self.spa, obj_name)
            .ok_or(KernelError::FileNotFound)?;
        if datasets[0].get_obj_lazy(&self.spa, obj_id).is_none() {
            return Err(KernelError::FileNotFound);
        }
        Ok(obj_id)
    }

    fn xattr_key(obj_id: u64, name: &str) -> alloc::string::String {
        alloc::format!("{obj_id}:{name}")
    }

    fn validate_xattr_name(name: &str) -> Result<(), KernelError> {
        if name.is_empty() || name.as_bytes().contains(&0) {
            return Err(KernelError::InvalidArgument);
        }
        if name.len() > 255 {
            return Err(KernelError::NameTooLong);
        }
        Ok(())
    }

    /// 设置扩展属性 (真实值存入独立 xattr 表); 成功返回 0.
    pub fn setxattr(&self, path: &str, name: &str, value: &[u8], _pwm: u64) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        if value.len() > 64 * 1024 {
            return KernelError::NoSpace.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let key = Self::xattr_key(obj_id, name);
        let xattr_projected = self
            .xattr_len_estimate()
            .saturating_add(key.len())
            .saturating_add(value.len())
            .saturating_add(6);
        let projection = EgfsMetaProjection {
            xattr_bytes: Some(xattr_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let datasets = self.datasets.lock();
        if !datasets[0].ensure_xattr_loaded(&self.spa) {
            return KernelError::Io.as_i32();
        }
        if datasets[0].xattr_zap.insert(&key, value) {
            self.mark_meta_xattr(datasets[0].xattr_zap.encoded_len());
            0
        } else {
            KernelError::NoSpace.as_i32()
        }
    }

    /// 获取扩展属性; 缓冲不足返回 `-ERANGE` (-34).
    pub fn getxattr(&self, path: &str, name: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let key = Self::xattr_key(obj_id, name);
        let value = {
            let datasets = self.datasets.lock();
            if !datasets[0].ensure_xattr_loaded(&self.spa) {
                return KernelError::Io.as_i32();
            }
            datasets[0].xattr_zap.lookup(&key)
        };
        let Some(value) = value else {
            return KernelError::FileNotFound.as_i32();
        };
        if buf.len() < value.len() {
            return -34;
        }
        buf[..value.len()].copy_from_slice(&value);
        crate::functions::intcast::low_i32_from_usize(value.len())
    }

    /// 列出对象全部扩展属性名 (NUL 分隔); 缓冲不足返回 `-ERANGE` (-34).
    pub fn listxattr(&self, path: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let prefix = alloc::format!("{obj_id}:");
        let (names, total) = {
            let datasets = self.datasets.lock();
            if !datasets[0].ensure_xattr_loaded(&self.spa) {
                return KernelError::Io.as_i32();
            }
            let mut names = Vec::new();
            let mut total = 0usize;
            for key in datasets[0].xattr_zap.keys() {
                if let Some(name) = key.strip_prefix(&prefix) {
                    total = total.saturating_add(name.len() + 1);
                    names.push(alloc::string::String::from(name));
                }
            }
            names.sort();
            (names, total)
        };
        if buf.len() < total {
            return -34;
        }
        let mut offset = 0usize;
        for name in names {
            let bytes = name.as_bytes();
            buf[offset..offset + bytes.len()].copy_from_slice(bytes);
            buf[offset + bytes.len()] = 0;
            offset += bytes.len() + 1;
        }
        crate::functions::intcast::low_i32_from_usize(offset)
    }

    /// 删除扩展属性; 不存在返回 `FileNotFound`.
    pub fn removexattr(&self, path: &str, name: &str, _pwm: u64) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = Self::validate_xattr_name(name) {
            return err.as_i32();
        }
        let obj_id = match self.resolve_existing_object(path) {
            Ok(id) => id,
            Err(err) => return err.as_i32(),
        };
        let key = Self::xattr_key(obj_id, name);
        let projection = EgfsMetaProjection {
            xattr_bytes: Some(self.xattr_len_estimate()),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let datasets = self.datasets.lock();
        if !datasets[0].ensure_xattr_loaded(&self.spa) {
            return KernelError::Io.as_i32();
        }
        if datasets[0].xattr_zap.remove(&key) {
            self.mark_meta_xattr(datasets[0].xattr_zap.encoded_len());
            0
        } else {
            KernelError::FileNotFound.as_i32()
        }
    }

    /// 同步所有未提交数据 (提交事务组并落盘), 成功返回 0.
    ///
    /// 磁盘模式下元数据序列化失败或 uberblock 落盘失败均返回错误码 ——
    /// 恒返 0 会把"数据没落盘"读成"已同步" (数据丢失级静默失败).
    pub fn sync(&self) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        // 只读挂载来自 v1 或未知 ro_compat 特性位: 绝不能借同步流程改写盘上格式.
        if self.is_read_only() {
            return 0;
        }
        let txg = self.spa.advance_txg();
        let meta_commit = self.serialize_dataset_metadata(txg);
        let meta_bp = meta_commit.as_ref().map(|(bp, _)| *bp);
        if self.is_disk_mode() && meta_bp.is_none() {
            crate::slog_err!(
                FS,
                "[EGFS] sync: 元数据序列化/落盘失败 (txg={}), 本次提交未持久化",
                txg
            );
            return KernelError::Io.as_i32();
        }
        let mut old_root_for_reclaim = EgfsBlockPointer::null();
        if self.is_disk_mode()
            && let Some(bp) = meta_bp
        {
            let Some(old_root) = self.commit_pre_uberblock(txg, &bp) else {
                return KernelError::Io.as_i32();
            };
            old_root_for_reclaim = old_root;
        }
        let rc = self.commit_final_uberblock(txg, meta_bp);
        if rc == 0 {
            self.zil.sync(txg);
            self.clear_dirty_tracking();
            if let Some((bp, header)) = &meta_commit {
                self.reclaim_after_commit(*bp, old_root_for_reclaim, txg);
                self.install_after_commit(bp, header);
            }
        } else if self.is_disk_mode() {
            // 最终提交失败: 内存 uberblock 保持在中间态 (旧根 + 新 zil_head),
            // 让下次挂载按 ZIL 重放恢复本次事务.
            let mut ub = self.spa.uberblock.lock();
            ub.alloc_watermark = self.spa.alloc_watermark();
        }
        {
            let mut txg_guard = self.txg_group.lock();
            if let Some(ref mut txg_group) = *txg_guard {
                txg_group.transition();
            }
        }
        self.spa.arc.flush_dirty();
        rc
    }

    /// 写 ZIL 提交块与提交前 spacemap, 再写中间 uberblock; 失败时回滚内存状态.
    fn commit_pre_uberblock(&self, txg: u64, bp: &EgfsBlockPointer) -> Option<EgfsBlockPointer> {
        let (old_txg, old_root, old_watermark, old_head, prev_off) = {
            let ub = self.spa.uberblock.lock();
            (
                ub.txg,
                ub.root_bp,
                ub.alloc_watermark,
                ub.zil_head_bp,
                ub.zil_head_bp.get_dva(0).map_or(0, |dva| dva.offset),
            )
        };
        let Some(zbp) = self.write_zil_commit_block(txg, bp, prev_off) else {
            crate::slog_err!(FS, "[EGFS] sync: ZIL 提交块写入失败 (txg={})", txg);
            return None;
        };
        // 提交前 spacemap: 必须早于任何 txg=T 的 uberblock 落盘, 保证
        // 中间态/ZIL 回放恢复出的新根所分配的块不会被当成空闲块复用.
        let pre_seq = txg.saturating_mul(2);
        let map_rc = self.spa.write_spacemaps_to_disk(txg, pre_seq);
        if map_rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] sync: 提交前 spacemap 写入失败 (txg={}) rc={}",
                txg,
                map_rc
            );
            self.spa.free(&zbp, txg);
            return None;
        }
        // 写中间 uberblock 之前必须先把 ZIL 提交块、元数据与 spacemap 刷到介质:
        // 否则掉电时设备可能只保留了中间 uberblock, 让 zil_head 指向半写 ZIL 块.
        let pre_flush_rc = self.spa.flush_device();
        if pre_flush_rc != 0 {
            crate::slog_err!(
                FS,
                "[EGFS] sync: 提交前持久化屏障失败 (txg={}) rc={}",
                txg,
                pre_flush_rc
            );
            self.spa.free(&zbp, txg);
            return None;
        }
        // 中间 uberblock: 推进 txg 与 zil_head, 但根元数据仍指向旧版本;
        // 若最终 uberblock 未落盘, 挂载可经 zil_head 找到提交记录并重放.
        {
            let mut ub = self.spa.uberblock.lock();
            ub.txg = txg;
            ub.zil_head_bp = zbp;
        }
        if self.spa.write_uberblock_to_disk() != 0 {
            let mut ub = self.spa.uberblock.lock();
            ub.txg = old_txg;
            ub.root_bp = old_root;
            ub.alloc_watermark = old_watermark;
            ub.zil_head_bp = old_head;
            drop(ub);
            self.spa.txg_current.store(old_txg, Ordering::Release);
            return None;
        }
        *self.zil.log_bp.lock() = zbp;
        Some(old_root)
    }

    /// 更新最终 uberblock 并落盘 (内存模式不写盘).
    fn commit_final_uberblock(&self, txg: u64, meta_bp: Option<EgfsBlockPointer>) -> i32 {
        {
            let mut ub = self.spa.uberblock.lock();
            ub.txg = txg;
            ub.timestamp = crate::arch!(timestamp());
            ub.alloc_watermark = self.spa.alloc_watermark();
            if let Some(bp) = meta_bp {
                ub.root_bp = bp;
            }
        }
        if self.is_disk_mode() {
            self.spa.write_uberblock_to_disk()
        } else {
            0
        }
    }

    /// 提交成功后释放已物化元数据缓存, 改由新头部按需加载.
    fn install_after_commit(&self, bp: &EgfsBlockPointer, header: &EgfsMetadataHeaderV2) {
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        ds.install_lazy_metadata(Self::lazy_from_header(header), header.next_obj_id);
        *ds.root_bp.lock() = *bp;
    }

    /// 提交成功后切换当前根, 并在无快照/克隆引用时回收过期块并刷新 spacemap.
    fn reclaim_after_commit(&self, bp: EgfsBlockPointer, old_root: EgfsBlockPointer, txg: u64) {
        {
            let datasets = self.datasets.lock();
            *datasets[0].root_bp.lock() = bp;
        }
        self.defer_old_metadata_root(&old_root);
        let reclaimable = {
            let datasets = self.datasets.lock();
            datasets.len() == 1 && self.snap_mgr.list_snapshots(0).is_empty()
        };
        if reclaimable {
            let released = self.spa.release_deferred_frees();
            if released > 0 {
                crate::slog_debug!(FS, "[EGFS] sync: 回收过期块 {} 个 (txg={})", released, txg);
            }
            let post_seq = txg.saturating_mul(2).saturating_add(1);
            let map_rc = self.spa.write_spacemaps_to_disk(txg, post_seq);
            if map_rc != 0 {
                crate::slog_warn!(
                    FS,
                    "[EGFS] sync: 提交后 spacemap 更新失败 rc={} (下次同步重试)",
                    map_rc
                );
            }
        }
    }

    /// 遍历当前 uberblock 可达的元数据、对象数据与快照块树并验证校验和.
    #[must_use]
    pub fn scrub_disk(&self) -> EgfsScrubReport {
        let mut report = EgfsScrubReport::default();
        if !self.is_disk_mode() {
            return report;
        }
        let ub = { *self.spa.uberblock.lock() };
        if !ub.is_valid() || ub.root_bp.is_null() {
            report.metadata_ok = ub.is_valid();
            return report;
        }
        verify_bp_tree(&self.spa, &ub.root_bp, &mut report);
        let phys = usize::try_from(ub.root_bp.prop.physical_size).unwrap_or(0);
        if phys == 0 {
            return report;
        }
        let mut meta = vec![0u8; phys];
        if self.spa.read_bp(&ub.root_bp, &mut meta) != 0 || meta.len() < 4 {
            return report;
        }
        if &meta[..4] == HV_META_MAGIC_V2 {
            let Some(header) = EgfsMetadataHeaderV2::decode(&meta) else {
                return report;
            };
            report.metadata_ok = true;
            for bp in [
                &header.obj_bp,
                &header.dir_bp,
                &header.xattr_bp,
                &header.snap_bp,
                &header.dataset_bp,
            ] {
                verify_bp_tree(&self.spa, bp, &mut report);
            }
            let Some(parsed) = self.parse_dataset_metadata(&ub.root_bp) else {
                report.metadata_ok = false;
                return report;
            };
            for obj in &parsed.objects {
                if obj.used && obj.obj_type == EgfsObjType::File {
                    verify_bp_tree(&self.spa, &obj.bp, &mut report);
                }
            }
            if let Some((snaps, _)) = &parsed.snapshots {
                for snap in snaps {
                    verify_bp_tree(&self.spa, &snap.root_bp, &mut report);
                }
            }
            for clone in &parsed.clone_datasets {
                verify_bp_tree(&self.spa, &clone.root_bp, &mut report);
            }
        } else if &meta[..4] == HV_META_MAGIC_V1 {
            report.metadata_ok = self.parse_dataset_metadata(&ub.root_bp).is_some();
        }
        report
    }

    /// 在线 fsck: 检查 uberblock、根元数据与所有可达块树的一致性.
    #[must_use]
    pub fn fsck_disk(&self) -> EgfsFsckReport {
        let mut report = EgfsFsckReport::default();
        if !self.is_disk_mode() {
            report.errors.push("not mounted in disk mode".into());
            return report;
        }
        let ub = { *self.spa.uberblock.lock() };
        report.uberblock_ok = ub.is_valid() && ub.verify_checksum();
        if !report.uberblock_ok {
            report
                .errors
                .push("uberblock invalid or checksum mismatch".into());
        }
        report.scrub = self.scrub_disk();
        report.metadata_ok = report.scrub.metadata_ok;
        if !report.metadata_ok {
            report
                .errors
                .push("metadata header or streams invalid".into());
        }
        if self.is_disk_mode() {
            self.check_zil_tail(&ub, &mut report);
            self.check_references(&mut report);
        }
        if report.scrub.blocks_corrupt > 0 {
            report.errors.push(alloc::format!(
                "{} corrupt block(s)",
                report.scrub.blocks_corrupt
            ));
        }
        report
    }

    /// 检查 uberblock 的 ZIL 提交链尾部 (逐块读取并校验头尾 CRC).
    fn check_zil_tail(&self, ub: &EgfsUberblock, report: &mut EgfsFsckReport) {
        report.checks.zil_ok = true;
        let Some(head_dva) = ub.zil_head_bp.get_dva(0).copied() else {
            return;
        };
        let mut cur_off = head_dva.offset;
        let mut seen = BTreeSet::new();
        for depth in 0..64usize {
            if !seen.insert(cur_off) {
                report.checks.zil_ok = false;
                report.errors.push(alloc::format!(
                    "ZIL chain cycle at offset {cur_off} (depth {depth})"
                ));
                return;
            }
            let mut tmp = EgfsBlockPointer::null();
            tmp.set_dva(
                0,
                EgfsDva::new(
                    head_dva.vdev_id,
                    cur_off,
                    crate::functions::intcast::low_u32_from_usize(HV_ZIL_BLOCK_SIZE),
                ),
            );
            let mut buf = vec![0u8; HV_ZIL_BLOCK_SIZE];
            if self.spa.read_bp(&tmp, &mut buf) != 0 {
                report.checks.zil_ok = false;
                report.errors.push(alloc::format!(
                    "ZIL block unreadable at offset {cur_off} (depth {depth})"
                ));
                return;
            }
            let Some((header, _)) = EgfsZilPersist::read_zil_block(&buf) else {
                report.checks.zil_ok = false;
                report.errors.push(alloc::format!(
                    "ZIL block checksum/header invalid at offset {cur_off} (depth {depth})"
                ));
                return;
            };
            if header.next_block == 0 {
                return;
            }
            cur_off = header.next_block;
        }
    }

    fn expected_link_count(obj: &EgfsDmuObject, ref_count: u32) -> Option<u32> {
        if obj.obj_id == HV_DMU_OBJ_ROOT {
            return Some(2);
        }
        if obj.obj_id == HV_DMU_OBJ_META {
            return Some(1);
        }
        if ref_count == 0 {
            return None;
        }
        if obj.obj_type == EgfsObjType::Dir {
            Some(2)
        } else {
            Some(ref_count)
        }
    }

    fn check_dataset_dir_entries(
        ds_id: u64,
        dir_zap: &EgfsZap,
        objs: &BTreeMap<u64, EgfsDmuObject>,
        errors: &mut Vec<alloc::string::String>,
    ) -> (bool, BTreeMap<u64, u32>) {
        let mut ok = true;
        let mut refs = BTreeMap::new();
        for (name, value) in dir_zap.entries() {
            if value.len() != 8 {
                ok = false;
                errors.push(alloc::format!(
                    "dataset {ds_id} dir entry '{name}' has invalid value length"
                ));
                continue;
            }
            let obj_id = u64::from_le_bytes(value.as_slice().try_into().unwrap_or([0u8; 8]));
            *refs.entry(obj_id).or_insert(0) += 1;
            let exists = objs
                .get(&obj_id)
                .is_some_and(|obj| obj.used && obj.obj_id == obj_id);
            if !exists {
                ok = false;
                errors.push(alloc::format!(
                    "dataset {ds_id} dir entry '{name}' references missing object {obj_id}"
                ));
            }
        }
        (ok, refs)
    }

    fn check_dataset_objects(
        ds_id: u64,
        objs: &BTreeMap<u64, EgfsDmuObject>,
        refs: &BTreeMap<u64, u32>,
        errors: &mut Vec<alloc::string::String>,
    ) -> bool {
        let mut ok = true;
        for (obj_id, obj) in objs {
            if *obj_id != obj.obj_id {
                ok = false;
                errors.push(alloc::format!(
                    "dataset {ds_id} object table key {obj_id} mismatches record id {}",
                    obj.obj_id
                ));
            }
            if !obj.used {
                ok = false;
                errors.push(alloc::format!(
                    "dataset {ds_id} object {obj_id} is marked unused but still present"
                ));
                continue;
            }
            let ref_count = refs.get(obj_id).copied().unwrap_or(0);
            match Self::expected_link_count(obj, ref_count) {
                None => {
                    ok = false;
                    errors.push(alloc::format!(
                        "dataset {ds_id} object {obj_id} is orphaned (no dir entry)"
                    ));
                }
                Some(expected) if obj.link_count != expected => {
                    ok = false;
                    errors.push(alloc::format!(
                        "dataset {ds_id} object {obj_id} link_count {} != expected {expected}",
                        obj.link_count
                    ));
                }
                Some(_) => {}
            }
        }
        ok
    }

    fn check_dataset_xattrs(
        ds_id: u64,
        xattr_zap: &EgfsZap,
        objs: &BTreeMap<u64, EgfsDmuObject>,
        errors: &mut Vec<alloc::string::String>,
    ) -> bool {
        let mut ok = true;
        for (key, _) in xattr_zap.entries() {
            let Some((id_part, _name)) = key.split_once(':') else {
                ok = false;
                errors.push(alloc::format!(
                    "dataset {ds_id} xattr key '{key}' malformed"
                ));
                continue;
            };
            let exists = id_part
                .parse::<u64>()
                .is_ok_and(|id| objs.get(&id).is_some_and(|obj| obj.used));
            if !exists {
                ok = false;
                errors.push(alloc::format!(
                    "dataset {ds_id} xattr key '{key}' references missing object"
                ));
            }
        }
        ok
    }

    fn check_snapshot_references(
        snaps: &[EgfsSnapshot],
        ds_ids: &BTreeSet<u64>,
        origin_counts: &BTreeMap<u64, u64>,
        next_snap_id: u64,
        errors: &mut Vec<alloc::string::String>,
    ) -> bool {
        let mut ok = true;
        let mut snap_ids = BTreeSet::new();
        let mut max_id = 0u64;
        for snap in snaps {
            if !snap_ids.insert(snap.snap_id) {
                ok = false;
                errors.push(alloc::format!("duplicate snapshot id {}", snap.snap_id));
            }
            max_id = max_id.max(snap.snap_id);
            if snap.snap_id == 0 {
                ok = false;
                errors.push("snapshot id 0 is invalid".into());
            }
            if !ds_ids.contains(&snap.ds_id) {
                ok = false;
                errors.push(alloc::format!(
                    "snapshot {} references missing dataset {}",
                    snap.snap_id,
                    snap.ds_id
                ));
            }
            if snap.state != EgfsSnapshotState::Live {
                ok = false;
                errors.push(alloc::format!("snapshot {} is not Live", snap.snap_id));
            }
            if snap.root_bp.is_null() {
                ok = false;
                errors.push(alloc::format!(
                    "snapshot {} has null root block pointer",
                    snap.snap_id
                ));
            }
            let expected = 1 + origin_counts.get(&snap.snap_id).copied().unwrap_or(0);
            if snap.ref_count != expected {
                ok = false;
                errors.push(alloc::format!(
                    "snapshot {} ref_count {} != expected {expected}",
                    snap.snap_id,
                    snap.ref_count
                ));
            }
        }
        for origin in origin_counts.keys() {
            if !snap_ids.contains(origin) {
                ok = false;
                errors.push(alloc::format!(
                    "clone dataset references missing snapshot {origin}"
                ));
            }
        }
        if next_snap_id <= max_id {
            ok = false;
            errors.push(alloc::format!(
                "snapshot id allocator {next_snap_id} <= max existing id {max_id}"
            ));
        }
        ok
    }

    /// 检查目录项、对象表、xattr 键与快照/克隆引用计数的一致性.
    fn check_references(&self, report: &mut EgfsFsckReport) {
        let mut ok = true;
        let mut ds_ids = BTreeSet::new();
        let mut origin_counts: BTreeMap<u64, u64> = BTreeMap::new();
        {
            let datasets = self.datasets.lock();
            for ds in datasets.iter() {
                ds_ids.insert(ds.ds_id);
                if let Some(origin) = ds.snapshot_origin {
                    *origin_counts.entry(origin).or_insert(0) += 1;
                }
                if !ds.ensure_all_loaded(&self.spa) {
                    ok = false;
                    report.errors.push(alloc::format!(
                        "dataset {} metadata lazy load failed",
                        ds.ds_id
                    ));
                    continue;
                }
                let objs = ds.objset.objects.lock();
                let (dir_ok, refs) = Self::check_dataset_dir_entries(
                    ds.ds_id,
                    &ds.dir_zap,
                    &objs,
                    &mut report.errors,
                );
                ok &= dir_ok;
                ok &= Self::check_dataset_objects(ds.ds_id, &objs, &refs, &mut report.errors);
                ok &=
                    Self::check_dataset_xattrs(ds.ds_id, &ds.xattr_zap, &objs, &mut report.errors);
            }
        }
        {
            let snaps = self.snap_mgr.snapshots.lock();
            let next_snap_id = self.snap_mgr.next_snap_id.load(Ordering::Acquire);
            ok &= Self::check_snapshot_references(
                &snaps,
                &ds_ids,
                &origin_counts,
                next_snap_id,
                &mut report.errors,
            );
        }
        report.checks.references_ok = ok;
    }

    fn prune_invalid_snapshots(&self, ds_ids: &BTreeSet<u64>) -> (bool, BTreeSet<u64>) {
        let mut snaps = self.snap_mgr.snapshots.lock();
        let before = snaps.len();
        let mut seen = BTreeSet::new();
        snaps.retain(|snap| {
            snap.snap_id != 0
                && snap.state == EgfsSnapshotState::Live
                && ds_ids.contains(&snap.ds_id)
                && seen.insert(snap.snap_id)
        });
        let changed = snaps.len() != before;
        let ids = snaps.iter().map(|snap| snap.snap_id).collect();
        (changed, ids)
    }

    fn repair_snapshot_refcounts(&self, origin_counts: &BTreeMap<u64, u64>) -> bool {
        let mut changed = false;
        {
            let mut snaps = self.snap_mgr.snapshots.lock();
            for snap in snaps.iter_mut() {
                let expected = 1 + origin_counts.get(&snap.snap_id).copied().unwrap_or(0);
                if snap.ref_count != expected {
                    snap.ref_count = expected;
                    changed = true;
                }
            }
        }
        let max_id = {
            let snaps = self.snap_mgr.snapshots.lock();
            snaps.iter().map(|snap| snap.snap_id).max().unwrap_or(0)
        };
        let desired_next = max_id.saturating_add(1).max(1);
        if self.snap_mgr.next_snap_id.load(Ordering::Acquire) < desired_next {
            self.snap_mgr
                .next_snap_id
                .store(desired_next, Ordering::Release);
            changed = true;
        }
        changed
    }

    fn prune_invalid_objects(ds: &mut EgfsDataset) -> bool {
        let mut objs = ds.objset.objects.lock();
        let before = objs.len();
        objs.retain(|key, obj| obj.used && obj.obj_id == *key);
        objs.len() != before
    }

    fn repair_dataset_dir(ds: &mut EgfsDataset) -> bool {
        let existing: BTreeSet<u64> = {
            let objs = ds.objset.objects.lock();
            objs.iter()
                .filter_map(|(id, obj)| obj.used.then_some(*id))
                .collect()
        };
        let mut dangling_names = Vec::new();
        for (name, value) in ds.dir_zap.entries() {
            let valid = value.len() == 8 && {
                let id = u64::from_le_bytes(value.as_slice().try_into().unwrap_or([0u8; 8]));
                existing.contains(&id)
            };
            if !valid {
                dangling_names.push(name);
            }
        }
        let mut changed = false;
        for name in dangling_names {
            if ds.dir_zap.remove(&name) {
                changed = true;
            }
        }
        changed
    }

    fn repair_dataset_xattrs(ds: &mut EgfsDataset) -> bool {
        let existing: BTreeSet<u64> = {
            let objs = ds.objset.objects.lock();
            objs.iter()
                .filter_map(|(id, obj)| obj.used.then_some(*id))
                .collect()
        };
        let mut bad_xattr = Vec::new();
        for (key, _) in ds.xattr_zap.entries() {
            let Some((id_part, _name)) = key.split_once(':') else {
                bad_xattr.push(key);
                continue;
            };
            let exists = id_part
                .parse::<u64>()
                .is_ok_and(|id| existing.contains(&id));
            if !exists {
                bad_xattr.push(key);
            }
        }
        let mut changed = false;
        for key in bad_xattr {
            if ds.xattr_zap.remove(&key) {
                changed = true;
            }
        }
        changed
    }

    fn repair_dataset_links(ds: &mut EgfsDataset) -> bool {
        let mut refs: BTreeMap<u64, u32> = BTreeMap::new();
        for (_, value) in ds.dir_zap.entries() {
            if value.len() != 8 {
                continue;
            }
            let obj_id = u64::from_le_bytes(value.as_slice().try_into().unwrap_or([0u8; 8]));
            *refs.entry(obj_id).or_insert(0) += 1;
        }
        let mut changed = false;
        let mut remove_ids = Vec::new();
        {
            let mut objs = ds.objset.objects.lock();
            for (obj_id, obj) in objs.iter_mut() {
                let ref_count = refs.get(obj_id).copied().unwrap_or(0);
                let Some(expected) = Self::expected_link_count(obj, ref_count) else {
                    remove_ids.push(*obj_id);
                    continue;
                };
                if obj.link_count != expected {
                    obj.link_count = expected;
                    obj.dirty = true;
                    changed = true;
                }
            }
            for id in remove_ids {
                if objs.remove(&id).is_some() {
                    changed = true;
                }
            }
        }
        changed
    }

    fn repair_dataset_references(ds: &mut EgfsDataset) -> bool {
        let mut changed = Self::prune_invalid_objects(ds);
        changed |= Self::repair_dataset_dir(ds);
        changed |= Self::repair_dataset_xattrs(ds);
        changed |= Self::repair_dataset_links(ds);
        changed
    }

    /// 修复可在线恢复的引用不一致: 悬挂目录项/xattr 键、孤儿对象、链接计数与快照引用计数.
    ///
    /// 仅修复元数据引用关系; 物理坏块由 scrub 报告, 不在修复范围内.
    pub fn repair_disk(&self) -> i32 {
        if !self.is_disk_mode() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let mut changed = false;
        let ds_ids: BTreeSet<u64> = {
            let datasets = self.datasets.lock();
            datasets.iter().map(|ds| ds.ds_id).collect()
        };
        let (snap_changed, snap_ids) = self.prune_invalid_snapshots(&ds_ids);
        changed |= snap_changed;
        let mut origin_counts: BTreeMap<u64, u64> = BTreeMap::new();
        {
            let mut datasets = self.datasets.lock();
            for ds in datasets.iter_mut() {
                if let Some(origin) = ds.snapshot_origin
                    && !snap_ids.contains(&origin)
                {
                    ds.snapshot_origin = None;
                    changed = true;
                }
                if let Some(origin) = ds.snapshot_origin {
                    *origin_counts.entry(origin).or_insert(0) += 1;
                }
                if !ds.ensure_all_loaded(&self.spa) {
                    return KernelError::Io.as_i32();
                }
                changed |= Self::repair_dataset_references(ds);
            }
        }
        changed |= self.repair_snapshot_refcounts(&origin_counts);
        if changed {
            self.mark_all_metadata_dirty();
            self.sync()
        } else {
            0
        }
    }

    /// 把已提交的旧根元数据块及其五条元数据流登记为延迟回收.
    ///
    /// 旧根可能仍被快照或克隆引用, 因此只入队, 是否真正释放由提交后的
    /// 引用检查决定; 元数据流每次同步均整树重写, 不与新根共享子树.
    fn defer_old_metadata_root(&self, old_root: &EgfsBlockPointer) {
        if old_root.is_null() || old_root.is_hole() {
            return;
        }
        let phys = usize::try_from(old_root.prop.physical_size).unwrap_or(0);
        if phys == 0 || phys > HV_BTREE_BLOCK_BYTES {
            return;
        }
        let mut meta = vec![0u8; phys];
        if self.spa.read_bp(old_root, &mut meta) != 0
            || meta.len() < 4
            || &meta[..4] != HV_META_MAGIC_V2
        {
            return;
        }
        let Some(header) = EgfsMetadataHeaderV2::decode(&meta) else {
            return;
        };
        self.spa.defer_free_block(old_root);
        for bp in [
            &header.obj_bp,
            &header.dir_bp,
            &header.xattr_bp,
            &header.snap_bp,
            &header.dataset_bp,
        ] {
            if !bp.is_null() && !bp.is_hole() {
                self.spa.defer_free_tree(bp);
            }
        }
    }

    /// 序列化数据集元数据为块指针 (仅磁盘模式有效, 失败返回 `None`).
    ///
    /// v2 头部保存对象表、目录、xattr 表与快照表四组流根指针; 各流独立走 COW
    /// 多级块树, 快照表与数据集元数据在同一 txg 提交.
    fn serialize_dataset_metadata(
        &self,
        txg: u64,
    ) -> Option<(EgfsBlockPointer, EgfsMetadataHeaderV2)> {
        if !self.is_disk_mode() {
            return None;
        }
        let Some(snap) = self.collect_serialize_snapshot() else {
            crate::slog_err!(FS, "[EGFS] serialize: snapshot collect failed");
            return None;
        };
        let Some(obj_buf) = meta_lazy::encode_object_table(&snap.objects) else {
            crate::slog_err!(FS, "[EGFS] serialize: encode object table failed");
            return None;
        };
        let obj_bp = self.write_meta_stream(&obj_buf, txg, "object")?;
        let dir_bp = self.write_meta_stream(&snap.dir_encoded, txg, "dir")?;
        let xattr_bp = self.write_meta_stream(&snap.xattr_encoded, txg, "xattr")?;
        let snap_bp = self.write_meta_stream(&snap.snap_table, txg, "snapshot")?;
        let dataset_bp = if snap.dataset_table.is_empty() {
            EgfsBlockPointer::null()
        } else {
            self.write_meta_stream(&snap.dataset_table, txg, "dataset")?
        };

        let mut header = EgfsMetadataHeaderV2::new();
        header.obj_count = u32::try_from(snap.objects.len()).ok()?;
        header.entry_count = snap.entry_count;
        header.next_obj_id = snap.next_id;
        header.obj_len = u32::try_from(obj_buf.len()).ok()?;
        header.dir_len = u32::try_from(snap.dir_encoded.len()).ok()?;
        header.xattr_len = u32::try_from(snap.xattr_encoded.len()).ok()?;
        header.snap_len = u32::try_from(snap.snap_table.len()).ok()?;
        header.dataset_len = u32::try_from(snap.dataset_table.len()).ok()?;
        header.xattr_count = snap.xattr_count;
        header.snap_count = snap.snap_count;
        header.dataset_count = snap.dataset_count;
        header.obj_bp = obj_bp;
        header.dir_bp = dir_bp;
        header.xattr_bp = xattr_bp;
        header.snap_bp = snap_bp;
        header.dataset_bp = dataset_bp;

        let mut meta = vec![0u8; HV_BTREE_BLOCK_BYTES];
        if !header.encode_into(&mut meta) {
            crate::slog_err!(FS, "[EGFS] serialize: v2 metadata header encode failed");
            return None;
        }
        let root_bp = self.write_meta_block(&meta, txg)?;
        if self.spa.failpoint(EgfsFailPoint::MetadataWriteAfter) != 0 {
            return None;
        }
        Some((root_bp, header))
    }

    fn write_meta_stream(&self, bytes: &[u8], txg: u64, label: &str) -> Option<EgfsBlockPointer> {
        let bp = block_tree::write_stream(&self.spa, bytes, txg);
        if bp.is_none() {
            crate::slog_err!(
                FS,
                "[EGFS] serialize: {} tree write failed ({} bytes)",
                label,
                bytes.len()
            );
        }
        bp
    }

    fn write_meta_block(&self, meta: &[u8], txg: u64) -> Option<EgfsBlockPointer> {
        let Some(mut bp) = self.spa.allocate(
            meta.len() as u64,
            EgfsCksumType::Fletcher4,
            EgfsCompType::Off,
            txg,
        ) else {
            crate::slog_err!(FS, "[EGFS] serialize: meta allocate failed");
            return None;
        };
        bp.compute_checksum(meta);
        let write_rc = self.spa.write_bp(&bp, meta);
        if write_rc != 0 {
            self.spa.free(&bp, txg);
            crate::slog_err!(FS, "[EGFS] serialize: meta write failed rc={}", write_rc);
            return None;
        }
        Some(bp)
    }

    /// 为当前事务组写一个 ZIL 提交块: 记录待提交意图与根元数据提交标记.
    fn write_zil_commit_block(
        &self,
        txg: u64,
        meta_bp: &EgfsBlockPointer,
        next_block: u64,
    ) -> Option<EgfsBlockPointer> {
        let mut zbp = self.spa.allocate(
            HV_ZIL_BLOCK_SIZE as u64,
            EgfsCksumType::Fletcher4,
            EgfsCompType::Off,
            txg,
        )?;
        let mut records = self.zil.records_for_commit(txg);
        if records.len() >= ZIL_RECORD_CAPACITY {
            records.truncate(ZIL_RECORD_CAPACITY - 1);
        }
        records.push(EgfsZilRecord::new_commit(
            txg,
            meta_bp,
            self.spa.alloc_watermark(),
        ));
        let block = EgfsZilPersist::serialize_records_to_block(&records, txg, next_block)?;
        zbp.compute_checksum(&block);
        if self.spa.write_bp(&zbp, &block) != 0 {
            self.spa.free(&zbp, txg);
            return None;
        }
        if self.spa.failpoint(EgfsFailPoint::ZilWriteAfter) != 0 {
            return None;
        }
        Some(zbp)
    }

    /// 收集待序列化的对象/目录/xattr/快照表快照 (超出安全上限返回 `None`).
    fn collect_serialize_snapshot(&self) -> Option<SerializeSnapshot> {
        const MAX_SERIALIZE_OBJECTS: usize = 65536;
        const MAX_SERIALIZE_ENTRIES: usize = 65536;

        let (objects, dir_encoded, xattr_encoded, next_id, clone_records) = {
            let datasets = self.datasets.lock();
            let ds = &datasets[0];
            if !ds.ensure_all_loaded(&self.spa) {
                return None;
            }
            let objs = ds.objset.objects.lock();
            let obj_clones: Vec<EgfsDmuObject> =
                objs.values().filter(|o| o.used).copied().collect();
            drop(objs);
            let dir = ds.dir_zap.encode()?;
            let xattr = ds.xattr_zap.encode()?;
            let next = ds.objset.next_obj_id.load(Ordering::Acquire);
            let clones: Vec<EgfsCloneDatasetRecord> = datasets
                .iter()
                .skip(1)
                .map(|clone| EgfsCloneDatasetRecord {
                    ds_id: clone.ds_id,
                    name: clone.name,
                    root_bp: *clone.root_bp.lock(),
                    origin_snap: clone.snapshot_origin.unwrap_or(0),
                    birth_txg: clone.birth_txg.load(Ordering::Acquire),
                    used_space: clone.used_space.load(Ordering::Acquire),
                    writeable: clone.writeable,
                })
                .collect();
            (obj_clones, dir, xattr, next, clones)
        };
        let entry_count = u32::from_le_bytes(dir_encoded.get(8..12)?.try_into().ok()?);
        let xattr_count = u32::from_le_bytes(xattr_encoded.get(8..12)?.try_into().ok()?);
        if objects.len() > MAX_SERIALIZE_OBJECTS
            || usize::try_from(entry_count).ok()? > MAX_SERIALIZE_ENTRIES
        {
            crate::slog_err!(
                FS,
                "[EGFS] serialize: object/entry count exceeds safety limit"
            );
            return None;
        }
        let snap_table = self.snap_mgr.encode_table()?;
        let snap_count = u32::try_from(self.snap_mgr.snapshots.lock().len()).ok()?;
        let dataset_count = u32::try_from(clone_records.len()).ok()?;
        let dataset_table = if clone_records.is_empty() {
            Vec::new()
        } else {
            encode_clone_datasets(&clone_records)?
        };
        Some(SerializeSnapshot {
            objects,
            dir_encoded,
            xattr_encoded,
            entry_count,
            xattr_count,
            snap_table,
            snap_count,
            dataset_table,
            dataset_count,
            next_id,
        })
    }

    /// 读取元数据根块 (经 ARC 元数据缓存).
    fn read_meta_block(&self, bp: &EgfsBlockPointer) -> Option<Vec<u8>> {
        if bp.is_null() || !self.is_disk_mode() {
            return None;
        }
        let phys = usize::try_from(bp.prop.physical_size).ok()?;
        if phys < 32 + 2 * EgfsBlockPointer::BYTES {
            return None;
        }
        let mut meta = vec![0u8; phys];
        if self
            .spa
            .read_bp_cached(bp, &mut meta, EgfsArcBufType::Metadata)
            != 0
            || meta.len() < 4
        {
            return None;
        }
        Some(meta)
    }

    /// 解码并校验 v2 元数据头部与 incompat 特性位.
    fn decode_v2_header(meta: &[u8]) -> Option<EgfsMetadataHeaderV2> {
        if meta.len() < HV_META_HEADER_BYTES {
            return None;
        }
        let header = EgfsMetadataHeaderV2::decode(meta)?;
        if header.has_unknown_incompat() {
            crate::slog_err!(
                FS,
                "[EGFS] deserialize: 未知 incompat 特性位 0x{:x}, 拒绝挂载",
                header.feature_incompat
            );
            return None;
        }
        Some(header)
    }

    fn lazy_from_header(header: &EgfsMetadataHeaderV2) -> EgfsLazyMeta {
        EgfsLazyMeta::new(
            EgfsLazyStream::new(header.obj_bp, header.obj_len, header.obj_count),
            EgfsLazyStream::new(header.dir_bp, header.dir_len, header.entry_count),
            EgfsLazyStream::new(header.xattr_bp, header.xattr_len, header.xattr_count),
        )
    }

    /// 按需恢复数据集元数据: 仅校验头部与快照/克隆表, 对象/目录/xattr 留待首次访问.
    fn deserialize_dataset_metadata(&self, bp: &EgfsBlockPointer) -> bool {
        let Some(meta) = self.read_meta_block(bp) else {
            return false;
        };
        if &meta[..4] == HV_META_MAGIC_V1 {
            let Some(parsed) = self.parse_v1_metadata(&meta) else {
                return false;
            };
            let ok = self.restore_metadata(
                parsed.objects,
                &parsed.dir_zap,
                &parsed.xattr_zap,
                parsed.next_obj_id,
                bp,
                false,
            );
            self.snap_mgr.reset();
            self.format_version.store(1, Ordering::Release);
            self.read_only.store(true, Ordering::Release);
            return ok;
        }
        if &meta[..4] != HV_META_MAGIC_V2 {
            return false;
        }
        let Some(header) = Self::decode_v2_header(&meta) else {
            return false;
        };
        let snapshots = if header.snap_len == 0 {
            if header.snap_count != 0 {
                return false;
            }
            None
        } else {
            let Some(snaps) = self.read_v2_snapshots(&header) else {
                return false;
            };
            Some(snaps)
        };
        let Some(clone_records) = self.read_v2_clone_datasets(&header) else {
            return false;
        };
        let read_only = header.needs_read_only_mount();
        {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];
            ds.install_lazy_metadata(Self::lazy_from_header(&header), header.next_obj_id);
            *ds.root_bp.lock() = *bp;
            if read_only {
                ds.writeable = false;
                ds.activate_read_only();
            } else {
                ds.writeable = true;
                ds.activate();
            }
        }
        if let Some((snaps, next_id)) = snapshots {
            let purged = self.snap_mgr.install_decoded(snaps, next_id);
            if purged > 0 {
                crate::slog_info!(FS, "[EGFS] MOUNT: 回收 {} 条 DELETING 快照记录", purged);
            }
        } else {
            self.snap_mgr.reset();
        }
        if !self.restore_clone_datasets_lazy(&clone_records, read_only) {
            return false;
        }
        self.format_version.store(2, Ordering::Release);
        self.read_only.store(read_only, Ordering::Release);
        true
    }

    fn restore_clone_datasets_lazy(
        &self,
        records: &[EgfsCloneDatasetRecord],
        parent_read_only: bool,
    ) -> bool {
        let mut rebuilt = Vec::with_capacity(records.len());
        for record in records {
            let name = record.get_name();
            if name.is_empty() || record.ds_id == 0 {
                return false;
            }
            let mut ds = EgfsDataset::new(record.ds_id, name, 0);
            ds.snapshot_origin = (record.origin_snap != 0).then_some(record.origin_snap);
            ds.birth_txg.store(record.birth_txg, Ordering::Release);
            ds.used_space.store(record.used_space, Ordering::Release);
            let writeable = record.writeable && !parent_read_only;
            if !record.root_bp.is_null() {
                if !self.restore_clone_dataset_from_bp(&mut ds, &record.root_bp, writeable) {
                    return false;
                }
            } else if writeable {
                ds.writeable = true;
                ds.init(0);
            } else {
                ds.writeable = false;
                ds.init(0);
                ds.activate_read_only();
            }
            rebuilt.push(ds);
        }
        let mut datasets = self.datasets.lock();
        datasets.truncate(1);
        datasets.extend(rebuilt);
        true
    }

    fn restore_clone_dataset_from_bp(
        &self,
        ds: &mut EgfsDataset,
        bp: &EgfsBlockPointer,
        writeable: bool,
    ) -> bool {
        let Some(meta) = self.read_meta_block(bp) else {
            return false;
        };
        if &meta[..4] == HV_META_MAGIC_V2 {
            let Some(header) = Self::decode_v2_header(&meta) else {
                return false;
            };
            ds.install_lazy_metadata(Self::lazy_from_header(&header), header.next_obj_id);
            *ds.root_bp.lock() = *bp;
            if writeable && !header.needs_read_only_mount() {
                ds.writeable = true;
                ds.activate();
            } else {
                ds.writeable = false;
                ds.activate_read_only();
            }
            return true;
        }
        if &meta[..4] == HV_META_MAGIC_V1 {
            let Some(parsed) = self.parse_dataset_metadata(bp) else {
                return false;
            };
            return Self::populate_dataset(
                ds,
                parsed.objects,
                &parsed.dir_zap,
                &parsed.xattr_zap,
                parsed.next_obj_id,
                *bp,
                writeable && !parsed.read_only,
            );
        }
        false
    }

    /// 解析块指针指向的 v1/v2 元数据块, 不修改任何运行时状态.
    fn parse_dataset_metadata(&self, bp: &EgfsBlockPointer) -> Option<ParsedMetadata> {
        if bp.is_null() || !self.is_disk_mode() {
            return None;
        }
        let phys = usize::try_from(bp.prop.physical_size).ok()?;
        if phys < 32 + 2 * EgfsBlockPointer::BYTES {
            return None;
        }
        let mut meta = vec![0u8; phys];
        if self
            .spa
            .read_bp_cached(bp, &mut meta, EgfsArcBufType::Metadata)
            != 0
            || meta.len() < 4
        {
            return None;
        }
        if &meta[..4] == HV_META_MAGIC_V2 {
            self.parse_v2_metadata(&meta)
        } else if &meta[..4] == HV_META_MAGIC_V1 {
            self.parse_v1_metadata(&meta)
        } else {
            None
        }
    }

    /// 解析 v1 旧 `HVM1` 元数据 (只读挂载, 不原地改写).
    fn parse_v1_metadata(&self, meta: &[u8]) -> Option<ParsedMetadata> {
        if meta.len() < 32 + 2 * EgfsBlockPointer::BYTES {
            return None;
        }
        let obj_count = usize::try_from(Self::read_le32(meta, 8)?).ok()?;
        let entry_count = usize::try_from(Self::read_le32(meta, 12)?).ok()?;
        let next_obj_id = Self::read_le64(meta, 16)?;
        let obj_len = Self::read_le32(meta, 24)?;
        let dir_len = Self::read_le32(meta, 28)?;
        let bp_bytes = EgfsBlockPointer::BYTES;
        let obj_start = 32usize;
        let dir_start = obj_start + bp_bytes;
        let obj_bp = EgfsBlockPointer::from_bytes(&meta[obj_start..dir_start])?;
        let dir_bp = EgfsBlockPointer::from_bytes(&meta[dir_start..dir_start + bp_bytes])?;
        let (objects, dir_zap) =
            self.read_object_and_dir(&obj_bp, obj_len, &dir_bp, dir_len, obj_count, entry_count)?;
        Some(ParsedMetadata {
            objects,
            dir_zap,
            xattr_zap: EgfsZap::new(),
            next_obj_id,
            read_only: true,
            snapshots: None,
            clone_datasets: Vec::new(),
        })
    }

    /// 解析 v2 `HVM2` 元数据并校验特性位策略.
    fn parse_v2_metadata(&self, meta: &[u8]) -> Option<ParsedMetadata> {
        if meta.len() < HV_META_HEADER_BYTES {
            return None;
        }
        let header = EgfsMetadataHeaderV2::decode(meta)?;
        if header.has_unknown_incompat() {
            crate::slog_err!(
                FS,
                "[EGFS] deserialize: 未知 incompat 特性位 0x{:x}, 拒绝挂载",
                header.feature_incompat
            );
            return None;
        }
        let obj_count = usize::try_from(header.obj_count).ok()?;
        let entry_count = usize::try_from(header.entry_count).ok()?;
        let (objects, dir_zap) = self.read_object_and_dir(
            &header.obj_bp,
            header.obj_len,
            &header.dir_bp,
            header.dir_len,
            obj_count,
            entry_count,
        )?;
        let xattr_zap = self.read_v2_xattr(&header)?;
        let snapshots = if header.snap_len == 0 {
            if header.snap_count != 0 {
                return None;
            }
            None
        } else {
            Some(self.read_v2_snapshots(&header)?)
        };
        let clone_datasets = self.read_v2_clone_datasets(&header)?;
        Some(ParsedMetadata {
            objects,
            dir_zap,
            xattr_zap,
            next_obj_id: header.next_obj_id,
            read_only: header.needs_read_only_mount(),
            snapshots,
            clone_datasets,
        })
    }

    fn read_v2_xattr(&self, header: &EgfsMetadataHeaderV2) -> Option<EgfsZap> {
        if header.xattr_len == 0 {
            return Some(EgfsZap::new());
        }
        let buf = block_tree::read_stream(
            &self.spa,
            &header.xattr_bp,
            usize::try_from(header.xattr_len).ok()?,
        )?;
        let zap = EgfsZap::decode(&buf)?;
        (u32::try_from(zap.len()).ok()? == header.xattr_count).then_some(zap)
    }

    fn read_v2_snapshots(&self, header: &EgfsMetadataHeaderV2) -> Option<(Vec<EgfsSnapshot>, u64)> {
        if header.snap_len == 0 {
            return None;
        }
        let buf = block_tree::read_stream(
            &self.spa,
            &header.snap_bp,
            usize::try_from(header.snap_len).ok()?,
        )?;
        let (snaps, next_id) = EgfsSnapshotManager::decode_table(&buf)?;
        if u32::try_from(snaps.len()).ok()? != header.snap_count {
            return None;
        }
        Some((snaps, next_id))
    }

    fn read_v2_clone_datasets(
        &self,
        header: &EgfsMetadataHeaderV2,
    ) -> Option<Vec<EgfsCloneDatasetRecord>> {
        if header.dataset_len == 0 {
            return (header.dataset_count == 0).then(Vec::new);
        }
        let buf = block_tree::read_stream(
            &self.spa,
            &header.dataset_bp,
            usize::try_from(header.dataset_len).ok()?,
        )?;
        let records = decode_clone_datasets(&buf)?;
        if u32::try_from(records.len()).ok()? != header.dataset_count {
            return None;
        }
        Some(records)
    }

    fn read_object_and_dir(
        &self,
        obj_bp: &EgfsBlockPointer,
        obj_len: u32,
        dir_bp: &EgfsBlockPointer,
        dir_len: u32,
        obj_count: usize,
        entry_count: usize,
    ) -> Option<(Vec<EgfsDmuObject>, EgfsZap)> {
        const MAX_DESERIALIZE_OBJECTS: usize = 65536;
        const MAX_DESERIALIZE_ENTRIES: usize = 65536;
        if obj_count > MAX_DESERIALIZE_OBJECTS || entry_count > MAX_DESERIALIZE_ENTRIES {
            crate::slog_err!(
                FS,
                "[EGFS] deserialize: count exceeds safety limit, possible corruption"
            );
            return None;
        }
        let obj_buf = block_tree::read_stream(&self.spa, obj_bp, usize::try_from(obj_len).ok()?)?;
        let dir_buf = block_tree::read_stream(&self.spa, dir_bp, usize::try_from(dir_len).ok()?)?;
        let objects = meta_lazy::decode_object_table(&obj_buf, obj_count)?;
        let dir_zap = EgfsZap::decode(&dir_buf).or_else(|| {
            crate::slog_err!(
                FS,
                "[EGFS] deserialize: directory ZAP decode failed, possible corruption"
            );
            None
        })?;
        (dir_zap.len() == entry_count).then_some((objects, dir_zap))
    }

    /// 用反序列化结果替换对象表、目录索引、xattr 表与根指针.
    fn restore_metadata(
        &self,
        objects: Vec<EgfsDmuObject>,
        dir_zap: &EgfsZap,
        xattr_zap: &EgfsZap,
        next_obj_id: u64,
        root_bp: &EgfsBlockPointer,
        writeable: bool,
    ) -> bool {
        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];
        Self::populate_dataset(
            ds,
            objects,
            dir_zap,
            xattr_zap,
            next_obj_id,
            *root_bp,
            writeable,
        )
    }

    fn populate_dataset(
        ds: &mut EgfsDataset,
        objects: Vec<EgfsDmuObject>,
        dir_zap: &EgfsZap,
        xattr_zap: &EgfsZap,
        next_obj_id: u64,
        root_bp: EgfsBlockPointer,
        writeable: bool,
    ) -> bool {
        {
            let mut objs = ds.objset.objects.lock();
            objs.clear();
            for obj in objects {
                objs.insert(obj.obj_id, obj);
            }
        }
        ds.objset.next_obj_id.store(next_obj_id, Ordering::Release);
        ds.dir_zap.clear();
        for (name, value) in dir_zap.entries() {
            if !ds.dir_zap.insert(&name, &value) {
                return false;
            }
        }
        ds.xattr_zap.clear();
        for (name, value) in xattr_zap.entries() {
            if !ds.xattr_zap.insert(&name, &value) {
                return false;
            }
        }
        *ds.root_bp.lock() = root_bp;
        // 只翻状态位: 此处调 init 会重建根目录对象并复位 next_obj_id, 抹掉刚恢复的表.
        if writeable {
            ds.writeable = true;
            ds.activate();
        } else {
            ds.writeable = false;
            ds.activate_read_only();
        }
        true
    }

    fn read_le32(buf: &[u8], off: usize) -> Option<u32> {
        if off + 4 > buf.len() {
            return None;
        }
        Some(u32::from_le_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
        ]))
    }

    fn read_le64(buf: &[u8], off: usize) -> Option<u64> {
        if off + 8 > buf.len() {
            return None;
        }
        Some(u64::from_le_bytes([
            buf[off],
            buf[off + 1],
            buf[off + 2],
            buf[off + 3],
            buf[off + 4],
            buf[off + 5],
            buf[off + 6],
            buf[off + 7],
        ]))
    }

    /// 创建快照; 磁盘模式下先提交当前数据再提交含快照表的元数据.
    pub fn snapshot_create(&self, name: &str) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let snapshot_projected = self
            .snap_mgr
            .encoded_len()
            .saturating_add(HV_SNAP_RECORD_BYTES);
        let projection = EgfsMetaProjection {
            snapshot_bytes: Some(snapshot_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        if self.is_disk_mode() {
            let rc = self.sync();
            if rc != 0 {
                return rc;
            }
        }
        let result = {
            let datasets = self.datasets.lock();
            self.snap_mgr
                .create_snapshot_checked(&datasets[0], name, self.spa.current_txg())
        };
        let snap_id = match result {
            Ok(id) => id,
            Err(err) => return Self::map_snapshot_error(err),
        };
        let snap_len = self.snap_mgr.encoded_len();
        self.mark_meta_snapshot(snap_len);
        if self.is_disk_mode() {
            let rc = self.sync();
            if rc != 0 {
                return rc;
            }
        }
        crate::functions::intcast::low_i32_from_u64(snap_id)
    }

    /// 枚举当前根数据集全部存活快照副本.
    pub fn snapshot_list(&self) -> Vec<EgfsSnapshot> {
        if !self.is_initialized() {
            return Vec::new();
        }
        let ds_id = self.root_ds_id.load(Ordering::Acquire);
        self.snap_mgr.list_snapshots(ds_id)
    }

    /// 根数据集属主主体标识 (供控制面属主权限判定).
    #[must_use]
    pub fn root_dataset_owner(&self) -> u64 {
        self.datasets
            .lock()
            .first()
            .map_or(0, |ds| ds.props.owner_subject)
    }

    /// 销毁快照; 被克隆引用返回 `Busy` (-16).
    pub fn snapshot_destroy(&self, snap_id: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let Some(snap) = self.snap_mgr.get_snapshot(snap_id) else {
            return KernelError::FileNotFound.as_i32();
        };
        if let Err(err) = self.snap_mgr.mark_deleting(snap_id, snap.ds_id) {
            return Self::map_snapshot_error(err);
        }
        let snap_len = self.snap_mgr.encoded_len();
        self.mark_meta_snapshot(snap_len);
        // 磁盘模式按两阶段提交: 先持久化 DELETING 阶段, 再回收并提交表项移除.
        if self.is_disk_mode() {
            let rc = self.sync();
            if rc != 0 {
                return rc;
            }
        }
        self.snap_mgr.reclaim_deleting();
        let snap_len = self.snap_mgr.encoded_len();
        self.mark_meta_snapshot(snap_len);
        if self.is_disk_mode() {
            let rc = self.sync();
            if rc != 0 {
                return rc;
            }
        }
        0
    }

    /// 回滚快照; 存在可写打开句柄时返回 `Busy` (-16).
    pub fn snapshot_rollback(&self, snap_id: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        let Some(snap) = self.snap_mgr.get_snapshot(snap_id) else {
            return KernelError::FileNotFound.as_i32();
        };
        if self.has_writable_handles(snap.ds_id) {
            return KernelError::Busy.as_i32();
        }
        if self.is_disk_mode() && !snap.root_bp.is_null() {
            if !self.restore_dataset_from_bp(&snap.root_bp, true) {
                return KernelError::Io.as_i32();
            }
            {
                let datasets = self.datasets.lock();
                datasets[0]
                    .used_space
                    .store(snap.used_space, Ordering::Release);
            }
            self.spa.arc.reset_entries();
            // 回滚让快照旧根重新成为当前根: 先前登记的 COW 旧路径可能正被它引用,
            // 无法仅凭引用计数判断, 保守丢弃队列 (宁可暂时泄漏也不得误释放).
            self.spa.discard_deferred_frees();
            return self.sync();
        }
        let datasets = self.datasets.lock();
        if self.snap_mgr.rollback(snap_id, &datasets[0]) {
            drop(datasets);
            self.mark_all_metadata_dirty();
            0
        } else {
            KernelError::Io.as_i32()
        }
    }

    /// 从快照创建克隆数据集; 不存在返回 `Io` (-5), 名称重复/表满返回对应错误.
    pub fn clone_create(&self, snap_id: u64, name: &str) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        if let Err(err) = EgfsSnapshotManager::validate_name(name) {
            return Self::map_snapshot_error(err);
        }
        let Some(snap) = self.snap_mgr.get_snapshot(snap_id) else {
            return KernelError::FileNotFound.as_i32();
        };
        if self.datasets.lock().iter().any(|ds| ds.get_name() == name) {
            return KernelError::AlreadyExists.as_i32();
        }
        let ds_id = { self.datasets.lock().len() as u64 };
        if usize::try_from(ds_id).is_ok_and(|id| id >= HV_DS_MAX_DATASETS) {
            return KernelError::NoSpace.as_i32();
        }
        let clone_projected =
            Self::clone_table_len(crate::functions::intcast::usize_from_u64(ds_id));
        let projection = EgfsMetaProjection {
            snapshot_bytes: Some(self.snap_mgr.encoded_len()),
            clone_bytes: Some(clone_projected),
            ..EgfsMetaProjection::default()
        };
        let budget_rc = self.prepare_metadata_budget(&projection);
        if budget_rc != 0 {
            return budget_rc;
        }
        let txg = self.spa.current_txg();
        let Some(mut ds) = self.snap_mgr.create_clone(snap_id, ds_id, name, txg) else {
            return KernelError::Io.as_i32();
        };
        if self.is_disk_mode() && !snap.root_bp.is_null() {
            if !self.restore_clone_dataset_from_bp(&mut ds, &snap.root_bp, true) {
                return KernelError::Io.as_i32();
            }
        } else {
            ds.init(0);
        }
        self.datasets.lock().push(ds);
        let clone_len = Self::clone_table_len(crate::functions::intcast::usize_from_u64(ds_id));
        self.mark_meta_clone(clone_len);
        let snap_len = self.snap_mgr.encoded_len();
        self.mark_meta_snapshot(snap_len);
        if self.is_disk_mode() {
            let rc = self.sync();
            if rc != 0 {
                return rc;
            }
        }
        crate::functions::intcast::low_i32_from_u64(ds_id)
    }

    fn map_snapshot_error(err: EgfsSnapshotError) -> i32 {
        match err {
            EgfsSnapshotError::InvalidName => KernelError::InvalidArgument.as_i32(),
            EgfsSnapshotError::AlreadyExists => KernelError::AlreadyExists.as_i32(),
            EgfsSnapshotError::TableFull => KernelError::NoSpace.as_i32(),
            EgfsSnapshotError::NotFound | EgfsSnapshotError::DatasetMismatch => {
                KernelError::FileNotFound.as_i32()
            }
            EgfsSnapshotError::Busy => KernelError::Busy.as_i32(),
        }
    }

    fn has_writable_handles(&self, ds_id: u64) -> bool {
        let fds = self.fds.lock();
        fds.iter()
            .any(|fd| fd.used && fd.ds_id == ds_id && (fd.flags & 0x0003) != 0)
    }

    fn restore_dataset_from_bp(&self, bp: &EgfsBlockPointer, writeable: bool) -> bool {
        let Some(meta) = self.read_meta_block(bp) else {
            return false;
        };
        if &meta[..4] == HV_META_MAGIC_V2 {
            let Some(header) = Self::decode_v2_header(&meta) else {
                return false;
            };
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];
            ds.install_lazy_metadata(Self::lazy_from_header(&header), header.next_obj_id);
            *ds.root_bp.lock() = *bp;
            if writeable && !header.needs_read_only_mount() {
                ds.writeable = true;
                ds.activate();
            } else {
                ds.writeable = false;
                ds.activate_read_only();
            }
            return true;
        }
        let Some(parsed) = self.parse_dataset_metadata(bp) else {
            return false;
        };
        self.restore_metadata(
            parsed.objects,
            &parsed.dir_zap,
            &parsed.xattr_zap,
            parsed.next_obj_id,
            bp,
            writeable && !parsed.read_only,
        )
    }

    /// 调整描述符偏移 (`whence` 语义同 lseek), 返回新偏移.
    pub fn seek(&self, fd: u32, offset: i64, whence: u32) -> i64 {
        let (obj_id, cur_offset) = {
            let fds = self.fds.lock();
            let idx = fd as usize;
            if idx >= EGFS_MAX_FDS || !fds[idx].used {
                return i64::from(KernelError::InvalidArgument.as_i32());
            }
            (fds[idx].obj_id, fds[idx].offset)
        };
        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].get_obj_lazy(&self.spa, obj_id) {
                Some(o) => o,
                None => return i64::from(KernelError::FileNotFound.as_i32()),
            }
        };
        let new_offset = match whence {
            0 => offset.cast_unsigned(),
            1 => (cur_offset.cast_signed() + offset).cast_unsigned(),
            2 => (obj.size.cast_signed() + offset).cast_unsigned(),
            _ => return i64::from(KernelError::InvalidArgument.as_i32()),
        };
        {
            let mut fds = self.fds.lock();
            fds[fd as usize].offset = new_offset;
        }
        new_offset.cast_signed()
    }

    /// 获取 `EGFS` 池统计 (allocs, frees, reads, writes)
    pub fn get_stats(&self) -> (u64, u64, u64, u64) {
        if !self.is_initialized() {
            return (0, 0, 0, 0);
        }
        let (allocs, frees, reads, writes, _) = self.spa.get_stats();
        (allocs, frees, reads, writes)
    }
}
