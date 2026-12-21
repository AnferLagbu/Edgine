#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。
//! exFAT `FileSystem` trait 实现

use super::read::ExfatFs;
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

/// exFAT 文件 Inode — 直接持有 cluster 编号
pub struct ExfatInode {
    cluster: u32,
    mount_idx: u32,
    is_dir: bool,
}

impl ExfatInode {
    /// 由起始簇号与挂载索引构造 exFAT inode。
    #[must_use]
    pub fn new(cluster: u32, mount_idx: u32, is_dir: bool) -> Self {
        Self {
            cluster,
            mount_idx,
            is_dir,
        }
    }
}

impl Inode for ExfatInode {
    fn read(&self, offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        fs.read_file(self.cluster, offset, buf)
    }

    fn write(&self, offset: u64, buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        fs.write_file(self.cluster, offset, buf)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        let file_type = if self.is_dir {
            crate::functions::fs::VfsFileType::Dir
        } else {
            crate::functions::fs::VfsFileType::File
        };
        Ok(VfsStat {
            node_id: self.cluster,
            mode: if self.is_dir { 0o040_755 } else { 0o100_777 },
            perm: if self.is_dir { 0o755 } else { 0o777 },
            file_type: file_type.as_u8(),
            ..VfsStat::default()
        })
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        let new_offset = match whence {
            VfsSeekWhence::Set => offset.cast_unsigned(),
            // exFAT 简化: 无 size 信息, Cur/End 均按当前偏移起算
            VfsSeekWhence::Cur | VfsSeekWhence::End => {
                current_offset.saturating_add(offset.cast_unsigned())
            }
        };
        Ok(new_offset)
    }

    fn is_dir(&self) -> bool {
        self.is_dir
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
        if !self.is_dir {
            return Err(KernelError::NotADirectory);
        }
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;
        let entries = fs.list_dir(self.cluster)?;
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
    // 伪装成功 (与 B1 同类"静默成功"风险) — 删覆写后落回 trait 默认
    // `Err(KernelError::NotSupported)`, 如实上报"不支持"。
    //
    // exFAT 正式任务 (C1/T6-③; 登记 docs/plan/archive/audit-fix-09-hard-rules-deadcode.md D-5)
    // 三项前置仍缺:
    //   1. 无目录项定位 — `ExfatFs::lookup_path` 只返回首簇号, 丢弃目录项
    //      所在扇区偏移, 无法回写条目 (exfat/read.rs);
    //   2. 无时间戳编解码 — `ExfatDirEntry` 未解析 exFAT 时间戳 (2 秒精度
    //      + 10ms + UTC 偏移) 且无 SetChecksum 重算 (exfat/dir.rs);
    //   3. 无验证载体 — `ExfatFileSystem` 未注册到任何文件系统表, 且无
    //      exFAT 镜像/块设备 mock.

    fn node_id(&self) -> u32 {
        self.cluster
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

        let (cluster, is_dir) = fs.lookup_path(rel_path)?;

        Ok(alloc::sync::Arc::new(ExfatInode::new(cluster, 0, is_dir)))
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

        fs.read_file(handle, offset, buf)
    }

    fn fs_write(
        &self,
        handle: u32,
        offset: u64,
        buf: &[u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;

        fs.write_file(handle, offset, buf)
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        let fs_guard = EXFAT_FS.lock();
        let fs = fs_guard.as_ref().ok_or(KernelError::NotInitialized)?;

        let (cluster, is_dir) = fs.lookup_path(rel_path)?;

        Ok(VfsStat {
            node_id: cluster,
            mode: if is_dir { 0o040_755 } else { 0o100_777 },
            uid: 0,
            gid: 0,
            size: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            owner_pwm: 0,
            group_pwm: 0,
            perm: if is_dir { 0o755 } else { 0o777 },
            file_type: if is_dir {
                crate::functions::fs::VfsFileType::Dir.as_u8()
            } else {
                crate::functions::fs::VfsFileType::File.as_u8()
            },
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
        Ok(())
    }

    fn fs_chown(
        &self,
        _rel_path: &str,
        _owner_subject: SubjectId,
        _group_subject: SubjectId,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Ok(())
    }

    fn fs_mkdir(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_unlink(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_rmdir(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_rename(&self, _old_path: &str, _new_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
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

    // L4 重构: 扩展方法实现 (override trait 默认实现)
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
        Some(alloc::sync::Arc::new(ExfatInode::new(
            inode_id, mount_idx, false,
        )))
    }
}

/// 初始化 exFAT 文件系统
pub fn init() {
    // exFAT 需要手动挂载
}
