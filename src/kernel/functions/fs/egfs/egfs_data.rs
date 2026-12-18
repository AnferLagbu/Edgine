#![deny(unsafe_code)]
#![deny(missing_docs)]

use crate::functions::fs::KernelError;
use crate::functions::fs::egfs::arc::{EgfsArcBufType, EgfsArcKey};
use crate::functions::fs::egfs::block_tree::{self, HV_BTREE_BLOCK_BYTES};
use crate::functions::fs::egfs::bp::{EgfsBlockPointer, EgfsCksumType, EgfsCompType};
use crate::functions::fs::egfs::dataset::EgfsDataset;
use crate::functions::fs::egfs::dmu::{EgfsDmuObject, EgfsObjType, HV_DMU_OBJ_ROOT};
use crate::functions::fs::egfs::portable::block::EgfsBlockDevice;
use crate::functions::fs::egfs::snapshot::EgfsSnapshotManager;
use crate::functions::fs::egfs::spa::{EgfsPoolState, EgfsSpa, HV_POOL_BLOCK_SIZE};
use crate::functions::fs::egfs::txg::EgfsTxgGroup;
use crate::functions::fs::egfs::zap::EgfsZap;
use crate::functions::fs::egfs::zil::{EgfsZil, EgfsZilRecord};
use crate::functions::sync::irq_lock::IrqSpinLock as Mutex;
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
}

// SAFETY (Framekernel P2.2.2): EgfsData 全部字段 (Mutex<T>, Atomic*, EgfsSpa/EgfsZil/EgfsSnapshotManager)
// 都自动实现 Send + Sync, 无需 unsafe impl。

/// 待序列化的数据集元数据快照: 对象清单、目录 ZAP 编码、目录条目数与下一个对象编号.
struct SerializeSnapshot {
    objects: Vec<EgfsDmuObject>,
    dir_encoded: Vec<u8>,
    entry_count: u32,
    next_id: u64,
}

impl Default for EgfsData {
    fn default() -> Self {
        Self::new()
    }
}

impl EgfsData {
    /// 创建独立的 EGFS 状态实例, 不依赖全局单例或任何块设备.
    pub fn new() -> Self {
        EgfsData {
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
        }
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
        self.spa.init("edgine-pool");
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
        self.setup_zil_datasets();
        self.root_ds_id.store(0, Ordering::Release);
        self.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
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
        let Some(ub) = self.spa.read_uberblock_from_disk() else {
            crate::slog_warn!(FS, "[EGFS] MOUNT: No valid uberblock found");
            return false;
        };
        crate::slog_info!(FS, "[EGFS] MOUNT: Valid uberblock found (txg={})", ub.txg);
        {
            let mut stored = self.spa.uberblock.lock();
            *stored = ub;
        }
        self.spa.txg_current.store(ub.txg, Ordering::Release);
        // 冷恢复时把已持久化的分配水位重新占用到 metaslab 位图, 防止后续
        // COW 分配从低位重新开始覆盖仍然存活的数据块/元数据块.
        self.spa.restore_alloc_watermark(ub.alloc_watermark);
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
            } else if self.deserialize_dataset_metadata(&root_bp) {
                crate::slog_info!(FS, "[EGFS] MOUNT: Restored dataset from uberblock");
            } else {
                let datasets = self.datasets.lock();
                datasets[0].init(0);
            }
        }
        self.root_ds_id.store(0, Ordering::Release);
        self.current_dir.store(HV_DMU_OBJ_ROOT, Ordering::Release);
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

    /// 是否已初始化.
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// 当前是否运行于磁盘模式.
    pub fn is_disk_mode(&self) -> bool {
        self.mode.load(Ordering::Acquire) == EgfsMode::Disk as u8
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
        let name = path.trim_start_matches('/');
        let obj_id = {
            let datasets = self.datasets.lock();
            let ds = &datasets[0];
            ds.lookup(name).map_or_else(
                || {
                    if flags & 0x0100 != 0 {
                        ds.create_file(name, pwm)
                    } else {
                        None
                    }
                },
                Some,
            )
        };
        let Some(obj_id) = obj_id else {
            return Err(KernelError::FileNotFound);
        };
        let obj = {
            let datasets = self.datasets.lock();
            datasets[0].objset.get_obj(obj_id)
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
        self.zil.add_record(EgfsZilRecord::new_create(0, 0, name));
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
        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].objset.get_obj(obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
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
            match datasets[0].objset.get_obj(obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        let to_write = (count as usize).min(buf.len());
        if to_write == 0 {
            return 0;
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
        self.finish_write(fd, obj, new_root, new_nblocks, txg, (offset, to_write));
        crate::functions::intcast::low_i32_from_usize(to_write)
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
        {
            let datasets = self.datasets.lock();
            datasets[0].objset.update_obj(&obj);
        }
        {
            let txg_guard = self.txg_group.lock();
            if let Some(ref txg_group) = *txg_guard {
                txg_group.add_dirty_to_open(obj.bp);
            }
        }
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

    /// 创建目录, 成功返回 0.
    pub fn mkdir(&self, path: &str, pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let name = path.trim_start_matches('/');
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        ds.create_dir(name, pwm).map_or_else(
            || KernelError::Io.as_i32(),
            |_| {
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
        let name = path.trim_start_matches('/');
        let obj_id = {
            let datasets = self.datasets.lock();
            datasets[0].lookup(name)
        };
        let Some(obj_id) = obj_id else {
            return KernelError::FileNotFound.as_i32();
        };
        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].objset.get_obj(obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        {
            let datasets = self.datasets.lock();
            if !datasets[0].unlink(name) {
                return KernelError::Io.as_i32();
            }
        }
        let txg = self.spa.current_txg();
        if !obj.bp.is_null() {
            self.spa.free(&obj.bp, txg);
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
            return ds.objset.get_root();
        }
        let obj_id = ds.lookup(name)?;
        ds.objset.get_obj(obj_id)
    }

    /// 修改文件权限位, 成功返回 0.
    pub fn chmod(&self, path: &str, mode: u16, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let name = path.trim_start_matches('/');

        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];
        let Some(obj_id) = ds.lookup(name) else {
            return KernelError::FileNotFound.as_i32();
        };

        let Some(mut obj) = ds.objset.get_obj(obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };

        obj.access_bits = mode;
        // Framekernel P2.2.2: 安全时间戳
        obj.ctime = crate::arch!(timestamp());
        obj.dirty = true;

        if ds.objset.update_obj(&obj) {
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
        let name = path.trim_start_matches('/');

        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];
        let Some(obj_id) = ds.lookup(name) else {
            return KernelError::FileNotFound.as_i32();
        };

        let Some(mut obj) = ds.objset.get_obj(obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };

        obj.owner_subject = owner_subject;
        if group_subject != 0 {
            obj.group_subject = group_subject;
        }
        // Framekernel P2.2.2: 安全时间戳
        obj.ctime = crate::arch!(timestamp());
        obj.dirty = true;

        if ds.objset.update_obj(&obj) {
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
        let name = path.trim_start_matches('/');

        let mut datasets = self.datasets.lock();
        let ds = &mut datasets[0];
        let Some(obj_id) = ds.lookup(name) else {
            return Err(KernelError::FileNotFound);
        };

        let Some(mut obj) = ds.objset.get_obj(obj_id) else {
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

        if ds.objset.update_obj(&obj) {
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
        let old_name = old_path.trim_start_matches('/');
        let new_name = new_path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup(old_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        {
            let datasets = self.datasets.lock();
            if datasets[0].lookup(new_name).is_some() {
                return KernelError::AlreadyExists.as_i32();
            }
        }

        {
            let datasets = self.datasets.lock();
            let ds = &datasets[0];
            ds.dir_zap.remove(old_name);
            ds.dir_zap.insert_u64(new_name, obj_id);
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
        let link_name = linkpath.trim_start_matches('/');

        {
            let datasets = self.datasets.lock();
            if datasets[0].lookup(link_name).is_some() {
                return KernelError::AlreadyExists.as_i32();
            }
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

            if let Some(mut obj) = ds.objset.get_obj_mut(obj_id) {
                obj.obj_type = EgfsObjType::Symlink;
                obj.size = target.len() as u64;
                obj.dirty = true;
                ds.objset.update_obj(&obj);
            }

            let target_bytes = target.as_bytes();
            let txg = self.spa.current_txg();
            let cksum_type = EgfsCksumType::Fletcher4;
            let comp_type = EgfsCompType::Off;

            if let Some(new_bp) =
                self.spa
                    .allocate(target_bytes.len() as u64, cksum_type, comp_type, txg)
                && let Some(mut obj) = ds.objset.get_obj_mut(obj_id)
            {
                obj.bp = new_bp;
                ds.objset.update_obj(&obj);
            }

            if !ds.link(link_name, obj_id) {
                return KernelError::Io.as_i32();
            }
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
        let old_name = old_path.trim_start_matches('/');
        let new_name = new_path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup(old_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].objset.get_obj(obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        if obj.obj_type == EgfsObjType::Dir {
            return KernelError::IsDirectory.as_i32();
        }

        {
            let datasets = self.datasets.lock();
            if datasets[0].lookup(new_name).is_some() {
                return KernelError::AlreadyExists.as_i32();
            }
        }

        {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];

            if let Some(mut obj) = ds.objset.get_obj_mut(obj_id) {
                obj.link_count += 1;
                obj.dirty = true;
                ds.objset.update_obj(&obj);
            }

            if !ds.link(new_name, obj_id) {
                return KernelError::Io.as_i32();
            }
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
            match datasets[0].lookup(name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].objset.get_obj(obj_id) {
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

    /// 设置扩展属性
    pub fn setxattr(&self, path: &str, name: &str, value: &[u8], _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let obj_name = path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup(obj_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];

            if let Some(mut obj) = ds.objset.get_obj_mut(obj_id) {
                let name_hash = Self::hash_xattr_name(name);
                if name_hash < 4 {
                    let mut hash = [0u64; 4];
                    hash.copy_from_slice(&obj.data_hash);
                    hash[name_hash] = Self::hash_xattr_value(value);
                    obj.data_hash = hash;
                    obj.dirty = true;
                    ds.objset.update_obj(&obj);
                    return 0;
                }
            }
        }

        KernelError::NotSupported.as_i32()
    }

    /// 获取扩展属性
    pub fn getxattr(&self, path: &str, name: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let obj_name = path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup(obj_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].objset.get_obj(obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let name_hash = Self::hash_xattr_name(name);
        if name_hash < 4 {
            let value_hash = obj.data_hash[name_hash];
            if value_hash != 0 {
                let hash_bytes = value_hash.to_le_bytes();
                let to_copy = hash_bytes.len().min(buf.len());
                buf[..to_copy].copy_from_slice(&hash_bytes[..to_copy]);
                return crate::functions::intcast::low_i32_from_usize(to_copy);
            }
        }

        KernelError::FileNotFound.as_i32()
    }

    /// 列出扩展属性
    pub fn listxattr(&self, path: &str, buf: &mut [u8], _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let obj_name = path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup(obj_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].objset.get_obj(obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        let mut offset = 0;
        for (i, hash) in obj.data_hash.iter().enumerate() {
            if *hash != 0 {
                let attr_name = alloc::format!("user.attr{i}\0");
                let name_bytes = attr_name.as_bytes();
                if offset + name_bytes.len() <= buf.len() {
                    buf[offset..offset + name_bytes.len()].copy_from_slice(name_bytes);
                    offset += name_bytes.len();
                }
            }
        }

        crate::functions::intcast::low_i32_from_usize(offset)
    }

    /// 删除扩展属性
    pub fn removexattr(&self, path: &str, name: &str, _pwm: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let obj_name = path.trim_start_matches('/');

        let obj_id = {
            let datasets = self.datasets.lock();
            match datasets[0].lookup(obj_name) {
                Some(id) => id,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };

        {
            let mut datasets = self.datasets.lock();
            let ds = &mut datasets[0];

            if let Some(mut obj) = ds.objset.get_obj_mut(obj_id) {
                let name_hash = Self::hash_xattr_name(name);
                if name_hash < 4 {
                    let mut hash = [0u64; 4];
                    hash.copy_from_slice(&obj.data_hash);
                    hash[name_hash] = 0;
                    obj.data_hash = hash;
                    obj.dirty = true;
                    ds.objset.update_obj(&obj);
                    return 0;
                }
            }
        }

        KernelError::NotSupported.as_i32()
    }

    fn hash_xattr_name(name: &str) -> usize {
        let mut hash: u64 = 5381;
        for byte in name.bytes() {
            hash = ((hash << 5).wrapping_add(hash)).wrapping_add(u64::from(byte));
        }
        (hash % 4) as usize
    }

    fn hash_xattr_value(value: &[u8]) -> u64 {
        let mut hash: u64 = 5381;
        for byte in value {
            hash = ((hash << 5).wrapping_add(hash)).wrapping_add(u64::from(*byte));
        }
        hash
    }

    /// 同步所有未提交数据 (提交事务组并落盘), 成功返回 0.
    ///
    /// 磁盘模式下元数据序列化失败或 uberblock 落盘失败均返回错误码 ——
    /// 恒返 0 会把"数据没落盘"读成"已同步" (数据丢失级静默失败).
    pub fn sync(&self) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let txg = self.spa.advance_txg();
        let meta_bp = self.serialize_dataset_metadata(txg);
        if self.is_disk_mode() && meta_bp.is_none() {
            crate::slog_err!(
                FS,
                "[EGFS] sync: 元数据序列化/落盘失败 (txg={}), 本次提交未持久化",
                txg
            );
            return KernelError::Io.as_i32();
        }
        {
            let mut ub = self.spa.uberblock.lock();
            ub.txg = txg;
            ub.timestamp = crate::arch!(timestamp());
            ub.alloc_watermark = self.spa.alloc_watermark();
            if let Some(bp) = meta_bp {
                ub.root_bp = bp;
            }
        }
        self.zil.sync(txg);
        let rc = if self.is_disk_mode() {
            self.spa.write_uberblock_to_disk()
        } else {
            0
        };
        {
            let mut txg_guard = self.txg_group.lock();
            if let Some(ref mut txg_group) = *txg_guard {
                txg_group.transition();
            }
        }
        self.spa.arc.flush_dirty();
        rc
    }

    /// 序列化数据集元数据为块指针 (仅磁盘模式有效, 失败返回 `None`).
    ///
    /// 对象表与目录 ZAP 各自写成多级块树, 小头部保存两组根指针与长度; 不再把整份
    /// 元数据塞进单个块指针, 也不再依赖固定对象/条目上限之外的布局假设.
    fn serialize_dataset_metadata(&self, txg: u64) -> Option<EgfsBlockPointer> {
        if !self.is_disk_mode() {
            return None;
        }
        let Some(snap) = self.collect_serialize_snapshot() else {
            crate::slog_err!(FS, "[EGFS] serialize: snapshot failed");
            return None;
        };
        let Some(obj_buf) = Self::encode_object_table(&snap.objects) else {
            crate::slog_err!(FS, "[EGFS] serialize: encode object table failed");
            return None;
        };
        let Some(obj_bp) = block_tree::write_stream(&self.spa, &obj_buf, txg) else {
            crate::slog_err!(
                FS,
                "[EGFS] serialize: object tree write failed ({} bytes)",
                obj_buf.len()
            );
            return None;
        };
        let Some(dir_bp) = block_tree::write_stream(&self.spa, &snap.dir_encoded, txg) else {
            crate::slog_err!(
                FS,
                "[EGFS] serialize: dir tree write failed ({} bytes)",
                snap.dir_encoded.len()
            );
            return None;
        };

        let mut meta = vec![0u8; HV_BTREE_BLOCK_BYTES];
        meta[..4].copy_from_slice(b"HVM1");
        if !Self::write_le32(&mut meta, 4, 1)
            || !Self::write_le32(&mut meta, 8, u32::try_from(snap.objects.len()).ok()?)
            || !Self::write_le32(&mut meta, 12, snap.entry_count)
            || !Self::write_le64(&mut meta, 16, snap.next_id)
            || !Self::write_le32(&mut meta, 24, u32::try_from(obj_buf.len()).ok()?)
            || !Self::write_le32(&mut meta, 28, u32::try_from(snap.dir_encoded.len()).ok()?)
        {
            crate::slog_err!(FS, "[EGFS] serialize: metadata header encode failed");
            return None;
        }
        let bp_bytes = EgfsBlockPointer::BYTES;
        let obj_start = 32usize;
        let dir_start = obj_start + bp_bytes;
        meta[obj_start..dir_start].copy_from_slice(obj_bp.as_bytes());
        meta[dir_start..dir_start + bp_bytes].copy_from_slice(dir_bp.as_bytes());

        let Some(bp) = self.spa.allocate(
            meta.len() as u64,
            crate::functions::fs::egfs::bp::EgfsCksumType::Fletcher4,
            crate::functions::fs::egfs::bp::EgfsCompType::Off,
            txg,
        ) else {
            crate::slog_err!(FS, "[EGFS] serialize: meta allocate failed");
            return None;
        };
        let write_rc = self.spa.write_bp(&bp, &meta);
        if write_rc != 0 {
            self.spa.free(&bp, txg);
            crate::slog_err!(FS, "[EGFS] serialize: meta write failed rc={}", write_rc);
            return None;
        }
        Some(bp)
    }

    /// 收集待序列化的对象/目录条目快照 (超出安全上限返回 `None`).
    fn collect_serialize_snapshot(&self) -> Option<SerializeSnapshot> {
        const MAX_SERIALIZE_OBJECTS: usize = 65536;
        const MAX_SERIALIZE_ENTRIES: usize = 65536;

        let (objects, dir_encoded, next_id) = {
            let datasets = self.datasets.lock();
            let ds = &datasets[0];
            let objs = ds.objset.objects.lock();
            let obj_clones: Vec<EgfsDmuObject> =
                objs.values().filter(|o| o.used).copied().collect();
            drop(objs);
            let encoded = ds.dir_zap.encode()?;
            let next = ds.objset.next_obj_id.load(Ordering::Acquire);
            (obj_clones, encoded, next)
        };
        let entry_count = u32::from_le_bytes(dir_encoded.get(8..12)?.try_into().ok()?);
        if objects.len() > MAX_SERIALIZE_OBJECTS
            || usize::try_from(entry_count).ok()? > MAX_SERIALIZE_ENTRIES
        {
            crate::slog_err!(
                FS,
                "[EGFS] serialize: object/entry count exceeds safety limit"
            );
            return None;
        }

        Some(SerializeSnapshot {
            objects,
            dir_encoded,
            entry_count,
            next_id,
        })
    }

    /// 将对象清单编码为连续记录流.
    fn encode_object_table(objects: &[EgfsDmuObject]) -> Option<Vec<u8>> {
        const OBJ_RECORD_SIZE: usize = 202;
        let total = objects.len().checked_mul(OBJ_RECORD_SIZE)?;
        let mut buf = vec![0u8; total];
        let mut off = 0usize;
        for obj in objects {
            off = Self::write_object_record(&mut buf, off, obj)?;
        }
        Some(buf)
    }

    /// 写入单条对象记录, 返回下一个写入偏移; 越界返回 `None`
    fn write_object_record(buf: &mut [u8], mut off: usize, obj: &EgfsDmuObject) -> Option<usize> {
        const OBJ_RECORD_SIZE: usize = 202;

        if off + OBJ_RECORD_SIZE > buf.len() {
            return None;
        }
        if !Self::write_le64(buf, off, obj.obj_id) {
            return None;
        }
        off += 8;
        buf[off] = obj.obj_type as u8;
        off += 1;
        if !Self::write_le32(buf, off, obj.block_size) {
            return None;
        }
        off += 4;
        if !Self::write_le64(buf, off, obj.nblocks) {
            return None;
        }
        off += 8;
        if !Self::write_le64(buf, off, obj.size) {
            return None;
        }
        off += 8;
        if off + EgfsBlockPointer::BYTES > buf.len() {
            return None;
        }
        let bp_bytes = obj.bp.as_bytes();
        buf[off..off + EgfsBlockPointer::BYTES].copy_from_slice(bp_bytes);
        off += EgfsBlockPointer::BYTES;
        if !Self::write_le64(buf, off, obj.atime) {
            return None;
        }
        off += 8;
        if !Self::write_le64(buf, off, obj.mtime) {
            return None;
        }
        off += 8;
        if !Self::write_le64(buf, off, obj.ctime) {
            return None;
        }
        off += 8;
        if !Self::write_le64(buf, off, obj.owner_subject) {
            return None;
        }
        off += 8;
        if !Self::write_le64(buf, off, obj.group_subject) {
            return None;
        }
        off += 8;
        buf[off] = obj.label_level;
        off += 1;
        if !Self::write_le16(buf, off, obj.access_bits) {
            return None;
        }
        off += 2;
        if !Self::write_le32(buf, off, obj.link_count) {
            return None;
        }
        off += 4;
        if !Self::write_le32(buf, off, obj.flags) {
            return None;
        }
        off += 4;
        if !Self::write_le64(buf, off, obj.birth_txg) {
            return None;
        }
        off += 8;
        buf[off] = u8::from(obj.used);
        off += 1;
        off += 1;
        Some(off)
    }

    /// 从块指针反序列化数据集元数据, 成功返回 `true`.
    fn deserialize_dataset_metadata(&self, bp: &EgfsBlockPointer) -> bool {
        const MAX_DESERIALIZE_OBJECTS: usize = 65536;
        const MAX_DESERIALIZE_ENTRIES: usize = 65536;
        if bp.is_null() || !self.is_disk_mode() {
            return false;
        }
        let Ok(phys) = usize::try_from(bp.prop.physical_size) else {
            return false;
        };
        if phys < 32 + 2 * EgfsBlockPointer::BYTES {
            return false;
        }
        let mut meta = vec![0u8; phys];
        if self.spa.read_bp(bp, &mut meta) != 0 {
            return false;
        }
        if meta.len() < 32 || &meta[..4] != b"HVM1" {
            return false;
        }
        let Some(obj_count) = Self::read_le32(&meta, 8) else {
            return false;
        };
        let Some(entry_count) = Self::read_le32(&meta, 12) else {
            return false;
        };
        let Some(next_obj_id) = Self::read_le64(&meta, 16) else {
            return false;
        };
        let Some(obj_len) = Self::read_le32(&meta, 24) else {
            return false;
        };
        let Some(dir_len) = Self::read_le32(&meta, 28) else {
            return false;
        };
        let (Ok(obj_count), Ok(entry_count)) =
            (usize::try_from(obj_count), usize::try_from(entry_count))
        else {
            return false;
        };
        if obj_count > MAX_DESERIALIZE_OBJECTS || entry_count > MAX_DESERIALIZE_ENTRIES {
            crate::slog_err!(
                FS,
                "[EGFS] deserialize: count exceeds safety limit, possible corruption"
            );
            return false;
        }
        let bp_bytes = EgfsBlockPointer::BYTES;
        let obj_start = 32usize;
        let dir_start = obj_start + bp_bytes;
        let Some(obj_bp) = EgfsBlockPointer::from_bytes(&meta[obj_start..dir_start]) else {
            return false;
        };
        let Some(dir_bp) = EgfsBlockPointer::from_bytes(&meta[dir_start..dir_start + bp_bytes])
        else {
            return false;
        };
        let Ok(obj_len) = usize::try_from(obj_len) else {
            return false;
        };
        let Ok(dir_len) = usize::try_from(dir_len) else {
            return false;
        };
        let Some(obj_buf) = block_tree::read_stream(&self.spa, &obj_bp, obj_len) else {
            return false;
        };
        let Some(dir_buf) = block_tree::read_stream(&self.spa, &dir_bp, dir_len) else {
            return false;
        };
        let Some(objects) = Self::decode_object_table(&obj_buf, obj_count) else {
            return false;
        };
        let Some(dir_zap) = EgfsZap::decode(&dir_buf) else {
            crate::slog_err!(
                FS,
                "[EGFS] deserialize: directory ZAP decode failed, possible corruption"
            );
            return false;
        };
        if dir_zap.len() != entry_count {
            return false;
        }
        self.restore_metadata(objects, &dir_zap, next_obj_id)
    }

    /// 解码对象记录流, 返回对象清单; 记录数或字段非法返回 `None`.
    fn decode_object_table(buf: &[u8], obj_count: usize) -> Option<Vec<EgfsDmuObject>> {
        let mut objects = Vec::with_capacity(obj_count);
        let mut off = 0usize;
        for _ in 0..obj_count {
            let (obj, next_off) = Self::parse_object_record(buf, off)?;
            objects.push(obj);
            off = next_off;
        }
        (off == buf.len()).then_some(objects)
    }

    /// 用反序列化结果替换对象表与目录索引.
    fn restore_metadata(
        &self,
        objects: Vec<EgfsDmuObject>,
        dir_zap: &EgfsZap,
        next_obj_id: u64,
    ) -> bool {
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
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

        // 只翻状态位: 此处调 init 会重建根目录对象并复位 next_obj_id, 抹掉刚恢复的表.
        ds.activate();

        true
    }

    /// 解析单条对象记录, 返回 (对象, 下一个偏移); 越界或字段缺失返回 `None`
    fn parse_object_record(buf: &[u8], mut off: usize) -> Option<(EgfsDmuObject, usize)> {
        const OBJ_RECORD_SIZE: usize = 202;

        if off + OBJ_RECORD_SIZE > buf.len() {
            return None;
        }

        let obj_id = Self::read_le64(buf, off)?;
        off += 8;
        let obj_type = EgfsObjType::from_u8(buf[off]);
        off += 1;
        let _block_size = Self::read_le32(buf, off)?;
        off += 4;
        let nblocks = Self::read_le64(buf, off)?;
        off += 8;
        let size = Self::read_le64(buf, off)?;
        off += 8;

        if off + EgfsBlockPointer::BYTES > buf.len() {
            return None;
        }
        let bp_val = EgfsBlockPointer::from_bytes(&buf[off..off + EgfsBlockPointer::BYTES])?;
        off += EgfsBlockPointer::BYTES;

        let atime = Self::read_le64(buf, off)?;
        off += 8;
        let mtime = Self::read_le64(buf, off)?;
        off += 8;
        let ctime = Self::read_le64(buf, off)?;
        off += 8;
        let owner_subject = Self::read_le64(buf, off)?;
        off += 8;
        let group_subject = Self::read_le64(buf, off)?;
        off += 8;
        let label_level = buf[off];
        off += 1;
        let access_bits = Self::read_le16(buf, off)?;
        off += 2;
        let link_count = Self::read_le32(buf, off)?;
        off += 4;
        let flags = Self::read_le32(buf, off)?;
        off += 4;
        let birth_txg = Self::read_le64(buf, off)?;
        off += 8;
        let used = buf[off] != 0;
        off += 1;
        off += 1;
        let obj = EgfsDmuObject {
            obj_id,
            obj_type,
            block_size: crate::functions::intcast::low_u32_from_u64(HV_POOL_BLOCK_SIZE),
            nblocks,
            size,
            bp: bp_val,
            atime,
            mtime,
            ctime,
            owner_subject,
            group_subject,
            label_level,
            access_bits,
            link_count,
            flags,
            birth_txg,
            data_hash: [0; 4],
            fill: 0,
            dirty: false,
            used,
        };
        Some((obj, off))
    }

    fn write_le16(buf: &mut [u8], off: usize, v: u16) -> bool {
        if off + 2 > buf.len() {
            return false;
        }
        let b = v.to_le_bytes();
        buf[off] = b[0];
        buf[off + 1] = b[1];
        true
    }

    fn write_le32(buf: &mut [u8], off: usize, v: u32) -> bool {
        if off + 4 > buf.len() {
            return false;
        }
        let b = v.to_le_bytes();
        buf[off] = b[0];
        buf[off + 1] = b[1];
        buf[off + 2] = b[2];
        buf[off + 3] = b[3];
        true
    }

    fn write_le64(buf: &mut [u8], off: usize, v: u64) -> bool {
        if off + 8 > buf.len() {
            return false;
        }
        let b = v.to_le_bytes();
        buf[off] = b[0];
        buf[off + 1] = b[1];
        buf[off + 2] = b[2];
        buf[off + 3] = b[3];
        buf[off + 4] = b[4];
        buf[off + 5] = b[5];
        buf[off + 6] = b[6];
        buf[off + 7] = b[7];
        true
    }

    fn read_le16(buf: &[u8], off: usize) -> Option<u16> {
        if off + 2 > buf.len() {
            return None;
        }
        Some(u16::from_le_bytes([buf[off], buf[off + 1]]))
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

    /// 创建快照
    pub fn snapshot_create(&self, name: &str) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        let txg = self.spa.current_txg();
        crate::functions::intcast::low_i32_from_u64(self.snap_mgr.create_snapshot(ds, name, txg))
    }

    /// 销毁快照
    pub fn snapshot_destroy(&self, snap_id: u64) -> i32 {
        if self.snap_mgr.destroy_snapshot(snap_id) {
            0
        } else {
            KernelError::FileNotFound.as_i32()
        }
    }

    /// 回滚快照
    pub fn snapshot_rollback(&self, snap_id: u64) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        if self.snap_mgr.rollback(snap_id, ds) {
            0
        } else {
            KernelError::Io.as_i32()
        }
    }

    /// 从快照创建克隆
    pub fn clone_create(&self, snap_id: u64, name: &str) -> i32 {
        if !self.is_initialized() {
            return KernelError::NotInitialized.as_i32();
        }
        let ds_id = { self.datasets.lock().len() as u64 };
        let txg = self.spa.current_txg();
        self.snap_mgr
            .create_clone(snap_id, ds_id, name, txg)
            .map_or_else(
                || KernelError::Io.as_i32(),
                |ds| {
                    ds.init(0);
                    self.datasets.lock().push(ds);
                    crate::functions::intcast::low_i32_from_u64(ds_id)
                },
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
            match datasets[0].objset.get_obj(obj_id) {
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
