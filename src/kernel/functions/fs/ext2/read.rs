#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//! ext2 读取核心逻辑

use super::block_group::Ext2BlockGroupDescriptor;
use super::dir::Ext2DirEntry;
use super::inode::Ext2Inode;
use super::super_block::Ext2SuperBlock;
use crate::functions::fs::KernelError;
use crate::privileged::egdf::{egdf_blk_read_sectors, egdf_blk_write_sectors};
use alloc::vec::Vec;

const SECTOR_SIZE: usize = 512;
const DIRECT_BLOCKS: usize = 12;

/// 把路径拆成 `(父路径, 末段名字)`.
fn split_parent_name(path: &str) -> (&str, &str) {
    let trimmed = path.trim_end_matches('/');
    trimmed.rfind('/').map_or(("/", trimmed), |pos| {
        if pos == 0 {
            ("/", &trimmed[1..])
        } else {
            (&trimmed[..pos], &trimmed[pos + 1..])
        }
    })
}

fn validate_name(name: &str) -> Result<(), KernelError> {
    if name.is_empty() {
        return Err(KernelError::InvalidArgument);
    }
    if name.len() > 255 {
        return Err(KernelError::NameTooLong);
    }
    if name.contains('/') {
        return Err(KernelError::InvalidArgument);
    }
    Ok(())
}

fn now_secs_u32() -> u32 {
    let ticks = crate::privileged::syscall::api::get_ticks();
    let hz = u64::from(crate::privileged::timer::get_frequency()).max(1);
    u32::try_from(ticks / hz).unwrap_or(u32::MAX)
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// ext2 文件系统实例
pub struct Ext2Fs {
    /// 超级块
    pub super_block: Ext2SuperBlock,
    /// 块组描述符表
    pub block_groups: Vec<Ext2BlockGroupDescriptor>,
    /// 块设备索引
    pub device_idx: u8,
}

impl Ext2Fs {
    /// 打开 ext2 文件系统
    ///
    /// # Errors
    /// 当超级块或块组描述符表读取失败时返回 `Io`;
    /// 当引导数据不是合法 ext2 超级块时返回 `InvalidArgument`.
    pub fn open(device_idx: u8) -> Result<Self, KernelError> {
        let mut sb_data = [0u8; 1024];
        egdf_blk_read_sectors(device_idx, 2, 2, &mut sb_data)?;

        let super_block =
            Ext2SuperBlock::from_bytes(&sb_data).ok_or(KernelError::InvalidArgument)?;
        if super_block.s_inodes_per_group == 0 || super_block.s_blocks_per_group == 0 {
            return Err(KernelError::InvalidArgument);
        }

        // 块组描述符表可能跨多个块, 按块组数量一次读全.
        let block_size = super_block.block_size() as usize;
        let bg_count = super_block.block_group_count() as usize;
        let bgd_blocks = (bg_count * 32).div_ceil(block_size).max(1);
        let bgd_block = u64::from(super_block.bgd_block());
        let bgd_sector = (bgd_block * block_size as u64) / SECTOR_SIZE as u64;
        let bgd_sector_count =
            crate::functions::intcast::low_u32_from_usize(bgd_blocks * block_size / SECTOR_SIZE);
        let mut bgd_data = alloc::vec![0u8; bgd_blocks * block_size];
        egdf_blk_read_sectors(device_idx, bgd_sector, bgd_sector_count, &mut bgd_data)?;
        let block_groups = Ext2BlockGroupDescriptor::from_table(&bgd_data, bg_count);

        Ok(Self {
            super_block,
            block_groups,
            device_idx,
        })
    }

    /// 读取 inode
    ///
    /// # Errors
    /// 当 inode 所属块组越界或 inode 数据解析失败时返回 `InvalidArgument`;
    /// 当底层扇区读取失败时返回 `Io`.
    pub fn read_inode(&mut self, inode_num: u32) -> Result<Ext2Inode, KernelError> {
        if inode_num == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let block_group = (inode_num - 1) / self.super_block.s_inodes_per_group;
        if block_group as usize >= self.block_groups.len() {
            return Err(KernelError::InvalidArgument);
        }
        let bgd = self.block_groups[block_group as usize];
        let inode_data =
            super::alloc::read_inode_bytes(self.device_idx, &self.super_block, &bgd, inode_num)?;
        Ext2Inode::from_bytes(&inode_data).ok_or(KernelError::InvalidArgument)
    }

    /// 写入 inode 到磁盘
    ///
    /// # Errors
    /// 错误条件与 [`super::alloc::write_inode`] 相同, 参见其 `# Errors` 段.
    pub fn save_inode(&self, inode_num: u32, inode: &Ext2Inode) -> Result<(), KernelError> {
        super::alloc::write_inode(
            self.device_idx,
            &self.super_block,
            &self.block_groups,
            inode_num,
            inode,
        )
    }

    /// 读取数据块
    ///
    /// # Errors
    /// 当底层扇区读取失败时返回 `Io`.
    pub fn read_block(&self, block_num: u32) -> Result<Vec<u8>, KernelError> {
        let block_size = self.super_block.block_size() as usize;
        let mut data = alloc::vec![0u8; block_size];
        let sector = u64::from(block_num) * block_size as u64 / SECTOR_SIZE as u64;
        let sector_count = crate::functions::intcast::low_u32_from_usize(block_size / SECTOR_SIZE);
        egdf_blk_read_sectors(self.device_idx, sector, sector_count, &mut data)?;
        Ok(data)
    }

    /// 写入数据块
    ///
    /// # Errors
    /// 错误条件与 [`super::alloc::write_block`] 相同, 参见其 `# Errors` 段.
    pub fn save_block(&self, block_num: u32, data: &[u8]) -> Result<(), KernelError> {
        super::alloc::write_block(self.device_idx, &self.super_block, block_num, data)
    }

    /// 同步超级块与块组描述符中的空闲计数到磁盘.
    fn persist_group_usage(&self, group_idx: u32) -> Result<(), KernelError> {
        let block_size = self.super_block.block_size() as usize;

        // 超级块位于扇区 2..4 (1024 字节): free_blocks=12, free_inodes=16, wtime=48.
        let mut sb_buf = [0u8; 1024];
        egdf_blk_read_sectors(self.device_idx, 2, 2, &mut sb_buf)?;
        sb_buf[12..16].copy_from_slice(&self.super_block.s_free_blocks_count.to_le_bytes());
        sb_buf[16..20].copy_from_slice(&self.super_block.s_free_inodes_count.to_le_bytes());
        sb_buf[48..52].copy_from_slice(&now_secs_u32().to_le_bytes());
        egdf_blk_write_sectors(self.device_idx, 2, 2, &sb_buf)?;

        // 描述符 32 字节且按 4 字节对齐, 不会跨 512 字节扇区.
        let desc_offset = group_idx as usize * 32;
        let bgd_block = u64::from(self.super_block.bgd_block());
        let absolute = bgd_block * block_size as u64 + desc_offset as u64;
        let sector = absolute / SECTOR_SIZE as u64;
        let in_sector = crate::functions::intcast::usize_from_u64(absolute % SECTOR_SIZE as u64);
        let mut sector_buf = [0u8; SECTOR_SIZE];
        egdf_blk_read_sectors(self.device_idx, sector, 1, &mut sector_buf)?;
        let bgd = &self.block_groups[group_idx as usize];
        sector_buf[in_sector + 12..in_sector + 14]
            .copy_from_slice(&bgd.free_blocks_count.to_le_bytes());
        sector_buf[in_sector + 14..in_sector + 16]
            .copy_from_slice(&bgd.free_inodes_count.to_le_bytes());
        sector_buf[in_sector + 16..in_sector + 18]
            .copy_from_slice(&bgd.used_dirs_count.to_le_bytes());
        egdf_blk_write_sectors(self.device_idx, sector, 1, &sector_buf)?;

        Ok(())
    }

    fn adjust_group_usage(
        &mut self,
        group_idx: u32,
        block_delta: i32,
        inode_delta: i32,
        dir_delta: i32,
    ) -> Result<(), KernelError> {
        if group_idx as usize >= self.block_groups.len() {
            return Err(KernelError::InvalidArgument);
        }
        if block_delta < 0 {
            let n = block_delta.unsigned_abs();
            self.super_block.s_free_blocks_count =
                self.super_block.s_free_blocks_count.saturating_sub(n);
            self.block_groups[group_idx as usize].free_blocks_count = self.block_groups
                [group_idx as usize]
                .free_blocks_count
                .saturating_sub(u16::try_from(n).unwrap_or(u16::MAX));
        } else if block_delta > 0 {
            let n = block_delta.unsigned_abs();
            self.super_block.s_free_blocks_count =
                self.super_block.s_free_blocks_count.saturating_add(n);
            self.block_groups[group_idx as usize].free_blocks_count = self.block_groups
                [group_idx as usize]
                .free_blocks_count
                .saturating_add(u16::try_from(n).unwrap_or(u16::MAX));
        }
        if inode_delta < 0 {
            let n = inode_delta.unsigned_abs();
            self.super_block.s_free_inodes_count =
                self.super_block.s_free_inodes_count.saturating_sub(n);
            self.block_groups[group_idx as usize].free_inodes_count = self.block_groups
                [group_idx as usize]
                .free_inodes_count
                .saturating_sub(u16::try_from(n).unwrap_or(u16::MAX));
        } else if inode_delta > 0 {
            let n = inode_delta.unsigned_abs();
            self.super_block.s_free_inodes_count =
                self.super_block.s_free_inodes_count.saturating_add(n);
            self.block_groups[group_idx as usize].free_inodes_count = self.block_groups
                [group_idx as usize]
                .free_inodes_count
                .saturating_add(u16::try_from(n).unwrap_or(u16::MAX));
        }
        if dir_delta < 0 {
            let n = dir_delta.unsigned_abs();
            self.block_groups[group_idx as usize].used_dirs_count = self.block_groups
                [group_idx as usize]
                .used_dirs_count
                .saturating_sub(u16::try_from(n).unwrap_or(u16::MAX));
        } else if dir_delta > 0 {
            let n = dir_delta.unsigned_abs();
            self.block_groups[group_idx as usize].used_dirs_count = self.block_groups
                [group_idx as usize]
                .used_dirs_count
                .saturating_add(u16::try_from(n).unwrap_or(u16::MAX));
        }
        self.persist_group_usage(group_idx)
    }

    /// 分配一个新 inode
    ///
    /// # Errors
    /// 当所有块组都没有空闲 inode 时返回 `NoSpace`;
    /// 当底层位图操作失败时返回 `Io`.
    pub fn allocate_inode(&mut self) -> Result<u32, KernelError> {
        for i in 0..self.block_groups.len() {
            if self.block_groups[i].free_inodes_count == 0 {
                continue;
            }
            let bgd = self.block_groups[i];
            let inode_num = super::alloc::alloc_inode_in_group(
                self.device_idx,
                &self.super_block,
                &bgd,
                crate::functions::intcast::low_u32_from_usize(i),
            )?;
            self.adjust_group_usage(crate::functions::intcast::low_u32_from_usize(i), 0, -1, 0)?;
            return Ok(inode_num);
        }
        Err(KernelError::NoSpace)
    }

    /// 释放 inode
    ///
    /// # Errors
    /// 当 inode 编号/块组越界或位图操作失败时返回对应错误.
    pub fn free_inode_number(&mut self, inode_num: u32, is_dir: bool) -> Result<(), KernelError> {
        if inode_num == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let group_idx = (inode_num - 1) / self.super_block.s_inodes_per_group;
        if group_idx as usize >= self.block_groups.len() {
            return Err(KernelError::InvalidArgument);
        }
        let bgd = self.block_groups[group_idx as usize];
        super::alloc::free_inode(self.device_idx, &self.super_block, &bgd, inode_num)?;
        self.adjust_group_usage(group_idx, 0, 1, if is_dir { -1 } else { 0 })
    }

    /// 分配一个新块
    ///
    /// # Errors
    /// 当所有块组都没有空闲块时返回 `NoSpace`;
    /// 当底层位图操作失败时返回 `Io`.
    pub fn allocate_block(&mut self) -> Result<u32, KernelError> {
        for i in 0..self.block_groups.len() {
            if self.block_groups[i].free_blocks_count == 0 {
                continue;
            }
            let bgd = self.block_groups[i];
            let group_idx = crate::functions::intcast::low_u32_from_usize(i);
            let block_num = super::alloc::alloc_block_in_group(
                self.device_idx,
                &self.super_block,
                &bgd,
                group_idx,
            )?;
            self.adjust_group_usage(group_idx, -1, 0, 0)?;
            return Ok(block_num);
        }
        Err(KernelError::NoSpace)
    }

    /// 释放一个块
    ///
    /// # Errors
    /// 当 `block_num` 所属块组越界时返回 `InvalidArgument`;
    /// 当底层位图操作失败时返回 `Io`.
    pub fn deallocate_block(&mut self, block_num: u32) -> Result<(), KernelError> {
        if block_num == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let group_idx = block_num / self.super_block.s_blocks_per_group;
        if group_idx as usize >= self.block_groups.len() {
            return Err(KernelError::InvalidArgument);
        }
        let bgd = self.block_groups[group_idx as usize];
        super::alloc::free_block(self.device_idx, &self.super_block, &bgd, block_num)?;
        self.adjust_group_usage(group_idx, 1, 0, 0)
    }

    /// 读取目录内容
    ///
    /// # Errors
    /// 当 inode 不是目录时返回 `NotADirectory`;
    /// 当 inode 或底层数据块读取失败时返回对应的 `KernelError`.
    pub fn read_dir(&mut self, inode_num: u32) -> Result<Vec<Ext2DirEntry>, KernelError> {
        let inode = self.read_inode(inode_num)?;
        if inode.file_type() != 1 {
            return Err(KernelError::NotADirectory);
        }
        let mut entries = Vec::new();
        let block_size = self.super_block.block_size();
        let num_blocks = u64::from(inode.size).div_ceil(u64::from(block_size));

        for block_idx in 0..num_blocks {
            let block_num = self.get_physical_block(
                &inode,
                crate::functions::intcast::low_u32_from_u64(block_idx),
            )?;
            if block_num == 0 {
                continue;
            }
            let block_data = self.read_block(block_num)?;
            let mut offset = 0usize;
            while offset + 8 <= block_data.len() {
                let Some(entry) = Ext2DirEntry::from_bytes(&block_data[offset..]) else {
                    break;
                };
                if entry.rec_len == 0 {
                    break;
                }
                if entry.inode != 0 {
                    entries.push(entry.clone());
                }
                offset += entry.rec_len as usize;
            }
        }
        Ok(entries)
    }

    /// 查找路径
    ///
    /// # Errors
    /// 当中间目录读取失败时返回底层 `KernelError`;
    /// 当路径中某组件不存在时返回 `FileNotFound`.
    pub fn lookup_path(&mut self, path: &str) -> Result<u32, KernelError> {
        let mut current_inode = 2;
        if path == "/" || path.is_empty() {
            return Ok(current_inode);
        }
        for component in path.trim_start_matches('/').split('/') {
            if component.is_empty() {
                continue;
            }
            let entries = self.read_dir(current_inode)?;
            let mut found = None;
            for entry in &entries {
                if entry.get_name() == component {
                    found = Some(entry.inode);
                    break;
                }
            }
            current_inode = found.ok_or(KernelError::FileNotFound)?;
        }
        Ok(current_inode)
    }

    /// 读取文件内容 (支持稀疏空洞按零填充)
    ///
    /// # Errors
    /// 当 inode 不是普通文件时返回 `InvalidArgument`;
    /// 当 inode 或底层数据块读取失败时返回对应的 `KernelError`.
    pub fn read_file(
        &mut self,
        inode_num: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, KernelError> {
        let inode = self.read_inode(inode_num)?;
        if inode.file_type() != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let file_size = u64::from(inode.size);
        if offset >= file_size || buf.is_empty() {
            return Ok(0);
        }
        let block_size = u64::from(self.super_block.block_size());
        let mut bytes_read = 0usize;
        let mut pos = offset;
        while bytes_read < buf.len() && pos < file_size {
            let block_idx = crate::functions::intcast::low_u32_from_u64(pos / block_size);
            let block_offset = crate::functions::intcast::usize_from_u64(pos % block_size);
            let available = crate::functions::intcast::usize_from_u64(block_size) - block_offset;
            let to_read = (buf.len() - bytes_read)
                .min(available)
                .min(crate::functions::intcast::usize_from_u64(file_size - pos));
            let block_num = self.get_physical_block(&inode, block_idx)?;
            if block_num == 0 {
                buf[bytes_read..bytes_read + to_read].fill(0);
            } else {
                let block_data = self.read_block(block_num)?;
                buf[bytes_read..bytes_read + to_read]
                    .copy_from_slice(&block_data[block_offset..block_offset + to_read]);
            }
            bytes_read += to_read;
            pos += to_read as u64;
        }
        Ok(bytes_read)
    }

    /// 获取物理块号 (处理直接/一次/二次/三次间接寻址)
    fn get_physical_block(&self, inode: &Ext2Inode, logical: u32) -> Result<u32, KernelError> {
        let blocks_per_indirect = self.super_block.block_size() / 4;
        if logical < crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS) {
            return Ok(inode.block[logical as usize]);
        }
        let idx = logical - crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS);
        if idx < blocks_per_indirect {
            return self.read_indirect_slot(inode.block[12], idx);
        }
        let double_idx = idx - blocks_per_indirect;
        if double_idx < blocks_per_indirect * blocks_per_indirect {
            return self.read_double_indirect(inode.block[13], double_idx, blocks_per_indirect);
        }
        self.read_triple_indirect(
            inode.block[14],
            double_idx - blocks_per_indirect * blocks_per_indirect,
            blocks_per_indirect,
        )
    }

    fn read_indirect_slot(&self, block: u32, idx: u32) -> Result<u32, KernelError> {
        if block == 0 {
            return Ok(0);
        }
        let block_data = self.read_block(block)?;
        Ok(read_u32_le(&block_data, idx as usize * 4).unwrap_or(0))
    }

    fn read_double_indirect(
        &self,
        block: u32,
        idx: u32,
        blocks_per_indirect: u32,
    ) -> Result<u32, KernelError> {
        let indirect_block = self.read_indirect_slot(block, idx / blocks_per_indirect)?;
        self.read_indirect_slot(indirect_block, idx % blocks_per_indirect)
    }

    fn read_triple_indirect(
        &self,
        block: u32,
        idx: u32,
        blocks_per_indirect: u32,
    ) -> Result<u32, KernelError> {
        let per_level2 = blocks_per_indirect * blocks_per_indirect;
        let l2_block = self.read_indirect_slot(block, idx / per_level2)?;
        let l3_block =
            self.read_indirect_slot(l2_block, (idx / blocks_per_indirect) % blocks_per_indirect)?;
        self.read_indirect_slot(l3_block, idx % blocks_per_indirect)
    }

    /// 统计 inode 当前占用的全部块数 (含间接块), 换算为 512B 块数.
    fn recompute_inode_blocks(&self, inode: &Ext2Inode) -> Result<u32, KernelError> {
        let bpi = self.super_block.block_size() / 4;
        let mut blocks = 0u32;
        for &blk in &inode.block[..DIRECT_BLOCKS] {
            if blk != 0 {
                blocks += 1;
            }
        }
        blocks += self.count_indirect_tree(inode.block[12], 1, bpi)?;
        blocks += self.count_indirect_tree(inode.block[13], 2, bpi)?;
        blocks += self.count_indirect_tree(inode.block[14], 3, bpi)?;
        let sectors_per_block = self.super_block.block_size()
            / crate::functions::intcast::low_u32_from_usize(SECTOR_SIZE);
        blocks
            .checked_mul(sectors_per_block)
            .ok_or(KernelError::Overflow)
    }

    fn count_indirect_tree(
        &self,
        block: u32,
        level: u8,
        blocks_per_indirect: u32,
    ) -> Result<u32, KernelError> {
        if block == 0 {
            return Ok(0);
        }
        let data = self.read_block(block)?;
        let mut count = 1u32;
        for i in 0..blocks_per_indirect as usize {
            let Some(ptr) = read_u32_le(&data, i * 4) else {
                break;
            };
            if ptr == 0 {
                continue;
            }
            if level == 1 {
                count += 1;
            } else {
                count += self.count_indirect_tree(ptr, level - 1, blocks_per_indirect)?;
            }
        }
        Ok(count)
    }

    /// 写入文件内容
    ///
    /// # Errors
    /// 当 inode 不是普通文件时返回 `InvalidArgument`;
    /// 当 inode 读取、块分配或底层 I/O 失败时返回对应的 `KernelError`.
    pub fn write_file(
        &mut self,
        inode_num: u32,
        offset: u64,
        buf: &[u8],
    ) -> Result<usize, KernelError> {
        let mut inode = self.read_inode(inode_num)?;
        if inode.file_type() != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let block_size = u64::from(self.super_block.block_size());
        let mut bytes_written = 0usize;
        let mut pos = offset;

        while bytes_written < buf.len() {
            let block_idx = crate::functions::intcast::low_u32_from_u64(pos / block_size);
            let block_offset = crate::functions::intcast::usize_from_u64(pos % block_size);
            let block_num =
                if block_idx < crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS) {
                    if inode.block[block_idx as usize] == 0 {
                        let new_block = self.allocate_block()?;
                        inode.block[block_idx as usize] = new_block;
                        new_block
                    } else {
                        inode.block[block_idx as usize]
                    }
                } else {
                    self.get_or_alloc_indirect_block(&mut inode, block_idx)?
                };

            let block_size_usize = crate::functions::intcast::usize_from_u64(block_size);
            let mut block_data = if block_offset > 0 || buf.len() - bytes_written < block_size_usize
            {
                self.read_block(block_num)?
            } else {
                alloc::vec![0u8; block_size_usize]
            };
            let available = block_size_usize - block_offset;
            let to_write = (buf.len() - bytes_written).min(available);
            block_data[block_offset..block_offset + to_write]
                .copy_from_slice(&buf[bytes_written..bytes_written + to_write]);
            self.save_block(block_num, &block_data)?;
            bytes_written += to_write;
            pos += to_write as u64;
        }

        let new_size = (offset + bytes_written as u64).max(u64::from(inode.size));
        inode.size = crate::functions::intcast::low_u32_from_u64(new_size);
        let now = now_secs_u32();
        inode.mtime = now;
        inode.ctime = now;
        inode.blocks = self.recompute_inode_blocks(&inode)?;
        self.save_inode(inode_num, &inode)?;

        Ok(bytes_written)
    }

    /// 获取或分配间接块 (支持一次/二次间接; 三次间接写到该范围返回 `NotSupported`)
    fn get_or_alloc_indirect_block(
        &mut self,
        inode: &mut Ext2Inode,
        logical: u32,
    ) -> Result<u32, KernelError> {
        let bpi = self.super_block.block_size() / 4;
        let block_size = self.super_block.block_size() as usize;

        if logical < crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS) + bpi {
            if inode.block[12] == 0 {
                let new_block = self.allocate_block()?;
                inode.block[12] = new_block;
                self.save_block(new_block, &alloc::vec![0u8; block_size])?;
            }
            let idx = logical - crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS);
            let block_data = self.read_block(inode.block[12])?;
            let offset = idx as usize * 4;
            let existing = read_u32_le(&block_data, offset).ok_or(KernelError::InvalidArgument)?;
            if existing != 0 {
                return Ok(existing);
            }
            let new_block = self.allocate_block()?;
            let mut new_block_data = block_data;
            new_block_data[offset..offset + 4].copy_from_slice(&new_block.to_le_bytes());
            self.save_block(inode.block[12], &new_block_data)?;
            Ok(new_block)
        } else if logical
            < crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS) + bpi + bpi * bpi
        {
            if inode.block[13] == 0 {
                let new_block = self.allocate_block()?;
                inode.block[13] = new_block;
                self.save_block(new_block, &alloc::vec![0u8; block_size])?;
            }
            let idx = logical - crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS) - bpi;
            let l1_idx = idx / bpi;
            let l2_idx = idx % bpi;
            let l1_data = self.read_block(inode.block[13])?;
            let l1_offset = l1_idx as usize * 4;
            let l2_block = read_u32_le(&l1_data, l1_offset).ok_or(KernelError::InvalidArgument)?;
            let l2_block = if l2_block == 0 {
                let new_block = self.allocate_block()?;
                self.save_block(new_block, &alloc::vec![0u8; block_size])?;
                let mut new_l1 = l1_data;
                new_l1[l1_offset..l1_offset + 4].copy_from_slice(&new_block.to_le_bytes());
                self.save_block(inode.block[13], &new_l1)?;
                new_block
            } else {
                l2_block
            };
            let l2_data = self.read_block(l2_block)?;
            let l2_offset = l2_idx as usize * 4;
            let existing = read_u32_le(&l2_data, l2_offset).ok_or(KernelError::InvalidArgument)?;
            if existing != 0 {
                return Ok(existing);
            }
            let new_block = self.allocate_block()?;
            let mut new_l2 = l2_data;
            new_l2[l2_offset..l2_offset + 4].copy_from_slice(&new_block.to_le_bytes());
            self.save_block(l2_block, &new_l2)?;
            Ok(new_block)
        } else {
            Err(KernelError::NotSupported)
        }
    }

    /// 构造一个 ext2 目录项字节序列.
    fn encode_dir_entry(
        child_inode_num: u32,
        name: &str,
        file_type: u8,
        rec_len: u16,
    ) -> Result<Vec<u8>, KernelError> {
        validate_name(name)?;
        let name_bytes = name.as_bytes();
        let actual = (8 + name_bytes.len() + 3) & !3;
        if usize::from(rec_len) < actual {
            return Err(KernelError::InvalidArgument);
        }
        let mut entry = alloc::vec![0u8; usize::from(rec_len)];
        entry[0..4].copy_from_slice(&child_inode_num.to_le_bytes());
        entry[4..6].copy_from_slice(&rec_len.to_le_bytes());
        entry[6] = crate::functions::intcast::low_u8_from_usize(name_bytes.len());
        entry[7] = file_type;
        entry[8..8 + name_bytes.len()].copy_from_slice(name_bytes);
        Ok(entry)
    }

    /// 创建目录项 (优先复用空闲槽/拆分尾部 slack, 用尽后在目录尾追加新块)
    ///
    /// # Errors
    /// 当父 inode 不是目录、名字非法、块分配或底层 I/O 失败时返回对应错误.
    pub fn create_dir_entry(
        &mut self,
        parent_inode_num: u32,
        name: &str,
        child_inode_num: u32,
        file_type: u8,
    ) -> Result<(), KernelError> {
        validate_name(name)?;
        let mut parent_inode = self.read_inode(parent_inode_num)?;
        if parent_inode.file_type() != 1 {
            return Err(KernelError::NotADirectory);
        }
        let block_size = self.super_block.block_size() as usize;
        let needed = (8 + name.len() + 3) & !3;
        let num_blocks = (parent_inode.size as usize).div_ceil(block_size);

        for block_idx in 0..num_blocks {
            let block_num = self.get_physical_block(
                &parent_inode,
                crate::functions::intcast::low_u32_from_usize(block_idx),
            )?;
            if block_num == 0 {
                continue;
            }
            let mut block_data = self.read_block(block_num)?;
            let mut offset = 0usize;
            while offset + 8 <= block_data.len() {
                let entry_inode = read_u32_le(&block_data, offset).unwrap_or(0);
                let rec_len =
                    u16::from_le_bytes([block_data[offset + 4], block_data[offset + 5]]) as usize;
                let name_len = block_data[offset + 6] as usize;
                if rec_len < 8 || offset + rec_len > block_data.len() {
                    break;
                }
                if entry_inode == 0 {
                    if rec_len >= needed {
                        let entry = Self::encode_dir_entry(
                            child_inode_num,
                            name,
                            file_type,
                            u16::try_from(rec_len).unwrap_or(u16::MAX),
                        )?;
                        block_data[offset..offset + rec_len].copy_from_slice(&entry);
                        self.save_block(block_num, &block_data)?;
                        parent_inode.mtime = now_secs_u32();
                        self.save_inode(parent_inode_num, &parent_inode)?;
                        return Ok(());
                    }
                } else {
                    let actual = (8 + name_len + 3) & !3;
                    if actual <= rec_len && rec_len - actual >= needed {
                        block_data[offset + 4..offset + 6].copy_from_slice(
                            &crate::functions::intcast::low_u16_from_usize(actual).to_le_bytes(),
                        );
                        let entry = Self::encode_dir_entry(
                            child_inode_num,
                            name,
                            file_type,
                            u16::try_from(rec_len - actual).unwrap_or(u16::MAX),
                        )?;
                        block_data[offset + actual..offset + rec_len].copy_from_slice(&entry);
                        self.save_block(block_num, &block_data)?;
                        parent_inode.mtime = now_secs_u32();
                        self.save_inode(parent_inode_num, &parent_inode)?;
                        return Ok(());
                    }
                }
                offset += rec_len;
            }
        }

        // 目录尾追加逻辑块.
        let new_block_idx = crate::functions::intcast::low_u32_from_usize(num_blocks);
        let new_block_num =
            if new_block_idx < crate::functions::intcast::low_u32_from_usize(DIRECT_BLOCKS) {
                let blk = self.allocate_block()?;
                parent_inode.block[new_block_idx as usize] = blk;
                blk
            } else {
                self.get_or_alloc_indirect_block(&mut parent_inode, new_block_idx)?
            };
        let mut data = alloc::vec![0u8; block_size];
        let entry = Self::encode_dir_entry(
            child_inode_num,
            name,
            file_type,
            u16::try_from(block_size).unwrap_or(u16::MAX),
        )?;
        data[..entry.len()].copy_from_slice(&entry);
        self.save_block(new_block_num, &data)?;
        parent_inode.size =
            crate::functions::intcast::low_u32_from_usize((num_blocks + 1) * block_size);
        parent_inode.mtime = now_secs_u32();
        parent_inode.blocks = self.recompute_inode_blocks(&parent_inode)?;
        self.save_inode(parent_inode_num, &parent_inode)?;
        Ok(())
    }

    /// 删除目录项
    ///
    /// # Errors
    /// 当父 inode 不是目录、目录项不存在或底层 I/O 失败时返回对应错误.
    pub fn remove_dir_entry(
        &mut self,
        parent_inode_num: u32,
        name: &str,
    ) -> Result<u32, KernelError> {
        let mut parent_inode = self.read_inode(parent_inode_num)?;
        if parent_inode.file_type() != 1 {
            return Err(KernelError::NotADirectory);
        }
        let block_size = self.super_block.block_size() as usize;
        let num_blocks = (parent_inode.size as usize).div_ceil(block_size);

        for block_idx in 0..num_blocks {
            let block_num = self.get_physical_block(
                &parent_inode,
                crate::functions::intcast::low_u32_from_usize(block_idx),
            )?;
            if block_num == 0 {
                continue;
            }
            let mut block_data = self.read_block(block_num)?;
            let mut offset = 0usize;
            while offset + 8 <= block_data.len() {
                let entry_inode = read_u32_le(&block_data, offset).unwrap_or(0);
                let rec_len =
                    u16::from_le_bytes([block_data[offset + 4], block_data[offset + 5]]) as usize;
                let name_len = block_data[offset + 6] as usize;
                if rec_len < 8 || offset + rec_len > block_data.len() {
                    break;
                }
                if entry_inode != 0
                    && name_len == name.len()
                    && offset + 8 + name_len <= block_data.len()
                {
                    let entry_name =
                        core::str::from_utf8(&block_data[offset + 8..offset + 8 + name_len])
                            .unwrap_or("");
                    if entry_name == name {
                        block_data[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
                        self.save_block(block_num, &block_data)?;
                        parent_inode.mtime = now_secs_u32();
                        self.save_inode(parent_inode_num, &parent_inode)?;
                        return Ok(entry_inode);
                    }
                }
                offset += rec_len;
            }
        }
        Err(KernelError::FileNotFound)
    }

    /// 创建普通文件 (分配 inode + 目录项)
    ///
    /// # Errors
    /// 当父目录无效、同名项已存在或底层 I/O 失败时返回对应错误.
    pub fn create_file(&mut self, parent_path: &str, name: &str) -> Result<u32, KernelError> {
        validate_name(name)?;
        let parent_inode_num = self.lookup_path(parent_path)?;
        if self.read_inode(parent_inode_num)?.file_type() != 1 {
            return Err(KernelError::NotADirectory);
        }
        if self
            .read_dir(parent_inode_num)?
            .iter()
            .any(|e| e.get_name() == name)
        {
            return Err(KernelError::AlreadyExists);
        }
        let inode_num = self.allocate_inode()?;
        let now = now_secs_u32();
        let inode = Ext2Inode {
            mode: 0x8000 | 0o644,
            links_count: 1,
            atime: now,
            mtime: now,
            ctime: now,
            ..Ext2Inode::default()
        };
        if let Err(err) = self.save_inode(inode_num, &inode) {
            let _ = self.free_inode_number(inode_num, false);
            return Err(err);
        }
        if let Err(err) = self.create_dir_entry(parent_inode_num, name, inode_num, 1) {
            let _ = self.free_inode_number(inode_num, false);
            return Err(err);
        }
        Ok(inode_num)
    }

    /// 释放 inode 的整棵数据/间接块树并清零指针.
    fn free_block_tree(&mut self, inode: &mut Ext2Inode) -> Result<(), KernelError> {
        for slot in inode.block.iter_mut().take(DIRECT_BLOCKS) {
            let blk = *slot;
            if blk != 0 {
                *slot = 0;
                self.deallocate_block(blk)?;
            }
        }
        for (slot, level) in [(12usize, 1u8), (13usize, 2u8), (14usize, 3u8)] {
            let blk = inode.block[slot];
            if blk != 0 {
                self.free_indirect_tree(blk, level)?;
                inode.block[slot] = 0;
            }
        }
        inode.blocks = 0;
        Ok(())
    }

    fn free_indirect_tree(&mut self, block: u32, level: u8) -> Result<(), KernelError> {
        if block == 0 {
            return Ok(());
        }
        let data = self.read_block(block)?;
        let bpi = self.super_block.block_size() / 4;
        for i in 0..crate::functions::intcast::usize_from_u64(u64::from(bpi)) {
            let Some(ptr) = read_u32_le(&data, i * 4) else {
                break;
            };
            if ptr == 0 {
                continue;
            }
            if level == 1 {
                self.deallocate_block(ptr)?;
            } else {
                self.free_indirect_tree(ptr, level - 1)?;
            }
        }
        self.deallocate_block(block)
    }

    /// 释放一个未被硬链接引用的普通文件 inode.
    fn release_inode(&mut self, inode_num: u32) -> Result<(), KernelError> {
        let mut inode = self.read_inode(inode_num)?;
        if inode.file_type() == 1 {
            return Err(KernelError::IsDirectory);
        }
        if inode.links_count > 1 {
            inode.links_count -= 1;
            inode.ctime = now_secs_u32();
            return self.save_inode(inode_num, &inode);
        }
        self.free_block_tree(&mut inode)?;
        inode.links_count = 0;
        inode.dtime = now_secs_u32();
        inode.ctime = inode.dtime;
        inode.size = 0;
        self.save_inode(inode_num, &inode)?;
        self.free_inode_number(inode_num, false)
    }

    /// 删除文件
    ///
    /// # Errors
    /// 当路径不存在、是目录或底层 I/O 失败时返回对应错误.
    pub fn unlink(&mut self, path: &str) -> Result<(), KernelError> {
        let (parent_path, name) = split_parent_name(path);
        let parent_inode_num = self.lookup_path(parent_path)?;
        let inode_num = self.remove_dir_entry(parent_inode_num, name)?;
        self.release_inode(inode_num)
    }

    /// 删除目录的 `..` 指向新父目录.
    fn update_dotdot(&mut self, dir_inode_num: u32, new_parent: u32) -> Result<(), KernelError> {
        let dir_inode = self.read_inode(dir_inode_num)?;
        let block_size = self.super_block.block_size() as usize;
        let num_blocks = (dir_inode.size as usize).div_ceil(block_size);
        for block_idx in 0..num_blocks {
            let block_num = self.get_physical_block(
                &dir_inode,
                crate::functions::intcast::low_u32_from_usize(block_idx),
            )?;
            if block_num == 0 {
                continue;
            }
            let mut block_data = self.read_block(block_num)?;
            let mut offset = 0usize;
            while offset + 8 <= block_data.len() {
                let rec_len =
                    u16::from_le_bytes([block_data[offset + 4], block_data[offset + 5]]) as usize;
                let name_len = block_data[offset + 6] as usize;
                if rec_len < 8 || offset + rec_len > block_data.len() {
                    break;
                }
                if name_len == 2
                    && offset + 10 <= block_data.len()
                    && &block_data[offset + 8..offset + 10] == b".."
                {
                    block_data[offset..offset + 4].copy_from_slice(&new_parent.to_le_bytes());
                    return self.save_block(block_num, &block_data);
                }
                offset += rec_len;
            }
        }
        Err(KernelError::FileNotFound)
    }

    /// 重命名文件或目录 (支持同/跨父目录与目标文件覆盖；目录覆盖仅支持空目标目录以外的安全拒绝)
    ///
    /// # Errors
    /// 路径不存在、跨类型覆盖、目录非空或底层 I/O 失败时返回对应错误.
    pub fn rename(&mut self, old_path: &str, new_path: &str) -> Result<(), KernelError> {
        if old_path == new_path {
            return Ok(());
        }
        let (old_parent_path, old_name) = split_parent_name(old_path);
        let (new_parent_path, new_name) = split_parent_name(new_path);
        validate_name(old_name)?;
        validate_name(new_name)?;
        let old_parent = self.lookup_path(old_parent_path)?;
        let new_parent = self.lookup_path(new_parent_path)?;
        let src_inode_num = self.lookup_path(old_path)?;
        let src_inode = self.read_inode(src_inode_num)?;
        if src_inode.file_type() == 1
            && !old_parent_path.is_empty()
            && new_path.starts_with(old_path)
        {
            return Err(KernelError::InvalidArgument);
        }

        if let Ok(dst_inode_num) = self.lookup_path(new_path) {
            if dst_inode_num == src_inode_num {
                return Ok(());
            }
            let dst = self.read_inode(dst_inode_num)?;
            if src_inode.file_type() == 1 || dst.file_type() == 1 {
                return Err(KernelError::AlreadyExists);
            }
            self.remove_dir_entry(new_parent, new_name)?;
            self.release_inode(dst_inode_num)?;
        }

        let removed = self.remove_dir_entry(old_parent, old_name)?;
        if removed != src_inode_num {
            return Err(KernelError::Io);
        }
        self.create_dir_entry(
            new_parent,
            new_name,
            src_inode_num,
            src_inode.dir_entry_type(),
        )?;
        if src_inode.file_type() == 1 && old_parent != new_parent {
            self.update_dotdot(src_inode_num, new_parent)?;
            let mut old_p = self.read_inode(old_parent)?;
            old_p.links_count = old_p.links_count.saturating_sub(1);
            old_p.mtime = now_secs_u32();
            self.save_inode(old_parent, &old_p)?;
            let mut new_p = self.read_inode(new_parent)?;
            new_p.links_count = new_p.links_count.saturating_add(1);
            new_p.mtime = now_secs_u32();
            self.save_inode(new_parent, &new_p)?;
        }
        let mut inode = self.read_inode(src_inode_num)?;
        inode.ctime = now_secs_u32();
        self.save_inode(src_inode_num, &inode)
    }

    /// 创建目录
    ///
    /// # Errors
    /// 当父路径无效、名称已存在或底层 I/O 失败时返回对应错误.
    pub fn mkdir(&mut self, parent_path: &str, name: &str) -> Result<u32, KernelError> {
        validate_name(name)?;
        let parent_inode_num = self.lookup_path(parent_path)?;
        let mut parent_inode = self.read_inode(parent_inode_num)?;
        if parent_inode.file_type() != 1 {
            return Err(KernelError::NotADirectory);
        }
        if self
            .read_dir(parent_inode_num)?
            .iter()
            .any(|e| e.get_name() == name)
        {
            return Err(KernelError::AlreadyExists);
        }
        let new_inode_num = self.allocate_inode()?;
        let block_size = self.super_block.block_size() as usize;
        let new_block = match self.allocate_block() {
            Ok(b) => b,
            Err(err) => {
                let _ = self.free_inode_number(new_inode_num, false);
                return Err(err);
            }
        };
        let now = now_secs_u32();
        let mut block = [0u32; 15];
        block[0] = new_block;
        let new_inode = Ext2Inode {
            mode: 0x4000 | 0o755,
            size: crate::functions::intcast::low_u32_from_usize(block_size),
            links_count: 2,
            blocks: self.super_block.block_size()
                / crate::functions::intcast::low_u32_from_usize(SECTOR_SIZE),
            block,
            atime: now,
            mtime: now,
            ctime: now,
            ..Ext2Inode::default()
        };
        let mut dir_data = alloc::vec![0u8; block_size];
        let dot = Self::encode_dir_entry(new_inode_num, ".", 1, 12)?;
        dir_data[..dot.len()].copy_from_slice(&dot);
        let dotdot_len = block_size - 12;
        let dotdot = Self::encode_dir_entry(
            parent_inode_num,
            "..",
            1,
            u16::try_from(dotdot_len).unwrap_or(u16::MAX),
        )?;
        dir_data[12..12 + dotdot.len()].copy_from_slice(&dotdot);
        self.save_block(new_block, &dir_data)?;
        self.save_inode(new_inode_num, &new_inode)?;
        if let Err(err) = self.create_dir_entry(parent_inode_num, name, new_inode_num, 2) {
            let _ = self.deallocate_block(new_block);
            let _ = self.free_inode_number(new_inode_num, false);
            return Err(err);
        }
        parent_inode = self.read_inode(parent_inode_num)?;
        parent_inode.links_count = parent_inode.links_count.saturating_add(1);
        parent_inode.mtime = now;
        self.save_inode(parent_inode_num, &parent_inode)?;
        let group_idx = (new_inode_num - 1) / self.super_block.s_inodes_per_group;
        let _ = self.adjust_group_usage(group_idx, 0, 0, 1);
        Ok(new_inode_num)
    }

    /// 删除目录
    ///
    /// # Errors
    /// 当目录非空、不存在或底层 I/O 失败时返回对应错误.
    pub fn rmdir(&mut self, parent_path: &str, name: &str) -> Result<(), KernelError> {
        validate_name(name)?;
        let parent_inode_num = self.lookup_path(parent_path)?;
        let dir_path = if parent_path == "/" {
            alloc::format!("/{name}")
        } else {
            alloc::format!("{parent_path}/{name}")
        };
        let removed = self.lookup_path(&dir_path)?;
        let dir_inode = self.read_inode(removed)?;
        if dir_inode.file_type() != 1 {
            return Err(KernelError::NotADirectory);
        }
        if self
            .read_dir(removed)?
            .iter()
            .any(|e| e.get_name() != "." && e.get_name() != "..")
        {
            return Err(KernelError::NotEmpty);
        }
        let removed_entry = self.remove_dir_entry(parent_inode_num, name)?;
        if removed_entry != removed {
            return Err(KernelError::Io);
        }
        let mut dir_inode = dir_inode;
        self.free_block_tree(&mut dir_inode)?;
        dir_inode.links_count = 0;
        dir_inode.dtime = now_secs_u32();
        self.save_inode(removed, &dir_inode)?;
        self.free_inode_number(removed, true)?;
        let mut parent = self.read_inode(parent_inode_num)?;
        parent.links_count = parent.links_count.saturating_sub(1);
        parent.mtime = now_secs_u32();
        self.save_inode(parent_inode_num, &parent)
    }

    /// 截断/扩展文件到指定大小 (收缩时释放尾块并清零部分尾块)
    ///
    /// # Errors
    /// inode 不是普通文件、大小超出 u32 或底层 I/O 失败时返回对应错误.
    pub fn truncate_file(&mut self, inode_num: u32, new_size: u64) -> Result<(), KernelError> {
        let mut inode = self.read_inode(inode_num)?;
        if inode.file_type() != 0 {
            return Err(KernelError::InvalidArgument);
        }
        let new_size_u32 = u32::try_from(new_size).map_err(|_| KernelError::InvalidArgument)?;
        let old_size = u64::from(inode.size);
        let block_size = u64::from(self.super_block.block_size());
        if new_size < old_size {
            let keep_blocks = new_size.div_ceil(block_size);
            self.prune_inode_blocks(&mut inode, keep_blocks)?;
            if new_size > 0 && !new_size.is_multiple_of(block_size) {
                let last_idx = crate::functions::intcast::low_u32_from_u64(new_size / block_size);
                let block_num = self.get_physical_block(&inode, last_idx)?;
                if block_num != 0 {
                    let mut data = self.read_block(block_num)?;
                    let start = crate::functions::intcast::usize_from_u64(new_size % block_size);
                    data[start..].fill(0);
                    self.save_block(block_num, &data)?;
                }
            }
        }
        inode.size = new_size_u32;
        inode.blocks = self.recompute_inode_blocks(&inode)?;
        let now = now_secs_u32();
        inode.mtime = now;
        inode.ctime = now;
        self.save_inode(inode_num, &inode)
    }

    fn prune_inode_blocks(
        &mut self,
        inode: &mut Ext2Inode,
        keep_blocks: u64,
    ) -> Result<(), KernelError> {
        for (i, slot) in inode.block.iter_mut().take(DIRECT_BLOCKS).enumerate() {
            if crate::functions::intcast::u64_from_usize(i) >= keep_blocks && *slot != 0 {
                let blk = *slot;
                *slot = 0;
                self.deallocate_block(blk)?;
            }
        }
        let bpi = u64::from(self.super_block.block_size() / 4);
        let bases = [
            (
                12usize,
                1u8,
                crate::functions::intcast::u64_from_usize(DIRECT_BLOCKS),
            ),
            (
                13usize,
                2u8,
                crate::functions::intcast::u64_from_usize(DIRECT_BLOCKS) + bpi,
            ),
            (
                14usize,
                3u8,
                crate::functions::intcast::u64_from_usize(DIRECT_BLOCKS) + bpi + bpi * bpi,
            ),
        ];
        for (slot, level, base) in bases {
            let blk = inode.block[slot];
            if blk == 0 {
                continue;
            }
            if !self.prune_indirect(blk, level, base, keep_blocks, bpi)? {
                inode.block[slot] = 0;
            }
        }
        Ok(())
    }

    /// 返回 `true` 表示该间接块仍有保留的子树/项, `false` 表示已整块释放.
    fn prune_indirect(
        &mut self,
        block: u32,
        level: u8,
        base_index: u64,
        keep_blocks: u64,
        bpi: u64,
    ) -> Result<bool, KernelError> {
        let data = self.read_block(block)?;
        let mut data = data;
        let stride = match level {
            1 => 1,
            2 => bpi,
            _ => bpi * bpi,
        };
        let mut any = false;
        for i in 0..crate::functions::intcast::usize_from_u64(bpi) {
            let Some(ptr) = read_u32_le(&data, i * 4) else {
                break;
            };
            if ptr == 0 {
                continue;
            }
            let logical_base = base_index + crate::functions::intcast::u64_from_usize(i) * stride;
            if logical_base >= keep_blocks {
                if level == 1 {
                    self.deallocate_block(ptr)?;
                } else {
                    self.free_indirect_tree(ptr, level - 1)?;
                }
                data[i * 4..i * 4 + 4].fill(0);
            } else if level == 1
                || self.prune_indirect(ptr, level - 1, logical_base, keep_blocks, bpi)?
            {
                any = true;
            } else {
                data[i * 4..i * 4 + 4].fill(0);
            }
        }
        if any {
            self.save_block(block, &data)?;
            Ok(true)
        } else {
            self.deallocate_block(block)?;
            Ok(false)
        }
    }

    /// 修改 inode 权限位 (保留文件类型位)
    ///
    /// # Errors
    /// inode 不存在或底层写入失败时返回对应错误.
    pub fn set_mode(&mut self, inode_num: u32, mode: u16) -> Result<(), KernelError> {
        let mut inode = self.read_inode(inode_num)?;
        inode.mode = (inode.mode & 0xF000) | (mode & 0o7777);
        inode.ctime = now_secs_u32();
        self.save_inode(inode_num, &inode)
    }

    /// 修改 inode 属主/属组
    ///
    /// # Errors
    /// inode 不存在或底层写入失败时返回对应错误.
    pub fn set_owner(&mut self, inode_num: u32, uid: u16, gid: u16) -> Result<(), KernelError> {
        let mut inode = self.read_inode(inode_num)?;
        inode.uid = uid;
        inode.gid = gid;
        inode.ctime = now_secs_u32();
        self.save_inode(inode_num, &inode)
    }

    /// 创建符号链接
    ///
    /// # Errors
    /// 当父路径无效、名称已存在或底层 I/O 失败时返回对应错误.
    pub fn symlink(&mut self, target: &str, link_path: &str) -> Result<u32, KernelError> {
        let (parent_path, name) = split_parent_name(link_path);
        validate_name(name)?;
        let parent_inode_num = self.lookup_path(parent_path)?;
        if self
            .read_dir(parent_inode_num)?
            .iter()
            .any(|e| e.get_name() == name)
        {
            return Err(KernelError::AlreadyExists);
        }
        let new_inode_num = self.allocate_inode()?;
        let target_bytes = target.as_bytes();
        let now = now_secs_u32();
        let mut new_inode = Ext2Inode {
            mode: 0xA000 | 0o777,
            links_count: 1,
            mtime: now,
            ctime: now,
            atime: now,
            ..Ext2Inode::default()
        };
        if target_bytes.len() <= 60 {
            let mut block_data = [0u8; 60];
            block_data[..target_bytes.len()].copy_from_slice(target_bytes);
            for (i, slot) in new_inode.block.iter_mut().enumerate() {
                let offset = i * 4;
                *slot = u32::from_le_bytes([
                    block_data[offset],
                    block_data[offset + 1],
                    block_data[offset + 2],
                    block_data[offset + 3],
                ]);
            }
            new_inode.size = u32::try_from(target_bytes.len()).unwrap_or(u32::MAX);
        } else {
            let block = self.allocate_block()?;
            new_inode.block[0] = block;
            new_inode.size = u32::try_from(target_bytes.len()).unwrap_or(u32::MAX);
            new_inode.blocks = self.super_block.block_size()
                / crate::functions::intcast::low_u32_from_usize(SECTOR_SIZE);
            let mut block_data = alloc::vec![0u8; self.super_block.block_size() as usize];
            let copy_len = target_bytes.len().min(block_data.len());
            block_data[..copy_len].copy_from_slice(&target_bytes[..copy_len]);
            self.save_block(block, &block_data)?;
        }
        self.save_inode(new_inode_num, &new_inode)?;
        if let Err(err) = self.create_dir_entry(parent_inode_num, name, new_inode_num, 7) {
            let _ = self.free_inode_number(new_inode_num, false);
            return Err(err);
        }
        Ok(new_inode_num)
    }

    /// 读取符号链接目标
    ///
    /// # Errors
    /// 当 inode 不是符号链接或目标块无效时返回 `InvalidArgument`;
    /// 当底层数据块读取失败时返回 `Io`.
    pub fn readlink(&mut self, inode_num: u32) -> Result<Vec<u8>, KernelError> {
        let inode = self.read_inode(inode_num)?;
        if (inode.mode & 0xF000) != 0xA000 {
            return Err(KernelError::InvalidArgument);
        }
        let file_size = inode.size as usize;
        if file_size <= 60 {
            let mut data = alloc::vec![0u8; file_size];
            for (i, &blk) in inode.block.iter().enumerate() {
                let offset = i * 4;
                if offset >= file_size {
                    break;
                }
                let bytes = blk.to_le_bytes();
                let copy_len = (file_size - offset).min(4);
                data[offset..offset + copy_len].copy_from_slice(&bytes[..copy_len]);
            }
            Ok(data)
        } else {
            let block_num = inode.block[0];
            if block_num == 0 {
                return Err(KernelError::InvalidArgument);
            }
            let block_data = self.read_block(block_num)?;
            let copy_len = file_size.min(block_data.len());
            Ok(block_data[..copy_len].to_vec())
        }
    }

    /// 创建硬链接
    ///
    /// # Errors
    /// 当目标或父路径无效、同名链接已存在或底层 I/O 失败时返回对应错误.
    pub fn link(&mut self, target_path: &str, link_path: &str) -> Result<u32, KernelError> {
        let target_inode_num = self.lookup_path(target_path)?;
        let (parent_path, name) = split_parent_name(link_path);
        validate_name(name)?;
        let parent_inode_num = self.lookup_path(parent_path)?;
        if self
            .read_dir(parent_inode_num)?
            .iter()
            .any(|e| e.get_name() == name)
        {
            return Err(KernelError::AlreadyExists);
        }
        let mut target_inode = self.read_inode(target_inode_num)?;
        if target_inode.file_type() == 1 {
            return Err(KernelError::IsDirectory);
        }
        target_inode.links_count = target_inode.links_count.saturating_add(1);
        target_inode.ctime = now_secs_u32();
        self.save_inode(target_inode_num, &target_inode)?;
        self.create_dir_entry(
            parent_inode_num,
            name,
            target_inode_num,
            target_inode.dir_entry_type(),
        )?;
        Ok(target_inode_num)
    }
}
