// SPDX-License-Identifier: MPL-2.0
//! 回归: 帧缓冲控制台接管时必须回放接管之前积在 klog 环形缓冲里的日志.
//!
//! 缺陷形态 (真机试跑暴露): 无串口机器上, `GfxConsole` 建立之前的所有日志只进了
//! 串口与环; 屏上从 `[DISPLAY] GfxConsole initialized` 才开始出字, 早段在屏幕上
//! 整段缺失 —— 这正是「GRUB 之后黑屏, 无从二分」的可见面成因之一.
//! Linux 对应机制: console 注册时按 `CON_PRINTBUFFER` 回放 log buffer.
//!
//! 修复形态: `klog::replay_to_console` 逐行重放环内历史; `gfx_console_init`
//! 返回「控制台是否真正接管到帧缓冲」, `display` 初始化只在为真时回放 (否则
//! `mirror_line` 退回文本控制台, 会把已实时显示过的行重复打一遍). 回放只在
//! 日志锁内取快照, `mirror_line` 在锁外调用, 不引入 `LOG_EMIT` → 控制台锁嵌套边.

use std::fs;
use std::path::PathBuf;

const KLOG: &str = "src/kernel/privileged/klog/mod.rs";
const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const DISPLAY: &str = "src/kernel/privileged/driver/display/mod.rs";

/// 控制台接管 + 条件回放的接线形态.
const GUARDED_REPLAY: &str = "if crate::privileged::console::gfx_console_init(\
alloc::boxed::Box::leak(console)) { crate::privileged::klog::replay_to_console(); }";

/// 回放逐行交付: 整行 (含 `\n`) 交 `mirror_line`, 在日志锁临界区之外.
const REPLAY_SINK: &str = "emit_complete_lines(&buf[..n], &mut |line| { \
crate::privileged::console::mirror_line(line); })";

/// 环快照在日志锁内完成 (与 `klog_output` 同一把锁 + 同一只读口径).
const RING_SNAPSHOT: &str = "let _emit = LOG_EMIT_LOCK.lock(); \
unsafe { &*RING.inner.get() }.copy_from(offset, &mut buf)";

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

/// 去掉整行注释, 避免文档里对同名函数的叙述被误判为代码.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 空白不敏感 (rustfmt 会折行长参数列表).
fn norm(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect::<String>()
}

fn has(hay: &str, needle: &str) -> bool {
    norm(hay).contains(&norm(needle))
}

fn occurrences(hay: &str, needle: &str) -> usize {
    let hay = norm(hay);
    let needle = norm(needle);
    assert!(!needle.is_empty(), "探针不得为空串");
    let mut count = 0usize;
    let mut pos = 0usize;
    while let Some(i) = hay[pos..].find(&needle) {
        count += 1;
        pos += i + needle.len();
    }
    count
}

/// `first` 的首次出现早于 `second` 的首次出现.
fn before(hay: &str, first: &str, second: &str) -> bool {
    let hay = norm(hay);
    let (Some(f), Some(s)) = (hay.find(&norm(first)), hay.find(&norm(second))) else {
        return false;
    };
    f < s
}

#[test]
fn gfx_console_init_reports_whether_takeover_landed() {
    let console = code_only(&read_src(CONSOLE));
    assert!(
        has(
            &console,
            "pub fn gfx_console_init(console: &'static mut GfxConsole) -> bool"
        ),
        "gfx_console_init 必须返回接管结果: 调用方据此决定是否回放历史"
    );
    assert!(
        has(&console, "with_console(GfxConsole::resume).is_some()"),
        "就绪判据必须与 mirror_line 同源 (控制台指针已设、帧缓冲可取, 且 resume 成功)"
    );
}

#[test]
fn display_replays_history_only_after_successful_takeover() {
    let display = code_only(&read_src(DISPLAY));
    assert!(
        has(&display, GUARDED_REPLAY),
        "回放必须被 gfx_console_init 的返回值守住: 接管失败时文本控制台已实时显示过这些行"
    );
    assert_eq!(
        occurrences(&display, "replay_to_console"),
        1,
        "display 初始化只应有一处回放入口"
    );
    assert!(
        before(&display, "gfx_console_init(", "replay_to_console"),
        "回放必须发生在控制台接管之后, 否则行会落进旧控制台"
    );
}

#[test]
fn replay_snapshots_ring_under_log_lock_and_writes_console_outside() {
    let klog = code_only(&read_src(KLOG));
    assert!(
        has(
            &klog,
            "#[cfg(feature = \"host-test\")] pub fn replay_to_console() {}"
        ),
        "host-test 下环不存在, 必须有同签名的空实现以免调用方 cfg 分叉"
    );
    assert!(
        has(&klog, RING_SNAPSHOT),
        "环快照必须在 LOG_EMIT_LOCK 临界区内完成, 且按偏移只读拷贝"
    );
    assert!(
        has(&klog, REPLAY_SINK),
        "整行必须交 mirror_line, 且该调用在日志锁临界区之外"
    );
    assert!(
        before(&klog, "copy_from(offset, &mut buf)", "mirror_line(line)"),
        "先取快照再写控制台: 反序即把控制台锁嵌进日志锁"
    );
}

#[test]
fn replay_consumes_only_complete_lines() {
    let klog = code_only(&read_src(KLOG));
    assert!(
        has(
            &klog,
            "let Some(pos) = bytes[offset..].iter().position(|&b| b == b'\\n')"
        ),
        "回放必须以换行为完整行判据, 不得按固定字长切块直接上屏"
    );
    assert!(
        has(&klog, "offset += if consumed == 0 { n } else { consumed };"),
        "块内无换行 (最旧一行被覆盖截断) 时只丢该块, 不得中断整段回放"
    );
}
