//! P-09.4: NUMA 节点选择策略 host 契约测试
//!
//! 覆盖 `NumaTopology::best_alloc_node` 的可观察契约:
//! 1. 多节点拓扑下 `MPOL_DEFAULT` 把 CPU 映射到其所属节点;
//! 2. `MPOL_BIND` 掩码优先于 CPU 本地节点;
//! 3. 单节点拓扑下默认策略回落到节点 0.
//!
//! `select_numa_node` 在全局单节点拓扑上的 `None` 短路由
//! `src/kernel/functions/mm/memory_pressure.rs` 的内核 host 单测覆盖;
//! 分配路径的调用形状由 `numa_alloc_wiring_test.rs` 结构锁覆盖.

use edgine::kernel::privileged::mm::PAGE_SIZE;
use edgine::kernel::privileged::mm::numa::{NumaMempolicy, NumaNode, NumaPolicy, NumaTopology};

/// 造一个节点 0 (UMA) + 节点 1 (CPU 2/3) 的两节点拓扑.
fn two_node_topology() -> NumaTopology {
    let topology = NumaTopology::new();
    topology.init_uma(PAGE_SIZE * 8, 2);

    let mut node = NumaNode::new(1);
    node.cpus.push(2);
    node.cpus.push(3);
    node.memory_size = PAGE_SIZE * 8;
    topology.add_node(node);

    topology
}

#[test]
fn default_policy_maps_cpu_to_its_node() {
    let topology = two_node_topology();
    let policy = NumaMempolicy::new();

    assert_eq!(topology.num_nodes(), 2);
    assert_eq!(topology.cpu_to_node(0), 0);
    assert_eq!(topology.cpu_to_node(2), 1);
    assert_eq!(topology.best_alloc_node(&policy, 0), 0);
    assert_eq!(topology.best_alloc_node(&policy, 2), 1);
}

#[test]
fn bind_mask_overrides_cpu_local_node() {
    let topology = two_node_topology();
    let policy = NumaMempolicy::new();
    *policy.mode.lock() = NumaPolicy::Bind;
    *policy.nodemask.lock() = 1 << 1;

    // CPU 0 属节点 0, 但 Bind 掩码只允许节点 1.
    assert_eq!(topology.best_alloc_node(&policy, 0), 1);
}

#[test]
fn single_node_topology_uses_node_zero() {
    let topology = NumaTopology::new();
    topology.init_uma(PAGE_SIZE * 8, 4);
    let policy = NumaMempolicy::new();

    assert_eq!(topology.num_nodes(), 1);
    for cpu in 0..4 {
        assert_eq!(topology.best_alloc_node(&policy, cpu), 0);
    }
}
