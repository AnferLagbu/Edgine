// SPDX-License-Identifier: MPL-2.0
//! 回归: 会话↔终端绑定 (C2b2) 的接线形状.
//!
//! 端到端由 `scripts/qemu_vt_test.sh` 的 `[CT]` 腿证明 (fork→setsid→TIOCSCTTY
//! 成功、`/dev/tty` 跟随控制终端、后台 `SIG_IGN` 读得 `EAGAIN`、异会话 `EPERM`).
//! 本测试钉住八条结构事实:
//! - `TIOCSCTTY` 在 `arg == 0 → EINVAL` 的通用前置**之前**分流 (它的参数是整数);
//! - 绑定要求调用者是会话 leader (`sid != 0 && sid == tgid`);
//! - 终端侧记控制会话 (`VT_CT_SESSION`), 用 CAS 认领, 是"不抢占"的真相源;
//! - 会话侧记的是 VT 编号 (不是 `dev_t`), 释放时两侧一起还;
//! - `TIOCSPGRP` 与 `tcsetpgrp` 都补上同会话校验;
//! - `/dev/tty` open 只绑控制终端, 无控制终端一律 `ENXIO` (C4 撤销回退);
//! - `SIG_IGN` 与 blocked 同口径放行 (读闸门 / 改前台闸门);
//! - `O_NONBLOCK` 不再在 flags 转换里被丢掉 (非阻塞 tty 读能拿到 `EAGAIN`).

use std::fs;
use std::path::PathBuf;

const FILE_OPS: &str = "src/kernel/functions/fs/file_ops.rs";
const FUNC_SESSION: &str = "src/kernel/functions/proc/session.rs";
const PRIV_SESSION: &str = "src/kernel/privileged/proc/session.rs";
const VT: &str = "src/kernel/privileged/console/vt.rs";
const DEVFS: &str = "src/kernel/functions/fs/devfs.rs";
const IO: &str = "src/kernel/functions/fs/io.rs";
const OPEN: &str = "src/kernel/functions/fs/open.rs";
const ERROR_RS: &str = "src/kernel/privileged/error.rs";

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

fn slice_between<'a>(src: &'a str, from: &str, to: &str) -> &'a str {
    let start = src
        .find(from)
        .unwrap_or_else(|| panic!("找不到起点: {from}"));
    let rest = &src[start..];
    let end = rest.find(to).unwrap_or_else(|| panic!("找不到终点: {to}"));
    &rest[..end]
}

/// `TIOCSCTTY` 的参数是整数标志 (0 合法), 必须在 `arg == 0` 前置之前分流,
/// 否则 `TIOCSCTTY(fd, 0)` 永远 `EINVAL`.
#[test]
fn tiocsctty_dispatches_before_arg_zero_guard() {
    let f = code_only(&read_src(FILE_OPS));
    assert!(has(&f, "const TIOCSCTTY: u64 = 0x540E"));
    let body = slice_between(&f, "pub fn ioctl_syscall", "if arg == 0");
    assert!(has(body, "request == TIOCSCTTY"));
    assert!(has(body, "tty_ctty_ioctl"));
    // 参数只接受 0/1, 其余 EINVAL (Linux 只判 == 1, 但 >1 属于无意义输入).
    let ctty = slice_between(&f, "fn tty_ctty_ioctl", "pub fn ioctl_syscall");
    assert!(has(ctty, "if arg > 1"));
    assert!(has(ctty, "Errno::Einval"));
}

/// 绑定只对会话 leader 开放, 且 `force` 不实现抢占.
#[test]
fn ctty_requires_session_leader() {
    let s = code_only(&read_src(PRIV_SESSION));
    let body = slice_between(
        &s,
        "pub fn bind_controlling_terminal",
        "pub fn current_controlling_vt",
    );
    assert!(has(body, "sid == 0 || sid != u64::from(tgid)"));
    assert!(has(body, "vt_claim_ct_session"));
    // 会话侧写入失败时回滚终端侧认领, 不留半绑定.
    assert!(has(body, "vt_release_ct_session"));
}

/// 终端侧的归属是"不抢占"的真相源: CAS 认领, 幂等同会话, 回收时清 0.
#[test]
fn terminal_side_owns_ct_claim() {
    let v = code_only(&read_src(VT));
    assert!(has(&v, "static VT_CT_SESSION: [AtomicU64; VT_SLOTS]"));
    let claim = slice_between(
        &v,
        "pub(crate) fn claim_ct_session",
        "pub(crate) fn release_ct_session",
    );
    assert!(has(claim, "compare_exchange(0, sid"));
    assert!(has(claim, "|cur| cur == sid"));
    let release = slice_between(&v, "pub(crate) fn release_ct_session", "struct VtSpec");
    assert!(has(release, "compare_exchange(sid, 0"));
    assert!(has(&v, "VT_CT_SESSION[vt as usize].store(0"));
}

/// 会话侧记 VT 编号, 释放时把终端侧归属一起还回去.
#[test]
fn session_records_vt_number() {
    let s = read_src(PRIV_SESSION);
    assert!(has(&s, "本内核存 **VT 编号**"));
    let c = code_only(&s);
    let body = slice_between(
        &c,
        "pub fn release_controlling_terminal",
        "pub fn set_foreground_pgid",
    );
    assert!(has(body, "vt_release_ct_session"));
    // 释放后槽位可复用: 会话与终端的双向记录都必须归零.
    assert!(has(body, "terminal.store(0"));
}

/// `TIOCSPGRP` 与 `tcsetpgrp` 同一套会话校验; 旧的"只判组存在"已退役.
#[test]
fn tiocspgrp_and_tcsetpgrp_check_session() {
    let f = code_only(&read_src(FILE_OPS));
    assert!(has(&f, "fn process_group_in_session"));
    assert!(!has(&f, "fn process_group_exists"));
    let pgrp = slice_between(&f, "fn tty_pgrp_ioctl", "fn ioctl_syscall");
    assert!(has(pgrp, "process_group_in_session"));
    // tcsetpgrp 与 ioctl 同源: 不能只给 ioctl 加校验.
    let p = code_only(&read_src(FUNC_SESSION));
    assert!(has(&p, "process_group_in_session"));
}

/// `/dev/tty` 只绑会话控制终端, 没有控制终端一律 `ENXIO` (Linux `tty_open`).
///
/// C2b2 曾对无控制终端回退 active (为了 init 的引导期探针), C4 撤销: 回退等于
/// 把"随便哪块屏"当控制终端 —— 读会抢 active 的输入环, 写会落到别人的屏上.
/// 端到端由 `scripts/qemu_vt_test.sh` 的 `[VT-USER] no-ct open=-6` 与子进程
/// 控制终端路径共同证明.
#[test]
fn dev_tty_requires_controlling_terminal() {
    let d = code_only(&read_src(DEVFS));
    let body = slice_between(&d, "fn new_opened", "impl Drop for DevFsInode");
    assert!(has(body, "current_controlling_vt"));
    assert!(has(body, "vt_open_at"));
    assert!(
        !has(body, "or_else"),
        "`/dev/tty` 不得回退 active (C4 已撤销): {body}"
    );
    let open = slice_between(&d, "fn fs_open", "fn fs_close");
    assert!(
        has(open, "NoSuchDeviceOrAddress"),
        "无控制终端必须映射成 ENXIO: {open}"
    );
    let e = code_only(&read_src(ERROR_RS));
    assert!(
        has(&e, "NoSuchDeviceOrAddress => Errno::Enxio"),
        "ENXIO 映射缺失: {e}"
    );
}

/// 两个闸门都认 `SIG_IGN`, 与 blocked 同口径放行.
#[test]
fn sig_ign_is_honored_at_both_gates() {
    let io = code_only(&read_src(IO));
    assert!(has(&io, "fn signal_is_ignored"));
    assert!(has(
        &io,
        "get_sigaction(pid, sig) == Some(crate::privileged::proc::SIG_IGN)"
    ));
    let read_gate = slice_between(
        &io,
        "pub(crate) fn tty_read_gate",
        "pub(crate) fn tty_tostop_gate",
    );
    assert!(has(
        read_gate,
        "signal_is_blocked(SIGTTIN) || signal_is_ignored(SIGTTIN)"
    ));
    let tostop = slice_between(&io, "pub(crate) fn tty_tostop_gate", "pub fn read_syscall");
    assert!(has(
        tostop,
        "signal_is_blocked(SIGTTOU) || signal_is_ignored(SIGTTOU)"
    ));
}

/// `O_NONBLOCK` 要活着穿过 flags 转换: 丢掉它, 非阻塞 tty 读会退化成 5 ms 轮询.
#[test]
fn nonblock_survives_open_flag_translation() {
    let o = code_only(&read_src(OPEN));
    assert!(has(&o, "pub const O_NONBLOCK: i32 = 0o4000"));
    let body = slice_between(&o, "fn linux_o_flags_to_vfs", "pub fn open_syscall");
    assert!(has(body, "out |= 0o4000"));
}

/// 会话 leader 退出必须按 Linux `disassociate_ctty(on_exit=1)` 脱挂控制终端:
/// 向**终端侧**前台组先送 `SIGHUP` 再送 `SIGCONT`, 之后清终端前台组并还归属.
///
/// 回归锁的缺陷形态: 旧实现读会话级 `foreground_pgid`, 而该字段自 C2a 起无写入方
/// (恒 0) —— 判据表面成立, 实际**永远不发信号**.
#[test]
fn leader_exit_hangs_up_terminal_foreground_group() {
    let s = code_only(&read_src(PRIV_SESSION));
    // 该函数是文件末函数, 直接从起点切到文末 (code_only 不留尾换行, 不能用 "\n}\n" 收尾).
    let start = s
        .find("pub fn session_leader_exit")
        .expect("必须有 session_leader_exit");
    let body = &s[start..];
    assert!(has(body, "get_controlling_terminal"), "必须先取控制终端");
    assert!(
        has(body, "crate::privileged::console::vt_fg_pgrp"),
        "前台组的目标必须取自终端侧 VT_FG_PGRP"
    );
    assert!(
        !has(body, "get_foreground_pgid(sid)"),
        "不得再读会话级 foreground_pgid (无写入方, 恒 0 ⇒ 空转)"
    );

    let hup = body.find("SIGHUP").expect("必须投递 SIGHUP");
    let cont = body.find("SIGCONT").expect("必须投递 SIGCONT");
    assert!(hup < cont, "SIGHUP 必须先于 SIGCONT (被停止的组要先恢复)");

    let send_at = body.find("do_signal_send_extended").expect("投递点");
    let clear_at = body
        .find("vt_clear_fg_pgrp")
        .expect("脱挂后必须清终端前台组");
    let release_at = body
        .find("release_controlling_terminal")
        .expect("必须释放控制终端");
    assert!(
        send_at < clear_at && clear_at < release_at,
        "投递 → 清前台组 → 还归属"
    );

    // 机制层: "置空" 与 `set_fg_pgrp` 的 `pgid == 0` 拒绝是两件事, 必须分开.
    let vt = code_only(&read_src(VT));
    assert!(has(&vt, "pub(crate) fn clear_fg_pgrp"));
    let console = code_only(&read_src("src/kernel/privileged/console/mod.rs"));
    assert!(has(&console, "pub fn vt_clear_fg_pgrp"));
}
