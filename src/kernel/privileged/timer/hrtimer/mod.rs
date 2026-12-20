//! 高精度定时器框架 (High-Resolution Timer)
//!
//! 提供纳秒级精度的内核定时器机制：
//! - **单次触发** (one-shot): 到期执行回调后自动移除
//! - **周期触发** (periodic): 到期执行回调后自动重新入队
//! - **取消**: 随时取消未触发的定时器
//!
//! ## 架构
//!
//! ```text
//! HrTimer Privileged
//! ├── hrtimer.rs       核心数据结构与 API
//! │   ├── HrTimer      定时器对象 (内嵌侵入式红黑树节点)
//! │   ├── TimerBase    每 CPU 一棵树 + 一把锁 (无全局队列)
//! │   └── hrtimer_*    公共 API
//! │
//! ├── [x86_64] LAPIC Timer one-shot 模式 (Phase 2)
//! └── [aarch64] Generic Timer CNTP_CVAL one-shot (Phase 2)
//! ```
//!
//! ## 使用示例
//!
//! ```rust,no_run
//! use kernel::privileged::timer::hrtimer::{HrTimer, HrTimerRestart, hrtimer_start};
//!
//! struct MyDevice {
//!     timer: HrTimer,
//! }
//!
//! fn my_timer_callback(_timer: &HrTimer, _seq: u64) -> HrTimerRestart {
//!     // 处理超时逻辑; `_seq` 为本次激活的入队序号, 需要代际校验时使用
//!     HrTimerRestart::Periodic  // 或 OneShot
//! }
//!
//! // 初始化并启动 (10ms 后触发)
//! device.timer.init(my_timer_callback);
//! let _ = hrtimer_start(&device.timer, 10_000_000);  // 10ms = 10_000_000 ns
//! ```
//!
//! # Safety
//!
//! - HrTimer 必须在有效内存中 (通常嵌入其他结构体), 生命周期覆盖 `Pending` /
//!   `Running` / `Shutdown` 状态. `hrtimer_try_cancel` 在所属 base 锁内真出队后即可返回; 若回调
//!   已被收集/正在执行, 它返回 `Busy`, 此时调用方仍须保活. `hrtimer_cancel`
//!   会等到在途回调退出后返回, 返回即可释放 timer 内存.
//! - **阻塞取消的锁域约束**: 等待期间 `hrtimer_cancel` 不持 base 锁, 但调用方不得
//!   持有回调所需的任何锁 (否则回调无法前进 ⇒ 死锁). 不得在自身回调内、中断
//!   上下文或关中断上下文调用 `hrtimer_cancel`; 这些场景用 `hrtimer_try_cancel`.
//! - 回调在中断上下文执行, 不可睡眠
//! - 回调内不得再取消自身并等待其退出

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::privileged::config::MAX_CPUS;
use crate::privileged::error::KernelError;
use crate::privileged::smp;
use crate::privileged::sync::IrqSpinLock as Mutex;

use super::rb_tree::{RbNode, RbTree};
// ============================================================================
// 公共类型
// ============================================================================

/// 定时器回调返回值 — 控制定时器是否重新入队
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HrTimerRestart {
    /// 单次触发, 回调后移除
    OneShot,
    /// 周期触发, 按 `interval_ns` 重新入队
    Periodic,
}

/// 定时器回调函数类型
///
/// 第 2 个参数是本次激活的入队序号 (`run_queues` 收集条目时携带), 供需要
/// 代际校验的调用方 (如 timerfd 槽位复用) 丢弃迟到回调.
///
/// # 约束
/// - 在中断上下文执行, 不可睡眠
/// - 不可长时间阻塞 (建议 < 1ms)
/// - 回调在 base 锁释放后执行, 允许调用 `hrtimer_start` 自行重挂 (timerfd
///   周期路径依赖此语义); 自行重挂后应返回 [`HrTimerRestart::OneShot`],
///   框架不会覆盖回调写入的 Pending 状态
pub type HrTimerCallback = fn(&HrTimer, u64) -> HrTimerRestart;

/// 定时器状态
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HrTimerState {
    /// 刚构造, 尚未 `init`
    Uninit,
    /// 已初始化或已取消, 未入队, 无在途回调
    Inactive,
    /// 已入队等待触发
    Pending,
    /// 回调正在执行
    Running,
    /// 已 shutdown: 拒绝入队, 回调自重挂/Periodic 重挂失效
    Shutdown,
}

/// 非阻塞取消结果
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    /// 本次调用真正摘除了一个 Pending 激活 (返回即可释放)
    Cancelled,
    /// 没有待取消的激活 (已 Inactive, 或定时器从未入队)
    NotPending,
    /// 回调已被收集/正在执行; 不能安全释放, 须等待 `in_flight` 清零后重试
    Busy,
}

/// 启动定时器的结果
///
/// 取代旧 API 的 `0` 哨兵: `0` 曾同时表示框架未就绪、未 init、已 shutdown,
/// 调用方无法区分也无法据此诊断。`Started` 内保留入队序号 (恒非 0)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use = "启动结果必须被消费; 非 Started 表示定时器未入队"]
pub enum StartOutcome {
    /// 已入队; 携带本次激活的入队序号 (恒非 0)
    Started(u64),
    /// hrtimer 框架尚未 `hrtimer_init()`
    NotReady,
    /// 定时器尚未 `init` (`HrTimerState::Uninit`)
    NotInitialized,
    /// 定时器已 `hrtimer_shutdown`
    Shutdown,
}

impl StartOutcome {
    /// 是否成功入队
    #[must_use]
    pub fn is_started(self) -> bool {
        matches!(self, Self::Started(_))
    }
}

/// `init` 在活动定时器上的运行时拒绝原因
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitError {
    /// 定时器仍在队列中 (`Pending`)
    Pending,
    /// 回调正在执行 (`Running`)
    Running,
    /// 状态已收敛但 `in_flight` 尚未清零 (取消/重挂窗口)
    InFlight,
    /// CPU offline 强制迁移在途 (节点已离源 base、尚未插入目标 base)
    Migrating,
}

// ============================================================================
// per-CPU 定时器基
// ============================================================================

/// 红黑树排序键: `(到期时间, 激活序号)`。
///
/// 到期时间相同时按激活序号稳定排序；序号单调递增且非零，因此同一个
/// `HrTimer` 不会在同一键上被重复插入。
type TimerKey = (u64, u64);

/// 一个 base 的生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BaseState {
    /// base 可接收新定时器、参与本 CPU 分发
    Online,
    /// CPU 正在下线：拒绝新分发，已有 Pending 迁移到 `quiesce_target`
    Quiescing,
    /// CPU 尚未上线或已下线，拒绝新激活
    Offline,
}

/// base 锁内数据。
struct BaseInner {
    /// 侵入式红黑树，节点内嵌在 `HrTimer` 里
    tree: RbTree<TimerKey>,
    /// base 生命周期状态
    state: BaseState,
    /// 已摘树、回调尚未返回的条目数（quiesce 判据）。
    ///
    /// 全部用 `u16`: `TIMER_BASES` 是 `MAX_CPUS = 1024` 个常驻 base，字段收窄
    /// 后 `BaseInner` 仍为 24 字节，避免 1024 核容量包络把内核镜像顶过
    /// `USER_CODE_BASE`（K-08）。`running` 超过 65535 时饱和。
    running: u16,
    /// 从本 base 摘下、尚未插入目标的迁移数（quiesce 判据）
    migrations: u16,
    /// `Quiescing` 期间新激活的落点；仅 `Quiescing` 时有效 (`NO_CPU` = 无)
    quiesce_target: u16,
}

impl BaseInner {
    const fn new() -> Self {
        Self {
            tree: RbTree::new(),
            state: BaseState::Offline,
            running: 0,
            migrations: 0,
            quiesce_target: NO_CPU,
        }
    }
}

// SAFETY: `BaseInner` 只在对应 `TimerBase` 的自旋锁内被访问；树中节点的地址来自
// Pending/Running 期间保持存活的 `HrTimer`，锁外只通过 `HrTimer` 自带的原子状态读取。
unsafe impl Send for BaseInner {}

/// 一个 CPU 的定时器基：一把锁 + 一棵树 + 运行计数。
struct TimerBase {
    base_lock: Mutex<BaseInner>,
}

impl TimerBase {
    const fn new() -> Self {
        Self {
            base_lock: Mutex::new(BaseInner::new()),
        }
    }
}

/// 每个 CPU 一个 base；无全局后备队列。
static TIMER_BASES: [TimerBase; MAX_CPUS] = [const { TimerBase::new() }; MAX_CPUS];

/// 当前处于 `Online` 的 base 数量；用于拒绝最后一个在线 CPU 下线。
static ONLINE_BASE_COUNT: AtomicU32 = AtomicU32::new(0);

/// 串行化 `try_init` 与 `Inactive -> Pending` 首次绑定，消除回调/到期字段
/// 写入与首次入队之间的 TOCTOU。锁序固定为 `TIMER_INIT_LOCK -> TIMER_BASE`。
static TIMER_INIT_LOCK: Mutex<()> = Mutex::new(());

fn base_for_cpu(cpu: u32) -> Option<&'static TimerBase> {
    TIMER_BASES.get(cpu as usize)
}

fn current_cpu_for_timer() -> Option<u32> {
    let cpu = smp::current_cpu_index();
    if (cpu as usize) < MAX_CPUS {
        Some(cpu)
    } else {
        None
    }
}

fn next_activation_seq() -> u64 {
    QUEUE_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 从树节点反查 `HrTimer`。
///
/// `HrTimer::node` 是 `#[repr(C)]` 的首字段，节点地址等于定时器地址。
///
/// # Safety
///
/// `node` 必须来自一个仍存活、且 `node` 为首字段的 `HrTimer`。
unsafe fn timer_from_node(
    node: core::ptr::NonNull<RbNode<TimerKey>>,
) -> core::ptr::NonNull<HrTimer> {
    node.cast()
}

// ============================================================================
// HrTimer — 定时器对象 (嵌入用户结构体)
// ============================================================================

/// 高精度定时器
///
/// 设计为嵌入用户结构体使用 (类似 Linux `struct hrtimer`)。
/// 用户负责 `HrTimer` 的内存生命周期: 从 `init()` 到最后一次回调返回 `OneShot` 之间,
/// `HrTimer` 必须在有效内存中。
///
/// # 线程安全
///
/// - `expiry_ns` / `interval_ns` / `callback` / `state` / `queue_seq` / `base_id`
///   均为原子量, 支持跨 CPU 读写; `init` 只接收 `&self`, 不再要求调用方独占引用
/// - 入队/出队/收集由所属 CPU 的 `TimerBase` 锁保护; 回调在锁释放后执行
///   (允许回调内重挂)
/// - 取消在 base 锁内真出队; 若回调已被收集/正在执行 (`in_flight`), `try_cancel`
///   返回 `Busy`, `cancel` 等待其在途回调退出后返回
///
/// `node` 必须是首字段: `timer_from_node` 依赖节点地址回推定时器地址.
#[repr(C)]
pub struct HrTimer {
    /// 侵入式红黑树节点 (首字段, 地址即 `HrTimer` 地址)
    node: UnsafeCell<RbNode<TimerKey>>,
    /// 当前绑定的 CPU base (`NO_BASE` = 未绑定)
    base_id: AtomicU32,
    /// 绝对到期时间 (纳秒)
    expiry_ns: AtomicU64,
    /// 周期间隔 (纳秒), 0 = 单次
    interval_ns: AtomicU64,
    /// 回调函数 (fn 指针按 usize 存; 0 = 未设置 ⇒ `noop_callback`)
    callback: AtomicUsize,
    /// 当前状态
    state: AtomicU64, // 编码为 HrTimerState 的 u64
    /// 队列内序号 (用于快速定位, 0 = 未入队)
    queue_seq: AtomicU64,
    /// 是否已被收集/回调在途 (dispatch 退出前为 true; 取消方据此判定 Busy)
    in_flight: AtomicBool,
    /// CPU offline 强制迁移的瞬态: 节点已离源 base、尚未插入目标 base.
    /// `try_cancel` 见到 true 返回 `Busy`; `start` 返回 `NotReady`; `shutdown`
    /// 先等待其清零, 避免锁到错误的 base.
    migrating: AtomicBool,
}

// SAFETY: `HrTimer` 的标量字段全部是原子量或只在 base 锁内读写的节点; 节点地址
// 只在所属 base 树中、由该 base 锁保护。跨线程/跨核共享引用本身不会产生对节点
// 字段的数据竞争; timer 内存生命周期由 `hrtimer_start` 的 `# Safety` 契约承担。
unsafe impl Send for HrTimer {}
// SAFETY: 同上; `&HrTimer` 可跨核共享, 树结构修改必须经所属 base 锁。
unsafe impl Sync for HrTimer {}

impl HrTimer {
    /// 创建未初始化的 `HrTimer`
    ///
    /// 必须调用 `init()` 后才能使用。
    #[must_use]
    pub const fn uninit() -> Self {
        Self {
            node: UnsafeCell::new(RbNode::new((0, 0))),
            base_id: AtomicU32::new(NO_BASE),
            expiry_ns: AtomicU64::new(0),
            interval_ns: AtomicU64::new(0),
            callback: AtomicUsize::new(0),
            state: AtomicU64::new(HrTimerState::Uninit as u64),
            queue_seq: AtomicU64::new(0),
            in_flight: AtomicBool::new(false),
            migrating: AtomicBool::new(false),
        }
    }

    /// 初始化定时器
    ///
    /// 设置回调函数, 状态置为 `Inactive`。可从 `Uninit`、`Inactive` 或
    /// `Shutdown` 调用; `Pending`/`Running`/仍有在途回调时调用是编程错误。
    ///
    /// 运行时检查在 `TIMER_INIT_LOCK` 内完成 (`try_init`)，不再依赖 debug 构建的断言；
    /// [`init`](Self::init) 对活动定时器直接 panic，需要可恢复判定的调用方
    /// 应使用 [`try_init`](Self::try_init)。
    ///
    /// 只接收 `&self`: 回调指针经原子量写入, 与 base 侧跨核读取构成 Release/Acquire
    /// 同步, 不再要求调用方持有独占引用 (`&mut`)。
    ///
    /// # Panics
    ///
    /// 定时器仍 `Pending` / `Running`，或 `in_flight` 未清零时 panic。调用方若需
    /// 可恢复判定应使用 [`try_init`](Self::try_init)。
    pub fn init(&self, callback: HrTimerCallback) {
        if let Err(err) = self.try_init(callback) {
            panic!("HrTimer::init called on active timer: {err:?}");
        }
    }

    /// 可诊断地初始化定时器
    ///
    /// 与 [`init`](Self::init) 相同，但活动定时器返回错误而不是 panic。
    /// `TIMER_INIT_LOCK` 同时串行化 `try_init` 与 `Inactive` 首次 `start`，
    /// 避免“检查后被并发入队”的 TOCTOU；
    /// 字段写入全部在状态发布为 `Inactive` 之前完成。
    ///
    /// # Errors
    ///
    /// 定时器 `Pending` / `Running` 或 `in_flight` 非零时返回对应 [`InitError`]。
    pub fn try_init(&self, callback: HrTimerCallback) -> Result<(), InitError> {
        let _init = TIMER_INIT_LOCK.lock();

        match self.state() {
            HrTimerState::Pending => return Err(InitError::Pending),
            HrTimerState::Running => return Err(InitError::Running),
            HrTimerState::Uninit | HrTimerState::Inactive | HrTimerState::Shutdown => {}
        }
        if self.in_flight.load(Ordering::Acquire) {
            return Err(InitError::InFlight);
        }
        if self.migrating.load(Ordering::Acquire) {
            return Err(InitError::Migrating);
        }

        self.callback.store(callback as usize, Ordering::Release);
        self.expiry_ns.store(0, Ordering::Relaxed);
        self.interval_ns.store(0, Ordering::Relaxed);
        self.queue_seq.store(0, Ordering::Relaxed);
        self.base_id.store(NO_BASE, Ordering::Relaxed);
        self.migrating.store(false, Ordering::Relaxed);
        // `Uninit` 与 `Shutdown` 不可能在树中; 重置节点指针, 避免复用时带入旧链接.
        // SAFETY: 持 `TIMER_INIT_LOCK` 且定时器非 Pending/Running, 节点不在此刻的树中.
        unsafe { (*self.node.get()).reset() };
        // 字段写完之后才发布 Inactive: 并发的 start 看到 Inactive 时，回调与
        // expiry/interval 已就绪。
        self.state
            .store(HrTimerState::Inactive as u64, Ordering::Release);
        Ok(())
    }

    /// 读取当前回调 (0 = 未设置 ⇒ `noop_callback`)
    fn callback_fn(&self) -> HrTimerCallback {
        let raw = self.callback.load(Ordering::Acquire);
        if raw == 0 {
            return noop_callback;
        }
        // SAFETY: `callback` 只由 `init` 以 `HrTimerCallback as usize` 写入非零值,
        // 该整数值就是同类型的函数指针; 本处按原类型还原位模式, 不构造新地址.
        unsafe { core::mem::transmute::<usize, HrTimerCallback>(raw) }
    }

    /// 获取到期时间 (纳秒)
    pub fn expiry_ns(&self) -> u64 {
        self.expiry_ns.load(Ordering::Acquire)
    }

    /// 当前激活序号 (最近一次 `hrtimer_start` 分配的入队序号; 0 = 未入队/已取消)
    ///
    /// 与回调第 2 参数的比较用于代际校验: 定时器被重新入队或取消后, 旧激活
    /// 的迟到回调携带的序号与当前值不一致, 应被丢弃.
    pub fn activation_seq(&self) -> u64 {
        self.queue_seq.load(Ordering::Acquire)
    }

    /// 当前绑定的 CPU base 索引 (`None` = 未绑定)
    pub fn base_id(&self) -> Option<u32> {
        let id = self.base_id.load(Ordering::Acquire);
        if id == NO_BASE { None } else { Some(id) }
    }

    fn node_ptr(&self) -> core::ptr::NonNull<RbNode<TimerKey>> {
        // SAFETY: `UnsafeCell` 的地址恒非空, `node` 是结构体内存的一部分.
        unsafe { core::ptr::NonNull::new_unchecked(self.node.get()) }
    }

    /// 写树键。调用方必须持有该 timer 所属 base 的锁。
    fn set_node_key(&self, expiry: u64, seq: u64) {
        // SAFETY: 节点当前不在树中, 且调用方持有所属 base 锁; 不会有并发树遍历.
        unsafe { (*self.node.get()).key = (expiry, seq) };
    }

    /// 获取周期间隔 (纳秒)
    pub fn interval_ns(&self) -> u64 {
        self.interval_ns.load(Ordering::Acquire)
    }

    /// 获取当前状态
    pub fn state(&self) -> HrTimerState {
        match self.state.load(Ordering::Acquire) {
            1 => HrTimerState::Inactive,
            2 => HrTimerState::Pending,
            3 => HrTimerState::Running,
            4 => HrTimerState::Shutdown,
            _ => HrTimerState::Uninit,
        }
    }

    /// 是否处于 Pending 状态
    pub fn is_pending(&self) -> bool {
        self.state() == HrTimerState::Pending
    }

    /// 推进周期定时器到下一个周期
    ///
    /// 如果当前时间已超过到期时间, 按 `interval_ns` 向前推进到期时间,
    /// 直到到期时间 > 当前时间。
    ///
    /// 返回跳过的周期数。
    pub fn forward(&self, now_ns: u64) -> u64 {
        let interval = self.interval_ns.load(Ordering::Acquire);
        if interval == 0 {
            return 0;
        }

        let mut expiry = self.expiry_ns.load(Ordering::Acquire);
        let mut skipped = 0u64;

        while expiry <= now_ns {
            expiry += interval;
            skipped += 1;
        }

        if skipped > 0 {
            self.expiry_ns.store(expiry, Ordering::Release);
        }

        skipped
    }

    fn set_state(&self, state: HrTimerState) {
        self.state.store(state as u64, Ordering::Release);
    }
}

/// 空回调 (未初始化定时器的默认值)
fn noop_callback(_timer: &HrTimer, _seq: u64) -> HrTimerRestart {
    HrTimerRestart::OneShot
}

/// base 索引哨兵: 未绑定任何 CPU.
const NO_BASE: u32 = u32::MAX;

/// `BaseInner::quiesce_target` 的"无目标"哨兵 (`MAX_CPUS` 远小于 u16 上限).
const NO_CPU: u16 = u16::MAX;

/// 全局激活序号计数器
static QUEUE_SEQ: AtomicU64 = AtomicU64::new(1);

/// 框架初始化标志
static HRTIMER_READY: AtomicBool = AtomicBool::new(false);

mod base;
mod cancel;
mod clock;
mod run;
mod start;

pub use base::{
    CpuTimerError, hrtimer_cpu_online, hrtimer_cpu_quiesce, hrtimer_init, is_hrtimer_ready,
};
pub use cancel::{hrtimer_cancel, hrtimer_shutdown, hrtimer_try_cancel};
pub use clock::{hrtimer_clock_read, hrtimer_sleep};
pub use run::{hrtimer_next_expiry, hrtimer_pending_count, hrtimer_run_queues};
pub use start::{hrtimer_start, hrtimer_start_periodic, hrtimer_start_rel};

#[cfg(test)]
use self::run::{collapse_running_to_inactive, dispatch_expired};
#[cfg(test)]
use self::start::{start_inactive_on, start_with_ready};

#[cfg(test)]
mod tests;

#[cfg(feature = "kernel_test")]
mod kernel_tests;

#[cfg(feature = "kernel_test")]
pub use kernel_tests::register_hrtimer_tests;
