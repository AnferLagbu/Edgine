//! `FdTable` 归属契约测试 (P1-I-01 → DECISION-J 反转)
//!
//! 历史: P1-I-01 (2026-06-16) 将 `FdTable` 从 privileged/proc/process.rs 提取
//! 到 functions/proc/fd_table.rs。DECISION-J (2026-09-13) 按"机制持有的
//! 数据结构归 privileged"统一判据反转迁回 — `FdTable` 是 Process 结构体字段
//! (privileged 进程机制状态)。
//!
//! 静态契约 (反转后口径):
//! 1. `FdTable` 类型定义必须位于 `privileged/proc/fd_table.rs`
//! 2. `privileged/proc/fd_table.rs` 必须 `#![deny(unsafe_code)]`
//! 3. functions 侧为纯 re-export 代理壳, 不重复定义
//! 4. privileged/proc/process.rs 引 privileged 本地路径
//! 5. 核心 API 一致: `alloc_fd` / `get_global_fd` / `close_fd`
//!
//! 主机端测试: 模拟 `FdTable` 行为 (从源码扫描确认, 不直接执行内核代码).

use std::fs;

use edgine::kernel::privileged::config::MAX_OPEN_FILES;
use edgine::kernel::privileged::proc::fd_table::{FIRST_USER_FD, FdTable, MAX_FDS_PER_PROCESS};

fn privileged_fd_table_rs() -> String {
    let path = format!(
        "{}/../src/kernel/privileged/proc/fd_table.rs",
        env!("CARGO_MANIFEST_DIR")
    );
    fs::read_to_string(&path).expect("read privileged/proc/fd_table.rs")
}

fn privileged_process_rs() -> String {
    let path = format!(
        "{}/../src/kernel/privileged/proc/process.rs",
        env!("CARGO_MANIFEST_DIR")
    );
    fs::read_to_string(&path).expect("read privileged/proc/process.rs")
}

fn functions_fd_table_rs() -> String {
    let path = format!(
        "{}/../src/kernel/functions/proc/fd_table.rs",
        env!("CARGO_MANIFEST_DIR")
    );
    fs::read_to_string(&path).expect("read functions/proc/fd_table.rs")
}

#[test]
fn fd_table_defined_in_privileged() {
    // DECISION-J 验收: FdTable 类型定义必须位于 privileged/proc/fd_table.rs
    let src = privileged_fd_table_rs();
    assert!(
        src.contains("pub struct FdTable"),
        "DECISION-J: FdTable 必须定义在 privileged/proc/fd_table.rs"
    );
    assert!(
        src.contains("pub const MAX_FDS_PER_PROCESS"),
        "DECISION-J: MAX_FDS_PER_PROCESS 必须定义在 privileged/proc/fd_table.rs"
    );
}

#[test]
fn fd_table_privileged_module_denies_unsafe() {
    // privileged/proc/fd_table.rs 必须 deny unsafe_code (0 unsafe 机制文件)
    let src = privileged_fd_table_rs();
    assert!(
        src.contains("#![deny(unsafe_code)]"),
        "DECISION-J: privileged/proc/fd_table.rs 必须 #![deny(unsafe_code)]"
    );
}

#[test]
fn fd_table_uses_privileged_irq_spinlock() {
    // FdTable 使用 privileged 提供的 safe API (IrqSpinLock)
    let src = privileged_fd_table_rs();
    assert!(
        src.contains("use crate::privileged::sync::IrqSpinLock"),
        "DECISION-J: FdTable 应使用 privileged::sync::IrqSpinLock"
    );
}

#[test]
fn privileged_process_re_exports_fd_table_locally() {
    // DECISION-J 验收: process.rs 引 privileged 本地路径 (不再是 functions)
    let src = privileged_process_rs();
    assert!(
        src.contains("pub use crate::privileged::proc::fd_table::{FdTable, MAX_FDS_PER_PROCESS}"),
        "DECISION-J: privileged/proc/process.rs 必须 re-export privileged::fd_table"
    );
    assert!(
        !src.contains("crate::functions::proc::fd_table"),
        "DECISION-J: privileged/proc/process.rs 不得再引用 functions::fd_table"
    );
    // 不能有 struct FdTable 重复定义
    let struct_count = src.matches("pub struct FdTable").count();
    assert_eq!(
        struct_count, 0,
        "DECISION-J: privileged/proc/process.rs 不应定义 struct FdTable, 重复 {struct_count} 次"
    );
}

#[test]
fn functions_fd_table_is_pure_reexport_shell() {
    // DECISION-J 验收: functions 侧为纯 re-export 代理壳, 不重复定义
    let src = functions_fd_table_rs();
    assert!(
        src.contains("pub use crate::privileged::proc::fd_table::*;"),
        "DECISION-J: functions/proc/fd_table.rs 必须为 glob re-export 壳"
    );
    let struct_count = src.matches("pub struct FdTable").count();
    assert_eq!(
        struct_count, 0,
        "DECISION-J: functions/proc/fd_table.rs 不应定义 struct FdTable"
    );
}

#[test]
fn fd_table_alloc_first_fit_and_close_behavior() {
    // 行为面：从 FIRST_USER_FD 起 first-fit；close 清槽；再分配复用最小空槽。
    let table = FdTable::new();
    assert_eq!(table.used_count(), 0);
    assert_eq!(table.alloc_fd(100, false), Some(FIRST_USER_FD));
    assert_eq!(table.alloc_fd(101, true), Some(FIRST_USER_FD + 1));
    assert_eq!(table.used_count(), 2);

    assert_eq!(table.get_handle_id(FIRST_USER_FD), Some(100));
    assert_eq!(
        table.get_entry(FIRST_USER_FD + 1),
        Some((101, true)),
        "get_entry 必须同时返回 handle_id 与 cloexec"
    );
    assert!(!table.is_cloexec(FIRST_USER_FD));
    assert!(table.is_cloexec(FIRST_USER_FD + 1));

    assert_eq!(table.close_fd(FIRST_USER_FD), Some(100));
    assert_eq!(table.get_handle_id(FIRST_USER_FD), None);
    assert_eq!(
        table.close_fd(FIRST_USER_FD),
        None,
        "重复 close 必须返回 None"
    );
    assert_eq!(table.used_count(), 1);

    // first-fit：释放出的最小槽必须优先复用。
    assert_eq!(table.alloc_fd(102, false), Some(FIRST_USER_FD));
    assert_eq!(table.get_handle_id(FIRST_USER_FD), Some(102));
}

#[test]
fn fd_table_alloc_is_bounded_by_nofile_limit() {
    // 行为面：RLIMIT_NOFILE 默认 MAX_OPEN_FILES，分配不得越过该上界。
    let table = FdTable::new();
    for i in 0..(MAX_OPEN_FILES - FIRST_USER_FD) {
        let handle = u32::try_from(i).expect("fd 序号必须适配 u32");
        assert_eq!(
            table.alloc_fd(handle, false),
            Some(FIRST_USER_FD + i),
            "第 {i} 个 fd 应按顺序分配"
        );
    }
    assert_eq!(table.used_count(), MAX_OPEN_FILES - FIRST_USER_FD);
    assert_eq!(
        table.alloc_fd(9999, false),
        None,
        "达到 NOFILE 上限必须拒绝"
    );
    const {
        assert!(
            MAX_OPEN_FILES < MAX_FDS_PER_PROCESS,
            "本用例依赖 NOFILE 小于表容量，若配置变更需同步调整断言"
        );
    }
}

#[test]
fn fd_table_set_copy_and_init_behavior() {
    // 行为面：set_fd_at 覆盖语义、copy_from 逐句柄回调、init 清空。
    let src = FdTable::new();
    assert_eq!(src.alloc_fd(7, false), Some(FIRST_USER_FD));
    assert_eq!(src.alloc_fd(8, true), Some(FIRST_USER_FD + 1));

    let dst = FdTable::new();
    let mut seen = Vec::new();
    dst.copy_from(&src, |handle| seen.push(handle));
    assert_eq!(seen, vec![7, 8], "copy_from 必须对每个已占用句柄回调一次");
    assert_eq!(dst.get_entry(FIRST_USER_FD), Some((7, false)));
    assert_eq!(dst.get_entry(FIRST_USER_FD + 1), Some((8, true)));

    // set_fd_at：空槽返回 None；已占用槽返回旧 handle_id。
    assert_eq!(dst.set_fd_at(10, 42, false), None);
    assert_eq!(dst.get_entry(10), Some((42, false)));
    assert_eq!(dst.set_fd_at(10, 43, true), Some(42));
    assert_eq!(dst.get_entry(10), Some((43, true)));
    assert_eq!(dst.set_fd_at(MAX_FDS_PER_PROCESS, 1, false), None);

    dst.init();
    assert_eq!(dst.used_count(), 0);
    assert_eq!(dst.get_all_fds(), Vec::new());
}

#[test]
fn fd_table_user_count_lifecycle_behavior() {
    // 行为面：CLONE_FILES 共享计数，最后一个持有者释放时返回 true。
    let table = FdTable::new(); // 构造方是首个用户
    table.add_user();
    assert!(!table.release_user(), "仍有第二个用户时不得报告最后释放");
    assert!(table.release_user(), "计数归零必须报告最后释放");
}
