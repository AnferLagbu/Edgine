#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};

use super::ramfs_node::{RamFsACE, RamFsDirEntry, RamFsNode};
use super::{
    DIRECT_BLOCKS, FS_CAP_CREATE, FS_CAP_READ, FS_CAP_WRITE, INDIRECT_BLOCKS_PER_BLOCK,
    RAMFS_BLOCK_SIZE, RAMFS_INITIAL_NODES, RAMFS_MAX_ACES, RAMFS_NODE_GROW_STEP,
    SENSITIVITY_PUBLIC,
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
    /// 文件数据区 — 动态惰性页池 (每块 4KB, 首次写入时按需向 PMM 申请物理页)
    pub data_area: LazyPageArena,
    /// 节点位图 — 惰性堆置
    pub node_bitmap: Vec<u8>,
    /// 数据块位图 — 随块号增长动态扩容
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
    /// 已登记的数据块槽数量 (块号 0 保留, 随分配按需增长)
    pub total_blocks: u32,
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
            total_blocks: 0,
        }
    }

    /// 惰性堆置: 将各表填满到各自容量 (与旧静态数组语义等价).
    ///
    /// 逐元素 `map + collect` 构造, 避免栈上大临时对象与 rodata 模板.
    /// 由 [`RamFsData::mount`] 在挂载时调用, 或由无挂载路径的实例
    /// (如 `ANONYMOUS_FS`) 通过 [`RamFsData::ensure_allocated`] 触发.
    pub fn allocate(&mut self) {
        self.nodes = (0..RAMFS_INITIAL_NODES).map(|_| RamFsNode::new()).collect();
        self.node_bitmap = (0..RAMFS_INITIAL_NODES.div_ceil(8)).map(|_| 0u8).collect();
        self.block_bitmap = Vec::new();
        // 块号 0 永久保留为「未分配」哨兵, 首个真实数据块从 1 开始按需追加.
        self.total_blocks = 1;
        self.aces = (0..RAMFS_MAX_ACES).map(|_| RamFsACE::new()).collect();
        self.symlink_targets = (0..RAMFS_INITIAL_NODES).map(|_| [0u8; 128]).collect();
        self.symlink_lens = (0..RAMFS_INITIAL_NODES).map(|_| 0u8).collect();
        // 节点 0 为保留哨兵, 其余槽位初始均空闲 (mount 后根节点占用会再扣减).
        self.free_nodes.store(
            crate::functions::intcast::low_u32_from_usize(self.nodes.len().saturating_sub(1)),
            Ordering::SeqCst,
        );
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

    fn block_set_free(&mut self, block_num: u32) {
        if block_num == 0 || block_num >= self.total_blocks {
            return;
        }
        let byte_idx = (block_num / 8) as usize;
        let bit_idx = (block_num % 8) as usize;
        let Some(byte) = self.block_bitmap.get_mut(byte_idx) else {
            return;
        };
        if (*byte & (1 << bit_idx)) != 0 {
            *byte &= !(1 << bit_idx);
            self.free_blocks.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn get_or_alloc_block(
        node: &mut RamFsNode,
        data_area: &mut LazyPageArena,
        block_bitmap: &mut Vec<u8>,
        free_blocks: &AtomicU32,
        total_blocks: &mut u32,
        block_idx: usize,
    ) -> Option<u32> {
        let direct_limit = DIRECT_BLOCKS;
        let indirect_limit = direct_limit + INDIRECT_BLOCKS_PER_BLOCK;
        let double_indirect_limit =
            indirect_limit + INDIRECT_BLOCKS_PER_BLOCK * INDIRECT_BLOCKS_PER_BLOCK;

        if block_idx < direct_limit {
            if node.direct_blocks[block_idx] == 0 {
                let new_block =
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks, total_blocks);
                if new_block == u32::MAX {
                    return None;
                }
                node.direct_blocks[block_idx] = new_block;
            }
            Some(node.direct_blocks[block_idx])
        } else if block_idx < indirect_limit {
            if node.indirect_block == 0 {
                let new_indirect =
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks, total_blocks);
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
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks, total_blocks);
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
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks, total_blocks);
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
                let new_indirect =
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks, total_blocks);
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
                    Self::alloc_block_internal(data_area, block_bitmap, free_blocks, total_blocks);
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

    /// 确保块位图覆盖到 `block_num` (含该位所在字节), 必要时按需扩容.
    fn ensure_block_bitmap(block_bitmap: &mut Vec<u8>, block_num: u32) -> bool {
        let needed = (block_num as usize / 8) + 1;
        if needed <= block_bitmap.len() {
            return true;
        }
        let additional = needed - block_bitmap.len();
        if block_bitmap.try_reserve(additional).is_err() {
            return false;
        }
        block_bitmap.resize(needed, 0);
        true
    }

    fn alloc_block_internal(
        data_area: &mut LazyPageArena,
        block_bitmap: &mut Vec<u8>,
        free_blocks: &AtomicU32,
        total_blocks: &mut u32,
    ) -> u32 {
        for i in 1..*total_blocks {
            let byte_idx = i as usize / 8;
            let bit_idx = i as usize % 8;
            if let Some(byte) = block_bitmap.get_mut(byte_idx)
                && (*byte & (1 << bit_idx)) == 0
            {
                *byte |= 1 << bit_idx;
                free_blocks.fetch_sub(1, Ordering::SeqCst);

                // 页池分配失败时回滚位图与计数, 保持与原「无可用块」语义一致
                if !data_area.zero(i as usize * RAMFS_BLOCK_SIZE, RAMFS_BLOCK_SIZE) {
                    *byte &= !(1 << bit_idx);
                    free_blocks.fetch_add(1, Ordering::SeqCst);
                    return u32::MAX;
                }
                return i;
            }
        }

        // 位图范围内无空闲块: 在末尾按需追加一个新块号 (只受 u32 编号空间与
        // 物理内存约束, 不再有固定块数上限).
        let i = *total_blocks;
        if i == u32::MAX || !Self::ensure_block_bitmap(block_bitmap, i) {
            return u32::MAX;
        }
        let byte_idx = i as usize / 8;
        let bit_idx = i as usize % 8;
        if let Some(byte) = block_bitmap.get_mut(byte_idx) {
            *byte |= 1 << bit_idx;
        }
        *total_blocks = i + 1;

        if !data_area.zero(i as usize * RAMFS_BLOCK_SIZE, RAMFS_BLOCK_SIZE) {
            if let Some(byte) = block_bitmap.get_mut(byte_idx) {
                *byte &= !(1 << bit_idx);
            }
            *total_blocks = i;
            return u32::MAX;
        }
        i
    }

    fn block_alloc(&mut self) -> u32 {
        Self::alloc_block_internal(
            &mut self.data_area,
            &mut self.block_bitmap,
            &self.free_blocks,
            &mut self.total_blocks,
        )
    }

    /// 标记节点槽为已使用 (幂等; 仅在位从空闲翻转为占用时扣减 `free_nodes`).
    fn node_set_used(&mut self, node_id: u32) {
        let idx = node_id as usize;
        if idx >= self.nodes.len() {
            return;
        }
        let byte_idx = idx / 8;
        let bit_idx = idx % 8;
        let Some(byte) = self.node_bitmap.get_mut(byte_idx) else {
            return;
        };
        let mask = 1u8 << bit_idx;
        if (*byte & mask) == 0 {
            *byte |= mask;
            self.free_nodes.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// 释放节点槽: 清位图并归还未使用节点计数 (幂等).
    fn node_set_free(&mut self, node_id: u32) {
        let idx = node_id as usize;
        if idx >= self.nodes.len() {
            return;
        }
        let byte_idx = idx / 8;
        let bit_idx = idx % 8;
        if let Some(byte) = self.node_bitmap.get_mut(byte_idx) {
            let mask = 1u8 << bit_idx;
            if (*byte & mask) != 0 {
                *byte &= !mask;
                self.free_nodes.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    /// 确保节点表覆盖到 `min_len` 个槽: 按 `RAMFS_NODE_GROW_STEP` 成块追加
    /// `nodes` / 位图 / 符号链接目标与长度表; 分配失败时保持原状并返回 `false`.
    fn ensure_node_capacity(&mut self, min_len: usize) -> bool {
        if min_len <= self.nodes.len() {
            return true;
        }
        let current = self.nodes.len();
        let mut target = current.saturating_add(RAMFS_NODE_GROW_STEP);
        while target < min_len {
            target = match target.checked_add(RAMFS_NODE_GROW_STEP) {
                Some(next) => next,
                None => return false,
            };
        }
        let add = target - current;
        let bitmap_target = target.div_ceil(8);
        let bitmap_add = bitmap_target.saturating_sub(self.node_bitmap.len());
        if self.nodes.try_reserve(add).is_err()
            || self.node_bitmap.try_reserve(bitmap_add).is_err()
            || self.symlink_targets.try_reserve(add).is_err()
            || self.symlink_lens.try_reserve(add).is_err()
        {
            return false;
        }
        for _ in 0..add {
            self.nodes.push(RamFsNode::new());
            self.symlink_targets.push([0u8; 128]);
            self.symlink_lens.push(0);
        }
        self.node_bitmap.resize(bitmap_target, 0);
        self.free_nodes.fetch_add(
            crate::functions::intcast::low_u32_from_usize(add),
            Ordering::SeqCst,
        );
        true
    }

    /// 释放节点槽并清空其元数据 (不含数据块回收; 调用方需先 `truncate`).
    pub(crate) fn release_node(&mut self, node_id: u32) {
        let idx = node_id as usize;
        if idx >= self.nodes.len() {
            return;
        }
        {
            let node = &mut self.nodes[idx];
            node.used = false;
            node.file_type = 0;
            node.link_count = 0;
            node.owner_pwm = 0;
            node.size = 0;
        }
        if let Some(lens) = self.symlink_lens.get_mut(idx) {
            *lens = 0;
        }
        if let Some(target) = self.symlink_targets.get_mut(idx) {
            target.fill(0);
        }
        self.node_set_free(node_id);
    }

    /// 按需扩容节点表 (供 `alloc_node` 在现有槽全部占用时调用).
    fn grow_nodes(&mut self) -> bool {
        let target = self.nodes.len().saturating_add(RAMFS_NODE_GROW_STEP);
        self.ensure_node_capacity(target)
    }

    /// 从页池读取一个目录项 (72 字节, 可能跨页, 经 72B 栈缓冲中转)
    fn read_dirent(arena: &LazyPageArena, offset: usize) -> RamFsDirEntry {
        let mut buf = [0u8; core::mem::size_of::<RamFsDirEntry>()];
        arena.read(offset, &mut buf);
        RamFsDirEntry::read_at(&buf, 0)
    }

    /// 将目录项写入页池; 返回 `false` = 目标页分配失败
    fn write_dirent(arena: &mut LazyPageArena, offset: usize, entry: &RamFsDirEntry) -> bool {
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
}

mod data_ops;
mod lifecycle;
mod meta_ops;

#[cfg(test)]
mod tests;
