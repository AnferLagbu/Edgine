//! 元数据序列化、解析与恢复。

use super::{
    EgfsArcBufType, EgfsBlockPointer, EgfsCksumType, EgfsCloneDatasetRecord, EgfsCompType,
    EgfsData, EgfsDataset, EgfsDmuObject, EgfsFailPoint, EgfsLazyMeta, EgfsLazyStream,
    EgfsMetadataHeaderV2, EgfsSnapshot, EgfsSnapshotManager, EgfsZap, EgfsZilPersist,
    EgfsZilRecord, HV_BTREE_BLOCK_BYTES, HV_META_HEADER_BYTES, HV_META_MAGIC_V1, HV_META_MAGIC_V2,
    HV_ZIL_BLOCK_SIZE, Ordering, ParsedMetadata, SerializeSnapshot, Vec, ZIL_RECORD_CAPACITY,
    block_tree, decode_clone_datasets, encode_clone_datasets, meta_lazy, vec,
};

impl EgfsData {
    /// 把已提交的旧根元数据块及其五条元数据流登记为延迟回收.
    ///
    /// 旧根可能仍被快照或克隆引用, 因此只入队, 是否真正释放由提交后的
    /// 引用检查决定; 元数据流每次同步均整树重写, 不与新根共享子树.
    pub(super) fn defer_old_metadata_root(&self, old_root: &EgfsBlockPointer) {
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
    pub(super) fn serialize_dataset_metadata(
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

    pub(super) fn write_meta_stream(
        &self,
        bytes: &[u8],
        txg: u64,
        label: &str,
    ) -> Option<EgfsBlockPointer> {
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

    pub(super) fn write_meta_block(&self, meta: &[u8], txg: u64) -> Option<EgfsBlockPointer> {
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
    pub(super) fn write_zil_commit_block(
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
    pub(super) fn collect_serialize_snapshot(&self) -> Option<SerializeSnapshot> {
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
    pub(super) fn read_meta_block(&self, bp: &EgfsBlockPointer) -> Option<Vec<u8>> {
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
    pub(super) fn decode_v2_header(meta: &[u8]) -> Option<EgfsMetadataHeaderV2> {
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

    pub(super) fn lazy_from_header(header: &EgfsMetadataHeaderV2) -> EgfsLazyMeta {
        EgfsLazyMeta::new(
            EgfsLazyStream::new(header.obj_bp, header.obj_len, header.obj_count),
            EgfsLazyStream::new(header.dir_bp, header.dir_len, header.entry_count),
            EgfsLazyStream::new(header.xattr_bp, header.xattr_len, header.xattr_count),
        )
    }

    /// 按需恢复数据集元数据: 仅校验头部与快照/克隆表, 对象/目录/xattr 留待首次访问.
    pub(super) fn deserialize_dataset_metadata(&self, bp: &EgfsBlockPointer) -> bool {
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

    pub(super) fn restore_clone_datasets_lazy(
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

    pub(super) fn restore_clone_dataset_from_bp(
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
    pub(super) fn parse_dataset_metadata(&self, bp: &EgfsBlockPointer) -> Option<ParsedMetadata> {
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
    pub(super) fn parse_v1_metadata(&self, meta: &[u8]) -> Option<ParsedMetadata> {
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
    pub(super) fn parse_v2_metadata(&self, meta: &[u8]) -> Option<ParsedMetadata> {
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

    pub(super) fn read_v2_xattr(&self, header: &EgfsMetadataHeaderV2) -> Option<EgfsZap> {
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

    pub(super) fn read_v2_snapshots(
        &self,
        header: &EgfsMetadataHeaderV2,
    ) -> Option<(Vec<EgfsSnapshot>, u64)> {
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

    pub(super) fn read_v2_clone_datasets(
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

    pub(super) fn read_object_and_dir(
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
    pub(super) fn restore_metadata(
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

    pub(super) fn populate_dataset(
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

    pub(super) fn read_le32(buf: &[u8], off: usize) -> Option<u32> {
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

    pub(super) fn read_le64(buf: &[u8], off: usize) -> Option<u64> {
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
}
