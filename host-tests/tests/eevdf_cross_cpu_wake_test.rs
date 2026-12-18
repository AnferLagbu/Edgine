// SPDX-License-Identifier: MPL-2.0
//! 跨核 EEVDF 唤醒时基对齐回归锁.
//!
//! 缺陷形态 (x86_64 e2e 偶发就绪超时):
//!   任务上一轮在 CPU1 的虚拟时基上积累到 `vr≈4.32B`, 休眠后由 CPU0 的
//!   tick 在忙核 (current 为 CPU0 时基的 `V≈3.11B`) 上唤醒. 原 Wake 语义
//!   原样保留高 `vr`, 入队后 `V_after≈3.71B < vr≈4.32B`, 任务落在合格
//!   前缀之外; CPU1 空闲时又因源核 eligible 前缀不含它而偷不走, 形成
//!   跨核饥饿 (net6 探针循环被拉长约 77s, 最终 TCP 就绪超时).
//!
//! 修复形态:
//!   1. `unblock` 的 Normal 唤醒留在 tick 核入队, 热路径只做既有的一次进程表
//!      快照, 不探远端队列、不发跨核 IPI;
//!   2. 跨核 Wake 在目的队列非空时用 `cap_cross_cpu_wake_vruntime` 把落点
//!      封顶到目的队列 `V_before`, 保证入队即合格; 同核 Wake 仍按 E-01 保留负 lag;
//!   3. 目的核完全空闲 (W=0) 时 `steal_locked` 做无合格前缀过滤的兜底偷取.

use std::fs;
use std::path::PathBuf;

use edgine::kernel::privileged::proc::eevdf::{
    EevdfRunQueue, VIRT_ONE, cap_cross_cpu_wake_vruntime, default_slice_real, slice_virt_of,
    wake_vruntime,
};

const CPU0_V: u64 = 3_106_603_008;
const CPU1_WAKE_VR: u64 = 4_322_099_200;
const WEIGHT: u64 = 1024;
const CURRENT_PID: u32 = 116;
const WAKE_PID: u32 = 5;

fn seeded_with_running() -> EevdfRunQueue {
    let mut queue = EevdfRunQueue::new();
    queue.enqueue(CURRENT_PID, CPU0_V, WEIGHT, false);
    let picked = queue
        .pick_eevdf(None, |_| None)
        .expect("种子任务必须可拣出");
    assert_eq!(picked.pid, CURRENT_PID);
    assert_eq!(queue.avg_vruntime(), CPU0_V);
    queue
}

/// 负控制: 不做时基封顶时, 源核高 `vr` 跨核入队后落在目的核合格前缀之外.
#[test]
fn cross_cpu_negative_lag_without_cap_is_ineligible() {
    let mut queue = seeded_with_running();
    let avg_before = queue.avg_vruntime();
    let slice_real = default_slice_real(WEIGHT, WEIGHT);
    let slice_virt = slice_virt_of(slice_real, WEIGHT);
    let planned = wake_vruntime(CPU1_WAKE_VR, avg_before, slice_virt);
    assert_eq!(planned, CPU1_WAKE_VR, "负 lag 在 E-01 Wake 中保留");

    let placed = queue.enqueue(WAKE_PID, planned, WEIGHT, false);
    assert_eq!(placed, planned);
    assert!(
        queue.avg_vruntime() < placed,
        "目的队列 V_after 必须低于任务 vr, 才是失败现场"
    );
    let mut out = [0u32; 4];
    assert_eq!(
        queue.eligible_pids(&mut out),
        0,
        "负 lag 任务不得进入 eligible 前缀 (失败形态复现)"
    );
}

/// 正控制: 封顶到目的队列 `V_before` 后入队即合格, 且只动落点不动账目守恒.
#[test]
fn cross_cpu_wake_cap_makes_task_eligible() {
    let mut queue = seeded_with_running();
    let avg_before = queue.avg_vruntime();
    let before_weight = queue.runnable_weight();
    let before_sum = queue.sum_w_vr();
    let slice_real = default_slice_real(WEIGHT, WEIGHT);
    let slice_virt = slice_virt_of(slice_real, WEIGHT);
    let planned = wake_vruntime(CPU1_WAKE_VR, avg_before, slice_virt);
    let capped = cap_cross_cpu_wake_vruntime(planned, before_weight, avg_before);
    assert_eq!(capped, CPU0_V, "跨核落点应封顶到目的队列 V_before");

    let placed = queue.enqueue(WAKE_PID, capped, WEIGHT, false);
    assert_eq!(placed, capped);
    let mut out = [0u32; 4];
    assert_eq!(queue.eligible_pids(&mut out), 1);
    assert_eq!(out[0], WAKE_PID);
    assert_eq!(queue.runnable_weight(), before_weight + WEIGHT);
    assert_eq!(
        queue.sum_w_vr(),
        before_sum + u128::from(WEIGHT) * u128::from(capped)
    );
}

/// 边界: 空目的队列 (`W=0`) 无自有 V, 不封顶; 低于 V 的落点也不被抬高.
#[test]
fn cap_preserves_empty_queue_and_already_eligible_wake() {
    assert_eq!(
        cap_cross_cpu_wake_vruntime(CPU1_WAKE_VR, 0, 0),
        CPU1_WAKE_VR
    );
    assert_eq!(
        cap_cross_cpu_wake_vruntime(CPU0_V - VIRT_ONE, WEIGHT, CPU0_V),
        CPU0_V - VIRT_ONE
    );
}

fn source(rel: &str) -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("host-tests 必须在仓库内")
        .to_path_buf();
    fs::read_to_string(root.join(rel)).expect("读取源码失败")
}

fn squash(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

fn fn_body<'a>(code: &'a str, sig: &str) -> Option<&'a str> {
    let at = code.find(sig)?;
    let open = code[at..].find('{')? + at;
    let mut depth = 0usize;
    for (i, ch) in code[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&code[open..=(open + i)]);
                }
            }
            _ => {}
        }
    }
    None
}

fn place_locked_caps_cross_domain_wake(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnplace_locked(") else {
        return false;
    };
    let Some(plan) = body.find("letmutplan=plan_placement(") else {
        return false;
    };
    let Some(call) = body.find("Self::align_wake_plan(kind,dst_cpu,last_cpu,&mutplan,dst)") else {
        return false;
    };
    let Some(barrier) = body.find("Self::place_barrier(") else {
        return false;
    };
    let Some(helper) = fn_body(code, "fnalign_wake_plan(") else {
        return false;
    };
    plan < call
        && call < barrier
        && helper.contains("kind==PlacementKind::Wake")
        && helper.contains("last_cpu!=NO_RQ_CPU")
        && helper.contains("last_cpu!=dst_cpu")
        && helper.contains("cap_cross_cpu_wake_vruntime(plan.vruntime,")
}

fn unblock_places_wake_on_local_tick_cpu(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnunblock_inner(") else {
        return false;
    };
    body.contains(
        "Self::eevdf_enqueue_to(pid,crate::privileged::smp::get_current_cpu(),PlacementKind::Wake,)",
    ) && !body.contains("select_wake_cpu")
}

fn align_wake_plan_avoids_extra_process_lookup(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnalign_wake_plan(") else {
        return false;
    };
    body.contains("cap_cross_cpu_wake_vruntime(plan.vruntime,") && !body.contains("PROCESS_TABLE")
}

fn idle_steal_fallback_unfiltered(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnsteal_locked(") else {
        return false;
    };
    let Some(fallback) = body.find("ifn==0&&dst.runnable_weight()==0") else {
        return false;
    };
    let Some(call) = body.find("Self::idle_steal_candidates(src,&mutranked)") else {
        return false;
    };
    fallback < call
}

#[test]
fn scheduler_source_contract_locks_cross_cpu_wake_fix() {
    let code = squash(&source("src/kernel/privileged/proc/scheduler.rs"));
    assert!(
        place_locked_caps_cross_domain_wake(&code),
        "place_locked 必须在 plan_placement 后、place_barrier 前对跨核 Wake 调用时基封顶"
    );
    assert!(
        unblock_places_wake_on_local_tick_cpu(&code),
        "unblock 的 Normal 唤醒必须留在 tick 核入队，不得在热路径选核或发跨核 IPI"
    );
    assert!(
        align_wake_plan_avoids_extra_process_lookup(&code),
        "align_wake_plan 必须复用 place_locked 快照中的 last_cpu，不得额外查进程表"
    );
    assert!(
        idle_steal_fallback_unfiltered(&code),
        "steal_locked 在目的核 W=0 且正常候选为空时必须走空核兜底候选"
    );
    let proc_src = squash(&source("src/kernel/privileged/proc/process.rs"));
    assert!(
        proc_src.contains("pubeevdf_last_cpu:AtomicU32,"),
        "Process 必须持久化 eevdf_last_cpu 以标识 vruntime 所属时基"
    );
}

#[test]
fn negative_control_source_predicates_reject_removed_cap() {
    let code = squash(&source("src/kernel/privileged/proc/scheduler.rs"));
    let mutated = code.replace(
        "plan.vruntime=cap_cross_cpu_wake_vruntime(plan.vruntime,dst_weight,dst_avg);",
        "let _ = (dst_weight, dst_avg);",
    );
    assert!(!place_locked_caps_cross_domain_wake(&mutated));
}
