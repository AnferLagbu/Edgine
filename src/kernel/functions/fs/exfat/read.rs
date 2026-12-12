#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//! exFAT 读取核心逻辑

use super::dir::{ExfatDirEntry, ExfatDirItem};
use super::super_block::ExfatSuperBlock;
use crate::functions::fs::KernelError;
use crate::privileged::egdf::egdf_blk_read_sectors;
use alloc::vec::Vec;

/// exFAT 文件系统实例
pub struct ExfatFs {
    /// 已解析的超级块信息
    pub super_block: ExfatSuperBlock,
    /// 底层块设备索引
    pub device_idx: u8,
}

impl ExfatFs {
    /// 打开 exFAT 文件系统
    ///
    /// # Errors
    /// 当引导扇区读取失败时返回 `Io`; 当引导扇区不是合法 exFAT 超级块时返回 `InvalidArgument`.
    pub fn open(device_idx: u8) -> Result<Self, KernelError> {
        // 读取引导扇区 (偏移 0)
        let mut boot_data = [0u8; 512];
        egdf_blk_read_sectors(device_idx, 0, 1, &mut boot_data)?;

        // 解析超级块
        let super_block =
            ExfatSuperBlock::from_bytes(&boot_data).ok_or(KernelError::InvalidArgument)?;

        Ok(Self {
            super_block,
            device_idx,
        })
    }

    /// 读取目录条目
    ///
    /// # Errors
    /// 错误条件与 [`ExfatDirEntry::from_cluster`] 相同, 参见其 `# Errors` 段.
    pub fn read_dir_entries(&self, start_cluster: u32) -> Result<Vec<ExfatDirEntry>, KernelError> {
        ExfatDirEntry::from_cluster(self.device_idx, &self.super_block, start_cluster)
    }

    /// 读取目录并合并文件/流扩展/文件名条目。
    ///
    /// # Errors
    /// 当底层目录项读取失败时返回对应 `KernelError`.
    pub fn list_dir(&self, start_cluster: u32) -> Result<Vec<ExfatDirItem>, KernelError> {
        let entries = self.read_dir_entries(start_cluster)?;
        Ok(ExfatDirEntry::parse_items(&entries))
    }

    /// 查找路径
    ///
    /// # Errors
    /// 当中间目录条目读取失败时返回底层 `KernelError`;
    /// 当路径中某组件不存在时返回 `FileNotFound`.
    pub fn lookup_path(&self, path: &str) -> Result<(u32, bool), KernelError> {
        let mut current_cluster = self.super_block.root_dir_first_cluster;
        if path == "/" || path.is_empty() {
            return Ok((current_cluster, true));
        }

        let mut components = path
            .trim_start_matches('/')
            .split('/')
            .filter(|component| !component.is_empty())
            .peekable();
        let mut is_dir = true;
        while let Some(component) = components.next() {
            let mut found = None;
            for item in self.list_dir(current_cluster)? {
                if item.name == component {
                    found = Some(item);
                    break;
                }
            }
            let item = found.ok_or(KernelError::FileNotFound)?;
            if !item.is_dir && components.peek().is_some() {
                return Err(KernelError::NotADirectory);
            }
            is_dir = item.is_dir;
            current_cluster = item.first_cluster;
        }
        Ok((current_cluster, is_dir))
    }

    /// 读取文件内容
    ///
    /// # Errors
    /// 当读取 FAT 链或底层簇数据失败时返回对应的 `KernelError`.
    pub fn read_file(
        &self,
        start_cluster: u32,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, KernelError> {
        let chain = super::fat::read_fat_chain(self.device_idx, &self.super_block, start_cluster);
        let cluster_size = u64::from(self.super_block.bytes_per_cluster());
        let mut bytes_read = 0;
        let mut pos = offset;

        for cluster in &chain {
            let mut cluster_data =
                alloc::vec![0u8; crate::functions::intcast::usize_from_u64(cluster_size)];
            super::alloc::read_cluster(
                self.device_idx,
                &self.super_block,
                *cluster,
                &mut cluster_data,
            )?;

            let offset_in_cluster = crate::functions::intcast::usize_from_u64(pos % cluster_size);
            let available =
                crate::functions::intcast::usize_from_u64(cluster_size) - offset_in_cluster;
            let to_read = (buf.len() - bytes_read).min(available);

            if to_read > 0 {
                buf[bytes_read..bytes_read + to_read]
                    .copy_from_slice(&cluster_data[offset_in_cluster..offset_in_cluster + to_read]);
                bytes_read += to_read;
                pos += to_read as u64;
            }

            if bytes_read >= buf.len() {
                break;
            }
        }

        Ok(bytes_read)
    }

    /// 写入文件内容
    ///
    /// # Errors
    /// 当读取 FAT 链或底层簇数据失败时返回对应的 `KernelError`.
    pub fn write_file(
        &self,
        start_cluster: u32,
        offset: u64,
        buf: &[u8],
    ) -> Result<usize, KernelError> {
        let chain = super::fat::read_fat_chain(self.device_idx, &self.super_block, start_cluster);
        let cluster_size = u64::from(self.super_block.bytes_per_cluster());
        let mut bytes_written = 0;
        let mut pos = offset;

        for cluster in &chain {
            let mut cluster_data =
                alloc::vec![0u8; crate::functions::intcast::usize_from_u64(cluster_size)];
            super::alloc::read_cluster(
                self.device_idx,
                &self.super_block,
                *cluster,
                &mut cluster_data,
            )?;

            let offset_in_cluster = crate::functions::intcast::usize_from_u64(pos % cluster_size);
            let available =
                crate::functions::intcast::usize_from_u64(cluster_size) - offset_in_cluster;
            let to_write = (buf.len() - bytes_written).min(available);

            if to_write > 0 {
                cluster_data[offset_in_cluster..offset_in_cluster + to_write]
                    .copy_from_slice(&buf[bytes_written..bytes_written + to_write]);

                super::alloc::write_cluster(
                    self.device_idx,
                    &self.super_block,
                    *cluster,
                    &cluster_data,
                )?;

                bytes_written += to_write;
                pos += to_write as u64;
            }

            if bytes_written >= buf.len() {
                break;
            }
        }

        Ok(bytes_written)
    }
}
