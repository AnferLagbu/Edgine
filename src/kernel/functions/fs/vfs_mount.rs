//! VFS 挂载 / 生命周期 / freg / 同步 / 格式化
//!
//! 归属: 挂载相关内部接口 (初始化/挂载/卸载/freg/同步/格式化),
//! 以及 RamFS 挂载去重标志 `RAMFS_MOUNTED`. 本模块由 `api.rs` 经
//! `pub use vfs_mount::*;` 汇聚, 保持调用路径不变.

#![deny(missing_docs)]

use super::api::ptr_to_str;
use super::backend_trait::current_fs_backend;
use super::bpffs::BpfFs;
use super::vfs_manager::VFS_MANAGER;
use super::vfs_types::{FileSystem, FsType, IntoI32, KernelError, VFS_MAX_PATH};
use crate::functions::fs::ramfs_core::RAMFS_DATA;
use alloc::sync::Arc;

static RAMFS_MOUNTED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

// ============================================================================
// VFS 核心接口 (内部)
// ============================================================================

/// 把调用方视图路径解析为挂载表使用的真实路径 (根前缀 / `chroot` / `pivot_root` 展开).
///
/// 挂载表按真实路径登记 ([`VfsManager::mount_with_fs`]) 并按真实路径最长前缀匹配
/// ([`VfsManager::find_mount`]); 若此处登记视图字面路径, 切根后该挂载点永远不被
/// 命中 —— 挂载成功却不可见. 故与 open 同一口径先解析再落表.
///
/// # Errors
/// 路径超长或非 UTF-8 边界返回 [`KernelError::NameTooLong`].
fn resolve_mount_path<'a>(
    path: &str,
    buf: &'a mut [u8; VFS_MAX_PATH],
) -> Result<&'a str, KernelError> {
    VFS_MANAGER
        .resolve_user_path(path, buf)
        .ok_or(KernelError::NameTooLong)
}

/// C ABI 内部挂载入口: 按文件系统名分发挂载, 返回 0 或负 errno
pub extern "C" fn vfs_mount_internal(path: *const u8, fs_name: *const u8) -> i32 {
    let path = ptr_to_str(path);
    let fs_name = ptr_to_str(fs_name);
    let mut path_buf = [0u8; VFS_MAX_PATH];
    let path = match resolve_mount_path(path, &mut path_buf) {
        Ok(p) => p,
        Err(e) => return e.as_i32(),
    };
    // `FsType` 只作挂载记账标签; 实例解析一律经注册表 (S-1), 不再各自维护清单.
    let fs_type = FsType::from_name(fs_name);

    // 类型特有的前置动作 (通用生命周期见下方注册表分支)
    match fs_type {
        // RamFS: 只允许一次有效 mount (`RAMFS_MOUNTED` 去重标志)
        FsType::RamFs => {
            let Some(fs) = current_fs_backend().resolve_fs(fs_name) else {
                return KernelError::NotInitialized.as_i32();
            };
            if !RAMFS_MOUNTED.swap(true, core::sync::atomic::Ordering::SeqCst) {
                {
                    let mut ramfs = RAMFS_DATA.lock();
                    if ramfs.mount(path) != 0 {
                        return KernelError::Io.as_i32();
                    }
                } // 显式 drop ramfs 释放锁
            }
            return match VFS_MANAGER.mount_with_fs_idx(path, fs_name, fs) {
                Ok(mount_idx) => {
                    // RamFS 生成 inode 时按真实挂载槽位登记；0 号槽在根切换后
                    // 可能属于另一个文件系统，硬编码会让 mmap 写回解析错文件系统.
                    RAMFS_DATA.lock().mount_idx =
                        crate::functions::intcast::low_u32_from_usize(mount_idx);
                    0
                }
                Err(e) => e.as_i32(),
            };
        }
        // DevFS: 设备注册由 init()/init_with_egdf_bridge() 完成, 此处只登记挂载点
        FsType::DevFs => {
            let Some(fs) = current_fs_backend().resolve_fs(fs_name) else {
                return KernelError::NotInitialized.as_i32();
            };
            return VFS_MANAGER.mount_with_fs(path, fs_name, fs).as_i32();
        }
        // BpfFs: 每个挂载创建独立 superblock 状态 (目录/pin 表), 不复用全局
        // 静态表. 克隆挂载命名空间共享挂载表里的 `Arc`; 独立 mount 调用得到
        // 新实例, 全部挂载卸载后 pin 对象随 `Arc` 归零回收.
        FsType::BpfFs => {
            if current_fs_backend().resolve_fs(fs_name).is_none() {
                return KernelError::NotInitialized.as_i32();
            }
            let fs: Arc<dyn FileSystem> = Arc::new(BpfFs::new());
            if fs.fs_init().is_err() {
                crate::privileged::klog_warn!(
                    FS,
                    "filesystem '{}' init failed; mount refused",
                    fs_name
                );
                return KernelError::Io.as_i32();
            }
            if fs.fs_mount(path).is_err() {
                return KernelError::Io.as_i32();
            }
            return match VFS_MANAGER.mount_with_fs_instance_idx(path, fs_name, fs) {
                Ok(_) => 0,
                Err(e) => e.as_i32(),
            };
        }
        // ext2 / exfat 与其它后端同路: 实例已注册为 `'static dyn FileSystem`,
        // 必须经 `fs_mount` 打开真实设备后才能登记挂载点. 旧路径只写挂载表、
        // 不绑 trait object, 会让 `mount(2)` 假成功, 后续 `open` 无后端可用.
        FsType::Egfs
        | FsType::TmpFs
        | FsType::OverlayFs
        | FsType::Ext2
        | FsType::ExFat
        | FsType::ProcFs
        | FsType::CgroupFs
        | FsType::Unknown => {}
    }

    // 通用分支: 注册表命中即按统一生命周期挂载 (`fs_init` + `fs_mount` + 登记);
    // 新增 FS 只需在 `fs::init` 的注册点登记, 无需改本函数.
    let Some(fs) = current_fs_backend().resolve_fs(fs_name) else {
        // 未注册: 未知类型保持旧语义 (`NotSupported`), 已知类型 = init 之前 (`NotInitialized`)
        return if matches!(fs_type, FsType::Unknown) {
            KernelError::NotSupported.as_i32()
        } else {
            KernelError::NotInitialized.as_i32()
        };
    };
    if fs.fs_init().is_err() {
        crate::privileged::klog_warn!(FS, "filesystem '{}' init failed; mount refused", fs_name);
        return KernelError::Io.as_i32();
    }
    if fs.fs_mount(path).is_err() {
        return KernelError::Io.as_i32();
    }
    VFS_MANAGER.mount_with_fs(path, fs_name, fs).as_i32()
}

// I-22: 15 个 `egfs_*_internal` 函数无调用方, 已随 P3-I-18 迁移至 `vfs_sync` (FileSystem
// trait fs_sync 分发) 后彻底废弃. 旧路径仅 C-FFI 兼容, 无 FFI 调用方, 移除以减小 TCB
// 面积 (约 150 行, 含 unsafe).
//
// 同族收尾 (本轮经用户裁定): 本模块曾另挂 6 个同形态 `pub extern "C"` 包裹
// (`vfs_init` / `vfs_init_internal` / `vfs_unmount_internal` / `vfs_freg_capture` /
// `vfs_freg_restore` / `vfs_format_internal`) —— 均无 `#[no_mangle]` ⇒ 结构上不可能
// 被 C 侧调用, 且全仓零引用 (分组登记见
// `docs/plan/net-e2e-tcp-echo-flakiness.md` §6 P-13 预存组 (二)). 真实入口各自另存:
// VFS 初始化由 `src/kernel/lib.rs` 编排直连 `vfs_manager::init()`, FREG 快照/恢复
// 经 `vfs_manager.rs` 自持的 `vfs_freg_capture_cb` / `vfs_freg_restore_cb` 注册,
// 卸载走 `VFS_MANAGER.unmount`, 格式化经 `FileSystem::fs_format` trait 分发.

// ============================================================================
// 公共 VFS API
// ============================================================================

/// C ABI 导出: 挂载文件系统 (path / `fs_name` 为 null 终止的 C 字符串)
#[must_use]
pub extern "C" fn vfs_mount(path: *const u8, fs_name: *const u8) -> i32 {
    vfs_mount_internal(path, fs_name)
}

/// T-05: safe 挂载接口 — functions 层策略调用
///
/// 接受 Rust 字符串切片, 返回 i32 错误码 (0=成功, 负数=errno).
#[must_use]
pub fn vfs_mount_safe(path: &str, fs_name: &str) -> i32 {
    // 构造 null 终止的 C 字符串
    let mut path_buf = alloc::vec::Vec::with_capacity(path.len() + 1);
    path_buf.extend_from_slice(path.as_bytes());
    path_buf.push(0);
    let mut fs_buf = alloc::vec::Vec::with_capacity(fs_name.len() + 1);
    fs_buf.extend_from_slice(fs_name.as_bytes());
    fs_buf.push(0);
    vfs_mount_internal(path_buf.as_ptr(), fs_buf.as_ptr())
}

/// 查询路径是否恰为已挂载点 (精确匹配, 不做最长前缀归并).
///
/// 启动编排用它在挂载 ramfs 前确认 `/` 是否已被 EGFS 直接根占据, 避免第二次
/// 根挂载与解包; 也供 `pivot_root` 等需要精确挂载点语义的策略调用.
#[must_use]
pub fn vfs_is_mount_point_safe(path: &str) -> bool {
    VFS_MANAGER.is_mount_point(path)
}

/// C ABI 内部卸载入口: 卸载指定挂载点, 返回 0 或负 errno
pub extern "C" fn vfs_umount_internal(path: *const u8, _flags: i32) -> i32 {
    if path.is_null() {
        return -22; // -EINVAL
    }
    let path = ptr_to_str(path);
    let mut path_buf = [0u8; VFS_MAX_PATH];
    let path = match resolve_mount_path(path, &mut path_buf) {
        Ok(p) => p,
        Err(e) => return e.as_i32(),
    };
    match VFS_MANAGER.unmount(path) {
        Ok(()) => 0,
        Err(_) => -2, // -ENOENT
    }
}

/// C ABI 导出: 卸载文件系统 (path 为 null 终止的 C 字符串)
#[must_use]
pub extern "C" fn vfs_umount(path: *const u8, flags: i32) -> i32 {
    vfs_umount_internal(path, flags)
}

// 注意: 保持 Rust ABI — vfs_sync 为内核内部调用 (fs_sync trait 分发),
//        P3-I-18 契约测试按 Rust ABI 签名匹配该函数.
/// 遍历所有挂载命名空间中的挂载点并同步各文件系统, 返回 0 或最近一次负 errno
pub fn vfs_sync() -> i32 {
    // P3-I-18: 统一委托 VfsManager::sync_mounted_filesystems, 遍历所有挂载
    // 命名空间并通过 FileSystem trait 的 fs_sync 分发 (同实例只同步一次).
    VFS_MANAGER.sync_mounted_filesystems()
}

// `vfs_format_internal` 已删除 (同族 C-FFI 残壳, 见上方注释块): 格式化能力
// 的唯一入口是 `FileSystem::fs_format` trait 分发 (DECISION-K 项 6), 本函数的
// egfs / ramfs 分支在 trait 侧已有等价实装.
