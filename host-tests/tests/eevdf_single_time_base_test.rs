// SPDX-License-Identifier: MPL-2.0
//! DECISION-099 (S-1 根治) 回归: EEVDF 单时基 + 结构真相 + 幂等记账.
//!
//! 缺陷 (取证结论见 `docs/report/` 与 `docs/plan/net-e2e-tcp-echo-flakiness.md`):
//! `EevdfRunQueue` 旧实现同时维护"队列 `min_vruntime`"与"任务自身 `eevdf_vruntime`"
//! 两个时间域, 且入队只钳树键不回写任务; 运行任务的 vruntime 与队列下界无界发散
//! (实测 `curr vr=45 / floor=5152`), `eevdf_should_preempt` 的 `saturating_sub` 把
//! 负差压成 0 ⇒ 本核永不置 `need_reschedule` ⇒ 树上的 Ready 任务饿死 4~10 s
//! (跨过宿主 5 s recv 超时, 即 e2e 抖动). 并行计数器 `nr_running` 又与树背离
//! (实测 `nr=108 / tree=0`), 使 `is_empty()` 与抢占判据同时失真.
//!
//! 本测试锁定五条不变式的**接线契约** (队列语义本身由 `eevdf.rs` 内联单测覆盖):
//!
//! - IC1 单一时基 —— 入队落点必须回写 `Process::eevdf_vruntime`
//! - IC2 结构即真相 —— 不得存在并行可运行计数器
//! - IC3 下界单调 —— floor 只有 tick 一条 `fetch_max` 写路径, 且字段私有
//! - IC4 可运行集 = 树 —— 阻塞 / 不可重排 / 迁移都要正确撤账
//! - IC5 相对次序不被抹掉 —— 周期性整树折叠 boost 必须已删除

use std::fs;
use std::path::PathBuf;

const EEVDF: &str = "src/kernel/privileged/proc/eevdf.rs";
const SCHED: &str = "src/kernel/privileged/proc/scheduler.rs";

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

/// 去掉整行注释, 避免注释里的历史名词被误判为代码
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 源码片段匹配统一忽略空白: rustfmt 会把长链式调用折行, 契约关心的是调用序列
/// 本身, 不是排版.
fn has(haystack: &str, needle: &str) -> bool {
    let norm = |s: &str| -> String { s.chars().filter(|c| !c.is_whitespace()).collect() };
    norm(haystack).contains(&norm(needle))
}

/// 取 `sig` 所在函数的体 (含签名行), 按花括号配对截取
fn fn_body(src: &str, sig: &str) -> String {
    let start = src
        .find(sig)
        .unwrap_or_else(|| panic!("未找到函数签名: {sig}"));
    let bytes: Vec<char> = src[start..].chars().collect();
    let mut depth = 0usize;
    let mut seen_open = false;
    for (i, c) in bytes.iter().enumerate() {
        match c {
            '{' => {
                depth += 1;
                seen_open = true;
            }
            '}' => {
                depth -= 1;
                if seen_open && depth == 0 {
                    return bytes[..=i].iter().collect();
                }
            }
            _ => {}
        }
    }
    panic!("函数体花括号不配对: {sig}");
}

/// IC2: 并行可运行计数器不得复活 (队列 / 调度器两侧都不得出现).
#[test]
fn no_parallel_runnable_counter() {
    let eevdf = code_only(&read_src(EEVDF));
    let sched = code_only(&read_src(SCHED));
    assert!(
        !eevdf.contains("nr_running"),
        "IC2: eevdf.rs 不得保留 nr_running 计数器"
    );
    assert!(
        !sched.contains("nr_running"),
        "IC2: scheduler.rs 不得读取并行计数器 (与树背离即隐形饥饿)"
    );
}

/// IC3 + IC5: floor 只有单调推进一条写路径, 折叠 / 重设原语必须已删除.
#[test]
fn floor_has_only_monotonic_writer() {
    let eevdf = code_only(&read_src(EEVDF));
    for gone in [
        "fn boost_all_vruntime",
        "fn sync_min_vruntime",
        "fn update_curr",
    ] {
        assert!(
            !has(&eevdf, gone),
            "IC3/IC5: 旧原语 {gone} 不得回归 (重设 floor 形成棘轮, 折叠整树抹掉相对次序)"
        );
    }
    // 唯一写路径: advance_floor 的 fetch_max (只增不减)
    assert!(
        has(&eevdf, "self.min_vruntime.fetch_max(vr"),
        "IC3: floor 必须只经 advance_floor 的 fetch_max 推进"
    );
    // 字段私有 —— 否则调用点可重新引入"重设"语义
    assert!(
        !eevdf.contains("pub min_vruntime"),
        "IC3: min_vruntime 字段必须私有, 只经 floor()/advance_floor() 暴露"
    );

    let sched = code_only(&read_src(SCHED));
    assert!(
        !sched.contains(".min_vruntime"),
        "IC3: scheduler.rs 不得直接触碰 min_vruntime 字段"
    );
}

/// IC1: 入队落点必须回写任务自身 vruntime (只钳树键不回写正是 S-1 根因).
///
/// SMP 迁移协议重写后, `eevdf_enqueue_to` 只做委托, 真正操作队列的持锁区搬到
/// `place_locked` —— 契约跟着搬到唯一写树的那一段, 不变式本身不变.
#[test]
fn enqueue_placement_is_written_back_to_task() {
    let sched = read_src(SCHED);
    let body = code_only(&fn_body(&sched, "fn place_locked"));
    // 同核/首次投送透传记账凭证走 enqueue; 跨核投送已先换算时基, 走不做
    // 目的 floor 二次钳制的 migrate 入口.
    assert!(
        has(&body, "dst.enqueue(pid, plan.vruntime, weight, on_rq)")
            && has(&body, "dst.migrate(pid, plan.vruntime, weight)"),
        "IC1/IC4: 同核入队必须透传记账凭证, 跨核必须走时基换算后的 migrate 入口"
    );
    let commit = code_only(&fn_body(&sched, "fn commit_placed_state"));
    assert!(
        has(&commit, "p.eevdf_vruntime.store(wb.placed"),
        "IC1: 队列返回的落点必须回写 Process::eevdf_vruntime"
    );
    assert!(
        has(&commit, "p.eevdf_on_rq.store(true"),
        "IC4: 入队必须置记账凭证"
    );
    assert!(
        has(&commit, "p.eevdf_last_cpu.store(wb.dst_cpu")
            && has(&commit, "p.eevdf_last_avg.store(wb.placed_avg"),
        "跨核/同核落点完成后必须把时基核与目的队列 V 快照随落点回写"
    );
    // 入口只能有一条: 委托给搬定主体, 不得自带第二套投送逻辑.
    let to = code_only(&fn_body(&sched, "fn eevdf_enqueue_to"));
    assert!(
        has(&to, "Self::eevdf_place_on(pid, cpu_id, kind)"),
        "IC1/IC4: 入队出现第二条搬定路径 (绕过归属认领)"
    );
}

/// IC4: 阻塞与"切走且不可重排"都必须撤账, 且撤账幂等.
#[test]
fn blocking_and_dead_prev_deactivate_accounting() {
    let sched = read_src(SCHED);
    let block_body = code_only(&fn_body(&sched, "pub fn block"));
    assert!(
        has(&block_body, "Self::eevdf_deactivate(pid)"),
        "IC4: 阻塞即离开可运行集 —— block() 必须撤账"
    );
    let schedule_body = code_only(&fn_body(&sched, "pub fn schedule"));
    assert!(
        has(&schedule_body, "Self::eevdf_deactivate(current_pid)"),
        "IC4: prev 不可重排 (Blocked/Zombie) 时必须撤账, 否则 total_weight 单调虚增"
    );
    let deactivate = code_only(&fn_body(&sched, "fn eevdf_deactivate"));
    assert!(
        has(&deactivate, "rq.dequeue(pid, weight, on_rq)"),
        "撤账必须以 eevdf_on_rq 为凭证交给队列 (block() 与 schedule() 覆盖同一任务)"
    );
    // 幂等的落实处在队列 API 内: 未记账者不得再扣权重.
    let eevdf = code_only(&read_src(EEVDF));
    assert!(
        has(&eevdf, "if accounted"),
        "IC4: EevdfRunQueue::dequeue 必须按凭证决定是否扣账, 否则重复撤账即扣穿 total_weight"
    );
    // 被切走且仍可重排者: 经搬定入口原位放回, 不动账 (始终在可运行集中).
    // 放回动作已收口到 `requeue_prev` (schedule 只负责委托), 故本契约锁两段:
    // schedule 必须委托, requeue_prev 体内必须仍是凭证化重投.
    assert!(
        has(&schedule_body, "Self::requeue_prev(per_cpu, current_pid)"),
        "IC1: 可重排的 prev 放回必须由 schedule 委托 `requeue_prev`"
    );
    let requeue_body = code_only(&fn_body(&sched, "fn requeue_prev"));
    assert!(
        has(&requeue_body, "eevdf_place_on_inner(current_pid,"),
        "IC1: 可重排的 prev 必须凭证化重投本核队列 (旧裸 requeue insert 不去重、\
         不动账, 与屏障窗口内的撤账碰面即漏记账)"
    );
}

/// IC2/IC4: `pick_eevdf_task` 拣到不可调度节点必须摘除, 不得暂存放回.
#[test]
fn pick_prunes_unschedulable_nodes() {
    let sched = read_src(SCHED);
    let body = code_only(&fn_body(&sched, "fn pick_eevdf_task"));
    assert!(
        has(&body, "eevdf_rq.dequeue(pid, weight, on_rq)"),
        "不可调度节点必须撤账摘除 (留在树上会长期占据最小键位并扭曲 is_empty())"
    );
    assert!(
        !body.contains("skipped"),
        "旧实现的 skipped 暂存放回 = 不可调度节点永久占据树左端 (本核饥饿路径)"
    );
}

/// IC1 + IC3 + E-04: tick 必须在同一时基内推进 floor / 运行账, 并由切片到期
/// 驱动抢占; 旧的 `floor + 固定阈值` 让出判据必须已退役 (D6①).
#[test]
fn tick_advances_floor_and_compares_in_one_domain() {
    let sched = code_only(&read_src(SCHED));
    assert!(
        has(&sched, "eevdf_rq.advance_floor(vr)"),
        "IC3: 反饥饿机制只能是 tick 随运行任务推进 floor"
    );
    assert!(
        has(&sched, "eevdf_rq.advance_running_vruntime(current_pid, vr)"),
        "E-04: tick 必须把运行任务的 vruntime 增量写进运行账 (W/S 的 current 份额)"
    );
    assert!(
        has(&sched, "calc_vruntime_delta_virt(weight)"),
        "E-04: tick 增量必须来自 Q16.16 权重增量 (整数域换算桥不得回归)"
    );
    assert!(
        has(&sched, "eevdf_rq.placement(p.eevdf_vruntime.load"),
        "IC1: 从未在队列落过点的运行任务必须先对齐到时基域"
    );
    assert!(
        has(
            &sched,
            "Self::rebuild_eevdf_round(&eevdf_rq, current_pid, weight)"
        ),
        "E-04: 切片到期必须重建 slice_real/slice_virt/slice_left/vd"
    );
    assert!(
        has(&sched, "eevdf_rq.enqueue(current_pid, vr, weight, true)"),
        "E-04: 切片到期必须按 Requeue 语义把 current 重新入树 (否则永不重选)"
    );
    assert!(
        !has(&sched, "eevdf_should_preempt"),
        "D6①: 旧 vr 差值抢占判据必须删除, 不得留兼容阈值"
    );
    assert!(
        !has(&sched, "floor() + TARGET_LATENCY_TICKS"),
        "D6①: `vr > floor + TARGET_LATENCY_TICKS` 让出判据必须由切片预算取代"
    );
}

/// IC4: 跨核迁移必须把记账随任务一起搬走.
///
/// 旧契约直接锁住 `load_balance` 体内的 dequeue/enqueue; 迁移协议重写后
/// `load_balance` 只负责建立"cpu index 升序双持"的临界区, 账目动作在
/// `steal_locked` 里 —— 归属不搬则下一次撤账扣错核, 故一并锁住 `commit`.
/// ("不得长期持目的核锁再走会取同一把锁的入队路径" 已由
/// `smp_rq_migration_test.rs` 的锁序契约接管)
#[test]
fn load_balance_transfers_accounting() {
    let sched = code_only(&read_src(SCHED));
    let steal = fn_body(&sched, "fn steal_locked");
    assert!(
        has(&steal, "src.dequeue(pid, weight, on_rq)")
            && has(&steal, "rebase_cross_cpu_vruntime(")
            && has(&steal, "dst.migrate(pid, rebased, weight)"),
        "IC4: 偷取必须从源核撤账, 先按有界 lag 换算时基, 再以 migrate 给目的核记账 \
         (不得套目的核 floor 二次钳制)"
    );
    assert!(
        has(&steal, "claim.commit(dst_cpu)"),
        "IC4: 偷取后归属必须随账一起搬到目的核 (归属不搬 = 下一次撤账扣错核)"
    );
    // 投送只有一条入口: 不得重新出现"只持目的锁就上树"的形态.
    assert!(
        !has(&sched, "per_cpu_for(cpu_id).eevdf_rq.lock().enqueue("),
        "IC1/IC4: 出现绕过归属认领的直接入队"
    );
}

/// 记账 API 签名契约: accounted 凭证不可省略.
#[test]
fn queue_api_requires_accounting_credential() {
    let eevdf = read_src(EEVDF);
    assert!(
        has(
            &eevdf,
            "pub fn enqueue(&mut self, pid: Pid, vruntime: u64, weight: u64, accounted: bool) -> u64"
        ),
        "enqueue 必须收 accounted 并返回落点 (调用方据此回写 IC1)"
    );
    assert!(
        has(
            &eevdf,
            "pub fn dequeue(&mut self, pid: Pid, weight: u64, accounted: bool) -> bool"
        ),
        "dequeue 必须收 accounted 以保证撤账幂等"
    );
    let pick = fn_body(&eevdf, "pub fn pick_eevdf(");
    assert!(
        !pick.contains("total_weight") && !pick.contains("dequeue(") && !pick.contains("reweight("),
        "pick_eevdf 只做树账->运行账的移动, 不得撤账或改权重 (被拣者随即上核, 仍属可运行集)"
    );
    assert!(
        pick.contains("activate_tree_task"),
        "拣出必须经统一激活路径同步两账"
    );
}

/// D6① 旧路径退役: EEVDF 队列只保留 EEVDF 选择器, 生产选路经 `pick_eevdf`.
#[test]
fn eevdf_legacy_selector_is_retired() {
    let eevdf = code_only(&read_src(EEVDF));
    assert!(
        !eevdf.contains("let pid = self.tree.first()?.1;"),
        "D6①: EevdfRunQueue::pick_next (最小 vruntime 选择器) 已删除, 不得复活"
    );
    assert!(eevdf.contains("pub fn pick_eevdf("), "EEVDF 选择器必须存在");

    let sched = code_only(&read_src(SCHED));
    let pick_task = fn_body(&sched, "fn pick_next_task(");
    assert!(
        pick_task.contains("Self::pick_eevdf_task()"),
        "EEVDF 分支必须经 pick_eevdf_task"
    );
    let pick_eevdf = fn_body(&sched, "fn pick_eevdf_task(");
    assert!(
        pick_eevdf.contains("pick_eevdf"),
        "生产选路必须经 EevdfRunQueue::pick_eevdf"
    );
    assert!(
        !pick_eevdf.contains(".pick_next("),
        "生产选路不得回退到旧 EevdfRunQueue::pick_next"
    );
}

/// 五条不变式必须有内核侧内联单测 (`no_std` + host 双跑, `make test-kernel-host`).
#[test]
fn eevdf_invariant_unit_tests_present() {
    let eevdf = read_src(EEVDF);
    for name in [
        "test_sched_eevdf_structural_truth_no_counter_drift",
        "test_sched_eevdf_enqueue_is_idempotent",
        "test_sched_eevdf_placement_and_monotonic_floor",
        "test_sched_eevdf_preempt_uses_shared_time_base",
        "test_sched_eevdf_wakeup_bounded_latency_under_tick_loop",
    ] {
        assert!(
            eevdf.contains(name),
            "DECISION-099 不变式缺少内联单测: {name}"
        );
    }
}
