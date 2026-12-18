#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植锁抽象.
//!
//! 裸机内核使用 Edgine 的 `IrqSpinLock`; host 测试进程使用 `std::sync::Mutex`.
//! 核心代码只依赖这里导出的 [`EgfsMutex`], 不直接选择具体锁实现.

#[cfg(any(test, feature = "host-test"))]
mod imp {
    use std::sync::{Mutex, MutexGuard};

    /// 可移植互斥锁 (host 测试实现).
    pub struct EgfsMutex<T>(Mutex<T>);

    impl<T> EgfsMutex<T> {
        /// 创建新的互斥锁.
        pub const fn new(value: T) -> Self {
            Self(Mutex::new(value))
        }

        /// 获取锁; 锁中毒时取回内部数据以保持测试可继续诊断.
        pub fn lock(&self) -> MutexGuard<'_, T> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }
}

#[cfg(not(any(test, feature = "host-test")))]
mod imp {
    use crate::functions::sync::irq_lock::IrqSpinLock;

    /// 可移植互斥锁 (裸机内核实现).
    pub struct EgfsMutex<T>(IrqSpinLock<T>);

    impl<T> EgfsMutex<T> {
        /// 创建新的互斥锁.
        pub const fn new(value: T) -> Self {
            Self(IrqSpinLock::new(value))
        }

        /// 获取中断安全自旋锁.
        pub fn lock(&self) -> crate::privileged::sync::IrqSpinLockGuard<'_, T> {
            self.0.lock()
        }
    }
}

pub use imp::EgfsMutex;
