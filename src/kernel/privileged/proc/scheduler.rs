//! # Framekernel 调度器
//!
//! ## 调度策略 (I-35: MLFQ 与 EEVDF 二选一)
//!
//! Framekernel 采用三类调度器并存的分层架构, **没有冗余**:
//!
//! | 策略 | `SchedPolicy` | 实现 | 适用进程 |
//! |------|-------------|------|----------|
//! | DL   | `Deadline`  | Earliest-Deadline-First (EDF) + CBS | `SCHED_DEADLINE` 实时 |
//! | RT   | `Fifo`/`Rr` | 固定优先级 FIFO + 时间片 RR       | `SCHED_FIFO/RR` 实时 |
//! | EEVDF  | `Normal`    | vruntime 红黑树 (Linux EEVDF 风格)  | `SCHED_NORMAL` 普通进程 |
//!
//! **MLFQ 已退役**: 历史上 MLFQ 的多级反馈队列 (level 0..3 + 时间片 `[10,20,40,80]` ms)
//! 已完全被 EEVDF 取代 (注释中保留 "preserved from MLFQ" 仅为历史可追溯性).
//! `add_to_run_queue` 路径已重定向到 `eevdf_enqueue`; `boost_priority` 死代码已删除.
//! EEVDF 的反饥饿不靠周期性 boost, 而靠 `EevdfRunQueue` 的**单调 vruntime 下界**
//! 随时基运行任务推进 (DECISION-099; 旧 `boost_all_vruntime` 因折叠相对次序
//! 且与任务自身 vruntime 分域, 已删除).
//!
//! ## 调度决策链
//!
//! `schedule()` 严格按 DL → RT → EEVDF 顺序回退, 每个层级内部找不到可运行任务时
//! 立即降级到下一层级, 与 Linux `pick_next_task` 行为一致.

#![deny(missing_docs)]

use crate::privileged::sync::{IrqSpinLock as Mutex, OnceLock};
use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use super::eevdf::{
    DL_MAX_UTILIZATION_PCT, DeadlineParams, DlRunQueue, EevdfObsSnapshot, EevdfRunQueue,
    EevdfTaskView, LOAD_BALANCE_THRESHOLD, PlacementKind, PlacementLedger, PlacementPlan,
    calc_vruntime_delta_virt, clamp_requested_slice, effective_slice_real, is_eligible,
    nice_to_weight, plan_placement, rebase_cross_cpu_vruntime, slice_virt_of, virtual_deadline,
};
use super::process::{MIGRATE_PENDING, NO_RQ_CPU, PROCESS_TABLE, Process};
use super::types::{BlockReason, Pid, ProcessContext, ProcessId, ProcessPriority, ProcessState};

/// 跨核落点换算所需的快照参数（避免唤醒热路径额外查进程表或远端锁）.
#[derive(Clone, Copy)]
struct PlacementRebase {
    kind: PlacementKind,
    dst_cpu: u32,
    source_cpu: u32,
    source_avg: u64,
    raw_vr: u64,
    task_slice_virt: u64,
    on_cpu: bool,
    owner_landing: bool,
}

/// 落点入树后的统一回写载荷（IC1 落点/切片/时基核/时基 V 快照）.
#[derive(Clone, Copy)]
struct PlacementWriteback {
    pid: Pid,
    placed: u64,
    new_vd: u64,
    plan: PlacementPlan,
    is_wake: bool,
    wake_ns: u64,
    dst_cpu: u32,
    placed_avg: u64,
}

/// 搬定准入与记账快照（持 rq 锁下一次读齐, 决策中途不再查进程表）.
struct PlacementSnapshot {
    state: ProcessState,
    exiting: bool,
    vr: u64,
    weight: u64,
    on_rq: bool,
    on_cpu: bool,
    slice_left: u64,
    vd: u64,
    requested_raw: u64,
    last_cpu: u32,
    last_avg: u64,
    task_slice_virt: u64,
}

// === E2: unsafe 集中化 — 裸子模块 ===
//
// FFI 调用与每 CPU 指针解引用无法在 safe Rust 中表达,
// 在此集中封装.
pub(crate) mod raw {
    /// 更新每 CPU 的 `current_process_ptr`, 供汇编入口路径使用.
    ///
    /// # Safety
    /// - `ptr` 必须是合法的 `*const Process` 或 0
    #[inline]
    pub unsafe fn update_current_process_ptr(ptr: u64) {
        unsafe {
            // SAFETY: update_current_process_ptr 由调度器汇编路径提供, 供中断/上下文切换调用
            unsafe extern "C" {
                fn update_current_process_ptr(ptr: u64);
            }
            update_current_process_ptr(ptr);
        }
    }
}

use raw::update_current_process_ptr;

macro_rules! klog_sched_warn {
    ($($arg:tt)*) => {
        $crate::klog_warn!(Process, $($arg)*)
    };
}

const RT_PRIORITY_MAX: u8 = 99;
const RT_TIME_SLICE: u64 = 5;
const RT_FIFO_WATCHDOG: u64 = 500;

/// kswapd softirq 唤醒周期 (ticks). 100 ticks @ 1kHz timer = 100ms.
/// B3 完整实现: 周期触发 kswapd, 软中断上下文回收不活跃页面.
const KSWAPD_TICK_INTERVAL: u64 = 100;

/// hotplug softirq 唤醒周期 (ticks). 100 ticks @ 1kHz timer = 100ms.
/// 周期触发热插拔槽位轮询 (softirq 上下文读取 `PCIe` Slot Status).
/// 非热插拔场景下 poll 无任何 PCI 配置空间访问, 开销可忽略.
const HOTPLUG_TICK_INTERVAL: u64 = 100;

/// 周期负载均衡触发窗口 (ticks). 64 ticks @ 1kHz timer = 64ms.
///
/// 每窗口只允许一个核发起一轮 —— `load_balance` 是 pull 型 (从最忙核偷到自己核),
/// 各核同窗各自发起即双向互偷 (见 [`LAST_BALANCE_TICK`]).
const BALANCE_TICK_INTERVAL: u64 = 64;

/// L-2 重新投入诊断的**单站点**打印上限.
///
/// 症状形态是同一 TCB 每秒重复成百上千次, 逐次打印会把串口写成瓶颈并反过来改变
/// 时序; 每个装点站点各自消费一份预算, 前若干行足够定性, 余量不再输出.
const REDISPATCH_PRINT_BUDGET: u64 = 8;

/// 僵尸回收周期 (ticks). 1000 ticks @ 1kHz timer = 1s.
///
/// 同样每窗口只允许一个核执行: 回收路径末端是 `remove_and_free`, 两核同窗对同一
/// pid 走该路径即 double-free (见 [`LAST_REAP_TICK`]).
const REAP_TICK_INTERVAL: u64 = 1_000;

/// 僵尸回收单轮**候选**窗口 (去重后的线程组数).
///
/// SIMPLIFIED: 窗口上限硬编码 32 (= 2× 单轮选择上限 16); 影响面: 仅当同一轮里存在
/// 多于 32 个不同孤儿僵尸组, 且前 32 个里不足 16 个通过锁外就绪判据时, 未进窗口的
/// 组延后一轮 (≈1s) 回收 —— 选择上限本身与选中次序 (槽位升序) 均未变; 何时需扩展:
/// 需要"一轮收齐全部在册槽位"时把窗口提到 `MAX_PROCESSES`, 或改按线程组索引回收.
const REAP_CANDIDATE_WINDOW: usize = 32;

/// 单次偷取的上限 (任务数). 与旧字面量 `4` 同值, 提为常量供候选缓冲定长.
const LOAD_BALANCE_MAX_MOVE: usize = 4;

/// 队列归属认领的有限重试次数.
///
/// 认领窗口只在"持 rq 锁搬树节点"的微临界区内 (全程关中断), 正常不会重试;
/// 重试耗尽即放弃本轮搬动. 认领持有方可被**宿主**调度器抢占 (客户机内关中断
/// 挡不住宿主抢占), 故"放弃本轮"不能等价于"可运行性由对方搬完" ——
/// `Ready` 且既不在队也不在核上的无主任务由 [`Scheduler::ready_orphan_due`]
/// 在 tick 扫描里兜底补投 (P-78).
const RQ_CLAIM_RETRY: usize = 32;

/// PWM 资源的 CPU 带宽配额槽位 — 限制指定 PWM 的 CPU 带宽, 并记录本周期已消耗的运行时间。
///
/// `max_runtime` 与 `period` 构成带宽约束: 每 `period` 内任务最多运行
/// `max_runtime`; `consumed`/`next_reset` 用于跨 tick 累计与周期重置。
pub struct PwidQuota {
    /// 归属的 PWM 凭证
    pub pwm: u64,
    /// 槽位是否已被占用
    pub used: bool,
    /// 每周期最大运行时间
    pub max_runtime: u64,
    /// 统计周期长度
    pub period: u64,
    /// 本周期已消耗的运行时间
    pub consumed: u64,
    /// 下一次周期重置时刻 (tick)
    pub next_reset: u64,
}

impl PwidQuota {
    const fn new() -> Self {
        Self {
            pwm: 0,
            used: false,
            max_runtime: 0,
            period: 0,
            consumed: 0,
            next_reset: 0,
        }
    }
}

use crate::privileged::constants::limits::{MAX_LIMITS, MAX_QUOTAS};

/// PWM 资源的进程数上限槽位 — 限制指定 PWM 可同时存在的进程数。
///
/// `max_procs` 为上限, `current` 为当前已归属该 PWM 的进程数。
pub struct PwidLimit {
    /// 归属的 PWM 凭证
    pub pwm: u64,
    /// 槽位是否已被占用
    pub used: bool,
    /// 允许的最大进程数
    pub max_procs: u32,
    /// 当前已归属该 PWM 的进程数
    pub current: u32,
}

/// 周期任务的上次触发时刻 (tick 单位).
///
/// 与 `timer::get_ticks()` 比较而非 `is_multiple_of` 取模: 时基改由硬件计数器
/// 派生后, 读数可能在一次 tick 之间跳过整点 (重新建锚 / E-III 停 tick 后的
/// 追赶补偿), 取模判断会永久漏触发 (P-1 收敛时一并修).
///
/// **每窗口单名额** (CAS 赢家才执行) 是 E-II-b 后的新要求: 每个核都收 tick, 而
/// `get_ticks()` 是全局派生读数, 若只比时间窗不夺名额, 各核会在同一个 tick 上
/// 各自发起同一轮全局副作用 (互相偷取运行队列 / 重复回收同一 pid).
static LAST_KSWAPD_TICK: AtomicU64 = AtomicU64::new(0);
static LAST_HOTPLUG_TICK: AtomicU64 = AtomicU64::new(0);
static LAST_BALANCE_TICK: AtomicU64 = AtomicU64::new(0);
static LAST_REAP_TICK: AtomicU64 = AtomicU64::new(0);

/// 「Ready 隐形」恢复的打印上限 (全站点共享一份预算).
///
/// 该恢复正常不应命中; 命中即说明屏障延迟投送与 reap 补投都漏投, 属需要留证的
/// 协议失效, 但长期持续时逐 tick 打印会把串口写成瓶颈, 故只留前若干行定性.
static ORPHAN_RECOVERED: AtomicU64 = AtomicU64::new(0);
static DOUBLE_RUN_DIAG: AtomicU64 = AtomicU64::new(0);
const ORPHAN_REPORT_BUDGET: u64 = 8;

/// 调度策略 — 决定任务进入哪条运行队列及其抢占语义。
///
/// `Normal` 为 EEVDF 公平调度; `Fifo`/`Rr` 为实时策略 (先进先出 / 时间片轮转);
/// `Idle` 仅在本核无其它可运行任务时执行; `Deadline` 为截止时间调度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SchedPolicy {
    /// EEVDF 公平调度 (`SCHED_NORMAL`)
    Normal = 0,
    /// 实时先进先出 (`SCHED_FIFO`)
    Fifo = 1,
    /// 实时时间片轮转 (`SCHED_RR`)
    Rr = 2,
    /// 空闲调度 (仅无其它可运行任务时执行)
    Idle = 3,
    /// 截止时间调度 (`SCHED_DEADLINE`)
    Deadline = 4,
}

impl SchedPolicy {
    /// 由原始 `u32` 值解析调度策略 (未知值回落为 `Normal`)
    #[must_use]
    pub fn from_u32(value: u32) -> Self {
        match value {
            1 => Self::Fifo,
            2 => Self::Rr,
            3 => Self::Idle,
            4 => Self::Deadline,
            _ => Self::Normal,
        }
    }
}

/// 实时任务信息 — 记录实时运行队列中任务的 pid、静态实时优先级、调度策略与剩余时间片。
pub struct RtTaskInfo {
    /// 任务 pid
    pub pid: Pid,
    /// 静态实时优先级
    pub rt_priority: u8,
    /// 调度策略
    pub policy: SchedPolicy,
    /// 本时间片剩余 tick 数
    pub time_slice_remaining: u64,
}

struct PerCpuSched {
    rt_queue: Mutex<VecDeque<RtTaskInfo>>,
    eevdf_rq: Mutex<EevdfRunQueue>,
    dl_rq: Mutex<DlRunQueue>,
    current: AtomicU32,
    /// 本 CPU 的 idle 任务 pid (0 = 尚未创建).
    ///
    /// idle 任务不进入任何运行队列 (EEVDF/RT/DL), 仅作为 `schedule()` 在
    /// 本地无候选任务时的最后兜底, 使调度器在运行期永不为 `None`.
    idle: AtomicU32,
    /// 本 CPU 最近一次被切走的任务 pid (0 = 无).
    ///
    /// 由 `schedule()` 在上下文切换**前**写入; 由下一次 `schedule()` 入口的
    /// `reap_off_cpu` 消费 —— 彼时本 CPU 已在新任务上下文运行, 被切走者确已
    /// 离开 CPU, 可安全完成其退出回收 (方案 B: exit/回收竞态根治).
    prev: AtomicU32,
    /// 单向切换用的临时上下文落点 (方案 B 兜底).
    ///
    /// 若 `current` 在进程表中不可解析 (不变式违反), 该上下文永不可能再被恢复,
    /// 其内核栈亦可能已释放 —— 绝不能写回其 PCB 的 `context`, 故改用本 scratch
    /// 承接被丢弃的 prev 寄存器, 单向切到 next (见 `schedule()` 末段).
    scratch_ctx: crate::privileged::racy_cell::RacyCell<ProcessContext>,
    need_reschedule: AtomicBool,
    rt_running: AtomicBool,
    dl_running: AtomicBool,
    fifo_watchdog: AtomicU64,
}

// 所有字段 (Mutex<VecDeque<Pid>>, Mutex<EevdfRunQueue>, Mutex<DlRunQueue>, Atomic*) 自动实现 Send + Sync.

/// BSP 的 per-CPU 调度状态 (静态实例).
///
/// BSP 的调度状态在启动期即需可用; 用 `OnceLock` 惰性构造 —— 因 `PerCpuSched`
/// 含 EEVDF/DL 运行队列 (其 `new()` 非 `const`), 无法直接静态零初始化.
static SCHED_BSP: OnceLock<PerCpuSched> = OnceLock::new();

/// AP 的 per-CPU 调度状态表 (按 `cpu_index` 索引, 槽位 0 保留给 BSP).
///
/// AP 的状态由 [`init_per_cpu_sched`] 在 AP 上线前按需从页池分配, 以**内核
/// 高半区直接映射别名**存放 —— aarch64 运行期 TTBR0 的每进程 EL1 视图刻意移除
/// DRAM 块, 低半区物理地址在运行期并非有效可解引用地址, 故必须走高半区别名.
/// 槽位为 `null` 表示尚未分配.
static PER_CPU_SCHED: [AtomicPtr<PerCpuSched>; crate::privileged::config::MAX_CPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; crate::privileged::config::MAX_CPUS];

/// 构造一个新的 per-CPU 调度状态 (全字段初值).
fn new_per_cpu_sched() -> PerCpuSched {
    PerCpuSched {
        rt_queue: Mutex::new(VecDeque::new()),
        eevdf_rq: Mutex::named("eevdf_rq", EevdfRunQueue::new()),
        dl_rq: Mutex::new(DlRunQueue::new()),
        current: AtomicU32::new(0),
        idle: AtomicU32::new(0),
        prev: AtomicU32::new(0),
        scratch_ctx: crate::privileged::racy_cell::RacyCell::new(ProcessContext::new()),
        need_reschedule: AtomicBool::new(false),
        rt_running: AtomicBool::new(false),
        dl_running: AtomicBool::new(false),
        fifo_watchdog: AtomicU64::new(0),
    }
}

/// 将 CPU 编号映射到 per-CPU 调度槽位下标.
///
/// 槽位容量与 `MAX_CPUS` 一致; 取模仅为防御越界 (越界时退化为槽位别名而非 UB).
#[inline]
fn sched_slot(cpu_id: u32) -> usize {
    (cpu_id as usize) % crate::privileged::config::MAX_CPUS
}

/// 获取 BSP 调度状态 (惰性构造, 幂等).
#[inline]
fn bsp_sched() -> &'static PerCpuSched {
    SCHED_BSP.get_or_init(|slot| {
        slot.write(new_per_cpu_sched());
    })
}

/// 为指定 `cpu_index` 分配 per-CPU 调度状态 (幂等).
///
/// 槽位 0 走 BSP 静态实例. 返回 `false` 表示页池分配失败.
fn sched_alloc_cpu(cpu_index: u32) -> bool {
    let idx = sched_slot(cpu_index);
    if idx == 0 {
        bsp_sched();
        return true;
    }
    if !PER_CPU_SCHED[idx].load(Ordering::Acquire).is_null() {
        return true;
    }
    let Some(ptr) = crate::privileged::mm::alloc_zeroed_page_as::<PerCpuSched>() else {
        return false;
    };
    // 页已清零, 但 PerCpuSched 含非全零构造 (VecDeque/BTreeMap 元数据), 须就地构造.
    // SAFETY: ptr 来自页池新分配页 (排他所有权), 高半区直接映射可写; 此路径在
    // AP 启动期单线程执行, 无并发写入该槽位.
    unsafe { ptr.write(new_per_cpu_sched()) };
    PER_CPU_SCHED[idx].store(ptr, Ordering::Release);
    true
}

/// 获取指定 CPU 的 per-CPU 调度状态引用.
///
/// # 不变量
///
/// 调用方保证目标槽位已分配 (启动时序: `init_per_cpu_sched` 早于该 CPU 使用
/// 调度器). 若槽位为 `null` (目标 `cpu_index` 尚未分配调度状态), 回退 BSP 状态
/// 以保证内存安全.
#[inline]
fn sched_for(cpu_id: u32) -> &'static PerCpuSched {
    let idx = sched_slot(cpu_id);
    if idx == 0 {
        return bsp_sched();
    }
    let ptr = PER_CPU_SCHED[idx].load(Ordering::Acquire);
    if ptr.is_null() {
        // SAFETY: 回退 BSP 仅用于避免 null 解引用 (见 doc 的槽位未分配情形).
        return bsp_sched();
    }
    // SAFETY: 指针由 sched_alloc_cpu 以 Release 发布, 指向页池分配并已构造的
    // PerCpuSched; 高半区直接映射使其运行期可访问; 只读/原子访问.
    unsafe { &*ptr }
}

/// 初始化指定 `cpu_id` 的 per-CPU 调度状态 (上线前一次性, 幂等).
///
/// 返回 `false` 表示页池分配失败, 由调用方放弃启动该 AP.
#[must_use]
pub fn init_per_cpu_sched(cpu_id: u32) -> bool {
    sched_alloc_cpu(cpu_id)
}

#[inline]
fn per_cpu() -> &'static PerCpuSched {
    sched_for(crate::privileged::smp::get_current_cpu())
}

#[inline]
fn per_cpu_for(cpu_id: u32) -> &'static PerCpuSched {
    sched_for(cpu_id)
}

/// Per-CPU idle 阶段 — 由 functions tickless 注册的 idle 钩子使用.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdlePhase {
    /// 即将执行 `hlt` / `wfi`（tickless 在此停周期 tick、编程 one-shot）.
    BeforeHalt,
    /// 已从中断唤醒（tickless 在此恢复周期 tick）.
    AfterHalt,
}

/// idle 钩子签名: `(cpu_id, phase)`，必须无捕获、不得阻塞、不得 panic.
pub type IdleHook = fn(u32, IdlePhase);

static IDLE_HOOK: OnceLock<IdleHook> = OnceLock::new();

/// 注册 idle 钩子（启动期单次；重复注册返回 `Err`）.
///
/// # Errors
///
/// 槽位已被占用时返回传入的函数指针。
pub fn register_idle_hook(hook: IdleHook) -> Result<(), IdleHook> {
    IDLE_HOOK.set(hook)
}

#[inline]
fn run_idle_hook(phase: IdlePhase) {
    let _ = (phase, IDLE_HOOK.get());
}

/// 每 CPU idle 任务的入口: 无条件停机等待中断, 永不返回.
///
/// 由 [`Scheduler::init_per_cpu_idle`] 作为 `context.rip` 写入 idle 任务的
/// 执行上下文, 首次被调度时由上下文切换直接跳入本函数: x86_64 走
/// `process_switch_asm` 的内核线程 (cs=0x08) 分支 (`mov rsp + jmp`, 不经
/// iretq —— 同特权级 iretq 不加载 RSP/SS); aarch64 走 `context_switch_asm`
/// 的 `eret`.
///
/// `sti` 与 `hlt` 必须融合在同一条 `asm!` 内: 分两次执行时, `sti` 之后到
/// `hlt` 之前存在中断窗口, 该窗口内到达的中断会在 `hlt` 之前返回, 随后的
/// `hlt` 将错过唤醒 —— 待下一个中断源才可能退出停机.
#[cfg(target_arch = "x86_64")]
pub extern "C" fn idle_entry() -> ! {
    loop {
        // DP-3: tickless 在停机前停周期 tick 并编程 one-shot；唤醒后恢复。
        run_idle_hook(IdlePhase::BeforeHalt);
        // 取证: 记录"即将停机"与"被唤醒"的次数. 二者恒差 1 即本核睡死后没再醒过 ——
        // 把"停摆"钉到 `hlt` 这一条指令上, 而不是停在"RIP 落在 idle 循环里".
        // 未武装看门狗时这三次调用只是一条 Relaxed 读.
        crate::privileged::timer::hardlockup::hlt_enter();
        // SAFETY: `sti`/`hlt` 在 ring 0 合法; 不读写内存也不修改栈,
        // `options(nomem, nostack)` 与之一致; 循环保证本函数永不返回.
        unsafe {
            core::arch::asm!("sti; hlt", options(nomem, nostack));
        }
        crate::privileged::timer::hardlockup::hlt_exit();
        run_idle_hook(IdlePhase::AfterHalt);
    }
}

/// 每 CPU idle 任务的入口: 无条件等待中断, 永不返回 (aarch64 版).
///
/// 语义与 x86_64 版相同, 由 [`Scheduler::init_per_cpu_idle`] 作为
/// `context.ELR_EL1` 写入 idle 任务的执行上下文.
#[cfg(target_arch = "aarch64")]
pub extern "C" fn idle_entry() -> ! {
    loop {
        // DP-3: 与 x86_64 同一 idle 钩子契约（进入停 tick / 唤醒恢复）。
        run_idle_hook(IdlePhase::BeforeHalt);
        // `wfi` 只保证"有唤醒事件即返回", 不保证 PSTATE.I 已解屏蔽；idle 上下文
        // 可能继承调度切换时的关中断态，单发 `wfi` 会让 pending IRQ 停在
        // GIC 而永不进入 EL1 向量。先 `daifclr #2` 解 IRQ 屏蔽，再停机。
        // SAFETY: `daifclr`/`wfi` 在 EL1 合法; 不读写内存也不修改栈,
        // `options(nomem, nostack)` 与之一致; 循环保证本函数永不返回.
        unsafe {
            core::arch::asm!("msr daifclr, #2", "wfi", options(nomem, nostack));
        }
        run_idle_hook(IdlePhase::AfterHalt);
    }
}

/// 队列归属认领凭证 (RAII) —— 跨核迁移协议的**唯一**认领形态.
///
/// 它存在不是为优雅, 而是为必需: 手工配对 `claim` / `release` 时, 任何一条早退
/// 分支忘记回滚都会把 `Process::eevdf_rq_cpu` 永久留在 `MIGRATE_PENDING` —— 该 pid
/// 之后所有认领必然失败, 既入不了队也撤不了账, 变成"永远唤不醒"的隐形态.
/// E-II-b 回归实测: `eevdf_deactivate` 的 `NO_RQ_CPU` 早退分支漏一次回滚, 就把全内核
/// 搬定成功率打到 4/144373. 未 `commit` 即在 Drop 时把归属写回认领前的值,
/// 使这类泄漏在结构上不可表达.
struct RqClaim {
    /// 被认领的任务.
    pid: Pid,
    /// 认领前的归属核 (`NO_RQ_CPU` = 原本不在任何队列); 未提交即 Drop 时原样回滚.
    prev_cpu: u32,
    /// 是否已把归属提交为新值; `false` 时 Drop 回滚.
    committed: bool,
    /// 认领前本核中断标志. 认领到提交/回滚期间必须关中断, 否则 RAII 凭证
    /// 会随被抢占切走的任务栈悬置, 把 `MIGRATE_PENDING` 永久留在进程上.
    irq_flags: usize,
}

impl RqClaim {
    /// 提交归属: 任务的队列归属改为 `cpu_id`, Drop 不再回滚.
    ///
    /// 归属字段的**唯一**写入路径 (除认领本身的 CAS), 保证"谁持有凭证谁能改归属".
    fn commit(&mut self, cpu_id: u32) {
        Scheduler::set_rq_cpu(self.pid, cpu_id);
        self.committed = true;
    }
}

impl Drop for RqClaim {
    fn drop(&mut self) {
        if !self.committed {
            Scheduler::set_rq_cpu(self.pid, self.prev_cpu);
        }
        crate::arch!(interrupt_restore(self.irq_flags));
    }
}

/// 入队结果 (E-05a).
///
/// `landed` = 本次搬定闭合 (已投进目的树, 或任务正被投送屏障 P-21 挡住而
/// 只做了延迟投送); `need_resched` = 唤醒抢占判据要求目的核重调度.
#[derive(Clone, Copy)]
struct PlacementOutcome {
    /// 搬定是否发生 (失败 = 任务不存在 / 已终 / 认领耗尽).
    landed: bool,
    /// 唤醒抢占判据 `eligible && vd_new < vd_current` 是否成立.
    need_resched: bool,
    /// 屏障延迟投送时，占用者核的索引.
    ///
    /// 占用者核可能已切到 idle 并停在 `hlt`/`wfi`，不会自行再次进入
    /// `schedule()`；仅把状态翻成 `Ready` 并交给 `reap_off_cpu` 补投，会
    /// 让任务一直带着 `eevdf_on_cpu == true` 留在半落地状态（tick 恢复网
    /// 也因屏障在位而不收）。调用方必须在释放 rq 锁后对此核 `resched_cpu`，
    /// 迫使占用者核进入 `schedule()` 入口执行 `reap_off_cpu` 并补投.
    kick_cpu: Option<u32>,
}

impl PlacementOutcome {
    /// 搬定未发生 (调用方不得继续置 Ready / 请求重调度).
    const FAILED: Self = Self {
        landed: false,
        need_resched: false,
        kick_cpu: None,
    };

    /// 搬定已完成 (已入树或经屏障延迟投送).
    const fn delivered(need_resched: bool) -> Self {
        Self {
            landed: true,
            need_resched,
            kick_cpu: None,
        }
    }
}

/// 全局调度器 — 持有 PWM 级 CPU 带宽配额表与进程数上限表, 并跟踪初始化状态。
pub struct Scheduler {
    quotas: Mutex<[PwidQuota; MAX_QUOTAS]>,
    limits: Mutex<[PwidLimit; MAX_LIMITS]>,
    initialized: AtomicBool,
}

// ============================================================================
// L-2 重新投入取证 (Zombie 被再次送进调度/搬定/唤醒的读数)
// ============================================================================
//
// 症状: 同一 TCB 的 `exit:` 行反复出现且镜像从未重装载 ⇒ 已退出的 TCB 仍被
// 调度器送进 CPU 再跑一遍用户代码. 本组装点只做**读数**: 不改变任何状态机转移,
// 不修症状, 供崩溃现场归因 (任务 #129 裁定「纯取证」).
//
// 判据二选一, 任一成立即记一行 `[REDISPATCH]`:
// - `state ∈ {Zombie, Terminated}`: TCB 已不可运行, 却仍出现在调度/搬定/唤醒面;
// - `gexit == 1`: 线程组已整体退出 (`ThreadGroup::has_exited`), 其成员仍被送进 CPU.
//
// 与 #107 甲 的 `[REAP]` 行互补: `[REAP]` 从**进程表侧**报"组已退出但成员非 Zombie",
// 本组行从**调度路径侧**报"谁把这具 TCB 又送了进去" —— 前者看得见状态残留,
// 后者看得见触发路径.
static RD_SCHEDULE: AtomicU64 = AtomicU64::new(0);
static RD_UNBLOCK: AtomicU64 = AtomicU64::new(0);
static RD_REQUEUE: AtomicU64 = AtomicU64::new(0);
static RD_EXIT: AtomicU64 = AtomicU64::new(0);
static RD_IRET: AtomicU64 = AtomicU64::new(0);

// All fields (Mutex<[PwidQuota; N]>, Mutex<[PwidLimit; N]>, AtomicBool) auto-implement Send + Sync.

impl Default for Scheduler {
    fn default() -> Self {
        Self::new()
    }
}

/// 沿父链查找最近的 `PR_SET_CHILD_SUBREAPER` 祖先；未找到回落 init(1).
fn find_subreaper_ancestor(start_tgid: u32) -> u32 {
    let mut tgid = start_tgid;
    for _ in 0..64 {
        if tgid == 0 {
            return 1;
        }
        if tgid == 1 {
            return 1;
        }
        let Some((is_reaper, parent)) = PROCESS_TABLE.with_process(tgid, |p| {
            (
                p.child_subreaper.load(Ordering::Acquire),
                p.group().parent(),
            )
        }) else {
            return 1;
        };
        if is_reaper {
            return tgid;
        }
        tgid = parent;
    }
    1
}

/// `Scheduler::cancel_block` 的撤销结果.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockCancelOutcome {
    /// 任务仍处于 `Blocked`, 已恢复为 `Running` (未进运行队列).
    Canceled,
    /// 任务已被并发完成中断唤醒为 `Ready`, 应由调用方走正常阻塞收尾.
    AlreadyAwake,
    /// 任务已被中断退出路径重新调度回 `Running`, 调用方直接继续即可.
    AlreadyRunning,
    /// 任务不是本核当前线程, 或状态不可撤销.
    NotCurrent,
}

impl Scheduler {
    /// 创建未初始化的全局调度器 (const 上下文可用, 供静态初始化)
    #[must_use]
    pub const fn new() -> Self {
        const QUOTA_ZERO: PwidQuota = PwidQuota::new();
        const LIMIT_ZERO: PwidLimit = PwidLimit {
            pwm: 0,
            used: false,
            max_procs: 0,
            current: 0,
        };
        Self {
            quotas: Mutex::new([QUOTA_ZERO; MAX_QUOTAS]),
            limits: Mutex::new([LIMIT_ZERO; MAX_LIMITS]),
            initialized: AtomicBool::new(false),
        }
    }

    /// 初始化调度器: 建立 0 号核运行队列与 idle 任务, 并创建 init 进程
    pub fn init(&self) {
        if !init_per_cpu_sched(0) {
            crate::klog_err!(Process, "scheduler: per-CPU runqueue init failed");
        }

        self.initialized.store(true, Ordering::SeqCst);

        // 先建立本核 idle 任务, 再建立 init: idle 是 `schedule()` 在本地无候选
        // 任务时的最后兜底, 必须在任何其它任务可能被调度之前就绪.
        // (创建失败时本核 idle 缺席, `schedule()` 在无候选任务时仍会返回 None.)
        if self.init_per_cpu_idle(0).is_none() {
            crate::klog_warn!(Process, "scheduler: per-CPU idle task creation failed");
        }

        let init_pid = self.create_process("init", None, 0);
        if let Some(pid) = init_pid {
            PROCESS_TABLE.with_process(pid, |proc| {
                // 必须经 `Created → Ready → Running` 两步: 状态机不允许
                // `Created → Running` 直跳 (见 `Process::set_state_safe`), 直跳返回
                // Err 被忽略后 init 会停在 `Created` —— 此后任一 tick 触发
                // `should_yield` 时, `schedule()` 因本地无候选切到本核 idle, 而
                // `prev_requeue` 判据要求 `Running || Ready` 对 `Created` 判假, init
                // 不再入队 ⇒ boot 流程被永久丢弃 (双核同闲挂死).
                let _ = proc.set_state_safe(ProcessState::Ready);
                let _ = proc.set_state_safe(ProcessState::Running);
                proc.set_priority(ProcessPriority::Normal);
            });
            Self::set_current(pid);

            if let Some(process_ptr) = PROCESS_TABLE.get(pid) {
                // SAFETY: process_ptr is valid from PROCESS_TABLE.get()
                unsafe {
                    update_current_process_ptr(process_ptr as u64);
                }
            }
        }

        if per_cpu().need_reschedule.swap(false, Ordering::SeqCst) {
            Self::schedule();
        }
    }

    /// 创建进程 (受 PWM 进程数上限约束); 分配失败或触限时返回 `None`
    pub fn create_process(&self, name: &str, parent: Option<Pid>, pwm: u64) -> Option<Pid> {
        let pid = PROCESS_TABLE.allocate_pid()?;

        // L4: per-PWM proc count limit
        if pwm != 0 {
            let mut limits = self.limits.lock();
            for l in limits.iter_mut() {
                if l.used && l.pwm == pwm {
                    if l.max_procs > 0 && l.current >= l.max_procs {
                        return None;
                    }
                    l.current += 1;
                    break;
                }
            }
        }

        let parent_id = parent.map(ProcessId);
        let process = alloc::boxed::Box::new(Process::new(pid, name, parent_id));
        process.set_pwm(pwm);

        let process_ptr = alloc::boxed::Box::into_raw(process);

        if !PROCESS_TABLE.insert(process_ptr) {
            // 走 Box 析构而非裸 dealloc: K-01 起 PCB 内含 `Arc<ThreadGroup>`,
            // 绕过析构会泄漏组内存 (及其成员账 Vec).
            crate::privileged::proc::raw::drop_boxed_process(process_ptr);
            return None;
        }

        // K-04: 新进程组由 ThreadGroup::new_leader 初始化为自成一组
        // (pgid = tgid = pid), 不再需要额外的 pgid 初始化步骤.

        Some(pid)
    }

    /// 为指定 CPU 创建 (或复用) 其 idle 任务, 返回 idle 的 pid.
    ///
    /// 幂等: 该 CPU 已有 idle (per-CPU `idle` 字段非 0) 时直接返回既有 pid,
    /// 不重复创建. `Scheduler::init()` 可能被多次调用, 幂等性是必需的.
    ///
    /// idle 任务特征:
    /// - 无父进程 (`parent = None`), 内核态 (`set_kernel(true)`);
    /// - 调度策略 `SchedPolicy::Idle` + 最空闲优先级 `ProcessPriority::Idle`,
    ///   因此**不会**被 `pick_eevdf_task` / `pick_deadline_task` / RT 队列选中;
    /// - **不进入任何运行队列** (EEVDF/RT/DL), 只作为 `schedule()` 的兜底;
    /// - 拥有独立内核栈 + 预置 context, 首次被调度时直接从 `idle_entry` 开始执行.
    ///
    /// 返回 `None` 表示创建失败 (进程表或内核栈分配失败); 此时该 CPU 的 `idle`
    /// 保持 0, `schedule()` 仍可能返回 `None`.
    pub fn init_per_cpu_idle(&self, cpu_id: u32) -> Option<Pid> {
        let per_cpu = per_cpu_for(cpu_id);

        let existing = per_cpu.idle.load(Ordering::SeqCst);
        if existing != 0 {
            return Some(existing);
        }

        let pid = self.create_process("idle", None, 0)?;

        let mut stack_top = 0u64;
        PROCESS_TABLE.with_process(pid, |proc| {
            proc.set_sched_policy(SchedPolicy::Idle);
            proc.set_priority(ProcessPriority::Idle);
            proc.set_kernel(true);
            // Created → Ready 是状态机允许的转换; idle 由 schedule() 兜底选中,
            // 无需 (也不应) 进入 EEVDF/RT/DL 运行队列.
            let _ = proc.set_state_safe(ProcessState::Ready);
            let _ = proc.allocate_kernel_stack();
            stack_top = proc.kernel_stack.load(Ordering::SeqCst);
        });

        if stack_top == 0 {
            // SIMPLIFIED: 内核栈分配失败时放弃本轮 idle 创建 (进程表槽位不再回收);
            // 影响面: 仅当 PMM 未就绪 (内核已不可用) 时出现, 该 CPU 的 idle 保持 0;
            // 何时需扩展: 若引入可恢复的 PMM 失败重试, 需先 remove_and_free 该进程.
            return None;
        }

        let cr3 = crate::privileged::mm::get_kernel_pml4();
        PROCESS_TABLE.with_process(pid, |proc| {
            proc.init_kernel_idle_context(idle_entry as *const () as u64, cr3);
        });

        per_cpu.idle.store(pid, Ordering::SeqCst);

        Some(pid)
    }

    /// 让指定 CPU 接管本核 idle 任务, 建立该核的调度身份.
    ///
    /// 次核上线时**必须**经此建立调度身份: 仅调用 [`Self::init_per_cpu_idle`]
    /// 只创建 idle 进程并记录 `idle`, 而 `PerCpuSched.current` 仍为 0 ⇒
    /// [`Self::schedule`] 中 `prev_ctx_ptr` 为 null, 永不执行上下文切换 (只更新
    /// `current` 字段), 该核便无法真正切到其它任务.
    ///
    /// 返回被接管的 idle pid; `None` 表示 idle 创建失败, 调用方须放弃本核上线.
    pub fn adopt_cpu_idle(&self, cpu_id: u32) -> Option<Pid> {
        let idle_pid = self.init_per_cpu_idle(cpu_id)?;
        per_cpu_for(cpu_id)
            .current
            .store(idle_pid, Ordering::SeqCst);
        Some(idle_pid)
    }

    /// 把任务加入 EEVDF 运行队列 (语义等价 `eevdf_enqueue`, 按 Wake 处理)
    pub fn add(pid: Pid) {
        Self::eevdf_enqueue(pid, PlacementKind::Wake);
    }

    /// 设置 nice 值并同步 EEVDF 权重与 EEVDF 切片账目.
    ///
    /// 任务在可运行记账中 (树或运行账) 时, 在同一 rq 锁内按新权重修正
    /// `EevdfRunQueue` 账目, 并以新权重重建本轮切片 (`slice_real` / `slice_virt` /
    /// `slice_left`) 与虚拟截止期 (`vd`); 队列归属保持不变.
    ///
    /// 权重变更按**重建本轮账目**处理: `slice_left` 重置为新 `slice_real`,
    /// 不折算旧切片已消耗量 —— setpriority 非热路径, 一次至多多给
    /// `TARGET_LATENCY_TICKS` 预算, 换取 `vd = vr + slice_virt` 恒成立.
    ///
    /// 返回 `false` = 进程不存在. 归属认领期间等待迁移完成, 调用方不得持有 rq 锁.
    pub fn set_nice(pid: Pid, nice: i8) -> bool {
        let clamped = nice.clamp(-20, 19);
        let new_weight = nice_to_weight(clamped);

        let Some(mut claim) = Self::claim_rq_blocking(pid) else {
            return false;
        };
        let src_cpu = claim.prev_cpu;
        if src_cpu == NO_RQ_CPU {
            // 不在可运行集中: 只写调度字段, 无需取 rq 锁; 凭证 Drop 原样回滚归属.
            return PROCESS_TABLE
                .with_process(pid, |proc| {
                    Self::store_nice(proc, clamped, new_weight);
                })
                .is_some();
        }

        let mut rq = per_cpu_for(src_cpu).eevdf_rq.lock();
        if PROCESS_TABLE
            .with_process(pid, |proc| {
                Self::store_nice(proc, clamped, new_weight);
            })
            .is_none()
        {
            return false;
        }
        if rq.reweight(pid, new_weight) {
            Self::rebuild_eevdf_round(&rq, pid, new_weight);
        }
        claim.commit(src_cpu);
        true
    }

    /// 设置请求切片并按 D8③ 夹取后生效.
    ///
    /// `requested == 0` 表示**清除**请求、回到动态默认切片；非 0 值在
    /// `[MIN_GRANULARITY, TARGET_LATENCY]` 内夹取后写入 `eevdf_requested_slice`。
    /// 任务已在树账/运行账时，在同一 rq 锁内以当前权重重建本轮切片与 `vd`
    /// (与 [`Self::set_nice`] 同口径)；尚未入账者只记录请求，由下一次建账消费。
    ///
    /// 返回 `false` = 进程不存在。归属认领期间等待迁移完成, 调用方不得持有 rq 锁.
    pub fn set_requested_slice(pid: Pid, requested: u64) -> bool {
        let stored = if requested == 0 {
            0
        } else {
            clamp_requested_slice(requested)
        };

        let Some(mut claim) = Self::claim_rq_blocking(pid) else {
            return false;
        };
        let src_cpu = claim.prev_cpu;
        if src_cpu == NO_RQ_CPU {
            return PROCESS_TABLE
                .with_process(pid, |proc| {
                    proc.eevdf_requested_slice.store(stored, Ordering::Release);
                })
                .is_some();
        }

        let rq = per_cpu_for(src_cpu).eevdf_rq.lock();
        let Some(weight) = PROCESS_TABLE.with_process(pid, |proc| {
            proc.eevdf_requested_slice.store(stored, Ordering::Release);
            proc.eevdf_weight.load(Ordering::Acquire)
        }) else {
            return false;
        };
        if rq.is_on_tree(pid) || rq.is_running(pid) {
            Self::rebuild_eevdf_round(&rq, pid, weight);
        }
        claim.commit(src_cpu);
        true
    }

    /// 写入 nice 与其派生权重 (调用方负责持有进程表锁或所属 rq 锁).
    fn store_nice(proc: &Process, nice: i8, weight: u64) {
        proc.nice.store(
            crate::privileged::glue::u32_from_i8(nice),
            Ordering::Release,
        );
        proc.eevdf_weight.store(weight, Ordering::Release);
    }

    /// 以 `weight` 重建 `pid` 的本轮 EEVDF 账目 (调用方必须持有其所属 rq 锁).
    ///
    /// E-04 起 `eevdf_vruntime` 即 Q16.16 域, 与 `vd` / 切片同单位 (无换算桥).
    fn rebuild_eevdf_round(rq: &EevdfRunQueue, pid: Pid, weight: u64) {
        let Some((vr, requested_raw)) = PROCESS_TABLE.with_process(pid, |proc| {
            (
                proc.eevdf_vruntime.load(Ordering::Acquire),
                proc.eevdf_requested_slice.load(Ordering::Acquire),
            )
        }) else {
            return;
        };
        // W_inc 必须含本任务: 已在树账/运行账者其权重已计入; 尚未入账的
        // keep-current 任务 (boot / 未投送的 Ready) 在此补上自身权重, 语义同 Wake.
        let in_ledger = rq.is_on_tree(pid) || rq.is_running(pid);
        let weight_incl = if in_ledger {
            rq.runnable_weight()
        } else {
            rq.runnable_weight().saturating_add(weight)
        };
        let requested = (requested_raw != 0).then_some(requested_raw);
        let slice_real = effective_slice_real(weight, weight_incl, requested);
        let slice_virt = slice_virt_of(slice_real, weight);
        let vdeadline = virtual_deadline(vr, slice_virt);
        PROCESS_TABLE.with_process(pid, |proc| {
            proc.eevdf_slice_real.store(slice_real, Ordering::Release);
            proc.eevdf_slice_virt.store(slice_virt, Ordering::Release);
            proc.eevdf_slice_left.store(slice_real, Ordering::Release);
            proc.eevdf_vdeadline.store(vdeadline, Ordering::Release);
        });
    }

    /// 将进程入队**当前核**的 EEVDF 运行队列.
    ///
    /// 返回 `landed == false` = 本次搬定未发生 (任务不存在 / 已终 / 认领耗尽).
    /// `landed == true` 有两种含义: 已投进本核树, 或该任务正被投送屏障 (P-21) 挡住
    /// —— 后者只做了延迟投送 (搬状态不入树), 落地由占用者核接手.
    /// 调用方**必须**据此决定后续动作 —— 尤其不得先把任务置 `Ready` 再入队,
    /// 否则失败即造成"Ready 但不在任何树上"的永久隐形 (见 [`Self::eevdf_place_on`]).
    fn eevdf_enqueue(pid: Pid, kind: PlacementKind) -> PlacementOutcome {
        Self::eevdf_enqueue_to(pid, crate::privileged::smp::get_current_cpu(), kind)
    }

    /// 将进程入队**指定核**的 EEVDF 运行队列.
    ///
    /// 与 [`Self::eevdf_enqueue`] 的区别: 本函数可投送到目标核, 供跨核投送
    /// (fork / 唤醒) 使用。归属搬定一律经 [`Self::eevdf_place_on`] —— 它保证任务
    /// **只在一棵树上** (旧写法只持目的锁, 遇到任务仍挂在别的核时既不去重也不搬账).
    fn eevdf_enqueue_to(pid: Pid, cpu_id: u32, kind: PlacementKind) -> PlacementOutcome {
        Self::eevdf_place_on(pid, cpu_id, kind)
    }

    // ========================================================================
    // 队列归属认领 —— 跨核迁移协议的地基
    // ========================================================================

    /// 写回 `pid` 的队列归属.
    ///
    /// 只由 [`RqClaim`] 调用 (认领的 CAS 除外), 调度路径不得直接写该字段 ——
    /// 否则又制造一处会泄漏的 `MIGRATE_PENDING`.
    fn set_rq_cpu(pid: Pid, cpu_id: u32) {
        let _ = PROCESS_TABLE.with_process(pid, |p| {
            p.eevdf_rq_cpu.store(cpu_id, Ordering::Release);
        });
    }

    /// 非阻塞认领 `pid` 的队列归属.
    ///
    /// 返回 `None` 表示任务不存在或归属正被他人认领 —— 两者都只能走人, **不得等待**:
    /// 等待者手里可能正攥着对方需要的 rq 锁 (见 `process::MIGRATE_PENDING`).
    /// 成功返回认领凭证, 未提交即 Drop 自动回滚.
    fn try_claim_rq(pid: Pid) -> Option<RqClaim> {
        let irq_flags = crate::arch!(interrupt_disable());
        let prev_cpu = PROCESS_TABLE
            .with_process(pid, |p| {
                let cur = p.eevdf_rq_cpu.load(Ordering::Acquire);
                if cur == MIGRATE_PENDING {
                    return None;
                }
                p.eevdf_rq_cpu
                    .compare_exchange(cur, MIGRATE_PENDING, Ordering::AcqRel, Ordering::Acquire)
                    .ok()
                    .map(|_| cur)
            })
            .flatten();
        if let Some(prev_cpu) = prev_cpu {
            Some(RqClaim {
                pid,
                prev_cpu,
                committed: false,
                irq_flags,
            })
        } else {
            crate::arch!(interrupt_restore(irq_flags));
            None
        }
    }

    /// 认领 + 有限重试 ([`Self::try_claim_rq`] 的等待者语义在锁外完成, 不持 PCB 锁自旋).
    fn claim_rq(pid: Pid) -> Option<RqClaim> {
        for _ in 0..RQ_CLAIM_RETRY {
            if let Some(claim) = Self::try_claim_rq(pid) {
                return Some(claim);
            }
            PROCESS_TABLE.get(pid)?;
            core::hint::spin_loop();
        }
        None
    }

    /// 认领 + 等待迁移完成, 直到成功或进程消失.
    ///
    /// 只允许在**不持有任何 rq 锁**的上下文 (`set_nice` 的系统调用路径) 使用:
    /// 归属被迁移者占着时本线程不持锁自旋, 迁移者必然能取到它需要的 rq 锁并
    /// 释放认领, 不构成环形等待. 返回 `None` 仅当进程已不在进程表中.
    /// (持有 rq 锁时仍只能用有界的 [`Self::claim_rq`] —— 等待可能自死锁.)
    fn claim_rq_blocking(pid: Pid) -> Option<RqClaim> {
        loop {
            if let Some(claim) = Self::try_claim_rq(pid) {
                return Some(claim);
            }
            PROCESS_TABLE.get(pid)?;
            core::hint::spin_loop();
        }
    }

    /// 队列归属搬定的**唯一入口**: 把 `pid` 放进 `dst_cpu` 的可运行记账.
    ///
    /// 旧形态是"摘源 → **放锁** → 投目的"两段式: 中间窗口里任务既不在源树也不在
    /// 目的树, 而 `eevdf_on_rq` 已被清掉, 于是任何并发唤醒都看得到"Ready 且不在队"
    /// 并把它投进第三个队列 —— 同一任务同时挂在两棵树上, 两核同时上核运行它,
    /// 进程上下文与 socket 状态随即被踩坏 (E-II-b 后每核收 tick, 该窗口第一次被
    /// 实测打中: x86_64 e2e 由 6/6 退化为 1/6, 特征为纯 RX 侧全灭).
    ///
    /// P-21 投送屏障使本入口对"正占用某个核"的任务只做**延迟投送** (搬状态不入树,
    /// 仍返回 `true`), 落地由占用者核的 prev 收尾 / `reap_off_cpu` 补投两条腿接手
    /// —— 故 `true` 不等于"已在树上", 调用方不得据此再动该任务的记账.
    fn eevdf_place_on(pid: Pid, dst_cpu: u32, kind: PlacementKind) -> PlacementOutcome {
        Self::eevdf_place_on_inner(pid, dst_cpu, false, kind)
    }

    /// [`Self::eevdf_place_on`] 的内部形态, 多一个**调用者身份**参数.
    ///
    /// `owner_landing`: 调用者是否就是投送屏障的**占用者本核** —— 只有
    /// `schedule()` 的 prev 收尾传 `true` (语义同 Linux `put_prev_task`: 被切走者
    /// 必须当场回到本核可运行集). 它不是逃生口: 凭证、锁序、去重、记账与落点
    /// 回写全部走同一条路, 唯一差别是屏障不再拦它 —— 而屏障本来就是为拦**别人**
    /// 而设的 (本核把 prev 投回**自己**的树, 不构成两核交叠).
    /// 若这里也拒收, prev 的可运行性会被藏到下一次切换 (`reap_off_cpu`) 为止,
    /// 本核的抢占判据在这段区间里看不见它.
    fn eevdf_place_on_inner(
        pid: Pid,
        dst_cpu: u32,
        owner_landing: bool,
        kind: PlacementKind,
    ) -> PlacementOutcome {
        // 认领归属到提交/回滚之间必须原子于本核中断: RqClaim 是栈上 RAII,
        // 若在 claim 已置 MIGRATE_PENDING 后被定时器/软中断抢占并在中断退出路径
        // 发生 schedule 切走, 该凭证会随被切走的任务栈悬置, 期间该 pid 的唤醒
        // 全部认领失败甚至跨核重复投送. 保存并恢复调用前 IF, 允许已关中断的
        // 调度器入口复用.
        let saved_flags = crate::arch!(interrupt_disable());
        let outcome = Self::eevdf_place_on_critical(pid, dst_cpu, owner_landing, kind);
        crate::arch!(interrupt_restore(saved_flags));
        outcome
    }

    /// [`Self::eevdf_place_on_inner`] 的中断屏蔽临界区主体: 入参已关中断.
    fn eevdf_place_on_critical(
        pid: Pid,
        dst_cpu: u32,
        owner_landing: bool,
        kind: PlacementKind,
    ) -> PlacementOutcome {
        let Some(mut claim) = Self::claim_rq(pid) else {
            return PlacementOutcome::FAILED;
        };
        let src_cpu = claim.prev_cpu;
        // 源与目的同一把锁 (或本就无归属) 时只锁目的 —— 嵌套同一把 IrqSpinLock 即自死锁.
        if src_cpu == NO_RQ_CPU || src_cpu == dst_cpu {
            let mut dst_rq = per_cpu_for(dst_cpu).eevdf_rq.lock();
            Self::place_locked(&mut claim, dst_cpu, &mut dst_rq, None, owner_landing, kind)
        } else if src_cpu < dst_cpu {
            // 双持锁序: cpu index **升序** (同层级内定序, 见 docs/explain/ref-lock-order.md);
            // 反向取锁的两个搬动者会 AB-BA.
            let mut src_rq = per_cpu_for(src_cpu).eevdf_rq.lock();
            let mut dst_rq = per_cpu_for(dst_cpu).eevdf_rq.lock();
            Self::place_locked(
                &mut claim,
                dst_cpu,
                &mut dst_rq,
                Some(&mut src_rq),
                owner_landing,
                kind,
            )
        } else {
            let mut dst_rq = per_cpu_for(dst_cpu).eevdf_rq.lock();
            let mut src_rq = per_cpu_for(src_cpu).eevdf_rq.lock();
            Self::place_locked(
                &mut claim,
                dst_cpu,
                &mut dst_rq,
                Some(&mut src_rq),
                owner_landing,
                kind,
            )
        }
    }

    /// [`Self::eevdf_place_on_inner`] 的持锁主体.
    ///
    /// 前提: `claim` 已握在 caller 手上 (归属已认领), 且 `src`/`dst` 两把 rq 锁在手
    /// (同核时 `src` 为 `None`). 成功路径 `commit` 新归属; 任何失败路径直接 return —
    /// 凭证 Drop 把归属回滚成认领前的值, 不会留下 `MIGRATE_PENDING`.
    fn place_locked(
        claim: &mut RqClaim,
        dst_cpu: u32,
        dst: &mut EevdfRunQueue,
        src: Option<&mut EevdfRunQueue>,
        owner_landing: bool,
        kind: PlacementKind,
    ) -> PlacementOutcome {
        let pid = claim.pid;
        let src_cpu = claim.prev_cpu;
        let Some(s) = Self::placement_snapshot(pid) else {
            return PlacementOutcome::FAILED;
        };
        // 退出中的任务与 Zombie 同价; P-78: 源核 running 账里的任务已拣中, 跨核搬动一律拒绝.
        let gone =
            s.exiting || s.state == ProcessState::Zombie || s.state == ProcessState::Terminated;
        let weight = s.weight;
        let on_rq = s.on_rq;
        if gone {
            return PlacementOutcome::FAILED;
        }
        if src.as_ref().is_some_and(|rq| rq.is_running(pid)) {
            return PlacementOutcome::FAILED;
        }
        // E-05a: 已在任一可运行队列记账的 Wake 降级为 Requeue (否则重复唤醒白送新切片).
        let already_here = dst.is_on_tree(pid) || dst.is_running(pid);
        let already_queued = already_here
            || src
                .as_ref()
                .is_some_and(|rq| rq.is_on_tree(pid) || rq.is_running(pid));
        let kind = if kind == PlacementKind::Wake && already_queued {
            PlacementKind::Requeue
        } else {
            kind
        };
        let requested = (s.requested_raw != 0).then_some(s.requested_raw);
        let mut plan = plan_placement(
            kind,
            s.vr,
            weight,
            s.slice_left,
            requested,
            PlacementLedger {
                total_weight: dst.runnable_weight(),
                sum_w_vr: dst.sum_w_vr(),
                includes_self: already_here,
            },
        );
        let source_cpu = if src.is_some() { src_cpu } else { s.last_cpu };
        let source_avg = src.as_ref().map_or(s.last_avg, |rq| rq.avg_vruntime());
        Self::align_cross_cpu_plan(
            PlacementRebase {
                kind,
                dst_cpu,
                source_cpu,
                source_avg,
                raw_vr: s.vr,
                task_slice_virt: s.task_slice_virt,
                on_cpu: s.on_cpu,
                owner_landing,
            },
            &mut plan,
            dst,
        );
        // P-21 投送屏障: 任务正占用某个核时只搬状态, 不动任何一棵树.
        if let Some(outcome) = Self::place_barrier(pid, s.on_cpu, owner_landing, &plan) {
            return outcome;
        }
        // 兜底核查非 `schedule()` 路径写入的 `current` (boot/AP 首发无屏障).
        let on_current = per_cpu_for(dst_cpu).current.load(Ordering::SeqCst) == pid
            || (src_cpu != NO_RQ_CPU && per_cpu_for(src_cpu).current.load(Ordering::SeqCst) == pid);
        if on_current {
            return PlacementOutcome::FAILED;
        }
        // 跨核源时基含 `src` 在树上与 `src == None` 的休眠后唤醒两种形态.
        let cross_core = source_cpu != NO_RQ_CPU && source_cpu != dst_cpu;
        let placed = match src {
            // 跨核: 源撤账摘节点, 目的按已换算落点记账; 不再按目的 floor 二次改写.
            Some(src_rq) => {
                src_rq.dequeue(pid, weight, on_rq);
                dst.migrate(pid, plan.vruntime, weight)
            }
            // 跨核唤醒 (任务已不在源队): 同样走换算后的迁移记账入口.
            None if cross_core => dst.migrate(pid, plan.vruntime, weight),
            // 同核 (或首次落点): 幂等移动, 记账凭证原样带走.
            None => dst.enqueue(pid, plan.vruntime, weight, on_rq),
        };
        let placed_avg = dst.avg_vruntime();
        let new_vd = Self::placed_vdeadline(&plan, placed, s.vd, s.vr);
        // E-05a 唤醒抢占: 仅 Wake 语义参与判决, 且用入队后的 W/S 判合格.
        let need_resched =
            kind == PlacementKind::Wake && Self::wake_preempts(dst_cpu, pid, placed, new_vd, dst);
        let is_wake = kind == PlacementKind::Wake;
        Self::commit_placed_state(PlacementWriteback {
            pid,
            placed,
            new_vd,
            plan,
            is_wake,
            wake_ns: Self::wake_timestamp(kind),
            dst_cpu,
            placed_avg,
        });
        if is_wake {
            dst.note_wakeup();
        }
        claim.commit(dst_cpu);
        PlacementOutcome::delivered(need_resched)
    }

    /// 持 rq 锁下读取搬定准入与记账快照 (锁序 `eevdf_rq -> PROCESS_TABLE`).
    ///
    /// 快照里没有 `policy`: 可调度性准入归 `pick_eevdf_task` / `steal_locked`,
    /// 搬定层只管"任务在一棵树上 + 账随任务走".
    fn placement_snapshot(pid: Pid) -> Option<PlacementSnapshot> {
        PROCESS_TABLE.with_process(pid, |p| PlacementSnapshot {
            state: p.get_state(),
            exiting: p.exiting.load(Ordering::Acquire),
            vr: p.eevdf_vruntime.load(Ordering::Acquire),
            weight: p.eevdf_weight.load(Ordering::Acquire),
            on_rq: p.eevdf_on_rq.load(Ordering::Acquire),
            on_cpu: p.eevdf_on_cpu.load(Ordering::Acquire),
            slice_left: p.eevdf_slice_left.load(Ordering::Acquire),
            vd: p.eevdf_vdeadline.load(Ordering::Acquire),
            requested_raw: p.eevdf_requested_slice.load(Ordering::Acquire),
            last_cpu: p.eevdf_last_cpu.load(Ordering::Acquire),
            last_avg: p.eevdf_last_avg.load(Ordering::Acquire),
            task_slice_virt: p.eevdf_slice_virt.load(Ordering::Acquire),
        })
    }

    /// 落点变化后的虚拟截止期: 新切片直接另算; 携带旧切片时平移 `vd - vr`.
    fn placed_vdeadline(plan: &PlacementPlan, placed: u64, vd: u64, raw_vr: u64) -> u64 {
        if let Some((_, slice_virt)) = plan.slice {
            virtual_deadline(placed, slice_virt)
        } else {
            placed.saturating_add(vd.saturating_sub(raw_vr))
        }
    }

    /// Wake 投递时间戳观测值 (仅 Wake 采样, 非 Wake 返回 0).
    fn wake_timestamp(kind: PlacementKind) -> u64 {
        if kind == PlacementKind::Wake {
            crate::privileged::timer::tick::get_uptime_ns()
        } else {
            0
        }
    }

    /// 将搬定结果回写任务控制块的调度字段 (IC1 落点 / 截止期 / 切片 / 时基核).
    fn commit_placed_state(wb: PlacementWriteback) {
        PROCESS_TABLE.with_process(wb.pid, |p| {
            let _ = p.set_state_safe(ProcessState::Ready);
            // IC1: 落点必须回写任务自身 vruntime —— 只钳树键而不回写正是旧模型
            // "运行任务 vr 与队列 floor 分属两域" 的起点 (S-1 饥饿根).
            p.eevdf_vruntime.store(wb.placed, Ordering::Release);
            p.eevdf_on_rq.store(true, Ordering::Release);
            p.eevdf_placed_once.store(true, Ordering::Release);
            p.eevdf_vdeadline.store(wb.new_vd, Ordering::Release);
            if wb.is_wake {
                p.eevdf_wake_ns.store(wb.wake_ns, Ordering::Release);
            }
            if let Some((slice_real, slice_virt)) = wb.plan.slice {
                p.eevdf_slice_real.store(slice_real, Ordering::Release);
                p.eevdf_slice_virt.store(slice_virt, Ordering::Release);
                p.eevdf_slice_left.store(slice_real, Ordering::Release);
            }
            // 入队成功后该 `vruntime` 已属于目的核时基: 无论 Wake/Requeue/首次落点,
            // 时基核与目的队 `V` 快照都随记账一起更新.
            p.eevdf_last_cpu.store(wb.dst_cpu, Ordering::Release);
            p.eevdf_last_avg.store(wb.placed_avg, Ordering::Release);
        });
    }

    /// 跨核落点的虚拟时基换算: 把任务源时基的 `vr` 按相对 lag 有界换算到
    /// 目的队列 `V`; 同核不换算, 仍保留 E-01 的原始负 lag 语义。
    ///
    /// - 跨核 Wake: 正 lag 截到一个新切片 (睡眠信用上限), 负 lag 截到 0
    ///   (丢弃过期欠账), 保证目的队列非空时 `placed <= V_before`, 入队即合格;
    /// - 跨核 Requeue/Migrate: 正负 lag 都截到当前切片, 保留有界公平性且
    ///   欠账任务最多落后一个切片, 不会永久落在合格前缀之外;
    /// - 目的队列为空 (`W == 0`): 无自有 `V`, 保留原落点让其成为新时基起点;
    /// - 投送屏障延迟支: 由占用者本核按其原时基补投, 不按当前 tick 核换算。
    fn align_cross_cpu_plan(ctx: PlacementRebase, plan: &mut PlacementPlan, dst: &EevdfRunQueue) {
        if ctx.source_cpu == NO_RQ_CPU || ctx.source_cpu == ctx.dst_cpu {
            return;
        }
        if ctx.on_cpu && !ctx.owner_landing {
            plan.vruntime = ctx.raw_vr;
            return;
        }
        if dst.runnable_weight() == 0 {
            return;
        }
        let bound = plan
            .slice
            .map_or(ctx.task_slice_virt, |(_, slice_virt)| slice_virt);
        let max_debt = if ctx.kind == PlacementKind::Wake {
            0
        } else {
            bound
        };
        plan.vruntime = rebase_cross_cpu_vruntime(
            ctx.raw_vr,
            ctx.source_avg,
            dst.avg_vruntime(),
            bound,
            max_debt,
        );
    }

    /// P-21 投送屏障闸门: `Process::eevdf_on_cpu` 在位 ⇒ 该任务正占用某个核 (其
    /// 上下文可能尚未保存完), 不得进树 —— 进树即"树上与核上各一份", 被别核拣走
    /// 就是两个核交叠使用同一块进程内核栈.
    ///
    /// 返回 `Some(outcome)` = 本入口已闭合 (延迟投送或失败); `None` = 无需拦阻
    /// (屏障已清除, 或本核 prev 收尾在给自己投送), 调用方继续完整搬定.
    ///
    /// `owner_landing` 是唯一例外: 占用者本核的 prev 收尾正是屏障的解除者, 它入
    /// 自己的树不构成两核交叠 (见 [`Self::eevdf_place_on_inner`]).
    fn place_barrier(
        pid: Pid,
        on_cpu: bool,
        owner_landing: bool,
        plan: &PlacementPlan,
    ) -> Option<PlacementOutcome> {
        if !on_cpu || owner_landing {
            return None;
        }
        // 屏障 TOCTOU 修复 (P-26): 上方快照的 `on_cpu` 读取与本支的状态翻转分属两次
        // `PROCESS_TABLE` 加锁, 占用者核的 `reap_off_cpu` 可夹在两者之间 —— 它清掉
        // `on_cpu`、读到仍是 `Blocked` 的状态而放弃补投腿; 本支随后才把状态翻成
        // `Ready`, 于是 prev 收尾腿与 reap 补投腿同时落空, 任务永久停在
        // 「Ready 且不在任何树上」(`rq_cpu=NO_RQ_CPU`). 实测: x86_64 双核 e2e 中 init
        // 网络探针 recv 唤醒约 6% 轮命中该窗口, 就绪超时挂死 (init 即 pid=5).
        //
        // 修法是在同一临界区内复查屏障再决定投送路径:
        // - 屏障仍在位 => 就地翻 `Ready` (Blocked/Frozen→Ready), 落地交占用者核 `reap`
        //   接手 —— 它此刻尚未取锁清屏障, 必然在本临界区之后重读到 `Ready` 即补投;
        // - 屏障已在本快照之后被清除 => 补投腿已放弃, 本调用点必须亲自入树, 落到
        //   下方完整搬定路径, 不再依赖任何补投腿.
        let still_on_cpu = PROCESS_TABLE.with_process(pid, |p| {
            if p.eevdf_on_cpu.load(Ordering::Acquire) {
                let s = p.get_state();
                if s == ProcessState::Blocked || s == ProcessState::Frozen {
                    let _ = p.set_state_safe(ProcessState::Ready);
                }
                // Wake 的落点与切片必须与状态翻转同临界区落账: 占用者核的
                // 补投按 `Requeue` 语义执行, 若此处不写, 旧的睡眠信用会被原样
                // 搬进树 (绕过 IE3); 分两次加锁则会在中间留出"已 Ready 但
                // 归属仍被本调用认领着"的窗口, 补投腿的认领会失败.
                p.eevdf_vruntime.store(plan.vruntime, Ordering::Release);
                if let Some((slice_real, slice_virt)) = plan.slice {
                    p.eevdf_slice_real.store(slice_real, Ordering::Release);
                    p.eevdf_slice_virt.store(slice_virt, Ordering::Release);
                    p.eevdf_slice_left.store(slice_real, Ordering::Release);
                    p.eevdf_vdeadline.store(
                        virtual_deadline(plan.vruntime, slice_virt),
                        Ordering::Release,
                    );
                }
                let owner = p.eevdf_on_cpu_cpu.load(Ordering::Acquire);
                (
                    true,
                    (owner < crate::privileged::smp::get_cpu_count()).then_some(owner),
                )
            } else {
                (false, None)
            }
        });
        match still_on_cpu {
            // 屏障仍在位: 已在本临界区把状态翻成 Ready, 落地交占用者核 reap 补投.
            // 同时找出占用者核，令调用方在锁外踢它一次：它可能正停在 idle
            // 的 hlt/wfi 上，不会主动进入 schedule() 来 reap 这次补投.
            Some((true, owner)) => Some(PlacementOutcome {
                landed: true,
                need_resched: false,
                kick_cpu: owner,
            }),
            // 屏障已在本快照之后被清除: 由调用方把任务投进目的核的树.
            Some((false, _)) => None,
            // pid 已从进程表消失: 无权投送, 认领凭证 Drop 自动回滚归属.
            None => Some(PlacementOutcome::FAILED),
        }
    }

    /// 屏障延迟投送后叫醒占用者核执行 `reap_off_cpu`.
    ///
    /// 必须在 `eevdf_place_on` 返回、rq 锁释放之后调用：`resched_cpu` 发送的
    /// IPI 会让目标核的退出路径进入 `schedule()`，进而争用 rq 锁.
    fn kick_barrier_owner(outcome: PlacementOutcome) {
        if let Some(cpu) = outcome.kick_cpu {
            crate::privileged::proc::cpu_queue::resched_cpu(cpu);
        }
    }

    /// 有效截止期: 未建账 (`vd == 0`) 或早于 `vr` 的陈旧值按 `vd = vr` 参与比较。
    ///
    /// 与 `pick_eevdf` 的兜底同口径; 唤醒抢占与偷取候选排序共用同一判据, 避免
    /// 两处对"未建账任务"的解释漂移。
    fn effective_deadline(vdeadline: u64, vruntime: u64) -> u64 {
        if vdeadline >= vruntime && vdeadline != 0 {
            vdeadline
        } else {
            vruntime
        }
    }

    /// 唤醒抢占判据 (E-05a, E-01 冻结口径).
    ///
    /// 仅当目的核当前任务是普通 EEVDF 任务时比较
    /// `eligible(woken) && vd_woken < vd_current`; 目的核无 current / 当前任务
    /// 已不可运行时直接请求重调度; 当前任务是 RT / DL 时不因 EEVDF 唤醒抢占
    /// (选择顺序本就 DL → RT → EEVDF)。
    fn wake_preempts(
        dst_cpu: u32,
        pid: Pid,
        vruntime: u64,
        vdeadline: u64,
        rq: &EevdfRunQueue,
    ) -> bool {
        let current = per_cpu_for(dst_cpu).current.load(Ordering::SeqCst);
        if current == 0 {
            return true;
        }
        if current == pid {
            return false;
        }
        let snap = PROCESS_TABLE.with_process(current, |p| {
            (
                p.get_state(),
                p.get_sched_policy(),
                p.eevdf_vruntime.load(Ordering::Acquire),
                p.eevdf_vdeadline.load(Ordering::Acquire),
            )
        });
        let Some((state, policy, current_runtime, current_deadline)) = snap else {
            return true;
        };
        if state != ProcessState::Running && state != ProcessState::Ready {
            return true;
        }
        match policy {
            SchedPolicy::Normal => {
                let eligible = is_eligible(vruntime, rq.runnable_weight(), rq.sum_w_vr());
                // 未建账的 current (vd == 0 / 早于 vr) 按 `vd = vr` 参与比较,
                // 与 `pick_eevdf` 的兜底同口径.
                let effective_deadline =
                    Self::effective_deadline(current_deadline, current_runtime);
                eligible && vdeadline < effective_deadline
            }
            SchedPolicy::Idle => true,
            _ => false,
        }
    }

    /// 让 `pid` 离开 EEVDF 可运行记账 (阻塞 / 被切走且不可重排 / 被拣出但不可调度).
    ///
    /// 幂等: 以 `Process::eevdf_on_rq` 为记账凭证, 重复调用不二次扣减权重 ——
    /// [`Self::block`] 与 `schedule()` 的 "prev 不可重排" 分支覆盖同一任务时
    /// 正是这种重复调用. 旧模型缺这一步, 使 `total_weight` 随阻塞/退出单调
    /// 虚增, 连均衡判定也随之失真.
    ///
    /// 归属核取自 `eevdf_rq_cpu` 而非"当前核": 任务被跨核投送后, 它的账在目的核队列上,
    /// 而 `block()` 运行在它正在跑的核上 —— 两者今天恒等 (不搬在跑的任务), 但只有
    /// 按归属核撤账才能把"账随任务走"钉成不变式.
    fn eevdf_deactivate(pid: Pid) {
        let Some(mut claim) = Self::claim_rq(pid) else {
            return;
        };
        if claim.prev_cpu == NO_RQ_CPU {
            // 本就不在任何队列: 只清记账凭证, 不取锁;
            // 归属由凭证 Drop 原样回滚成 `NO_RQ_CPU` —— 这里正是旧写法漏回滚的位置.
            let _ = PROCESS_TABLE.with_process(pid, |p| {
                p.eevdf_on_rq.store(false, Ordering::Release);
                if p.eevdf_last_cpu.load(Ordering::Acquire) == NO_RQ_CPU {
                    p.eevdf_last_cpu
                        .store(crate::privileged::smp::get_current_cpu(), Ordering::Release);
                }
            });
            return;
        }
        let src_cpu = claim.prev_cpu;
        let mut rq = per_cpu_for(src_cpu).eevdf_rq.lock();
        // 离队前取源时基平均 V (含本任务), 与 vr 一起组成可供跨核换算的相对 lag.
        let src_avg = rq.avg_vruntime();
        let (weight, on_rq) = PROCESS_TABLE
            .with_process(pid, |p| {
                (
                    p.eevdf_weight.load(Ordering::Acquire),
                    p.eevdf_on_rq.load(Ordering::Acquire),
                )
            })
            .unwrap_or((0, false));
        rq.dequeue(pid, weight, on_rq);
        PROCESS_TABLE.with_process(pid, |p| {
            p.eevdf_on_rq.store(false, Ordering::Release);
            p.eevdf_last_cpu.store(src_cpu, Ordering::Release);
            p.eevdf_last_avg.store(src_avg, Ordering::Release);
        });
        claim.commit(NO_RQ_CPU);
    }

    /// 为进程设置 `SCHED_DEADLINE` 参数.
    pub fn set_deadline_params(pid: Pid, params: DeadlineParams) -> bool {
        if !params.is_valid() {
            return false;
        }
        let util = params.utilization_pct();
        if util > DL_MAX_UTILIZATION_PCT {
            return false;
        }
        PROCESS_TABLE.with_process(pid, |proc| {
            proc.set_sched_policy(SchedPolicy::Deadline);
            proc.dl_runtime.store(params.runtime, Ordering::Release);
            proc.dl_deadline.store(params.deadline, Ordering::Release);
            proc.dl_period.store(params.period, Ordering::Release);
            let now = crate::privileged::timer::get_ticks();
            proc.dl_abs.store(now + params.deadline, Ordering::Release);
            proc.dl_remaining.store(params.runtime, Ordering::Release);
        });
        true
    }

    /// 按实时优先级把任务插入本核 RT 运行队列 (高优先级在前)
    pub fn add_rt_task(pid: Pid, rt_priority: u8, policy: SchedPolicy) {
        let priority = rt_priority.min(RT_PRIORITY_MAX);

        let mut rt_queue = per_cpu().rt_queue.lock();
        let mut inserted = false;

        for i in 0..rt_queue.len() {
            if rt_queue[i].rt_priority < priority {
                rt_queue.insert(
                    i,
                    RtTaskInfo {
                        pid,
                        rt_priority: priority,
                        policy,
                        time_slice_remaining: RT_TIME_SLICE,
                    },
                );
                inserted = true;
                break;
            }
        }

        if !inserted {
            rt_queue.push_back(RtTaskInfo {
                pid,
                rt_priority: priority,
                policy,
                time_slice_remaining: RT_TIME_SLICE,
            });
        }
    }

    /// 选取一个 deadline 任务 (EDF —— 绝对 deadline 最早者优先).
    fn pick_deadline_task() -> Option<Pid> {
        let per_cpu = per_cpu();
        let mut dl_rq = per_cpu.dl_rq.lock();
        if dl_rq.is_empty() {
            per_cpu.dl_running.store(false, Ordering::SeqCst);
            return None;
        }
        if let Some((pid, dl_abs)) = dl_rq.pick_next() {
            let alive = PROCESS_TABLE
                .with_process(pid, |p| {
                    p.get_state() != ProcessState::Zombie
                        && !p.exiting.load(Ordering::Acquire)
                        && p.get_sched_policy() == SchedPolicy::Deadline
                })
                .unwrap_or(false);
            if alive {
                per_cpu.dl_running.store(true, Ordering::SeqCst);
                Some(pid)
            } else {
                // 不可调度 (僵尸 / 策略已改): 拣出时已离树, 放回仅供调度其它
                // 候选; DlRunQueue 无可运行性判据依赖计数器 (IC2: 树即真相).
                dl_rq.reinsert(pid, dl_abs);
                per_cpu.dl_running.store(false, Ordering::SeqCst);
                None
            }
        } else {
            per_cpu.dl_running.store(false, Ordering::SeqCst);
            None
        }
    }

    /// 本核 current 的 EEVDF 选择视图 (仅 EEVDF 可运行任务参与选择).
    ///
    /// 返回 `None` 的三种情形:
    /// - 无 current / current 是本核 idle / 策略非 `Normal`;
    /// - current 状态已不可运行 (Blocked/Zombie 等);
    /// - current 已在树账中 —— 切片到期重投后 (Requeue) 由树侧把它收进运行账,
    ///   若同时作为 `current` 候选会令 `pick_eevdf` 认定 "current 胜出" 而不动
    ///   树账, 同一任务将同时占据树节点与核上位置.
    fn eevdf_current_view(eevdf_rq: &EevdfRunQueue) -> Option<EevdfTaskView> {
        let per_cpu = per_cpu();
        let pid = per_cpu.current.load(Ordering::SeqCst);
        if pid == 0 || per_cpu.idle.load(Ordering::SeqCst) == pid || eevdf_rq.is_on_tree(pid) {
            return None;
        }
        PROCESS_TABLE
            .with_process(pid, |p| {
                let state = p.get_state();
                if p.get_sched_policy() != SchedPolicy::Normal
                    || (state != ProcessState::Running && state != ProcessState::Ready)
                    || p.exiting.load(Ordering::Acquire)
                {
                    return None;
                }
                let weight = p.eevdf_weight.load(Ordering::Acquire);
                if weight == 0 {
                    return None;
                }
                let vruntime = p.eevdf_vruntime.load(Ordering::Acquire);
                let vdeadline = p.eevdf_vdeadline.load(Ordering::Acquire);
                // 未建账 / 陈旧 vd (0 或早于 vr) 按 vd = vr 参与选择.
                let vdeadline = if vdeadline >= vruntime {
                    vdeadline
                } else {
                    vruntime
                };
                Some(EevdfTaskView {
                    pid,
                    vruntime,
                    vdeadline,
                    weight,
                })
            })
            .flatten()
    }

    /// 树内任务的虚拟截止期; 未建账 (0) 或早于 `vr` 的陈旧值返回 `None`,
    /// 由 [`EevdfRunQueue::pick_eevdf`] 按 `vd = vruntime` 兜底.
    fn eevdf_vdeadline(pid: Pid) -> Option<u64> {
        PROCESS_TABLE
            .with_process(pid, |p| {
                let vruntime = p.eevdf_vruntime.load(Ordering::Acquire);
                let vdeadline = p.eevdf_vdeadline.load(Ordering::Acquire);
                (vdeadline >= vruntime && vdeadline != 0).then_some(vdeadline)
            })
            .flatten()
    }

    /// 选取一个 EEVDF 任务 (EEVDF: 合格前缀 + 最小 `(vd, pid)`).
    fn pick_eevdf_task() -> Option<Pid> {
        let per_cpu = per_cpu();
        let mut eevdf_rq = per_cpu.eevdf_rq.lock();
        // 循环拣选, 直到取到可调度者 (或无可选者).
        //
        // 不能"拣一个不可调度节点就 return None" —— 若合格集合里恰好只有
        // 不可调度节点, 每次调度都会在此早返回, 树上其余可调度任务永远选不
        // 出来 (本核 EEVDF 永久饥饿).
        //
        // 不可调度节点一律**撤账摘除** (旧实现是暂存后原样放回): 树是 IC2 的
        // 唯一真相, 留在树上的不可调度节点会长期占据候选位, 既挡住其余任务,
        // 又让 `is_empty()` 与真实可运行集背离. 被摘除者后续由 `unblock`
        // 重新投送 (唤醒语义), 故不丢任务.
        loop {
            let current = Self::eevdf_current_view(&eevdf_rq);
            let pick = eevdf_rq.pick_eevdf(current, Self::eevdf_vdeadline)?;
            if !pick.from_tree {
                // current 胜出: 账目未动, 直接回报.
                return Some(pick.pid);
            }
            let pid = pick.pid;
            // 锁序 eevdf_rq -> PROCESS_TABLE (本函数既有语义): 一次加锁取回
            // 可调度性与撤账所需的权重/记账凭证.
            let (schedulable, weight, on_rq, wake_ns) = PROCESS_TABLE
                .with_process(pid, |p| {
                    let state = p.get_state();
                    (
                        state != ProcessState::Blocked
                            && state != ProcessState::Zombie
                            && !p.exiting.load(Ordering::Acquire)
                            && p.get_sched_policy() == SchedPolicy::Normal,
                        p.eevdf_weight.load(Ordering::Acquire),
                        p.eevdf_on_rq.load(Ordering::Acquire),
                        // K-07b 批3: 取走待测唤醒时间戳 (无待测样本时为 0).
                        p.eevdf_wake_ns.swap(0, Ordering::AcqRel),
                    )
                })
                .unwrap_or((false, 0, false, 0));
            if schedulable {
                // 观测面: Wake→首次上核 的等待时延 (仅诊断, 不影响选择).
                if wake_ns != 0 {
                    let now = crate::privileged::timer::tick::get_uptime_ns();
                    eevdf_rq.note_wait(now.saturating_sub(wake_ns));
                }
                // IC1: 被拣者随即上核运行, 仍在可运行记账中 (`eevdf_on_rq` 保持
                // true, 语义同 Linux on_rq) —— 其 vruntime 由 tick 推进并同步
                // 队列 floor, 切走时经幂等 `enqueue` 原位放回.
                return Some(pid);
            }
            eevdf_rq.dequeue(pid, weight, on_rq);
            if on_rq {
                // 不可调度节点: 已离树 (`pick_eevdf` 摘除), 此处只需撤账 + 归属归零.
                // 归属必须经认领凭证写: 直接写会与并发搬动者抢同一字段 (它可能正持
                // `MIGRATE_PENDING`), 且让"归属只有一个写入者"重新退化成约定.
                if let Some(mut claim) = Self::try_claim_rq(pid) {
                    let _ = PROCESS_TABLE.with_process(pid, |p| {
                        p.eevdf_on_rq.store(false, Ordering::Release);
                    });
                    claim.commit(NO_RQ_CPU);
                }
                // 认领失败 = 有人正搬它: 账目与归属都归那个搬动者收尾, 本轮直接跳过
                // (不等待不持锁重试 —— 它可能正需要本函数手里的 rq 锁).
            }
        }
    }

    /// 调度决策入口: 按 DL → RT → EEVDF 顺序选下一个任务并完成上下文切换; 无候选时返回 `None`
    pub fn schedule() -> Option<Pid> {
        let saved_flags = crate::arch!(interrupt_disable()) as u64;

        let per_cpu = per_cpu();
        let current_pid = per_cpu.current.load(Ordering::SeqCst);

        // 方案 B: 消费上一轮被切走的任务. 本函数此刻正运行在**新任务**上下文中,
        // 被切走者 (prev) 的上下文切换已完成, 确已离开 CPU 且不会再被调度
        // (退出的进程为 Zombie, 不入任何运行队列), 故可安全完成其退出回收.
        // 事件顺序保证: 每次切换前写入 `prev`, 而本 CPU 不可能在未再次进入本函数
        // 的情况下发生第二次切换 ⇒ 无遗漏.
        Self::reap_off_cpu(per_cpu);

        // 入睡前被并发唤醒: 任务已由 `place_barrier` 翻成 `Ready` 且仍占着
        // 本核 (`eevdf_on_cpu`), 尚未进运行树. 此时不得切到 idle 后等下一次
        // 中断补投 (tickless 下会拖到超时死线), 直接撤销本次入睡继续运行.
        if current_pid != 0 && Self::woken_while_current(current_pid) {
            PROCESS_TABLE.with_process(current_pid, Self::restore_current_running);
            if saved_flags & 0x200 != 0 {
                crate::arch!(interrupt_enable());
            }
            return Some(current_pid);
        }

        let Some(next) = Self::pick_next_task(per_cpu, current_pid) else {
            if saved_flags & 0x200 != 0 {
                crate::arch!(interrupt_enable());
            }
            return None;
        };

        // 双核诊断 + 防护: 同一任务不得同时出现在两个核的 current 上.
        let Some(next) = Self::resolve_double_dispatch(per_cpu, current_pid, next) else {
            if saved_flags & 0x200 != 0 {
                crate::arch!(interrupt_enable());
            }
            return None;
        };

        if next == current_pid {
            // 本轮不换栈也必须恢复"在核即 Running"的状态: 当前任务可能在
            // `block()` 之后、进入本函数之前被唤醒路径 `unblock` 成 Ready,
            // 此时 `pick_next_task` 仍会选中它. 若快路径直接返回而不落 Running,
            // 后续 `block()` 会因 Ready→Blocked 不在状态机白名单而静默失败,
            // 表现为阻塞 syscall 立即返回 EAGAIN.
            if current_pid != 0 {
                PROCESS_TABLE.with_process(current_pid, Self::restore_current_running);
            }
            if saved_flags & 0x200 != 0 {
                crate::arch!(interrupt_enable());
            }
            return Some(next);
        }

        let prev_ptr = if current_pid != 0 {
            PROCESS_TABLE.get(current_pid)
        } else {
            None
        };

        let next_ptr = PROCESS_TABLE.get(next);

        if next_ptr.is_none() {
            if saved_flags & 0x200 != 0 {
                crate::arch!(interrupt_enable());
            }
            return None;
        }

        // 内核栈顶同步必须 hoist 到闭包外: 该值随后要写入本核
        // `SyscallPerCpu.kernel_rsp` (B 批起 TSS.RSP0 固定 entry stack).
        //
        // P-21 投送屏障**唯一置位点**: 必须早于下面 `per_cpu.current.store(next)` ——
        // 屏障的语义是"该任务正在占用本核", 而从写入 `current` 到真正切走 prev 之间
        // 已可被别核观察到 (它还是本核 `current`), 故在拣中的同一刻落下. 清位只在
        // `reap_off_cpu` (见其文档).
        let next_snap = PROCESS_TABLE.with_process(next, |proc| {
            let state = proc.get_state();
            let _ = proc.set_state_safe(ProcessState::Running);
            proc.eevdf_on_cpu.store(true, Ordering::Release);
            proc.eevdf_on_cpu_cpu
                .store(crate::privileged::smp::get_current_cpu(), Ordering::Release);
            (
                proc.kernel_stack.load(Ordering::SeqCst),
                state,
                proc.group().tgid(),
                proc.group().has_exited(),
            )
        });
        if let Some((_, state, tgid, group_exited)) = next_snap {
            // L-2 取证: 即将上核的 next 已是死 TCB / 其组已整体退出. `Running`
            // 写入失败时状态原样保留, 快照读到的就是写入前的值.
            Self::redispatch_emit(&RD_SCHEDULE, "schedule", next, tgid, state, group_exited);
        }
        let next_kernel_stack = next_snap.map_or(0, |(stack, ..)| stack);
        if next_kernel_stack != 0 {
            crate::privileged::cpu::arch::set_kernel_stack(next_kernel_stack);
        }

        // 方案 B: 记录本次被切走者, 供下一次 `schedule()` 入口的 `reap_off_cpu`
        // 在确认其已离开 CPU 后完成退出回收. 必须在切换前写入.
        per_cpu.prev.store(current_pid, Ordering::SeqCst);
        per_cpu.current.store(next, Ordering::SeqCst);

        if let Some(next_ptr_raw) = next_ptr {
            // SAFETY: next_ptr_raw is valid from PROCESS_TABLE.get()
            unsafe {
                update_current_process_ptr(next_ptr_raw as u64);
            }
        }

        Self::update_user_context(next, next_kernel_stack);

        // 重新入队上一个任务 —— 仅当 prev 确实可被重新调度时才入队.
        //
        // 两个排除条件 (缺一即导致该 CPU 的 EEVDF 永久饥饿):
        // - prev 是本 CPU 的 idle 任务: idle 不属任何运行队列, 入队后
        //   `pick_eevdf_task` 会选中它, 但因其策略为 `SchedPolicy::Idle` (!= Normal)
        //   而返回 None (见 pick_eevdf_task 中"不可调度节点"分支), EEVDF 树上的普通
        //   任务再也无法被选中;
        // - prev 已不在 Running/Ready (如 `exit()` 之后的 Zombie, 或阻塞中的
        //   Blocked): 同样会被 `pick_eevdf_task` 判为不可调度而返回 None; 且把
        //   Blocked/Zombie 任务塞回 EEVDF 树/置回 Ready 与阻塞、退出语义冲突.
        // 第三个排除条件: prev 正在退出 (`exiting`) ⇒ 一律不重排, 无论状态读数
        // 是什么. 退出是单向的, 重排会把它钉死在可运行集 (reap-timeout 的
        // `[REDISPATCH] via=requeue state=Ready` 形态); 到此处它必须离开 EEVDF
        // 可运行账 (下方走 `eevdf_deactivate`).
        //
        // 内核态在 syscall/中断门内 IF=0, 退出链不会被异步抢占 —— `exiting` 只在
        // 本任务自己的最后 `schedule()` 处被观察到, 不会把"退出到一半"的任务
        // 从运行账里摘掉. 本轮退出若以 Ready/Frozen 进入, 状态先在 `exit()` 内
        // 经 `mark_zombie` 落到 Zombie, 与本条互为双保险.
        let prev_state_code = Self::prev_state_code(current_pid);
        let prev_exiting = PROCESS_TABLE
            .with_process(current_pid, |p| p.exiting.load(Ordering::Acquire))
            .unwrap_or(false);
        let prev_requeue = if prev_ptr.is_some() {
            per_cpu.idle.load(Ordering::SeqCst) != current_pid
                && (prev_state_code == 1 || prev_state_code == 2)
                && !prev_exiting
        } else {
            false
        };

        if prev_requeue {
            Self::requeue_prev(per_cpu, current_pid);
        } else if prev_ptr.is_some()
            && (prev_state_code == 3
                || prev_state_code == 4
                || prev_state_code == ProcessState::Stopped as u32
                || prev_exiting)
        {
            // prev 切走且不可重排 (Blocked / Zombie / 退出中): 离开 EEVDF 可运行集 —— 撤账.
            // 幂等: `block()` 已撤账者其 on_rq 凭证已为 false, 此处不二次扣减;
            // 旧模型缺这一步, 使 total_weight 随退出单调虚增, 均衡判定随之失真.
            Self::eevdf_deactivate(current_pid);
        }

        Some(Self::context_switch_tail(
            per_cpu,
            prev_ptr,
            next_ptr,
            next,
            current_pid,
        ))
    }

    /// 把仍在核上的当前任务从 `Ready` 复位为 `Running`.
    ///
    /// `unblock` 可能在本任务执行 `block()` 之后、真正切栈之前把它标成
    /// `Ready`; 此时快路径不换栈, 但必须在核身份保持不变. 只恢复 `Ready`,
    /// 不把 `Blocked` / `Zombie` 等不可运行状态误抬回 `Running`.
    fn restore_current_running(process: &Process) {
        if process.get_state() == ProcessState::Ready {
            let _ = process.set_state_safe(ProcessState::Running);
        }
    }

    /// 按 DL → RT → EEVDF → 负载均衡 → idle 兜底 的顺序选出下一个任务.
    fn pick_next_task(per_cpu: &'static PerCpuSched, current_pid: Pid) -> Option<Pid> {
        let mut next_pid = Self::pick_deadline_task();

        // 2. RT (FIFO/RR) —— 从 MLFQ 保留
        if next_pid.is_none() {
            per_cpu.dl_running.store(false, Ordering::SeqCst);

            let mut rt_queue = per_cpu.rt_queue.lock();

            while !rt_queue.is_empty() {
                let Some(rt_task) = rt_queue.pop_front() else {
                    klog_sched_warn!("[SCHEDULER] RT queue race condition detected");
                    break;
                };
                let rt_pid = rt_task.pid;

                let alive = PROCESS_TABLE
                    .with_process(rt_pid, |p| {
                        p.get_state() != ProcessState::Zombie && !p.exiting.load(Ordering::Acquire)
                    })
                    .unwrap_or(false);

                if !alive {
                    continue;
                }

                match rt_task.policy {
                    SchedPolicy::Fifo => {
                        next_pid = Some(rt_pid);
                        per_cpu.rt_running.store(true, Ordering::SeqCst);
                        per_cpu
                            .fifo_watchdog
                            .store(RT_FIFO_WATCHDOG, Ordering::SeqCst);
                        break;
                    }
                    SchedPolicy::Rr => {
                        next_pid = Some(rt_pid);
                        per_cpu.rt_running.store(true, Ordering::SeqCst);
                        let mut updated_rt = rt_task;
                        updated_rt.time_slice_remaining = RT_TIME_SLICE;
                        rt_queue.push_back(updated_rt);
                        break;
                    }
                    _ => {
                        // RT 队列里降级出的任务早已在可运行记账中: 按 Requeue 重投,
                        // 不得把它当唤醒重发睡眠信用 / 重置切片.
                        Self::eevdf_enqueue(rt_pid, PlacementKind::Requeue);
                        per_cpu.rt_running.store(false, Ordering::SeqCst);
                        break;
                    }
                }
            }

            if next_pid.is_none() {
                per_cpu.rt_running.store(false, Ordering::SeqCst);
            }
        }

        // 3. EEVDF (EEVDF: 合格前缀 + 最小 `(vd, pid)`) —— 取代 MLFQ 用于 SCHED_NORMAL
        if next_pid.is_none() {
            next_pid = Self::pick_eevdf_task();
        }

        // 4. 本地无候选时进行负载均衡
        if next_pid.is_none() && crate::privileged::smp::is_enabled() {
            Self::load_balance();
            next_pid = Self::pick_eevdf_task();
        }

        // 5. 每 CPU idle 任务兜底 —— 保证 schedule() 在运行期永不为 None
        //
        // 真实内核不会因"无任务可运行"而结束运行: 本地没有可调度任务时运行
        // 本 CPU 的 idle 任务 (等待中断/事件唤醒其它任务). 整机退出只由测试
        // 框架 (privileged::debug 的 qemu_exit) 承担, 不属调度器职责.
        if next_pid.is_none() {
            let idle_pid = per_cpu.idle.load(Ordering::SeqCst);
            // 优先保持 current: 运行队列中无其它候选, 但本核 current 仍是可运行的
            // 非 idle 任务 (Running/Ready) 时, 切到 idle 会白白让出 CPU 并令 current
            // 经 `prev_requeue` 重新入队 —— 对"从未入过 EEVDF 队列"的任务 (如 boot 的
            // init) 而言不入树 / 不计 `total_weight`, 之后 `pick_eevdf_task` / `has_runnable`
            // 均判空, 该任务永久饥饿 (boot 流程被丢弃, 双核同闲挂死).
            // 仅当 current 已不可运行 (Created/Blocked/Zombie) 或本核就是 idle 时,
            // 才回退到 idle 等待中断.
            let keep_current = current_pid != 0
                && idle_pid != 0
                && current_pid != idle_pid
                && PROCESS_TABLE
                    .with_process(current_pid, |p| {
                        let s = p.get_state();
                        (s == ProcessState::Running || s == ProcessState::Ready)
                            && !p.exiting.load(Ordering::Acquire)
                    })
                    .unwrap_or(false);
            if keep_current {
                next_pid = Some(current_pid);
            } else if idle_pid != 0 {
                next_pid = Some(idle_pid);
            }
        }

        next_pid
    }

    /// 把 `current_pid` 的进程状态编码为数值 (1=Running, 2=Ready, 3=Blocked,
    /// 4=Zombie, 5=其它; 进程表中不存在时为 9), 供 `schedule` 判定是否重排.
    fn prev_state_code(current_pid: Pid) -> u32 {
        PROCESS_TABLE
            .with_process(current_pid, |p| {
                let s = p.get_state();
                if s == ProcessState::Running {
                    1u32
                } else if s == ProcessState::Ready {
                    2u32
                } else if s == ProcessState::Blocked {
                    3u32
                } else if s == ProcessState::Zombie {
                    4u32
                } else {
                    5u32
                }
            })
            .unwrap_or(9)
    }

    /// 把被切走 (prev) 且仍可运行的任务重新放回其所属队列, 并置回 `Ready`.
    fn requeue_prev(per_cpu: &'static PerCpuSched, current_pid: Pid) {
        let was_dl = per_cpu.dl_running.load(Ordering::SeqCst);
        let was_rt = per_cpu.rt_running.load(Ordering::SeqCst);

        if was_dl {
            let dl_info =
                PROCESS_TABLE.with_process(current_pid, |p| p.dl_abs.load(Ordering::Acquire));
            if let Some(dl_abs) = dl_info {
                // 拣出仅为选候选, 任务仍属可运行集: reinsert 只放回树上,
                // DlRunQueue 无平行计数器 (IC2: 树即真相).
                per_cpu.dl_rq.lock().reinsert(current_pid, dl_abs);
            }
        } else if was_rt {
            let rt_info = PROCESS_TABLE
                .with_process(current_pid, |p| (p.get_rt_priority(), p.get_sched_policy()));
            if let Some((rt_priority, policy)) = rt_info
                && policy != SchedPolicy::Fifo
            {
                let mut rt_queue = per_cpu.rt_queue.lock();
                let mut inserted = false;
                for i in 0..rt_queue.len() {
                    if rt_queue[i].rt_priority < rt_priority {
                        rt_queue.insert(
                            i,
                            RtTaskInfo {
                                pid: current_pid,
                                rt_priority,
                                policy,
                                time_slice_remaining: RT_TIME_SLICE,
                            },
                        );
                        inserted = true;
                        break;
                    }
                }
                if !inserted {
                    rt_queue.push_back(RtTaskInfo {
                        pid: current_pid,
                        rt_priority,
                        policy,
                        time_slice_remaining: RT_TIME_SLICE,
                    });
                }
            }
        } else {
            // prev 落地 (P-21): 走搬定唯一入口的 `owner_landing` 形态 —— 认领凭证 +
            // 去重 + 记账 + 落点回写 (IC1) 在同一段持锁期内一次闭合. 旧的裸
            // `requeue` 两头都缺: 不动账 (屏障窗口内被 `block()` 撤过账者会把权重
            // 漏在 `total_weight` 外), 也不去重 (并发插入即同一棵树两个节点).
            //
            // 返回 false = 归属没抢到 (有人正搬它): 不重试也不强行落账 —— 保持
            // `Ready 且不在队`, 由本核下一次切换入口清屏障时 (`reap_off_cpu`) 补投.
            let _ = Self::eevdf_place_on_inner(
                current_pid,
                crate::privileged::smp::get_current_cpu(),
                true,
                PlacementKind::Requeue,
            );
        }
        let ready_snap = PROCESS_TABLE.with_process(current_pid, |p| {
            let state = p.get_state();
            let owner = p.eevdf_rq_cpu.load(Ordering::Acquire);
            let this_cpu = crate::privileged::smp::get_current_cpu();
            // P-78: 跨核搬动已被 `place_locked` 的 running 账判据拒收 —— 若任务
            // 此刻已 Running 且归属仍在别核 (pick 窗口: 它已拣中, 只是 current
            // 尚未写入), 状态推进归那个核, 本核再写 Ready 会把正在运行的任务
            // 打回就绪; 随后它的 `block()` 就是非法的 Ready→Blocked, 阻塞被吞.
            let foreign_running =
                state == ProcessState::Running && owner != NO_RQ_CPU && owner != this_cpu;
            let failed = if foreign_running {
                false
            } else {
                p.set_state_safe(ProcessState::Ready).is_err()
            };
            (failed, state, p.group().tgid(), p.group().has_exited())
        });
        if let Some((failed, state, tgid, group_exited)) = ready_snap
            && failed
        {
            // L-2 取证: 置回 Ready 被状态机拒绝 (死 TCB), 或组已整体退出却仍在
            // 重排 —— 两种形态都记一行, 判据口径见 `redispatch_emit`.
            Self::redispatch_emit(
                &RD_REQUEUE,
                "requeue",
                current_pid,
                tgid,
                state,
                group_exited,
            );
        }
    }

    /// 更新切换目标的用户页表与内核栈顶页 (KPTI-08), 使 syscall/中断返回用户态时
    /// 从 [`gs:USER_PML4_OFF`] 读取到正确的进程用户页表.
    ///
    /// K-06: 页表权威来源是 `Process.cr3`。`CLONE_THREAD` 线程没有
    /// `UserProcess` 镜像, 旧实现以镜像存在为门条件, 切到线程时会沿用上一个
    /// 任务的 cr3; 镜像现仅作 `current` 查询缓存, 缺失即置 `None`
    /// (唯一消费方 `try_expand_user_stack` 按"无当前镜像" fail-closed)。
    fn update_user_context(next: Pid, next_kernel_stack: u64) {
        super::user_proc::USER_PROC_MANAGER
            .set_current(super::user_proc::USER_PROC_MANAGER.get(next));
        let user_cr3 = PROCESS_TABLE
            .with_process(next, |p| p.cr3.load(Ordering::SeqCst))
            .unwrap_or(0);
        if user_cr3 == 0 {
            // 内核线程 / idle: 必须清掉本核显式用户根，否则 get_current_pml4
            // 会读到上一个用户任务的根表；入口内核根同步回全局 KERNEL_PML4.
            #[cfg(target_arch = "x86_64")]
            // SAFETY: 当前处于调度器临界区, 独占本核 per-CPU GDT 槽; 写入 0 与
            // 全局内核 PML4 物理地址均为该 setter 契约允许的值.
            unsafe {
                crate::privileged::arch::gdt::gdt_set_user_cr3(0);
                crate::privileged::arch::gdt::gdt_set_kernel_cr3(
                    crate::privileged::mm::get_kernel_pml4(),
                );
            }
            return;
        }
        // SAFETY: user_cr3 来自 PROCESS_TABLE 的权威 Process, 是目标进程有效
        // 用户页表 PML4 物理地址; 当前处于调度器临界区, 独占访问本核 per-CPU 数据.
        #[cfg(target_arch = "x86_64")]
        unsafe {
            // K-1c: 所有任务的内核态 CR3 统一为全局 KERNEL_PML4；用户根仍按
            // 进程切换，供 KPTI 出口与用户内存访问使用。
            crate::privileged::arch::gdt::gdt_set_kernel_cr3(
                crate::privileged::mm::get_kernel_pml4(),
            );
            crate::privileged::arch::gdt::gdt_set_user_cr3(user_cr3);
            // B 批起不再向用户页表追加任务内核栈顶页: TSS.RSP0 固定指向
            // per-CPU entry stack, 用户态入口帧先落入口栈, 再由入口汇编搬到
            // 任务栈; 用户出口在 per-CPU trampoline 栈重建 iretq 帧.
        }
        let _ = (user_cr3, next_kernel_stack);
    }

    /// TM-3: 在切换装载目标用户页表前, 把本核加入目标根 `/proc` 活跃 CPU 集合.
    ///
    /// 必须在 `CR3`/`TTBR0` 实际写入**之前**完成 (`SeqCst` 置位), 使页表修改侧读活跃
    /// 位图时与本核装载形成配对屏障; 内核线程/idle (`cr3==0` 或 `is_kernel()`) 不登记.
    ///
    /// # Safety
    ///
    /// `next_ptr` 必须指向 `PROCESS_TABLE` 中活动 `Process` 的上下文, 且调用方处于
    /// 中断关闭的调度临界区 (本函数只读条目字段并置位全局原子位图).
    #[inline]
    unsafe fn mark_switch_active_root(next_ptr: Option<*mut Process>) {
        let Some(np) = next_ptr else {
            return;
        };
        // SAFETY: np 来自 `PROCESS_TABLE.get(next)` 的活动条目, 当前处于关中断
        // 调度临界区, 条目在切换完成前不会被并发回收; 只读 is_kernel 与原子 cr3.
        let p = unsafe { &*np };
        if p.is_kernel() {
            return;
        }
        let root = p.cr3.load(Ordering::Acquire);
        if root != 0 {
            crate::privileged::smp::tlb_active::mark_current_cpu_active(root);
        }
    }

    /// TM-2: aarch64 切换前刷新目标上下文的 TTBR0 视图根与 ASID 活跃标记.
    ///
    /// 内核线程 / idle（`cr3==0` 或 `is_kernel()`）清除本核活跃根；用户进程
    /// 注册/复用 ASID 并把 `@136=root|ASID`、`@104=EL1 视图根|ASID` 写入目标
    /// 上下文，随后 `context_switch_asm` 只按需写 TTBR0，不再全量刷 TLB.
    ///
    /// # Safety
    ///
    /// `next_ptr`/`next_ctx` 必须指向 `PROCESS_TABLE` 中活动 `Process` 的上下文，
    /// 且调用方处于中断关闭的调度临界区（本函数仅写目标上下文，不构造别名）.
    #[cfg(target_arch = "aarch64")]
    unsafe fn prepare_aarch64_switch(
        next_ptr: Option<*mut Process>,
        next_ctx: *mut ProcessContext,
    ) {
        let Some(np) = next_ptr else {
            return;
        };
        // SAFETY: np 来自 `Option::Some` 解包，其来源为 `schedule` 从
        // `PROCESS_TABLE.get(next)` 取出的活动条目；此刻处于关中断的调度临界区，
        // 该条目在切换完成前不会被并发回收，读其 `cr3` 不会悬垂.
        let p = unsafe { &*np };
        let root = p.cr3.load(Ordering::Acquire);
        if p.is_kernel() || root == 0 {
            crate::privileged::mm::asid_aarch64::clear_current_cpu_active();
            return;
        }
        if let Some(ttbr0) = crate::privileged::mm::asid_aarch64::activate_current_cpu(root) {
            // SAFETY: next_ctx 指向同一个 `Process` 条目内的 `ProcessContext`
            // 字段（与上面的 `next_ptr` 同源），调度临界区关中断，当前核独占
            // 写该上下文槽位，不存在并发读写或释放.
            unsafe {
                (*next_ctx).fpu_pad = ttbr0;
            }
            if let Some(view) = crate::privileged::mm::view_ttbr0_for_root(root) {
                // SAFETY: 同一个 `next_ctx` 指向的活动 `ProcessContext`，关中断
                // 临界区内当前核独占写入 `es` 槽，无并发访问.
                unsafe {
                    (*next_ctx).es = view;
                }
            }
        } else {
            crate::klog_error!("[ASID] scheduler 激活用户根失败 root=0x{:x}", root);
        }
    }

    /// 上下文切换收尾: 切到 `next`, 或在本核无可保存 prev 时单向切换保活.
    fn context_switch_tail(
        per_cpu: &'static PerCpuSched,
        prev_ptr: Option<*mut Process>,
        next_ptr: Option<*mut Process>,
        next: Pid,
        current_pid: Pid,
    ) -> Pid {
        // SAFETY: `prev_ptr` 来自调用方 `schedule()` 的 `PROCESS_TABLE.get(prev)`;
        // 本函数运行在 `schedule()` 首行 `interrupt_disable()` 之后的本核临界区内,
        // 且 prev 已摘离运行队列 ⇒ 此处只取 `context` 字段地址, 不构造引用.
        let prev_ctx_ptr = prev_ptr.map_or(core::ptr::null_mut(), |p| unsafe {
            (&raw mut (*p).context).cast::<Mutex<ProcessContext>>()
        });

        let next_ctx_ptr = next_ptr.map_or(core::ptr::null_mut(), |p| {
            // SAFETY: next_ptr 来自 PROCESS_TABLE.get(), 它返回指向活动
            // Process 的合法指针. 这里只取 context 字段的可写地址 (get_mut_unchecked
            // 需要 `&mut self`), 与上方 prev 同源同权限.
            unsafe { (&raw mut (*p).context).cast::<Mutex<ProcessContext>>() }
        });

        // aarch64 用户态可直接写 TPIDR_EL0, 内核 `tls_base` 可能滞后; 切走前
        // 先把当前真实值收回 prev, 避免下次切回时用 0 覆盖 glibc 主线程 TLS.
        #[cfg(target_arch = "aarch64")]
        if let Some(p) = prev_ptr {
            // SAFETY: prev_ptr 来自 PROCESS_TABLE.get(), 处于中断关闭的调度器
            // 临界区, 该条目不被并发卸载; 只写原子字段.
            unsafe {
                (*p).tls_base
                    .store(crate::arch!(read_user_tls_base()), Ordering::Release);
            }
        }

        // 切换目标的用户态 TLS 基址: 由切换汇编在装载 fs 段选择子之后写入
        // IA32_FS_BASE (aarch64 侧在切换前写 TPIDR_EL0). 读取发生在中断关闭的
        // 调度器临界区内, 目标任务此刻不在任何 CPU 上运行, 原子读取无竞争.
        let next_tls_base = next_ptr.map_or(0, |p| {
            // SAFETY: next_ptr 来自 PROCESS_TABLE.get(), 指向活动 Process;
            // 本函数运行在 cli 临界区, 该条目不参与并发卸载.
            unsafe { (*p).tls_base.load(Ordering::Acquire) }
        });

        // `context_switch` 会在**本任务稍后被重新调度上核时返回** —— 恢复点即
        // 其后代码, 且执行时用的是本任务自身的栈上局部变量 (`next`/`current_pid`
        // 均为本次切换的陈旧值). 故**不能**以"执行到切换段之后"推断未发生切换;
        // 必须用 `switched` 标志区分"恢复路径"与"真·未切换".
        let switched = !prev_ctx_ptr.is_null();
        if switched {
            // 关键修复 (B05-55): 不能持 MutexGuard 调 context_switch.
            // process_switch_asm 切到 next 后本处暂不执行 (待本任务被重新调度上核
            // 才从其后继续), 若持 Guard 则其 Drop 要等到恢复之后才可能执行, 期间
            // prev 的 context 锁泄漏 → 本任务被重新调度上核后 p.context.lock()
            // (如 proc_save_user_regs) 自旋死锁.
            // 改用 get_mut_unchecked 裸访问: 单核 + process_switch_asm 开头 cli
            // 保证切换期间无并发访问.
            // SAFETY: prev/next_ptr 均派生自 PROCESS_TABLE 中活动的 Process 条目;
            // 单核 + cli 排他, 详见 get_mut_unchecked 文档.
            unsafe {
                let prev_ctx = core::ptr::addr_of_mut!(*((&mut *prev_ctx_ptr).get_mut_unchecked()));
                let next_ctx = core::ptr::addr_of_mut!(*((&mut *next_ctx_ptr).get_mut_unchecked()));
                // TM-3: 装载目标页表前置位活跃根, 再按架构准备 ASID/视图或取证.
                Self::mark_switch_active_root(next_ptr);
                // TM-2: aarch64 在切换前激活目标 ASID 并刷新目标上下文 TTBR0 视图.
                #[cfg(target_arch = "aarch64")]
                Self::prepare_aarch64_switch(next_ptr, next_ctx);
                // Phase 2 取证: 用户上下文若 cs=0x23 但 rip/rsp 不在用户区
                // (典型 RIP=0x3), 在切过去之前 fail-closed, 避免 iretq 后在
                // ring0 触发 #UD 并把进程表锁留成死锁.
                // host-test 豁免: 校验护栏护的是 `process_switch_asm` 的 iretq
                // 恢复路径 (host 上是 mock), 且 fail-closed 的 fatal 落点是串口
                // 端口 I/O + halt, 在宿主进程里执行必 SIGSEGV; host 用例用
                // `Process::new` 的合成上下文 (cs=0) 跑调度语义, 不属于取证面.
                #[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
                {
                    crate::privileged::idt::forensic::record_switch_target(u64::from(next));
                    crate::privileged::idt::forensic::validate_process_context(
                        u64::from(next),
                        &*next_ctx,
                    );
                }
                crate::arch!(context_switch(
                    prev_ctx.cast::<u8>(),
                    next_ctx.cast::<u8>(),
                    next_tls_base
                ));
            }
            // 恢复路径: 本任务已被重新调度上核, 本次切换早已由"切走本任务的那次
            // schedule()"完成. 仅做 RCU 收尾并按原语义返回 (返回值调用方不依赖).
            crate::privileged::sync::rcu::rcu_note_quiescent_state();
            return next;
        }

        // 能执行到此处 ⇔ `prev_ctx_ptr` 为 null —— 本次**未发生**上下文切换.
        // - `current_pid == 0`: 引导路径 (本 CPU 尚无 current), 无 prev 可保存,
        //   把 next 返回给调用方即可.
        // - `current_pid != 0`: 不变式违反 —— 当前进程的 PCB 在表中不可解析, 其
        //   内核栈可能已释放, **绝不能返回** (返回即回到已失效上下文 = UAF, 正是
        //   "exit 后返回用户态" 的直接机理). 此处丢弃该上下文 (寄存器写入本 CPU
        //   scratch), 单向切到 next 保活; 绝不静默改写 current 后返回.
        // 方案 B 的 `exiting` 自引用已使本分支在 `current_pid != 0` 时不可达,
        // 保留兜底仅为"故障不静默".
        crate::privileged::sync::rcu::rcu_note_quiescent_state();
        if current_pid == 0 {
            return next;
        }
        crate::klog_error!(
            "[SCHED] invariant violated: current pid={} not in table; one-way switch to {}",
            current_pid,
            next
        );
        // SAFETY: next_ptr 来自 PROCESS_TABLE.get(next) 且上面已判非 None; 调用方
        // `schedule()` 首行 `interrupt_disable()` 已关本核中断, 切换期间无并发访问.
        // scratch 为本 CPU 私有槽, 仅承接被丢弃的 prev 寄存器 (其内容不会被读回).
        let next_tls_base = next_ptr.map_or(0, |p| {
            // SAFETY: next_ptr 来自 PROCESS_TABLE.get(), 指向活动 Process;
            // 本函数运行在 cli 临界区, 该条目不参与并发卸载.
            unsafe { (*p).tls_base.load(Ordering::Acquire) }
        });
        // SAFETY: 本块是「prev PCB 在表中不可解析」的兜底单向切换。`next_ctx_ptr`
        // 由 `next_ptr` 经 `addr_of!((*p).context)` 取得, 而 `next_ptr` 来自调用方
        // `schedule()` 的 `PROCESS_TABLE.get(next)`, 该处判 None 即提前返回 ⇒ 非空
        // 且指向活动 Process。`get_mut_unchecked()` 绕过 Mutex 取锁是有意为之
        // (B05-55: 不得持 MutexGuard 跨 context_switch), 排他依据是 `schedule()`
        // 首行 `interrupt_disable()` 关本核中断 (仅提前返回分支恢复) 与 next 的
        // `eevdf_on_cpu` 投送屏障 (见 process.rs 该字段文档: 拣中即置位, 确认离核
        // 才清) ⇒ 切换期间无并发访问该上下文。
        // `scratch_ctx` 是本 CPU 私有 `RacyCell<ProcessContext>`, 只承接被丢弃的
        // prev 寄存器, 内容不会被读回; `addr_of!` / `addr_of_mut!` 只取地址不构造
        // 引用。`context_switch` 保存旧上下文后切入 next, 不返回本块之后。
        unsafe {
            let next_ctx = core::ptr::addr_of_mut!(*((&mut *next_ctx_ptr).get_mut_unchecked()));
            // TM-3: 单向切换同样在装载页表前置位活跃根.
            Self::mark_switch_active_root(next_ptr);
            // TM-2: 单向切换同样可能切到用户进程，需刷新 ASID/视图上下文.
            #[cfg(target_arch = "aarch64")]
            Self::prepare_aarch64_switch(next_ptr, next_ctx);
            #[cfg(target_arch = "x86_64")]
            {
                crate::privileged::idt::forensic::record_switch_target(u64::from(next));
                crate::privileged::idt::forensic::validate_process_context(
                    u64::from(next),
                    &*next_ctx,
                );
            }
            let scratch_ctx = per_cpu.scratch_ctx.map_mut(|c| core::ptr::addr_of_mut!(*c));
            crate::arch!(context_switch(
                scratch_ctx.cast::<u8>(),
                next_ctx.cast::<u8>(),
                next_tls_base
            ));
        }
        // context_switch 永不返回; 以下仅为类型收尾.
        next
    }

    /// 当前任务是否在入睡前被并发唤醒 (已翻成 `Ready` 且仍占着本核).
    fn woken_while_current(current_pid: Pid) -> bool {
        PROCESS_TABLE
            .with_process(current_pid, |p| {
                p.get_state() == ProcessState::Ready && p.eevdf_on_cpu.load(Ordering::Acquire)
            })
            .unwrap_or(false)
    }

    /// 双核防重入: 若 `next` 已被其他核占为 current 或仍带 `eevdf_on_cpu` 屏障,
    /// 本轮放弃切换该任务并退回本核 idle; `None` 表示无 idle 可退, 调用方直接放弃.
    fn resolve_double_dispatch(per_cpu: &PerCpuSched, current_pid: Pid, next: Pid) -> Option<Pid> {
        let my_cpu = crate::privileged::smp::get_current_cpu();
        let online = crate::privileged::smp::get_cpu_count();
        let mut other_cpu = u32::MAX;
        for cpu in 0..online {
            if cpu != my_cpu && per_cpu_for(cpu).current.load(Ordering::SeqCst) == next {
                other_cpu = cpu;
                break;
            }
        }
        let next_on_cpu = PROCESS_TABLE
            .with_process(next, |p| {
                (
                    p.eevdf_on_cpu.load(Ordering::Acquire),
                    p.eevdf_on_cpu_cpu.load(Ordering::Acquire),
                )
            })
            .unwrap_or((false, 0));
        if next == current_pid || (other_cpu == u32::MAX && !next_on_cpu.0) {
            return Some(next);
        }
        if DOUBLE_RUN_DIAG.fetch_add(1, Ordering::Relaxed) < 32 {
            crate::klog_err!(
                Process,
                "[SCHED] DOUBLE-DISPATCH blocked pid={} next_cpu={} other_current_cpu={} on_cpu={} owner={}",
                next,
                my_cpu,
                other_cpu,
                u8::from(next_on_cpu.0),
                next_on_cpu.1
            );
        }
        let idle_pid = per_cpu.idle.load(Ordering::SeqCst);
        if idle_pid == 0 || idle_pid == next {
            return None;
        }
        Some(idle_pid)
    }

    /// 方案 B: 在 `schedule()` 入口完成上一轮被切走任务的退出回收.
    ///
    /// 调用时机保证: 本函数运行在**新任务**上下文中, 即被切走者 (prev) 的上下文
    /// 切换已经完成 —— 它确已离开 CPU, 且退出进程为 Zombie (不入任何运行队列)
    /// 不会再次上核. 此时释放 `exit()` 持有的自引用: 若父进程已 `wait4` 收割
    /// (置位 `pending_free`), 引用归零即完成 PCB / 内核栈 / 用户页表的最终释放;
    /// 若尚未收割, 仅自引用归零, PCB 保留至父进程收割 (由 `remove_and_free`
    /// 看到引用归零而释放).
    ///
    /// 仅对"退出中"(`exiting`) 的 prev 释放自引用; 普通被抢占任务仍可运行 (可能
    /// 迁移到其它核), 绝不能在此误减其引用计数.
    ///
    /// 同时这里是 [`Process::eevdf_on_cpu`] 投送屏障的**唯一清位点** (语义同 Linux
    /// `finish_task_switch` 的 `prev->on_cpu = 0`): 只有在本函数被执行时, "prev 已
    /// 离开 CPU" 才是**被确证**的事实 —— 提前清位等于允许别核在上下文未保存完时
    /// 把它投进树, 两个核即交叠使用同一块进程内核栈.
    ///
    /// 清位后紧接一次补投: 屏障期只搬了状态而未入树的 `Ready` 任务 (投送屏障的
    /// 延迟投送支, 或 prev 收尾认领失败) 在此落地; 若 prev 收尾已就地入树, 其
    /// `eevdf_on_rq` 为 true, 本支自然跳过.
    fn reap_off_cpu(per_cpu: &PerCpuSched) {
        let prev = per_cpu.prev.swap(0, Ordering::SeqCst);
        if prev == 0 {
            return;
        }
        let my_cpu = crate::privileged::smp::get_current_cpu();
        // 锁序 PROCESS_TABLE 单独加锁 (不持 rq 锁): 补投走 `eevdf_place_on`, 它自己取
        // `eevdf_rq` 锁, 在本闭包里取会构成 `with_process` 重入 (同核自死锁).
        let snap = PROCESS_TABLE.with_process(prev, |p| {
            let on_cpu = p.eevdf_on_cpu.load(Ordering::Acquire);
            let owner_cpu = p.eevdf_on_cpu_cpu.load(Ordering::Acquire);
            let claimed_here = on_cpu && owner_cpu == my_cpu;
            if claimed_here {
                p.eevdf_on_cpu.store(false, Ordering::Release);
                p.eevdf_on_cpu_cpu
                    .store(super::process::NO_RQ_CPU, Ordering::Release);
            }
            // 本函数只对确已上过核的 prev 执行 —— 这正是 `eevdf_placed_once` 的
            // 第二个置位点: 下方补投腿的归属认领只有 32 次有界重试, 持有方被
            // 宿主抢占时可能耗尽而放弃. 若该任务此前从未入过队 (首个用户进程
            // 的首次切换), 没有这个标记, tick 恢复网会把它判为"创建方尚未激活"
            // 而永久漏救 (P-78 的静默挂死同类形态).
            p.eevdf_placed_once.store(true, Ordering::Release);
            (
                p.get_state(),
                p.eevdf_on_rq.load(Ordering::Acquire),
                p.get_sched_policy(),
                p.exiting.swap(false, Ordering::AcqRel),
                claimed_here,
                p.eevdf_on_cpu.load(Ordering::Acquire),
            )
        });
        let Some((state, on_rq, policy, was_exiting, claimed_here, still_on_cpu)) = snap else {
            return;
        };
        if was_exiting {
            PROCESS_TABLE.dec_ref_and_maybe_free(prev);
        }
        // 补投: 只针对 EEVDF 可运行集 (RT/DL 的 `eevdf_on_rq` 恒为 false, 不据此判据);
        // idle 任务不属任何运行队列 (见 `schedule()` 的 prev 排除条件), 同样跳过.
        if claimed_here
            && !still_on_cpu
            && state == ProcessState::Ready
            && !on_rq
            && policy == SchedPolicy::Normal
            && !was_exiting
            && per_cpu.idle.load(Ordering::SeqCst) != prev
        {
            let _ = Self::eevdf_place_on(
                prev,
                crate::privileged::smp::get_current_cpu(),
                PlacementKind::Requeue,
            );
        }
    }

    /// 本核当前任务 pid; 无任务 (pid 0) 时返回 `None`
    #[must_use]
    pub fn current() -> Option<Pid> {
        let pid = per_cpu().current.load(Ordering::SeqCst);
        if pid == 0 { None } else { Some(pid) }
    }

    /// 只读取证: 指定核当前任务的 pid. **不取任何锁** —— 供心跳/停摆取证在
    /// 中断上下文调用, 那里严禁抢调度器或进程表锁 (本核被中断时可能正持锁,
    /// 抢锁即自等死锁).
    #[must_use]
    pub fn current_on(cpu: u32) -> Option<Pid> {
        if cpu as usize >= crate::privileged::config::MAX_CPUS {
            return None;
        }
        let pid = per_cpu_for(cpu).current.load(Ordering::SeqCst);
        if pid == 0 { None } else { Some(pid) }
    }

    /// L-2 取证的唯一发射点: 判据成立时输出一行 `[REDISPATCH]` 并消费站点预算.
    ///
    /// 判据: TCB 已不可运行 (`Zombie`/`Terminated`) 或其线程组已整体退出;
    /// 二者皆否时既不发射也不消费预算. 返回本次是否真的发射 —— host 侧单测
    /// 以它反证"过滤 + 有界"两条语义 (host-test 下 klog 为 no-op, 打印不可观测).
    ///
    /// **发射点约束** (`docs/explain/ref-lock-order.md`): 调用方必须不持进程表锁
    /// 与运行队列锁. 串口写出的持锁窗口会撑在层级 7/8 的临界区内, 故所有站点都
    /// 把判据快照留在锁内、把本函数调用排在锁释放之后.
    pub(super) fn redispatch_emit(
        budget: &AtomicU64,
        via: &'static str,
        pid: Pid,
        tgid: Pid,
        state: ProcessState,
        group_exited: bool,
    ) -> bool {
        let dead = matches!(state, ProcessState::Zombie | ProcessState::Terminated);
        if !dead && !group_exited {
            return false;
        }
        if budget.fetch_add(1, Ordering::Relaxed) >= REDISPATCH_PRINT_BUDGET {
            return false;
        }
        crate::klog_info!(
            Process,
            "[REDISPATCH] via={} pid={} tgid={} state={} gexit={}",
            via,
            pid,
            tgid,
            state.name(),
            u8::from(group_exited)
        );
        true
    }

    /// 读进程表取 L-2 判据快照, 在锁外判定是否发射; 进程已不在表内即跳过.
    fn redispatch_probe(budget: &AtomicU64, via: &'static str, pid: Pid) -> bool {
        let snap = PROCESS_TABLE.with_process(pid, |proc| {
            (
                proc.get_state(),
                proc.group().tgid(),
                proc.group().has_exited(),
            )
        });
        match snap {
            Some((state, tgid, group_exited)) => {
                Self::redispatch_emit(budget, via, pid, tgid, state, group_exited)
            }
            None => false,
        }
    }

    /// 本核当前任务的 `Process` 指针; 无任务或 pid 不存在时返回 `None`
    pub fn get_current_process() -> Option<*mut Process> {
        let pid = per_cpu().current.load(Ordering::SeqCst);
        if pid == 0 {
            None
        } else {
            PROCESS_TABLE.get(pid)
        }
    }

    /// 阻塞本核当前任务: 置 `Blocked`、记录阻塞原因并撤出可运行集
    pub fn block(reason: BlockReason) {
        let per_cpu = per_cpu();
        if let Some(pid) = Self::current() {
            PROCESS_TABLE.with_process(pid, |proc| {
                // P-78: 原因先于状态发布. 退出侧等待者扫描 (get_state 为 SeqCst
                // 读, 状态 store 为 Release) 以"看到 Blocked"为前提再读原因;
                // 先写原因保证其随状态一并可见, 不出现 Blocked + 旧原因被漏扫.
                proc.block_reason.store(reason as u32, Ordering::SeqCst);
                let _ = proc.set_state_safe(ProcessState::Blocked);
            });
            // IC2/IC4: 阻塞即离开可运行集 —— 摘节点 + 撤账. 树上只留可运行
            // 任务, `is_empty()` 与 `pick_eevdf` 的合格集合才与真实可运行集一致.
            Self::eevdf_deactivate(pid);
            per_cpu.need_reschedule.store(true, Ordering::SeqCst);
        }
    }

    /// 撤销本核当前任务刚刚置下的 [`Self::block`] 阻塞态 (尚在核上时).
    ///
    /// 只供「置 Blocked 后复核完成/中断纪元, 发现无需睡眠」的等待循环使用:
    /// - 仍为 `Blocked`: 经状态机转 `Ready` 再转 `Running`, 清掉超时死线与
    ///   阻塞原因, 任务不在运行队列上, 可继续执行;
    /// - 已被并发完成中断唤醒为 `Ready` (已在运行队列): 不抢占调度结果,
    ///   返回 [`BlockCancelOutcome::AlreadyAwake`], 由调用方走正常 `finish`
    ///   入睡/唤醒收尾, 避免把在树节点留在队列上造成重复入队.
    #[must_use]
    pub fn cancel_block(pid: Pid) -> BlockCancelOutcome {
        let current = Self::current().unwrap_or(0);
        if pid == 0 || current != pid {
            return BlockCancelOutcome::NotCurrent;
        }
        PROCESS_TABLE
            .with_process(pid, |p| {
                let state = p.get_state();
                if state == ProcessState::Ready {
                    return BlockCancelOutcome::AlreadyAwake;
                }
                if state == ProcessState::Running {
                    return BlockCancelOutcome::AlreadyRunning;
                }
                if state != ProcessState::Blocked {
                    return BlockCancelOutcome::NotCurrent;
                }
                p.sleep_until.store(0, Ordering::SeqCst);
                p.block_reason
                    .store(BlockReason::Unknown as u32, Ordering::SeqCst);
                if p.set_state_safe(ProcessState::Ready).is_err() {
                    return BlockCancelOutcome::NotCurrent;
                }
                if p.set_state_safe(ProcessState::Running).is_err() {
                    return BlockCancelOutcome::NotCurrent;
                }
                BlockCancelOutcome::Canceled
            })
            .unwrap_or(BlockCancelOutcome::NotCurrent)
    }

    /// 作业控制停止: 把任务摘出可运行集 (`Stopped` 状态由调用方经状态机写入).
    ///
    /// 与 [`Self::block`] 同一撤账口径, 只是状态不同 —— 停止态必须**真的离开
    /// 运行队列**, 否则下一轮 `pick_next_task` 会把一个 `Stopped` 任务选上核,
    /// 而 `set_state_safe(Running)` 会拒绝, 于是它以停止态执行用户代码.
    pub fn deactivate_stopped(pid: Pid) {
        Self::eevdf_deactivate(pid);
        per_cpu().need_reschedule.store(true, Ordering::SeqCst);
    }

    /// 唤醒任务: 按策略重新放入运行队列 (已在可运行记账中的任务不重复投送)
    pub fn unblock(pid: Pid) {
        Self::unblock_inner(pid, false);
    }

    /// `SIGCONT` 专用: 把**作业控制停止**的任务拉回可运行集.
    ///
    /// 与 [`Self::unblock`] 的唯一差别是选集接受 `Stopped` —— 普通的唤醒点
    /// (I/O 完成 / futex / 睡眠到期) 都不该唤醒一个被停止的进程, 只有 `SIGCONT`
    /// 可以. 用一个独立入口而不是给 `unblock` 加 `Stopped` 选集, 是为了让
    /// "谁能恢复停止态"在调用图上是可数的.
    pub fn resume_stopped(pid: Pid) {
        Self::unblock_inner(pid, true);
    }

    /// 唤醒主体; `allow_stopped` 只接受来自 `SIGCONT` 的调用.
    fn unblock_inner(pid: Pid, allow_stopped: bool) {
        let snap = PROCESS_TABLE.with_process(pid, |proc| {
            let state = proc.get_state();
            // 唤醒判据取"是否已在可运行记账中", 而非只看状态: 旧实现
            // "状态非 Blocked/Frozen 即返回 None" 会吞掉"Ready 但未入队"的
            // 唤醒, 使该任务在队列外永久隐形 (实测 boot 期 unb-skip).
            // Running (已在核上) / Created (尚未启动) / Zombie / Terminated
            // 一律不投送.
            //
            // 本闭包**不改状态** —— 置 Ready 是搬定成功后的结果 (EEVDF 路由由
            // `place_locked` 写, RT/DL 路由在各自分支里写). 提前置 Ready 会直接
            // 打断唤醒面的电平重扫自愈: `poll_network` / 睡眠扫描以
            // `state == Blocked` 为选集条件, 一旦搬定失败, 该任务既不在树上
            // 也不再会被重扫拾起 —— 一次可恢复的丢唤醒就变成永久隐形.
            let need_enqueue = match state {
                ProcessState::Blocked | ProcessState::Frozen => true,
                ProcessState::Stopped => allow_stopped,
                ProcessState::Ready => !proc.eevdf_on_rq.load(Ordering::Acquire),
                _ => false,
            };
            let policy = proc.get_sched_policy();
            let (dl_abs, util) = if policy == SchedPolicy::Deadline {
                let runtime = proc.dl_runtime.load(Ordering::Acquire);
                let period = proc.dl_period.load(Ordering::Acquire);
                (
                    proc.dl_abs.load(Ordering::Acquire),
                    (runtime * 100).checked_div(period).unwrap_or(0),
                )
            } else {
                (0, 0)
            };
            // L-2 判据随快照一并取出, 发射点留到表锁之外.
            (
                need_enqueue,
                (policy, dl_abs, util),
                state,
                proc.group().tgid(),
                proc.group().has_exited(),
            )
        });

        let mut sched_policy = None;
        if let Some((need_enqueue, plan, state, tgid, group_exited)) = snap {
            if need_enqueue {
                sched_policy = Some(plan);
            } else {
                // L-2 取证: 对已死 TCB / 已整体退出的组发起唤醒 (投送被拒).
                Self::redispatch_emit(&RD_UNBLOCK, "unblock", pid, tgid, state, group_exited);
            }
        }

        match sched_policy {
            Some((SchedPolicy::Normal, _, _)) => {
                // 统一走搬定入口: 跨核唤醒由 place_locked 的有界 lag 时基换算
                // 保证入队即合格, 仍投到本核 (tick 核) 以保持唤醒热路径单次
                // 进程表快照、零远端队列锁与零跨核 IPI.
                let outcome = Self::eevdf_enqueue_to(
                    pid,
                    crate::privileged::smp::get_current_cpu(),
                    PlacementKind::Wake,
                );
                Self::kick_barrier_owner(outcome);
                if !outcome.landed {
                    return;
                }
                if !outcome.need_resched {
                    return;
                }
            }
            Some((SchedPolicy::Fifo | SchedPolicy::Rr, _, _)) => {
                Self::enqueue_rt_wake(pid);
            }
            Some((SchedPolicy::Deadline, dl_abs, util)) => {
                PROCESS_TABLE.with_process(pid, |proc| {
                    let _ = proc.set_state_safe(ProcessState::Ready);
                });
                per_cpu().dl_rq.lock().enqueue(pid, dl_abs, util);
            }
            _ => {}
        }

        // 唤醒不变式: 置任务可运行后, 必须叫醒持有其运行队列的 CPU — 本函数把任务
        // 入到**本核** eevdf/rq, 故置本核 pending-resched 与 `block` 对称. 否则若本核
        // 正处于 idle (BSP `idle_entry` 为 `sti; hlt`, 不像 AP idle 每轮调
        // `schedule()`), 新入队任务将永不被拾取 → 丢失唤醒 (P6a 实测: hrtimer 唤醒
        // 被投到 idle 核后, 睡眠进程永不恢复). 中断上下文下只置标志, 由 IRQ 退出
        // 路径 `run_pending_resched` 完成切换 (见 `cpu_queue::mark_resched_pending_local`).
        crate::privileged::proc::cpu_queue::mark_resched_pending_local();
    }

    /// FIFO/RR 唤醒投送: 置 Ready 后按优先级插入本核 RT 队列.
    fn enqueue_rt_wake(pid: Pid) {
        PROCESS_TABLE.with_process(pid, |proc| {
            let _ = proc.set_state_safe(ProcessState::Ready);
        });
        let (prio, pol) = PROCESS_TABLE
            .with_process(pid, |p| (p.get_rt_priority(), p.get_sched_policy()))
            .unwrap_or((0, SchedPolicy::Normal));
        let mut rt_q = per_cpu().rt_queue.lock();
        let mut inserted = false;
        for i in 0..rt_q.len() {
            if rt_q[i].rt_priority < prio {
                rt_q.insert(
                    i,
                    RtTaskInfo {
                        pid,
                        rt_priority: prio,
                        policy: pol,
                        time_slice_remaining: RT_TIME_SLICE,
                    },
                );
                inserted = true;
                break;
            }
        }
        if !inserted {
            rt_q.push_back(RtTaskInfo {
                pid,
                rt_priority: prio,
                policy: pol,
                time_slice_remaining: RT_TIME_SLICE,
            });
        }
    }

    /// 导出调度运行期观测快照 (K-07b 批3) —— 逐核串口输出账目、`lag` 与计数器.
    ///
    /// 返回实际上报的在线 CPU 数. 每核先在 `eevdf_rq` 锁内取账目快照 (锁内不触碰
    /// 进程表: 合法锁序只有 `eevdf_rq -> PROCESS_TABLE`); 线程组汇总随后以进程表
    /// 只读扫描完成, 其 `lag` 以对应 CPU 的 `V` 快照为基准 (诊断用途, 不要求
    /// 跨核同一时刻的原子视图). procfs 当前未接 VFS, 用户态读不到, 故观测面
    /// 走串口; 该入口只读账目与计数器, 不改任何调度状态.
    #[must_use]
    pub fn sched_snapshot_dump() -> u32 {
        let cpus = snapshot_cpu_observations();
        let tasks = cpus.iter().fold(0usize, |acc, (_, obs)| {
            acc.saturating_add(obs.tree_len)
                .saturating_add(obs.running_len)
        });
        let conserve_all = cpus.iter().all(|(_, obs)| obs.conserve_ok);
        let groups = snapshot_tg_lags(&cpus);
        print_tg_lags(&groups);
        crate::klog_info!(
            Process,
            "[SCHED] SNAP END cpus={} tasks={} tg={} conserve={}",
            cpus.len(),
            tasks,
            groups.len(),
            if conserve_all { "ok" } else { "BAD" }
        );
        u32::try_from(cpus.len()).unwrap_or(u32::MAX)
    }

    /// 唤醒父组内阻塞于 `WaitingForChild` 的线程 (子组整体退出事件).
    ///
    /// 退出侧原有唤醒只指向组长 `parent_tgid`, 但 `wait4` 可由组内任一线程
    /// 调用: 非组长等待者不在唤醒目标内, 会永久睡在队列外. 成员表快照在进程
    /// 表锁内取 (合法锁序 7→9); 逐 TCB 的状态判定各自独立加锁, `unblock`
    /// (进程表 → rq) 一律在表锁之外调用, 不得在持锁闭包内嵌套.
    /// 唤醒阻塞在 `wait*` 上的父线程组成员.
    ///
    /// 退出侧与**作业控制状态变化侧**共用: 子组停止/继续也要让父进程从
    /// `wait4(WUNTRACED|WCONTINUED)` 里醒来重扫, 否则停止事件要等到子组退出
    /// 才可见.
    pub(crate) fn wake_child_waiters(parent_tgid: Pid) {
        let waiters = PROCESS_TABLE
            .with_process(parent_tgid, |proc| proc.group().members())
            .unwrap_or_default();
        let mut woke_parent = false;
        for tid in waiters {
            let waiting = PROCESS_TABLE
                .with_process(tid, |proc| {
                    proc.get_state() == ProcessState::Blocked
                        && proc.block_reason.load(Ordering::SeqCst)
                            == BlockReason::WaitingForChild as u32
                })
                .unwrap_or(false);
            if waiting {
                Self::unblock(tid);
                woke_parent |= tid == parent_tgid;
            }
        }
        // 保留既有语义: 组长若阻塞于其它原因 (如 `FutexWait`), 子组退出仍直接
        // 唤醒它; 已按等待者唤醒时不重复投送.
        if !woke_parent {
            Self::unblock(parent_tgid);
        }
    }

    /// 当前任务退出: 置 Zombie、处理子进程并切换到下一个任务
    pub fn exit(&self, exit_code: u32) {
        let per_cpu = per_cpu();
        if let Some(pid) = Self::current() {
            // 方案 B (exit/回收竞态根治): 在置为 Zombie **之前**, 于同一锁域内
            // 持有一次性自引用并置 `exiting`. 该自引用使父进程 `wait4` 的
            // `remove_and_free` 只能置 `pending_free` 而不能真正释放本 PCB ——
            // 否则退出进程会在已被释放的内核栈上完成最后一次 `schedule()`, 因
            // 拿不到 prev 上下文而不切换、直接返回用户态 (UAF). 自引用由本 CPU
            // 下一次 `schedule()` 入口的 `reap_off_cpu` 释放.
            let entry = PROCESS_TABLE.with_process(pid, |proc| {
                if proc.try_inc_ref() {
                    proc.exiting.store(true, Ordering::Release);
                }
                // L-2 判据随首次表访问一并取出, 发射点留到表锁之外.
                (
                    proc.get_state(),
                    proc.group().tgid(),
                    proc.group().has_exited(),
                )
            });
            if let Some((state, tgid, group_exited)) = entry {
                // L-2 取证: 同一 TCB 再次走进退出路径 (正常退出时状态为
                // Running/Ready, 死 TCB 重入才会命中).
                Self::redispatch_emit(&RD_EXIT, "exit", pid, tgid, state, group_exited);
            }
            // K-01/K-04: 退出即退出线程组. 最后一个成员离开时置组退出状态 (首个
            // 退出码生效); 组内存本身由最后一个 TCB 的 `Arc` 引用消失释放.
            // 取锁方向 7 → 9 (进程表 → 成员账), 与 `ref-lock-order.md` 层级一致.
            // K-06: 组退出码以 `exit_group` / 致命信号的请求值为权威; 无请求时取
            // 本线程退出码, 组内全部 TCB 的 `exit_code` 记录同一有效值.
            let (effective_code, last_member) = PROCESS_TABLE
                .with_process(pid, |proc| {
                    let group = proc.group();
                    let code = if group.exit_requested() {
                        group.requested_exit_code()
                    } else {
                        exit_code
                    };
                    let last = group.leave(pid);
                    if last {
                        group.mark_exited(code);
                    }
                    (code, last)
                })
                .unwrap_or((exit_code, false));
            // 埋点 (见 docs/plan/archive/tlb-shootdown-epoch.md S-10): 退出事件是延迟释放覆盖的
            // 上游分位 —— 与 `vmm_x86_64.rs` 的 `destroy_page_table` 埋点配对, 可区分
            // "子进程根本没跑到 exit" 与 "已退出成 zombie 但无人回收 (无 wait4 ⇒ 无人调
            // `remove_and_free` ⇒ `Process::drop` 不运行 ⇒ 页表不销毁)" 两种情形.
            crate::klog_info!(Process, "exit: pid={} code={}", pid, effective_code);
            // K-04: 会话属线程组; 仅组最后成员退出时释放控制终端.
            if last_member {
                crate::privileged::proc::session_leader_exit(pid);
            }
            // P-7 根治: 终止即撤防 per-pid 截止期类资源 — `ITIMER_REAL`/`alarm` 与
            // POSIX timer. 两者的到期登记在 hrtimer 框架里, 不会随 `Process` 销毁
            // 而消失; 不撤防则 pid 复用后新进程会收到前一进程遗留的 SIGALRM/信号.
            // (槽位表是静态数组, 不存在 UAF, 但归属信息已失效)
            // K-04: 定时器归属仍按 TID 撤防 (组定向投递归 K-06), 每个线程清自己的槽.
            crate::privileged::proc::itimer_real_release_pid(pid);
            crate::privileged::proc::posix_timer_release_pid(pid);

            let (parent_tgid, exit_signal) = PROCESS_TABLE
                .with_process(pid, |proc| {
                    let pwm = proc.get_pwm();
                    proc.exit_code.store(effective_code, Ordering::SeqCst);
                    // 退出是强制终态: 状态机拒绝 Ready/Frozen→Zombie 会把 TCB
                    // 留在可运行集 (reap-timeout 根因), 故走不可拒绝写点.
                    proc.mark_zombie();
                    // K-04: 进程级计数按线程组收口, 非最后成员退出不得撤销
                    // 整个组的计数 (组长创建时已计一次, 组退出时只减一次).
                    if last_member {
                        self.dec_limit(pwm);
                    }

                    // D2: cgroup 成员身份按 TCB 收口 — 每个退出的 TCB 只摘除
                    // 自己的 PID 记录 (未显式 attach 时为幂等空操作).
                    let cg_id = proc.cgroup_id.load(core::sync::atomic::Ordering::Acquire);
                    if crate::privileged::proc::cgroup_is_initialized() {
                        let sub = crate::privileged::proc::cgroup_subsystem();
                        if let Some(cg) = sub.find(cg_id) {
                            cg.detach_proc(pid);
                        }
                    }

                    (
                        proc.group().parent(),
                        proc.exit_signal.load(Ordering::Acquire),
                    )
                })
                .unwrap_or((0, 0));

            if last_member && parent_tgid != 0 {
                // P-78: 子组整体退出 = 全部 `wait4` 等待条件成立. 唤醒父组内
                // 所有阻塞于 `WaitingForChild` 的线程 (含非组长 wait4 调用者);
                // 组长阻塞于其它原因时由助手保持既有直接唤醒.
                Self::wake_child_waiters(parent_tgid);
                // clone3 `exit_signal` / clone(2) flags 低字节: 子组最后成员
                // 退出时向父线程组投递一次. 0 表示 clone3 显式静默.
                if let Ok(sig) = u8::try_from(exit_signal)
                    && sig != 0
                {
                    let _ = super::signal::do_signal_send_group(parent_tgid, sig);
                }
            }

            if last_member {
                // 单次加锁取出子进程组账, 随后逐个独立加锁处理.
                // `processes` 为不可重入锁, 在持锁闭包内再次 `with_process*` /
                // `remove_and_free` 会同核自死锁.
                let children: alloc::vec::Vec<Pid> = PROCESS_TABLE
                    .with_process(pid, |proc| proc.group().children())
                    .unwrap_or_default();
                // pdeathsig: 父线程组退出时向每个子线程组投递其配置的信号.
                let reaper = find_subreaper_ancestor(parent_tgid);
                for child_tgid in children {
                    let death_sig = PROCESS_TABLE
                        .with_process(child_tgid, |c| c.pdeathsig.load(Ordering::Acquire))
                        .unwrap_or(0);
                    if (1..=63).contains(&death_sig) {
                        let _ = super::signal::do_signal_send_group(
                            child_tgid,
                            crate::privileged::glue::low_u8_from_u32(death_sig),
                        );
                    }
                    // K-06: 子组已整体退出 → 以组为单位回收全部僵尸 TCB; 未退出
                    // 或仍有成员退出途中 → 改挂最近存活的 subreaper 祖先，无则 pid 1.
                    // K-04 只回收组长 TCB 会把组内其余线程留成无人认领的僵尸.
                    if !PROCESS_TABLE.reap_zombie_group(child_tgid) {
                        PROCESS_TABLE
                            .with_process(child_tgid, |child| child.group().set_parent(reaper));
                    }
                }
                let _ = PROCESS_TABLE.with_process(pid, |proc| proc.group().clear_children());
            }

            // 本函数**不**释放本进程的用户地址空间: 唯一的销毁点是
            // `Process::drop` -> `vmm_destroy_page_table`, 而 `Process` 只在
            // **收割 (reap)** 时释放 —— 即 `wait4` 的 `remove_and_free`, 或
            // `tick_accounting` 的周期僵尸回收 (条件: 父已死或父为 pid 1).
            // 地址空间因此晚于退出被释放; 这与上游 (Asterinas `set_vmar(None)` /
            // Linux `exit_mm`) 的"退出即释放"不同, 属已登记缺陷 (见
            // docs/plan/archive/tlb-shootdown-epoch.md §6 D4 与 docs/plan/archive/cr3-lifetime-ownership.md G4).
        }

        per_cpu.need_reschedule.store(true, Ordering::SeqCst);

        // 调度下一个任务. 生产路径不因"无任务可运行"而结束运行: 本 CPU 的
        // idle 任务保证 `schedule()` 在运行期永不为 None. 整机退出 (QEMU exit)
        // 由测试框架承担 (`privileged::debug` 的 `qemu_exit`), 不属调度器职责.
        Self::schedule();
    }

    /// 主动让出 CPU 并立即重调度
    pub fn yield_current() {
        // K-06: 组退出 / exec de_thread 已登记且本线程收到 SIGKILL 时立即退出,
        // 不等待返回用户态. 内核内等待循环 (futex / pipe / 轮询重试) 不在信号
        // 投递点上, 不在此处收口会让 `exit_group` 与 de_thread 的等待方永久
        // 等待. SIGKILL 不可捕获/屏蔽, 提前退出不改变用户可见语义.
        let kill_requested = Self::current()
            .and_then(|pid| {
                PROCESS_TABLE.with_process(pid, |p| {
                    p.signal_pending_get() & (1u64 << (super::signal::SIGKILL - 1)) != 0
                        && (p.group().exit_requested() || p.group().exec_de_thread())
                })
            })
            .unwrap_or(false);
        if kill_requested {
            crate::privileged::proc::process_exit(u32::from(super::signal::SIGKILL) << 8 | 0x7f);
        }
        per_cpu().need_reschedule.store(true, Ordering::SeqCst);
        Self::schedule();
    }

    /// 置本核重调度标志 (由 IRQ 退出路径消费)
    pub fn set_need_reschedule() {
        per_cpu().need_reschedule.store(true, Ordering::SeqCst);
    }

    /// 读取并清除本核重调度标志 (返回清除前的值)
    #[must_use]
    pub fn should_reschedule() -> bool {
        per_cpu().need_reschedule.swap(false, Ordering::SeqCst)
    }

    /// 把任务投入运行队列 (优先空闲核, 跨核时发重调度 IPI)
    pub fn add_to_run_queue(pid: Pid) {
        // I-35: 重定向到 eevdf_enqueue. 历史 MLFQ queues[0] 路径曾导致新进程
        // 永远不会被 pick_eevdf_task 选中 (调度器只读 eevdf_rq, 不读 queues[]).
        // 现在 add / add_to_run_queue 等价, 都走 vruntime 红黑树.
        //
        // APS-03: 多核下把任务投送到**空闲核** (而非恒留当前核), 并在跨核时向
        // 目标核发重调度 IPI 唤醒其 idle 调度循环; 单核 / 无空闲核时退化为本核
        // 入队, 与既有一致 (E11: 目标核 EEVDF 成为入队对象 + IPI + AP 有调度身份 +
        // AP 被唤醒 四者齐备, 任务才会真正落到 AP 上).
        let this_cpu = crate::privileged::smp::get_current_cpu();
        let target = Self::find_idle_cpu(pid, this_cpu);
        // 搬定结果不在这里分支: 新子进程尚未入过队, 失败只可能是"它已被别的路径
        // 放上了某个队列" (幂等) 或任务已终 —— 两种情形下目标核仍需一次重调度提名,
        // 多发一个 IPI 无代价, 少了 IPI 则会拖到下一轮 tick.
        let outcome = Self::eevdf_enqueue_to(pid, target, PlacementKind::Wake);
        Self::kick_barrier_owner(outcome);
        if target != this_cpu {
            // 有界诊断 (仅前若干次): 供 `-smp 2` 验证观测跨核投送.
            static MIGRATE_LOG: AtomicU64 = AtomicU64::new(0);
            if MIGRATE_LOG.fetch_add(1, Ordering::Relaxed) < 8 {
                crate::klog_info!(Kernel, "[SMP] migrate pid={} -> cpu={}", pid, target);
            }
            // 锁外发送 IPI: resched_cpu 内部锁 cpu_queue, 与 eevdf_rq 锁无嵌套.
            crate::privileged::proc::cpu_queue::resched_cpu(target);
        }
    }

    /// 设置本核当前任务 pid, 并同步内核态当前进程指针
    pub fn set_current(pid: Pid) {
        per_cpu().current.store(pid, Ordering::SeqCst);

        if let Some(process_ptr) = PROCESS_TABLE.get(pid) {
            // SAFETY: process_ptr is valid from PROCESS_TABLE.get()
            unsafe {
                update_current_process_ptr(process_ptr as u64);
            }
        }
    }

    /// 调度器是否已完成初始化
    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    /// 本核是否存在可运行任务 (DL/RT/EEVDF 任一非空)
    #[must_use]
    pub fn has_runnable() -> bool {
        let per_cpu = per_cpu();
        if !per_cpu.dl_rq.lock().is_empty() {
            return true;
        }
        if !per_cpu.rt_queue.lock().is_empty() {
            return true;
        }
        if !per_cpu.eevdf_rq.lock().is_empty() {
            return true;
        }
        false
    }

    /// 便捷: 检查是否存在任意可运行任务.
    #[must_use]
    pub fn has_any_runnable() -> bool {
        Self::has_runnable()
    }

    /// 每 tick 调度记账: 推进 vruntime、抢占领与周期任务
    pub fn tick(cpu_id: usize) {
        crate::privileged::idt::forensic::ckpt(0x99);
        // SMP: 禁用中断保护整个 tick 临界区
        // 防止非中断上下文的 schedule() 调用与 timer ISR 的 tick() 并发修改 per-CPU 状态
        let flags = crate::privileged::sync::disable_interrupts();

        // 单一时基: tick 读数取 `timer::get_ticks()` (本调度器不再自存一份计数,
        // P-1 双份计数收敛: 旧形态由本行 `fetch_add` 维护全局计数, 与
        // `timer::tick` 的中断计数并行演化, 两个读数会背离).
        let new_tick = crate::privileged::timer::get_ticks();
        let per_cpu = per_cpu_for(crate::privileged::glue::low_u32_from_usize(cpu_id));

        // P-30 根治: 调度器 tick 与 FREG 恢复解耦 —— 旧形态每 tick 都在本关中断
        // 热路径里 `lock` 全局 RECOVERY_MANAGER 跑 `manager.tick()` 周期 FREG
        // capture 与 BSR 升级序列. FREG 是阶段性版本 (恢复域回调 inert, 生产不可达
        // DomainRecovery), 该周期维护本无收益, 却把每核热路径耦合到一把全局锁
        // (lockdep 下 LockDepMap 元锁把各 IrqSpinLock 簿记串行化, 放大成可见 convoy).
        // 摘除后 tick 不再触碰 RECOVERY_MANAGER; FREG 周期 capture / BSR 升级随之不
        // 再由调度器驱动 (登记为 FREG 冻结版本的已知解耦项).
        Self::tick_periodic(new_tick);

        let current_pid = per_cpu.current.load(Ordering::SeqCst);
        if current_pid != 0 {
            Self::tick_current_task(per_cpu, current_pid);
        }

        Self::tick_sleep_wake(new_tick);
        Self::tick_recover_orphans();
        Self::tick_reap_zombies(new_tick);
        Self::tick_balance(new_tick);

        // 本核 current 为 idle 且存在可运行任务 ⇒ 必须重调度.
        //
        // idle 不在任何运行队列中, 上面基于 vruntime 的 EEVDF 抢占判据对它无意义:
        // 当任务在 `schedule()` 末尾被重新入队 (`prev_requeue`) 而本核已切到 idle 时,
        // 只有本判据能把它重新拉回运行 (否则该核永久停在 idle, 见 ISSUE-RT-004).
        if current_pid != 0
            && per_cpu.idle.load(Ordering::SeqCst) == current_pid
            && Self::has_runnable()
        {
            per_cpu.need_reschedule.store(true, Ordering::SeqCst);
        }

        // 本函数运行于定时器中断内且中断尚未 EOI, 此刻直接 `schedule()` 会悬置
        // 本核 GIC/LAPIC 运行优先级, 阻断后续中断; 故只登记本核挂起重调度
        // (见 `mark_resched_pending_local`), 实际切换交由中断退出路径在
        // `do_softirq()` 返回之后经 `run_pending_resched` 执行.
        if per_cpu.need_reschedule.swap(false, Ordering::SeqCst) {
            crate::privileged::proc::cpu_queue::mark_resched_pending_local();
        }

        crate::privileged::sync::restore_interrupts(flags);
    }

    /// tick 的周期性钩子: OOMD、进程时间记账、kswapd 唤醒与热插拔轮询.
    fn tick_periodic(new_tick: u64) {
        crate::privileged::proc::oomd::OOMD.tick();
        // 进程级 user/sys 时间记账: 原经全局线程级 SchedulerEx.tick_accounting 驱动,
        // 现收敛到本 per-CPU tick 直接承担 (P-29 route C, 消除每核并发驱动全局无锁结构的 livelock).
        let in_kern = crate::privileged::proc::proc_get_in_kern();
        crate::privileged::proc::proc_account_tick(in_kern);

        // Periodic kswapd wakeup — 每 KSWAPD_TICK_INTERVAL tick 唤醒一次内存回收
        // (B3 完整实现: kswapd 走 softirq 路径, 由 scheduler tick 周期驱动).
        // carry + CAS: 多核看到同一个硬件派生 tick ⇒ 只允许一个核触发本轮.
        let last_kswapd = LAST_KSWAPD_TICK.load(Ordering::Acquire);
        if new_tick.saturating_sub(last_kswapd) >= KSWAPD_TICK_INTERVAL
            && LAST_KSWAPD_TICK
                .compare_exchange(last_kswapd, new_tick, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            crate::privileged::mm::kswapd_wakeup();
        }

        // Periodic hotplug poll — 每 HOTPLUG_TICK_INTERVAL tick 唤醒一次 PCIe/USB
        // 热插拔槽位检查 (softirq 路径, 由 scheduler tick 周期驱动).
        let last_hotplug = LAST_HOTPLUG_TICK.load(Ordering::Acquire);
        if new_tick.saturating_sub(last_hotplug) >= HOTPLUG_TICK_INTERVAL
            && LAST_HOTPLUG_TICK
                .compare_exchange(last_hotplug, new_tick, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            crate::privileged::driver::hotplug::hotplug_wakeup();
        }
    }

    /// tick 的当前任务记账: RT FIFO 看门狗、DL 补充与 EEVDF 抢占判定.
    fn tick_current_task(per_cpu: &'static PerCpuSched, current_pid: Pid) {
        // RT FIFO watchdog
        let is_rt = per_cpu.rt_running.load(Ordering::SeqCst);
        if is_rt && per_cpu.fifo_watchdog.load(Ordering::SeqCst) > 0 {
            let remaining = per_cpu.fifo_watchdog.fetch_sub(1, Ordering::SeqCst);
            if remaining <= 1 {
                per_cpu.need_reschedule.store(true, Ordering::SeqCst);
                per_cpu.rt_running.store(false, Ordering::SeqCst);
            }
        }

        // Tick 计数: 按策略的时间跟踪
        let is_dl = per_cpu.dl_running.load(Ordering::SeqCst);

        if is_dl {
            let (expired, should_replenish) = PROCESS_TABLE
                .with_process(current_pid, |p| {
                    let old_rem = p.dl_remaining.fetch_sub(1, Ordering::SeqCst);
                    let rem = old_rem - 1;
                    let expired = rem == 0;
                    let deadline = p.dl_deadline.load(Ordering::Acquire);
                    let dl_abs = p.dl_abs.load(Ordering::Acquire);
                    let now = crate::privileged::timer::get_ticks();
                    let should_replenish = now >= dl_abs || (expired && now + deadline > dl_abs);
                    (expired, should_replenish)
                })
                .unwrap_or((true, false));

            if should_replenish {
                PROCESS_TABLE.with_process(current_pid, |p| {
                    let runtime = p.dl_runtime.load(Ordering::Acquire);
                    let deadline = p.dl_deadline.load(Ordering::Acquire);
                    let now = crate::privileged::timer::get_ticks();
                    p.dl_remaining.store(runtime, Ordering::Release);
                    p.dl_abs.store(now + deadline, Ordering::Release);
                });
            }

            if expired || should_replenish {
                per_cpu.need_reschedule.store(true, Ordering::SeqCst);
            }
        } else if is_rt {
            // RT FIFO watchdog
            let policy = PROCESS_TABLE
                .with_process(current_pid, super::process::Process::get_sched_policy)
                .unwrap_or(SchedPolicy::Normal);

            if policy == SchedPolicy::Fifo {
                let old_watchdog = per_cpu.fifo_watchdog.fetch_sub(1, Ordering::SeqCst);
                if old_watchdog - 1 == 0 {
                    per_cpu.need_reschedule.store(true, Ordering::SeqCst);
                    crate::klog_crit!(
                        Kernel,
                        "[SCHEDULER] RT-FIFO watchdog triggered for pid={}",
                        current_pid
                    );
                }
            }
        } else if Self::tick_current_eevdf(per_cpu, current_pid) {
            per_cpu.need_reschedule.store(true, Ordering::SeqCst);
        }
    }

    /// tick 的 EEVDF 记账: 推进运行任务 vruntime、维护运行账增量、推进 floor,
    /// 并按 EEVDF 切片预算判定本轮是否到期。
    ///
    /// 返回 `true` = 本轮切片到期, 调用方须请求重调度 (运行账在册的任务已按
    /// `Requeue` 语义重投入树; 未入账的 keep-current 任务不投树, 但仍参与本轮
    /// 重选). 重调度只登记标记 —— 本函数运行于定时器 ISR, 实际切换由中断退出
    /// 路径 (`mark_resched_pending_local` / `run_pending_resched`) 执行.
    ///
    /// 切片状态三分: `slice_left == 0` 为 `Build` (首次上核 / 未建账任务, 建立
    /// 本轮切片), `left > 0` 为 `Advance`, 归零为 `Expire` (重建切片与 `vd` 后
    /// 重投入树, 由 [`EevdfRunQueue::pick_eevdf`] 与其余可运行任务重新比较).
    fn tick_current_eevdf(per_cpu: &'static PerCpuSched, current_pid: Pid) -> bool {
        let mut eevdf_rq = per_cpu.eevdf_rq.lock();
        // 锁序 `eevdf_rq -> PROCESS_TABLE`; 单次加锁取回本轮记账所需字段.
        let Some((vr, weight, slice_left)) = PROCESS_TABLE.with_process(current_pid, |p| {
            let weight = p.eevdf_weight.load(Ordering::Acquire);
            // IC1 兜底: 经 `keep_current` 回退上核的任务 (如 boot 期 init)
            // 可能从未在队列落过点, 其 vr 与 floor 不同域 —— 先对齐再累加.
            let base = eevdf_rq.placement(p.eevdf_vruntime.load(Ordering::Acquire));
            let vr = base.saturating_add(calc_vruntime_delta_virt(weight));
            p.eevdf_vruntime.store(vr, Ordering::Release);
            let sum = p.eevdf_sum_exec_runtime.load(Ordering::Acquire);
            // L2 修复: 使用 saturating_add 防止 sum_exec_runtime 溢出
            p.eevdf_sum_exec_runtime
                .store(sum.saturating_add(1), Ordering::Release);
            (vr, weight, p.eevdf_slice_left.load(Ordering::Acquire))
        }) else {
            return false;
        };

        // 运行账 O(1) 增量: 只改本任务的 `w * vr`, `W` 不变 —— tick 热路径
        // 不写树账. 未入账的 keep-current 任务 (boot / 未投送的 Ready) 无此
        // 账目, 其权重在 `pick_eevdf` / `rebuild_eevdf_round` 的 W_inc 里补.
        let _ = eevdf_rq.advance_running_vruntime(current_pid, vr);
        // IC3: 运行任务的时基推进队列下界 —— 这是本调度器唯一的反饥饿机制
        // (旧的周期性整树折叠 boost 会抹掉相对次序, 且与任务自身 vruntime
        // 分域, 已删除).
        eevdf_rq.advance_floor(vr);

        if slice_left == 0 {
            // Build: 本任务尚未建账, 只建立本轮切片, 不请求抢占.
            Self::rebuild_eevdf_round(&eevdf_rq, current_pid, weight);
            return false;
        }
        let left = slice_left - 1;
        let expired = left == 0;
        PROCESS_TABLE.with_process(current_pid, |p| {
            p.eevdf_slice_left.store(left, Ordering::Release);
        });
        if !expired {
            return false;
        }

        // Expire (Requeue): 重建切片与 `vd` 后原位入树. 只对已在可运行记账
        // 中的任务入树 —— keep-current 的 boot 任务没有归属核, 裸入树会产生
        // `rq_cpu=NO_RQ_CPU` 的树节点, 被偷取时即双重记账.
        //
        // K-07b 批3 观测面: 本核切片命中计数 (任务完整跑完预算才到期).
        eevdf_rq.note_slice_hit();
        Self::rebuild_eevdf_round(&eevdf_rq, current_pid, weight);
        let accounted =
            eevdf_rq.running_task(current_pid).is_some() || eevdf_rq.is_on_tree(current_pid);
        if accounted {
            let placed = eevdf_rq.enqueue(current_pid, vr, weight, true);
            PROCESS_TABLE.with_process(current_pid, |p| {
                p.eevdf_vruntime.store(placed, Ordering::Release);
                p.eevdf_on_rq.store(true, Ordering::Release);
                p.eevdf_placed_once.store(true, Ordering::Release);
            });
        }
        true
    }

    /// tick 睡眠扫描的**入选判据**: 本核在跑的任务与未到期的睡眠一律不入选.
    ///
    /// 入选条件与改造前的逐槽循环逐字等价: 非当前任务 + `Blocked` +
    /// `BlockReason::Sleeping` + `sleep_until > 0` + `current_ticks >= sleep_until`
    /// (`until == 0` 是"未挂睡眠"哨兵, 不能按 `current_ticks >= 0` 收).
    /// 单测入口见 `host-tests/tests/sched_tick_scan_m7_test.rs`.
    #[must_use]
    pub fn sleep_wake_due(process: &Process, current_pid: Pid, current_ticks: u64) -> Option<Pid> {
        if process.pid.0 == current_pid || process.get_state() != ProcessState::Blocked {
            return None;
        }
        if process.block_reason.load(Ordering::Relaxed) != BlockReason::Sleeping as u32 {
            return None;
        }
        let until = process.sleep_until.load(Ordering::SeqCst);
        (until > 0 && current_ticks >= until).then_some(process.pid.0)
    }

    /// 全表最早 tick 睡眠截止 (`0`/无 = 没有定时睡眠).
    ///
    /// tickless idle 在停周期 tick 前必须把本查询并入下一次唤醒点；只查
    /// hrtimer 会漏掉基于 `sleep_until` 的 poll/select/nanosleep 超时，导致
    /// 硬件 tick 停掉后永久睡死。回调只读原子字段，不取运行队列锁。
    #[must_use]
    pub fn earliest_sleep_tick() -> Option<u64> {
        let mut earliest: Option<u64> = None;
        PROCESS_TABLE.for_each(|proc| {
            if proc.get_state() == ProcessState::Blocked
                && proc.block_reason.load(Ordering::Relaxed) == BlockReason::Sleeping as u32
            {
                let until = proc.sleep_until.load(Ordering::SeqCst);
                if until > 0 {
                    earliest = Some(earliest.map_or(until, |cur| cur.min(until)));
                }
            }
            true
        });
        earliest
    }

    /// tick 的睡眠唤醒扫描: **一次表锁**取到期快照, 到期的 `Sleeping` 任务批量唤醒
    /// (单轮上限 = `to_wake` 缓冲长度 8).
    ///
    /// 唤醒动作 (`Self::unblock` → `eevdf_rq` 锁) 必须留在锁外: 层级 8 → 层级 7 是
    /// 单向例外, 持表锁再取 rq 锁即反向锁序 (见 `docs/explain/ref-lock-order.md`).
    fn tick_sleep_wake(current_ticks: u64) {
        // 本核当前任务只读一次: tick 全程关中断, 切换发生在出口, 旧逐槽循环每槽重读
        // 的本来就是同一个 per-CPU 原子.
        let current_pid = Self::current().unwrap_or(0);
        let mut to_wake: [Pid; 8] = [0; 8];
        let wake_count = PROCESS_TABLE.scan_into(&mut to_wake, |proc| {
            Self::sleep_wake_due(proc, current_pid, current_ticks)
        });
        for &pid in &to_wake[..wake_count] {
            Self::unblock(pid);
        }
    }

    /// tick「Ready 隐形」恢复判据: `Normal` 任务已就绪却既不在任何运行队列
    /// (`eevdf_on_rq == false`) 也不占用任何核 (`eevdf_on_cpu == false`).
    ///
    /// 正常路径下该窗口只存在于**投送屏障延迟投送**与**占用者核 reap 补投**之间
    /// (微秒级). 补投腿与并发唤醒的队列归属认领都可能因持有方被宿主调度器抢占而
    /// 超时放弃 (客户机内关中断挡不住宿主抢占), 此时延迟投送已按"落地交给 reap"
    /// 返回, 却再无人投送 —— 任务永久隐形, 两核各自空转. P-78 实测形态:
    /// pid=5 `Ready` + `rq_cpu=NO_RQ_CPU`, 心跳持续而用户态永久静默.
    ///
    /// 判据不看 `eevdf_rq_cpu`: 该字段为 `MIGRATE_PENDING` 时任务正被他人搬定,
    /// 由认领协议串行化; "不在队且不在核"才是无主的硬读数. 策略必须限 `Normal`:
    /// idle 任务同为 `Ready` 且永不入队, 但策略是 `SchedPolicy::Idle`.
    ///
    /// 射程另以 [`Process::eevdf_placed_once`] 收口: 从未入过队的 `Ready` 任务
    /// 不是丢失, 而是创建方尚未激活 —— 首个用户进程按 `enter_user_process` 的
    /// 契约**必须**留在队外 (iretq 直入用户态), fork/内核线程也在 `Ready` 与
    /// `add_to_run_queue` 之间短暂处于该形态. 若无此门, 启动期就会把首个用户
    /// 进程补投到次核, 两核交叠同一内核栈 ⇒ 三重故障 (P-78 实测).
    #[must_use]
    pub fn ready_orphan_due(process: &Process, current_pid: Pid) -> Option<Pid> {
        if process.pid.0 == current_pid
            || process.get_state() != ProcessState::Ready
            || process.get_sched_policy() != SchedPolicy::Normal
            || process.exiting.load(Ordering::Acquire)
            || !process.eevdf_placed_once.load(Ordering::Acquire)
        {
            return None;
        }
        if process.eevdf_on_rq.load(Ordering::Acquire)
            || process.eevdf_on_cpu.load(Ordering::Acquire)
        {
            return None;
        }
        Some(process.pid.0)
    }

    /// tick 的「Ready 隐形」恢复扫描: **一次表锁**取无主就绪快照, 逐个补投进本核
    /// 运行队列 (单轮上限 = 缓冲长度 8, 余量留待下一 tick).
    ///
    /// 按 `Requeue` 语义补投: 任务本就 `Ready`, 不是睡眠唤醒, 不得按 `Wake` 重发
    /// 睡眠信用与新切片 (E-05a 三分语义). 补投动作留在表锁外 —— 层级 8 → 7 是
    /// 单向例外, 持表锁再取 rq 锁即反向锁序 (见 `docs/explain/ref-lock-order.md`);
    /// 认领再次超时则保持原样, 下一 tick 重试.
    ///
    /// 这是「`Ready` ⇒ 必在树/核上」不变式的最终兜底腿: 正常路径不应命中 (rq 锁
    /// 到表锁的收尾窗口只有微秒级, tick 需恰好落在其中), 命中即按预算留证.
    fn tick_recover_orphans() {
        let current_pid = Self::current().unwrap_or(0);
        let mut orphans: [Pid; 8] = [0; 8];
        let orphan_count = PROCESS_TABLE.scan_into(&mut orphans, |proc| {
            Self::ready_orphan_due(proc, current_pid)
        });
        if orphan_count == 0 {
            return;
        }
        let dst_cpu = crate::privileged::smp::get_current_cpu();
        for &pid in &orphans[..orphan_count] {
            let outcome = Self::eevdf_place_on(pid, dst_cpu, PlacementKind::Requeue);
            Self::kick_barrier_owner(outcome);
            if outcome.landed
                && ORPHAN_RECOVERED.fetch_add(1, Ordering::Relaxed) < ORPHAN_REPORT_BUDGET
            {
                crate::klog_info!(
                    Process,
                    "[SCHED] recovered ready orphan pid={} cpu={}",
                    pid,
                    dst_cpu
                );
            }
        }
    }

    /// tick 的 Zombie 回收: 每 `REAP_TICK_INTERVAL` tick 一轮, 多核下只 CAS 赢家执行
    /// (回收路径末端是 `remove_and_free`, 两核同窗对同一 pid 重复执行即 double-free).
    fn tick_reap_zombies(new_tick: u64) {
        let last_reap = LAST_REAP_TICK.load(Ordering::Acquire);
        if new_tick.saturating_sub(last_reap) >= REAP_TICK_INTERVAL
            && LAST_REAP_TICK
                .compare_exchange(last_reap, new_tick, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            // 第一趟 (锁内, 一次表锁): 按槽位升序收出候选 `(tgid, 父 tgid)`, 并按
            // tgid 去重 —— 窗口由此按**线程组**计量, 同组多个僵尸 TCB 不重复占位
            // (旧形态的等价去重发生在选择侧的 `to_reap.contains`). `seen_tgids` 与
            // `candidates` 同长是安全的: `scan_into` 缓冲写满即停止调用谓词.
            // `processes` 为不可重入锁, 闭包内再取表锁即同核自死锁 (本轮 hang 根因),
            // 故第二趟必须在锁外. K-04: 父进程关系归线程组.
            let mut seen_tgids: [Pid; REAP_CANDIDATE_WINDOW] = [0; REAP_CANDIDATE_WINDOW];
            let mut seen_count = 0;
            let mut candidates: [(Pid, Pid); REAP_CANDIDATE_WINDOW] =
                [(0, 0); REAP_CANDIDATE_WINDOW];
            let candidate_count = PROCESS_TABLE.scan_into(&mut candidates, |p| {
                let (tgid, parent) = (p.get_state() == ProcessState::Zombie)
                    .then(|| (p.thread_group.tgid(), p.group().parent()))?;
                if seen_tgids[..seen_count].contains(&tgid) {
                    return None;
                }
                seen_tgids[seen_count] = tgid;
                seen_count += 1;
                Some((tgid, parent))
            });
            // 第二趟 (锁外): 父存活与组就绪两项都要再取表锁 (`group_zombie_exit_code`
            // 内部 `with_process` + `for_each`), 只能在候选集上做.
            // K-06: 回收以线程组为单位, 组长身份用于组就绪判定, 非组长僵尸随整组
            // 一并回收; 父已死或父为 pid 1 才由 tick 兜底, 父存活时归其 wait4 收割.
            // 组未整体退出或仍有成员退出途中时 `group_zombie_exit_code` 返回 `None`,
            // 本组留待下一轮 (父仍死则届时整组回收).
            let mut to_reap: [Pid; 16] = [0; 16];
            let mut reap_count = 0;
            for &(tgid, parent) in &candidates[..candidate_count] {
                if reap_count >= to_reap.len() {
                    break;
                }
                let parent_alive = parent != 0
                    && PROCESS_TABLE
                        .with_process(parent, |pp| {
                            let s = pp.get_state();
                            s != ProcessState::Zombie && s != ProcessState::Terminated
                        })
                        .unwrap_or(false);
                let orphaned = parent == 1 || (parent != 0 && !parent_alive);
                if orphaned && PROCESS_TABLE.group_zombie_exit_code(tgid).is_some() {
                    to_reap[reap_count] = tgid;
                    reap_count += 1;
                }
            }
            for &tgid in &to_reap[..reap_count] {
                // 认领 CAS 防双回收: 并发 `wait4` 可能已抢先收割同一组.
                PROCESS_TABLE.reap_zombie_group(tgid);
            }
        }
    }

    /// tick 的周期性负载均衡: 每 `BALANCE_TICK_INTERVAL` tick 一轮, 且每轮只有一个核.
    ///
    /// `load_balance` 是 pull 型 (从最忙核偷到**本核**): E-II-b 后每个核都收 tick,
    /// 若各核在同一全局 tick 上各自发起, 就会出现 CPU0 偷 CPU1 同时 CPU1 偷 CPU0
    /// 的双向互偷 (ping-pong), 每次迁移再叠一发 TLB shootdown IPI. 实测后果是网络
    /// poll 窗口被打穿 (x86_64 e2e 由 6/6 退化为 0/6), 并在迁移密集处偶发挂死.
    fn tick_balance(new_tick: u64) {
        let last_balance = LAST_BALANCE_TICK.load(Ordering::Acquire);
        if new_tick.saturating_sub(last_balance) >= BALANCE_TICK_INTERVAL
            && LAST_BALANCE_TICK
                .compare_exchange(last_balance, new_tick, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            let local_load = Self::total_runnable_for(crate::privileged::smp::get_current_cpu());
            if local_load < 2 {
                Self::load_balance();
            }
        }
    }

    /// 修改任务调度策略与实时优先级; pid 不存在时返回 `false`
    pub fn set_sched_policy(pid: Pid, policy: SchedPolicy, rt_priority: u8) -> bool {
        PROCESS_TABLE
            .with_process(pid, |proc| {
                proc.set_sched_policy(policy);
                proc.set_rt_priority(rt_priority.min(RT_PRIORITY_MAX));
            })
            .is_some()
    }

    /// 本核实时运行队列中的任务数量
    #[must_use]
    pub fn get_rt_count() -> usize {
        per_cpu().rt_queue.lock().len()
    }

    /// C2: 检查目标 CPU 是否在进程的 allowed cpuset 中
    ///
    /// 调度器选 CPU / 负载均衡迁移时调用, 约束进程 CPU 亲和性.
    /// 单核系统: 始终返回 true.
    pub fn is_cpu_allowed(pid: Pid, cpu_id: u32) -> bool {
        if pid == 0 {
            return true;
        }
        let cpu_count = crate::privileged::smp::get_cpu_count();
        if cpu_count <= 1 || cpu_id >= cpu_count {
            return true;
        }
        if (cpu_id as usize) >= 64 {
            return true; // Edgine 当前 cpuset 是 64-bit
        }
        let allowed = PROCESS_TABLE
            .with_process(pid, |p| p.cpuset_allowed.load(Ordering::Acquire))
            .unwrap_or(u64::MAX);
        (allowed >> cpu_id) & 1 == 1
    }

    /// C2: 为进程选择最合适的 CPU
    ///
    /// 策略: 在 allowed cpuset 中选 load 最低的 CPU.
    /// 单核: 直接返回当前 CPU.
    /// 找不到 allowed CPU: 返回 `hint_cpu` (退化路径, 调度器仍可工作).
    #[must_use]
    pub fn select_cpu_for(pid: Pid, hint_cpu: u32) -> u32 {
        let cpu_count = crate::privileged::smp::get_cpu_count();
        if cpu_count <= 1 {
            return hint_cpu.min(cpu_count.saturating_sub(1));
        }

        // 优先尝试 hint_cpu (通常为当前 CPU, 缓存亲和)
        if Self::is_cpu_allowed(pid, hint_cpu) {
            return hint_cpu;
        }

        // 在 allowed cpuset 中选 load 最低的 CPU
        let mut best_cpu = hint_cpu;
        let mut best_load: u64 = u64::MAX;
        for cpu in 0..cpu_count {
            if !Self::is_cpu_allowed(pid, cpu) {
                continue;
            }
            let sched = per_cpu_for(cpu);
            let load = sched.eevdf_rq.lock().total_weight.load(Ordering::Acquire);
            if load < best_load {
                best_load = load;
                best_cpu = cpu;
            }
        }
        best_cpu
    }

    /// 判定 `cpu` 是否处于空闲态: 已建立调度身份 (`current == idle != 0`) 且
    /// EEVDF 队列无待运行任务.
    fn is_cpu_idle(cpu: u32) -> bool {
        let sched = per_cpu_for(cpu);
        let cur = sched.current.load(Ordering::SeqCst);
        let idle = sched.idle.load(Ordering::SeqCst);
        cur != 0 && cur == idle && sched.eevdf_rq.lock().is_empty()
    }

    /// 在 allowed cpuset 内为 `pid` 挑选一个**空闲核**作为投送目标.
    ///
    /// 判据: 该核已建立调度身份 (`current == idle != 0`) 且 EEVDF 无待运行任务;
    /// 命中即返回该核. 单核或找不到空闲核时返回 `hint` (通常为当前核), 保证
    /// 退化路径仍可在当前核调度.
    ///
    /// **不复用 [`Self::select_cpu_for`]**: 后者优先返回 `hint`(当前核), 语义是
    /// "缓存亲和", 与本函数"投送到空闲核"相反 (E6).
    fn find_idle_cpu(pid: Pid, hint: u32) -> u32 {
        let cpu_count = crate::privileged::smp::get_cpu_count();
        if cpu_count <= 1 {
            return hint;
        }
        for cpu in 0..cpu_count {
            if cpu == hint || !Self::is_cpu_allowed(pid, cpu) {
                continue;
            }
            if Self::is_cpu_idle(cpu) {
                return cpu;
            }
        }
        hint
    }

    fn total_runnable_for(cpu_id: u32) -> usize {
        let sched = per_cpu_for(cpu_id);
        // IC2: 可运行数一律取自结构 (树长度), 不读并行计数器.
        let mut count = sched.eevdf_rq.lock().len();
        count += sched.dl_rq.lock().len();
        count += sched.rt_queue.lock().len();
        // 统计运行中的任务
        if sched.current.load(Ordering::SeqCst) != 0 {
            count += 1;
        }
        count
    }

    /// 跨核负载均衡: 按 `LOAD_BALANCE_THRESHOLD` 把任务从重载核搬到空闲核
    pub fn load_balance() {
        let cpu_count = crate::privileged::smp::get_cpu_count();
        if cpu_count <= 1 {
            return;
        }

        let this_cpu = crate::privileged::smp::get_current_cpu();
        let local_weight = {
            let sched = per_cpu_for(this_cpu);
            sched.eevdf_rq.lock().total_weight.load(Ordering::Acquire)
        };

        let mut max_weight: u64 = 0;
        let mut busiest_cpu: u32 = this_cpu;

        for cpu in 0..cpu_count {
            if cpu == this_cpu {
                continue;
            }
            let w = {
                let sched = per_cpu_for(cpu);
                sched.eevdf_rq.lock().total_weight.load(Ordering::Acquire)
            };
            if w > max_weight {
                max_weight = w;
                busiest_cpu = cpu;
            }
        }

        // 检查最忙 CPU 是否显著更忙 (按权重)
        if max_weight < local_weight.saturating_add(LOAD_BALANCE_THRESHOLD) {
            return;
        }

        // 偷取全程**同时持有源/目的两把 rq 锁** —— 分两段 (摘源后放锁再投目的) 会留下
        // "既不在源树也不在目的树" 的归属真空窗口, 并发唤醒正是在那里把同一任务投进
        // 第三棵树 (见 [`Self::eevdf_place_on`] 的同源说明).
        // 双持锁序: cpu index **升序** (同层级内定序, 见 docs/explain/ref-lock-order.md);
        // 两个方向相反的搬动者各持一把再抢对方那把, 即 AB-BA 死锁.
        let moved = if busiest_cpu < this_cpu {
            let mut src_rq = per_cpu_for(busiest_cpu).eevdf_rq.lock();
            let mut dst_rq = per_cpu_for(this_cpu).eevdf_rq.lock();
            Self::steal_locked(busiest_cpu, this_cpu, &mut src_rq, &mut dst_rq)
        } else {
            let mut dst_rq = per_cpu_for(this_cpu).eevdf_rq.lock();
            let mut src_rq = per_cpu_for(busiest_cpu).eevdf_rq.lock();
            Self::steal_locked(busiest_cpu, this_cpu, &mut src_rq, &mut dst_rq)
        };

        // 偷到的任务进了本核可运行集: 置重调度标记, 出 ISR 后由既有 `should_reschedule`
        // 路径决定是否立即上核 (本核此刻可能正跑 idle 任务).
        if moved > 0 {
            per_cpu_for(this_cpu)
                .need_reschedule
                .store(true, Ordering::SeqCst);
        }
    }

    /// 偷取候选批次 (E-05b): 合格前缀窗口内按**有效截止期降序**排列 `(deadline, pid)`。
    ///
    /// 候选窗口 = [`EevdfRunQueue::eligible_pids`] 给出的合格前缀, 宽度与本轮搬动
    /// 上限 [`LOAD_BALANCE_MAX_MOVE`] 相同: 只有 `lag >= 0` 的树上任务才允许迁走
    /// —— 欠账任务 (`lag < 0`) 的额度已用尽, 偷到别核等于替它逃避本轮约束。
    ///
    /// 窗口内优先取有效 `vd` 最大者 (最不急迫): 源核留下更紧迫的合格任务,
    /// 目的核收到的任务也不易立刻抢占其 current, 迁移扰动最小。同 `vd` 按 pid
    /// 升序定序, 保证候选次序可复现。
    ///
    /// 只由持源/目的双锁的 [`Self::steal_locked`] 调用; 读进程表仍在 rq 锁之后
    /// (锁序 `eevdf_rq -> PROCESS_TABLE`)。
    fn rank_steal_candidates(src: &EevdfRunQueue, out: &mut [(u64, Pid)]) -> usize {
        let limit = out.len().min(LOAD_BALANCE_MAX_MOVE);
        let mut pids = [0; LOAD_BALANCE_MAX_MOVE];
        let n = src.eligible_pids(&mut pids[..limit]);
        let mut ranked = 0usize;
        for &pid in &pids[..n] {
            let Some((vr, vd)) = PROCESS_TABLE.with_process(pid, |p| {
                (
                    p.eevdf_vruntime.load(Ordering::Acquire),
                    p.eevdf_vdeadline.load(Ordering::Acquire),
                )
            }) else {
                continue;
            };
            out[ranked] = (Self::effective_deadline(vd, vr), pid);
            ranked += 1;
        }
        out[..ranked].sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        ranked
    }

    /// 空核兜底候选: 按源树 `(vr, pid)` 升序取最左端至多 `LOAD_BALANCE_MAX_MOVE`
    /// 个, 不做合格前缀过滤. 只由 `dst.runnable_weight() == 0` 的
    /// [`Self::steal_locked`] 调用.
    fn idle_steal_candidates(src: &EevdfRunQueue, out: &mut [(u64, Pid)]) -> usize {
        let limit = out.len().min(LOAD_BALANCE_MAX_MOVE);
        let mut n = 0usize;
        for &(vr, pid) in &src.tree {
            if n >= limit {
                break;
            }
            out[n] = (vr, pid);
            n += 1;
        }
        n
    }

    /// 在同时持有 `src_cpu`/`dst_cpu` 两把 rq 锁的临界区内, 从源队列偷至多
    /// [`LOAD_BALANCE_MAX_MOVE`] 个任务到目的队列; 返回实际搬动数.
    ///
    /// 候选取合格前缀内最不急迫者 ([`Self::rank_steal_candidates`]); 搬动走
    /// `Migrate` 语义: `vr` 先经源/目的时基有界 lag 换算, 切片与剩余预算随任务
    /// 携带, 目的核不再按 floor 二次钳制 (两核 `tree_weight` 守恒, 目的
    /// `tree_sum_w_vr` 按换算后的落点记账)。
    ///
    /// 只由 [`Self::load_balance`] 按升序双持锁后调用 (锁序前提不在此处重建).
    /// 锁序 `eevdf_rq -> PROCESS_TABLE` 与本文件其余调度路径一致.
    fn steal_locked(
        src_cpu: u32,
        dst_cpu: u32,
        src: &mut EevdfRunQueue,
        dst: &mut EevdfRunQueue,
    ) -> usize {
        let mut ranked: [(u64, Pid); LOAD_BALANCE_MAX_MOVE] = [(0, 0); LOAD_BALANCE_MAX_MOVE];
        let mut n = Self::rank_steal_candidates(src, &mut ranked);
        // 目的核完全空闲 (W=0) 时不能被源核合格前缀挡住: 欠账任务在源核
        // `vr > V` 进不了 eligible 前缀, 但把 CPU 空着不跑任何任务只会让
        // 跨核时基背离永久化. 此时放开候选到源核树最左端 (最接近合格),
        // 迁到空核后独占队列, V 即自身 vr, 立即可运行.
        if n == 0 && dst.runnable_weight() == 0 {
            n = Self::idle_steal_candidates(src, &mut ranked);
        }
        let mut moved = 0usize;
        for &(_, pid) in &ranked[..n] {
            // 非阻塞认领: 已被他人认领者直接放过. 等待即死锁 —— 那个认领者正在等的
            // rq 锁就在我们手里.
            let Some(mut claim) = Self::try_claim_rq(pid) else {
                continue;
            };
            // 归属已不在源核 (候选取回后被别的路径搬走) 或任务正在源核上跑
            // (离树但记账): 两种都不能搬, 直接 continue —— 凭证 Drop 原样交回认领.
            if claim.prev_cpu != src_cpu
                || per_cpu_for(src_cpu).current.load(Ordering::SeqCst) == pid
                || !Self::is_cpu_allowed(pid, dst_cpu)
            {
                continue;
            }
            let (state, exiting, policy, vr, weight, on_rq, on_cpu, vd, slice_virt) = PROCESS_TABLE
                .with_process(pid, |p| {
                    (
                        p.get_state(),
                        p.exiting.load(Ordering::Acquire),
                        p.get_sched_policy(),
                        p.eevdf_vruntime.load(Ordering::Acquire),
                        p.eevdf_weight.load(Ordering::Acquire),
                        p.eevdf_on_rq.load(Ordering::Acquire),
                        p.eevdf_on_cpu.load(Ordering::Acquire),
                        p.eevdf_vdeadline.load(Ordering::Acquire),
                        p.eevdf_slice_virt.load(Ordering::Acquire),
                    )
                })
                .unwrap_or((
                    ProcessState::Zombie,
                    false,
                    SchedPolicy::Normal,
                    0,
                    0,
                    false,
                    false,
                    0,
                    0,
                ));
            // 投送屏障 (P-21): 被偷者若仍占用某个核 (上下文未保存完), 搬进本核队列
            // 就等于两核交叠同一块进程内核栈. 与 `place_locked` 同一判据, 不走
            // 下面的"不可调度即撤账摘除"分支 —— 它只是**暂时**不可搬, 账目属于源核.
            if on_cpu {
                continue;
            }
            let schedulable = state != ProcessState::Blocked
                && state != ProcessState::Zombie
                && state != ProcessState::Terminated
                && !exiting
                && policy == SchedPolicy::Normal;
            if !schedulable {
                // 与 `pick_eevdf_task` 同口径: 不可调度者撤账摘除, 不留树上占位 (IC2).
                src.dequeue(pid, weight, on_rq);
                let _ = PROCESS_TABLE.with_process(pid, |p| {
                    p.eevdf_on_rq.store(false, Ordering::Release);
                });
                claim.commit(NO_RQ_CPU);
                continue;
            }
            // 跨核迁移 = 记账随任务一起搬走: 两个核的 `vr` 是互不相交的时基,
            // 先取源核 `V` (离队前含本任务) 与目的核 `V`, 把相对 lag 截断到
            // ±当前虚拟切片后换算成目的时基落点; 目的核 floor 不再二次改写.
            let src_avg = src.avg_vruntime();
            let dst_weight = dst.runnable_weight();
            let rebased = if dst_weight == 0 {
                vr
            } else {
                rebase_cross_cpu_vruntime(vr, src_avg, dst.avg_vruntime(), slice_virt, slice_virt)
            };
            let remaining = vd.saturating_sub(vr);
            src.dequeue(pid, weight, on_rq);
            let placed = dst.migrate(pid, rebased, weight);
            let placed_avg = dst.avg_vruntime();
            let new_vd = placed.saturating_add(remaining);
            PROCESS_TABLE.with_process(pid, |p| {
                // IC1: 换算后的落点回写任务自身 vruntime.
                p.eevdf_vruntime.store(placed, Ordering::Release);
                p.eevdf_on_rq.store(true, Ordering::Release);
                p.eevdf_placed_once.store(true, Ordering::Release);
                // Migrate 携带切片剩余预算: 不重建本轮切片, 截止期随落点平移.
                p.eevdf_vdeadline.store(new_vd, Ordering::Release);
                // 落点现在属于目的核时基, 时基核与 `V` 快照一起更新.
                p.eevdf_last_cpu.store(dst_cpu, Ordering::Release);
                p.eevdf_last_avg.store(placed_avg, Ordering::Release);
            });
            claim.commit(dst_cpu);
            moved += 1;
        }
        moved
    }

    /// 为 PWM 设置 CPU 配额. 调用方必须持有 `SYSTEM_CAP_QUOTA_ADMIN`.
    pub fn set_quota(&self, pwm: u64, max_runtime: u64, period: u64) {
        let mut quotas = self.quotas.lock();
        let now = crate::privileged::timer::get_ticks();
        for q in quotas.iter_mut() {
            if q.used && q.pwm == pwm {
                q.max_runtime = max_runtime;
                q.period = period;
                q.consumed = 0;
                q.next_reset = now + period;
                return;
            }
        }
        for q in quotas.iter_mut() {
            if !q.used {
                q.used = true;
                q.pwm = pwm;
                q.max_runtime = max_runtime;
                q.period = period;
                q.consumed = 0;
                q.next_reset = now + period;
                return;
            }
        }
    }

    /// 移除指定 PWM 的 CPU 配额记录 (释放槽位供后续分配复用).
    pub fn remove_quota(&self, pwm: u64) {
        let mut quotas = self.quotas.lock();
        for q in quotas.iter_mut() {
            if q.used && q.pwm == pwm {
                q.used = false;
                q.pwm = 0;
                return;
            }
        }
    }

    /// 设置 PWM 的进程数上限.
    pub fn set_limit(&self, pwm: u64, max_procs: u32) {
        let mut limits = self.limits.lock();
        for l in limits.iter_mut() {
            if l.used && l.pwm == pwm {
                l.max_procs = max_procs;
                return;
            }
        }
        for l in limits.iter_mut() {
            if !l.used {
                l.used = true;
                l.pwm = pwm;
                l.max_procs = max_procs;
                l.current = 0;
                return;
            }
        }
    }

    /// 进程退出时递减进程计数 (由 `exit()` 调用)
    fn dec_limit(&self, pwm: u64) {
        if pwm == 0 {
            return;
        }
        let mut limits = self.limits.lock();
        for l in limits.iter_mut() {
            if l.used && l.pwm == pwm && l.current > 0 {
                l.current -= 1;
                return;
            }
        }
    }
}

/// 逐 CPU 采集 EEVDF 观测快照并串口输出每核一行 (K-07b 批3).
///
/// `eevdf_rq` 锁只在取快照与调用 `observation()` 期间持有; 输出与入表均在锁外.
fn snapshot_cpu_observations() -> Vec<(u32, EevdfObsSnapshot)> {
    let mut cpus: Vec<(u32, EevdfObsSnapshot)> = Vec::new();
    for index in 0..crate::privileged::config::MAX_CPUS {
        let Ok(cpu) = u32::try_from(index) else {
            break;
        };
        if !crate::privileged::smp::is_cpu_online(cpu) {
            continue;
        }
        let obs = per_cpu_for(cpu).eevdf_rq.lock().observation();
        crate::klog_info!(
            Process,
            "[SCHED] SNAP cpu={} V={} floor={} W={} tree_w={} run_w={} tree_n={} run_n={} lag_min={} lag_max={} wakeups={} slice_hits={} wait_n={} wait_avg_ns={} wait_max_ns={} conserve={}",
            cpu,
            obs.avg_vruntime,
            obs.floor,
            obs.total_weight,
            obs.tree_weight,
            obs.running_weight,
            obs.tree_len,
            obs.running_len,
            obs.lag_min,
            obs.lag_max,
            obs.counters.wakeups,
            obs.counters.slice_hits,
            obs.counters.wait_samples,
            obs.counters.wait_ns_avg(),
            obs.counters.wait_ns_max,
            if obs.conserve_ok { "ok" } else { "BAD" }
        );
        cpus.push((cpu, obs));
    }
    cpus
}

/// 以进程表只读扫描聚合各线程组可运行成员的 vr lag (K-07b 批3).
///
/// 返回 `(tgid, members, runnable, lag_min, lag_max)`; 无样本时以 `i128`
/// 极值作哨兵, 由打印侧归一为 0. `lag` 基准为成员所在 CPU 的 `V` 快照.
fn snapshot_tg_lags(cpus: &[(u32, EevdfObsSnapshot)]) -> Vec<(Pid, u32, u32, i128, i128)> {
    let mut groups: Vec<(Pid, u32, u32, i128, i128)> = Vec::new();
    for index in 1..crate::privileged::config::MAX_PROCESSES {
        let Ok(pid) = u32::try_from(index) else {
            break;
        };
        let Some((tgid, dead, normal, on_rq, rq_cpu, vr)) = PROCESS_TABLE.with_process(pid, |p| {
            (
                p.tgid(),
                matches!(
                    p.get_state(),
                    ProcessState::Zombie | ProcessState::Terminated
                ),
                p.get_sched_policy() == SchedPolicy::Normal,
                p.eevdf_on_rq.load(Ordering::Acquire),
                p.eevdf_rq_cpu.load(Ordering::Acquire),
                p.eevdf_vruntime.load(Ordering::Acquire),
            )
        }) else {
            continue;
        };
        if dead {
            continue;
        }
        let lag = if normal && on_rq {
            cpus.iter()
                .find(|(cpu, _)| *cpu == rq_cpu)
                .map(|(_, obs)| i128::from(obs.avg_vruntime) - i128::from(vr))
        } else {
            None
        };
        if let Some(group) = groups.iter_mut().find(|group| group.0 == tgid) {
            group.1 = group.1.saturating_add(1);
            if let Some(lag) = lag {
                group.2 = group.2.saturating_add(1);
                group.3 = group.3.min(lag);
                group.4 = group.4.max(lag);
            }
        } else {
            let (runnable, lag_min, lag_max) = if let Some(lag) = lag {
                (1, lag, lag)
            } else {
                (0, i128::MAX, i128::MIN)
            };
            groups.push((tgid, 1, runnable, lag_min, lag_max));
        }
    }
    groups
}

/// 串口输出线程组 lag 汇总行 (K-07b 批3).
fn print_tg_lags(groups: &[(Pid, u32, u32, i128, i128)]) {
    for (tgid, members, runnable, lag_min, lag_max) in groups {
        let (lag_min, lag_max) = if *runnable == 0 {
            (0, 0)
        } else {
            (*lag_min, *lag_max)
        };
        crate::klog_info!(
            Process,
            "[SCHED] TG tgid={} members={} runnable={} lag_min={} lag_max={}",
            tgid,
            members,
            runnable,
            lag_min,
            lag_max
        );
    }
}

/// 全局调度器实例
pub static SCHEDULER: Scheduler = Scheduler::new();

/// 调度器就绪标志 (初始化为 false, 初始化入口执行完毕后置 true)
pub static SCHEDULER_READY: AtomicBool = AtomicBool::new(false);

/// 调度器子系统初始化入口 — 初始化全局调度器并置位 [`SCHEDULER_READY`]。
///
/// 具体工作 (建立 BSP per-CPU 状态、idle 任务与 init 进程) 由
/// [`Scheduler::init`] 完成; 本函数仅负责对外暴露入口并发布就绪标志。
pub fn init() {
    SCHEDULER.init();
    // D6: 进程级 tick 与跨核 resched IPI 只登记重调度请求 (见
    // `cpu_queue::mark_resched_pending_local`), 实际切换由中断退出路径在
    // `do_softirq()` 返回后经 `cpu_queue::run_pending_resched` 执行.
    SCHEDULER_READY.store(true, Ordering::Release);
}

/// L-2 取证: 用户态故障终止路径的返回点是否仍落回已死 TCB.
///
/// 两架构的 `TerminateProcess` 都是 `process_exit` + `scheduler_yield` 后返回
/// 异常出口 (x86_64 走 IRET, aarch64 进入 `wfi` 死循环). 正常情形下
/// `schedule()` 在其中切离, 本探测点要等该 TCB **下次**被调度才执行, 彼时状态
/// 可运行、不发射; 一旦"没切走"或"死 TCB 又被调度", 这里就是直接读数.
pub(crate) fn redispatch_diag_iret() {
    if let Some(pid) = Scheduler::current() {
        Scheduler::redispatch_probe(&RD_IRET, "iret", pid);
    }
}

#[cfg(test)]
mod redispatch_tests {
    use super::{AtomicU64, Ordering, Process, ProcessState, REDISPATCH_PRINT_BUDGET, Scheduler};

    #[test]
    fn emit_filters_runnable_state_and_bounds_budget() {
        static BUDGET: AtomicU64 = AtomicU64::new(0);
        assert!(
            !Scheduler::redispatch_emit(&BUDGET, "test", 1, 1, ProcessState::Ready, false),
            "可运行且组未退出: 不得发射"
        );
        assert_eq!(BUDGET.load(Ordering::Relaxed), 0, "不发射即不消费预算");
        for i in 0..REDISPATCH_PRINT_BUDGET {
            assert!(
                Scheduler::redispatch_emit(&BUDGET, "test", 1, 1, ProcessState::Zombie, false),
                "第 {i} 行仍在预算内"
            );
        }
        assert!(
            !Scheduler::redispatch_emit(&BUDGET, "test", 1, 1, ProcessState::Terminated, true),
            "预算耗尽后同一站点不再发射"
        );
    }

    #[test]
    fn same_task_fast_path_restores_ready_to_running() {
        let process = Process::new(9001, "fastpath-ready", None);
        assert!(process.set_state_safe(ProcessState::Ready).is_ok());
        Scheduler::restore_current_running(&process);
        assert_eq!(process.get_state(), ProcessState::Running);
    }

    #[test]
    fn same_task_fast_path_does_not_revive_blocked() {
        let process = Process::new(9002, "fastpath-blocked", None);
        assert!(process.set_state_safe(ProcessState::Ready).is_ok());
        assert!(process.set_state_safe(ProcessState::Running).is_ok());
        assert!(process.set_state_safe(ProcessState::Blocked).is_ok());
        Scheduler::restore_current_running(&process);
        assert_eq!(process.get_state(), ProcessState::Blocked);
    }

    #[test]
    fn emit_reports_group_exit_even_when_state_is_runnable() {
        static BUDGET: AtomicU64 = AtomicU64::new(0);
        assert!(
            Scheduler::redispatch_emit(&BUDGET, "test", 2, 2, ProcessState::Running, true),
            "组已整体退出即 L-2 形态, 即便成员状态看着可运行"
        );
    }
}
