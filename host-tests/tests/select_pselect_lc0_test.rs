//! LC-0-c 宿主侧判据: `select`/`pselect6` ABI 与等待核心接线
//!
//! 三条线:
//! 1. **行为**: `nfds` 越界 `EINVAL`、`timeval`/`timespec`/二元组坏指针 `EFAULT`、
//!    空集合 + NULL 超时在无进程上下文时立即返回 (不假睡);
//! 2. **常量**: `MAX_SELECT_FDS` 与 `FD_SETSIZE` 对齐;
//! 3. **形状锁**: dispatch 的 `SYS_POLL`/`SYS_SELECT`/`SYS_PSELECT6` 必须是三条
//!    独立臂 (不能再共用 poll 的参数布局), `select` 走统一等待核心, `pselect6`
//!    解析二元组并经 `with_temporary_sigmask` 包裹.
//!
//! 真实位图读写与超时窗口需用户态内存与 tick, 由 LC-0-d 的 `[COMPAT]` 腿负责.

use std::fs;
use std::path::Path;

use edgine::kernel::functions::fs::select;
use edgine::kernel::privileged::syscall::Errno;

/// 越界用户指针 (`>= USER_ADDR_MAX`): 被 `check_user_buf` 拒绝而非解引用.
const BAD_USER_PTR: u64 = 0x8000_0000_0000_0000;

// ============================================================================
// 1. 行为
// ============================================================================

/// `nfds` 超出 `FD_SETSIZE` 或为负: `EINVAL` (不做静默截断).
#[test]
fn select_rejects_out_of_range_nfds() {
    assert_eq!(
        select::select_syscall(select::MAX_SELECT_FDS + 1, 0, 0, 0, 0),
        Errno::Einval.as_ret()
    );
    assert_eq!(
        select::select_syscall(-1, 0, 0, 0, 0),
        Errno::Einval.as_ret()
    );
}

/// 空集合 + NULL 超时: 宿主侧无当前进程, 立即返回 0 (不无限睡).
#[test]
fn select_empty_sets_without_process_context_returns_zero() {
    assert_eq!(select::select_syscall(0, 0, 0, 0, 0), 0);
    assert_eq!(select::pselect6_syscall(0, 0, 0, 0, 0, 0), 0);
}

/// 坏的 `timeval` / `timespec` 指针: `EFAULT`, 不进入等待.
#[test]
fn select_bad_timeout_pointer_reports_efault() {
    assert_eq!(
        select::select_syscall(0, 0, 0, 0, BAD_USER_PTR),
        Errno::Efault.as_ret()
    );
    assert_eq!(
        select::pselect6_syscall(0, 0, 0, 0, BAD_USER_PTR, 0),
        Errno::Efault.as_ret()
    );
}

/// 坏的 pselect6 二元组指针: `EFAULT`.
#[test]
fn pselect6_bad_sigmask_tuple_reports_efault() {
    assert_eq!(
        select::pselect6_syscall(0, 0, 0, 0, 0, BAD_USER_PTR),
        Errno::Efault.as_ret()
    );
}

// ============================================================================
// 2. 常量
// ============================================================================

/// `MAX_SELECT_FDS` 必须是 `FD_SETSIZE` (1024); 改小会静默丢高号 fd.
#[test]
fn max_select_fds_matches_fd_setsize() {
    assert_eq!(select::MAX_SELECT_FDS, 1024);
}

// ============================================================================
// 3. 形状锁: 源码契约
// ============================================================================

/// 提取 `src` 中列首 `pub fn` 起始的顶层函数体 (至下一个列首 `pub fn`/`fn` 前).
fn pub_fn_body<'a>(src: &'a str, sig: &str) -> &'a str {
    let start = src
        .find(sig)
        .unwrap_or_else(|| panic!("未找到函数签名: {sig}"));
    let rest = &src[start + sig.len()..];
    let mut end = rest.len();
    for pat in ["\npub fn ", "\nfn "] {
        if let Some(i) = rest.find(pat) {
            end = end.min(i + 1);
        }
    }
    &src[start..start + sig.len() + end]
}

/// 去空白后的归一文本 (rustfmt 换行不影响判据).
fn flat(body: &str) -> String {
    body.chars().filter(|c| !c.is_whitespace()).collect()
}

/// dispatch 必须把 `poll` / `select` / `pselect6` 拆成三条独立臂.
#[test]
fn dispatch_separates_poll_select_pselect6() {
    let path = Path::new("../src/kernel/functions/syscall/dispatch.rs");
    let src = fs::read_to_string(path).expect("读取 dispatch.rs 失败");
    let body = pub_fn_body(&src, "fn dispatch_fs_fileops");

    assert!(
        flat(body).contains("SYS_POLL=>"),
        "SYS_POLL 必须有独立臂:\n{body}"
    );
    assert!(
        flat(body).contains("SYS_SELECT=>"),
        "SYS_SELECT 必须有独立臂 (不再与 poll 共用参数布局):\n{body}"
    );
    assert!(
        flat(body).contains("SYS_PSELECT6=>"),
        "SYS_PSELECT6 必须有真实 dispatch 入口:\n{body}"
    );
    assert!(
        !flat(body).contains("SYS_POLL|SYS_SELECT"),
        "旧的共用臂必须删除:\n{body}"
    );
}

/// `select_common` 必须走统一等待核心, 且无效 fd 报 `EBADF`.
#[test]
fn select_common_uses_wait_core_and_reports_ebadf() {
    let path = Path::new("../src/kernel/functions/fs/select.rs");
    let src = fs::read_to_string(path).expect("读取 functions/fs/select.rs 失败");
    let body = pub_fn_body(&src, "fn select_common");

    assert!(
        flat(body).contains("poll_wait::wait_for_events("),
        "select 必须复用 LC-0-a 等待核心:\n{body}"
    );
    assert!(
        flat(body).contains("Errno::Ebadf"),
        "集合中无效 fd 必须报 EBADF (POSIX):\n{body}"
    );
    assert!(
        flat(body).contains("read_set.write_back()"),
        "必须把位图写回用户:\n{body}"
    );
    assert!(
        flat(body).contains("register_poll_fds(&register_fds,pid)"),
        "等待期间必须按聚合后的 fd 列表登记:\n{body}"
    );
}

/// `pselect6` 必须解析 `{sigmask, sigsetsize}` 二元组并临时替换屏蔽字.
#[test]
fn pselect6_parses_sigmask_tuple_and_wraps_wait() {
    let path = Path::new("../src/kernel/functions/fs/select.rs");
    let src = fs::read_to_string(path).expect("读取 functions/fs/select.rs 失败");
    let body = pub_fn_body(&src, "pub fn pselect6_syscall");

    assert!(
        flat(body).contains("SigMaskArg::default()"),
        "第 6 参必须按二元组结构读:\n{body}"
    );
    assert!(
        flat(body).contains("with_temporary_sigmask("),
        "等待必须包在临时信号掩码里:\n{body}"
    );
    assert!(
        flat(body).contains("select_common("),
        "pselect6 与 select 必须共用同一等待路径:\n{body}"
    );
}
