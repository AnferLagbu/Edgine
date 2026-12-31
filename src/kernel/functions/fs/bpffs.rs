#![deny(unsafe_code)]
#![deny(missing_docs)]
//! bpffs — BPF 对象钉住文件系统
//!
//! ## 职责
//!
//! - 为 `BPF_OBJ_PIN` / `BPF_OBJ_GET` 提供可挂载的路径空间：目录树 + 叶节点
//!   `BpfPinObject`（`Arc<BpfMap>` / `Arc<BpfProg>` 的强引用）；
//! - 路径生命周期：`mkdir` 建目录、`unlink` 取消 pin、`rmdir` 回收空目录、
//!   `rename` 同实例内移动/替换、`chmod`/`chown` 更新元数据；
//! - 普通文件视图：目录可 `open` + `readdir` 枚举；pinned map 文件可只读
//!   `open`/`read`（输出有界调试文本，格式非稳定 ABI），pinned prog 文件按
//!   Linux 语义 `open` 返回 `EIO`；普通文件写入/截断 fail-closed；
//! - `BPF_OBJ_GET` 的 `BPF_F_RDONLY`/`BPF_F_WRONLY` 选择 map fd 访问模式，
//!   对应 `lookup` 只读、`update`/`delete` 只写语义；`BPF_OBJ_PIN` 不接受
//!   这两个文件标志（Linux 语义，未知/非法位 `EINVAL`）；
//! - 配额：目录表与 pin 表各上限，超限返回 `ENOSPC`，不静默驱逐；
//! - 权限：目录/pin 变更及 `chmod`/`chown`/`rename` 要求 SYSTEM 域
//!   `SYSTEM_CAP_BPF`（bootstrap PWM 0 恒有）；普通文件打开/读取按 SGEG
//!   `FS_CAP_READ`/`FS_CAP_WRITE` 判定，pin 文件记录创建者属主；
//! - 挂载隔离：每个 `mount("bpffs")` 创建独立的 [`BpfFs`] 实例（目录/pin 表
//!   在实例内），等同于 Linux 每挂载独立 superblock；挂载命名空间克隆复制
//!   挂载表中的 `Arc<dyn FileSystem>`，克隆出的挂载共享同一实例/命名空间，
//!   在子命名空间中卸载或重新挂载不会影响父命名空间的 pin；最后一个挂载
//!   引用释放时实例析构，pin 持有的对象引用随之归还.
//!
//! ## 边界（fail-closed）
//!
//! - bpffs 不是通用可写文件系统：不允许通过 `open(O_CREAT)`/`write` 创建或
//!   修改普通文件，写入/截断显式 `NotSupported`；
//! - 不支持硬链接、符号链接、设备节点、xattr；`fs_read`/`fs_write`/`fs_seek`
//!   旧句柄入口保持 `NotSupported`（VFS 走 inode 句柄路径）；
//! - 根目录不可 pin/unlink/rmdir/rename；叶节点不可作为父目录.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use super::authorize::{
    AccessDecision, FS_CAP_READ, FS_CAP_WRITE, ObjectLabel, decide, require_system_bpf,
};
use super::inode::Inode;
use super::vfs_types::{
    BpfAccessMode, FileSystem, KernelError, KernelResult, SubjectId, VFS_MAX_NAME, VfsDirEntry,
    VfsFileType, VfsOpenFlags, VfsSeekWhence, VfsStat,
};
use crate::privileged::sync::IrqSpinLock;

pub use super::vfs_types::BpfPinObject;

/// bpffs 目录表上限（根目录不计入）.
pub const BPFFS_MAX_DIRS: usize = 256;
/// bpffs pin 叶节点上限.
pub const BPFFS_MAX_PINS: usize = 256;

/// 文件权限掩码.
const MODE_MASK: u16 = 0o7777;
/// 新建目录默认权限.
const DEFAULT_DIR_MODE: u16 = 0o755;
/// 新建 pin 文件默认权限.
const DEFAULT_FILE_MODE: u16 = 0o600;
/// 目录类型位.
const S_IFDIR: u16 = 0o040_000;
/// 普通文件类型位.
const S_IFREG: u16 = 0o100_000;

/// 目录或 pin 文件的元数据（权限位与属主）.
#[derive(Debug, Clone, Copy)]
struct BpfNodeMeta {
    /// 权限位（`0o000..=0o7777`）.
    mode: u16,
    /// 属主 PWM.
    owner_pwm: u64,
    /// 属组 PWM.
    group_pwm: u64,
}

impl BpfNodeMeta {
    /// 根目录元数据.
    const fn root() -> Self {
        Self {
            mode: DEFAULT_DIR_MODE,
            owner_pwm: 0,
            group_pwm: 0,
        }
    }

    /// 新建目录元数据（属主为创建者）.
    fn dir(owner: SubjectId) -> Self {
        Self {
            mode: DEFAULT_DIR_MODE,
            owner_pwm: owner.raw(),
            group_pwm: owner.raw(),
        }
    }

    /// 新建 pin 文件元数据（属主为 pin 创建者）.
    fn pin(owner: SubjectId) -> Self {
        Self {
            mode: DEFAULT_FILE_MODE,
            owner_pwm: owner.raw(),
            group_pwm: owner.raw(),
        }
    }
}

/// 单个 pin 叶节点：对象强引用 + 元数据.
struct BpfPinEntry {
    /// 钉住的 BPF 对象.
    object: BpfPinObject,
    /// 文件元数据.
    meta: BpfNodeMeta,
}

/// 单个 bpffs 挂载实例 (superblock) 的状态：目录元数据 + pin 映射.
struct BpfFsState {
    /// 非根目录相对路径 -> 元数据.
    dirs: BTreeMap<String, BpfNodeMeta>,
    /// pin 相对路径 -> 对象与元数据.
    pins: BTreeMap<String, BpfPinEntry>,
    /// 根目录元数据.
    root_meta: BpfNodeMeta,
}

impl BpfFsState {
    const fn new() -> Self {
        Self {
            dirs: BTreeMap::new(),
            pins: BTreeMap::new(),
            root_meta: BpfNodeMeta::root(),
        }
    }

    /// 查询路径对应节点元数据与是否目录.
    fn meta_of(&self, path: &str) -> Option<(BpfNodeMeta, bool)> {
        if path.is_empty() {
            return Some((self.root_meta, true));
        }
        if let Some(meta) = self.dirs.get(path) {
            return Some((*meta, true));
        }
        self.pins.get(path).map(|entry| (entry.meta, false))
    }

    /// 修改路径对应节点元数据；路径不存在返回 `None`.
    fn meta_mut(&mut self, path: &str) -> Option<&mut BpfNodeMeta> {
        if path.is_empty() {
            return Some(&mut self.root_meta);
        }
        if self.dirs.contains_key(path) {
            return self.dirs.get_mut(path);
        }
        self.pins.get_mut(path).map(|entry| &mut entry.meta)
    }

    /// 校验路径的父节点是目录（根视为目录）.
    fn check_parent_dir(&self, path: &str) -> KernelResult<()> {
        let parent = parent_of(path);
        if parent.is_empty() || self.dirs.contains_key(parent) {
            return Ok(());
        }
        if self.pins.contains_key(parent) {
            return Err(KernelError::NotADirectory);
        }
        Err(KernelError::FileNotFound)
    }

    /// 目录 `path` 下是否还有直接或间接子项.
    fn dir_nonempty(&self, path: &str) -> bool {
        let prefix = alloc::format!("{path}/");
        self.dirs.keys().any(|dir| dir.starts_with(&prefix))
            || self.pins.keys().any(|pin| pin.starts_with(&prefix))
    }

    /// 收集目录的直属子项 `(名称, 是否目录)`，按名称字典序排序.
    fn children_of(&self, path: &str) -> Vec<(String, bool)> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            alloc::format!("{path}/")
        };
        let mut children = BTreeMap::new();
        for dir in self.dirs.keys() {
            if let Some(name) = direct_child(dir, &prefix) {
                children.insert(name.to_string(), true);
            }
        }
        for pin in self.pins.keys() {
            if let Some(name) = direct_child(pin, &prefix) {
                children.insert(name.to_string(), false);
            }
        }
        children.into_iter().collect()
    }
}

/// 若 `path` 是 `prefix` 的直属子项则返回名称（不含更深层级）.
fn direct_child<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = path.strip_prefix(prefix)?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest)
}

/// 注册表模板 — 仅用于 `fs::init` 名称注册与能力探测.
///
/// 模板不持有状态（`bpffs_state: None`）；生产 `mount("bpffs")` 走
/// [`BpfFs::new`] 创建每挂载独立状态, 不共享本模板.
pub static BPFFS_FS: BpfFs = BpfFs::template();

/// bpffs 实例：每个挂载一份独立状态；已打开 inode 通过 `Arc` 共享该状态.
pub struct BpfFs {
    /// 实例内目录/pin 表锁 (具名叶锁, 层级 11; 只访问 `BTreeMap` 与克隆
    /// Arc, 不取其它锁). 模板实例为 `None`.
    bpffs_state: Option<Arc<IrqSpinLock<BpfFsState>>>,
}

impl BpfFs {
    /// 构造不带状态的注册表模板（仅 `BPFFS_FS` 使用）.
    #[must_use]
    pub const fn template() -> Self {
        Self { bpffs_state: None }
    }

    /// 构造一个空的 bpffs 实例 (新挂载 superblock).
    #[must_use]
    pub fn new() -> Self {
        Self {
            bpffs_state: Some(Arc::new(IrqSpinLock::named_lazy(
                "BPFFS_STATE.bpffs_state",
                BpfFsState::new(),
            ))),
        }
    }

    /// 取实例状态；模板实例返回 `NotSupported`.
    fn state(&self) -> KernelResult<&Arc<IrqSpinLock<BpfFsState>>> {
        self.bpffs_state.as_ref().ok_or(KernelError::NotSupported)
    }

    /// 在**本挂载实例内**按相对路径钉住对象.
    ///
    /// 调用方（`bpf_syscall`）已完成 `SYSTEM_CAP_BPF` 权限门；本方法负责
    /// 路径规范化、父目录存在性、冲突与配额判定.
    ///
    /// # Errors
    /// 路径非法 `EINVAL`、父目录缺失 `ENOENT`、父节点非目录 `ENOTDIR`、
    /// 目标已存在 `EEXIST`、目标为根目录 `EISDIR`、配额耗尽 `ENOSPC`.
    pub fn pin(&self, rel_path: &str, obj: BpfPinObject, subject: SubjectId) -> KernelResult<()> {
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::IsDirectory);
        }
        let state = self.state()?;
        let mut state = state.lock();
        if state.pins.contains_key(&path) || state.dirs.contains_key(&path) {
            return Err(KernelError::AlreadyExists);
        }
        state.check_parent_dir(&path)?;
        if state.pins.len() >= BPFFS_MAX_PINS {
            return Err(KernelError::NoSpace);
        }
        state.pins.insert(
            path,
            BpfPinEntry {
                object: obj,
                meta: BpfNodeMeta::pin(subject),
            },
        );
        Ok(())
    }

    /// 在**本挂载实例内**按相对路径取回对象引用（用于重建 fd）.
    ///
    /// # Errors
    /// 路径非法 `EINVAL`、目标是目录（含根）`EISDIR`、不存在 `ENOENT`.
    pub fn get(&self, rel_path: &str) -> KernelResult<BpfPinObject> {
        let path = normalize_rel(rel_path)?;
        let state = self.state()?;
        let state = state.lock();
        if path.is_empty() || state.dirs.contains_key(&path) {
            return Err(KernelError::IsDirectory);
        }
        state
            .pins
            .get(&path)
            .map(|entry| entry.object.clone())
            .ok_or(KernelError::FileNotFound)
    }

    /// 校验路径上节点的 `access` 访问权限（文件不存在时放行，由 `get`/`open`
    /// 返回不存在错误；避免在路径不存在时暴露权限判定差异）.
    fn authorize_path(
        &self,
        rel_path: &str,
        subject: SubjectId,
        access: BpfAccessMode,
    ) -> KernelResult<()> {
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Ok(());
        }
        let state = self.state()?;
        let state = state.lock();
        if let Some((meta, _)) = state.meta_of(&path) {
            check_access(meta, subject, access)?;
        }
        Ok(())
    }

    /// 校验主体持有 SYSTEM 域 `SYSTEM_CAP_BPF`（bootstrap PWM 0 恒有）.
    fn require_bpf_cap(subject: SubjectId) -> KernelResult<()> {
        require_system_bpf(subject)
    }

    /// 校验并更新路径元数据（`chmod`/`chown` 共用）.
    fn update_meta<F>(&self, rel_path: &str, subject: SubjectId, update: F) -> KernelResult<()>
    where
        F: FnOnce(&mut BpfNodeMeta),
    {
        Self::require_bpf_cap(subject)?;
        let path = normalize_rel(rel_path)?;
        let state = self.state()?;
        let mut state = state.lock();
        let meta = state.meta_mut(&path).ok_or(KernelError::FileNotFound)?;
        update(meta);
        Ok(())
    }

    /// 同实例内重命名目录；目标已存在时仅允许替换空目录.
    fn rename_dir(state: &mut BpfFsState, old: &str, new: &str) -> KernelResult<()> {
        if old == new {
            return Ok(());
        }
        let prefix = alloc::format!("{old}/");
        if new.starts_with(&prefix) {
            return Err(KernelError::InvalidArgument);
        }
        state.check_parent_dir(new)?;
        if state.pins.contains_key(new) {
            return Err(KernelError::NotADirectory);
        }
        if state.dirs.contains_key(new) {
            if state.dir_nonempty(new) {
                return Err(KernelError::NotEmpty);
            }
            state.dirs.remove(new);
        }
        move_dir_subtree(state, old, new, &prefix);
        Ok(())
    }

    /// 同实例内重命名 pin 文件；目标已存在 pin 时原子替换.
    fn rename_pin(state: &mut BpfFsState, old: &str, new: &str) -> KernelResult<()> {
        if old == new {
            return Ok(());
        }
        state.check_parent_dir(new)?;
        if state.dirs.contains_key(new) {
            return Err(KernelError::IsDirectory);
        }
        let Some(entry) = state.pins.remove(old) else {
            return Err(KernelError::FileNotFound);
        };
        state.pins.insert(new.to_string(), entry);
        Ok(())
    }
}

/// 把 `old` 及其后代目录/pin 键重写到 `new` 前缀下.
fn move_dir_subtree(state: &mut BpfFsState, old: &str, new: &str, prefix: &str) {
    let dirs: Vec<(String, BpfNodeMeta)> = state
        .dirs
        .iter()
        .filter(|(path, _)| *path == old || path.starts_with(prefix))
        .map(|(path, meta)| (path.clone(), *meta))
        .collect();
    let pins: Vec<(String, BpfPinObject, BpfNodeMeta)> = state
        .pins
        .iter()
        .filter(|(path, _)| path.starts_with(prefix))
        .map(|(path, entry)| (path.clone(), entry.object.clone(), entry.meta))
        .collect();
    for (path, _) in &dirs {
        state.dirs.remove(path);
    }
    for (path, _, _) in &pins {
        state.pins.remove(path);
    }
    for (path, meta) in dirs {
        let rewritten = rewrite_prefix(&path, old, new);
        state.dirs.insert(rewritten, meta);
    }
    for (path, object, meta) in pins {
        let rewritten = rewrite_prefix(&path, old, new);
        state.pins.insert(rewritten, BpfPinEntry { object, meta });
    }
}

/// 把以 `old` 为前缀的路径改写为以 `new` 为前缀.
fn rewrite_prefix(path: &str, old: &str, new: &str) -> String {
    if path == old {
        return new.to_string();
    }
    let rest = path.strip_prefix(old).unwrap_or(path);
    alloc::format!("{new}{rest}")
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

/// 校验主体对节点元数据的访问模式（SGEG `FS_CAP_READ`/`FS_CAP_WRITE`）.
fn check_access(meta: BpfNodeMeta, subject: SubjectId, access: BpfAccessMode) -> KernelResult<()> {
    let mut required = 0u64;
    if access.can_read() {
        required |= FS_CAP_READ;
    }
    if access.can_write() {
        required |= FS_CAP_WRITE;
    }
    if required == 0 {
        return Ok(());
    }
    let label = ObjectLabel {
        sensitivity: 0,
        owner: SubjectId::new(meta.owner_pwm),
        acl: None,
    };
    match decide(subject, label, required) {
        AccessDecision::Allow => Ok(()),
        AccessDecision::Deny => Err(KernelError::AccessDenied),
    }
}

/// 从 `open(2)` 标志解析访问模式并拒绝 bpffs 不支持的截断/追加/矛盾模式.
fn open_access(flags: u32) -> KernelResult<BpfAccessMode> {
    if flags & (VfsOpenFlags::TRUNC.bits() | VfsOpenFlags::APPEND.bits()) != 0 {
        return Err(KernelError::NotSupported);
    }
    let bits = flags
        & (VfsOpenFlags::RDONLY.bits() | VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::RDWR.bits());
    match bits {
        x if x == VfsOpenFlags::RDONLY.bits() => Ok(BpfAccessMode::ReadOnly),
        x if x == VfsOpenFlags::WRONLY.bits() => Ok(BpfAccessMode::WriteOnly),
        x if x == VfsOpenFlags::RDWR.bits() => Ok(BpfAccessMode::ReadWrite),
        0 => Ok(BpfAccessMode::ReadOnly),
        _ => Err(KernelError::InvalidArgument),
    }
}

/// 按元数据构造路径级/句柄级 stat.
fn make_stat(path: &str, is_dir: bool, meta: BpfNodeMeta) -> VfsStat {
    let type_bits = if is_dir { S_IFDIR } else { S_IFREG };
    let file_type = if is_dir {
        VfsFileType::Dir
    } else {
        VfsFileType::File
    };
    VfsStat {
        node_id: node_id_for(path, is_dir),
        mode: type_bits | (meta.mode & MODE_MASK),
        uid: 0,
        gid: 0,
        size: 0,
        owner_pwm: meta.owner_pwm,
        group_pwm: meta.group_pwm,
        perm: meta.mode & MODE_MASK,
        file_type: file_type.as_u8(),
        ..VfsStat::default()
    }
}

/// 目录句柄 inode：`readdir`/`stat`/`chmod`/`chown` 语义.
struct BpfDirInode {
    /// 共享挂载实例状态.
    state: Arc<IrqSpinLock<BpfFsState>>,
    /// 规范化相对路径（根为空串）.
    path: String,
    /// 节点号.
    node_id: u32,
}

impl BpfDirInode {
    /// 确认该目录仍然存在并读取其实时元数据.
    fn live_meta(&self) -> KernelResult<BpfNodeMeta> {
        let state = self.state.lock();
        let Some((meta, is_dir)) = state.meta_of(&self.path) else {
            return Err(KernelError::FileNotFound);
        };
        if !is_dir {
            return Err(KernelError::NotADirectory);
        }
        Ok(meta)
    }
}

impl Inode for BpfDirInode {
    fn read(&self, _offset: u64, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::IsDirectory)
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::IsDirectory)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        let meta = self.live_meta()?;
        Ok(make_stat(&self.path, true, meta))
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::IsDirectory)
    }

    fn readdir(&self, offset: u64) -> KernelResult<(String, VfsFileType, u32, u64)> {
        let state = self.state.lock();
        let Some((_, is_dir)) = state.meta_of(&self.path) else {
            return Err(KernelError::FileNotFound);
        };
        if !is_dir {
            return Err(KernelError::NotADirectory);
        }
        let children = state.children_of(&self.path);
        let Ok(index) = usize::try_from(offset) else {
            return Ok((String::new(), VfsFileType::File, 0, 0));
        };
        let Some((name, child_is_dir)) = children.get(index) else {
            return Ok((String::new(), VfsFileType::File, 0, 0));
        };
        let child_path = if self.path.is_empty() {
            name.clone()
        } else {
            alloc::format!("{}/{name}", self.path)
        };
        let node = node_id_for(&child_path, *child_is_dir);
        let file_type = if *child_is_dir {
            VfsFileType::Dir
        } else {
            VfsFileType::File
        };
        let next = offset.saturating_add(1);
        Ok((name.clone(), file_type, node, next))
    }

    fn seek(&self, _offset: i64, _whence: VfsSeekWhence, _current: u64) -> KernelResult<u64> {
        Err(KernelError::IsDirectory)
    }

    fn is_dir(&self) -> bool {
        true
    }

    fn chmod(&self, mode: u16, pwm: u64) -> KernelResult<()> {
        let subject = SubjectId::new(pwm);
        BpfFs::require_bpf_cap(subject)?;
        let mut state = self.state.lock();
        let meta = state
            .meta_mut(&self.path)
            .ok_or(KernelError::FileNotFound)?;
        meta.mode = mode & MODE_MASK;
        Ok(())
    }

    fn chown(&self, owner_pwm: u64, group_pwm: u64, pwm: u64) -> KernelResult<()> {
        let subject = SubjectId::new(pwm);
        BpfFs::require_bpf_cap(subject)?;
        let mut state = self.state.lock();
        let meta = state
            .meta_mut(&self.path)
            .ok_or(KernelError::FileNotFound)?;
        meta.owner_pwm = owner_pwm;
        meta.group_pwm = group_pwm;
        Ok(())
    }

    fn node_id(&self) -> u32 {
        self.node_id
    }

    fn mount_idx(&self) -> u32 {
        0
    }
}

/// pinned 对象文件句柄 inode：只读调试视图 + 访问模式门.
struct BpfPinInode {
    /// 共享挂载实例状态（元数据实时查询）.
    state: Arc<IrqSpinLock<BpfFsState>>,
    /// 规范化相对路径.
    path: String,
    /// 钉住对象（打开后即使 unlink 仍保持引用）.
    object: BpfPinObject,
    /// 打开时的访问模式.
    access: BpfAccessMode,
    /// 打开时元数据快照（unlink 后 stat 回落）.
    meta: BpfNodeMeta,
    /// 打开时节点号.
    node_id: u32,
}

impl BpfPinInode {
    /// 读取对象当前元数据；unlink 后回落打开时快照.
    fn current_meta(&self) -> BpfNodeMeta {
        let state = self.state.lock();
        state
            .pins
            .get(&self.path)
            .map_or(self.meta, |entry| entry.meta)
    }
}

impl Inode for BpfPinInode {
    fn read(&self, offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        if !self.access.can_read() {
            return Err(KernelError::BadFd);
        }
        let BpfPinObject::Map(map) = &self.object else {
            return Err(KernelError::Io);
        };
        let dump = map.debug_dump();
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= dump.len() {
            return Ok(0);
        }
        let n = buf.len().min(dump.len() - start);
        buf[..n].copy_from_slice(&dump[start..start + n]);
        Ok(n)
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        if !self.access.can_write() {
            return Err(KernelError::BadFd);
        }
        Err(KernelError::NotSupported)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        Ok(make_stat(&self.path, false, self.current_meta()))
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        if !self.access.can_write() {
            return Err(KernelError::BadFd);
        }
        Err(KernelError::NotSupported)
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current: u64) -> KernelResult<u64> {
        match whence {
            VfsSeekWhence::Set => u64::try_from(offset).map_err(|_| KernelError::InvalidArgument),
            VfsSeekWhence::Cur => {
                let base = i64::try_from(current).map_err(|_| KernelError::InvalidArgument)?;
                let new = base
                    .checked_add(offset)
                    .ok_or(KernelError::InvalidArgument)?;
                u64::try_from(new).map_err(|_| KernelError::InvalidArgument)
            }
            VfsSeekWhence::End => Err(KernelError::NotSupported),
        }
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn chmod(&self, mode: u16, pwm: u64) -> KernelResult<()> {
        let subject = SubjectId::new(pwm);
        BpfFs::require_bpf_cap(subject)?;
        let mut state = self.state.lock();
        let entry = state
            .pins
            .get_mut(&self.path)
            .ok_or(KernelError::FileNotFound)?;
        entry.meta.mode = mode & MODE_MASK;
        Ok(())
    }

    fn chown(&self, owner_pwm: u64, group_pwm: u64, pwm: u64) -> KernelResult<()> {
        let subject = SubjectId::new(pwm);
        BpfFs::require_bpf_cap(subject)?;
        let mut state = self.state.lock();
        let entry = state
            .pins
            .get_mut(&self.path)
            .ok_or(KernelError::FileNotFound)?;
        entry.meta.owner_pwm = owner_pwm;
        entry.meta.group_pwm = group_pwm;
        Ok(())
    }

    fn node_id(&self) -> u32 {
        self.node_id
    }

    fn mount_idx(&self) -> u32 {
        0
    }
}

impl FileSystem for BpfFs {
    fn name(&self) -> &'static str {
        "bpffs"
    }

    fn fs_init(&self) -> KernelResult<()> {
        // 每挂载实例创建时即为空状态; 不跨挂载清理任何表.
        Ok(())
    }

    fn fs_mount(&self, _path: &str) -> KernelResult<()> {
        Ok(())
    }

    fn fs_open(
        &self,
        rel_path: &str,
        flags: u32,
        subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        let path = normalize_rel(rel_path)?;
        let access = open_access(flags)?;
        let state = self.state()?.clone();
        let state_guard = state.lock();
        let Some((meta, is_dir)) = state_guard.meta_of(&path) else {
            return Err(KernelError::FileNotFound);
        };
        if is_dir {
            if access != BpfAccessMode::ReadOnly {
                return Err(KernelError::IsDirectory);
            }
            check_access(meta, subject, access)?;
            let node_id = node_id_for(&path, true);
            drop(state_guard);
            return Ok(Arc::new(BpfDirInode {
                state,
                path,
                node_id,
            }));
        }
        check_access(meta, subject, access)?;
        let entry = state_guard
            .pins
            .get(&path)
            .ok_or(KernelError::FileNotFound)?;
        if matches!(entry.object, BpfPinObject::Prog(_)) {
            // Linux bpffs 对 pinned prog 的普通 open 返回 EIO.
            return Err(KernelError::Io);
        }
        let object = entry.object.clone();
        let node_id = node_id_for(&path, false);
        drop(state_guard);
        Ok(Arc::new(BpfPinInode {
            state,
            path,
            object,
            access,
            meta,
            node_id,
        }))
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
        let state = self.state()?;
        let state = state.lock();
        let Some((meta, is_dir)) = state.meta_of(&path) else {
            return Err(KernelError::FileNotFound);
        };
        Ok(make_stat(&path, is_dir, meta))
    }

    fn fs_chmod(&self, rel_path: &str, mode: u16, subject: SubjectId) -> KernelResult<()> {
        self.update_meta(rel_path, subject, |meta| {
            meta.mode = mode & MODE_MASK;
        })
    }

    fn fs_chown(
        &self,
        rel_path: &str,
        owner_subject: SubjectId,
        group_subject: SubjectId,
        subject: SubjectId,
    ) -> KernelResult<()> {
        self.update_meta(rel_path, subject, |meta| {
            meta.owner_pwm = owner_subject.raw();
            meta.group_pwm = group_subject.raw();
        })
    }

    fn fs_mkdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        Self::require_bpf_cap(subject)?;
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::AlreadyExists);
        }
        let state = self.state()?;
        let mut state = state.lock();
        if state.dirs.contains_key(&path) || state.pins.contains_key(&path) {
            return Err(KernelError::AlreadyExists);
        }
        state.check_parent_dir(&path)?;
        if state.dirs.len() >= BPFFS_MAX_DIRS {
            return Err(KernelError::NoSpace);
        }
        state.dirs.insert(path, BpfNodeMeta::dir(subject));
        Ok(())
    }

    fn fs_unlink(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()> {
        Self::require_bpf_cap(subject)?;
        let path = normalize_rel(rel_path)?;
        if path.is_empty() {
            return Err(KernelError::Busy);
        }
        let state = self.state()?;
        let mut state = state.lock();
        if state.pins.remove(&path).is_some() {
            return Ok(());
        }
        if state.dirs.contains_key(&path) {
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
        let state = self.state()?;
        let mut state = state.lock();
        if state.pins.contains_key(&path) {
            return Err(KernelError::NotADirectory);
        }
        if !state.dirs.contains_key(&path) {
            return Err(KernelError::FileNotFound);
        }
        if state.dir_nonempty(&path) {
            return Err(KernelError::NotEmpty);
        }
        state.dirs.remove(&path);
        Ok(())
    }

    fn fs_rename(&self, old_path: &str, new_path: &str, subject: SubjectId) -> KernelResult<()> {
        Self::require_bpf_cap(subject)?;
        let old = normalize_rel(old_path)?;
        let new = normalize_rel(new_path)?;
        if old.is_empty() || new.is_empty() {
            return Err(KernelError::Busy);
        }
        let state = self.state()?;
        let mut state = state.lock();
        if state.dirs.contains_key(&old) {
            return Self::rename_dir(&mut state, &old, &new);
        }
        if state.pins.contains_key(&old) {
            return Self::rename_pin(&mut state, &old, &new);
        }
        Err(KernelError::FileNotFound)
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
        let state = self.state().ok()?;
        let state = state.lock();
        let (_, is_dir) = state.meta_of(&path)?;
        Some(node_id_for(&path, is_dir))
    }

    fn fs_bpf_pin(
        &self,
        rel_path: &str,
        obj: BpfPinObject,
        subject: SubjectId,
    ) -> KernelResult<()> {
        self.pin(rel_path, obj, subject)
    }

    fn fs_bpf_authorize(
        &self,
        rel_path: &str,
        subject: SubjectId,
        access: BpfAccessMode,
    ) -> KernelResult<()> {
        self.authorize_path(rel_path, subject, access)
    }

    fn fs_bpf_get(&self, rel_path: &str) -> KernelResult<BpfPinObject> {
        self.get(rel_path)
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
