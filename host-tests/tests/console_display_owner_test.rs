// SPDX-License-Identifier: MPL-2.0
//! 回归: 图形控制台有明确的显示权令牌, 且后端可挂起/恢复.
//!
//! P0 目标形态: `GfxConsole` 不再是「全局唯一实例 = 永远拥有屏幕」, 而是
//! `DISPLAY_OWNER` 裁决下的一个后端; `resume` 成功才认领显示, `suspend` 让出,
//! 恢复时从 RAM 网格整屏重绘. 本测试锁住这条状态机的接线形状, 防止后续 VT/KMS
//! 改动把它退回「初始化即永久占用」的旧形态.

use std::fs;
use std::path::PathBuf;

const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const GFX: &str = "src/kernel/privileged/console/gfx_console.rs";

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

/// 去掉整行注释, 避免文档里对同名函数/字段的叙述被误判为代码.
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
fn display_owner_is_a_token_not_an_implicit_global() {
    let src = code_only(&read_src(CONSOLE));
    assert!(
        has(
            &src,
            "static DISPLAY_OWNER: AtomicU8 = AtomicU8::new(DisplayOwner::Unclaimed as u8)"
        ),
        "必须有显式显示权令牌; 未认领是默认态"
    );
    let mirror = body_of(&src, "pub fn mirror_line(");
    assert!(
        has(mirror, "display_owner() == DisplayOwner::Gfx"),
        "mirror_line 必须先看令牌再碰帧缓冲: 未认领时走文本/串口兜底"
    );
    assert!(
        before(
            mirror,
            "display_owner() == DisplayOwner::Gfx",
            "with_console("
        ),
        "令牌判定必须早于控制台/帧缓冲访问"
    );
}

#[test]
fn init_claims_display_only_after_resume_succeeds() {
    let src = code_only(&read_src(CONSOLE));
    let body = body_of(&src, "pub fn gfx_console_init(");
    assert!(
        has(body, "with_console(GfxConsole::resume).is_some()"),
        "接管判据必须是 resume 成功, 而不是仅存进槽位"
    );
    assert!(
        has(
            body,
            "DISPLAY_OWNER.store(DisplayOwner::Gfx as u8, Ordering::Release)"
        ),
        "resume 成功后才置显示权令牌"
    );
    assert!(
        before(body, "GfxConsole::resume", "DISPLAY_OWNER.store"),
        "先 resume 再认领: 失败时不得把屏幕判给图形控制台"
    );
    assert!(
        before(body, "DISPLAY_OWNER.store", "vga_text::supersede()"),
        "文本控制台只能在图形控制台真正接管后让位"
    );
}

#[test]
fn backend_suspends_and_repaints_on_resume() {
    let src = code_only(&read_src(GFX));
    let struct_body = body_of(&src, "pub struct GfxConsole");
    assert!(
        has(struct_body, "active: bool"),
        "后端必须记录自己当前是否持有显示权"
    );
    assert!(
        has(struct_body, "needs_repaint: bool"),
        "挂起后必须记录恢复时需要重绘"
    );

    let new_body = body_of(&src, "pub(crate) fn try_new(");
    assert!(
        has(new_body, "active: false") && has(new_body, "needs_repaint: false"),
        "新控制台初始为未激活、无需重绘: 首次 resume 不得擦掉自检图案"
    );

    let suspend = body_of(&src, "pub(crate) fn suspend(");
    assert!(
        has(suspend, "self.active = false") && has(suspend, "self.needs_repaint = true"),
        "suspend 必须让出显示权并标记恢复重绘"
    );

    let resume = body_of(&src, "pub(crate) fn resume(");
    assert!(
        has(resume, "if self.needs_repaint")
            && has(resume, "self.repaint(fb)")
            && has(resume, "self.needs_repaint = false")
            && has(resume, "self.active = true"),
        "resume 必须先按需整屏重绘, 再置 active"
    );
}

#[test]
fn panic_reclaim_leaves_normal_mode_and_writes_while_suspended() {
    let src = code_only(&read_src(GFX));
    let panic = body_of(&src, "pub fn panic_reclaim(");
    assert!(
        has(panic, "self.suspend()"),
        "panic 接管前必须结束正常模式, 之后的 resume 必须重绘而不是沿用旧屏"
    );
    assert!(
        before(panic, "self.suspend()", "PANIC_MODE.store"),
        "先让出显示权, 再进入 panic 模式"
    );
    // 档 A 起显示权判据下沉为“形参里有没有 Framebuffer”: 挂起时 putchar_impl
    // 传 `None`, 由 putchar_core 置 `needs_repaint`, 不再在 impl 里直接写网格.
    let putchar = body_of(&src, "fn putchar_impl(");
    assert!(
        has(
            putchar,
            "let backend = if self.active { Some(fb) } else { None };"
        ) && has(putchar, "self.putchar_core(backend, ch, allow_scroll)"),
        "挂起时必须把 None 作为后端传下去 (后台写不碰显存由类型保证)"
    );
    let core = body_of(&src, "fn putchar_core(");
    assert!(
        has(core, "if backend.is_none() { self.needs_repaint = true; }"),
        "挂起期间若有字符落下, 必须在核心路径标记恢复重绘"
    );
}
