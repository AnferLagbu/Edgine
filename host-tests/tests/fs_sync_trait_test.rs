//! P3-I-18: `FileSystem` trait 增加 `fs_sync`, `vfs_sync` 走 trait 分发
//!
//! 验证:
//! 1. `FileSystem` trait 增加 `fs_sync` 默认方法 (返回 Ok(()))
//! 2. EGFS override `fs_sync` (i32 `sync()` 包装)
//! 3. RamFS/DevFS 不必 override (继承默认实现)
//! 4. `vfs_sync` 不再是 `egfs_sync_internal` 直调
//! 5. `vfs_sync` 遍历 `VFS_MAX_MOUNTS` 挂载点
//! 6. 单元测试覆盖 `fs_sync` 默认实现语义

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

#[test]
fn trait_has_fs_sync_default() {
    // 阶段 4b: FileSystem trait 已随 VFS 完整下沉迁至 functions/fs/vfs_types.rs
    let src = read_src("src/kernel/functions/fs/vfs_types.rs");
    let required = [
        "fn fs_sync(&self) -> KernelResult<()>",
        "fn fs_sync(&self) -> crate::functions::fs::vfs_types::KernelResult<()>",
    ];
    assert!(
        required.iter().any(|s| src.contains(s)),
        "P3-I-18: FileSystem trait 必须有 `fn fs_sync(&self) -> KernelResult<()>` 默认方法"
    );
    // 必须有 `Ok(())` 默认实现
    let trait_block = src
        .split_once("pub trait FileSystem: Send + Sync")
        .map_or("", |(_, b)| b);
    assert!(
        trait_block.contains("Ok(())"),
        "P3-I-18: fs_sync 必须默认返回 Ok(())"
    );
}

#[test]
fn egfs_overrides_fs_sync() {
    // 拆分后 FileSystem impl 在 egfs_inode.rs (原在 egfs.rs)
    let src = read_src("src/kernel/functions/fs/egfs/core/egfs_inode.rs");
    let impl_block = src
        .rsplit_once("impl crate::functions::fs::FileSystem for EgfsService")
        .map_or("", |(_, b)| b);
    assert!(
        impl_block.contains("fn fs_sync("),
        "P3-I-18: EGFS impl 必须 override fs_sync"
    );
    assert!(
        impl_block.contains("self.sync()") || impl_block.contains(".sync()"),
        "P3-I-18: EGFS.fs_sync 必须调用底层 self.sync()"
    );
}

#[test]
fn ramfs_inherits_default() {
    // 阶段 4b: ramfs 实现已下沉 functions/fs/ramfs_core/mod.rs
    let src = read_src("src/kernel/functions/fs/ramfs/core/mod.rs");
    let impl_block = src
        .rsplit_once("impl FileSystem for RamFsFileSystem")
        .map_or("", |(_, b)| b);
    // RamFS 不应 override fs_sync (持久化为空)
    assert!(
        !impl_block.contains("fn fs_sync("),
        "P3-I-18: RamFS 不应 override fs_sync (无持久化)"
    );
}

#[test]
fn devfs_inherits_default() {
    // 阶段 4b: devfs 实现已下沉 functions/fs/devfs.rs
    let src = read_src("src/kernel/functions/fs/devfs.rs");
    let impl_block = src
        .rsplit_once("impl FileSystem for DevfsData")
        .map_or("", |(_, b)| b);
    assert!(
        !impl_block.contains("fn fs_sync("),
        "P3-I-18: DevFS 不应 override fs_sync (无持久化)"
    );
}

/// 取 `VfsManager::sync_mounted_filesystems` 的方法体 (`vfs_sync` 的实际实现).
fn sync_helper_body() -> String {
    let src = read_src("src/kernel/functions/fs/vfs_manager.rs");
    let marker = "pub fn sync_mounted_filesystems(&self) -> i32 {";
    let start = src
        .find(marker)
        .expect("sync_mounted_filesystems not found");
    let next_fn = src[start + marker.len()..]
        .find("\n    /// ")
        .map_or(src.len(), |o| start + marker.len() + o);
    src[start..next_fn].to_string()
}

#[test]
fn vfs_sync_uses_trait_dispatch() {
    // 阶段 4b: vfs_sync 委托 VfsManager::sync_mounted_filesystems; 该 helper
    // 遍历所有挂载命名空间的挂载表并按 trait object 分发 fs_sync.
    let src = read_src("src/kernel/functions/fs/vfs_mount.rs");
    let marker = "pub fn vfs_sync() -> i32 {";
    let start = src.find(marker).expect("vfs_sync not found");
    let next_fn = src[start..]
        .find("\npub extern \"C\" fn ")
        .map_or(src.len(), |o| start + o);
    let body = &src[start..next_fn];
    let code_lines: Vec<&str> = body
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect();
    let code_body = code_lines.join("\n");
    assert!(
        !code_body.contains("egfs_sync_internal()"),
        "P3-I-18: vfs_sync 不应再直调 egfs_sync_internal (允许注释提及历史)"
    );
    assert!(
        code_body.contains("VFS_MANAGER.sync_mounted_filesystems()"),
        "P3-I-18: vfs_sync 必须委托 VfsManager 同步 helper"
    );

    let helper = sync_helper_body();
    assert!(
        helper.contains("self.mount_tables.lock()"),
        "P3-I-18: 同步 helper 必须锁挂载命名空间表遍历"
    );
    assert!(
        helper.contains("for mount in &table.mounts") || helper.contains("table.mounts.iter()"),
        "P3-I-18: 同步 helper 必须遍历挂载表全部槽位"
    );
    assert!(
        helper.contains("fs.fs_sync()"),
        "P3-I-18: 同步 helper 必须通过 trait 的 fs_sync 分发 (E6-4 模式)"
    );
    assert!(
        helper.contains("mount.get_fs()"),
        "P3-I-18: 同步 helper 必须从 mount 取 trait object"
    );
}

#[test]
fn vfs_sync_continues_on_error() {
    // 单个 FS 失败不应该 return, 而应继续遍历. 检查 `last_err` 变量存在
    let helper = sync_helper_body();
    assert!(
        helper.contains("last_err"),
        "P3-I-18: vfs_sync 须有 last_err 累积, 单 FS 失败不中断"
    );
}

#[test]
fn no_naked_match_fs_type_in_vfs_sync() {
    // 验证: 没有 match FsType / match fs_type 这类写死分支
    let helper = sync_helper_body();
    assert!(
        !helper.contains("match fs_type") && !helper.contains("match FsType::"),
        "P3-I-18: vfs_sync 内部不应再 match fs_type (应走 trait object)"
    );
}

#[test]
fn trait_object_method_signature() {
    // 阶段 4b: FileSystem trait 已随 VFS 完整下沉迁至 functions/fs/vfs_types.rs
    let src = read_src("src/kernel/functions/fs/vfs_types.rs");
    // 简化版: 验证 trait 块里有 fs_sync + KernelResult<()> 两关键词同时出现
    let trait_block = src
        .split_once("pub trait FileSystem: Send + Sync")
        .map_or("", |(_, b)| b);
    let has_full_sig = trait_block.contains("fn fs_sync(&self) -> KernelResult<()>")
        || trait_block
            .contains("fn fs_sync(&self) -> crate::functions::fs::vfs_types::KernelResult<()>");
    assert!(
        has_full_sig,
        "P3-I-18: fs_sync 签名必须符合 (KernelResult<()>)"
    );
}

#[test]
fn egfs_sync_returns_ioerror_on_nonzero() {
    // 拆分后 FileSystem impl 在 egfs_inode.rs
    let src = read_src("src/kernel/functions/fs/egfs/core/egfs_inode.rs");
    let impl_block = src
        .rsplit_once("impl crate::functions::fs::FileSystem for EgfsService")
        .map_or("", |(_, b)| b);
    // r == 0 → Ok(()); != 0 → Err(Io)
    let sync_block = impl_block.split_once("fn fs_sync(").map_or("", |(_, b)| b);
    assert!(
        sync_block.contains("KernelError::Io") || sync_block.contains("IoError"),
        "P3-I-18: EGFS.fs_sync 非零返回必须映射为 KernelError::Io"
    );
}
