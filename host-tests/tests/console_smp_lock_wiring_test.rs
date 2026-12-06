// SPDX-License-Identifier: MPL-2.0
//! 回归: 图形控制台在多核下仍可输出 —— 访问由 `GFX_CONSOLE` 锁串行, 不再有
//! 「仅 BSP 单线程」的口头契约, 也没有 AP 启动前切断可见面的门控.
//!
//! 缺陷形态 (QEMU 抓屏暴露): `mirror_line` 开头查一个 `GFX_CONSOLE_SMP_DISABLED`
//! 总闸, AP 上线前置位后帧缓冲控制台再无输出 —— 多核机器上屏上停在自检图案,
//! 无帧缓冲的真机则失去唯一可见面.
//!
//! 修复形态: active `GfxConsole` 由 `GFX_CONSOLE` 锁内的 VT 槽位表托管,
//! 持锁才拿得到 `&mut`, 因此任意 CPU 都能安全输出; 锁序为 `GFX_CONSOLE` →
//! `GLOBAL_FRAMEBUFFER`, 反向路径不存在.

use std::fs;
use std::path::PathBuf;

const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const SMP_INIT: &str = "src/kernel/privileged/arch/x86_64/smp_init.rs";
const LOCK_ORDER: &str = "scripts/lock_class_order.json";

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

/// 去掉整行注释, 避免文档里对同名函数/标志的叙述被误判为代码.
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

/// `first` 的首次出现早于 `second` 的首次出现.
fn before(hay: &str, first: &str, second: &str) -> bool {
    let hay = norm(hay);
    let (Some(f), Some(s)) = (hay.find(&norm(first)), hay.find(&norm(second))) else {
        return false;
    };
    f < s
}

/// 取 `sig` 首次出现处起、配对花括号包住的函数体 (含花括号).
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
fn console_lives_inside_an_irq_spin_lock() {
    let src = code_only(&read_src(CONSOLE));
    assert!(
        has(&src, "static GFX_CONSOLE: IrqSpinLock<vt::VtTable>"),
        "控制台槽位表必须由锁托管: 锁是唯一访问令牌, 取代 BSP 单线程口头契约"
    );
    assert!(
        !src.contains("AtomicPtr"),
        "不得回退到裸指针 + 原子换址的旧形态"
    );
    assert!(
        !src.contains("unsafe"),
        "锁托管后取 `&mut GfxConsole` 全程 safe, 模块内不应再有 unsafe"
    );
}

#[test]
fn accessors_take_the_console_token_before_the_framebuffer() {
    let src = code_only(&read_src(CONSOLE));

    let blocking = body_of(&src, "fn with_console<F, R>");
    assert!(
        has(blocking, "let mut table = GFX_CONSOLE.lock()"),
        "阻塞访问器必须先取控制台槽位表锁"
    );
    assert!(
        has(blocking, "table.active_console()?"),
        "必须只访问 active VT 的后端, 不能绕过槽位表直接拿实例"
    );
    assert!(
        before(blocking, "GFX_CONSOLE.lock()", "get_framebuffer()"),
        "锁序固定为 GFX_CONSOLE → GLOBAL_FRAMEBUFFER, 不得反向"
    );

    let panicking = body_of(&src, "fn with_console_try<F, R>");
    assert!(
        has(panicking, "GFX_CONSOLE.try_lock()?"),
        "panic 路径必须用 try: 持锁瞬间崩溃时不能自旋"
    );
    assert!(
        has(panicking, "table.active_console()?"),
        "panic 路径同样只取 active VT"
    );
    assert!(
        before(panicking, "GFX_CONSOLE.try_lock()", "try_get_framebuffer()"),
        "panic 路径同样先令牌后帧缓冲"
    );
}

#[test]
fn init_hands_the_console_to_the_lock() {
    let src = code_only(&read_src(CONSOLE));
    let body = body_of(&src, "pub fn gfx_console_init(");
    assert!(
        has(body, "vt::install_boot(console)"),
        "初始化必须把启动控制台装进 VT 1, 之后所有访问都经槽位表锁"
    );
    assert!(
        has(body, "with_console(GfxConsole::resume).is_some()"),
        "就绪判据必须与 mirror_line 同源 (已托管、帧缓冲可取, 且后端 resume 成功)"
    );
}

#[test]
fn smp_gate_is_gone_from_boot_path() {
    let smp = code_only(&read_src(SMP_INIT));
    assert!(
        !smp.contains("disable_gfx_console_for_smp"),
        "AP 启动路径不得再切断可见控制台: 帧缓冲输出已由锁串行"
    );
    let console = code_only(&read_src(CONSOLE));
    assert!(
        !console.contains("GFX_CONSOLE_SMP_DISABLED"),
        "总闸形态已退役, 不得回退"
    );
}

#[test]
fn lock_order_table_registers_the_console_token() {
    let table = read_src(LOCK_ORDER);
    assert!(
        has(&table, "\"name\": \"GFX_CONSOLE\""),
        "新锁必须登记进锁序表, 否则 deadlock_matrix 报未分类取锁点"
    );
    assert!(
        has(&table, "\"level\": 13, \"name\": \"GFX_CONSOLE\""),
        "控制台令牌与帧缓冲锁同属 Driver 层 (13): 同层固定序由实现保证"
    );
}
