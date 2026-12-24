//! 挂载、格式化与生命周期状态查询。

use super::{
    Arc, EgfsBlockDevice, EgfsBlockPointer, EgfsData, EgfsDataset, EgfsDva, EgfsMode,
    EgfsPoolState, EgfsTxgGroup, EgfsUberblock, EgfsZilPersist, HV_DMU_OBJ_ROOT, HV_ZIL_BLOCK_SIZE,
    Ordering, vec,
};

impl EgfsData {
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
            datasets.clear();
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
        _drive_id: u8,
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
        // 格式化必须重置内存态 uberblock/txg, 避免沿用挂载失败路径留下的旧根指针.
        self.spa.txg_current.store(1, Ordering::Release);
        self.spa.alloc_watermark.store(0, Ordering::Release);
        self.spa.reset_uberblock();
        // 池内主 vdev 使用稳定逻辑号 0, 物理驱动号只属于本次运行的块设备绑定;
        // 块指针/spacemap 持久化的是逻辑 vdev_id, 重启后驱动号变化不能改变它.
        let mut vdev_cfg =
            crate::functions::fs::egfs::vdev::EgfsVdevConfig::new_disk(0, "disk", 12);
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
        // 主 vdev 的持久身份恒为 0; 物理块设备由注入的 device 承载, drive_id 仅用于诊断.
        let _ = drive_id;
        let mut vdev_cfg =
            crate::functions::fs::egfs::vdev::EgfsVdevConfig::new_disk(0, "disk", 12);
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
    pub(super) fn finish_mount(&self, ub: &EgfsUberblock, replayed: bool) -> bool {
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
            datasets.clear();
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
    pub(super) fn replay_zil_commit(&self, ub: &mut EgfsUberblock) -> bool {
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
}
