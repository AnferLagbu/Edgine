#![deny(unsafe_code)]
#![deny(missing_docs)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! Linux 兼容 Namespace 框架 (D1) — privileged 机制实现
//!
//! ## DECISION-J 归属反转记录 (2026-09-13)
//!
//! 策略代码 (命名空间数据结构 + 隔离规则) 于 T1-3 (2026-06-16) 迁至
//! `functions::proc::namespace`, 本文件仅 re-export。按统一判据反转：
//! NamespaceSet 是 Process 结构体字段 (privileged 进程机制状态), 被
//! privileged syscall/clone.rs `clone_from` 消费 + proc 顶层导出
//! (sys_setns/sys_unshare) — 属机制项, 迁回。依赖闭包仅 privileged。
//!
//! functions 侧改 `pub use crate::privileged::proc::namespace::*`
//! 保持 API 兼容 (functions→privileged 合法方向)。
//! sys_unshare/sys_setns 使用 privileged 的安全 API (PROCESS_TABLE, process_get_current_pid).
//!
//! ## 架构
//!
//! ```text
//! functions/proc/namespace.rs (本文件, 策略主体)
//!     │
//!     ├── Process::namespaces (NamespaceSet)
//!     ├── fork: 拷贝或共享各 ns
//!     ├── clone: CLONE_NEW* 创建新 ns
//!     └── unshare/setns: 运行时切换
//! ```
//!
//! ## 设计原则
//!
//! 1. **引用计数**: 每个 ns 实例用 Arc 引用计数, fork 默认共享,
//!    CLONE_NEW* 创建新实例.
//! 2. **层级关系**: PID namespace 支持嵌套 (parent_ns),
//!    User namespace 支持嵌套 (owner_ns).
//! 3. **渐进集成**: 初期各 ns 为空壳数据结构, 后续逐步接入
//!    PID 分配 / VFS mount / 网络栈 / IPC 等子系统.

use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};

use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::privileged::sync::IrqSpinLock;

use crate::privileged::syscall::Errno;

// ============================================================================
// 常量
// ============================================================================

/// `CLONE_NEW`* 标志位 (与 Linux 一致)
pub const CLONE_NEWNS: u64 = 0x0002_0000; // Mount namespace
/// `CLONE_NEWUTS` — 新建 UTS namespace
pub const CLONE_NEWUTS: u64 = 0x0400_0000; // UTS namespace
/// `CLONE_NEWIPC` — 新建 IPC namespace
pub const CLONE_NEWIPC: u64 = 0x0800_0000; // IPC namespace
/// `CLONE_NEWUSER` — 新建 User namespace
pub const CLONE_NEWUSER: u64 = 0x1000_0000; // User namespace
/// `CLONE_NEWPID` — 新建 PID namespace
pub const CLONE_NEWPID: u64 = 0x2000_0000; // PID namespace
/// `CLONE_NEWNET` — 新建 Network namespace
pub const CLONE_NEWNET: u64 = 0x4000_0000; // Network namespace
/// `CLONE_NEWCGROUP` — 新建 Cgroup namespace
pub const CLONE_NEWCGROUP: u64 = 0x0200_0000; // Cgroup namespace

/// 所有 `CLONE_NEW`* 掩码
pub const CLONE_NEW_ALL: u64 = CLONE_NEWNS
    | CLONE_NEWUTS
    | CLONE_NEWIPC
    | CLONE_NEWUSER
    | CLONE_NEWPID
    | CLONE_NEWNET
    | CLONE_NEWCGROUP;

// ============================================================================
// 命名空间类型枚举
// ============================================================================

/// 命名空间类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NsType {
    /// Mount namespace (挂载点隔离)
    Mount = 0,
    /// UTS namespace (主机名/域名隔离)
    Uts = 1,
    /// IPC namespace (System V IPC 隔离)
    Ipc = 2,
    /// User namespace (UID/GID 映射隔离)
    User = 3,
    /// PID namespace (进程号隔离)
    Pid = 4,
    /// Network namespace (网络栈隔离)
    Net = 5,
    /// Cgroup namespace (cgroup 根路径隔离)
    Cgroup = 6,
}

impl NsType {
    /// 从 `CLONE_NEW`* 标志位推断 `NsType`
    #[must_use]
    pub fn from_clone_flag(flag: u64) -> Option<Self> {
        match flag {
            CLONE_NEWNS => Some(Self::Mount),
            CLONE_NEWUTS => Some(Self::Uts),
            CLONE_NEWIPC => Some(Self::Ipc),
            CLONE_NEWUSER => Some(Self::User),
            CLONE_NEWPID => Some(Self::Pid),
            CLONE_NEWNET => Some(Self::Net),
            CLONE_NEWCGROUP => Some(Self::Cgroup),
            _ => None,
        }
    }

    /// 获取对应的 `CLONE_NEW`* 标志位
    #[must_use]
    pub fn to_clone_flag(self) -> u64 {
        match self {
            Self::Mount => CLONE_NEWNS,
            Self::Uts => CLONE_NEWUTS,
            Self::Ipc => CLONE_NEWIPC,
            Self::User => CLONE_NEWUSER,
            Self::Pid => CLONE_NEWPID,
            Self::Net => CLONE_NEWNET,
            Self::Cgroup => CLONE_NEWCGROUP,
        }
    }
}

// ============================================================================
// 全局命名空间 ID 分配
// ============================================================================

static NEXT_NS_ID: AtomicU64 = AtomicU64::new(1);

fn alloc_ns_id() -> u64 {
    NEXT_NS_ID.fetch_add(1, Ordering::SeqCst)
}

// ============================================================================
// UTS Namespace
// ============================================================================

/// UTS Namespace — 主机名与域名隔离
#[derive(Debug)]
pub struct UtsNamespace {
    /// 命名空间全局 ID (用于 /proc/pid/ns/uts)
    pub id: u64,
    /// 主机名 (Linux: nodename, 最长 64 字节)
    pub nodename: IrqSpinLock<[u8; 65]>,
    /// 域名 (Linux: domainname, 最长 64 字节)
    pub domainname: IrqSpinLock<[u8; 65]>,
}

/// 默认主机名 (新建 UTS namespace 初值 / 无进程上下文时的 `uname` 回退值)
pub const UTS_DEFAULT_NODENAME: &[u8] = b"Edgine";

impl Default for UtsNamespace {
    fn default() -> Self {
        Self::new()
    }
}

impl UtsNamespace {
    /// 创建新的 UTS namespace (默认继承 init 主机名)
    #[must_use]
    pub fn new() -> Self {
        let mut nodename = [0u8; 65];
        nodename[..UTS_DEFAULT_NODENAME.len()].copy_from_slice(UTS_DEFAULT_NODENAME);
        Self {
            id: alloc_ns_id(),
            nodename: IrqSpinLock::new(nodename),
            domainname: IrqSpinLock::new([0u8; 65]),
        }
    }

    /// 从父 namespace 继承 (共享引用, 不拷贝)
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建新的 UTS namespace (`CLONE_NEWUTS` / unshare)
    pub fn new_from(parent: &Arc<Self>) -> Arc<Self> {
        let new = Self::new();
        {
            let parent_node = parent.nodename.lock();
            let mut child_node = new.nodename.lock();
            child_node.copy_from_slice(&*parent_node);
        }
        {
            let parent_domain = parent.domainname.lock();
            let mut child_domain = new.domainname.lock();
            child_domain.copy_from_slice(&*parent_domain);
        }
        Arc::new(new)
    }

    /// 设置主机名
    pub fn set_nodename(&self, name: &[u8]) {
        let mut buf = self.nodename.lock();
        let len = name.len().min(64);
        buf[..len].copy_from_slice(&name[..len]);
        buf[len] = 0;
    }

    /// 获取主机名
    pub fn get_nodename(&self) -> alloc::string::String {
        let buf = self.nodename.lock();
        let end = buf.iter().position(|&b| b == 0).unwrap_or(64);
        alloc::string::String::from_utf8_lossy(&buf[..end]).into_owned()
    }

    /// 设置域名 (最长 64 字节, 超出截断)
    pub fn set_domainname(&self, name: &[u8]) {
        let mut buf = self.domainname.lock();
        let len = name.len().min(64);
        buf[..len].copy_from_slice(&name[..len]);
        buf[len] = 0;
    }

    /// 获取域名 (未设置时为空串)
    pub fn get_domainname(&self) -> alloc::string::String {
        let buf = self.domainname.lock();
        let end = buf.iter().position(|&b| b == 0).unwrap_or(64);
        alloc::string::String::from_utf8_lossy(&buf[..end]).into_owned()
    }
}

/// 读取当前进程的 UTS namespace (机制查询: 进程表 → `NamespaceSet` → uts)
///
/// 单一权威入口: `uname` / `gethostname` / `sethostname` / `setdomainname`
/// 全部经本函数读写, 避免各自维护主机名副本 (历史: `sys_uname` 硬编码
/// `"edgine-node"`, `gethostname` 硬编码 `"localhost"`, `sethostname` 不存储).
///
/// 返回 `None` 表示当前无进程上下文 (启动早期 / 无进程的 host 测试).
#[must_use]
pub fn uts_current() -> Option<Arc<UtsNamespace>> {
    let pid = crate::privileged::proc::process_get_current_pid();
    // 仅暂持 namespaces 锁取出 Arc, UTS 字段锁在调用方按需获取 (避免锁嵌套)
    crate::privileged::proc::process_with(pid, |p| Arc::clone(&p.namespaces.lock().uts))
}

// ============================================================================
// IPC Namespace
// ============================================================================

/// IPC Namespace — System V IPC 与 POSIX 消息队列隔离
#[derive(Debug)]
pub struct IpcNamespace {
    /// 命名空间全局 ID
    pub id: u64,
    /// 消息队列数量限制
    pub msg_max: AtomicU32,
    /// 共享内存段数量限制
    pub shm_max: AtomicU32,
    /// 信号量数量限制
    pub sem_max: AtomicU32,
}

impl Default for IpcNamespace {
    fn default() -> Self {
        Self::new()
    }
}

impl IpcNamespace {
    /// 创建新的 IPC namespace (使用默认各项数量上限)
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: alloc_ns_id(),
            msg_max: AtomicU32::new(32),
            shm_max: AtomicU32::new(16),
            sem_max: AtomicU32::new(64),
        }
    }

    /// fork 继承: 共享父 namespace 引用
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建独立的新 IPC namespace (`CLONE_NEWIPC` / unshare)
    pub fn new_from(_parent: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self::new())
    }
}

// ============================================================================
// PID Namespace
// ============================================================================

/// PID Namespace — 进程号隔离
#[derive(Debug)]
pub struct PidNamespace {
    /// 命名空间全局 ID
    pub id: u64,
    /// 父 PID namespace (None = 根 namespace)
    pub parent: Option<Arc<Self>>,
    /// 当前 namespace 内的下一个 PID
    next_pid: AtomicU32,
    /// 当前 namespace 内的进程数量
    nr_processes: AtomicU32,
    /// 该 namespace 中最近重启的子 namespace 的偏移
    level: AtomicU32,
}

impl PidNamespace {
    /// 创建根 PID namespace
    #[must_use]
    pub fn new_root() -> Self {
        Self {
            id: alloc_ns_id(),
            parent: None,
            next_pid: AtomicU32::new(1),
            nr_processes: AtomicU32::new(0),
            level: AtomicU32::new(0),
        }
    }

    /// 创建子 PID namespace
    pub fn new_child(parent: &Arc<Self>) -> Self {
        let parent_level = parent.level.load(Ordering::SeqCst);
        Self {
            id: alloc_ns_id(),
            parent: Some(Arc::clone(parent)),
            next_pid: AtomicU32::new(1),
            nr_processes: AtomicU32::new(0),
            level: AtomicU32::new(parent_level + 1),
        }
    }

    /// fork 继承: 共享父 PID namespace 引用
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建子 PID namespace (`CLONE_NEWPID` / unshare)
    pub fn new_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self::new_child(parent))
    }

    /// 在该 namespace 内分配一个 PID
    ///
    /// B06-23: 当前无调用者 (真实 PID 走 privileged `proc_alloc_pid`, `user_proc.rs:2026`),
    /// 计数漂移尚未实际触发。接入时使用方必须与 [`Self::release_pid`] 配对,
    /// 否则 `nr_processes` 只增不减导致计数漂移。
    pub fn alloc_pid(&self) -> u32 {
        self.nr_processes.fetch_add(1, Ordering::SeqCst);
        self.next_pid.fetch_add(1, Ordering::SeqCst)
    }

    /// 进程退出时释放 PID, 与 [`Self::alloc_pid`] 配对调用 (防 `nr_processes` 计数漂移)
    pub fn release_pid(&self) {
        self.nr_processes.fetch_sub(1, Ordering::SeqCst);
    }

    /// 获取嵌套层级 (0 = 根)
    pub fn level(&self) -> u32 {
        self.level.load(Ordering::SeqCst)
    }
}

// ============================================================================
// Mount Namespace
// ============================================================================

/// Mount Namespace — 文件系统挂载点隔离
#[derive(Debug)]
pub struct MountNamespace {
    /// 命名空间全局 ID (初始命名空间固定为 0, 与 VFS 初始挂载表对应)
    pub id: u64,
    /// 父挂载命名空间 ID (初始命名空间为 0; 新建命名空间记录派生来源)
    pub parent_id: u64,
    /// 挂载点数量
    pub mount_count: AtomicU32,
    /// 根文件系统路径
    pub root: IrqSpinLock<alloc::string::String>,
}

impl Default for MountNamespace {
    fn default() -> Self {
        Self::new()
    }
}

impl MountNamespace {
    /// 创建初始 Mount namespace (固定 id 0, 根路径 `/`, 挂载计数 0)
    ///
    /// 初始命名空间在进程间共享 (fork 默认 `Arc::clone`); 需要隔离时由
    /// [`MountNamespace::new_from`] 派生新 id.
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: 0,
            parent_id: 0,
            mount_count: AtomicU32::new(0),
            root: IrqSpinLock::new(alloc::string::String::from("/")),
        }
    }

    /// fork 继承: 共享父 namespace 引用
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建独立的子 Mount namespace (新 ID, 记录父 ID, 复制父挂载计数与根路径)
    ///
    /// VFS 挂载表由 `functions::proc` 在 `unshare`/`clone(CLONE_NEWNS)` 成功后按
    /// `(父 ID, 子 ID)` 克隆; 本函数只负责 namespace 机制的 ID/元数据.
    pub fn new_from(parent: &Arc<Self>) -> Arc<Self> {
        let new = Self {
            id: alloc_ns_id(),
            parent_id: parent.id,
            mount_count: AtomicU32::new(parent.mount_count.load(Ordering::SeqCst)),
            root: IrqSpinLock::new(parent.root.lock().clone()),
        };
        Arc::new(new)
    }
}

// ============================================================================
// User Namespace
// ============================================================================

/// User Namespace — 用户/组 ID 隔离
#[derive(Debug)]
pub struct UserNamespace {
    /// 命名空间全局 ID
    pub id: u64,
    /// 父 User namespace (None = 根 namespace)
    pub parent: Option<Arc<Self>>,
    /// 该 namespace 的拥有者 User namespace
    pub owner: Option<Arc<Self>>,
    /// namespace 内 root 的映射: (`inner_start`, `outer_start`, count)
    pub uid_map: IrqSpinLock<Option<(u32, u32, u32)>>,
    /// namespace 内 root group 的映射
    pub gid_map: IrqSpinLock<Option<(u32, u32, u32)>>,
    /// 嵌套层级
    level: AtomicU32,
}

impl UserNamespace {
    /// 创建根 User namespace
    #[must_use]
    pub fn new_root() -> Self {
        Self {
            id: alloc_ns_id(),
            parent: None,
            owner: None,
            uid_map: IrqSpinLock::new(Some((0, 0, 65536))),
            gid_map: IrqSpinLock::new(Some((0, 0, 65536))),
            level: AtomicU32::new(0),
        }
    }

    /// 创建子 User namespace
    pub fn new_child(parent: &Arc<Self>) -> Self {
        let parent_level = parent.level.load(Ordering::SeqCst);
        Self {
            id: alloc_ns_id(),
            parent: Some(Arc::clone(parent)),
            owner: Some(Arc::clone(parent)),
            uid_map: IrqSpinLock::new(None),
            gid_map: IrqSpinLock::new(None),
            level: AtomicU32::new(parent_level + 1),
        }
    }

    /// fork 继承: 共享父 User namespace 引用
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建子 User namespace (`CLONE_NEWUSER` / unshare)
    pub fn new_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self::new_child(parent))
    }

    /// 获取嵌套层级
    pub fn level(&self) -> u32 {
        self.level.load(Ordering::SeqCst)
    }

    /// 在该 namespace 内将 UID 映射到父 namespace
    ///
    /// 映射区间为 `[inner_start, inner_start + count)`, count==0 或区间溢出时返回 65534.
    pub fn map_uid(&self, inner_uid: u32) -> u32 {
        let map = self.uid_map.lock();
        match *map {
            Some((inner_start, outer_start, count)) => {
                // B06-24: checked_add 防 inner_start+count 溢出回绕 (count==0 时 end=inner_start, 条件恒不满足 → 65534)
                let Some(end) = inner_start.checked_add(count) else {
                    return 65534;
                };
                if inner_uid >= inner_start && inner_uid < end {
                    outer_start
                        .checked_add(inner_uid - inner_start)
                        .unwrap_or(65534)
                } else {
                    65534
                }
            }
            None => 65534,
        }
    }

    /// 在该 namespace 内将 GID 映射到父 namespace
    ///
    /// 映射区间为 `[inner_start, inner_start + count)`, count==0 或区间溢出时返回 65534.
    pub fn map_gid(&self, inner_gid: u32) -> u32 {
        let map = self.gid_map.lock();
        match *map {
            Some((inner_start, outer_start, count)) => {
                // B06-24: checked_add 防 inner_start+count 溢出回绕 (count==0 时 end=inner_start, 条件恒不满足 → 65534)
                let Some(end) = inner_start.checked_add(count) else {
                    return 65534;
                };
                if inner_gid >= inner_start && inner_gid < end {
                    outer_start
                        .checked_add(inner_gid - inner_start)
                        .unwrap_or(65534)
                } else {
                    65534
                }
            }
            None => 65534,
        }
    }
}

// ============================================================================
// Network Namespace
// ============================================================================

/// Network Namespace — 网络栈隔离
#[derive(Debug)]
pub struct NetNamespace {
    /// 命名空间全局 ID
    pub id: u64,
    /// 是否为 init namespace
    pub is_init: bool,
    /// 本 namespace 的回环设备是否已启用
    pub loopback_up: AtomicU32,
    /// 端口分配偏移 (每个 namespace 独立)
    pub next_ephemeral_port: AtomicU16,
}

impl Default for NetNamespace {
    fn default() -> Self {
        Self::new()
    }
}

impl NetNamespace {
    /// 创建 init (根) network namespace
    #[must_use]
    pub fn new_init() -> Self {
        Self {
            id: alloc_ns_id(),
            is_init: true,
            loopback_up: AtomicU32::new(0),
            next_ephemeral_port: AtomicU16::new(32768),
        }
    }

    /// 创建新的 network namespace
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: alloc_ns_id(),
            is_init: false,
            loopback_up: AtomicU32::new(0),
            next_ephemeral_port: AtomicU16::new(32768),
        }
    }

    /// fork 继承: 共享父 Network namespace 引用
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建独立的新 Network namespace (`CLONE_NEWNET` / unshare)
    pub fn new_from(_parent: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self::new())
    }
}

// ============================================================================
// Cgroup Namespace
// ============================================================================

/// Cgroup Namespace — cgroup 根路径隔离
#[derive(Debug)]
pub struct CgroupNamespace {
    /// 命名空间全局 ID
    pub id: u64,
    /// cgroup 根路径
    pub root_path: IrqSpinLock<alloc::string::String>,
}

impl Default for CgroupNamespace {
    fn default() -> Self {
        Self::new()
    }
}

impl CgroupNamespace {
    /// 创建新的 Cgroup namespace (根路径为 `/`)
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: alloc_ns_id(),
            root_path: IrqSpinLock::new(alloc::string::String::from("/")),
        }
    }

    /// fork 继承: 共享父 namespace 引用
    pub fn fork_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::clone(parent)
    }

    /// 创建独立的新 Cgroup namespace (复制父根路径)
    pub fn new_from(parent: &Arc<Self>) -> Arc<Self> {
        Arc::new(Self {
            id: alloc_ns_id(),
            root_path: IrqSpinLock::new(parent.root_path.lock().clone()),
        })
    }
}

// ============================================================================
// NamespaceSet — 进程的命名空间集合
// ============================================================================

/// 进程的命名空间集合
#[derive(Debug)]
pub struct NamespaceSet {
    /// UTS namespace (主机名/域名)
    pub uts: Arc<UtsNamespace>,
    /// IPC namespace (System V IPC)
    pub ipc: Arc<IpcNamespace>,
    /// PID namespace (进程号)
    pub pid: Arc<PidNamespace>,
    /// Mount namespace (挂载点)
    pub mount: Arc<MountNamespace>,
    /// User namespace (UID/GID 映射)
    pub user: Arc<UserNamespace>,
    /// Network namespace (网络栈)
    pub net: Arc<NetNamespace>,
    /// Cgroup namespace (cgroup 根路径)
    pub cgroup: Arc<CgroupNamespace>,
}

impl NamespaceSet {
    /// 创建 init 进程的 namespace 集合 (根 namespace)
    #[must_use]
    pub fn new_init() -> Self {
        Self {
            uts: Arc::new(UtsNamespace::new()),
            ipc: Arc::new(IpcNamespace::new()),
            pid: Arc::new(PidNamespace::new_root()),
            mount: Arc::new(MountNamespace::new()),
            user: Arc::new(UserNamespace::new_root()),
            net: Arc::new(NetNamespace::new_init()),
            cgroup: Arc::new(CgroupNamespace::new()),
        }
    }

    /// fork 继承 (默认共享所有 namespace)
    #[must_use]
    pub fn fork_from(parent: &Self) -> Self {
        Self {
            uts: UtsNamespace::fork_from(&parent.uts),
            ipc: IpcNamespace::fork_from(&parent.ipc),
            pid: PidNamespace::fork_from(&parent.pid),
            mount: MountNamespace::fork_from(&parent.mount),
            user: UserNamespace::fork_from(&parent.user),
            net: NetNamespace::fork_from(&parent.net),
            cgroup: CgroupNamespace::fork_from(&parent.cgroup),
        }
    }

    /// 根据 `clone_flags` 创建新 namespace
    #[must_use]
    pub fn clone_from(parent: &Self, flags: u64) -> Self {
        let new_ns_flags = flags & CLONE_NEW_ALL;

        // CLONE_NEWUSER 必须最先处理
        let user = if new_ns_flags & CLONE_NEWUSER != 0 {
            UserNamespace::new_from(&parent.user)
        } else {
            UserNamespace::fork_from(&parent.user)
        };

        let uts = if new_ns_flags & CLONE_NEWUTS != 0 {
            UtsNamespace::new_from(&parent.uts)
        } else {
            UtsNamespace::fork_from(&parent.uts)
        };

        let ipc = if new_ns_flags & CLONE_NEWIPC != 0 {
            IpcNamespace::new_from(&parent.ipc)
        } else {
            IpcNamespace::fork_from(&parent.ipc)
        };

        let pid = if new_ns_flags & CLONE_NEWPID != 0 {
            PidNamespace::new_from(&parent.pid)
        } else {
            PidNamespace::fork_from(&parent.pid)
        };

        let mount = if new_ns_flags & CLONE_NEWNS != 0 {
            MountNamespace::new_from(&parent.mount)
        } else {
            MountNamespace::fork_from(&parent.mount)
        };

        let net = if new_ns_flags & CLONE_NEWNET != 0 {
            NetNamespace::new_from(&parent.net)
        } else {
            NetNamespace::fork_from(&parent.net)
        };

        let cgroup = if new_ns_flags & CLONE_NEWCGROUP != 0 {
            CgroupNamespace::new_from(&parent.cgroup)
        } else {
            CgroupNamespace::fork_from(&parent.cgroup)
        };

        Self {
            uts,
            ipc,
            pid,
            mount,
            user,
            net,
            cgroup,
        }
    }

    /// unshare: 对指定 flags 中的 namespace 创建新实例
    ///
    /// # Errors
    ///
    /// 当 `flags` 不含任何受支持的 namespace 标志时返回 `EINVAL`.
    pub fn unshare(&mut self, flags: u64) -> Result<(), Errno> {
        let new_ns_flags = flags & CLONE_NEW_ALL;
        if new_ns_flags == 0 {
            return Err(Errno::Einval);
        }

        // B06-22: Linux 语义 — CLONE_NEWUSER 不能与其他 CLONE_NEW* 标志同时使用 (EINVAL)
        if new_ns_flags & CLONE_NEWUSER != 0 && new_ns_flags & (CLONE_NEW_ALL & !CLONE_NEWUSER) != 0
        {
            return Err(Errno::Einval);
        }

        if new_ns_flags & CLONE_NEWUSER != 0 {
            self.user = UserNamespace::new_from(&self.user);
        }
        if new_ns_flags & CLONE_NEWUTS != 0 {
            self.uts = UtsNamespace::new_from(&self.uts);
        }
        if new_ns_flags & CLONE_NEWIPC != 0 {
            self.ipc = IpcNamespace::new_from(&self.ipc);
        }
        if new_ns_flags & CLONE_NEWPID != 0 {
            self.pid = PidNamespace::new_from(&self.pid);
        }
        if new_ns_flags & CLONE_NEWNS != 0 {
            self.mount = MountNamespace::new_from(&self.mount);
        }
        if new_ns_flags & CLONE_NEWNET != 0 {
            self.net = NetNamespace::new_from(&self.net);
        }
        if new_ns_flags & CLONE_NEWCGROUP != 0 {
            self.cgroup = CgroupNamespace::new_from(&self.cgroup);
        }

        Ok(())
    }

    /// setns: 切换到目标 namespace
    ///
    /// # Errors
    ///
    /// 当注册表中找不到 `target_id` 对应的 namespace 时返回 `EINVAL`.
    pub fn setns_by_type(&mut self, ns_type: NsType, target_id: u64) -> Result<(), Errno> {
        let registry = NS_REGISTRY.lock();
        let Some(entry) = registry.find(target_id) else {
            return Err(Errno::Einval);
        };

        match ns_type {
            NsType::Uts => {
                if let Some(ref ns) = entry.uts {
                    self.uts = Arc::clone(ns);
                }
            }
            NsType::Ipc => {
                if let Some(ref ns) = entry.ipc {
                    self.ipc = Arc::clone(ns);
                }
            }
            NsType::Pid => {
                if let Some(ref ns) = entry.pid {
                    self.pid = Arc::clone(ns);
                }
            }
            NsType::Mount => {
                if let Some(ref ns) = entry.mount {
                    self.mount = Arc::clone(ns);
                }
            }
            NsType::User => {
                if let Some(ref ns) = entry.user {
                    self.user = Arc::clone(ns);
                }
            }
            NsType::Net => {
                if let Some(ref ns) = entry.net {
                    self.net = Arc::clone(ns);
                }
            }
            NsType::Cgroup => {
                if let Some(ref ns) = entry.cgroup {
                    self.cgroup = Arc::clone(ns);
                }
            }
        }

        Ok(())
    }
}

// ============================================================================
// Namespace 注册表 (用于 setns 查找)
// ============================================================================

/// 注册表中的 namespace 条目
pub struct NsRegistryEntry {
    /// 条目 ID (取所属集合中 UTS namespace 的 ID)
    pub id: u64,
    /// 该集合的 UTS namespace
    pub uts: Option<Arc<UtsNamespace>>,
    /// 该集合的 IPC namespace
    pub ipc: Option<Arc<IpcNamespace>>,
    /// 该集合的 PID namespace
    pub pid: Option<Arc<PidNamespace>>,
    /// 该集合的 Mount namespace
    pub mount: Option<Arc<MountNamespace>>,
    /// 该集合的 User namespace
    pub user: Option<Arc<UserNamespace>>,
    /// 该集合的 Network namespace
    pub net: Option<Arc<NetNamespace>>,
    /// 该集合的 Cgroup namespace
    pub cgroup: Option<Arc<CgroupNamespace>>,
}

/// 全局 namespace 注册表
pub struct NsRegistry {
    entries: Vec<NsRegistryEntry>,
}

impl Default for NsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl NsRegistry {
    /// 创建空注册表 (const 上下文可用, 供静态初始化)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// 注册一个 namespace 集合
    pub fn register(&mut self, ns_set: &NamespaceSet) {
        self.entries.push(NsRegistryEntry {
            id: ns_set.uts.id,
            uts: Some(Arc::clone(&ns_set.uts)),
            ipc: Some(Arc::clone(&ns_set.ipc)),
            pid: Some(Arc::clone(&ns_set.pid)),
            mount: Some(Arc::clone(&ns_set.mount)),
            user: Some(Arc::clone(&ns_set.user)),
            net: Some(Arc::clone(&ns_set.net)),
            cgroup: Some(Arc::clone(&ns_set.cgroup)),
        });
    }

    /// 按 ID 查找
    #[must_use]
    pub fn find(&self, id: u64) -> Option<&NsRegistryEntry> {
        self.entries.iter().find(|e| e.id == id)
    }
}

/// 全局 namespace 注册表实例
static NS_REGISTRY: IrqSpinLock<NsRegistry> = IrqSpinLock::new(NsRegistry::new());

/// 注册 namespace 集合到全局注册表
pub fn ns_register(ns_set: &NamespaceSet) {
    NS_REGISTRY.lock().register(ns_set);
}

// ============================================================================
// syscall 策略入口 (sys_unshare / sys_setns) 已迁至 functions
// (functions::proc::namespace::unshare_syscall / setns_syscall, T2 批 4,
// syscall-followup) — 参数解析 + 特权判定 + 委托机制状态变更.
// ============================================================================
