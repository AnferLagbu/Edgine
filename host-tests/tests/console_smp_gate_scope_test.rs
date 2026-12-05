// SPDX-License-Identifier: MPL-2.0
//! 回归: SMP 门控只关帧缓冲控制台, 不波及其它可见输出面.
//!
//! 缺陷形态 (QEMU 抓屏暴露): `disable_gfx_console_for_smp` 置位后 `mirror_line`
//! 在函数开头整体早退, 帧缓冲与 VGA 文本控制台一起被切断 —— 多核机器上屏上输出
//! 停在 AP 上线那一刻 (`VFS ready` / `GfxConsole initialized` / `Entering Ring 3`
//! 全缺), 而无帧缓冲的真机反而因此失去唯一可见面.
//!
//! 修复形态: 门控留在两个帧缓冲访问器 (`with_console` / `with_console_try`) 内,
//! `mirror_line` 不再自查; 帧缓冲没写成时照常落 `vga_text::write_bytes`, 其
//! `SCREEN` 是 `IrqSpinLock`, 跨核安全.

use std::fs;
use std::path::PathBuf;

const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";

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
fn mirror_line_no_longer_checks_the_smp_flag() {
    let src = code_only(&read_src(CONSOLE));
    let body = body_of(&src, "pub fn mirror_line(");
    assert!(
        !body.contains("GFX_CONSOLE_SMP_DISABLED"),
        "mirror_line 不得自查 SMP 门控: 那会把文本控制台一起切断"
    );
    assert!(
        has(body, "let gfx_written = core::str::from_utf8(line)"),
        "帧缓冲那条腿仍应先试 UTF-8, 再经 with_console 输出"
    );
    assert!(
        has(body, "if !gfx_written { vga_text::write_bytes(line); }"),
        "帧缓冲没写成 (含门控关闭) 时必须落文本控制台"
    );
    assert!(
        has(body, "with_console(|c, fb| c.write_str(fb, s)).is_some()"),
        "可见面次序必须是帧缓冲优先, 文本兜底"
    );
}

#[test]
fn framebuffer_accessors_keep_the_gate() {
    let src = code_only(&read_src(CONSOLE));
    for sig in ["fn with_console<F, R>", "fn with_console_try<F, R>"] {
        let body = body_of(&src, sig);
        assert_eq!(
            occurrences(body, "GFX_CONSOLE_SMP_DISABLED.load(Ordering::Acquire)"),
            1,
            "{sig} 是帧缓冲访问器, SMP 门控必须留在它内部 (且只有一处)"
        );
    }
    assert_eq!(
        occurrences(&src, "GFX_CONSOLE_SMP_DISABLED.load"),
        2,
        "门控只应有两个读取点 (两个帧缓冲访问器), 多出的一处会重新切断文本控制台"
    );
}

#[test]
fn disable_for_smp_only_flips_the_flag() {
    let src = code_only(&read_src(CONSOLE));
    let body = body_of(&src, "pub fn disable_gfx_console_for_smp(");
    assert!(
        has(
            body,
            "GFX_CONSOLE_SMP_DISABLED.store(true, Ordering::Release)"
        ),
        "切门必须落在单一标志上 (Release, 与读取侧 Acquire 配对)"
    );
    assert!(
        !body.contains("vga_text") && !body.contains("supersede"),
        "切门不得波及文本控制台: 那是无帧缓冲机器上 AP 上线后唯一的可见面"
    );
}
