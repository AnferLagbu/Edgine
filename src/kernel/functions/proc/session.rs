#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有机制状态访问经 privileged 安全 API.
//! 会话 / 进程组 / 控制终端 — functions 侧 syscall 策略入口
//!
//! ## 分层 (T2 批 2, syscall-followup)
//!
//! 机制留在 privileged (`privileged/proc/session.rs`):
//!   - `SessionManager` / `SESSION_MANAGER` (会话/进程组/控制终端机制状态)
//!   - `proc_setsid/getsid/setpgid/getpgid` (进程组策略, 早于本批迁入)
//!   - `get_foreground_pgid` (前台进程组查询辅助)
//!
//! 本文件新增 syscall 策略: `tcgetpgrp_syscall` / `tcsetpgrp_syscall`.
//!
//! ## DECISION-J 归属反转记录 (2026-09-13)
//!
//! 原定义 (T1-6 于 2026-06-16 自 privileged 迁入) 按统一判据迁回 privileged —
//! 会话/进程组是进程关系机制状态。T2 批 2 再将 tcgetpgrp/tcsetpgrp syscall
//! 策略入口迁回 functions, 机制状态仍归 privileged。

pub use crate::privileged::proc::session::*;

use crate::privileged::syscall::Errno;

/// tcgetpgrp(fd) 策略 — 取该终端的前台进程组
///
/// 归属按 **fd 的终端**解析 (Linux `TIOCGPGRP` 的语义), 不再"忽略 fd 读当前
/// 会话": 非终端 fd → `ENOTTY`, 终端尚未认领 → `EIO`, 正常返回前台组.
#[must_use]
pub fn tcgetpgrp_syscall(fd: i32) -> i64 {
    let Some(vt) = crate::functions::fs::io::tty_vt_of(fd) else {
        return Errno::Enotty.as_ret();
    };
    match crate::privileged::console::vt_fg_pgrp(vt) {
        Some(0) => Errno::Eio.as_ret(),
        Some(pgid) => i64::from(pgid.cast_signed()),
        None => Errno::Enotty.as_ret(),
    }
}

/// tcsetpgrp(fd, pgid) 策略 — 设置该终端的前台进程组
///
/// 与 `TIOCSPGRP` 同一套准入: 后台组调用先收 `SIGTTOU`(`EINTR`, 被屏蔽或
/// `SIG_IGN` 时放行), 目标组必须存在**且属于调用者的会话**.
#[must_use]
pub fn tcsetpgrp_syscall(fd: i32, pgid: i32) -> i64 {
    if pgid <= 0 {
        return Errno::Einval.as_ret();
    }
    let Some(vt) = crate::functions::fs::io::tty_vt_of(fd) else {
        return Errno::Enotty.as_ret();
    };
    if crate::functions::fs::io::tty_tostop_gate(vt) {
        return Errno::Eintr.as_ret();
    }
    let target = pgid.cast_unsigned();
    if !crate::functions::fs::file_ops::process_group_in_session(
        target,
        crate::privileged::proc::current_session_id(),
    ) {
        return Errno::Esrch.as_ret();
    }
    if crate::privileged::console::vt_set_fg_pgrp(vt, target) {
        0
    } else {
        Errno::Einval.as_ret()
    }
}
