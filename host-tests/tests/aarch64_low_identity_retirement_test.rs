//! A-2b: aarch64 TTBR0 低恒等退役的契约锁.
//!
//! ## 背景
//!
//! A-2a 把 TTBR0（`L0_IDMAP`）与 TTBR1（`L0_TABLE`）拆成两张根，但 TTBR0 仍完整
//! 映射 `[0,2GiB)`。A-2b 在 BSP 进入高半区后清掉 `L0_IDMAP[0]`，只给 AP 留一张
//! 2MiB trampoline 根（`.text.boot` + `_ap_boot_info`），AP 进入 `ap_main` 后立刻
//! 切到空根；A-1 的 boot 页表清零改走 TTBR1 高别名。
//!
//! ## 判别力
//!
//! - AP 根重新指回 `L1_IDMAP` 或映射扩到 2MiB 以外 → 第一个用例失败；
//! - `zero_boot_page_tables` 又改回 `start as *mut u8` 低恒等写 → 第一个用例失败；
//! - UART 未先切高别名就 init、或 BSP 未在清零后撤 TTBR0 → 第二个用例失败；
//! - AP 启动槽又用 BSP 当前 TTBR0、或 `ap_main` 不撤低窗 → 第三个用例失败。

use std::fs;

const MMU_RS: &str = "../src/kernel/privileged/arch/aarch64/mmu.rs";
const ENTRY_RS: &str = "../src/kernel/privileged/boot/aarch64/entry.rs";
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
fn ap_trampoline_is_2mib_and_zeroing_uses_high_alias() {
    let mmu = read(MMU_RS);
    for needle in [
        "static mut L0_AP_TRAMP: AlignedPageTable",
        "static mut L1_AP_TRAMP: AlignedPageTable",
        "static mut L2_AP_TRAMP: AlignedPageTable",
        "L0_AP_TRAMP.0[0] =",
        "virt_to_phys((&raw const L1_AP_TRAMP.0).cast::<u64>() as u64) | PT_TYPE_TABLE;",
        "L1_AP_TRAMP.0[1] =",
        "virt_to_phys((&raw const L2_AP_TRAMP.0).cast::<u64>() as u64) | PT_TYPE_TABLE;",
        "L2_AP_TRAMP.0[0] = 0x4000_0000 | PT_TYPE_BLOCK | PT_AF | PT_ATTR_NORMAL | PT_AP_EL1_RW;",
        "pub fn ap_trampoline_ttbr0() -> u64",
        "pub fn retire_ttbr0_identity() -> bool",
        "pub fn ttbr0_maps_address(va: u64) -> bool",
        "at s1e0r, {}",
        "pub fn retire_ap_low_window()",
    ] {
        assert!(mmu.contains(needle), "A-2b AP 低窗契约缺失: {needle}");
    }

    let zero = between(
        &mmu,
        "pub fn zero_boot_page_tables()",
        "pub fn boot_page_tables_zeroed()",
    );
    for needle in [
        "phys_to_virt(start_phys) as *mut u8",
        "ptr::write_bytes(start_alias, 0, len);",
    ] {
        assert!(
            zero.contains(needle),
            "A-2b 清零必须走 TTBR1 高别名: {needle}"
        );
    }
    assert!(
        !zero.contains("start as *mut u8"),
        "A-2b 禁止清零路径继续使用 TTBR0 低恒等"
    );
}

#[test]
fn bsp_retires_after_zeroing_and_uart_is_high_first() {
    let entry = read(ENTRY_RS);
    let high = entry
        .find("uart::switch_to_high_half();")
        .expect("entry 必须在 UART init 前切高别名");
    let init = entry.find("uart::init();").expect("entry 必须初始化 UART");
    assert!(high < init, "A-2b 要求 UART 先切 TTBR1 高别名再 init");

    let zero = entry
        .find("zero_boot_page_tables();")
        .expect("entry 必须清零 boot 页表");
    let retire = entry
        .find("retire_ttbr0_identity()")
        .expect("entry 必须撤 TTBR0 低恒等");
    assert!(zero < retire, "A-2b 要求 boot 页表清零后再撤 TTBR0");
    assert!(
        entry.contains("FATAL: aarch64 TTBR0 low identity still present"),
        "A-2b 要求撤低恒等失败 fail-closed"
    );
    assert!(
        entry.contains("ttbr0_maps_address(0x4008_0000)"),
        "A-2b 要求对内核物理页做 TTBR0 负控制"
    );
}

#[test]
fn ap_boot_slot_uses_trampoline_and_ap_main_retires_low_window() {
    let smp = read(SMP_RS);
    let info = between(&smp, "let info = ApBootInfo {", "let slot = boot_slot();");
    assert!(
        info.contains("ttbr0: super::mmu::ap_trampoline_ttbr0()"),
        "A-2b 要求 AP 启动槽携带 2MiB trampoline 根"
    );
    assert!(
        !info.contains("ttbr0: super::mmu::read_ttbr0()"),
        "A-2b 禁止 AP 复用 BSP 当前（空）TTBR0"
    );

    let ap = between(&smp, "extern \"C\" fn ap_main", "let idx =");
    assert!(
        ap.contains("retire_ap_low_window();"),
        "A-2b 要求 AP 进入 ap_main 后立即撤 2MiB 低窗"
    );
    assert!(
        ap.contains("ttbr0_maps_address(0x4008_0000)"),
        "A-2b 要求 AP 撤低窗后做同样的负控制"
    );
}
