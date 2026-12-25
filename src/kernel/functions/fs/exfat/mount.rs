#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//! exFAT `FileSystem` trait 实现

use super::read::{ExfatFs, ExfatMeta};
use crate::functions::fs::KernelError;
use crate::functions::fs::vfs_types::{
    FileSystem, KernelResult, SubjectId, VfsDirEntry, VfsSeekWhence, VfsStat, VfsStatFs,
};
use crate::privileged::sync::IrqSpinLock as Mutex;

/// exFAT 文件系统实例 (全局单例)
static EXFAT_FS: Mutex<Option<ExfatFs>> = Mutex::new(None);

// ============================================================================
// ExfatInode — exFAT 文件 Inode 实现
// ============================================================================

use crate::functions::fs::inode::Inode;

/// exFAT 文件 Inode — 持有目录项解析出的元数据与起始簇号.
pub struct ExfatInode {
    meta: ExfatMeta,
    mount_idx: u32,
}

impl ExfatInode {
    /// 由起始簇号、挂载索引与目录标志构造 (无大小信息; 用于仅有 node id 的恢复路径).
    #[must_use]
    pub fn new(cluster: u32, mount_idx: u32, is_dir: bool) -> Self {
        Self {
            meta: ExfatMeta {
                first_cluster: cluster,
                is_dir,
                size: 0,
                valid_size: 0,
                attributes: if is_dir { 0x10 } else { 0 },
                atime: 0,
                mtime: 0,
                ctime: 0,
            },
            mount_idx,
        }
    }

    /// 由完整元数据构造 inode.
    #[must_use]
    pub fn from_meta(meta: ExfatMeta, mount_idx: u32) -> Self {
        Self { meta, mount_idx }
    }
}

impl Inode for ExfatInode {
    fn read(&self, offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        fs.read_file(self.meta.first_cluster, self.meta.size, offset, buf)
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let _fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        // exFAT 写路径需同步更新目录项 DataLength/ValidDataLength/SetChecksum 与
        // 分配位图; 在完整实现前明确拒绝, 不再执行不更新目录项的裸簇写入.
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        let file_type = if self.meta.is_dir {
            crate::functions::fs::VfsFileType::Dir
        } else {
            crate::functions::fs::VfsFileType::File
        };
        Ok(VfsStat {
            node_id: self.meta.first_cluster,
            mode: if self.meta.is_dir {
                0o040_755
            } else {
                0o100_777
            },
            uid: 0,
            gid: 0,
            size: u32::try_from(self.meta.size).unwrap_or(u32::MAX),
            atime: self.meta.atime,
            mtime: self.meta.mtime,
            ctime: self.meta.ctime,
            owner_pwm: 0,
            group_pwm: 0,
            perm: if self.meta.is_dir { 0o755 } else { 0o777 },
            file_type: file_type.as_u8(),
            rdev: 0,
            sensitivity: 0,
        })
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        match whence {
            VfsSeekWhence::Set => u64::try_from(offset).map_err(|_| KernelError::InvalidArgument),
            VfsSeekWhence::Cur => current_offset
                .checked_add_signed(offset)
                .ok_or(KernelError::InvalidArgument),
            VfsSeekWhence::End => self
                .meta
                .size
                .checked_add_signed(offset)
                .ok_or(KernelError::InvalidArgument),
        }
    }

    fn is_dir(&self) -> bool {
        self.meta.is_dir
    }

    fn readdir(
        &self,
        offset: u64,
    ) -> KernelResult<(
        alloc::string::String,
        crate::functions::fs::VfsFileType,
        u32,
        u64,
    )> {
        if !self.meta.is_dir {
            return Err(KernelError::NotADirectory);
        }
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        let entries = fs.list_dir(self.meta.first_cluster)?;
        let idx = crate::functions::intcast::usize_from_u64(offset);
        let Some(item) = entries.get(idx) else {
            return Ok((
                alloc::string::String::new(),
                crate::functions::fs::VfsFileType::File,
                0,
                0,
            ));
        };
        Ok((
            item.name.clone(),
            if item.is_dir {
                crate::functions::fs::VfsFileType::Dir
            } else {
                crate::functions::fs::VfsFileType::File
            },
            item.first_cluster,
            offset.saturating_add(1),
        ))
    }

    // `set_times` 刻意不覆写: 原覆写直接 `Ok(())` 既不写回也不做事, 对上层
    // 伪装成功; 落回 trait 默认 `Err(KernelError::NotSupported)`, 如实上报不支持。
    // 写路径(创建/改大小/改时间戳/SetChecksum)仍是后续独立工作.

    fn node_id(&self) -> u32 {
        self.meta.first_cluster
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }
}

/// exFAT `FileSystem` trait 实现
pub struct ExfatFileSystem;

impl FileSystem for ExfatFileSystem {
    fn name(&self) -> &'static str {
        "exfat"
    }

    fn fs_init(&self) -> KernelResult<()> {
        Ok(())
    }

    fn fs_mount(&self, _path: &str) -> KernelResult<()> {
        let fs = ExfatFs::open(0).map_err(|_| KernelError::Io)?;
        let mut guard = EXFAT_FS.lock();
        *guard = Some(fs);
        Ok(())
    }

    fn fs_open(
        &self,
        rel_path: &str,
        _flags: u32,
        _subject: SubjectId,
    ) -> KernelResult<alloc::sync::Arc<dyn crate::functions::fs::inode::Inode>> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;

        let meta = fs.lookup_meta(rel_path)?;
        Ok(alloc::sync::Arc::new(ExfatInode::from_meta(meta, 0)))
    }

    fn fs_close(&self, _handle: u32) -> KernelResult<()> {
        Ok(())
    }

    fn fs_read(
        &self,
        handle: u32,
        offset: u64,
        buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;

        let meta = fs
            .meta_by_cluster(handle)
            .ok_or(KernelError::FileNotFound)?;
        fs.read_file(meta.first_cluster, meta.size, offset, buf)
    }

    fn fs_write(
        &self,
        _handle: u32,
        _offset: u64,
        _buf: &[u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let _fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;

        let meta = fs.lookup_meta(rel_path)?;
        let file_type = if meta.is_dir {
            crate::functions::fs::VfsFileType::Dir
        } else {
            crate::functions::fs::VfsFileType::File
        };

        Ok(VfsStat {
            node_id: meta.first_cluster,
            mode: if meta.is_dir { 0o040_755 } else { 0o100_777 },
            uid: 0,
            gid: 0,
            size: u32::try_from(meta.size).unwrap_or(u32::MAX),
            atime: meta.atime,
            mtime: meta.mtime,
            ctime: meta.ctime,
            owner_pwm: 0,
            group_pwm: 0,
            perm: if meta.is_dir { 0o755 } else { 0o777 },
            file_type: file_type.as_u8(),
            rdev: 0,
            sensitivity: 0,
        })
    }

    fn fs_statfs(&self) -> KernelResult<VfsStatFs> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        let sb = &fs.super_block;
        let cluster_size = sb.bytes_per_sector() * sb.sectors_per_cluster();
        let total = u64::from(sb.cluster_count);
        let free = crate::functions::fs::exfat::alloc::count_free_clusters(fs.device_idx, sb);
        Ok(VfsStatFs::new(0x2011_BAB0, cluster_size, total, free, 0, 0))
    }

    fn fs_chmod(&self, _rel_path: &str, _mode: u16, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_chown(
        &self,
        _rel_path: &str,
        _owner_subject: SubjectId,
        _group_subject: SubjectId,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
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

    fn fs_readdir(&self, handle: u32, offset: u64, entry: &mut VfsDirEntry) -> KernelResult<bool> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;

        let entries = fs.list_dir(handle)?;
        let idx = crate::functions::intcast::usize_from_u64(offset);
        let Some(item) = entries.get(idx) else {
            return Ok(false);
        };

        entry.node = item.first_cluster;
        entry.file_type = if item.is_dir {
            crate::functions::fs::VfsFileType::Dir.as_u8()
        } else {
            crate::functions::fs::VfsFileType::File.as_u8()
        };
        entry.set_name(&item.name);

        Ok(true)
    }

    fn fs_symlink(&self, _target: &str, _link_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_readlink(&self, _rel_path: &str, _buf: &mut [u8]) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn fs_link(&self, _old_path: &str, _new_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_resolve_inode(
        &self,
        inode_id: u32,
        mount_idx: u32,
    ) -> Option<alloc::sync::Arc<dyn crate::functions::fs::inode::Inode>> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref()?;
        if let Some(meta) = fs.meta_by_cluster(inode_id) {
            Some(alloc::sync::Arc::new(ExfatInode::from_meta(
                meta, mount_idx,
            )))
        } else {
            Some(alloc::sync::Arc::new(ExfatInode::new(
                inode_id, mount_idx, false,
            )))
        }
    }
}

/// 初始化 exFAT 文件系统
pub fn init() {
    // exFAT 需要手动挂载
}
