#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::ramfs_node::{RamFsACE, RamFsDirEntry, RamFsNode};
use super::{
    DIRECT_BLOCKS, FS_CAP_CREATE, FS_CAP_READ, FS_CAP_WRITE, INDIRECT_BLOCKS_PER_BLOCK,
    RAMFS_BLOCK_SIZE, RAMFS_MAX_ACES, RAMFS_MAX_BLOCKS, RAMFS_MAX_NODES, SENSITIVITY_PUBLIC,
};
use crate::functions::fs::KernelError;
use crate::functions::fs::authorize::{self, AccessDecision, ObjectLabel};
use crate::functions::fs::dcache;
use crate::functions::fs::{VFS_MAX_NAME, VfsFileType, VfsSeekWhence, VfsStat};
use crate::privileged::mm::LazyPageArena;

use crate::functions::fs::vfs_types::SubjectId;
/// 把路径拆成 (父目录, 最后一段名字); 根路径的父目录按 `/` 处理.
fn split_parent_name(path: &str) -> (&str, &str) {
    path.rfind('/').map_or(("/", path), |pos| {
        if pos == 0 {
            ("/", &path[1..])
        } else {
            (&path[..pos], &path[pos + 1..])
        }
    })
}

/// `RamFS` 数据区 — 节点表 / 惰性页池 / 位图 / ACE 表 / 链接目标表
pub struct RamFsData {
    /// 文件系统实例标识 (dcache/icache 命名空间, 0 = 未挂载)
    ///
    /// 多个 `RamFsData` 实例 (全局 `RAMFS_DATA` / overlay 内嵌 upper/work 层 /
    /// `SafeRamFs` / `TmpFsData`) 根 inode 同为 1、节点号重叠, 独立的 `fs_id`
    /// 使共享的全局 dcache/icache 不会跨实例污染.
    pub fs_id: u32,
    /// 该实例在 `VFS_MANAGER.mounts` 中的实际挂载槽位.
    ///
    /// `fs_open` / `fs_create` 生成 inode 时必须携带真实槽位；不能硬编码 0,
    /// 否则根切换后 0 号槽可能已是另一个文件系统，mmap 写回会按错误挂载解析.
    pub mount_idx: u32,
    /// 节点表 — 惰性堆置 (见 [`RamFsData::allocate`]), 避免 BSS 常驻大数组
    pub nodes: Vec<RamFsNode>,
    /// 文件数据区 — 惰性页池 (每块 4KB, 首次写入时按需向 PMM 申请物理页)
    pub data_area: LazyPageArena<RAMFS_MAX_BLOCKS>,
    /// 节点位图 — 惰性堆置
    pub node_bitmap: Vec<u8>,
    /// 数据块位图 — 惰性堆置
    pub block_bitmap: Vec<u8>,
    /// ACE 访问控制表 — 惰性堆置
    pub aces: Vec<RamFsACE>,
    /// 符号链接目标 — 惰性堆置
    pub symlink_targets: Vec<[u8; 128]>,
    /// 符号链接长度 — 惰性堆置
    pub symlink_lens: Vec<u8>,
    /// 根节点号 (挂载后恒为 1)
    pub root_node: u32,
    /// 空闲节点计数
    pub free_nodes: AtomicU32,
    /// 空闲数据块计数
    pub free_blocks: AtomicU32,
}

// RamFsData 全部字段自动实现 Send + Sync, 无需手动 impl.

/// 全局 fs 实例标识分配器 (从 1 开始, 0 保留表示"未挂载")
static NEXT_FS_ID: AtomicU32 = AtomicU32::new(1);

/// 分配全局唯一的 fs 实例标识
///
/// 每次 `RamFsData` 挂载时调用一次, 用于隔离共享 dcache/icache 的命名空间.
/// 回绕到 0 时跳过 (0 保留给"未挂载").
fn alloc_fs_id() -> u32 {
    let id = NEXT_FS_ID.fetch_add(1, Ordering::SeqCst);
    // 回绕到 0 时改发 1 (0 保留给"未挂载")
    if id == 0 { 1 } else { id }
}

impl Default for RamFsData {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl RamFsData {
    /// 构造空实例 (各表均为空 `Vec`, 不分配堆内存).
    ///
    /// 供 BSS 静态 (`RAMFS_DATA` / `TMPFS_DATA` / `OVERLAY_FS` / `ANONYMOUS_FS`)
    /// 与 `#[cfg(test)]` 静态常量初始化使用. 真正的表内存由
    /// [`RamFsData::allocate`] 在堆就绪后惰性分配.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            fs_id: 0,
            mount_idx: 0,
            nodes: Vec::new(),
            data_area: LazyPageArena::new(),
            node_bitmap: Vec::new(),
            block_bitmap: Vec::new(),
            aces: Vec::new(),
            symlink_targets: Vec::new(),
            symlink_lens: Vec::new(),
            root_node: 0,
            free_nodes: AtomicU32::new(0),
            free_blocks: AtomicU32::new(0),
        }
    }

    /// 惰性堆置: 将各表填满到各自容量 (与旧静态数组语义等价).
    ///
    /// 逐元素 `map + collect` 构造, 避免栈上大临时对象与 rodata 模板.
    /// 由 [`RamFsData::mount`] 在挂载时调用, 或由无挂载路径的实例
    /// (如 `ANONYMOUS_FS`) 通过 [`RamFsData::ensure_allocated`] 触发.
    pub fn allocate(&mut self) {
        self.nodes = (0..RAMFS_MAX_NODES).map(|_| RamFsNode::new()).collect();
        self.node_bitmap = (0..RAMFS_MAX_NODES / 8).map(|_| 0u8).collect();
        self.block_bitmap = (0..RAMFS_MAX_BLOCKS / 8).map(|_| 0u8).collect();
        self.aces = (0..RAMFS_MAX_ACES).map(|_| RamFsACE::new()).collect();
        self.symlink_targets = (0..RAMFS_MAX_NODES).map(|_| [0u8; 128]).collect();
        self.symlink_lens = (0..RAMFS_MAX_NODES).map(|_| 0u8).collect();
    }

    /// 幂等惰性堆置: 若各表尚未分配则调用 [`RamFsData::allocate`].
    ///
    /// 供从不经 `mount` 的实例 (如 `ANONYMOUS_FS`) 在访问前确保表已就绪.
    pub fn ensure_allocated(&mut self) {
        if self.nodes.is_empty() {
            self.allocate();
        }
    }

    fn get_time() -> u64 {
        crate::arch!(timestamp())
    }

    fn block_is_free(&self, block_num: u32) -> bool {
        if block_num == 0 || block_num as usize >= RAMFS_MAX_BLOCKS {
            return false;
        }
        let byte_idx = (block_num / 8) as usize;
        let bit_idx = (block_num % 8) as usize;
        (self.block_bitmap[byte_idx] & (1 << bit_idx)) == 0
    }

    fn block_set_used(&mut self, block_num: u32) {
        if block_num == 0 || block_num as usize >= RAMFS_MAX_BLOCKS {
            return;
        }
        let byte_idx = (block_num / 8) as usize;
        let bit_idx = (block_num % 8) as usize;
        self.block_bitmap[byte_idx] |= 1 << bit_idx;
        self.free_blocks.fetch_sub(1, Ordering::SeqCst);
    }

    fn block_set_free(&mut self, block_num: u32) {
        if block_num == 0 || block_num as usize >= RAMFS_MAX_BLOCKS {
            return;
        }
        let byte_idx = (block_num / 8) as usize;
        let bit_idx = (block_num % 8) as usize;
        self.block_bitmap[byte_idx] &= !(1 << bit_idx);
        self.free_blocks.fetch_add(1, Ordering::SeqCst);
    }

    fn get_or_alloc_block(
        node: &mut RamFsNode,
        data_area: &mut LazyPageArena<RAMFS_MAX_BLOCKS>,
        block_bitmap: &mut [u8],
        free_blocks: &AtomicU32,
        block_idx: usize,
    ) -> Option<u32> {
        let direct_limit = DIRECT_BLOCKS;
        let indirect_limit = direct_limit + INDIRECT_BLOCKS_PER_BLOCK;
        let double_indirect_limit =
            indirect_limit + INDIRECT_BLOCKS_PER_BLOCK * INDIRECT_BLOCKS_PER_BLOCK;

        if block_idx < direct_limit {
            if node.direct_blocks[block_idx] == 0 {
                let new_block = Self::alloc_block_internal(data_area, block_bitmap, free_blocks);
                if new_block == u32::MAX {
                    return None;
                }
                node.direct_blocks[block_idx] = new_block;
            }
            Some(node.direct_blocks[block_idx])
        } else if block_idx < indirect_limit {
            if node.indirect_block == 0 {
                let new_indirect = Self::alloc_block_internal(data_area, block_bitmap, free_blocks);
                if new_indirect == u32::MAX {
                    return None;
                }
                node.indirect_block = new_indirect;
            }

            let indirect_offset = block_idx - direct_limit;
            let indirect_ptr_addr =
                node.indirect_block as usize * RAMFS_BLOCK_SIZE + indirect_offset * 4;

            let existing_block: u32 = data_area.read_u32(indirect_ptr_addr);

            if existing_block == 0 {
                let new_data_block =
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks);
                if new_data_block == u32::MAX {
                    return None;
                }

                if !data_area.write_u32(indirect_ptr_addr, new_data_block) {
                    return None;
                }

                Some(new_data_block)
            } else {
                Some(existing_block)
            }
        } else if block_idx < double_indirect_limit {
            if node.double_indirect_block == 0 {
                let new_double_indirect =
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks);
                if new_double_indirect == u32::MAX {
                    return None;
                }
                node.double_indirect_block = new_double_indirect;
            }

            let double_indirect_offset = block_idx - indirect_limit;
            let indirect_index = double_indirect_offset / INDIRECT_BLOCKS_PER_BLOCK;
            let block_index_in_indirect = double_indirect_offset % INDIRECT_BLOCKS_PER_BLOCK;

            let indirect_ptr_addr =
                node.double_indirect_block as usize * RAMFS_BLOCK_SIZE + indirect_index * 4;

            let existing_indirect: u32 = data_area.read_u32(indirect_ptr_addr);

            let indirect_block_num = if existing_indirect == 0 {
                let new_indirect = Self::alloc_block_internal(data_area, block_bitmap, free_blocks);
                if new_indirect == u32::MAX {
                    return None;
                }

                if !data_area.write_u32(indirect_ptr_addr, new_indirect) {
                    return None;
                }

                new_indirect
            } else {
                existing_indirect
            };

            let data_ptr_addr =
                indirect_block_num as usize * RAMFS_BLOCK_SIZE + block_index_in_indirect * 4;

            let existing_data: u32 = data_area.read_u32(data_ptr_addr);

            if existing_data == 0 {
                let new_data_block =
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks);
                if new_data_block == u32::MAX {
                    return None;
                }

                if !data_area.write_u32(data_ptr_addr, new_data_block) {
                    return None;
                }

                Some(new_data_block)
            } else {
                Some(existing_data)
            }
        } else {
            None
        }
    }

    fn alloc_block_internal(
        data_area: &mut LazyPageArena<RAMFS_MAX_BLOCKS>,
        block_bitmap: &mut [u8],
        free_blocks: &AtomicU32,
    ) -> u32 {
        for i in 1..RAMFS_MAX_BLOCKS {
            let byte_idx = i / 8;
            let bit_idx = i % 8;
            if (block_bitmap[byte_idx] & (1 << bit_idx)) == 0 {
                block_bitmap[byte_idx] |= 1 << bit_idx;
                free_blocks.fetch_sub(1, Ordering::SeqCst);

                // 页池分配失败时回滚位图与计数, 保持与原「无可用块」语义一致
                if !data_area.zero(i * RAMFS_BLOCK_SIZE, RAMFS_BLOCK_SIZE) {
                    block_bitmap[byte_idx] &= !(1 << bit_idx);
                    free_blocks.fetch_add(1, Ordering::SeqCst);
                    return u32::MAX;
                }
                return crate::functions::intcast::low_u32_from_usize(i);
            }
        }
        u32::MAX
    }

    fn block_alloc(&mut self) -> u32 {
        for i in 1..RAMFS_MAX_BLOCKS {
            if self.block_is_free(crate::functions::intcast::low_u32_from_usize(i)) {
                self.block_set_used(crate::functions::intcast::low_u32_from_usize(i));
                // 页池分配失败时回滚, 返回 u32::MAX (与原「无可用块」语义一致)
                if !self.data_area.zero(i * RAMFS_BLOCK_SIZE, RAMFS_BLOCK_SIZE) {
                    self.block_set_free(crate::functions::intcast::low_u32_from_usize(i));
                    return u32::MAX;
                }
                return crate::functions::intcast::low_u32_from_usize(i);
            }
        }
        u32::MAX
    }

    fn node_set_used(&mut self, node_id: u32) {
        if node_id as usize >= RAMFS_MAX_NODES {
            return;
        }
        let byte_idx = (node_id / 8) as usize;
        let bit_idx = (node_id % 8) as usize;
        self.node_bitmap[byte_idx] |= 1 << bit_idx;
        self.free_nodes.fetch_sub(1, Ordering::SeqCst);
    }

    /// 从页池读取一个目录项 (72 字节, 可能跨页, 经 72B 栈缓冲中转)
    fn read_dirent(arena: &LazyPageArena<RAMFS_MAX_BLOCKS>, offset: usize) -> RamFsDirEntry {
        let mut buf = [0u8; core::mem::size_of::<RamFsDirEntry>()];
        arena.read(offset, &mut buf);
        RamFsDirEntry::read_at(&buf, 0)
    }

    /// 将目录项写入页池; 返回 `false` = 目标页分配失败
    fn write_dirent(
        arena: &mut LazyPageArena<RAMFS_MAX_BLOCKS>,
        offset: usize,
        entry: &RamFsDirEntry,
    ) -> bool {
        let mut buf = [0u8; core::mem::size_of::<RamFsDirEntry>()];
        entry.write_at(&mut buf, 0);
        arena.write(offset, &buf)
    }

    fn free_indirect_chain(&mut self, indirect_block: u32, start_idx: usize, end_idx: usize) {
        if indirect_block == 0 {
            return;
        }

        for i in start_idx..end_idx.min(INDIRECT_BLOCKS_PER_BLOCK) {
            let ptr_addr = indirect_block as usize * RAMFS_BLOCK_SIZE + i * 4;
            let block_num: u32 = self.data_area.read_u32(ptr_addr);
            if block_num != 0 {
                self.block_set_free(block_num);
            }
        }

        self.block_set_free(indirect_block);
    }

    fn free_double_indirect_chain(
        &mut self,
        double_indirect_block: u32,
        start_global_idx: usize,
        end_global_idx: usize,
    ) {
        if double_indirect_block == 0 {
            return;
        }

        let start_indirect_idx = start_global_idx / INDIRECT_BLOCKS_PER_BLOCK;
        let end_indirect_idx = end_global_idx.div_ceil(INDIRECT_BLOCKS_PER_BLOCK);

        for indirect_idx in start_indirect_idx..end_indirect_idx.min(INDIRECT_BLOCKS_PER_BLOCK) {
            let indirect_ptr_addr =
                double_indirect_block as usize * RAMFS_BLOCK_SIZE + indirect_idx * 4;

            let indirect_block_num: u32 = self.data_area.read_u32(indirect_ptr_addr);

            if indirect_block_num != 0 {
                let local_start = if indirect_idx == start_indirect_idx {
                    start_global_idx % INDIRECT_BLOCKS_PER_BLOCK
                } else {
                    0
                };

                let local_end = if indirect_idx == end_indirect_idx - 1 {
                    end_global_idx % INDIRECT_BLOCKS_PER_BLOCK
                } else {
                    INDIRECT_BLOCKS_PER_BLOCK
                };

                if local_end > local_start {
                    self.free_indirect_chain(indirect_block_num, local_start, local_end);
                }
            }
        }

        self.block_set_free(double_indirect_block);
    }

    /// ACE 显式判定 — 纯数据查询 (遍历本实例的 ACE 表), 不含策略组合
    fn ace_verdict(&self, node_id: u32, subject: SubjectId, cap: u64) -> Option<bool> {
        for ace in &self.aces {
            if ace.used && ace.node_id == node_id && (ace.pwm == 0 || ace.pwm == subject.raw()) {
                if (ace.deny_mask & cap) != 0 {
                    return Some(false);
                }
                if (ace.allow_mask & cap) != 0 {
                    return Some(true);
                }
            }
        }
        None
    }

    fn check_permission(&self, node: &RamFsNode, pwm: u64, cap: u64) -> bool {
        let subject = SubjectId::new(pwm);
        let acl = self.ace_verdict(node.node_id, subject, cap);
        authorize::decide(
            subject,
            ObjectLabel {
                sensitivity: node.sensitivity,
                owner: SubjectId::new(node.owner_pwm),
                acl,
            },
            cap,
        ) == AccessDecision::Allow
    }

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

        self.free_nodes.store(
            crate::functions::intcast::low_u32_from_usize(RAMFS_MAX_NODES - 1),
            Ordering::SeqCst,
        );
        // 块号 0 保留: `direct_blocks`/间接表均以 0 表示「未分配」, 若把 0 号
        // 数据块分给文件或根目录, `get_or_alloc_block` 会把它当成空洞重新分配并
        // 清零, 覆盖原内容 (根目录块 0 被 readdir 触发换块后根条目全部丢失).
        self.free_blocks.store(
            crate::functions::intcast::low_u32_from_usize(RAMFS_MAX_BLOCKS - 1),
            Ordering::SeqCst,
        );
        self.root_node = 1;

        let block = self.block_alloc();

        self.nodes[1] = RamFsNode {
            node_id: 1,
            file_type: VfsFileType::Dir as u8,
            sensitivity: SENSITIVITY_PUBLIC,
            owner_pwm: 1,
            group_pwm: 1,
            perm: 0o777,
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

        if node_id as usize >= RAMFS_MAX_NODES || !self.nodes[node_id as usize].used {
            return None;
        }

        if !self.check_permission(&self.nodes[node_id as usize], pwm, FS_CAP_READ) {
            return None;
        }

        self.nodes[node_id as usize].atime = Self::get_time();

        Some((node_id, 0, self.nodes[node_id as usize].file_type))
    }

    /// 分配空节点槽并初始化 (目录预置数据块); 无空槽返回 `None`
    pub fn alloc_node(&mut self, file_type: u8, pwm: u64) -> Option<u32> {
        for i in 1..RAMFS_MAX_NODES {
            if !self.nodes[i].used {
                let block = self.block_alloc();
                self.nodes[i] = RamFsNode {
                    node_id: crate::functions::intcast::low_u32_from_usize(i),
                    file_type,
                    sensitivity: SENSITIVITY_PUBLIC,
                    owner_pwm: pwm,
                    group_pwm: pwm,
                    perm: 0o644,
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
                self.node_set_used(crate::functions::intcast::low_u32_from_usize(i));
                return Some(crate::functions::intcast::low_u32_from_usize(i));
            }
        }
        None
    }

    /// 按偏移读取节点数据到 `buf`; 返回实际读取字节数 (负值为错误码)
    pub fn read(&mut self, node_id: u32, offset: &mut u64, buf: &mut [u8], pwm: u64) -> i32 {
        let node = &self.nodes[node_id as usize];

        if !self.check_permission(node, pwm, FS_CAP_READ) {
            return KernelError::PermissionDenied.as_i32();
        }

        let mut bytes_read = 0usize;
        let node_size = u64::from(node.size);

        while bytes_read < buf.len() && *offset < node_size {
            let block_idx = crate::functions::intcast::usize_from_u64(*offset) / RAMFS_BLOCK_SIZE;
            let block_offset =
                crate::functions::intcast::usize_from_u64(*offset) % RAMFS_BLOCK_SIZE;
            let mut bytes_to_read = RAMFS_BLOCK_SIZE - block_offset;

            if bytes_to_read > buf.len() - bytes_read {
                bytes_to_read = buf.len() - bytes_read;
            }
            if bytes_to_read > crate::functions::intcast::usize_from_u64(node_size - *offset) {
                bytes_to_read = crate::functions::intcast::usize_from_u64(node_size - *offset);
            }

            let block_num = Self::get_or_alloc_block(
                &mut self.nodes[node_id as usize],
                &mut self.data_area,
                &mut self.block_bitmap,
                &self.free_blocks,
                block_idx,
            );

            if let Some(block_num) = block_num {
                let start = (block_num as usize) * RAMFS_BLOCK_SIZE + block_offset;
                if start + bytes_to_read <= self.data_area.capacity_bytes() {
                    self.data_area
                        .read(start, &mut buf[bytes_read..bytes_read + bytes_to_read]);
                }
            }

            bytes_read += bytes_to_read;
            *offset += bytes_to_read as u64;
        }

        self.nodes[node_id as usize].atime = Self::get_time();

        crate::functions::intcast::low_i32_from_usize(bytes_read)
    }

    /// 按偏移写入 `buf` 到节点; 返回实际写入字节数 (负值为错误码)
    pub fn write(&mut self, node_id: u32, offset: &mut u64, buf: &[u8], pwm: u64) -> i32 {
        if !self.check_permission(&self.nodes[node_id as usize], pwm, FS_CAP_CREATE) {
            return KernelError::PermissionDenied.as_i32();
        }

        let mut bytes_written = 0usize;

        while bytes_written < buf.len() {
            let block_idx = crate::functions::intcast::usize_from_u64(*offset) / RAMFS_BLOCK_SIZE;
            let block_offset =
                crate::functions::intcast::usize_from_u64(*offset) % RAMFS_BLOCK_SIZE;
            let mut bytes_to_write = RAMFS_BLOCK_SIZE - block_offset;

            if bytes_to_write > buf.len() - bytes_written {
                bytes_to_write = buf.len() - bytes_written;
            }

            let block_num = Self::get_or_alloc_block(
                &mut self.nodes[node_id as usize],
                &mut self.data_area,
                &mut self.block_bitmap,
                &self.free_blocks,
                block_idx,
            );

            match block_num {
                Some(block_num) => {
                    let start = (block_num as usize) * RAMFS_BLOCK_SIZE + block_offset;
                    if start + bytes_to_write <= self.data_area.capacity_bytes()
                        && !self
                            .data_area
                            .write(start, &buf[bytes_written..bytes_written + bytes_to_write])
                    {
                        break;
                    }
                }
                None => break,
            }

            bytes_written += bytes_to_write;
            *offset += bytes_to_write as u64;

            if *offset > u64::from(self.nodes[node_id as usize].size) {
                self.nodes[node_id as usize].size =
                    crate::functions::intcast::low_u32_from_u64(*offset);
            }
        }

        self.nodes[node_id as usize].mtime = Self::get_time();

        dcache::icache_invalidate(self.fs_id, node_id);

        crate::functions::intcast::low_i32_from_usize(bytes_written)
    }

    // ========================================================================
    // Inode 适配: offset-by-value 方法 (供 Inode adapter 调用)
    // ========================================================================
    //
    // 与 read/write 的区别: offset 按值传入而非 &mut, 由调用者 (OpenFile) 管理偏移.
    // 适用于 Plan B Inode trait 的 read/write 实现.

    /// 读取文件数据 (offset-by-value 版本, 供 Inode adapter 使用)
    ///
    /// 返回 (实际读取字节数, 新偏移).
    pub fn read_at_offset(
        &mut self,
        node_id: u32,
        offset: u64,
        buf: &mut [u8],
        pwm: u64,
    ) -> (usize, u64) {
        let node = &self.nodes[node_id as usize];

        if !self.check_permission(node, pwm, FS_CAP_READ) {
            return (0, offset);
        }

        let mut bytes_read = 0usize;
        let node_size = u64::from(node.size);
        let mut current_offset = offset;

        while bytes_read < buf.len() && current_offset < node_size {
            let block_idx =
                crate::functions::intcast::usize_from_u64(current_offset) / RAMFS_BLOCK_SIZE;
            let block_offset =
                crate::functions::intcast::usize_from_u64(current_offset) % RAMFS_BLOCK_SIZE;
            let mut bytes_to_read = RAMFS_BLOCK_SIZE - block_offset;

            if bytes_to_read > buf.len() - bytes_read {
                bytes_to_read = buf.len() - bytes_read;
            }
            if bytes_to_read > crate::functions::intcast::usize_from_u64(node_size - current_offset)
            {
                bytes_to_read =
                    crate::functions::intcast::usize_from_u64(node_size - current_offset);
            }

            let block_num = Self::get_or_alloc_block(
                &mut self.nodes[node_id as usize],
                &mut self.data_area,
                &mut self.block_bitmap,
                &self.free_blocks,
                block_idx,
            );

            if let Some(block_num) = block_num {
                let start = (block_num as usize) * RAMFS_BLOCK_SIZE + block_offset;
                if start + bytes_to_read <= self.data_area.capacity_bytes() {
                    self.data_area
                        .read(start, &mut buf[bytes_read..bytes_read + bytes_to_read]);
                }
            }

            bytes_read += bytes_to_read;
            current_offset += bytes_to_read as u64;
        }

        self.nodes[node_id as usize].atime = Self::get_time();

        (bytes_read, current_offset)
    }

    /// 写入文件数据 (offset-by-value 版本, 供 Inode adapter 使用)
    ///
    /// 返回 (实际写入字节数, 新偏移).
    pub fn write_at_offset(
        &mut self,
        node_id: u32,
        offset: u64,
        buf: &[u8],
        pwm: u64,
    ) -> (usize, u64) {
        if !self.check_permission(&self.nodes[node_id as usize], pwm, FS_CAP_CREATE) {
            return (0, offset);
        }

        let mut bytes_written = 0usize;
        let mut current_offset = offset;

        while bytes_written < buf.len() {
            let block_idx =
                crate::functions::intcast::usize_from_u64(current_offset) / RAMFS_BLOCK_SIZE;
            let block_offset =
                crate::functions::intcast::usize_from_u64(current_offset) % RAMFS_BLOCK_SIZE;
            let mut bytes_to_write = RAMFS_BLOCK_SIZE - block_offset;

            if bytes_to_write > buf.len() - bytes_written {
                bytes_to_write = buf.len() - bytes_written;
            }

            let block_num = Self::get_or_alloc_block(
                &mut self.nodes[node_id as usize],
                &mut self.data_area,
                &mut self.block_bitmap,
                &self.free_blocks,
                block_idx,
            );

            match block_num {
                Some(block_num) => {
                    let start = (block_num as usize) * RAMFS_BLOCK_SIZE + block_offset;
                    if start + bytes_to_write <= self.data_area.capacity_bytes()
                        && !self
                            .data_area
                            .write(start, &buf[bytes_written..bytes_written + bytes_to_write])
                    {
                        break;
                    }
                }
                None => break,
            }

            bytes_written += bytes_to_write;
            current_offset += bytes_to_write as u64;

            if current_offset > u64::from(self.nodes[node_id as usize].size) {
                self.nodes[node_id as usize].size =
                    crate::functions::intcast::low_u32_from_u64(current_offset);
            }
        }

        self.nodes[node_id as usize].mtime = Self::get_time();

        dcache::icache_invalidate(self.fs_id, node_id);

        (bytes_written, current_offset)
    }

    /// 获取节点 stat 信息 (供 Inode stat 使用)
    ///
    /// # Errors
    /// 当 `node_id` 超出节点表范围时返回 `InvalidArgument`;
    /// 当节点未使用 (不存在) 时返回 `FileNotFound`.
    pub fn get_stat(&self, node_id: u32, _pwm: u64) -> crate::functions::fs::KernelResult<VfsStat> {
        use crate::functions::fs::KernelError as KE;
        if node_id as usize >= RAMFS_MAX_NODES {
            return Err(KE::InvalidArgument);
        }
        let node = &self.nodes[node_id as usize];
        if !node.used {
            return Err(KE::FileNotFound);
        }
        Ok(VfsStat {
            node_id: node.node_id,
            mode: node.perm,
            uid: 0,
            gid: 0,
            size: node.size,
            atime: node.atime,
            mtime: node.mtime,
            ctime: node.ctime,
            owner_pwm: node.owner_pwm,
            group_pwm: node.group_pwm,
            perm: node.perm,
            file_type: node.file_type,
            sensitivity: node.sensitivity,
        })
    }

    /// 将节点截断到 `new_size`: 收缩时释放尾部块, 归零时释放全部数据块
    pub fn truncate(&mut self, node_id: u32, new_size: u64, pwm: u64) -> i32 {
        if node_id as usize >= RAMFS_MAX_NODES {
            return KernelError::InvalidArgument.as_i32();
        }

        {
            let node = &self.nodes[node_id as usize];
            if !node.used {
                return KernelError::FileNotFound.as_i32();
            }
            if !self.check_permission(node, pwm, FS_CAP_WRITE) {
                return KernelError::PermissionDenied.as_i32();
            }
        }
        let old_size = {
            let node = &self.nodes[node_id as usize];
            u64::from(node.size)
        };

        if new_size == old_size {
            return 0;
        }

        if new_size < old_size && new_size > 0 {
            self.truncate_shrink(node_id, new_size, old_size);
        } else if new_size == 0 {
            self.truncate_zero(node_id);
        }

        let node = &mut self.nodes[node_id as usize];
        node.size = crate::functions::intcast::low_u32_from_u64(new_size);
        node.mtime = Self::get_time();

        dcache::icache_invalidate(self.fs_id, node_id);

        0
    }

    /// 收缩路径: 归零新长度所在块的尾部, 再释放超出新长度的块
    fn truncate_shrink(&mut self, node_id: u32, new_size: u64, old_size: u64) {
        let last_block_idx =
            crate::functions::intcast::usize_from_u64(new_size - 1) / RAMFS_BLOCK_SIZE;
        let offset_in_block =
            crate::functions::intcast::usize_from_u64(new_size - 1) % RAMFS_BLOCK_SIZE;

        self.zero_tail_of_block(node_id, last_block_idx, offset_in_block);

        let first_block_to_free =
            crate::functions::intcast::usize_from_u64(new_size + RAMFS_BLOCK_SIZE as u64 - 1)
                / RAMFS_BLOCK_SIZE
                + 1;
        let last_block =
            crate::functions::intcast::usize_from_u64(old_size + RAMFS_BLOCK_SIZE as u64 - 1)
                / RAMFS_BLOCK_SIZE;

        self.free_blocks_beyond(node_id, first_block_to_free, last_block);
    }

    /// 将新长度所在块中超出新长度的尾部字节归零
    fn zero_tail_of_block(&mut self, node_id: u32, block_idx: usize, offset_in_block: usize) {
        let block_num = Self::get_or_alloc_block(
            &mut self.nodes[node_id as usize],
            &mut self.data_area,
            &mut self.block_bitmap,
            &self.free_blocks,
            block_idx,
        );

        if let Some(block_num) = block_num
            && block_num != 0
        {
            let start = block_num as usize * RAMFS_BLOCK_SIZE + offset_in_block + 1;
            let end =
                ((block_num as usize + 1) * RAMFS_BLOCK_SIZE).min(self.data_area.capacity_bytes());
            if start < end {
                self.data_area.zero(start, end - start);
            }
        }
    }

    /// 释放 `[first_block_to_free, last_block)` 内的数据块并清理级联索引块
    fn free_blocks_beyond(&mut self, node_id: u32, first_block_to_free: usize, last_block: usize) {
        let mut blocks_to_free: Vec<u32> = Vec::new();
        let node_ref = &self.nodes[node_id as usize];
        let direct_end = last_block.min(DIRECT_BLOCKS);
        let direct_start = first_block_to_free.min(direct_end);

        for &block in &node_ref.direct_blocks[direct_start..direct_end] {
            if block != 0 {
                blocks_to_free.push(block);
            }
        }

        for block_num in blocks_to_free {
            self.block_set_free(block_num);
        }

        let node_mut = &mut self.nodes[node_id as usize];
        for block in &mut node_mut.direct_blocks[direct_start..direct_end] {
            if *block != 0 {
                *block = 0;
            }
        }

        let indirect_block = self.nodes[node_id as usize].indirect_block;
        if first_block_to_free < DIRECT_BLOCKS + INDIRECT_BLOCKS_PER_BLOCK && indirect_block != 0 {
            let indirect_start = first_block_to_free.saturating_sub(DIRECT_BLOCKS);
            let indirect_end = last_block
                .saturating_sub(DIRECT_BLOCKS)
                .min(INDIRECT_BLOCKS_PER_BLOCK);
            self.free_indirect_chain(indirect_block, indirect_start, indirect_end);

            if indirect_start == 0 {
                self.nodes[node_id as usize].indirect_block = 0;
            }
        }

        let double_indirect_block = self.nodes[node_id as usize].double_indirect_block;
        if first_block_to_free >= DIRECT_BLOCKS + INDIRECT_BLOCKS_PER_BLOCK
            && double_indirect_block != 0
        {
            let double_indirect_start =
                first_block_to_free.saturating_sub(DIRECT_BLOCKS + INDIRECT_BLOCKS_PER_BLOCK);
            let double_indirect_end =
                last_block.saturating_sub(DIRECT_BLOCKS + INDIRECT_BLOCKS_PER_BLOCK);
            self.free_double_indirect_chain(
                double_indirect_block,
                double_indirect_start,
                double_indirect_end,
            );

            if double_indirect_start == 0 {
                self.nodes[node_id as usize].double_indirect_block = 0;
            }
        }
    }

    /// 归零路径: 释放全部直接块与间接块
    fn truncate_zero(&mut self, node_id: u32) {
        let mut blocks_to_free: Vec<u32> = Vec::new();
        let indirect_blk = self.nodes[node_id as usize].indirect_block;
        let double_indirect_blk = self.nodes[node_id as usize].double_indirect_block;

        {
            let node = &self.nodes[node_id as usize];
            for &block in &node.direct_blocks {
                if block != 0 {
                    blocks_to_free.push(block);
                }
            }
        }

        for block_num in blocks_to_free {
            self.block_set_free(block_num);
        }

        let node = &mut self.nodes[node_id as usize];
        for block in &mut node.direct_blocks {
            if *block != 0 {
                *block = 0;
            }
        }

        if indirect_blk != 0 {
            self.free_indirect_chain(indirect_blk, 0, INDIRECT_BLOCKS_PER_BLOCK);
            self.nodes[node_id as usize].indirect_block = 0;
        }

        if double_indirect_blk != 0 {
            self.free_double_indirect_chain(
                double_indirect_blk,
                0,
                INDIRECT_BLOCKS_PER_BLOCK * INDIRECT_BLOCKS_PER_BLOCK,
            );
            self.nodes[node_id as usize].double_indirect_block = 0;
        }
    }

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
        if name.is_empty() || name.contains('/') {
            return None;
        }

        let parent_num = self.resolve_path(parent_path)?;

        if parent_num as usize >= RAMFS_MAX_NODES || !self.nodes[parent_num as usize].used {
            return None;
        }

        if self.nodes[parent_num as usize].file_type != VfsFileType::Dir as u8 {
            return None;
        }

        if !self.check_permission(&self.nodes[parent_num as usize], pwm, FS_CAP_CREATE) {
            return None;
        }

        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        if parent_block == u32::MAX {
            return None;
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
                if core::str::from_utf8(&entry.name[..end]).unwrap_or("") == name {
                    return None;
                }
            }
        }

        let new_node_id = self.alloc_node(VfsFileType::File as u8, pwm)?;

        let parent_block = self.nodes[parent_num as usize].direct_blocks[0];
        let num_entries = self.nodes[parent_num as usize].size as usize / dirent_size;
        let offset = (parent_block as usize) * RAMFS_BLOCK_SIZE + num_entries * dirent_size;

        if offset + dirent_size > self.data_area.capacity_bytes() {
            return None;
        }

        let mut entry = RamFsDirEntry::new();
        entry.node = new_node_id;
        entry.file_type = VfsFileType::File as u8;
        entry.set_name(name);
        Self::write_dirent(&mut self.data_area, offset, &entry);

        self.nodes[parent_num as usize].size +=
            crate::functions::intcast::low_u32_from_usize(dirent_size);
        self.nodes[parent_num as usize].link_count += 1;
        self.nodes[parent_num as usize].mtime = Self::get_time();

        dcache::dcache_invalidate_parent(self.fs_id, parent_num);

        Some(new_node_id)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::sync::IrqSpinLock as Mutex;

    /// 测试专用静态实例 — 经 `RamFsData::new()` 常量初始化 (各表为空 `Vec`),
    /// 表内存由测试内 `ensure_allocated()` 惰性堆置。
    static TEST_FS: Mutex<RamFsData> = Mutex::new(RamFsData::new());

    /// `set_times`: 属主写回 / UTIME_OMIT / 非属主拒绝 / 未使用节点拒绝。
    #[test]
    fn test_set_times_owner_omit_and_permission() {
        let mut fs = TEST_FS.lock();
        // 惰性堆置各表 (避免空 Vec 索引越界)
        fs.ensure_allocated();
        // 直接构造最小已用节点 (绕过 mount/alloc 路径)
        {
            let node = &mut fs.nodes[1];
            node.node_id = 1;
            node.owner_pwm = 7;
            node.atime = 0;
            node.mtime = 0;
            node.used = true;
        }

        // 属主写回 + UTIME_OMIT: 仅 atime 更新, mtime 保持
        assert_eq!(fs.set_times(1, 111, u64::MAX, 7), 0);
        assert_eq!(fs.nodes[1].atime, 111);
        assert_eq!(fs.nodes[1].mtime, 0);

        // 非属主且特权级非 0 (未注册 pwm 恒 0xFF, fail-closed) → PermissionDenied
        assert_eq!(
            fs.set_times(1, 222, 222, 99),
            KernelError::PermissionDenied.as_i32()
        );
        // 拒绝后时间戳保持
        assert_eq!(fs.nodes[1].atime, 111);

        // 未使用节点 → FileNotFound; 越界节点 → FileNotFound
        assert_eq!(fs.set_times(2, 1, 1, 7), KernelError::FileNotFound.as_i32());
        assert_eq!(
            fs.set_times(RAMFS_MAX_NODES as u32, 1, 1, 7),
            KernelError::FileNotFound.as_i32()
        );
    }

    /// 根目录数据块不得落在块号 0 (0 是 `direct_blocks` 的「未分配」哨兵):
    /// 读取根目录 (getdents) 不得触发重新分配空块并让根条目整体消失.
    #[test]
    fn test_root_dir_block_is_nonzero_and_read_preserves_entries() {
        let mut fs = RamFsData::new();
        assert_eq!(fs.mount("/"), 0);
        let root = fs.root_node as usize;
        let root_block = fs.nodes[root].direct_blocks[0];
        assert_ne!(root_block, 0, "根目录块号不能为 0 (未分配哨兵冲突)");

        // 建一个根下文件, 再以读取目录内容的方式读根节点: 修复前 get_or_alloc_block
        // 会把块 0 当作未分配合成新块, 根条目随即全部不可见.
        assert!(fs.create_file("/", "alpha", 0).is_some());
        assert!(fs.resolve_path("/alpha").is_some());
        let mut off = 0u64;
        let mut buf = [0u8; 4096];
        let n = fs.read(fs.root_node, &mut off, &mut buf, 0);
        assert!(n > 0, "读取根目录应有条目数据");
        assert!(
            buf[..usize::try_from(n).unwrap()]
                .windows(5)
                .any(|w| w == b"alpha"),
            "读取根目录必须仍包含 alpha 条目"
        );
        assert!(
            fs.resolve_path("/alpha").is_some(),
            "读取根目录后条目仍应可解析"
        );
    }
}
