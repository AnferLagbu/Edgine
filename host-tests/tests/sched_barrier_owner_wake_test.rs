// SPDX-License-Identifier: MPL-2.0
//! 回归锁: 屏障延迟投送必须叫醒占用者核，让 `reap_off_cpu` 有机会补投.
//!
//! 缺陷形态 (x86_64 e2e 偶发就绪超时):
//!   pid 5 在 `nanosleep` 中阻塞，占用者核切换后在 `prev` 留下 pid 5 并进入
//!   idle 的 `sti; hlt` 停机；另一个核的 tick 到期唤醒时，`place_barrier`
//!   看到 `eevdf_on_cpu == true`，只把状态翻成 `Ready` 并把落地交给占用者核
//!   的 `reap_off_cpu`，但既不抄送 `need_resched` 也不发 IPI。占用者核停在
//!   `hlt` 里永不进入下一次 `schedule()`，`prev` 未被 reap、屏障一直为真，
//!   tick 的 Ready-orphan 恢复网又因 `on_cpu` 跳过它 —— 任务永久停在
//!   `Ready` + `on_cpu` 半落地状态，直到就绪超时。
//!
//! 修复形态:
//!   `PlacementOutcome` 携带屏障延迟投送的占用者核 `kick_cpu`；
//!   `place_barrier` 用 `on_cpu_owner(pid)` 从各核 `current`/`prev` 查出占用者；
//!   所有可能收到该结果的调用方在 rq 锁释放后调用 `kick_barrier_owner`，
//!   对占用者核 `resched_cpu` (置 `need_reschedule` + 发重调度 IPI)。

use std::fs;
use std::path::PathBuf;

fn scheduler_src() -> String {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("host-tests 必须在仓库内")
        .to_path_buf();
    fs::read_to_string(root.join("src/kernel/privileged/proc/scheduler.rs"))
        .expect("读取 scheduler.rs 失败")
}

/// 剥除整行注释并压缩空白，使契约不受 rustfmt 折行影响.
fn squash(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect()
}

/// 取签名起、花括号配对的函数体 (输入已 squash).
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

fn outcome_carries_owner_kick(code: &str) -> bool {
    let Some(outcome) = fn_body(code, "structPlacementOutcome{") else {
        return false;
    };
    if !outcome.contains("kick_cpu:Option<u32>") {
        return false;
    }
    let Some(failed) = code.find("constFAILED:Self=Self{") else {
        return false;
    };
    let failed_tail = &code[failed..];
    let failed_end = failed_tail.find('}').unwrap_or(failed_tail.len());
    failed_tail[..failed_end].contains("kick_cpu:None")
}

fn barrier_records_owner(code: &str) -> bool {
    let Some(barrier) = fn_body(code, "fnplace_barrier(") else {
        return false;
    };
    let Some(reap_branch) = barrier.find("Some((true,owner))=>Some(PlacementOutcome{") else {
        return false;
    };
    let branch_tail = &barrier[reap_branch..];
    let branch_end = branch_tail.find("})").unwrap_or(branch_tail.len());
    branch_tail[..branch_end].contains("kick_cpu:owner")
}

fn owner_source_is_tcb_cpu(code: &str) -> bool {
    let Some(barrier) = fn_body(code, "fnplace_barrier(") else {
        return false;
    };
    barrier.contains("letowner=p.eevdf_on_cpu_cpu.load(Ordering::Acquire);")
        && barrier.contains("(owner<crate::privileged::smp::get_cpu_count()).then_some(owner)")
}

fn kick_helper_sends_ipi(code: &str) -> bool {
    let Some(helper) = fn_body(code, "fnkick_barrier_owner(outcome:PlacementOutcome)") else {
        return false;
    };
    helper.contains("ifletSome(cpu)=outcome.kick_cpu{")
        && helper.contains("cpu_queue::resched_cpu(cpu);")
}

fn callers_forward_kick(code: &str, caller_sig: &str) -> bool {
    let Some(body) = fn_body(code, caller_sig) else {
        return false;
    };
    let place = body.find("Self::eevdf_");
    let kick = body.find("Self::kick_barrier_owner(outcome);");
    match (place, kick) {
        (Some(p), Some(k)) => p < k,
        _ => false,
    }
}

#[test]
fn placement_outcome_carries_barrier_owner_kick() {
    let code = squash(&scheduler_src());
    assert!(
        outcome_carries_owner_kick(&code),
        "PlacementOutcome 必须携带 kick_cpu: Option<u32>，且 FAILED 为 None —— \
         否则 place_barrier 延迟投送后调用方不知道要叫醒哪个核"
    );
    assert!(
        barrier_records_owner(&code),
        "place_barrier 的“已翻 Ready、交 reap 补投”分支必须记录 on_cpu_owner(pid)"
    );
    assert!(
        owner_source_is_tcb_cpu(&code),
        "place_barrier 必须从 TCB 的 eevdf_on_cpu_cpu 取占用者核并按在线 CPU 数做边界校验"
    );
    assert!(
        kick_helper_sends_ipi(&code),
        "kick_barrier_owner 必须对占用者核调 resched_cpu(cpu) (置位并发送重调度 IPI)"
    );
}

#[test]
fn every_placement_caller_kicks_barrier_owner_after_locks_released() {
    let code = squash(&scheduler_src());
    // 三条能收到延迟投送结果的调用路径: 通用唤醒、入队辅助、tick 恢复网.
    for sig in [
        "fnunblock_inner(pid:Pid,allow_stopped:bool){",
        "pubfnadd_to_run_queue(pid:Pid){",
        "fntick_recover_orphans(){",
    ] {
        assert!(
            callers_forward_kick(&code, sig),
            "{sig} 必须在搬定返回后调用 kick_barrier_owner(outcome)，且位于 rq 锁释放之后"
        );
    }
}

#[test]
fn negative_controls_reject_old_shapes() {
    // 旧形态: PlacementOutcome 没有 kick_cpu
    let old_outcome = squash(
        "struct PlacementOutcome { landed: bool, need_resched: bool }\
         impl PlacementOutcome { const FAILED: Self = Self { landed: false, need_resched: false }; }",
    );
    assert!(!outcome_carries_owner_kick(&old_outcome));

    // 补丁式: 只翻 Ready 但不记录占用者核
    let old_barrier = squash(
        "fn place_barrier(pid: Pid, on_cpu: bool, owner_landing: bool, plan: &PlacementPlan) -> Option<PlacementOutcome> {\
         match still_on_cpu { Some(true) => Some(PlacementOutcome { landed: true, need_resched: false }), _ => None } }",
    );
    assert!(!barrier_records_owner(&old_barrier));

    // 半修: 未从 TCB 读取并校验占用者核号
    let missing_owner_cpu = squash(
        "fn place_barrier(pid: Pid, on_cpu: bool, owner_landing: bool, plan: &PlacementPlan) -> Option<PlacementOutcome> {\
         let owner = 0u32; match still_on_cpu { Some((true, owner)) => Some(PlacementOutcome { landed: true, need_resched: false, kick_cpu: Some(owner) }), _ => None } }",
    );
    assert!(!owner_source_is_tcb_cpu(&missing_owner_cpu));

    // 旧形态: 调用方丢弃 outcome，不转发 kick
    let old_caller = squash(
        "fn unblock_inner(pid: Pid, allow_stopped: bool) {\
         let outcome = Self::eevdf_enqueue_to(pid, cpu, PlacementKind::Wake);\
         if !outcome.landed { return; } }",
    );
    assert!(!callers_forward_kick(
        &old_caller,
        "fnunblock_inner(pid:Pid,allow_stopped:bool){"
    ));
}
