//! `rt_sigreturn` 固定跳板页形状锁（`x86_64` / aarch64）。
//!
//! 根因：信号返回跳板曾被写到用户栈（`thread_stack`/BSS 数据页）。BSS 是 NX，
//! 执行跳板触发 instruction-fetch #PF；页故障处理器把它当数据缺页反复“修复”，
//! 形成逐页 TLB shootdown 风暴，x86 e2e 永远到不了 `[tcp] Listening`。
//!
//! 锁定契约：`x86_64` 跳板必须是固定、只读可执行的独立页；不得再复制到用户栈。

const SIGNAL: &str = include_str!("../../src/kernel/privileged/proc/signal.rs");
const USER_PROC: &str = include_str!("../../src/kernel/privileged/proc/user_proc.rs");

use edgine::kernel::privileged::proc::signal::{
    SIGRETURN_TRAMPOLINE, SIGRETURN_TRAMPOLINE_ADDR, SIGRETURN_TRAMPOLINE_SIZE,
};

#[test]
fn sigreturn_trampoline_has_fixed_executable_page() {
    assert!(
        SIGNAL.contains("pub const SIGRETURN_TRAMPOLINE_ADDR: u64 = 0x0050_0000;"),
        "跳板必须固定在 0x500000（USER_CODE_BASE 与 heap base 之间的独立页）"
    );
    assert!(
        USER_PROC.contains("pub fn map_sigreturn_trampoline(cr3: u64) -> bool"),
        "必须由进程侧负责映射固定跳板页"
    );
    assert!(
        USER_PROC.contains("PageFlags::PRESENT | PageFlags::USER"),
        "跳板页必须是 PRESENT|USER 且不带 NX/WRITABLE"
    );
    assert!(
        !USER_PROC.contains("PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE"),
        "跳板页不得映射为可写"
    );
}

#[test]
fn trampoline_code_matches_syscall_abi() {
    // 跳板不是“有个固定地址”就算数: 机器码必须是真的 rt_sigreturn 序列.
    assert_eq!(SIGRETURN_TRAMPOLINE_ADDR, 0x0050_0000);
    assert_eq!(SIGRETURN_TRAMPOLINE_SIZE, SIGRETURN_TRAMPOLINE.len());
    #[cfg(target_arch = "x86_64")]
    assert_eq!(
        SIGRETURN_TRAMPOLINE,
        [0xB8, 0x0F, 0x00, 0x00, 0x00, 0x0F, 0x05],
        "x86_64 跳板必须是 mov eax,15; syscall"
    );
    #[cfg(target_arch = "aarch64")]
    assert_eq!(
        SIGRETURN_TRAMPOLINE,
        [0x68, 0x11, 0x80, 0xD2, 0x01, 0x00, 0x00, 0xD4],
        "aarch64 跳板必须是 movz x8,#139; svc #0"
    );
}

#[test]
fn signal_return_does_not_copy_trampoline_to_stack() {
    assert!(
        SIGNAL.contains("let trampoline_addr = SIGRETURN_TRAMPOLINE_ADDR;"),
        "两架构的 handler 返回地址都必须指向固定跳板页"
    );
    assert!(
        !SIGNAL.contains("copy_to_user(\n        trampoline_addr,"),
        "信号投递不得再把跳板代码复制到用户栈"
    );
}
