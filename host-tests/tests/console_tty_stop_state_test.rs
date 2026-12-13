// SPDX-License-Identifier: MPL-2.0
//! 回归: 作业控制**真停止态** (C2b1) 的接线形状.
//!
//! 端到端由 `scripts/qemu_vt_test.sh` 的 `[JS]` 腿证明 (SIGSTOP→`wait4(WUNTRACED)`
//! 取到 `(19<<8)|0x7f`、停止期间子进程计数不涨、SIGCONT→`WCONTINUED` 取到
//! `0xffff`). 本测试钉住八条结构事实:
//! - `Stopped` 是**独立状态** (`7`), 不与 cgroup freezer 的 `Frozen` 合并;
//! - `jobctl` 的停止/继续通知位各占一位, 一个事件只报告一次;
//! - 状态机放行"存活态→停止 / 停止→就绪 / 停止中被杀→僵尸 / 重复停止幂等";
//! - `Process` 真的带 `jobctl` / `stop_signal` 两个字段并初始化;
//! - 恢复走 `resume_stopped` 独立入口, 普通 `unblock` 不接受 `Stopped`;
//! - 停止的默认动作**摘出运行队列**并在投递点真的让出 CPU;
//! - `wait4`/`waitid` 的 wstatus 编码与 `si_code` 对齐 Linux;
//! - `/proc/[pid]/stat` 的状态字符跟着状态编码走 (`4=Z 5=X 6=D 7=T`).

use std::fs;
use std::path::PathBuf;

const TYPES: &str = "src/kernel/privileged/proc/types.rs";
const PROCESS: &str = "src/kernel/privileged/proc/process.rs";
const SCHED: &str = "src/kernel/privileged/proc/scheduler.rs";
const SIGNAL: &str = "src/kernel/privileged/proc/signal.rs";
const WAIT4: &str = "src/kernel/functions/proc/wait4.rs";
const PROCFS: &str = "src/kernel/functions/fs/procfs_core.rs";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

/// 去掉行注释, 避免把文档里的"反例描述"当成代码断言.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>()
}

fn has(hay: &str, needle: &str) -> bool {
    norm(hay).contains(&norm(needle))
}

fn slice_between<'a>(src: &'a str, from: &str, to: &str) -> &'a str {
    let start = src
        .find(from)
        .unwrap_or_else(|| panic!("找不到起点: {from}"));
    let rest = &src[start..];
    let end = rest.find(to).unwrap_or_else(|| panic!("找不到终点: {to}"));
    &rest[..end]
}

#[test]
fn stopped_is_its_own_state_not_frozen() {
    let t = code_only(&read_src(TYPES));
    assert!(has(&t, "Stopped = 7"), "Stopped 必须是独立状态值 7");
    assert!(has(&t, "7 => Self::Stopped"));
    assert!(has(&t, "Self::Stopped => \"Stopped\""));
    assert!(
        has(&t, "pub fn is_job_stopped"),
        "停止判定要有单一口径, 调用方不得各自比对枚举"
    );
    // freezer 的 Frozen 仍在 6; 两状态并存是本次裁定的核心 (不复用 Frozen).
    assert!(has(&t, "Frozen = 6"));
    // thaw 只覆盖 Frozen —— Stopped 走 SIGCONT.
    let thaw = slice_between(&t, "fn thaw_target_state", "}");
    assert!(has(thaw, "Self::Frozen"), "thaw_target_state 只处理 Frozen");
}

#[test]
fn jobctl_bits_are_one_shot_per_direction() {
    let t = code_only(&read_src(TYPES));
    assert!(has(&t, "pub const JOBCTL_STOP_NOTIFY: u32 = 1 << 0;"));
    assert!(has(&t, "pub const JOBCTL_CONT_NOTIFY: u32 = 1 << 1;"));
}

#[test]
fn state_machine_allows_stop_resume_and_kill_while_stopped() {
    let p = code_only(&read_src(PROCESS));
    let sm = slice_between(
        &p,
        "match (current, new_state) {",
        "_ => return Err(\"Illegal process state transition\")",
    );
    // 存活态 → 停止
    assert!(has(
        sm,
        "ProcessState::Running | ProcessState::Frozen | ProcessState::Stopped"
    ));
    assert!(has(sm, "ProcessState::Blocked,"));
    // 停止 → 就绪/僵尸/停止 (SIGCONT / 停止中被 SIGKILL / 重复 SIGSTOP)
    assert!(has(
        sm,
        "ProcessState::Stopped, ProcessState::Ready | ProcessState::Zombie | ProcessState::Stopped,"
    ));
}

#[test]
fn process_carries_job_control_fields() {
    let p = code_only(&read_src(PROCESS));
    assert!(has(&p, "pub jobctl: AtomicU32"));
    assert!(has(&p, "pub stop_signal: AtomicU32"));
    // 新建进程两个字段都从 0 起 (无待报告事件、无停止信号).
    assert!(has(&p, "jobctl: AtomicU32::new(0)"));
    assert!(has(&p, "stop_signal: AtomicU32::new(0)"));
}

#[test]
fn only_sigcont_path_accepts_stopped() {
    let s = code_only(&read_src(SCHED));
    assert!(has(&s, "pub fn resume_stopped(pid: Pid)"));
    assert!(has(&s, "Self::unblock_inner(pid, true)"));
    assert!(has(&s, "Self::unblock_inner(pid, false)"));
    assert!(has(&s, "ProcessState::Stopped => allow_stopped"));
    // 停止必须真的离开运行队列.
    assert!(has(&s, "pub fn deactivate_stopped(pid: Pid)"));
    let d = slice_between(&s, "pub fn deactivate_stopped(pid: Pid)", "pub fn unblock");
    assert!(has(d, "Self::eevdf_deactivate(pid)"));
    assert!(has(d, "need_reschedule.store(true"));
    // 父组唤醒要能从信号侧调用.
    assert!(has(
        &s,
        "pub(crate) fn wake_child_waiters(parent_tgid: Pid)"
    ));
    // 切走时 stopped 任务也要走撤账支 (即便停止点已撤过一次, 幂等).
    assert!(has(&s, "prev_state_code == ProcessState::Stopped as u32"));
}

#[test]
fn stop_default_action_deactivates_and_yields_cpu() {
    let g = code_only(&read_src(SIGNAL));
    assert!(has(&g, "set_state_safe(ProcessState::Stopped)"));
    assert!(
        has(&g, "Scheduler::deactivate_stopped(pid)"),
        "只改状态不摘队列 ⇒ 下一个 tick 把 Stopped 任务选上核"
    );
    assert!(has(&g, "JOBCTL_STOP_NOTIFY"));
    assert!(has(&g, "wake_child_waiters(parent_tgid)"));

    // 投递点真的让出: 不是"带 Stopped 状态返回用户态跑一个 tick".
    assert!(has(
        &g,
        "while proc.get_state() == ProcessState::Stopped { if super::scheduler::Scheduler::schedule().is_none() { break; }"
    ));

    // 继续语义同时在发送侧与 Cont 默认动作落定.
    assert!(has(
        &g,
        "fn job_continue(proc: &Process, pid: Pid, parent_tgid: Pid)"
    ));
    assert!(has(&g, "fetch_and(!super::types::JOBCTL_STOP_NOTIFY"));
    assert!(has(&g, "fetch_or(super::types::JOBCTL_CONT_NOTIFY"));
    assert!(has(&g, "proc.stop_signal.store(0"));
    assert!(has(&g, "Scheduler::resume_stopped(pid)"));
    // 发送侧对 Stopped 目标必须走专门分支, 普通 unblock 看不见 Stopped.
    let wake = slice_between(&g, "fn wake_target_after_pending", "impl Process");
    assert!(has(wake, "if sig == SIGCONT { Process::job_continue"));
    assert!(has(
        wake,
        "} else if sig == SIGKILL { super::scheduler::Scheduler::resume_stopped(pid)"
    ));
}

#[test]
fn wait4_encodes_linux_wstatus() {
    let w = code_only(&read_src(WAIT4));
    // 字段带文档后 rustfmt 会拆成多行, 断言只锁字段名与类型, 不锁右花括号.
    assert!(has(&w, "Stopped { pid: u32, signal: u8"));
    assert!(has(&w, "Continued { pid: u32"));
    assert!(has(&w, "pub struct WaitReport"));
    // 停止: WIFSTOPPED=(status&0xff)==0x7f
    assert!(has(&w, "(i32::from(signal) << 8) | 0x7f"));
    // 继续: WIFCONTINUED=(status==0xffff)
    assert!(has(&w, "let status: i32 = 0xffff;"));
    // waitid 的 si_code 分类
    assert!(has(&w, "const CLD_STOPPED: i32 = 5;"));
    assert!(has(&w, "const CLD_CONTINUED: i32 = 6;"));
    // 不再对 WSTOPPED/WCONTINUED 返回 EINVAL
    assert!(
        !has(
            &w,
            "if options & (WSTOPPED | WCONTINUED) != 0 { return Err(Errno::Einval); }"
        ),
        "waitid 必须真正支持停止/继续事件"
    );
    // 报告后清位: 同一次停止只报告一次.
    assert!(has(
        &w,
        "!crate::privileged::proc::types::JOBCTL_STOP_NOTIFY"
    ));
    assert!(has(
        &w,
        "!crate::privileged::proc::types::JOBCTL_CONT_NOTIFY"
    ));
    // 退出优先于停止 (Linux wait_consider_task 顺序).
    let scan = slice_between(&w, "fn scan_children", "pub fn wait_reap");
    assert!(
        scan.find("Candidate::Exited").unwrap() < scan.find("take_job_notify").unwrap(),
        "组内必须先看退出再看停止/继续"
    );
}

#[test]
fn procfs_state_char_matches_state_encoding() {
    let p = code_only(&read_src(PROCFS));
    let m = slice_between(&p, "fn process_state_label", "}");
    assert!(has(m, "ProcessState::Zombie => ('Z'"), "Zombie 必须映射 Z");
    assert!(
        has(m, "ProcessState::Terminated => ('X'"),
        "Terminated 必须映射 X (已不可运行)"
    );
    assert!(
        has(m, "ProcessState::Frozen => ('D'"),
        "Frozen 必须映射 D (Linux 无对应字符)"
    );
    assert!(
        has(m, "ProcessState::Stopped => ('T'"),
        "Stopped 必须映射 T (作业控制停止)"
    );
}
