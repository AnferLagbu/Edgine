//! ext2 宿主行为测试: 通过 RAM 盘挂载最小 ext2 镜像, 走完整 `FileSystem` / `Inode` 语义.
//!
//! 覆盖 inode 扇区读-改-写、跨块读写、稀疏空洞、truncate 尾块回收、
//! 间接块释放计数、硬链接、重命名、chmod/chown 与冷重挂载持久化.

use std::sync::{Arc, Mutex as StdMutex};

use edgine::kernel::functions::fs::ext2::mount::Ext2FileSystem;
use edgine::kernel::functions::fs::{FileSystem, KernelError, SubjectId, VfsFileType};
use edgine::kernel::privileged::egdf::{BlockDevice, EGDF_DEVICES, egdf_register_block_dev};
use edgine::kernel::privileged::error::KernelError as FwError;
use edgine::kernel::privileged::sgeg::identity;

const IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/ext2_test.img"));

#[derive(Clone)]
struct RamDisk {
    bytes: Arc<StdMutex<Vec<u8>>>,
}

impl RamDisk {
    fn from_image(image: &[u8]) -> Self {
        Self {
            bytes: Arc::new(StdMutex::new(image.to_vec())),
        }
    }
}

impl BlockDevice for RamDisk {
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        let start = usize::try_from(sector).unwrap_or(usize::MAX) * 512;
        let bytes = self.bytes.lock().expect("RAM 盘锁中毒");
        let Some(end) = start.checked_add(512) else {
            return FwError::Io.as_i32();
        };
        if end > bytes.len() || buf.len() < 512 {
            return FwError::Io.as_i32();
        }
        buf[..512].copy_from_slice(&bytes[start..end]);
        0
    }

    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
        let start = usize::try_from(sector).unwrap_or(usize::MAX) * 512;
        let mut bytes = self.bytes.lock().expect("RAM 盘锁中毒");
        let Some(end) = start.checked_add(512) else {
            return FwError::Io.as_i32();
        };
        if end > bytes.len() || buf.len() < 512 {
            return FwError::Io.as_i32();
        }
        bytes[start..end].copy_from_slice(&buf[..512]);
        0
    }

    fn blk_is_present(&self) -> bool {
        true
    }

    fn blk_total_sectors(&self) -> u64 {
        u64::try_from(self.bytes.lock().expect("RAM 盘锁中毒").len() / 512).unwrap_or(0)
    }
}

fn test_subject() -> SubjectId {
    let pwm = identity::get_table()
        .create("ext2-behavior", "pw", 0)
        .expect("注册测试身份失败");
    SubjectId::new(pwm)
}

#[test]
fn ext2_behavior_roundtrip_and_persistence() {
    EGDF_DEVICES.lock().clear();
    let disk = RamDisk::from_image(IMAGE);
    let idx = egdf_register_block_dev("ext2_test_disk", Some(0), None, Box::leak(Box::new(disk)));
    assert_eq!(idx, 0, "测试盘应占全局设备下标 0");

    let fs = Ext2FileSystem;
    fs.fs_mount("/").expect("挂载 ext2 夹具失败");
    let subject = test_subject();

    // 夹具基线: 根目录 + 空闲计数与超级块/块组描述符一致.
    let root = fs.fs_stat("/", subject).expect("stat 根目录失败");
    assert_eq!(root.file_type, VfsFileType::Dir.as_u8());
    let base_statfs = fs.fs_statfs().expect("statfs 失败");
    assert_eq!(base_statfs.free_blocks, 56);
    assert_eq!(base_statfs.free_nodes, 6);

    // 1. 建文件 + 跨块写入/读取 (2500 B, 1 KiB 块).
    let mut data = vec![0u8; 2500];
    for (i, byte) in data.iter_mut().enumerate() {
        *byte = u8::try_from((i * 37 + 11) % 251).unwrap_or(0);
    }
    let file = fs
        .fs_create("/", "a.txt", subject)
        .expect("create a.txt 失败");
    assert_eq!(file.write(0, &data, 1).expect("写入失败"), data.len());
    let st = fs.fs_stat("/a.txt", subject).expect("stat a.txt 失败");
    assert_eq!(st.size as usize, data.len());
    assert_eq!(st.file_type, VfsFileType::File.as_u8());

    let opened = fs.fs_open("/a.txt", 0, subject).expect("open a.txt 失败");
    let mut cross = vec![0u8; 1200];
    assert_eq!(opened.read(900, &mut cross, 1).expect("跨块读失败"), 1200);
    assert_eq!(&cross[..], &data[900..2100]);

    // 2. truncate 收缩: 释放尾块、保留前缀、EOF 之外不可见.
    opened.truncate(1000, 1).expect("truncate 1000 失败");
    let mut tail = vec![0xEEu8; 1200];
    assert_eq!(
        opened.read(0, &mut tail, 1).expect("truncate 后读失败"),
        1000
    );
    assert_eq!(&tail[..1000], &data[..1000]);
    assert_eq!(tail[1000], 0xEE, "读取不得越过截断后的 EOF");

    // 3. truncate 扩展: 空洞读零; 跨块写回.
    opened.truncate(5000, 1).expect("truncate 5000 失败");
    let mut hole = vec![0xABu8; 600];
    assert_eq!(opened.read(4000, &mut hole, 1).expect("空洞读失败"), 600);
    assert!(hole.iter().all(|&b| b == 0), "稀疏空洞必须读零");
    let patch = [1u8, 2, 3, 4, 5, 6, 7, 8];
    assert_eq!(
        opened.write(4090, &patch, 1).expect("跨块写失败"),
        patch.len()
    );
    let mut patched = [0u8; 8];
    assert_eq!(opened.read(4090, &mut patched, 1).expect("跨块读回失败"), 8);
    assert_eq!(patched, patch);

    verify_indirect_block_reclaim(&fs, subject);

    // 5. 硬链接: unlink 一个名字不影响另一个名字.
    let linked = fs.fs_create("/", "h1", subject).expect("create h1 失败");
    linked.write(0, b"abc", 1).expect("写 h1 失败");
    fs.fs_link("/h1", "/h2", subject).expect("link h2 失败");
    fs.fs_unlink("/h1", subject).expect("unlink h1 失败");
    let h2 = fs.fs_open("/h2", 0, subject).expect("h2 应仍可打开");
    let mut h2_buf = [0u8; 3];
    assert_eq!(h2.read(0, &mut h2_buf, 1).expect("读 h2 失败"), 3);
    assert_eq!(&h2_buf, b"abc");
    fs.fs_unlink("/h2", subject).expect("unlink h2 失败");

    // 6. mkdir / rename / rmdir 非空拒绝 / chmod / chown.
    fs.fs_mkdir("/d1", subject).expect("mkdir d1 失败");
    fs.fs_rename("/a.txt", "/d1/moved.txt", subject)
        .expect("rename 失败");
    assert!(fs.fs_stat("/a.txt", subject).is_err());
    let moved_stat = fs
        .fs_stat("/d1/moved.txt", subject)
        .expect("stat moved 失败");
    assert_eq!(moved_stat.size, 5000);
    let non_empty = fs.fs_rmdir("/d1", subject);
    assert!(matches!(non_empty, Err(KernelError::NotEmpty)));
    assert!(
        fs.fs_stat("/d1/moved.txt", subject).is_ok(),
        "非空 rmdir 不得先删目录项"
    );
    fs.fs_chmod("/d1/moved.txt", 0o600, subject)
        .expect("chmod 失败");
    let chmod_stat = fs.fs_stat("/d1/moved.txt", subject).expect("stat 失败");
    assert_eq!(chmod_stat.perm & 0o777, 0o600);
    fs.fs_chown("/d1/moved.txt", subject, subject, subject)
        .expect("chown 失败");

    // 7. 冷重挂载: 关闭后重新从同一 RAM 盘镜像 mount, 文件内容与权限仍在.
    fs.fs_mount("/").expect("二次挂载失败");
    let reopened = fs
        .fs_open("/d1/moved.txt", 0, subject)
        .expect("重挂后 open 失败");
    let mut partial = [0u8; 8];
    assert_eq!(
        reopened.read(4090, &mut partial, 1).expect("重挂后读失败"),
        8
    );
    assert_eq!(partial, patch);
    let reopened_stat = fs
        .fs_stat("/d1/moved.txt", subject)
        .expect("重挂后 stat 失败");
    assert_eq!(reopened_stat.size, 5000);
    assert_eq!(reopened_stat.perm & 0o777, 0o600);

    fs.fs_unlink("/d1/moved.txt", subject)
        .expect("unlink moved 失败");
    fs.fs_rmdir("/d1", subject).expect("rmdir d1 失败");
}

/// 步骤 4: 20 KiB 跨越 12 直接块的间接块文件, 删除后块数与 inode 计数完全回收.
fn verify_indirect_block_reclaim(fs: &Ext2FileSystem, subject: SubjectId) {
    let big = fs
        .fs_create("/", "big.bin", subject)
        .expect("create big.bin 失败");
    let before_big = fs.fs_statfs().expect("statfs 失败");
    let big_data: Vec<u8> = (0..20_500)
        .map(|i| u8::try_from((i * 13 + 7) % 251).unwrap_or(0))
        .collect();
    assert_eq!(
        big.write(0, &big_data, 1).expect("写 big.bin 失败"),
        big_data.len()
    );
    let during_big = fs.fs_statfs().expect("statfs 失败");
    assert!(during_big.free_blocks < before_big.free_blocks - 10);
    let mut big_back = vec![0u8; big_data.len()];
    assert_eq!(
        big.read(0, &mut big_back, 1).expect("读 big.bin 失败"),
        big_data.len()
    );
    assert_eq!(big_back, big_data);
    fs.fs_unlink("/big.bin", subject)
        .expect("删除 big.bin 失败");
    let after_big = fs.fs_statfs().expect("statfs 失败");
    assert_eq!(
        after_big.free_blocks, before_big.free_blocks,
        "间接块/数据块泄漏"
    );
    assert_eq!(
        after_big.free_nodes,
        before_big.free_nodes + 1,
        "inode 未回收"
    );
}
