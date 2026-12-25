//! `RamFS` 路径解析、挂载、打开与节点分配。

use core::sync::atomic::Ordering;

use super::{
    FS_CAP_READ, RAMFS_BLOCK_SIZE, RamFsData, RamFsDirEntry, RamFsNode, SENSITIVITY_PUBLIC,
    VFS_MAX_NAME, VfsFileType, alloc_fs_id, dcache,
};

impl RamFsData {
    /// 解析路径为节点号 (dcache 命中加速; 未命中时线性扫描目录项并回填缓存)
    pub fn resolve_path(&self, path: &str) -> Option<u32> {
        let mut current = self.root_node;
        let p = path.trim_start_matches('/');

        if p.is_empty() {
            return Some(current);
        }

        for component in p.split('/') {
            if component.is_empty() {
                continue;
            }

            // dcache 快速路径
            match dcache::dcache_lookup(self.fs_id, current, component) {
                dcache::DCacheResult::Hit { ino, file_type: _ } => {
                    current = ino;
                    continue;
                }
                dcache::DCacheResult::Negative => {
                    return None;
                }
                dcache::DCacheResult::Miss => {}
            }

            let node = &self.nodes[current as usize];

            if node.file_type != VfsFileType::Dir as u8 {
                return None;
            }

            let block_num = node.direct_blocks[0];
            if block_num == u32::MAX {
                return None;
            }

            let dirent_size = core::mem::size_of::<RamFsDirEntry>();
            let num_entries = node.size as usize / dirent_size;

            let mut found = false;

            for i in 0..num_entries {
                let offset = (block_num as usize) * RAMFS_BLOCK_SIZE + i * dirent_size;
                let entry = Self::read_dirent(&self.data_area, offset);

                if entry.node != 0 {
                    let end = entry
                        .name
                        .iter()
                        .position(|&b| b == 0)
                        .unwrap_or(VFS_MAX_NAME);
                    let name = core::str::from_utf8(&entry.name[..end]).unwrap_or("");
                    if name == component {
                        current = entry.node;
                        found = true;
                        dcache::dcache_insert(
                            self.fs_id,
                            node.node_id,
                            component,
                            entry.node,
                            entry.file_type,
                        );
                        break;
                    }
                }
            }

            if !found {
                dcache::dcache_insert_negative(self.fs_id, node.node_id, component);
                return None;
            }
        }

        Some(current)
    }

    /// 挂载: 分配 fs 实例标识, 惰性堆置各表并建立根目录 (节点 1); 恒返回 0
    pub fn mount(&mut self, _path: &str) -> i32 {
        // 分配全局唯一的 fs 实例标识, 使共享的 dcache/icache 按实例隔离
        self.fs_id = alloc_fs_id();
        // 惰性堆置各表 (等价于旧 `fill` 逐表清零), 建立空表基线
        self.allocate();
        self.data_area.clear();

        // 节点 0 保留为位图哨兵; 其余节点槽在首次使用时按需增长.
        self.free_nodes.store(
            crate::functions::intcast::low_u32_from_usize(self.nodes.len().saturating_sub(1)),
            Ordering::SeqCst,
        );
        // 块号 0 保留: `direct_blocks`/间接表均以 0 表示「未分配」. 块槽按需增长,
        // 初始仅保留块号 0, 首个数据块 (根目录) 由 block_alloc 追加为块号 1.
        self.free_blocks.store(0, Ordering::SeqCst);
        self.total_blocks = 1;
        self.root_node = 1;

        let block = self.block_alloc();

        self.nodes[1] = RamFsNode {
            node_id: 1,
            file_type: VfsFileType::Dir as u8,
            sensitivity: SENSITIVITY_PUBLIC,
            owner_pwm: 1,
            group_pwm: 1,
            perm: 0o777,
            rdev: 0,
            size: crate::functions::intcast::low_u32_from_usize(
                2 * core::mem::size_of::<RamFsDirEntry>(),
            ),
            atime: Self::get_time(),
            mtime: Self::get_time(),
            ctime: Self::get_time(),
            direct_blocks: [block, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            indirect_block: 0,
            double_indirect_block: 0,
            link_count: 2,
            used: true,
        };
        self.node_set_used(1);

        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let offset = (block as usize) * RAMFS_BLOCK_SIZE;

        let mut dot = Self::read_dirent(&self.data_area, offset);
        dot.node = 1;
        dot.file_type = VfsFileType::Dir as u8;
        dot.set_name(".");
        Self::write_dirent(&mut self.data_area, offset, &dot);

        let mut dotdot = Self::read_dirent(&self.data_area, offset + dirent_size);
        dotdot.node = 1;
        dotdot.file_type = VfsFileType::Dir as u8;
        dotdot.set_name("..");
        Self::write_dirent(&mut self.data_area, offset + dirent_size, &dotdot);

        0
    }

    /// 打开路径对应节点并校验读权限; 返回 (节点号, 会话句柄, 文件类型)
    pub fn open(&mut self, path: &str, _flags: u32, pwm: u64) -> Option<(u32, u64, u8)> {
        if path.is_empty() {
            return None;
        }

        let node_id = self.resolve_path(path)?;

        if node_id as usize >= self.nodes.len() || !self.nodes[node_id as usize].used {
            return None;
        }

        if !self.check_permission(&self.nodes[node_id as usize], pwm, FS_CAP_READ) {
            return None;
        }

        self.nodes[node_id as usize].atime = Self::get_time();

        Some((node_id, 0, self.nodes[node_id as usize].file_type))
    }

    /// 分配空节点槽并初始化 (目录预置数据块); 节点表满时按需扩容.
    ///
    /// 仅受物理内存与 u32 节点号空间约束, 不再有固定节点上限.
    pub fn alloc_node(&mut self, file_type: u8, pwm: u64) -> Option<u32> {
        let slot = self
            .nodes
            .iter()
            .enumerate()
            .skip(1)
            .find_map(|(i, node)| (!node.used).then_some(i));
        let idx = if let Some(idx) = slot {
            idx
        } else {
            let idx = self.nodes.len();
            if !self.grow_nodes() {
                return None;
            }
            idx
        };
        let block = if file_type == VfsFileType::Dir as u8 {
            let block = self.block_alloc();
            if block == u32::MAX {
                return None;
            }
            block
        } else {
            0
        };
        let node_id = crate::functions::intcast::low_u32_from_usize(idx);
        self.nodes[idx] = RamFsNode {
            node_id,
            file_type,
            sensitivity: SENSITIVITY_PUBLIC,
            owner_pwm: pwm,
            group_pwm: pwm,
            perm: 0o644,
            rdev: 0,
            size: if file_type == VfsFileType::Dir as u8 {
                crate::functions::intcast::low_u32_from_usize(
                    2 * core::mem::size_of::<RamFsDirEntry>(),
                )
            } else {
                0
            },
            atime: Self::get_time(),
            mtime: Self::get_time(),
            ctime: Self::get_time(),
            direct_blocks: [block, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
            indirect_block: 0,
            double_indirect_block: 0,
            link_count: 1,
            used: true,
        };
        if let Some(lens) = self.symlink_lens.get_mut(idx) {
            *lens = 0;
        }
        self.node_set_used(node_id);
        Some(node_id)
    }
}
