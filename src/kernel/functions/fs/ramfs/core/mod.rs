#![deny(unsafe_code)]
//! `RamFS` 核心实现 — functions 层 (VFS 完整下沉)
//!
//! `RamFS` 数据结构 (`RamFsData`) 是 VFS 挂载机制的底层基座, 随 VFS 整体
//! 下沉至 functions. 0 unsafe, 100% safe Rust.
//!
//! ## 依赖注入边界
//!
//! 具象 `RamFsInode` 归 functions (`functions::fs::inode`), 本模块在
//! `fs_open` / `fs_create` / `fs_resolve_inode` 中经 `FsBackend::make_ramfs_inode`
//! 工厂钩子 (`backend_trait`) 构造注入.
//!
//! ## 历史
//! - E6-5: 迁至 `functions::fs::ramfs_core` (0 unsafe 化)
//! - DECISION-K 项 5: 回迁 privileged, Inode 构造改走 backend 工厂钩子
//! - VFS 完整下沉: 随 VFS 子系统整体下沉 functions, 挂载点经 `ramfs_fs()` 暴露

/// `RamFS` 数据区 — 节点表 / 惰性页池 / 位图 / ACE 表
pub mod ramfs_data;
pub mod ramfs_node;

use core::sync::atomic::Ordering;
pub use ramfs_data::*;
pub use ramfs_node::*;

use crate::functions::fs::KernelError;
use crate::functions::fs::backend_trait::current_fs_backend;
use crate::functions::fs::inode::Inode;
use crate::functions::fs::{
    FileSystem, KernelResult, SubjectId, VFS_MAX_NAME, VfsDirEntry, VfsFileType, VfsOpenFlags,
    VfsSeekWhence, VfsStat, VfsStatFs,
};
use crate::privileged::sync::IrqSpinLock as Mutex;

pub(crate) const RAMFS_INITIAL_NODES: usize = 256;
pub(crate) const RAMFS_NODE_GROW_STEP: usize = 64;
pub(crate) const RAMFS_BLOCK_SIZE: usize =
    crate::functions::intcast::usize_from_u64(crate::privileged::mm::PAGE_SIZE);
pub(crate) const RAMFS_MAX_ACES: usize = 128;
pub(crate) const INDIRECT_BLOCKS_PER_BLOCK: usize = RAMFS_BLOCK_SIZE / 4;
pub(crate) const SENSITIVITY_PUBLIC: u8 = 0;
pub(crate) const FS_CAP_READ: u64 = 1 << 0;
pub(crate) const FS_CAP_WRITE: u64 = 1 << 1;
pub(crate) const FS_CAP_CREATE: u64 = 1 << 3;

// ============================================================================
// 全局实例
// ============================================================================

/// 全局 `RamFS` 挂载树单例 (由 Mutex 保护)。
pub static RAMFS_DATA: Mutex<RamFsData> = Mutex::new(RamFsData::new());

/// 初始化 `RamFS`: 在根路径 `/` 挂载全局实例。
pub fn init() {
    let mut ramfs = RAMFS_DATA.lock();
    ramfs.mount("/");
}

// ============================================================================
// FileSystem trait 实现 (Inode 经 backend 钩子由 functions 注入)
// ============================================================================

/// `RamFS` `FileSystem` trait 实现的载体 (无状态句柄)
///
/// 全局数据经 `RAMFS_DATA` 单例访问, 句柄本身不持有状态.
pub struct RamFsFileSystem;

/// 经 backend 工厂钩子构造 `RamFS` Inode (具象实现由 functions 注入)
///
/// 后端未注册 (早期启动) 或构造失败时返回 Err, fail-closed.
fn make_inode(
    inode_id: u32,
    mount_idx: u32,
    fs_id: u32,
) -> KernelResult<alloc::sync::Arc<dyn Inode>> {
    current_fs_backend().make_ramfs_inode(inode_id, mount_idx, fs_id)
}

/// ramfs 内部以「负 errno」返回; 转强类型错误时保持 errno 语义.
///
/// 旧实现把各类失败一律折成 `Io`/`FileNotFound`, VFS 再折成 `-1`, 最终用户态
/// 只看到 EPERM. ENOENT/EEXIST/ENOTEMPTY/ENOTDIR 等判别性错误全部失真
/// (WASM P3 错误分支验收暴露).
fn ramfs_err(rc: i32) -> KernelError {
    if rc < 0 {
        KernelError::from_i32(-rc)
    } else {
        KernelError::Io
    }
}

impl FileSystem for RamFsFileSystem {
    fn name(&self) -> &'static str {
        "ramfs"
    }

    fn fs_init(&self) -> KernelResult<()> {
        Ok(())
    }

    fn fs_mount(&self, path: &str) -> KernelResult<()> {
        let mut ramfs = RAMFS_DATA.lock();
        if ramfs.mount(path) != 0 {
            return Err(KernelError::Io);
        }
        Ok(())
    }

    fn fs_open(
        &self,
        rel_path: &str,
        flags: u32,
        subject: SubjectId,
    ) -> KernelResult<alloc::sync::Arc<dyn Inode>> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let mount_idx = ramfs.mount_idx;
        let fs_id = ramfs.fs_id;
        match ramfs.open(rel_path, flags, pwm) {
            Some((node_id, _offset, _file_type)) => {
                if (flags & VfsOpenFlags::TRUNC.bits()) != 0 {
                    ramfs.truncate(node_id, 0, pwm);
                }
                drop(ramfs);
                make_inode(node_id, mount_idx, fs_id)
            }
            None => Err(KernelError::FileNotFound),
        }
    }

    fn fs_close(&self, _handle: u32) -> KernelResult<()> {
        Ok(())
    }

    fn fs_read(
        &self,
        handle: u32,
        offset: u64,
        buf: &mut [u8],
        subject: SubjectId,
    ) -> KernelResult<usize> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let mut new_offset = offset;
        let result = ramfs.read(handle, &mut new_offset, buf, pwm);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_write(
        &self,
        handle: u32,
        offset: u64,
        buf: &[u8],
        subject: SubjectId,
    ) -> KernelResult<usize> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let mut new_offset = offset;
        let result = ramfs.write(handle, &mut new_offset, buf, pwm);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        let ramfs = RAMFS_DATA.lock();
        let fs_id = ramfs.fs_id;
        match ramfs.resolve_path(rel_path) {
            Some(node_id) => {
                drop(ramfs); // 释放锁, 尝试 icache
                if let Some(cached) = crate::functions::fs::dcache::icache_lookup(fs_id, node_id) {
                    return Ok(VfsStat {
                        node_id: cached.ino,
                        file_type: cached.file_type,
                        perm: cached.perm,
                        rdev: cached.rdev,
                        size: cached.size,
                        mtime: cached.mtime,
                        ctime: cached.ctime,
                        owner_pwm: cached.owner_pwm,
                        group_pwm: cached.group_pwm,
                        ..VfsStat::default()
                    });
                }
                let ramfs = RAMFS_DATA.lock();
                ramfs
                    .stat(node_id)
                    .inspect(|st| {
                        crate::functions::fs::dcache::icache_insert(
                            &crate::functions::fs::dcache::ICacheInsertArgs {
                                fs_id,
                                ino: node_id,
                                file_type: st.file_type,
                                perm: st.perm,
                                rdev: st.rdev,
                                size: st.size,
                                mtime: st.mtime,
                                ctime: st.ctime,
                                owner_pwm: st.owner_pwm,
                                group_pwm: st.group_pwm,
                            },
                        );
                    })
                    .ok_or(KernelError::FileNotFound)
            }
            None => Err(KernelError::FileNotFound),
        }
    }

    fn fs_statfs(&self) -> KernelResult<VfsStatFs> {
        let ramfs = RAMFS_DATA.lock();
        // 数据区按需增长: 块 0 为保留哨兵, 对外报告已登记可用块槽与其中空闲块.
        let total_blocks = u64::from(ramfs.total_blocks.saturating_sub(1));
        let free_blocks = u64::from(ramfs.free_blocks.load(Ordering::Acquire));
        let total_nodes = crate::functions::intcast::u64_from_usize(ramfs.nodes.len());
        let free_nodes = u64::from(ramfs.free_nodes.load(Ordering::Acquire));
        Ok(VfsStatFs::new(
            0x8584_58f6,
            crate::functions::intcast::low_u32_from_usize(RAMFS_BLOCK_SIZE),
            total_blocks,
            free_blocks,
            total_nodes,
            free_nodes,
        ))
    }

    fn fs_mknod(
        &self,
        parent_path: &str,
        name: &str,
        file_type: VfsFileType,
        mode: u16,
        rdev: u32,
        subject: SubjectId,
    ) -> KernelResult<()> {
        if matches!(file_type, VfsFileType::Dir | VfsFileType::Symlink) {
            return Err(KernelError::InvalidArgument);
        }
        let mut ramfs = RAMFS_DATA.lock();
        let result = ramfs.mknod(parent_path, name, subject.raw(), file_type, mode, rdev);
        if result == 0 {
            Ok(())
        } else {
            Err(ramfs_err(result))
        }
    }

    fn fs_chmod(&self, rel_path: &str, mode: u16, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let result = ramfs.chmod(rel_path, mode, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::PermissionDenied)
        }
    }

    fn fs_chown(
        &self,
        rel_path: &str,
        owner_subject: SubjectId,
        group_subject: SubjectId,
        subject: SubjectId,
    ) -> KernelResult<()> {
        let owner_pwm = owner_subject.raw();
        let group_pwm = group_subject.raw();
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let result = ramfs.chown_ext(rel_path, owner_pwm, group_pwm, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::PermissionDenied)
        }
    }

    fn fs_mkdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let (parent_path, name) = rel_path.rfind('/').map_or(("/", rel_path), |pos| {
            if pos == 0 {
                ("/", &rel_path[1..])
            } else {
                (&rel_path[..pos], &rel_path[pos + 1..])
            }
        });
        if name.is_empty() {
            return Err(KernelError::InvalidArgument);
        }
        let result = ramfs.mkdir(parent_path, name, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(ramfs_err(result))
        }
    }

    fn fs_unlink(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let result = ramfs.unlink(rel_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(ramfs_err(result))
        }
    }

    fn fs_rmdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        // 旧实现只把目录 truncate(0, ..) 就报成功: 非空目录被「删」掉却仍占用
        // 节点, 且原有条目全部丢失. 现走真正 rmdir: 先判空, 再摘父目录项, 最后
        // 释放节点.
        let result = ramfs.rmdir(rel_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(ramfs_err(result))
        }
    }

    fn fs_utimensat(
        &self,
        rel_path: &str,
        atime: u64,
        mtime: u64,
        subject: SubjectId,
    ) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        // 旧实现走 trait 默认 → NotSupported; VFS 折成 -1 → 用户态只能看到 EIO.
        // ramfs 早有 `set_times` (utimensat 的 UTIME_OMIT 语义), 这里接上即可.
        let Some(node_id) = ramfs.resolve_path(rel_path) else {
            return Err(KernelError::FileNotFound);
        };
        let result = ramfs.set_times(node_id, atime, mtime, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(ramfs_err(result))
        }
    }

    fn fs_rename(&self, old_path: &str, new_path: &str, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let result = ramfs.rename(old_path, new_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(ramfs_err(result))
        }
    }

    fn fs_readdir(&self, handle: u32, offset: u64, entry: &mut VfsDirEntry) -> KernelResult<bool> {
        let mut ramfs = RAMFS_DATA.lock();
        let mut dir_offset = offset;
        let dirent_size = core::mem::size_of::<RamFsDirEntry>();
        let mut raw_buf = alloc::vec![0u8; dirent_size];
        let result = ramfs.read(handle, &mut dir_offset, &mut raw_buf, 0);
        let raw_entry = RamFsDirEntry::read_at(&raw_buf, 0);
        if result <= 0 || raw_entry.node == 0 {
            return Ok(false);
        }
        entry.node = raw_entry.node;
        entry.file_type = raw_entry.file_type;
        let name_len = raw_entry
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(VFS_MAX_NAME);
        let copy_len = name_len.min(VFS_MAX_NAME);
        entry.name[..copy_len].copy_from_slice(&raw_entry.name[..copy_len]);
        if name_len < VFS_MAX_NAME {
            entry.name[name_len] = 0;
        }
        Ok(raw_entry.node != 0)
    }

    // L4 重构: 扩展方法实现 (override trait 默认实现)
    // P3-I-19: vfs_pread_inode trait 分发. 直接按 inode 寻址 (mmap prewarm).
    fn fs_pread_inode(
        &self,
        node_id: u32,
        offset: u64,
        buf: &mut [u8],
        subject: SubjectId,
    ) -> KernelResult<usize> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let mut new_offset = offset;
        let result = ramfs.read(node_id, &mut new_offset, buf, pwm);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_symlink(&self, target: &str, link_path: &str, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let (parent_path, name) = link_path.rfind('/').map_or(("/", link_path), |pos| {
            if pos == 0 {
                ("/", &link_path[1..])
            } else {
                (&link_path[..pos], &link_path[pos + 1..])
            }
        });
        if name.is_empty() || name.contains('/') {
            return Err(KernelError::InvalidArgument);
        }
        // `ramfs.symlink` 成功时返回新节点号 (>=0), 只有负值才是错误;
        // 旧代码按 ==0 判定会把成功创建的链接误报成 Io (WASM P2 暴露).
        let result = ramfs.symlink(target, parent_path, name, pwm);
        if result >= 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_readlink(&self, rel_path: &str, buf: &mut [u8]) -> KernelResult<usize> {
        let ramfs = RAMFS_DATA.lock();
        ramfs
            .resolve_path(rel_path)
            .map_or(Err(KernelError::FileNotFound), |node_id| {
                let result = ramfs.readlink(node_id, buf);
                if result < 0 {
                    Err(KernelError::Io)
                } else {
                    Ok(crate::functions::intcast::usize_from_i32(result))
                }
            })
    }

    fn fs_link(&self, old_path: &str, new_path: &str, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let Some(target_node) = ramfs.resolve_path(old_path) else {
            return Err(KernelError::FileNotFound);
        };
        if (target_node as usize) >= ramfs.nodes.len() || !ramfs.nodes[target_node as usize].used {
            return Err(KernelError::FileNotFound);
        }
        if ramfs.nodes[target_node as usize].file_type == VfsFileType::Dir as u8 {
            return Err(KernelError::PermissionDenied);
        }
        let (parent_path, name) = new_path.rfind('/').map_or(("/", new_path), |pos| {
            if pos == 0 {
                ("/", &new_path[1..])
            } else {
                (&new_path[..pos], &new_path[pos + 1..])
            }
        });
        if name.is_empty() || name.contains('/') {
            return Err(KernelError::InvalidArgument);
        }
        let Some(parent_num) = ramfs.resolve_path(parent_path) else {
            return Err(KernelError::FileNotFound);
        };
        let result = ramfs.link(parent_num, target_node, name, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_truncate(&self, handle: u32, size: u64, subject: SubjectId) -> KernelResult<()> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let result = ramfs.truncate(handle, size, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_seek(
        &self,
        handle: u32,
        offset: i64,
        whence: VfsSeekWhence,
        current: u64,
    ) -> KernelResult<u64> {
        let ramfs = RAMFS_DATA.lock();
        ramfs
            .seek(handle, current, offset, whence)
            .ok_or(KernelError::InvalidArgument)
    }

    fn fs_resolve_path(&self, rel_path: &str) -> Option<u32> {
        let ramfs = RAMFS_DATA.lock();
        ramfs.resolve_path(rel_path)
    }

    fn fs_create(
        &self,
        parent_path: &str,
        name: &str,
        subject: SubjectId,
    ) -> KernelResult<alloc::sync::Arc<dyn Inode>> {
        let pwm = subject.raw();
        let mut ramfs = RAMFS_DATA.lock();
        let mount_idx = ramfs.mount_idx;
        let fs_id = ramfs.fs_id;
        ramfs
            .create_file(parent_path, name, pwm)
            .map_or(Err(KernelError::NoSpace), |new_inode| {
                drop(ramfs);
                make_inode(new_inode, mount_idx, fs_id)
            })
    }

    fn fs_resolve_inode(
        &self,
        inode_id: u32,
        mount_idx: u32,
    ) -> Option<alloc::sync::Arc<dyn Inode>> {
        // fs_resolve_inode 无路径上下文, 取全局实例的 fs_id (RAMFS_DATA 单例)
        let fs_id = RAMFS_DATA.lock().fs_id;
        make_inode(inode_id, mount_idx, fs_id).ok()
    }
}

/// `RamFS` `FileSystem` 全局实例 (供挂载路径经 `ramfs_fs()` 暴露)
static RAMFS_FS: RamFsFileSystem = RamFsFileSystem;

/// 获取 `RamFS` `FileSystem` trait object (VFS 挂载路径用)
#[must_use]
pub fn ramfs_fs() -> &'static dyn FileSystem {
    &RAMFS_FS
}

// ============================================================================
// 单元测试 (DECISION-080 双轨: 纯逻辑测试归源侧 #[cfg(test)])
// ============================================================================

#[cfg(test)]
mod tests {
    use super::{RAMFS_DATA, init, ramfs_fs};

    /// DECISION-K 项 6 回归测试 (第二十四批): `fs_open` 经 `make_inode` 钩子
    /// 返回真实 Inode; 命中 `FallbackFsBackend` 即回归 (functions::fs::init 未生效).
    #[test]
    fn test_ramfs_fs_open_via_backend_hook() {
        // init() 会清空全局 RAMFS_DATA, 须与其它触 RAMFS_DATA 的用例互斥 (见锁定义处文档).
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        crate::functions::fs::init();
        // 建根目录 (幂等): RAMFS_DATA 初始为空, resolve_path("/") 需先 mount
        init();

        // 在 RamFS 根目录建文件 (锁内操作, 作用域结束释放锁)
        let created = {
            let mut ramfs = RAMFS_DATA.lock();
            ramfs.create_file("/", "backend_reg_t", 0)
        };
        let Some(_node_id) = created else {
            panic!("create_file 失败");
        };

        // fs_open → make_inode 钩子 → functions RamFsInode (回归路径本体)
        // ramfs_fs() 返回 'static dyn FileSystem, 内部自查加锁, 无裸指针提升.
        let opened =
            ramfs_fs().fs_open("/backend_reg_t", 0, crate::functions::fs::SubjectId::new(0));
        assert!(
            opened.is_ok(),
            "fs_open 应经 backend 钩子返回 Inode (命中 Fallback 即回归)"
        );
    }
}
