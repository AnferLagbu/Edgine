//! A-2a: aarch64 TTBR0 低恒等根与 TTBR1 高半区根拆分的契约锁.
//!
//! ## 背景
//!
//! A-2 要撤掉 `[0,2GiB)` 低恒等。若 TTBR0/TTBR1 继续共用同一张 L0，清低半区
//! 会同时打断高半区别名；因此 A-2a 先做根表解耦：TTBR0 指向 `L0_IDMAP`（低恒等
//! 保留），TTBR1 指向 `L0_TABLE`（高半区根），并把 `kernel_l0` 锚到 TTBR1。
//! 同时 boot 栈在开 MMU 后切到高半区别名，避免撤低恒等后栈先 fault。
//!
//! ## 判别力
//!
//! - 两处 TTBR 设置重新指回同一张表 → 第一个用例失败；
//! - `kernel_l0` 又改回读 TTBR0 → 第二个用例失败；
//! - start.S 删除 boot 栈高别名切换，或把它放在开 MMU 之前 → 第三个用例失败。

use std::fs;

const START_S: &str = "../src/kernel/privileged/boot/aarch64/start.S";
const MMU_RS: &str = "../src/kernel/privileged/arch/aarch64/mmu.rs";
const VMM_RS: &str = "../src/kernel/privileged/mm/vmm_aarch64.rs";
const SMP_RS: &str = "../src/kernel/privileged/arch/aarch64/smp_init.rs";

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path} failed: {e}"))
}

fn between<'a>(src: &'a str, start: &str, end: &str) -> &'a str {
    let from = src.find(start).unwrap_or_else(|| panic!("missing {start}"));
    let rest = &src[from..];
    let to = rest.find(end).unwrap_or_else(|| panic!("missing {end}"));
    &rest[..to]
}

#[test]
fn ttbr0_and_ttbr1_use_distinct_l0_roots() {
    let mmu = read(MMU_RS);
    for needle in [
        "static mut L0_TABLE: AlignedPageTable",
        "static mut L0_IDMAP: AlignedPageTable",
        "let l1_idmap_desc =",
        "virt_to_phys((&raw const L1_IDMAP.0).cast::<u64>() as u64) | PT_TYPE_TABLE;",
        "L0_TABLE.0[0] = l1_idmap_desc;",
        "L0_IDMAP.0[0] = l1_idmap_desc;",
        "set_ttbr0(virt_to_phys((&raw const L0_IDMAP.0).cast::<u64>() as u64));",
        "set_ttbr1(virt_to_phys((&raw const L0_TABLE.0).cast::<u64>() as u64));",
    ] {
        assert!(mmu.contains(needle), "A-2a 根表拆分契约缺失: {needle}");
    }
}

#[test]
fn kernel_l0_is_anchored_to_ttbr1_and_ap_keeps_both_roots() {
    let vmm = read(VMM_RS);
    let init = between(&vmm, "pub fn init(&self)", "fn alloc_table()");
    assert!(
        init.contains("mrs {}, ttbr1_el1"),
        "A-2a 要求 vmm init 从 TTBR1 取 kernel_l0，不得再取 TTBR0"
    );
    assert!(
        !init.contains("mrs {}, ttbr0_el1"),
        "A-2a 要求 vmm init 不再把 TTBR0 低恒等根存成 kernel_l0"
    );
    assert!(
        init.contains("ptr::write_volatile(kernel_l0_ptr, current_ttbr1);"),
        "A-2a 要求 kernel_l0 = current_ttbr1"
    );

    let smp = read(SMP_RS);
    for needle in [
        "ttbr0: super::mmu::ap_trampoline_ttbr0()",
        "ttbr1: super::mmu::read_ttbr1()",
    ] {
        assert!(
            smp.contains(needle),
            "A-2a/A-2b 要求 AP 启动槽携带独立 TTBR0 根与 TTBR1 高根: {needle}"
        );
    }
}

#[test]
fn boot_stack_switches_to_high_alias_after_mmu_enable() {
    let asm = read(START_S);
    let sctlr = asm
        .find("msr  sctlr_el1, x5")
        .expect("start.S 必须开启 MMU");
    let stack = asm
        .rfind("adrp x0, _boot_stack_top")
        .expect("start.S 必须取 boot 栈地址");
    let high = asm
        .find("movz x1, #0xFFFF, lsl #48")
        .expect("start.S 必须构造 KERNEL_BASE 高别名");
    let sp = asm
        .rfind("mov  sp, x0")
        .expect("start.S 必须把 sp 切到高别名");
    assert!(
        sctlr < stack && stack < high && high < sp,
        "A-2a 要求顺序: 开 MMU → 取 _boot_stack_top → 加 KERNEL_BASE → 写 sp"
    );
}
