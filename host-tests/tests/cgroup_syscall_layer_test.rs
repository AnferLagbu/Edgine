//! P-09.2: cgroup syscall 分层结构锁
//!
//! 锁死三件事：
//! 1. 五个 `EG_CGROUP_*` 臂只在 functions dispatch 出现，privileged 回退层
//!    不再直接分发；
//! 2. 五个 `sys_cgroup_*` 策略入口只在 `functions::proc::cgroup` 定义；
//! 3. privileged cgroup 只保留层级/成员/控制器机制状态。
//!
//! 这些断言是结构锁，不是行为测试；行为返回码由
//! `src/kernel/functions/proc/cgroup.rs` 的 host 内核单测覆盖。

use std::fs;

const PRIV_DISPATCH: &str = "../src/kernel/privileged/syscall/dispatch.rs";
const FUNC_DISPATCH: &str = "../src/kernel/functions/syscall/dispatch.rs";
const FUNC_CGROUP: &str = "../src/kernel/functions/proc/cgroup.rs";
const PRIV_CGROUP: &str = "../src/kernel/privileged/proc/cgroup.rs";

const CGROUP_SYSCALLS: &[&str] = &[
    "sys_cgroup_create",
    "sys_cgroup_destroy",
    "sys_cgroup_attach",
    "sys_cgroup_set_limit",
    "sys_cgroup_get_stat",
];

const CGROUP_ARMS: &[&str] = &[
    "EG_CGROUP_CREATE",
    "EG_CGROUP_DESTROY",
    "EG_CGROUP_ATTACH",
    "EG_CGROUP_SET_LIMIT",
    "EG_CGROUP_GET_STAT",
];

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path} failed: {e}"))
}

/// 剥掉整行注释，避免把迁移说明中的符号名当成生效代码。
fn code_text(src: &str) -> String {
    src.lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//") && !line.starts_with('*'))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn test_privileged_dispatch_no_longer_owns_cgroup_arms() {
    let code = code_text(&read(PRIV_DISPATCH));
    for arm in CGROUP_ARMS {
        assert!(
            !code.contains(&format!("{arm} =>")),
            "P-09.2: privileged dispatch 不得再持有 {arm} 分支"
        );
    }
}

#[test]
fn test_functions_dispatch_owns_all_cgroup_arms() {
    let code = code_text(&read(FUNC_DISPATCH));
    assert!(
        code.contains("fn dispatch_proc_cgroup"),
        "P-09.2: functions dispatch 必须有独立 cgroup 分发函数"
    );
    for arm in CGROUP_ARMS {
        assert!(
            code.contains(&format!("{arm} =>")),
            "P-09.2: functions dispatch 缺少 {arm} 分支"
        );
    }
    for name in CGROUP_SYSCALLS {
        assert!(
            code.contains(&format!("crate::functions::proc::cgroup::{name}")),
            "P-09.2: functions dispatch 必须调用 functions 侧 {name}"
        );
    }
}

#[test]
fn test_cgroup_policy_lives_in_functions_not_privileged() {
    let func = read(FUNC_CGROUP);
    for name in CGROUP_SYSCALLS {
        assert!(
            func.contains(&format!("pub fn {name}")),
            "P-09.2: functions/proc/cgroup.rs 必须定义 {name}"
        );
    }

    let priv_code = code_text(&read(PRIV_CGROUP));
    for name in CGROUP_SYSCALLS {
        assert!(
            !priv_code.contains(&format!("pub fn {name}")),
            "P-09.2: privileged/proc/cgroup.rs 不得再定义 {name}"
        );
    }
}
