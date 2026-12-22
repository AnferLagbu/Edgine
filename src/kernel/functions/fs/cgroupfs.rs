#![deny(unsafe_code)]
#![deny(missing_docs)]
//! cgroupfs — 控制组层级在真实 VFS 上的目录视图
//!
//! ## 职责
//!
//! - 把 privileged `CgroupSubsystem` 的 cgroup 层级映射为可挂载的 VFS 文件系统；
//! - 每个目录 inode 携带对应 cgroup 编号，供 `clone3(CLONE_INTO_CGROUP)`
//!   从已打开的目录 fd 解析目标 cgroup；
//! - `mkdir` / `rmdir` 直接增删 cgroup 层级；`readdir` / `stat` / `resolve`
//!   从同一份子系统状态读取，不另建第二套 cgroup 表。
//!
//! ## 边界
//!
//! - 当前只暴露目录树；控制接口文件（`cgroup.procs` 等）尚未接线，不伪造
//!   可读/可写文件节点。
//! - 目录属主固定为 PWM 0，模式 0755；创建/删除目录要求 SYSTEM 域
//!   `CAP_SYS_ADMIN`。
//! - 目录 fd 被打开后若其 cgroup 被 `rmdir`，`Inode::cgroup_id` 仍返回旧编号；
//!   `clone3` 解析时再查子系统，目标已消失返回 `ENOENT`。

use alloc::sync::Arc;

use super::authorize;
use super::inode::Inode;
use super::vfs_types::{
    FileSystem, KernelError, KernelResult, SubjectId, VfsDirEntry, VfsFileType, VfsOpenFlags,
    VfsSeekWhence, VfsStat,
};
use crate::functions::intcast::low_u32_from_u64;
use crate::privileged::proc::cgroup::{
    CgroupSubsystem, Errno as CgroupErrno, cgroup_is_initialized, cgroup_subsystem,
};

/// 节点号低位编码：低 2 位留给节点种类（当前目录唯一，固定 0）.
const NODE_KIND_SHIFT: u32 = 2;

/// 全局 cgroupfs 单例 — 注册到 VFS 注册表.
pub static CGROUP_FS: CgroupFs = CgroupFs;

/// cgroupfs 的 `FileSystem` 实现（无状态；层级状态在 `CgroupSubsystem`）.
pub struct CgroupFs;

impl CgroupFs {
    /// 构造实例.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// 子系统是否已按启动顺序初始化.
    fn ready_subsystem() -> KernelResult<&'static CgroupSubsystem> {
        if cgroup_is_initialized() {
            Ok(cgroup_subsystem())
        } else {
            Err(KernelError::NotInitialized)
        }
    }
}

impl Default for CgroupFs {
    fn default() -> Self {
        Self::new()
    }
}

/// 把相对路径解析为 cgroup 编号（根为 0）.
fn resolve_cgroup_path(subsystem: &CgroupSubsystem, rel_path: &str) -> KernelResult<u64> {
    let path = rel_path.trim_start_matches('/');
    if path.is_empty() {
        return Ok(0);
    }
    let mut current = 0u64;
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(KernelError::InvalidArgument);
        }
        current = subsystem
            .child_by_name(current, component)
            .ok_or(KernelError::FileNotFound)?;
    }
    Ok(current)
}

/// 目录 cgroup 编号 → 稳定 VFS 节点号（根 cgroup 0 映射为非零节点号 4）.
fn dir_node_id(cgroup_id: u64) -> u32 {
    low_u32_from_u64(cgroup_id.saturating_add(1)) << NODE_KIND_SHIFT
}

/// VFS 节点号 → 目录 cgroup 编号.
fn cgroup_id_from_node_id(node_id: u32) -> Option<u64> {
    if node_id & ((1 << NODE_KIND_SHIFT) - 1) != 0 {
        return None;
    }
    let stored = node_id >> NODE_KIND_SHIFT;
    Some(u64::from(stored.checked_sub(1)?))
}

/// 把 `fs_mkdir` 的完整相对路径拆成父路径与新目录名.
fn split_parent_name(rel_path: &str) -> KernelResult<(&str, &str)> {
    let path = rel_path.trim_start_matches('/');
    if path.is_empty() || path.ends_with('/') {
        return Err(KernelError::InvalidArgument);
    }
    match path.rsplit_once('/') {
        Some((parent, name)) => {
            if name.is_empty() {
                Err(KernelError::InvalidArgument)
            } else {
                Ok((parent, name))
            }
        }
        None => Ok(("", path)),
    }
}

/// cgroup 子系统错误 → VFS `KernelError`.
fn map_cgroup_error(errno: CgroupErrno) -> KernelError {
    match errno {
        CgroupErrno::Eperm => KernelError::PermissionDenied,
        CgroupErrno::Enoent => KernelError::FileNotFound,
        CgroupErrno::Eagain => KernelError::WouldBlock,
        CgroupErrno::Enomem => KernelError::NoMemory,
        CgroupErrno::Ebusy => KernelError::Busy,
        CgroupErrno::Einval => KernelError::InvalidArgument,
        CgroupErrno::Eexist => KernelError::AlreadyExists,
    }
}

/// cgroup 目录的公开属性.
fn stat_for(cgroup_id: u64) -> VfsStat {
    VfsStat {
        node_id: dir_node_id(cgroup_id),
        mode: 0o040_755,
        uid: 0,
        gid: 0,
        size: 0,
        owner_pwm: 0,
        group_pwm: 0,
        perm: 0o755,
        file_type: VfsFileType::Dir.as_u8(),
        rdev: 0,
        sensitivity: 0,
        ..VfsStat::default()
    }
}

/// 已打开的 cgroup 目录 inode.
struct CgroupDirInode {
    cgroup_id: u64,
    mount_idx: u32,
}

impl CgroupDirInode {
    fn new(cgroup_id: u64, mount_idx: u32) -> Self {
        Self {
            cgroup_id,
            mount_idx,
        }
    }

    /// 目录对应的 cgroup 仍存在时返回 `Ok(())`.
    fn ensure_live(&self) -> KernelResult<()> {
        let subsystem = CgroupFs::ready_subsystem()?;
        if subsystem.find(self.cgroup_id).is_some() {
            Ok(())
        } else {
            Err(KernelError::FileNotFound)
        }
    }
}

impl Inode for CgroupDirInode {
    fn read(&self, _offset: u64, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::IsDirectory)
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::IsDirectory)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        self.ensure_live()?;
        Ok(stat_for(self.cgroup_id))
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::IsDirectory)
    }

    fn seek(
        &self,
        _offset: i64,
        _whence: VfsSeekWhence,
        _current_offset: u64,
    ) -> KernelResult<u64> {
        Err(KernelError::IsDirectory)
    }

    fn is_dir(&self) -> bool {
        true
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        self.ensure_live()?;
        let subsystem = CgroupFs::ready_subsystem()?;
        let children = subsystem
            .children_snapshot(self.cgroup_id)
            .ok_or(KernelError::FileNotFound)?;
        let index = usize::try_from(offset).map_err(|_| KernelError::InvalidArgument)?;
        let Some((child_id, name)) = children.get(index) else {
            return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
        };
        Ok((
            name.clone(),
            VfsFileType::Dir,
            dir_node_id(*child_id),
            offset.saturating_add(1),
        ))
    }

    fn chmod(&self, _mode: u16, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn chown(&self, _owner_pwm: u64, _group_pwm: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn node_id(&self) -> u32 {
        dir_node_id(self.cgroup_id)
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }

    fn pread_inode(&self, _offset: u64, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::IsDirectory)
    }

    fn cgroup_id(&self) -> Option<u64> {
        Some(self.cgroup_id)
    }
}

impl FileSystem for CgroupFs {
    fn name(&self) -> &'static str {
        "cgroupfs"
    }

    fn fs_init(&self) -> KernelResult<()> {
        Self::ready_subsystem().map(|_| ())
    }

    fn fs_mount(&self, _path: &str) -> KernelResult<()> {
        Self::ready_subsystem().map(|_| ())
    }

    fn fs_open(
        &self,
        rel_path: &str,
        flags: u32,
        _subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        let subsystem = Self::ready_subsystem()?;
        let cgroup_id = resolve_cgroup_path(subsystem, rel_path)?;
        let write_bits =
            VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::RDWR.bits() | VfsOpenFlags::TRUNC.bits();
        if flags & write_bits != 0 {
            return Err(KernelError::IsDirectory);
        }
        Ok(Arc::new(CgroupDirInode::new(cgroup_id, 0)) as Arc<dyn Inode>)
    }

    fn fs_close(&self, _handle: u32) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_read(
        &self,
        _handle: u32,
        _offset: u64,
        _buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn fs_write(
        &self,
        _handle: u32,
        _offset: u64,
        _buf: &[u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        let subsystem = Self::ready_subsystem()?;
        let cgroup_id = resolve_cgroup_path(subsystem, rel_path)?;
        Ok(stat_for(cgroup_id))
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

    fn fs_mkdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        authorize::require_system_admin(subject)?;
        let subsystem = Self::ready_subsystem()?;
        let (parent_path, name) = split_parent_name(rel_path)?;
        let parent_id = resolve_cgroup_path(subsystem, parent_path)?;
        subsystem
            .create_named_child(parent_id, name)
            .map(|_| ())
            .map_err(map_cgroup_error)
    }

    fn fs_unlink(&self, _rel_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::PermissionDenied)
    }

    fn fs_rmdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        authorize::require_system_admin(subject)?;
        let subsystem = Self::ready_subsystem()?;
        let path = rel_path.trim_matches('/');
        if path.is_empty() {
            return Err(KernelError::Busy);
        }
        let cgroup_id = resolve_cgroup_path(subsystem, path)?;
        subsystem.remove_cgroup(cgroup_id).map_err(map_cgroup_error)
    }

    fn fs_rename(&self, _old_path: &str, _new_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_readdir(
        &self,
        _handle: u32,
        _offset: u64,
        _entry: &mut VfsDirEntry,
    ) -> KernelResult<bool> {
        Err(KernelError::NotSupported)
    }

    fn fs_resolve_path(&self, rel_path: &str) -> Option<u32> {
        let subsystem = Self::ready_subsystem().ok()?;
        resolve_cgroup_path(subsystem, rel_path)
            .ok()
            .map(dir_node_id)
    }

    fn fs_resolve_inode(&self, inode_id: u32, mount_idx: u32) -> Option<Arc<dyn Inode>> {
        let subsystem = Self::ready_subsystem().ok()?;
        let cgroup_id = cgroup_id_from_node_id(inode_id)?;
        subsystem.find(cgroup_id)?;
        Some(Arc::new(CgroupDirInode::new(cgroup_id, mount_idx)) as Arc<dyn Inode>)
    }

    fn fs_pread_inode(
        &self,
        _node_id: u32,
        _offset: u64,
        _buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        Err(KernelError::IsDirectory)
    }

    fn fs_sync(&self) -> KernelResult<()> {
        Ok(())
    }

    fn fs_create(
        &self,
        _parent_path: &str,
        _name: &str,
        _subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        Err(KernelError::PermissionDenied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn node_id_round_trips_cgroup_ids() {
        for cgroup_id in [0u64, 1, 17, 4096] {
            let node_id = dir_node_id(cgroup_id);
            assert_ne!(node_id, 0);
            assert_eq!(cgroup_id_from_node_id(node_id), Some(cgroup_id));
        }
        assert_eq!(cgroup_id_from_node_id(1), None, "低两位非目录类型必须拒绝");
        assert_eq!(cgroup_id_from_node_id(0), None, "节点号 0 不是合法目录");
    }

    #[test]
    fn split_parent_name_handles_root_and_nested_paths() {
        assert_eq!(split_parent_name("group").unwrap(), ("", "group"));
        assert_eq!(
            split_parent_name("parent/child").unwrap(),
            ("parent", "child")
        );
        assert!(split_parent_name("").is_err());
        assert!(split_parent_name("parent/").is_err());
    }

    #[test]
    fn cgroup_vfs_round_trip_uses_shared_subsystem() {
        crate::privileged::proc::cgroup::cgroup_init();
        let fs = CgroupFs::new();
        let subject = SubjectId::new(0);
        let name = "cgroupfs_unit_test";
        let _ = fs.fs_rmdir(name, subject);
        fs.fs_mkdir(name, subject).expect("mkdir cgroup");
        let node_id = fs.fs_resolve_path(name).expect("resolve cgroup");
        let cgroup_id = cgroup_subsystem()
            .child_by_name(0, name)
            .expect("subsystem 必须持有同一目录");
        let inode = fs.fs_open(name, 0, subject).expect("open cgroup dir");
        assert_eq!(
            inode.cgroup_id(),
            Some(cgroup_id),
            "目录 inode 必须携带 cgroup 编号"
        );
        assert_eq!(inode.node_id(), node_id);
        let entries = fs.fs_resolve_inode(dir_node_id(0), 0).expect("root inode");
        let mut names = Vec::new();
        let mut offset = 0u64;
        loop {
            let (entry, _, _, next) = entries.readdir(offset).expect("readdir root");
            if next == 0 {
                break;
            }
            names.push(entry);
            offset = next;
        }
        assert!(names.iter().any(|n| n == name), "根目录必须列出子 cgroup");
        assert_eq!(
            fs.fs_rmdir(name, SubjectId::new(1)),
            Err(KernelError::PermissionDenied)
        );
        fs.fs_rmdir(name, subject).expect("rmdir cgroup");
        assert!(fs.fs_resolve_path(name).is_none());
        assert!(inode.stat(0).is_err(), "删除后旧 inode 必须报告目标不存在");
    }
}
