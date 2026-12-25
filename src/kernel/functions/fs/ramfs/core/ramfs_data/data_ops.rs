//! `RamFS` 文件数据读写、截断与稀疏块管理。

use super::{
    DIRECT_BLOCKS, FS_CAP_CREATE, FS_CAP_READ, FS_CAP_WRITE, INDIRECT_BLOCKS_PER_BLOCK,
    KernelError, RAMFS_BLOCK_SIZE, RamFsData, Vec, VfsStat, dcache,
};

impl RamFsData {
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
                &mut self.total_blocks,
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
                &mut self.total_blocks,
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
                &mut self.total_blocks,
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
                &mut self.total_blocks,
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
        if node_id as usize >= self.nodes.len() {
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
            rdev: node.rdev,
            sensitivity: node.sensitivity,
        })
    }

    /// 将节点截断到 `new_size`: 收缩时释放尾部块, 归零时释放全部数据块
    pub fn truncate(&mut self, node_id: u32, new_size: u64, pwm: u64) -> i32 {
        if node_id as usize >= self.nodes.len() {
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

        // 非零等长无需处理; 零长度仍走归零路径, 回收可能残留的预分配块.
        if new_size == old_size && new_size != 0 {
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
    pub(super) fn truncate_shrink(&mut self, node_id: u32, new_size: u64, old_size: u64) {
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
    pub(super) fn zero_tail_of_block(
        &mut self,
        node_id: u32,
        block_idx: usize,
        offset_in_block: usize,
    ) {
        let block_num = Self::get_or_alloc_block(
            &mut self.nodes[node_id as usize],
            &mut self.data_area,
            &mut self.block_bitmap,
            &self.free_blocks,
            &mut self.total_blocks,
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
    pub(super) fn free_blocks_beyond(
        &mut self,
        node_id: u32,
        first_block_to_free: usize,
        last_block: usize,
    ) {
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
    pub(super) fn truncate_zero(&mut self, node_id: u32) {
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
}
