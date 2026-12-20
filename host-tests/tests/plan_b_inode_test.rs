//! Plan B Inode trait + `OpenFile` + per-process `FdTable` 契约测试
//!
//! 验证 Plan B 架构变更的静态契约:
//! 1. Inode trait 定义在 functions/fs/inode.rs
//! 2. `OpenFile` 持有 Arc<dyn File> (fd 阶段 2 对象模型: File 统一接口,
//!    `Inode` 经 `RegularFile` 适配 + `as_inode()` 桥接)
//! 3. per-process `FdTable` 定义在 `privileged/proc/fd_table.rs`, 仅存 `handle_id` (u32)
//! 4. `FileSystem::fs_open` 返回 Arc<dyn Inode> (非 `FsOpenResult`)
//! 5. 7 个 FS 均有原生 Inode 实现 (非 `LegacyInode`)

use std::fs;

fn read_file(relative_path: &str) -> String {
    let path = format!(
        "{}/../src/kernel/{}",
        env!("CARGO_MANIFEST_DIR"),
        relative_path
    );
    fs::read_to_string(&path).unwrap_or_else(|_| panic!("read {relative_path}"))
}

// ============================================================================
// 1. Inode trait 定义
// ============================================================================

#[test]
fn inode_trait_defined_in_functions() {
    // 阶段 4b: Inode trait 已随 VFS 完整下沉迁至 functions/fs/inode.rs
    let src = read_file("functions/fs/inode.rs");
    assert!(
        src.contains("pub trait Inode: Send + Sync"),
        "Inode trait 必须定义在 functions/fs/inode.rs"
    );
    assert!(
        src.contains("fn read(&self, offset: u64, buf: &mut [u8], pwm: u64)"),
        "Inode::read 必须接收 offset 参数"
    );
    assert!(
        src.contains("fn write(&self, offset: u64, buf: &[u8], pwm: u64)"),
        "Inode::write 必须接收 offset 参数"
    );
    assert!(
        src.contains("fn stat(&self, pwm: u64)"),
        "Inode::stat 必须存在"
    );
    assert!(
        src.contains("fn node_id(&self) -> u32"),
        "Inode::node_id 必须存在"
    );
    assert!(
        src.contains("fn mount_idx(&self) -> u32"),
        "Inode::mount_idx 必须存在"
    );
}

#[test]
fn inode_trait_deny_unsafe() {
    // 阶段 4b: Inode trait 与具象实现均下沉 functions, 由 deny(unsafe_code) 保证 0 unsafe
    let src = read_file("functions/fs/inode.rs");
    assert!(
        src.contains("pub trait Inode: Send + Sync"),
        "functions/fs/inode.rs 必须定义 Inode trait"
    );
    assert!(
        src.contains("#![deny(unsafe_code)]"),
        "functions/fs/inode.rs 必须 #![deny(unsafe_code)]"
    );
    assert!(
        !src.contains("unsafe {"),
        "functions/fs/inode.rs 不应含实际 unsafe 块"
    );
}

// ============================================================================
// 2. OpenFile 持有 Arc<dyn File> (fd 阶段 2 解耦)
// ============================================================================

#[test]
fn open_file_uses_arc_dyn_file() {
    // fd 阶段 2: OpenFile 不再直接持有 Inode, 改持统一 File 对象;
    // Inode 经 RegularFile 适配, 目录/元数据操作走 as_inode() 桥接.
    let src = read_file("functions/fs/vfs_types.rs");
    assert!(
        src.contains("file: Arc<dyn File>"),
        "OpenFile 必须持有 Arc<dyn File>"
    );
    assert!(
        !src.contains("\n    inode: Arc<dyn Inode>"),
        "OpenFile 不应再直接持有 Arc<dyn Inode> 字段"
    );
    // 不应有 inode_id 字段
    assert!(
        !src.contains("pub inode_id: u32"),
        "OpenFile 不应有 inode_id 字段"
    );
    assert!(
        src.contains("pub fn file(&self) -> &dyn File"),
        "OpenFile 必须提供 file() 对象访问器"
    );
    assert!(
        src.contains("pub fn as_inode(&self) -> Option<&dyn Inode>"),
        "OpenFile 必须提供 as_inode() 桥接 (非文件对象返回 None)"
    );
}

#[test]
fn open_file_has_debug_impl() {
    // 阶段 4b: OpenFile 定义已随 VFS 完整下沉迁至 functions/fs/vfs_types.rs
    let src = read_file("functions/fs/vfs_types.rs");
    assert!(
        src.contains("impl core::fmt::Debug for OpenFile"),
        "OpenFile 必须实现 Debug"
    );
}

// ============================================================================
// 3. per-process FdTable 契约 (B-9.5: 原 ProcessFdTable 由 privileged/proc/fd_table.rs 承接)
// ============================================================================

#[test]
fn process_fd_table_stores_handle_ids() {
    // B-9.5: per-process fd 表仅存指向全局 OpenFile 的 handle_id (u32), 不持有 Arc<OpenFile>;
    // 以定长数组承载 (MAX_FDS_PER_PROCESS), u32::MAX 表示空闲槽位.
    let src = read_file("privileged/proc/fd_table.rs");
    assert!(
        src.contains("[u32; MAX_FDS_PER_PROCESS]"),
        "FdTable 必须以 u32 handle_id 定长数组承载"
    );
    assert!(
        !src.contains("Arc<OpenFile>"),
        "FdTable 不应持有 Arc<OpenFile> (offset/flags 归 OpenFile)"
    );
    assert!(
        src.contains("u32::MAX"),
        "FdTable 必须以 u32::MAX 表示空闲槽位"
    );
}

#[test]
fn process_fd_table_exposes_handle_lookup() {
    let src = read_file("privileged/proc/fd_table.rs");
    assert!(
        src.contains("pub fn get_handle_id"),
        "FdTable 必须提供 get_handle_id (fd → handle_id)"
    );
    assert!(src.contains("pub fn alloc_fd"), "FdTable 必须提供 alloc_fd");
    assert!(src.contains("pub fn close_fd"), "FdTable 必须提供 close_fd");
}

#[test]
fn process_fd_table_alloc_is_first_fit() {
    let src = read_file("privileged/proc/fd_table.rs");
    // first-fit: 从 FIRST_USER_FD (3, 保留 0/1/2 标准流) 起线性扫描首个空闲槽位
    assert!(
        src.contains("for i in FIRST_USER_FD..MAX_FDS_PER_PROCESS"),
        "alloc_fd 必须 first-fit 线性扫描"
    );
}

#[test]
fn process_fd_table_deny_unsafe() {
    let src = read_file("privileged/proc/fd_table.rs");
    assert!(
        src.contains("#![deny(unsafe_code)]"),
        "privileged/proc/fd_table.rs 必须 #![deny(unsafe_code)]"
    );
}

// ============================================================================
// 4. FileSystem::fs_open 返回 Arc<dyn Inode>
// ============================================================================

#[test]
fn filesystem_fs_open_returns_arc_inode() {
    // 阶段 4b: FileSystem trait 已随 VFS 完整下沉迁至 functions/fs/vfs_types.rs
    let src = read_file("functions/fs/vfs_types.rs");
    // T-3: 形参已载体中立化 (pwm: u64 -> SubjectId); 按去空白文本比对,
    // 避免 rustfmt 折行导致源码契约误报. 返回类型仍必须是 Arc<dyn Inode>.
    let compact: String = src.split_whitespace().collect();
    assert!(
        compact.contains("fnfs_open(&self,rel_path:&str,flags:u32,subject:SubjectId,"),
        "FileSystem::fs_open 形参必须为 (rel_path, flags, SubjectId)"
    );
    assert!(
        src.contains("KernelResult<Arc<dyn Inode>>"),
        "FileSystem::fs_open 必须返回 Arc<dyn Inode>"
    );
    assert!(
        !src.contains("-> KernelResult<FsOpenResult>"),
        "FileSystem::fs_open 不应返回 FsOpenResult"
    );
}

#[test]
fn filesystem_fs_create_returns_arc_inode() {
    // 阶段 4b: FileSystem trait 已随 VFS 完整下沉迁至 functions/fs/vfs_types.rs
    let src = read_file("functions/fs/vfs_types.rs");
    let compact: String = src.split_whitespace().collect();
    assert!(
        compact.contains("fnfs_create(&self,parent_path:&str,name:&str,subject:SubjectId,"),
        "FileSystem::fs_create 形参必须为 (parent_path, name, SubjectId)"
    );
    assert!(
        src.contains("KernelResult<Arc<dyn Inode>>"),
        "FileSystem::fs_create 必须返回 Arc<dyn Inode>"
    );
}

// ============================================================================
// 5. 7 个 FS 均有原生 Inode 实现
// ============================================================================

#[test]
fn ramfs_has_native_inode() {
    let src = read_file("functions/fs/inode.rs");
    assert!(
        src.contains("pub struct RamFsInode"),
        "RamFs 必须有原生 RamFsInode"
    );
    assert!(
        src.contains("impl Inode for RamFsInode"),
        "RamFsInode 必须 impl Inode"
    );
}

#[test]
fn devfs_has_native_inode() {
    // 阶段 4b: devfs 实现已下沉 functions/fs/devfs.rs
    let src = read_file("functions/fs/devfs.rs");
    assert!(
        src.contains("pub struct DevFsInode"),
        "DevFS 必须有原生 DevFsInode"
    );
    assert!(
        src.contains("impl Inode for DevFsInode"),
        "DevFsInode 必须 impl Inode"
    );
}

#[test]
fn tmpfs_has_native_inode() {
    let src = read_file("functions/fs/ramfs/tmpfs.rs");
    assert!(
        src.contains("pub struct TmpFsInode"),
        "TmpFS 必须有原生 TmpFsInode"
    );
    assert!(
        src.contains("impl Inode for TmpFsInode"),
        "TmpFsInode 必须 impl Inode"
    );
}

#[test]
fn egfs_has_native_inode() {
    let src = read_file("functions/fs/egfs/core/egfs_inode.rs");
    assert!(
        src.contains("pub struct EgfsInode"),
        "EGFS 必须有原生 EgfsInode"
    );
    assert!(
        src.contains("impl Inode for EgfsInode"),
        "EgfsInode 必须 impl Inode"
    );
}

#[test]
fn overlayfs_has_native_inode() {
    let src = read_file("functions/fs/overlayfs.rs");
    assert!(
        src.contains("pub struct OverlayFsInode"),
        "OverlayFS 必须有原生 OverlayFsInode"
    );
    assert!(
        src.contains("impl Inode for OverlayFsInode"),
        "OverlayFsInode 必须 impl Inode"
    );
}

#[test]
fn ext2_has_native_inode() {
    let src = read_file("functions/fs/ext2/mount.rs");
    assert!(
        src.contains("pub struct Ext2Inode"),
        "ext2 必须有原生 Ext2Inode"
    );
    assert!(
        src.contains("impl Inode for Ext2Inode"),
        "Ext2Inode 必须 impl Inode"
    );
}

#[test]
fn exfat_has_native_inode() {
    let src = read_file("functions/fs/exfat/mount.rs");
    assert!(
        src.contains("pub struct ExfatInode"),
        "exFAT 必须有原生 ExfatInode"
    );
    assert!(
        src.contains("impl Inode for ExfatInode"),
        "ExfatInode 必须 impl Inode"
    );
}

// ============================================================================
// 6. VFS API 经 File 对象分发 / as_inode() 桥接
// ============================================================================

#[test]
fn vfs_read_dispatches_via_file_object() {
    // fd 阶段 2: 读路径优先 File::read_forward (管道等前进型流), 否则 File::read_at
    let src = read_file("functions/fs/handle.rs");
    assert!(
        src.contains("read_forward(")
            && src.contains("read_at(")
            && src.contains("open_file.file()"),
        "vfs_read_internal 必须经 File 对象分发 (read_forward / read_at)"
    );
    assert!(
        !src.contains("fs.fs_read("),
        "vfs_read_internal 不应直接调用 fs.fs_read"
    );
}

#[test]
fn vfs_write_dispatches_via_file_object() {
    // fd 阶段 2: 写路径统一走 File::write_at (偏移由 OpenFile 管理)
    let src = read_file("functions/fs/handle.rs");
    assert!(
        src.contains(".write_at(") && src.contains("open_file"),
        "vfs_write_internal 必须经 File::write_at 分发"
    );
    assert!(
        !src.contains("fs.fs_write("),
        "vfs_write_internal 不应直接调用 fs.fs_write"
    );
}

#[test]
fn vfs_fstat_bridges_to_inode() {
    // fd 阶段 2: stat 属文件系统语义, 经 as_inode() 桥接回 Inode
    let src = read_file("functions/fs/handle.rs");
    assert!(
        src.contains("open_file.as_inode()") && src.contains(".stat("),
        "vfs_fstat 必须经 as_inode() 桥接 Inode::stat"
    );
}

#[test]
fn vfs_seek_uses_stream_check_and_inode() {
    // fd 阶段 2: 流式对象 (pipe/socket) 由 File::stream() 判 ESPIPE,
    // 可定位对象再经 as_inode() 调 Inode::seek.
    let src = read_file("functions/fs/handle.rs");
    assert!(
        src.contains(".stream()") && src.contains(".seek(") && src.contains("open_file"),
        "vfs_seek 必须先用 File::stream() 判 ESPIPE, 再经 as_inode() 调 Inode::seek"
    );
}

#[test]
fn vfs_truncate_bridges_to_inode() {
    // fd 阶段 2: truncate 属文件系统语义, 经 as_inode() 桥接回 Inode
    let src = read_file("functions/fs/handle.rs");
    assert!(
        src.contains(".as_inode()") && src.contains(".truncate(") && src.contains("open_file"),
        "vfs_truncate 必须经 as_inode() 桥接 Inode::truncate"
    );
}

#[test]
fn get_fd_info_removed() {
    // 阶段 4b: fd 句柄操作已随 VFS 完整下沉迁至 functions/fs/handle.rs
    let src = read_file("functions/fs/handle.rs");
    assert!(
        !src.contains("fn get_fd_info"),
        "旧的 get_fd_info 函数应已删除"
    );
}

// ============================================================================
// 7. AnonymousInode 存在
// ============================================================================

#[test]
fn anonymous_inode_exists() {
    let src = read_file("functions/fs/inode.rs");
    assert!(
        src.contains("pub struct AnonymousInode"),
        "AnonymousInode 必须存在"
    );
    assert!(
        src.contains("impl Inode for AnonymousInode"),
        "AnonymousInode 必须 impl Inode"
    );
}

// ============================================================================
// 8. fs_resolve_inode 方法存在 (name_to_handle_at 支持)
// ============================================================================

#[test]
fn filesystem_has_fs_resolve_inode() {
    // 阶段 4b: FileSystem trait 已随 VFS 完整下沉迁至 functions/fs/vfs_types.rs
    let src = read_file("functions/fs/vfs_types.rs");
    assert!(
        src.contains("fn fs_resolve_inode(&self"),
        "FileSystem trait 必须有 fs_resolve_inode 方法"
    );
}

#[test]
fn ramfs_implements_fs_resolve_inode() {
    // 阶段 4b: ramfs 实现已下沉 functions/fs/ramfs/core/mod.rs
    let src = read_file("functions/fs/ramfs/core/mod.rs");
    assert!(
        src.contains("fn fs_resolve_inode"),
        "RamFs 必须实现 fs_resolve_inode"
    );
}

#[test]
fn ext2_implements_fs_resolve_inode() {
    let src = read_file("functions/fs/ext2/mount.rs");
    assert!(
        src.contains("fn fs_resolve_inode"),
        "ext2 必须实现 fs_resolve_inode"
    );
}

// ============================================================================
// 9. O_APPEND 在 write 路径中检查
// ============================================================================

#[test]
fn vfs_write_checks_append_flag() {
    // 阶段 4b: vfs_write_internal 已随 VFS 完整下沉迁至 functions/fs/handle.rs
    let src = read_file("functions/fs/handle.rs");
    assert!(
        src.contains("VfsOpenFlags::APPEND"),
        "vfs_write_internal 必须检查 O_APPEND flag"
    );
    assert!(
        src.contains(".as_inode()") && src.contains(".stat("),
        "O_APPEND 写入前必须经 as_inode() + stat 获取文件大小"
    );
}

// ============================================================================
// 10. name_to_handle_at 使用真实路径解析
// ============================================================================

#[test]
fn name_to_handle_at_uses_path_resolution() {
    let src = read_file("functions/fs/file_handle.rs");
    assert!(
        src.contains("resolve_mount_fs("),
        "name_to_handle_at 必须通过 VFS 路径解析"
    );
    assert!(
        src.contains("resolve_user_path("),
        "name_to_handle_at 必须先经用户路径归一化 (chroot / pivot_root 根语义)"
    );
    assert!(
        !src.contains("inode_id = 1u32"),
        "name_to_handle_at 不应硬编码 inode_id"
    );
}

#[test]
fn open_by_handle_at_uses_fs_resolve_inode() {
    let src = read_file("functions/fs/file_handle.rs");
    // rustfmt 会按 chain_width 折行长方法链, 故按"去空白"文本比对,
    // 避免换行/缩进变化导致源码契约测试误报.
    let compact: String = src.split_whitespace().collect();
    assert!(
        compact.contains("fs.fs_resolve_inode(inode_id,mount_idx)"),
        "open_by_handle_at 必须使用 fs_resolve_inode 获取原生 Inode"
    );
    // B-9.5 / T-1: fd 分配归唯一 publish 出口 (`publish_opened_inode`),
    // 该出口内部走 per-process fd 表; 本路径不得自带判定或 fd 分配.
    assert!(
        src.contains("publish_opened_inode("),
        "open_by_handle_at 必须经唯一 publish 出口 (T-1)"
    );
    assert!(
        !src.contains("alloc_fd("),
        "open_by_handle_at 不得自带 fd 分配 (归 publish_opened_inode)"
    );
}
