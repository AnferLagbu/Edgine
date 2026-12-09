#![deny(unsafe_code)]
//! 内存管理 — functions 层安全代理
//!
//! @SAFE: 本文件不含 unsafe 代码。
//! 所有 unsafe 操作已委托至 privileged::mm。
//!
//! ## 职责
//!
//! - Swap: 页面换出/换入的安全 API
//! - mmap: 文件映射的安全参数验证与 VFS 交互
//! - PMM 策略: 阶数选择/碎片化评估/回收阈值/水位线

pub mod brk;
/// madvise / mlock / mincore 系统调用策略
pub mod madvise_mlock;
/// D9: 内存压力策略 (阈值/分级/判定) — functions 层
pub mod memory_pressure;
pub mod mmap;
pub mod mprotect;
pub mod mremap;
/// D3: NUMA 安全封装
pub mod numa;
/// M1: 缺页策略 (用户栈扩展参数/阈值) — functions 层权威实现
pub mod page_fault_policy;
/// T2-2: PMM 策略 (阶数选择/碎片化/回收阈值/水位线) — functions 层
pub mod pmm_policy;
/// T2-3: Slab 策略 (缓存大小选择/对象数计算/分配优先级/大小限制) — functions 层
pub mod slab_policy;
pub mod swap;
/// T2-4: Swap 策略 (LRU 管理/回收决策/kswapd 触发) — functions 层
pub mod swap_policy;
// memory_pressure 公共接口 re-export — T-02 策略-机制分离
pub use memory_pressure::{PressureAwareAllocPolicy, register_pressure_aware_policy};

/// `functions::mm` 初始化 — 注册策略到 privileged
///
/// 在 `privileged::mm` 初始化完成后调用一次.
pub fn init() {
    // T-02: 注册 functions 层分配决策策略
    if memory_pressure::register_pressure_aware_policy().is_err() {
        crate::privileged::klog_warn!(
            Memory,
            "alloc decision policy registration failed (already registered)"
        );
    }
    // DECISION-O ②: 注册内存压力分级策略 (算法在 functions, 状态在 privileged)
    if memory_pressure::register_pressure_classifier().is_err() {
        crate::privileged::klog_warn!(
            Memory,
            "pressure classifier registration failed (already registered)"
        );
    }
    // T2-2: 注册 functions 层 PMM 策略
    if pmm_policy::register_default_pmm_policy().is_err() {
        crate::privileged::klog_warn!(
            Memory,
            "PMM policy registration failed (already registered)"
        );
    }
    // T2-3: 注册 functions 层 Slab 策略
    if slab_policy::register_default_slab_policy().is_err() {
        crate::privileged::klog_warn!(
            Memory,
            "slab policy registration failed (already registered)"
        );
    }
    // T2-4: 注册 functions 层 Swap 策略
    if swap_policy::register_default_swap_policy().is_err() {
        crate::privileged::klog_warn!(
            Memory,
            "swap policy registration failed (already registered)"
        );
    }
    // M1: 注册用户栈扩展策略 (#PF 机制在 privileged, 阈值决策在 functions)
    if crate::privileged::mm::register_page_fault_policy(&page_fault_policy::STACK_GROWTH_POLICY)
        .is_err()
    {
        crate::privileged::klog_warn!(
            Memory,
            "page-fault policy registration failed (already registered)"
        );
    }
}
