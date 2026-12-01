// SPDX-License-Identifier: MPL-2.0
//! K-2 批量 pin 写入形状锁.
//!
//! 口径来源: `docs/plan/decision-d-kview-retirement.md` K-2 —— `user_proc.rs`
//! 的 exec 初始栈写入必须先按目标页批量 `pin_user_page_in`, 全部 pin 成功后才
//! 经直射区别名写入; 失败路径零写入; 写路径不得回退到裸
//! `vmm_get_physical_in_table` + `KERNEL_BASE` 别名直写.

use std::fs;
use std::path::PathBuf;

const USER_PROC_RS: &str = "src/kernel/privileged/proc/user_proc.rs";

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

/// 去掉整行注释: 锁定项是代码形态, 不是注释里不许提旧实现.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn norm(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn assert_contains(hay: &str, needle: &str, why: &str) {
    let hay = norm(hay);
    let needle = norm(needle);
    assert!(
        hay.contains(&needle),
        "{why}\n  期望包含: {needle}\n  实际片段: {}",
        hay.chars().take(500).collect::<String>()
    );
}

fn assert_absent(hay: &str, needle: &str, why: &str) {
    let hay = norm(hay);
    let needle = norm(needle);
    assert!(!hay.contains(&needle), "{why}\n  不应出现: {needle}");
}

/// 取 `name` 所在函数从首个 `{` 到配对 `}` 的源码 (已剥注释).
fn fn_body(src: &str, name: &str) -> String {
    let start = src
        .find(name)
        .unwrap_or_else(|| panic!("函数 {name} 不存在 (形态漂移?)"));
    let bytes: Vec<char> = src[start..].chars().collect();
    let mut depth = 0usize;
    let mut begun = false;
    let mut out = String::new();
    for c in &bytes {
        out.push(*c);
        match c {
            '{' => {
                depth += 1;
                begun = true;
            }
            '}' if begun => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    assert!(begun, "函数 {name} 未找到函数体");
    out
}

#[test]
fn batch_writer_pins_every_page_before_direct_copy() {
    let code = code_only(&read_src(USER_PROC_RS));
    let body = fn_body(&code, "fn write_user_bytes_in_table");
    assert_contains(
        &body,
        "pin_user_page_in(cr3, va, true)",
        "批量写必须按目标页调用 pin_user_page_in",
    );
    assert_contains(
        &body,
        "try_reserve_exact(pages)",
        "必须先为全部目标页预留 pin 槽再开始 pin",
    );
    assert_contains(
        &body,
        "for pin in pins { pin.unpin(); }",
        "失败路径必须统一退钉",
    );
    assert_contains(
        &body,
        "pin.phys().to_virt().0",
        "写入必须经直射区别名, 不得走裸物理地址",
    );
    assert_contains(
        &body,
        "copy_nonoverlapping",
        "批量写必须用一次区间拷贝完成页内写入",
    );
    assert_absent(&body, "vmm_get_physical_in_table", "写路径不得回退到裸翻译");
    assert_absent(&body, "KERNEL_BASE", "写路径不得走 KERNEL_BASE 别名直写");
    assert_absent(
        &body,
        "write_unaligned",
        "写路径不得回到逐字 unaligned 直写",
    );
}

#[test]
fn stack_builder_writes_kernel_buffer_then_one_batched_commit() {
    let code = code_only(&read_src(USER_PROC_RS));
    let body = fn_body(&code, "pub unsafe fn setup_user_stack_in_table");
    assert_contains(
        &body,
        "let mut stack = alloc::vec![0u8; total];",
        "exec 初始栈必须先在纯内核缓冲里构造",
    );
    assert_contains(
        &body,
        "raw::write_user_bytes_in_table(cr3, stack_base, &stack)",
        "完整栈镜像必须经一次批量 pin 写入目标页表",
    );
    assert_contains(
        &body,
        "stack_write_u64(&mut stack, stack_base",
        "argc/argv/envp/auxv 必须写入内核缓冲, 不逐字翻译用户页",
    );
    assert_absent(&body, "raw::write_user_byte(", "不得再逐字节写目标用户页");
    assert_absent(&body, "raw::write_user_u64(", "不得再逐字写目标用户页");
}

#[test]
fn old_raw_translation_write_helpers_are_retired() {
    let code = code_only(&read_src(USER_PROC_RS));
    assert_absent(
        &code,
        "pub fn write_user_byte(",
        "旧的裸翻译写助手必须删除, 防止被重新接线",
    );
    assert_absent(
        &code,
        "pub fn write_user_u64(",
        "旧的裸翻译写助手必须删除, 防止被重新接线",
    );
    assert_absent(
        &code,
        "let phys = vmm_get_physical_in_table(cr3",
        "不得留下按 cr3 裸翻译后直写的旧形态",
    );
}

#[test]
fn strvec_copy_reads_old_space_into_kernel_buffer_only() {
    let code = code_only(&read_src(USER_PROC_RS));
    let body = fn_body(&code, "fn write_strvec_string");
    assert_contains(
        &body,
        "copy_from_user(&mut dst[..len - 1], src, len - 1)",
        "源字符串必须经 copy_from_user 从旧地址空间读入内核缓冲",
    );
    assert_contains(&body, "stack.get_mut(rel..end)", "目标必须是内核栈镜像缓冲");
    assert_contains(&body, "*last = 0", "字符串末尾必须补 NUL");
    assert_absent(&body, "write_user", "字符串路径不得直接写目标用户页");
}
