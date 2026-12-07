#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! wait4 / waitid — functions 层实现 (从 privileged/syscall/wait4.rs 下沉, §6.2)
//!
//! POSIX `pid_t wait4(pid_t pid, int *wstatus, int options, struct rusage *rusage)`
//! 与 `int waitid(idtype_t idtype, id_t id, siginfo_t *infop, int options)`.
//!
//! ## 安全边界
//!
//! - functions 层: 0 unsafe; 参数 (pid 范围 / options 标志) 在此校验
//! - 进程表只读/收割经 privileged `proc::api` (`process_with` /
//!   `process_reap_group`); 阻塞等待走 `scheduler_block` / `scheduler_unblock`,
//!   由子组退出侧 (`Scheduler::exit` → `wake_child_waiters`) 唤醒
//! - 用户态缓冲写经 privileged `syscall::api::write_struct_to_user`
//!   (内部先 `check_user_buf` 校验再写入)
//!
//! ## pid 参数
//!
//! - pid > 0: 等待特定 PID 的子进程
//! - pid == 0: 等待同进程组任意子进程
//! - pid == -1: 等待任意子进程 (POSIX `wait()`)
//! - pid < -1: 等待进程组 |pid| 内的任意子进程

use crate::privileged::proc::api;
use crate::privileged::proc::{
    BlockReason, scheduler_block, scheduler_unblock, scheduler_yield_ex,
};
use crate::privileged::syscall::Errno;

// ============================================================================
// wait4 — options 与等待/收割机制
// ============================================================================

/// wait4 options: 非阻塞, 无子进程退出立即返回 0
pub const WNOHANG: i32 = 0x1;
/// wait4 options: 报告已停止的子进程
pub const WUNTRACED: i32 = 0x2;
/// wait4 options: 报告已恢复的子进程
pub const WCONTINUED: i32 = 0x8;
/// wait4 options: 等待所有子进程 (含 `exit_signal != SIGCHLD` 的 clone 子进程).
///
/// Linux 在 `clone3` 的 `exit_signal` 非 `SIGCHLD` 时要求父进程传
/// `__WALL`/`__WCLONE` 才能 wait；本内核的等待集合已按线程组子账统一收口，
/// 因此接受该位并按其“全部子进程可见”语义执行。
pub const __WALL: i32 = 0x4000_0000;

/// 等待收集结果 (wait4 与 waitid 共用)
#[derive(Debug)]
pub struct WaitInfo {
    /// 被收割 (或观察) 的子进程 PID
    pub pid: u32,
    /// 子进程退出码 (原始值)
    pub exit_code: u32,
}

/// 哪几类状态变化要报告 (由 `WUNTRACED` / `WCONTINUED` 决定)
#[derive(Debug, Clone, Copy, Default)]
pub struct WaitReport {
    /// 报告已停止的子进程 (`WUNTRACED` / waitid `WSTOPPED`)
    pub stopped: bool,
    /// 报告已继续的子进程 (`WCONTINUED`)
    pub continued: bool,
}

/// 等待结果
#[derive(Debug)]
pub enum WaitOutcome {
    /// 收割成功 (`keep_zombie` 时不释放子进程 PCB)
    Reaped(WaitInfo),
    /// 子进程已停止 (作业控制), **不回收**
    Stopped {
        /// 发生停止的子进程 (线程组) PID
        pid: u32,
        /// 导致停止的信号 (即 `WSTOPSIG`)
        signal: u8,
    },
    /// 子进程已从停止恢复, **不回收**
    Continued {
        /// 恢复运行的子进程 (线程组) PID
        pid: u32,
    },
    /// 有匹配子进程但尚未退出 (仅非阻塞模式返回)
    Running,
    /// 无匹配子进程
    NoChild,
}

/// 单个子组的候选状态变化 (扫描阶段结果; 收割动作留给调用方在锁外做)
enum Candidate {
    /// 组已整体退出: (tgid, 退出码)
    Exited(u32, u32),
    /// 组处于停止态: (tgid, 停止信号)
    Stopped(u32, u8),
    /// 组刚恢复运行: (tgid)
    Continued(u32),
}

/// 子组是否匹配 `wait4(pid, ...)` 的 pid 参数
fn pid_matches(child_tgid: u32, target_pid: i32, caller_pgid: u32) -> bool {
    if target_pid == -1 {
        return true;
    }
    if target_pid > 0 {
        return child_tgid == target_pid.cast_unsigned();
    }
    let pgid = api::process_with(child_tgid, |p| p.group().pgid()).unwrap_or(0);
    if target_pid == 0 {
        pgid == caller_pgid
    } else {
        // target_pid < -1: 进程组 ID = |target_pid|
        pgid == target_pid.unsigned_abs()
    }
}

/// 报告并清除组上的作业控制通知位.
///
/// 停止是 per-TCB 状态, 而 `wait` 以组为单位: 组内任一线程带待报告位即视为
/// 该组有事件. 报告后清位 —— 同一次停止/继续只向父进程报告一次, 否则阻塞在
/// `wait` 里的父会被同一事件反复唤醒.
fn take_job_notify(child_tgid: u32, report: WaitReport) -> Option<Candidate> {
    if !report.stopped && !report.continued {
        return None;
    }
    let members = api::process_with(child_tgid, |p| p.group().members()).unwrap_or_default();
    // 停止优先于继续: 一个组刚从停止恢复又再次被停止时, 父应先看到停止.
    if report.stopped {
        for &tid in &members {
            let hit = api::process_with(tid, |p| {
                let state = p.get_state();
                let stop = p.jobctl.load(core::sync::atomic::Ordering::Acquire)
                    & crate::privileged::proc::types::JOBCTL_STOP_NOTIFY
                    != 0;
                if state == crate::privileged::proc::types::ProcessState::Stopped && stop {
                    Some(
                        u8::try_from(p.stop_signal.load(core::sync::atomic::Ordering::Acquire))
                            .unwrap_or(0),
                    )
                } else {
                    None
                }
            })
            .flatten();
            if let Some(signal) = hit {
                api::process_with(tid, |p| {
                    p.jobctl.fetch_and(
                        !crate::privileged::proc::types::JOBCTL_STOP_NOTIFY,
                        core::sync::atomic::Ordering::AcqRel,
                    );
                });
                return Some(Candidate::Stopped(child_tgid, signal));
            }
        }
    }
    if report.continued {
        for &tid in &members {
            let hit = api::process_with(tid, |p| {
                p.jobctl.load(core::sync::atomic::Ordering::Acquire)
                    & crate::privileged::proc::types::JOBCTL_CONT_NOTIFY
                    != 0
            })
            .unwrap_or(false);
            if hit {
                api::process_with(tid, |p| {
                    p.jobctl.fetch_and(
                        !crate::privileged::proc::types::JOBCTL_CONT_NOTIFY,
                        core::sync::atomic::Ordering::AcqRel,
                    );
                });
                return Some(Candidate::Continued(child_tgid));
            }
        }
    }
    None
}

/// 是否存在**匹配 pid 参数**的子组 (决定 `wait4` 是阻塞还是 `ECHILD`).
fn has_matching_child(parent_pid: u32, target_pid: i32) -> bool {
    let (children, caller_pgid) =
        api::process_with(parent_pid, |p| (p.group().children(), p.group().pgid()))
            .unwrap_or_default();
    children.iter().any(|&child_tgid| {
        api::process_with(child_tgid, |p| p.group().tgid()).is_some()
            && pid_matches(child_tgid, target_pid, caller_pgid)
    })
}

/// 扫描匹配的子组, 返回首个状态变化.
///
/// 顺序与 Linux `wait_consider_task` 一致: **每个子组内部退出优先于停止/继续**,
/// 子组之间按 `children` 账顺序取第一个命中的.
fn scan_children(parent_pid: u32, target_pid: i32, report: WaitReport) -> Option<Candidate> {
    let (children, caller_pgid) =
        api::process_with(parent_pid, |p| (p.group().children(), p.group().pgid()))
            .unwrap_or_default();

    for &child_tgid in &children {
        // 已被并发等待者回收的组不再可等待.
        if api::process_with(child_tgid, |p| p.group().tgid()).is_none() {
            continue;
        }
        if !pid_matches(child_tgid, target_pid, caller_pgid) {
            continue;
        }
        // 1) 退出优先: 子组已整体退出 ⇒ 收割 (不受 WUNTRACED 影响).
        let exit_code = api::process_group_exit_code(child_tgid);
        if exit_code >= 0 {
            return Some(Candidate::Exited(
                child_tgid,
                crate::functions::intcast::low_u32_from_i64(exit_code),
            ));
        }
        // 2) 作业控制通知 (一次性).
        if let Some(c) = take_job_notify(child_tgid, report) {
            return Some(c);
        }
    }
    None
}

/// 统一的子进程等待/收割机制 (wait4 与 waitid 共用)
///
/// - `target_pid > 0`: 等待特定 PID 的子进程
/// - `target_pid == 0`: 等待同进程组任意子进程
/// - `target_pid == -1`: 等待任意子进程
/// - `target_pid < -1`: 等待进程组 |`target_pid`| 内的任意子进程
///
/// `non_blocking`: true 时无状态变化立即返回 `Running`.
/// `keep_zombie`: true 时读取退出码后保留子进程 Zombie 状态 (WNOWAIT 语义).
/// `report`: 是否报告停止/继续事件 (`WUNTRACED` / `WCONTINUED`).
#[must_use]
pub fn wait_reap(
    target_pid: i32,
    non_blocking: bool,
    keep_zombie: bool,
    report: WaitReport,
) -> WaitOutcome {
    let current_pid = api::process_get_current_pid();
    if current_pid == 0 {
        return WaitOutcome::NoChild;
    }

    // K-06: 收割单位是线程组 — 就绪条件 = 组已整体退出且全部 TCB 落 Zombie.
    // 组长 TCB 在整组被收割前始终留在表中, 其存在性即"子组仍可等待".
    loop {
        match scan_children(current_pid, target_pid, report) {
            Some(Candidate::Exited(child_tgid, exit_code)) => {
                return reap_group(child_tgid, exit_code, keep_zombie);
            }
            Some(Candidate::Stopped(pid, signal)) => {
                return WaitOutcome::Stopped { pid, signal };
            }
            Some(Candidate::Continued(pid)) => {
                return WaitOutcome::Continued { pid };
            }
            None => {}
        }
        // P-78: 真阻塞等待 — 置 Blocked 并撤出可运行集, 由子组退出侧
        // (`Scheduler::exit` → `wake_child_waiters`) 与作业控制状态变化侧
        // (Stop/Cont 默认动作) 精确唤醒. 旧实现用 `scheduler_yield` 忙轮询:
        // 等待循环期间本核 IF=0, 收不到 tick, EEVDF 合格集随 vruntime 冻结而冻结,
        // 被等待的子进程可能永不被选中 (x86_64 满载启动静默挂死的直接机制).
        // 没有任何**匹配**的子组时不该阻塞: `wait4` 的 ECHILD 由调用方按
        // `NoChild` 给出; 有子组但无事件才是"等待".
        let has_child = has_matching_child(current_pid, target_pid);
        if !has_child {
            return WaitOutcome::NoChild;
        }
        if non_blocking {
            return WaitOutcome::Running;
        }
        scheduler_block(BlockReason::WaitingForChild);
        // 丢唤醒闭窗: "扫描 → 置 Blocked" 之间子组可能已完成状态变化并广播
        // 唤醒, 彼时本线程仍是 Running, `unblock` 对 Running 不投送, 唤醒被
        // 丢弃. 故置 Blocked **之后**在本轮内复核一次.
        //
        // 复核结果必须**直接消费**: `take_job_notify` 是一次性通知位 (报告后即
        // 清位), 若只取 `is_some()` 再 `continue`, 回到顶部重扫时位已被本次
        // 复核清掉, 事件永久丢失, 父进程第二次阻塞后再无唤醒源 (门禁 ~30-40%
        // 静默卡死在 `[JS] stop` 之前的直接机制).
        if let Some(candidate) = scan_children(current_pid, target_pid, report) {
            scheduler_unblock(current_pid);
            return match candidate {
                Candidate::Exited(child_tgid, exit_code) => {
                    reap_group(child_tgid, exit_code, keep_zombie)
                }
                Candidate::Stopped(pid, signal) => WaitOutcome::Stopped { pid, signal },
                Candidate::Continued(pid) => WaitOutcome::Continued { pid },
            };
        }
        let child_gone =
            api::process_with(current_pid, |p| p.group().children()).is_none_or(|c| c.is_empty());
        if child_gone {
            scheduler_unblock(current_pid);
            continue;
        }
        // 唤醒返回处收口致命信号 (SIGKILL + 组退出 / de_thread): 等待循环不是
        // 信号投递点, 不在此处退出会让整组永久收不齐.
        scheduler_yield_ex();
    }
}

/// 收割已就绪的线程组: 按 `keep_zombie` 决定是否释放组内全部僵尸 TCB.
fn reap_group(child_tgid: u32, exit_code: u32, keep_zombie: bool) -> WaitOutcome {
    if !keep_zombie && !api::process_reap_group(child_tgid) {
        // 认领 CAS 失败 = 另一等待者已完成回收 (多线程 wait4 同一子组).
        return WaitOutcome::NoChild;
    }
    WaitOutcome::Reaped(WaitInfo {
        pid: child_tgid,
        exit_code,
    })
}

/// wait4 系统调用实现
///
/// 验证: pid 范围合法, options 仅含合法标志
///
/// # Errors
///
/// - `pid` 超出合法范围或 `options` 含非法标志 → `EINVAL`
/// - `wstatus` 指向非法用户空间或写回失败 → `EFAULT`
/// - 无子进程且非 WNOHANG → `ECHILD`
pub fn wait4_syscall(pid: i32, wstatus_ptr: u64, options: i32) -> Result<usize, Errno> {
    // pid 范围: -PID_MAX_LIMIT .. PID_MAX_LIMIT (简化: -32768..=32767)
    const PID_MAX: i32 = 0x7FFF;
    const PID_MIN: i32 = -0x8000;
    if !(PID_MIN..=PID_MAX).contains(&pid) {
        return Err(Errno::Einval);
    }

    let valid_opts = WNOHANG | WUNTRACED | WCONTINUED | __WALL;
    if options & !valid_opts != 0 {
        return Err(Errno::Einval);
    }

    let current_pid = api::process_get_current_pid();
    if current_pid == 0 {
        return Err(Errno::Echild);
    }
    // wstatus 指针如果为 0, 允许 (调用方不需要状态)
    if wstatus_ptr != 0 && !crate::privileged::syscall::api::validate_user_ptr(wstatus_ptr) {
        return Err(Errno::Efault);
    }

    let non_blocking = options & WNOHANG != 0;
    let report = WaitReport {
        stopped: options & WUNTRACED != 0,
        continued: options & WCONTINUED != 0,
    };

    match wait_reap(pid, non_blocking, false, report) {
        WaitOutcome::Reaped(info) => {
            if wstatus_ptr != 0 {
                // WIFEXITED: 低 7 位为 0, 高 8 位是退出码
                let status: i32 = info.exit_code.cast_signed() << 8;
                if !crate::privileged::syscall::api::write_struct_to_user(wstatus_ptr, &status) {
                    return Err(Errno::Efault);
                }
            }
            Ok(info.pid as usize)
        }
        WaitOutcome::Stopped { pid, signal } => {
            if wstatus_ptr != 0 {
                // Linux 停止编码: WIFSTOPPED = (status & 0xff) == 0x7f,
                // WSTOPSIG = status >> 8 ⇒ status = (信号 << 8) | 0x7f.
                let status: i32 = (i32::from(signal) << 8) | 0x7f;
                if !crate::privileged::syscall::api::write_struct_to_user(wstatus_ptr, &status) {
                    return Err(Errno::Efault);
                }
            }
            Ok(pid as usize)
        }
        WaitOutcome::Continued { pid } => {
            if wstatus_ptr != 0 {
                // Linux 继续事件: WIFCONTINUED 即 status == 0xffff.
                let status: i32 = 0xffff;
                if !crate::privileged::syscall::api::write_struct_to_user(wstatus_ptr, &status) {
                    return Err(Errno::Efault);
                }
            }
            Ok(pid as usize)
        }
        // WNOHANG: 子进程尚未退出
        WaitOutcome::Running => Ok(0),
        WaitOutcome::NoChild => {
            if non_blocking {
                Ok(0) // WNOHANG: 无可等待子进程
            } else {
                Err(Errno::Echild)
            }
        }
    }
}

// ============================================================================
// waitid
// ============================================================================

/// `idtype_t`: 等待全部子进程
const P_ALL: i32 = 0;
/// `idtype_t`: 等待特定 PID
const P_PID: i32 = 1;
/// `idtype_t`: 等待特定进程组
const P_PGID: i32 = 2;

/// waitid options: 报告已退出子进程
const WEXITED: i32 = 0x0000_0004;
/// waitid options: 报告已停止子进程 (与 wait4 `WUNTRACED` 同位)
const WSTOPPED: i32 = 0x0000_0002;
/// waitid options: 观察但不收割 (子进程保持 Zombie)
const WNOWAIT: i32 = 0x0100_0000;

/// `si_code`: 正常退出
const CLD_EXITED: i32 = 1;
/// `si_code`: 作业控制停止
const CLD_STOPPED: i32 = 5;
/// `si_code`: 从作业控制停止恢复
const CLD_CONTINUED: i32 = 6;
/// SIGCONT 信号编号 (x86_64 与 aarch64 同号)
const SIGCONT_NUM: i32 = 18;
/// SIGCHLD 信号编号 (x86_64)
const SIGCHLD: i32 = 17;

/// `struct siginfo_t` 的 SIGCHLD 子布局 (Linux x86_64 用户 ABI)
///
/// 写回字段: `si_signo/si_errno/si_code/si_pid/si_uid/si_status/si_utime/si_stime`.
#[repr(C)]
#[derive(Copy, Clone)]
struct SiginfoChld {
    /// 信号编号 (SIGCHLD)
    si_signo: i32,
    /// errno (恒 0)
    si_errno: i32,
    /// 来源码 (`CLD_EXITED`)
    si_code: i32,
    /// 对齐填充
    __pad0: i32,
    /// 子进程 PID
    si_pid: i32,
    /// 子进程 UID (无 uid 模型, 恒 0)
    si_uid: u32,
    /// 退出码
    si_status: i32,
    /// 用户态耗时 (未跟踪, 恒 0)
    si_utime: i32,
    /// 内核态耗时 (未跟踪, 恒 0)
    si_stime: i32,
    /// 剩余填充 (保持 128 字节 ABI 尺寸)
    __pad: [u8; 96],
}

/// `waitid(idtype, id, infop, options)` 策略 — 等待子进程状态变化
///
/// 支持三类事件: `WEXITED` (`CLD_EXITED`) / `WSTOPPED` (`CLD_STOPPED`) /
/// `WCONTINUED` (`CLD_CONTINUED`); `WNOWAIT` 只观察不收割.
///
/// SIMPLIFIED: 1) `si_code` 对退出恒为 `CLD_EXITED` — 信号投递路径未记录
/// 致死信号 (termsig), 无法区分 `CLD_KILLED/CLD_DUMPED`; 影响面: 被信号终止的
/// 子进程 siginfo 归类为正常退出; 何时需扩展: 信号投递记录 termsig 至 Process
/// 后映射. 2) `si_uid` 恒 0 — 无 uid 模型 (SGEG PWM).
///
/// # Errors
///
/// - `options` 含非法位, 或未含 `WEXITED/WSTOPPED/WCONTINUED` 之一 → `EINVAL`
/// - `idtype` 非法, 或 `P_PID/P_PGID` 下 `id == 0` 或超出 PID 空间 → `EINVAL`
/// - 无匹配子进程 → `ECHILD`
/// - siginfo 写回失败 → `EFAULT`
pub fn waitid_syscall(idtype: i32, id: u64, infop: u64, options: i32) -> Result<usize, Errno> {
    // PID 空间上界 (与 wait4 校验一致)
    const PID_MAX: u64 = 0x7FFF;
    const VALID_OPTS: i32 = WEXITED | WSTOPPED | WCONTINUED | WNOHANG | WNOWAIT;
    if options & !VALID_OPTS != 0 {
        return Err(Errno::Einval);
    }
    // 必须指定等待类别之一 (Linux 语义)
    if options & (WEXITED | WSTOPPED | WCONTINUED) == 0 {
        return Err(Errno::Einval);
    }

    let target: i32 = match idtype {
        P_ALL => -1,
        P_PID => {
            if id == 0 || id > PID_MAX {
                return Err(Errno::Einval);
            }
            crate::functions::intcast::low_i32_from_u64(id)
        }
        P_PGID => {
            if id == 0 || id > PID_MAX {
                return Err(Errno::Einval);
            }
            // wait_reap 进程组语义: target < -1 → 匹配 pgid == |target|
            -crate::functions::intcast::low_i32_from_u64(id)
        }
        _ => return Err(Errno::Einval),
    };

    let non_blocking = options & WNOHANG != 0;
    let keep_zombie = options & WNOWAIT != 0;
    let report = WaitReport {
        stopped: options & WSTOPPED != 0,
        continued: options & WCONTINUED != 0,
    };

    // 写 siginfo 的公共前半段: 只有 si_code / si_status 随事件类型变化.
    let emit = |infop: u64, code: i32, pid: u32, status: i32| -> Result<usize, Errno> {
        if infop != 0 {
            let si = SiginfoChld {
                si_signo: SIGCHLD,
                si_errno: 0,
                si_code: code,
                __pad0: 0,
                si_pid: pid.cast_signed(),
                si_uid: 0,
                si_status: status,
                si_utime: 0,
                si_stime: 0,
                __pad: [0; 96],
            };
            if !crate::privileged::syscall::api::write_struct_to_user(infop, &si) {
                return Err(Errno::Efault);
            }
        }
        Ok(0)
    };

    match wait_reap(target, non_blocking, keep_zombie, report) {
        WaitOutcome::Reaped(info) => {
            emit(infop, CLD_EXITED, info.pid, info.exit_code.cast_signed())
        }
        WaitOutcome::Stopped { pid, signal } => emit(infop, CLD_STOPPED, pid, i32::from(signal)),
        // Linux 对 continued 事件的 si_status 固定为 SIGCONT.
        WaitOutcome::Continued { pid } => emit(infop, CLD_CONTINUED, pid, SIGCONT_NUM),
        // WNOHANG: 子进程尚未退出
        WaitOutcome::Running => Ok(0),
        WaitOutcome::NoChild => Err(Errno::Echild),
    }
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait4_option_bits_match_linux() {
        // Linux x86_64: WNOHANG=1, WUNTRACED=2, WCONTINUED=8
        assert_eq!(WNOHANG | WUNTRACED | WCONTINUED, 0xB);
    }

    #[test]
    fn waitid_option_bits_match_linux() {
        // Linux: WEXITED=4, WSTOPPED=2, WCONTINUED=8, WNOHANG=1, WNOWAIT=0x0100_0000
        assert_eq!(WEXITED, 4);
        assert_eq!(WSTOPPED, 2);
        assert_eq!(WNOHANG, 1);
        assert_eq!(WNOWAIT, 0x0100_0000);
    }

    #[test]
    fn wait4_rejects_invalid_pid_and_options() {
        // pid 超出 [-32768, 32767] → EINVAL
        assert!(matches!(wait4_syscall(0x8000, 0, 0), Err(Errno::Einval)));
        assert!(matches!(wait4_syscall(-0x8001, 0, 0), Err(Errno::Einval)));
        // options 含非法位 → EINVAL
        assert!(matches!(wait4_syscall(-1, 0, 0x10), Err(Errno::Einval)));
    }

    #[test]
    fn waitid_rejects_invalid_options_and_idtype() {
        // 未指定等待类别 → EINVAL
        assert!(matches!(
            waitid_syscall(P_ALL, 0, 0, WNOHANG),
            Err(Errno::Einval)
        ));
        // 含 WSTOPPED: 作业控制事件已支持, 由"无匹配子进程"给出 ECHILD
        // (旧实现无状态跟踪时在这里返 EINVAL).
        assert!(matches!(
            waitid_syscall(P_ALL, 0, 0, WSTOPPED),
            Err(Errno::Echild)
        ));
        // idtype 非法 → EINVAL
        assert!(matches!(
            waitid_syscall(99, 0, 0, WEXITED),
            Err(Errno::Einval)
        ));
        // P_PID 下 id == 0 → EINVAL
        assert!(matches!(
            waitid_syscall(P_PID, 0, 0, WEXITED),
            Err(Errno::Einval)
        ));
    }
}
