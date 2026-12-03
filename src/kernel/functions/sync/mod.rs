#![deny(unsafe_code)]
//! 同步原语 — functions 层安全代理
//!
//! ## 状态 (v2.12, 2026-06-04)
//!
//! Phase 2.5 sync 迁移 (1/N): 封装 `kernel::sync` 强类型与安全 RAII Guard:
//! - [x] types — `LockState` / `TryLockResult` / `IrqSaveFlags` / `SpinLockInner` 等
//! - [x] spinlock — 自旋锁 API (lock/unlock/trylock + irqsave/irq 版本)
//! - [x] mutex — 睡眠锁 API (lock/unlock/trylock + owner/timeout)
//! - [x] rwlock — 读写锁 API (read_lock/write_lock/try + irqsave 版本)
//! - [x] atomic — 原子操作 re-export
//! - [x] seqlock / rcu / arch — 顺序锁/RCU/arch 内存屏障 re-export
//! - [x] smp fregs — `smp_wmb` / `smp_rmb` / `smp_mb` 跨 CPU 内存屏障
//! - [x] irq 控制 — `disable_interrupts` / `restore_interrupts` / `scheduler_yield`
//!
//! ## 迁移方法
//!
//! sync 子系统本身就是 100% 安全 Rust (`unsafe` 仅出现在 FFI 包装),
//! functions 层职责:
//! 1. 把所有 FFI `*mut T` / `*const T` 接口隔离在 privileged 层
//! 2. 暴露类型安全 RAII 接口 (SpinLockGuard / MutexGuard / RwLockGuard) 供 functions 用户使用
//! 3. 0 unsafe 出现在 functions 层
//!
//! 评估日期: 2026-06-04

// ============================================================================
// 强类型 re-export
// ============================================================================

/// T6-9: 同步原语类型定义 (原 privileged/sync/types.rs)
pub mod types;

/// 锁状态枚举
pub use types::LockState;

/// `try_lock` 结果
pub use types::TryLockResult;

/// 自旋锁内核表示 (FFI 桥接用, 一般不直接访问)
pub use types::{CondVarInner, MutexInner, RwLockInner, SpinLockInner};

/// 中断保存标志
pub use types::IrqSaveFlags;

// ============================================================================
// RAII Guard (类型安全, 替代裸 lock/unlock 配对)
// ============================================================================

/// 自旋锁 RAII 守卫 (`&mut T` 借用于锁内, 析构自动释放)
pub use types::SpinLockGuard;

/// 互斥锁 RAII 守卫
pub use types::MutexGuard;

/// 读锁 RAII 守卫
pub use types::RwLockReadGuard;

/// 写锁 RAII 守卫
pub use types::RwLockWriteGuard;

// ============================================================================
// 闭包作用域 API
// ============================================================================

/// 闭包作用域锁 API (`with` / `with_mut` / `try_with`), 保证守卫不逃出临界区
pub mod scoped;

/// 优先级继承互斥锁 (Phase P1 #3)
pub mod pi_mutex;

pub use pi_mutex::{
    PiMutex, PiMutexError, PiMutexResult, lock as pi_lock, try_lock as pi_try_lock,
};

// ============================================================================
// 中断控制 (用于 irqsave 风格的锁)
// ============================================================================

/// 禁用中断并返回保存的 flags
///
/// **调用方约束**: 必须在中断上下文或单 CPU 上下文调用, 配对使用 `restore_interrupts`.
#[must_use]
pub fn disable_interrupts() -> IrqSaveFlags {
    crate::privileged::sync::disable_interrupts()
}

/// 恢复中断到指定 flags
pub fn restore_interrupts(flags: IrqSaveFlags) {
    crate::privileged::sync::restore_interrupts(flags);
}

/// 无条件开启当前 CPU 中断 (`IF=1`)
///
/// 用于阻塞等待前强制让本地中断可达; 与 `disable_interrupts` 保存的
/// flags 配对, 由调用方在等待结束后 `restore_interrupts` 还原.
pub fn interrupt_enable() {
    crate::privileged::sync::arch::interrupt_enable();
}

/// 中断禁用 RAII 守卫 (析构时自动恢复中断)
pub struct IrqDisabled {
    flags: IrqSaveFlags,
}

impl IrqDisabled {
    /// 进入临界区 (禁用中断)
    #[must_use]
    pub fn enter() -> Self {
        Self {
            flags: disable_interrupts(),
        }
    }
}

impl Drop for IrqDisabled {
    fn drop(&mut self) {
        restore_interrupts(self.flags);
    }
}

// ============================================================================
// 跨 CPU 内存屏障
// ============================================================================

/// 写内存屏障 (跨 CPU 顺序)
pub fn smp_wmb() {
    crate::privileged::sync::smp_wmb();
}

/// 读内存屏障
pub fn smp_rmb() {
    crate::privileged::sync::smp_rmb();
}

/// 读写全屏障
pub fn smp_mb() {
    crate::privileged::sync::smp_mb();
}

// ============================================================================
// 调度器桥接
// ============================================================================

/// 当前进程 PID (0 表示内核线程 / 启动期)
#[must_use]
pub fn current_pid() -> u32 {
    crate::privileged::proc::process_get_current_pid()
}

/// 主动让出 CPU
pub fn scheduler_yield() {
    crate::privileged::proc::scheduler_yield();
}

// ============================================================================
// 错误
// ============================================================================

/// 同步原语错误 — TD-20: 收敛到 `KernelError`, 2 字段 sync 特有 + 1 共享包装.
///
/// 字段说明:
///   - `Deadlock`: 同线程重复 lock (POSIX EDEADLK=35 但语义不通用)
///   - `Timeout`: 加锁超时 (POSIX ETIMEDOUT=110)
///   - `Kernel(KernelError)`: 共享错误 (`WouldBlock` / Other) 走单一来源
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncError {
    /// 死锁 (同线程重复 lock)
    Deadlock,
    /// 超时
    Timeout,
    /// 共享 `KernelError` 包装
    Kernel(crate::functions::error::KernelError),
}

impl SyncError {
    /// 映射为 POSIX errno
    #[must_use]
    pub fn to_errno(self) -> Errno {
        use Errno as E;
        match self {
            Self::Deadlock => E::Edeadlk,
            Self::Timeout => E::Etimedout,
            Self::Kernel(e) => e.as_errno(),
        }
    }

    /// 由 C 风格返回码构造同步错误 (负值为 errno)。
    #[must_use]
    pub fn from_i32(rc: i32) -> Self {
        use crate::functions::error::KernelError as K;
        match rc {
            -11 => Self::Kernel(K::WouldBlock),
            -35 => Self::Deadlock,
            -110 => Self::Timeout,
            rc => Self::Kernel(K::Other(rc)),
        }
    }
}

/// 同步子系统统一结果类型 (成功值或 `SyncError`)。
pub type SyncResult<T> = Result<T, SyncError>;

use crate::privileged::syscall::Errno;

// ============================================================================
// Futex — 用户态同步原语
// ============================================================================

pub mod epoll;
pub mod futex;

pub mod irq_lock;
pub mod once;

/// Lockdep — 运行时锁依赖检测器 (P1)
pub mod lockdep;
