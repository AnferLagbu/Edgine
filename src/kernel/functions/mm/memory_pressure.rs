#![deny(unsafe_code)]
#![deny(missing_docs)]
//! 内存压力策略 (Memory Pressure) — functions 层
//!
//! ## 框架责任分离 (DECISION-O ② 2026-09-13)
//!
//! - **privileged** (`privileged::mm::pressure`): MemoryPressure 类型, 压力状态
//!   (CURRENT/PREV), `update_pressure` 包装, 分级策略注册口
//! - **functions** (本模块): 分级阈值, 级别判定算法 (`classify_pressure`),
//!   压力感知分配策略 (`PressureAwareAllocPolicy`)
//!
//! ## 策略表 (与 Linux mempressure 对照)
//!
//! | 级别 | 阈值 (free_pages 绝对值) | 阈值 (free_ratio 百分比) | 动作 |
//! |------|------|------|------|
//! | Normal | >256 | >25% | 正常运行 |
//! | Warning | 64-256 | 10-25% | 通知进程释放 page cache |
//! | Critical | 16-64 | 3-10% | 阻塞新 mmap, 降 RSS Top-3 优先级 |
//! | Emergency | ≤16 | ≤3% | SIGTERM → 最大 RSS 进程, 5s → SIGKILL |
//!
//! ## 与 Linux 差异
//!
//! - Linux cgroup-v2 memory.pressure: usec 粒度, 无固定阈值表
//! - 本项目: 嵌入式轻量基线, 4 级 + 绝对/相对双阈值
//! - 阈值可通过 `set_thresholds` 动态调整 (但必须保持 warn > crit > emer)
//!
//! ## 关联
//!
//! - 移出: privileged::mm::pressure (2026-06-11, P1-I-01 D9) → DECISION-O ②
//!   反转归位 (2026-09-13); 类型/状态/读取/包装经下方 re-export 保持 API 兼容
//!   (functions→privileged 合法方向)

pub use crate::privileged::mm::pressure::{
    MemoryPressure, current_pressure, previous_pressure, update_pressure,
};

use crate::functions::error::AlreadyRegistered;
use core::sync::atomic::{AtomicU64, Ordering};

// ============================================================================
// 阈值 (可调, 默认保守值适合 256MB 内嵌)
// ============================================================================

static FREE_PAGES_THRESHOLD_WARNING: AtomicU64 = AtomicU64::new(256);
static FREE_PAGES_THRESHOLD_CRITICAL: AtomicU64 = AtomicU64::new(64);
static FREE_PAGES_THRESHOLD_EMERGENCY: AtomicU64 = AtomicU64::new(16);

/// 设置阈值. 仅当 `warning > critical > emergency` 时生效 (配置合法性).
pub fn set_thresholds(warning: u64, critical: u64, emergency: u64) {
    if warning > critical && critical > emergency {
        FREE_PAGES_THRESHOLD_WARNING.store(warning, Ordering::Release);
        FREE_PAGES_THRESHOLD_CRITICAL.store(critical, Ordering::Release);
        FREE_PAGES_THRESHOLD_EMERGENCY.store(emergency, Ordering::Release);
    }
}

/// 分级判定 — 纯策略函数 (注册进 `privileged::mm::pressure`, 由 OOMD tick 经
/// `update_pressure` 间接调用; 状态交换由 privileged 完成)
///
/// 策略: 4 级双阈值状态机 (绝对值 + 百分比).
fn classify_pressure(free_pages: u64, total_pages: u64) -> MemoryPressure {
    let ratio = (free_pages * 100).checked_div(total_pages).unwrap_or(100);

    let (thr_warn, thr_crit, thr_emer) = (
        FREE_PAGES_THRESHOLD_WARNING.load(Ordering::Acquire),
        FREE_PAGES_THRESHOLD_CRITICAL.load(Ordering::Acquire),
        FREE_PAGES_THRESHOLD_EMERGENCY.load(Ordering::Acquire),
    );

    if free_pages <= thr_emer || ratio <= 3 {
        MemoryPressure::Emergency
    } else if free_pages <= thr_crit || ratio <= 10 {
        MemoryPressure::Critical
    } else if free_pages <= thr_warn || ratio <= 25 {
        MemoryPressure::Warning
    } else {
        MemoryPressure::Normal
    }
}

/// 注册分级策略到 privileged (由 `functions::mm::init` 调用). 只能注册一次.
///
/// # Errors
///
/// 当分级策略已被注册时返回 `Err(AlreadyRegistered)`.
pub fn register_pressure_classifier() -> Result<(), AlreadyRegistered> {
    crate::privileged::mm::pressure::register_pressure_classifier(classify_pressure)
        .map_err(|_| AlreadyRegistered)
}

/// 查询当前内存压力是否已达临界级 (critical)。
#[must_use]
pub fn is_pressure_critical() -> bool {
    current_pressure().is_critical()
}

/// 查询当前内存压力是否已达紧急级 (emergency)。
#[must_use]
pub fn is_pressure_emergency() -> bool {
    current_pressure().is_emergency()
}

// ============================================================================
// T-02: 压力感知分配策略 — functions 层策略主体
// ============================================================================

use super::numa::{NumaTopology, default_alloc_policy, numa_topology};
use crate::privileged::mm::alloc_trait::{AllocContext, AllocDecision, FrameAllocDecision};

/// 多节点拓扑下的分配节点提示 — 用内核默认策略 (`MPOL_DEFAULT`) 把当前 CPU 映射到节点
///
/// 调用方须先用 `NumaTopology::num_nodes` 短路单节点/未初始化拓扑; 单节点下返回
/// `None`, 与接线前的分配行为一致. 真正的按节点取页 (per-node PMM 分区) 是后续前置,
/// 本函数只提供 `preferred_node` 决策输入.
fn numa_node_hint(topology: &NumaTopology, current_cpu: u32) -> Option<u8> {
    let node = topology.best_alloc_node(default_alloc_policy(), current_cpu);
    // `MAX_NUMA_NODES` = 8, 节点号恒在 u8 范围内
    u8::try_from(node).ok()
}

/// 压力感知分配策略 — functions 层安全实现
///
/// 根据内存压力级别决定是否允许分配:
/// - Normal/Warning: 允许
/// - Critical: 仅允许小分配 (< 4 页)
/// - Emergency: 拒绝所有分配, 建议回收后重试
///
/// 在 `functions::mm::init()` 中通过 `register_alloc_decision()` 注册.
pub struct PressureAwareAllocPolicy;

impl FrameAllocDecision for PressureAwareAllocPolicy {
    fn decide_alloc(&self, ctx: AllocContext) -> AllocDecision {
        let pressure = current_pressure();
        match pressure {
            MemoryPressure::Normal | MemoryPressure::Warning => AllocDecision::Allow,
            MemoryPressure::Critical => {
                // 严重压力下仅允许小分配
                if ctx.requested_pages <= 4 {
                    AllocDecision::Allow
                } else {
                    AllocDecision::Deny
                }
            }
            MemoryPressure::Emergency => AllocDecision::RetryAfterReclaim,
        }
    }

    fn on_alloc_failed(&self, ctx: AllocContext) -> AllocDecision {
        let pressure = current_pressure();
        match pressure {
            MemoryPressure::Emergency => AllocDecision::RetryAfterReclaim,
            _ => {
                // 非紧急压力下分配失败, 建议回收后重试一次
                if ctx.free_pages < ctx.requested_pages as u64 {
                    AllocDecision::RetryAfterReclaim
                } else {
                    AllocDecision::Deny
                }
            }
        }
    }

    fn select_numa_node(&self, _ctx: AllocContext) -> Option<u8> {
        let topology = numa_topology();
        // P-09.4: 单节点/未初始化拓扑不产生节点偏好 —— 不读 CPU 索引、不取拓扑锁,
        // 分配行为与接线前逐位一致.
        if topology.num_nodes() <= 1 {
            return None;
        }
        numa_node_hint(topology, crate::privileged::smp::current_cpu_index())
    }
}

/// 注册压力感知分配策略到 privileged
///
/// 由 `functions::mm::init()` 调用. 只能注册一次.
///
/// # Errors
///
/// 当分配策略已被注册时返回 `Err(AlreadyRegistered)`.
pub fn register_pressure_aware_policy() -> Result<(), AlreadyRegistered> {
    static POLICY: PressureAwareAllocPolicy = PressureAwareAllocPolicy;
    crate::privileged::mm::register_alloc_decision(&POLICY).map_err(|_| AlreadyRegistered)
}

#[cfg(test)]
mod tests {
    use super::{AllocContext, FrameAllocDecision, PressureAwareAllocPolicy, numa_node_hint};
    use crate::functions::mm::numa::{NumaNode, NumaTopology, numa_topology};
    use crate::privileged::mm::PAGE_SIZE;
    use core::sync::atomic::Ordering;

    fn alloc_ctx() -> AllocContext {
        AllocContext {
            requested_pages: 1,
            free_pages: 64,
            total_pages: 256,
            pressure_level: 0,
            preferred_node: None,
        }
    }

    /// 单节点/未初始化拓扑: `select_numa_node` 必须返回 `None`, 分配行为不变.
    #[test]
    fn select_numa_node_returns_none_on_single_node_topology() {
        let topology = numa_topology();
        assert!(
            topology.num_nodes() <= 1,
            "内核单测进程内全局拓扑应为单节点或未初始化"
        );
        assert_eq!(PressureAwareAllocPolicy.select_numa_node(alloc_ctx()), None);
    }

    /// 多节点拓扑: 默认策略把 CPU 映射到其所在节点.
    #[test]
    fn numa_node_hint_follows_cpu_node_on_multi_node_topology() {
        let topology = NumaTopology::new();
        topology.init_uma(PAGE_SIZE * 8, 2);
        let mut node = NumaNode::new(1);
        node.cpus.push(2);
        node.memory_size = PAGE_SIZE * 8;
        node.free_pages.store(8, Ordering::Release);
        topology.add_node(node);

        assert_eq!(topology.num_nodes(), 2);
        assert_eq!(numa_node_hint(&topology, 0), Some(0));
        assert_eq!(numa_node_hint(&topology, 2), Some(1));
    }
}
