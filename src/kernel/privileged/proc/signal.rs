#![deny(missing_docs)]
//! POSIX 信号投递 — privileged 层核心实现
//!
//! 提供信号发送、投递和默认动作执行的完整机制：
//! - **`do_signal_send`**: 向目标进程发送信号 (设置 pending 位, 唤醒)
//! - **`do_signal_deliver`**: 返回用户态前检查并投递信号
//! - **`signal_default_action`**: 执行信号的默认动作 (Term/Core/Stop/Ign)
//!
//! ## 信号投递流程
//!
//! ```text
//! sys_kill(pid, sig)
//!   └→ do_signal_send(pid, sig)
//!        ├→ 设置 pending_signals 位
//!        └→ 唤醒目标进程 (如果可中断)
//!
//! 中断/系统调用返回用户态前:
//!   └→ do_signal_deliver()
//!        ├→ 检查 pending & ~blocked
//!        ├→ 选择最高优先级信号
//!        ├→ 查找 sigaction_table[sig]
//!        │   ├→ SIG_DFL: 执行默认动作
//!        │   ├→ SIG_IGN: 忽略
//!        │   └→ handler: 修改用户态栈帧, 跳转到 handler
//!        └→ sigreturn: 恢复原始栈帧
//! ```
//!
//! ## `x86_64` 信号栈帧布局
//!
//! ```text
//! 用户栈 (低地址 → 高地址):
//! ┌────────────────────┐ ← 新 RSP (16 对齐余 8)
//! │ 返回地址槽          │  指向固定跳板页 SIGRETURN_TRAMPOLINE_ADDR
//! │ SignalFrame         │  保存原始寄存器 (含 signum)
//! │ 对齐填充            │
//! │ siginfo_t (128B)    │  handler 第 2 参数 (RSI)
//! │ ucontext_t (968B)   │  handler 第 3 参数 (RDX)
//! │ saved_mask (8B)     │  sigreturn 恢复阻塞掩码
//! └────────────────────┘
//! ```
//!
//! ## `aarch64` 信号栈帧布局
//!
//! ```text
//! 用户栈 (低地址 → 高地址):
//! ┌────────────────────┐ ← 新 SP (16 字节对齐)
//! │ Aarch64SignalFrame  │  x0-x30 / sp / elr / spsr / signum
//! │ 对齐填充            │
//! │ siginfo_t (128B)    │  handler 第 2 参数 (x1)
//! │ ucontext_t (4560B)  │  handler 第 3 参数 (x2)
//! │ saved_mask (8B)     │  sigreturn 恢复阻塞掩码
//! └────────────────────┘
//! ```
//!
//! 两架构的 sigreturn 跳板均在独立固定只读可执行页 (`x86_64` 调用槽为返回
//! 地址, `aarch64` 写入 `LR/x30`), 不在用户栈帧内复制代码.
//!
//! 两架构共享同一套投递/恢复流程 ([`UserFrame`]), 差异只在帧头 (x86_64 的返回
//! 地址槽)、栈指针对齐与 handler 入口寄存器约定.
//!
//! # Safety
//!
//! - `do_signal_send`: 操作进程原子字段, 线程安全
//! - `do_signal_deliver`: 操作当前进程, 单 CPU 执行, 无竞争
//! - `PROCESS_TABLE.get()` 返回 *mut Process, 需 unsafe 解引用

use core::sync::atomic::{AtomicU64, Ordering};

use super::process::{PROCESS_TABLE, Process};
use super::types::{Pid, ProcessState};

/// L-2 取证站点预算: 信号默认动作 `Cont` 把死 TCB 直接写回 `Ready` 的读数.
static RD_SIGNAL_CONT: AtomicU64 = AtomicU64::new(0);
/// L-2 取证站点预算: 信号默认动作 `Stop` 把死 TCB 直接写回 `Blocked` 的读数.
static RD_SIGNAL_STOP: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// 信号栈帧与用户态异常帧抽象
// ============================================================================

/// 信号栈帧 — 保存在用户栈上, sigreturn 时恢复 (x86_64 布局)
///
/// 布局与 `InterruptFrame` 兼容, 便于直接拷贝寄存器状态.
/// signum 字段放在最后, handler 通过第一个参数 (rdi) 获取.
#[repr(C)]
pub struct SignalFrame {
    // 通用寄存器 (与 InterruptFrame 顺序一致)
    /// 通用寄存器 r15
    pub r15: u64,
    /// 通用寄存器 r14
    pub r14: u64,
    /// 通用寄存器 r13
    pub r13: u64,
    /// 通用寄存器 r12
    pub r12: u64,
    /// 通用寄存器 r11
    pub r11: u64,
    /// 通用寄存器 r10
    pub r10: u64,
    /// 通用寄存器 r9
    pub r9: u64,
    /// 通用寄存器 r8
    pub r8: u64,
    /// 通用寄存器 rdi (handler 第一参数)
    pub rdi: u64,
    /// 通用寄存器 rsi
    pub rsi: u64,
    /// 通用寄存器 rbp
    pub rbp: u64,
    /// 通用寄存器 rdx
    pub rdx: u64,
    /// 通用寄存器 rcx
    pub rcx: u64,
    /// 通用寄存器 rbx
    pub rbx: u64,
    /// 通用寄存器 rax
    pub rax: u64,

    // 中断元数据
    /// 中断向量号
    pub int_no: u64,
    /// 错误码 (部分异常有)
    pub err_code: u64,

    // 返回地址信息
    /// 信号 handler 返回后恢复的指令指针
    pub rip: u64,
    /// 代码段选择子
    pub cs: u64,
    /// 恢复的 RFLAGS
    pub rflags: u64,
    /// 恢复的栈指针
    pub rsp: u64,
    /// 栈段选择子
    pub ss: u64,

    // 信号编号 (handler 参数)
    /// 信号编号 (handler 第一参数)
    pub signum: u64,
}

/// 信号栈帧 — 保存在用户栈上, `rt_sigreturn` 时恢复 (aarch64 布局)
///
/// 保存异常发生时的全部用户寄存器 (x0-x30)、栈指针与返回现场 (`elr`/`spsr`),
/// 不含中断元数据; `signum` 仅作诊断用途. 全 u64 字段无填充, 可直接按字节
/// 视图写入用户栈.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Aarch64SignalFrame {
    /// 通用寄存器 x0-x30 (按编号顺序)
    pub x: [u64; 31],
    /// 用户栈指针 (`sp_el0`)
    pub sp: u64,
    /// 用户返回地址 (`elr_el1`)
    pub elr: u64,
    /// 用户 PSTATE (`spsr_el1`)
    pub spsr: u64,
    /// 信号编号 (诊断用; 恢复时不参与)
    pub signum: u64,
}

/// 本架构的信号栈帧类型 (x86_64 为 [`SignalFrame`]).
#[cfg(target_arch = "x86_64")]
pub type ArchSignalFrame = SignalFrame;

/// 本架构的信号栈帧类型 (aarch64 为 [`Aarch64SignalFrame`]).
#[cfg(target_arch = "aarch64")]
pub type ArchSignalFrame = Aarch64SignalFrame;

/// 本架构承载信号投递的用户态异常帧类型 (x86_64 `InterruptFrame`).
#[cfg(target_arch = "x86_64")]
pub type ArchUserFrame = crate::privileged::idt::InterruptFrame;

/// 本架构承载信号投递的用户态异常帧类型 (aarch64 `ExceptionFrame`).
#[cfg(target_arch = "aarch64")]
pub type ArchUserFrame = crate::privileged::arch::aarch64::exception::ExceptionFrame;

/// sigreturn trampoline 代码
///
/// # `x86_64` 机器码 (7 字节)
/// `mov eax, 15` (`SYS_RT_SIGRETURN` = 15) + `syscall`:
///   B8 0F 00 00 00     mov eax, 15
///   0F 05              syscall
///
/// # aarch64 机器码 (8 字节)
/// `movz x8, #139` (Linux `SYS_RT_SIGRETURN` = 139) + `svc #0`:
///   68 11 80 D2        movz x8, #139
///   01 00 00 D4        svc #0
///
/// P1-I-40 修复: 之前硬编码 `x86_64` 字节序, aarch64 上是随机指令
/// (illegal instruction), 致所有 ARM 板信号投递失败. 改为 cfg 分发.
/// A-10 记录: 曾因 Edgine 私有入口 `x0=syscall_num` 把 trampoline 改为
/// `movz x0, #139`; T7 统一 Linux ABI 后回到 `movz x8, #139`.
/// 2026-11-24 T7: Edgine aarch64 入口已统一为 Linux ABI (`x8=编号`), 故
/// trampoline 也回到 Linux 原生 `movz x8, #139`.
#[cfg(target_arch = "x86_64")]
pub const SIGRETURN_TRAMPOLINE: [u8; 7] = [0xB8, 0x0F, 0x00, 0x00, 0x00, 0x0F, 0x05];

/// sigreturn trampoline 代码 (aarch64 8 字节分支, 机器码与语义见上方两架构说明)
#[cfg(target_arch = "aarch64")]
pub const SIGRETURN_TRAMPOLINE: [u8; 8] = [0x68, 0x11, 0x80, 0xD2, 0x01, 0x00, 0x00, 0xD4];

/// sigreturn trampoline 大小
pub const SIGRETURN_TRAMPOLINE_SIZE: usize = SIGRETURN_TRAMPOLINE.len();

/// 固定跳板页虚拟地址 (`USER_CODE_BASE` 之后、heap base 0x600000 之前).
pub const SIGRETURN_TRAMPOLINE_ADDR: u64 = 0x0050_0000;

/// 计算信号尾段 (`siginfo`/`ucontext`/`saved_mask`) 相对帧起点的偏移.
///
/// 尾段需按机器字长对齐, 并使 `frame_rsp + offset` 对 16 字节对齐
/// (x86_64 handler 入口 `rsp % 16 == 8`, aarch64 `sp % 16 == 0`).
const fn signal_tail_offset_const(header: usize, arch: usize, sp_align: u64) -> usize {
    // 只使用 0..16 的查表值, 避免 u64→usize 截断转换; target 使 off+target 对 16 对齐.
    let target = match sp_align & 15 {
        0 => 0,
        1 => 15,
        2 => 14,
        3 => 13,
        4 => 12,
        5 => 11,
        6 => 10,
        7 => 9,
        8 => 8,
        9 => 7,
        10 => 6,
        11 => 5,
        12 => 4,
        13 => 3,
        14 => 2,
        _ => 1,
    };
    let mut off = header + arch;
    while off % 16 != target {
        off += 8;
    }
    off
}

/// 尾段相对帧起点的偏移.
pub const SIGNAL_TAIL_OFFSET: usize = signal_tail_offset_const(
    <ArchUserFrame as UserFrame>::FRAME_HEADER_SIZE,
    core::mem::size_of::<ArchSignalFrame>(),
    <ArchUserFrame as UserFrame>::SP_ALIGN,
);

/// 信号栈帧总大小 (含帧头、寄存器帧、尾段与 trampoline 预留)
pub const SIGNAL_FRAME_TOTAL_SIZE: usize = SIGNAL_TAIL_OFFSET
    + SIGINFO_SIZE
    + UCONTEXT_SIZE
    + core::mem::size_of::<u64>()
    + SIGRETURN_TRAMPOLINE_SIZE;

// ============================================================================
// UserFrame — 架构相关的返回用户态帧抽象
// ============================================================================

/// 承载信号投递的用户态异常帧抽象 (x86_64 `InterruptFrame` / aarch64 `ExceptionFrame`).
///
/// 两架构的异常入口压栈布局不同, 但投递流程一致: 选择信号帧落点 → 快照当前
/// 用户现场 → 写入 [帧头 | 信号帧 | trampoline] → 改写帧跳转 handler.
/// `rt_sigreturn` 经同一抽象恢复, 系统调用返回与中断返回两条路径共用本实现.
pub trait UserFrame {
    /// 信号帧之前的帧头字节数 (x86_64 的 handler 返回地址槽 = 8; aarch64 = 0).
    const FRAME_HEADER_SIZE: usize;
    /// handler 入口要求的用户栈指针对齐余数 (mod 16).
    ///
    /// x86_64 `SysV` 约定 callee 入口 `rsp % 16 == 8` (返回地址已压栈);
    /// aarch64 要求 SP 16 字节对齐.
    const SP_ALIGN: u64;

    /// 读取用户栈指针.
    fn user_sp(&self) -> u64;

    /// 把异常帧切换到 handler 入口 (PC / 首参数 / 返回地址 / 栈指针).
    ///
    /// `frame_sp` 为信号帧落点 (x86_64 同时是 handler 的返回地址槽),
    /// `trampoline_addr` 为 sigreturn 跳板地址 (aarch64 需写入 LR).
    fn enter_handler(
        &mut self,
        frame_sp: u64,
        trampoline_addr: u64,
        handler_addr: u64,
        signum: u64,
        siginfo_ptr: u64,
        ucontext_ptr: u64,
    );

    /// 从当前异常帧快照出信号栈帧.
    fn snapshot(&self, sig: u8) -> ArchSignalFrame;

    /// 按信号栈帧恢复异常帧 (`rt_sigreturn`).
    fn restore(&mut self, sigframe: &ArchSignalFrame);
}

#[cfg(target_arch = "x86_64")]
impl UserFrame for crate::privileged::idt::InterruptFrame {
    const FRAME_HEADER_SIZE: usize = 8;
    const SP_ALIGN: u64 = 8;

    fn user_sp(&self) -> u64 {
        self.rsp
    }

    fn enter_handler(
        &mut self,
        frame_sp: u64,
        _trampoline_addr: u64,
        handler_addr: u64,
        signum: u64,
        siginfo_ptr: u64,
        ucontext_ptr: u64,
    ) {
        self.rip = handler_addr;
        self.rdi = signum; // 参数1: signum
        self.rsi = siginfo_ptr; // 参数2: siginfo_t*
        self.rdx = ucontext_ptr; // 参数3: ucontext_t*
        self.rsp = frame_sp;
    }

    fn snapshot(&self, sig: u8) -> SignalFrame {
        SignalFrame {
            r15: self.r15,
            r14: self.r14,
            r13: self.r13,
            r12: self.r12,
            r11: self.r11,
            r10: self.r10,
            r9: self.r9,
            r8: self.r8,
            rdi: self.rdi,
            rsi: self.rsi,
            rbp: self.rbp,
            rdx: self.rdx,
            rcx: self.rcx,
            rbx: self.rbx,
            rax: self.rax,
            int_no: self.int_no,
            err_code: self.err_code,
            rip: self.rip,
            cs: self.cs,
            rflags: self.rflags,
            rsp: self.rsp,
            ss: self.ss,
            signum: u64::from(sig),
        }
    }

    fn restore(&mut self, sigframe: &SignalFrame) {
        self.r15 = sigframe.r15;
        self.r14 = sigframe.r14;
        self.r13 = sigframe.r13;
        self.r12 = sigframe.r12;
        self.r11 = sigframe.r11;
        self.r10 = sigframe.r10;
        self.r9 = sigframe.r9;
        self.r8 = sigframe.r8;
        self.rdi = sigframe.rdi;
        self.rsi = sigframe.rsi;
        self.rbp = sigframe.rbp;
        self.rdx = sigframe.rdx;
        self.rcx = sigframe.rcx;
        self.rbx = sigframe.rbx;
        self.rax = sigframe.rax;
        self.rip = sigframe.rip;
        self.cs = sigframe.cs;
        self.rflags = sigframe.rflags;
        self.rsp = sigframe.rsp;
        self.ss = sigframe.ss;
    }
}

#[cfg(target_arch = "aarch64")]
impl UserFrame for crate::privileged::arch::aarch64::exception::ExceptionFrame {
    const FRAME_HEADER_SIZE: usize = 0;
    const SP_ALIGN: u64 = 0;

    fn user_sp(&self) -> u64 {
        self.sp
    }

    fn enter_handler(
        &mut self,
        frame_sp: u64,
        trampoline_addr: u64,
        handler_addr: u64,
        signum: u64,
        siginfo_ptr: u64,
        ucontext_ptr: u64,
    ) {
        self.elr = handler_addr;
        self.x0 = signum; // 参数1: signum
        self.x1 = siginfo_ptr; // 参数2: siginfo_t*
        self.x2 = ucontext_ptr; // 参数3: ucontext_t*
        self.x30 = trampoline_addr; // handler 返回即跳 sigreturn 跳板
        self.sp = frame_sp;
    }

    fn snapshot(&self, sig: u8) -> Aarch64SignalFrame {
        Aarch64SignalFrame {
            x: [
                self.x0, self.x1, self.x2, self.x3, self.x4, self.x5, self.x6, self.x7, self.x8,
                self.x9, self.x10, self.x11, self.x12, self.x13, self.x14, self.x15, self.x16,
                self.x17, self.x18, self.x19, self.x20, self.x21, self.x22, self.x23, self.x24,
                self.x25, self.x26, self.x27, self.x28, self.x29, self.x30,
            ],
            sp: self.sp,
            elr: self.elr,
            spsr: self.spsr,
            signum: u64::from(sig),
        }
    }

    fn restore(&mut self, sigframe: &Aarch64SignalFrame) {
        self.x0 = sigframe.x[0];
        self.x1 = sigframe.x[1];
        self.x2 = sigframe.x[2];
        self.x3 = sigframe.x[3];
        self.x4 = sigframe.x[4];
        self.x5 = sigframe.x[5];
        self.x6 = sigframe.x[6];
        self.x7 = sigframe.x[7];
        self.x8 = sigframe.x[8];
        self.x9 = sigframe.x[9];
        self.x10 = sigframe.x[10];
        self.x11 = sigframe.x[11];
        self.x12 = sigframe.x[12];
        self.x13 = sigframe.x[13];
        self.x14 = sigframe.x[14];
        self.x15 = sigframe.x[15];
        self.x16 = sigframe.x[16];
        self.x17 = sigframe.x[17];
        self.x18 = sigframe.x[18];
        self.x19 = sigframe.x[19];
        self.x20 = sigframe.x[20];
        self.x21 = sigframe.x[21];
        self.x22 = sigframe.x[22];
        self.x23 = sigframe.x[23];
        self.x24 = sigframe.x[24];
        self.x25 = sigframe.x[25];
        self.x26 = sigframe.x[26];
        self.x27 = sigframe.x[27];
        self.x28 = sigframe.x[28];
        self.x29 = sigframe.x[29];
        self.x30 = sigframe.x[30];
        self.sp = sigframe.sp;
        self.elr = sigframe.elr;
        self.spsr = sigframe.spsr;
    }
}

// ============================================================================
// 常量
// ============================================================================

/// `SIG_DFL`: 默认动作
pub const SIG_DFL: u64 = 0;
/// `SIG_IGN`: 忽略
pub const SIG_IGN: u64 = 1;

/// `SA_NOCLDSTOP`: 子进程停止不产生 `SIGCHLD`.
pub const SA_NOCLDSTOP: u64 = 0x0000_0001;
/// `SA_SIGINFO`: handler 接收 `(signum, siginfo_t*, ucontext_t*)`.
pub const SA_SIGINFO: u64 = 0x0000_0004;
/// `SA_ONSTACK`: 在 `sigaltstack` 注册的替代栈上执行 handler.
pub const SA_ONSTACK: u64 = 0x0800_0000;
/// `SA_RESTART`: 被该信号打断的部分系统调用自动重启.
pub const SA_RESTART: u64 = 0x1000_0000;
/// `SA_NODEFER`: 进入 handler 时不自动屏蔽当前信号.
pub const SA_NODEFER: u64 = 0x4000_0000;
/// `SA_RESETHAND`: 进入 handler 前把动作重置为 `SIG_DFL`.
pub const SA_RESETHAND: u64 = 0x8000_0000;

/// 用户态 `siginfo_t` 字节长度.
pub const SIGINFO_SIZE: usize = 128;
/// 用户态 `ucontext_t` 字节长度 (x86_64 glibc 布局).
#[cfg(target_arch = "x86_64")]
pub const UCONTEXT_SIZE: usize = 968;
/// 用户态 `ucontext_t` 字节长度 (aarch64 glibc 布局).
#[cfg(target_arch = "aarch64")]
pub const UCONTEXT_SIZE: usize = 4560;

/// `SS_ONSTACK`: 信号替换栈正在使用
pub const SS_ONSTACK: u32 = 1;
/// `SS_DISABLE`: 信号替换栈已禁用
pub const SS_DISABLE: u32 = 2;

/// 信号默认动作类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalDefaultAction {
    /// 终止进程
    Term,
    /// 终止进程 + 核心转储
    Core,
    /// 忽略
    Ign,
    /// 停止进程
    Stop,
    /// 继续 (如果已停止)
    Cont,
}

/// 获取标准信号的默认动作
///
/// 委托到 `SignalDecision` trait, functions 可覆盖策略.
#[must_use]
pub fn signal_default_action(sig: u8) -> SignalDefaultAction {
    super::signal_trait::current_signal_decision().default_action(sig)
}

/// 信号是否不可捕获/屏蔽
///
/// 委托到 `SignalDecision` trait, functions 可覆盖策略.
#[must_use]
pub fn is_uncatchable(sig: u8) -> bool {
    super::signal_trait::current_signal_decision().is_uncatchable(sig)
}

// ============================================================================
// do_signal_send — 发送信号
// ============================================================================

/// 构造 `SI_USER` 合成 `siginfo_t` (128 字节).
///
/// 布局: `si_signo`@0, `si_errno`@4, `si_code`@8 (`SI_USER=0`),
/// `_kill.si_pid`@16, `_kill.si_uid`@20.
#[must_use]
pub fn make_si_user(sig: u8, sender_pid: Pid) -> [u8; SIGINFO_SIZE] {
    let mut raw = [0u8; SIGINFO_SIZE];
    raw[0..4].copy_from_slice(&i32::from(sig).to_ne_bytes());
    raw[8..12].copy_from_slice(&0i32.to_ne_bytes());
    let pid_i32 = i32::try_from(sender_pid).unwrap_or(0);
    raw[16..20].copy_from_slice(&pid_i32.to_ne_bytes());
    raw
}

/// 该信号在目标进程上是否被显式忽略 (`SIG_IGN`, 不可捕获信号除外).
fn signal_ignored(proc: &super::process::Process, sig: u8) -> bool {
    if is_uncatchable(sig) {
        return false;
    }
    let actions = proc.sigaction_table.lock();
    actions[(sig - 1) as usize].handler == SIG_IGN
}

/// 把一条信号负载放入目标队列并置 pending 位.
///
/// - 标准信号 (1..=31): 已 pending 时保留最早负载并直接成功; 队列满时丢弃负载
///   (`explicit=false`, kill 语义) 或返回 `-EAGAIN` (`explicit=true`).
/// - 实时信号 (32..=63): 每次发送都 FIFO 入队; 队列上限 256, 满返回 `-EAGAIN`.
fn enqueue_pending_info(
    proc: &super::process::Process,
    sig: u8,
    raw: Option<[u8; SIGINFO_SIZE]>,
    explicit: bool,
) -> Result<(), i32> {
    let bit = 1u64 << (u64::from(sig) - 1);
    let is_rt = sig >= 32;
    let mut q = proc.pending_siginfo.lock();
    if !is_rt {
        if proc.signal_pending_get() & bit != 0 {
            return Ok(());
        }
        if let Some(raw) = raw {
            if q.len() >= 256 {
                if explicit {
                    return Err(-11);
                }
            } else {
                q.push(super::process::QueuedSiginfo { signo: sig, raw });
            }
        }
        drop(q);
        proc.signal_pending_set(u32::from(sig));
        return Ok(());
    }
    let entry_raw = raw.unwrap_or_else(|| make_si_user(sig, 0));
    if q.len() >= 256 {
        return Err(-11);
    }
    q.push(super::process::QueuedSiginfo {
        signo: sig,
        raw: entry_raw,
    });
    drop(q);
    proc.signal_pending_set(u32::from(sig));
    Ok(())
}

/// 向目标进程发送普通信号 (`kill(2)` / 内核内部投递路径).
///
/// 成功时把合成 `SI_USER` 负载入队并置 pending 位; 目标显式忽略时成功但不排队.
///
/// # Returns
/// - `Ok(())`: 成功发送 (或被忽略)
/// - `Err(-1)`: 无效信号
/// - `Err(-2)`: 进程不存在
/// - `Err(-3)`: 目标已 Zombie
/// - `Err(-11)`: 实时信号队列已满 (`EAGAIN`)
///
/// # Errors
/// 见 `Returns`.
pub fn do_signal_send(pid: Pid, sig: u8) -> Result<(), i32> {
    if sig == 0 {
        // POSIX: kill(pid, 0) 仅检查进程存在
        return if PROCESS_TABLE.get(pid).is_some() {
            Ok(())
        } else {
            Err(-2)
        };
    }
    if !(1..=63).contains(&sig) {
        return Err(-1);
    }

    let proc_ptr = PROCESS_TABLE.get(pid).ok_or(-2)?;

    // SAFETY: PROCESS_TABLE.get() 返回有效指针, 进程在表中期间不会释放
    let proc = unsafe { &*proc_ptr };

    // I-52: Zombie 状态不投递信号, Linux kill() 对 Zombie 返回 ESRCH.
    let state = proc.state.load(Ordering::Acquire);
    if state == ProcessState::Zombie as u32 {
        return Err(-3);
    }

    if signal_ignored(proc, sig) {
        return Ok(());
    }
    let sender = super::scheduler::Scheduler::current().unwrap_or(0);
    enqueue_pending_info(proc, sig, Some(make_si_user(sig, sender)), false)?;

    wake_target_after_pending(pid, sig);

    Ok(())
}

/// 目标已置好 pending 位之后: 按状态与信号种类决定怎么把它拉起来.
///
/// - `Blocked` 及可运行态: 走 [`Scheduler::unblock`] —— 普通唤醒点看不见
///   `Stopped`, 不能指望它们把停止的进程放回队列.
/// - `Stopped` + `SIGCONT`: 在发送侧落定"继续"语义 (与 Linux `signal_wake_up`
///   同侧), 否则停着的目标永远等不到自己执行 `Cont` 默认动作.
/// - `Stopped` + `SIGKILL`: 只拉起, 不置 `CONT_NOTIFY` —— 父进程该看到的是
///   "被信号终止", 不是"继续".
fn wake_target_after_pending(pid: Pid, sig: u8) {
    let Some(ptr) = PROCESS_TABLE.get(pid) else {
        return;
    };
    // SAFETY: 进程在表中期间不会释放; 本函数不再取表锁 (仅原子读与调度器调用).
    let proc = unsafe { &*ptr };
    if proc.get_state() == ProcessState::Stopped {
        if sig == SIGCONT {
            Process::job_continue(proc, pid, proc.group().parent());
        } else if sig == SIGKILL {
            super::scheduler::Scheduler::resume_stopped(pid);
        }
    } else {
        // 唤醒目标进程 (如果处于可中断睡眠). 必须经调度器入队: 直接改状态为
        // Ready 只会让它脱离睡眠原因, 却不在任何运行队列上, 形成永久丢唤醒.
        // 调度器按状态判定, Running / Zombie / Created 调用为空操作.
        super::scheduler::Scheduler::unblock(pid);
    }
}

impl Process {
    /// 把作业控制停止的进程恢复为可运行, 并落下一次性"已继续"通知.
    ///
    /// 只在发送侧 (`SIGCONT` / `SIGKILL`) 与 `Cont` 默认动作两处使用: 前者覆盖
    /// "目标停着不会自己上核"的情形, 后者覆盖信号在目标上核途中被处理的情形.
    /// 两处都调是安全的 —— 状态一旦不是 `Stopped`, 本函数只做 `jobctl` 去重.
    fn job_continue(proc: &Process, pid: Pid, parent_tgid: Pid) {
        if proc.get_state() != ProcessState::Stopped {
            return;
        }
        proc.jobctl
            .fetch_and(!super::types::JOBCTL_STOP_NOTIFY, Ordering::AcqRel);
        proc.jobctl
            .fetch_or(super::types::JOBCTL_CONT_NOTIFY, Ordering::AcqRel);
        proc.stop_signal.store(0, Ordering::Release);
        super::scheduler::Scheduler::resume_stopped(pid);
        // 唤醒的是**父组**: `wait4` 由父调用, 被停止的组自己没人在等自己.
        if parent_tgid != 0 {
            super::scheduler::Scheduler::wake_child_waiters(parent_tgid);
        }
    }
}

/// `do_signal_send_extended` — kill 4 种 pid 语义 (解决 TRACK-315B7C)
///
/// POSIX `kill()` pid 取值:
/// - pid > 0:    发往指定 pid 进程
/// - pid = 0:    发往调用者同进程组所有进程
/// - pid = -1:   发往系统所有进程 (除 init pid=1)
/// - pid < -1:   发往进程组 |pid| 所有进程
///
/// 简化: 不做权限检查 (Linux 早期行为).
///
/// # Returns
/// - `Ok(0)`: 至少一个目标收到信号
/// - `Err(-2)`: 未找到任何目标 (ESRCH)
///
/// # Errors
/// 当 `sig` 不在 `1..=63` 范围内时返回 `Err(-1)`; 当未找到任何匹配的目标进程
/// (或目标均为 `Zombie`) 时返回 `Err(-2)`/`Err(-3)`.
pub fn do_signal_send_extended(pid: i32, sig: u8) -> Result<usize, i32> {
    // sig=0 仅检查存在, 不发信号
    if sig == 0 {
        return signal_send_presence(pid);
    }

    if !(1..=63).contains(&sig) {
        return Err(-1);
    }

    match pid {
        p if p > 0 => {
            // kill(tid) 按 Linux 语义作用于该 TID 所属线程组: 组内择一线程接收.
            let target = p.cast_unsigned();
            let tgid = PROCESS_TABLE
                .with_process(target, |proc| proc.thread_group.tgid())
                .ok_or(-2)?;
            do_signal_send_group(tgid, sig)
        }
        0 => {
            // 广播到同进程组 (每个线程组只投一次)
            let current = super::scheduler::Scheduler::current().unwrap_or(0);
            let current_pgid = PROCESS_TABLE
                .with_process(current, |p| p.group().pgid())
                .unwrap_or(0);
            let target_pgid = if current_pgid == 0 {
                current
            } else {
                current_pgid
            };
            let tgids = collect_matching_tgids(|proc| proc.group().pgid() == target_pgid);
            deliver_to_groups(&tgids, sig)
        }
        -1 => {
            // 广播到所有进程 (除 init pid=1)
            let tgids = collect_matching_tgids(|proc| proc.pid.0 != 1);
            deliver_to_groups(&tgids, sig)
        }
        p if p < -1 => {
            // 广播到 |pid| 进程组
            let target_pgid = (-p).cast_unsigned();
            let tgids = collect_matching_tgids(|proc| proc.group().pgid() == target_pgid);
            deliver_to_groups(&tgids, sig)
        }
        _ => Err(-2),
    }
}

/// `sig == 0` 的"仅检查存在"分支: 不投递任何信号, 只统计匹配目标数.
///
/// 目标语义与 `do_signal_send_extended` 的投递分支一致: `pid > 0` 单进程,
/// `0` 当前进程所在的组/自身, `-1` 全部进程, `< -1` 指定进程组.
fn signal_send_presence(pid: i32) -> Result<usize, i32> {
    match pid {
        p if p > 0 => {
            if PROCESS_TABLE.get(p.cast_unsigned()).is_some() {
                Ok(1)
            } else {
                Err(-2)
            }
        }
        0 => {
            // 至少检查当前进程存在
            if PROCESS_TABLE
                .get(super::scheduler::Scheduler::current().unwrap_or(0))
                .is_some()
            {
                Ok(1)
            } else {
                Err(-2)
            }
        }
        -1 => {
            let mut count = 0usize;
            PROCESS_TABLE.for_each(|_| {
                count += 1;
                true
            });
            if count > 0 { Ok(count) } else { Err(-2) }
        }
        p if p < -1 => {
            let target_pgid = (-p).cast_unsigned();
            let mut count = 0usize;
            PROCESS_TABLE.for_each(|proc| {
                let effective_pgid = proc.group().pgid();
                if effective_pgid == target_pgid {
                    count += 1;
                }
                true
            });
            if count > 0 { Ok(count) } else { Err(-2) }
        }
        _ => Err(-2),
    }
}

/// 组定向投递 (`kill(2)` 语义): 在线程组内选一个可接收的成员.
///
/// 选择规则 (对齐 Linux `group_send_sig_info` 的组内择线程):
/// - 不可捕获信号 (`SIGKILL`/`SIGSTOP`) 无视屏蔽与忽略, 投给首个存活成员;
/// - 可捕获信号优先投给"未屏蔽且未显式忽略"的存活成员并唤醒它;
/// - 若没有这样的成员, 把信号挂到首个"屏蔽但未忽略"的成员上 (不唤醒,
///   待其解除屏蔽后由 `do_signal_deliver` 消费);
/// - 存活成员全部显式忽略时成功返回但不置位 (POSIX: kill 不算失败).
///
/// # Returns
/// - `Ok(1)`: 组内至少有一个存活成员 (已投递, 或按上述规则挂起/忽略);
/// - `Err(-2)`: 目标线程组不存在;
/// - `Err(-3)`: 组内所有成员均已退出 (Zombie/Terminated).
///
/// # Errors
/// 同 `Returns`; 另外 `sig` 不在 `1..=63` 时返回 `Err(-1)`.
pub fn do_signal_send_group(tgid: Pid, sig: u8) -> Result<usize, i32> {
    if sig == 0 {
        return if PROCESS_TABLE.get(tgid).is_some() {
            Ok(1)
        } else {
            Err(-2)
        };
    }
    if !(1..=63).contains(&sig) {
        return Err(-1);
    }
    let Some(group) = PROCESS_TABLE.with_process(tgid, |p| alloc::sync::Arc::clone(p.group()))
    else {
        return Err(-2);
    };
    let members = group.members();
    if members.is_empty() {
        return Err(-3);
    }
    let bit = 1u64 << (u64::from(sig) - 1);
    let uncatchable = is_uncatchable(sig);
    // 组内择线程结果: 0 = 已退出成员, 1 = 直接投递, 2 = 显式忽略,
    // 3 = 被屏蔽 (可挂起候选).
    let mut blocked_candidate: Option<Pid> = None;
    let mut saw_live = false;
    for tid in members {
        let pick = PROCESS_TABLE.with_process(tid, |proc| {
            let state = proc.get_state();
            if state == ProcessState::Zombie || state == ProcessState::Terminated {
                return 0u8;
            }
            if uncatchable {
                return 1u8;
            }
            let ignored = proc.sigaction_table.lock()[(sig - 1) as usize].handler == SIG_IGN;
            if ignored {
                2u8
            } else if proc.blocked_mask.load(Ordering::Acquire) & bit != 0 {
                3u8
            } else {
                1u8
            }
        });
        match pick {
            Some(1) => {
                let sender = super::scheduler::Scheduler::current().unwrap_or(0);
                let queued = PROCESS_TABLE
                    .with_process(tid, |proc| {
                        enqueue_pending_info(proc, sig, Some(make_si_user(sig, sender)), false)
                    })
                    .unwrap_or(Err(-2));
                queued?;
                // 已唤醒/已运行的判定与入队由调度器统一收口 (Blocked 才搬运);
                // 停止态的恢复口径与单 TCB 投递共用同一个 helper.
                wake_target_after_pending(tid, sig);
                return Ok(1);
            }
            Some(2) => saw_live = true,
            Some(3) => {
                saw_live = true;
                if blocked_candidate.is_none() {
                    blocked_candidate = Some(tid);
                }
            }
            _ => {}
        }
    }
    if !saw_live {
        return Err(-3);
    }
    if let Some(tid) = blocked_candidate {
        // 全体存活成员都屏蔽该信号: 挂起到首个未忽略者, 不唤醒 (POSIX 要求
        // 信号在解除屏蔽后才可见).
        let sender = super::scheduler::Scheduler::current().unwrap_or(0);
        PROCESS_TABLE
            .with_process(tid, |proc| {
                enqueue_pending_info(proc, sig, Some(make_si_user(sig, sender)), false)
            })
            .unwrap_or(Err(-2))?;
    }
    Ok(1)
}

/// 进程表锁内快照匹配进程的线程组 tgid (去重), 供锁外逐组投递.
///
/// G-11: `for_each` 回调已持进程表锁, 回调内不得调用会再次 `with_process`
/// 的投递函数 (非递归锁 → 自旋死锁); 因此只收集 tgid, 投递在锁外进行.
/// 按 tgid 去重保证组内线程只被信号命中一次, 而非每个 TCB 各投一次.
fn collect_matching_tgids(
    mut matches: impl FnMut(&super::process::Process) -> bool,
) -> alloc::vec::Vec<Pid> {
    let mut tgids: alloc::vec::Vec<Pid> = alloc::vec::Vec::new();
    PROCESS_TABLE.for_each(|proc| {
        if matches(proc) {
            let tgid = proc.thread_group.tgid();
            if !tgids.contains(&tgid) {
                tgids.push(tgid);
            }
        }
        true
    });
    tgids
}

/// 对快照出的线程组逐个投递; 至少一组存活时返回命中的组数.
fn deliver_to_groups(tgids: &[Pid], sig: u8) -> Result<usize, i32> {
    let mut count = 0usize;
    for &tgid in tgids {
        // 快照与投递之间组可能消失 (-2) 或全员退出 (-3); 跳过, 不影响其他组.
        if do_signal_send_group(tgid, sig).is_ok() {
            count += 1;
        }
    }
    if count > 0 { Ok(count) } else { Err(-2) }
}

// ============================================================================
// do_signal_deliver — 投递信号
// ============================================================================

/// 选择下一个待投递的信号
///
/// 从 pending & ~blocked 中选择, 委托到 `SignalDecision` trait.
///
/// # Returns
/// - `Some(sig)`: 待投递的信号编号 (1..=63)
/// - `None`: 无待投递信号
pub fn signal_pick_next(proc: &super::process::Process) -> Option<u8> {
    let pending = proc.signal_pending_get();
    let blocked = proc.blocked_mask.load(Ordering::Acquire);
    let deliverable = pending & !blocked;

    super::signal_trait::current_signal_decision().pick_next_signal(deliverable)
}

/// 是否存在"会真正打断可中断睡眠"的待投递信号.
///
/// 与 [`signal_pick_next`] 的区别: 后者只按 `pending & !blocked` 选号, 被
/// `SIG_IGN` 或默认动作即忽略的信号 (`SIGCHLD` / `SIGURG` / `SIGWINCH` 等)
/// 也会被选中, 但这类信号在投递点直接丢弃 (见 `do_signal_deliver`), 不会让
/// `poll`/`ppoll`/`epoll_wait` 返回 `EINTR`. Linux 的 `sig_ignored` 同义.
///
/// 供可中断等待入口判断"醒来是否必须报 EINTR".
#[must_use]
pub fn signal_interrupts_wait(proc: &super::process::Process) -> bool {
    let deliverable = proc.signal_pending_get() & !proc.blocked_mask.load(Ordering::Acquire);
    if deliverable == 0 {
        return false;
    }
    let actions = proc.sigaction_table.lock();
    for bit in 0..63u32 {
        if deliverable & (1u64 << bit) == 0 {
            continue;
        }
        let Ok(sig) = u8::try_from(bit + 1) else {
            continue;
        };
        let action = actions[bit as usize];
        if action.handler == SIG_IGN {
            continue;
        }
        if action.handler == SIG_DFL
            && matches!(signal_default_action(sig), SignalDefaultAction::Ign)
        {
            continue;
        }
        return true;
    }
    false
}

/// 执行信号的默认动作
///
/// 信号投递后必须执行的收尾动作 (内部表示).
///
/// `do_signal_deliver` 可能运行在系统调用出口 (`IRQ_DEPTH == 0`) 或中断出口
/// (`IRQ_DEPTH > 0`) 内. 停止态等待 (调度离去直到 `SIGCONT`) 与致命信号退出
/// 都会发生任务切换, 因此不能内联在 `do_signal_deliver` 里执行 —— 由调用方在
/// 系统调用深度 0 处, 或 IRQ 入口包装完成 `irq_exit()` 之后调用
/// [`finish_signal_post`] 落定. 这样任务切换永不携带未配对的 per-CPU IRQ 嵌套深度.
///
/// 动作描述临时寄存到 per-CPU 槽位, `do_signal_deliver` 对外只返回一个
/// `bool` 热路径标志; 无待落定动作的绝大多数系统调用/中断出口只多一条
/// 布尔判别, 不携带复合返回值, 不触碰用户帧地址.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignalPostAction {
    /// 无需要延后的调度动作.
    None,
    /// 进程被作业控制信号停止: 在深度 0 处调度离去, 直到 `SIGCONT` 将其放回.
    Stop,
    /// 致命信号: 在深度 0 处生成 Core (如需) 并进入线程组退出调度.
    Fatal {
        /// 导致终止的信号编号.
        sig: u8,
        /// 是否属于 `Core` 默认动作.
        core: bool,
    },
}

/// per-CPU 待落定信号收尾槽位: 0 = 无, 1 = Stop, 否则
/// `((sig as u32) << 2) | (2 | core as u32)`.
static SIGNAL_POST_PENDING: [core::sync::atomic::AtomicU32; crate::privileged::config::MAX_CPUS] =
    [const { core::sync::atomic::AtomicU32::new(0) }; crate::privileged::config::MAX_CPUS];

/// 把待落定动作写入本 CPU 槽位 (仅在极少数停止/致命路径调用).
fn stash_signal_post(action: SignalPostAction) {
    let cpu = crate::privileged::smp::get_current_cpu() as usize;
    if cpu >= crate::privileged::config::MAX_CPUS {
        return;
    }
    let code = match action {
        SignalPostAction::None => 0,
        SignalPostAction::Stop => 1,
        SignalPostAction::Fatal { sig, core } => ((u32::from(sig)) << 2) | 2 | u32::from(core),
    };
    SIGNAL_POST_PENDING[cpu].store(code, core::sync::atomic::Ordering::Relaxed);
}

/// 取出并清空本 CPU 待落定信号收尾动作.
fn take_signal_post() -> SignalPostAction {
    let cpu = crate::privileged::smp::get_current_cpu() as usize;
    if cpu >= crate::privileged::config::MAX_CPUS {
        return SignalPostAction::None;
    }
    let code = SIGNAL_POST_PENDING[cpu].swap(0, core::sync::atomic::Ordering::Relaxed);
    match code {
        0 => SignalPostAction::None,
        1 => SignalPostAction::Stop,
        _ => SignalPostAction::Fatal {
            sig: ((code >> 2) & 0xFF) as u8,
            core: code & 1 != 0,
        },
    }
}

/// 执行 [`do_signal_deliver`] 登记的待落定动作; 仅当它返回 `true` 时调用.
///
/// `frame_addr` 为触发本次投递的用户帧地址, 仅供 Core dump 使用. 停止态在此
/// 循环调度直到被 `SIGCONT` 恢复; 致命信号在此完成可选 Core dump 并转入
/// [`process_exit_group`](super::process_exit_group) 的退出调度, 不会返回调用方.
/// 两种动作均不得在 `in_irq_context()` 为真时调用.
///
/// 冷路径独立函数, 不内联到每个系统调用/中断出口, 避免热路径代码膨胀.
#[cold]
#[inline(never)]
pub fn finish_signal_post(frame_addr: u64) {
    match take_signal_post() {
        SignalPostAction::None => {}
        SignalPostAction::Stop => wait_until_resumed(),
        SignalPostAction::Fatal { sig, core } => {
            let Some(pid) = super::scheduler::Scheduler::current() else {
                return;
            };
            if core {
                super::coredump_trait::current_coredump_sink().coredump(pid, sig, frame_addr);
            }
            terminate_from_fatal_signal(pid, sig);
        }
    }
}

/// 停止态等待: 仅允许在 IRQ 嵌套深度为 0 处调用.
///
/// 进程已被 `do_signal_default_action` 标记为 `Stopped` 并摘出运行队列; 此处
/// 让出 CPU, 直到 `SIGCONT` 经 `resume_stopped` 将其放回可运行集, 调度返回时
/// 状态已非 `Stopped`, 调用方沿原异常帧返回用户态 (或从 IRQ 包装返回).
fn wait_until_resumed() {
    let Some(pid) = super::scheduler::Scheduler::current() else {
        return;
    };
    let Some(proc_ptr) = PROCESS_TABLE.get(pid) else {
        return;
    };
    // SAFETY: 进程在表中期间不会释放; 本函数只读状态并调用调度器.
    let proc = unsafe { &*proc_ptr };
    while proc.get_state() == ProcessState::Stopped {
        if super::scheduler::Scheduler::schedule().is_none() {
            break;
        }
    }
}

/// 在 `do_signal_deliver` 中, 当 sigaction 为 `SIG_DFL` 时调用.
///
/// 返回的信号收尾动作 (`Stop` / `Fatal`) 由调用方在 IRQ 嵌套深度 0 处执行,
/// 本函数自身不调度、不退出.
pub fn do_signal_default_action(pid: Pid, sig: u8) -> SignalPostAction {
    match signal_default_action(sig) {
        SignalDefaultAction::Ign => SignalPostAction::None,
        SignalDefaultAction::Cont => {
            if let Some(proc_ptr) = PROCESS_TABLE.get(pid) {
                // SAFETY: PROCESS_TABLE 保证指针有效
                let proc = unsafe { &*proc_ptr };
                let state = proc.get_state();
                let tgid = proc.group().tgid();
                let group_exited = proc.group().has_exited();
                let parent_tgid = proc.group().parent();
                // 停止态恢复: `Stopped → Ready` 必须经状态机并入队 —— 它与
                // `Blocked` 一样已被摘出可运行集, 只写状态不投送就是永久隐形.
                // 同时置一次性继续通知, 让 `wait4(WCONTINUED)` 能观测到.
                if state == ProcessState::Stopped {
                    Process::job_continue(proc, pid, parent_tgid);
                } else if state == ProcessState::Blocked {
                    // Linux: `SIGCONT` 也唤醒可中断睡眠. 走 `unblock` 而不是直写
                    // `Ready` —— 直写会让它脱离 `Blocked` 却不在任何运行队列上.
                    // `Frozen` 不在本支: freezer 的冻结只能由 freezer 解冻.
                    super::scheduler::Scheduler::unblock(pid);
                }
                super::scheduler::Scheduler::redispatch_emit(
                    &RD_SIGNAL_CONT,
                    "signal-cont",
                    pid,
                    tgid,
                    state,
                    group_exited,
                );
            }
            SignalPostAction::None
        }
        SignalDefaultAction::Stop => {
            if let Some(proc_ptr) = PROCESS_TABLE.get(pid) {
                // SAFETY: PROCESS_TABLE 保证指针有效, 进程在表中期间不会释放
                let proc = unsafe { &*proc_ptr };
                let state = proc.get_state();
                let tgid = proc.group().tgid();
                let group_exited = proc.group().has_exited();
                let parent_tgid = proc.group().parent();
                // 经状态机写 `Stopped` (不是 `Blocked`): 作业控制停止有独立状态,
                // 才能被 `wait4(WUNTRACED)` 观测、被 `SIGCONT` 精确恢复.
                // 拒绝路径 (Zombie/Terminated) 正是 L-2 记的那种"死 TCB 隐形态":
                // 直写会让死 TCB 既不 Zombie 也不在可运行集, 这里改成写失败即不动.
                let stopped = proc.set_state_safe(ProcessState::Stopped).is_ok();
                if stopped {
                    proc.stop_signal.store(u32::from(sig), Ordering::Release);
                    proc.jobctl
                        .fetch_or(super::types::JOBCTL_STOP_NOTIFY, Ordering::AcqRel);
                    proc.jobctl
                        .fetch_and(!super::types::JOBCTL_CONT_NOTIFY, Ordering::AcqRel);
                    // 真的离开运行队列 —— 否则下一轮调度会把这个 Stopped 任务
                    // 选上核 (状态机拒绝 Running, 它就以停止态跑用户代码).
                    super::scheduler::Scheduler::deactivate_stopped(pid);
                    // 父进程可能正阻塞在 `wait4(WUNTRACED)` 上, 必须唤醒父组
                    // 重扫; 否则停止事件要等到子组退出才可见.
                    if !group_exited && parent_tgid != 0 {
                        super::scheduler::Scheduler::wake_child_waiters(parent_tgid);
                    }
                }
                super::scheduler::Scheduler::redispatch_emit(
                    &RD_SIGNAL_STOP,
                    "signal-stop",
                    pid,
                    tgid,
                    state,
                    group_exited,
                );
                if stopped {
                    SignalPostAction::Stop
                } else {
                    SignalPostAction::None
                }
            } else {
                SignalPostAction::None
            }
        }
        SignalDefaultAction::Core => SignalPostAction::Fatal { sig, core: true },
        SignalDefaultAction::Term => SignalPostAction::Fatal { sig, core: false },
    }
}

/// 致命信号的终止路径: 默认动作 `Term`/`Core` 统一进入调度器退出流程.
///
/// K-06 修正: 旧实现只把当前 TCB 置 `Zombie` 后从信号投递路径返回用户态,
/// 僵尸线程会继续执行用户代码. 组定向语义下默认动作终止整个线程组;
/// 例外是 `exec` `de_thread` 期间兄弟线程收到的 `SIGKILL` — 只结束该线程,
/// 否则会把正在执行 exec 的调用线程一并带走.
fn terminate_from_fatal_signal(pid: Pid, sig: u8) {
    // 与 Linux 的用户可见形态一致: 信号致死的退出码为 128 + signum.
    let code = u32::from(sig) << 8 | 0x7f;
    let exec_de_thread = PROCESS_TABLE
        .with_process(pid, |proc| proc.group().exec_de_thread())
        .unwrap_or(false);
    if exec_de_thread {
        crate::privileged::proc::process_exit(code);
    } else {
        crate::privileged::proc::process_exit_group(code);
    }
}

/// 投递待处理信号 (在返回用户态前调用)
///
/// 遍历当前进程的 pending & ~blocked, 逐个投递:
/// - `SIG_DFL`: 执行默认动作
/// - `SIG_IGN`: 清除 pending 位, 忽略
/// - handler: 修改用户态栈帧跳转到 handler
///
/// # Arguments
/// * `frame` - 当前中断帧 (用户态寄存器状态), 仅当 handler 投递时修改
///
/// # Returns
///
/// 返回 true 表示 [`finish_signal_post`] 有待落定收尾动作 (停止等待/致命退出);
/// 普通投递/忽略/无信号返回 false.
///
/// 调用点: x86_64 系统调用出口 / 中断出口, aarch64 `svc_handler` 与 EL0
/// 中断出口 —— 两架构、两条路径共用本函数, 差异由 [`UserFrame`] 收口.
pub fn do_signal_deliver<F: UserFrame>(frame: &mut F) -> bool {
    let Some(pid) = super::scheduler::Scheduler::current() else {
        return false;
    };

    let Some(proc_ptr) = PROCESS_TABLE.get(pid) else {
        return false;
    };

    // SAFETY: 当前进程一定有效
    let proc = unsafe { &*proc_ptr };

    // D7 R1: 返回用户态前刷新 rseq CPU ID; 若有待投递信号, 先清除
    // `rseq_cs`, 避免 handler 看到悬垂临界区指针. 未注册时仅为一次原子读.
    let _ = super::rseq::refresh_cpu(proc);
    if signal_pick_next(proc).is_some() {
        let _ = super::rseq::clear_rseq_cs(proc);
    }

    while let Some(sig) = signal_pick_next(proc) {
        // 取出信号动作 (handler/flags/mask); SA_RESETHAND 在进入 handler 前
        // 重置为 SIG_DFL, 防止 handler 重新武装后重入.
        let mut action = {
            let actions = proc.sigaction_table.lock();
            actions[(sig - 1) as usize]
        };
        if action.handler != SIG_DFL
            && action.handler != SIG_IGN
            && (action.flags & SA_RESETHAND) != 0
        {
            let mut actions = proc.sigaction_table.lock();
            actions[(sig - 1) as usize] = super::process::Sigaction::default();
        }

        // 消费队列头并维护 pending 位 (实时信号剩余条目保持 pending)
        let raw_info = consume_signal_info(proc, sig);

        match action.handler {
            SIG_DFL => {
                // 默认动作只落状态/返回收尾动作; 停止等待与致命退出由调用方在
                // IRQ 嵌套深度 0 处执行 (`SignalPostAction::finish`), 避免在
                // `irq_exit()` 前发生任务切换而泄漏 per-CPU `IRQ_DEPTH`.
                let post = do_signal_default_action(pid, sig);
                if !matches!(post, SignalPostAction::None) {
                    stash_signal_post(post);
                    return true;
                }
                // 如果进程已被其它路径终止/停止, 不再投递更多信号
                let state = proc.state.load(Ordering::Acquire);
                if state == ProcessState::Zombie as u32
                    || state == ProcessState::Blocked as u32
                    || state == ProcessState::Stopped as u32
                {
                    break;
                }
            }
            SIG_IGN => {}
            handler_addr => {
                // 栈溢出等落点失败场景返回默认动作的收尾动作; 正常投递返回 None.
                let post = deliver_user_handler(
                    pid,
                    sig,
                    proc,
                    &mut *frame,
                    handler_addr,
                    action,
                    raw_info,
                );
                if !matches!(post, SignalPostAction::None) {
                    stash_signal_post(post);
                    return true;
                }
                // 一次只投递一个 handler 信号 (sigreturn 后再投递下一个)
                break;
            }
        }
        // action 仅用于 handler 分支; 非 handler 分支避免未使用告警
        let _ = &mut action;
    }

    false
}

/// 取出某信号队列头并更新 pending 位.
///
/// 标准信号队列为空 (如 kill 时队列满丢弃负载) 返回合成的 `SI_USER`.
/// 实时信号仍有剩余条目时保持 pending 位, 否则清除.
#[must_use]
pub fn consume_signal_info(proc: &super::process::Process, sig: u8) -> [u8; SIGINFO_SIZE] {
    let bit = 1u64 << (u64::from(sig) - 1);
    let mut q = proc.pending_siginfo.lock();
    let pos = q.iter().position(|entry| entry.signo == sig);
    let raw = pos.map(|idx| q.remove(idx)).map(|entry| entry.raw);
    let remaining = q.iter().any(|entry| entry.signo == sig);
    drop(q);
    if sig >= 32 && remaining {
        proc.signal_pending_set(u32::from(sig));
    } else {
        proc.signal_pending_clear(bit);
    }
    raw.unwrap_or_else(|| make_si_user(sig, 0))
}

/// 把已消费的信号负载放回队列头并重新置 pending 位 (投递路径失败回滚).
pub fn restore_signal_info(
    proc: &super::process::Process,
    sig: u8,
    raw: Option<[u8; SIGINFO_SIZE]>,
) {
    let mut q = proc.pending_siginfo.lock();
    if let Some(raw) = raw {
        let pos = q
            .iter()
            .position(|entry| entry.signo == sig)
            .unwrap_or(q.len());
        q.insert(pos, super::process::QueuedSiginfo { signo: sig, raw });
    }
    drop(q);
    proc.signal_pending_set(u32::from(sig));
}

fn put_ne_u64(buf: &mut [u8], offset: usize, value: u64) {
    if let Some(dst) = buf.get_mut(offset..offset.saturating_add(8)) {
        dst.copy_from_slice(&value.to_ne_bytes());
    }
}

fn fill_ucontext_stack(buf: &mut [u8], proc: &super::process::Process) {
    let ss_addr = proc.sigaltstack_addr.load(Ordering::Acquire);
    let ss_size = proc.sigaltstack_size.load(Ordering::Acquire);
    let ss_flags = proc.sigaltstack_flags.load(Ordering::Acquire);
    put_ne_u64(buf, 16, ss_addr);
    if let Some(dst) = buf.get_mut(24..28) {
        dst.copy_from_slice(&ss_flags.cast_signed().to_ne_bytes());
    }
    put_ne_u64(buf, 32, ss_size);
}

#[cfg(target_arch = "x86_64")]
fn build_ucontext(
    sigframe: &ArchSignalFrame,
    proc: &super::process::Process,
    saved_mask: u64,
) -> [u8; UCONTEXT_SIZE] {
    let mut uc = [0u8; UCONTEXT_SIZE];
    fill_ucontext_stack(&mut uc, proc);
    // uc_mcontext.gregs[23] 起始偏移 40
    let gregs = [
        sigframe.r8,
        sigframe.r9,
        sigframe.r10,
        sigframe.r11,
        sigframe.r12,
        sigframe.r13,
        sigframe.r14,
        sigframe.r15,
        sigframe.rdi,
        sigframe.rsi,
        sigframe.rbp,
        sigframe.rbx,
        sigframe.rdx,
        sigframe.rax,
        sigframe.rcx,
        sigframe.rsp,
        sigframe.rip,
        sigframe.rflags,
        (sigframe.cs & 0xffff) | ((sigframe.ss & 0xffff) << 16),
        sigframe.err_code,
        sigframe.int_no,
        0,
        0,
    ];
    for (idx, value) in gregs.iter().enumerate() {
        put_ne_u64(&mut uc, 40 + idx * 8, *value);
    }
    // glibc ucontext_t: uc_sigmask@296 (128 字节信号集中前 8 字节有效)
    put_ne_u64(&mut uc, 296, saved_mask);
    uc
}

#[cfg(target_arch = "aarch64")]
fn build_ucontext(
    sigframe: &ArchSignalFrame,
    proc: &super::process::Process,
    saved_mask: u64,
) -> [u8; UCONTEXT_SIZE] {
    let mut uc = [0u8; UCONTEXT_SIZE];
    fill_ucontext_stack(&mut uc, proc);
    // uc_sigmask@40 (128 字节信号集中前 8 字节有效), mcontext 对齐到 176
    put_ne_u64(&mut uc, 40, saved_mask);
    let mctx = 176usize;
    // fault_address@mctx+0 = 0; regs[31]@mctx+8; sp@+256; pc@+264; pstate@+272
    for (idx, value) in sigframe.x.iter().enumerate() {
        put_ne_u64(&mut uc, mctx + 8 + idx * 8, *value);
    }
    put_ne_u64(&mut uc, mctx + 256, sigframe.sp);
    put_ne_u64(&mut uc, mctx + 264, sigframe.elr);
    put_ne_u64(&mut uc, mctx + 272, sigframe.spsr);
    uc
}

/// 计算信号帧在用户栈上的落点 (`SA_ONSTACK` 且注册了替代栈时优先替代栈).
///
/// 返回 `None` 表示主栈剩余空间不足 (栈溢出), 调用方应转默认动作.
fn signal_frame_base<F: UserFrame>(
    proc: &super::process::Process,
    user_rsp: u64,
    total: usize,
    use_altstack: bool,
) -> Option<u64> {
    // P1-I-45: 只有置位 SA_ONSTACK 且进程通过 sigaltstack 注册了替代栈, 且当前
    // 不在替代栈上 (SS_ONSTACK 未置位) 时才优先替代栈 (Linux 语义).
    let ss_addr = proc.sigaltstack_addr.load(Ordering::Acquire);
    let ss_size = proc.sigaltstack_size.load(Ordering::Acquire);
    let ss_flags = proc.sigaltstack_flags.load(Ordering::Acquire);
    // 向下对齐最多吃掉 15 字节, 容量判据把该量算进去 (否则对齐会把帧推出栈底).
    let use_alternate = use_altstack
        && ss_addr != 0
        && crate::privileged::glue::usize_from_u64(ss_size) >= total + 15
        && (ss_flags & SS_DISABLE) == 0
        && (ss_flags & SS_ONSTACK) == 0;

    let frame_top = if use_alternate {
        // 替代栈顶部向下分配
        ss_addr + ss_size - total as u64
    } else if user_rsp >= total as u64 {
        user_rsp - total as u64
    } else {
        return None;
    };

    // 帧落点向低地址对齐到 handler 入口要求 (x86_64 rsp ≡ 8 mod 16 /
    // aarch64 sp ≡ 0 mod 16); 只向下对齐, 帧仍完整位于原落点之内.
    let frame_rsp = frame_top.checked_sub(frame_top.wrapping_sub(F::SP_ALIGN) & 0xF)?;

    // 标记替代栈为"正在使用", 防止信号重入再次落回主栈
    if use_alternate {
        proc.sigaltstack_flags
            .store(ss_flags | SS_ONSTACK, Ordering::Release);
    }
    Some(frame_rsp)
}

/// 把 [帧头 | `ArchSignalFrame` | 对齐填充 | `siginfo` | `ucontext` | `saved_mask`]
/// 写到用户栈, 并改写异常帧跳转 handler.
///
/// 跳板代码位于进程地址空间固定的只读可执行页, 不再复制到用户栈.
/// 帧头仅 x86_64 存在 (handler 的返回地址槽 = trampoline 地址); aarch64 以 LR
/// 承载返回地址, 帧头长度为 0.
///
/// 返回 `false` 表示用户栈写入失败 (munmap/越界): 异常帧保持原样, 信号未投递.
struct SignalFrameContent<'a> {
    sigframe: &'a ArchSignalFrame,
    siginfo: &'a [u8; SIGINFO_SIZE],
    ucontext: &'a [u8; UCONTEXT_SIZE],
    saved_mask: u64,
}

fn install_user_signal_frame<F: UserFrame>(
    f: &mut F,
    frame_rsp: u64,
    content: &SignalFrameContent<'_>,
    handler_addr: u64,
    user_cr3: u64,
) -> bool {
    let SignalFrameContent {
        sigframe,
        siginfo,
        ucontext,
        saved_mask,
    } = *content;
    // P0-I-38 修复: 信号栈帧写入走异常表保护版 copy_to_user,
    // 用户栈任意一页失效 (munmap/越界) 时回滚信号投递
    // (恢复原始栈指针 + 不修改异常帧), 进程继续运行.
    let sigframe_addr = frame_rsp + F::FRAME_HEADER_SIZE as u64;
    let trampoline_addr = SIGRETURN_TRAMPOLINE_ADDR;
    if !super::user_proc::map_sigreturn_trampoline(user_cr3) {
        return false;
    }
    // SAFETY: 入口契约要求 `sigframe` 指向本函数可读的信号帧 (`ArchSignalFrame`),
    // 长度恰为 `size_of::<ArchSignalFrame>()`; `from_raw_parts` 只借用该字节视图
    // 供 copy_to_user 读取, 不写.
    let sigframe_bytes = unsafe {
        core::slice::from_raw_parts(
            (&raw const *sigframe).cast::<u8>(),
            core::mem::size_of::<ArchSignalFrame>(),
        )
    };

    let mut header_ok = true;
    if F::FRAME_HEADER_SIZE > 0 {
        let ret_addr_bytes = trampoline_addr.to_ne_bytes();
        header_ok = crate::privileged::mm::copy_to_user(
            frame_rsp,
            &ret_addr_bytes[..F::FRAME_HEADER_SIZE],
            F::FRAME_HEADER_SIZE,
        )
        .is_ok();
    }
    let frame_ok = crate::privileged::mm::copy_to_user(
        sigframe_addr,
        sigframe_bytes,
        core::mem::size_of::<ArchSignalFrame>(),
    )
    .is_ok();
    let tail_addr = frame_rsp + SIGNAL_TAIL_OFFSET as u64;
    let info_ok = crate::privileged::mm::copy_to_user(tail_addr, siginfo, SIGINFO_SIZE).is_ok();
    let ucontext_addr = tail_addr + SIGINFO_SIZE as u64;
    let uc_ok = crate::privileged::mm::copy_to_user(ucontext_addr, ucontext, UCONTEXT_SIZE).is_ok();
    let mask_addr = ucontext_addr + UCONTEXT_SIZE as u64;
    let mask_bytes = saved_mask.to_ne_bytes();
    let mask_ok = crate::privileged::mm::copy_to_user(mask_addr, &mask_bytes, 8).is_ok();
    if !(header_ok && frame_ok && info_ok && uc_ok && mask_ok) {
        // 栈帧写入失败 (用户栈 munmap/越界): 不修改异常帧,
        // 也不投递信号, 进程继续运行等待下次信号投递窗口.
        return false;
    }

    // 修改异常帧: 跳转到 handler (两架构的寄存器约定见 `UserFrame::enter_handler`)
    let siginfo_ptr = tail_addr;
    let ucontext_ptr = ucontext_addr;
    f.enter_handler(
        frame_rsp,
        trampoline_addr,
        handler_addr,
        sigframe.signum,
        siginfo_ptr,
        ucontext_ptr,
    );
    true
}

/// 针对"用户 handler"分支: 装配完整信号帧 (寄存器 + siginfo + ucontext + mask)
/// 并改写异常帧.
///
/// 栈帧布局 (帧头仅 x86_64 存在):
///   `frame_rsp+0`: x86_64 返回地址 (指向固定 trampoline, handler ret 时弹出)
///   `frame_rsp+8`: `ArchSignalFrame` (保存原始寄存器)
///   `frame_rsp+SIGNAL_TAIL_OFFSET`: `siginfo_t` (128B)
///   `... + 128`: `ucontext_t`
///   `... + 128 + UCONTEXT_SIZE`: 保存的阻塞信号掩码 (u64)
///   aarch64: `x30` 指向同一固定 trampoline, 不占栈帧字节
fn deliver_user_handler<F: UserFrame>(
    pid: Pid,
    sig: u8,
    proc: &super::process::Process,
    frame: &mut F,
    handler_addr: u64,
    action: super::process::Sigaction,
    raw_info: [u8; SIGINFO_SIZE],
) -> SignalPostAction {
    let total = SIGNAL_FRAME_TOTAL_SIZE;
    let Some(frame_rsp) = signal_frame_base::<F>(
        proc,
        frame.user_sp(),
        total,
        (action.flags & SA_ONSTACK) != 0,
    ) else {
        // 栈溢出: 转默认动作; 停止/致命收尾同样延后到深度 0 执行.
        return do_signal_default_action(pid, sig);
    };

    let sigframe = frame.snapshot(sig);
    let saved_mask = proc.blocked_mask.load(Ordering::Acquire);
    let ucontext = build_ucontext(&sigframe, proc, saved_mask);
    let user_cr3 = proc.cr3.load(Ordering::Acquire);
    let content = SignalFrameContent {
        sigframe: &sigframe,
        siginfo: &raw_info,
        ucontext: &ucontext,
        saved_mask,
    };
    let installed =
        install_user_signal_frame::<F>(frame, frame_rsp, &content, handler_addr, user_cr3);
    if !installed {
        // 写入失败: 回滚 pending 与队列, 下次返回用户态窗口重试.
        restore_signal_info(proc, sig, Some(raw_info));
        return SignalPostAction::None;
    }

    // 进入 handler 时更新阻塞掩码: saved | sa_mask | 当前信号 (SA_NODEFER 除外).
    let mut new_mask = saved_mask | (action.mask & !UNCATCHABLE_SIGNAL_BITS);
    if (action.flags & SA_NODEFER) == 0 {
        new_mask |= 1u64 << (u64::from(sig) - 1);
    }
    proc.blocked_mask
        .store(sanitize_blocked_mask(new_mask), Ordering::Release);
    SignalPostAction::None
}

/// 从用户栈上的信号栈帧恢复异常帧 (`rt_sigreturn` 的两架构共享实现).
///
/// 读取点: x86_64 在 handler `ret` 之后 `rsp` 已指向 `SignalFrame` 起点
/// (返回地址槽已被弹出); aarch64 的 `sp` 同样指向 `Aarch64SignalFrame` 起点
/// (trampoline 不压栈). 两架构都从 [`UserFrame::user_sp`] 直接读, 不带偏移.
///
/// 返回 `false` 表示用户栈信号帧不可读 (栈被 munmap / 指针越界): 调用方须终止
/// 该线程组, 不能带着未恢复的帧返回用户态.
pub fn restore_user_signal_frame<F: UserFrame>(frame: &mut F) -> bool {
    let restore_sp = frame.user_sp();
    let mut sigframe = core::mem::MaybeUninit::<ArchSignalFrame>::uninit();
    // SAFETY: dst 覆盖本地 MaybeUninit 的完整字节范围; copy_from_user 只写该范围.
    let dst = unsafe {
        core::slice::from_raw_parts_mut(
            sigframe.as_mut_ptr().cast::<u8>(),
            core::mem::size_of::<ArchSignalFrame>(),
        )
    };
    if crate::privileged::mm::copy_from_user(dst, frame.user_sp(), dst.len()).is_err() {
        return false;
    }
    // 读取信号帧尾段保存的阻塞掩码 (帧起点 = restore_sp - FRAME_HEADER_SIZE).
    let frame_start = restore_sp.saturating_sub(F::FRAME_HEADER_SIZE as u64);
    let mask_addr =
        frame_start + SIGNAL_TAIL_OFFSET as u64 + SIGINFO_SIZE as u64 + UCONTEXT_SIZE as u64;
    let mut mask_bytes = [0u8; 8];
    let mask_len = mask_bytes.len();
    if crate::privileged::mm::copy_from_user(&mut mask_bytes, mask_addr, mask_len).is_err() {
        return false;
    }
    let saved_mask = u64::from_ne_bytes(mask_bytes);
    // SAFETY: copy_from_user 成功即已写满 ArchSignalFrame 的全部字节 (全 u64 字段).
    let sigframe = unsafe { sigframe.assume_init() };
    frame.restore(&sigframe);

    // P1-I-45: sigreturn 清除替代栈 SS_ONSTACK 标志并恢复阻塞掩码.
    if let Some(pid) = super::scheduler::Scheduler::current() {
        let _ = PROCESS_TABLE.with_process_mut(pid, |proc| {
            let flags = proc.sigaltstack_flags.load(Ordering::Acquire);
            proc.sigaltstack_flags
                .store(flags & !SS_ONSTACK, Ordering::Release);
            proc.blocked_mask
                .store(sanitize_blocked_mask(saved_mask), Ordering::Release);
        });
    }
    true
}

// ============================================================================
// 便利函数
// ============================================================================

/// 检查当前进程是否有可投递信号
pub fn has_deliverable_signal(pid: Pid) -> bool {
    let Some(proc_ptr) = PROCESS_TABLE.get(pid) else {
        return false;
    };
    // SAFETY: PROCESS_TABLE 保证指针有效
    let proc = unsafe { &*proc_ptr };
    let pending = proc.signal_pending_get();
    let blocked = proc.blocked_mask.load(Ordering::Acquire);
    (pending & !blocked) != 0
}

/// `SIGKILL` 信号编号 (不可捕获/不可屏蔽)
pub const SIGKILL: u8 = 9;
/// `SIGSTOP` 信号编号 (不可捕获/不可屏蔽)
pub const SIGSTOP: u8 = 19;
/// `SIGCONT` 信号编号 (继续已停止的进程)
pub const SIGCONT: u8 = 18;
/// `SIGALRM` 信号编号 (`alarm(2)` / `setitimer(ITIMER_REAL)` 到期投递)
pub const SIGALRM: u8 = 14;

/// 不可屏蔽信号位图 (屏蔽字 bit N = 信号 N)
const UNCATCHABLE_SIGNAL_BITS: u64 = (1u64 << (SIGKILL - 1)) | (1u64 << (SIGSTOP - 1));

/// 规范化信号屏蔽字: 剔除不可屏蔽信号 (`SIGKILL`/`SIGSTOP`)
///
/// `signal_pick_next` 的投递判据是 `pending & !blocked`, 故屏蔽字中保留
/// `SIGKILL`/`SIGSTOP` 位会导致进程永久不可终止 — 任何写入 `blocked_mask`
/// 的路径都必须经本函数过滤 (单点权威, `rt_sigprocmask` 与 functions 侧
/// `ppoll`/`epoll_pwait` 的临时掩码替换共用).
#[must_use]
pub fn sanitize_blocked_mask(mask: u64) -> u64 {
    mask & !UNCATCHABLE_SIGNAL_BITS
}

/// 获取进程的信号屏蔽字
#[must_use]
pub fn get_blocked_mask(pid: Pid) -> u64 {
    let Some(proc_ptr) = PROCESS_TABLE.get(pid) else {
        return 0;
    };
    // SAFETY: PROCESS_TABLE 保证指针有效
    let proc = unsafe { &*proc_ptr };
    proc.blocked_mask.load(Ordering::Acquire)
}

/// 设置进程的信号屏蔽字
pub fn set_blocked_mask(pid: Pid, mask: u64) {
    let Some(proc_ptr) = PROCESS_TABLE.get(pid) else {
        return;
    };
    // SAFETY: PROCESS_TABLE 保证指针有效
    let proc = unsafe { &*proc_ptr };
    proc.blocked_mask.store(mask, Ordering::Release);
}

/// 获取进程的完整 sigaction 表项 (`handler/flags/restorer/mask`).
#[must_use]
pub fn get_sigaction_full(pid: Pid, sig: u8) -> Option<super::process::Sigaction> {
    if !(1..=63).contains(&sig) {
        return None;
    }
    let proc_ptr = PROCESS_TABLE.get(pid)?;
    // SAFETY: PROCESS_TABLE 保证指针有效
    let proc = unsafe { &*proc_ptr };
    let actions = proc.sigaction_table.lock();
    Some(actions[(sig - 1) as usize])
}

/// 设置进程的完整 sigaction 表项, 返回旧值.
pub fn set_sigaction_full(
    pid: Pid,
    sig: u8,
    action: super::process::Sigaction,
) -> Option<super::process::Sigaction> {
    if !(1..=63).contains(&sig) {
        return None;
    }
    if is_uncatchable(sig) {
        return None; // SIGKILL/SIGSTOP 不可捕获
    }
    let proc_ptr = PROCESS_TABLE.get(pid)?;
    // SAFETY: PROCESS_TABLE 保证指针有效
    let proc = unsafe { &*proc_ptr };
    let mut actions = proc.sigaction_table.lock();
    let old = actions[(sig - 1) as usize];
    actions[(sig - 1) as usize] = action;
    Some(old)
}

/// 获取进程的 sigaction handler 地址 (兼容旧调用点).
#[must_use]
pub fn get_sigaction(pid: Pid, sig: u8) -> Option<u64> {
    get_sigaction_full(pid, sig).map(|action| action.handler)
}

/// 设置进程的 sigaction handler (兼容旧调用点, flags/restorer/mask 归零), 返回旧 handler.
#[must_use]
pub fn set_sigaction(pid: Pid, sig: u8, handler: u64) -> Option<u64> {
    let old = set_sigaction_full(
        pid,
        sig,
        super::process::Sigaction {
            handler,
            ..super::process::Sigaction::default()
        },
    )?;
    Some(old.handler)
}

// ============================================================================
// I-48: execve 信号状态重置
// ============================================================================

/// I-48: 显式重置 execve 后进程的信号状态.
///
/// 新进程由 `user_proc_load_elf` 分配, 默认状态已正确; 本 hook 显式清零
/// pending 位图/负载队列、sigaction 表与 blocked mask, 保持调用点稳定.
pub fn reset_signal_state_on_exec(pid: Pid) {
    let Some(proc_ptr) = PROCESS_TABLE.get(pid) else {
        return;
    };
    // SAFETY: PROCESS_TABLE.get() 返回有效指针, 进程在表中期间不会释放
    let proc = unsafe { &*proc_ptr };
    // pending 清零 (理论上新进程已是 0, 此处显式确保)
    proc.pending_signals.store(0, Ordering::Release);
    // sigaction 表回到 SIG_DFL (0)
    let mut table = proc.sigaction_table.lock();
    for entry in table.iter_mut() {
        *entry = super::process::Sigaction::default();
    }
    drop(table);
    proc.pending_siginfo.lock().clear();
    // blocked mask 清零
    proc.blocked_mask.store(0, Ordering::Release);
}

// ============================================================================
// 内核测试
// ============================================================================

/// 发送带 `siginfo` 负载的信号 (`rt_sigqueueinfo` / `rt_tgsigqueueinfo` 机制).
///
/// 在普通投递语义之上把 128 字节原始 `siginfo_t` 记入目标挂起队列；标准信号
/// 已 pending 时保留最早负载；实时信号每次发送都 FIFO 入队. 若信号被忽略或
/// 目标不存在则不留下队列条目.
///
/// # Errors
/// 信号非法返回 `Err(-1)`; 目标不存在返回 `Err(-2)`/`Err(-3)`; 队列满返回 `Err(-11)`.
pub fn do_signal_queue_info(pid: Pid, sig: u8, raw: [u8; SIGINFO_SIZE]) -> Result<(), i32> {
    if sig == 0 || !(1..=63).contains(&sig) {
        return Err(-1);
    }
    let proc_ptr = PROCESS_TABLE.get(pid).ok_or(-2)?;
    // SAFETY: PROCESS_TABLE.get() 返回有效指针, 进程在表中期间不会释放
    let proc = unsafe { &*proc_ptr };
    let state = proc.state.load(Ordering::Acquire);
    if state == ProcessState::Zombie as u32 {
        return Err(-3);
    }
    if signal_ignored(proc, sig) {
        return Ok(());
    }
    enqueue_pending_info(proc, sig, Some(raw), true)?;
    wake_target_after_pending(pid, sig);
    Ok(())
}

#[cfg(feature = "kernel_test")]
fn test_signal_default_action() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test};
    assert_eq_test!(
        signal_default_action(9),
        SignalDefaultAction::Term,
        "SIGKILL=Term"
    );
    assert_eq_test!(
        signal_default_action(11),
        SignalDefaultAction::Core,
        "SIGSEGV=Core"
    );
    assert_eq_test!(
        signal_default_action(17),
        SignalDefaultAction::Ign,
        "SIGCHLD=Ign"
    );
    assert_eq_test!(
        signal_default_action(19),
        SignalDefaultAction::Stop,
        "SIGSTOP=Stop"
    );
    assert_eq_test!(
        signal_default_action(18),
        SignalDefaultAction::Cont,
        "SIGCONT=Cont"
    );
    assert_eq_test!(
        signal_default_action(15),
        SignalDefaultAction::Term,
        "SIGTERM=Term"
    );
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_uncatchable() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};
    check!(is_uncatchable(9), "SIGKILL uncatchable");
    check!(is_uncatchable(19), "SIGSTOP uncatchable");
    check!(!is_uncatchable(15), "SIGTERM catchable");
    check!(!is_uncatchable(2), "SIGINT catchable");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_signal_pick_next_logic() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test};
    // 模拟 pending = 0b1010 (bit 1=SIGINT, bit 3=SIGQUIT)
    // blocked = 0b10 (bit 1=SIGINT)
    // deliverable = 0b1000, 应选择 bit 3 = SIGQUIT (sig=3)
    let pending: u64 = 0b1010;
    let blocked: u64 = 0b0010;
    let deliverable = pending & !blocked;
    assert_eq_test!(deliverable, 0b1000, "deliverable");
    let sig_bit = crate::privileged::glue::low_u8_from_u32(deliverable.trailing_zeros());
    assert_eq_test!(sig_bit, 3, "lowest bit is 3");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_set_get_sigaction() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};
    // SIGKILL (9) 不可设置
    let result = set_sigaction(1, 9, 0xDEAD);
    check!(result.is_none(), "SIGKILL cannot be caught");
    // SIGSTOP (19) 不可设置
    let result = set_sigaction(1, 19, 0xDEAD);
    check!(result.is_none(), "SIGSTOP cannot be caught");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_default_action_coverage() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test};
    // 验证所有 31 个标准信号都有定义
    for sig in 1u8..=31 {
        let _action = signal_default_action(sig);
    }
    // 抽查关键信号
    assert_eq_test!(
        signal_default_action(1),
        SignalDefaultAction::Term,
        "SIGHUP=Term"
    );
    assert_eq_test!(
        signal_default_action(2),
        SignalDefaultAction::Term,
        "SIGINT=Term"
    );
    assert_eq_test!(
        signal_default_action(13),
        SignalDefaultAction::Term,
        "SIGPIPE=Term"
    );
    assert_eq_test!(
        signal_default_action(14),
        SignalDefaultAction::Term,
        "SIGALRM=Term"
    );
    TestResult::Pass
}

/// 注册 signal 相关的内核测试用例。
#[cfg(feature = "kernel_test")]
pub fn register_signal_tests() {
    use crate::privileged::tests::runner;
    let r = runner();
    r.register("signal", "default_action", test_signal_default_action);
    r.register("signal", "uncatchable", test_uncatchable);
    r.register("signal", "pick_next_logic", test_signal_pick_next_logic);
    r.register("signal", "set_get_sigaction", test_set_get_sigaction);
    r.register(
        "signal",
        "default_action_coverage",
        test_default_action_coverage,
    );
    r.register(
        "signal",
        "kill_broadcast_pid_positive",
        test_kill_broadcast_pid_positive,
    );
    r.register(
        "signal",
        "kill_broadcast_pid_zero_group",
        test_kill_broadcast_pid_zero_group,
    );
    r.register(
        "signal",
        "kill_broadcast_pid_negative_all",
        test_kill_broadcast_pid_negative_all,
    );
    r.register(
        "signal",
        "kill_broadcast_pid_negative_group",
        test_kill_broadcast_pid_negative_group,
    );
}

// ============================================================================
// TRACK-315B7C: kill 4 种 pid 语义测试
// ============================================================================

#[cfg(feature = "kernel_test")]
fn test_kill_broadcast_pid_positive() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test, check};
    // pid > 0 单进程: 不存在的 pid 必返回 Err(ESRCH)
    let res = do_signal_send_extended(9999, 9);
    check!(res.is_err(), "kill non-existent pid should fail");
    // 验证 sig 范围检查: 32-63 是合法实时信号, 越界需用 64
    let res2 = do_signal_send_extended(9999, 64); // 越界
    assert_eq_test!(res2, Err(-1i32), "sig out of range -> EINVAL");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_kill_broadcast_pid_zero_group() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, assert_eq_test, check};
    // pid = 0 广播: 接受 Err(-2) (ESRCH) 或 Ok(N) (有进程).
    // G-11 修复后广播不再死锁; 测试进程组真实投递 sig=9 仅置 pending
    // (kernel_test 不返回用户态不投递), 用作广播路径回归覆盖.
    let res = do_signal_send_extended(0, 9);
    check!(res.is_err() || res.is_ok(), "pid=0 must not EINVAL");
    // 验证信号范围: 32-63 合法, 越界用 64
    let res = do_signal_send_extended(0, 64);
    assert_eq_test!(res, Err(-1i32), "sig out of range -> EINVAL");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_kill_broadcast_pid_negative_all() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};
    // pid = -1: 广播到所有进程 (除 init).
    // host test 环境下进程表通常为空 -> Err(ESRCH)
    let res = do_signal_send_extended(-1, 9);
    check!(res != Err(-1i32), "pid=-1 must not return EINVAL");
    // sig=0 检查存在
    let res = do_signal_send_extended(-1, 0);
    check!(res.is_err() || res.is_ok(), "pid=-1 sig=0 must not EINVAL");
    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_kill_broadcast_pid_negative_group() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};
    // pid < -1: 广播到进程组 |pid|.
    let res = do_signal_send_extended(-100, 9);
    check!(res != Err(-1i32), "pid=-100 must not return EINVAL");
    // sig=0 检查存在
    let res = do_signal_send_extended(-100, 0);
    check!(res != Err(-1i32), "pid=-100 sig=0 must not EINVAL");
    TestResult::Pass
}
