//! 静态节点表、节点号编码与路径解析。

use super::{
    KernelError, KernelResult, MAX_PROCESSES, PID_NODE_FLAG, PID_NODE_PID_SHIFT, PID_NODE_SUB_MASK,
    PID_SUB_CMDLINE, PID_SUB_COMM, PID_SUB_FD, PID_SUB_LIMITS, PID_SUB_MAPS, PID_SUB_MAX,
    PID_SUB_STAT, PID_SUB_STATUS, PROC_CMDLINE_NODE, PROC_FILESYSTEMS_NODE, PROC_SELF_NODE,
    PROCFS_ROOT_NODE, ProcfsData, ProcfsNode, ProcfsNodeKind, ProcfsNodeRef, SubjectId,
    VfsFileType, VfsStat, WRITABLE_STATIC_KEYS, authorize, node, proc_get_create_time,
    process_get_current_pid, process_get_dumpable, process_get_pwm, process_with, subject,
};

/// 静态节点是否属于可写白名单；可写时返回写后端键
pub(super) fn writable_static_key(node: &ProcfsNode) -> Option<&'static str> {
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
/// 本工程没有 ptrace 与 `CAP_SYS_PTRACE`, 等价判据为: 系统特权级(`pwm` 级别 0,
/// 见 [`authorize::is_system_privileged`]), 或「同主体且目标 `dumpable != 0`」。
/// `dumpable=0` (如 prctl 显式关闭) 时同主体读取同样拒绝, 与 Linux
/// `ptrace_may_access` 的 dumpable 检查一致; 目标主体取不到(`pwm == 0`)时,
/// 只有特权主体能读 —— 否则任意 `pwm` 都没有的进程会互相读到对方。
pub(super) fn can_read_pid_entry(pid: u32, reader: SubjectId) -> bool {
    if authorize::is_system_privileged(reader) {
        return true;
    }
    process_get_pwm(pid).is_some_and(|target| target != 0 && target == reader.raw())
        && process_get_dumpable(pid) != 0
}

/// 节点是动态 PID 文件且当前主体无权读取
///
/// 静态节点与 PID 目录本身不受这条门约束: 目录名、条目名是元数据, 与 Linux
/// 一致 (`/proc/<pid>` 目录对所有人可枚举), 内容才需要判据。
pub(super) fn pid_entry_denied(node: ProcfsNodeRef, reader: SubjectId) -> bool {
    match node {
        ProcfsNodeRef::PidFile { pid, .. } => !can_read_pid_entry(pid, reader),
        _ => false,
    }
}

/// 按 PF-0 编码动态节点号：`0x8000_0000 | (pid << 4) | sub`
pub(super) const fn pid_node_id(pid: u32, sub: u8) -> u32 {
    PID_NODE_FLAG | (pid << PID_NODE_PID_SHIFT) | (sub as u32 & PID_NODE_SUB_MASK)
}

/// 从动态节点号还原 `(pid, sub)`；静态节点号返回 `None`.
///
/// `sub=0` 是 PID 目录本身，`1..=PID_SUB_MAX` 是
/// `status` / `cmdline` / `stat` / `fd` / `comm` / `limits` / `maps`；
/// 两者都必须能还原，否则 `fs_resolve_path` 给出的节点号将无法再打开。
pub(super) fn decode_pid_node_id(id: u32) -> Option<(u32, u8)> {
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

impl ProcfsNodeRef {
    /// 节点号（同时作为 `d_ino`）
    pub(super) const fn id(self) -> u32 {
        match self {
            Self::Static(node) => node.id,
            Self::PidDir { pid } => pid_node_id(pid, 0),
            Self::PidFile { pid, sub } => pid_node_id(pid, sub),
        }
    }

    /// 节点类型
    pub(super) const fn kind(self) -> ProcfsNodeKind {
        match self {
            Self::Static(node) => node.kind,
            Self::PidDir { .. } => ProcfsNodeKind::Dir,
            Self::PidFile { .. } => ProcfsNodeKind::File,
        }
    }

    /// 动态节点对应的 PID；静态节点返回 `None`.
    pub(super) const fn pid(self) -> Option<u32> {
        match self {
            Self::Static(_) => None,
            Self::PidDir { pid } | Self::PidFile { pid, .. } => Some(pid),
        }
    }

    /// 是否是可写节点（静态白名单或 `/proc/<pid>/comm`）
    pub(super) fn writable(self) -> bool {
        match self {
            Self::Static(node) => writable_static_key(node).is_some(),
            Self::PidFile { sub, .. } => sub == PID_SUB_COMM,
            Self::PidDir { .. } => false,
        }
    }

    /// 静态节点的写后端键；非静态或非白名单节点返回 `None`.
    pub(super) fn static_write_key(self) -> Option<&'static str> {
        match self {
            Self::Static(node) => writable_static_key(node),
            Self::PidDir { .. } | Self::PidFile { .. } => None,
        }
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
pub(super) fn node_by_id(id: u32) -> Option<&'static ProcfsNode> {
    STATIC_NODES.iter().find(|node| node.id == id)
}

/// 静态节点的直接子项数量
pub(super) fn static_child_count(parent: u32) -> usize {
    STATIC_NODES
        .iter()
        .filter(|node| node.parent == parent)
        .count()
}

/// 按顺序取静态节点的第 `index` 个直接子项
pub(super) fn static_child_at(parent: u32, index: usize) -> Option<&'static ProcfsNode> {
    STATIC_NODES
        .iter()
        .filter(|node| node.parent == parent)
        .nth(index)
}

/// 把 VFS 相对路径解析为静态节点
///
/// VFS 根路径传 `"/"`，普通路径不带前导 `/`；两种形态都接受。空段、`.`、
/// `..` 一律拒绝，不把路径穿越交给 procfs 自己处理。
pub(super) fn find_node(path: &str) -> Option<&'static ProcfsNode> {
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
pub(super) fn pid_sub_for_name(name: &str) -> Option<u8> {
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
pub(super) fn parse_pid_path(path: &str) -> Option<ProcfsNodeRef> {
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
pub(super) fn parse_self_path(path: &str) -> Option<ProcfsNodeRef> {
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
pub(super) fn resolve_node(path: &str) -> KernelResult<(ProcfsNodeRef, u64)> {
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
pub(super) fn stat_for(node: ProcfsNodeRef) -> VfsStat {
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
pub(super) fn current_pid_link(buf: &mut [u8]) -> KernelResult<usize> {
    let pid = process_get_current_pid();
    if pid == 0 {
        return Err(KernelError::NoSuchProcess);
    }
    let mut pos = 0usize;
    ProcfsData::write_u64(buf, &mut pos, u64::from(pid));
    Ok(pos)
}

/// 从节点号还原静态或动态节点；动态节点需仍在进程表内.
pub(super) fn node_from_id(inode_id: u32) -> Option<(ProcfsNodeRef, u64)> {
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
