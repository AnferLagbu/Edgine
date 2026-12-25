//! 测试夹具生成器: exFAT / ext2 最小可挂载磁盘镜像.
//!
//! 夹具在构建期恒生成到 `OUT_DIR`, 不向仓库提交二进制, 不依赖 mkfs 等宿主工具:
//!
//! - **ext2**: 64 KiB, 1 KiB 块, 1 个块组, 根目录含 `.`/`..`;
//! - **exFAT**: 4 KiB, 512 B 簇, 4 个簇, 根目录含 `HELLO.TXT` / `EMPTY` / `SUB`,
//!   `SUB` 下含 `INNER.TXT`; 文件数据后故意填垃圾字节用于验证 EOF 截断.
//!
//! 头部字段保持与原最小夹具一致, 现有 `ext2_test` / `exfat_test` 断言不变.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR 由 cargo 注入"));
    write(&out, "exfat_test.img", &exfat_image());
    write(&out, "ext2_test.img", &ext2_image());
}

fn write(dir: &Path, name: &str, bytes: &[u8]) {
    fs::write(dir.join(name), bytes).unwrap_or_else(|e| panic!("写夹具 {name} 失败: {e}"));
}

fn put_u16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put_u32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

// ============================================================================
// exFAT
// ============================================================================

/// exFAT 时间戳: 1980-01-01 00:00:00 (年字段 0, 月 1, 日 1).
const EXFAT_EPOCH_DATE_TIME: u32 = (1 << 21) | (1 << 16);

/// 写 32 字节目录项头.
fn write_exfat_entry(buf: &mut [u8], off: usize, entry_type: u8, secondary_count: u8) {
    buf[off] = entry_type;
    buf[off + 1] = secondary_count;
}

/// 写一条 exFAT 文件项组 (文件项 + 流扩展项 + 按名字长度折算的若干文件名字项).
fn write_exfat_file_entry(
    buf: &mut [u8],
    off: usize,
    name: &str,
    attributes: u16,
    first_cluster: u32,
    data_length: u64,
    valid_length: u64,
) -> usize {
    let units: Vec<u16> = name.encode_utf16().collect();
    let name_entries = units.len().div_ceil(15);
    let secondary_count = 1 + name_entries;

    // File Directory Entry (0x85)
    write_exfat_entry(
        buf,
        off,
        0x85,
        u8::try_from(secondary_count).unwrap_or(u8::MAX),
    );
    put_u16(buf, off + 4, attributes);
    put_u32(buf, off + 8, EXFAT_EPOCH_DATE_TIME); // create
    put_u32(buf, off + 12, EXFAT_EPOCH_DATE_TIME); // last modified
    put_u32(buf, off + 16, EXFAT_EPOCH_DATE_TIME); // last accessed

    // Stream Extension Entry (0xC0)
    let stream = off + 32;
    buf[stream] = 0xC0;
    buf[stream + 1] = 0; // general flags
    buf[stream + 3] = u8::try_from(units.len()).unwrap_or(u8::MAX);
    put_u16(buf, stream + 4, 0); // name hash (测试不校验)
    put_u64(buf, stream + 8, valid_length);
    put_u32(buf, stream + 20, first_cluster);
    put_u64(buf, stream + 24, data_length);

    // File Name Entries (0xC1)
    for n in 0..name_entries {
        let name_off = off + 64 + n * 32;
        buf[name_off] = 0xC1;
        for slot in 0..15 {
            let idx = n * 15 + slot;
            let unit = units.get(idx).copied().unwrap_or(0);
            put_u16(buf, name_off + 2 + slot * 2, unit);
        }
    }

    32 + secondary_count * 32
}

/// exFAT 可挂载最小镜像 (4096 字节 = 8 扇区, 1 扇区/簇).
fn exfat_image() -> Vec<u8> {
    let mut img = vec![0u8; 4096];
    img[0..3].copy_from_slice(&[0xEB, 0x76, 0x90]);
    img[3..11].copy_from_slice(b"EXFAT   ");
    put_u64(&mut img, 64, 0); // PartitionOffset
    put_u64(&mut img, 72, 8); // VolumeLength (扇区数)
    put_u32(&mut img, 80, 1); // FatOffset
    put_u32(&mut img, 84, 1); // FatLength
    put_u32(&mut img, 88, 2); // ClusterHeapOffset
    put_u32(&mut img, 92, 4); // ClusterCount (>0)
    put_u32(&mut img, 96, 2); // FirstClusterOfRootDirectory (>=2)
    put_u32(&mut img, 100, 0x1234_5678); // VolumeSerialNumber
    put_u16(&mut img, 104, 0x0100); // FileSystemRevision 1.00
    img[108] = 9; // BytesPerSectorShift -> 512 字节/扇区
    img[109] = 0; // SectorsPerClusterShift -> 1 扇区/簇
    img[110] = 1; // NumberOfFats
    img[510] = 0x55; // BootSignature
    img[511] = 0xAA;

    // FAT: sector 1 (offset 512). 簇 2=根目录, 3=HELLO.TXT, 4=SUB, 5=INNER.TXT.
    let fat = 512;
    put_u32(&mut img, fat, 0xFFFF_FFF8);
    put_u32(&mut img, fat + 4, 0xFFFF_FFFF);
    for cluster in 2..=5u32 {
        put_u32(&mut img, fat + cluster as usize * 4, 0xFFFF_FFFF);
    }

    // 根目录簇 2 (sector 2 = offset 1024).
    let root = 1024;
    let mut off = root;
    off += write_exfat_file_entry(&mut img, off, "HELLO.TXT", 0x20, 3, 11, 11);
    off += write_exfat_file_entry(&mut img, off, "EMPTY", 0x20, 0, 0, 0);
    off += write_exfat_file_entry(&mut img, off, "SUB", 0x10, 4, 0, 0);
    img[off] = 0x00; // end of directory

    // HELLO.TXT 数据簇 3 (offset 1536): 11 字节有效数据 + 垃圾尾巴.
    img[1536..1536 + 11].copy_from_slice(b"hello exfat");
    img[1536 + 11..2048].fill(0xAA);

    // SUB 目录簇 4 (offset 2048): 含 INNER.TXT.
    let sub = 2048;
    let len = write_exfat_file_entry(&mut img, sub, "INNER.TXT", 0x20, 5, 5, 5);
    img[sub + len] = 0x00;

    // INNER.TXT 数据簇 5 (offset 2560): 5 字节 + 垃圾尾巴.
    img[2560..2565].copy_from_slice(b"inner");
    img[2565..3072].fill(0xBB);

    img
}

// ============================================================================
// ext2
// ============================================================================

/// 写 ext2 目录项 (8 字节头 + 名字, 不对齐已由调用方保证 `rec_len`).
fn write_ext2_dir_entry(
    buf: &mut [u8],
    off: usize,
    inode: u32,
    rec_len: u16,
    name: &str,
    file_type: u8,
) {
    put_u32(buf, off, inode);
    put_u16(buf, off + 4, rec_len);
    buf[off + 6] = u8::try_from(name.len()).unwrap_or(u8::MAX);
    buf[off + 7] = file_type;
    buf[off + 8..off + 8 + name.len()].copy_from_slice(name.as_bytes());
}

/// ext2 可挂载最小镜像 (64 KiB = 64 个 1 KiB 块, 1 个块组).
///
/// 布局:
/// - block 0 引导块; block 1 超级块; block 2 块组描述符表;
/// - block 3 块位图 (0..7 已用); block 4 inode 位图 (inode 1..10 已用);
/// - block 5..6 inode 表 (16 个 128 B inode); block 7 根目录数据块;
/// - block 8..63 空闲数据块.
///
/// `s_rev_level = 0` (`GOOD_OLD_REV`), inode 大小 128 字节, `first_ino` 语义为 1.
fn ext2_image() -> Vec<u8> {
    let block_size = 1024usize;
    let total_blocks = 64usize;
    let total_inodes = 16usize;
    let mut img = vec![0u8; total_blocks * block_size];

    // ---- 超级块 (block 1, offset 1024) ----
    let sb = block_size;
    put_u32(
        &mut img,
        sb,
        u32::try_from(total_inodes).unwrap_or(u32::MAX),
    ); // s_inodes_count
    put_u32(
        &mut img,
        sb + 4,
        u32::try_from(total_blocks).unwrap_or(u32::MAX),
    ); // s_blocks_count
    put_u32(&mut img, sb + 12, 56); // s_free_blocks_count (64 - 8 已用)
    put_u32(&mut img, sb + 16, 6); // s_free_inodes_count (16 - 10 已用)
    put_u32(&mut img, sb + 20, 1); // s_first_data_block
    put_u32(&mut img, sb + 24, 0); // s_log_block_size -> 1024
    put_u32(&mut img, sb + 32, 64); // s_blocks_per_group
    put_u32(&mut img, sb + 36, 64); // s_frags_per_group
    put_u32(
        &mut img,
        sb + 40,
        u32::try_from(total_inodes).unwrap_or(u32::MAX),
    ); // s_inodes_per_group
    put_u16(&mut img, sb + 56, 0xEF53); // s_magic
    put_u16(&mut img, sb + 58, 1); // s_state = EXT2_VALID_FS
    put_u32(&mut img, sb + 76, 0); // s_rev_level = GOOD_OLD_REV
    put_u32(&mut img, sb + 84, 11); // s_first_ino (rev>=1 时使用)

    // ---- 块组描述符 (block 2) ----
    let bgd = 2 * block_size;
    put_u32(&mut img, bgd, 3); // bg_block_bitmap
    put_u32(&mut img, bgd + 4, 4); // bg_inode_bitmap
    put_u32(&mut img, bgd + 8, 5); // bg_inode_table
    put_u16(&mut img, bgd + 12, 56); // bg_free_blocks_count
    put_u16(&mut img, bgd + 14, 6); // bg_free_inodes_count
    put_u16(&mut img, bgd + 16, 1); // bg_used_dirs_count

    // ---- 块位图: block 0..7 已用 ----
    img[3 * block_size] = 0xFF;

    // ---- inode 位图: inode 1..10 已用 (bit 0..9) ----
    img[4 * block_size] = 0xFF;
    img[4 * block_size + 1] = 0x03;

    // ---- inode 表: block 5 起, 16 * 128 B ----
    let inode_table = 5 * block_size;
    let root_inode = inode_table + 128; // inode 2
    put_u16(&mut img, root_inode, 0x41ED); // S_IFDIR | 0755
    put_u32(
        &mut img,
        root_inode + 4,
        u32::try_from(block_size).unwrap_or(u32::MAX),
    ); // i_size
    put_u32(&mut img, root_inode + 8, 315_532_800); // i_atime
    put_u32(&mut img, root_inode + 12, 315_532_800); // i_ctime
    put_u32(&mut img, root_inode + 16, 315_532_800); // i_mtime
    put_u16(&mut img, root_inode + 26, 2); // i_links_count
    put_u32(&mut img, root_inode + 28, 2); // i_blocks (1024 / 512)
    put_u32(&mut img, root_inode + 40, 7); // i_block[0] -> 根目录块

    // ---- 根目录数据块 (block 7) ----
    let root_dir = 7 * block_size;
    write_ext2_dir_entry(&mut img, root_dir, 2, 12, ".", 2);
    write_ext2_dir_entry(&mut img, root_dir + 12, 2, 1012, "..", 2);

    img
}
