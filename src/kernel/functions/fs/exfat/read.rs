#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//! exFAT 读取核心逻辑

use super::dir::{ExfatDirEntry, ExfatDirItem};
use super::super_block::ExfatSuperBlock;
use crate::functions::fs::KernelError;
use crate::privileged::egdf::egdf_blk_read_sectors;
use alloc::vec::Vec;

/// 路径解析得到的 exFAT 元数据。
#[derive(Debug, Clone, Copy)]
pub struct ExfatMeta {
    /// 起始簇号 (根目录为 `FirstClusterOfRootDirectory`)
    pub first_cluster: u32,
    /// 是否为目录
    pub is_dir: bool,
    /// 文件逻辑大小
    pub size: u64,
    /// 有效数据长度
    pub valid_size: u64,
    /// 文件属性位
    pub attributes: u16,
    /// 访问时间 (Unix 秒)
    pub atime: u64,
    /// 修改时间 (Unix 秒)
    pub mtime: u64,
    /// 创建时间 (Unix 秒)
    pub ctime: u64,
}

impl ExfatMeta {
    fn from_item(item: &ExfatDirItem) -> Self {
        Self {
            first_cluster: item.first_cluster,
            is_dir: item.is_dir,
            size: item.size,
            valid_size: item.valid_size,
            attributes: item.attributes,
            atime: item.atime,
            mtime: item.mtime,
            ctime: item.ctime,
        }
    }
}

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
        let mut boot_data = [0u8; 512];
        egdf_blk_read_sectors(device_idx, 0, 1, &mut boot_data)?;

        let super_block =
            ExfatSuperBlock::from_bytes(&boot_data).ok_or(KernelError::InvalidArgument)?;

        Ok(Self {
            super_block,
            device_idx,
        })
    }

    /// 根目录元数据.
    #[must_use]
    pub fn root_meta(&self) -> ExfatMeta {
        ExfatMeta {
            first_cluster: self.super_block.root_dir_first_cluster,
            is_dir: true,
            size: 0,
            valid_size: 0,
            attributes: 0x10,
            atime: 0,
            mtime: 0,
            ctime: 0,
        }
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

    /// 查找路径并返回完整元数据 (含文件大小/时间戳).
    ///
    /// # Errors
    /// 当中间目录条目读取失败时返回底层 `KernelError`;
    /// 当路径中某组件不存在时返回 `FileNotFound`.
    pub fn lookup_meta(&self, path: &str) -> Result<ExfatMeta, KernelError> {
        let mut current = self.root_meta();
        if path == "/" || path.is_empty() {
            return Ok(current);
        }

        let mut components = path
            .trim_start_matches('/')
            .split('/')
            .filter(|component| !component.is_empty())
            .peekable();
        while let Some(component) = components.next() {
            if !current.is_dir {
                return Err(KernelError::NotADirectory);
            }
            let mut found = None;
            for item in self.list_dir(current.first_cluster)? {
                if item.name == component {
                    found = Some(ExfatMeta::from_item(&item));
                    break;
                }
            }
            current = found.ok_or(KernelError::FileNotFound)?;
            if !current.is_dir && components.peek().is_some() {
                return Err(KernelError::NotADirectory);
            }
        }
        Ok(current)
    }

    /// 查找路径 (兼容旧调用, 只返回起始簇与是否目录).
    ///
    /// # Errors
    /// 同 [`Self::lookup_meta`].
    pub fn lookup_path(&self, path: &str) -> Result<(u32, bool), KernelError> {
        let meta = self.lookup_meta(path)?;
        Ok((meta.first_cluster, meta.is_dir))
    }

    /// 按簇号在全树中反查元数据 (供 `FileSystem::fs_read` 的 handle 路径使用).
    #[must_use]
    pub fn meta_by_cluster(&self, target: u32) -> Option<ExfatMeta> {
        let root = self.root_meta();
        if root.first_cluster == target {
            return Some(root);
        }
        let mut stack = Vec::new();
        let mut visited = Vec::new();
        stack.push(root.first_cluster);
        while let Some(dir_cluster) = stack.pop() {
            if visited.contains(&dir_cluster) {
                continue;
            }
            visited.push(dir_cluster);
            let Ok(items) = self.list_dir(dir_cluster) else {
                continue;
            };
            for item in items {
                let meta = ExfatMeta::from_item(&item);
                if meta.first_cluster == target {
                    return Some(meta);
                }
                if meta.is_dir && meta.first_cluster >= 2 && !visited.contains(&meta.first_cluster)
                {
                    stack.push(meta.first_cluster);
                }
            }
        }
        None
    }

    /// 读取文件内容 (严格按流扩展 `DataLength` 截断 EOF, 支持任意簇偏移).
    ///
    /// # Errors
    /// 当读取 FAT 链或底层簇数据失败时返回对应的 `KernelError`.
    pub fn read_file(
        &self,
        start_cluster: u32,
        file_size: u64,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, KernelError> {
        if start_cluster < 2 || offset >= file_size || buf.is_empty() {
            return Ok(0);
        }
        let cluster_size = u64::from(self.super_block.bytes_per_cluster());
        if cluster_size == 0 {
            return Err(KernelError::InvalidArgument);
        }
        let chain = super::fat::read_fat_chain(self.device_idx, &self.super_block, start_cluster);
        let Some(first_cluster_index) = usize::try_from(offset / cluster_size).ok() else {
            return Ok(0);
        };
        let max_read =
            usize::try_from((file_size - offset).min(buf.len() as u64)).unwrap_or(buf.len());
        let mut bytes_read = 0usize;
        let mut pos_in_cluster = usize::try_from(offset % cluster_size).unwrap_or(0);
        let mut chain_index = first_cluster_index;

        while bytes_read < max_read {
            let Some(cluster) = chain.get(chain_index).copied() else {
                break;
            };
            let mut cluster_data =
                alloc::vec![0u8; crate::functions::intcast::usize_from_u64(cluster_size)];
            super::alloc::read_cluster(
                self.device_idx,
                &self.super_block,
                cluster,
                &mut cluster_data,
            )?;
            let available = cluster_data.len().saturating_sub(pos_in_cluster);
            if available == 0 {
                break;
            }
            let to_read = (max_read - bytes_read).min(available);
            buf[bytes_read..bytes_read + to_read]
                .copy_from_slice(&cluster_data[pos_in_cluster..pos_in_cluster + to_read]);
            bytes_read += to_read;
            pos_in_cluster = 0;
            chain_index += 1;
        }

        Ok(bytes_read)
    }
}
