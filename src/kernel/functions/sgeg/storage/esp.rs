// SPDX-License-Identifier: MPL-2.0
//! 标准 GPT + FAT32 ESP 安全写入实现.
//!
//! 布局与宿主 `scripts/make_uefi_disk.py` 的 `boot_manifest` 同源:
//! - 保护 MBR + 主/备份 GPT (ESP + EGFS 两个分区)
//! - LBA 2046 的磁盘分区起点元数据记录 EGFS 分区起点
//! - ESP 使用 FAT32, 卷标 `EDGINE_ESP`, 文件路径遵循 UEFI 可移动介质与 BLS 约定
//!
//! 本模块只通过 functions/EGDF 的安全块设备 API 读写扇区, 不引入 unsafe.

use crate::functions::fs::api::{KernelFileReader, read_file_kernel};
use crate::functions::intcast::{
    low_u8_from_usize, low_u16_from_u32, low_u16_from_usize, low_u32_from_u64, low_u32_from_usize,
    usize_from_u64,
};
use crate::privileged::driver::block as blk;
use crate::privileged::syscall::Errno;
use alloc::vec;
use alloc::vec::Vec;

/// 扇区字节数 (与块设备 ABI 一致).
pub const SECTOR_SIZE: usize = 512;
/// 扇区字节数的 u16/u32 视图 (常量换算, 避免截断 cast).
const SECTOR_SIZE_U16: u16 = low_u16_from_usize(SECTOR_SIZE);
const SECTOR_SIZE_U32: u32 = low_u32_from_usize(SECTOR_SIZE);
/// 单个 ESP 源文件读取上限 (64 MiB; 实际容量受 ESP 分区大小约束).
const MAX_EFI_FILE: usize = 64 * 1024 * 1024;
/// ESP 分区起始 LBA (GPT 主表之后, 与宿主镜像契约一致).
pub const ESP_START_LBA: u64 = 2048;
/// 安装目标盘 ESP 分区固定扇区数 (36 MiB; 单簇 1 扇区时簇数 72544 >= FAT32 下限 65525).
pub const ESP_SECTORS: u64 = 73728;
/// EGFS 分区起始 LBA (ESP 结束后的下一扇区).
pub const EGFS_START_LBA: u64 = ESP_START_LBA + ESP_SECTORS;
/// EGFS 分区类型 GUID (Linux filesystem data).
pub const EGFS_TYPE_GUID: &str = "0fc63daf-8483-4772-8e79-3d69d8477de4";
/// FAT32 卷标 (11 字节空格填充).
pub const ESP_VOLUME_LABEL: &[u8; 11] = b"EDGINE_ESP ";
/// 磁盘分区起点元数据扇区位置.
const META_LBA: u64 = 2046;

const ESP_TYPE_GUID: &str = "c12a7328-f81f-11d2-ba4b-00a0c93ec93b";
const DISK_GUID: &str = "ed01e0d1-0b07-4b23-9f01-ed91e0e00101";
const ESP_PART_GUID: &str = "a001e0d1-0b07-4b23-9f01-ed91e0e00101";
const EGFS_PART_GUID: &str = "a002e0d1-0b07-4b23-9f01-ed91e0e00102";

/// 安装目标盘的 GPT 分区布局.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct DiskLayout {
    /// ESP 起始 LBA.
    pub esp_start: u64,
    /// ESP 扇区数.
    pub esp_sectors: u64,
    /// EGFS 起始 LBA.
    pub egfs_start: u64,
    /// EGFS 扇区数.
    pub egfs_sectors: u64,
}

/// ESP 源文件描述集合 (仅路径/权限, 不驻留文件内容; 大文件流式写入).
pub struct EspPayloads<'a> {
    /// `x86_64/aarch64` fallback EFI 文件名 (11 字节 8.3 形式).
    pub fallback_name: &'a [u8; 11],
    /// fallback EFI 源路径.
    pub fallback_path: &'a str,
    /// 规范 UKI 文件 `/EFI/Linux/edgine.efi` 源路径.
    pub uki_path: &'a str,
    /// BLS 条目 `/loader/entries/edgine.conf` 内容.
    pub bls: &'a [u8],
    /// 读取源文件的权限凭证.
    pub pwm: u64,
}

/// 读取一个扇区到栈缓冲.
fn read_sector(disk_id: u8, lba: u64) -> Result<[u8; SECTOR_SIZE], Errno> {
    let mut buf = [0u8; SECTOR_SIZE];
    if blk::hdd_read_sector(disk_id, lba, &mut buf) != 0 {
        return Err(Errno::Eio);
    }
    Ok(buf)
}

/// 写出一个扇区并检查返回值.
fn write_sector(disk_id: u8, lba: u64, data: &[u8; SECTOR_SIZE]) -> Result<(), Errno> {
    if blk::hdd_write_sector(disk_id, lba, data) != 0 {
        return Err(Errno::Eio);
    }
    Ok(())
}

/// 连续写入多个完整扇区 (data 长度须为 512 的整数倍).
fn write_sectors(disk_id: u8, lba: u64, data: &[u8]) -> Result<(), Errno> {
    if data.is_empty() || !data.len().is_multiple_of(SECTOR_SIZE) {
        return Err(Errno::Einval);
    }
    if blk::hdd_write_sectors(disk_id, lba, data) != 0 {
        return Err(Errno::Eio);
    }
    Ok(())
}

/// 写出任意长度缓冲的末扇区 (不足 512 字节补零).
fn write_tail_sector(disk_id: u8, lba: u64, bytes: &[u8]) -> Result<(), Errno> {
    let mut buf = [0u8; SECTOR_SIZE];
    let n = bytes.len().min(SECTOR_SIZE);
    buf[..n].copy_from_slice(&bytes[..n]);
    write_sector(disk_id, lba, &buf)
}

/// 小端写 u32.
fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_le_bytes());
}

/// 小端写 u64.
fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_le_bytes());
}

/// 小端写 u16.
fn put_u16(buf: &mut [u8], off: usize, value: u16) {
    buf[off..off + 2].copy_from_slice(&value.to_le_bytes());
}

/// 把十六进制半字节转为数值.
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 把标准文本 GUID 转为 GPT 混合端序 16 字节.
fn guid_bytes(text: &str) -> Result<[u8; 16], Errno> {
    let mut raw = [0u8; 16];
    let mut idx = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'-' {
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() || idx >= raw.len() {
            return Err(Errno::Einval);
        }
        let hi = hex_nibble(bytes[i]).ok_or(Errno::Einval)?;
        let lo = hex_nibble(bytes[i + 1]).ok_or(Errno::Einval)?;
        raw[idx] = (hi << 4) | lo;
        idx += 1;
        i += 2;
    }
    if idx != raw.len() {
        return Err(Errno::Einval);
    }
    let mut out = [0u8; 16];
    out[0] = raw[3];
    out[1] = raw[2];
    out[2] = raw[1];
    out[3] = raw[0];
    out[4] = raw[5];
    out[5] = raw[4];
    out[6] = raw[7];
    out[7] = raw[6];
    out[8..16].copy_from_slice(&raw[8..16]);
    Ok(out)
}

/// 标准 CRC32 (多项式 0xEDB88320).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// 计算安装目标盘的分区布局.
///
/// # Errors
/// 总扇区不足 (小于 ESP 后保留 1 MiB EGFS 空间) 或超过 u32 范围时返回
/// `Errno::Einval`.
pub fn plan_layout(total_sectors: u64) -> Result<DiskLayout, Errno> {
    if total_sectors > u64::from(u32::MAX) {
        return Err(Errno::Einval);
    }
    let last_usable = total_sectors.checked_sub(34).ok_or(Errno::Einval)?;
    let min_egfs_end = EGFS_START_LBA.checked_add(2048).ok_or(Errno::Einval)?;
    if last_usable < min_egfs_end {
        return Err(Errno::Einval);
    }
    Ok(DiskLayout {
        esp_start: ESP_START_LBA,
        esp_sectors: ESP_SECTORS,
        egfs_start: EGFS_START_LBA,
        egfs_sectors: last_usable - EGFS_START_LBA + 1,
    })
}

/// 构造保护 MBR.
fn protective_mbr(total_sectors: u64) -> [u8; SECTOR_SIZE] {
    let mut mbr = [0u8; SECTOR_SIZE];
    mbr[446] = 0;
    mbr[447..450].copy_from_slice(&[0x00, 0x02, 0x00]);
    mbr[450] = 0xEE;
    mbr[451..454].copy_from_slice(&[0xFF, 0xFF, 0xFF]);
    let sectors = low_u32_from_u64(total_sectors.saturating_sub(1).min(u64::from(u32::MAX)));
    put_u32(&mut mbr, 454, 1);
    put_u32(&mut mbr, 458, sectors);
    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    mbr
}

/// 构造一个 GPT 分区项.
fn gpt_entry(
    out: &mut [u8],
    type_guid: &str,
    part_guid: &str,
    first_lba: u64,
    last_lba: u64,
    name: &str,
) -> Result<(), Errno> {
    out[..16].copy_from_slice(&guid_bytes(type_guid)?);
    out[16..32].copy_from_slice(&guid_bytes(part_guid)?);
    put_u64(out, 32, first_lba);
    put_u64(out, 40, last_lba);
    put_u64(out, 48, 0);
    for (i, ch) in name.encode_utf16().take(36).enumerate() {
        put_u16(out, 56 + i * 2, ch);
    }
    Ok(())
}

/// 构造 GPT 分区表 (128 项 = 16384 字节).
fn gpt_entries(layout: DiskLayout, total_sectors: u64) -> Result<Vec<u8>, Errno> {
    let mut entries = vec![0u8; 128 * 128];
    let last_usable = total_sectors - 34;
    gpt_entry(
        &mut entries[0..128],
        ESP_TYPE_GUID,
        ESP_PART_GUID,
        layout.esp_start,
        layout.esp_start + layout.esp_sectors - 1,
        "EFI System",
    )?;
    gpt_entry(
        &mut entries[128..256],
        EGFS_TYPE_GUID,
        EGFS_PART_GUID,
        layout.egfs_start,
        last_usable,
        "EGFS",
    )?;
    Ok(entries)
}

/// 构造单个 GPT 头扇区.
fn gpt_header(
    current_lba: u64,
    backup_lba: u64,
    entries_lba: u64,
    last_usable: u64,
    entries_crc: u32,
) -> Result<[u8; SECTOR_SIZE], Errno> {
    let mut h = [0u8; SECTOR_SIZE];
    h[0..8].copy_from_slice(b"EFI PART");
    put_u32(&mut h, 8, 0x0001_0000);
    put_u32(&mut h, 12, 92);
    put_u32(&mut h, 16, 0);
    put_u32(&mut h, 20, 0);
    put_u64(&mut h, 24, current_lba);
    put_u64(&mut h, 32, backup_lba);
    put_u64(&mut h, 40, 34);
    put_u64(&mut h, 48, last_usable);
    h[56..72].copy_from_slice(&guid_bytes(DISK_GUID)?);
    put_u64(&mut h, 72, entries_lba);
    put_u32(&mut h, 80, 128);
    put_u32(&mut h, 84, 128);
    put_u32(&mut h, 88, entries_crc);
    let crc = crc32(&h[..92]);
    put_u32(&mut h, 16, crc);
    Ok(h)
}

/// 向磁盘写入保护 MBR、主/备份 GPT 与分区起点元数据.
///
/// # Errors
/// 布局非法时返回 `Errno::Einval`; 块设备写失败返回 `Errno::Eio`.
pub fn write_gpt(disk_id: u8, total_sectors: u64) -> Result<DiskLayout, Errno> {
    let layout = plan_layout(total_sectors)?;
    let last_usable = total_sectors - 34;
    let entries = gpt_entries(layout, total_sectors)?;
    let entries_crc = crc32(&entries);
    let primary_hdr = gpt_header(1, total_sectors - 1, 2, last_usable, entries_crc)?;
    let backup_entries_lba = total_sectors - 33;
    let backup_hdr = gpt_header(
        total_sectors - 1,
        1,
        backup_entries_lba,
        last_usable,
        entries_crc,
    )?;

    write_sector(disk_id, 0, &protective_mbr(total_sectors))?;
    write_sector(disk_id, 1, &primary_hdr)?;
    // 两个分区项数组各 32 扇区连续落盘, 避免逐扇区同步请求.
    write_sectors(disk_id, 2, &entries)?;
    let mut meta = [0u8; SECTOR_SIZE];
    meta[0] = b'A';
    meta[1] = b'N';
    meta[2] = b'T';
    meta[3] = b'X';
    put_u32(&mut meta, 4, low_u32_from_u64(layout.egfs_start));
    write_sector(disk_id, META_LBA, &meta)?;
    write_sectors(disk_id, backup_entries_lba, &entries)?;
    write_sector(disk_id, total_sectors - 1, &backup_hdr)?;
    if blk::hdd_flush(disk_id) != 0 {
        return Err(Errno::Eio);
    }
    Ok(layout)
}

/// 判断磁盘是否已有有效 GPT 签名.
#[must_use]
pub fn is_gpt(disk_id: u8) -> bool {
    match read_sector(disk_id, 1) {
        Ok(buf) => &buf[..8] == b"EFI PART",
        Err(_) => false,
    }
}

/// 校验 GPT 中存在约定起点的 ESP 分区.
fn verify_esp_partition(disk_id: u8) -> Result<(), Errno> {
    let hdr = read_sector(disk_id, 1)?;
    if &hdr[..8] != b"EFI PART" {
        return Err(Errno::Einval);
    }
    let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().map_err(|_| Errno::Einval)?);
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().map_err(|_| Errno::Einval)?);
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().map_err(|_| Errno::Einval)?);
    if num_entries == 0 || entry_size != 128 {
        return Err(Errno::Einval);
    }
    let esp_type = guid_bytes(ESP_TYPE_GUID)?;
    let first = read_sector(disk_id, entries_lba)?;
    if num_entries < 1 || first[..16] != esp_type {
        return Err(Errno::Einval);
    }
    let first_lba = u64::from_le_bytes(first[32..40].try_into().map_err(|_| Errno::Einval)?);
    let last_lba = u64::from_le_bytes(first[40..48].try_into().map_err(|_| Errno::Einval)?);
    if first_lba != ESP_START_LBA || last_lba + 1 != ESP_START_LBA + ESP_SECTORS {
        return Err(Errno::Einval);
    }
    Ok(())
}

/// FAT32 卷构造与扇区写出器.
struct Fat32Writer<'a> {
    disk_id: u8,
    part_sectors: u64,
    hidden_sectors: u64,
    fat_size: u32,
    data_start: u32,
    clusters: u32,
    fat: Vec<u32>,
    next_cluster: u32,
    root_cluster: u32,
    payloads: Option<&'a EspPayloads<'a>>,
}

impl<'a> Fat32Writer<'a> {
    fn new(
        disk_id: u8,
        hidden_sectors: u64,
        payloads: Option<&'a EspPayloads<'a>>,
    ) -> Result<Self, Errno> {
        let part_sectors = ESP_SECTORS;
        let part_u32 = low_u32_from_u64(part_sectors);
        let reserved: u32 = 32;
        let num_fats: u32 = 2;
        let spc: u32 = 1;
        let mut fat_size: u32 = 1;
        for _ in 0..16 {
            let data_start = reserved + num_fats * fat_size;
            let clusters = part_u32.saturating_sub(data_start) / spc;
            let need = ((clusters + 2) * 4).div_ceil(SECTOR_SIZE_U32);
            if need <= fat_size {
                break;
            }
            fat_size = need;
        }
        let data_start = reserved + num_fats * fat_size;
        let clusters = part_u32.saturating_sub(data_start) / spc;
        let mut fat = vec![0u32; usize_from_u64(u64::from(clusters)) + 2];
        fat[0] = 0x0FFF_FFF8;
        fat[1] = 0x0FFF_FFFF;
        let mut w = Self {
            disk_id,
            part_sectors,
            hidden_sectors,
            fat_size,
            data_start,
            clusters,
            fat,
            next_cluster: 2,
            root_cluster: 0,
            payloads,
        };
        let root_cluster = w.alloc_clusters(1)?;
        w.root_cluster = root_cluster;
        Ok(w)
    }

    fn alloc_clusters(&mut self, count: u32) -> Result<u32, Errno> {
        if count == 0 {
            return Ok(0);
        }
        let start = self.next_cluster;
        if start.checked_add(count).ok_or(Errno::Enospc)? > self.clusters + 2 {
            return Err(Errno::Enospc);
        }
        for c in start..start + count {
            self.fat[usize_from_u64(u64::from(c))] = if c + 1 < start + count {
                c + 1
            } else {
                0x0FFF_FFFF
            };
        }
        self.next_cluster += count;
        Ok(start)
    }

    fn cluster_lba(&self, cluster: u32) -> u64 {
        ESP_START_LBA + u64::from(self.data_start) + u64::from(cluster.saturating_sub(2))
    }

    fn write_cluster_sector(&self, cluster: u32, data: &[u8]) -> Result<(), Errno> {
        write_tail_sector(self.disk_id, self.cluster_lba(cluster), data)
    }

    fn sfn_checksum(name83: [u8; 11]) -> u8 {
        let mut sum: u8 = 0;
        for b in name83 {
            sum = sum.rotate_right(1).wrapping_add(b);
        }
        sum
    }

    fn lfn_entries(long_name: &str, short_name: [u8; 11]) -> Result<Vec<[u8; 32]>, Errno> {
        let units: Vec<u16> = long_name.encode_utf16().collect();
        if units.is_empty() || units.len() > 255 {
            return Err(Errno::Einval);
        }
        let checksum = Self::sfn_checksum(short_name);
        let count = (units.len() + 1).div_ceil(13);
        let mut out = Vec::with_capacity(count);
        for seq in (1..=count).rev() {
            let mut ent = [0u8; 32];
            let seq_u8 = low_u8_from_usize(seq);
            ent[0] = if seq == count { seq_u8 | 0x40 } else { seq_u8 };
            ent[11] = 0x0F;
            ent[13] = checksum;
            let start = (seq - 1) * 13;
            for pos in 0..13usize {
                let idx = start + pos;
                let unit = match idx.cmp(&units.len()) {
                    core::cmp::Ordering::Less => units[idx],
                    core::cmp::Ordering::Equal => 0,
                    core::cmp::Ordering::Greater => 0xFFFF,
                };
                let off = if pos < 5 {
                    1 + pos * 2
                } else if pos < 11 {
                    14 + (pos - 5) * 2
                } else {
                    28 + (pos - 11) * 2
                };
                put_u16(&mut ent, off, unit);
            }
            out.push(ent);
        }
        Ok(out)
    }

    fn dirent(name83: [u8; 11], attr: u8, cluster: u32, size: u32) -> [u8; 32] {
        let mut ent = [0u8; 32];
        ent[..11].copy_from_slice(&name83);
        ent[11] = attr;
        put_u16(&mut ent, 20, low_u16_from_u32(cluster >> 16));
        put_u16(&mut ent, 26, low_u16_from_u32(cluster));
        put_u32(&mut ent, 28, size);
        ent
    }

    fn add_file(&mut self, data: &[u8]) -> Result<(u32, u32), Errno> {
        // 大块连续写减少单扇区同步请求数 (8MiB UKI 从 16384 次降到 ~128 次).
        const CHUNK_BYTES: usize = 64 * 1024;
        let len = u32::try_from(data.len()).map_err(|_| Errno::Enospc)?;
        if data.is_empty() {
            return Ok((0, 0));
        }
        let clusters = len.div_ceil(SECTOR_SIZE_U32);
        let start = self.alloc_clusters(clusters)?;
        let base_lba = self.cluster_lba(start);
        let full_sectors = data.len() / SECTOR_SIZE;
        let full_bytes = full_sectors * SECTOR_SIZE;
        let mut sector_off = 0usize;
        for chunk in data[..full_bytes].chunks(CHUNK_BYTES) {
            write_sectors(self.disk_id, base_lba + sector_off as u64, chunk)?;
            sector_off += chunk.len() / SECTOR_SIZE;
        }
        if full_bytes < data.len() {
            write_tail_sector(
                self.disk_id,
                base_lba + sector_off as u64,
                &data[full_bytes..],
            )?;
        }
        Ok((start, len))
    }

    /// 从根文件系统流式读取 `path` 并写入一条连续簇链, 返回 (起始簇, 字节数).
    fn add_file_from_path(&mut self, path: &str, pwm: u64) -> Result<(u32, u32), Errno> {
        // 堆上 64KiB 分块缓冲: 避免内核栈溢出, 也避免为整份 8MiB UKI 申请大块连续内存.
        const CHUNK_BYTES: usize = 64 * 1024;
        let reader = KernelFileReader::open(path, pwm, MAX_EFI_FILE).ok_or(Errno::Enoent)?;
        let len = reader.size();
        let len_u32 = u32::try_from(len).map_err(|_| Errno::Enospc)?;
        let clusters = len_u32.div_ceil(SECTOR_SIZE_U32);
        let start = self.alloc_clusters(clusters)?;
        let base_lba = self.cluster_lba(start);
        let mut buf = vec![0u8; CHUNK_BYTES];
        let mut offset = 0usize;
        while offset < len {
            let want = (len - offset).min(CHUNK_BYTES);
            let mut filled = 0usize;
            while filled < want {
                let n = reader
                    .read_at(offset + filled, &mut buf[filled..want], pwm)
                    .ok_or(Errno::Eio)?;
                if n == 0 {
                    return Err(Errno::Eio);
                }
                filled += n;
            }
            let full = filled / SECTOR_SIZE;
            let full_bytes = full * SECTOR_SIZE;
            if full_bytes > 0 {
                write_sectors(
                    self.disk_id,
                    base_lba + (offset / SECTOR_SIZE) as u64,
                    &buf[..full_bytes],
                )?;
            }
            if full_bytes < filled {
                write_tail_sector(
                    self.disk_id,
                    base_lba + (offset / SECTOR_SIZE) as u64 + full as u64,
                    &buf[full_bytes..filled],
                )?;
            }
            offset += filled;
        }
        Ok((start, len_u32))
    }

    fn write_boot_and_fs_info(&self) -> Result<(), Errno> {
        let mut bs = [0u8; SECTOR_SIZE];
        bs[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        bs[3..11].copy_from_slice(b"EDGINE  ");
        put_u16(&mut bs, 11, SECTOR_SIZE_U16);
        bs[13] = 1;
        put_u16(&mut bs, 14, 32);
        bs[16] = 2;
        put_u16(&mut bs, 17, 0);
        put_u16(&mut bs, 19, 0);
        bs[21] = 0xF8;
        put_u16(&mut bs, 22, 0);
        put_u16(&mut bs, 24, 63);
        put_u16(&mut bs, 26, 255);
        put_u32(&mut bs, 28, low_u32_from_u64(self.hidden_sectors));
        put_u32(&mut bs, 32, low_u32_from_u64(self.part_sectors));
        put_u32(&mut bs, 36, self.fat_size);
        put_u16(&mut bs, 40, 0);
        put_u16(&mut bs, 42, 0);
        put_u32(&mut bs, 44, self.root_cluster);
        put_u16(&mut bs, 48, 1);
        put_u16(&mut bs, 50, 6);
        bs[64] = 0x80;
        bs[66] = 0x29;
        put_u32(&mut bs, 67, 0x4544_4745);
        bs[71..82].copy_from_slice(ESP_VOLUME_LABEL);
        bs[82..90].copy_from_slice(b"FAT32   ");
        bs[510] = 0x55;
        bs[511] = 0xAA;
        let base = ESP_START_LBA;
        write_sector(self.disk_id, base, &bs)?;
        write_sector(self.disk_id, base + 6, &bs)?;

        let mut fsinfo = [0u8; SECTOR_SIZE];
        put_u32(&mut fsinfo, 0, 0x4161_5252);
        put_u32(&mut fsinfo, 484, 0x6141_7272);
        let free = self
            .clusters
            .saturating_sub(self.next_cluster.saturating_sub(2));
        put_u32(&mut fsinfo, 488, free);
        put_u32(&mut fsinfo, 492, self.next_cluster);
        put_u32(&mut fsinfo, 508, 0xAA55_0000);
        write_sector(self.disk_id, base + 1, &fsinfo)?;
        write_sector(self.disk_id, base + 7, &fsinfo)?;
        Ok(())
    }

    fn write_fats(&self) -> Result<(), Errno> {
        // 一次构造完整 FAT 镜像并按 copy 连续写出, 避免上千次同步单扇区写.
        let fat_bytes = usize::try_from(self.fat_size)
            .ok()
            .and_then(|sectors| sectors.checked_mul(SECTOR_SIZE))
            .ok_or(Errno::Enospc)?;
        let mut image = vec![0u8; fat_bytes];
        for (i, val) in self.fat.iter().enumerate() {
            let off = i.checked_mul(4).ok_or(Errno::Enospc)?;
            if off + 4 > image.len() {
                break;
            }
            image[off..off + 4].copy_from_slice(&val.to_le_bytes());
        }
        for copy in 0..2u64 {
            let lba = ESP_START_LBA + 32 + copy * u64::from(self.fat_size);
            write_sectors(self.disk_id, lba, &image)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(), Errno> {
        let root = self.root_cluster;
        if let Some(p) = self.payloads {
            let efi = self.alloc_clusters(1)?;
            let boot = self.alloc_clusters(1)?;
            let linux = self.alloc_clusters(1)?;
            let loader = self.alloc_clusters(1)?;
            let entries = self.alloc_clusters(1)?;
            // fallback 与规范 UKI 必须是两条独立簇链, 不能共享簇.
            let (fb_c, fb_len) = self.add_file_from_path(p.fallback_path, p.pwm)?;
            let (uki_c, uki_len) = self.add_file_from_path(p.uki_path, p.pwm)?;
            let (bls_c, bls_len) = self.add_file(p.bls)?;
            self.write_boot_and_fs_info()?;
            self.write_fats()?;
            let root_ents = [
                Self::dirent(*ESP_VOLUME_LABEL, 0x08, 0, 0),
                Self::dirent(*b"EFI        ", 0x10, efi, 0),
                Self::dirent(*b"LOADER     ", 0x10, loader, 0),
            ];
            let efi_ents = [
                Self::dirent(*b"BOOT       ", 0x10, boot, 0),
                Self::dirent(*b"LINUX      ", 0x10, linux, 0),
            ];
            let boot_ents = [Self::dirent(*p.fallback_name, 0x20, fb_c, fb_len)];
            let linux_ents = [Self::dirent(*b"EDGINE  EFI", 0x20, uki_c, uki_len)];
            let loader_ents = [Self::dirent(*b"ENTRIES    ", 0x10, entries, 0)];
            let bls_short = *b"EDGINE~1CON";
            let mut entries_ents = Self::lfn_entries("edgine.conf", bls_short)?;
            entries_ents.push(Self::dirent(bls_short, 0x20, bls_c, bls_len));
            self.write_dir_cluster(root, 0, &root_ents)?;
            self.write_dir_cluster(efi, root, &efi_ents)?;
            self.write_dir_cluster(boot, efi, &boot_ents)?;
            self.write_dir_cluster(linux, efi, &linux_ents)?;
            self.write_dir_cluster(loader, root, &loader_ents)?;
            self.write_dir_cluster(entries, loader, &entries_ents)?;
        } else {
            self.write_boot_and_fs_info()?;
            self.write_fats()?;
            self.write_dir_cluster(root, 0, &[])?;
        }
        if blk::hdd_flush(self.disk_id) != 0 {
            return Err(Errno::Eio);
        }
        Ok(())
    }

    fn dir_sector(
        &self,
        cluster: u32,
        parent: u32,
        entries: &[[u8; 32]],
    ) -> Result<[u8; SECTOR_SIZE], Errno> {
        let mut buf = [0u8; SECTOR_SIZE];
        let mut idx = 0usize;
        // FAT 根目录不写 "." 与 ".."; 子目录的 ".." 指向根时簇号必须为 0.
        if cluster != self.root_cluster {
            let dot = Self::dirent(*b".          ", 0x10, cluster, 0);
            let dotdot_cluster = if parent == self.root_cluster {
                0
            } else {
                parent
            };
            let dotdot = Self::dirent(*b"..         ", 0x10, dotdot_cluster, 0);
            buf[..32].copy_from_slice(&dot);
            buf[32..64].copy_from_slice(&dotdot);
            idx = 2;
        }
        if entries.len() + idx > 16 {
            return Err(Errno::Enospc);
        }
        for (i, ent) in entries.iter().enumerate() {
            let off = (i + idx) * 32;
            buf[off..off + 32].copy_from_slice(ent);
        }
        Ok(buf)
    }

    fn write_dir_cluster(
        &self,
        cluster: u32,
        parent: u32,
        entries: &[[u8; 32]],
    ) -> Result<(), Errno> {
        let buf = self.dir_sector(cluster, parent, entries)?;
        self.write_cluster_sector(cluster, &buf)
    }
}
/// 在 ESP 分区写入 FAT32 文件系统 (可选填充标准 ESP 文件树).
fn write_fat32(disk_id: u8, payloads: Option<&EspPayloads<'_>>) -> Result<(), Errno> {
    if !blk::hdd_is_present(disk_id) {
        return Err(Errno::Enoent);
    }
    if blk::hdd_total_sectors(disk_id) < ESP_START_LBA + ESP_SECTORS {
        return Err(Errno::Einval);
    }
    let writer = Fat32Writer::new(disk_id, ESP_START_LBA, payloads)?;
    writer.finish()
}

/// 格式化空 FAT32 ESP 分区 (卷标 `EDGINE_ESP`).
///
/// # Errors
/// 设备不存在返回 `Errno::Enoent`; 容量不足返回 `Errno::Einval`; 写失败返回
/// `Errno::Eio`.
pub fn format_empty_esp(disk_id: u8) -> Result<(), Errno> {
    write_fat32(disk_id, None)
}

/// 从根文件系统 `/boot/esp` 树读取 UKI/BLS 并写入目标盘 ESP.
///
/// 必需源文件:
/// - `/boot/esp/EFI/Linux/edgine.efi`
/// - `/boot/esp/EFI/BOOT/BOOTX64.EFI` (x86_64) 或 `BOOTAA64.EFI` (aarch64)
/// - `/boot/esp/loader/entries/edgine.conf`
///
/// # Errors
/// GPT/ESP 分区不符返回 `Errno::Einval`; 源文件缺失返回 `Errno::Enoent`;
/// 空间不足返回 `Errno::Enospc`; 块设备写失败返回 `Errno::Eio`.
pub fn install_esp_from_root(disk_id: u8, pwm: u64) -> Result<(), Errno> {
    verify_esp_partition(disk_id)?;
    #[cfg(target_arch = "aarch64")]
    let (fallback_path, fallback_name) = ("/boot/esp/EFI/BOOT/BOOTAA64.EFI", b"BOOTAA64EFI");
    #[cfg(not(target_arch = "aarch64"))]
    let (fallback_path, fallback_name) = ("/boot/esp/EFI/BOOT/BOOTX64.EFI", b"BOOTX64 EFI");
    let uki_path = "/boot/esp/EFI/Linux/edgine.efi";
    // 预检两个大文件可打开且不超限, 避免格式化到一半才失败.
    let uki = KernelFileReader::open(uki_path, pwm, MAX_EFI_FILE).ok_or(Errno::Enoent)?;
    let _ = uki.size();
    let fallback = KernelFileReader::open(fallback_path, pwm, MAX_EFI_FILE).ok_or(Errno::Enoent)?;
    let _ = fallback.size();
    let bls = read_file_kernel("/boot/esp/loader/entries/edgine.conf", pwm, 4096)
        .unwrap_or_else(|| b"linux /EFI/Linux/edgine.efi\n".to_vec());
    let payloads = EspPayloads {
        fallback_name,
        fallback_path,
        uki_path,
        bls: &bls,
        pwm,
    };
    write_fat32(disk_id, Some(&payloads))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_matches_install_manifest_constants() {
        let layout = plan_layout(131072).expect("64MiB 磁盘应满足安装布局");
        assert_eq!(layout.esp_start, 2048);
        assert_eq!(layout.esp_sectors, 73728);
        assert_eq!(layout.egfs_start, 75776);
        assert_eq!(layout.egfs_sectors, 55263);
        assert!(plan_layout(75776 + 2048).is_err(), "不足 1MiB EGFS 应拒绝");
    }

    #[test]
    fn crc32_and_guid_match_host_builder() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let esp = guid_bytes(ESP_TYPE_GUID).expect("固定 ESP GUID 应可解析");
        assert_eq!(
            esp,
            [
                0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
                0xC9, 0x3B
            ]
        );
    }

    #[test]
    fn gpt_entries_encode_esp_and_egfs_partitions() {
        let total = 131072u64;
        let layout = plan_layout(total).expect("布局应有效");
        let entries = gpt_entries(layout, total).expect("分区项应可编码");
        assert_eq!(entries.len(), 128 * 128);
        assert_eq!(&entries[..16], &guid_bytes(ESP_TYPE_GUID).unwrap());
        assert_eq!(
            u64::from_le_bytes(entries[32..40].try_into().unwrap()),
            ESP_START_LBA
        );
        assert_eq!(
            u64::from_le_bytes(entries[40..48].try_into().unwrap()),
            ESP_START_LBA + ESP_SECTORS - 1
        );
        assert_eq!(&entries[128..144], &guid_bytes(EGFS_TYPE_GUID).unwrap());
        assert_eq!(
            u64::from_le_bytes(entries[128 + 32..128 + 40].try_into().unwrap()),
            EGFS_START_LBA
        );
    }

    #[test]
    fn fat32_geometry_fits_installed_uki() {
        let writer = Fat32Writer::new(0, ESP_START_LBA, None).expect("空 ESP 几何应可构造");
        assert_eq!(writer.root_cluster, 2);
        assert_eq!(writer.fat_size, 576);
        assert_eq!(writer.clusters, 72544);
        assert!(writer.clusters >= 65525, "FAT32 簇数须达到规范下限");
        let mut writer = writer;
        let start = writer.alloc_clusters(2048).expect("1MiB 簇链分配应成功");
        assert_eq!(start, 3);
        assert_eq!(writer.next_cluster, 3 + 2048);
        assert_eq!(writer.fat[usize_from_u64(u64::from(start))], start + 1);
        assert_eq!(
            writer.fat[usize_from_u64(u64::from(start + 2047))],
            0x0FFF_FFFF
        );
    }

    #[test]
    fn lfn_entry_preserves_edgine_conf_name() {
        let short = *b"EDGINE~1CON";
        let entries = Fat32Writer::lfn_entries("edgine.conf", short).expect("LFN 应可构造");
        assert_eq!(entries.len(), 1);
        let ent = entries[0];
        assert_eq!(ent[0], 0x41);
        assert_eq!(ent[11], 0x0F);
        assert_eq!(ent[13], Fat32Writer::sfn_checksum(short));
        let mut expect = [0xFFFFu16; 13];
        for (i, ch) in "edgine.conf".encode_utf16().enumerate() {
            expect[i] = ch;
        }
        expect[11] = 0;
        let mut got = [0xFFFFu16; 13];
        for pos in 0..13usize {
            let off = if pos < 5 {
                1 + pos * 2
            } else if pos < 11 {
                14 + (pos - 5) * 2
            } else {
                28 + (pos - 11) * 2
            };
            got[pos] = u16::from_le_bytes([ent[off], ent[off + 1]]);
        }
        assert_eq!(got, expect);
    }

    #[test]
    fn root_has_volume_label_without_dots_and_subdir_parent_is_zero() {
        let writer = Fat32Writer::new(0, ESP_START_LBA, None).expect("几何应可构造");
        let root = writer.root_cluster;
        let root_ents = [Fat32Writer::dirent(*ESP_VOLUME_LABEL, 0x08, 0, 0)];
        let root_sec = writer
            .dir_sector(root, 0, &root_ents)
            .expect("根目录应可构造");
        assert_eq!(&root_sec[..11], ESP_VOLUME_LABEL);
        assert_eq!(root_sec[11], 0x08);
        let sub = writer
            .dir_sector(root + 1, root, &[])
            .expect("子目录应可构造");
        assert_eq!(&sub[..11], b".          ");
        assert_eq!(&sub[32..43], b"..         ");
        let dotdot_lo = u16::from_le_bytes([sub[32 + 26], sub[32 + 27]]);
        let dotdot_hi = u16::from_le_bytes([sub[32 + 20], sub[32 + 21]]);
        assert_eq!(dotdot_lo, 0);
        assert_eq!(dotdot_hi, 0);
    }
}
