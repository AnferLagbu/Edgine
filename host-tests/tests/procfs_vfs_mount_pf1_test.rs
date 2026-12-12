//! procfs 真实 VFS 挂载链测试（PF-1）
//!
//! 与 `procfs_vfs_pf1_test.rs` 的区别：本文件走 `fs::init` → 注册表 →
//! `vfs_mount_safe` → `VFS_MANAGER.resolve_mount_fs` 的生产路径，钉住
//! “`mount("procfs")` 返回 0 且挂载点绑定到真实 trait object”。
//!
//! 不在此处用 `vfs_open_safe`：host 侧没有当前进程 fd 表，`publish_opened_inode`
//! 会按 fd 表满 fail-closed；用户态 `open("/proc/version")` 的完整证据由 PF-5
//! 的 QEMU 探针提供。

use edgine::kernel::functions::fs::{self, VFS_MANAGER, VfsOpenFlags};

#[test]
fn mount_procfs_through_vfs_binds_real_filesystem() {
    fs::init();
    VFS_MANAGER.init();

    assert_eq!(
        fs::vfs_mount_safe("/proc", "procfs"),
        0,
        "mount(\"procfs\") 必须成功"
    );
    assert!(
        VFS_MANAGER.is_mount_point("/proc"),
        "挂载成功后 /proc 必须是挂载点"
    );

    let (mount_idx, fs_type, fs) = VFS_MANAGER
        .resolve_mount_fs("/proc/version")
        .expect("/proc/version 必须归并到 /proc 挂载");
    assert_eq!(fs_type, fs::FsType::ProcFs, "记账类型必须是 ProcFs");
    let fs = fs.expect("挂载点必须绑定 trait object，不能只写挂载表");
    assert_eq!(
        VFS_MANAGER.get_relative_path("/proc/version", mount_idx),
        "version",
        "VFS 相对路径必须无前导斜杠"
    );

    let inode = fs
        .fs_open(
            "version",
            VfsOpenFlags::RDONLY.bits(),
            fs::SubjectId::new(0),
        )
        .expect("挂载后的 version 必须可打开");
    let mut buf = [0u8; 64];
    let n = inode.read(0, &mut buf, 0).expect("version 必须可读");
    let text = core::str::from_utf8(&buf[..n]).expect("version 应为 UTF-8");
    assert!(
        text.starts_with("Edgine version"),
        "version 内容不符合预期: {text:?}"
    );

    assert_eq!(
        fs.fs_stat("version", fs::SubjectId::new(0))
            .expect("version 必须可 stat")
            .node_id,
        19,
        "d_ino / node_id 必须沿用 PF-0 固定节点号"
    );
    assert_eq!(
        fs.fs_open(
            "version",
            VfsOpenFlags::WRONLY.bits(),
            fs::SubjectId::new(0)
        )
        .err(),
        Some(fs::KernelError::ReadOnlyFilesystem),
        "写打开必须返回 EROFS"
    );
}
