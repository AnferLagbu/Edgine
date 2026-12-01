// SPDX-License-Identifier: MPL-2.0
//! F 批形状锁: `syscall_handler` / `isr0x82` 统一 legacy int 入口契约.
//!
//! 缺陷形态: 两条入口各自维护 KPTI 序列, handler 运行在用户 GS, 用户帧直接
//! 从入口/IST 栈 `iretq`; E 批把页 fault 回落改为 per-CPU 槽后, handler 内
//! 再触发用户页 fault 会以用户 GS 读 `[gs:USER_CR3_OFF]`.
//!
//! 修复形态: 抽出 `LEGACY_INT_ENTRY` 宏, 用户帧先经 `KERNEL_ROOT_SAVE` 换全局
//! 根、`swapgs` 建立内核 GS、写 per-CPU `user_cr3`, 再切本核 kview; 完整帧搬到
//! 任务内核栈, handler 在 kernel GS + 任务栈运行; 用户出口统一走 trampoline,
//! 内核出口直接 `iretq`. `syscall_handler` 保留符号但不由 IDT 安装; `isr0x82`
//! 仍由 IDT 以 DPL0 / IST3 安装, 用户帧在 Rust 侧 fail-closed.

use std::fs;
use std::path::PathBuf;

const ASM: &str = "src/kernel/privileged/boot/isr.asm";
const IDT_TABLE: &str = "src/kernel/privileged/idt/table.rs";
const IDT_MOD: &str = "src/kernel/privileged/idt/mod.rs";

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

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| {
            let t = l.trim_start();
            !t.starts_with("//") && !t.starts_with(';')
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_whitespace())
        .collect::<String>()
        .replace(",)", ")")
}

fn has(hay: &str, needle: &str) -> bool {
    norm(hay).contains(&norm(needle))
}

fn macro_body<'a>(src: &'a str, header: &str) -> &'a str {
    let start = src
        .find(header)
        .unwrap_or_else(|| panic!("未找到 {header}"));
    let end = src[start..]
        .find("%endmacro")
        .unwrap_or_else(|| panic!("{header} 缺少 %endmacro"));
    &src[start..start + end]
}

#[test]
fn legacy_entry_macro_is_kernel_gs_and_task_stack() {
    let asm = code_only(&read_src(ASM));
    let body = macro_body(&asm, "%macro LEGACY_INT_ENTRY 3");
    assert!(
        has(body, "mov rdx, cr3"),
        "入口必须先保存实际用户 CR3 (rdx 已在帧中)"
    );
    assert!(
        has(body, "mov rax, [rel KERNEL_ROOT_SAVE]"),
        "入口必须经 KERNEL_ROOT_SAVE 常映射页切全局根, 不依赖 GS"
    );
    assert!(
        has(body, "push") && has(body, "mov cr3, rax"),
        "入口必须先切内核根"
    );
    assert!(
        has(body, "swapgs") && has(body, "mov [gs:USER_CR3_OFF], rdx"),
        "入口必须在 swapgs 后写本核 per-CPU user_cr3"
    );
    assert!(
        has(body, "mov rax, [gs:KERNEL_PML4_OFF]") && has(body, "mov cr3, rax"),
        "入口最后必须精化到本核 kview"
    );
    assert!(
        has(body, "mov rdi, [gs:KERNEL_RSP_OFF]") && has(body, "rep movsq"),
        "用户帧必须搬到任务内核栈"
    );
    assert!(
        has(body, "mov [gs:USER_CR3_OFF], rdx"),
        "per-CPU 槽写点必须在宏内"
    );
    assert!(
        !body.contains("USER_CR3_SAVE"),
        "不得回退到全局 USER_CR3_SAVE"
    );
    assert_eq!(
        body.matches("swapgs").count(),
        2,
        "入口/出口各一次 swapgs, handler 内不得再换回用户 GS"
    );
}

#[test]
fn legacy_entry_exit_uses_trampoline_for_user_frame() {
    let asm = code_only(&read_src(ASM));
    let body = macro_body(&asm, "%macro LEGACY_INT_ENTRY 3");
    assert!(
        has(body, "mov rdi, [gs:USER_PML4_OFF]"),
        "用户出口必须读当前进程用户根"
    );
    assert!(
        has(body, "BUILD_TRAMPOLINE_FROM_BASE") && has(body, "jmp kpti_exit_trampoline"),
        "用户出口必须走 per-CPU trampoline"
    );
    assert!(has(body, "iretq"), "内核帧 (0x82 panic) 仍需直接 iretq");
    assert!(
        has(body, "FORENSIC_IRETQ_CHECK"),
        "两条出口都必须保留最终帧校验"
    );
}

#[test]
fn both_legacy_symbols_use_the_same_macro() {
    let asm = code_only(&read_src(ASM));
    assert!(asm.contains("global syscall_handler"));
    assert!(asm.contains("global isr0x82"));
    assert!(has(
        &asm,
        "syscall_handler: LEGACY_INT_ENTRY 0x80, syscall_dispatch_from_frame, 2"
    ));
    assert!(has(
        &asm,
        "isr0x82: LEGACY_INT_ENTRY 0x82, exception_handler, 6"
    ));
}

#[test]
fn idt_keeps_0x82_freg_gate_and_not_syscall_handler() {
    let table = code_only(&read_src(IDT_TABLE));
    assert!(
        has(&table, "state.entries[0x82] = IdtEntry::new_with_ist("),
        "0x82 必须仍由 IDT 安装"
    );
    assert!(has(&table, "IDT_TYPE_TRAP"), "0x82 必须保持 DPL0 trap gate");
    assert!(has(&table, "3, // IDT IST=3"), "0x82 必须保持 IST3");
    assert!(
        !table.contains("syscall_handler"),
        "IDT 不得安装已退役的 syscall_handler"
    );
    assert!(
        table.contains("FREG-USER-FRAME"),
        "0x82 用户帧必须在 Rust 侧 fail-closed"
    );
}

#[test]
fn idt_module_only_declares_the_freg_symbol() {
    let idt = code_only(&read_src(IDT_MOD));
    assert!(idt.contains("fn isr0x82();"));
    assert!(
        !idt.contains("fn syscall_handler();"),
        "syscall_handler 只保留 asm global 符号, Rust 不声明 IDT 入口"
    );
}
