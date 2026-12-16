//! @SAFE: 本文件不含 unsafe 代码。
//!
//! `procfs` 的 VFS 适配层 — 把已有文本渲染接成 `FileSystem`.
//!
//! 本文件只负责路径、目录游标、`stat`、读写分发与错误码映射；具体 `/proc`
//! 文本仍由 [`super::procfs_core::ProcfsData`] 渲染，避免把 procfs 逻辑重写
//! 一遍。PF-7 起写模型是**节点白名单**：只有 `/proc/<pid>/comm`、
//! `/proc/sys/kernel/hostname`、`/proc/sys/kernel/domainname` 三个节点有真实
//! 后端，其余节点仍拒绝写入，不存在“可写但写不进去”的假接口。
//!
//! PF-3 边界：`/proc/<pid>`、`/<pid>/status|cmdline|stat|fd|comm|limits` 已按
//! 进程表动态生成；节点号高位编码 PID 与子项，`ProcfsInode` 在打开时捕获
//! `proc_get_create_time`，旧 fd 遇到进程退出或 PID 复用时返回
//! `NoSuchProcess`。PF-13 起访问判据统一：**整个 `/proc/<pid>/*` 一套门**
//! （同主体或系统特权级），不再按子项开口子 —— PF-4 当初只门 `cmdline` / `fd`
//! 是按「这条会不会泄露」逐项权衡，结果是同一目录下不同文件不同门；Linux 是
//! 用 `ptrace_may_access` 一次判完。列表口径不变：PID 目录仍只对无权主体隐藏
//! `fd`，其余名字照列（名字是元数据，Linux 同形）。PF-9 增加 `/proc/self`
//! 符号链接（`readlink` 返回当前 PID，`self/<子项>` 解析到当前 PID）与只读
//! `limits` 条目。

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use super::inode::Inode;
// `PROCFS_READ_MAX` 定义在 core 侧（定长文档单次渲染上限），此处引用同一份，
// 不复制数字。`maps` 不走这条上限 —— 它按 `offset` 流式窗口渲染（PF-12d）。
use super::procfs_core::{PROCFS_DATA, PROCFS_READ_MAX, ProcfsData};
use super::vfs_manager::VFS_MANAGER;
use super::vfs_types::{
    FileSystem, KernelError, KernelResult, SubjectId, VfsDirEntry, VfsFileType, VfsOpenFlags,
    VfsSeekWhence, VfsStat,
};
use super::{authorize, subject};
use crate::privileged::proc::MAX_PROCESSES;
use crate::privileged::proc::api::{
    proc_get_create_time, proc_scan_pids, process_get_current_pid, process_get_pwm, process_with,
};
use crate::privileged::proc::proc_mm::{MmPin, PidSnapshot, PinnedMm, pin_mm, vma_snapshot_pid};

/// 静态根节点号（与 PF-0 节点表一致）
const PROCFS_ROOT_NODE: u32 = 1;

/// 动态 PID 节点号最高位
const PID_NODE_FLAG: u32 = 0x8000_0000;
/// 动态 PID 节点号中 PID 左移位数（低 4 位留给子项）
const PID_NODE_PID_SHIFT: u32 = 4;
/// 动态 PID 节点号子项掩码
const PID_NODE_SUB_MASK: u32 = 0x0F;

/// PID 目录下的子项编号（与 PF-0 的 `sub` 编码一致）
const PID_SUB_STATUS: u8 = 1;
const PID_SUB_CMDLINE: u8 = 2;
const PID_SUB_STAT: u8 = 3;
const PID_SUB_FD: u8 = 4;
/// PF-7 新增：`comm` 可读可写（写入限制同 `cmdline` 的敏感级别）
const PID_SUB_COMM: u8 = 5;
/// PF-9 新增：`limits` 只读，直接渲染目标进程的真实 `RlimitTable`.
const PID_SUB_LIMITS: u8 = 6;
/// PF-12 新增：`maps` 只读，渲染当前进程的 VMA 快照（跨进程见 PF-12b）。
const PID_SUB_MAPS: u8 = 7;

/// PID 目录固定子项名，顺序与 `sub` 编号一致
const PID_SUB_NAMES: [&str; 7] = ["status", "cmdline", "stat", "fd", "comm", "limits", "maps"];

/// 动态 PID 子项编号上界（含）：有效 `sub` 为 `0..=PID_SUB_MAX`，`0` 留给
/// PID 目录本身，其余按 `PID_SUB_NAMES` 的顺序一一对应（编号从 1 起）。
///
/// 由名字表长度派生而不是另写一个字面量：PF-14 的 `maps`（`sub = 7`）还原
/// 失败，正是边界手写成 `PID_SUB_LIMITS`（= 6，`limits` 的子项号）没跟表长
/// 同步。新增子项只改表与 `pid_sub_for_name`，这里自动跟随。
/// `TryFrom` 在 const 上下文尚未稳定，故用 `intcast` 的位级助手；子项号另有
/// `PID_NODE_SUB_MASK`（4 位）约束，表长绝不会超出 `u8`。
const PID_SUB_MAX: u8 = crate::functions::intcast::low_u8_from_usize(PID_SUB_NAMES.len());

/// PF-9：`/proc/self` 静态符号链接节点号；目标在读取时解析为当前 PID.
const PROC_SELF_NODE: u32 = 35;

/// PF-10：`/proc/filesystems` 静态文件节点号（内容来自运行时 FS 注册表）.
const PROC_FILESYSTEMS_NODE: u32 = 36;

/// PF-11：`/proc/cmdline` 静态文件节点号（内容来自 boot 层持久化的原始命令行）.
const PROC_CMDLINE_NODE: u32 = 37;

/// 静态可写节点白名单（按 `read_key` 匹配）
///
/// 不给 [`ProcfsNode`] 加 `writable` 字段：20 多个 `node(...)` 构造点逐个改
/// 容易漏，且“可写”必须同时有真实写后端，白名单天然把两者绑在一起。
const WRITABLE_STATIC_KEYS: [&str; 2] = ["sys/kernel/hostname", "sys/kernel/domainname"];

/// 静态节点是否属于可写白名单；可写时返回写后端键
fn writable_static_key(node: &ProcfsNode) -> Option<&'static str> {
    let key = node.read_key?;
    WRITABLE_STATIC_KEYS.contains(&key).then_some(key)
}

/// 判定主体能否读取目标进程的 `/proc/<pid>/*` 条目（PF-13）
///
/// 口径: **整个 `/proc/<pid>` 一套门**, 不再按子项开口子。Linux 在
/// `proc_pid_permission` 里对 `proc_pid_*` 一族统一走
/// `ptrace_may_access(PTRACE_MODE_READ_FSCREDS)`,`maps` 那次由
/// `proc_mem_open(PTRACE_MODE_READ)` 在 open 时判定 —— 都是「同一个进程对象、
/// 同一个判据」, 不存在「`status` 能读而 `cmdline` 不能」这种同目录不同门。
///
/// 本工程没有 ptrace、没有 `dumpable` 标志、也没有 `CAP_SYS_PTRACE`, 等价的
/// 判据只有两条: 同主体, 或系统特权级(`pwm` 级别 0, 见
/// [`authorize::is_system_privileged`])。两者都不满足即拒绝,**不回落「全员
/// 可读」**: 目标主体取不到(`pwm == 0` 的未登记进程)时, 只有特权主体能读 ——
/// 否则任意 `pwm` 都没有的进程会互相读到对方。
fn can_read_pid_entry(pid: u32, reader: SubjectId) -> bool {
    if authorize::is_system_privileged(reader) {
        return true;
    }
    process_get_pwm(pid).is_some_and(|target| target != 0 && target == reader.raw())
}

/// 节点是动态 PID 文件且当前主体无权读取
///
/// 静态节点与 PID 目录本身不受这条门约束: 目录名、条目名是元数据, 与 Linux
/// 一致 (`/proc/<pid>` 目录对所有人可枚举), 内容才需要判据。
fn pid_entry_denied(node: ProcfsNodeRef, reader: SubjectId) -> bool {
    match node {
        ProcfsNodeRef::PidFile { pid, .. } => !can_read_pid_entry(pid, reader),
        _ => false,
    }
}

/// 按 PF-0 编码动态节点号：`0x8000_0000 | (pid << 4) | sub`
const fn pid_node_id(pid: u32, sub: u8) -> u32 {
    PID_NODE_FLAG | (pid << PID_NODE_PID_SHIFT) | (sub as u32 & PID_NODE_SUB_MASK)
}

/// 从动态节点号还原 `(pid, sub)`；静态节点号返回 `None`.
///
/// `sub=0` 是 PID 目录本身，`1..=PID_SUB_MAX` 是
/// `status` / `cmdline` / `stat` / `fd` / `comm` / `limits` / `maps`；
/// 两者都必须能还原，否则 `fs_resolve_path` 给出的节点号将无法再打开。
fn decode_pid_node_id(id: u32) -> Option<(u32, u8)> {
    if id & PID_NODE_FLAG == 0 {
        return None;
    }
    let pid = (id >> PID_NODE_PID_SHIFT) & 0x07FF_FFFF;
    let sub = (id & PID_NODE_SUB_MASK) as u8;
    if pid == 0 || pid as usize >= MAX_PROCESSES || sub > PID_SUB_MAX {
        return None;
    }
    Some((pid, sub))
}

/// 静态节点或动态 PID 节点的统一引用
#[derive(Clone, Copy)]
enum ProcfsNodeRef {
    /// 静态表节点
    Static(&'static ProcfsNode),
    /// `/proc/<pid>` 目录
    PidDir { pid: u32 },
    /// `/proc/<pid>/<sub>` 文件
    PidFile { pid: u32, sub: u8 },
}

impl ProcfsNodeRef {
    /// 节点号（同时作为 `d_ino`）
    const fn id(self) -> u32 {
        match self {
            Self::Static(node) => node.id,
            Self::PidDir { pid } => pid_node_id(pid, 0),
            Self::PidFile { pid, sub } => pid_node_id(pid, sub),
        }
    }

    /// 节点类型
    const fn kind(self) -> ProcfsNodeKind {
        match self {
            Self::Static(node) => node.kind,
            Self::PidDir { .. } => ProcfsNodeKind::Dir,
            Self::PidFile { .. } => ProcfsNodeKind::File,
        }
    }

    /// 动态节点对应的 PID；静态节点返回 `None`.
    const fn pid(self) -> Option<u32> {
        match self {
            Self::Static(_) => None,
            Self::PidDir { pid } | Self::PidFile { pid, .. } => Some(pid),
        }
    }

    /// 是否是可写节点（静态白名单或 `/proc/<pid>/comm`）
    fn writable(self) -> bool {
        match self {
            Self::Static(node) => writable_static_key(node).is_some(),
            Self::PidFile { sub, .. } => sub == PID_SUB_COMM,
            Self::PidDir { .. } => false,
        }
    }

    /// 静态节点的写后端键；非静态或非白名单节点返回 `None`.
    fn static_write_key(self) -> Option<&'static str> {
        match self {
            Self::Static(node) => writable_static_key(node),
            Self::PidDir { .. } | Self::PidFile { .. } => None,
        }
    }
}

/// 静态节点类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProcfsNodeKind {
    /// 目录
    Dir,
    /// 只读文件
    File,
    /// 符号链接（PF-9：`/proc/self`）
    Symlink,
}

impl ProcfsNodeKind {
    /// 映射为 VFS 目录项类型
    const fn file_type(self) -> VfsFileType {
        match self {
            Self::Dir => VfsFileType::Dir,
            Self::File => VfsFileType::File,
            Self::Symlink => VfsFileType::Symlink,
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
/// 26 项静态树：根、`/sys`、`/fs`、`/sys/klog`、`/sys/kernel` 五个目录，20
/// 个文件，加 PF-9 的 `/proc/self` 符号链接。数组顺序按节点号递增；`readdir`
/// 通过 `parent` 过滤直接子项，因此顺序天然稳定，不需要另建索引。
static STATIC_NODES: [ProcfsNode; 26] = [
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
    node(32, 2, "kernel", ProcfsNodeKind::Dir, None),
    node(
        33,
        32,
        "hostname",
        ProcfsNodeKind::File,
        Some("sys/kernel/hostname"),
    ),
    node(
        34,
        32,
        "domainname",
        ProcfsNodeKind::File,
        Some("sys/kernel/domainname"),
    ),
    node(
        PROC_SELF_NODE,
        PROCFS_ROOT_NODE,
        "self",
        ProcfsNodeKind::Symlink,
        None,
    ),
    node(
        PROC_FILESYSTEMS_NODE,
        PROCFS_ROOT_NODE,
        "filesystems",
        ProcfsNodeKind::File,
        Some("filesystems"),
    ),
    node(
        PROC_CMDLINE_NODE,
        PROCFS_ROOT_NODE,
        "cmdline",
        ProcfsNodeKind::File,
        Some("cmdline"),
    ),
];

/// 按节点号查找静态节点
fn node_by_id(id: u32) -> Option<&'static ProcfsNode> {
    STATIC_NODES.iter().find(|node| node.id == id)
}

/// 静态节点的直接子项数量
fn static_child_count(parent: u32) -> usize {
    STATIC_NODES
        .iter()
        .filter(|node| node.parent == parent)
        .count()
}

/// 按顺序取静态节点的第 `index` 个直接子项
fn static_child_at(parent: u32, index: usize) -> Option<&'static ProcfsNode> {
    STATIC_NODES
        .iter()
        .filter(|node| node.parent == parent)
        .nth(index)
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

/// 把 PID 子项名映射为 `sub` 编号；未知名称返回 `None`.
fn pid_sub_for_name(name: &str) -> Option<u8> {
    match name {
        "status" => Some(PID_SUB_STATUS),
        "cmdline" => Some(PID_SUB_CMDLINE),
        "stat" => Some(PID_SUB_STAT),
        "fd" => Some(PID_SUB_FD),
        "comm" => Some(PID_SUB_COMM),
        "limits" => Some(PID_SUB_LIMITS),
        "maps" => Some(PID_SUB_MAPS),
        _ => None,
    }
}

/// 把 VFS 相对路径解析为动态 PID 节点
///
/// 只接受 `"<pid>"` 或 `"<pid>/status|cmdline|stat|fd|comm|limits"`，PID 必须是
/// 进程表容量内的非零十进制数；路径穿越与多级未知后缀一律拒绝。
fn parse_pid_path(path: &str) -> Option<ProcfsNodeRef> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let mut parts = trimmed.split('/');
    let pid_str = parts.next()?;
    if pid_str.is_empty() || pid_str == "." || pid_str == ".." {
        return None;
    }
    let pid = pid_str.parse::<u32>().ok()?;
    if pid == 0 || pid as usize >= MAX_PROCESSES {
        return None;
    }
    match (parts.next(), parts.next()) {
        (None, None) => Some(ProcfsNodeRef::PidDir { pid }),
        (Some(name), None) => {
            let sub = pid_sub_for_name(name)?;
            Some(ProcfsNodeRef::PidFile { pid, sub })
        }
        _ => None,
    }
}

/// 把 `/proc/self/<子项>` 解析为当前 PID 的动态子项.
///
/// `/proc/self` 自身由静态符号链接节点承接；这里只处理它的子路径。目标在
/// 每次解析时读取当前 PID，因此同一个路径在不同进程里指向不同节点。
fn parse_self_path(path: &str) -> Option<ProcfsNodeRef> {
    let trimmed = path.strip_prefix('/').unwrap_or(path);
    let rest = trimmed.strip_prefix("self/")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    let sub = pid_sub_for_name(rest)?;
    let pid = process_get_current_pid();
    if pid == 0 || pid as usize >= MAX_PROCESSES {
        return None;
    }
    Some(ProcfsNodeRef::PidFile { pid, sub })
}

/// 解析静态或动态节点；动态节点在解析时校验进程是否仍在表内.
///
/// 返回的 `create_time` 是打开时捕获的代际值；静态节点为 0. 动态节点若
/// 进程表里没有对应 PID，按“文件不存在”处理，不泄漏内部进程状态。
fn resolve_node(path: &str) -> KernelResult<(ProcfsNodeRef, u64)> {
    if let Some(node) = find_node(path) {
        return Ok((ProcfsNodeRef::Static(node), 0));
    }
    let node = parse_pid_path(path)
        .or_else(|| parse_self_path(path))
        .ok_or(KernelError::FileNotFound)?;
    let pid = node.pid().ok_or(KernelError::FileNotFound)?;
    let create_time = proc_get_create_time(pid);
    if create_time == 0 && process_with(pid, |_| ()).is_none() {
        return Err(KernelError::FileNotFound);
    }
    Ok((node, create_time))
}

/// 由静态或动态节点生成 `stat`
///
/// 静态节点归内核所有，uid/gid 为 0；动态 PID 节点取目标进程主体，经
/// [`subject::uid_of`] / [`subject::gid_of`] 映射成 POSIX uid/gid。目标
/// 主体为 0（内核线程 / bootstrap）时同样按 0 处理，不把“未登记”哨兵值
/// 冒充成真实用户。可写节点暴露 0644，其余文件保持 0444。
fn stat_for(node: ProcfsNodeRef) -> VfsStat {
    let (mode, perm, file_type) = match node.kind() {
        ProcfsNodeKind::Dir => (0o040_555, 0o555, VfsFileType::Dir),
        // 可写节点按 Linux procfs 暴露 0644；只读节点保持 0444，让 `ls -l`
        // 与 open 的真实结果一致，避免出现“看起来能写、打开却 EROFS”的错觉。
        ProcfsNodeKind::File if node.writable() => (0o100_644, 0o644, VfsFileType::File),
        ProcfsNodeKind::File => (0o100_444, 0o444, VfsFileType::File),
        ProcfsNodeKind::Symlink => (0o120_777, 0o777, VfsFileType::Symlink),
    };
    let owner_pwm = node.pid().and_then(process_get_pwm).unwrap_or(0);
    let (uid, gid) = if owner_pwm == 0 {
        (0, 0)
    } else {
        (
            subject::uid_of(SubjectId::new(owner_pwm)),
            subject::gid_of(SubjectId::new(owner_pwm)),
        )
    };
    VfsStat {
        node_id: node.id(),
        mode,
        uid,
        gid,
        size: 0,
        owner_pwm,
        group_pwm: owner_pwm,
        perm,
        file_type: file_type.as_u8(),
        ..VfsStat::default()
    }
}

/// 把当前 PID 的十进制文本写入 `buf`，作为 `/proc/self` 的链接目标.
///
/// 不写尾部换行：Linux `readlink("/proc/self")` 返回的就是 PID 数字本身.
fn current_pid_link(buf: &mut [u8]) -> KernelResult<usize> {
    let pid = process_get_current_pid();
    if pid == 0 {
        return Err(KernelError::NoSuchProcess);
    }
    let mut pos = 0usize;
    ProcfsData::write_u64(buf, &mut pos, u64::from(pid));
    Ok(pos)
}

/// 从节点号还原静态或动态节点；动态节点需仍在进程表内.
fn node_from_id(inode_id: u32) -> Option<(ProcfsNodeRef, u64)> {
    if let Some(node) = node_by_id(inode_id) {
        return Some((ProcfsNodeRef::Static(node), 0));
    }
    let (pid, sub) = decode_pid_node_id(inode_id)?;
    let node = if sub == 0 {
        ProcfsNodeRef::PidDir { pid }
    } else {
        ProcfsNodeRef::PidFile { pid, sub }
    };
    let create_time = proc_get_create_time(pid);
    if create_time == 0 && process_with(pid, |_| ()).is_none() {
        return None;
    }
    Some((node, create_time))
}

/// 已打开的 procfs 节点
///
/// 静态节点带固定节点号；动态 PID 节点在打开时捕获
/// `proc_get_create_time(pid)`，之后每次 `read` / `readdir` / `stat` 都
/// 与当前值比对，因此进程退出或 PID 复用后旧 fd 不会读到新进程。
/// 打开主体用于敏感条目判定与 PID 目录的 `fd` 过滤；经 inode 号还原
/// （`open_by_handle_at`）时拿不到路径打开主体，按 `None` 失败关闭，
/// 不假设调用者已被授权。
pub struct ProcfsInode {
    /// 静态或动态节点
    node: ProcfsNodeRef,
    /// 挂载点索引
    mount_idx: u32,
    /// 打开主体；`None` 表示 inode 号还原，敏感判定按拒绝处理
    subject: Option<SubjectId>,
    /// 动态节点打开时捕获的创建时间；静态节点为 0
    create_time: u64,
    /// `maps` 节点在打开时钉住的目标地址空间 (PF-12c)
    ///
    /// 只有 `/proc/<pid>/maps` 会填这个字段: 其余节点按 pid 重新解析一次就够,
    /// 不需要把 `MmStruct` 的生命周期拉长到 fd 关闭。`None` 表示「不需要钉住」
    /// 或「打开当下就钉不住」(进程已退出 / 无用户地址空间), 后者退回每次 `read`
    /// 按 pid 重新解析的老路径。
    maps_pin: Option<PinnedMm>,
}

impl ProcfsInode {
    /// 构造节点 Inode
    fn new(node: ProcfsNodeRef, mount_idx: u32, subject: SubjectId, create_time: u64) -> Self {
        Self {
            maps_pin: Self::pin_maps(node),
            node,
            mount_idx,
            subject: Some(subject),
            create_time,
        }
    }

    /// 由 inode 号还原节点；没有路径打开主体，敏感条目按拒绝处理
    fn new_unattributed(node: ProcfsNodeRef, mount_idx: u32, create_time: u64) -> Self {
        Self {
            maps_pin: None,
            node,
            mount_idx,
            subject: None,
            create_time,
        }
    }

    /// `maps` 节点在打开时钉住目标地址空间 (PF-12c)。
    ///
    /// 钉住的意义: 同一 fd 的多次 `read` 必须面对同一份地址空间。没有它时目标
    /// 进程 exec 换表后, 同一个 fd 会读到新进程的映射 (Linux 的
    /// `proc_mem_open` 在 open 时就钉住, 正是为了避免这种串台)。
    fn pin_maps(node: ProcfsNodeRef) -> Option<PinnedMm> {
        let pid = Self::maps_pid_of(node)?;
        match pin_mm(pid) {
            MmPin::Pinned(pin) => Some(pin),
            // 打不开就没有可钉的对象: 保留按 pid 重新解析的路径, 由 read 侧
            // 如实渲染「进程已退出」/「无用户地址空间」说明行。
            MmPin::Gone | MmPin::NoAddressSpace => None,
        }
    }

    /// 判断节点是否为 `maps`，是则给出目标 pid。
    ///
    /// `maps` 是唯一不按「整份渲染 + `offset` 切片」读的节点（长度无上限，
    /// PF-12d 改为流式窗口渲染）；判断只写在这一处，钉住与读分发共用，不
    /// 存在第二份「哪个子项是 maps」的口径。
    fn maps_pid_of(node: ProcfsNodeRef) -> Option<u32> {
        match node {
            ProcfsNodeRef::PidFile { pid, sub } if sub == PID_SUB_MAPS => Some(pid),
            _ => None,
        }
    }

    /// 进程表里是否仍是节点打开时的那一代进程（PF-15 从 `ensure_alive` 抽出的判据）.
    ///
    /// `create_time == 0` 表示进程表不维护用户进程创建时间（例如内核线程或
    /// host 测试进程），此时退化为“PID 仍在表中”检查；用户进程正常路径
    /// 使用真实创建时间，PID 复用会被识别为代际变化。
    fn generation_alive(&self) -> bool {
        let Some(pid) = self.node.pid() else {
            return true;
        };
        if self.create_time == 0 {
            process_with(pid, |_| ()).is_some()
        } else {
            proc_get_create_time(pid) == self.create_time
        }
    }

    /// 钉住的 `maps` 句柄的读权限（PF-15）.
    ///
    /// - 目标仍在且仍是打开时那一代：沿用 PF-13 统一判据（每次 `read` 按本次
    ///   读者与目标**当前**主体比），不弱化活进程的权限门；
    /// - 目标已不在表或 PID 已被复用：表里查不到打开时的主体了，改用打开时
    ///   随 `PinnedMm` 捕获并钉死的主体比（同主体或系统特权级放行）；
    /// - 捕获主体为 0（打开时目标未登记主体）时非特权读者一律拒，不回落全员可读。
    fn pinned_maps_denied(&self, reader: SubjectId, captured_pwm: u64) -> bool {
        if authorize::is_system_privileged(reader) {
            return false;
        }
        if self.generation_alive() {
            return pid_entry_denied(self.node, reader);
        }
        captured_pwm == 0 || captured_pwm != reader.raw()
    }

    /// 校验动态节点的代际；静态节点恒通过.
    fn ensure_alive(&self) -> KernelResult<()> {
        if self.generation_alive() {
            Ok(())
        } else {
            Err(KernelError::NoSuchProcess)
        }
    }

    /// 动态文件的读取键，如 `"42/status"`；调用前必须已通过 `ensure_alive`.
    fn dynamic_read_key(&self) -> KernelResult<alloc::string::String> {
        let ProcfsNodeRef::PidFile { pid, sub } = self.node else {
            return Err(KernelError::NotSupported);
        };
        let idx = usize::from(sub.saturating_sub(PID_SUB_STATUS));
        let name = PID_SUB_NAMES.get(idx).ok_or(KernelError::NotSupported)?;
        Ok(alloc::format!("{pid}/{name}"))
    }
}

impl Inode for ProcfsInode {
    fn read(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        if self.node.kind() != ProcfsNodeKind::File {
            return Err(KernelError::IsDirectory);
        }
        // 零长度读取直接成功：既有渲染函数里有按 `len - 1` 写 NUL 的分支，
        // 不能把空缓冲区送进去。
        if buf.is_empty() {
            return Ok(0);
        }
        let reader = SubjectId::new(pwm);
        // PF-15：打开成功的 `maps` 句柄自足 —— 目标被回收或 PID 被复用后，
        // 进程表里已没有打开时那一代进程，但 `maps_pin` 仍钉着当时的
        // `MmStruct` 与 VMA，读它不再需要 `ensure_alive`；权限也不能只看
        // 目标当前状态，改由 `pinned_maps_denied` 按捕获的主体判。
        if let Some(pin) = self.maps_pin.as_ref() {
            if self.pinned_maps_denied(reader, pin.owner_pwm()) {
                return Err(KernelError::PermissionDenied);
            }
            let offset = crate::functions::intcast::usize_from_u64(offset);
            // PF-12c：打开时已钉住目标地址空间, 直接渲染钉住的那一份。这里不能再
            // 按 pid 重新解析 —— 目标 exec 之后会读到新进程的映射, 钉住就白做了。
            return Ok(ProcfsData::render_process_maps(
                PidSnapshot::Vmas(pin.snapshot()),
                offset,
                buf,
            ));
        }
        self.ensure_alive()?;
        if pid_entry_denied(self.node, reader) {
            return Err(KernelError::PermissionDenied);
        }
        let offset = crate::functions::intcast::usize_from_u64(offset);
        // `maps` 的长度随目标进程的 VMA 数量增长、没有上限，故按 `offset` 流式
        // 窗口渲染（PF-12d）：只产出本次要的那一段，不经过下面的定长 scratch，
        // 也就不受 `PROCFS_READ_MAX` 约束。偏移超过文档末尾照样返回 0（EOF）。
        if let Some(pid) = Self::maps_pid_of(self.node) {
            // 打开时没钉住（进程已退出 / 无用户地址空间）才落到这里：按 pid 重新
            // 解析一次，由渲染侧如实给出说明行，而不是伪造空表。
            return Ok(ProcfsData::render_process_maps(
                vma_snapshot_pid(pid),
                offset,
                buf,
            ));
        }
        if offset >= PROCFS_READ_MAX {
            return Ok(0);
        }
        let want = offset.saturating_add(buf.len()).min(PROCFS_READ_MAX);
        let mut scratch = alloc::vec![0u8; want];
        let rc = match self.node {
            ProcfsNodeRef::Static(node) => {
                let Some(read_key) = node.read_key else {
                    return Err(KernelError::NotSupported);
                };
                ProcfsData::read(read_key, &mut scratch)
            }
            ProcfsNodeRef::PidFile { .. } => {
                let read_key = self.dynamic_read_key()?;
                ProcfsData::read(&read_key, &mut scratch)
            }
            ProcfsNodeRef::PidDir { .. } => return Err(KernelError::IsDirectory),
        };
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

    fn write(&self, _offset: u64, buf: &[u8], pwm: u64) -> KernelResult<usize> {
        if self.node.kind() != ProcfsNodeKind::File {
            return Err(KernelError::IsDirectory);
        }
        // POSIX：0 字节写入成功返回 0，不触发后端副作用.
        if buf.is_empty() {
            return Ok(0);
        }
        self.ensure_alive()?;
        if !self.node.writable() {
            // Linux procfs 对没有写后端的节点返回 EIO；EROFS 是只读挂载的
            // errno，procfs 本身不是 MS_RDONLY，不能拿它冒充.
            return Err(KernelError::Io);
        }
        // 静态白名单：hostname / domainname（能力门与长度校验在写后端）.
        if let Some(key) = self.node.static_write_key() {
            return super::procfs_write::write_uts_name(key, buf, pwm);
        }
        match self.node {
            ProcfsNodeRef::PidFile { pid, sub } if sub == PID_SUB_COMM => {
                super::procfs_write::write_comm(pid, buf, SubjectId::new(pwm))
            }
            // 可写集合已由 `writable()`/白名单限定；走到这里说明表与分发不同步，
            // 按“无写后端”返回 EIO，避免假装写成功.
            _ => Err(KernelError::Io),
        }
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        self.ensure_alive()?;
        Ok(stat_for(self.node))
    }

    fn readlink(&self, buf: &mut [u8]) -> KernelResult<usize> {
        if self.node.kind() != ProcfsNodeKind::Symlink {
            return Err(KernelError::InvalidArgument);
        }
        self.ensure_alive()?;
        match self.node {
            ProcfsNodeRef::Static(node) if node.id == PROC_SELF_NODE => current_pid_link(buf),
            _ => Err(KernelError::NotSupported),
        }
    }

    fn truncate(&self, _size: u64, _pwm: u64) -> KernelResult<()> {
        if self.node.kind() == ProcfsNodeKind::Dir {
            return Err(KernelError::IsDirectory);
        }
        self.ensure_alive()?;
        // procfs 没有 truncate 后端；即使节点可写，也只能整段 replace 语义.
        Err(KernelError::Io)
    }

    fn chmod(&self, _mode: u16, _pwm: u64) -> KernelResult<()> {
        // Linux procfs 的 setattr 不允许改 mode，返回 EPERM 而非 EROFS.
        Err(KernelError::PermissionDenied)
    }

    fn chown(&self, _owner_pwm: u64, _group_pwm: u64, _pwm: u64) -> KernelResult<()> {
        // 与 chmod 同：procfs 节点属主由内核固定，不允许用户改.
        Err(KernelError::PermissionDenied)
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        if self.node.kind() == ProcfsNodeKind::Dir {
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
        self.node.kind() == ProcfsNodeKind::Dir
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        if self.node.kind() != ProcfsNodeKind::Dir {
            return Err(KernelError::NotADirectory);
        }
        self.ensure_alive()?;
        let index = crate::functions::intcast::usize_from_u64(offset);

        match self.node {
            ProcfsNodeRef::Static(node) => {
                if node.id != PROCFS_ROOT_NODE {
                    return Ok(match static_child_at(node.id, index) {
                        Some(child) => (
                            alloc::string::String::from(child.name),
                            child.kind.file_type(),
                            child.id,
                            offset.saturating_add(1),
                        ),
                        None => (alloc::string::String::new(), VfsFileType::File, 0, 0),
                    });
                }

                // 根目录：先静态子项，再按进程表槽位升序追加动态 PID 目录。
                // 一次 `proc_scan_pids` 取一份快照，不按 PID 循环取表锁。
                let static_count = static_child_count(PROCFS_ROOT_NODE);
                if let Some(child) = static_child_at(PROCFS_ROOT_NODE, index) {
                    return Ok((
                        alloc::string::String::from(child.name),
                        child.kind.file_type(),
                        child.id,
                        offset.saturating_add(1),
                    ));
                }
                let dynamic_index = index.saturating_sub(static_count);
                let mut pids = [0u32; MAX_PROCESSES];
                let count = proc_scan_pids(&mut pids);
                let Some(&pid) = pids[..count].get(dynamic_index) else {
                    return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
                };
                Ok((
                    alloc::format!("{pid}"),
                    VfsFileType::Dir,
                    pid_node_id(pid, 0),
                    offset.saturating_add(1),
                ))
            }
            ProcfsNodeRef::PidDir { pid } => {
                // 列表口径未随 PF-13 收紧: 条目名是元数据, Linux 也把整排名字
                // 列给所有人; 无权主体能看见名字, 但 `fs_open` 对任一子项都会
                // 返回 `PermissionDenied`。`fd` 是唯一连名字都不列出的子项 ——
                // 这是 PF-4 的既有选择(数字索引会暴露「开了几个文件」), 本批
                // 保持不动, 不把「列表」和「读内容」混成一套判据.
                let can_see_fd = self
                    .subject
                    .is_some_and(|subject| can_read_pid_entry(pid, subject));
                let mut visible_subs = [0u8; PID_SUB_NAMES.len()];
                let mut visible = 0usize;
                for (idx, _) in PID_SUB_NAMES.iter().enumerate() {
                    let sub = PID_SUB_STATUS
                        + u8::try_from(idx).map_err(|_| KernelError::InvalidArgument)?;
                    if sub == PID_SUB_FD && !can_see_fd {
                        continue;
                    }
                    visible_subs[visible] = sub;
                    visible += 1;
                }
                if index >= visible {
                    return Ok((alloc::string::String::new(), VfsFileType::File, 0, 0));
                }
                let sub = visible_subs[index];
                let name_idx = usize::from(sub.saturating_sub(PID_SUB_STATUS));
                let name = PID_SUB_NAMES
                    .get(name_idx)
                    .ok_or(KernelError::InvalidArgument)?;
                Ok((
                    alloc::string::String::from(*name),
                    VfsFileType::File,
                    pid_node_id(pid, sub),
                    offset.saturating_add(1),
                ))
            }
            ProcfsNodeRef::PidFile { .. } => Err(KernelError::NotADirectory),
        }
    }

    fn node_id(&self) -> u32 {
        self.node.id()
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

        assert!(
            names.len() >= 13,
            "根下应有 2 个目录 + 10 个文件 + self 链接"
        );
        assert_eq!(names[0].0, "sys");
        assert_eq!(names[0].1, VfsFileType::Dir);
        assert_eq!(names[0].2, 2);
        assert_eq!(names[1].0, "fs");
        assert_eq!(names[2].0, "current");
        assert_eq!(names[2].2, 16);
        assert_eq!(names[10].0, "self");
        assert_eq!(names[10].1, VfsFileType::Symlink);
        assert_eq!(names[10].2, PROC_SELF_NODE);
        assert_eq!(names[11].0, "filesystems");
        assert_eq!(names[11].1, VfsFileType::File);
        assert_eq!(names[11].2, PROC_FILESYSTEMS_NODE);
        assert_eq!(names[12].0, "cmdline");
        assert_eq!(names[12].1, VfsFileType::File);
        assert_eq!(names[12].2, PROC_CMDLINE_NODE);
        assert_eq!(
            open(&fs, "self").stat(0).unwrap().mode,
            0o120_777,
            "/proc/self 应暴露符号链接权限"
        );
        for (name, file_type, node_id) in &names[13..] {
            assert!(
                name.parse::<u32>().is_ok(),
                "静态项之后的额外项必须是动态 PID 目录，实际 {name:?}"
            );
            assert_eq!(*file_type, VfsFileType::Dir);
            assert_ne!(node_id & PID_NODE_FLAG, 0, "动态 PID 必须使用高位编码");
        }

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
        assert_eq!(write, KernelError::Io, "无写后端必须返回 EIO");
        assert_eq!(inode.truncate(0, 0).unwrap_err(), KernelError::Io);
        assert_eq!(
            inode.chmod(0o644, 0).unwrap_err(),
            KernelError::PermissionDenied
        );
        assert_eq!(
            inode.chown(1, 1, 0).unwrap_err(),
            KernelError::PermissionDenied
        );
        let dir_inode = open(&fs, "sys");
        assert_eq!(
            dir_inode.truncate(0, 0).unwrap_err(),
            KernelError::IsDirectory
        );
        assert_eq!(
            fs.fs_write(0, 0, b"x", SubjectId::new(0)).unwrap_err(),
            KernelError::Io
        );
        assert_eq!(
            fs.fs_truncate(0, 0, SubjectId::new(0)).unwrap_err(),
            KernelError::Io
        );
        assert_eq!(
            fs.fs_chmod("version", 0o644, SubjectId::new(0))
                .unwrap_err(),
            KernelError::PermissionDenied
        );
        assert_eq!(
            fs.fs_chown(
                "version",
                SubjectId::new(1),
                SubjectId::new(1),
                SubjectId::new(0)
            )
            .unwrap_err(),
            KernelError::PermissionDenied
        );
        assert_eq!(inode.readdir(0).unwrap_err(), KernelError::NotADirectory);
        assert_eq!(
            inode.seek(0, VfsSeekWhence::End, 0).unwrap_err(),
            KernelError::NotSupported
        );
    }

    #[test]
    fn pf7_static_kernel_nodes_are_visible_and_writable() {
        let fs = ProcFs::new();
        assert!(fs.fs_mount("/proc").is_ok());

        let sys = open(&fs, "sys");
        let mut names = Vec::new();
        for index in 0.. {
            let (name, _, _, next) = sys.readdir(index).unwrap();
            if next == 0 {
                break;
            }
            names.push(name);
        }
        assert!(names.iter().any(|name| name == "kernel"));

        let kernel = open(&fs, "sys/kernel");
        assert!(kernel.is_dir());
        let hostname = open(&fs, "sys/kernel/hostname");
        assert_eq!(hostname.node_id(), 33);
        let stat = hostname.stat(0).unwrap();
        assert_eq!(stat.perm, 0o644, "可写节点必须暴露 0644");
        assert_eq!(stat.mode, 0o100_644);

        // 超长（去换行后 65 字节）由写后端拒绝，不是 EROFS.
        let writable = fs
            .fs_open(
                "sys/kernel/hostname",
                VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::TRUNC.bits(),
                SubjectId::new(0),
            )
            .expect("hostname 应允许写打开（含 O_TRUNC）");
        assert_eq!(
            writable.write(0, &[b'x'; 65], 0).unwrap_err(),
            KernelError::InvalidArgument
        );
        assert_eq!(
            writable.truncate(0, 0).unwrap_err(),
            KernelError::Io,
            "可写节点没有 truncate 后端，应返回 EIO"
        );
    }

    #[test]
    fn pf7_pid_comm_read_write_and_readdir() {
        let fs = ProcFs::new();
        assert!(fs.fs_mount("/proc").is_ok());
        let proc =
            crate::privileged::proc::TempProcess::install("pf7-before").expect("临时进程安装失败");
        let comm_path = alloc::format!("{}/comm", proc.pid());

        let dir = open(&fs, &alloc::format!("{}", proc.pid()));
        let mut names = Vec::new();
        for index in 0.. {
            let (name, _, _, next) = dir.readdir(index).unwrap();
            if next == 0 {
                break;
            }
            names.push(name);
        }
        assert!(
            names.iter().any(|name| name == "comm"),
            "PID 目录应列出 comm"
        );

        let inode = fs
            .fs_open(&comm_path, VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
            .expect("同主体/特权主体应能写 comm");
        assert_eq!(inode.stat(0).unwrap().perm, 0o644);
        assert_eq!(inode.write(0, b"pf7-after\n", 0).unwrap(), 10);
        let mut buf = [0u8; 32];
        let n = inode.read(0, &mut buf, 0).unwrap();
        assert_eq!(&buf[..n], b"pf7-after\n");

        // Linux 语义：单次写入超过 15 字节（含换行）→ EINVAL.
        assert_eq!(
            inode.write(0, b"abcdefghijklmnop", 0).unwrap_err(),
            KernelError::InvalidArgument
        );
    }

    #[test]
    fn pf9_pid_limits_are_rendered_from_real_table() {
        let fs = ProcFs::new();
        assert!(fs.fs_mount("/proc").is_ok());
        let proc =
            crate::privileged::proc::TempProcess::install("pf9-limits").expect("临时进程安装失败");
        let path = alloc::format!("{}/limits", proc.pid());

        let dir = open(&fs, &alloc::format!("{}", proc.pid()));
        let mut names = Vec::new();
        for index in 0.. {
            let (name, _, _, next) = dir.readdir(index).unwrap();
            if next == 0 {
                break;
            }
            names.push(name);
        }
        assert!(
            names.iter().any(|name| name == "limits"),
            "PID 目录应列出 limits，实际 {names:?}"
        );

        let inode = open(&fs, &path);
        let mut buf = [0u8; 1024];
        let mut out = Vec::new();
        let mut offset = 0u64;
        loop {
            let n = inode.read(offset, &mut buf, 0).expect("limits 读取应成功");
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            offset += n as u64;
        }
        let text = alloc::string::String::from_utf8_lossy(&out);
        assert!(
            text.starts_with(
                "Limit                     Soft Limit           Hard Limit           Units\n"
            ),
            "limits 表头不符: {text:?}"
        );
        let nofile = text
            .lines()
            .find(|line| line.starts_with("Max open files"))
            .expect("缺少 NOFILE 行");
        assert_eq!(
            nofile.split_whitespace().collect::<Vec<_>>(),
            ["Max", "open", "files", "32", "unlimited", "files"],
            "NOFILE 软限制应来自默认表: {nofile:?}"
        );
        let stack = text
            .lines()
            .find(|line| line.starts_with("Max stack size"))
            .expect("缺少 STACK 行");
        assert_eq!(
            stack.split_whitespace().collect::<Vec<_>>(),
            ["Max", "stack", "size", "8388608", "unlimited", "bytes"],
            "STACK 软限制应来自默认表: {stack:?}"
        );
    }

    #[test]
    fn dynamic_generation_mismatch_is_rejected() {
        let proc = crate::privileged::proc::TempProcess::install("pf3-generation")
            .expect("临时进程安装失败");
        let node = ProcfsNodeRef::PidFile {
            pid: proc.pid(),
            sub: PID_SUB_STATUS,
        };

        // 模拟旧 fd：打开时捕获的创建时间与当前进程代际不一致。
        let stale = ProcfsInode::new(node, 0, SubjectId::new(0), 1);
        let mut buf = [0u8; 64];
        assert_eq!(
            stale.read(0, &mut buf, 0).unwrap_err(),
            KernelError::NoSuchProcess
        );

        // 创建时间为 0 的进程（内核线程/测试夹具）退化为存在性检查。
        let live = ProcfsInode::new(node, 0, SubjectId::new(0), 0);
        assert!(live.read(0, &mut buf, 0).unwrap() > 0);
    }
}
