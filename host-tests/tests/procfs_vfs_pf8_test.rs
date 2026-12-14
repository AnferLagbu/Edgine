//! procfs errno 对齐测试（PF-8）
//!
//! Linux procfs 对“没有写后端的节点”返回 `EIO`；修改 mode/属主返回
//! `EPERM`。本文件锁住这两个错误面，避免再把“未实现”报成只读挂载
//! `EROFS`，也避免属性修改静默成功。

use std::sync::Arc;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, KernelError, SubjectId, VfsOpenFlags};

/// 以只读方式打开节点
fn open(fs: &ProcFs, path: &str) -> Arc<dyn Inode> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .expect("只读打开应成功")
}

/// 挂载并返回 procfs 实例
fn mount() -> ProcFs {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok(), "首次挂载应成功");
    fs
}

#[test]
fn pf8_no_write_handler_returns_eio() {
    let fs = mount();

    // 只读文件：Inode 写与 truncate 都没有后端.
    let version = open(&fs, "version");
    assert_eq!(
        version.write(0, b"x", 0).unwrap_err(),
        KernelError::Io,
        "只读文件写入必须返回 EIO"
    );
    assert_eq!(
        version.truncate(0, 0).unwrap_err(),
        KernelError::Io,
        "只读文件 truncate 必须返回 EIO"
    );

    // 可写文件只有整段写入后端，没有 truncate 后端.
    let hostname = open(&fs, "sys/kernel/hostname");
    assert_eq!(
        hostname.truncate(0, 0).unwrap_err(),
        KernelError::Io,
        "可写节点没有 truncate 后端，也应返回 EIO"
    );

    // 目录 truncate 先报 EISDIR，不能折叠成 EIO.
    let dir = open(&fs, "sys");
    assert_eq!(dir.truncate(0, 0).unwrap_err(), KernelError::IsDirectory);

    // 句柄级 FileSystem 入口没有 inode 可分发，同样按无写后端返回 EIO.
    assert_eq!(
        fs.fs_write(0, 0, b"x", SubjectId::new(0)).unwrap_err(),
        KernelError::Io
    );
    assert_eq!(
        fs.fs_truncate(0, 0, SubjectId::new(0)).unwrap_err(),
        KernelError::Io
    );
}

#[test]
fn pf8_chmod_chown_return_eperm() {
    let fs = mount();

    // 只读节点与可写节点都不允许改 mode/属主；目录同样不允许.
    for path in ["version", "sys/kernel/hostname", "sys"] {
        let inode = open(&fs, path);
        assert_eq!(
            inode.chmod(0o644, 0).unwrap_err(),
            KernelError::PermissionDenied,
            "{path} chmod 应返回 EPERM"
        );
        assert_eq!(
            inode.chown(1, 1, 0).unwrap_err(),
            KernelError::PermissionDenied,
            "{path} chown 应返回 EPERM"
        );
        assert_eq!(
            fs.fs_chmod(path, 0o644, SubjectId::new(0)).unwrap_err(),
            KernelError::PermissionDenied,
            "{path} fs_chmod 应返回 EPERM"
        );
        assert_eq!(
            fs.fs_chown(
                path,
                SubjectId::new(1),
                SubjectId::new(1),
                SubjectId::new(0)
            )
            .unwrap_err(),
            KernelError::PermissionDenied,
            "{path} fs_chown 应返回 EPERM"
        );
    }
}
