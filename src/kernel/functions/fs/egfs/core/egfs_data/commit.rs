//! 事务提交、同步与超级块安装。

use super::{EgfsBlockPointer, EgfsData, EgfsMetadataHeaderV2, KernelError, Ordering};

impl EgfsData {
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
    pub(super) fn commit_pre_uberblock(
        &self,
        txg: u64,
        bp: &EgfsBlockPointer,
    ) -> Option<EgfsBlockPointer> {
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
    pub(super) fn commit_final_uberblock(
        &self,
        txg: u64,
        meta_bp: Option<EgfsBlockPointer>,
    ) -> i32 {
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
    pub(super) fn install_after_commit(
        &self,
        bp: &EgfsBlockPointer,
        header: &EgfsMetadataHeaderV2,
    ) {
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        ds.install_lazy_metadata(Self::lazy_from_header(header), header.next_obj_id);
        *ds.root_bp.lock() = *bp;
    }

    /// 提交成功后切换当前根, 并在无快照/克隆引用时回收过期块并刷新 spacemap.
    pub(super) fn reclaim_after_commit(
        &self,
        bp: EgfsBlockPointer,
        old_root: EgfsBlockPointer,
        txg: u64,
    ) {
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
}
