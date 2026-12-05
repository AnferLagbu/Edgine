//! # 异常处理器实现
//!
//! 提供类型安全的异常处理机制，替代 C 版本的硬编码逻辑。
//!
//! ## 架构设计
//!
//! ```text
//! ExceptionHandler Trait (多态)
//! ├── DivisionByZeroHandler      (#DE)
//! ├── PageFaultHandler           (#PF)
//! ├── GeneralProtectionFaultHandler (#GPF)
//! ├── DoubleFaultHandler         (#DF)
//! └── DefaultHandler             (其他异常)
//!
//! RecoveryAction (结构化错误处理)
//! ├── Recovered                  // 成功恢复
//! ├── TerminateProcess(pid)      // 终止 user 进程
//! ├── DomainRecovery             // 域级恢复
//! └── Panic(info)                // 系统崩溃
//! ```

#![deny(missing_docs)]

use core::sync::atomic::{AtomicU64, Ordering};

use super::table::IdtManager;
use super::types::{InterruptFrame, get_exception_name};
use crate::klog_err;
use crate::klog_warn;

/// 异常处理结果 (结构化错误处理)
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryAction {
    /// 成功恢复，可以继续执行
    Recovered,

    /// 需要终止 user-mode 进程
    TerminateProcess(u32),

    /// 需要域级恢复 (freg-stack)
    DomainRecovery,

    /// 无法恢复，触发 kernel panic
    Panic(PanicInfo),
}

/// Kernel panic 信息
#[derive(Debug, Clone, PartialEq)]
pub struct PanicInfo {
    /// 崩溃原因描述
    pub reason: &'static str,
    /// 触发崩溃的中断向量号
    pub vector: u8,
    /// 崩溃时的指令指针
    pub rip: u64,
}

impl PanicInfo {
    /// 构造崩溃信息记录
    #[must_use]
    pub fn new(reason: &'static str, vector: u8, rip: u64) -> Self {
        Self {
            reason,
            vector,
            rip,
        }
    }
}

/// 异常严重性分类
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// 信息级别 (可忽略)
    Info,
    /// 警告级别 (需要关注)
    Warning,
    /// 错误级别 (需要恢复)
    Error,
    /// 致命级别 (可能导致系统不稳定)
    Fatal,
    /// 灾难级别 (必须立即停止)
    Catastrophic,
}

/// 异常分类 (用于统计和策略决策)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExceptionCategory {
    /// 数学运算异常 (除零、溢出等)
    Arithmetic,
    /// 内存访问异常 (Page Fault、段不存在等)
    MemoryAccess,
    /// 保护异常 (GPF、段违规等)
    Protection,
    /// 调试相关 (断点、单步等)
    Debug,
    /// 系统内部 (Double Fault 等)
    SystemInternal,
    /// 未知/保留
    Unknown,
}

/// 异常处理器 trait (对象安全)
pub trait ExceptionHandler: Send + Sync {
    /// 处理异常并返回恢复动作
    ///
    /// # Safety
    /// `frame` 必须指向异常入口构建的、结构完整且对齐的 `InterruptFrame`,
    /// 且调用期间该帧不被其他路径修改。
    unsafe fn handle(&self, frame: *mut InterruptFrame) -> RecoveryAction;

    /// 获取异常严重性
    fn severity(&self) -> Severity;

    /// 获取异常分类
    fn category(&self) -> ExceptionCategory;

    /// 获取异常名称
    fn name(&self) -> &'static str;
}

// ============================================================================
// 具体异常处理器实现
// ============================================================================

/// Division By Zero 处理器 (#DE, Vector 0)
pub struct DivisionByZeroHandler;

impl ExceptionHandler for DivisionByZeroHandler {
    // SAFETY: 安全契约继承自 trait 声明 —— 入口 `# Safety` 段要求 `frame` 指向
    // 异常入口构建的、结构完整且对齐的异常帧, 且处理期间不被其他路径并发修改.
    unsafe fn handle(&self, frame: *mut InterruptFrame) -> RecoveryAction {
        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        if unsafe { (*frame).is_user_mode() } {
            // User-mode #DE: 安全终止进程
            RecoveryAction::TerminateProcess(1)
        } else {
            // Kernel-mode #DE: 尝试域级恢复
            RecoveryAction::DomainRecovery
        }
    }

    fn severity(&self) -> Severity {
        #[cfg(target_arch = "x86_64")]
        if is_currently_user_mode() {
            Severity::Error
        } else {
            Severity::Fatal
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Severity::Error
        }
    }

    fn category(&self) -> ExceptionCategory {
        ExceptionCategory::Arithmetic
    }

    fn name(&self) -> &'static str {
        "Division By Zero"
    }
}

/// Page Fault 处理器 (#PF, Vector 14)
pub struct PageFaultHandler;

impl PageFaultHandler {
    /// 分析 Page Fault 错误码
    #[must_use]
    pub fn analyze_error_code(error_code: u64) -> PageFaultAnalysis {
        let present = error_code & 0x01 != 0;
        let write = error_code & 0x02 != 0;
        let user = error_code & 0x04 != 0;
        let reserved = error_code & 0x08 != 0;
        let instruction = error_code & 0x10 != 0;

        let access_type = if write {
            AccessType::Write
        } else {
            AccessType::Read
        };
        let mode = if user { Mode::User } else { Mode::Kernel };

        let cause = match (!present, reserved) {
            (true, true) => FaultCause::ReservedBitSet,
            (true, false) => FaultCause::PageNotPresent,
            (false, _) => FaultCause::ProtectionViolation,
        };

        PageFaultAnalysis {
            present,
            access_type,
            mode,
            cause,
            instruction_fetch: instruction,
        }
    }
}

impl ExceptionHandler for PageFaultHandler {
    // SAFETY: 安全契约继承自 trait 声明 —— 入口 `# Safety` 段要求 `frame` 指向
    // 异常入口构建的、结构完整且对齐的异常帧, 且处理期间不被其他路径并发修改.
    unsafe fn handle(&self, frame: *mut InterruptFrame) -> RecoveryAction {
        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        let fault_addr = unsafe { InterruptFrame::fault_address() };
        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        let analysis = Self::analyze_error_code(unsafe { (*frame).err_code });

        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        if unsafe { (*frame).is_user_mode() } {
            use crate::privileged::mm::PfResult;
            if crate::privileged::proc::try_expand_user_stack(fault_addr) {
                return RecoveryAction::Recovered;
            }

            // P0-I-26 修复: 栈扩展未命中时, 分发到 demand paging 完整路径
            // (COW fork 写共享页 / mmap 文件缺页 / swap 换入 / 匿名页 demand),
            // 此前 trait 路径直接 SIGKILL, 等于绕过了内核核心功能
            let pf_info = crate::privileged::mm::PageFaultInfo::from_error_code(
                fault_addr,
                // SAFETY: `frame` 由 trait 声明契约保证指向完整对齐的 `InterruptFrame`
                // (见本函数开头); 这里只读页故障错误码字段, 与 asm 压栈布局一致.
                unsafe { (*frame).err_code },
            );
            let pid = crate::privileged::proc::process_get_current_pid();
            match crate::privileged::mm::handle_user_page_fault(pf_info) {
                PfResult::Fixed => return RecoveryAction::Recovered,
                PfResult::SignalSegv | PfResult::SignalBus | PfResult::Oom => {
                    return RecoveryAction::TerminateProcess(pid);
                }
                PfResult::Unhandled => {
                    // demand paging 也未识别, 走原本的 SIGKILL 路径
                }
                PfResult::UffdWait => {
                    // userfaultfd (T1 G4): 缺页已登记事件, 当前进程转入阻塞.
                    // #PF 走 IDT IST=4 专用栈, 不可就地切换上下文 (会覆盖挂起的异常帧),
                    // 因此仅标记 Blocked + 置 need_reschedule, 由下一次 tick 抢占切走;
                    // 服务线程 UFFDIO_COPY 后 scheduler_unblock 唤醒本进程重入缺页.
                    crate::privileged::proc::scheduler_block(
                        crate::privileged::proc::BlockReason::WaitingForIo,
                    );
                    return RecoveryAction::Recovered;
                }
            }
            return RecoveryAction::TerminateProcess(pid);
        }

        // x86_64: 核态写用户 COW 只读页的窄兜底.
        //
        // 正常路径由 uaccess 写前预检 (`page_fault::validate_user_writable`) 主动破 COW,
        // 不应走到这里; 本支路只兜底“预检与 store 之间另一线程 mprotect/COW 竞态”.
        // 判据仍是同 EL 写 + present + 用户半区, 页侧再由
        // `break_cow_for_kernel_page` 收窄为二选一: 页表已可写 ⇒ 他核破 COW 后本核
        // TLB 陈旧 (刷本页重试); 页表只读 + 帧带 COW 标 ⇒ 真 COW 待破. 命中即返回
        // 重试, 不命中仍按内核缺陷 panic —— 不把未映射/真只读的竞态静默吞掉.
        #[cfg(target_arch = "x86_64")]
        {
            // SAFETY: `frame` 由 trait 契约保证指向完整对齐的异常帧; 只读错误码字段.
            let err_code = unsafe { (*frame).err_code };
            let info = crate::privileged::mm::PageFaultInfo::from_error_code(fault_addr, err_code);
            if crate::privileged::mm::page_fault::kernel_uaccess_cow_candidate_x86(fault_addr, info)
                && crate::privileged::mm::page_fault::break_cow_for_kernel_page(
                    fault_addr,
                    // SAFETY: 同上, 只读异常帧的 RIP 字段.
                    unsafe { (*frame).rip },
                )
            {
                return RecoveryAction::Recovered;
            }
        }

        match analysis.cause {
            FaultCause::PageNotPresent => {
                // B05-53 防御: 内核态 not-present #PF 一律 Panic 留现场.
                //
                // 原实现有两个静默跳过 hack (fault_addr<USER_ADDR_FLOOR → rip+=2,
                // USER_ADDR_MIN<addr<KERNEL_TEXT_BASE → rsp+=8), 会掩盖内核故障
                // (空指针解引用 / copy_from_user 缺页) 并继续执行错误指令, 导致
                // 数据损坏或二次 #PF 死循环.
                //
                // uaccess 写前预检未覆盖的核态缺页 (未映射/竞态) 属内核缺陷,
                // 直接 Panic 留现场, 不用伪造恢复点静默续跑.
                RecoveryAction::Panic(PanicInfo::new(
                    "Kernel Page Fault: page not present",
                    14,
                    // SAFETY: `frame` 由 trait 声明契约保证指向完整对齐的 `InterruptFrame`;
                    // 这里只读故障 RIP 字段用于 panic 报告.
                    unsafe { (*frame).rip },
                ))
            }

            FaultCause::ProtectionViolation | FaultCause::ReservedBitSet => {
                RecoveryAction::Panic(PanicInfo::new(
                    "Page Fault: Protection violation or hardware error",
                    14,
                    // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
                    // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
                    unsafe { (*frame).rip },
                ))
            }
        }
    }

    fn severity(&self) -> Severity {
        #[cfg(target_arch = "x86_64")]
        if is_currently_user_mode() {
            Severity::Error
        } else {
            Severity::Fatal
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Severity::Error
        }
    }

    fn category(&self) -> ExceptionCategory {
        ExceptionCategory::MemoryAccess
    }

    fn name(&self) -> &'static str {
        "Page Fault"
    }
}

/// Invalid Opcode 处理器 (#UD, Vector 6)
///
/// 行为契约:
/// - User-mode #UD (非法指令 / 未实现 SIMD 等): 投递 SIGILL (signal 4),
///   跳过该指令 (UD2 最短 2 字节), 用户态注册的 handler 接管或 `SIG_DFL` Core+退出.
/// - Kernel-mode #UD: 视为内核 bug, 立即 panic (含 RIP/vector 信息).
pub struct InvalidOpcodeHandler;

impl ExceptionHandler for InvalidOpcodeHandler {
    // SAFETY: 安全契约继承自 trait 声明 —— 入口 `# Safety` 段要求 `frame` 指向
    // 异常入口构建的、结构完整且对齐的异常帧, 且处理期间不被其他路径并发修改.
    unsafe fn handle(&self, frame: *mut InterruptFrame) -> RecoveryAction {
        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        let is_user = unsafe { (*frame).is_user_mode() };
        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        let rip = unsafe { (*frame).rip };

        if is_user {
            // 投递 SIGILL = 4. do_signal_send 操作进程 pending_signals,
            // 不会在 IDT 路径内尝试切栈/修改用户态寄存器, 真正的 sigframe
            // 构造由 syscall/iret 返回前的 do_signal_deliver 统一完成.
            let pid = crate::privileged::proc::process_get_current_pid();
            if pid != 0 {
                let _ = crate::privileged::proc::do_signal_send(pid, 4);
            }
            // 跳过该非法指令 (UD2 最短 2 字节, 未编码指令也按 2 字节步进,
            // 避免立即重新触发 #UD; 真实 handler 通过 sigreturn 即可接管控制流).
            // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
            // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
            unsafe {
                (*frame).rip = rip.wrapping_add(2);
            }
            RecoveryAction::Recovered
        } else {
            // 内核态 #UD = 内核代码非法指令, 立即 panic 留现场.
            RecoveryAction::Panic(PanicInfo::new("Invalid Opcode in kernel mode", 6, rip))
        }
    }

    fn severity(&self) -> Severity {
        #[cfg(target_arch = "x86_64")]
        if is_currently_user_mode() {
            Severity::Error
        } else {
            Severity::Fatal
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Severity::Error
        }
    }

    fn category(&self) -> ExceptionCategory {
        ExceptionCategory::Protection
    }

    fn name(&self) -> &'static str {
        "Invalid Opcode"
    }
}

/// Page Fault 分析结果
#[derive(Debug, Clone, Copy)]
pub struct PageFaultAnalysis {
    /// 故障页是否已映射 (P 位)
    pub present: bool,
    /// 触发故障的访问类型 (读/写)
    pub access_type: AccessType,
    /// 故障发生时的特权级 (内核/用户)
    pub mode: Mode,
    /// 故障原因分类
    pub cause: FaultCause,
    /// 故障是否由取指令触发
    pub instruction_fetch: bool,
}

/// 缺页访问类型 (读/写)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessType {
    /// 读访问
    Read,
    /// 写访问
    Write,
}

/// 缺页发生时 CPU 所处特权级 (内核/用户)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 内核态
    Kernel,
    /// 用户态
    User,
}

/// 缺页原因分类
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FaultCause {
    /// 页未映射 (P=0)
    PageNotPresent,
    /// 保护违规 (P=1 但权限不足)
    ProtectionViolation,
    /// 页表预留位被置位
    ReservedBitSet,
}

/// General Protection Fault 处理器 (#GPF, Vector 13)
pub struct GeneralProtectionFaultHandler;

impl ExceptionHandler for GeneralProtectionFaultHandler {
    // SAFETY: 安全契约继承自 trait 声明 —— 入口 `# Safety` 段要求 `frame` 指向
    // 异常入口构建的、结构完整且对齐的异常帧, 且处理期间不被其他路径并发修改.
    unsafe fn handle(&self, frame: *mut InterruptFrame) -> RecoveryAction {
        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        if unsafe { (*frame).is_user_mode() } {
            // User GPF: 终止进程
            RecoveryAction::TerminateProcess(1)
        } else {
            // Kernel GPF: 打印栈回溯后尝试恢复
            // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
            // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
            Self::print_detailed_gpf_info(unsafe { &*frame });
            RecoveryAction::DomainRecovery
        }
    }

    fn severity(&self) -> Severity {
        #[cfg(target_arch = "x86_64")]
        if is_currently_user_mode() {
            Severity::Error
        } else {
            Severity::Fatal
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            Severity::Error
        }
    }

    fn category(&self) -> ExceptionCategory {
        ExceptionCategory::Protection
    }

    fn name(&self) -> &'static str {
        "General Protection Fault"
    }
}

impl GeneralProtectionFaultHandler {
    fn print_detailed_gpf_info(frame: &InterruptFrame) {
        let selector = crate::privileged::glue::low_u16_from_u64(frame.err_code);

        // 解析错误码位域
        let external = selector & 0x01 != 0;
        let idt_flag = selector & 0x02 != 0;
        let table = (selector >> 1) & 0x03;
        let index = (selector >> 3) & 0x1FFF;

        let table_name = match table {
            0 | 3 => "IDT",
            1 => "GDT",
            2 => "LDT",
            _ => "Unknown",
        };

        // packed 帧字段按值取出 (取引用会构成未对齐引用).
        let (rip, rsp, cs) = (frame.rip, frame.rsp, frame.cs);
        // TD-11: klog 替代原 let _ = ...
        // 真机无串口时这行是唯一的故障现场: 错误码只说"为什么", RIP/RSP 才说"在哪".
        // 错误码 0 (无段选择子) 几乎总是非规范地址访问, 此时 RIP 指向肇事指令本身.
        klog_warn!(
            Kernel,
            "GPF external={} idt_flag={} table={} index={} rip=0x{:X} rsp=0x{:X} cs=0x{:X}",
            external,
            idt_flag,
            table_name,
            index,
            rip,
            rsp,
            cs
        );
    }
}

/// Double Fault 处理器 (#DF, Vector 8)
pub struct DoubleFaultHandler;

static DOUBLE_FAULT_COUNT: AtomicU64 = AtomicU64::new(0);

impl ExceptionHandler for DoubleFaultHandler {
    // SAFETY: 安全契约继承自 trait 声明 —— 入口 `# Safety` 段要求 `frame` 指向
    // 异常入口构建的、结构完整且对齐的异常帧, 且处理期间不被其他路径并发修改.
    unsafe fn handle(&self, frame: *mut InterruptFrame) -> RecoveryAction {
        let count = DOUBLE_FAULT_COUNT.fetch_add(1, Ordering::SeqCst);

        // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
        // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
        Self::print_double_fault_context(unsafe { &*frame });

        if count <= 3 {
            // 前 3 次 DF: 尝试调度切换恢复
            RecoveryAction::DomainRecovery
        } else {
            // 多次 DF: 系统严重不稳定
            RecoveryAction::Panic(PanicInfo::new(
                "Multiple Double Faults - system unstable",
                8,
                // SAFETY: `frame` 由 trait 声明契约保证指向异常入口构建的完整对齐
                // `InterruptFrame` (见本函数开头); 此处只读该帧字段, 与 asm 压栈布局一致.
                unsafe { (*frame).rip },
            ))
        }
    }

    fn severity(&self) -> Severity {
        Severity::Catastrophic
    }

    fn category(&self) -> ExceptionCategory {
        ExceptionCategory::SystemInternal
    }

    fn name(&self) -> &'static str {
        "Double Fault"
    }
}

impl DoubleFaultHandler {
    fn print_double_fault_context(_frame: &InterruptFrame) {
        let count = DOUBLE_FAULT_COUNT.load(Ordering::Relaxed);
        let nesting = IdtManager::instance().nested_count.load(Ordering::Relaxed);

        // TD-11: klog 替代原 let _ = ...
        klog_err!(Kernel, "DoubleFault count={} nesting={}", count, nesting);
    }
}

/// 默认异常处理器 (用于未专门处理的异常)
pub struct DefaultHandler {
    vector: u8,
}

impl DefaultHandler {
    /// 构造指定向量号的默认处理器
    #[must_use]
    pub fn new(vector: u8) -> Self {
        Self { vector }
    }
}

impl ExceptionHandler for DefaultHandler {
    // SAFETY: 安全契约继承自 trait 声明 —— 本实现不访问 `_frame`, 契约由入口
    // `# Safety` 段承担.
    unsafe fn handle(&self, _frame: *mut InterruptFrame) -> RecoveryAction {
        // 默认行为: 尝试域级恢复
        RecoveryAction::DomainRecovery
    }

    fn severity(&self) -> Severity {
        Severity::Warning
    }

    fn category(&self) -> ExceptionCategory {
        ExceptionCategory::Unknown
    }

    fn name(&self) -> &'static str {
        get_exception_name(self.vector)
    }
}

// ============================================================================
// 辅助函数
// ============================================================================

/// 判断当前是否在 user-mode 执行
#[cfg(target_arch = "x86_64")]
fn is_currently_user_mode() -> bool {
    let cs: u16;
    // SAFETY: 内联汇编的寄存器约束与变量类型一致; 无内存副作用; 输出 reg 通过 out(reg) 绑定
    unsafe { core::arch::asm!("mov {0:x}, cs", out(reg) cs, options(nomem, nostack)) };
    (cs & 0x03) == 3
}

/// 异常分发器 (工厂模式 - 返回静态引用以避免 Box 分配)
#[must_use]
pub fn create_handler(vector: u8) -> &'static dyn ExceptionHandler {
    static DIV_ZERO: DivisionByZeroHandler = DivisionByZeroHandler;
    static INVALID_OPCODE: InvalidOpcodeHandler = InvalidOpcodeHandler;
    static PAGE_FAULT: PageFaultHandler = PageFaultHandler;
    static GPF: GeneralProtectionFaultHandler = GeneralProtectionFaultHandler;
    static DOUBLE_FAULT: DoubleFaultHandler = DoubleFaultHandler;

    match vector {
        0 => &DIV_ZERO,
        6 => &INVALID_OPCODE,
        14 => &PAGE_FAULT,
        13 => &GPF,
        8 => &DOUBLE_FAULT,
        _ => {
            // Default handler 需要动态创建，使用简化版
            &DEFAULT_HANDLER
        }
    }
}

/// 默认处理器实例 (用于未知异常)
///
/// vector 取 255 (超出 0..32 异常表范围), 使 `get_exception_name` 返回 "Unknown",
/// 避免未知向量被误报为 vector 0 的 "Division By Zero" (B-1; 2026-09-24 UT-06 修复).
static DEFAULT_HANDLER: DefaultHandler = DefaultHandler { vector: 255 };

/// 异常统计收集器
pub struct ExceptionStatisticsCollector {
    pub(crate) total_exceptions: AtomicU64,
    pub(crate) by_category: [AtomicU64; 6],
    by_severity: [AtomicU64; 5],
    recoveries: AtomicU64,
    pub(crate) process_terminations: AtomicU64,
    panics: AtomicU64,
}

impl Default for ExceptionStatisticsCollector {
    fn default() -> Self {
        Self::new()
    }
}

impl ExceptionStatisticsCollector {
    /// 构造全零的统计收集器
    #[must_use]
    pub const fn new() -> Self {
        Self {
            total_exceptions: AtomicU64::new(0),
            by_category: [const { AtomicU64::new(0) }; 6],
            by_severity: [const { AtomicU64::new(0) }; 5],
            recoveries: AtomicU64::new(0),
            process_terminations: AtomicU64::new(0),
            panics: AtomicU64::new(0),
        }
    }

    /// 返回累计处理的异常总数
    pub fn total(&self) -> u64 {
        self.total_exceptions.load(Ordering::Relaxed)
    }

    /// 返回因异常终止的进程总数
    pub fn terminations(&self) -> u64 {
        self.process_terminations.load(Ordering::Relaxed)
    }

    /// 按索引返回指定异常分类的计数 (`idx` 对应 `ExceptionCategory` 序号)
    pub fn category_count(&self, idx: usize) -> u64 {
        if idx < 6 {
            self.by_category[idx].load(Ordering::Relaxed)
        } else {
            0
        }
    }

    /// 记录一次异常处理
    pub fn record(&self, handler: &dyn ExceptionHandler, action: &RecoveryAction) {
        self.total_exceptions.fetch_add(1, Ordering::Relaxed);

        // 更新分类统计
        let cat_idx = handler.category() as usize;
        if cat_idx < 6 {
            self.by_category[cat_idx].fetch_add(1, Ordering::Relaxed);
        }

        // 更新严重性统计
        let sev_idx = handler.severity() as usize;
        if sev_idx < 5 {
            self.by_severity[sev_idx].fetch_add(1, Ordering::Relaxed);
        }

        // 更新动作统计
        let _ = match action {
            RecoveryAction::Recovered => self.recoveries.fetch_add(1, Ordering::Relaxed),
            RecoveryAction::TerminateProcess(_) => {
                self.process_terminations.fetch_add(1, Ordering::Relaxed)
            }
            RecoveryAction::DomainRecovery => {
                return;
            } // 不单独计数，提前返回
            RecoveryAction::Panic(_) => self.panics.fetch_add(1, Ordering::Relaxed),
        };
        // 使用 _ 抑制 unused warning
    }

    /// 导出为 JSON 格式 (用于测试框架)
    #[cfg(feature = "json_export")]
    pub fn export_json(&self) -> alloc::string::String {
        use alloc::format;

        format!(
            r#"{{
  "total_exceptions": {},
  "by_category": {{
    "arithmetic": {},
    "memory_access": {},
    "protection": {},
    "debug": {},
    "system_internal": {},
    "unknown": {}
  }},
  "by_severity": {{
    "info": {},
    "warning": {},
    "error": {},
    "fatal": {},
    "catastrophic": {}
  }},
  "actions": {{
    "recoveries": {},
    "process_terminations": {},
    "panics": {}
  }}
}}"#,
            self.total_exceptions.load(Ordering::Relaxed),
            self.by_category[0].load(Ordering::Relaxed), // Arithmetic
            self.by_category[1].load(Ordering::Relaxed), // MemoryAccess
            self.by_category[2].load(Ordering::Relaxed), // Protection
            self.by_category[3].load(Ordering::Relaxed), // Debug
            self.by_category[4].load(Ordering::Relaxed), // SystemInternal
            self.by_category[5].load(Ordering::Relaxed), // Unknown
            self.by_severity[0].load(Ordering::Relaxed), // Info
            self.by_severity[1].load(Ordering::Relaxed), // Warning
            self.by_severity[2].load(Ordering::Relaxed), // Error
            self.by_severity[3].load(Ordering::Relaxed), // Fatal
            self.by_severity[4].load(Ordering::Relaxed), // Catastrophic
            self.recoveries.load(Ordering::Relaxed),
            self.process_terminations.load(Ordering::Relaxed),
            self.panics.load(Ordering::Relaxed),
        )
    }
}

/// 全局统计收集器实例
static COLLECTOR: ExceptionStatisticsCollector = ExceptionStatisticsCollector::new();

/// 获取全局统计收集器
#[must_use]
pub fn get_collector() -> &'static ExceptionStatisticsCollector {
    &COLLECTOR
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_recovery_action_variants() {
        assert_eq!(RecoveryAction::Recovered, RecoveryAction::Recovered);
        assert_ne!(
            RecoveryAction::TerminateProcess(1),
            RecoveryAction::Recovered
        );
    }

    #[test]
    fn test_severity_ordering() {
        assert!(Severity::Info < Severity::Warning);
        assert!(Severity::Warning < Severity::Error);
        assert!(Severity::Error < Severity::Fatal);
        assert!(Severity::Fatal < Severity::Catastrophic);
    }

    #[test]
    fn test_exception_categories() {
        let handler = DivisionByZeroHandler;
        assert_eq!(handler.category(), ExceptionCategory::Arithmetic);
        assert_eq!(handler.name(), "Division By Zero");
    }

    #[test]
    fn test_page_fault_analysis() {
        // 0x04 = bit2 (User) 置位, bit0 (Present) 清零 → 用户态读取不存在的页
        // (原用 0x05, 其 bit0 已置位表示页存在, 与 "Not Present" 断言矛盾; 2026-09-24 UT-06 修正)
        let analysis = PageFaultHandler::analyze_error_code(0x04); // Read + Not Present + User
        assert!(!analysis.present);
        assert_eq!(analysis.access_type, AccessType::Read);
        assert_eq!(analysis.mode, Mode::User);
        assert_eq!(analysis.cause, FaultCause::PageNotPresent);

        // UT-07 (2026-09-26): 注册侧 idt::handlers::page_fault_analysis 的互补场景迁入 —
        // 0x02 = bit1 (Write) 置位, bit0 (Present)/bit2 (User) 清零 ⇒ 内核态写缺页;
        // 与上方 0x04 (Read/User) 输入不同, 属互补而非重复断言.
        let analysis = PageFaultHandler::analyze_error_code(0x02);
        assert!(!analysis.present);
        assert_eq!(analysis.access_type, AccessType::Write);
        assert_eq!(analysis.mode, Mode::Kernel);
        assert_eq!(analysis.cause, FaultCause::PageNotPresent);
    }

    #[test]
    fn test_default_handler() {
        let handler = DefaultHandler::new(7); // #NM
        // 名称口径以 EXCEPTION_NAMES 表为准 (OSDev 命名 "No Coprocessor", 非 Intel "Device Not Available")
        assert_eq!(handler.name(), "No Coprocessor");
        assert_eq!(handler.severity(), Severity::Warning);
    }

    #[test]
    fn test_factory_pattern() {
        let handler0 = create_handler(0); // Division By Zero
        let handler13 = create_handler(13); // GPF
        let handler99 = create_handler(99); // Unknown

        assert_eq!(handler0.name(), "Division By Zero");
        assert_eq!(handler13.name(), "General Protection Fault");
        assert_eq!(handler99.name(), "Unknown");

        // UT-07 (2026-09-26): 注册侧 idt::handlers::factory_pattern 独有断言迁入 —
        // 未知向量 (#99) 须归 ExceptionCategory::Unknown.
        assert_eq!(handler99.category(), ExceptionCategory::Unknown);
    }

    #[test]
    fn test_statistics_collector() {
        let collector = ExceptionStatisticsCollector::new();

        let handler = DivisionByZeroHandler;
        let action = RecoveryAction::TerminateProcess(42);

        collector.record(&handler, &action);

        assert_eq!(collector.total_exceptions.load(Ordering::Relaxed), 1);
        assert_eq!(collector.process_terminations.load(Ordering::Relaxed), 1);
        assert_eq!(collector.by_category[0].load(Ordering::Relaxed), 1); // Arithmetic
    }

    #[test]
    fn test_panic_info_creation() {
        let info = PanicInfo::new("Test panic", 14, 0xDEADBEEF);
        assert_eq!(info.vector, 14);
        assert_eq!(info.rip, 0xDEADBEEF);
        assert_eq!(info.reason, "Test panic");
    }
}
