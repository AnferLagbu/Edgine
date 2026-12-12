//! @SAFE: 本文件不含 unsafe 代码。
//!
//! `procfs` 的 VFS 适配层 — 把已有文本渲染接成只读 `FileSystem`.
//!
//! 本文件只负责路径、目录游标、`stat` 与错误码映射；具体 `/proc` 文本仍由
//! [`super::procfs_core::ProcfsData`] 渲染，避免把 procfs 逻辑重写一遍。
//!
//! PF-2 边界：静态树已补齐到 20 个节点（含 `/sys/klog`、`/sys/cpu`、
//! `sys/config.json`、`/sys/klog/sinks*`、`/fs/dcache`、`/fs/egfs`）。PID
//! 动态条目与权限门分别由 PF-3、PF-4 接入。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use super::inode::Inode;
use super::procfs_core::{PROCFS_DATA, ProcfsData};
use super::vfs_types::{
    FileSystem, KernelError, KernelResult, SubjectId, VfsDirEntry, VfsFileType, VfsOpenFlags,
    VfsSeekWhence, VfsStat,
};

/// 单次渲染上限 — 动态 proc 文件按需渲染到该长度后再按 `offset` 切片.
///
/// procfs 文本都很短；64 KiB 足以覆盖 `slabinfo` 一类条目，同时避免把
/// 调用方给出的巨大 `offset` 直接变成一次巨量分配。
const PROCFS_READ_MAX: usize = 64 * 1024;

/// 静态根节点号（与 PF-0 节点表一致）
const PROCFS_ROOT_NODE: u32 = 1;

/// 静态节点类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcfsNodeKind {
    /// 目录
    Dir,
    /// 只读文件
    File,
}

impl ProcfsNodeKind {
    /// 映射为 VFS 目录项类型
    const fn file_type(self) -> VfsFileType {
        match self {
            Self::Dir => VfsFileType::Dir,
            Self::File => VfsFileType::File,
        }
    }
}

/// 一个静态 procfs 节点
struct ProcfsNode {
    /// 固定节点号，同时作为 `d_ino`
    id: u32,
    /// 父节点号（根为 0）
    parent: u32,
    /// 单段名称（根为空串）
    name: &'static str,
    /// 节点类型
    kind: ProcfsNodeKind,
    /// 读取分发的键；目录为 `None`
    read_key: Option<&'static str>,
}

/// 构造静态节点（const 辅助）
const fn node(
    id: u32,
    parent: u32,
    name: &'static str,
    kind: ProcfsNodeKind,
    read_key: Option<&'static str>,
) -> ProcfsNode {
    ProcfsNode {
        id,
        parent,
        name,
        kind,
        read_key,
    }
}

/// PF-2 静态节点表 — 节点号沿用 PF-0 的固定编号，不随数组下标变化.
///
/// 20 项静态树：根、`/sys`、`/fs`、`/sys/klog` 四个目录，加 16 个只读文件。
/// 数组顺序按节点号递增；`readdir` 通过 `parent` 过滤直接子项，因此顺序天然
/// 稳定，不需要另建索引。
static STATIC_NODES: [ProcfsNode; 20] = [
    node(PROCFS_ROOT_NODE, 0, "", ProcfsNodeKind::Dir, None),
    node(2, PROCFS_ROOT_NODE, "sys", ProcfsNodeKind::Dir, None),
    node(3, PROCFS_ROOT_NODE, "fs", ProcfsNodeKind::Dir, None),
    node(4, 2, "klog", ProcfsNodeKind::Dir, None),
    node(
        16,
        PROCFS_ROOT_NODE,
        "current",
        ProcfsNodeKind::File,
        Some("current"),
    ),
    node(
        17,
        PROCFS_ROOT_NODE,
        "cpuinfo",
        ProcfsNodeKind::File,
        Some("cpuinfo"),
    ),
    node(
        18,
        PROCFS_ROOT_NODE,
        "meminfo",
        ProcfsNodeKind::File,
        Some("meminfo"),
    ),
    node(
        19,
        PROCFS_ROOT_NODE,
        "version",
        ProcfsNodeKind::File,
        Some("version"),
    ),
    node(
        20,
        PROCFS_ROOT_NODE,
        "uptime",
        ProcfsNodeKind::File,
        Some("uptime"),
    ),
    node(
        21,
        PROCFS_ROOT_NODE,
        "stat",
        ProcfsNodeKind::File,
        Some("stat"),
    ),
    node(
        22,
        PROCFS_ROOT_NODE,
        "mounts",
        ProcfsNodeKind::File,
        Some("mounts"),
    ),
    node(
        23,
        PROCFS_ROOT_NODE,
        "slabinfo",
        ProcfsNodeKind::File,
        Some("slabinfo"),
    ),
    node(24, 2, "cpu", ProcfsNodeKind::File, Some("sys/cpu")),
    node(25, 2, "memory", ProcfsNodeKind::File, Some("sys/memory")),
    node(26, 2, "config", ProcfsNodeKind::File, Some("sys/config")),
    node(
        27,
        2,
        "config.json",
        ProcfsNodeKind::File,
        Some("sys/config.json"),
    ),
    node(28, 4, "sinks", ProcfsNodeKind::File, Some("sys/klog/sinks")),
    node(
        29,
        4,
        "sinks.json",
        ProcfsNodeKind::File,
        Some("sys/klog/sinks.json"),
    ),
    node(30, 3, "dcache", ProcfsNodeKind::File, Some("fs/dcache")),
    node(31, 3, "egfs", ProcfsNodeKind::File, Some("fs/egfs")),
];

/// 按节点号查找静态节点
fn node_by_id(id: u32) -> Option<&'static ProcfsNode> {
    STATIC_NODES.iter().find(|node| node.id == id)
}

/// 把 VFS 相对路径解析为静态节点
///
/// VFS 根路径传 `"/"`，普通路径不带前导 `/`；两种形态都接受。空段、`.`、
/// `..` 一律拒绝，不把路径穿越交给 procfs 自己处理。
fn find_node(path: &str) -> Option<&'static ProcfsNode> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    if trimmed.is_empty() {
        return node_by_id(PROCFS_ROOT_NODE);
    }
    let mut current = PROCFS_ROOT_NODE;
    for component in trimmed.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return None;
        }
        let child = STATIC_NODES
            .iter()
            .find(|node| node.parent == current && node.name == component)?;
        current = child.id;
    }
    node_by_id(current)
}

/// 由静态节点生成只读 `stat`
fn stat_for(node: &ProcfsNode) -> VfsStat {
    let (mode, perm, file_type) = match node.kind {
        ProcfsNodeKind::Dir => (0o040_555, 0o555, VfsFileType::Dir),
        ProcfsNodeKind::File => (0o100_444, 0o444, VfsFileType::File),
    };
    VfsStat {
        node_id: node.id,
        mode,
        uid: 0,
        gid: 0,
        size: 0,
        owner_pwm: 0,
        group_pwm: 0,
        perm,
        file_type: file_type.as_u8(),
        ..VfsStat::default()
    }
}

/// 已打开的 procfs 节点
///
/// 节点号与父子关系来自静态表；`mount_idx` 供 mmap 一类调用方识别挂载点。
/// `_subject` 在 PF-1 只做捕获，进程敏感条目开放前不参与读取判定。
pub struct ProcfsInode {
    /// 静态节点
    node: &'static ProcfsNode,
    /// 挂载点索引
    mount_idx: u32,
    /// 打开主体（PF-4 才用于敏感条目判定）
    _subject: SubjectId,
}

impl ProcfsInode {
    /// 构造节点 Inode
    fn new(node: &'static ProcfsNode, mount_idx: u32, subject: SubjectId) -> Self {
        Self {
            node,
            mount_idx,
            _subject: subject,
        }
    }
}

impl Inode for ProcfsInode {
    fn read(&self, offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        if self.node.kind != ProcfsNodeKind::File {
            return Err(KernelError::IsDirectory);
        }
        // 零长度读取直接成功：既有渲染函数里有按 `len - 1` 写 NUL 的分支，
        // 不能把空缓冲区送进去。
        if buf.is_empty() {
            return Ok(0);
        }
        let offset = crate::functions::intcast::usize_from_u64(offset);
        if offset >= PROCFS_READ_MAX {
            return Ok(0);
        }
        let want = offset.saturating_add(buf.len()).min(PROCFS_READ_MAX);
        let mut scratch = alloc::vec![0u8; want];
        let Some(read_key) = self.node.read_key else {
            return Err(KernelError::NotSupported);
        };
        let rc = ProcfsData::read(read_key, &mut scratch);
        if rc < 0 {
            // `ProcfsData::read` 返回负 errno；还原成强类型时先取绝对值，
            // 不能把 `-2` 直接喂给 `from_i32`（那会落进 `Other`）。
            return Err(KernelError::from_i32(rc.saturating_neg()));
        }
        let written = crate::functions::intcast::usize_from_i32(rc);
        if offset >= written {
            return Ok(0);
        }
        let end = written.min(want);
        let len = end - offset;
        buf[..len].copy_from_slice(&scratch[offset..end]);
        Ok(len)
    }

    fn write(&self, _offset: u64, _buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        Ok(stat_for(self.node))
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        if self.node.kind == ProcfsNodeKind::Dir {
            return Err(KernelError::IsDirectory);
        }
        let base = match whence {
            VfsSeekWhence::Set => 0,
            VfsSeekWhence::Cur => current_offset,
            // procfs 的内容是动态渲染的，PF-1 不伪造 `SEEK_END` 的长度。
            VfsSeekWhence::End => return Err(KernelError::NotSupported),
        };
        let delta = offset.unsigned_abs();
        let new_offset = if offset >= 0 {
            base.checked_add(delta)
        } else {
            base.checked_sub(delta)
        };
        new_offset.ok_or(KernelError::InvalidArgument)
    }

    fn is_dir(&self) -> bool {
        self.node.kind == ProcfsNodeKind::Dir
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        if self.node.kind != ProcfsNodeKind::Dir {
            return Err(KernelError::NotADirectory);
        }
        let index = crate::functions::intcast::usize_from_u64(offset);
        let mut seen = 0usize;
        for node in &STATIC_NODES {
            if node.parent != self.node.id {
                continue;
            }
            if seen == index {
                return Ok((
                    alloc::string::String::from(node.name),
                    node.kind.file_type(),
                    node.id,
                    offset.saturating_add(1),
                ));
            }
            seen += 1;
        }
        Ok((alloc::string::String::new(), VfsFileType::File, 0, 0))
    }

    fn node_id(&self) -> u32 {
        self.node.id
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }

    fn pread_inode(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        self.read(offset, buf, pwm)
    }
}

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
        let node = find_node(rel_path).ok_or(KernelError::FileNotFound)?;
        let write_access = flags & (VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::RDWR.bits()) != 0;
        if write_access {
            return Err(if node.kind == ProcfsNodeKind::Dir {
                KernelError::IsDirectory
            } else {
                KernelError::ReadOnlyFilesystem
            });
        }
        // `O_CREAT` 不算写入：目标已存在时按普通打开处理；目标不存在时 VFS
        // 会回落到 `fs_create`，那里再返回 EROFS。只有 `O_TRUNC` 是真实修改。
        if flags & VfsOpenFlags::TRUNC.bits() != 0 {
            return Err(KernelError::ReadOnlyFilesystem);
        }
        Ok(Arc::new(ProcfsInode::new(node, 0, subject)) as Arc<dyn Inode>)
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
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_stat(&self, rel_path: &str, _subject: SubjectId) -> KernelResult<VfsStat> {
        if !self.is_ready() {
            return Err(KernelError::NotInitialized);
        }
        let node = find_node(rel_path).ok_or(KernelError::FileNotFound)?;
        Ok(stat_for(node))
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
        Err(KernelError::ReadOnlyFilesystem)
    }

    fn fs_resolve_path(&self, rel_path: &str) -> Option<u32> {
        if !self.is_ready() {
            return None;
        }
        find_node(rel_path).map(|node| node.id)
    }

    fn fs_resolve_inode(&self, inode_id: u32, mount_idx: u32) -> Option<Arc<dyn Inode>> {
        if !self.is_ready() {
            return None;
        }
        node_by_id(inode_id).map(|node| {
            Arc::new(ProcfsInode::new(node, mount_idx, SubjectId::new(0))) as Arc<dyn Inode>
        })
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
        let node = node_by_id(node_id).ok_or(KernelError::FileNotFound)?;
        ProcfsInode::new(node, 0, subject).read(offset, buf, subject.raw())
    }

    fn fs_sync(&self) -> KernelResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// 以只读方式打开测试节点
    fn open(fs: &ProcFs, path: &str) -> Arc<dyn Inode> {
        fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
            .expect("open 应成功")
    }

    #[test]
    fn mount_then_read_version_with_offset() {
        let fs = ProcFs::new();
        assert!(fs.fs_mount("/proc").is_ok(), "首次挂载应成功");
        assert!(fs.fs_mount("/proc").is_ok(), "重复挂载应幂等");

        let inode = open(&fs, "version");
        assert_eq!(inode.node_id(), 19);
        assert!(!inode.is_dir());

        let mut first = [0u8; 8];
        assert_eq!(inode.read(0, &mut first, 0).unwrap(), 8);
        assert_eq!(&first, b"Edgine v");

        let mut second = [0u8; 8];
        assert_eq!(inode.read(8, &mut second, 0).unwrap(), 8);
        let mut joined = Vec::new();
        joined.extend_from_slice(&first);
        joined.extend_from_slice(&second);
        assert!(
            joined.starts_with(b"Edgine version"),
            "按 offset 切片后应连续"
        );

        let stat = inode.stat(0).unwrap();
        assert_eq!(stat.mode, 0o100_444);
        assert_eq!(stat.file_type, VfsFileType::File.as_u8());
        assert_eq!(stat.node_id, 19);
    }

    #[test]
    fn root_readdir_reports_static_children_once() {
        let fs = ProcFs::new();
        assert!(fs.fs_mount("/proc").is_ok());
        let root = open(&fs, "/");
        assert!(root.is_dir());

        let mut names = Vec::new();
        let mut offset = 0u64;
        loop {
            let (name, file_type, node_id, next) = root.readdir(offset).unwrap();
            if next == 0 {
                break;
            }
            names.push((name, file_type, node_id));
            offset = next;
            assert!(names.len() <= 32, "目录游标不得死循环");
        }

        assert_eq!(names.len(), 10, "根下应有 2 个目录 + 8 个静态文件");
        assert_eq!(names[0].0, "sys");
        assert_eq!(names[0].1, VfsFileType::Dir);
        assert_eq!(names[0].2, 2);
        assert_eq!(names[1].0, "fs");
        assert_eq!(names[2].0, "current");
        assert_eq!(names[2].2, 16);

        let sys = open(&fs, "sys");
        let (name, file_type, node_id, next) = sys.readdir(0).unwrap();
        assert_eq!(name, "klog");
        assert_eq!(file_type, VfsFileType::Dir);
        assert_eq!(node_id, 4);
        assert_eq!(next, 1, "/sys 下第一个子项是 klog 目录");
    }

    #[test]
    fn read_only_and_error_paths() {
        let fs = ProcFs::new();
        let unopened = fs
            .fs_open("version", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
            .err()
            .expect("未挂载必须失败");
        assert_eq!(unopened, KernelError::NotInitialized);

        assert!(fs.fs_mount("/proc").is_ok());
        let write_file = fs
            .fs_open("version", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
            .err()
            .expect("静态文件不可写");
        assert_eq!(write_file, KernelError::ReadOnlyFilesystem);

        let write_dir = fs
            .fs_open("sys", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
            .err();
        assert!(write_dir.is_none(), "目录只读打开应成功");
        let dir_write = fs
            .fs_open("sys", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
            .err()
            .expect("目录不可写");
        assert_eq!(dir_write, KernelError::IsDirectory);

        let missing = fs
            .fs_open("missing", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
            .err()
            .expect("未知路径必须失败");
        assert_eq!(missing, KernelError::FileNotFound);

        let creat_existing = fs.fs_open(
            "version",
            VfsOpenFlags::RDONLY.bits() | VfsOpenFlags::CREAT.bits(),
            SubjectId::new(0),
        );
        assert!(creat_existing.is_ok(), "O_CREAT 打开已存在文件应成功");

        let truncate = fs
            .fs_open(
                "version",
                VfsOpenFlags::RDONLY.bits() | VfsOpenFlags::TRUNC.bits(),
                SubjectId::new(0),
            )
            .err()
            .expect("O_TRUNC 必须失败");
        assert_eq!(truncate, KernelError::ReadOnlyFilesystem);

        let inode = open(&fs, "version");
        let mut empty = [];
        assert_eq!(inode.read(0, &mut empty, 0).unwrap(), 0);
        let write = inode.write(0, b"x", 0).err().expect("Inode 写入必须失败");
        assert_eq!(write, KernelError::ReadOnlyFilesystem);
        assert_eq!(inode.readdir(0).unwrap_err(), KernelError::NotADirectory);
        assert_eq!(
            inode.seek(0, VfsSeekWhence::End, 0).unwrap_err(),
            KernelError::NotSupported
        );
    }
}
