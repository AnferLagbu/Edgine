//! EGFS Linux FUSE 适配器（E5）.
//!
//! 复用可移植核心 [`Egfs`] 实例，把 FUSE 的 inode/fd 语义映射到 EGFS 平坦命名空间:
//! - FUSE inode 由 DMU 对象号派生（`ino = obj_id + 2`，根固定 1）；
//! - 目录列表由平坦路径键前缀合成，显式 `mkdir` 目录同时登记为真实目录对象；
//! - 读/写通过核心 fd + `seek_file` 实现按偏移访问；
//! - 快照控制面支持 `FUSE_IOCTL` 与本地 Unix socket 两套入口；
//! - 仅用于跨 OS 验证，不追求内核模块级性能。

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use edgine::kernel::functions::fs::egfs::dmu::{EgfsDmuObject, EgfsObjType};
use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::error::EgfsError;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;
use egfs_uapi::{
    EGFS_IOC_SNAPSHOT_CLONE, EGFS_IOC_SNAPSHOT_CREATE, EGFS_IOC_SNAPSHOT_DESTROY,
    EGFS_IOC_SNAPSHOT_LIST, EGFS_IOC_SNAPSHOT_ROLLBACK, EGFS_SNAPSHOT_NAME_MAX, EGFS_UAPI_VERSION,
    EgfsSnapshotClone, EgfsSnapshotCreate, EgfsSnapshotDestroy, EgfsSnapshotList,
    EgfsSnapshotRollback,
};
use fuser::{
    Config, Errno, FileAttr, FileHandle, FileType, Filesystem, FopenFlags, Generation, INodeNo,
    IoctlFlags, LockOwner, MountOption, OpenFlags, Owner, RenameFlags, ReplyAttr, ReplyCreate,
    ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyIoctl, ReplyOpen, ReplyStatfs,
    ReplyWrite, ReplyXattr, Request, TimeOrNow, WriteFlags,
};

const TTL: Duration = Duration::ZERO;
const VIRTUAL_INO_BASE: u64 = 1 << 62;
const ROOT_INO: u64 = 1;
const OBJ_INO_OFFSET: u64 = 2;

/* Linux open(2) 位（仅适配器边界读取，不进入核心编码）. */
const LINUX_O_ACCMODE: i32 = 0o3;
const LINUX_O_TRUNC: i32 = 0o1000;
const LINUX_O_APPEND: i32 = 0o2000;
/* VFS/EGFS 内部打开标志（与 `VfsOpenFlags` 一致）. */
const VFS_RDONLY: u32 = 0x0001;
const VFS_WRONLY: u32 = 0x0002;
const VFS_RDWR: u32 = 0x0004;
const VFS_CREAT: u32 = 0x0100;
const VFS_APPEND: u32 = 0x0400;
/* Linux xattr set 标志. */
const XATTR_CREATE: i32 = 1;
const XATTR_REPLACE: i32 = 2;

/// 把核心错误映射为 Linux errno.
fn errno_from_error(err: EgfsError) -> Errno {
    match err {
        EgfsError::PermissionDenied => Errno::EACCES,
        EgfsError::ReadOnly => Errno::EROFS,
        EgfsError::NotFound => Errno::ENOENT,
        EgfsError::BadFd => Errno::EBADF,
        EgfsError::NoMemory => Errno::ENOSPC,
        EgfsError::Busy => Errno::EBUSY,
        EgfsError::AlreadyExists => Errno::EEXIST,
        EgfsError::NoDevice => Errno::ENODEV,
        EgfsError::NotDirectory => Errno::ENOTDIR,
        EgfsError::IsDirectory => Errno::EISDIR,
        EgfsError::InvalidArgument => Errno::EINVAL,
        EgfsError::TooManyOpenFiles => Errno::EMFILE,
        EgfsError::NotEmpty => Errno::ENOTEMPTY,
        EgfsError::NotSupported => Errno::EOPNOTSUPP,
        EgfsError::Other(code) if code < 0 => Errno::from_i32(code.saturating_neg()),
        EgfsError::Io | EgfsError::Other(_) => Errno::EIO,
    }
}

/// 把核心返回的负 errno/0 映射为 errno.
fn errno_from_rc(rc: i32) -> Errno {
    if rc < 0 {
        Errno::from_i32(rc.saturating_neg())
    } else {
        Errno::EIO
    }
}

/// 把核心返回的 0/负 errno 映射为 `Result<(), Errno>`.
fn unit_from_rc(rc: i32) -> Result<(), Errno> {
    if rc == 0 {
        Ok(())
    } else {
        Err(errno_from_rc(rc))
    }
}

fn lock_fs(fs: &Mutex<Egfs>) -> MutexGuard<'_, Egfs> {
    fs.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 内存中的 inode 映射表.
#[derive(Default)]
struct InodeState {
    paths: BTreeMap<u64, String>,
    path_inos: BTreeMap<String, u64>,
    next_virtual: u64,
}

impl InodeState {
    fn new() -> Self {
        let mut state = Self {
            next_virtual: VIRTUAL_INO_BASE,
            ..Self::default()
        };
        state.paths.insert(ROOT_INO, String::new());
        state.path_inos.insert(String::new(), ROOT_INO);
        state
    }

    fn register(&mut self, ino: u64, path: &str) -> u64 {
        self.paths.insert(ino, path.to_string());
        self.path_inos.insert(path.to_string(), ino);
        ino
    }

    fn register_obj(&mut self, obj_id: u64, path: &str) -> u64 {
        if path.is_empty() {
            return self.register(ROOT_INO, "");
        }
        let ino = obj_id.saturating_add(OBJ_INO_OFFSET);
        self.register(ino, path)
    }

    fn virtual_ino(&mut self, path: &str) -> u64 {
        if let Some(ino) = self.path_inos.get(path) {
            return *ino;
        }
        let ino = self.next_virtual;
        self.next_virtual = self.next_virtual.saturating_add(1);
        self.register(ino, path)
    }

    fn path(&self, ino: u64) -> Option<String> {
        if ino == ROOT_INO {
            return Some(String::new());
        }
        self.paths.get(&ino).cloned()
    }

    fn forget_path(&mut self, path: &str) {
        if let Some(ino) = self.path_inos.remove(path) {
            self.paths.remove(&ino);
        }
    }

    fn rename_prefix(&mut self, old: &str, new: &str) {
        let moves: Vec<(u64, String)> = self
            .paths
            .iter()
            .filter(|(_, path)| path.as_str() == old || path.starts_with(&format!("{old}/")))
            .map(|(ino, path)| (*ino, path.clone()))
            .collect();
        for (ino, path) in moves {
            self.path_inos.remove(&path);
            let swapped = if path == old {
                new.to_string()
            } else {
                format!("{new}{}", &path[old.len()..])
            };
            self.paths.insert(ino, swapped.clone());
            self.path_inos.insert(swapped, ino);
        }
    }
}

/// 单个打开文件句柄的状态.
#[derive(Clone)]
struct HandleInfo {
    fd: u32,
    readable: bool,
    writable: bool,
}

/// EGFS 的 FUSE 文件系统实现.
pub struct EgfsFuse {
    fs: Arc<Mutex<Egfs>>,
    state: Mutex<InodeState>,
    handles: Mutex<BTreeMap<u64, HandleInfo>>,
}

impl EgfsFuse {
    /// 基于已挂载核心实例构造适配器.
    #[must_use]
    pub fn new(fs: Arc<Mutex<Egfs>>) -> Self {
        Self {
            fs,
            state: Mutex::new(InodeState::new()),
            handles: Mutex::new(BTreeMap::new()),
        }
    }

    fn state(&self) -> MutexGuard<'_, InodeState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn handles(&self) -> MutexGuard<'_, BTreeMap<u64, HandleInfo>> {
        self.handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn path_of(&self, fs: &Egfs, ino: INodeNo) -> Option<String> {
        if ino.0 == ROOT_INO {
            return Some(String::new());
        }
        if let Some(path) = self.state().path(ino.0) {
            return Some(path);
        }
        if ino.0 >= VIRTUAL_INO_BASE || ino.0 <= OBJ_INO_OFFSET {
            return None;
        }
        let obj_id = ino.0 - OBJ_INO_OFFSET;
        let path = find_path_by_obj(fs, obj_id)?;
        self.state().register(ino.0, &path);
        Some(path)
    }

    fn attr_for_ino(&self, fs: &Egfs, ino: INodeNo) -> Option<FileAttr> {
        if ino.0 == ROOT_INO {
            let obj = fs.data().stat("", 0)?;
            return Some(attr_from_obj(&obj, ROOT_INO));
        }
        if ino.0 >= VIRTUAL_INO_BASE {
            let _ = self.state().path(ino.0)?;
            return Some(virtual_dir_attr(ino.0));
        }
        if ino.0 <= OBJ_INO_OFFSET {
            return None;
        }
        let obj_id = ino.0 - OBJ_INO_OFFSET;
        let obj = {
            let datasets = fs.data().datasets.lock();
            datasets[0].get_obj_lazy(&fs.data().spa, obj_id)
        }?;
        Some(attr_from_obj(&obj, ino.0))
    }

    fn resolve_path(&self, fs: &Egfs, path: &str) -> Option<(u64, FileType)> {
        if path.is_empty() {
            return Some((ROOT_INO, FileType::Directory));
        }
        if let Some(obj) = fs.data().stat(path, 0) {
            let ino = self.state().register_obj(obj.obj_id, path);
            return Some((ino, obj_kind(&obj)));
        }
        if has_descendants(fs, path) {
            let ino = self.state().virtual_ino(path);
            return Some((ino, FileType::Directory));
        }
        None
    }

    fn list_children(&self, fs: &Egfs, dir_path: &str) -> Vec<(String, u64, FileType)> {
        let keys = collect_keys(fs);
        let prefix = if dir_path.is_empty() {
            String::new()
        } else {
            format!("{dir_path}/")
        };
        let mut entries: BTreeMap<String, (Option<u64>, FileType)> = BTreeMap::new();
        for (key, _id) in keys {
            let trimmed = key.trim_start_matches('/');
            let rel = if dir_path.is_empty() {
                trimmed
            } else {
                let Some(rest) = trimmed.strip_prefix(&prefix) else {
                    continue;
                };
                rest
            };
            if rel.is_empty() {
                continue;
            }
            if let Some((name, _child)) = rel.split_once('/') {
                entries
                    .entry(name.to_string())
                    .or_insert((None, FileType::Directory));
            } else if let Some(obj) = fs.data().stat(trimmed, 0) {
                entries.insert(rel.to_string(), (Some(obj.obj_id), obj_kind(&obj)));
            }
        }
        let mut state = self.state();
        let mut out = Vec::with_capacity(entries.len());
        for (name, (obj_id, kind)) in entries {
            let child = child_path(dir_path, &name).unwrap_or_default();
            let ino = match obj_id {
                Some(id) => state.register_obj(id, &child),
                None => state.virtual_ino(&child),
            };
            out.push((name, ino, kind));
        }
        out
    }

    fn dir_is_empty(fs: &Egfs, dir_path: &str) -> bool {
        let prefix = format!("{dir_path}/");
        !collect_keys(fs).into_iter().any(|(key, _id)| {
            let key = key.trim_start_matches('/');
            key != dir_path && key.starts_with(&prefix)
        })
    }

    fn sync_locked(fs: &Egfs) -> Result<(), Errno> {
        fs.sync().map_err(errno_from_error)
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn ticks_to_system_time(v: u64) -> SystemTime {
    // EGFS 盘上时间戳沿用内核 tick；对 FUSE 展示时钳到合理秒上界，避免 overflow.
    UNIX_EPOCH + Duration::from_secs(v.min(2_500_000_000))
}

fn time_or_now_secs(value: TimeOrNow) -> u64 {
    match value {
        TimeOrNow::Now => now_secs(),
        TimeOrNow::SpecificTime(time) => time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
    }
}

fn obj_kind(obj: &EgfsDmuObject) -> FileType {
    match obj.obj_type {
        EgfsObjType::Dir => FileType::Directory,
        EgfsObjType::Symlink => FileType::Symlink,
        _ => FileType::RegularFile,
    }
}

fn attr_from_obj(obj: &EgfsDmuObject, ino: u64) -> FileAttr {
    let kind = obj_kind(obj);
    let nlink = obj.link_count.max(1);
    FileAttr {
        ino: INodeNo(ino),
        size: obj.size,
        blocks: obj.nblocks.saturating_mul(8),
        atime: ticks_to_system_time(obj.atime),
        mtime: ticks_to_system_time(obj.mtime),
        ctime: ticks_to_system_time(obj.ctime),
        crtime: UNIX_EPOCH,
        kind,
        perm: obj.access_bits & 0o7777,
        nlink,
        uid: u32::try_from(obj.owner_subject).unwrap_or(u32::MAX),
        gid: u32::try_from(obj.group_subject).unwrap_or(u32::MAX),
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn virtual_dir_attr(ino: u64) -> FileAttr {
    FileAttr {
        ino: INodeNo(ino),
        size: 0,
        blocks: 0,
        atime: UNIX_EPOCH,
        mtime: UNIX_EPOCH,
        ctime: UNIX_EPOCH,
        crtime: UNIX_EPOCH,
        kind: FileType::Directory,
        perm: 0o755,
        nlink: 2,
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: 4096,
        flags: 0,
    }
}

fn child_path(parent: &str, name: &str) -> Option<String> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return None;
    }
    if parent.is_empty() {
        Some(name.to_string())
    } else {
        Some(format!("{parent}/{name}"))
    }
}

fn parent_of_path(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

fn collect_keys(fs: &Egfs) -> Vec<(String, u64)> {
    let data = fs.data();
    let datasets = data.datasets.lock();
    let ds = &datasets[0];
    let _ = ds.ensure_dir_loaded(&data.spa);
    ds.list_entries()
}

fn has_descendants(fs: &Egfs, path: &str) -> bool {
    let prefix = format!("{path}/");
    collect_keys(fs).into_iter().any(|(key, _)| {
        let key = key.trim_start_matches('/');
        if path.is_empty() {
            !key.is_empty()
        } else {
            key.starts_with(&prefix)
        }
    })
}

fn find_path_by_obj(fs: &Egfs, obj_id: u64) -> Option<String> {
    collect_keys(fs)
        .into_iter()
        .find(|(_, id)| *id == obj_id)
        .map(|(key, _)| key.trim_start_matches('/').to_string())
}

/// Linux open flags 翻译为 EGFS 内部 VFS 位.
fn translate_flags(flags: i32, add_create: bool) -> u32 {
    let mut out = match flags & LINUX_O_ACCMODE {
        1 => VFS_WRONLY,
        2 => VFS_RDWR,
        _ => VFS_RDONLY,
    };
    if add_create {
        out |= VFS_CREAT;
    }
    if flags & LINUX_O_APPEND != 0 {
        out |= VFS_APPEND;
    }
    out
}

fn flags_readable(flags: i32) -> bool {
    flags & LINUX_O_ACCMODE != 1
}

fn flags_writable(flags: i32) -> bool {
    flags & LINUX_O_ACCMODE != 0
}

fn page_capacity(fs: &Egfs) -> (u64, u64) {
    let bytes = {
        let vdevs = fs.data().spa.vdevs.lock();
        vdevs.first().map_or(0, |v| v.config.asize)
    };
    let total_blocks = bytes / 4096;
    (total_blocks, total_blocks)
}

fn read_u32_at(data: &[u8], offset: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_u64_at(data: &[u8], offset: usize) -> Option<u64> {
    let bytes: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

fn write_u32_at(data: &mut [u8], offset: usize, value: u32) -> bool {
    let Some(slot) = data.get_mut(offset..offset + 4) else {
        return false;
    };
    slot.copy_from_slice(&value.to_le_bytes());
    true
}

fn write_u64_at(data: &mut [u8], offset: usize, value: u64) -> bool {
    let Some(slot) = data.get_mut(offset..offset + 8) else {
        return false;
    };
    slot.copy_from_slice(&value.to_le_bytes());
    true
}

fn name_from_field(field: &[u8]) -> Result<String, Errno> {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(Errno::EINVAL)?;
    std::str::from_utf8(&field[..end])
        .map(ToString::to_string)
        .map_err(|_| Errno::EINVAL)
}

fn validate_uapi_header(data: &[u8]) -> Result<(), Errno> {
    if read_u32_at(data, 0) != Some(EGFS_UAPI_VERSION) || read_u32_at(data, 4) != Some(0) {
        return Err(Errno::EINVAL);
    }
    Ok(())
}

fn handle_snapshot_ioctl(fs: &Egfs, cmd: u32, in_data: &[u8]) -> Result<Vec<u8>, Errno> {
    match cmd {
        EGFS_IOC_SNAPSHOT_CREATE => {
            let size = std::mem::size_of::<EgfsSnapshotCreate>();
            if in_data.len() < size {
                return Err(Errno::EINVAL);
            }
            validate_uapi_header(in_data)?;
            let name_offset = std::mem::offset_of!(EgfsSnapshotCreate, name);
            let name =
                name_from_field(&in_data[name_offset..name_offset + EGFS_SNAPSHOT_NAME_MAX])?;
            let snap_id = fs.snapshot_create(&name).map_err(errno_from_error)?;
            EgfsFuse::sync_locked(fs)?;
            let mut out = in_data[..size].to_vec();
            let id_offset = std::mem::offset_of!(EgfsSnapshotCreate, snap_id);
            if !write_u64_at(&mut out, id_offset, snap_id) {
                return Err(Errno::EIO);
            }
            Ok(out)
        }
        EGFS_IOC_SNAPSHOT_DESTROY => {
            let size = std::mem::size_of::<EgfsSnapshotDestroy>();
            if in_data.len() < size {
                return Err(Errno::EINVAL);
            }
            validate_uapi_header(in_data)?;
            let snap_id = read_u64_at(in_data, std::mem::offset_of!(EgfsSnapshotDestroy, snap_id))
                .ok_or(Errno::EINVAL)?;
            fs.snapshot_destroy(snap_id).map_err(errno_from_error)?;
            EgfsFuse::sync_locked(fs)?;
            Ok(Vec::new())
        }
        EGFS_IOC_SNAPSHOT_ROLLBACK => {
            let size = std::mem::size_of::<EgfsSnapshotRollback>();
            if in_data.len() < size {
                return Err(Errno::EINVAL);
            }
            validate_uapi_header(in_data)?;
            let snap_id = read_u64_at(in_data, std::mem::offset_of!(EgfsSnapshotRollback, snap_id))
                .ok_or(Errno::EINVAL)?;
            fs.snapshot_rollback(snap_id).map_err(errno_from_error)?;
            EgfsFuse::sync_locked(fs)?;
            Ok(Vec::new())
        }
        EGFS_IOC_SNAPSHOT_CLONE => {
            let size = std::mem::size_of::<EgfsSnapshotClone>();
            if in_data.len() < size {
                return Err(Errno::EINVAL);
            }
            validate_uapi_header(in_data)?;
            let snap_id = read_u64_at(in_data, std::mem::offset_of!(EgfsSnapshotClone, snap_id))
                .ok_or(Errno::EINVAL)?;
            let name_offset = std::mem::offset_of!(EgfsSnapshotClone, name);
            let name =
                name_from_field(&in_data[name_offset..name_offset + EGFS_SNAPSHOT_NAME_MAX])?;
            let ds_id = fs.clone_create(snap_id, &name).map_err(errno_from_error)?;
            EgfsFuse::sync_locked(fs)?;
            let mut out = in_data[..size].to_vec();
            let id_offset = std::mem::offset_of!(EgfsSnapshotClone, dataset_id);
            if !write_u64_at(&mut out, id_offset, ds_id) {
                return Err(Errno::EIO);
            }
            Ok(out)
        }
        EGFS_IOC_SNAPSHOT_LIST => {
            let size = std::mem::size_of::<EgfsSnapshotList>();
            if in_data.len() < size {
                return Err(Errno::EINVAL);
            }
            validate_uapi_header(in_data)?;
            let count = read_u32_at(in_data, std::mem::offset_of!(EgfsSnapshotList, count))
                .ok_or(Errno::EINVAL)?;
            if count != 0 {
                // FUSE 普通 ioctl 无法读写调用方 `entries` 指针指向的数组，
                // 带条目列表请走本地控制 socket（`egfs-fuse ctl`）。
                return Err(Errno::EOPNOTSUPP);
            }
            let total = u32::try_from(fs.data().snapshot_list().len()).unwrap_or(u32::MAX);
            let mut out = in_data[..size].to_vec();
            let total_offset = std::mem::offset_of!(EgfsSnapshotList, total);
            if !write_u32_at(&mut out, total_offset, total) {
                return Err(Errno::EIO);
            }
            Ok(out)
        }
        _ => Err(Errno::ENOTTY),
    }
}

impl Filesystem for EgfsFuse {
    fn destroy(&self) {
        let fs = lock_fs(&self.fs);
        let _ = fs.sync();
    }

    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let fs = lock_fs(&self.fs);
        let Some(parent_path) = self.path_of(&fs, parent) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let path = if name == "." {
            parent_path
        } else if name == ".." {
            parent_of_path(&parent_path).to_string()
        } else {
            let Some(path) = child_path(&parent_path, name) else {
                reply.error(Errno::EINVAL);
                return;
            };
            path
        };
        let Some((ino, _kind)) = self.resolve_path(&fs, &path) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(attr) = self.attr_for_ino(&fs, INodeNo(ino)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        reply.entry(&TTL, &attr, Generation(0));
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let fs = lock_fs(&self.fs);
        match self.attr_for_ino(&fs, ino) {
            Some(attr) => reply.attr(&TTL, &attr),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<fuser::BsdFileFlags>,
        _kill_suid_gid: bool,
        reply: ReplyAttr,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(current) = fs.data().stat(&path, req.uid().unwrap_or(0).into()) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let pwm = u64::from(req.uid().unwrap_or(0));
        if let Some(mode) = mode
            && let Err(err) = unit_from_rc(fs.data().chmod(&path, (mode & 0o7777) as u16, pwm))
        {
            reply.error(err);
            return;
        }
        if uid.is_some() || gid.is_some() {
            let owner =
                u64::from(uid.unwrap_or_else(|| u32::try_from(current.owner_subject).unwrap_or(0)));
            let group =
                u64::from(gid.unwrap_or_else(|| u32::try_from(current.group_subject).unwrap_or(0)));
            if let Err(err) = unit_from_rc(fs.data().chown_ext(&path, owner, group, pwm)) {
                reply.error(err);
                return;
            }
        }
        if let Some(size) = size
            && let Err(err) = fs.truncate_file(&path, size)
        {
            reply.error(errno_from_error(err));
            return;
        }
        if atime.is_some() || mtime.is_some() {
            let at = atime.map_or(u64::MAX, time_or_now_secs);
            let mt = mtime.map_or(u64::MAX, time_or_now_secs);
            if let Err(err) = fs.data().set_times(&path, at, mt, pwm) {
                reply.error(errno_from_rc(err.as_i32()));
                return;
            }
        }
        if let Err(err) = Self::sync_locked(&fs) {
            reply.error(err);
            return;
        }
        let Some(obj) = fs.data().stat(&path, pwm) else {
            reply.error(Errno::ENOENT);
            return;
        };
        reply.attr(&TTL, &attr_from_obj(&obj, ino.0));
    }

    fn readlink(&self, _req: &Request, _ino: INodeNo, reply: ReplyData) {
        reply.error(Errno::EOPNOTSUPP);
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        owner: Owner,
        reply: ReplyEntry,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(parent_path) = self.path_of(&fs, parent) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let Some(path) = child_path(&parent_path, name) else {
            reply.error(Errno::EINVAL);
            return;
        };
        if fs.data().stat(&path, 0).is_some() || has_descendants(&fs, &path) {
            reply.error(Errno::EEXIST);
            return;
        }
        if !parent_path.is_empty()
            && !fs.data().stat(&parent_path, 0).is_some_and(|o| o.is_dir())
            && !has_descendants(&fs, &parent_path)
        {
            reply.error(Errno::ENOTDIR);
            return;
        }
        if let Err(err) = fs.mkdir(&path, u64::from(owner.uid)) {
            reply.error(errno_from_error(err));
            return;
        }
        let perm = (mode & !umask) & 0o7777;
        let _ = unit_from_rc(fs.data().chmod(&path, perm as u16, u64::from(owner.uid)));
        let _ = unit_from_rc(fs.data().chown_ext(
            &path,
            u64::from(owner.uid),
            u64::from(owner.gid),
            u64::from(owner.uid),
        ));
        if let Err(err) = Self::sync_locked(&fs) {
            reply.error(err);
            return;
        }
        let Some(obj) = fs.data().stat(&path, 0) else {
            reply.error(Errno::EIO);
            return;
        };
        let ino = self.state().register_obj(obj.obj_id, &path);
        let attr = attr_from_obj(&obj, ino);
        reply.entry(&TTL, &attr, Generation(0));
    }

    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_entry(req, parent, name, false, reply);
    }

    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove_entry(req, parent, name, true, reply);
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        _owner: Option<Owner>,
        reply: ReplyEmpty,
    ) {
        if !flags.is_empty() {
            reply.error(Errno::EINVAL);
            return;
        }
        let fs = lock_fs(&self.fs);
        let (Some(p1), Some(p2)) = (self.path_of(&fs, parent), self.path_of(&fs, newparent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let (Some(n1), Some(n2)) = (name.to_str(), newname.to_str()) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let (Some(old), Some(new)) = (child_path(&p1, n1), child_path(&p2, n2)) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let Some(old_obj) = fs.data().stat(&old, 0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if let Some(target) = fs.data().stat(&new, 0) {
            if target.is_dir() && !Self::dir_is_empty(&fs, &new) {
                reply.error(Errno::ENOTEMPTY);
                return;
            }
            if old_obj.is_dir() && !target.is_dir() {
                reply.error(Errno::ENOTDIR);
                return;
            }
            if !old_obj.is_dir() && target.is_dir() {
                reply.error(Errno::EISDIR);
                return;
            }
            if let Err(err) = unit_from_rc(fs.data().unlink(&new, 0)) {
                reply.error(err);
                return;
            }
        }
        if old_obj.is_dir() {
            let prefix = format!("{old}/");
            let moves: Vec<(String, String)> = collect_keys(&fs)
                .into_iter()
                .filter_map(|(key, _)| {
                    let key = key.trim_start_matches('/').to_string();
                    let rest = key.strip_prefix(&prefix)?;
                    Some((key.clone(), format!("{new}/{rest}")))
                })
                .collect();
            for (from, to) in moves {
                if fs.data().stat(&to, 0).is_some() {
                    reply.error(Errno::EEXIST);
                    return;
                }
                if let Err(err) = unit_from_rc(fs.data().rename(&from, &to, 0)) {
                    reply.error(err);
                    return;
                }
            }
        }
        if let Err(err) = unit_from_rc(fs.data().rename(&old, &new, 0)) {
            reply.error(err);
            return;
        }
        self.state().rename_prefix(&old, &new);
        if let Err(err) = Self::sync_locked(&fs) {
            reply.error(err);
            return;
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, ino: INodeNo, flags: OpenFlags, _kill: bool, reply: ReplyOpen) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(obj) = fs.data().stat(&path, 0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if obj.is_dir() {
            reply.error(Errno::EISDIR);
            return;
        }
        let raw_flags = flags.0;
        let vfs_flags = translate_flags(raw_flags, false)
            | if raw_flags & LINUX_O_TRUNC != 0 {
                0x0200
            } else {
                0
            };
        let fd = match fs.open_file(&path, vfs_flags, 0) {
            Ok(fd) => fd,
            Err(err) => {
                reply.error(errno_from_rc(err.as_i32()));
                return;
            }
        };
        if raw_flags & LINUX_O_TRUNC != 0 {
            if !flags_writable(raw_flags) {
                let _ = fs.close_file(fd);
                reply.error(Errno::EACCES);
                return;
            }
            if let Err(err) = fs.truncate_file(&path, 0) {
                let _ = fs.close_file(fd);
                reply.error(errno_from_error(err));
                return;
            }
        }
        let handle = u64::from(fd);
        self.handles().insert(
            handle,
            HandleInfo {
                fd,
                readable: flags_readable(raw_flags),
                writable: flags_writable(raw_flags),
            },
        );
        reply.opened(FileHandle(handle), FopenFlags::empty());
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        _kill_suid_gid: bool,
        owner: Owner,
        reply: ReplyCreate,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(parent_path) = self.path_of(&fs, parent) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let Some(path) = child_path(&parent_path, name) else {
            reply.error(Errno::EINVAL);
            return;
        };
        if fs.data().stat(&path, 0).is_some() {
            reply.error(Errno::EEXIST);
            return;
        }
        let vfs_flags = translate_flags(flags, true);
        let fd = match fs.open_file(&path, vfs_flags, u64::from(owner.uid)) {
            Ok(fd) => fd,
            Err(err) => {
                reply.error(errno_from_rc(err.as_i32()));
                return;
            }
        };
        let perm = (mode & !umask) & 0o7777;
        let _ = unit_from_rc(fs.data().chmod(&path, perm as u16, u64::from(owner.uid)));
        let _ = unit_from_rc(fs.data().chown_ext(
            &path,
            u64::from(owner.uid),
            u64::from(owner.gid),
            u64::from(owner.uid),
        ));
        let Some(obj) = fs.data().stat(&path, 0) else {
            let _ = fs.close_file(fd);
            reply.error(Errno::EIO);
            return;
        };
        let ino = self.state().register_obj(obj.obj_id, &path);
        let handle = u64::from(fd);
        self.handles().insert(
            handle,
            HandleInfo {
                fd,
                readable: flags_readable(flags),
                writable: flags_writable(flags),
            },
        );
        reply.created(
            &TTL,
            &attr_from_obj(&obj, ino),
            Generation(0),
            FileHandle(handle),
            FopenFlags::empty(),
        );
    }

    fn read(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(info) = self.handles().get(&fh.0).cloned() else {
            reply.error(Errno::EBADF);
            return;
        };
        if !info.readable {
            reply.error(Errno::EBADF);
            return;
        }
        let Ok(offset) = i64::try_from(offset) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let fs = lock_fs(&self.fs);
        if let Err(err) = fs.seek_file(info.fd, offset, 0) {
            reply.error(errno_from_error(err));
            return;
        }
        let mut buf = vec![0u8; usize::try_from(size).unwrap_or(0)];
        match fs.read_file(info.fd, &mut buf, size) {
            Ok(n) => reply.data(&buf[..usize::try_from(n).unwrap_or(0)]),
            Err(err) => reply.error(errno_from_error(err)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let Some(info) = self.handles().get(&fh.0).cloned() else {
            reply.error(Errno::EBADF);
            return;
        };
        if !info.writable {
            reply.error(Errno::EBADF);
            return;
        }
        let Ok(offset) = i64::try_from(offset) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let Ok(count) = u32::try_from(data.len()) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let fs = lock_fs(&self.fs);
        if let Err(err) = fs.seek_file(info.fd, offset, 0) {
            reply.error(errno_from_error(err));
            return;
        }
        match fs.write_file(info.fd, data, count) {
            Ok(n) => reply.written(n),
            Err(err) => reply.error(errno_from_error(err)),
        }
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        let writable = self.handles().get(&fh.0).is_some_and(|info| info.writable);
        if !writable {
            reply.ok();
            return;
        }
        let fs = lock_fs(&self.fs);
        match Self::sync_locked(&fs) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn release(
        &self,
        _req: &Request,
        _ino: INodeNo,
        fh: FileHandle,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        _flush: bool,
        reply: ReplyEmpty,
    ) {
        let info = self.handles().remove(&fh.0);
        if let Some(info) = info {
            let fs = lock_fs(&self.fs);
            let _ = fs.close_file(info.fd);
        }
        reply.ok();
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        let fs = lock_fs(&self.fs);
        match Self::sync_locked(&fs) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn opendir(&self, _req: &Request, ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if !fs.data().stat(&path, 0).is_some_and(|o| o.is_dir()) && !has_descendants(&fs, &path) {
            reply.error(Errno::ENOTDIR);
            return;
        }
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(dir_path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if !dir_path.is_empty()
            && !fs.data().stat(&dir_path, 0).is_some_and(|o| o.is_dir())
            && !has_descendants(&fs, &dir_path)
        {
            reply.error(Errno::ENOTDIR);
            return;
        }
        let parent = parent_of_path(&dir_path);
        let parent_ino = if parent == dir_path {
            ROOT_INO
        } else {
            self.resolve_path(&fs, parent)
                .map_or(ROOT_INO, |(ino, _)| ino)
        };
        let mut entries: Vec<(u64, FileType, String)> = vec![
            (ino.0, FileType::Directory, ".".to_string()),
            (parent_ino, FileType::Directory, "..".to_string()),
        ];
        for (name, child_ino, kind) in self.list_children(&fs, &dir_path) {
            entries.push((child_ino, kind, name));
        }
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (index, (child_ino, kind, name)) in entries.into_iter().enumerate().skip(start) {
            let next = u64::try_from(index + 1).unwrap_or(u64::MAX);
            if reply.add(INodeNo(child_ino), next, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn releasedir(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _flags: OpenFlags,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn statfs(&self, _req: &Request, _ino: INodeNo, reply: ReplyStatfs) {
        let fs = lock_fs(&self.fs);
        let (blocks, bfree) = page_capacity(&fs);
        reply.statfs(blocks, bfree, bfree, 0, 0, 4096, 255, 4096);
    }

    fn setxattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if path.is_empty() {
            // 核心平坦命名空间不把根目录作为 ZAP 键存储，根 xattr 暂不支持.
            reply.error(Errno::EOPNOTSUPP);
            return;
        }
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let mut buf = [0u8; 1];
        let exists = fs.data().getxattr(&path, name, &mut buf, 0) >= 0;
        if flags & XATTR_CREATE != 0 && exists {
            reply.error(Errno::EEXIST);
            return;
        }
        if flags & XATTR_REPLACE != 0 && !exists {
            reply.error(Errno::ENODATA);
            return;
        }
        if let Err(err) = unit_from_rc(fs.data().setxattr(&path, name, value, 0)) {
            reply.error(err);
            return;
        }
        match Self::sync_locked(&fs) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn getxattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if path.is_empty() {
            reply.error(Errno::ENODATA);
            return;
        }
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let mut buf = vec![0u8; 65_537];
        let rc = fs.data().getxattr(&path, name, &mut buf, 0);
        if rc < 0 {
            reply.error(if rc == -2 {
                Errno::ENODATA
            } else {
                errno_from_rc(rc)
            });
            return;
        }
        let n = usize::try_from(rc).unwrap_or(0);
        if size == 0 {
            reply.size(u32::try_from(n).unwrap_or(u32::MAX));
        } else if usize::try_from(size).unwrap_or(0) < n {
            reply.error(Errno::ERANGE);
        } else {
            reply.data(&buf[..n]);
        }
    }

    fn listxattr(&self, _req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if path.is_empty() {
            if size == 0 {
                reply.size(0);
            } else {
                reply.data(&[]);
            }
            return;
        }
        let mut cap = 16_384usize;
        let (buf, n) = loop {
            let mut buf = vec![0u8; cap];
            let rc = fs.data().listxattr(&path, &mut buf, 0);
            if rc == -34 && cap < 1_048_576 {
                cap *= 2;
                continue;
            }
            if rc < 0 {
                reply.error(errno_from_rc(rc));
                return;
            }
            break (buf, usize::try_from(rc).unwrap_or(0));
        };
        if size == 0 {
            reply.size(u32::try_from(n).unwrap_or(u32::MAX));
        } else if usize::try_from(size).unwrap_or(0) < n {
            reply.error(Errno::ERANGE);
        } else {
            reply.data(&buf[..n]);
        }
    }

    fn removexattr(&self, _req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if path.is_empty() {
            reply.error(Errno::ENODATA);
            return;
        }
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let rc = fs.data().removexattr(&path, name, 0);
        if rc != 0 {
            reply.error(if rc == -2 {
                Errno::ENODATA
            } else {
                errno_from_rc(rc)
            });
            return;
        }
        match Self::sync_locked(&fs) {
            Ok(()) => reply.ok(),
            Err(err) => reply.error(err),
        }
    }

    fn ioctl(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        _flags: IoctlFlags,
        cmd: u32,
        in_data: &[u8],
        _out_size: u32,
        reply: ReplyIoctl,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(path) = self.path_of(&fs, ino) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if !path.is_empty()
            && !fs.data().stat(&path, 0).is_some_and(|o| o.is_dir())
            && !has_descendants(&fs, &path)
        {
            reply.error(Errno::ENOTDIR);
            return;
        }
        match handle_snapshot_ioctl(&fs, cmd, in_data) {
            Ok(out) => reply.ioctl(0, &out),
            Err(err) => reply.error(err),
        }
    }
}

impl EgfsFuse {
    fn remove_entry(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        is_dir: bool,
        reply: ReplyEmpty,
    ) {
        let fs = lock_fs(&self.fs);
        let Some(parent_path) = self.path_of(&fs, parent) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let Some(name) = name.to_str() else {
            reply.error(Errno::EINVAL);
            return;
        };
        let Some(path) = child_path(&parent_path, name) else {
            reply.error(Errno::EINVAL);
            return;
        };
        let Some(obj) = fs.data().stat(&path, 0) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if is_dir {
            if !obj.is_dir() {
                reply.error(Errno::ENOTDIR);
                return;
            }
            if !Self::dir_is_empty(&fs, &path) {
                reply.error(Errno::ENOTEMPTY);
                return;
            }
        } else if obj.is_dir() {
            reply.error(Errno::EISDIR);
            return;
        }
        if let Err(err) = unit_from_rc(fs.data().unlink(&path, 0)) {
            reply.error(err);
            return;
        }
        self.state().forget_path(&path);
        if let Err(err) = Self::sync_locked(&fs) {
            reply.error(err);
            return;
        }
        reply.ok();
    }
}

/// 打开镜像并启动 FUSE 服务（阻塞直到卸载）.
///
/// # Errors
/// 镜像打开/挂载失败、控制 socket 绑定失败或 FUSE 会话失败时返回错误文本.
pub fn mount_image(
    image: &Path,
    mountpoint: &Path,
    control_socket: Option<&Path>,
) -> Result<(), String> {
    let device = crate::egfs_raw_block::open_data_device(image)
        .map_err(|err| format!("打开设备失败: {err}"))?;
    let fs = Egfs::open(device).map_err(|err| format!("挂载镜像失败: {err:?}"))?;
    if fs.format_version() != 2 {
        return Err(format!(
            "仅支持 v2 可写镜像, 当前 format_version={}",
            fs.format_version()
        ));
    }
    let shared = Arc::new(Mutex::new(fs));
    if let Some(socket) = control_socket {
        start_control_socket(socket, shared.clone())?;
    }
    let adapter = EgfsFuse::new(shared);
    let mut config = Config::default();
    config.mount_options = vec![
        MountOption::FSName("egfs".to_string()),
        MountOption::Subtype("egfs".to_string()),
        MountOption::RW,
        MountOption::NoSuid,
        MountOption::NoDev,
    ];
    config.n_threads = Some(1);
    let result =
        fuser::mount(adapter, mountpoint, &config).map_err(|err| format!("FUSE 挂载失败: {err}"));
    if let Some(socket) = control_socket {
        let _ = std::fs::remove_file(socket);
    }
    result
}

/// 格式化指定镜像文件（默认 v2，可写）.
///
/// # Errors
/// 镜像创建或格式化失败时返回错误文本.
pub fn format_image(image: &Path, size_mb: u64) -> Result<(), String> {
    let sectors = size_mb.max(1).saturating_mul(2048);
    let device =
        FileBlockDevice::create(image, sectors).map_err(|err| format!("创建镜像失败: {err}"))?;
    let fs = Egfs::format(Arc::new(device)).map_err(|err| format!("格式化失败: {err:?}"))?;
    if fs.format_version() != 2 {
        return Err(format!("格式化后版本异常: {}", fs.format_version()));
    }
    fs.sync().map_err(|err| format!("同步失败: {err:?}"))
}

fn start_control_socket(socket: &Path, fs: Arc<Mutex<Egfs>>) -> Result<(), String> {
    if let Some(parent) = socket.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(format!("控制 socket 父目录不存在: {}", parent.display()));
    }
    if socket.exists() {
        return Err(format!("控制 socket 路径已存在: {}", socket.display()));
    }
    let listener =
        UnixListener::bind(socket).map_err(|err| format!("绑定控制 socket 失败: {err}"))?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|err| format!("设置控制 socket 权限失败: {err}"))?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                continue;
            };
            let _ = serve_control_client(stream, &fs);
        }
    });
    Ok(())
}

fn serve_control_client(mut stream: UnixStream, fs: &Mutex<Egfs>) -> std::io::Result<()> {
    let mut buf = Vec::with_capacity(256);
    let mut chunk = [0u8; 256];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.contains(&b'\n') || buf.len() > 4096 {
            break;
        }
    }
    let request = String::from_utf8_lossy(&buf);
    let response = handle_control_request(fs, request.trim());
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

fn handle_control_request(fs: &Mutex<Egfs>, request: &str) -> String {
    let fs = lock_fs(fs);
    let parts: Vec<&str> = request.split_whitespace().collect();
    let result = match parts.as_slice() {
        ["create", name] => fs
            .snapshot_create(name)
            .map(|id| format!("ok {id}\n"))
            .map_err(|err| format!("err {err:?}\n")),
        ["list"] => {
            let mut out = String::new();
            let snaps = fs.data().snapshot_list();
            let _ = writeln!(out, "ok {}", snaps.len());
            for snap in snaps {
                let name = String::from_utf8_lossy(&snap.name)
                    .trim_end_matches('\0')
                    .to_string();
                let _ = writeln!(
                    out,
                    "snap {} {} {} {} {}",
                    snap.snap_id, name, snap.used_space, snap.ref_count, snap.flags
                );
            }
            Ok(out)
        }
        ["destroy", id] => parse_id(id)
            .and_then(|snap_id| fs.snapshot_destroy(snap_id).map_err(|e| format!("{e:?}")))
            .map(|()| "ok\n".to_string())
            .map_err(|err| format!("err {err}\n")),
        ["rollback", id] => parse_id(id)
            .and_then(|snap_id| fs.snapshot_rollback(snap_id).map_err(|e| format!("{e:?}")))
            .map(|()| "ok\n".to_string())
            .map_err(|err| format!("err {err}\n")),
        ["clone", id, name] => parse_id(id)
            .and_then(|snap_id| fs.clone_create(snap_id, name).map_err(|e| format!("{e:?}")))
            .map(|ds_id| format!("ok {ds_id}\n"))
            .map_err(|err| format!("err {err}\n")),
        _ => Err("unknown command".to_string()),
    };
    match result {
        Ok(text) => {
            let _ = EgfsFuse::sync_locked(&fs);
            text
        }
        Err(err) => format!("err {err}\n"),
    }
}

fn parse_id(text: &str) -> Result<u64, String> {
    text.parse::<u64>().map_err(|_| "非法快照编号".to_string())
}

/// 向已挂载的 `egfs-fuse` 控制 socket 发送一行命令并返回响应.
///
/// # Errors
/// 连接、写入或读取控制 socket 失败时返回错误文本.
pub fn control_request(socket: &Path, request: &str) -> Result<String, String> {
    let mut stream =
        UnixStream::connect(socket).map_err(|err| format!("连接控制 socket 失败: {err}"))?;
    let line = format!("{}\n", request.trim());
    stream
        .write_all(line.as_bytes())
        .map_err(|err| format!("写入控制 socket 失败: {err}"))?;
    stream
        .shutdown(std::net::Shutdown::Write)
        .map_err(|err| format!("关闭控制 socket 写端失败: {err}"))?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|err| format!("读取控制 socket 失败: {err}"))?;
    String::from_utf8(response).map_err(|err| format!("控制响应不是 UTF-8: {err}"))
}

/// 记录核心层顺序读写/随机读/元数据/快照创建耗时基线.
///
/// # Errors
/// 临时镜像创建或核心操作失败时返回错误文本.
pub fn run_benchmark(
    image: &Path,
    size_mb: u64,
) -> Result<Vec<(String, u128, &'static str)>, String> {
    let payload_mb = size_mb.max(1);
    let image_mb = payload_mb.saturating_mul(2).saturating_add(8);
    format_image(image, image_mb)?;
    let device = FileBlockDevice::open(image).map_err(|err| format!("重新打开镜像失败: {err}"))?;
    let fs = Egfs::open(Arc::new(device)).map_err(|err| format!("挂载镜像失败: {err:?}"))?;
    let chunk = vec![0xA5u8; 4096];
    let bytes = payload_mb.saturating_mul(1024 * 1024);
    let chunks = bytes / 4096;
    let mut timings = Vec::new();

    let start = std::time::Instant::now();
    let fd = fs
        .open_file("/seq.bin", 0x0102, 0)
        .map_err(|e| format!("{e:?}"))?;
    for index in 0..chunks {
        let count = u32::try_from(chunk.len()).unwrap_or(0);
        let n = fs
            .write_file(fd, &chunk, count)
            .map_err(|e| format!("{e:?}"))?;
        if usize::try_from(n).unwrap_or(0) != chunk.len() {
            return Err("顺序写返回短写".to_string());
        }
        // 默认脏数据预算 8 MiB; 每 4 MiB 主动提交一次, 同时让基准可覆盖大镜像.
        if (index + 1) % 1024 == 0 {
            fs.sync().map_err(|e| format!("{e:?}"))?;
        }
    }
    let _ = fs.close_file(fd);
    let _ = fs.sync();
    timings.push((
        "sequential_write_mb_s".to_string(),
        elapsed_mib(bytes, start),
        "core",
    ));

    let start = std::time::Instant::now();
    let fd = fs
        .open_file("/seq.bin", 0x0001, 0)
        .map_err(|e| format!("{e:?}"))?;
    let mut buf = vec![0u8; chunk.len()];
    let count = u32::try_from(buf.len()).unwrap_or(0);
    for _ in 0..chunks {
        let n = fs
            .read_file(fd, &mut buf, count)
            .map_err(|e| format!("{e:?}"))?;
        if usize::try_from(n).unwrap_or(0) != chunk.len() {
            return Err("顺序读返回短读".to_string());
        }
    }
    let _ = fs.close_file(fd);
    timings.push((
        "sequential_read_mb_s".to_string(),
        elapsed_mib(bytes, start),
        "core",
    ));

    let start = std::time::Instant::now();
    let fd = fs
        .open_file("/seq.bin", 0x0001, 0)
        .map_err(|e| format!("{e:?}"))?;
    let mut state = 0x1234_5678u64;
    for _ in 0..1000 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let block = state % chunks.max(1);
        fs.seek_file(fd, i64::try_from(block * 4096).unwrap_or(0), 0)
            .map_err(|e| format!("{e:?}"))?;
        let _ = fs
            .read_file(fd, &mut buf, count)
            .map_err(|e| format!("{e:?}"))?;
    }
    let _ = fs.close_file(fd);
    timings.push((
        "random_read_4k_ops_s".to_string(),
        elapsed_ops(1000, start),
        "core",
    ));

    let start = std::time::Instant::now();
    for index in 0..200 {
        let path = format!("/meta/f{index}");
        let fd = fs
            .open_file(&path, 0x0102, 0)
            .map_err(|e| format!("{e:?}"))?;
        let _ = fs.close_file(fd);
    }
    let _ = fs.sync();
    timings.push((
        "metadata_create_ops_s".to_string(),
        elapsed_ops(200, start),
        "core",
    ));

    let start = std::time::Instant::now();
    let _ = fs
        .snapshot_create("bench-snap")
        .map_err(|e| format!("{e:?}"))?;
    let _ = fs.sync();
    timings.push((
        "snapshot_create_ms".to_string(),
        start.elapsed().as_millis(),
        "core",
    ));
    Ok(timings)
}

fn elapsed_mib(bytes: u64, start: std::time::Instant) -> u128 {
    let elapsed = start.elapsed().as_nanos();
    if elapsed == 0 {
        return 0;
    }
    u128::from(bytes)
        .saturating_mul(1_000_000_000)
        .checked_div(elapsed)
        .unwrap_or(0)
        .checked_div(1024 * 1024)
        .unwrap_or(0)
}

fn elapsed_ops(ops: u64, start: std::time::Instant) -> u128 {
    let elapsed = start.elapsed().as_nanos();
    if elapsed == 0 {
        return 0;
    }
    u128::from(ops)
        .saturating_mul(1_000_000_000)
        .checked_div(elapsed)
        .unwrap_or(0)
}

/// 打印 FUSE 适配器 CLI 用法.
#[must_use]
pub fn usage() -> &'static str {
    "用法:\n  egfs-fuse format <镜像> [大小MiB=64]\n  egfs-fuse mount <镜像|/dev/disk/by-id/usb-...> <挂载点> [--control-socket <路径>]\n  egfs-fuse ctl <socket> <create <名> | list | destroy <id> | rollback <id> | clone <id> <名>>\n  egfs-fuse bench <临时镜像> [大小MiB=16]"
}

/// 解析并执行 `egfs-fuse` CLI 参数.
///
/// # Errors
/// 参数非法或对应操作失败时返回错误文本.
pub fn run_cli(args: &[String]) -> Result<(), String> {
    let Some(command) = args.first().map(String::as_str) else {
        return Err(usage().to_string());
    };
    match command {
        "format" => {
            let Some(image) = args.get(1) else {
                return Err(usage().to_string());
            };
            let size_mb = args
                .get(2)
                .map_or(Ok(64u64), |text| text.parse::<u64>())
                .map_err(|_| "大小MiB 非整数".to_string())?;
            format_image(Path::new(image), size_mb)?;
            println!("formatted: {image} (v2, {size_mb} MiB)");
            Ok(())
        }
        "mount" => {
            let Some(image) = args.get(1) else {
                return Err(usage().to_string());
            };
            let Some(mountpoint) = args.get(2) else {
                return Err(usage().to_string());
            };
            let mut control_socket: Option<PathBuf> = None;
            let mut index = 3;
            while index < args.len() {
                if args[index] == "--control-socket" {
                    let Some(path) = args.get(index + 1) else {
                        return Err("--control-socket 缺少路径".to_string());
                    };
                    control_socket = Some(PathBuf::from(path));
                    index += 2;
                } else {
                    return Err(format!("未知参数: {}", args[index]));
                }
            }
            mount_image(
                Path::new(image),
                Path::new(mountpoint),
                control_socket.as_deref(),
            )
        }
        "ctl" => {
            let Some(socket) = args.get(1) else {
                return Err(usage().to_string());
            };
            let request = args[2..].join(" ");
            if request.trim().is_empty() {
                return Err(usage().to_string());
            }
            let response = control_request(Path::new(socket), &request)?;
            print!("{response}");
            if response.starts_with("ok") {
                Ok(())
            } else {
                Err("控制命令失败".to_string())
            }
        }
        "bench" => {
            let Some(image) = args.get(1) else {
                return Err(usage().to_string());
            };
            let size_mb = args
                .get(2)
                .map_or(Ok(16u64), |text| text.parse::<u64>())
                .map_err(|_| "大小MiB 非整数".to_string())?;
            let timings = run_benchmark(Path::new(image), size_mb)?;
            for (name, value, layer) in timings {
                println!("{name}\t{value}\t{layer}");
            }
            Ok(())
        }
        "-h" | "--help" | "help" => {
            println!("{}", usage());
            Ok(())
        }
        other => Err(format!("未知子命令: {other}\n{}", usage())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;

    #[test]
    fn collect_keys_lists_created_entries() {
        let dev: Arc<dyn edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice> =
            Arc::new(MemBlockDevice::new(32_768));
        let fs = Egfs::format(dev).expect("format");
        let fd = fs.open_file("/hello.txt", 0x0102, 0).expect("open");
        assert_eq!(fs.write_file(fd, b"hello\n", 6).expect("write"), 6);
        fs.close_file(fd).expect("close");
        fs.sync().expect("sync1");
        let keys = collect_keys(&fs);
        assert!(keys.iter().any(|(k, _)| k == "hello.txt"));
        let fd = fs.open_file("/hello.txt", 0x0001, 0).expect("open r");
        let mut buf = [0u8; 8];
        let _ = fs.read_file(fd, &mut buf, 8).expect("read");
        fs.close_file(fd).expect("close r");
        fs.sync().expect("sync2");
        let keys = collect_keys(&fs);
        assert!(keys.iter().any(|(k, _)| k == "hello.txt"));
        fs.mkdir("dir", 0).expect("mkdir");
        let _ = fs.data().chmod("dir", 0o755, 0);
        let _ = fs.data().chown_ext("dir", 0, 0, 0);
        fs.sync().expect("sync3");
        let keys = collect_keys(&fs);
        assert!(keys.iter().any(|(k, _)| k == "hello.txt"));
        assert!(keys.iter().any(|(k, _)| k == "dir"));
    }
}
