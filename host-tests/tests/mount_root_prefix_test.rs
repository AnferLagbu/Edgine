//! 挂载点根前缀回归锁: `mount` / `umount2` 的 target 必须按**真实路径**落表.
//!
//! 挂载表 (`VfsManager`) 按真实路径登记并按真实路径最长前缀匹配, 而用户路径要
//! 经 `chroot` / `pivot_root` 的根前缀才落到真实路径. 若 mount/umount 直接登记
//! 视图字面路径, 切根后会出现「挂载成功却不可见」: 用户 `/dev` 解析成
//! `/disk/dev`, 永远命中不到登记为 `/dev` 的挂载点. 本文件以真实 VFS 钉住三件事:
//!
//! - 切根后挂载 `/dev` 必须登记到 `/disk/dev`, 且不残留 `/dev` 字面挂载点;
//! - `/disk/dev/tty` 必须归并到 `DevFS` 挂载并得到相对路径 `tty`;
//! - `umount2("/dev")` 必须同样解析到 `/disk/dev` 并真正摘除该挂载.
//!
//! 负控制: 去掉 `vfs_mount_internal` / `vfs_umount_internal` 的根前缀解析,
//! 第一、三条用例即在缺陷态真红 (挂载点落在 `/dev`, `/disk/dev` 判否).

use std::sync::Mutex;

use edgine::kernel::functions::fs::egfs::entry::get_egfs;
use edgine::kernel::functions::fs::{self, VFS_MANAGER, ramfs_core};

/// 全局 FS 互斥 (挂载表/根前缀是本测试二进制内的共享状态).
static GLOBAL: Mutex<()> = Mutex::new(());

/// 挂 ramfs 引导根 + EGFS 内存模式 `/disk` (与 `pivot_root` 测试同一拓扑).
fn mount_boot_root_and_disk() {
    fs::init();
    ramfs_core::init();
    VFS_MANAGER.init();
    assert_eq!(fs::vfs_mount_safe("/", "ramfs"), 0, "引导根必须挂上 ramfs");
    get_egfs().init();
    assert_eq!(
        fs::vfs_mount_safe("/disk", "egfs"),
        0,
        "EGFS 必须挂到非根挂载点 /disk"
    );
}

/// headline: 切根后 mount 目标解析到真实路径, 挂载点对用户视图可见.
#[test]
fn mount_target_resolves_through_root_prefix() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    mount_boot_root_and_disk();

    // 等价 pivot_root 之后的视图根: 用户 "/x" 的真实路径是 "/disk/x".
    VFS_MANAGER.set_root("/disk");
    assert_eq!(
        fs::vfs_mount_safe("/dev", "devfs"),
        0,
        "切根后挂载 devfs 应成功"
    );

    assert!(
        VFS_MANAGER.is_mount_point("/disk/dev"),
        "挂载点必须按真实路径登记 (切根后视图 /dev = /disk/dev)"
    );
    assert!(
        !VFS_MANAGER.is_mount_point("/dev"),
        "不得残留视图字面路径挂载点 (它永远不会被命中)"
    );

    let (idx, fs_type, fs) = VFS_MANAGER
        .resolve_mount_fs("/disk/dev/tty")
        .expect("挂载后的 /disk/dev/tty 必须归并到某个挂载");
    assert_eq!(fs_type, fs::FsType::DevFs, "归并到的必须是 DevFS");
    assert!(fs.is_some(), "DevFS 挂载必须带 trait object");
    assert_eq!(
        VFS_MANAGER.get_relative_path("/disk/dev/tty", idx),
        "tty",
        "DevFS 内相对路径应为 tty"
    );
}

/// umount2 目标同样按真实路径解析: 传视图 `/dev`, 摘的是 `/disk/dev`.
#[test]
fn umount_target_resolves_through_root_prefix() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    mount_boot_root_and_disk();
    VFS_MANAGER.set_root("/disk");
    assert_eq!(fs::vfs_mount_safe("/dev", "devfs"), 0);
    assert!(VFS_MANAGER.is_mount_point("/disk/dev"));

    let rc = fs::vfs_umount(c"/dev".as_ptr().cast::<u8>(), 0);
    assert_eq!(rc, 0, "切根后 umount2(\"/dev\") 应摘除真实挂载点");
    assert!(
        !VFS_MANAGER.is_mount_point("/disk/dev"),
        "umount 后真实挂载点必须消失"
    );

    let rc_again = fs::vfs_umount(c"/dev".as_ptr().cast::<u8>(), 0);
    assert_eq!(rc_again, -2, "重复 umount 必须返回 ENOENT, 不得假成功");
}
