#![deny(unsafe_code)]
#![deny(missing_docs)]
//! bpffs — 最小 BPF 对象钉住文件系统
//!
//! ## 职责
//!
//! - 为 `BPF_OBJ_PIN` / `BPF_OBJ_GET` 提供可挂载的路径空间：目录树 + 叶节点
//!   `BpfPinObject`（`Arc<BpfMap>` / `Arc<BpfProg>` 的强引用）；
//! - 路径生命周期：`mkdir` 建目录、`unlink` 取消 pin、`rmdir` 回收空目录，
//!   `BPF_OBJ_GET` 只按精确路径取回对象并重建 fd，原 fd 关闭不影响 pin 持有
//!   的引用；取消 pin 且所有 fd 关闭后对象由 `Arc` 自然回收；
//! - 配额：目录表与 pin 表各 256 项上限，超限返回 `ENOSPC`，不静默驱逐；
//! - 权限：建目录/取消 pin/删目录均要求 SYSTEM 域 `SYSTEM_CAP_BPF`（bootstrap
//!   PWM 0 恒有）；`bpf_syscall` 入口另行在命令解析前检查同一能力位。
//!
//! ## 边界（最小子集，fail-closed）
//!
//! - 不实现普通文件创建、读取、写入、重命名、打开、目录遍历（`open`/`read`/
//!   `write`/`readdir`/`rename` 等显式 `NotSupported`），只承载 BPF 对象 pin；
//! - 不在 `fs_init` 时清空已有挂载的 pin；仅当当前挂载表中已无 bpffs 挂载
//!   （例如全部卸载后重新挂载）时才清除残留 pin 表；
//! - 根目录不可 pin/unlink/rmdir；叶节点不可作为父目录。

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::{String, ToString};
use alloc::sync::Arc;

use super::authorize::require_system_bpf;
use super::inode::Inode;
use super::vfs_manager::VFS_MANAGER;
use super::vfs_types::{
    FileSystem, FsType, KernelError, KernelResult, SubjectId, VFS_MAX_NAME, VfsDirEntry,
    VfsFileType, VfsSeekWhence, VfsStat,
};
use crate::privileged::debug::{BpfMap, BpfProg};
use crate::privileged::sync::IrqSpinLock;

/// bpffs 目录表上限（根目录不计入）.
pub const BPFFS_MAX_DIRS: usize = 256;
/// bpffs pin 叶节点上限.
pub const BPFFS_MAX_PINS: usize = 256;

/// 被钉住的 BPF 对象：`Arc` 强引用即引用计数，取消 pin 且无 fd 后自然回收.
#[derive(Clone)]
pub enum BpfPinObject {
    /// 钉住的 BPF map.
    Map(Arc<BpfMap>),
    /// 钉住的 BPF 程序.
    Prog(Arc<BpfProg>),
}

/// bpffs 静态状态：目录相对路径集合 + pin 路径到对象的映射.
struct BpfFsState {
    dirs: BTreeSet<String>,
    pins: BTreeMap<String, BpfPinObject>,
}

impl BpfFsState {
    const fn new() -> Self {
        Self {
            dirs: BTreeSet::new(),
            pins: BTreeMap::new(),
        }
    }
}

static BPFFS_STATE: IrqSpinLock<BpfFsState> = IrqSpinLock::new(BpfFsState::new());

/// 全局 bpffs 单例 — 注册到 VFS 注册表.
pub static BPFFS_FS: BpfFs = BpfFs;

/// bpffs 的 `FileSystem` 实现（状态在静态 pin 表中，实例本身无状态）.
pub struct BpfFs;

impl BpfFs {
    /// 构造实例.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// 按挂载内相对路径钉住对象.
    ///
    /// 调用方（`bpf_syscall`）已完成 `SYSTEM_CAP_BPF` 权限门；本方法负责
    /// 路径规范化、父目录存在性、冲突与配额判定.
    ///
    /// # Errors
    /// 路径非法 `EINVAL`、父目录缺失 `ENOENT`、父节点非目录 `ENOTDIR`、
    /// 目标已存在 `EEXIST`、目标为根目录 `EISDIR`、配额耗尽 `ENOSPC`.
    pub fn pin(rel_path: &str, obj: BpfPinObject) -> KernelResult<()> {
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::IsDirectory);
        }
        let mut state = BPFFS_STATE.lock();
        if state.pins.contains_key(&path) || state.dirs.contains(&path) {
            return Err(KernelError::AlreadyExists);
        }
        let parent = parent_of(&path);
        if !parent.is_empty() && state.pins.contains_key(parent) {
            return Err(KernelError::NotADirectory);
        }
        if !parent.is_empty() && !state.dirs.contains(parent) {
            return Err(KernelError::FileNotFound);
        }
        if state.pins.len() >= BPFFS_MAX_PINS {
            return Err(KernelError::NoSpace);
        }
        state.pins.insert(path, obj);
        Ok(())
    }

    /// 按挂载内相对路径取回对象引用（不增加 pin 计数，调用方用于重建 fd）.
    ///
    /// # Errors
    /// 路径非法 `EINVAL`、目标是目录（含根）`EISDIR`、不存在 `ENOENT`.
    pub fn get(rel_path: &str) -> KernelResult<BpfPinObject> {
        let path = normalize_rel(rel_path)?;
        let state = BPFFS_STATE.lock();
        if path.is_empty() || state.dirs.contains(&path) {
            return Err(KernelError::IsDirectory);
        }
        state
            .pins
            .get(&path)
            .cloned()
            .ok_or(KernelError::FileNotFound)
    }

    /// 校验主体持有 SYSTEM 域 `SYSTEM_CAP_BPF`（bootstrap PWM 0 恒有）.
    fn require_bpf_cap(subject: SubjectId) -> KernelResult<()> {
        require_system_bpf(subject)
    }
}

impl Default for BpfFs {
    fn default() -> Self {
        Self::new()
    }
}

/// 把挂载内相对路径规范化为不含首尾 `/` 的路径；根返回空串.
///
/// 拒绝 `..`、`.`、空组件、尾随 `/` 与超长组件（`>= VFS_MAX_NAME`）.
fn normalize_rel(rel_path: &str) -> KernelResult<String> {
    if rel_path == "/" || rel_path.is_empty() {
        return Ok(String::new());
    }
    if rel_path.ends_with('/') {
        return Err(KernelError::InvalidArgument);
    }
    let path = rel_path.trim_start_matches('/');
    if path.is_empty() {
        return Ok(String::new());
    }
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(KernelError::InvalidArgument);
        }
        if component.len() >= VFS_MAX_NAME {
            return Err(KernelError::NameTooLong);
        }
    }
    Ok(path.to_string())
}

/// 路径的父目录（顶层条目父目录为空串，代表挂载根）.
fn parent_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(parent, _)| parent)
}

/// 稳定节点号：FNV-1a 32 位散列并按目录/叶节点区分低位.
fn node_id_for(path: &str, is_dir: bool) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for &byte in path.as_bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let hashed = if hash == 0 { 1 } else { hash };
    (hashed & !1) | u32::from(is_dir)
}

impl FileSystem for BpfFs {
    fn name(&self) -> &'static str {
        "bpffs"
    }

    fn fs_init(&self) -> KernelResult<()> {
        let mounts = VFS_MANAGER.current_mounts();
        let already_mounted = mounts
            .iter()
            .any(|mount| mount.used && mount.get_fs_type() == FsType::BpfFs);
        if !already_mounted {
            let mut state = BPFFS_STATE.lock();
            state.dirs.clear();
            state.pins.clear();
        }
        Ok(())
    }

    fn fs_mount(&self, _path: &str) -> KernelResult<()> {
        Ok(())
    }

    fn fs_open(
        &self,
        _rel_path: &str,
        _flags: u32,
        _subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        Err(KernelError::NotSupported)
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
        let path = normalize_rel(rel_path)?;
        let state = BPFFS_STATE.lock();
        let (is_dir, is_pin) = if path.is_empty() {
            (true, false)
        } else {
            (state.dirs.contains(&path), state.pins.contains_key(&path))
        };
        if !is_dir && !is_pin {
            return Err(KernelError::FileNotFound);
        }
        let (mode, perm, file_type) = if is_dir {
            (0o040_755u16, 0o755u16, VfsFileType::Dir)
        } else {
            (0o100_600u16, 0o600u16, VfsFileType::File)
        };
        Ok(VfsStat {
            node_id: node_id_for(&path, is_dir),
            mode,
            uid: 0,
            gid: 0,
            size: 0,
            owner_pwm: 0,
            group_pwm: 0,
            perm,
            file_type: file_type.as_u8(),
            ..VfsStat::default()
        })
    }

    fn fs_chmod(&self, _rel_path: &str, _mode: u16, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_chown(
        &self,
        _rel_path: &str,
        _owner_subject: SubjectId,
        _group_subject: SubjectId,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    fn fs_mkdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        Self::require_bpf_cap(subject)?;
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::AlreadyExists);
        }
        let mut state = BPFFS_STATE.lock();
        if state.dirs.contains(&path) || state.pins.contains_key(&path) {
            return Err(KernelError::AlreadyExists);
        }
        let parent = parent_of(&path);
        if !parent.is_empty() {
            if state.pins.contains_key(parent) {
                return Err(KernelError::NotADirectory);
            }
            if !state.dirs.contains(parent) {
                return Err(KernelError::FileNotFound);
            }
        }
        if state.dirs.len() >= BPFFS_MAX_DIRS {
            return Err(KernelError::NoSpace);
        }
        state.dirs.insert(path);
        Ok(())
    }

    fn fs_unlink(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        Self::require_bpf_cap(subject)?;
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::Busy);
        }
        let mut state = BPFFS_STATE.lock();
        if state.pins.remove(&path).is_some() {
            return Ok(());
        }
        if state.dirs.contains(&path) {
            return Err(KernelError::IsDirectory);
        }
        Err(KernelError::FileNotFound)
    }

    fn fs_rmdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        Self::require_bpf_cap(subject)?;
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::Busy);
        }
        let mut state = BPFFS_STATE.lock();
        if state.pins.contains_key(&path) {
            return Err(KernelError::NotADirectory);
        }
        if !state.dirs.contains(&path) {
            return Err(KernelError::FileNotFound);
        }
        let prefix = alloc::format!("{path}/");
        let child_dir = state.dirs.iter().any(|dir| dir.starts_with(&prefix));
        let child_pin = state.pins.keys().any(|pin| pin.starts_with(&prefix));
        if child_dir || child_pin {
            return Err(KernelError::NotEmpty);
        }
        state.dirs.remove(&path);
        Ok(())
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
        let path = normalize_rel(rel_path).ok()?;
        if path.is_empty() {
            return Some(node_id_for(&path, true));
        }
        let state = BPFFS_STATE.lock();
        if state.dirs.contains(&path) {
            Some(node_id_for(&path, true))
        } else if state.pins.contains_key(&path) {
            Some(node_id_for(&path, false))
        } else {
            None
        }
    }

    fn fs_seek(
        &self,
        _handle: u32,
        _offset: i64,
        _whence: VfsSeekWhence,
        _current: u64,
    ) -> KernelResult<u64> {
        Err(KernelError::NotSupported)
    }
}
