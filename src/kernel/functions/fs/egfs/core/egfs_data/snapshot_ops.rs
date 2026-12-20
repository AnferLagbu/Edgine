//! 快照、克隆与文件定位统计。

use super::{
    EGFS_MAX_FDS, EgfsBlockPointer, EgfsData, EgfsMetaProjection, EgfsSnapshot, EgfsSnapshotError,
    EgfsSnapshotManager, HV_DS_MAX_DATASETS, HV_META_MAGIC_V2, HV_SNAP_RECORD_BYTES, KernelError,
    Ordering, Vec,
};

impl EgfsData {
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

    pub(super) fn map_snapshot_error(err: EgfsSnapshotError) -> i32 {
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

    pub(super) fn has_writable_handles(&self, ds_id: u64) -> bool {
        let fds = self.fds.lock();
        fds.iter()
            .any(|fd| fd.used && fd.ds_id == ds_id && (fd.flags & 0x0003) != 0)
    }

    pub(super) fn restore_dataset_from_bp(&self, bp: &EgfsBlockPointer, writeable: bool) -> bool {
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
