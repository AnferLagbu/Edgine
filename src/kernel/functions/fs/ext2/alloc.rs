#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//! ext2 块分配器与 inode 扇区读写

use super::block_group::Ext2BlockGroupDescriptor;
use super::inode::Ext2Inode;
use super::super_block::Ext2SuperBlock;
use crate::functions::fs::KernelError;
use crate::privileged::egdf::{egdf_blk_read_sectors, egdf_blk_write_sectors};

const SECTOR_SIZE: usize = 512;

/// 定位 inode 所在扇区窗口。
///
/// ext2 inode 紧邻排列, 128/256 字节 inode 会多个共享同一个 512 字节扇区;
/// 读写必须按完整扇区做读-改-写, 不能只拿 `inode_size` 字节调用扇区接口
/// (后者要求缓冲区长度是 512 的整数倍, 否则直接 `InvalidArgument`)。
fn inode_location(
    super_block: &Ext2SuperBlock,
    bgd: &Ext2BlockGroupDescriptor,
    inode_num: u32,
) -> Result<(u64, usize, usize), KernelError> {
    if inode_num == 0 {
        return Err(KernelError::InvalidArgument);
    }
    let block_size = super_block.block_size() as usize;
    let inode_size = super_block.inode_size() as usize;
    let index = (inode_num - 1) % super_block.s_inodes_per_group;
    let inode_offset = bgd.inode_table as usize * block_size + index as usize * inode_size;
    Ok((
        (inode_offset / SECTOR_SIZE) as u64,
        inode_offset % SECTOR_SIZE,
        inode_size,
    ))
}

/// 读取 inode 所在扇区窗口并切出目标 inode 字节。
///
/// # Errors
/// inode 编号为 0、inode 大小非法或底层扇区读取失败时返回对应错误.
pub fn read_inode_bytes(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    bgd: &Ext2BlockGroupDescriptor,
    inode_num: u32,
) -> Result<alloc::vec::Vec<u8>, KernelError> {
    let (sector, offset_in_sector, inode_size) = inode_location(super_block, bgd, inode_num)?;
    if inode_size == 0 {
        return Err(KernelError::InvalidArgument);
    }
    let sectors = (offset_in_sector + inode_size).div_ceil(SECTOR_SIZE);
    let sector_count = crate::functions::intcast::low_u32_from_usize(sectors);
    let mut buf = alloc::vec![0u8; sectors * SECTOR_SIZE];
    egdf_blk_read_sectors(device_idx, sector, sector_count, &mut buf)?;
    Ok(buf[offset_in_sector..offset_in_sector + inode_size].to_vec())
}

/// 写入 inode 字节到磁盘 (读-改-写所在扇区窗口, 保留同扇区的其他 inode).
///
/// # Errors
/// inode 编号为 0、inode 大小非法或底层扇区读/写失败时返回对应错误.
pub fn write_inode(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    block_groups: &[Ext2BlockGroupDescriptor],
    inode_num: u32,
    inode: &Ext2Inode,
) -> Result<(), KernelError> {
    let block_group = (inode_num - 1) / super_block.s_inodes_per_group;
    if block_group as usize >= block_groups.len() {
        return Err(KernelError::InvalidArgument);
    }
    let bgd = &block_groups[block_group as usize];
    let (sector, offset_in_sector, inode_size) = inode_location(super_block, bgd, inode_num)?;
    if inode_size == 0 {
        return Err(KernelError::InvalidArgument);
    }

    // 序列化 inode
    let mut inode_data = alloc::vec![0u8; inode_size];
    inode_data[0..2].copy_from_slice(&inode.mode.to_le_bytes());
    inode_data[2..4].copy_from_slice(&inode.uid.to_le_bytes());
    inode_data[4..8].copy_from_slice(&inode.size.to_le_bytes());
    inode_data[8..12].copy_from_slice(&inode.atime.to_le_bytes());
    inode_data[12..16].copy_from_slice(&inode.ctime.to_le_bytes());
    inode_data[16..20].copy_from_slice(&inode.mtime.to_le_bytes());
    inode_data[20..24].copy_from_slice(&inode.dtime.to_le_bytes());
    inode_data[24..26].copy_from_slice(&inode.gid.to_le_bytes());
    inode_data[26..28].copy_from_slice(&inode.links_count.to_le_bytes());
    inode_data[28..32].copy_from_slice(&inode.blocks.to_le_bytes());
    inode_data[32..36].copy_from_slice(&inode.flags.to_le_bytes());
    inode_data[36..40].copy_from_slice(&inode.osd1.to_le_bytes());
    for (i, blk) in inode.block.iter().enumerate() {
        let offset = 40 + i * 4;
        inode_data[offset..offset + 4].copy_from_slice(&blk.to_le_bytes());
    }
    inode_data[100..104].copy_from_slice(&inode.generation.to_le_bytes());
    inode_data[104..108].copy_from_slice(&inode.file_acl.to_le_bytes());
    inode_data[108..112].copy_from_slice(&inode.dir_acl.to_le_bytes());
    inode_data[112..116].copy_from_slice(&inode.faddr.to_le_bytes());
    inode_data[116..128].copy_from_slice(&inode.osd2);

    let sectors = (offset_in_sector + inode_size).div_ceil(SECTOR_SIZE);
    let sector_count = crate::functions::intcast::low_u32_from_usize(sectors);
    let mut buf = alloc::vec![0u8; sectors * SECTOR_SIZE];
    egdf_blk_read_sectors(device_idx, sector, sector_count, &mut buf)?;
    buf[offset_in_sector..offset_in_sector + inode_size].copy_from_slice(&inode_data);
    egdf_blk_write_sectors(device_idx, sector, sector_count, &buf)?;

    Ok(())
}

/// 在指定块组中分配一个空闲块
///
/// # Errors
/// 当底层位图读取/写入失败时返回 `Io`;
/// 当块组内没有空闲块时返回 `NoSpace`.
pub fn alloc_block_in_group(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    bgd: &Ext2BlockGroupDescriptor,
    group_idx: u32,
) -> Result<u32, KernelError> {
    let block_size = super_block.block_size() as usize;
    let bitmap_sector = u64::from(bgd.block_bitmap) * block_size as u64 / SECTOR_SIZE as u64;
    let bitmap_sector_count =
        crate::functions::intcast::low_u32_from_usize((block_size / SECTOR_SIZE).max(1));
    let mut bitmap_data = alloc::vec![0u8; block_size];
    egdf_blk_read_sectors(
        device_idx,
        bitmap_sector,
        bitmap_sector_count,
        &mut bitmap_data,
    )?;

    let blocks_per_group = super_block.s_blocks_per_group;
    let group_start = group_idx * blocks_per_group;

    for byte_idx in 0..block_size {
        if bitmap_data[byte_idx] == 0xFF {
            continue;
        }
        for bit_idx in 0..8 {
            let block_offset =
                crate::functions::intcast::low_u32_from_usize(byte_idx * 8 + bit_idx);
            if block_offset >= blocks_per_group {
                break;
            }
            let block_num = group_start + block_offset;
            // 跳过引导块/超级块区间与卷尾越界块, 即使镜像位图未标 Used.
            if block_num < super_block.s_first_data_block || block_num >= super_block.s_blocks_count
            {
                continue;
            }
            if (bitmap_data[byte_idx] & (1 << bit_idx)) == 0 {
                bitmap_data[byte_idx] |= 1 << bit_idx;
                egdf_blk_write_sectors(
                    device_idx,
                    bitmap_sector,
                    bitmap_sector_count,
                    &bitmap_data,
                )?;
                return Ok(block_num);
            }
        }
    }

    Err(KernelError::NoSpace)
}

/// 释放一个块
///
/// # Errors
/// 当底层位图读取/写入失败时返回 `Io`.
pub fn free_block(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    bgd: &Ext2BlockGroupDescriptor,
    block_num: u32,
) -> Result<(), KernelError> {
    let block_size = super_block.block_size() as usize;
    let block_offset = block_num % super_block.s_blocks_per_group;
    let bitmap_sector = u64::from(bgd.block_bitmap) * block_size as u64 / SECTOR_SIZE as u64;
    let bitmap_sector_count =
        crate::functions::intcast::low_u32_from_usize((block_size / SECTOR_SIZE).max(1));
    let mut bitmap_data = alloc::vec![0u8; block_size];
    egdf_blk_read_sectors(
        device_idx,
        bitmap_sector,
        bitmap_sector_count,
        &mut bitmap_data,
    )?;

    let byte_idx = (block_offset / 8) as usize;
    let bit_idx = (block_offset % 8) as usize;
    if byte_idx >= bitmap_data.len() {
        return Err(KernelError::InvalidArgument);
    }
    bitmap_data[byte_idx] &= !(1 << bit_idx);
    egdf_blk_write_sectors(device_idx, bitmap_sector, bitmap_sector_count, &bitmap_data)?;

    Ok(())
}

/// 写入一个块
///
/// # Errors
/// 当 `data` 长度超过块大小时返回 `InvalidArgument`;
/// 当底层扇区写入失败时返回 `Io`.
pub fn write_block(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    block_num: u32,
    data: &[u8],
) -> Result<(), KernelError> {
    let block_size = super_block.block_size() as usize;
    if data.len() > block_size {
        return Err(KernelError::InvalidArgument);
    }

    let mut buf = alloc::vec![0u8; block_size];
    buf[..data.len()].copy_from_slice(data);

    let sector = u64::from(block_num) * block_size as u64 / SECTOR_SIZE as u64;
    let sector_count = crate::functions::intcast::low_u32_from_usize(block_size / SECTOR_SIZE);
    egdf_blk_write_sectors(device_idx, sector, sector_count, &buf)?;

    Ok(())
}

/// 在指定块组中分配一个空闲 inode
///
/// # Errors
/// 当底层位图读取/写入失败时返回 `Io`;
/// 当块组内没有空闲 inode 时返回 `NoSpace`.
pub fn alloc_inode_in_group(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    bgd: &Ext2BlockGroupDescriptor,
    group_idx: u32,
) -> Result<u32, KernelError> {
    let block_size = super_block.block_size() as usize;
    let bitmap_sector = u64::from(bgd.inode_bitmap) * block_size as u64 / SECTOR_SIZE as u64;
    let bitmap_sector_count =
        crate::functions::intcast::low_u32_from_usize((block_size / SECTOR_SIZE).max(1));
    let mut bitmap_data = alloc::vec![0u8; block_size];
    egdf_blk_read_sectors(
        device_idx,
        bitmap_sector,
        bitmap_sector_count,
        &mut bitmap_data,
    )?;

    // inode 位图的 bit 0 恒对应全局 inode 1 (不是 first_ino).
    let inodes_per_group = super_block.s_inodes_per_group;
    let group_start_inode = group_idx * inodes_per_group + 1;
    for byte_idx in 0..block_size {
        if bitmap_data[byte_idx] == 0xFF {
            continue;
        }
        for bit_idx in 0..8 {
            let inode_offset =
                crate::functions::intcast::low_u32_from_usize(byte_idx * 8 + bit_idx);
            if inode_offset >= inodes_per_group {
                break;
            }
            let inode_num = group_start_inode + inode_offset;
            if inode_num > super_block.s_inodes_count {
                continue;
            }
            if (bitmap_data[byte_idx] & (1 << bit_idx)) == 0 {
                bitmap_data[byte_idx] |= 1 << bit_idx;
                egdf_blk_write_sectors(
                    device_idx,
                    bitmap_sector,
                    bitmap_sector_count,
                    &bitmap_data,
                )?;
                return Ok(inode_num);
            }
        }
    }

    Err(KernelError::NoSpace)
}

/// 释放一个 inode
///
/// # Errors
/// 当底层位图读取/写入失败时返回 `Io`.
pub fn free_inode(
    device_idx: u8,
    super_block: &Ext2SuperBlock,
    bgd: &Ext2BlockGroupDescriptor,
    inode_num: u32,
) -> Result<(), KernelError> {
    let block_size = super_block.block_size() as usize;
    if inode_num == 0 {
        return Err(KernelError::InvalidArgument);
    }
    let inode_offset = (inode_num - 1) % super_block.s_inodes_per_group;
    let bitmap_sector = u64::from(bgd.inode_bitmap) * block_size as u64 / SECTOR_SIZE as u64;
    let bitmap_sector_count =
        crate::functions::intcast::low_u32_from_usize((block_size / SECTOR_SIZE).max(1));
    let mut bitmap_data = alloc::vec![0u8; block_size];
    egdf_blk_read_sectors(
        device_idx,
        bitmap_sector,
        bitmap_sector_count,
        &mut bitmap_data,
    )?;

    let byte_idx = (inode_offset / 8) as usize;
    let bit_idx = (inode_offset % 8) as usize;
    if byte_idx >= bitmap_data.len() {
        return Err(KernelError::InvalidArgument);
    }
    bitmap_data[byte_idx] &= !(1 << bit_idx);
    egdf_blk_write_sectors(device_idx, bitmap_sector, bitmap_sector_count, &bitmap_data)?;

    Ok(())
}
