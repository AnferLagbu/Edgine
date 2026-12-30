#![deny(missing_docs)]
//! VFS 管理器 (挂载表 + 路径解析) — functions 策略实现
//!
//! ## 阶段 4b 归属收敛 (当前权威)
//!
//! 自阶段 4b 起 VfsManager 实装归 `functions::fs::vfs_manager`, privileged
//! 侧不再持有挂载表; 逻辑 0 unsafe, 不直接操作硬件。
//!
//! ## B09-12/DECISION-H13 P1-B4 迁移记录 (2026-08-31) — 已被阶段 4b 取代
//!
//! 当时按"机制归 privileged"原则将 VfsManager 迁回 privileged; 阶段 4b 依
//! Minimalism 准则再次下沉 functions, 上述归属已失效。
//!
//! ## 架构
//!
//! VfsManager 管理挂载点表、当前工作目录与根前缀,
//! 提供 mount/unmount/resolve 等纯机制操作。
//! 不含 unsafe, 不直接操作硬件。
//!
//! per-process fd 表 (B-9.5) 已下沉至 `Process.fd_table` (`privileged::proc`),
//! 本文件不再持有 fd 表; fd→`OpenFile` 映射经 `functions::fs::vfs_get_fd_handle`
//! 读取当前进程 fd 表. 原全局 fd 表尺寸常量 `VFS_MAX_FDS` 已随其退役删除,
//! fd 上限唯一由 `privileged::proc::fd_table::MAX_FDS_PER_PROCESS` 承载.

use crate::functions::fs::vfs_types::{
    FileSystem, FsType, KernelError, MountFsRef, VFS_MAX_MOUNTS, VFS_MAX_PATH,
};
use crate::privileged::sync::IrqSpinLock as Mutex;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

// 路径上限必须与进程 FS 上下文缓冲同宽: 双方经 `root_into` / `cwd_into`
// 直接交换定长数组, 宽度漂移会静默截断根前缀.
const _: () = assert!(
    VFS_MAX_PATH == crate::privileged::proc::fs_context::FS_MAX_PATH,
    "VFS_MAX_PATH 与 FS_MAX_PATH 必须一致"
);

/// 单个挂载点条目 (路径 + 文件系统标识)
#[derive(Clone)]
pub struct VfsMount {
    /// 挂载点在真实路径空间中的位置 (NUL 结尾)
    pub path: [u8; VFS_MAX_PATH],
    fs_type: FsType,
    /// E6-4: trait object 绑定 (优先于 `fs_type` match); 可为静态注册实例或
    /// 挂载期创建的每挂载实例, 克隆挂载表共享同一 `Arc`.
    fs: Option<MountFsRef>,
    /// 该槽位是否已被占用
    pub used: bool,
}

impl Default for VfsMount {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl VfsMount {
    /// 构造空挂载点 (未占用, 路径为空, 类型 `Unknown`)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            path: [0; VFS_MAX_PATH],
            fs_type: FsType::Unknown,
            fs: None,
            used: false,
        }
    }

    /// 写入挂载路径 (超长部分截断, 只保留前 `VFS_MAX_PATH - 1` 字节)
    pub fn set_path(&mut self, path: &str) {
        let bytes = path.as_bytes();
        let len = bytes.len().min(VFS_MAX_PATH - 1);
        self.path[..len].copy_from_slice(&bytes[..len]);
        self.path[len] = 0;
    }

    /// 读取挂载路径 (非 UTF-8 时返回空串)
    #[must_use]
    pub fn get_path(&self) -> &str {
        let end = self
            .path
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(VFS_MAX_PATH);
        core::str::from_utf8(&self.path[..end]).unwrap_or("")
    }

    /// 按名称设置文件系统类型 (名称不可识别时记为 `Unknown`)
    pub fn set_fs_type(&mut self, name: &str) {
        self.fs_type = FsType::from_name(name);
    }

    /// 读取文件系统类型
    #[must_use]
    pub fn get_fs_type(&self) -> FsType {
        self.fs_type
    }

    /// 读取文件系统类型的名称
    #[must_use]
    pub fn get_fs_name(&self) -> &str {
        self.fs_type.as_str()
    }

    /// E6-4: 获取文件系统绑定 (优先于 `fs_type` match).
    ///
    /// 返回克隆的 [`MountFsRef`]: 静态后端为指针拷贝, 每挂载实例为 `Arc`
    /// 克隆, 调用方在挂载表锁外仍可安全持有.
    #[must_use]
    pub fn get_fs(&self) -> Option<MountFsRef> {
        self.fs.clone()
    }

    /// E6-4: 设置静态注册的 trait object.
    pub fn set_fs(&mut self, fs: &'static dyn FileSystem) {
        self.fs = Some(MountFsRef::Static(fs));
    }

    /// 设置挂载期创建的独立后端实例 (如 bpffs 每挂载 superblock).
    pub fn set_fs_instance(&mut self, fs: Arc<dyn FileSystem>) {
        self.fs = Some(MountFsRef::Owned(fs));
    }

    /// 清空挂载槽位的后端绑定 (卸载时释放 `Arc`, 最后引用回收 superblock 状态).
    pub fn clear_fs(&mut self) {
        self.fs = None;
    }
}

/// 路径解析结果 (命中的挂载点 + 相对路径)
pub struct ResolvedMount {
    /// 挂载点表中的槽位索引
    pub mount_idx: usize,
    /// 挂载点内的相对路径
    pub rel_path: &'static str,
    /// 该挂载点登记的文件系统类型
    pub fs_type: FsType,
    /// E6-4: trait object 绑定 (优先于 `fs_type`)
    pub fs: Option<MountFsRef>,
}

/// 初始挂载命名空间固定 ID (与 `MountNamespace::new` 的初值一致)
const INIT_MOUNT_NS_ID: u64 = 0;

/// 单个挂载命名空间的挂载表 (按 `MountNamespace` id 隔离).
#[derive(Clone)]
struct MountNamespaceTable {
    id: u64,
    mounts: [VfsMount; VFS_MAX_MOUNTS],
}

/// 构造空挂载表 (`VfsMount` 含 `Arc` 绑定, 不再 `Copy`, 不能直接用数组 repeat).
fn empty_mounts() -> [VfsMount; VFS_MAX_MOUNTS] {
    core::array::from_fn(|_| VfsMount::new())
}

impl MountNamespaceTable {
    fn empty(id: u64) -> Self {
        Self {
            id,
            mounts: empty_mounts(),
        }
    }
}

/// 确保 `id` 对应的挂载表存在; 若不存在则从父表复制.
///
/// 父表缺失时回落初始表 (或空表); 正常 unshare/clone 路径先建父表,
/// 仅 host 单元测试 / 异常 setns 目标会遇到缺失.
fn ensure_mount_table(tables: &mut Vec<MountNamespaceTable>, id: u64, parent_id: u64) -> usize {
    if let Some(idx) = tables.iter().position(|t| t.id == id) {
        return idx;
    }
    let mounts = if id == INIT_MOUNT_NS_ID {
        empty_mounts()
    } else if let Some(parent) = tables.iter().find(|t| t.id == parent_id) {
        parent.mounts.clone()
    } else if let Some(root) = tables.iter().find(|t| t.id == INIT_MOUNT_NS_ID) {
        root.mounts.clone()
    } else {
        empty_mounts()
    };
    tables.push(MountNamespaceTable { id, mounts });
    tables.len() - 1
}

/// 在挂载表中查找覆盖 `path` 的最长挂载点.
fn find_mount_idx(mounts: &[VfsMount; VFS_MAX_MOUNTS], path: &str) -> Option<usize> {
    let mut best_idx: Option<usize> = None;
    let mut best_len = 0usize;

    for (i, mount) in mounts.iter().enumerate() {
        if !mount.used {
            continue;
        }

        let mount_path = mount.get_path();

        if path == mount_path {
            if mount_path.len() > best_len {
                best_len = mount_path.len();
                best_idx = Some(i);
            }
        } else if path.starts_with(mount_path) {
            let next_char = path.as_bytes().get(mount_path.len());
            if (mount_path == "/" || next_char == Some(&b'/')) && mount_path.len() > best_len {
                best_len = mount_path.len();
                best_idx = Some(i);
            }
        }
    }

    best_idx
}

/// 全局 VFS 管理器 (挂载表 / cwd / 根前缀 / 快照)
pub struct VfsManager {
    /// 按 `MountNamespace` id 分组的挂载表集合
    mount_tables: Mutex<Vec<MountNamespaceTable>>,
    cwd: Mutex<[u8; VFS_MAX_PATH]>,
    /// 根前缀 (`chroot` / `pivot_root` 机制) — 用户视图 "/" 对应的真实路径
    root: Mutex<[u8; VFS_MAX_PATH]>,
    initialized: Mutex<bool>,
    snapshot: Mutex<Option<VfsSnapshot>>,
}

/// 默认根前缀 (含义: 用户视图与挂载表真实路径一致)
const DEFAULT_ROOT: [u8; VFS_MAX_PATH] = {
    let mut root = [0u8; VFS_MAX_PATH];
    root[0] = b'/';
    root
};

#[derive(Clone)]
struct VfsSnapshot {
    mount_tables: Vec<MountNamespaceTable>,
    cwd: [u8; VFS_MAX_PATH],
    root: [u8; VFS_MAX_PATH],
    /// 捕获时的进程 FS 上下文 `(cwd, root)`; 无进程上下文为 `None`.
    process_fs: Option<([u8; VFS_MAX_PATH], [u8; VFS_MAX_PATH])>,
}

/// 返回无尾斜杠路径 `s` 的父路径长度; 根之下统一收敛到 1 ("/")
fn truncate_to_parent(s: &[u8]) -> usize {
    match s.iter().rposition(|&b| b == b'/') {
        Some(0) | None => 1,
        Some(idx) => idx,
    }
}

impl Default for VfsManager {
    /// 使用默认构造 (等价于 `Self::new`)。
    fn default() -> Self {
        Self::new()
    }
}

impl VfsManager {
    /// 构造未初始化的管理器 (挂载表全空, 根前缀为 "/")
    #[must_use]
    pub const fn new() -> Self {
        Self {
            mount_tables: Mutex::new(Vec::new()),
            cwd: Mutex::new([0; VFS_MAX_PATH]),
            root: Mutex::new(DEFAULT_ROOT),
            initialized: Mutex::new(false),
            snapshot: Mutex::new(None),
        }
    }

    /// 在当前进程的挂载命名空间表上执行只读闭包.
    ///
    /// 先取当前进程 mount namespace id (只短持 namespaces 锁), 再进入挂载表锁;
    /// 两者不嵌套. 无进程上下文时按初始命名空间 (id 0) 处理.
    fn with_current_mounts<R>(&self, f: impl FnOnce(&[VfsMount; VFS_MAX_MOUNTS]) -> R) -> R {
        let (id, parent_id) =
            crate::privileged::proc::with_current_mount_namespace(|ns| (ns.id, ns.parent_id))
                .unwrap_or((INIT_MOUNT_NS_ID, INIT_MOUNT_NS_ID));
        let mut tables = self.mount_tables.lock();
        let idx = ensure_mount_table(&mut tables, id, parent_id);
        f(&tables[idx].mounts)
    }

    /// 在当前进程的挂载命名空间表上执行可变闭包.
    fn with_current_mounts_mut<R>(
        &self,
        f: impl FnOnce(&mut [VfsMount; VFS_MAX_MOUNTS]) -> R,
    ) -> R {
        let (id, parent_id) =
            crate::privileged::proc::with_current_mount_namespace(|ns| (ns.id, ns.parent_id))
                .unwrap_or((INIT_MOUNT_NS_ID, INIT_MOUNT_NS_ID));
        let mut tables = self.mount_tables.lock();
        let idx = ensure_mount_table(&mut tables, id, parent_id);
        f(&mut tables[idx].mounts)
    }

    /// 确保指定挂载命名空间表存在 (不存在时从父表复制).
    ///
    /// `setns` 切换到已有 mount namespace 时调用, 保证目标表可立即承接查询.
    pub fn ensure_mount_namespace(&self, id: u64, parent_id: u64) {
        let mut tables = self.mount_tables.lock();
        let _ = ensure_mount_table(&mut tables, id, parent_id);
    }

    /// 为 `unshare(CLONE_NEWNS)` / `clone(CLONE_NEWNS)` 创建子挂载表.
    ///
    /// 复制父表当前全部挂载点 (槽位索引保持不变, 共享后端的 inode
    /// `mount_idx` 在父子命名空间内一致); 后续任一方的 mount/unmount 只改
    /// 自己那张表.
    pub fn clone_mount_namespace(&self, parent_id: u64, child_id: u64) {
        if parent_id == child_id {
            return;
        }
        let mut tables = self.mount_tables.lock();
        if tables.iter().any(|t| t.id == child_id) {
            return;
        }
        let parent_idx = ensure_mount_table(&mut tables, parent_id, INIT_MOUNT_NS_ID);
        let mounts = tables[parent_idx].mounts.clone();
        tables.push(MountNamespaceTable {
            id: child_id,
            mounts,
        });
    }

    /// 复位初始挂载表 / cwd / 根前缀, 并置初始化完成
    pub fn init(&self) {
        {
            let mut tables = self.mount_tables.lock();
            tables.clear();
            tables.push(MountNamespaceTable::empty(INIT_MOUNT_NS_ID));
        }

        let mut cwd = self.cwd.lock();
        cwd[0] = b'/';
        cwd[1] = 0;

        // 根前缀重置为 "/" (chroot/pivot_root 状态不跨初始化存活)
        let mut root = self.root.lock();
        root[0] = b'/';
        root[1] = 0;

        *self.initialized.lock() = true;
    }

    /// 查找覆盖给定路径的最长挂载点, 返回其槽位索引
    pub fn find_mount(&self, path: &str) -> Option<usize> {
        self.with_current_mounts(|mounts| find_mount_idx(mounts, path))
    }

    /// 去掉挂载点前缀后的相对路径 (去掉前导 '/'; 恰好落在挂载点时返回 "/")
    pub fn get_relative_path<'a>(&self, path: &'a str, mount_idx: usize) -> &'a str {
        let mount_path_len = self.with_current_mounts(|mounts| {
            if mount_idx < VFS_MAX_MOUNTS {
                mounts[mount_idx].get_path().len()
            } else {
                usize::MAX
            }
        });
        if mount_path_len == usize::MAX || mount_path_len > path.len() {
            return path;
        }

        let rel_path = &path[mount_path_len..];
        let rel_path = rel_path.trim_start_matches('/');

        if rel_path.is_empty() { "/" } else { rel_path }
    }

    /// 解析路径命中的挂载点及其文件系统类型 (类型未知时返回 `None`)
    pub fn resolve_mount(&self, path: &str) -> Option<(usize, FsType)> {
        self.with_current_mounts(|mounts| {
            let mount_idx = find_mount_idx(mounts, path)?;
            let mount = &mounts[mount_idx];
            if !mount.used {
                return None;
            }
            let fs_type = mount.get_fs_type();
            if fs_type == FsType::Unknown {
                return None;
            }
            Some((mount_idx, fs_type))
        })
    }

    /// E6-4: 解析挂载点, 同时返回 trait object 绑定 (优先于 `fs_type`)
    pub fn resolve_mount_fs(&self, path: &str) -> Option<(usize, FsType, Option<MountFsRef>)> {
        self.with_current_mounts(|mounts| {
            let mount_idx = find_mount_idx(mounts, path)?;
            let mount = &mounts[mount_idx];
            if !mount.used {
                return None;
            }
            let fs_type = mount.get_fs_type();
            let fs = mount.get_fs();
            if fs_type == FsType::Unknown && fs.is_none() {
                return None;
            }
            Some((mount_idx, fs_type, fs))
        })
    }

    /// 按挂载槽位取后端 `FileSystem` 绑定（`fstatfs` 用）.
    ///
    /// 槽位越界、未占用或未绑定 trait object 时返回 `None`.
    #[must_use]
    pub fn fs_by_mount_idx(&self, mount_idx: u32) -> Option<MountFsRef> {
        let idx = usize::try_from(mount_idx).ok()?;
        if idx >= VFS_MAX_MOUNTS {
            return None;
        }
        self.with_current_mounts(|mounts| {
            let mount = &mounts[idx];
            if mount.used { mount.get_fs() } else { None }
        })
    }

    /// 复制当前进程挂载命名空间的挂载表快照 (`/proc/mounts` 渲染用).
    #[must_use]
    pub fn current_mounts(&self) -> [VfsMount; VFS_MAX_MOUNTS] {
        self.with_current_mounts(core::clone::Clone::clone)
    }

    /// 同步全部挂载命名空间中的文件系统, 返回 0 或最近一次负 errno.
    ///
    /// 同一 `FileSystem` 实例被多个挂载表共享时只同步一次.
    pub fn sync_mounted_filesystems(&self) -> i32 {
        let tables = self.mount_tables.lock();
        let mut last_err: i32 = 0;
        let mut seen: Vec<MountFsRef> = Vec::new();
        for table in tables.iter() {
            for mount in &table.mounts {
                if !mount.used {
                    continue;
                }
                if let Some(fs) = mount.get_fs() {
                    if seen.iter().any(|existing| existing.same_object(&fs)) {
                        continue;
                    }
                    let sync_fs = fs.clone();
                    seen.push(fs);
                    // SAFETY: fs_sync 为 FileSystem trait 的纯机制调用, 不引用
                    // 裸指针; 每挂载 Arc 实例在 seen 中保活, 互斥由
                    // VFS_MANAGER 挂载表锁维护.
                    match sync_fs.fs_sync() {
                        Ok(()) => {}
                        Err(e) => {
                            last_err = e.as_i32();
                            // 继续遍历其它挂载点, 不因单个 FS 失败而中断
                        }
                    }
                }
            }
        }
        last_err
    }

    /// 挂载文件系统到指定路径.
    ///
    /// # Errors
    /// 当该路径已挂载时返回 `AlreadyExists`; 当挂载表已满时返回 `NoSpace`.
    pub fn mount(&self, path: &str, fs_name: &str) -> Result<(), KernelError> {
        self.with_current_mounts_mut(|mounts| {
            for mount in mounts.iter() {
                if mount.used && mount.get_path() == path {
                    return Err(KernelError::AlreadyExists);
                }
            }

            for mount in mounts.iter_mut() {
                if !mount.used {
                    mount.set_path(path);
                    mount.set_fs_type(fs_name);
                    mount.used = true;

                    return Ok(());
                }
            }

            Err(KernelError::NoSpace)
        })
    }

    /// E6-4: 带 trait object 的挂载 (优先于 `fs_name` match)
    ///
    /// # Errors
    /// 当该路径已挂载时返回 `AlreadyExists`; 当挂载表已满时返回 `NoSpace`.
    pub fn mount_with_fs(
        &self,
        path: &str,
        fs_name: &str,
        fs: &'static dyn FileSystem,
    ) -> Result<(), KernelError> {
        self.mount_with_fs_idx(path, fs_name, fs).map(|_| ())
    }

    /// 同 [`VfsManager::mount_with_fs`], 但返回实际占用的挂载槽位.
    ///
    /// 文件系统在生成 inode 时需要携带真实 `mount_idx`（`RamFS` 的
    /// `fs_open`/`fs_create` 曾硬编码 0）; 仅返回 `()` 会让调用方拿不到槽位.
    ///
    /// # Errors
    /// 当该路径已挂载时返回 `AlreadyExists`; 当挂载表已满时返回 `NoSpace`.
    pub fn mount_with_fs_idx(
        &self,
        path: &str,
        fs_name: &str,
        fs: &'static dyn FileSystem,
    ) -> Result<usize, KernelError> {
        self.with_current_mounts_mut(|mounts| {
            for mount in mounts.iter() {
                if mount.used && mount.get_path() == path {
                    return Err(KernelError::AlreadyExists);
                }
            }

            for (idx, mount) in mounts.iter_mut().enumerate() {
                if !mount.used {
                    mount.set_path(path);
                    mount.set_fs_type(fs_name);
                    mount.set_fs(fs);
                    mount.used = true;

                    return Ok(idx);
                }
            }

            Err(KernelError::NoSpace)
        })
    }

    /// 挂载一个挂载期创建的独立 `FileSystem` 实例 (`Arc` 由挂载表持有).
    ///
    /// 与 [`VfsManager::mount_with_fs_idx`] 的差别: 该实例不来自全局注册表,
    /// 每个挂载调用创建一个 (例如 bpffs 每挂载 superblock). 克隆挂载命名空间
    /// 复制 `Arc`, 因此克隆出的挂载共享同一实例/状态; 只卸载一方不会销毁
    /// 另一方仍引用的状态, 所有挂载卸载后 `Arc` 归零并释放 pin 表.
    ///
    /// # Errors
    /// 当该路径已挂载时返回 `AlreadyExists`; 当挂载表已满时返回 `NoSpace`.
    pub fn mount_with_fs_instance_idx(
        &self,
        path: &str,
        fs_name: &str,
        fs: Arc<dyn FileSystem>,
    ) -> Result<usize, KernelError> {
        self.with_current_mounts_mut(|mounts| {
            for mount in mounts.iter() {
                if mount.used && mount.get_path() == path {
                    return Err(KernelError::AlreadyExists);
                }
            }

            for (idx, mount) in mounts.iter_mut().enumerate() {
                if !mount.used {
                    mount.set_path(path);
                    mount.set_fs_type(fs_name);
                    mount.set_fs_instance(fs);
                    mount.used = true;

                    return Ok(idx);
                }
            }

            Err(KernelError::NoSpace)
        })
    }

    /// 指定路径是否恰为某个已用挂载点 (精确匹配, 不做最长前缀归并).
    ///
    /// 与 [`VfsManager::find_mount`] 的区别: 后者把任意子路径归并到覆盖它的挂载,
    /// 本判据只认挂载点本身 —— `pivot_root` 要求 `new_root` 是挂载点 (Linux 语义).
    #[must_use]
    pub fn is_mount_point(&self, path: &str) -> bool {
        self.with_current_mounts(|mounts| {
            mounts
                .iter()
                .any(|mount| mount.used && mount.get_path() == path)
        })
    }

    /// 把一个已挂载点搬到另一路径 (Linux `mount --move` / `pivot_root` 的 `put_old` 语义).
    ///
    /// 只改挂载表登记路径, 不卸载/重建文件系统实例; 旧路径在搬运后不再命中,
    /// 新路径开始覆盖对应子树. 调用方须保证目标路径已在目标文件系统中存在.
    ///
    /// # Errors
    /// 源路径未挂载返回 `FileNotFound`; 目标路径已有挂载返回 `AlreadyExists`.
    pub fn move_mount(&self, from: &str, to: &str) -> Result<(), KernelError> {
        self.with_current_mounts_mut(|mounts| {
            if mounts.iter().any(|m| m.used && m.get_path() == to) {
                return Err(KernelError::AlreadyExists);
            }
            let Some(idx) = mounts.iter().position(|m| m.used && m.get_path() == from) else {
                return Err(KernelError::FileNotFound);
            };
            // 搬移会改变真实路径到挂载的映射; 先清 dcache/icache, 避免旧路径缓存跨根命中.
            crate::functions::fs::dcache::flush_all();
            mounts[idx].set_path(to);
            Ok(())
        })
    }

    /// 卸载指定路径的挂载.
    ///
    /// # Errors
    /// 当该路径未挂载时返回 `FileNotFound`.
    pub fn unmount(&self, path: &str) -> Result<(), KernelError> {
        self.with_current_mounts_mut(|mounts| {
            for mount in mounts.iter_mut() {
                if mount.used && mount.get_path() == path {
                    // 卸载前清空 dcache/icache
                    crate::functions::fs::dcache::flush_all();
                    mount.used = false;
                    // 释放挂载表持有的实例引用; 若命名空间克隆仍引用同一
                    // superblock, 其 pin/目录状态继续存活, 最后一个引用释放后
                    // 随 Arc 自然销毁.
                    mount.clear_fs();
                    return Ok(());
                }
            }

            Err(KernelError::FileNotFound)
        })
    }

    /// 设置当前工作目录 (视图路径; 超长部分截断)
    ///
    /// 写全局缺省; 有进程上下文时用 [`VfsManager::set_current_cwd`].
    pub fn set_cwd(&self, path: &str) {
        let mut cwd = self.cwd.lock();
        let bytes = path.as_bytes();
        let len = bytes.len().min(VFS_MAX_PATH - 1);
        cwd[..len].copy_from_slice(&bytes[..len]);
        cwd[len] = 0;
    }

    /// 读取当前工作目录 (视图路径)
    ///
    /// 读全局缺省; 有进程上下文时用 [`VfsManager::current_cwd`].
    pub fn get_cwd(&self) -> String {
        let cwd = self.cwd.lock();
        let end = cwd.iter().position(|&b| b == 0).unwrap_or(VFS_MAX_PATH);
        String::from(core::str::from_utf8(&cwd[..end]).unwrap_or("/"))
    }

    /// 读取当前根前缀 (真实路径; 默认 "/")
    ///
    /// 读全局缺省; 有进程上下文时用 [`VfsManager::current_root_string`].
    pub fn get_root(&self) -> String {
        let root = self.root.lock();
        let end = root.iter().position(|&b| b == 0).unwrap_or(VFS_MAX_PATH);
        String::from(core::str::from_utf8(&root[..end]).unwrap_or("/"))
    }

    /// 读取**当前进程**的工作目录; 无进程上下文时回落全局缺省.
    pub fn current_cwd(&self) -> String {
        crate::privileged::proc::with_current_fs_context(
            crate::privileged::proc::FsContext::cwd_string,
        )
        .unwrap_or_else(|| self.get_cwd())
    }

    /// 读取**当前进程**的根前缀 (真实路径); 无进程上下文时回落全局缺省.
    pub fn current_root_string(&self) -> String {
        crate::privileged::proc::with_current_fs_context(
            crate::privileged::proc::FsContext::root_string,
        )
        .unwrap_or_else(|| self.get_root())
    }

    /// 读取当前进程根前缀的定长快照 (NUL 结尾); 无进程上下文时回落全局缺省.
    fn current_root_bytes(&self) -> [u8; VFS_MAX_PATH] {
        crate::privileged::proc::with_current_fs_context(|ctx| {
            let mut buf = [0u8; VFS_MAX_PATH];
            let _ = ctx.root_into(&mut buf);
            buf
        })
        .unwrap_or_else(|| *self.root.lock())
    }

    /// 设置**当前进程**的工作目录 (视图路径); 无进程上下文时写全局缺省.
    pub fn set_current_cwd(&self, path: &str) {
        if crate::privileged::proc::with_current_fs_context(|ctx| ctx.set_cwd(path)).is_none() {
            self.set_cwd(path);
        }
    }

    /// 设置**当前进程**的根前缀 (真实路径); 无进程上下文时写全局缺省.
    ///
    /// 语义同 [`VfsManager::set_root`]: 切根后工作目录重置为视图根 "/".
    pub fn set_current_root(&self, real_root: &str) {
        if crate::privileged::proc::with_current_fs_context(|ctx| ctx.set_root(real_root)).is_none()
        {
            self.set_root(real_root);
        }
    }

    /// 设置根前缀 (`chroot` / `pivot_root` 机制)
    ///
    /// `real_root` 必须是**真实路径** (调用方先经 `resolve_user_path` 归一化).
    /// 语义与 Linux `chroot` 一致: 切根后当前工作目录重置为视图根 "/".
    // SIMPLIFIED: 仅切根 + 重置 cwd, 不做挂载表/已打开 fd 的根可达性校验 (Linux
    // 亦不强制); 影响面: 已打开 fd 仍可访问旧根之外的对象; 何时需扩展: 需要
    // Linux `pivot_root` 的 "旧根不可达" 强语义时补充 fd 遍历校验.
    pub fn set_root(&self, real_root: &str) {
        let bytes = real_root.as_bytes();
        let mut root = self.root.lock();
        let len = bytes.len().min(VFS_MAX_PATH - 1);
        root[..len].copy_from_slice(&bytes[..len]);
        root[len] = 0;
        if len == 0 {
            root[0] = b'/';
            root[1] = 0;
        }
        drop(root);
        self.set_cwd("/");
    }

    /// 单一权威路径归一化 (视图路径) — 就地写入 `out`, 返回有效长度
    ///
    /// 语义 (`chroot` / `pivot_root` 逃逸防护的关键):
    /// - 绝对路径以视图根 "/" 为起点; 相对路径以当前视图 cwd 为起点
    /// - 逐组件处理: `.` 忽略; `..` 上溯一级但**钳制在视图根内** (不可逃逸)
    /// - 结果恒以 '/' 开头且无尾随 '/' (视图根除外)
    ///
    /// 返回 `None` 表示结果超出 `VFS_MAX_PATH` (调用方按 ENAMETOOLONG 处理).
    fn normalize_view_path_into(&self, path: &str, out: &mut [u8; VFS_MAX_PATH]) -> Option<usize> {
        let bytes = path.as_bytes();
        let absolute = bytes.first() == Some(&b'/');

        // 基准 (视图根 或 视图 cwd) 写入 `out`
        let mut i = usize::from(absolute);
        let mut len = if absolute {
            out[0] = b'/';
            1
        } else {
            let cwd = self.current_cwd();
            let b = cwd.as_bytes();
            if b.first() == Some(&b'/') {
                let mut n = b.len().min(VFS_MAX_PATH - 1);
                // 去除尾随 '/' ("/home/" → "/home"), 避免拼接出双斜杠
                if n > 1 && b[n - 1] == b'/' {
                    n -= 1;
                }
                out[..n].copy_from_slice(&b[..n]);
                n
            } else {
                out[0] = b'/';
                1
            }
        };

        // 逐组件归一化
        while i < bytes.len() {
            let start = i;
            while i < bytes.len() && bytes[i] != b'/' {
                i += 1;
            }
            let comp = &bytes[start..i];
            i += 1;
            match comp {
                b"" | b"." => {}
                b".." => {
                    // 上溯一级; len == 1 (视图根) 时保持原地, 实现根内钳制
                    if len > 1 {
                        len = truncate_to_parent(&out[..len]);
                    }
                }
                _ => {
                    if len > 1 {
                        if len + 1 >= VFS_MAX_PATH {
                            return None;
                        }
                        out[len] = b'/';
                        len += 1;
                    }
                    if len + comp.len() >= VFS_MAX_PATH {
                        return None;
                    }
                    out[len..len + comp.len()].copy_from_slice(comp);
                    len += comp.len();
                }
            }
        }
        Some(len)
    }

    /// 用户路径 → 视图路径 (仅归一化, 不加根前缀) — 供 `chdir` 保存 cwd
    ///
    /// cwd 语义为视图路径 (根前缀之外的相对基准), 故与 `resolve_user_path` 区分.
    pub fn resolve_view_path<'a>(
        &self,
        path: &str,
        out: &'a mut [u8; VFS_MAX_PATH],
    ) -> Option<&'a str> {
        let len = self.normalize_view_path_into(path, out)?;
        core::str::from_utf8(&out[..len]).ok()
    }

    /// 用户路径 → 真实路径 (视图归一化 + 根前缀拼接) — 就地写入 `out`
    ///
    /// 所有接受用户路径的 VFS 入口必须经此函数解析 (单一权威入口).
    /// 默认根 "/" 时返回值与改造前逐字节等价.
    /// 返回 `None` 表示路径超长或非 UTF-8 边界 (调用方按 ENAMETOOLONG/EINVAL 处理).
    pub fn resolve_user_path<'a>(
        &self,
        path: &str,
        out: &'a mut [u8; VFS_MAX_PATH],
    ) -> Option<&'a str> {
        let mut view = [0u8; VFS_MAX_PATH];
        let view_len = self.normalize_view_path_into(path, &mut view)?;

        let root = self.current_root_bytes();
        let root_len = root.iter().position(|&b| b == 0).unwrap_or(VFS_MAX_PATH);

        // 默认根: 视图路径即真实路径 (无额外分配/拷贝语义变化)
        if root_len <= 1 {
            out[..view_len].copy_from_slice(&view[..view_len]);
            return core::str::from_utf8(&out[..view_len]).ok();
        }

        // 拼接: 根前缀 + 视图路径 (视图路径恒以 '/' 开头, 故取 [1..] 作为尾部)
        let tail = if view_len > 1 {
            &view[1..view_len]
        } else {
            &view[..0]
        };
        if root_len + 1 + tail.len() >= VFS_MAX_PATH {
            return None;
        }
        out[..root_len].copy_from_slice(&root[..root_len]);
        let len = if tail.is_empty() {
            root_len
        } else {
            out[root_len] = b'/';
            out[root_len + 1..root_len + 1 + tail.len()].copy_from_slice(tail);
            root_len + 1 + tail.len()
        };
        core::str::from_utf8(&out[..len]).ok()
    }

    /// 捕获当前挂载表 / cwd / 根前缀快照 (供 freg 回滚)
    pub fn capture_snapshot(&self) {
        let tables_data = self.mount_tables.lock().clone();
        let cwd_data = *self.cwd.lock();
        let root_data = *self.root.lock();
        // K-03: 进程 FS 上下文存在时单独快照 —— 它才是路径解析的权威来源.
        let process_fs = crate::privileged::proc::with_current_fs_context(|ctx| {
            let mut cwd = [0u8; VFS_MAX_PATH];
            let mut root = [0u8; VFS_MAX_PATH];
            let _ = ctx.cwd_into(&mut cwd);
            let _ = ctx.root_into(&mut root);
            (cwd, root)
        });
        *self.snapshot.lock() = Some(VfsSnapshot {
            mount_tables: tables_data,
            cwd: cwd_data,
            root: root_data,
            process_fs,
        });
    }

    /// 从最近一次快照恢复挂载表 / cwd / 根前缀 (无快照时为空操作)
    pub fn restore_from_snapshot(&self) {
        // 快照锁内只做克隆: 后续进程 FS 恢复会触达进程表 (层级 7), 不得在
        // VFS 域锁内按 11 → 7 反向取锁.
        let Some(snap) = self.snapshot.lock().clone() else {
            return;
        };
        self.mount_tables.lock().clone_from(&snap.mount_tables);
        *self.cwd.lock() = snap.cwd;
        *self.root.lock() = snap.root;
        // K-03: 有进程 FS 快照时同步回滚; 先恢复根 (其内部重置 cwd)
        // 再恢复 cwd, 顺序不可颠倒.
        if let Some((cwd_bytes, root_bytes)) = snap.process_fs {
            let len_of =
                |buf: &[u8; VFS_MAX_PATH]| buf.iter().position(|&b| b == 0).unwrap_or(VFS_MAX_PATH);
            let cwd = core::str::from_utf8(&cwd_bytes[..len_of(&cwd_bytes)]).unwrap_or("/");
            let root = core::str::from_utf8(&root_bytes[..len_of(&root_bytes)]).unwrap_or("/");
            let _ = crate::privileged::proc::with_current_fs_context(|ctx| {
                ctx.set_root(root);
                ctx.set_cwd(cwd);
            });
        }
    }
}

/// 全局 VFS 管理器实例
pub static VFS_MANAGER: VfsManager = VfsManager::new();

/// VFS 子系统初始化 — 注册 freg 回调 + 初始化 `VFS_MANAGER`
///
/// 阶段 4b 已下沉 functions; freg 回调经 privileged 机制 (`RECOVERY_MANAGER`) 注册.
pub fn init() {
    VFS_MANAGER.init();

    // freg 回调注册 (引用 privileged::freg 机制)
    if let Some(dom) = crate::privileged::freg::RECOVERY_MANAGER.lock().find(2) {
        *dom.capture_cb.lock() = Some(vfs_freg_capture_cb);
        *dom.rollback_cb.lock() = Some(vfs_freg_rollback_cb);
    }
}

fn vfs_freg_capture_cb() {
    VFS_MANAGER.capture_snapshot();
}

fn vfs_freg_rollback_cb() -> bool {
    VFS_MANAGER.restore_from_snapshot();
    true
}

// ============================================================================
// 单元测试 (DECISION-080 双轨: 纯逻辑测试归源侧 #[cfg(test)])
// ============================================================================
//
// 全部用例使用局部 `VfsManager::new()` 实例, 不触碰全局 `VFS_MANAGER`.

#[cfg(test)]
mod tests {
    use super::*;

    /// 局部实例归一化比对 (栈上缓冲, 零分配)
    fn resolve_is(mgr: &VfsManager, path: &str, expected: &str) -> bool {
        let mut buf = [0u8; VFS_MAX_PATH];
        mgr.resolve_user_path(path, &mut buf) == Some(expected)
    }

    #[test]
    fn test_vfs_mount_unmount() {
        let mgr = VfsManager::new();
        let result = mgr.mount("/", "ramfs");
        assert!(result.is_ok(), "mount / should succeed");

        let dup = mgr.mount("/", "ramfs");
        assert!(dup.is_err(), "duplicate mount should fail");

        let found = mgr.find_mount("/");
        assert!(found.is_some(), "should find / mount");

        let unmount_result = mgr.unmount("/");
        assert!(unmount_result.is_ok(), "unmount / should succeed");

        let not_found = mgr.find_mount("/");
        assert!(not_found.is_none(), "should not find / after unmount");
    }

    /// RamFS 生成 inode 时需要真实挂载槽位；0 号槽被占用后必须是 1.
    ///
    /// 回归: `fs_open` 曾硬编码 `mount_idx=0`，根切换后 0 号槽可能已是别的
    /// 文件系统，mmap 写回会解析到错误后端并静默写 0 字节.
    #[test]
    fn test_mount_with_fs_idx_returns_real_slot() {
        let mgr = VfsManager::new();
        let ramfs = crate::functions::fs::ramfs_core::ramfs_fs();
        assert!(mgr.mount_with_fs("/", "ramfs", ramfs).is_ok());
        let idx = mgr
            .mount_with_fs_idx("/data", "ramfs", ramfs)
            .expect("第二个挂载应成功");
        assert_eq!(idx, 1, "0 号槽已占用时第二个挂载应落在 1 号槽");
    }

    #[test]
    fn test_move_mount_rehomes_and_rejects_conflicts() {
        let mgr = VfsManager::new();
        assert!(mgr.mount("/", "ramfs").is_ok());
        assert!(mgr.mount("/disk", "egfs").is_ok());
        assert!(mgr.mount("/target", "ramfs").is_ok());

        assert!(matches!(
            mgr.move_mount("/disk", "/target"),
            Err(KernelError::AlreadyExists)
        ));
        assert!(matches!(
            mgr.move_mount("/missing", "/oldroot"),
            Err(KernelError::FileNotFound)
        ));
        assert!(mgr.move_mount("/disk", "/disk/oldroot").is_ok());
        assert!(!mgr.is_mount_point("/disk"));
        assert_eq!(
            mgr.resolve_mount("/disk/oldroot").map(|(_, fs)| fs),
            Some(FsType::Egfs)
        );
    }

    #[test]
    fn test_vfs_resolve_mount() {
        let mgr = VfsManager::new();
        let _ = mgr.mount("/", "ramfs");
        let _ = mgr.mount("/home", "egfs");

        let root = mgr.resolve_mount("/");
        assert!(root.is_some(), "should resolve /");
        let (_idx, fs_type) = root.unwrap();
        assert_eq!(fs_type, FsType::RamFs, "/ should be RamFs");

        let home = mgr.resolve_mount("/home/user/file.txt");
        assert!(home.is_some(), "should resolve /home/user/file.txt");
        let (_, home_fs) = home.unwrap();
        assert_eq!(home_fs, FsType::Egfs, "/home should be Egfs");

        let rel = mgr.get_relative_path("/home/user/file.txt", home.unwrap().0);
        assert_eq!(rel, "user/file.txt", "relative path mismatch");
    }

    #[test]
    fn test_vfs_cwd() {
        let mgr = VfsManager::new();
        mgr.set_cwd("/home/user");
        let cwd = mgr.get_cwd();
        assert_eq!(cwd, "/home/user", "cwd mismatch");
    }

    #[test]
    fn test_vfs_snapshot_restore() {
        let mgr = VfsManager::new();
        let _ = mgr.mount("/", "ramfs");
        mgr.capture_snapshot();

        let _ = mgr.unmount("/");
        assert!(
            mgr.find_mount("/").is_none(),
            "mount should be gone after unmount"
        );

        mgr.restore_from_snapshot();
        let found = mgr.find_mount("/");
        assert!(
            found.is_some(),
            "mount should be restored after snapshot restore"
        );
    }

    // ========================================================================
    // T1 G7: VFS 根前缀归一化 (chroot / pivot_root 机制)
    // ========================================================================

    /// 默认根: 绝对路径逐字节等价 (无点组件时与改造前一致)
    #[test]
    fn test_resolve_default_root() {
        let mgr = VfsManager::new();
        assert_eq!(mgr.get_root(), "/", "默认根应为 /");
        assert!(
            resolve_is(&mgr, "/home/user/file.txt", "/home/user/file.txt"),
            "默认根下绝对路径应原样返回"
        );
    }

    /// `.` / `..` 组件归一化 + 视图根内钳制 (逃逸防护)
    #[test]
    fn test_resolve_dot_components() {
        let mgr = VfsManager::new();
        assert!(resolve_is(&mgr, "/a/b/../c", "/a/c"), ".. 应上溯一级");
        assert!(
            resolve_is(&mgr, "/a/./b//c/", "/a/b/c"),
            ". 与空组件应被忽略, 尾随 / 应去除"
        );
        assert!(
            resolve_is(&mgr, "/../../x", "/x"),
            ".. 应钳制在视图根内 (不可逃逸)"
        );
        assert!(resolve_is(&mgr, "/..", "/"), "根之上仍为根");
        assert!(resolve_is(&mgr, "/", "/"), "根路径应归一化为 /");
    }

    /// 相对路径以视图 cwd 为基准
    #[test]
    fn test_resolve_relative_to_cwd() {
        // 解析优先读当前进程 FS 上下文, 须与安装临时进程的用例串行化.
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let mgr = VfsManager::new();
        mgr.set_cwd("/home/user");
        assert!(
            resolve_is(&mgr, "file.txt", "/home/user/file.txt"),
            "相对路径应拼接 cwd"
        );
        assert!(
            resolve_is(&mgr, "../other", "/home/other"),
            "相对路径 .. 应上溯 cwd 一级"
        );

        // chdir 经 resolve_view_path 存储 (视图路径, 无根前缀)
        let mut buf = [0u8; VFS_MAX_PATH];
        let view = mgr.resolve_view_path("/opt/./srv/../app", &mut buf);
        assert_eq!(view, Some("/opt/app"), "resolve_view_path 应归一化视图路径");
    }

    /// 根前缀: 视图路径 → 真实路径拼接 + 切根后 cwd 重置
    #[test]
    fn test_resolve_with_root_prefix() {
        // 根前缀解析优先读当前进程 FS 上下文, 须与安装临时进程的用例串行化.
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let mgr = VfsManager::new();
        assert!(resolve_is(&mgr, "/tmp", "/tmp"), "前置: 默认根下路径不变");

        mgr.set_root("/jail");
        assert_eq!(mgr.get_root(), "/jail", "切根后 root 应为 /jail");
        assert_eq!(mgr.get_cwd(), "/", "切根后 cwd 应重置为 /");
        assert!(
            resolve_is(&mgr, "/etc/passwd", "/jail/etc/passwd"),
            "视图路径应拼接根前缀"
        );
        assert!(
            resolve_is(&mgr, "/../..", "/jail"),
            "根前缀之外的 .. 不应逃逸 (钳制在视图根)"
        );
        assert!(resolve_is(&mgr, "/", "/jail"), "视图根应映射为根前缀自身");

        // 相对路径基于视图 cwd (cwd 为视图路径, 与根前缀无关)
        mgr.set_cwd("/sub");
        assert!(
            resolve_is(&mgr, "f", "/jail/sub/f"),
            "切根后相对路径应为 根前缀 + 视图路径"
        );

        // 快照往返携带 root (freg 回滚语义)
        mgr.capture_snapshot();
        mgr.set_root("/other");
        assert_eq!(mgr.get_root(), "/other", "第二次切根应生效");
        mgr.restore_from_snapshot();
        assert_eq!(mgr.get_root(), "/jail", "快照恢复应还原根前缀");
    }
}
