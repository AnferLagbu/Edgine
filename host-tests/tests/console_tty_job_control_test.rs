// SPDX-License-Identifier: MPL-2.0
//! 回归: tty 作业控制 (C2a) 的接线形状.
//!
//! 本测试锁接线形状, 端到端由 `scripts/qemu_vt_test.sh` 的 `[JC]` 腿证明
//! (后台读 SIGTTIN→EINTR / `TIOCSPGRP` 移交后前台读按键). 钉住六条:
//! - 前台组是**终端**属性 (每 VT 一个原子字), 不是会话属性, 且不做堆分配;
//! - `TIOCGPGRP`/`TIOCSPGRP` 判终端、判用户指针、未认领返回 `EIO`;
//! - 后台读的闸门在 VFS 分发**之前**, 且尊重 `SIGTTIN` 屏蔽;
//! - 后台改前台走 `SIGTTOU`, 目标组必须存在;
//! - tty open 认领前台组 / 槽位回收清前台组;
//! - 用户库 `SYS_GETPGID` 常量与内核同号 (曾经错成 111, 取组号恒返 ENOSYS).

mod common;

use std::path::PathBuf;

const VT: &str = "src/kernel/privileged/console/vt.rs";
const CONSOLE: &str = "src/kernel/privileged/console/mod.rs";
const FILE_OPS: &str = "src/kernel/functions/fs/file_ops.rs";
const IO: &str = "src/kernel/functions/fs/io.rs";
const DEVFS: &str = "src/kernel/functions/fs/devfs.rs";
const SESSION: &str = "src/kernel/functions/proc/session.rs";
const INIT: &str = "src/user/init-test/src/main.rs";
const USERLIB: &str = "src/user/lib/src/sys";
const KERNEL_TYPES: &str = "src/kernel/privileged/syscall/types.rs";

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    common::read_source_tree(&p)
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

#[test]
fn foreground_pgrp_lives_on_the_terminal_not_the_session() {
    let vt = code_only(&read_src(VT));
    assert!(has(&vt, "static VT_FG_PGRP: [AtomicU32; VT_SLOTS]"));
    assert!(
        !has(slice_between(&vt, "static VT_FG_PGRP", ";"), "Vec"),
        "前台组表必须是固定容量数组, 不做堆分配"
    );
    // 只读一个原子字: 读路径每字符都要过闸门, 不能为它取 VT 表锁.
    let get = slice_between(
        &vt,
        "pub(crate) fn fg_pgrp(vt: u8)",
        "pub(crate) fn set_fg_pgrp",
    );
    assert!(has(get, "VT_FG_PGRP[vt as usize].load(Ordering::Acquire)"));
    assert!(
        !has(get, "GFX_CONSOLE"),
        "取前台组不得进入控制台锁 (每字符热路径)"
    );
    // 认领只对无主终端生效 (compare_exchange 0).
    let claim = slice_between(&vt, "pub(crate) fn claim_fg_pgrp", "struct VtSpec");
    assert!(has(claim, "compare_exchange(0, pgid"));
    // 槽位回收把前台组一起清掉, 新 VT 不会继承上一轮的前台.
    let reap = slice_between(&vt, "fn reap_free()", "fn activate(");
    assert!(has(reap, "VT_FG_PGRP[vt as usize].store(0"));
}

#[test]
fn tiocgpgrp_and_tiocspgrp_follow_linux_rules() {
    let ops = code_only(&read_src(FILE_OPS));
    assert!(has(&ops, "const TIOCGPGRP: u64 = 0x540F"));
    assert!(has(&ops, "const TIOCSPGRP: u64 = 0x5410"));

    // 两路共用一套准入, 故只留一个组合分支 + 一个 helper (ioctl_syscall 本身
    // 已被 linelint 顶到 122 行, 再塞两段就地实现会继续膨胀).
    assert!(has(
        &ops,
        "TIOCGPGRP | TIOCSPGRP => tty_pgrp_ioctl(request, handle_id, arg)"
    ));
    let h = slice_between(&ops, "fn tty_pgrp_ioctl", "pub fn ioctl_syscall");
    assert!(
        has(h, "handle_id.and_then(terminal_vt)"),
        "非终端 fd 必须是 ENOTTY"
    );
    assert!(has(h, "validate_user_buf(arg, 4)"), "用户指针边界先判");
    assert!(
        has(h, "Errno::Eio.as_ret()"),
        "未认领前台组返回 EIO, 不给假 pgid"
    );
    assert!(has(h, "write_struct_to_user(arg, &fg)"));
    assert!(has(h, "tty_tostop_gate(vt)"), "后台组改前台先吃 SIGTTOU");
    assert!(
        has(h, "process_group_in_session(pgid,"),
        "C2b2: 只认本会话的组, 跨会话的 pgid 不得被接收"
    );
    assert!(has(h, "Errno::Esrch.as_ret()"));
    assert!(has(h, "vt_set_fg_pgrp(vt, pgid)"));
}

#[test]
fn background_read_gets_sigttin_before_vfs_dispatch() {
    let io = code_only(&read_src(IO));
    let gate = slice_between(
        &io,
        "pub(crate) fn tty_read_gate",
        "pub(crate) fn tty_tostop_gate",
    );
    assert!(has(gate, "let vt = tty_vt_of(fd)?"));
    assert!(
        has(gate, "signal_is_blocked(SIGTTIN)"),
        "SIGTTIN 被屏蔽时按 Linux 放行, 不制造无法处理的死等"
    );
    assert!(has(gate, "send_to_own_group(SIGTTIN)"));
    assert!(has(gate, "Some(Errno::Eintr)"));

    // 闸门必须在 VFS 分发之前: 拦的是"能不能读", 与读的内容无关.
    let read = slice_between(&io, "pub fn read_syscall", "pub fn write_syscall");
    let gate_at = norm(read)
        .find(&norm("tty_read_gate(fd)"))
        .expect("闸门调用缺失");
    let vfs_at = norm(read).find(&norm("fs_read")).expect("VFS 读调用缺失");
    assert!(gate_at < vfs_at, "作业控制闸门必须早于 VFS 分发");

    // `/dev/console` 跟随 active, 闸门与读路径必须同源.
    let dev = code_only(&read_src(DEVFS));
    assert!(has(&dev, "fn tty_current_vt(&self) -> Option<u8>"));
    assert!(has(
        slice_between(&dev, "fn tty_current_vt", "fn set_times("),
        "Some(DevKind::Console) => crate::privileged::console::active_vt()"
    ));
}

#[test]
fn tty_open_claims_and_session_syscalls_delegate_to_the_terminal() {
    let dev = code_only(&read_src(DEVFS));
    let opened = slice_between(&dev, "fn new_opened", "impl Drop for DevFsInode");
    assert!(has(opened, "vt_claim_fg_pgrp(vt"));
    assert!(
        has(opened, "crate::privileged::proc::current_pgid()"),
        "认领的是打开者的进程组"
    );

    // tcgetpgrp/tcsetpgrp 不再"忽略 fd 读会话", 而是解析 fd 的终端.
    let sess = code_only(&read_src(SESSION));
    let get = slice_between(
        &sess,
        "pub fn tcgetpgrp_syscall",
        "pub fn tcsetpgrp_syscall",
    );
    assert!(has(get, "tty_vt_of(fd)"));
    assert!(has(get, "Errno::Enotty"));
    let start = sess
        .find("pub fn tcsetpgrp_syscall")
        .expect("找不到 tcsetpgrp_syscall");
    let set = &sess[start..];
    assert!(has(set, "tty_tostop_gate(vt)"));
    assert!(
        has(set, "process_group_in_session(") && has(set, "current_session_id()"),
        "C2b2: tcsetpgrp 与 TIOCSPGRP 同口径, 都要会话校验"
    );

    // 控制台自身暴露的 facade 不得绕过终端记账.
    let console = code_only(&read_src(CONSOLE));
    assert!(has(&console, "pub fn vt_fg_pgrp(vt: u8) -> Option<u32>"));
    assert!(has(
        &console,
        "pub fn vt_set_fg_pgrp(vt: u8, pgid: u32) -> bool"
    ));
}

#[test]
fn init_job_control_probe_uses_real_syscalls() {
    let init = code_only(&read_src(INIT));
    let probe = slice_between(&init, "fn jc_probe(enabled: bool)", "fn vt_user_probe");
    assert!(
        has(probe, "ioctl(0, TIOCGPGRP"),
        "前台组初值必须来自真实 ioctl"
    );
    assert!(has(probe, "setpgid(0, 0)"), "子进程必须另立进程组");
    assert!(
        has(probe, "rt_sigaction(SIGTTIN"),
        "装 handler 才能观测 EINTR (默认动作是停止, 停止态属 C2b)"
    );
    assert!(has(probe, "ioctl(0, TIOCSPGRP"), "移交前台必须走 TIOCSPGRP");
    assert!(
        has(probe, "wait_pid_status"),
        "探针必须收割子进程, 不留僵尸"
    );
}

#[test]
fn userlib_getpgid_matches_kernel_syscall_number() {
    // 曾经 userlib 写 111 而内核是 121 ⇒ getpgid 恒返 ENOSYS(-38), 前端拿不到
    // 自己的组号, 作业控制探针的"交还前台"随之失效. NS-3 后两处都直接引用
    // edgine-abi 双架构原生表, 本测试锁死同源与双架构原生号.
    let lib = code_only(&read_src(USERLIB));
    let kernel = code_only(&read_src(KERNEL_TYPES));
    let kernel_no = slice_between(&kernel, "pub const SYS_GETPGID: u64 =", ";");
    assert_eq!(
        norm(kernel_no),
        "pubconstSYS_GETPGID:u64=edgine_abi::linux_syscall::SYS_GETPGID",
        "内核 SYS_GETPGID 必须取自目标架构原生编号表"
    );
    assert!(
        has(&lib, "pub use edgine_abi::linux_syscall::{") && lib.contains("SYS_GETPGID"),
        "userlib 必须从 edgine-abi 原生表重导出 SYS_GETPGID"
    );
    assert!(
        !has(&lib, "pub const SYS_GETPGID: u64 ="),
        "userlib 不得再手写 canonical 常量"
    );
    assert_eq!(edgine_abi::linux_syscall::x86_64::SYS_GETPGID, 121);
    assert_eq!(edgine_abi::linux_syscall::aarch64::SYS_GETPGID, 155);
    assert!(
        has(&lib, "pub fn setpgid(pid: i32, "),
        "setpgid 必须收 i32 对"
    );
}
