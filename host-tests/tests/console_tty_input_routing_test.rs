// SPDX-License-Identifier: MPL-2.0
//! 回归: 键盘输入按 VT 归属分队列, 标准流不再是 syscall 旁路.
//!
//! 本测试锁的是接线形状 (真按键由 `scripts/qemu_vt_test.sh` 的 `sendkey h` 腿
//! 证明), 钉住五条:
//! - 键盘 IRQ 只投递到 **active** VT 的输入环, 驱动里没有第二份私有字节队列;
//! - 输入环是固定容量数组 + 关中断锁, 满即丢新字节, 不做无界扩容;
//! - `/dev/console` 读 active VT, `/dev/tty` 读 open 时绑定的 VT, 空环 EAGAIN;
//! - syscall 层的 fd 0 键盘旁路已撤, 阻塞由终端 fd 的 `EAGAIN` + 有界睡眠承担;
//! - init 用真实 fd 装 0/1/2 (`open("/dev/console")` + `dup2` ×3).

use std::fs;
use std::path::PathBuf;

const KEYBOARD: &str = "src/kernel/privileged/driver/input/keyboard.rs";
const VT: &str = "src/kernel/privileged/console/vt.rs";
const DEVFS: &str = "src/kernel/functions/fs/devfs.rs";
const IO: &str = "src/kernel/functions/fs/io.rs";
const INIT: &str = "src/user/init-test/src/main.rs";
const STARTUP: &str = "src/user/init-common/src/lib.rs";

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

/// 去掉行注释, 避免把文档里的"反例描述"当成代码断言.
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

/// 取 `from` 起、到 `to` 之前的一段 (用于隔离单个函数/分支).
fn slice_between<'a>(src: &'a str, from: &str, to: &str) -> &'a str {
    let start = src
        .find(from)
        .unwrap_or_else(|| panic!("找不到起点: {from}"));
    let rest = &src[start..];
    let end = rest.find(to).unwrap_or_else(|| panic!("找不到终点: {to}"));
    &rest[..end]
}

#[test]
fn keyboard_irq_feeds_active_vt_queue_only() {
    let kb = code_only(&read_src(KEYBOARD));

    // 扫描码转 ASCII 后只走 VT 输入环; 驱动私有的 KeyboardBuffer 已退役.
    let decode = slice_between(&kb, "push_input_active(ascii)", "fn read_char");
    assert!(
        has(decode, "push_input_active(ascii)"),
        "键盘 IRQ 必须把字节投给 active VT"
    );
    assert!(
        !has(&kb, "struct KeyboardBuffer"),
        "驱动不得保留第二份字节队列 (双队列 = 双真相源)"
    );
    assert!(!has(&kb, "self.buffer.push"), "驱动不得再写私有缓冲");

    // legacy 字节接口读同一份队列, 不另开旁路.
    let read_char = slice_between(&kb, "pub fn read_char()", "fn get_modifiers");
    assert!(
        has(read_char, "pop_input_active()"),
        "read_char 必须取 active VT 环"
    );

    // 清缓冲/查询也按 active VT.
    assert!(has(&kb, "clear_input(active())"));
    assert!(has(&kb, "input_pending(active())"));
}

#[test]
fn vt_input_ring_is_fixed_capacity_irq_safe() {
    let vt = code_only(&read_src(VT));

    // 固定容量数组 + 关中断锁: IRQ 路径不分配、不扩容.
    assert!(has(
        &vt,
        "static VT_INPUT: IrqSpinLock<[InputRing; VT_SLOTS]>"
    ));
    assert!(has(&vt, "pub(crate) const VT_INPUT_CAPACITY: usize = 64"));
    assert!(
        !has(
            slice_between(&vt, "struct InputRing", "impl InputRing"),
            "Vec"
        ),
        "输入环不得使用堆分配"
    );

    // 非法编号 fail-closed: 0 号 dummy 与越界都不接受.
    let push = slice_between(
        &vt,
        "pub(crate) fn push_input(vt: u8",
        "pub(crate) fn push_input_active",
    );
    assert!(has(push, "if vt == 0 || vt > MAX_VTS"));
    assert!(has(push, "ring.push(byte)"));

    // 投递入口只有一个: active VT.
    let push_active = slice_between(
        &vt,
        "pub(crate) fn push_input_active",
        "pub(crate) fn pop_input(",
    );
    assert!(has(push_active, "push_input(active(), byte)"));

    // 读路径按编号取, 空环返回 None, 不睡眠 (睡眠属 syscall 层).
    let input_read = slice_between(&vt, "pub fn read_input(vt: u8", "pub fn input_pending");
    assert!(has(input_read, "ring.pop()"));
    assert!(!has(input_read, "sleep"), "输入环读取不得在锁内睡眠");

    // 槽位回收时清空输入环, 新 VT 读不到上一轮残留.
    let reap = slice_between(&vt, "fn reap_free()", "fn activate(");
    assert!(has(reap, "clear_input(vt)"));
}

#[test]
fn devfs_read_follows_linux_vt_ownership() {
    let dev = code_only(&read_src(DEVFS));
    let dev_read = slice_between(&dev, "pub fn read(", "pub fn write(dev_type");

    // Console 跟随 active, Tty 用 open 时绑定号; 两者都不"猜".
    assert!(has(
        dev_read,
        "let active = crate::privileged::console::active_vt().ok_or(KernelError::NoDevice)?;"
    ));
    assert!(has(
        dev_read,
        "let bound = vt.ok_or(KernelError::InvalidArgument)?;"
    ));
    assert!(has(dev_read, "read_vt_input(active, buf)"));
    assert!(has(dev_read, "read_vt_input(bound, buf)"));

    // 空环 EAGAIN: Inode::read 在 fd 表锁内跑, 不能在那里睡眠.
    let helper = slice_between(&dev, "fn read_vt_input(", "if n == 0");
    assert!(has(helper, "read_input(vt, buf)"));
    assert!(has(&dev, "Err(KernelError::WouldBlock)"));

    // legacy 路径 (无绑定信息) 对 Tty fail-closed, 不退回读 active.
    let devfile_read = slice_between(
        &dev,
        "pub fn read(dev: DevFile",
        "pub fn write(dev: DevFile",
    );
    assert!(has(
        devfile_read,
        "DevfsData::read(dev.kind as u8, None, buf)"
    ));
}

#[test]
fn syscall_layer_has_no_stdio_bypass() {
    let io = code_only(&read_src(IO));

    // fd 0 不再直读键盘控制器.
    assert!(
        !has(&io, "read_keyboard_byte"),
        "syscall 层不得保留 fd 0 键盘旁路"
    );
    assert!(!has(&io, "fd == 0 && !has_entry"), "stdin 必须是真实 fd");

    // 终端空环的阻塞语义: 只在 syscall 层睡眠重试.
    let wait = slice_between(
        &io,
        "fn wait_tty_eagain(fd: i32)",
        "pub fn read_syscall(fd: i32",
    );
    assert!(has(
        wait,
        "of.is_terminal() && of.flags & O_NONBLOCK_BIT == 0"
    ));
    assert!(has(wait, "crate::privileged::timer::sleep_ns(5_000_000)"));
    assert!(
        has(&io, "|| wait_tty_eagain(fd)"),
        "read 循环必须把终端 EAGAIN 接到等待"
    );
}

#[test]
fn init_installs_stdio_as_real_fds() {
    let init = code_only(&read_src(INIT));
    let startup = code_only(&read_src(STARTUP));

    // install_stdio 已下沉到启动原语 lib; 探针与 _start 次序仍在 init-test.
    let install_at = startup
        .find("fn install_stdio()")
        .unwrap_or_else(|| panic!("找不到 install_stdio: {STARTUP}"));
    let install = &startup[install_at..];
    assert!(has(install, "b\"/dev/console\\0\""));
    assert!(has(install, "let fd = fs_open(PROBE_CONSOLE, O_RDWR, 0);"));
    assert!(
        has(install, "ok &= dup2_fd(fd, target) == target;"),
        "0/1/2 必须逐个 dup2 成真实 fd"
    );
    assert!(has(install, "[STDIO] PASS: fd 0/1/2 -> /dev/console"));

    // 顺序: 先挂 /dev 再装 stdio, 装完才跑依赖 stdin 的探针.
    let start = slice_between(&init, "pub extern \"C\" fn _start", "pipe_probe()");
    let mount_at = start.find("dev_mount();").expect("缺少 dev_mount 调用");
    let stdio_at = start
        .find("install_stdio();")
        .expect("缺少 install_stdio 调用");
    let probe_at = start
        .find("kbd_read_probe(")
        .expect("缺少 kbd_read_probe 调用");
    assert!(mount_at < stdio_at, "/dev 必须先挂好");
    assert!(stdio_at < probe_at, "stdio 必须先装好");

    // 键盘探针读的是 fd 0, 且真的阻塞等一个字节.
    let probe = slice_between(
        &init,
        "fn kbd_read_probe",
        "fn vt_user_probe(enabled: bool)",
    );
    assert!(has(probe, "let n = fs_read(0, &mut buf);"));
    assert!(has(probe, "[KBD-IN] wait"));
}
