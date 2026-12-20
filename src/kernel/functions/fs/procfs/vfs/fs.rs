//! `procfs` `FileSystem` 实现与全局单例。

use super::nodes::{current_pid_link, node_from_id, pid_entry_denied, resolve_node, stat_for};
use super::{
    Arc, AtomicBool, FileSystem, Inode, KernelError, KernelResult, Ordering, PROCFS_DATA,
    ProcfsInode, ProcfsNodeKind, SubjectId, VFS_MANAGER, VfsDirEntry, VfsOpenFlags, VfsStat,
};

/// procfs 的 `FileSystem` 实例
pub struct ProcFs {
    /// `fs_init` 是否已执行
    initialized: AtomicBool,
    /// 是否已完成首次挂载
    mounted: AtomicBool,
}

impl ProcFs {
    /// 构造未初始化实例
    #[must_use]
    pub const fn new() -> Self {
        Self {
            initialized: AtomicBool::new(false),
            mounted: AtomicBool::new(false),
        }
    }

    /// 是否已初始化并挂载
    fn is_ready(&self) -> bool {
        self.initialized.load(Ordering::SeqCst) && self.mounted.load(Ordering::SeqCst)
    }
}

impl Default for ProcFs {
    fn default() -> Self {
        Self::new()
    }
}

/// 全局 procfs 单例 — 注册到 VFS 注册表
pub static PROCFS_FS: ProcFs = ProcFs::new();

impl FileSystem for ProcFs {
    fn name(&self) -> &'static str {
        "procfs"
    }

    fn fs_init(&self) -> KernelResult<()> {
        self.initialized.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn fs_mount(&self, path: &str) -> KernelResult<()> {
        // 先置 mounted 再填遗留条目表：静态 VFS 节点表是 static，不依赖该表；
        // 重复挂载必须幂等，不能重置已打开目录看到的节点号。
        let first = !self.mounted.swap(true, Ordering::SeqCst);
        self.initialized.store(true, Ordering::SeqCst);
        if first && PROCFS_DATA.mount(path) != 0 {
            self.mounted.store(false, Ordering::SeqCst);
            return Err(KernelError::Io);
        }
        Ok(())
    }

    fn fs_open(
        &self,
        rel_path: &str,
        flags: u32,
        subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        if !self.is_ready() {
            return Err(KernelError::NotInitialized);
        }
        let (node, create_time) = resolve_node(rel_path)?;
        if pid_entry_denied(node, subject) {
            return Err(KernelError::PermissionDenied);
        }
        let write_access = flags & (VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::RDWR.bits()) != 0;
        if write_access {
            if node.kind() == ProcfsNodeKind::Dir {
                return Err(KernelError::IsDirectory);
            }
            if !node.writable() {
                return Err(KernelError::ReadOnlyFilesystem);
            }
        }
        // `O_CREAT` 不算写入：目标已存在时按普通打开处理；目标不存在时 VFS
        // 会回落到 `fs_create`，那里再返回 EROFS。`O_TRUNC` 对可写节点是空操作
        // （bash 的 `>` 天然带 O_TRUNC），对只读节点仍是真实修改，必须拒绝。
        if flags & VfsOpenFlags::TRUNC.bits() != 0 && !node.writable() {
            return Err(KernelError::ReadOnlyFilesystem);
        }
        Ok(Arc::new(ProcfsInode::new(node, 0, subject, create_time)) as Arc<dyn Inode>)
    }

    fn fs_close(&self, _handle: u32) -> KernelResult<()> {
        Ok(())
    }

    fn fs_read(
        &self,
        _handle: u32,
        _offset: u64,
        _buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        // VFS 的读取走 `fs_open` 返回的 Inode；句柄级入口不另行维护第二套表。
        Err(KernelError::NotSupported)
    }

    fn fs_write(
        &self,
        _handle: u32,
        _offset: u64,
        _buf: &[u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        // 句柄级入口没有 inode 可分发写后端；与 Linux 无 proc_write 的节点
        // 一致返回 EIO，而不是把“没实现”说成只读挂载.
        Err(KernelError::Io)
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        if !self.is_ready() {
            return Err(KernelError::NotInitialized);
        }
        let (node, _) = resolve_node(rel_path)?;
        Ok(stat_for(node))
    }

    fn fs_readlink(&self, rel_path: &str, buf: &mut [u8]) -> KernelResult<usize> {
        if !self.is_ready() {
            return Err(KernelError::NotInitialized);
        }
        // `vfs_readlink` 传的是挂载后的完整路径（如 `/proc/self`）；其他
        // FileSystem 入口拿相对路径。先按挂载表归一，再判断链接名.
        let mut path = rel_path;
        if rel_path.starts_with('/')
            && let Some((mount_idx, _, _)) = VFS_MANAGER.resolve_mount_fs(rel_path)
        {
            path = VFS_MANAGER.get_relative_path(rel_path, mount_idx);
        }
        let path = path.strip_prefix('/').unwrap_or(path);
        if path == "self" {
            return current_pid_link(buf);
        }
        Err(KernelError::NotSupported)
    }

    fn fs_chmod(&self, _rel_path: &str, _mode: u16, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn fs_chown(
        &self,
        _rel_path: &str,
        _owner_subject: SubjectId,
        _group_subject: SubjectId,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn fs_mkdir(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_unlink(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_rmdir(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_rename(&self, _old_path: &str, _new_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_readdir(
        &self,
        _handle: u32,
        _offset: u64,
        _entry: &mut VfsDirEntry,
    ) -> KernelResult<bool> {
        // 真实目录枚举走 `Inode::readdir`；trait 的句柄级入口没有目录句柄可解析。
        Err(KernelError::NotSupported)
    }

    fn fs_create(
        &self,
        _parent_path: &str,
        _name: &str,
        _subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_truncate(&self, _handle: u32, _size: u64, _subject: SubjectId) -> KernelResult<()> {
        // 句柄级 truncate 同样没有 procfs 后端；返回 EIO 对齐 Linux.
        Err(KernelError::Io)
    }

    fn fs_resolve_path(&self, rel_path: &str) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        resolve_node(rel_path).ok().map(|(node, _)| node.id())
    }

    fn fs_resolve_inode(&self, inode_id: u32, mount_idx: u32) -> Option<Arc<dyn Inode>> {
        if !self.is_ready() {
            return None;
        }
        let (node, create_time) = node_from_id(inode_id)?;
        Some(
            Arc::new(ProcfsInode::new_unattributed(node, mount_idx, create_time)) as Arc<dyn Inode>,
        )
    }

    fn fs_pread_inode(
        &self,
        node_id: u32,
        offset: u64,
        buf: &mut [u8],
        subject: SubjectId,
    ) -> KernelResult<usize> {
        if !self.is_ready() {
            return Err(KernelError::NotInitialized);
        }
        let (node, create_time) = node_from_id(node_id).ok_or(KernelError::FileNotFound)?;
        ProcfsInode::new(node, 0, subject, create_time).read(offset, buf, subject.raw())
    }

    fn fs_sync(&self) -> KernelResult<()> {
        Ok(())
    }
}
