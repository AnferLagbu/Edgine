//! procfs VFS 适配层集成测试（PF-10）
//!
//! 覆盖 `/proc/filesystems`：节点身份、只读权限、内容来自运行时 `FsRegistry`、
//! `nodev` 标记由 `FsType` 判定。这里只初始化 FS 注册表，不挂载其他后端；
//! 期望清单按 `install_filesystem_registry` 的注册顺序逐行钉死，避免用
//! `contains("\tegfs")` 把 `nodev\tegfs` 误判成非 nodev。

use std::sync::Arc;

use edgine::kernel::functions::fs::init as fs_init;
use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, SubjectId, VfsFileType, VfsOpenFlags};

/// 以只读方式打开节点
fn open(fs: &ProcFs, path: &str) -> Arc<dyn Inode> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .expect("只读打开应成功")
}

/// 按 offset 连续读取到文件末尾
fn read_text(fs: &ProcFs, path: &str) -> String {
    let inode = open(fs, path);
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut buf = [0u8; 4096];
        let n = inode.read(offset, &mut buf, 0).expect("读取应成功");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        offset += n as u64;
        assert!(out.len() <= 64 * 1024, "单节点读取超过 64 KiB 上限");
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn procfs_filesystems_lists_real_registry_with_nodev_flags() {
    fs_init();
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let inode = open(&fs, "filesystems");
    assert_eq!(inode.node_id(), 36);
    assert!(!inode.is_dir());
    let stat = inode.stat(0).unwrap();
    assert_eq!(stat.mode, 0o100_444);
    assert_eq!(stat.file_type, VfsFileType::File.as_u8());
    assert_eq!(stat.size, 0, "动态内容不伪造长度");

    let text = read_text(&fs, "filesystems");
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        vec![
            "nodev\tramfs",
            "\tegfs",
            "nodev\tdevfs",
            "nodev\ttmpfs",
            "nodev\toverlay",
            "\text2",
            "\texfat",
            "nodev\tprocfs",
            "nodev\tcgroupfs",
            "nodev\tbpffs",
        ],
        "注册顺序与 nodev 判定必须与真实注册表一致，实际 {text:?}"
    );
}
