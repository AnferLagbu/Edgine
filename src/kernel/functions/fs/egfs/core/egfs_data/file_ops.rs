//! 文件描述符与文件数据读写操作。

use super::{
    EGFS_MAX_FDS, EgfsArcBufType, EgfsArcKey, EgfsBlockPointer, EgfsData, EgfsDmuObject,
    EgfsFailPoint, EgfsMetaProjection, EgfsObjType, EgfsZilRecord, HV_BTREE_BLOCK_BYTES,
    HV_POOL_BLOCK_SIZE, KernelError, Ordering, block_tree, vec,
};

impl EgfsData {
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
        let cap = (count as usize).min(buf.len());
        let result = self.read_obj_at(obj_id, offset, &mut buf[..cap]);
        if result > 0 {
            let mut fds = self.fds.lock();
            fds[fd as usize].offset += u64::from(result.cast_unsigned());
        }
        result
    }

    /// 按对象号与显式偏移读取 (不依赖 fd, 也不推进 fd 偏移).
    ///
    /// 供 VFS 按 inode 寻址的路径使用: `mmap` 页缺失预读 (`fs_pread_inode`) 与
    /// `msync` 写回前的 `stat` 都需要在 close fd 后仍能定位同一对象.
    pub fn read_obj_at(&self, obj_id: u64, offset: u64, buf: &mut [u8]) -> i32 {
        let Some(obj) = self.object_lazy(obj_id) else {
            return KernelError::FileNotFound.as_i32();
        };
        let available = if offset < obj.size {
            crate::functions::intcast::usize_from_u64(obj.size - offset)
        } else {
            0
        };
        let to_read = available.min(buf.len());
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
        crate::functions::intcast::low_i32_from_usize(to_read)
    }

    /// 构造文件数据块的 ARC 键 (数据块以 4 KiB 对齐, 键跨写入稳定).
    pub(super) fn data_arc_key(obj_id: u64, logical: u64) -> EgfsArcKey {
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
        let to_write = (count as usize).min(buf.len());
        self.write_obj_at_impl(obj_id, offset, &buf[..to_write], Some(fd))
    }

    /// 按对象号与显式偏移写入 (不依赖 fd, 也不推进 fd 偏移).
    ///
    /// 供 msync 写回路径使用; 长度由调用方按文件大小截断, 不扩张文件.
    pub fn write_obj_at(&self, obj_id: u64, offset: u64, buf: &[u8]) -> i32 {
        if let Some(code) = self.reject_if_read_only() {
            return code;
        }
        self.write_obj_at_impl(obj_id, offset, buf, None)
    }

    /// 显式对象/偏移写入主体; `fd` 仅用于兼容旧 fd 写路径的偏移推进.
    fn write_obj_at_impl(&self, obj_id: u64, offset: u64, buf: &[u8], fd: Option<u32>) -> i32 {
        let obj = {
            let datasets = self.datasets.lock();
            match datasets[0].get_obj_lazy(&self.spa, obj_id) {
                Some(o) => o,
                None => return KernelError::FileNotFound.as_i32(),
            }
        };
        let to_write = buf.len();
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
    pub(super) fn object_lazy(&self, obj_id: u64) -> Option<EgfsDmuObject> {
        let datasets = self.datasets.lock();
        datasets[0].get_obj_lazy(&self.spa, obj_id)
    }

    /// 把对象元数据写回数据集对象表.
    pub(super) fn save_object_meta(&self, obj: &EgfsDmuObject) {
        let datasets = self.datasets.lock();
        datasets[0].objset.put_obj(obj);
    }

    /// 把对象块指针登记到当前打开的事务组脏列表.
    pub(super) fn add_dirty_to_open_txg(&self, bp: EgfsBlockPointer) {
        let txg_guard = self.txg_group.lock();
        if let Some(ref txg_group) = *txg_guard {
            txg_group.add_dirty_to_open(bp);
        }
    }

    /// 提交一次写入后的对象元数据、事务组脏记录与文件偏移推进.
    pub(super) fn finish_write(
        &self,
        fd: Option<u32>,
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
        if let Some(fd) = fd {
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
}
