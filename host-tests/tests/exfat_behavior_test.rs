//! exFAT 宿主行为测试: 通过 RAM 盘挂载最小 exFAT 镜像, 验证只读语义.
//!
//! 覆盖流扩展首簇/DataLength、EOF 截断、跨偏移读取、空文件、子目录、
//! 时间戳与 seek End, 以及写路径诚实返回 `ReadOnlyFilesystem`.

use std::sync::{Arc, Mutex as StdMutex};

use edgine::kernel::functions::fs::exfat::mount::ExfatFileSystem;
use edgine::kernel::functions::fs::{
    FileSystem, KernelError, SubjectId, VfsDirEntry, VfsFileType, VfsSeekWhence,
};
use edgine::kernel::privileged::egdf::{BlockDevice, EGDF_DEVICES, egdf_register_block_dev};
use edgine::kernel::privileged::error::KernelError as FwError;

const IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/exfat_test.img"));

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

#[test]
fn exfat_read_only_semantics_and_eof_clamp() {
    EGDF_DEVICES.lock().clear();
    let disk = RamDisk::from_image(IMAGE);
    let idx = egdf_register_block_dev("exfat_test_disk", Some(0), None, Box::leak(Box::new(disk)));
    assert_eq!(idx, 0);

    let fs = ExfatFileSystem;
    fs.fs_mount("/").expect("挂载 exFAT 夹具失败");
    let subject = SubjectId::new(0);

    // 根目录/元数据: 文件大小来自流扩展 DataLength, 时间戳按 UTC 解码.
    let root = fs.fs_stat("/", subject).expect("stat 根目录失败");
    assert_eq!(root.file_type, VfsFileType::Dir.as_u8());
    let hello_stat = fs
        .fs_stat("/HELLO.TXT", subject)
        .expect("stat HELLO.TXT 失败");
    assert_eq!(hello_stat.size, 11);
    assert_eq!(hello_stat.mtime, 315_532_800, "1980-01-01 00:00:00 UTC");
    assert_eq!(hello_stat.ctime, 315_532_800);
    assert_eq!(hello_stat.file_type, VfsFileType::File.as_u8());

    // 读取必须按 11 字节 EOF 截断, 不得把簇尾 0xAA 垃圾读出来.
    let hello = fs
        .fs_open("/HELLO.TXT", 0, subject)
        .expect("open HELLO.TXT 失败");
    let mut full = vec![0u8; 512];
    assert_eq!(hello.read(0, &mut full, 0).expect("整文件读失败"), 11);
    assert_eq!(&full[..11], b"hello exfat");
    let mut offset_read = vec![0u8; 64];
    assert_eq!(hello.read(5, &mut offset_read, 0).expect("偏移读失败"), 6);
    assert_eq!(&offset_read[..6], b" exfat");
    assert_eq!(hello.read(11, &mut offset_read, 0).expect("EOF 读失败"), 0);
    assert_eq!(
        hello.read(5000, &mut offset_read, 0).expect("越界读失败"),
        0
    );

    // seek End 基于真实文件大小, 负偏移不得回绕成无符号大数.
    assert_eq!(hello.seek(0, VfsSeekWhence::End, 0).unwrap(), 11);
    assert_eq!(hello.seek(-3, VfsSeekWhence::End, 0).unwrap(), 8);
    assert!(matches!(
        hello.seek(-20, VfsSeekWhence::End, 0),
        Err(KernelError::InvalidArgument)
    ));

    // 空文件: 大小 0, 首簇 0 时读取直接返回 0.
    let empty_stat = fs.fs_stat("/EMPTY", subject).expect("stat EMPTY 失败");
    assert_eq!(empty_stat.size, 0);
    let empty = fs.fs_open("/EMPTY", 0, subject).expect("open EMPTY 失败");
    assert_eq!(empty.read(0, &mut offset_read, 0).expect("空文件读失败"), 0);

    // 子目录遍历与嵌套文件读取.
    let sub = fs.fs_open("/SUB", 0, subject).expect("open SUB 失败");
    assert!(sub.is_dir());
    let mut dir_entry = VfsDirEntry::new();
    assert!(
        fs.fs_readdir(4, 0, &mut dir_entry)
            .expect("readdir SUB 失败")
    );
    assert_eq!(dir_entry.get_name(), "INNER.TXT");
    let inner = fs
        .fs_open("/SUB/INNER.TXT", 0, subject)
        .expect("open INNER.TXT 失败");
    let mut inner_buf = vec![0x55u8; 32];
    assert_eq!(
        inner.read(0, &mut inner_buf, 0).expect("读 INNER.TXT 失败"),
        5
    );
    assert_eq!(&inner_buf[..5], b"inner");
    assert_eq!(inner_buf[5], 0x55, "不得越过 DataLength 写入缓冲区");

    // 写路径诚实拒绝, 不得静默改裸簇或伪装 chmod 成功.
    assert!(matches!(
        hello.write(0, b"x", 0),
        Err(KernelError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        fs.fs_write(3, 0, b"x", subject),
        Err(KernelError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        fs.fs_chmod("/HELLO.TXT", 0o600, subject),
        Err(KernelError::ReadOnlyFilesystem)
    ));
    assert!(matches!(
        fs.fs_mkdir("/NEW", subject),
        Err(KernelError::ReadOnlyFilesystem)
    ));
}
