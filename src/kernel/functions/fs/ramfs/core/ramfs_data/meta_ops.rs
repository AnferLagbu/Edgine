//! `RamFS` 目录项、属性、链接与定位操作。

use super::{
    FS_CAP_CREATE, FS_CAP_WRITE, KernelError, RAMFS_BLOCK_SIZE, RAMFS_MAX_NODES, RamFsData,
    RamFsDirEntry, SubjectId, VFS_MAX_NAME, VfsFileType, VfsSeekWhence, VfsStat, authorize, dcache,
    split_parent_name,
};

impl RamFsData {
    /// 删除路径对应目录项并释放节点与数据块; 错误返回负错误码
    pub fn unlink(&mut self, path: &str, pwm: u64) -> i32 {
        let Some(node_id) = self.resolve_path(path) else {
            return KernelError::FileNotFound.as_i32();
        };

        {
            let node = &self.nodes[node_id as usize];
            if !node.used {
                return KernelError::FileNotFound.as_i32();
            }
            if !self.check_permission(node, pwm, FS_CAP_WRITE) {
                return KernelError::PermissionDenied.as_i32();
            }
        }

        let (parent_path, name) = path.rfind('/').map_or(("/", path), |pos| {
            if pos == 0 {
                ("/", &path[1..])
            } else {
                (&path[..pos], &path[pos + 1..])
            }
        });

        let Some(parent_num) = self.resolve_path(parent_path) else {
            return KernelError::FileNotFound.as_i32();
        };

        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        let mut found = false;
        if parent_block != u32::MAX {
            let dirent_size = core::mem::size_of::<RamFsDirEntry>();
            let num_entries = self.nodes[parent_num as usize].size as usize / dirent_size;

            for i in 0..num_entries {
                let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
                let mut entry = Self::read_dirent(&self.data_area, offset);
                if entry.node == node_id {
                    let end = entry
                        .name
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(VFS_MAX_NAME);
                    if core::str::from_utf8(&entry.name[..end]).unwrap_or("") == name {
                        entry.node = 0;
                        Self::write_dirent(&mut self.data_area, offset, &entry);
                        found = true;
                        break;
                    }
                }
            }
        }
        if !found {
            return KernelError::FileNotFound.as_i32();
        }

        // POSIX unlink 只摘目录项, 最后一个硬链接消失后才释放 inode 数据.
        // 旧实现无条件 truncate + used=false, 会让仍存在的 `/p2b.txt` 变成
        // 指向已释放节点的悬空目录项 (WASM P2 硬链接验收暴露).
        let remaining = self.nodes[node_id as usize].link_count.saturating_sub(1);
        self.nodes[node_id as usize].link_count = remaining;
        if remaining > 0 {
            dcache::dcache_invalidate_parent(self.fs_id, parent_num);
            return 0;
        }

        self.truncate(node_id, 0, pwm);
        {
            let node = &mut self.nodes[node_id as usize];
            node.used = false;
            node.file_type = 0;
            node.link_count = 0;
            node.owner_pwm = 0;
        }

        dcache::dcache_invalidate_parent(self.fs_id, parent_num);
        dcache::icache_invalidate(self.fs_id, node_id);

        0
    }

    /// 在同一 `RamFS` 内重命名目录项 (不复制节点数据).
    ///
    /// 旧实现 `fs_rename` 走 `unlink + link(0,0,..)` 会把源文件真的删掉,
    /// 且 link 目标参数为 0 必然失败, 属于静默数据丢失. WASM P2 的
    /// `path_rename` 验收暴露了这一点, 这里补一个真正的目录项搬移.
    pub fn rename(&mut self, old_path: &str, new_path: &str, pwm: u64) -> i32 {
        if old_path == new_path {
            return 0;
        }
        let Some(node_id) = self.resolve_path(old_path) else {
            return KernelError::FileNotFound.as_i32();
        };
        if node_id as usize >= RAMFS_MAX_NODES || !self.nodes[node_id as usize].used {
            return KernelError::FileNotFound.as_i32();
        }

        let (old_parent_path, old_name) = split_parent_name(old_path);
        let (new_parent_path, new_name) = split_parent_name(new_path);
        if old_name.is_empty() || new_name.is_empty() || new_name.contains('/') {
            return KernelError::InvalidArgument.as_i32();
        }

        let Some(old_parent) = self.resolve_path(old_parent_path) else {
            return KernelError::FileNotFound.as_i32();
        };
        let Some(new_parent) = self.resolve_path(new_parent_path) else {
            return KernelError::FileNotFound.as_i32();
        };
        if self.nodes[new_parent as usize].file_type != VfsFileType::Dir as u8 {
            return KernelError::NotADirectory.as_i32();
        }
        if !self.check_permission(&self.nodes[old_parent as usize], pwm, FS_CAP_WRITE)
            || !self.check_permission(&self.nodes[new_parent as usize], pwm, FS_CAP_CREATE)
        {
            return KernelError::PermissionDenied.as_i32();
        }

        // 目标名已存在: 简化实现返回 AlreadyExists (不覆盖).
        let new_block = self.nodes[new_parent as usize].direct_blocks[0];
        if new_block != u32::MAX {
            let dirent_size = core::mem::size_of::<RamFsDirEntry>();
            let num_entries = self.nodes[new_parent as usize].size as usize / dirent_size;
            for i in 0..num_entries {
                let offset = (new_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
                let entry = Self::read_dirent(&self.data_area, offset);
                if entry.node != 0 {
                    let end = entry
                        .name
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(VFS_MAX_NAME);
                    if core::str::from_utf8(&entry.name[..end]).unwrap_or("") == new_name {
                        return KernelError::AlreadyExists.as_i32();
                    }
                }
            }
        }

        // 从旧父目录摘掉目录项 (留空槽, 不缩减目录 size).
        let old_block = self.nodes[old_parent as usize].direct_blocks[0];
        if old_block != u32::MAX {
            let dirent_size = core::mem::size_of::<RamFsDirEntry>();
            let num_entries = self.nodes[old_parent as usize].size as usize / dirent_size;
            for i in 0..num_entries {
                let offset = (old_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
                let mut entry = Self::read_dirent(&self.data_area, offset);
                if entry.node == node_id {
                    entry.node = 0;
                    Self::write_dirent(&mut self.data_area, offset, &entry);
                    break;
                }
            }
        }

        // 挂到新父目录.
        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let num_entries = self.nodes[new_parent as usize].size as usize / dirent_size;
        let offset = (new_block as usize) * RAMFS_BLOCK_SIZE + num_entries * dirent_size;
        if offset + dirent_size > self.data_area.capacity_bytes() {
            return KernelError::NoSpace.as_i32();
        }
        let mut entry = RamFsDirEntry::new();
        entry.node = node_id;
        entry.file_type = self.nodes[node_id as usize].file_type;
        entry.set_name(new_name);
        Self::write_dirent(&mut self.data_area, offset, &entry);
        self.nodes[new_parent as usize].size +=
            crate::functions::intcast::low_u32_from_usize(dirent_size);
        self.nodes[new_parent as usize].mtime = Self::get_time();

        dcache::dcache_invalidate_parent(self.fs_id, old_parent);
        dcache::dcache_invalidate_parent(self.fs_id, new_parent);
        0
    }

    /// 删除**空**目录: 判空 → 摘父目录项 → 释放节点.
    ///
    /// 与 `unlink` 的区别: 目标必须是目录、必须为空 (忽略 `.` / `..`), 成功后
    /// 节点立即释放. 旧 `fs_rmdir` 只做 `truncate(0)` 就报成功, 非空目录会被
    /// 误删且父目录项残留在原地 (WASM P3 的 rmdir 错误分支暴露).
    pub fn rmdir(&mut self, path: &str, pwm: u64) -> i32 {
        if path.is_empty() || path == "/" {
            return KernelError::PermissionDenied.as_i32();
        }
        let Some(node_id) = self.resolve_path(path) else {
            return KernelError::FileNotFound.as_i32();
        };
        {
            let node = &self.nodes[node_id as usize];
            if !node.used {
                return KernelError::FileNotFound.as_i32();
            }
            if node.file_type != VfsFileType::Dir as u8 {
                return KernelError::NotADirectory.as_i32();
            }
        }

        let (parent_path, name) = split_parent_name(path);
        if name.is_empty() {
            return KernelError::InvalidArgument.as_i32();
        }
        let Some(parent_num) = self.resolve_path(parent_path) else {
            return KernelError::FileNotFound.as_i32();
        };

        // 判空: 目录项里的 `.` / `..` 是 mkdir 预置的元条目, 不计入非空.
        let node_block = self.nodes[node_id as usize].direct_blocks[0];
        if node_block != u32::MAX {
            let dirent_size = core::mem::size_of::<RamFsDirEntry>();
            let num_entries = self.nodes[node_id as usize].size as usize / dirent_size;
            for i in 0..num_entries {
                let offset = (node_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
                let entry = Self::read_dirent(&self.data_area, offset);
                if entry.node == 0 {
                    continue;
                }
                let end = entry
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(VFS_MAX_NAME);
                let entry_name = core::str::from_utf8(&entry.name[..end]).unwrap_or("");
                if entry_name != "." && entry_name != ".." {
                    return KernelError::NotEmpty.as_i32();
                }
            }
        }

        // 摘父目录项 (按名字匹配, 不能只按节点号: 硬链接共用节点).
        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        let mut found = false;
        if parent_block != u32::MAX {
            let dirent_size = core::mem::size_of::<RamFsDirEntry>();
            let num_entries = self.nodes[parent_num as usize].size as usize / dirent_size;
            for i in 0..num_entries {
                let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
                let mut entry = Self::read_dirent(&self.data_area, offset);
                if entry.node != node_id {
                    continue;
                }
                let end = entry
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(VFS_MAX_NAME);
                if core::str::from_utf8(&entry.name[..end]).unwrap_or("") == name {
                    entry.node = 0;
                    Self::write_dirent(&mut self.data_area, offset, &entry);
                    found = true;
                    break;
                }
            }
        }
        if !found {
            return KernelError::FileNotFound.as_i32();
        }

        // 释放节点 (空目录无数据块, truncate 仅归零 size / 释放块表).
        self.truncate(node_id, 0, pwm);
        {
            let node = &mut self.nodes[node_id as usize];
            node.used = false;
            node.file_type = 0;
            node.link_count = 0;
            node.owner_pwm = 0;
        }
        self.nodes[parent_num as usize].mtime = Self::get_time();
        dcache::dcache_invalidate_parent(self.fs_id, parent_num);
        dcache::icache_invalidate(self.fs_id, node_id);
        0
    }

    /// 在父目录下创建普通文件; 已存在或父目录无效时返回 `None`
    pub fn create_file(&mut self, parent_path: &str, name: &str, pwm: u64) -> Option<u32> {
        self.create_node(parent_path, name, pwm, VfsFileType::File)
    }

    /// 在父目录下创建指定类型的节点（普通文件或 FIFO 标记节点）.
    pub fn create_node(
        &mut self,
        parent_path: &str,
        name: &str,
        pwm: u64,
        file_type: VfsFileType,
    ) -> Option<u32> {
        self.create_node_inner(parent_path, name, pwm, file_type, 0o644, 0)
            .ok()
    }

    /// 在父目录下创建特殊节点（完整 `mknod` 语义），错误返回负 errno.
    ///
    /// `mode` 仅取权限位（`0o7777`），`rdev` 为 Linux 32 位设备号；非设备
    /// 节点会忽略 `rdev`. 与 `create_node` 共用同一目录项/权限/容量检查.
    pub fn mknod(
        &mut self,
        parent_path: &str,
        name: &str,
        pwm: u64,
        file_type: VfsFileType,
        mode: u16,
        rdev: u32,
    ) -> i32 {
        match self.create_node_inner(parent_path, name, pwm, file_type, mode, rdev) {
            Ok(_) => 0,
            Err(err) => err.as_i32(),
        }
    }

    fn create_node_inner(
        &mut self,
        parent_path: &str,
        name: &str,
        pwm: u64,
        file_type: VfsFileType,
        mode: u16,
        rdev: u32,
    ) -> Result<u32, KernelError> {
        if name.is_empty() || name.contains('/') {
            return Err(KernelError::InvalidArgument);
        }
        if name == "." || name == ".." || name.len() >= VFS_MAX_NAME {
            return Err(KernelError::InvalidArgument);
        }

        let parent_num = self
            .resolve_path(parent_path)
            .ok_or(KernelError::FileNotFound)?;

        let parent_idx = parent_num as usize;
        if parent_idx >= RAMFS_MAX_NODES || !self.nodes[parent_idx].used {
            return Err(KernelError::FileNotFound);
        }
        if self.nodes[parent_idx].file_type != VfsFileType::Dir as u8 {
            return Err(KernelError::NotADirectory);
        }
        if !self.check_permission(&self.nodes[parent_idx], pwm, FS_CAP_CREATE) {
            return Err(KernelError::PermissionDenied);
        }

        let parent_block = self.nodes[parent_idx].direct_blocks[0];
        if parent_block == u32::MAX {
            return Err(KernelError::NoSpace);
        }

        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let num_entries = self.nodes[parent_idx].size as usize / dirent_size;

        for i in 0..num_entries {
            let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
            let entry = Self::read_dirent(&self.data_area, offset);
            if entry.node != 0 {
                let end = entry
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(VFS_MAX_NAME);
                if core::str::from_utf8(&entry.name[..end]).unwrap_or("") == name {
                    return Err(KernelError::AlreadyExists);
                }
            }
        }

        let new_node_id = self
            .alloc_node(file_type.as_u8(), pwm)
            .ok_or(KernelError::NoSpace)?;
        {
            let node = &mut self.nodes[new_node_id as usize];
            node.perm = mode & 0o7777;
            if matches!(file_type, VfsFileType::Dev | VfsFileType::BlockDev) {
                node.rdev = rdev;
            }
        }

        let parent_block = self.nodes[parent_idx].direct_blocks[0];
        let num_entries = self.nodes[parent_idx].size as usize / dirent_size;
        let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + num_entries * dirent_size;

        if offset + dirent_size > self.data_area.capacity_bytes() {
            // 回滚已分配节点，避免目录项写不下时泄漏 inode.
            let node = &mut self.nodes[new_node_id as usize];
            node.used = false;
            node.file_type = 0;
            node.link_count = 0;
            return Err(KernelError::NoSpace);
        }

        let mut entry = RamFsDirEntry::new();
        entry.node = new_node_id;
        entry.file_type = file_type.as_u8();
        entry.set_name(name);
        Self::write_dirent(&mut self.data_area, offset, &entry);

        self.nodes[parent_idx].size += crate::functions::intcast::low_u32_from_usize(dirent_size);
        self.nodes[parent_idx].link_count += 1;
        self.nodes[parent_idx].mtime = Self::get_time();

        dcache::dcache_invalidate_parent(self.fs_id, parent_num);

        Ok(new_node_id)
    }

    /// 在父目录下创建子目录 (预置 `.`/`..`); 错误返回负错误码
    pub fn mkdir(&mut self, parent_path: &str, name: &str, pwm: u64) -> i32 {
        if name.is_empty() || name.contains('/') {
            return KernelError::InvalidArgument.as_i32();
        }

        let Some(parent_num) = self.resolve_path(parent_path) else {
            return KernelError::FileNotFound.as_i32();
        };

        if parent_num as usize >= RAMFS_MAX_NODES {
            return KernelError::InvalidArgument.as_i32();
        }

        if !self.nodes[parent_num as usize].used {
            return KernelError::FileNotFound.as_i32();
        }

        if self.nodes[parent_num as usize].file_type != VfsFileType::Dir as u8 {
            return KernelError::NotADirectory.as_i32();
        }

        if !self.check_permission(&self.nodes[parent_num as usize], pwm, FS_CAP_CREATE) {
            return KernelError::PermissionDenied.as_i32();
        }

        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        if parent_block == u32::MAX {
            return KernelError::FileNotFound.as_i32();
        }

        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let num_entries = self.nodes[parent_num as usize].size as usize / dirent_size;

        for i in 0..num_entries {
            let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
            let entry = Self::read_dirent(&self.data_area, offset);

            if entry.node != 0 {
                let end = entry
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(VFS_MAX_NAME);
                let existing_name = core::str::from_utf8(&entry.name[..end]).unwrap_or("");
                if existing_name == name {
                    return KernelError::AlreadyExists.as_i32();
                }
            }
        }

        let Some(new_node_id) = self.alloc_node(VfsFileType::Dir as u8, pwm) else {
            return KernelError::FileNotFound.as_i32();
        };

        let block = self.nodes[new_node_id as usize].direct_blocks[0];
        if block == u32::MAX {
            return KernelError::FileNotFound.as_i32();
        }

        let block_base = (block as usize) * RAMFS_BLOCK_SIZE;
        let mut dot = RamFsDirEntry::new();
        dot.node = new_node_id;
        dot.file_type = VfsFileType::Dir as u8;
        dot.set_name(".");
        Self::write_dirent(&mut self.data_area, block_base, &dot);

        let mut dotdot = RamFsDirEntry::new();
        dotdot.node = parent_num;
        dotdot.file_type = VfsFileType::Dir as u8;
        dotdot.set_name("..");
        Self::write_dirent(&mut self.data_area, block_base + dirent_size, &dotdot);

        self.nodes[new_node_id as usize].link_count = 2;

        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        if parent_block == u32::MAX {
            return KernelError::FileNotFound.as_i32();
        }

        let num_entries = self.nodes[parent_num as usize].size as usize / dirent_size;
        let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + num_entries * dirent_size;

        if offset + dirent_size > self.data_area.capacity_bytes() {
            return KernelError::NoSpace.as_i32();
        }

        let mut entry = RamFsDirEntry::new();
        entry.node = new_node_id;
        entry.file_type = VfsFileType::Dir as u8;
        entry.set_name(name);
        Self::write_dirent(&mut self.data_area, offset, &entry);

        self.nodes[parent_num as usize].size +=
            crate::functions::intcast::low_u32_from_usize(dirent_size);
        self.nodes[parent_num as usize].link_count += 1;
        self.nodes[parent_num as usize].mtime = Self::get_time();

        dcache::dcache_invalidate_parent(self.fs_id, parent_num);

        0
    }

    /// 获取节点 stat; 节点未使用或越界返回 `None`
    pub fn stat(&self, node_id: u32) -> Option<VfsStat> {
        let node = &self.nodes[node_id as usize];

        if !node.used {
            return None;
        }

        Some(VfsStat {
            node_id: node.node_id,
            mode: node.perm,
            uid: 0xFFFF_FFFF,
            gid: 0xFFFF_FFFF,
            size: node.size,
            atime: node.atime,
            mtime: node.mtime,
            ctime: node.ctime,
            owner_pwm: node.owner_pwm,
            group_pwm: node.group_pwm,
            perm: node.perm,
            file_type: node.file_type,
            rdev: node.rdev,
            sensitivity: node.sensitivity,
        })
    }

    /// 修改节点权限位; 仅属主或特权级 0 允许, 错误返回负错误码
    pub fn chmod(&mut self, path: &str, mode: u16, pwm: u64) -> i32 {
        let Some(node_id) = self.resolve_path(path) else {
            return KernelError::FileNotFound.as_i32();
        };

        let node = &mut self.nodes[node_id as usize];
        if !node.used {
            return KernelError::FileNotFound.as_i32();
        }

        if node.owner_pwm != pwm && !authorize::is_system_privileged(SubjectId::new(pwm)) {
            return KernelError::PermissionDenied.as_i32();
        }

        node.perm = mode;
        node.ctime = Self::get_time();
        0
    }

    /// 修改节点属主 (属组默认跟随属主)
    pub fn chown(&mut self, path: &str, owner_pwm: u64, pwm: u64) -> i32 {
        self.chown_ext(path, owner_pwm, 0, pwm)
    }

    /// 修改节点属主与属组; 仅特权级 0 允许, 错误返回负错误码
    pub fn chown_ext(&mut self, path: &str, owner_pwm: u64, group_pwm: u64, pwm: u64) -> i32 {
        let Some(node_id) = self.resolve_path(path) else {
            return KernelError::FileNotFound.as_i32();
        };

        let node = &mut self.nodes[node_id as usize];
        if !node.used {
            return KernelError::FileNotFound.as_i32();
        }

        if !authorize::is_system_privileged(SubjectId::new(pwm)) {
            return KernelError::PermissionDenied.as_i32();
        }

        node.owner_pwm = owner_pwm;
        if group_pwm != 0 {
            node.group_pwm = group_pwm;
        } else if owner_pwm != 0 {
            node.group_pwm = owner_pwm;
        }
        node.ctime = Self::get_time();
        0
    }

    /// 设置节点时间戳 (atime/mtime), `u64::MAX` 表示该字段不修改 (utimensat 的
    /// `UTIME_OMIT` 语义)。
    ///
    /// 与 `chmod`/`chown` 同判据: 属主或特权级 0 方可写回, 判据与写回同锁域
    /// (调用方持锁, 不引入二次路径解析, 无 TOCTOU 窗口)。任一字段实际变更时
    /// 更新 `ctime` 为元数据变更时刻。
    ///
    /// # Errors
    ///
    /// - 节点号越界或节点未使用: `KernelError::FileNotFound`;
    /// - 非属主且特权级非 0: `KernelError::PermissionDenied`。
    pub fn set_times(&mut self, node_id: u32, atime: u64, mtime: u64, pwm: u64) -> i32 {
        if node_id as usize >= RAMFS_MAX_NODES {
            return KernelError::FileNotFound.as_i32();
        }
        let node = &mut self.nodes[node_id as usize];
        if !node.used {
            return KernelError::FileNotFound.as_i32();
        }
        if node.owner_pwm != pwm && !authorize::is_system_privileged(SubjectId::new(pwm)) {
            return KernelError::PermissionDenied.as_i32();
        }
        let changed = atime != u64::MAX || mtime != u64::MAX;
        if atime != u64::MAX {
            node.atime = atime;
        }
        if mtime != u64::MAX {
            node.mtime = mtime;
        }
        if changed {
            node.ctime = Self::get_time();
        }
        0
    }

    /// 按 `whence` 计算新偏移; 节点无效或结果为负返回 `None`
    pub fn seek(
        &self,
        node_id: u32,
        current_offset: u64,
        offset: i64,
        whence: VfsSeekWhence,
    ) -> Option<u64> {
        if node_id as usize >= RAMFS_MAX_NODES {
            return None;
        }

        let node = &self.nodes[node_id as usize];
        if !node.used {
            return None;
        }

        let file_size = i64::from(node.size);

        let new_offset = match whence {
            VfsSeekWhence::Set => offset,
            VfsSeekWhence::Cur => {
                let current = current_offset.cast_signed();
                current + offset
            }
            VfsSeekWhence::End => file_size + offset,
        };

        if new_offset < 0 {
            return None;
        }

        Some(new_offset.cast_unsigned())
    }

    /// 获取节点文件大小; 节点无效或未使用返回 `None`
    pub fn get_file_size(&self, node_id: u32) -> Option<u32> {
        if node_id as usize >= RAMFS_MAX_NODES {
            return None;
        }

        let node = &self.nodes[node_id as usize];
        if !node.used {
            return None;
        }

        Some(node.size)
    }

    /// 在父目录下为目标节点创建硬链接目录项; 错误返回负错误码
    pub fn link(&mut self, parent_node: u32, target_node: u32, name: &str, _pwm: u64) -> i32 {
        if name.is_empty() || name.contains('/') {
            return KernelError::InvalidArgument.as_i32();
        }
        if parent_node as usize >= RAMFS_MAX_NODES || target_node as usize >= RAMFS_MAX_NODES {
            return KernelError::InvalidArgument.as_i32();
        }
        if !self.nodes[parent_node as usize].used || !self.nodes[target_node as usize].used {
            return KernelError::FileNotFound.as_i32();
        }
        if self.nodes[parent_node as usize].file_type != VfsFileType::Dir as u8 {
            return KernelError::NotADirectory.as_i32();
        }

        let parent = &self.nodes[parent_node as usize];
        let parent_block = parent.direct_blocks[0];
        if parent_block == u32::MAX {
            return KernelError::FileNotFound.as_i32();
        }

        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let num_entries = parent.size as usize / dirent_size;

        for i in 0..num_entries {
            let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
            let entry = Self::read_dirent(&self.data_area, offset);
            if entry.node != 0 {
                let end = entry
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(VFS_MAX_NAME);
                let existing = core::str::from_utf8(&entry.name[..end]).unwrap_or("");
                if existing == name {
                    return KernelError::AlreadyExists.as_i32();
                }
            }
        }

        let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + num_entries * dirent_size;
        if offset + dirent_size > self.data_area.capacity_bytes() {
            return KernelError::NoSpace.as_i32();
        }

        let mut entry = RamFsDirEntry::new();
        entry.node = target_node;
        entry.file_type = self.nodes[target_node as usize].file_type;
        entry.set_name(name);
        Self::write_dirent(&mut self.data_area, offset, &entry);

        self.nodes[parent_node as usize].size +=
            crate::functions::intcast::low_u32_from_usize(dirent_size);
        self.nodes[parent_node as usize].link_count += 1;
        self.nodes[parent_node as usize].mtime = Self::get_time();
        self.nodes[target_node as usize].link_count += 1;

        dcache::dcache_invalidate_parent(self.fs_id, parent_node);

        0
    }

    /// 创建符号链接节点并写入目录项; 返回新节点号 (负值为错误码)
    pub fn symlink(&mut self, target: &str, parent_path: &str, name: &str, pwm: u64) -> i32 {
        if name.is_empty() || name.contains('/') {
            return KernelError::InvalidArgument.as_i32();
        }
        if target.is_empty() || target.len() >= 128 {
            return KernelError::NameTooLong.as_i32();
        }
        let Some(parent_num) = self.resolve_path(parent_path) else {
            return KernelError::FileNotFound.as_i32();
        };
        if parent_num as usize >= RAMFS_MAX_NODES || !self.nodes[parent_num as usize].used {
            return KernelError::FileNotFound.as_i32();
        }
        if self.nodes[parent_num as usize].file_type != VfsFileType::Dir as u8 {
            return KernelError::NotADirectory.as_i32();
        }
        if !self.check_permission(&self.nodes[parent_num as usize], pwm, FS_CAP_CREATE) {
            return KernelError::PermissionDenied.as_i32();
        }

        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        if parent_block == u32::MAX {
            return KernelError::FileNotFound.as_i32();
        }
        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let num_entries = self.nodes[parent_num as usize].size as usize / dirent_size;
        for i in 0..num_entries {
            let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
            let entry = Self::read_dirent(&self.data_area, offset);
            if entry.node != 0 {
                let end = entry
                    .name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(VFS_MAX_NAME);
                let existing = core::str::from_utf8(&entry.name[..end]).unwrap_or("");
                if existing == name {
                    return KernelError::AlreadyExists.as_i32();
                }
            }
        }

        let Some(new_id) = self.alloc_node(VfsFileType::Symlink as u8, pwm) else {
            return KernelError::FileNotFound.as_i32();
        };
        let now = Self::get_time();
        let target_bytes = target.as_bytes();
        let target_len = target_bytes.len();
        {
            let node = &mut self.nodes[new_id as usize];
            node.node_id = new_id;
            node.file_type = VfsFileType::Symlink as u8;
            node.perm = 0o777;
            node.owner_pwm = pwm;
            node.link_count = 1;
            node.atime = now;
            node.mtime = now;
            node.ctime = now;
            node.used = true;
        }
        self.symlink_targets[new_id as usize][..target_len].copy_from_slice(target_bytes);
        self.symlink_lens[new_id as usize] =
            crate::functions::intcast::low_u8_from_usize(target_len);

        let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + num_entries * dirent_size;
        if offset + dirent_size > self.data_area.capacity_bytes() {
            let n = &mut self.nodes[new_id as usize];
            n.used = false;
            n.file_type = 0;
            n.link_count = 0;
            self.symlink_lens[new_id as usize] = 0;
            return KernelError::NoSpace.as_i32();
        }
        let mut entry = RamFsDirEntry::new();
        entry.node = new_id;
        entry.file_type = VfsFileType::Symlink as u8;
        entry.set_name(name);
        Self::write_dirent(&mut self.data_area, offset, &entry);

        self.nodes[parent_num as usize].size +=
            crate::functions::intcast::low_u32_from_usize(dirent_size);
        self.nodes[parent_num as usize].link_count += 1;
        self.nodes[parent_num as usize].mtime = now;

        dcache::dcache_invalidate_parent(self.fs_id, parent_num);

        new_id.cast_signed()
    }

    /// 读取符号链接目标到 `buf`; 返回字节数 (负值为错误码)
    pub fn readlink(&self, node_id: u32, buf: &mut [u8]) -> i32 {
        if node_id as usize >= RAMFS_MAX_NODES {
            return KernelError::InvalidArgument.as_i32();
        }
        let node = &self.nodes[node_id as usize];
        if !node.used || node.file_type != VfsFileType::Symlink as u8 {
            return KernelError::InvalidArgument.as_i32();
        }
        let len = self.symlink_lens[node_id as usize] as usize;
        if len > buf.len() {
            return KernelError::NoSpace.as_i32();
        }
        buf[..len].copy_from_slice(&self.symlink_targets[node_id as usize][..len]);
        crate::functions::intcast::low_i32_from_usize(len)
    }
}
