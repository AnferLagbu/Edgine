// SPDX-License-Identifier: MPL-2.0
//! E 批形状锁: 入口保存的用户 CR3 已从全局单槽迁到 per-CPU.
//!
//! 缺陷形态: 五个用户态入口 (`isr_common` / `irq_common` / `syscall_entry`
//! 显式三处 + `LEGACY_INT_ENTRY` 宏承载 `syscall_handler` / `isr0x82` 两处)
//! 在切内核 CR3 前都写 `.bss` 全局 `USER_CR3_SAVE`;
//! SMP 下另一 CPU 会覆盖该槽, 页 fault handler 回落读取时可能拿到别的地址空间,
//! 把页映射进错误页表并反复缺页.
//!
//! 修复形态 (B 相对完整): `SyscallPerCpu` 追加 `user_cr3` (offset 72);
//! 五个入口统一写 `[gs:USER_CR3_OFF]`; 删除全局符号与 KPTI 对该符号页的锚点;
//! 页 fault handler 仍优先进程 PCB cr3, 仅无进程时回落本核槽位.

use std::fs;
use std::path::PathBuf;

const ASM: &str = "src/kernel/privileged/boot/isr.asm";
const GDT: &str = "src/kernel/privileged/arch/x86_64/gdt.rs";
const MM: &str = "src/kernel/privileged/mm/mod.rs";
const KPTI: &str = "src/kernel/privileged/mm/kpti.rs";
const PF: &str = "src/kernel/privileged/mm/page_fault.rs";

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

#[test]
fn assembly_saves_user_cr3_into_percpu_slot_only() {
    let asm = code_only(&read_src(ASM));
    assert!(
        has(&asm, "USER_CR3_OFF equ 72"),
        "isr.asm 的 USER_CR3_OFF 必须与 SyscallPerCpu.user_cr3 偏移 72 一致"
    );
    assert!(
        !asm.contains("USER_CR3_SAVE"),
        "E 批后 isr.asm 不得再定义或引用全局 USER_CR3_SAVE"
    );
    // 三个显式入口各一处 + LEGACY_INT_ENTRY 宏一处, 宏被 syscall_handler /
    // isr0x82 各实例化一次 ⇒ 运行期仍是五个写点.
    assert_eq!(
        asm.matches("mov [gs:USER_CR3_OFF],").count(),
        4,
        "三个显式入口 + legacy 宏都必须写 per-CPU user_cr3 槽"
    );
    assert_eq!(
        asm.matches("LEGACY_INT_ENTRY").count(),
        3,
        "LEGACY_INT_ENTRY 必须有定义且被 syscall_handler / isr0x82 各调用一次"
    );
    assert!(
        !asm.contains("mov [rel USER_CR3_SAVE]"),
        "入口不得回退到全局 RIP 相对槽"
    );
}

#[test]
fn syscall_percpu_carries_user_cr3_at_offset_72() {
    let gdt = code_only(&read_src(GDT));
    assert!(has(&gdt, "pub user_cr3: u64"));
    assert!(has(&gdt, "pub const USER_CR3_OFFSET: usize = 72;"));
    assert!(has(
        &gdt,
        "const _: () = assert!(core::mem::offset_of!(SyscallPerCpu, user_cr3) == USER_CR3_OFFSET"
    ));
    assert!(has(&gdt, "gdt.syscall.user_cr3 = 0;"));
    assert!(has(&gdt, "ap.syscall.user_cr3 = 0;"));
    assert!(has(&gdt, "pub fn gdt_peek_saved_user_cr3() -> u64"));
    assert!(has(&gdt, "mov {}, gs:[{}]"));
    assert!(has(&gdt, "const USER_CR3_OFFSET"));
}

#[test]
fn page_fault_prefers_process_cr3_then_percpu_slot() {
    let mm = code_only(&read_src(MM));
    assert!(
        !mm.contains("USER_CR3_SAVE_ASM"),
        "mm 不得再声明或读取全局 USER_CR3_SAVE 汇编符号"
    );
    assert!(
        has(&mm, "gdt::gdt_peek_saved_user_cr3()"),
        "x86 回退读取必须走 per-CPU 槽"
    );

    let pf = code_only(&read_src(PF));
    assert!(has(&pf, "process_get_current_cr3()"));
    assert!(has(&pf, "super::read_user_cr3_asm()"));
    let pref = pf
        .find("process_get_current_cr3()")
        .expect("页 fault 必须优先读进程 PCB cr3");
    let fallback = pf
        .find("super::read_user_cr3_asm()")
        .expect("页 fault 必须保留无进程时的入口保存值回退");
    assert!(pref < fallback, "进程 cr3 必须优先于 per-CPU 回退");
}

#[test]
fn kpti_data_page_anchor_is_kernel_root_not_dead_slot() {
    let kpti = code_only(&read_src(KPTI));
    assert!(
        !kpti.contains("USER_CR3_SAVE_ASM"),
        "KPTI 映射锚点不得再引用已删除的全局符号"
    );
    assert!(
        has(&kpti, "KERNEL_ROOT_SAVE_ASM"),
        "KPTI 入口常映射页仍需锚定 KERNEL_ROOT_SAVE 所在页"
    );
    assert!(has(&kpti, "\"KERNEL_ROOT_SAVE KERNEL_BASE\""));
}
