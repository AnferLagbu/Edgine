//! 磁盘校验、fsck 与修复流程。

use super::{
    BTreeMap, BTreeSet, EgfsBlockPointer, EgfsData, EgfsDataset, EgfsDmuObject, EgfsDva,
    EgfsFsckReport, EgfsMetadataHeaderV2, EgfsObjType, EgfsScrubReport, EgfsSnapshot,
    EgfsSnapshotState, EgfsUberblock, EgfsZap, EgfsZilPersist, HV_DMU_OBJ_META, HV_DMU_OBJ_ROOT,
    HV_META_MAGIC_V1, HV_META_MAGIC_V2, HV_ZIL_BLOCK_SIZE, KernelError, Ordering, Vec, vec,
    verify_bp_tree,
};

impl EgfsData {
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
    pub(super) fn check_zil_tail(&self, ub: &EgfsUberblock, report: &mut EgfsFsckReport) {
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

    pub(super) fn expected_link_count(obj: &EgfsDmuObject, ref_count: u32) -> Option<u32> {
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

    pub(super) fn check_dataset_dir_entries(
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

    pub(super) fn check_dataset_objects(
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

    pub(super) fn check_dataset_xattrs(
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

    pub(super) fn check_snapshot_references(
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
    pub(super) fn check_references(&self, report: &mut EgfsFsckReport) {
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

    pub(super) fn prune_invalid_snapshots(&self, ds_ids: &BTreeSet<u64>) -> (bool, BTreeSet<u64>) {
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

    pub(super) fn repair_snapshot_refcounts(&self, origin_counts: &BTreeMap<u64, u64>) -> bool {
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

    pub(super) fn prune_invalid_objects(ds: &mut EgfsDataset) -> bool {
        let mut objs = ds.objset.objects.lock();
        let before = objs.len();
        objs.retain(|key, obj| obj.used && obj.obj_id == *key);
        objs.len() != before
    }

    pub(super) fn repair_dataset_dir(ds: &mut EgfsDataset) -> bool {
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

    pub(super) fn repair_dataset_xattrs(ds: &mut EgfsDataset) -> bool {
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

    pub(super) fn repair_dataset_links(ds: &mut EgfsDataset) -> bool {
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

    pub(super) fn repair_dataset_references(ds: &mut EgfsDataset) -> bool {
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
}
