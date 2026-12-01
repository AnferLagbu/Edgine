// SPDX-License-Identifier: MPL-2.0
//! D 批形状锁: AP 进入 Rust 前已具备 GDT/TSS/IDT/GS.
//!
//! 缺陷形态: BSP 早已把全局 `CACHED_CPU_INDEX_READY` 置 true, 但 AP 的
//! `IA32_GS_BASE` 直到 `gdt_init_ap` 才建立; 同时 AP 的 IDTR 在那之前仍为 0.
//! 这段窗口内若到达 NMI, `isr_common` 会把 `GS=0 / CS=0x08 / CR3=内核`
//! 误判成用户 GS, `swapgs` 后仍读 `gs:[0x10]` → #PF; 更早则直接 triple fault.
//!
//! 修复形态 (B 相对完整): BSP 在 SIPI 前预建 AP GDT/TSS; `trampoline64`
//! 按 GS → LTR → LIDT 的顺序武装运行状态, 然后才 `call ap_entry`; `ap_entry`
//! 不再重复 `lidt`, `gdt_init_ap` 只复核 + 重载 CS.

use std::fs;
use std::path::PathBuf;

const SMP: &str = "src/kernel/privileged/arch/x86_64/smp_init.rs";
const ASM: &str = "src/kernel/privileged/arch/x86_64/trampoline.asm";
const GDT: &str = "src/kernel/privileged/arch/x86_64/gdt.rs";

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

fn before(hay: &str, first: &str, second: &str) -> bool {
    let hay = norm(hay);
    let (Some(f), Some(s)) = (hay.rfind(&norm(first)), hay.find(&norm(second))) else {
        return false;
    };
    f < s
}

#[test]
fn startup_info_carries_gs_base_and_idt_pointer() {
    let smp = code_only(&read_src(SMP));
    assert!(
        has(&smp, "const AP_STARTUP_INFO_SIZE: usize = 72;"),
        "ApStartupInfo 必须按 D 批布局扩到 72 字节"
    );
    assert!(has(&smp, "(*info).gs_base = gs_base;"));
    assert!(has(&smp, "(*info).idt_limit = idt_limit;"));
    assert!(has(&smp, "(*info).idt_base = idt_base;"));
    assert!(
        has(
            &smp,
            "let gdt_ptr = super::gdt::gdt_ptr_for_cpu(cpu_index);"
        ),
        "AP 必须加载自己的 per-CPU GDT, 不能沿用 BSP GDT"
    );
    assert!(
        has(
            &smp,
            "let gs_base = super::gdt::syscall_base_for_cpu(cpu_index);"
        ),
        "GS 基址必须指向该 AP 的 SyscallPerCpu"
    );
}

#[test]
fn trampoline_arms_gs_tss_idt_before_rust() {
    let asm = code_only(&read_src(ASM));
    assert!(
        has(&asm, "SINFO_GS_BASE equ SINFO_BASE + 54;")
            || has(&asm, "SINFO_GS_BASE equ SINFO_BASE + 54"),
        "GS 字段偏移必须与 Rust packed 布局一致 (54)"
    );
    assert!(
        has(&asm, "SINFO_IDT_LIMIT equ SINFO_BASE + 62;")
            || has(&asm, "SINFO_IDT_LIMIT equ SINFO_BASE + 62"),
        "IDT limit 偏移必须与 Rust packed 布局一致 (62)"
    );
    assert!(
        before(&asm, "mov ecx, 0xC0000101", "mov ax, 0x28"),
        "必须先装 GS 基址, 再 LTR"
    );
    assert!(
        before(&asm, "mov ax, 0x28", "lidt [SINFO_IDT_LIMIT]"),
        "必须 LTR 之后再 LIDT, 使 NMI IST 有合法 TSS"
    );
    assert!(
        before(&asm, "lidt [SINFO_IDT_LIMIT]", "call rax"),
        "必须 LIDT 之后再进入 Rust"
    );
    assert!(
        has(&asm, "mov rax, [SINFO_GS_BASE]"),
        "trampoline 必须从启动信息读取 GS 基址"
    );
    assert!(
        has(&asm, "mov ecx, 0xC0000102"),
        "trampoline 必须同时把 IA32_KERNEL_GS_BASE 清零"
    );
}

#[test]
fn ap_entry_does_not_reload_idt() {
    let smp = code_only(&read_src(SMP));
    assert!(
        !has(&smp, "load_idt_on_current_cpu"),
        "AP 入口不得再重复 lidt; IDT 必须由 trampoline 预装"
    );
    assert!(
        has(&smp, "if !super::gdt::gdt_init_ap(cpu_index)"),
        "ap_entry 必须检查 GDT/TSS/GS 复核结果并在失败时放弃上线"
    );
}

#[test]
fn bsp_prebuilds_ap_gdt_before_sipi_and_tlb_publish() {
    let gdt = code_only(&read_src(GDT));
    let alloc = gdt
        .split("pub fn alloc_ap_gdt")
        .nth(1)
        .expect("gdt.rs 必须定义 alloc_ap_gdt");
    let alloc_end = alloc.find("\n}").unwrap_or(alloc.len());
    let alloc = &alloc[..alloc_end];
    assert!(
        has(
            alloc,
            "if !prepare_entry_area(cpu_index) || !prepare_ap_gdt_for_sipi(cpu_index)"
        ),
        "SIPI 前必须同时完成入口区映射与 GDT/TSS 预建"
    );
    assert!(
        has(alloc, "tlb_gen_publish_range_and_shoot(start, end);"),
        "预建/映射完成后仍须发布 entry area 范围 shootdown (C 批契约)"
    );
    assert!(
        before(
            alloc,
            "prepare_ap_gdt_for_sipi(cpu_index)",
            "tlb_gen_publish_range_and_shoot(start, end)"
        ),
        "GDT/TSS 必须在范围 shootdown 之前写好, 远端看到的是完整槽位"
    );
}

#[test]
fn ap_gdt_init_is_verify_only_not_reinit() {
    let gdt = code_only(&read_src(GDT));
    let f = gdt
        .split("pub fn gdt_init_ap")
        .nth(1)
        .expect("gdt.rs 必须定义 gdt_init_ap");
    let end = f.find("\n}").unwrap_or(f.len());
    let f = &f[..end];
    assert!(
        has(f, "let expected_gs = &raw const ap.syscall as u64;"),
        "必须复核 GS 基址指向本槽位 SyscallPerCpu"
    );
    assert!(
        has(f, "crate::privileged::cpu::msr::read_msr(0xC000_0101)"),
        "必须读回 IA32_GS_BASE 而不是盲信 trampoline"
    );
    assert!(has(f, "reload_cs();"), "必须把过渡 CS 重载为 0x08");
    assert!(
        has(f, "verify_cached_cpu_index(cpu_index);"),
        "必须保留逐核 gs:[64] 自校验"
    );
    assert!(
        !has(f, "tss_flush(SELECTOR_TSS)"),
        "gdt_init_ap 不得重复 LTR (TSS 描述符已 busy, 会 #GP)"
    );
    assert!(
        !has(f, "init_gdt_entries"),
        "gdt_init_ap 不得重建 GDT entries, 预建内容必须原样生效"
    );
}
