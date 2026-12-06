// SPDX-License-Identifier: MPL-2.0
//! 回归: VT 层固定 16 个用户槽位、按需分配, 键盘 Ctrl+Alt+F1..F12 经 softirq 切换.
//!
//! 本测试锁的是接线形状, 不是像素输出:
//! - 0 号保留 dummy, 用户 VT 1..16, 槽位表 17 项;
//! - 新 VT 的 `GfxConsole` 在 VT 表锁外 `try_new`, 失败不 panic;
//! - 切换时旧后端 `suspend`, 新后端 `resume` 并按需重绘;
//! - 键盘 IRQ 只写 pending + raise `SoftirqVec::Console`, 不在 IRQ 里搬屏.

use std::fs;
use std::path::PathBuf;

const VT: &str = "src/kernel/privileged/console/vt.rs";
const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const KEYBOARD: &str = "src/kernel/privileged/driver/input/keyboard.rs";
const INPUT: &str = "src/kernel/privileged/driver/input/mod.rs";
const IRQ: &str = "src/kernel/privileged/irq/mod.rs";

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>()
}

fn has(hay: &str, needle: &str) -> bool {
    norm(hay).contains(&norm(needle))
}

fn before(hay: &str, first: &str, second: &str) -> bool {
    let hay = norm(hay);
    let (Some(f), Some(s)) = (hay.find(&norm(first)), hay.find(&norm(second))) else {
        return false;
    };
    f < s
}

fn body_of<'a>(src: &'a str, sig: &str) -> &'a str {
    let start = src
        .find(sig)
        .unwrap_or_else(|| panic!("找不到函数签名: {sig}"));
    let open = start + src[start..].find('{').expect("函数签名后缺少 `{`");
    let mut depth = 0usize;
    for (i, ch) in src[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open..=open + i];
                }
            }
            _ => {}
        }
    }
    panic!("函数体未闭合: {sig}");
}

#[test]
fn vt_capacity_is_sixteen_user_slots_plus_dummy() {
    let src = code_only(&read_src(VT));
    assert!(
        has(&src, "pub(crate) const MAX_VTS: u8 = 16"),
        "用户 VT 上限必须固定为 16, 不做无界扩容"
    );
    assert!(
        has(
            &src,
            "pub(crate) const VT_SLOTS: usize = MAX_VTS as usize + 1"
        ),
        "0 号保留 dummy, 槽位表必须是 16+1=17 项"
    );
    assert!(
        has(&src, "slots: [Option<Vt>; VT_SLOTS]"),
        "槽位表必须按固定数组存放, 0 号不可分配给用户"
    );
    assert!(
        has(&src, "table.slots[1] = Some(Vt { console })"),
        "启动只创建 VT 1; 其余槽位保持空闲, 等首次切换/申请"
    );
}

#[test]
fn new_vt_is_allocated_lazily_and_fallibly() {
    let src = code_only(&read_src(VT));
    let switch = body_of(&src, "pub(crate) fn switch(");
    assert!(
        has(switch, "if target == 0 || target > MAX_VTS"),
        "切换必须先挡住 0 和越界号"
    );
    assert!(
        has(switch, "GfxConsole::try_new("),
        "运行期新 VT 必须走可失败构造, 不能在用户触发路径上 panic"
    );
    assert!(
        has(switch, "console.invalidate()"),
        "新 VT 网格是空白, 首次 resume 必须重绘, 不能把上一个 VT 留在屏上"
    );
    assert!(
        has(
            switch,
            "table.slots[target as usize] = Some(Vt { console })"
        ),
        "分配成功后才写入槽位"
    );
    let gfx = read_src("src/kernel/privileged/console/gfx_console.rs");
    let grid_try = body_of(&gfx, "fn try_new(");
    assert!(
        has(grid_try, "cells.try_reserve_exact(len).ok()?"),
        "网格分配必须用 try_reserve, 失败返回 None"
    );
    let console_try = body_of(&gfx, "pub(crate) fn try_new(");
    assert!(
        has(console_try, "row_buf.try_reserve_exact(row_bytes).ok()?"),
        "行缓冲分配同样必须可失败"
    );
}

#[test]
fn switch_suspends_old_and_resumes_new() {
    let src = code_only(&read_src(VT));
    let activate = body_of(&src, "fn activate(");
    assert!(
        has(activate, "old_console.suspend()"),
        "切换前旧 VT 必须让出显示权"
    );
    assert!(
        has(activate, "new_console.resume(fb)"),
        "新 VT 必须在帧缓冲锁内 resume, 按需整屏重绘"
    );
    assert!(
        before(activate, "old_console.suspend()", "new_console.resume(fb)"),
        "先 suspend 旧 VT, 再 resume 新 VT"
    );
    assert!(
        has(activate, "table.active = target"),
        "只有 suspend/resume 都完成才更新 active"
    );
}

#[test]
fn keyboard_ctrl_alt_fkeys_only_raise_softirq() {
    let kb = code_only(&read_src(KEYBOARD));
    let body = body_of(&kb, "pub fn handle_interrupt(");
    assert!(
        has(body, "self.modifiers.ctrl_pressed()") && has(body, "self.modifiers.alt_pressed()"),
        "只有 Ctrl+Alt 同时按下才进入 VT 切换"
    );
    assert!(
        has(body, "special_to_vt(special)") && has(body, "super::request_vt_switch(vt)"),
        "F1..F12 必须映射到 VT 号并交给输入层登记"
    );
    assert!(
        !body.contains("vt::switch") && !body.contains("console::"),
        "键盘 IRQ 不得直接搬屏, 只能登记 pending"
    );
    let map = body_of(&kb, "fn special_to_vt(");
    assert!(
        has(map, "SpecialKey::F1 => Some(1)") && has(map, "SpecialKey::F12 => Some(12)"),
        "F1..F12 必须直达 VT 1..12"
    );
}

#[test]
fn keyboard_irq1_is_registered_and_routed() {
    let kb = code_only(&read_src(KEYBOARD));
    let init = body_of(&kb, "pub extern \"C\" fn keyboard_init(");
    assert!(
        has(init, "register_keyboard_irq()"),
        "keyboard_init 必须调用 IRQ1 注册, 否则键盘事件永远不投递"
    );

    let route = body_of(&kb, "fn register_keyboard_irq(");
    assert!(
        has(route, "register_irq(1, entry, \"ps2-keyboard\", 0)"),
        "IRQ1 必须装 IDT handler"
    );
    assert!(
        has(route, "route_intx_irq(1, IRQ_BASE + 1, apic_id)"),
        "ACPI/IOAPIC 路径必须写 IRQ1 重定向表项; 只 enable_irq 不会建立路由"
    );
    assert!(
        before(
            route,
            "register_irq(1, entry, \"ps2-keyboard\", 0)",
            "route_intx_irq(1, IRQ_BASE + 1, apic_id)"
        ),
        "先装 IDT handler, 再建立 IOAPIC 路由"
    );
    assert!(
        has(route, "IdtManager::enable_irq(1)"),
        "路由成功后必须解除 IRQ1 屏蔽"
    );
}

#[test]
fn pending_vt_is_consumed_by_console_softirq() {
    let input = code_only(&read_src(INPUT));
    let request = body_of(&input, "pub(crate) fn request_vt_switch(");
    assert!(
        has(request, "PENDING_VT.store(vt, Ordering::Release)"),
        "IRQ 侧只写 pending 目标号"
    );
    assert!(
        has(request, "irq::raise_softirq(SoftirqVec::Console)"),
        "IRQ 侧只 raise Console softirq"
    );

    let vt = code_only(&read_src(VT));
    let handler = body_of(&vt, "fn console_softirq(");
    assert!(
        has(handler, "input::take_pending_vt()") && has(handler, "switch(target)"),
        "softirq 必须取走 pending 并执行切换"
    );
    assert!(
        has(
            &vt,
            "irq::open_softirq(SoftirqVec::Console, console_softirq)"
        ),
        "Console 向量必须在启动期注册处理程序"
    );

    let irq = code_only(&read_src(IRQ));
    assert!(
        has(&irq, "Console = 9") && has(&irq, "const MAX_SOFTIRQS: usize = 11"),
        "Console 向量必须占 9 号位, 处理程序表容量同步扩到 11"
    );

    let console = code_only(&read_src(CONSOLE));
    assert!(
        has(&console, "vt::register_softirq()"),
        "控制台接管成功后才注册 VT 切换 softirq"
    );
}
