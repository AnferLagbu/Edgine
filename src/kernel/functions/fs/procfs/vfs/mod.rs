//! @SAFE: 本文件不含 unsafe 代码。
//!
//! `procfs` 的 VFS 适配层 — 把已有文本渲染接成 `FileSystem`.
//!
//! 本文件只负责路径、目录游标、`stat`、读写分发与错误码映射；具体 `/proc`
//! 文本仍由 [`super::core::ProcfsData`] 渲染，避免把 procfs 逻辑重写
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

use super::super::inode::Inode;
// `PROCFS_READ_MAX` 定义在 core 侧（定长文档单次渲染上限），此处引用同一份，
// 不复制数字。`maps` 不走这条上限 —— 它按 `offset` 流式窗口渲染（PF-12d）。
use super::super::vfs_manager::VFS_MANAGER;
use super::super::vfs_types::{
    FileSystem, KernelError, KernelResult, SubjectId, VfsDirEntry, VfsFileType, VfsOpenFlags,
    VfsSeekWhence, VfsStat,
};
use super::super::{authorize, subject};
use super::core::{PROCFS_DATA, PROCFS_READ_MAX, ProcfsData};
use crate::privileged::proc::MAX_PROCESSES;
use crate::privileged::proc::api::{
    proc_get_create_time, proc_scan_pids, process_get_current_pid, process_get_dumpable,
    process_get_pwm, process_with,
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

mod fs;
mod inode;
mod nodes;

pub use fs::{PROCFS_FS, ProcFs};
pub use inode::ProcfsInode;

#[cfg(test)]
mod tests;
