//! K-4/P8: 用户 #PF `rip=0` 取证环形状锁.
//!
//! 锁四件事:
//! 1. syscall 入口环记录入口 `rax`（不是 dispatch 改写后的返回值）；
//! 2. CLEARTID 环在写用户地址之前记录原始地址；
//! 3. 只有 `vector == 14 && user rip < 0x10000` 才追加 P8 现场；
//! 4. 故障栈读取必须走 `copy_from_user`，不得直接解引用用户 RSP。

use std::fs;
use std::path::PathBuf;

fn read_src(rel: &str) -> String {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().expect("repo root");
    fs::read_to_string(root.join(rel)).expect("read source")
}

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_contains(hay: &str, needle: &str, why: &str) {
    assert!(hay.contains(needle), "{why}\n期望包含: {needle}");
}

#[test]
fn syscall_ring_records_entry_nr() {
    let dispatch = code_only(&read_src("src/kernel/privileged/syscall/dispatch.rs"));
    assert_contains(
        &dispatch,
        "forensic::syscall_note(u64::from(pid), f.rax, f.rip, f.rsp)",
        "syscall 入口必须记录 `f.rax`（入口 syscall 号）",
    );
    let forensic = code_only(&read_src("src/kernel/privileged/idt/forensic.rs"));
    assert_contains(
        &forensic,
        "pub fn syscall_note(pid: u64, nr: u64, rip: u64, rsp: u64)",
        "P10-1 环签名必须带 nr",
    );
    assert_contains(
        &forensic,
        "SW_NR[cpu][i].store(nr, Ordering::Relaxed)",
        "P10-1 环必须把入口 nr 落到独立槽位",
    );
}

#[test]
fn clear_tid_ring_precedes_user_write() {
    let robust = code_only(&read_src("src/kernel/privileged/proc/robust.rs"));
    let note = robust.find("clear_tid_note(u64::from(pid), clear_tid)");
    let write = robust.find("write_u32_user(clear_tid, 0)");
    assert!(
        matches!((note, write), (Some(n), Some(w)) if n < w),
        "CLEARTID 必须在写用户地址之前记录原始地址"
    );
    let forensic = code_only(&read_src("src/kernel/privileged/idt/forensic.rs"));
    assert_contains(
        &forensic,
        "CT_TID[cpu][i].store(clear_tid, Ordering::Relaxed)",
        "P10-2 环必须记录原始 CLEARTID 地址",
    );
}

#[test]
fn p8_dump_is_low_rip_gated_and_uses_phys_read() {
    let table = code_only(&read_src("src/kernel/privileged/idt/table.rs"));
    assert_contains(
        &table,
        "if vector == 14 && rip < 0x10000",
        "P8 现场只能在用户低 RIP #PF 触发",
    );
    assert_contains(
        &table,
        "forensic::p8_dump(&*frame)",
        "P8 现场必须由 IDT 异常路径调用",
    );
    let forensic = code_only(&read_src("src/kernel/privileged/idt/forensic.rs"));
    assert_contains(
        &forensic,
        "fn p8_dump_stack(root: u64, rsp: u64)",
        "故障栈窗口必须由独立 helper 读取",
    );
    assert_contains(
        &forensic,
        "let read_phys = |va: u64| -> u64",
        "故障栈必须经页表翻译后直读物理帧",
    );
    assert_contains(
        &forensic,
        "core::ptr::read_volatile(",
        "物理帧读取必须是 volatile，避免编译器合并/省略取证读",
    );
    assert!(
        !forensic.contains("copy_from_user"),
        "故障栈读取不得走 copy_from_user：页缺失会清零整页，抹掉待取证旧栈"
    );
    assert_contains(&forensic, "if rsp >= 64", "栈下方窗口必须防下溢");
    assert_contains(&forensic, "field(b\"q\", word)", "栈字必须逐字打印");
}

#[test]
fn rings_are_percpu_eight_slots_and_stub_signatures_match() {
    let forensic = code_only(&read_src("src/kernel/privileged/idt/forensic.rs"));
    assert_contains(
        &forensic,
        "const SW_CPUS: usize = 4;",
        "P13/P10-1 必须 per-CPU",
    );
    assert_contains(
        &forensic,
        "const SW_N: usize = 8;",
        "P13/P10-1 必须固定 8 槽",
    );
    assert_contains(&forensic, "const CT_CPUS: usize = 4;", "P10-2 必须 per-CPU");
    assert_contains(&forensic, "const CT_N: usize = 8;", "P10-2 必须固定 8 槽");
    assert_contains(
        &forensic,
        "SW_SEQ[cpu].fetch_add(1, Ordering::Relaxed)",
        "syscall 环必须无锁逐次落位",
    );
    assert_contains(
        &forensic,
        "CT_SEQ[cpu].fetch_add(1, Ordering::Relaxed)",
        "CLEARTID 环必须无锁逐次落位",
    );

    let stub = code_only(&read_src("src/kernel/privileged/idt/forensic_stub.rs"));
    assert_contains(
        &stub,
        "pub fn syscall_note(_pid: u64, _nr: u64, _rip: u64, _rsp: u64)",
        "aarch64 占位必须与 x86_64 签名同步",
    );
    assert_contains(
        &stub,
        "pub fn clear_tid_note(_pid: u64, _clear_tid: u64)",
        "aarch64 必须有 CLEARTID 空实现",
    );
    assert_contains(
        &stub,
        "pub fn p8_dump(_frame: &InterruptFrame)",
        "aarch64 必须有 P8 空实现",
    );
}
