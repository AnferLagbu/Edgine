//! NUMA (Non-Uniform Memory Access) — privileged 机制实现
//!
//! ## DECISION-J 归属反转记录 (2026-09-12)
//!
//! 原策略代码于 T2-6 (2026-06-16) 迁至 `functions::mm::numa`, 本文件仅 re-export。
//! 按"机制持有的数据结构/常量归 privileged"统一判据反转：`NumaMempolicy` 被
//! privileged proc/process 机制持有、`numa_init` 被 privileged mm 机制调用 —
//! 属机制项, 迁回。依赖闭包全在 privileged 内 (mm::PAGE_SIZE + sync::IrqSpinLock)。
//!
//! functions 侧改 `pub use crate::privileged::mm::numa::*` 保持 API 兼容。

#![deny(missing_docs)]

use crate::privileged::mm::PAGE_SIZE;
use crate::privileged::sync::IrqSpinLock;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use alloc::sync::Arc;
use alloc::vec::Vec;

// ============================================================================
// 常量
// ============================================================================

/// 最大 NUMA 节点数
pub const MAX_NUMA_NODES: usize = 8;
/// 本地距离 (SLIT 标准值)
pub const LOCAL_DISTANCE: u8 = 10;
/// 远程距离 (SLIT 标准值)
pub const REMOTE_DISTANCE: u8 = 20;

// ============================================================================
// NumaPolicy — 内存策略
// ============================================================================

/// NUMA 内存策略
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NumaPolicy {
    /// 默认: 从当前 CPU 所在节点分配
    Default = 0,
    /// 绑定: 只从指定节点集分配
    Bind = 1,
    /// 交织: 轮询从节点集分配 (带宽优化)
    Interleave = 2,
    /// 首选: 优先从指定节点分配, 回退到其他节点
    Preferred = 3,
}

impl NumaPolicy {
    /// 由 Linux `MPOL_*` ABI 模式值构造
    ///
    /// 注意: Linux 模式编码与本枚举判别值**不同** (`MPOL_PREFERRED = 1` 而
    /// `NumaPolicy::Preferred = 3`), 用户态传入的 mode 必须经本函数映射. 非法值返回 `None`.
    /// (N-0 起删除原 `from_u8`: 其唯一调用点是 `set_mempolicy` 的错误解码,
    /// 且"未知值回退 `Default`"会把越界模式静默降级为默认策略.)
    #[must_use]
    pub fn from_linux_mode(mode: u32) -> Option<Self> {
        match mode {
            MPOL_DEFAULT => Some(Self::Default),
            MPOL_PREFERRED => Some(Self::Preferred),
            MPOL_BIND => Some(Self::Bind),
            MPOL_INTERLEAVE => Some(Self::Interleave),
            _ => None,
        }
    }

    /// 编码为 Linux `MPOL_*` ABI 模式值 (供 `get_mempolicy` 写回)
    #[must_use]
    pub fn to_linux_mode(self) -> u32 {
        match self {
            Self::Default => MPOL_DEFAULT,
            Self::Preferred => MPOL_PREFERRED,
            Self::Bind => MPOL_BIND,
            Self::Interleave => MPOL_INTERLEAVE,
        }
    }
}

/// Linux `MPOL_*` 内存策略模式编码 (`mbind` / `set_mempolicy` ABI)
pub const MPOL_DEFAULT: u32 = 0;
/// 优先节点 (Linux 语义: 单个 preferred 节点)
pub const MPOL_PREFERRED: u32 = 1;
/// 绑定节点集 (仅从节点集分配)
pub const MPOL_BIND: u32 = 2;
/// 交织节点集 (轮询分配, 带宽优化)
pub const MPOL_INTERLEAVE: u32 = 3;

/// `get_mempolicy` 标志位: 返回节点号而非策略 (N-0 起未实装, 返 ENOSYS)
pub const MPOL_F_NODE: u32 = 1;
/// `get_mempolicy` 标志位: 按 `addr` 查询 VMA 级策略
pub const MPOL_F_ADDR: u32 = 2;
/// `get_mempolicy` 标志位: 只写回进程允许的节点集
pub const MPOL_F_MEMS_ALLOWED: u32 = 4;

/// 允许分配的节点集 (bit i = node i)
///
/// SIMPLIFIED: cpuset 的 `cpuset.mems` 与节点热插拔未实装, "允许节点" = 拓扑已登记节点;
/// 影响面: `get_mempolicy(MPOL_F_MEMS_ALLOWED)` 与传入掩码的合法性校验都以本函数为准;
/// 何时需扩展: 引入 cpuset 节点约束或 memory hotplug 时改读可用节点位图.
#[must_use]
fn allowed_nodemask() -> u64 {
    let nodes = numa_topology().num_nodes().max(1);
    if nodes >= 64 {
        u64::MAX
    } else {
        (1u64 << nodes) - 1
    }
}

/// 掩码是否只含当前存在的节点
#[must_use]
pub fn nodemask_is_valid(mask: u64) -> bool {
    mask & !allowed_nodemask() == 0
}

/// 按 `maxnode` 容量截断节点掩码 (Linux 只认低 `min(maxnode, 64)` 位)
#[must_use]
fn truncate_nodemask(mask: u64, maxnode: u64) -> u64 {
    let bits = maxnode.min(64);
    if bits >= 64 {
        mask
    } else {
        mask & ((1u64 << bits) - 1)
    }
}

/// 读取用户 `nodemask` — 只读 `ceil(min(maxnode, 64) / 8)` 字节
///
/// 不能用 `read_u64_from_user`: 后者按整 8 字节读取并要求 8 字节对齐, 而用户按
/// `maxnode = 8` 只提供 1 字节缓冲时, 越界读会在页边界处误报 EFAULT.
#[must_use]
pub fn read_nodemask_from_user(ptr: u64, maxnode: u64) -> Option<u64> {
    if ptr == 0 || maxnode == 0 {
        return None;
    }
    let bytes = maxnode.min(64).div_ceil(8);
    let mut mask = 0u64;
    let mut i = 0u64;
    while i < bytes {
        let mut byte = 0u8;
        if !crate::privileged::syscall::api::read_struct_from_user(ptr + i, &mut byte) {
            return None;
        }
        mask |= u64::from(byte) << (i * 8);
        i += 1;
    }
    Some(mask)
}

/// 写回用户 `nodemask` — 只写 `ceil(min(maxnode, 64) / 8)` 字节
#[must_use]
pub fn write_nodemask_to_user(ptr: u64, mask: u64, maxnode: u64) -> bool {
    if ptr == 0 || maxnode == 0 {
        return false;
    }
    let bytes = maxnode.min(64).div_ceil(8);
    let truncated = truncate_nodemask(mask, maxnode);
    let mut i = 0u64;
    while i < bytes {
        let byte = crate::privileged::glue::low_u8_from_u64(truncated >> (i * 8));
        if !crate::privileged::syscall::api::write_struct_to_user(ptr + i, &byte) {
            return false;
        }
        i += 1;
    }
    true
}

/// VMA 级 NUMA 内存策略 (`mbind` 设置)
///
/// ## 两级查询
///
/// VMA 级 (本类型, 由 `mbind` 写入 VMA) 优先于进程级 (`NumaMempolicy`,
/// 由 `set_mempolicy` 写入) — 见 `effective_policy_for`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NumaRangePolicy {
    /// 策略模式
    pub mode: NumaPolicy,
    /// 目标节点位掩码 (bit i = node i)
    pub nodemask: u64,
}

/// 进程级 NUMA 策略
#[derive(Debug)]
pub struct NumaMempolicy {
    /// 策略模式
    pub mode: IrqSpinLock<NumaPolicy>,
    /// 目标节点位掩码 (bit i = 使用 node i)
    pub nodemask: IrqSpinLock<u64>,
    /// 交织分配下一个节点索引 (仅 Interleave 模式使用)
    pub interleave_next: AtomicU32,
}

impl Default for NumaMempolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl NumaMempolicy {
    /// 构造默认内存策略 (Default 模式 / 空节点掩码 / 交织索引归零)
    ///
    /// 常量上下文可用, 供内核默认策略静态实例 (`DEFAULT_ALLOC_POLICY`) 初始化.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            mode: IrqSpinLock::new(NumaPolicy::Default),
            nodemask: IrqSpinLock::new(0),
            interleave_next: AtomicU32::new(0),
        }
    }

    /// 根据策略选择分配节点
    pub fn preferred_node(&self, current_cpu_node: u32) -> u32 {
        let mode = *self.mode.lock();
        let mask = *self.nodemask.lock();

        match mode {
            NumaPolicy::Default => current_cpu_node,
            NumaPolicy::Bind | NumaPolicy::Preferred => {
                if mask == 0 {
                    current_cpu_node
                } else {
                    mask.trailing_zeros()
                }
            }
            NumaPolicy::Interleave => {
                if mask == 0 {
                    current_cpu_node
                } else {
                    let nodes = Self::nodes_from_mask(mask);
                    if nodes.is_empty() {
                        current_cpu_node
                    } else {
                        let idx = self.interleave_next.fetch_add(1, Ordering::Relaxed);
                        nodes[idx as usize % nodes.len()]
                    }
                }
            }
        }
    }

    fn nodes_from_mask(mask: u64) -> Vec<u32> {
        let mut nodes = Vec::new();
        for i in 0..64i32 {
            if mask & (1u64 << i) != 0 {
                nodes.push(i.cast_unsigned());
            }
        }
        nodes
    }
}

// ============================================================================
// NumaNode — NUMA 节点
// ============================================================================

/// NUMA 节点描述
#[derive(Debug)]
pub struct NumaNode {
    /// 节点 ID
    pub id: u32,
    /// 本节点的 CPU 列表
    pub cpus: Vec<u32>,
    /// 本地内存起始物理地址
    pub memory_start: u64,
    /// 本地内存大小 (字节)
    pub memory_size: u64,
    /// 已分配页数
    pub allocated_pages: AtomicU64,
    /// 空闲页数
    pub free_pages: AtomicU64,
}

impl NumaNode {
    /// 以节点 ID 构造空节点 (CPU 列表与内存区间待后续填充)
    #[must_use]
    pub fn new(id: u32) -> Self {
        Self {
            id,
            cpus: Vec::new(),
            memory_start: 0,
            memory_size: 0,
            allocated_pages: AtomicU64::new(0),
            free_pages: AtomicU64::new(0),
        }
    }

    /// 判断本节点是否包含指定 CPU
    pub fn contains_cpu(&self, cpu_id: u32) -> bool {
        self.cpus.contains(&cpu_id)
    }

    /// 计算空闲页占比 (百分比); 未设内存大小时返回 100
    pub fn free_ratio(&self) -> u32 {
        let total = self.memory_size / PAGE_SIZE;
        if total == 0 {
            return 100;
        }
        let free = self.free_pages.load(Ordering::Acquire);
        crate::privileged::glue::low_u32_from_u64(free * 100 / total)
    }
}

// ============================================================================
// NumaTopology — 全局拓扑
// ============================================================================

/// NUMA 拓扑管理器
pub struct NumaTopology {
    nodes: IrqSpinLock<Vec<Arc<NumaNode>>>,
    distance_matrix: IrqSpinLock<[[u8; MAX_NUMA_NODES]; MAX_NUMA_NODES]>,
    cpu_to_node: IrqSpinLock<Vec<u32>>,
    num_nodes: AtomicU32,
    initialized: AtomicBool,
}

impl Default for NumaTopology {
    fn default() -> Self {
        Self::new()
    }
}

impl NumaTopology {
    /// 构造空拓扑 (常量上下文可用, 供静态实例初始化)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            nodes: IrqSpinLock::new(Vec::new()),
            distance_matrix: IrqSpinLock::new([[0u8; MAX_NUMA_NODES]; MAX_NUMA_NODES]),
            cpu_to_node: IrqSpinLock::new(Vec::new()),
            num_nodes: AtomicU32::new(0),
            initialized: AtomicBool::new(false),
        }
    }

    /// 用单节点拓扑初始化 (UMA 回退)
    pub fn init_uma(&self, total_memory: u64, num_cpus: u32) {
        let mut nodes = self.nodes.lock();
        let mut cpu_map = self.cpu_to_node.lock();

        let mut uma_node = NumaNode::new(0);
        uma_node.memory_start = 0;
        uma_node.memory_size = total_memory;
        uma_node
            .free_pages
            .store(total_memory / PAGE_SIZE, Ordering::Release);

        for cpu in 0..num_cpus {
            uma_node.cpus.push(cpu);
            cpu_map.push(0);
        }

        nodes.push(Arc::new(uma_node));

        self.distance_matrix.lock()[0][0] = LOCAL_DISTANCE;

        self.num_nodes.store(1, Ordering::Release);
        self.initialized.store(true, Ordering::Release);

        // 日志: 使用 safe API
        let msg = alloc::format!(
            "[NUMA] UMA topology: 1 node, {} CPUs, {} MB\n",
            num_cpus,
            total_memory / (1024 * 1024)
        );
        crate::privileged::klog::serial_write_bytes(msg.as_bytes());
    }

    /// 添加 NUMA 节点 (用于 ACPI SRAT 解析)
    pub fn add_node(&self, node: NumaNode) {
        let id = node.id as usize;
        if id >= MAX_NUMA_NODES {
            return;
        }
        let mut nodes = self.nodes.lock();
        let mut cpu_map = self.cpu_to_node.lock();

        for &cpu in &node.cpus {
            if (cpu as usize) >= cpu_map.len() {
                cpu_map.resize(cpu as usize + 1, 0);
            }
            cpu_map[cpu as usize] = node.id;
        }

        nodes.push(Arc::new(node));
        self.num_nodes.store(
            crate::privileged::glue::low_u32_from_usize(nodes.len()),
            Ordering::Release,
        );
    }

    /// 设置距离矩阵条目
    pub fn set_distance(&self, from: usize, to: usize, distance: u8) {
        if from < MAX_NUMA_NODES && to < MAX_NUMA_NODES {
            self.distance_matrix.lock()[from][to] = distance;
        }
    }

    /// 获取两个节点间的距离
    pub fn distance(&self, from: u32, to: u32) -> u8 {
        let f = from as usize;
        let t = to as usize;
        if f < MAX_NUMA_NODES && t < MAX_NUMA_NODES {
            let d = self.distance_matrix.lock()[f][t];
            if d > 0 {
                return d;
            }
        }
        if from == to {
            LOCAL_DISTANCE
        } else {
            REMOTE_DISTANCE
        }
    }

    /// 获取 CPU 所在的 NUMA 节点
    pub fn cpu_to_node(&self, cpu_id: u32) -> u32 {
        let cpu_map = self.cpu_to_node.lock();
        cpu_map.get(cpu_id as usize).copied().unwrap_or(0)
    }

    /// 获取指定节点
    pub fn get_node(&self, node_id: u32) -> Option<Arc<NumaNode>> {
        let nodes = self.nodes.lock();
        nodes.iter().find(|n| n.id == node_id).map(Arc::clone)
    }

    /// 当前已登记的 NUMA 节点数
    pub fn num_nodes(&self) -> u32 {
        self.num_nodes.load(Ordering::Acquire)
    }

    /// 拓扑是否已完成初始化
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::Acquire)
    }

    /// 返回全部节点的快照 (克隆 Arc 列表)
    pub fn all_nodes(&self) -> Vec<Arc<NumaNode>> {
        self.nodes.lock().clone()
    }

    /// 选择最佳分配节点 — 按策略把当前 CPU 映射到目标节点
    ///
    /// P-09.4 起有生产调用方: `functions::mm::memory_pressure::PressureAwareAllocPolicy`
    /// 的 `select_numa_node` 在 PMM `alloc_pages` 的分配决策前调用本函数; 单节点/未初始化
    /// 拓扑由调用方直接返回 `None`, 不进入本函数. 节点内的按节点空闲链表分配 (per-node
    /// PMM 分区) 尚未实装, 故本函数当前只决定 `AllocContext::preferred_node`, 不改变页框
    /// 实际取自哪一分区.
    pub fn best_alloc_node(&self, policy: &NumaMempolicy, current_cpu: u32) -> u32 {
        let current_node = self.cpu_to_node(current_cpu);

        policy.preferred_node(current_node)
    }

    /// 查找距离最近且有空闲内存的节点
    pub fn nearest_free_node(&self, from_node: u32) -> Option<u32> {
        let nodes = self.nodes.lock();
        if nodes.is_empty() {
            return None;
        }

        let mut sorted: Vec<(u8, u32)> = nodes
            .iter()
            .map(|n| (self.distance(from_node, n.id), n.id))
            .collect();
        sorted.sort_by_key(|(d, _)| *d);

        for (_, node_id) in sorted {
            if let Some(node) = nodes.iter().find(|n| n.id == node_id)
                && node.free_pages.load(Ordering::Acquire) > 0
            {
                return Some(node_id);
            }
        }
        None
    }
}

// ============================================================================
// 全局拓扑实例
// ============================================================================

/// 全局 NUMA 拓扑
static NUMA_TOPOLOGY: NumaTopology = NumaTopology::new();

/// 初始化 NUMA 子系统 (UMA 回退)
pub fn numa_init(total_memory: u64, num_cpus: u32) {
    if NUMA_TOPOLOGY.is_initialized() {
        return;
    }
    NUMA_TOPOLOGY.init_uma(total_memory, num_cpus);
}

/// 获取全局 NUMA 拓扑引用
#[must_use]
pub fn numa_topology() -> &'static NumaTopology {
    &NUMA_TOPOLOGY
}

/// 内核默认 NUMA 分配策略 — 无任务级 `set_mempolicy` 时的节点选择依据
///
/// 语义等价 Linux 系统默认 `MPOL_DEFAULT`: 从当前 CPU 所在节点分配. 本实例只读,
/// 不承载运行期写入 (任务级策略仍由 `Process::numa_policy` 持有); 分配路径经
/// `best_alloc_node` 消费, 单节点拓扑下由调用方短路, 不会进入本策略.
static DEFAULT_ALLOC_POLICY: NumaMempolicy = NumaMempolicy::new();

/// 获取内核默认分配策略 (只读)
///
/// 供 `functions::mm::memory_pressure` 的 `select_numa_node` 在 PMM 分配决策前
/// 调用 `NumaTopology::best_alloc_node`; 节点选择的策略来源与状态归属留在
/// privileged (DECISION-J), functions 只读消费.
#[must_use]
pub fn default_alloc_policy() -> &'static NumaMempolicy {
    &DEFAULT_ALLOC_POLICY
}

/// NUMA 是否已初始化
pub fn numa_is_initialized() -> bool {
    NUMA_TOPOLOGY.is_initialized()
}

// ============================================================================
// 系统调用
// ============================================================================

/// `sys_get_mempolicy` — 读取 NUMA 内存策略
///
/// Linux ABI: `get_mempolicy(int *mode, unsigned long *nodemask, unsigned long maxnode,
/// void *addr, unsigned long flags)`. 支持三种形态:
///
/// - `flags = 0`: 进程级策略 (`set_mempolicy` 写入的那份)
/// - `MPOL_F_ADDR`: `addr` 所在 VMA 的 VMA 级策略, 缺省回退进程级
/// - `MPOL_F_MEMS_ALLOWED`: 只写回允许节点集 (`mode` 可为 NULL)
///
/// `mode` / `nodemask` 任一可为 NULL, 非 NULL 才写回; `mode` 按 Linux `int` 写 4 字节.
/// `nodemask` 非 NULL 时要求 `maxnode > 0` (不接受"非空指针但 0 容量"的模糊形态).
///
/// SIMPLIFIED: `MPOL_F_NODE` 需要"页所在节点 / 交织游标"语义, 依赖 N-3 的分配面,
/// 当前返 `ENOSYS` (DECISION-N03 fail-closed, 不假装成功); 影响面: libnuma 的
/// `numa_node_of_cpu` 走 `getcpu` 不受影响, 仅"按地址查页节点"的高级用法不可用;
/// 何时需扩展: N-3 落地后按页表反查节点实现.
#[must_use]
pub fn sys_get_mempolicy(
    mode_ptr: u64,
    nodemask_ptr: u64,
    maxnode: u64,
    addr: u64,
    flags: u64,
) -> i64 {
    use crate::privileged::syscall::Errno;

    let flags = crate::privileged::glue::low_u32_from_u64(flags);
    if flags & !(MPOL_F_NODE | MPOL_F_ADDR | MPOL_F_MEMS_ALLOWED) != 0 {
        return Errno::Einval.as_ret();
    }
    if flags & MPOL_F_NODE != 0 {
        return Errno::Enosys.as_ret();
    }

    if flags & MPOL_F_MEMS_ALLOWED != 0 {
        if nodemask_ptr == 0 || maxnode == 0 {
            return Errno::Einval.as_ret();
        }
        return if write_nodemask_to_user(nodemask_ptr, allowed_nodemask(), maxnode) {
            0
        } else {
            Errno::Efault.as_ret()
        };
    }

    let policy = if flags & MPOL_F_ADDR != 0 {
        if addr == 0 {
            return Errno::Einval.as_ret();
        }
        match effective_policy_for(crate::privileged::glue::usize_from_u64(addr)) {
            Some(p) => p,
            None => return Errno::Einval.as_ret(),
        }
    } else {
        let pid = crate::privileged::proc::process_get_current_pid();
        let result = crate::privileged::proc::PROCESS_TABLE.with_process(pid, |p| {
            let policy = p.numa_policy.lock();
            NumaRangePolicy {
                mode: *policy.mode.lock(),
                nodemask: *policy.nodemask.lock(),
            }
        });
        match result {
            Some(p) => p,
            None => return Errno::Esrch.as_ret(),
        }
    };

    if nodemask_ptr != 0 {
        if maxnode == 0 {
            return Errno::Einval.as_ret();
        }
        if !write_nodemask_to_user(nodemask_ptr, policy.nodemask, maxnode) {
            return Errno::Efault.as_ret();
        }
    }
    if mode_ptr != 0
        && !crate::privileged::syscall::api::write_struct_to_user(
            mode_ptr,
            &policy.mode.to_linux_mode(),
        )
    {
        return Errno::Efault.as_ret();
    }
    0
}

/// `sys_set_mempolicy` — 设置进程级 NUMA 内存策略
///
/// Linux ABI: `set_mempolicy(int mode, const unsigned long *nodemask, unsigned long maxnode)`.
///
/// - `MPOL_DEFAULT`: 忽略 `nodemask` / `maxnode` (Linux 语义)
/// - `nodemask == NULL` 或 `maxnode == 0`: 按空掩码处理 (对齐 Linux `get_nodes`)
/// - 掩码只含在线节点 (`nodemask_is_valid`)
/// - `Bind` / `Interleave` 要求掩码非零 (Linux: 空集合 EINVAL); `Preferred` 允许空掩码 = 本地节点
///
/// `mode` 经 [`NumaPolicy::from_linux_mode`] 解码 (Linux `MPOL_*` 与枚举判别值编码不同),
/// 非法模式返 `EINVAL`, 不做"未知值回退 Default"的静默降级.
#[must_use]
pub fn sys_set_mempolicy(mode: u64, nodemask_ptr: u64, maxnode: u64) -> i64 {
    use crate::privileged::syscall::Errno;

    let Some(policy_mode) =
        NumaPolicy::from_linux_mode(crate::privileged::glue::low_u32_from_u64(mode))
    else {
        return Errno::Einval.as_ret();
    };

    let mask = if policy_mode == NumaPolicy::Default || nodemask_ptr == 0 || maxnode == 0 {
        0
    } else {
        let Some(raw) = read_nodemask_from_user(nodemask_ptr, maxnode) else {
            return Errno::Efault.as_ret();
        };
        // 按 maxnode 位宽读取后仍截断: 用户缓冲区末字节可能带出 maxnode 之外的高位
        truncate_nodemask(raw, maxnode)
    };

    if policy_mode != NumaPolicy::Default {
        if !nodemask_is_valid(mask) {
            return Errno::Einval.as_ret();
        }
        if mask == 0 && matches!(policy_mode, NumaPolicy::Bind | NumaPolicy::Interleave) {
            return Errno::Einval.as_ret();
        }
    }

    let pid = crate::privileged::proc::process_get_current_pid();
    let result = crate::privileged::proc::PROCESS_TABLE.with_process(pid, |p| {
        let policy = p.numa_policy.lock();
        *policy.mode.lock() = policy_mode;
        *policy.nodemask.lock() = mask;
        policy.interleave_next.store(0, Ordering::Relaxed);
    });

    match result {
        Some(()) => 0,
        None => Errno::Esrch.as_ret(),
    }
}

/// `sys_migrate_pages` — 将进程页面迁移到目标节点
///
/// Linux ABI: `migrate_pages(pid, maxnode, old_nodes, new_nodes)` — 四参依次为
/// 目标进程 pid / 掩码容量 / 旧节点集 / 新节点集.
///
/// SIMPLIFIED: 页迁移机制 (rmap 反查 + 页表改写 + TLB 失效) 未实装, 按
/// DECISION-N03 fail-closed 返 `ENOSYS`; 影响面: `numactl --migrate` /
/// `numa_migrate_pages` 明确失败, 不再"假装成功"返回 0; 何时需扩展: N-4 落地.
#[must_use]
pub fn sys_migrate_pages(_pid: u64, _maxnode: u64, _old_nodes: u64, _new_nodes: u64) -> i64 {
    crate::privileged::syscall::Errno::Enosys.as_ret()
}

/// `sys_getcpu` — 获取当前 CPU 和 NUMA 节点
///
/// Linux ABI：`getcpu(unsigned *cpu, unsigned *node, struct getcpu_cache *tcache)`。
/// `cpu`/`node` 任一可为 NULL；非空时写回 32 位值。`tcache` 当前不消费（glibc
/// fallback 传 NULL），仅做可访问性检查，避免把坏指针静默吞掉。
#[must_use]
pub fn sys_getcpu(cpu_ptr: u64, node_ptr: u64, tcache_ptr: u64) -> i64 {
    let cpu = crate::privileged::smp::current_cpu_index();
    let node = if numa_is_initialized() {
        numa_topology().cpu_to_node(cpu)
    } else {
        0
    };
    if cpu_ptr != 0 && !crate::privileged::syscall::api::write_struct_to_user(cpu_ptr, &cpu) {
        return crate::privileged::syscall::Errno::Efault.as_ret();
    }
    if node_ptr != 0 && !crate::privileged::syscall::api::write_struct_to_user(node_ptr, &node) {
        return crate::privileged::syscall::Errno::Efault.as_ret();
    }
    if tcache_ptr != 0 && !crate::privileged::syscall::api::validate_user_buf(tcache_ptr, 8) {
        return crate::privileged::syscall::Errno::Efault.as_ret();
    }
    0
}

/// 两级 NUMA 策略查询: `addr` 所在 VMA 的 VMA 级策略优先, 回退进程级策略
///
/// SIMPLIFIED: 分配路径目前只消费**内核默认策略** (`best_alloc_node` +
/// `default_alloc_policy`, P-09.4), 本函数代表的任务级 (`set_mempolicy`) / VMA 级
/// (`mbind`) 策略尚未被分配决策消费. 阻塞项: PMM 为单一全局 buddy (无 per-node 分区),
/// 且分配上下文不能安全取 `PROCESS_TABLE`/mm 锁 (分配可在任意持锁点发生).
/// 影响面: 任务级与 VMA 级策略当前只可查询 (`sys_get_mempolicy` 的 `MPOL_F_ADDR` 与
/// `flags = 0` 两形态 / 本函数), 不改变取页节点.
/// 何时需扩展: PMM 引入 per-node 分区, 且进程级节点提示改为无锁缓存 (`Process` 内原子字段)
/// 后, 由 `alloc_trait` 的 `select_numa_node` 消费本函数.
pub fn effective_policy_for(addr: usize) -> Option<NumaRangePolicy> {
    if let Some(mm) = crate::privileged::mm::vma_get_current_mm()
        && let Some(p) = mm.numa_policy_at(addr)
    {
        return Some(p);
    }

    let pid = crate::privileged::proc::process_get_current_pid();
    crate::privileged::proc::PROCESS_TABLE.with_process(pid, |p| {
        let policy = p.numa_policy.lock();
        NumaRangePolicy {
            mode: *policy.mode.lock(),
            nodemask: *policy.nodemask.lock(),
        }
    })
}

// ============================================================================
// 单元测试 (N-0 ABI 对齐)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::boxed::Box;

    /// `Errno` 别名: 用限定路径 —— 测试模块不引入新的 `use` 声明边 (F3 口径:
    /// 边 = 声明级 `use`; 同模块限定调用不成边).
    type Errno = crate::privileged::syscall::Errno;

    /// 当前调度进程的恢复守卫: 断言失败时也把 `Scheduler` 恢复到测试前状态.
    ///
    /// 只有 `mempolicy_abi_roundtrip` 一个用例改调度器 / `PROCESS_TABLE`,
    /// 故无需跨用例串行化 (本 crate 的 host 用例不读这两个全局).
    struct CurrentGuard(Option<u32>);

    impl CurrentGuard {
        fn set(pid: u32) -> Self {
            let scheduler = crate::privileged::proc::scheduler::Scheduler::current();
            crate::privileged::proc::scheduler::Scheduler::set_current(pid);
            Self(scheduler)
        }
    }

    impl Drop for CurrentGuard {
        fn drop(&mut self) {
            crate::privileged::proc::scheduler::Scheduler::set_current(self.0.unwrap_or(0));
        }
    }

    /// 测试进程句柄: 真实 `Process::new` 插入全局表, Drop 时回收.
    struct TestProc(u32);

    impl TestProc {
        fn new(name: &str) -> Self {
            let table = &crate::privileged::proc::PROCESS_TABLE;
            let pid = table
                .allocate_pid()
                .expect("PROCESS_TABLE.allocate_pid 失败");
            let proc = Box::new(crate::privileged::proc::Process::new(pid, name, None));
            assert!(table.insert(Box::into_raw(proc)), "测试进程插入失败");
            Self(pid)
        }
    }

    impl Drop for TestProc {
        fn drop(&mut self) {
            crate::privileged::proc::PROCESS_TABLE.remove_and_free(self.0);
        }
    }

    /// host 侧"用户缓冲": 堆地址低于 `USER_ADDR_MAX`, 且 host-test 的 usercopy
    /// 就是宿主 memcpy, 可直接读写.
    fn user_word(value: u64) -> Box<u64> {
        Box::new(value)
    }

    fn user_ptr(word: &u64) -> u64 {
        core::ptr::from_ref(word) as u64
    }

    #[test]
    fn linux_mode_encoding_roundtrips() {
        for (policy, mode) in [
            (NumaPolicy::Default, MPOL_DEFAULT),
            (NumaPolicy::Preferred, MPOL_PREFERRED),
            (NumaPolicy::Bind, MPOL_BIND),
            (NumaPolicy::Interleave, MPOL_INTERLEAVE),
        ] {
            assert_eq!(policy.to_linux_mode(), mode, "编码必须回到 Linux 模式值");
            assert_eq!(
                NumaPolicy::from_linux_mode(mode),
                Some(policy),
                "解码必须得到同一策略"
            );
        }
        // 负控制: 旧 `from_u8` 把 MPOL_PREFERRED(1) 解成 Bind, 且未知值静默回退 Default.
        assert_eq!(
            NumaPolicy::from_linux_mode(4),
            None,
            "越界模式必须拒绝, 不得回退 Default"
        );
    }

    #[test]
    fn nodemask_truncation_and_validity() {
        assert_eq!(
            truncate_nodemask(0xFFFF, 3),
            0x7,
            "超出 maxnode 的位必须丢弃"
        );
        assert_eq!(truncate_nodemask(0xFFFF, 64), 0xFFFF);
        assert!(nodemask_is_valid(0b1), "node 0 恒存在");
        assert!(!nodemask_is_valid(0b10), "单节点拓扑上 node 1 不存在");
        assert!(!nodemask_is_valid(1 << 63), "高位节点必须拒绝");
    }

    #[test]
    fn unimplemented_capabilities_fail_closed() {
        assert_eq!(
            sys_migrate_pages(0, 64, 0, 0),
            Errno::Enosys.as_ret(),
            "页迁移未实装必须 ENOSYS, 不得假装成功"
        );
        assert_eq!(
            sys_get_mempolicy(0, 0, 0, 0, u64::from(MPOL_F_NODE)),
            Errno::Enosys.as_ret(),
            "MPOL_F_NODE 未实装必须 ENOSYS"
        );
        assert_eq!(
            sys_get_mempolicy(0, 0, 0, 0, 8),
            Errno::Einval.as_ret(),
            "未知 flags 位必须 EINVAL"
        );
    }

    #[test]
    fn set_mempolicy_rejects_bad_arguments() {
        // 越界模式 (Linux 只有 0..=3)
        assert_eq!(
            sys_set_mempolicy(4, 0, 0),
            Errno::Einval.as_ret(),
            "越界 mode 必须 EINVAL"
        );
        // Bind 空集合 (NULL 指针 / 零容量 / 零掩码) 一律 EINVAL
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_BIND), 0, 64),
            Errno::Einval.as_ret()
        );
        let empty = user_word(0);
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_BIND), user_ptr(&empty), 0),
            Errno::Einval.as_ret()
        );
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_BIND), user_ptr(&empty), 64),
            Errno::Einval.as_ret()
        );
        // 越界指针 → EFAULT
        assert_eq!(
            sys_set_mempolicy(
                u64::from(MPOL_PREFERRED),
                crate::privileged::constants::limits::USER_ADDR_MAX,
                64
            ),
            Errno::Efault.as_ret()
        );
        // 掩码含不存在节点 → EINVAL
        let absent = user_word(0b10);
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_PREFERRED), user_ptr(&absent), 64),
            Errno::Einval.as_ret()
        );
    }

    /// 进程级策略的完整往返 + 无当前进程的 ESRCH 负控制.
    ///
    /// 本用例是唯一改 `Scheduler::current` / `PROCESS_TABLE` 的 host 用例
    /// (本 crate 其余 host 用例不读这两个全局), 故无需额外串行化锁.
    #[test]
    fn mempolicy_abi_roundtrip() {
        // 1. 无当前调度进程: pid 取 0, 表中无 0 号进程 → ESRCH.
        crate::privileged::proc::scheduler::Scheduler::set_current(0);
        assert_eq!(
            sys_get_mempolicy(0, 0, 0, 0, 0),
            Errno::Esrch.as_ret(),
            "无当前进程必须 ESRCH"
        );
        // Preferred 空掩码合法 (本地节点): 参数面已通过, 只差进程上下文.
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_PREFERRED), 0, 0),
            Errno::Esrch.as_ret(),
            "Preferred 空掩码不得报 EINVAL"
        );

        // 2. 有当前进程: 写入 / 读回 / 允许集 / 清回默认.
        let proc = TestProc::new("numa-mempolicy-roundtrip");
        let _guard = CurrentGuard::set(proc.0);

        let mask = user_word(0b1);
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_BIND), user_ptr(&mask), 64),
            0,
            "Bind node0 必须成功"
        );

        let mode_out = user_word(u64::MAX);
        let mask_out = user_word(u64::MAX);
        assert_eq!(
            sys_get_mempolicy(user_ptr(&mode_out), user_ptr(&mask_out), 64, 0, 0),
            0,
            "进程级读取必须成功"
        );
        assert_eq!(
            *mode_out & 0xFFFF_FFFF,
            u64::from(MPOL_BIND),
            "读回值必须是 Linux 模式值 (2), 不是枚举判别值 (1)"
        );
        assert_eq!(
            *mode_out >> 32,
            0xFFFF_FFFF,
            "mode 只写 4 字节 (Linux int), 不得覆盖高 4 字节"
        );
        assert_eq!(*mask_out, 0b1, "掩码必须原样读回");

        // 负控制: MPOL_PREFERRED(1) 必须解成 Preferred. 旧 `from_u8` 会把 1 解成
        // Bind (枚举判别值 Bind = 1), 即使读回修好也会读到 MPOL_BIND(2).
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_PREFERRED), user_ptr(&mask), 64),
            0,
            "Preferred node0 必须成功"
        );
        assert_eq!(
            sys_get_mempolicy(user_ptr(&mode_out), 0, 0, 0, 0),
            0,
            "Preferred 读回必须成功"
        );
        assert_eq!(
            *mode_out & 0xFFFF_FFFF,
            u64::from(MPOL_PREFERRED),
            "MPOL_PREFERRED(1) 必须解为 Preferred, 不得错位成 Bind"
        );

        // MPOL_F_MEMS_ALLOWED: 只写允许节点集, mode 指针保持不动
        let allowed = user_word(0);
        let untouched_mode = user_word(0xAA);
        assert_eq!(
            sys_get_mempolicy(
                user_ptr(&untouched_mode),
                user_ptr(&allowed),
                64,
                0,
                u64::from(MPOL_F_MEMS_ALLOWED)
            ),
            0,
            "MEMS_ALLOWED 查询必须成功"
        );
        assert_eq!(*allowed, 0b1, "允许节点集 = 已登记节点");
        assert_eq!(*untouched_mode, 0xAA, "MEMS_ALLOWED 不得写 mode");

        // DEFAULT 忽略掩码 (含非法节点位), 并把策略清回默认
        assert_eq!(
            sys_set_mempolicy(u64::from(MPOL_DEFAULT), user_ptr(&mask), 64),
            0,
            "DEFAULT 必须忽略掩码"
        );
        assert_eq!(
            sys_get_mempolicy(user_ptr(&mode_out), 0, 0, 0, 0),
            0,
            "nodemask 为 NULL 时只写 mode"
        );
        assert_eq!(
            *mode_out & 0xFFFF_FFFF,
            u64::from(MPOL_DEFAULT),
            "策略必须回到 DEFAULT"
        );
    }
}
