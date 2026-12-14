//! procfs VFS 适配层集成测试（PF-1）
//!
//! 只覆盖静态根、静态文件、目录游标与只读错误面；完整 20 节点静态树、
//! `/sys` 子项与真实性修正见 `procfs_vfs_pf2_test.rs`；`/proc/<pid>`（PF-3）
//! 与权限门（PF-4）不在本文件。

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{
    FileSystem, Inode, KernelError, SubjectId, VfsFileType, VfsOpenFlags, VfsSeekWhence,
};

/// 以只读方式打开节点
fn open(fs: &ProcFs, path: &str) -> std::sync::Arc<dyn Inode> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .expect("只读打开应成功")
}

#[test]
fn procfs_mount_reads_static_version_by_offset() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok(), "首次挂载应成功");
    assert!(fs.fs_mount("/proc").is_ok(), "重复挂载应幂等");

    let inode = open(&fs, "version");
    assert_eq!(inode.node_id(), 19);
    assert!(!inode.is_dir());

    let mut first = [0u8; 8];
    assert_eq!(inode.read(0, &mut first, 0).unwrap(), 8);
    assert_eq!(&first, b"Edgine v");

    let mut second = [0u8; 8];
    assert_eq!(inode.read(8, &mut second, 0).unwrap(), 8);
    let mut joined = Vec::new();
    joined.extend_from_slice(&first);
    joined.extend_from_slice(&second);
    assert!(
        joined.starts_with(b"Edgine version"),
        "按 offset 读取应连续，实际 {:?}",
        String::from_utf8_lossy(&joined)
    );

    let stat = inode.stat(0).unwrap();
    assert_eq!(stat.mode, 0o100_444);
    assert_eq!(stat.file_type, VfsFileType::File.as_u8());
    assert_eq!(stat.node_id, 19);
    assert_eq!(stat.size, 0, "动态内容不伪造长度");
}

#[test]
fn procfs_root_readdir_reports_fixed_inode_numbers() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let root = open(&fs, "/");
    assert!(root.is_dir());

    let mut entries = Vec::new();
    let mut offset = 0u64;
    loop {
        let (name, file_type, node_id, next) = root.readdir(offset).unwrap();
        if next == 0 {
            break;
        }
        entries.push((name, file_type, node_id));
        offset = next;
        assert!(entries.len() <= 32, "目录游标不得死循环");
    }

    assert_eq!(
        entries.len(),
        13,
        "根下应为 2 个目录 + 10 个静态文件 + self 链接"
    );
    assert_eq!(entries[0], ("sys".to_string(), VfsFileType::Dir, 2));
    assert_eq!(entries[1], ("fs".to_string(), VfsFileType::Dir, 3));
    assert_eq!(entries[2], ("current".to_string(), VfsFileType::File, 16));
    assert_eq!(entries[9], ("slabinfo".to_string(), VfsFileType::File, 23));
    assert_eq!(entries[10], ("self".to_string(), VfsFileType::Symlink, 35));
    assert_eq!(
        entries[11],
        ("filesystems".to_string(), VfsFileType::File, 36)
    );
    assert_eq!(entries[12], ("cmdline".to_string(), VfsFileType::File, 37));

    let sys = open(&fs, "sys");
    let (name, file_type, node_id, next) = sys.readdir(0).unwrap();
    assert_eq!(name, "klog");
    assert_eq!(file_type, VfsFileType::Dir);
    assert_eq!(node_id, 4);
    assert_eq!(next, 1, "/sys 下第一个子项是 klog 目录");
}

#[test]
fn procfs_is_read_only_and_closed_by_default() {
    let fs = ProcFs::new();
    let unopened = fs
        .fs_open("version", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .err()
        .expect("未挂载必须失败");
    assert_eq!(unopened, KernelError::NotInitialized);

    assert!(fs.fs_mount("/proc").is_ok());

    let file_write = fs
        .fs_open("version", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .err()
        .expect("静态文件不可写");
    assert_eq!(file_write, KernelError::ReadOnlyFilesystem);

    let dir_write = fs
        .fs_open("sys", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .err()
        .expect("目录不可写");
    assert_eq!(dir_write, KernelError::IsDirectory);

    let missing = fs
        .fs_open("missing", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .err()
        .expect("未知路径必须失败");
    assert_eq!(missing, KernelError::FileNotFound);

    let inode = open(&fs, "version");
    let mut empty = [];
    assert_eq!(
        inode.read(0, &mut empty, 0).unwrap(),
        0,
        "零长度读取不得 panic"
    );
    assert_eq!(
        inode.write(0, b"x", 0).unwrap_err(),
        KernelError::Io,
        "无写后端必须返回 EIO，不能报只读挂载 EROFS"
    );
    assert_eq!(inode.readdir(0).unwrap_err(), KernelError::NotADirectory);
    assert_eq!(
        inode.seek(0, VfsSeekWhence::End, 0).unwrap_err(),
        KernelError::NotSupported
    );
}
