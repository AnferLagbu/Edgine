#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//! exFAT 目录项数据结构

use super::super_block::ExfatSuperBlock;
use crate::functions::fs::KernelError;
use crate::privileged::egdf::egdf_blk_read_sectors;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// exFAT 目录项类型
pub const DIR_ENTRY_END: u8 = 0x00; // 空目录项 (结束标记)
/// 已删除目录项标记
pub const DIR_ENTRY_DELETED: u8 = 0xE5; // 已删除
/// 文件条目类型标记
pub const DIR_ENTRY_FILE: u8 = 0x85; // 文件条目
/// 流扩展条目类型 (承载文件名长度/起始簇/数据长度)
pub const DIR_ENTRY_STREAM: u8 = 0xC0;
/// 文件名条目类型 (承载 UTF-16 文件名片段)
pub const DIR_ENTRY_NAME: u8 = 0xC1; // 流扩展 (文件名)
/// 卷标条目类型标记
pub const DIR_ENTRY_VOLUME: u8 = 0x81; // 卷标
/// 分配位图条目类型标记
pub const DIR_ENTRY_ALLOC: u8 = 0xA0; // 分配位图

/// exFAT 目录项 (32 字节)
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct ExfatDirEntry {
    /// 目录项类型字节 (决定条目语义)
    pub entry_type: u8,
    /// 类型相关载荷 (前 31 字节)
    pub data: [u8; 31],
}

/// 目录中的有效条目 — 已把文件条目、流扩展与文件名条目合并。
#[derive(Debug, Clone)]
pub struct ExfatDirItem {
    /// UTF-16 解码后的文件名
    pub name: String,
    /// 起始簇号（目录项的对象标识）
    pub first_cluster: u32,
    /// 是否为子目录（目录属性位 0x10）
    pub is_dir: bool,
    /// 流扩展 DataLength（文件逻辑大小）
    pub size: u64,
    /// 文件条目 `ValidDataLength`
    pub valid_size: u64,
    /// 文件属性位
    pub attributes: u16,
    /// 访问时间 (Unix 秒, 按 UTC 解码)
    pub atime: u64,
    /// 修改时间 (Unix 秒, 按 UTC 解码)
    pub mtime: u64,
    /// 创建时间 (Unix 秒, 按 UTC 解码)
    pub ctime: u64,
}

impl ExfatDirEntry {
    /// 从字节切片解析目录项
    #[must_use]
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        if data.len() < 32 {
            return None;
        }

        let mut entry = Self {
            entry_type: data[0],
            data: [0; 31],
        };
        entry.data.copy_from_slice(&data[1..32]);

        Some(entry)
    }

    /// 是否为文件条目
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.entry_type == DIR_ENTRY_FILE
    }

    /// 是否为流扩展 (包含文件名)
    #[must_use]
    pub fn is_stream(&self) -> bool {
        self.entry_type == DIR_ENTRY_STREAM
    }

    /// 是否为空/结束标记
    #[must_use]
    pub fn is_end(&self) -> bool {
        self.entry_type == DIR_ENTRY_END
    }

    /// 获取文件条目的属性
    #[must_use]
    pub fn file_attributes(&self) -> u16 {
        if self.is_file() {
            // 文件条目 byte 4..6; `data[0]` 对应磁盘 byte 1.
            u16::from_le_bytes([self.data[3], self.data[4]])
        } else {
            0
        }
    }

    /// 获取流扩展条目的起始簇号 (文件条目本身不携带起始簇).
    #[must_use]
    pub fn first_cluster(&self) -> u32 {
        if self.is_stream() {
            // 起始簇在流扩展磁盘 byte 20..24; `data[0]` 对应磁盘 byte 1.
            u32::from_le_bytes([self.data[19], self.data[20], self.data[21], self.data[22]])
        } else {
            0
        }
    }

    fn timestamp_word(&self, offset_in_data: usize) -> u32 {
        if offset_in_data + 4 > self.data.len() {
            return 0;
        }
        u32::from_le_bytes([
            self.data[offset_in_data],
            self.data[offset_in_data + 1],
            self.data[offset_in_data + 2],
            self.data[offset_in_data + 3],
        ])
    }

    /// 文件条目的创建时间戳 (exFAT packed date/time, 磁盘 byte 8..12).
    #[must_use]
    pub fn create_timestamp(&self) -> u32 {
        if self.is_file() {
            self.timestamp_word(7)
        } else {
            0
        }
    }

    /// 文件条目的修改时间戳 (磁盘 byte 12..16).
    #[must_use]
    pub fn modify_timestamp(&self) -> u32 {
        if self.is_file() {
            self.timestamp_word(11)
        } else {
            0
        }
    }

    /// 文件条目的访问时间戳 (磁盘 byte 16..20).
    #[must_use]
    pub fn access_timestamp(&self) -> u32 {
        if self.is_file() {
            self.timestamp_word(15)
        } else {
            0
        }
    }

    /// 把 exFAT packed date/time 解码成 Unix 秒 (UTC).
    #[must_use]
    pub fn decode_timestamp(packed: u32) -> u64 {
        let second = u64::from((packed & 0x1F) * 2);
        let minute = u64::from((packed >> 5) & 0x3F);
        let hour = u64::from((packed >> 11) & 0x1F);
        let day = i64::from((packed >> 16) & 0x1F);
        let month = i64::from((packed >> 21) & 0x0F);
        let year = 1980 + i64::from((packed >> 25) & 0x7F);
        if !(1..=12).contains(&month)
            || !(1..=31).contains(&day)
            || hour > 23
            || minute > 59
            || second > 59
        {
            return 0;
        }
        // Howard Hinnant civil-from-days 逆算法: 公历日期 -> 1970-01-01 起的天数.
        let y = year - i64::from(month <= 2);
        let era = if y >= 0 { y } else { y - 399 } / 400;
        let yoe = y - era * 400;
        let mp = month + if month > 2 { -3 } else { 9 };
        let doy = (153 * mp + 2) / 5 + day - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        let days = era * 146_097 + doe - 719_468;
        if days < 0 {
            return 0;
        }
        u64::try_from(days).unwrap_or(0) * 86_400 + hour * 3_600 + minute * 60 + second
    }

    /// 获取流扩展条目的文件大小
    #[must_use]
    pub fn stream_length(&self) -> u64 {
        if self.is_stream() {
            // 流扩展的 DataLength 在磁盘 byte 24..32.
            u64::from_le_bytes([
                self.data[23],
                self.data[24],
                self.data[25],
                self.data[26],
                self.data[27],
                self.data[28],
                self.data[29],
                self.data[30],
            ])
        } else {
            0
        }
    }

    /// 获取流扩展条目的有效数据长度 (磁盘 byte 8..16).
    #[must_use]
    pub fn valid_length(&self) -> u64 {
        if self.is_stream() {
            u64::from_le_bytes([
                self.data[7],
                self.data[8],
                self.data[9],
                self.data[10],
                self.data[11],
                self.data[12],
                self.data[13],
                self.data[14],
            ])
        } else {
            0
        }
    }

    /// 解析目录项列表中的有效文件/子目录项。
    ///
    /// exFAT 的“文件条目”后面紧跟一条流扩展和若干文件名条目；本函数按
    /// `SecondaryCount` 成组消费，只输出有完整名称的项。流扩展的
    /// `NameLength` 单位是 UTF-16 code unit，因此代理对按两个 unit 计数。
    #[must_use]
    pub fn parse_items(entries: &[Self]) -> Vec<ExfatDirItem> {
        let mut items = Vec::new();
        let mut index = 0usize;
        while index < entries.len() {
            let file = entries[index];
            if !file.is_file() {
                index += 1;
                continue;
            }
            let secondary = usize::from(file.data[0]);
            if secondary < 2 {
                // 至少要有流扩展与一条文件名条目，否则视为损坏条目.
                index += 1;
                continue;
            }
            let end = index.saturating_add(1 + secondary).min(entries.len());
            let Some(stream) = entries.get(index + 1).filter(|entry| entry.is_stream()) else {
                index += 1;
                continue;
            };
            // NameLength 在流扩展磁盘 byte 3；`data[0]` 对应磁盘 byte 1.
            let name_units = usize::from(stream.data[2]);
            let name = Self::decode_name(&entries[index + 2..end], name_units);
            if let Some(name) = name {
                let size = stream.stream_length();
                let valid_size = stream.valid_length().min(size);
                items.push(ExfatDirItem {
                    name,
                    first_cluster: stream.first_cluster(),
                    is_dir: file.file_attributes() & 0x10 != 0,
                    size,
                    valid_size,
                    attributes: file.file_attributes(),
                    atime: Self::decode_timestamp(file.access_timestamp()),
                    mtime: Self::decode_timestamp(file.modify_timestamp()),
                    ctime: Self::decode_timestamp(file.create_timestamp()),
                });
            }
            index = end.max(index + 1);
        }
        items
    }

    /// 从文件名条目片段解码 UTF-16 名称；长度不足或空名返回 `None`.
    fn decode_name(entries: &[Self], name_units: usize) -> Option<String> {
        if name_units == 0 {
            return None;
        }
        let mut units = Vec::with_capacity(name_units);
        for entry in entries {
            if entry.entry_type != DIR_ENTRY_NAME {
                continue;
            }
            // 文件名条目磁盘 byte 2..32 是 15 个 UTF-16 code unit.
            for chunk in entry.data[1..31].as_chunks::<2>().0 {
                units.push(u16::from_le_bytes(*chunk));
                if units.len() >= name_units {
                    break;
                }
            }
            if units.len() >= name_units {
                break;
            }
        }
        if units.len() < name_units {
            return None;
        }
        let mut name = String::new();
        let mut index = 0usize;
        while index < units.len() {
            let unit = units[index];
            if (0xD800..=0xDBFF).contains(&unit) {
                let Some(&low) = units.get(index + 1) else {
                    name.push(char::REPLACEMENT_CHARACTER);
                    break;
                };
                if !(0xDC00..=0xDFFF).contains(&low) {
                    name.push(char::REPLACEMENT_CHARACTER);
                    index += 1;
                    continue;
                }
                let code = 0x10000 + (u32::from(unit) - 0xD800) * 0x400 + (u32::from(low) - 0xDC00);
                name.push(char::from_u32(code).unwrap_or(char::REPLACEMENT_CHARACTER));
                index += 2;
            } else if (0xDC00..=0xDFFF).contains(&unit) {
                name.push(char::REPLACEMENT_CHARACTER);
                index += 1;
            } else {
                name.push(char::from_u32(u32::from(unit)).unwrap_or(char::REPLACEMENT_CHARACTER));
                index += 1;
            }
        }
        (!name.is_empty()).then_some(name)
    }

    /// 从指定簇读取目录条目
    ///
    /// # Errors
    /// 当读取 FAT 链失败时返回 `NoSpace` 或底层错误;
    /// 当底层扇区读取失败时返回 `Io`.
    pub fn from_cluster(
        device_idx: u8,
        super_block: &ExfatSuperBlock,
        cluster: u32,
    ) -> Result<Vec<Self>, KernelError> {
        let mut entries = Vec::new();
        let chain = super::fat::read_fat_chain(device_idx, super_block, cluster);
        let cluster_size = super_block.bytes_per_cluster() as usize;

        for c in &chain {
            let mut cluster_data = vec![0u8; cluster_size];
            let sector = super_block.cluster_to_sector(*c);
            let sectors_per_cluster = super_block.sectors_per_cluster();

            for i in 0..sectors_per_cluster {
                let offset = i as usize * super_block.bytes_per_sector() as usize;
                egdf_blk_read_sectors(
                    device_idx,
                    u64::from(sector + i),
                    1,
                    &mut cluster_data[offset..offset + super_block.bytes_per_sector() as usize],
                )?;
            }

            let mut offset = 0;
            while offset + 32 <= cluster_data.len() {
                if let Some(entry) = Self::from_bytes(&cluster_data[offset..]) {
                    if entry.is_end() {
                        break;
                    }
                    entries.push(entry);
                }
                offset += 32;
            }
        }

        Ok(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_entry(entry_type: u8, bytes: &[(usize, u8)]) -> ExfatDirEntry {
        let mut raw = [0u8; 32];
        raw[0] = entry_type;
        for &(offset, value) in bytes {
            raw[offset] = value;
        }
        ExfatDirEntry::from_bytes(&raw).expect("32-byte entry")
    }

    #[test]
    fn parses_stream_cluster_and_file_attributes_at_spec_offsets() {
        let file = make_entry(0x85, &[(1, 2), (4, 0x10)]);
        let stream = make_entry(0xC0, &[(20, 5), (21, 0), (22, 0), (23, 0)]);
        assert_eq!(stream.first_cluster(), 5);
        assert_eq!(file.file_attributes() & 0x10, 0x10);
    }

    #[test]
    fn merges_file_stream_and_name_entries() {
        let mut file_raw = [0u8; 32];
        file_raw[0] = 0x85;
        file_raw[1] = 2; // 文件条目 + 流扩展 + 1 条文件名条目
        let file = ExfatDirEntry::from_bytes(&file_raw).unwrap();

        let mut stream_raw = [0u8; 32];
        stream_raw[0] = 0xC0;
        stream_raw[3] = 3; // 文件名长度 (UTF-16 code unit), 位于磁盘 byte 3
        stream_raw[8..16].copy_from_slice(&3u64.to_le_bytes()); // ValidDataLength
        stream_raw[20..24].copy_from_slice(&7u32.to_le_bytes()); // FirstCluster
        stream_raw[24..32].copy_from_slice(&3u64.to_le_bytes()); // DataLength
        let stream = ExfatDirEntry::from_bytes(&stream_raw).unwrap();

        let mut name_raw = [0u8; 32];
        name_raw[0] = 0xC1;
        for (index, unit) in "abc".encode_utf16().enumerate() {
            let offset = 2 + index * 2;
            name_raw[offset..offset + 2].copy_from_slice(&unit.to_le_bytes());
        }
        let name_entry = ExfatDirEntry::from_bytes(&name_raw).unwrap();

        let items = ExfatDirEntry::parse_items(&[file, stream, name_entry]);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "abc");
        assert_eq!(items[0].first_cluster, 7);
        assert_eq!(items[0].size, 3);
        assert!(!items[0].is_dir);
    }

    #[test]
    fn decodes_exfat_timestamp_utc() {
        // 1980-01-01 00:00:02
        let packed = (1 << 21) | (1 << 16) | 1;
        assert_eq!(ExfatDirEntry::decode_timestamp(packed), 315_532_802);
    }

    #[test]
    fn skips_incomplete_name_entries() {
        let mut file_raw = [0u8; 32];
        file_raw[0] = 0x85;
        file_raw[1] = 2;
        let file = ExfatDirEntry::from_bytes(&file_raw).unwrap();

        let mut stream_raw = [0u8; 32];
        stream_raw[0] = 0xC0;
        stream_raw[3] = 20; // 声明需要两条文件名条目, 这里只给一条
        let stream = ExfatDirEntry::from_bytes(&stream_raw).unwrap();

        let mut name_raw = [0u8; 32];
        name_raw[0] = 0xC1;
        name_raw[2..4].copy_from_slice(&u16::from(b's').to_le_bytes());
        let name_entry = ExfatDirEntry::from_bytes(&name_raw).unwrap();

        assert!(ExfatDirEntry::parse_items(&[file, stream, name_entry]).is_empty());
    }

    #[test]
    fn malformed_secondary_count_does_not_panic() {
        let mut file_raw = [0u8; 32];
        file_raw[0] = 0x85;
        file_raw[1] = 0; // 非法: 没有流扩展/文件名条目
        let file = ExfatDirEntry::from_bytes(&file_raw).unwrap();
        assert!(ExfatDirEntry::parse_items(&[file]).is_empty());
    }
}
