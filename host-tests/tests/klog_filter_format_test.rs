// SPDX-License-Identifier: MPL-2.0
//! 日志体系一致性回归锁: 两套宏统一走级别过滤、本地包装不绕过分类、前缀列宽一致、
//! 启动期不重复打印配置表.
//!
//! 这些缺陷在原实现上均存在: `slog!` / `klog_pmm!` / `klog_slab!` 等直接调用
//! 未过滤的 `klog::log`, 使 `klog_set_level` 对约 180 处 functions 调用点和 MM
//! 包装失效, 且 PMM/SLAB 日志错误归入 `[KERN]`; `[ERR] ` / `[DBG] ` 自带尾随空格
//! 与拼接分隔符叠加产生双空格; `config::init()` 先打摘要又自动打印 ASCII 表格.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

/// 去掉整行注释后再做源码形状断言, 避免注释中的历史说明造成假绿.
fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// 截取 `macro_rules! <name>` 的完整定义块 (按花括号配对).
fn macro_block<'a>(src: &'a str, name: &str) -> &'a str {
    let header = format!("macro_rules! {name}");
    let start = src
        .find(&header)
        .unwrap_or_else(|| panic!("未找到宏定义 {name}"));
    let open = start
        + src[start..]
            .find('{')
            .unwrap_or_else(|| panic!("{name} 缺少宏体"));
    let mut depth = 0usize;
    for (offset, ch) in src[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open..=open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("{name} 宏体大括号不配对");
}

/// 截取函数定义体 (按花括号配对).
fn function_body<'a>(src: &'a str, header: &str) -> &'a str {
    let start = src
        .find(header)
        .unwrap_or_else(|| panic!("未找到函数 {header}"));
    let open = start
        + src[start..]
            .find('{')
            .unwrap_or_else(|| panic!("{header} 缺少函数体"));
    let mut depth = 0usize;
    for (offset, ch) in src[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return &src[open..=open + offset];
                }
            }
            _ => {}
        }
    }
    panic!("{header} 函数体大括号不配对");
}

#[test]
fn slog_macro_uses_level_filtered_entry() {
    let src = code_only(&read_src("src/kernel/privileged/mod.rs"));
    let body = macro_block(&src, "slog");
    assert!(
        body.contains("klog::log_filtered("),
        "slog! 必须走 log_filtered, 否则 functions 层日志绕过 klog_set_level"
    );
    assert!(
        !body.contains("klog::log("),
        "slog! 不得直通未过滤的 klog::log"
    );
}

#[test]
fn local_klog_wrappers_use_filtered_macros_and_correct_category() {
    let cases = [
        (
            "src/kernel/privileged/mm/pmm.rs",
            "klog_pmm",
            "klog_info!(Memory,",
        ),
        (
            "src/kernel/privileged/mm/slab.rs",
            "klog_slab",
            "klog_info!(Memory,",
        ),
        (
            "src/kernel/privileged/sgeg/api.rs",
            "klog_pwm",
            "klog_warn!(Security,",
        ),
        (
            "src/kernel/privileged/proc/scheduler.rs",
            "klog_sched_warn",
            "klog_warn!(Process,",
        ),
    ];
    for (path, name, expected) in cases {
        let src = code_only(&read_src(path));
        let body = macro_block(&src, name);
        assert!(
            body.contains(expected),
            "{name} 应走 {expected} (过滤 + 正确分类), 实测宏体: {body}"
        );
        assert!(
            !body.contains("klog_ffi!"),
            "{name} 不得经 klog_ffi! 直通未过滤的 klog::log"
        );
    }
}

#[test]
fn level_prefix_columns_are_single_space() {
    let src = code_only(&read_src("src/kernel/privileged/klog/mod.rs"));
    let body = function_body(&src, "fn prefix(&self) -> &[u8]");
    for needle in [
        "Self::Debug => b\"[DBG ]\"",
        "Self::Info => b\"[INFO]\"",
        "Self::Note => b\"[NOTE]\"",
        "Self::Warn => b\"[WARN]\"",
        "Self::Error => b\"[ERR ]\"",
        "Self::Crit => b\"[CRIT]\"",
    ] {
        assert!(body.contains(needle), "级别前缀列宽不统一: 缺少 {needle}");
    }
    assert!(
        !body.contains("b\"[ERR] \"") && !body.contains("b\"[DBG] \""),
        "级别前缀不得自带尾随空格, 否则与拼接分隔符叠加成双空格"
    );
}

#[test]
fn klog_ffi_macro_and_safe_helpers_respect_level_filter() {
    let klog = code_only(&read_src("src/kernel/privileged/klog/mod.rs"));
    let ffi = macro_block(&klog, "klog_ffi");
    assert!(
        ffi.contains("klog::log_filtered(") && !ffi.contains("klog::log("),
        "klog_ffi! 三个级别臂必须走 log_filtered, 不得绕过 klog_set_level"
    );
    for header in [
        "pub fn log_info(cat: LogCategory, args: core::fmt::Arguments<'_>)",
        "pub fn log_err(cat: LogCategory, args: core::fmt::Arguments<'_>)",
    ] {
        let body = function_body(&klog, header);
        assert!(
            body.contains("log_filtered("),
            "{header} 必须走 log_filtered, 保持普通 Rust 日志入口同一过滤口径"
        );
    }
}

#[test]
fn config_init_does_not_duplicate_table_banner() {
    let src = code_only(&read_src("src/kernel/privileged/config/mod.rs"));
    let body = function_body(&src, "pub fn init()");
    assert!(
        !body.contains("print_config_table()"),
        "config::init() 已打印精简摘要, 不得再自动输出 ASCII 表格造成重复横幅"
    );
    assert!(
        body.contains("Edgine configuration: cpus={}/{} irq={} proc={} threads={}/{} page={} apic={} ioapic={}"),
        "config::init() 必须以普通 key=value 日志行输出配置摘要"
    );
    assert!(
        body.contains("capabilities: smp={} preempt={} kaslr={} kpti={} freg={}"),
        "config::init() 必须保留 capabilities 普通日志行供门禁断言"
    );
    assert!(
        !body.contains("====") && !body.contains("  CPUs:") && !body.contains("  Caps:"),
        "config::init() 不得退回多行对齐表格或 ==== 横幅"
    );
    assert!(
        src.contains("pub fn print_config_table()"),
        "按需诊断入口 print_config_table 应保留"
    );
}
