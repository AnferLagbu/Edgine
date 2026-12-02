//! 幻影挂载行为回归 — V01-DLV-1
//!
//! 旧实现把 `ext2` / `exfat` 的 `mount(2)` 直接落到 `VfsManager::mount`:
//! 只写 `path/fs_type/used` 就返回 0, 既不打开设备也不绑定 `FileSystem` trait
//! object. 调用方看到挂载成功, 后续 `open` 却没有后端可用.
//!
//! 本测试在 host 侧无块设备的环境里挂载两种文件系统: 真实后端必须因
//! `fs_mount` 打不开设备而返回负错误码; 只有"只登记挂载点"的旧路径才会
//! 返回 0. 因此 `assert_ne!(rc, 0)` 是这条缺陷的行为锁.

#![deny(unsafe_code)]

use edgine::kernel::functions::fs::{init as fs_init, vfs_mount_safe};
use std::sync::Once;

static INIT: Once = Once::new();

fn ensure_fs_ready() {
    INIT.call_once(fs_init);
}

#[test]
fn ext2_and_exfat_mount_require_a_real_backend() {
    ensure_fs_ready();

    let ext2 = vfs_mount_safe("/mnt-ext2-probe", "ext2");
    assert_ne!(
        ext2, 0,
        "ext2 无设备时必须挂载失败; 返回 0 说明只登记了挂载点 (幻影挂载)"
    );

    let exfat = vfs_mount_safe("/mnt-exfat-probe", "exfat");
    assert_ne!(
        exfat, 0,
        "exfat 无设备时必须挂载失败; 返回 0 说明只登记了挂载点 (幻影挂载)"
    );
}
