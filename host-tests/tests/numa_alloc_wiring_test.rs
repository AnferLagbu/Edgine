//! P-09.4: NUMA 分配器接线结构锁
//!
//! 锁死三件事:
//! 1. PMM `alloc_pages` 在压力决策前调用 `select_numa_node`, 并把结果回填进
//!    `preferred_node`;
//! 2. 节点选择经 functions 分配策略的 `best_alloc_node` 消费, PMM 不绕过策略直选;
//! 3. 内核默认策略实例留在 privileged, 单节点短路在 functions 侧.
//!
//! 这些断言是结构锁, 不是行为测试; 节点映射与单节点 `None` 的行为由
//! `src/kernel/functions/mm/memory_pressure.rs` 的 host 内核单测覆盖.

use std::fs;

const PMM: &str = "../src/kernel/privileged/mm/pmm.rs";
const MEMORY_PRESSURE: &str = "../src/kernel/functions/mm/memory_pressure.rs";
const PRIV_NUMA: &str = "../src/kernel/privileged/mm/numa.rs";

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path} failed: {e}"))
}

/// 剥掉整行注释, 避免把说明文字里的符号名当成生效代码.
fn code_text(src: &str) -> String {
    src.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//") && !line.starts_with('*'))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn test_pmm_allocation_path_consumes_select_numa_node() {
    let code = code_text(&read(PMM));
    assert!(
        code.contains("select_numa_node(base_ctx)"),
        "P-09.4: PMM alloc_pages 必须调用 select_numa_node"
    );
    assert!(
        code.contains("preferred_node,"),
        "P-09.4: PMM 必须把节点选择结果回填进 AllocContext.preferred_node"
    );
    assert!(
        !code.contains("best_alloc_node"),
        "P-09.4: PMM 不得绕过分配策略直接调用 best_alloc_node"
    );
}

#[test]
fn test_alloc_policy_consumes_best_alloc_node_with_single_node_short_circuit() {
    let code = code_text(&read(MEMORY_PRESSURE));
    assert!(
        code.contains("best_alloc_node(default_alloc_policy(), current_cpu)"),
        "P-09.4: functions 分配策略必须经 best_alloc_node 消费内核默认策略"
    );
    assert!(
        code.contains("num_nodes() <= 1"),
        "P-09.4: 单节点/未初始化拓扑必须在取拓扑锁前短路"
    );
}

#[test]
fn test_default_numa_policy_instance_lives_in_privileged() {
    let priv_code = code_text(&read(PRIV_NUMA));
    assert!(
        priv_code.contains("pub fn default_alloc_policy()"),
        "P-09.4: 内核默认策略实例必须留在 privileged (DECISION-J 状态归属)"
    );
    assert!(
        priv_code.contains("static DEFAULT_ALLOC_POLICY: NumaMempolicy"),
        "P-09.4: 默认策略必须是 privileged 内静态实例"
    );

    let func_code = code_text(&read(MEMORY_PRESSURE));
    assert!(
        !func_code.contains("static DEFAULT"),
        "P-09.4: functions 不得自持 NUMA 策略静态实例"
    );
}
