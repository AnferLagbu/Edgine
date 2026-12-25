#![deny(unsafe_code)]
#![deny(missing_docs)]

use crate::functions::fs::egfs::egfs_service::{EgfsService, get_egfs};
use crate::functions::fs::inode::Inode;
use crate::functions::fs::{
    KernelError, KernelResult, SubjectId, VfsFileType, VfsSeekWhence, VfsStat,
};

fn xattr_error(code: i32) -> KernelError {
    match -code {
        17 => KernelError::AlreadyExists,
        34 => KernelError::RangeError,
        61 => KernelError::NoData,
        other => KernelError::from_i32(other),
    }
}

/// `EGFS` 文件 Inode — 以持久对象号寻址 (fd 仅用于打开时解析对象号)
pub struct EgfsInode {
    mount_idx: u32,
    rel_path: alloc::string::String,
    /// 打开时对应的 EGFS 对象号，供 `f*xattr` 在 unlink/rename 后仍定位对象。
    obj_id: u64,
}

impl EgfsInode {
    /// 由 fd、挂载索引与相对路径构造 EGFS inode。
    #[must_use]
    pub fn new(fd: u32, mount_idx: u32, rel_path: &str) -> Self {
        let obj_id = get_egfs().fd_obj_id(fd).unwrap_or(0);
        Self {
            mount_idx,
            rel_path: alloc::string::String::from(rel_path),
            obj_id,
        }
    }

    /// 由持久对象号还原 inode (fd 已关闭后仍可读写/取元数据).
    #[must_use]
    pub fn from_obj_id(obj_id: u64, mount_idx: u32) -> Self {
        Self {
            mount_idx,
            rel_path: alloc::string::String::new(),
            obj_id,
        }
    }
}

impl Inode for EgfsInode {
    fn read(&self, offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        if self.obj_id == 0 {
            return Err(KernelError::BadFd);
        }
        let result = get_egfs().read_obj_at(self.obj_id, offset, buf);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn write(&self, offset: u64, buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        if self.obj_id == 0 {
            return Err(KernelError::BadFd);
        }
        let result = get_egfs().write_obj_at(self.obj_id, offset, buf);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn stat(&self, pwm: u64) -> KernelResult<VfsStat> {
        let egfs = get_egfs();
        let object = if self.obj_id != 0 {
            egfs.stat_obj(self.obj_id)
        } else {
            None
        }
        .or_else(|| egfs.stat(&self.rel_path, pwm));
        object.map_or(Err(KernelError::FileNotFound), |obj| {
            Ok(VfsStat {
                node_id: crate::functions::intcast::low_u32_from_u64(obj.obj_id),
                mode: obj.access_bits,
                size: crate::functions::intcast::low_u32_from_u64(obj.size),
                owner_pwm: obj.owner_subject,
                group_pwm: obj.group_subject,
                perm: obj.access_bits,
                sensitivity: obj.label_level,
                atime: obj.atime,
                mtime: obj.mtime,
                ctime: obj.ctime,
                file_type: if obj.is_dir() {
                    VfsFileType::Dir.as_u8()
                } else {
                    VfsFileType::File.as_u8()
                },
                ..Default::default()
            })
        })
    }

    fn truncate(&self, size: u64, _pwm: u64) -> KernelResult<()> {
        let rc = get_egfs().truncate(&self.rel_path, size);
        if rc == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        let egfs = get_egfs();
        let file_size = if self.obj_id != 0 {
            egfs.stat_obj(self.obj_id).map(|obj| obj.size)
        } else {
            None
        }
        .or_else(|| egfs.stat(&self.rel_path, 0).map(|obj| obj.size))
        .unwrap_or(0);
        let new_offset = match whence {
            VfsSeekWhence::Set => offset.cast_unsigned(),
            VfsSeekWhence::Cur => current_offset.saturating_add(offset.cast_unsigned()),
            VfsSeekWhence::End => file_size.saturating_add(offset.cast_unsigned()),
        };
        Ok(new_offset)
    }

    fn is_dir(&self) -> bool {
        let egfs = get_egfs();
        let object = if self.obj_id != 0 {
            egfs.stat_obj(self.obj_id)
        } else {
            None
        }
        .or_else(|| egfs.stat(&self.rel_path, 0));
        object.is_some_and(|obj| obj.is_dir())
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        if self.rel_path.is_empty() && self.obj_id != 0 {
            // 根目录对象以空相对路径表示；非根对象缺路径时无法从平坦 ZAP 反查目录.
            let root_id = get_egfs().stat("", 0).map(|obj| obj.obj_id);
            if root_id != Some(self.obj_id) {
                return Err(KernelError::NotADirectory);
            }
        }
        let children = get_egfs()
            .list_dir_children(&self.rel_path)
            .ok_or(KernelError::NotADirectory)?;
        let index = crate::functions::intcast::usize_from_u64(offset);
        let Some((name, obj_id, is_dir)) = children.get(index) else {
            return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
        };
        let next = crate::functions::intcast::u64_from_usize(index.saturating_add(1));
        let file_type = if *is_dir {
            VfsFileType::Dir
        } else {
            VfsFileType::File
        };
        Ok((
            name.clone(),
            file_type,
            crate::functions::intcast::low_u32_from_u64(*obj_id),
            next,
        ))
    }

    fn io_control(&self, cmd: u32, arg: usize, pwm: u64) -> KernelResult<usize> {
        if !crate::functions::fs::egfs::uapi::is_egfs_ioctl(cmd) {
            return Err(KernelError::NotSupported);
        }
        let egfs = get_egfs();
        let Some(obj) = egfs.stat(&self.rel_path, pwm) else {
            return Err(KernelError::FileNotFound);
        };
        if !obj.is_dir() {
            return Err(KernelError::NotADirectory);
        }
        crate::functions::fs::egfs::uapi::dispatch_ioctl(
            egfs,
            cmd,
            crate::functions::intcast::u64_from_usize(arg),
            pwm,
        )
    }

    // B06-08: 显式覆盖 chmod/chown (委托给底层 EgfsData, 底层支持路径级权限修改)
    fn chmod(&self, mode: u16, pwm: u64) -> KernelResult<()> {
        let egfs = get_egfs();
        if egfs.chmod(&self.rel_path, mode, pwm) == 0 {
            Ok(())
        } else {
            Err(KernelError::PermissionDenied)
        }
    }

    fn chown(&self, owner_pwm: u64, group_pwm: u64, pwm: u64) -> KernelResult<()> {
        let egfs = get_egfs();
        if egfs.chown_ext(&self.rel_path, owner_pwm, group_pwm, pwm) == 0 {
            Ok(())
        } else {
            Err(KernelError::PermissionDenied)
        }
    }

    // B06-08 同源: 委托底层 EgfsData (按路径定位 DMU 对象并落盘)
    fn set_times(&self, atime: u64, mtime: u64, pwm: u64) -> KernelResult<()> {
        let egfs = get_egfs();
        egfs.set_times(&self.rel_path, atime, mtime, pwm)
    }

    fn node_id(&self) -> u32 {
        // 对象号而非 fd: dup/close/重开同一文件必须共享同一 pcache/inode 命名空间键,
        // 否则 mmap 写回与页缓存预读会命中错误对象.
        crate::functions::intcast::low_u32_from_u64(self.obj_id)
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }
    fn setxattr(&self, name: &str, value: &[u8], flags: u32, pwm: u64) -> KernelResult<()> {
        if self.obj_id == 0 {
            return Err(KernelError::BadFd);
        }
        let result = get_egfs().setxattr_obj_flags(self.obj_id, name, value, flags, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(xattr_error(result))
        }
    }

    fn getxattr(&self, name: &str, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        if self.obj_id == 0 {
            return Err(KernelError::BadFd);
        }
        let result = get_egfs().getxattr_obj(self.obj_id, name, buf, pwm);
        if result < 0 {
            Err(xattr_error(result))
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn listxattr(&self, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        if self.obj_id == 0 {
            return Err(KernelError::BadFd);
        }
        let result = get_egfs().listxattr_obj(self.obj_id, buf, pwm);
        if result < 0 {
            Err(xattr_error(result))
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn removexattr(&self, name: &str, pwm: u64) -> KernelResult<()> {
        if self.obj_id == 0 {
            return Err(KernelError::BadFd);
        }
        let result = get_egfs().removexattr_obj(self.obj_id, name, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(xattr_error(result))
        }
    }
}

// ============================================================================
// E6-4: FileSystem trait 实现
// ============================================================================

impl crate::functions::fs::FileSystem for EgfsService {
    fn name(&self) -> &'static str {
        "egfs"
    }

    fn fs_init(&self) -> crate::functions::fs::KernelResult<()> {
        if !self.is_initialized() {
            self.init();
        }
        Ok(())
    }

    fn fs_mount(&self, _path: &str) -> crate::functions::fs::KernelResult<()> {
        if !self.is_initialized() {
            self.init();
        }
        Ok(())
    }

    fn fs_format(&self) -> crate::functions::fs::KernelResult<()> {
        // DECISION-K 项 6: 封装原 privileged fsformat 路径的字段级访问,
        // 磁盘选择策略 (已发现驱动器优先, 回退启动盘) 归 functions.
        self.format_primary_drive();
        if self.is_disk_mode() {
            Ok(())
        } else {
            Err(crate::functions::fs::KernelError::NotSupported)
        }
    }

    fn fs_open(
        &self,
        rel_path: &str,
        flags: u32,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<alloc::sync::Arc<dyn crate::functions::fs::inode::Inode>>
    {
        let pwm = subject.raw();
        match self.open(rel_path, flags, pwm) {
            Ok(fd) => Ok(alloc::sync::Arc::new(EgfsInode::new(
                fd.cast_unsigned(),
                0,
                rel_path,
            ))),
            Err(e) => Err(e),
        }
    }

    fn fs_close(&self, handle: u32) -> crate::functions::fs::KernelResult<()> {
        let result = self.close(handle);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_create(
        &self,
        parent_path: &str,
        name: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<alloc::sync::Arc<dyn crate::functions::fs::inode::Inode>>
    {
        let pwm = subject.raw();
        // EGFS 为平坦命名空间: 父路径与文件名拼成单一 ZAP 键, 与 fs_open 同一权威.
        // 缺此 override 会走 trait 默认 NotSupported, 令 VFS 建文件路径 (write_file_kernel /
        // initramfs 解包) 对每个常规文件静默失败.
        let path = alloc::format!("{}/{}", parent_path.trim_end_matches('/'), name);
        // 0x0102 = O_CREAT | O_RDWR
        self.fs_open(&path, 0x0102, SubjectId::new(pwm))
    }

    fn fs_read(
        &self,
        handle: u32,
        offset: u64,
        buf: &mut [u8],
        _subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<usize> {
        let _ = offset;
        let result = self.read(
            handle,
            buf,
            crate::functions::intcast::low_u32_from_usize(buf.len()),
        );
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
        _subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<usize> {
        let _ = offset;
        let result = self.write(
            handle,
            buf,
            crate::functions::intcast::low_u32_from_usize(buf.len()),
        );
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_stat(
        &self,
        rel_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<crate::functions::fs::VfsStat> {
        let pwm = subject.raw();
        self.stat(rel_path, pwm)
            .map_or(Err(KernelError::FileNotFound), |obj| {
                Ok(crate::functions::fs::VfsStat {
                    node_id: crate::functions::intcast::low_u32_from_u64(obj.obj_id),
                    mode: obj.access_bits,
                    size: crate::functions::intcast::low_u32_from_u64(obj.size),
                    owner_pwm: obj.owner_subject,
                    group_pwm: obj.group_subject,
                    perm: obj.access_bits,
                    sensitivity: obj.label_level,
                    atime: obj.atime,
                    mtime: obj.mtime,
                    ctime: obj.ctime,
                    file_type: if obj.is_dir() {
                        crate::privileged::fs::VfsFileType::Dir.as_u8()
                    } else if obj.obj_type
                        == crate::functions::fs::egfs::core::dmu::EgfsObjType::Symlink
                    {
                        crate::privileged::fs::VfsFileType::Symlink.as_u8()
                    } else {
                        crate::privileged::fs::VfsFileType::File.as_u8()
                    },
                    ..Default::default()
                })
            })
    }

    // POSIX utimensat 通路: 委托 EgfsData::set_times (按路径定位 DMU 对象)
    fn fs_utimensat(
        &self,
        rel_path: &str,
        atime: u64,
        mtime: u64,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        self.set_times(rel_path, atime, mtime, pwm)
    }

    fn fs_statfs(&self) -> crate::functions::fs::KernelResult<crate::functions::fs::VfsStatFs> {
        let data = self.data();
        let block_size = data.spa.config.lock().block_size;
        let bsz = u64::from(block_size.max(1));
        let (mut total_bytes, mut free_bytes) = (0u64, 0u64);
        {
            let metaslabs = data.spa.metaslabs.lock();
            for ms in metaslabs.iter() {
                total_bytes = total_bytes
                    .saturating_add(ms.space.load(core::sync::atomic::Ordering::Acquire));
                free_bytes = free_bytes
                    .saturating_add(ms.free_space.load(core::sync::atomic::Ordering::Acquire));
            }
        }
        Ok(crate::functions::fs::VfsStatFs::new(
            0x4547_4653,
            block_size,
            total_bytes / bsz,
            free_bytes / bsz,
            0,
            0,
        ))
    }

    fn fs_chmod(
        &self,
        rel_path: &str,
        mode: u16,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.chmod(rel_path, mode, pwm);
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
    ) -> crate::functions::fs::KernelResult<()> {
        let owner_pwm = owner_subject.raw();
        let group_pwm = group_subject.raw();
        let pwm = subject.raw();
        let result = self.chown_ext(rel_path, owner_pwm, group_pwm, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::PermissionDenied)
        }
    }

    fn fs_mkdir(
        &self,
        rel_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.mkdir(rel_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_unlink(
        &self,
        rel_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.unlink(rel_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::FileNotFound)
        }
    }

    fn fs_rmdir(
        &self,
        rel_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.unlink(rel_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::FileNotFound)
        }
    }

    fn fs_rename(
        &self,
        old_path: &str,
        new_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.rename(old_path, new_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_readdir(
        &self,
        _handle: u32,
        _offset: u64,
        _entry: &mut crate::functions::fs::VfsDirEntry,
    ) -> crate::functions::fs::KernelResult<bool> {
        Err(KernelError::NotSupported)
    }

    fn fs_symlink(
        &self,
        target: &str,
        link_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.symlink(target, link_path, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn fs_readlink(
        &self,
        rel_path: &str,
        buf: &mut [u8],
    ) -> crate::functions::fs::KernelResult<usize> {
        let result = self.readlink(rel_path, buf, 0);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_link(
        &self,
        old_path: &str,
        new_path: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = self.link(old_path, new_path, pwm);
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
        whence: crate::functions::fs::VfsSeekWhence,
        _current: u64,
    ) -> crate::functions::fs::KernelResult<u64> {
        let result = self.seek(handle, offset, whence as u32);
        if result < 0 {
            Err(KernelError::InvalidArgument)
        } else {
            Ok(result.cast_unsigned())
        }
    }

    // P3-I-18: trait fs_sync 包装 self.sync() (i32 → KernelResult<()>).
    fn fs_sync(&self) -> crate::functions::fs::KernelResult<()> {
        let r = self.sync();
        if r == 0 { Ok(()) } else { Err(KernelError::Io) }
    }

    fn fs_pread_inode(
        &self,
        node_id: u32,
        offset: u64,
        buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        let result = get_egfs().read_obj_at(u64::from(node_id), offset, buf);
        if result < 0 {
            Err(KernelError::Io)
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_resolve_inode(
        &self,
        inode_id: u32,
        mount_idx: u32,
    ) -> Option<alloc::sync::Arc<dyn crate::functions::fs::inode::Inode>> {
        Some(alloc::sync::Arc::new(EgfsInode::from_obj_id(
            u64::from(inode_id),
            mount_idx,
        )))
    }

    // ---- 扩展属性 ----

    fn fs_setxattr(
        &self,
        rel_path: &str,
        name: &str,
        value: &[u8],
        flags: u32,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = get_egfs().setxattr_with_flags(rel_path, name, value, flags, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(xattr_error(result))
        }
    }

    fn fs_getxattr(
        &self,
        rel_path: &str,
        name: &str,
        buf: &mut [u8],
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<usize> {
        let pwm = subject.raw();
        let result = get_egfs().getxattr(rel_path, name, buf, pwm);
        if result < 0 {
            Err(xattr_error(result))
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_listxattr(
        &self,
        rel_path: &str,
        buf: &mut [u8],
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<usize> {
        let pwm = subject.raw();
        let result = get_egfs().listxattr(rel_path, buf, pwm);
        if result < 0 {
            Err(xattr_error(result))
        } else {
            Ok(crate::functions::intcast::usize_from_i32(result))
        }
    }

    fn fs_removexattr(
        &self,
        rel_path: &str,
        name: &str,
        subject: SubjectId,
    ) -> crate::functions::fs::KernelResult<()> {
        let pwm = subject.raw();
        let result = get_egfs().removexattr(rel_path, name, pwm);
        if result == 0 {
            Ok(())
        } else {
            Err(xattr_error(result))
        }
    }
}
