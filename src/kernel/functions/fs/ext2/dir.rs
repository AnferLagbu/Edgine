#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//! ext2 目录项数据结构

use crate::functions::fs::VfsFileType;

/// ext2 目录项 (变长, 最小 8 字节)
#[derive(Debug, Clone)]
pub struct Ext2DirEntry {
    /// inode 号
    pub inode: u32,
    /// 目录项长度 (含填充)
    pub rec_len: u16,
    /// 名称长度 (不含终止符)
    pub name_len: u8,
    /// 文件类型 (ext2 dirent 类型码)
    pub file_type: u8,
    /// 文件名 (最多 255 字节, 未占满部分填 0)
    pub name: [u8; 255],
}

impl Ext2DirEntry {
    /// 从字节切片解析目录项
    #[must_use]
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < 8 {
            return None;
        }

        let inode = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let rec_len = u16::from_le_bytes([data[4], data[5]]);
        let name_len = data[6];
        let file_type = data[7];

        if rec_len < 8 || (rec_len as usize) > data.len() {
            return None;
        }

        let mut name = [0u8; 255];
        let name_end = name_len as usize;
        if name_end + 8 <= data.len() {
            name[..name_end].copy_from_slice(&data[8..8 + name_end]);
        }

        Some(Self {
            inode,
            rec_len,
            name_len,
            file_type,
            name,
        })
    }

    /// 获取文件名
    #[must_use]
    pub fn get_name(&self) -> &str {
        let len = self.name_len as usize;
        core::str::from_utf8(&self.name[..len]).unwrap_or("")
    }

    /// 把 ext2 目录项的磁盘类型码映射为 VFS 文件类型。
    ///
    /// ext2 的 dirent 类型码与 `VfsFileType` 编码不同 (例如 ext2 的目录是 2，
    /// VFS 的目录是 1)。此前直接把磁盘码写进 `VfsDirEntry.file_type`，会让
    /// `ls -l` 把目录显示成设备。
    #[must_use]
    pub fn vfs_file_type(&self) -> VfsFileType {
        match self.file_type {
            2 => VfsFileType::Dir,
            3 => VfsFileType::Dev,
            4 => VfsFileType::BlockDev,
            5 => VfsFileType::Fifo,
            6 => VfsFileType::Socket,
            7 => VfsFileType::Symlink,
            _ => VfsFileType::File,
        }
    }

    /// 目录项实际大小 (对齐到 4 字节)
    #[must_use]
    pub fn actual_size(&self) -> u16 {
        (u16::from(self.name_len) + 8 + 3) & !3
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(file_type: u8) -> Ext2DirEntry {
        Ext2DirEntry {
            inode: 42,
            rec_len: 12,
            name_len: 1,
            file_type,
            name: [0u8; 255],
        }
    }

    #[test]
    fn maps_disk_type_codes_to_vfs_types() {
        assert_eq!(entry(1).vfs_file_type(), VfsFileType::File);
        assert_eq!(entry(2).vfs_file_type(), VfsFileType::Dir);
        assert_eq!(entry(3).vfs_file_type(), VfsFileType::Dev);
        assert_eq!(entry(4).vfs_file_type(), VfsFileType::BlockDev);
        assert_eq!(entry(7).vfs_file_type(), VfsFileType::Symlink);
        assert_eq!(entry(0).vfs_file_type(), VfsFileType::File);
    }

    #[test]
    fn parses_type_from_disk_byte_seven() {
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&42u32.to_le_bytes());
        raw[4..6].copy_from_slice(&16u16.to_le_bytes());
        raw[6] = 1;
        raw[7] = 2;
        raw[8] = b'd';
        let parsed = Ext2DirEntry::from_bytes(&raw).unwrap();
        assert_eq!(parsed.get_name(), "d");
        assert_eq!(parsed.vfs_file_type(), VfsFileType::Dir);
    }
}
