//! 目录、链接与属性操作。

use alloc::string::String;
use alloc::vec::Vec;

use super::{
    EgfsArcBufType, EgfsCksumType, EgfsCompType, EgfsData, EgfsDmuObject, EgfsMetaProjection,
    EgfsObjType, EgfsZilRecord, HV_POOL_BLOCK_SIZE, KernelError,
};

impl EgfsData {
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
    /// 按对象号取元数据 (不依赖路径/fd), 供按 inode 寻址的 VFS 路径使用.
    pub fn stat_obj(&self, obj_id: u64) -> Option<EgfsDmuObject> {
        if !self.is_initialized() {
            return None;
        }
        self.object_lazy(obj_id)
    }

    /// 按路径取元数据.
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

    /// 列出目录的直接子项 `(name, obj_id, is_dir)`，按名字排序.
    ///
    /// EGFS 以平坦全路径 ZAP 承载逻辑目录；此处按 `parent_path/` 前缀过滤
    /// 仅保留单层子项，供 `Inode::readdir` 提供稳定游标（排序后下标）.
    #[must_use]
    pub fn list_dir_children(&self, parent_path: &str) -> Option<Vec<(String, u64, bool)>> {
        if !self.is_initialized() {
            return None;
        }
        let parent = parent_path.trim_matches('/');
        let datasets = self.datasets.lock();
        let ds = &datasets[0];
        if !ds.ensure_dir_loaded(&self.spa) {
            return None;
        }
        let prefix = if parent.is_empty() {
            String::new()
        } else {
            alloc::format!("{parent}/")
        };
        let mut children = Vec::new();
        for key in ds.dir_zap.keys() {
            let Some(rest) = key.strip_prefix(&prefix) else {
                continue;
            };
            if rest.is_empty() || rest.contains('/') {
                continue;
            }
            let Some(obj_id) = ds.dir_zap.lookup_u64(&key) else {
                continue;
            };
            let Some(obj) = ds.get_obj_lazy(&self.spa, obj_id) else {
                continue;
            };
            children.push((String::from(rest), obj_id, obj.is_dir()));
        }
        children.sort_by(|a, b| a.0.cmp(&b.0));
        Some(children)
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

            let Some(new_bp) =
                self.spa
                    .allocate(target_bytes.len() as u64, cksum_type, comp_type, txg)
            else {
                return KernelError::NoSpace.as_i32();
            };
            if self.is_disk_mode() {
                let block_len = new_bp
                    .get_dva(0)
                    .map_or_else(
                        || crate::functions::intcast::usize_from_u64(HV_POOL_BLOCK_SIZE),
                        |dva| crate::functions::intcast::usize_from_u64(u64::from(dva.asize)),
                    )
                    .max(target_bytes.len());
                let mut block = alloc::vec![0u8; block_len];
                block[..target_bytes.len()].copy_from_slice(target_bytes);
                if self.spa.write_bp(&new_bp, &block) != 0 {
                    return KernelError::Io.as_i32();
                }
            }
            let arc_key = Self::data_arc_key(obj_id, 0);
            self.spa
                .arc
                .insert(arc_key, target_bytes, EgfsArcBufType::Data);
            if let Some(mut obj) = ds.objset.get_obj(obj_id) {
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

        let block_key = Self::data_arc_key(obj_id, 0);
        if let Some(data) = self.spa.arc.lookup_slice(&block_key) {
            let n = to_read.min(data.len());
            buf[..n].copy_from_slice(&data[..n]);
            // 缓存条目短于请求长度时, 尾部按稀疏块补零.
            buf[n..to_read].fill(0);
            return crate::functions::intcast::low_i32_from_usize(to_read);
        }
        if self.is_disk_mode() {
            let mut disk_buf =
                alloc::vec![0u8; crate::functions::intcast::usize_from_u64(HV_POOL_BLOCK_SIZE)];
            if self.spa.read_bp(&obj.bp, &mut disk_buf) == 0 {
                self.spa
                    .arc
                    .insert(block_key, &disk_buf, EgfsArcBufType::Data);
                let n = to_read.min(disk_buf.len());
                buf[..n].copy_from_slice(&disk_buf[..n]);
                buf[n..to_read].fill(0);
                return crate::functions::intcast::low_i32_from_usize(to_read);
            }
        }

        KernelError::Io.as_i32()
    }

    /// 解析已存在的路径到对象编号.
    pub(super) fn resolve_existing_object(&self, path: &str) -> Result<u64, KernelError> {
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
}
