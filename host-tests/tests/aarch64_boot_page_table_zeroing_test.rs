//! A-1: aarch64 三页 boot 页表退役后的物理清零契约锁.
//!
//! ## 背景
//!
//! `boot/aarch64/start.S` 在 `.bootbss` 建 `_boot_l0/_boot_l1/_boot_l2` 三页
//! 引导页表；`entry()` 调 `mmu::init()` 在 `.bss` 重建运行时表并重装
//! TTBR0/TTBR1 后，这三页不再被任何硬件/软件路径引用，但一直留在内核映像中。
//! A-1 要求像 x86 K-1f 一样物理清零，并在 UART 可用后做写结果 + 读回自检。
//!
//! ## 判别力
//!
//! - `start.S` 丢失 `boot_page_tables_start/end` 导出 → 第一个用例失败；
//! - `mmu.rs` 删除清零/读回入口或边界校验 → 第一个用例失败；
//! - `entry.rs` 把清零移到 `mmu::init()` 之前或 `uart::init()` 之后 → 第二个用例失败；
//! - 删除 fatal 分支或成功里程碑 → 第二个用例失败.

use std::fs;

const START_S: &str = "../src/kernel/privileged/boot/aarch64/start.S";
const MMU_RS: &str = "../src/kernel/privileged/arch/aarch64/mmu.rs";
const ENTRY_RS: &str = "../src/kernel/privileged/boot/aarch64/entry.rs";
const LINK_LD: &str = "../src/kernel/privileged/link/aarch64.ld";

fn read(path: &str) -> String {
    fs::read_to_string(path).unwrap_or_else(|e| panic!("read {path} failed: {e}"))
}

/// 三页 boot 页表边界必须由汇编导出，清零入口必须存在且做严格范围校验.
#[test]
fn boot_page_tables_exported_and_zeroing_entry_present() {
    let asm = read(START_S);
    for needle in [
        ".global boot_page_tables_start",
        "boot_page_tables_start:",
        ".global boot_page_tables_end",
        "boot_page_tables_end:",
        ".global _boot_l0",
        "_boot_l0:",
        ".global _boot_l1",
        "_boot_l1:",
        ".global _boot_l2",
        "_boot_l2:",
    ] {
        assert!(
            asm.contains(needle),
            "A-1 要求 start.S 导出三页 boot 页表边界: 缺少 {needle}"
        );
    }

    let mmu = read(MMU_RS);
    let ld = read(LINK_LD);
    for needle in [
        "boot_page_tables_start_alias = _kernel_base + boot_page_tables_start",
        "boot_page_tables_end_alias = _kernel_base + boot_page_tables_end",
    ] {
        assert!(
            ld.contains(needle),
            "A-1 要求 aarch64.ld 暴露 boot 页表边界的高半区别名: 缺少 {needle}"
        );
    }
    for needle in [
        "BOOT_PAGE_TABLES_PAGES: usize = 3",
        "boot_page_tables_range()",
        "boot_page_tables_start_alias",
        "boot_page_tables_end_alias",
        "virt_to_phys(",
        "pub fn zero_boot_page_tables() -> bool",
        "pub fn boot_page_tables_zeroed() -> bool",
        "let start_alias = phys_to_virt(start_phys) as *mut u8;",
        "ptr::write_bytes(start_alias, 0, len);",
        "let start_alias = phys_to_virt(start_phys) as *const u8;",
        "ptr::read_volatile(start_alias.add(offset))",
        "DIRECT_MAP_LIMIT",
    ] {
        assert!(
            mmu.contains(needle),
            "A-1 要求 mmu.rs 保留清零/读回/边界校验契约: 缺少 {needle}"
        );
    }
}

/// 清零必须发生在 `mmu::init()` 之后、`uart::init()` 之前，且失败 fail-fast.
#[test]
fn entry_zeroes_after_mmu_before_uart_and_fails_fast() {
    let src = read(ENTRY_RS);
    let mmu = src
        .find("mmu::init();")
        .expect("entry.rs 必须调用 mmu::init()");
    let zero = src
        .find("zero_boot_page_tables();")
        .expect("entry.rs 必须在 mmu::init 后调用 zero_boot_page_tables()");
    let uart = src
        .find("uart::init();")
        .expect("entry.rs 必须调用 uart::init()");
    assert!(
        mmu < zero,
        "清零必须在 mmu::init() 之后（TTBR 已切到运行时表）"
    );
    assert!(
        zero < uart,
        "清零必须在 uart::init() 之前，避免 UART 可用前留下未验证窗口"
    );
    for needle in [
        "[BOOT] aarch64 boot page tables zeroed",
        "[BOOT] FATAL: aarch64 boot page tables not zeroed",
        "boot_page_tables_zeroed()",
    ] {
        assert!(
            src.contains(needle),
            "A-1 要求 entry.rs 保留清零成功里程碑/失败停机/读回自检: 缺少 {needle}"
        );
    }
}
