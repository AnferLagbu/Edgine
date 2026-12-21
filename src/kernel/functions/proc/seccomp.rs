#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有机制状态访问经 privileged 安全 API.
//! Seccomp / prctl — functions 侧 syscall 策略入口
//!
//! ## 分层
//!
//! 机制留在 privileged (`privileged/proc/seccomp.rs`):
//!   - `SeccompState` 挂 Process 机制状态 (`mode/filters/no_new_privs`)
//!   - `seccomp_check` 被 privileged 分发前置消费 (每 syscall 过滤检查)
//!   - `SeccompFilter/SeccompRule/SeccompAction/SeccompMode` 机制类型
//!   - `MAX_FILTERS/DEFAULT_ACTION` 机制常量 (与 `seccomp_check` 共用权威)
//!
//! 本文件实现 syscall 策略: 参数校验 + 特权判定 + 委托机制状态变更.
//!
//! ## `SECCOMP_SET_MODE_FILTER` ABI (P-09.3)
//!
//! `SECCOMP_SET_MODE_FILTER` 与 `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, ...)`
//! 从用户空间读取 `struct sock_fprog` 与 `struct sock_filter` 数组, 由
//! [`compile_filter`] 编译成机制侧 `SeccompFilter`. 接受的是 seccomp 常用的
//! **syscall 分派子集** (fail-closed, 其余形状一律 `EINVAL`):
//!
//! - `LD W ABS` 载入 `seccomp_data.nr` (偏移 0)、`arch` (偏移 4) 或
//!   `args[i]` (偏移 `16 + 8*i`);
//! - `JMP JEQ K` 对 `nr` 分派 (`JGT`/`JGE`/`JSET` 作用在 `nr` 上不可表达);
//! - `arch` 分支按编译期 `AUDIT_ARCH` 常量折叠, 不匹配侧视为不可达;
//! - `ALU AND K` + `JMP JEQ K` 编译成掩码比较; `JMP JSET K` 编译成
//!   `(arg & K) != 0` / `(arg & K) == 0`;
//! - `RET K` 解析为 `SeccompAction`, 未知 action 一律 `EINVAL`.
//!
//! **不搬机制**: `seccomp_check` 仍在 privileged 求值, 本文件只产出
//! `SeccompFilter` 数据. 安装后每 syscall 的过滤路径不新增堆分配
//! (`seccomp_check` 只做线性扫描).
//!
//! ## DECISION-J 归属反转记录 (2026-09-13)
//!
//! 原定义 (T1-5 于 2026-06-16 自 privileged 迁入) 按统一判据迁回 privileged —
//! `SeccompState` 是 Process 机制字段。T2 批 2 再将 syscall 策略入口迁回
//! functions, 机制字段仍归 privileged。

pub use crate::privileged::proc::seccomp::{
    ArgComparator, CmpOp, DEFAULT_ACTION, MAX_FILTERS, SeccompAction, SeccompFilter, SeccompMode,
    SeccompRule, SeccompState, add_rule, seccomp_check,
};

use crate::privileged::proc::process_get_current_pid;
use crate::privileged::proc::{
    process_get_current_dumpable, process_get_current_pdeathsig, process_get_current_subreaper,
    process_get_current_timerslack, process_set_current_dumpable, process_set_current_pdeathsig,
    process_set_current_subreaper, process_set_current_timerslack, process_with,
};
use crate::privileged::syscall::Errno;
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

/// seccomp(operation, flags, args) 策略 — 设置 seccomp 过滤模式
///
/// T2 批 2 自 privileged 回退层迁移. 机制状态变更 (mode/filters) 经
/// `process_with` + `SeccompState` 安全 API 委托, functions 0 unsafe.
#[must_use]
pub fn seccomp_syscall(operation: u32, flags: u32, args_ptr: u64) -> i64 {
    let pid = process_get_current_pid();

    match operation {
        // SECCOMP_SET_MODE_STRICT — 仅允许白名单 syscall
        0 => match process_with(pid, |p| {
            let mode = p.seccomp.get_mode();
            if mode != SeccompMode::Disabled {
                return Err(Errno::Einval);
            }
            p.seccomp
                .mode
                .store(SeccompMode::Strict as u8, Ordering::Release);
            Ok(())
        }) {
            Some(Ok(())) => 0,
            Some(Err(e)) => e.as_ret(),
            None => Errno::Esrch.as_ret(),
        },
        // SECCOMP_SET_MODE_FILTER — 解析用户 cBPF 程序并追加过滤器
        1 => {
            // 仅支持 flags = 0; TSYNC/LOG/NEW_LISTENER 未实装, 明确拒绝.
            if flags != 0 {
                return Errno::Einval.as_ret();
            }

            // Linux 语义: 未置 no_new_privs 的非 init 进程不得安装过滤器.
            let has_priv = process_with(pid, |p| p.seccomp.is_no_new_privs()).unwrap_or(false);
            if !has_priv && pid != 1 {
                return Errno::Eacces.as_ret();
            }

            // 用户内存拷贝与编译发生在进程锁之外, 不持 PROCESS_TABLE 访问用户页.
            let filter =
                match read_filter_from_user(args_ptr).and_then(|insns| compile_filter(&insns)) {
                    Ok(filter) => filter,
                    Err(e) => return e.as_ret(),
                };

            match process_with(pid, |p| p.seccomp.install_filter(filter)) {
                Some(Ok(())) => 0,
                Some(Err(e)) => e.as_ret(),
                None => Errno::Esrch.as_ret(),
            }
        }
        _ => Errno::Einval.as_ret(),
    }
}

// ============================================================================
// SECCOMP_SET_MODE_FILTER — cBPF 过滤器 ABI
// ============================================================================

/// `struct sock_fprog` (Linux ABI): 指令条数 + 用户态指令数组指针.
///
/// x86_64 / aarch64 下 `filter` 指针按 8 字节对齐, 因此 `len` 后跟 6 字节填充.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockFprog {
    /// 过滤指令条数.
    pub len: u16,
    /// 对齐填充.
    pub pad: [u8; 6],
    /// 用户态 `struct sock_filter` 数组地址.
    pub filter: u64,
}

/// `struct sock_filter` (Linux ABI): 一条经典 BPF 指令.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockFilter {
    /// 操作码.
    pub code: u16,
    /// 条件为真时相对下一条指令的跳转偏移.
    pub jt: u8,
    /// 条件为假时相对下一条指令的跳转偏移.
    pub jf: u8,
    /// 立即数 / 比较值 / 载入偏移.
    pub k: u32,
}

const _: () = assert!(core::mem::size_of::<SockFprog>() == 16);
const _: () = assert!(core::mem::size_of::<SockFilter>() == 8);

/// Linux `BPF_MAXINSNS`: 单次安装允许的指令条数上限.
pub const BPF_MAXINSNS: usize = 4096;
/// 单个过滤器允许编译出的规则条数上限.
pub const MAX_RULES: usize = 256;
/// 路径展开预算: 每条指令执行计一步, 防止分支型程序指数爆炸.
const PATH_BUDGET: usize = 65_536;
/// 同时存活的路径数上限: 限制派生分支占用的堆, 超限 fail-closed.
const MAX_PATHS: usize = 1024;
/// 单条路径允许累积的参数比较器上限 (6 个参数各自的比较链之和).
const MAX_PATH_COMPARATORS: usize = 16;

// cBPF 编码 (`linux/filter.h`).
const BPF_CLASS_MASK: u16 = 0x07;
const BPF_LD: u16 = 0x00;
const BPF_ALU: u16 = 0x04;
const BPF_JMP: u16 = 0x05;
const BPF_RET: u16 = 0x06;

const BPF_SIZE_MASK: u16 = 0x18;
const BPF_W: u16 = 0x00;

const BPF_MODE_MASK: u16 = 0xE0;
const BPF_ABS: u16 = 0x20;

const BPF_OP_MASK: u16 = 0xF0;
const BPF_JA: u16 = 0x00;
const BPF_JEQ: u16 = 0x10;
const BPF_JGT: u16 = 0x20;
const BPF_JGE: u16 = 0x30;
const BPF_JSET: u16 = 0x40;
const BPF_AND: u16 = 0x50;

const BPF_SRC_MASK: u16 = 0x08;
const BPF_K: u16 = 0x00;

/// `seccomp_data.nr` 在 `struct seccomp_data` 中的偏移.
const SECCOMP_DATA_NR: u32 = 0;
/// `seccomp_data.arch` 在 `struct seccomp_data` 中的偏移.
const SECCOMP_DATA_ARCH: u32 = 4;
/// `seccomp_data.args[0]` 的起始偏移.
const SECCOMP_DATA_ARGS: u32 = 16;

/// 编译期 `AUDIT_ARCH`: 与当前目标一致的分支才会被保留.
#[cfg(target_arch = "x86_64")]
const AUDIT_ARCH_CURRENT: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const AUDIT_ARCH_CURRENT: u32 = 0xC000_00B7;

/// cBPF 当前载入的字段.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Selector {
    /// 尚未载入任何字段.
    None,
    /// `seccomp_data.nr`.
    SyscallNr,
    /// `seccomp_data.arch`.
    Arch,
    /// `seccomp_data.args[i]`.
    Arg(u8),
    /// `seccomp_data.args[i] & mask`.
    MaskedArg(u8, u64),
}

/// 单条路径的符号执行状态.
#[derive(Clone)]
struct PathState {
    /// 下一条指令下标.
    pc: usize,
    /// 当前载入字段.
    selector: Selector,
    /// 已确定相等的 syscall 编号 (`None` 表示该路径未被 `nr` 约束).
    nr_eq: Option<u64>,
    /// 已确定不等的 syscall 编号 (用于不可达路径判定).
    nr_ne: Vec<u64>,
    /// 已累积的参数比较器.
    args: Vec<ArgComparator>,
}

impl PathState {
    /// 从程序入口开始的初始路径.
    fn start() -> Self {
        Self {
            pc: 0,
            selector: Selector::None,
            nr_eq: None,
            nr_ne: Vec::new(),
            args: Vec::new(),
        }
    }

    /// 派生一条跳到 `pc` 的路径, 可选追加一个参数比较器.
    fn branch(&self, pc: usize, cmp: Option<ArgComparator>) -> Self {
        let mut args = self.args.clone();
        if let Some(cmp) = cmp {
            args.push(cmp);
        }
        Self {
            pc,
            selector: self.selector,
            nr_eq: self.nr_eq,
            nr_ne: self.nr_ne.clone(),
            args,
        }
    }
}

/// 由 `LD ABS` 的偏移解析载入字段.
fn selector_from_offset(off: u32) -> Result<Selector, Errno> {
    match off {
        SECCOMP_DATA_NR => Ok(Selector::SyscallNr),
        SECCOMP_DATA_ARCH => Ok(Selector::Arch),
        SECCOMP_DATA_ARGS..=56 if (off - SECCOMP_DATA_ARGS).is_multiple_of(8) => {
            let index = u8::try_from((off - SECCOMP_DATA_ARGS) / 8).map_err(|_| Errno::Einval)?;
            Ok(Selector::Arg(index))
        }
        _ => Err(Errno::Einval),
    }
}

/// 计算相对跳转目标; 越界、回绕与原地跳转均拒绝.
fn jump_target(pc: usize, offset: usize, len: usize) -> Result<usize, Errno> {
    let Some(next) = pc.checked_add(1) else {
        return Err(Errno::Einval);
    };
    let Some(target) = next.checked_add(offset) else {
        return Err(Errno::Einval);
    };
    if target >= len || target <= pc {
        return Err(Errno::Einval);
    }
    Ok(target)
}

/// 为一条参数比较生成「真分支 / 假分支」两个比较器.
fn arg_comparators(
    index: u8,
    mask: Option<u64>,
    op: u16,
    value: u32,
) -> Result<(ArgComparator, ArgComparator), Errno> {
    let cmp = |op: CmpOp, value: u64, mask: u64| ArgComparator {
        index,
        op,
        value,
        mask,
    };
    let k = u64::from(value);

    let pair = match (op, mask) {
        (BPF_JEQ, None) => (cmp(CmpOp::Equal, k, 0), cmp(CmpOp::NotEqual, k, 0)),
        (BPF_JGT, None) => (cmp(CmpOp::GreaterThan, k, 0), cmp(CmpOp::LessEqual, k, 0)),
        (BPF_JGE, None) => (cmp(CmpOp::GreaterEqual, k, 0), cmp(CmpOp::LessThan, k, 0)),
        // JSET: 真分支 = (arg & k) != 0, 假分支 = (arg & k) == 0.
        (BPF_JSET, None) => (
            cmp(CmpOp::MaskedNotEqual, 0, k),
            cmp(CmpOp::MaskedEqual, 0, k),
        ),
        (BPF_JEQ, Some(mask)) => (
            cmp(CmpOp::MaskedEqual, k, mask),
            cmp(CmpOp::MaskedNotEqual, k, mask),
        ),
        _ => return Err(Errno::Einval),
    };
    Ok(pair)
}

/// 符号执行一步的结果.
enum Step {
    /// 继续执行当前路径的下一条指令.
    Continue,
    /// 当前路径结束: 已派生新路径, 或全部分支不可达.
    Dead,
    /// 到达 `RET`, 路径以该动作收口.
    Return(SeccompAction),
}

/// 执行当前路径的一条指令, 必要时把分支压栈.
fn step(
    state: &mut PathState,
    insns: &[SockFilter],
    stack: &mut Vec<PathState>,
    budget: &mut usize,
) -> Result<Step, Errno> {
    let Some(remaining) = budget.checked_sub(1) else {
        return Err(Errno::Einval);
    };
    *budget = remaining;

    let ins = *insns.get(state.pc).ok_or(Errno::Einval)?;

    match ins.code & BPF_CLASS_MASK {
        BPF_LD => {
            if ins.code & BPF_SIZE_MASK != BPF_W || ins.code & BPF_MODE_MASK != BPF_ABS {
                return Err(Errno::Einval);
            }
            state.selector = selector_from_offset(ins.k)?;
            state.pc = jump_target(state.pc, 0, insns.len())?;
            Ok(Step::Continue)
        }
        BPF_ALU => {
            if ins.code & BPF_OP_MASK != BPF_AND || ins.code & BPF_SRC_MASK != BPF_K {
                return Err(Errno::Einval);
            }
            state.selector = match state.selector {
                Selector::Arg(index) => Selector::MaskedArg(index, u64::from(ins.k)),
                _ => return Err(Errno::Einval),
            };
            state.pc = jump_target(state.pc, 0, insns.len())?;
            Ok(Step::Continue)
        }
        BPF_JMP => {
            let op = ins.code & BPF_OP_MASK;
            if op == BPF_JA {
                let offset = usize::try_from(ins.k).map_err(|_| Errno::Einval)?;
                state.pc = jump_target(state.pc, offset, insns.len())?;
                return Ok(Step::Continue);
            }
            if ins.code & BPF_SRC_MASK != BPF_K {
                return Err(Errno::Einval);
            }
            let pc_true = jump_target(state.pc, usize::from(ins.jt), insns.len())?;
            let pc_false = jump_target(state.pc, usize::from(ins.jf), insns.len())?;
            match state.selector {
                Selector::SyscallNr => fork_on_nr(state, op, ins.k, pc_true, pc_false, stack)?,
                Selector::Arch => {
                    if op != BPF_JEQ {
                        return Err(Errno::Einval);
                    }
                    // 编译期常量折叠: 不匹配侧整条路径不可达.
                    state.pc = if ins.k == AUDIT_ARCH_CURRENT {
                        pc_true
                    } else {
                        pc_false
                    };
                    return Ok(Step::Continue);
                }
                Selector::Arg(index) | Selector::MaskedArg(index, _) => {
                    fork_on_arg(state, index, op, ins.k, pc_true, pc_false, stack)?;
                }
                Selector::None => return Err(Errno::Einval),
            }
            Ok(Step::Dead)
        }
        BPF_RET => {
            if ins.code & BPF_SRC_MASK != BPF_K {
                return Err(Errno::Einval);
            }
            // 未知 SECCOMP_RET 动作 fail-closed: 拒绝整个过滤器而不是回落 ALLOW.
            let action = SeccompAction::from_linux(ins.k).ok_or(Errno::Einval)?;
            Ok(Step::Return(action))
        }
        _ => Err(Errno::Einval),
    }
}

/// `nr` 上的 `JEQ`: 派生真分支 (`nr == k`) 与假分支 (`nr != k`), 丢弃不可达侧.
fn fork_on_nr(
    state: &PathState,
    op: u16,
    value: u32,
    pc_true: usize,
    pc_false: usize,
    stack: &mut Vec<PathState>,
) -> Result<(), Errno> {
    if op != BPF_JEQ {
        return Err(Errno::Einval);
    }
    let value = u64::from(value);

    // 假分支: nr != value; 与既有 `nr == value` 矛盾则不可达.
    if state.nr_eq != Some(value) {
        let mut skipped = state.branch(pc_false, None);
        skipped.nr_ne.push(value);
        stack.push(skipped);
    }

    // 真分支: nr == value; 与既有 nr 约束矛盾则不可达.
    // 已知 `nr == v` 时再问 `nr == k`: v != k 的真分支不可达, v == k 则续走本路径.
    let take_true =
        state.nr_eq == Some(value) || (state.nr_eq.is_none() && !state.nr_ne.contains(&value));
    if take_true {
        let mut taken = state.branch(pc_true, None);
        taken.nr_eq = Some(value);
        stack.push(taken);
    }
    if stack.len() > MAX_PATHS {
        return Err(Errno::Einval);
    }
    Ok(())
}

/// 参数上的比较: 派生带比较器的真/假两条路径.
fn fork_on_arg(
    state: &PathState,
    index: u8,
    op: u16,
    value: u32,
    pc_true: usize,
    pc_false: usize,
    stack: &mut Vec<PathState>,
) -> Result<(), Errno> {
    let mask = match state.selector {
        Selector::MaskedArg(_, mask) => Some(mask),
        _ => None,
    };
    if state.args.len() >= MAX_PATH_COMPARATORS {
        return Err(Errno::Einval);
    }
    let (taken, skipped) = arg_comparators(index, mask, op, value)?;
    stack.push(state.branch(pc_false, Some(skipped)));
    stack.push(state.branch(pc_true, Some(taken)));
    if stack.len() > MAX_PATHS {
        return Err(Errno::Einval);
    }
    Ok(())
}

/// 把到达 `RET` 的路径归并为规则或默认动作.
fn finish_path(
    state: &PathState,
    action: SeccompAction,
    rules: &mut Vec<SeccompRule>,
    default_action: &mut Option<SeccompAction>,
) -> Result<(), Errno> {
    if let Some(nr) = state.nr_eq {
        if rules.len() >= MAX_RULES {
            return Err(Errno::Einval);
        }
        rules.push(SeccompRule {
            syscall_nr: nr,
            arg_comparators: state.args.clone(),
            action,
        });
        return Ok(());
    }

    // 默认路径必须是「未匹配任何规则的全部 syscall」, 不能带参数约束.
    if !state.args.is_empty() {
        return Err(Errno::Einval);
    }
    if let Some(prev) = *default_action {
        if prev != action {
            return Err(Errno::Einval);
        }
        return Ok(());
    }
    *default_action = Some(action);
    Ok(())
}

/// 从用户空间读取 `struct sock_fprog` 与指令数组.
///
/// 逐条 `read_struct_from_user`: 每条指令独立走一次用户页校验/翻译,
/// 安装期一次性开销, 换取内核侧零额外缓冲与最简边界.
fn read_filter_from_user(args_ptr: u64) -> Result<Vec<SockFilter>, Errno> {
    let mut fprog = SockFprog {
        len: 0,
        pad: [0; 6],
        filter: 0,
    };
    if !crate::privileged::syscall::api::read_struct_from_user(args_ptr, &mut fprog) {
        return Err(Errno::Efault);
    }

    let len = usize::from(fprog.len);
    if len == 0 || len > BPF_MAXINSNS {
        return Err(Errno::Einval);
    }
    if fprog.filter == 0 {
        return Err(Errno::Efault);
    }

    let mut insns = Vec::with_capacity(len);
    let mut addr = fprog.filter;
    for _ in 0..len {
        let mut ins = SockFilter {
            code: 0,
            jt: 0,
            jf: 0,
            k: 0,
        };
        if !crate::privileged::syscall::api::read_struct_from_user(addr, &mut ins) {
            return Err(Errno::Efault);
        }
        insns.push(ins);
        addr = addr
            .checked_add(core::mem::size_of::<SockFilter>() as u64)
            .ok_or(Errno::Efault)?;
    }
    Ok(insns)
}

/// 把用户传入的 cBPF 程序编译成机制侧 `SeccompFilter`.
///
/// # Errors
///
/// 指令条数为 0 或超过 [`BPF_MAXINSNS`]、程序落空/回绕/跳转越界、
/// 载入未支持字段、`nr` 上使用非 `JEQ` 比较、默认路径带参数约束、
/// 默认动作冲突、未知 `SECCOMP_RET` 动作、规则数超 [`MAX_RULES`] 时
/// 返回 `EINVAL`.
pub fn compile_filter(insns: &[SockFilter]) -> Result<SeccompFilter, Errno> {
    if insns.is_empty() || insns.len() > BPF_MAXINSNS {
        return Err(Errno::Einval);
    }

    let mut rules: Vec<SeccompRule> = Vec::new();
    let mut default_action: Option<SeccompAction> = None;
    let mut budget = PATH_BUDGET;
    let mut stack: Vec<PathState> = alloc::vec![PathState::start()];

    while let Some(mut state) = stack.pop() {
        loop {
            match step(&mut state, insns, &mut stack, &mut budget)? {
                Step::Continue => {}
                Step::Dead => break,
                Step::Return(action) => {
                    finish_path(&state, action, &mut rules, &mut default_action)?;
                    break;
                }
            }
        }
    }

    if rules.is_empty() && default_action.is_none() {
        return Err(Errno::Einval);
    }
    Ok(SeccompFilter::new(
        rules,
        default_action.unwrap_or(DEFAULT_ACTION),
    ))
}

// prctl option 常量 (Linux ABI)
const PR_SET_SECCOMP: i64 = 22;
const PR_GET_SECCOMP: i64 = 21;
const PR_SET_NO_NEW_PRIVS: i64 = 38;
const PR_GET_NO_NEW_PRIVS: i64 = 39;
const PR_SET_NAME: i64 = 15;
const PR_GET_NAME: i64 = 16;
const PR_SET_PDEATHSIG: i64 = 1;
const PR_GET_PDEATHSIG: i64 = 2;
const PR_GET_DUMPABLE: i64 = 3;
const PR_SET_DUMPABLE: i64 = 4;
const PR_SET_TIMERSLACK: i64 = 29;
const PR_GET_TIMERSLACK: i64 = 30;
const PR_SET_CHILD_SUBREAPER: i64 = 36;
const PR_GET_CHILD_SUBREAPER: i64 = 37;
const PR_GET_TID_ADDRESS: i64 = 40;

/// prctl(option, arg2, arg3, arg4, arg5) 策略
///
/// T2 批 2 自 privileged 回退层迁移. 实装 seccomp / `no_new_privs` /
/// 进程名 / pdeathsig / dumpable / subreaper / timerslack / `tid_address`，
/// 其余返回 ENOSYS. pdeathsig 在父线程组退出时按子组投递；subreaper 在
/// 孤儿重挂时选择最近存活祖先；dumpable=0 同时关闭 core 采集与同主体 /proc 访问。
#[must_use]
pub fn prctl_syscall(option: i64, arg2: u64, arg3: u64, _arg4: u64, _arg5: u64) -> i64 {
    let pid = process_get_current_pid();

    match option {
        PR_SET_SECCOMP => match arg2 {
            // SECCOMP_MODE_STRICT
            1 => seccomp_syscall(0, 0, 0),
            // SECCOMP_MODE_FILTER — arg3 是 struct sock_fprog 用户指针
            2 => seccomp_syscall(1, 0, arg3),
            _ => Errno::Einval.as_ret(),
        },
        PR_GET_SECCOMP => {
            let mode = process_with(pid, |p| p.seccomp.get_mode()).unwrap_or(SeccompMode::Disabled);
            mode as i64
        }
        PR_SET_NO_NEW_PRIVS => {
            if arg2 != 1 {
                return Errno::Einval.as_ret();
            }
            process_with(pid, |p| p.seccomp.set_no_new_privs()).unwrap_or(());
            0
        }
        PR_GET_NO_NEW_PRIVS => {
            process_with(pid, |p| i64::from(p.seccomp.is_no_new_privs())).unwrap_or(0)
        }
        PR_SET_NAME => {
            // 进程名 (comm 语义): 与装载 / execve 共用同一套 15 字节折叠规则，
            // 不把 NUL 写进 `Process::name`（PR_GET_NAME 的回写缓冲由本臂补齐）.
            let Ok(name) = crate::privileged::mm::copy_user::copy_string_from_user(arg2, 16) else {
                return Errno::Efault.as_ret();
            };
            let comm = crate::functions::proc::comm::sanitize_comm(&name);
            process_with(pid, |p| {
                *p.name.lock() = comm;
            })
            .unwrap_or(());
            0
        }
        PR_GET_NAME => {
            // 写回 16 字节 NUL 结尾缓冲区 (与内核 comm 一致)
            let name = process_with(pid, |p| p.name.lock().clone()).unwrap_or_default();
            let mut bytes = [0u8; 16];
            for (i, b) in name.as_bytes().iter().take(15).enumerate() {
                bytes[i] = *b;
            }
            if !crate::privileged::syscall::api::write_struct_to_user(arg2, &bytes) {
                return Errno::Efault.as_ret();
            }
            0
        }
        PR_SET_PDEATHSIG => {
            if arg2 > 63 {
                return Errno::Einval.as_ret();
            }
            let _ =
                process_set_current_pdeathsig(crate::functions::intcast::low_u32_from_u64(arg2));
            0
        }
        PR_GET_PDEATHSIG => {
            let sig = i32::try_from(process_get_current_pdeathsig()).unwrap_or(0);
            if !crate::privileged::syscall::api::write_struct_to_user(arg2, &sig) {
                return Errno::Efault.as_ret();
            }
            0
        }
        PR_SET_DUMPABLE => {
            if arg2 > 1 {
                return Errno::Einval.as_ret();
            }
            let _ = process_set_current_dumpable(crate::functions::intcast::low_u32_from_u64(arg2));
            0
        }
        PR_GET_DUMPABLE => i64::from(process_get_current_dumpable()),
        PR_SET_CHILD_SUBREAPER => {
            if arg2 > 1 {
                return Errno::Einval.as_ret();
            }
            let _ = process_set_current_subreaper(arg2 != 0);
            0
        }
        PR_GET_CHILD_SUBREAPER => {
            let v: i32 = i32::from(process_get_current_subreaper());
            if !crate::privileged::syscall::api::write_struct_to_user(arg2, &v) {
                return Errno::Efault.as_ret();
            }
            0
        }
        PR_SET_TIMERSLACK => {
            let _ = process_set_current_timerslack(arg2);
            0
        }
        PR_GET_TIMERSLACK => i64::try_from(process_get_current_timerslack()).unwrap_or(i64::MAX),
        PR_GET_TID_ADDRESS => {
            // SIMPLIFIED: 返回当前线程 clear_child_tid 槽位当前保存的用户地址值，
            // 而非内核变量自身的地址；影响面为依赖内核槽位地址语义的调试/运行时；
            // 触发条件 = 引入独立用户可见 TCB 槽位时改为返回槽位地址.
            let v = process_with(pid, |p| p.clear_child_tid.load(Ordering::Acquire)).unwrap_or(0);
            if !crate::privileged::syscall::api::write_u64_to_user(arg2, v) {
                return Errno::Efault.as_ret();
            }
            0
        }
        _ => Errno::Enosys.as_ret(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::proc::scheduler::Scheduler;
    use crate::privileged::proc::{PROCESS_TABLE, Process};
    // 测试只依赖 syscall 编号 ABI 本身: 直接取目标架构原生表, 不导入
    // privileged / functions 的 syscall 模块, 避免给 functions 边界加跨模块依赖.
    use alloc::boxed::Box;
    use edgine_abi::linux_syscall::{SYS_READ, SYS_WRITE};
    use edgine_abi::linux_syscall::{aarch64 as arm, x86_64 as x86};

    // ---- cBPF 指令构造助手 ----

    const RET_ALLOW: u32 = 0x7FFF_0000;
    const RET_KILL_THREAD: u32 = 0x0000_0000;

    const fn ld(k: u32) -> SockFilter {
        // 操作码: BPF_LD 类 + BPF_W 宽度 + BPF_ABS 寻址
        SockFilter {
            code: 0x20,
            jt: 0,
            jf: 0,
            k,
        }
    }
    const fn jeq(k: u32, jt: u8, jf: u8) -> SockFilter {
        SockFilter {
            code: 0x15,
            jt,
            jf,
            k,
        }
    }
    const fn jgt(k: u32, jt: u8, jf: u8) -> SockFilter {
        SockFilter {
            code: 0x25,
            jt,
            jf,
            k,
        }
    }
    const fn jset(k: u32, jt: u8, jf: u8) -> SockFilter {
        SockFilter {
            code: 0x45,
            jt,
            jf,
            k,
        }
    }
    const fn band(k: u32) -> SockFilter {
        // 操作码: BPF_ALU 类 + BPF_AND 运算 + BPF_K 立即数
        SockFilter {
            code: 0x54,
            jt: 0,
            jf: 0,
            k,
        }
    }
    const fn ret(k: u32) -> SockFilter {
        // BPF_RET | BPF_K
        SockFilter {
            code: 0x06,
            jt: 0,
            jf: 0,
            k,
        }
    }
    fn ret_errno(e: Errno) -> SockFilter {
        ret(0x0005_0000 | (e as u32))
    }

    /// 构造 `sock_fprog`, 指向同一栈帧里的指令数组.
    fn fprog(insns: &[SockFilter]) -> SockFprog {
        SockFprog {
            len: insns.len() as u16,
            pad: [0; 6],
            filter: insns.as_ptr() as u64,
        }
    }

    /// 取 `sock_fprog` 的栈地址 —— 调用方必须让值活过 syscall 调用.
    fn addr_of(fprog: &SockFprog) -> u64 {
        fprog as *const SockFprog as u64
    }

    // ---- 编译期: 正控制 ----

    #[test]
    fn test_compile_filter_ret_only_is_default_action() {
        let filter = compile_filter(&[ret(RET_ALLOW)]).expect("单 RET ALLOW 必须可编译");
        assert!(filter.rules.is_empty(), "无规则");
        assert_eq!(
            filter.default_action,
            SeccompAction::Allow,
            "默认动作为 ALLOW"
        );
    }

    #[test]
    fn test_compile_filter_nr_dispatch() {
        // 0 LD nr; 1 JEQ read -> 2 : 3; 2 RET ALLOW; 3 RET ERRNO(EPERM)
        let prog = [
            ld(0),
            jeq(SYS_READ as u32, 0, 1),
            ret(RET_ALLOW),
            ret_errno(Errno::Eperm),
        ];
        let filter = compile_filter(&prog).expect("nr 分派必须可编译");
        assert_eq!(filter.rules.len(), 1, "一条规则");
        assert_eq!(filter.rules[0].syscall_nr, SYS_READ, "命中的是 read");
        assert!(filter.rules[0].arg_comparators.is_empty(), "无参数比较");
        assert_eq!(filter.rules[0].action, SeccompAction::Allow, "read 放行");
        assert_eq!(
            filter.default_action,
            SeccompAction::Errno(Errno::Eperm as u32),
            "其余 syscall 返回 EPERM"
        );
    }

    #[test]
    fn test_compile_filter_arg_comparators() {
        // 0 LD nr; 1 JEQ 5 -> 2 : 6; 2 LD arg0; 3 JEQ 9 -> 4 : 5;
        // 4 RET ALLOW; 5 RET ERRNO(EACCES); 6 RET ERRNO(EPERM)
        let prog = [
            ld(0),
            jeq(5, 0, 4),
            ld(16),
            jeq(9, 0, 1),
            ret(RET_ALLOW),
            ret_errno(Errno::Eacces),
            ret_errno(Errno::Eperm),
        ];
        let filter = compile_filter(&prog).expect("参数比较必须可编译");
        assert_eq!(filter.rules.len(), 2, "同一个 nr 的两条互斥规则");

        let taken = &filter.rules[0];
        assert_eq!(taken.syscall_nr, 5);
        assert_eq!(taken.arg_comparators.len(), 1);
        assert_eq!(taken.arg_comparators[0].index, 0);
        assert_eq!(taken.arg_comparators[0].op, CmpOp::Equal);
        assert_eq!(taken.arg_comparators[0].value, 9);
        assert_eq!(taken.action, SeccompAction::Allow);

        let skipped = &filter.rules[1];
        assert_eq!(skipped.arg_comparators[0].op, CmpOp::NotEqual, "假分支取反");
        assert_eq!(skipped.action, SeccompAction::Errno(Errno::Eacces as u32));

        // 求值闭环: 规则在真实参数上必须互斥且可区分.
        let mut args = [0u64; 6];
        args[0] = 9;
        assert_eq!(filter.check(5, &args), SeccompAction::Allow);
        args[0] = 8;
        assert_eq!(
            filter.check(5, &args),
            SeccompAction::Errno(Errno::Eacces as u32)
        );
        assert_eq!(
            filter.check(6, &args),
            SeccompAction::Errno(Errno::Eperm as u32)
        );
    }

    #[test]
    fn test_compile_filter_masked_jeq() {
        // 0 LD nr; 1 JEQ 5 -> 2 : 7; 2 LD arg0; 3 AND 0x80; 4 JEQ 0x80 -> 5 : 6;
        // 5 RET ALLOW; 6 RET ERRNO(EACCES); 7 RET ERRNO(EPERM)
        let prog = [
            ld(0),
            jeq(5, 0, 5),
            ld(16),
            band(0x80),
            jeq(0x80, 0, 1),
            ret(RET_ALLOW),
            ret_errno(Errno::Eacces),
            ret_errno(Errno::Eperm),
        ];
        let filter = compile_filter(&prog).expect("掩码比较必须可编译");
        assert_eq!(filter.rules.len(), 2);
        assert_eq!(filter.rules[0].arg_comparators[0].op, CmpOp::MaskedEqual);
        assert_eq!(filter.rules[0].arg_comparators[0].mask, 0x80);
        assert_eq!(filter.rules[0].arg_comparators[0].value, 0x80);
        assert_eq!(
            filter.rules[1].arg_comparators[0].op,
            CmpOp::MaskedNotEqual,
            "假分支是掩码取反"
        );

        let mut args = [0u64; 6];
        args[0] = 0x80;
        assert_eq!(filter.check(5, &args), SeccompAction::Allow);
        args[0] = 0x81; // 0x81 & 0x80 == 0x80
        assert_eq!(filter.check(5, &args), SeccompAction::Allow);
        args[0] = 0x01;
        assert_eq!(
            filter.check(5, &args),
            SeccompAction::Errno(Errno::Eacces as u32)
        );
    }

    #[test]
    fn test_compile_filter_jset() {
        // 0 LD nr; 1 JEQ 5 -> 2 : 6; 2 LD arg0; 3 JSET 0x80 -> 4 : 5;
        // 4 RET ALLOW; 5 RET ERRNO(EACCES); 6 RET ERRNO(EPERM)
        let prog = [
            ld(0),
            jeq(5, 0, 4),
            ld(16),
            jset(0x80, 0, 1),
            ret(RET_ALLOW),
            ret_errno(Errno::Eacces),
            ret_errno(Errno::Eperm),
        ];
        let filter = compile_filter(&prog).expect("JSET 必须可编译");
        assert_eq!(filter.rules.len(), 2);
        assert_eq!(filter.rules[0].arg_comparators[0].op, CmpOp::MaskedNotEqual);
        assert_eq!(filter.rules[0].arg_comparators[0].mask, 0x80);
        assert_eq!(filter.rules[0].arg_comparators[0].value, 0);
        assert_eq!(filter.rules[1].arg_comparators[0].op, CmpOp::MaskedEqual);

        let mut args = [0u64; 6];
        args[0] = 0x80;
        assert_eq!(filter.check(5, &args), SeccompAction::Allow);
        args[0] = 0x7F;
        assert_eq!(
            filter.check(5, &args),
            SeccompAction::Errno(Errno::Eacces as u32)
        );
    }

    #[test]
    fn test_compile_filter_arch_folded() {
        // 0 LD arch; 1 JEQ AUDIT_ARCH -> 2 : 5; 2 LD nr; 3 JEQ 5 -> 4 : 5;
        // 4 放行; 5 返回 EPERM
        let prog = [
            ld(4),
            jeq(AUDIT_ARCH_CURRENT, 0, 3),
            ld(0),
            jeq(5, 0, 1),
            ret(RET_ALLOW),
            ret_errno(Errno::Eperm),
        ];
        let filter = compile_filter(&prog).expect("arch 折叠必须可编译");
        assert_eq!(filter.rules.len(), 1, "arch 匹配侧保留唯一规则");
        assert_eq!(filter.rules[0].syscall_nr, 5);
        assert_eq!(
            filter.default_action,
            SeccompAction::Errno(Errno::Eperm as u32),
            "arch 不匹配路径折叠掉, 默认动作仍来自 nr 假分支"
        );

        // 编给另一个架构的过滤器: 匹配侧整条不可达, 只剩假分支的默认动作.
        let foreign = [
            ld(4),
            jeq(0x4000_0003, 0, 3), // AUDIT_ARCH_I386, 与当前目标不一致
            ld(0),
            jeq(5, 0, 1),
            ret(RET_ALLOW),
            ret_errno(Errno::Eperm),
        ];
        let folded = compile_filter(&foreign).expect("异架构过滤器仍应可编译");
        assert!(folded.rules.is_empty(), "匹配侧不可达, 无规则");
        assert_eq!(
            folded.default_action,
            SeccompAction::Errno(Errno::Eperm as u32)
        );
    }

    // ---- 编译期: 负控制 ----

    #[test]
    fn test_compile_filter_rejects_empty_and_degenerate() {
        assert!(compile_filter(&[]).is_err(), "空程序必须 EINVAL");
        assert!(
            compile_filter(&[ld(0)]).is_err(),
            "落空到程序末尾必须 EINVAL"
        );
        assert!(
            compile_filter(&[jeq(5, 0, 0), ret(RET_ALLOW)]).is_err(),
            "未载入就比较必须 EINVAL"
        );
        assert!(
            compile_filter(&[ld(0), ret(0x1234_0000)]).is_err(),
            "未知 SECCOMP_RET 动作必须 EINVAL"
        );
        assert!(
            compile_filter(&[ld(8), ret(RET_ALLOW)]).is_err(),
            "未支持的 seccomp_data 偏移必须 EINVAL"
        );
        assert!(
            compile_filter(&[ld(0), band(0x7), ret(RET_ALLOW)]).is_err(),
            "ALU 只能作用在已载入参数上"
        );
        assert!(
            compile_filter(&[ld(0), jgt(5, 0, 0), ret(RET_ALLOW)]).is_err(),
            "nr 上只接受 JEQ"
        );
        assert!(
            compile_filter(&[ld(0), jeq(5, 250, 0), ret(RET_ALLOW)]).is_err(),
            "跳转越界必须 EINVAL"
        );
        // 条件跳转的源必须是立即数 (BPF_X 不支持).
        let jeqx = SockFilter {
            code: 0x1D,
            jt: 0,
            jf: 0,
            k: 0,
        };
        assert!(
            compile_filter(&[ld(0), jeqx, ret(RET_ALLOW)]).is_err(),
            "BPF_X 条件跳转必须 EINVAL"
        );
    }

    #[test]
    fn test_compile_filter_rule_budget() {
        // 256 条规则恰好到上限; 第 257 条必须 EINVAL.
        let build = |rules: u32| {
            let mut prog = alloc::vec![ld(0)];
            for nr in 0..rules {
                prog.push(jeq(nr, 0, 1));
                prog.push(ret(RET_ALLOW));
            }
            prog.push(ret(RET_KILL_THREAD));
            prog
        };
        let at_limit = compile_filter(&build(MAX_RULES as u32)).expect("上限内必须可编译");
        assert_eq!(at_limit.rules.len(), MAX_RULES);
        assert!(
            compile_filter(&build(MAX_RULES as u32 + 1)).is_err(),
            "超限必须 EINVAL"
        );

        // 指令条数上限 (BPF_MAXINSNS).
        let too_long = alloc::vec![ret(RET_ALLOW); BPF_MAXINSNS + 1];
        assert!(
            compile_filter(&too_long).is_err(),
            "超 BPF_MAXINSNS 必须 EINVAL"
        );
    }

    #[test]
    fn test_compile_filter_rejects_path_explosion() {
        // nr==5 之内 11 层两侧参数分支 = 2^11 条路径; 每条路径本身合法 (以 RET 收口),
        // 必须被规则/路径上限挡住, 而不是撑爆安装期堆.
        let mut prog = alloc::vec![ld(0), jeq(5, 0, 22)];
        for _ in 0..11 {
            prog.push(ld(16));
            prog.push(jeq(1, 0, 0));
        }
        prog.push(ret(RET_ALLOW));
        prog.push(ret(RET_KILL_THREAD));
        assert!(compile_filter(&prog).is_err(), "路径爆炸必须 EINVAL");
    }

    #[test]
    fn test_compile_filter_nr_conflict_branch_unreachable() {
        // 0 LD nr; 1 JEQ 5 -> 2 : 6; 2 LD nr; 3 JEQ 7 -> 4 : 7;
        // 4 RET ALLOW; 6 RET ERRNO(EPERM); 7 RET ERRNO(EACCES)
        let prog = [
            ld(0),
            jeq(5, 0, 4),
            ld(0),
            jeq(7, 0, 3),
            ret(RET_ALLOW),
            ret(RET_ALLOW),
            ret_errno(Errno::Eperm),
            ret_errno(Errno::Eacces),
        ];
        let filter = compile_filter(&prog).expect("nr 冲突分支必须被裁掉");
        assert!(
            filter.rules.iter().all(|r| r.syscall_nr == 5),
            "已知 nr==5 时 nr==7 的真分支不得产出规则"
        );
        assert_eq!(filter.rules.len(), 1, "只剩 nr==5 的假分支规则");
        assert_eq!(
            filter.rules[0].action,
            SeccompAction::Errno(Errno::Eacces as u32)
        );
    }

    // ---- 端到端: 用户内存读数 + 安装 + 检查 ----

    /// 当前调度进程的恢复守卫.
    struct CurrentGuard(Option<u32>);

    impl CurrentGuard {
        fn set(pid: u32) -> Self {
            let prev = Scheduler::current();
            Scheduler::set_current(pid);
            Self(prev)
        }
    }

    impl Drop for CurrentGuard {
        fn drop(&mut self) {
            Scheduler::set_current(self.0.unwrap_or(0));
        }
    }

    /// 测试进程句柄: 真实 `Process::new` 插入全局表, Drop 时回收.
    struct TestProc(u32);

    impl TestProc {
        fn new(name: &str) -> Self {
            let pid = PROCESS_TABLE.allocate_pid().expect("allocate_pid 失败");
            let proc = Box::new(Process::new(pid, name, None));
            assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "插入失败");
            Self(pid)
        }
    }

    impl Drop for TestProc {
        fn drop(&mut self) {
            PROCESS_TABLE.remove_and_free(self.0);
        }
    }

    #[test]
    fn test_seccomp_filter_install_requires_no_new_privs() {
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let proc = TestProc::new("seccomp-filter-nnp");
        let _cur = CurrentGuard::set(proc.0);

        // 拒绝 write, 其余放行.
        let prog = [
            ld(0),
            jeq(SYS_WRITE as u32, 0, 1),
            ret_errno(Errno::Eperm),
            ret(RET_ALLOW),
        ];
        let fp = fprog(&prog);
        let install = |fp: &SockFprog| seccomp_syscall(1, 0, addr_of(fp));

        assert_eq!(
            install(&fp),
            Errno::Eacces.as_ret(),
            "未置 no_new_privs 时安装过滤器必须 EACCES"
        );
        assert_eq!(seccomp_check(SYS_WRITE, &[0; 6]), None, "未安装时不过滤");

        assert_eq!(prctl_syscall(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);
        assert_eq!(prctl_syscall(PR_GET_NO_NEW_PRIVS, 0, 0, 0, 0), 1);

        assert_eq!(install(&fp), 0, "置位后必须安装成功");
        assert_eq!(
            seccomp_check(SYS_WRITE, &[0; 6]),
            Some(-(Errno::Eperm as i64)),
            "write 必须被过滤器拦下"
        );
        assert_eq!(seccomp_check(SYS_READ, &[0; 6]), None, "read 必须放行");

        // 非法 flags 必须拒绝.
        assert_eq!(seccomp_syscall(1, 1, addr_of(&fp)), Errno::Einval.as_ret());
        // 非法指针必须 EFAULT.
        assert_eq!(seccomp_syscall(1, 0, 0), Errno::Efault.as_ret());
    }

    #[test]
    fn test_seccomp_filter_no_new_privs_gate_for_non_init() {
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let proc = TestProc::new("seccomp-filter-gate");
        let _cur = CurrentGuard::set(proc.0);

        let prog = [ret(RET_ALLOW)];
        let fp = fprog(&prog);
        // 测试进程 pid != 1: 未置 no_new_privs 就必须被门槛挡住.
        assert_eq!(
            seccomp_syscall(1, 0, addr_of(&fp)),
            Errno::Eacces.as_ret(),
            "非 init 进程缺 no_new_privs 必须 EACCES"
        );
    }

    #[test]
    fn test_seccomp_filter_stack_limit_returns_enomem() {
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let proc = TestProc::new("seccomp-filter-limit");
        let _cur = CurrentGuard::set(proc.0);
        assert_eq!(prctl_syscall(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);

        let prog = [ret(RET_ALLOW)];
        let fp = fprog(&prog);
        for i in 0..MAX_FILTERS {
            assert_eq!(
                seccomp_syscall(1, 0, addr_of(&fp)),
                0,
                "第 {} 个过滤器必须安装成功",
                i + 1
            );
        }
        assert_eq!(
            seccomp_syscall(1, 0, addr_of(&fp)),
            Errno::Enomem.as_ret(),
            "超过 MAX_FILTERS 必须 ENOMEM"
        );
    }

    #[test]
    fn test_prctl_set_seccomp_mode_filter_transfers_fprog() {
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let proc = TestProc::new("seccomp-prctl-filter");
        let _cur = CurrentGuard::set(proc.0);
        assert_eq!(prctl_syscall(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);

        let prog = [
            ld(0),
            jeq(SYS_WRITE as u32, 0, 1),
            ret_errno(Errno::Eperm),
            ret(RET_ALLOW),
        ];
        let fp = fprog(&prog);
        assert_eq!(
            prctl_syscall(PR_SET_SECCOMP, 2, addr_of(&fp), 0, 0),
            0,
            "PR_SET_SECCOMP/FILTER 必须把 arg3 的 fprog 交给 seccomp 安装"
        );
        assert_eq!(
            seccomp_check(SYS_WRITE, &[0; 6]),
            Some(-(Errno::Eperm as i64))
        );
        assert_eq!(
            prctl_syscall(PR_GET_SECCOMP, 0, 0, 0, 0),
            SeccompMode::Filter as i64
        );
    }

    #[test]
    fn test_seccomp_strict_rejects_filter_install() {
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let proc = TestProc::new("seccomp-strict-filter");
        let _cur = CurrentGuard::set(proc.0);
        // 先过 no_new_privs 门槛, 才能把失败原因收敛到「STRICT 不可叠加」.
        assert_eq!(prctl_syscall(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0), 0);

        assert_eq!(seccomp_syscall(0, 0, 0), 0, "STRICT 模式安装成功");
        let prog = [ret(RET_ALLOW)];
        let fp = fprog(&prog);
        assert_eq!(
            seccomp_syscall(1, 0, addr_of(&fp)),
            Errno::Einval.as_ret(),
            "STRICT 下不得再装过滤器"
        );
        assert_eq!(
            seccomp_syscall(0, 0, 0),
            Errno::Einval.as_ret(),
            "不得重复切 STRICT"
        );
        assert_eq!(
            prctl_syscall(PR_GET_SECCOMP, 0, 0, 0, 0),
            SeccompMode::Strict as i64
        );
    }

    #[test]
    fn test_seccomp_dispatcher_operation_unknown_returns_einval() {
        let _lock = crate::functions::fs::FS_GLOBAL_TEST_LOCK.lock();
        let proc = TestProc::new("seccomp-bad-op");
        let _cur = CurrentGuard::set(proc.0);
        assert_eq!(seccomp_syscall(2, 0, 0), Errno::Einval.as_ret());
    }

    #[test]
    fn test_seccomp_filter_matches_aarch64_native_nr_without_x86_confusion() {
        // 以 aarch64 原生 write=64 / rt_sigreturn=139 编译规则: 必须命中本架构号,
        // 不得命中 x86_64 同名 syscall 号 (1 / 15), 证明规则求值按原生号精确匹配.
        let prog = [
            ld(0),
            jeq(arm::SYS_WRITE as u32, 0, 1),
            ret_errno(Errno::Eperm),
            ret(RET_ALLOW),
        ];
        let filter = compile_filter(&prog).expect("aarch64 原生号规则必须可编译");
        assert_eq!(
            filter.check(arm::SYS_WRITE, &[0; 6]),
            SeccompAction::Errno(Errno::Eperm as u32),
            "aarch64 原生 write 必须命中"
        );
        assert_eq!(
            filter.check(x86::SYS_WRITE, &[0; 6]),
            SeccompAction::Allow,
            "x86_64 同语义但不同号的 write 不得被误判命中"
        );
        let sigreturn = SeccompFilter::new(
            alloc::vec![SeccompRule {
                syscall_nr: arm::SYS_RT_SIGRETURN,
                arg_comparators: alloc::vec![],
                action: SeccompAction::KillThread,
            }],
            SeccompAction::Allow,
        );
        assert_eq!(
            sigreturn.check(arm::SYS_RT_SIGRETURN, &[0; 6]),
            SeccompAction::KillThread,
            "aarch64 rt_sigreturn=139 必须命中"
        );
        assert_eq!(
            sigreturn.check(x86::SYS_RT_SIGRETURN, &[0; 6]),
            SeccompAction::Allow,
            "x86_64 rt_sigreturn=15 不得命中"
        );
    }

    #[test]
    fn test_seccomp_filter_multiple_filters_take_strictest() {
        let state = SeccompState::new();
        // 第一个过滤器: write -> ALLOW, 其它 -> KILL_PROCESS.
        let allow_write = SeccompFilter::new(
            alloc::vec![SeccompRule {
                syscall_nr: SYS_WRITE,
                arg_comparators: alloc::vec![],
                action: SeccompAction::Allow,
            }],
            SeccompAction::KillProcess,
        );
        // 第二个过滤器: 所有 syscall -> ERRNO(EACCES).
        let deny_all =
            SeccompFilter::new(alloc::vec![], SeccompAction::Errno(Errno::Eacces as u32));
        state.install_filter(allow_write).expect("第一个过滤器");
        state.install_filter(deny_all).expect("第二个过滤器");

        // 叠加语义: 取最严动作, 与安装顺序无关.
        let rank = |a: SeccompAction| (a.to_linux() & 0xFFFF_0000).cast_signed();
        let merged = |nr: u64| {
            let filters = state.filters.lock();
            let mut result = DEFAULT_ACTION;
            for filter in filters.iter() {
                let candidate = filter.check(nr, &[0; 6]);
                if rank(candidate) < rank(result) {
                    result = candidate;
                }
            }
            result
        };
        assert_eq!(
            merged(SYS_READ),
            SeccompAction::KillProcess,
            "KILL_PROCESS 比 ERRNO 更严格"
        );
        assert_eq!(
            merged(SYS_WRITE),
            SeccompAction::Errno(Errno::Eacces as u32),
            "ALLOW 遇 ERRNO 取更严的 ERRNO"
        );
    }
}
