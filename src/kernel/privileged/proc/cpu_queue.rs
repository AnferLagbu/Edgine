//! Per-CPU `RunQueue` — SMP 调度基础
//!
//! 在现有全局 MLFQ 之上添加 per-CPU 状态追踪：
//! - 每个 CPU 跟踪自己的 `current` PID
//! - per-CPU `need_reschedule` 标志
//! - 跨 CPU 重新调度 IPI (通过 `SOftirq::Sched`)
//!
//! 对外入口一律是 safe Rust 函数 (`init_cpu_queue` / `resched_cpu` /
//! `mark_resched_pending_local` / `run_pending_resched`); 早期的 `cpq_init` /
//! `cpq_resched_cpu` 两个 `extern "C"` 薄包裹属死 FFI, 已按 §5 F9 删除.
//!
//! ## 架构
//!
//! ```text
//! CPU 0                     CPU 1
//! schedule()               schedule()
//!   ├─ CpuQueue`[0]`          ├─ CpuQueue`[1]`
//!   │  current/need_resched  │  current/need_resched
//!   └─ SCHEDULER (global)   └─ SCHEDULER (global)
//!                                ↑
//!                          resched_ipi() → raise_softirq(Sched)
//! ```

#![deny(missing_docs)]

use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, Ordering};

use super::types::Pid;
use crate::privileged::racy_cell::RacyCell;

/// 单 CPU 运行队列状态 — 记录当前运行 pid、重调度请求、idle 任务 pid 与上线状态。
pub struct CpuQueue {
    /// 当前运行任务 PID (0 表示无任务)
    pub current: AtomicU32,
    /// 本核挂起重调度标志
    pub need_reschedule: AtomicBool,
    /// 本核 idle 任务 PID
    pub idle_pid: AtomicU32,
    /// 本核是否已上线
    pub online: AtomicBool,
}

// 所有字段 (AtomicU32, AtomicBool) 自动实现 Send + Sync.

impl Default for CpuQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl CpuQueue {
    /// 构造全零队列状态 (常量上下文可用, 供静态实例落 `.bss`)
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: AtomicU32::new(0),
            need_reschedule: AtomicBool::new(false),
            idle_pid: AtomicU32::new(0),
            online: AtomicBool::new(false),
        }
    }

    /// 读取当前运行任务 PID (0 视为无任务, 返回 None)
    #[inline]
    pub fn get_current(&self) -> Option<Pid> {
        let pid = self.current.load(Ordering::Acquire);
        if pid == 0 { None } else { Some(pid) }
    }

    /// 设置当前运行任务 PID
    #[inline]
    pub fn set_current(&self, pid: Pid) {
        self.current.store(pid, Ordering::Release);
    }

    /// 置位本核挂起重调度标志
    #[inline]
    pub fn set_need_reschedule(&self) {
        self.need_reschedule.store(true, Ordering::Release);
    }

    /// 取走并清空挂起重调度标志 (返回取走前的值)
    #[inline]
    pub fn take_need_reschedule(&self) -> bool {
        self.need_reschedule.swap(false, Ordering::AcqRel)
    }
}

/// 将 CPU 编号映射到 `CpuQueue` 槽位下标.
///
/// 槽位容量与 `MAX_CPUS` 一致; 取模仅为防御越界 (越界时退化为槽位别名而非 UB).
#[inline]
fn cpu_queue_slot(cpu_id: u32) -> usize {
    cpu_id as usize % crate::privileged::config::MAX_CPUS
}

/// BSP 的静态 `CpuQueue` 实例 (`CpuQueue::new()` 全零, 落 `.bss`).
static CPU_QUEUE_BSP: RacyCell<CpuQueue> = RacyCell::new(CpuQueue::new());

/// AP 的 `CpuQueue` 表 (按 `cpu_index` 索引, 槽位 0 保留给 BSP).
///
/// AP 的队列由 [`init_cpu_queue`] 在 AP 上线前按需从页池分配, 以**内核高半区
/// 直接映射别名**存放 —— aarch64 运行期 TTBR0 的每进程 EL1 视图刻意移除 DRAM
/// 块, 低半区物理地址在运行期并非有效可解引用地址, 故必须走高半区别名.
/// 槽位为 `null` 表示尚未分配.
static CPU_QUEUES: [AtomicPtr<CpuQueue>; crate::privileged::config::MAX_CPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; crate::privileged::config::MAX_CPUS];

/// 为指定 `cpu_id` 分配 `CpuQueue` (幂等). 槽位 0 为 BSP 静态实例.
///
/// 返回 `false` 表示页池分配失败.
fn cpu_queue_alloc(cpu_id: u32) -> bool {
    let idx = cpu_queue_slot(cpu_id);
    if idx == 0 {
        return true;
    }
    if !CPU_QUEUES[idx].load(Ordering::Acquire).is_null() {
        return true;
    }
    let Some(ptr) = crate::privileged::mm::alloc_zeroed_page_as::<CpuQueue>() else {
        return false;
    };
    // 页已整体清零, CpuQueue 全零即 CpuQueue::new() 语义, 无需再 write.
    CPU_QUEUES[idx].store(ptr, Ordering::Release);
    true
}

/// 获取指定 CPU 的 `CpuQueue` 引用.
///
/// # 不变量
///
/// 调用方保证目标槽位已分配 (启动时序: `init_cpu_queue` 早于该 CPU 使用队列).
/// 若槽位为 `null` (目标 `cpu_index` 尚未分配队列), 回退 BSP 以保证内存安全.
pub fn cpu_queue(cpu_id: u32) -> &'static CpuQueue {
    let idx = cpu_queue_slot(cpu_id);
    if idx == 0 {
        // SAFETY: CPU_QUEUE_BSP 为静态实例; 运行期经原子访问.
        return unsafe { CPU_QUEUE_BSP.get() };
    }
    let ptr = CPU_QUEUES[idx].load(Ordering::Acquire);
    if ptr.is_null() {
        // SAFETY: 回退 BSP 仅用于避免 null 解引用 (见 doc 的槽位未分配情形).
        return unsafe { CPU_QUEUE_BSP.get() };
    }
    // SAFETY: 指针由 cpu_queue_alloc 以 Release 发布, 指向页池分配且已清零的
    // CpuQueue; 高半区直接映射使其运行期可访问; 只读/原子访问.
    unsafe { &*ptr }
}

/// 获取当前 CPU 的 [`CpuQueue`] — 按本核 cpu id 索引, 槽位未分配时回退 BSP 队列。
#[must_use]
pub fn current_cpu_queue() -> &'static CpuQueue {
    let cpu_id = crate::privileged::smp::get_current_cpu();
    cpu_queue(cpu_id)
}

/// 初始化指定 CPU 的 `CpuQueue` (上线前一次性, 幂等).
///
/// 返回 `false` 表示页池分配失败 —— 此时直接返回, 绝不回退写 BSP 队列,
/// 由调用方放弃启动该 AP.
#[must_use]
pub fn init_cpu_queue(cpu_id: u32, idle_pid: Pid) -> bool {
    if !cpu_queue_alloc(cpu_id) {
        return false;
    }
    let q = cpu_queue(cpu_id);
    q.idle_pid.store(idle_pid, Ordering::Release);
    q.current.store(idle_pid, Ordering::Release);
    q.online.store(true, Ordering::Release);
    true
}

/// 向目标 CPU 发送重新调度 IPI
pub fn resched_cpu(target_cpu: u32) {
    let current = crate::privileged::smp::get_current_cpu();
    if target_cpu == current {
        current_cpu_queue().set_need_reschedule();
        return;
    }

    cpu_queue(target_cpu).set_need_reschedule();

    // 以逻辑索引为键发送重调度 IPI; 目标未登记时内部静默返回。
    crate::privileged::smp::send_reschedule_ipi(target_cpu);
}

/// 在本核登记一次延迟重调度: 只置本核 `CpuQueue.need_reschedule`, 实际
/// `schedule()` 交由中断退出路径的 [`run_pending_resched`] 执行.
///
/// 供中断上下文使用: 中断尚未 EOI 时应避免切换上下文 (会悬置本核 GIC/LAPIC
/// 运行优先级, 阻断后续中断); 且切换后中断栈上未返回的代码不会继续执行,
/// 故不能经由 softirq handler 承担切换 (见 `run_pending_resched` 文档).
pub fn mark_resched_pending_local() {
    current_cpu_queue().set_need_reschedule();
}

/// 中断退出路径的统一调度点 —— 在 `do_softirq()` 返回之后 (EOI 已发) 调用.
///
/// 本核确有挂起重调度时执行 `schedule()`.
///
/// 为什么不在 softirq handler 内调度: `do_softirq()` 以 per-CPU `running`
/// 标志防止重入, 该标志在其主循环结束后才复位; 若 handler 内 `schedule()`
/// 发生上下文切换, 本核将永远停在被切出的任务上, `running` 不复位 ⇒ 此后
/// 本核所有 `do_softirq()` 直接返回, 重调度路径彻底失效 (ISSUE-RT-004 的
/// 直接成因). 故调度点必须在 `do_softirq()` 完整返回之后.
///
/// 根治不变量: 仍处于任何 IRQ 嵌套内 (例如 `do_softirq()` 开中断期间的内层
/// IRQ) 时不消费挂起标志, 留给最外层 IRQ 包装在 `irq_exit()` 之后调用本函数
/// 时执行; 任务切换因此绝不携带未配对的 `IRQ_DEPTH`.
pub fn run_pending_resched() {
    if crate::privileged::sync::in_irq_context() {
        return;
    }
    if current_cpu_queue().take_need_reschedule() {
        super::scheduler::Scheduler::schedule();
    }
}

/// IPI 重新调度入口 (由 IPI handler 调用，在目标 CPU 上执行): 登记本核挂起
/// 重调度, 由调用方在 EOI 之后经 [`run_pending_resched`] 执行切换.
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn resched_ipi_handler() {
    mark_resched_pending_local();
}
