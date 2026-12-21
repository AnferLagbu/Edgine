//! 基础 POSIX/Linux syscall 缺口补齐的宿主契约锁.
//!
//! 锁定内容: 双架构原生编号、dispatch 可达臂、prctl/调度器行为接线、信号等待族
//! 文件与位序修正. 运行期行为由 kernel-host 与 QEMU 门槛承担.

use std::fs;
use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("host-tests 应位于仓库根下")
        .to_path_buf()
}

fn read_repo(rel: &str) -> String {
    fs::read_to_string(repo_root().join(rel)).expect("读取仓库源码失败")
}

#[test]
fn followup_abi_numbers_match_linux_native() {
    use edgine_abi::linux_syscall::aarch64 as a64;
    use edgine_abi::linux_syscall::x86_64 as x64;
    assert_eq!(x64::SYS_STATFS, 137);
    assert_eq!(x64::SYS_FSTATFS, 138);
    assert_eq!(x64::SYS_FCHDIR, 81);
    assert_eq!(x64::SYS_MKNOD, 133);
    assert_eq!(x64::SYS_MKNODAT, 259);
    assert_eq!(x64::SYS_PAUSE, 34);
    assert_eq!(x64::SYS_RT_SIGPENDING, 127);
    assert_eq!(x64::SYS_RT_SIGTIMEDWAIT, 128);
    assert_eq!(x64::SYS_RT_SIGQUEUEINFO, 129);
    assert_eq!(x64::SYS_RT_SIGSUSPEND, 130);
    assert_eq!(x64::SYS_RT_TGSIGQUEUEINFO, 297);
    assert_eq!(x64::SYS_GETGROUPS, 115);
    assert_eq!(x64::SYS_SETGROUPS, 116);
    assert_eq!(x64::SYS_SETRESUID, 117);
    assert_eq!(x64::SYS_GETRESUID, 118);
    assert_eq!(x64::SYS_SETRESGID, 119);
    assert_eq!(x64::SYS_GETRESGID, 120);
    assert_eq!(x64::SYS_LSETXATTR, 189);
    assert_eq!(x64::SYS_FREMOVEXATTR, 199);

    assert_eq!(a64::SYS_STATFS, 43);
    assert_eq!(a64::SYS_FSTATFS, 44);
    assert_eq!(a64::SYS_FCHDIR, 50);
    assert_eq!(a64::SYS_MKNODAT, 33);
    assert_eq!(a64::SYS_RT_SIGSUSPEND, 133);
    assert_eq!(a64::SYS_RT_SIGPENDING, 136);
    assert_eq!(a64::SYS_RT_SIGTIMEDWAIT, 137);
    assert_eq!(a64::SYS_RT_SIGQUEUEINFO, 138);
    assert_eq!(a64::SYS_RT_TGSIGQUEUEINFO, 240);
    assert_eq!(a64::SYS_GETGROUPS, 158);
    assert_eq!(a64::SYS_SETGROUPS, 159);
    assert_eq!(a64::SYS_LSETXATTR, 6);
    assert_eq!(a64::SYS_FREMOVEXATTR, 16);
}

#[test]
fn followup_dispatch_wires_all_new_entries() {
    let fs = read_repo("src/kernel/functions/syscall/dispatch/fs.rs");
    for sym in [
        "SYS_STATFS =>",
        "SYS_FSTATFS =>",
        "SYS_FCHDIR =>",
        "SYS_MKNOD =>",
        "SYS_MKNODAT =>",
        "SYS_LSETXATTR =>",
        "SYS_LGETXATTR =>",
        "SYS_LLISTXATTR =>",
        "SYS_LREMOVEXATTR =>",
        "SYS_FSETXATTR =>",
        "SYS_FGETXATTR =>",
        "SYS_FLISTXATTR =>",
        "SYS_FREMOVEXATTR =>",
    ] {
        assert!(fs.contains(sym), "fs dispatch 缺少 {sym}");
    }
    let proc = read_repo("src/kernel/functions/syscall/dispatch/proc.rs");
    for sym in [
        "SYS_PAUSE =>",
        "SYS_RT_SIGSUSPEND =>",
        "SYS_RT_SIGPENDING =>",
        "SYS_RT_SIGTIMEDWAIT =>",
        "SYS_RT_SIGQUEUEINFO =>",
        "SYS_RT_TGSIGQUEUEINFO =>",
    ] {
        assert!(proc.contains(sym), "proc dispatch 缺少 {sym}");
    }
    let sgeg = read_repo("src/kernel/functions/syscall/dispatch/sgeg.rs");
    for sym in [
        "SYS_GETGROUPS",
        "SYS_SETGROUPS",
        "SYS_GETRESUID",
        "SYS_SETRESUID",
        "SYS_GETRESGID",
        "SYS_SETRESGID",
    ] {
        assert!(sgeg.contains(sym), "sgeg dispatch 缺少 {sym}");
    }
    // 旧的冲突伪号不得再占据 Linux 原生号.
    let x86 = read_repo("src/rust/edgine-abi/src/linux_syscall/x86_64.rs");
    assert!(!x86.contains("SYS_NICE"));
    assert!(!x86.contains("SYS_TCGETPGRP"));
    assert!(!x86.contains("SYS_TCSETPGRP"));
}

#[test]
fn followup_prctl_and_reparent_shape() {
    let seccomp = read_repo("src/kernel/functions/proc/seccomp.rs");
    for sym in [
        "PR_SET_PDEATHSIG =>",
        "PR_GET_PDEATHSIG =>",
        "PR_GET_DUMPABLE =>",
        "PR_SET_DUMPABLE =>",
        "PR_SET_TIMERSLACK =>",
        "PR_GET_TIMERSLACK =>",
        "PR_SET_CHILD_SUBREAPER =>",
        "PR_GET_CHILD_SUBREAPER =>",
        "PR_GET_TID_ADDRESS =>",
    ] {
        assert!(seccomp.contains(sym), "prctl 缺少 {sym}");
    }
    let sched = read_repo("src/kernel/privileged/proc/scheduler.rs");
    for needle in [
        "find_subreaper_ancestor(parent_tgid)",
        "pdeathsig.load(Ordering::Acquire)",
        "do_signal_send_group(",
        "child.group().set_parent(reaper)",
    ] {
        assert!(sched.contains(needle), "调度器缺乏 {needle}");
    }
}

#[test]
fn followup_signal_wait_and_statfs_shape() {
    let wait = read_repo("src/kernel/functions/proc/signal_wait.rs");
    for sym in [
        "pub fn pause_syscall",
        "pub fn rt_sigsuspend_syscall",
        "pub fn rt_sigpending_syscall",
        "pub fn rt_sigtimedwait_syscall",
        "pub fn rt_sigqueueinfo_syscall",
        "pub fn rt_tgsigqueueinfo_syscall",
    ] {
        assert!(wait.contains(sym), "信号等待族缺少 {sym}");
    }
    let proc_mod = read_repo("src/kernel/functions/proc/mod.rs");
    assert!(proc_mod.contains("pub mod signal_wait;"));
    let fs_types = read_repo("src/kernel/functions/fs/vfs_types.rs");
    assert!(fs_types.contains("pub struct VfsStatFs"));
    assert!(fs_types.contains("fn fs_statfs("));
    assert!(fs_types.contains("fn fs_mknod("));
    for path in [
        "src/kernel/functions/fs/ramfs/core/mod.rs",
        "src/kernel/functions/fs/ramfs/tmpfs.rs",
        "src/kernel/functions/fs/ext2/mount.rs",
        "src/kernel/functions/fs/exfat/mount.rs",
        "src/kernel/functions/fs/egfs/core/egfs_inode.rs",
    ] {
        assert!(
            read_repo(path).contains("fn fs_statfs("),
            "{path} 未实现 fs_statfs"
        );
    }
    let sig = read_repo("src/kernel/privileged/proc/process.rs");
    assert!(
        sig.contains("1u64 << (sig - 1)"),
        "信号 pending 位序应为 sig-1"
    );
}
