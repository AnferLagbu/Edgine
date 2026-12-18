// SPDX-License-Identifier: MPL-2.0
//! 跨核 EEVDF 有界 lag 时基换算回归锁（Wake + Migrate）.
//!
//! 缺陷形态（`x86_64` e2e 偶发就绪超时）:
//!   任务上一轮在 CPU1 的虚拟时基上积累到 `vr≈4.32B`, 休眠后由 CPU0 的 tick
//!   在忙核（current 为 CPU0 时基的 `V≈3.11B`）上唤醒. 原 Wake/Migrate 原样
//!   保留高 `vr`, 入队后 `V_after≈3.71B < vr≈4.32B`, 任务落在合格前缀之外;
//!   CPU1 空闲时又因源核 eligible 前缀不含它而偷不走, 形成跨核饥饿.
//!
//! 根治形态:
//!   1. `rebase_cross_cpu_vruntime` 把源时基的 `vr` 表示成相对 `V_src` 的 lag,
//!      截断到有界区间后换算到目的时基 `V_dst - lag`;
//!   2. 跨核 Wake 只保留至多一个新切片的领先信用, 负 lag 折扣为 0, 入队即合格;
//!      同核 Wake 仍按 E-01 保留原始负 lag;
//!   3. 跨核 Migrate（负载均衡偷取）保留 ±一个虚拟切片的有界 lag, 目的队列
//!      非空时最多落后但不会永久不合格; 目的队列为空时原落点成为新时基起点;
//!   4. `unblock` 的 Normal 唤醒仍留在 tick 核入队, 只复用一次进程表快照,
//!      不探远端队列、不发跨核 IPI.

use std::fs;
use std::path::PathBuf;

use edgine::kernel::privileged::proc::eevdf::{
    EevdfRunQueue, default_slice_real, rebase_cross_cpu_vruntime, slice_virt_of, wake_vruntime,
};

const CPU0_V: u64 = 3_106_603_008;
const CPU1_V: u64 = 4_322_099_200;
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

fn slice_virt() -> u64 {
    let slice_real = default_slice_real(WEIGHT, WEIGHT);
    slice_virt_of(slice_real, WEIGHT)
}

/// 负控制: 不做时基换算时, 源核高 `vr` 跨核入队后落在目的核合格前缀之外.
#[test]
fn cross_cpu_negative_lag_without_rebase_is_ineligible() {
    let mut queue = seeded_with_running();
    let avg_before = queue.avg_vruntime();
    let slice = slice_virt();
    let planned = wake_vruntime(CPU1_WAKE_VR, avg_before, slice);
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

/// 正控制: 跨核 Wake 以相对 lag 换算到目的 `V` 后入队即合格, 且账目守恒.
#[test]
fn cross_cpu_wake_rebase_makes_task_eligible() {
    let mut queue = seeded_with_running();
    let avg_before = queue.avg_vruntime();
    let before_weight = queue.runnable_weight();
    let before_sum = queue.sum_w_vr();
    let slice = slice_virt();
    let rebased = rebase_cross_cpu_vruntime(CPU1_WAKE_VR, CPU1_V, avg_before, slice, 0);
    assert_eq!(rebased, CPU0_V, "lag=0 的任务应换到目的队列 V_before");

    let placed = queue.migrate(WAKE_PID, rebased, WEIGHT);
    assert_eq!(placed, rebased);
    let mut out = [0u32; 4];
    assert_eq!(queue.eligible_pids(&mut out), 1);
    assert_eq!(out[0], WAKE_PID);
    assert_eq!(queue.runnable_weight(), before_weight + WEIGHT);
    assert_eq!(
        queue.sum_w_vr(),
        before_sum + u128::from(WEIGHT) * u128::from(rebased)
    );
}

/// Wake 跨核的 lag 上下界: 陈旧睡眠信用最多保留一个切片, 欠账归零即合格.
#[test]
fn cross_cpu_wake_bounds_credit_and_discards_debt() {
    let slice = slice_virt();
    // 源核上领先 50 个切片 -> 最多只保留 1 个切片的睡眠信用.
    let huge_credit = CPU1_V - 50 * slice;
    assert_eq!(
        rebase_cross_cpu_vruntime(huge_credit, CPU1_V, CPU0_V, slice, 0),
        CPU0_V - slice
    );
    // 源核上欠账 50 个切片 -> 跨核 Wake 丢弃旧时基欠账, 落回目的 V (入队即合格).
    let huge_debt = CPU1_V + 50 * slice;
    assert_eq!(
        rebase_cross_cpu_vruntime(huge_debt, CPU1_V, CPU0_V, slice, 0),
        CPU0_V
    );
    // 小幅相对位置在界内时原样保留相对 lag.
    assert_eq!(
        rebase_cross_cpu_vruntime(CPU1_V - slice / 4, CPU1_V, CPU0_V, slice, 0),
        CPU0_V - slice / 4
    );
    // 饱和边界不溢出.
    assert_eq!(rebase_cross_cpu_vruntime(0, 0, 0, slice, slice), 0);
    assert_eq!(
        rebase_cross_cpu_vruntime(u64::MAX, 0, 10, 0, 5),
        15,
        "dst_avg + 截断后的 debt 不得溢出"
    );
}

/// 正控制: 跨核 Migrate 保留 ±一个虚拟切片的有界 lag, 账目按换算落点守恒.
#[test]
fn cross_cpu_migrate_rebases_and_conserves_ledgers() {
    let mut dst = seeded_with_running();
    let slice = slice_virt();
    let avg_before = dst.avg_vruntime();
    let before_weight = dst.runnable_weight();
    let before_sum = dst.sum_w_vr();

    // 源核上大幅领先 -> 目的时基最多领先一个切片, 直接合格.
    let credit_src_vr = CPU1_V - 50 * slice;
    let credit_rebased = rebase_cross_cpu_vruntime(credit_src_vr, CPU1_V, avg_before, slice, slice);
    assert_eq!(credit_rebased, avg_before - slice);
    let placed = dst.migrate(WAKE_PID, credit_rebased, WEIGHT);
    assert_eq!(placed, credit_rebased);
    assert!(dst.avg_vruntime() >= placed, "有界信用迁移后必须合格");
    assert_eq!(dst.runnable_weight(), before_weight + WEIGHT);
    assert_eq!(
        dst.sum_w_vr(),
        before_sum + u128::from(WEIGHT) * u128::from(placed)
    );
    let mut out = [0u32; 4];
    assert_eq!(dst.eligible_pids(&mut out), 1);
    assert_eq!(out[0], WAKE_PID);

    // 源核上欠账巨大 -> 目的时基只保留一个切片欠账, 落后上界可证且会追平.
    let mut dst = seeded_with_running();
    let debt_src_vr = CPU1_V + 50 * slice;
    let debt_rebased = rebase_cross_cpu_vruntime(debt_src_vr, CPU1_V, avg_before, slice, slice);
    assert_eq!(debt_rebased, avg_before + slice);
    let placed = dst.migrate(WAKE_PID, debt_rebased, WEIGHT);
    assert_eq!(placed, debt_rebased);
    let avg_after = dst.avg_vruntime();
    assert!(
        placed > avg_after && placed - avg_after <= slice,
        "欠账迁移的初始不合格距离不得超过一个切片"
    );
    // 目的队列已有任务继续推进一个切片预算后, 迁入任务必然重新合格.
    assert!(dst.advance_running_vruntime(CURRENT_PID, avg_before + 2 * slice));
    assert!(dst.avg_vruntime() >= placed);
    let mut out = [0u32; 4];
    assert_eq!(dst.eligible_pids(&mut out), 1);
    assert_eq!(out[0], WAKE_PID);
}

/// 目的队列为空 (`W=0`) 无自有 V: 不换算, 原落点直接成为新时基起点.
#[test]
fn cross_cpu_migrate_into_empty_queue_adopts_raw_placement() {
    let mut dst = EevdfRunQueue::new();
    assert_eq!(dst.runnable_weight(), 0);
    let placed = dst.migrate(WAKE_PID, CPU1_V, WEIGHT);
    assert_eq!(placed, CPU1_V);
    assert_eq!(dst.avg_vruntime(), CPU1_V);
    let mut out = [0u32; 4];
    assert_eq!(dst.eligible_pids(&mut out), 1);
    assert_eq!(out[0], WAKE_PID);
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

fn place_locked_rebases_cross_cpu(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnplace_locked(") else {
        return false;
    };
    let Some(plan) = body.find("letmutplan=plan_placement(") else {
        return false;
    };
    let Some(call) = body.find("Self::align_cross_cpu_plan(PlacementRebase{") else {
        return false;
    };
    let Some(barrier) = body.find("Self::place_barrier(") else {
        return false;
    };
    let Some(helper) = fn_body(code, "fnalign_cross_cpu_plan(") else {
        return false;
    };
    plan < call
        && call < barrier
        && helper.contains("ctx.source_cpu==NO_RQ_CPU||ctx.source_cpu==ctx.dst_cpu")
        && helper.contains("ctx.on_cpu&&!ctx.owner_landing")
        && helper.contains("dst.runnable_weight()==0")
        && helper.contains("plan.vruntime=rebase_cross_cpu_vruntime(")
}
fn place_locked_cross_core_uses_migrate(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnplace_locked(") else {
        return false;
    };
    body.contains(
        "Some(src_rq)=>{src_rq.dequeue(pid,weight,on_rq);dst.migrate(pid,plan.vruntime,weight)}",
    ) && body.contains("Noneifcross_core=>dst.migrate(pid,plan.vruntime,weight)")
        && !body.contains("dst.enqueue(pid,plan.vruntime,weight,false)")
}

fn unblock_places_wake_on_local_tick_cpu(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnunblock_inner(") else {
        return false;
    };
    body.contains(
        "Self::eevdf_enqueue_to(pid,crate::privileged::smp::get_current_cpu(),PlacementKind::Wake,)",
    ) && !body.contains("select_wake_cpu")
}

fn align_avoids_extra_process_lookup(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnalign_cross_cpu_plan(") else {
        return false;
    };
    body.contains("rebase_cross_cpu_vruntime(") && !body.contains("PROCESS_TABLE")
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

fn steal_rebases_migrate(code: &str) -> bool {
    let Some(body) = fn_body(code, "fnsteal_locked(") else {
        return false;
    };
    body.contains("letsrc_avg=src.avg_vruntime()")
        && body.contains("ifdst_weight==0{vr}else{rebase_cross_cpu_vruntime(vr,src_avg,dst.avg_vruntime(),slice_virt,slice_virt)}")
        && body.contains("letplaced=dst.migrate(pid,rebased,weight)")
        && body.contains("p.eevdf_last_cpu.store(dst_cpu,Ordering::Release)")
        && body.contains("p.eevdf_last_avg.store(placed_avg,Ordering::Release)")
        && body.contains("letremaining=vd.saturating_sub(vr)")
        && body.contains("letnew_vd=placed.saturating_add(remaining)")
}

#[test]
fn scheduler_source_contract_locks_cross_cpu_lag_rebase() {
    let code = squash(&source("src/kernel/privileged/proc/scheduler.rs"));
    assert!(
        place_locked_rebases_cross_cpu(&code),
        "place_locked 必须在 plan_placement 后、place_barrier 前做跨核有界 lag 换算"
    );
    assert!(
        place_locked_cross_core_uses_migrate(&code),
        "跨核落点必须走不做目的 floor 钳制的 migrate 记账入口"
    );
    assert!(
        unblock_places_wake_on_local_tick_cpu(&code),
        "unblock 的 Normal 唤醒必须留在 tick 核入队，不得在热路径选核或发跨核 IPI"
    );
    assert!(
        align_avoids_extra_process_lookup(&code),
        "align_cross_cpu_plan 必须复用快照，不得额外查进程表或远端 rq 锁"
    );
    assert!(
        idle_steal_fallback_unfiltered(&code),
        "steal_locked 在目的核 W=0 且正常候选为空时必须走空核兜底候选"
    );
    assert!(
        steal_rebases_migrate(&code),
        "steal_locked 必须按有界 lag 换算源/目的时基并回写时基核与 V 快照"
    );
    let sched = source("src/kernel/privileged/proc/scheduler.rs");
    let proc_src = squash(&source("src/kernel/privileged/proc/process.rs"));
    let deactivate =
        squash(fn_body(&sched, "fn eevdf_deactivate").expect("eevdf_deactivate 不存在"));
    assert!(
        deactivate.contains("letsrc_avg=rq.avg_vruntime();")
            && deactivate.contains("p.eevdf_last_cpu.store(src_cpu")
            && deactivate.contains("p.eevdf_last_avg.store(src_avg"),
        "离队时必须同时记录 vruntime 所属时基核与源队列 V 快照"
    );
    assert!(
        proc_src.contains("pubeevdf_last_cpu:AtomicU32,")
            && proc_src.contains("pubeevdf_last_avg:AtomicU64,"),
        "Process 必须持久化 eevdf_last_cpu / eevdf_last_avg 供跨核换算"
    );
}

#[test]
fn negative_control_source_predicates_reject_removed_rebase() {
    let code = squash(&source("src/kernel/privileged/proc/scheduler.rs"));
    let mutated = code.replace("plan.vruntime=rebase_cross_cpu_vruntime(", "let_removed=(");
    assert!(!mutated.contains("plan.vruntime=rebase_cross_cpu_vruntime("));
    assert!(
        !place_locked_rebases_cross_cpu(&mutated),
        "移除换算调用后源码契约必须失败"
    );
    let mutated_steal = code.replace(
        "letplaced=dst.migrate(pid,rebased,weight)",
        "letplaced=dst.migrate(pid,vr,weight)",
    );
    assert!(
        !steal_rebases_migrate(&mutated_steal),
        "偷取路径退回原样携带原始 vr 时源码契约必须失败"
    );
}
