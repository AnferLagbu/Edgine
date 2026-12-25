//! 直根启动严格边界回归锁: 内核 boot 不安装空盘, 只挂载已安装 EGFS.
//!
//! 锁定三处不可退化的语义:
//! 1. `boot.rs` 走 `egfs.init_existing_only()`; 有盘无有效根时打印
//!    `no valid installed root; disks untouched` 并回落 ramfs 救援.
//! 2. `init_existing_only` 以 `allow_format=false` 进入初始化; 严格分支不注册
//!    真实磁盘 vdev/不调用格式化路径, 改挂零容量内存 vdev 保持内存模式.
//! 3. `load_init_from_egfs_root` 只装载已安装盘上的 init; 函数体不得再出现
//!    boot-module cpio 解包、`vfs_sync` 或 `/init` 回读安装逻辑.
//! 4. 进程级挂载命名空间接线: `unshare` / `clone(CLONE_NEWNS)` / `setns` 均通知 VFS.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

fn extract_between<'a>(src: &'a str, start_marker: &str, end_marker: &str) -> &'a str {
    let start = src
        .find(start_marker)
        .unwrap_or_else(|| panic!("未找到起点标记 {start_marker:?}"));
    let rest = &src[start..];
    let end = rest
        .find(end_marker)
        .unwrap_or_else(|| panic!("未找到终点标记 {end_marker:?}"));
    &rest[..end]
}

#[test]
fn boot_uses_strict_existing_only_entry_and_blank_disk_rescue_log() {
    let lib = read_src("src/kernel/boot.rs");
    assert!(
        lib.contains("egfs.init_existing_only();"),
        "boot.rs 必须改用严格入口 init_existing_only (禁止 boot 期初始化写盘)"
    );
    assert!(
        !lib.contains("egfs.init();"),
        "boot.rs 不得再调用旧 auto-format 入口 egfs.init()"
    );
    assert!(
        lib.contains("no valid installed root; disks untouched"),
        "有盘无有效 uberblock 时必须打印 disks untouched 救援日志"
    );
    assert!(
        lib.contains("if !egfs.drives_discovered().is_empty()"),
        "boot.rs 必须区分无盘与有盘无有效根两种内存模式日志"
    );
}

#[test]
fn strict_init_branch_does_not_touch_real_disk_or_format() {
    let svc = read_src("src/kernel/functions/fs/egfs/adapter/egfs_service.rs");
    assert!(
        svc.contains("pub fn init_existing_only(&self)")
            && svc.contains("self.init_with_policy(false)"),
        "EgfsService 必须提供 init_existing_only -> init_with_policy(false)"
    );
    assert!(
        svc.contains("pub fn init(&self)") && svc.contains("self.init_with_policy(true)"),
        "旧 init() 入口需显式保留 auto 策略, 与严格启动入口区分"
    );
    let strict = extract_between(
        &svc,
        "if !mounted_any && !allow_format {",
        "} else {\n                // 恢复到 primary drive",
    );
    assert!(
        strict.contains("leaving disks untouched (installer required)"),
        "严格分支必须给出空盘未写盘日志"
    );
    assert!(
        strict.contains("MemBlockDevice::new(0)"),
        "严格分支必须挂零容量内存 vdev, 不得把真实磁盘注册进 SPA"
    );
    assert!(
        !strict.contains("format_drive") && !strict.contains("format_on_device"),
        "严格分支不得调用任何格式化路径"
    );
    assert!(
        !strict.contains("KernelBlockDevice::new"),
        "严格分支不得绑定真实块设备"
    );
}

#[test]
fn egfs_root_loader_only_loads_installed_init() {
    let init = read_src("src/kernel/functions/init.rs");
    let body = extract_between(
        &init,
        "fn load_init_from_egfs_root(init_path: &str)",
        "/// 从已解包的根装载一个 ELF",
    );
    assert!(
        body.contains("EGFS root missing /init (kernel install disabled; run installer)"),
        "已挂载 EGFS 根缺 init 时必须明确失败并指向安装器"
    );
    assert!(
        body.contains("EGFS root present (installed root)"),
        "已安装根成功装载前必须打印 installed root 标记"
    );
    assert!(
        body.contains("load_init_elf_with_fallback(init_path)"),
        "已安装根必须经正常 ELF 装载路径启动"
    );
    assert!(
        !body.contains("unpack_boot_initramfs"),
        "EGFS 直根路径不得再解包 boot-module cpio"
    );
    assert!(
        !body.contains("vfs_sync()"),
        "EGFS 直根路径不再执行安装后 sync"
    );
    assert!(
        !body.contains("read_file_kernel"),
        "EGFS 直根路径不再做安装回读验证"
    );
}

#[test]
fn mount_namespace_syscalls_notify_vfs_tables() {
    let unshare = read_src("src/kernel/functions/proc/namespace.rs");
    assert!(
        unshare.contains("clone_mount_namespace") && unshare.contains("ensure_mount_namespace"),
        "unshare/setns 路径必须同步 VFS 挂载命名空间表"
    );
    let clone = read_src("src/kernel/functions/proc/clone.rs");
    assert!(
        clone.contains("clone_mount_namespace"),
        "clone(CLONE_NEWNS) 必须克隆 VFS 挂载表"
    );
    let vfs = read_src("src/kernel/functions/fs/vfs_manager.rs");
    for marker in [
        "struct MountNamespaceTable",
        "mount_tables: Mutex<Vec<MountNamespaceTable>>",
        "pub fn clone_mount_namespace",
        "pub fn ensure_mount_namespace",
        "pub fn sync_mounted_filesystems",
        "pub fn current_mounts",
    ] {
        assert!(
            vfs.contains(marker),
            "VfsManager 缺少按命名空间管理挂载表所需成员: {marker}"
        );
    }
    assert!(
        unshare.contains("NsType::Mount"),
        "setns 仅对 Mount 命名空间切换同步 VFS 表"
    );
}
