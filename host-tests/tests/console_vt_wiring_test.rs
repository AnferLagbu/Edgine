// SPDX-License-Identifier: MPL-2.0
//! 回归: VT 层固定 16 个用户槽位、按需分配, 键盘 Ctrl+Alt+F1..F12 经 softirq 切换.
//!
//! 本测试锁的是接线形状, 不是像素输出:
//! - 0 号保留 dummy, 用户 VT 1..16, 槽位表 17 项;
//! - 新 VT 的 `GfxConsole` 在 VT 表锁外 `try_new`, 失败不 panic;
//! - 切换时旧后端 `suspend`, 新后端 `resume` 并按需重绘;
//! - 键盘 IRQ 只写 pending + raise `SoftirqVec::Console`, 不在 IRQ 里搬屏;
//! - Alt+Left/Right 循环 1..16, `VT_ACTIVATE` 只激活已分配槽位;
//! - `/dev/tty` / `/dev/console` 的 open/drop 维护每 VT 引用计数.

use std::fs;
use std::path::PathBuf;

const VT: &str = "src/kernel/privileged/console/vt.rs";
const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const KEYBOARD: &str = "src/kernel/privileged/driver/input/keyboard.rs";
const INPUT: &str = "src/kernel/privileged/driver/input/mod.rs";
const IRQ: &str = "src/kernel/privileged/irq/mod.rs";
const DEVFS: &str = "src/kernel/functions/fs/devfs.rs";
const FILE_OPS: &str = "src/kernel/functions/fs/file_ops.rs";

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
        has(body, "self.handle_vt_hotkey("),
        "handle_interrupt 必须把热键判定委派给 handle_vt_hotkey"
    );
    assert!(
        !body.contains("vt::switch") && !body.contains("console::"),
        "键盘 IRQ 不得直接搬屏, 只能登记 pending"
    );
    let hotkey = body_of(&kb, "fn handle_vt_hotkey(");
    assert!(
        has(hotkey, "self.modifiers.ctrl_pressed()") && has(hotkey, "self.modifiers.alt_pressed()"),
        "只有 Ctrl+Alt 同时按下才进入 VT 切换"
    );
    assert!(
        has(hotkey, "special_to_vt(special)") && has(hotkey, "super::request_vt_switch(vt)"),
        "F1..F12 必须映射到 VT 号并交给输入层登记"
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
    let en = body_of(&kb, "pub(crate) fn keyboard_enable_irq(");
    assert!(
        has(en, "register_keyboard_irq()"),
        "keyboard_enable_irq 必须调用 IRQ1 注册, 否则键盘事件永远不投递"
    );
    let input = code_only(&read_src(INPUT));
    let input_init = body_of(&input, "pub fn input_init()");
    assert!(
        before(
            input_init,
            "keyboard::keyboard_enable_irq()",
            "mouse::mouse_enable_irq()"
        ),
        "双设备 IRQ 都由 input_init 在初始化收尾阶段打开"
    );
    assert!(
        before(
            input_init,
            "keyboard::keyboard_init()",
            "keyboard::keyboard_enable_irq()"
        ) && before(
            input_init,
            "mouse::mouse_init()",
            "keyboard::keyboard_enable_irq()"
        ),
        "IRQ1 必须等键盘与鼠标 i8042 握手全部结束后再打开, 避免抢走控制应答"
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
fn keyboard_alt_arrows_cycle_all_vts() {
    let kb = code_only(&read_src(KEYBOARD));
    let body = body_of(&kb, "fn handle_vt_hotkey(");
    assert!(
        has(
            body,
            "self.modifiers.alt_pressed() && !self.modifiers.ctrl_pressed()"
        ),
        "Alt+Left/Right 只在未按 Ctrl 时循环, 避免与 Ctrl+Alt+F* 冲突"
    );
    assert!(
        before(body, "SpecialKey::ArrowLeft", "super::request_vt_cycle(-1)")
            && before(body, "SpecialKey::ArrowRight", "super::request_vt_cycle(1)"),
        "Alt+Left/Right 必须分别登记反向/正向循环"
    );

    let input = code_only(&read_src(INPUT));
    assert!(
        has(&input, "pub(crate) const VT_CYCLE_PREV: u8 = 0xFE")
            && has(&input, "pub(crate) const VT_CYCLE_NEXT: u8 = 0xFF"),
        "循环请求必须用 1..=16 之外的哨兵, 不能伪装成目标号"
    );
    assert!(
        has(&input, "PENDING_VT.store(request, Ordering::Release)")
            && has(&input, "irq::raise_softirq(SoftirqVec::Console)"),
        "循环请求同样只写 pending + raise softirq"
    );

    let vt = code_only(&read_src(VT));
    let cycle = body_of(&vt, "fn cycle_target(");
    assert!(
        has(cycle, "if current >= MAX_VTS { 1 } else { current + 1 }")
            && has(cycle, "if current <= 1 { MAX_VTS } else { current - 1 }"),
        "循环必须在 1..=16 首尾相接, 不能越界到 0 或 17"
    );
}

#[test]
fn vt_activate_ioctl_only_activates_existing_slot() {
    let ops = code_only(&read_src(FILE_OPS));
    assert!(
        has(&ops, "const VT_ACTIVATE: u64 = 0x5606"),
        "VT_ACTIVATE 必须使用 Linux ABI 命令号 0x5606"
    );
    assert!(
        has(&ops, "crate::privileged::console::vt_activate(target)"),
        "ioctl 必须调用只激活已分配槽位的入口"
    );
    assert!(
        has(&ops, "Errno::Enxio.as_ret()"),
        "目标未分配时按 Linux 语义返回 ENXIO"
    );
    assert!(
        has(&ops, "of.file().is_terminal()") && has(&ops, "Errno::Enotty.as_ret()"),
        "VT_ACTIVATE 必须拒绝非 tty fd, 不能凭任意 fd 切屏"
    );

    let vt = code_only(&read_src(VT));
    let existing = body_of(&vt, "pub(crate) fn switch_existing(");
    assert!(
        !existing.contains("GfxConsole::try_new"),
        "VT_ACTIVATE 不得触发键盘路径的懒分配"
    );
    assert!(
        has(existing, "table.slots[target as usize].is_none()"),
        "VT_ACTIVATE 必须先确认目标槽位已分配"
    );
}

#[test]
fn tty_open_close_tracks_vt_refcount() {
    let devfs = code_only(&read_src(DEVFS));
    let fs_open = body_of(&devfs, "fn fs_open(");
    assert!(
        has(fs_open, "DevFsInode::new_opened(dev_type, 0)"),
        "tty/console 的 open 路径必须走持有引用的构造"
    );
    let opened = body_of(&devfs, "fn new_opened(");
    assert!(
        has(
            opened,
            "Some(DevKind::Tty) => { let vt = crate::privileged::proc::current_controlling_vt()?;"
        ) && has(opened, "crate::privileged::console::vt_open_at(vt)?")
            && has(
                opened,
                "Some(DevKind::Console) => crate::privileged::console::vt_open()"
            ),
        "/dev/tty 必须只走控制终端路径 (C4), /dev/console 只跟 active"
    );
    assert!(
        !has(opened, "or_else"),
        "/dev/tty 不得回退 active (C4 已撤销该偏差): {opened}"
    );
    assert!(
        has(fs_open, "NoSuchDeviceOrAddress"),
        "无控制终端时 fs_open 必须返回 ENXIO: {fs_open}"
    );
    let drop_impl = body_of(&devfs, "impl Drop for DevFsInode");
    assert!(
        has(drop_impl, "crate::privileged::console::vt_close(vt)"),
        "last close/drop 必须归还 VT 引用"
    );

    let vt = code_only(&read_src(VT));
    assert!(
        has(
            &vt,
            "static VT_USERS: [AtomicU16; VT_SLOTS] = [const { AtomicU16::new(0) }; VT_SLOTS]"
        ),
        "每 VT 引用计数必须是固定槽位数组, 不引入无界状态"
    );
    assert!(
        has(&vt, "static VT_EVER_OPENED: [AtomicBool; VT_SLOTS]"),
        "必须区分从未打开的懒创建 VT 与打开后全部关闭的 VT"
    );
    let acquire = body_of(&vt, "pub(crate) fn acquire_active(");
    assert!(
        has(acquire, "VT_EVER_OPENED[vt as usize].store(true"),
        "tty 首次打开必须留下可回收标记"
    );
    let reap = body_of(&vt, "fn reap_free(");
    assert!(
        has(reap, "VT_EVER_OPENED[idx].load(Ordering::Acquire)"),
        "只有曾被 tty 打开过的槽位才允许按计数回收"
    );
    let release = body_of(&vt, "pub(crate) fn release(");
    assert!(
        has(release, "try_update(") && has(release, "reap_free()"),
        "close 必须递减引用并尝试回收空槽位"
    );
    assert!(
        has(reap, "super::GFX_CONSOLE.try_lock()"),
        "Drop 路径不得在持锁时自旋; 回收失败留到下次切换"
    );
    assert!(
        has(reap, "removed[idx] = table.slots[idx].take()") && has(reap, "drop(removed)"),
        "槽位必须在锁外析构, 避免驱动锁内取内核堆锁"
    );
    assert!(
        has(reap, "for idx in 2..=MAX_VTS as usize"),
        "VT1 永不回收, 0 号 dummy 也不参与"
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
