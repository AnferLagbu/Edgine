// SPDX-License-Identifier: MPL-2.0
//! `NS-1` 架构原生 syscall 编号表锁.
//!
//! `edgine-abi::linux_syscall` 现在按架构提供独立的原生 Linux 编号表，
//! 并由 `cfg(target_arch)` 导出当前目标架构常量；EG/SGEG 私有号双架构同号.
//! 本测试钉住:
//! 1. x86_64 / aarch64 两张原始表均可直接校验，关键编号与 Linux UAPI 一致;
//! 2. x86-only 遗留号只出现在 x86_64 表，aarch64 表不为其分配公开号;
//! 3. 私有号跨架构同号且落在 `PRIVATE_BASE..PRIVATE_END`;
//! 4. 目标架构根导出与对应原始表逐值一致.

use edgine_abi::linux_syscall::{self as native, aarch64 as arm, private, x86_64 as x86};

#[test]
fn common_linux_numbers_match_each_arch_uapi() {
    for (name, x86_nr, arm_nr) in [
        ("read", x86::SYS_READ, arm::SYS_READ),
        ("write", x86::SYS_WRITE, arm::SYS_WRITE),
        ("close", x86::SYS_CLOSE, arm::SYS_CLOSE),
        ("mmap", x86::SYS_MMAP, arm::SYS_MMAP),
        ("rt_sigreturn", x86::SYS_RT_SIGRETURN, arm::SYS_RT_SIGRETURN),
        ("clone", x86::SYS_CLONE, arm::SYS_CLONE),
        ("execve", x86::SYS_EXECVE, arm::SYS_EXECVE),
        ("wait4", x86::SYS_WAIT4, arm::SYS_WAIT4),
        ("fcntl", x86::SYS_FCNTL, arm::SYS_FCNTL),
        ("getdents64", x86::SYS_GETDENTS64, arm::SYS_GETDENTS64),
        (
            "set_tid_address",
            x86::SYS_SET_TID_ADDRESS,
            arm::SYS_SET_TID_ADDRESS,
        ),
        (
            "clock_settime",
            x86::SYS_CLOCK_SETTIME,
            arm::SYS_CLOCK_SETTIME,
        ),
        ("openat", x86::SYS_OPENAT, arm::SYS_OPENAT),
        ("newfstatat", x86::SYS_NEWFSTATAT, arm::SYS_NEWFSTATAT),
        ("prlimit64", x86::SYS_PRLIMIT64, arm::SYS_PRLIMIT64),
        ("rseq", x86::SYS_RSEQ, arm::SYS_RSEQ),
        ("msync", x86::SYS_MSYNC, arm::SYS_MSYNC),
        ("mkdirat", x86::SYS_MKDIRAT, arm::SYS_MKDIRAT),
    ] {
        assert_eq!(
            (x86_nr, arm_nr),
            EXPECTED_COMMON
                .iter()
                .find(|e| e.0 == name)
                .map(|e| (e.1, e.2))
                .unwrap(),
            "{name}"
        );
    }
}

/// (名称, x86_64 原生号, aarch64 原生号) — 与 Linux UAPI 头文件核对.
const EXPECTED_COMMON: &[(&str, u64, u64)] = &[
    ("read", 0, 63),
    ("write", 1, 64),
    ("close", 3, 57),
    ("mmap", 9, 222),
    ("rt_sigreturn", 15, 139),
    ("clone", 56, 220),
    ("execve", 59, 221),
    ("wait4", 61, 260),
    ("fcntl", 72, 25),
    ("getdents64", 217, 61),
    ("set_tid_address", 218, 96),
    ("clock_settime", 227, 112),
    ("openat", 257, 56),
    ("newfstatat", 262, 79),
    ("prlimit64", 302, 261),
    ("rseq", 334, 293),
    ("msync", 26, 227),
    ("mkdirat", 258, 34),
];

#[test]
fn arch_dependent_numbers_differ_where_linux_differs() {
    // sched 族与 clone 族在两架构编号不同，原生表必须分别给出本架构值.
    assert_eq!(
        (x86::SYS_SCHED_SETSCHEDULER, arm::SYS_SCHED_SETSCHEDULER),
        (144, 119)
    );
    assert_eq!(
        (x86::SYS_SCHED_GETSCHEDULER, arm::SYS_SCHED_GETSCHEDULER),
        (145, 120)
    );
    assert_eq!((x86::SYS_SCHED_SETATTR, arm::SYS_SCHED_SETATTR), (314, 274));
    assert_eq!((x86::SYS_SCHED_GETATTR, arm::SYS_SCHED_GETATTR), (315, 275));
    assert_eq!((x86::SYS_KILL, arm::SYS_KILL), (62, 129));
    assert_eq!((x86::SYS_GETTID, arm::SYS_GETTID), (186, 178));
    assert_eq!((x86::SYS_FUTEX, arm::SYS_FUTEX), (202, 98));
    assert_eq!((x86::SYS_EXIT_GROUP, arm::SYS_EXIT_GROUP), (231, 94));
    assert_eq!((x86::SYS_TGKILL, arm::SYS_TGKILL), (234, 131));
}

#[test]
fn x86_only_legacy_numbers_stay_in_x86_table() {
    // x86_64 独有遗留 syscall：值在 x86_64 原生表，aarch64 侧以 *at/ppoll/clone 等原生调用替代.
    assert_eq!(x86::SYS_OPEN, 2);
    assert_eq!(x86::SYS_STAT, 4);
    assert_eq!(x86::SYS_LSTAT, 6);
    assert_eq!(x86::SYS_POLL, 7);
    assert_eq!(x86::SYS_ACCESS, 21);
    assert_eq!(x86::SYS_PIPE, 22);
    assert_eq!(x86::SYS_SELECT, 23);
    assert_eq!(x86::SYS_DUP2, 33);
    assert_eq!(x86::SYS_FORK, 57);
    assert_eq!(x86::SYS_GETDENTS, 78);
    assert_eq!(x86::SYS_RENAME, 82);
    assert_eq!(x86::SYS_MKDIR, 83);
    assert_eq!(x86::SYS_ARCH_PRCTL, 158);
    // aarch64 的对应替代路径必须存在且不等于 x86 遗留号.
    assert_eq!(arm::SYS_OPENAT, 56);
    assert_eq!(arm::SYS_NEWFSTATAT, 79);
    assert_eq!(arm::SYS_PPOLL, 73);
    assert_eq!(arm::SYS_DUP3, 24);
    assert_eq!(arm::SYS_GETDENTS64, 61);
    assert_eq!(arm::SYS_RENAMEAT, 38);
}

#[test]
fn private_numbers_are_shared_across_arches() {
    assert_eq!(private::PRIVATE_BASE, 0x4000_0000);
    assert_eq!(private::PRIVATE_END, 0x4000_2000);
    for nr in [
        private::SYS_SGEG_LOGIN,
        private::SYS_SGEG_SCHED_SNAPSHOT,
        private::SYS_AHCI_QD_WAKE,
        private::EG_KGDB_ENTER,
        private::EG_GETADDRINFO,
        private::EG_DHCPV6_SET_POLICY,
        private::EG_EGDF_DRIVER,
    ] {
        assert!((private::PRIVATE_BASE..private::PRIVATE_END).contains(&nr));
    }
    assert_eq!(private::SYS_SGEG_LOGIN, private::PRIVATE_BASE + 400);
    assert_eq!(
        private::SYS_SGEG_SCHED_SNAPSHOT,
        private::PRIVATE_BASE + 464
    );
    assert_eq!(private::SYS_AHCI_QD_WAKE, private::PRIVATE_BASE + 750);
}

#[test]
fn target_arch_root_reexport_matches_raw_table() {
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(native::SYS_READ, x86::SYS_READ);
        assert_eq!(native::SYS_CLONE, x86::SYS_CLONE);
        assert_eq!(native::SYS_MSYNC, x86::SYS_MSYNC);
    }
    #[cfg(target_arch = "aarch64")]
    {
        assert_eq!(native::SYS_READ, arm::SYS_READ);
        assert_eq!(native::SYS_CLONE, arm::SYS_CLONE);
        assert_eq!(native::SYS_MSYNC, arm::SYS_MSYNC);
    }
}

#[test]
fn ns3_userlib_uses_native_wrappers_without_canonical_translation() {
    // NS-3: 用户库高层封装直接用目标架构原生号；遗留号由 *at/ppoll/clone 等组合.
    let lib_mod = include_str!("../../src/user/lib/src/sys/mod.rs");
    assert!(!lib_mod.contains("abi_nr"));
    assert!(!lib_mod.contains("canonical_to_aarch64"));
    assert!(!lib_mod.contains("pub const SYS_OPEN: u64"));
    assert!(lib_mod.contains("pub use edgine_abi::linux_syscall::{"));

    let fs = include_str!("../../src/user/lib/src/sys/fs.rs");
    for native_wrapper in [
        "SYS_OPENAT",
        "SYS_NEWFSTATAT",
        "SYS_MKDIRAT",
        "SYS_UNLINKAT",
        "SYS_RENAMEAT",
        "SYS_LINKAT",
        "SYS_SYMLINKAT",
        "SYS_READLINKAT",
        "SYS_FCHMODAT",
        "SYS_GETDENTS64",
        "SYS_UMOUNT2",
        "AT_SYMLINK_NOFOLLOW",
        "AT_REMOVEDIR",
    ] {
        assert!(fs.contains(native_wrapper), "fs.rs 缺少 {native_wrapper}");
    }
    assert!(fs.contains("SYS_FSYNC"), "fsync 必须引用原生表 SYS_FSYNC");

    let process = include_str!("../../src/user/lib/src/sys/process.rs");
    for token in [
        "SYS_CLONE",
        "SYS_DUP3",
        "SYS_PIPE2",
        "SYS_SCHED_YIELD",
        "tpidr_el0",
    ] {
        assert!(process.contains(token), "process.rs 缺少 {token}");
    }
    assert!(!process.contains("sys0(24)"), "sched_yield 不得再硬编码 24");

    let io = include_str!("../../src/user/lib/src/sys/io.rs");
    for token in ["SYS_PPOLL", "SYS_PSELECT6", "SYS_EPOLL_PWAIT"] {
        assert!(io.contains(token), "io.rs 缺少 {token}");
    }
    assert!(
        io.contains("SYS_PPOLL") && io.contains("SYS_PSELECT6") && io.contains("SYS_EPOLL_PWAIT"),
        "aarch64 poll/select/epoll_wait 必须组合 ppoll/pselect6/epoll_pwait"
    );
}

#[test]
fn ns3_kernel_legacy_dispatch_arms_are_x86_only() {
    // x86-only 分发臂必须 cfg 隔离，且 x86 独有号不得再进入内核公共常量.
    let types = include_str!("../../src/kernel/privileged/syscall/types.rs");
    assert!(!types.contains("compat::x86_legacy"));
    assert!(types.contains("pub const SYS_MKDIRAT: u64 = edgine_abi::linux_syscall::SYS_MKDIRAT;"));
    let fs_dispatch = include_str!("../../src/kernel/functions/syscall/dispatch/fs.rs");
    assert!(fs_dispatch.contains("SYS_MKDIRAT =>"));
    assert!(fs_dispatch.contains("unlinkat_syscall("));
    assert!(
        fs_dispatch.contains(
            "SYS_PIPE2 => as_ret(crate::functions::fs::io::pipe2_syscall(\n            a0,\n            crate::functions::intcast::low_i32_from_u64(a1),"
        ),
        "pipe2 的 flags 必须取自第 2 个参数 a1 (aarch64 用户库依赖)"
    );
    assert!(fs_dispatch.contains("#[cfg(target_arch = \"x86_64\")]\n        SYS_OPEN =>"));
    let abi_mod = include_str!("../../src/rust/edgine-abi/src/linux_syscall/mod.rs");
    assert!(!abi_mod.contains("compat"));
    assert!(!abi_mod.contains("canonical_to_aarch64"));
}

#[test]
fn ns4_native_number_negative_control_pairs() {
    // 同一语义在两架构的原生号不同；负控制锁住「误把 aarch64 原生号当 x86 号」.
    assert_eq!((x86::SYS_READ, arm::SYS_READ), (0, 63));
    assert_eq!((x86::SYS_WRITE, arm::SYS_WRITE), (1, 64));
    assert_eq!((x86::SYS_CLONE, arm::SYS_CLONE), (56, 220));
    assert_eq!((x86::SYS_EXECVE, arm::SYS_EXECVE), (59, 221));
    assert_eq!((x86::SYS_RT_SIGRETURN, arm::SYS_RT_SIGRETURN), (15, 139));
    assert_eq!((x86::SYS_OPENAT, arm::SYS_OPENAT), (257, 56));
    assert_eq!((x86::SYS_NEWFSTATAT, arm::SYS_NEWFSTATAT), (262, 79));
    assert_eq!((x86::SYS_UNLINKAT, arm::SYS_UNLINKAT), (263, 35));
    assert_eq!((x86::SYS_MKDIRAT, arm::SYS_MKDIRAT), (258, 34));
    // aarch64 openat=56 恰与 x86 clone=56 撞号: 共享分发不能收到未按本架构选择的号.
    assert_eq!(arm::SYS_OPENAT, x86::SYS_CLONE);
    assert_ne!(arm::SYS_OPENAT, x86::SYS_OPENAT);
    assert_ne!(arm::SYS_RT_SIGRETURN, x86::SYS_RT_SIGRETURN);
}

#[test]
fn ns4_kernel_observability_uses_target_native_constants() {
    let types = include_str!("../../src/kernel/privileged/syscall/types.rs");
    assert!(types.contains("pub const fn is_rt_sigreturn(nr: u64) -> bool"));
    assert!(types.contains(
        "pub const SYS_RT_SIGRETURN: u64 = edgine_abi::linux_syscall::SYS_RT_SIGRETURN;"
    ));
    assert!(types.contains("pub const SYS_OPENAT: u64 = edgine_abi::linux_syscall::SYS_OPENAT;"));
    assert!(types.contains("pub const fn is_linux_nr(nr: u64) -> bool"));
    assert!(types.contains("pub const fn is_private_nr(nr: u64) -> bool"));

    let aarch64_entry = include_str!("../../src/kernel/privileged/arch/aarch64/exception.rs");
    assert!(aarch64_entry.contains("let syscall_num = frame.x8;"));
    assert!(aarch64_entry.contains("types::is_rt_sigreturn(syscall_num)"));
    assert!(!aarch64_entry.contains("aarch64_to_canonical"));

    let x86_entry = include_str!("../../src/kernel/privileged/syscall/dispatch.rs");
    assert!(
        x86_entry.contains("syscall_num == crate::privileged::syscall::types::SYS_RT_SIGRETURN")
    );
    assert!(!x86_entry.contains("aarch64_to_canonical"));

    let seccomp = include_str!("../../src/kernel/privileged/proc/seccomp.rs");
    assert!(seccomp.contains("SYS_READ"));
    assert!(seccomp.contains("SYS_WRITE"));
    assert!(seccomp.contains("SYS_RT_SIGRETURN"));
    let seccomp_policy = include_str!("../../src/kernel/functions/proc/seccomp.rs");
    assert!(
        !seccomp_policy.contains("const SYS_READ: u64 = 0"),
        "seccomp 策略测试不得写死 x86_64 号"
    );
    assert!(seccomp_policy.contains("edgine_abi::linux_syscall::{SYS_READ, SYS_WRITE}"));

    let domain = include_str!("../../src/kernel/privileged/proc/domain.rs");
    assert!(domain.contains("SYS_OPENAT"));
    assert!(domain.contains("test_domain_gate_aarch64_numbers_do_not_match_x86_rules"));
}

#[test]
fn ns4_private_number_single_source_stable() {
    use edgine_abi::linux_syscall::private as p;
    assert_eq!(p::PRIVATE_BASE, 0x4000_0000);
    assert_eq!(p::PRIVATE_END, 0x4000_2000);
    assert_eq!(p::SYS_SGEG_SET_DOMAIN_FLAGS, p::PRIVATE_BASE + 415);
    assert_eq!(p::SYS_SGEG_GET_DOMAIN_FLAGS, p::PRIVATE_BASE + 414);
    assert_eq!(p::SYS_SGEG_SCHED_SNAPSHOT, p::PRIVATE_BASE + 464);
    assert_eq!(
        private::SYS_SGEG_SET_DOMAIN_FLAGS,
        p::SYS_SGEG_SET_DOMAIN_FLAGS
    );
}

#[test]
fn gfx_uapi_retires_legacy_fb_syscalls_in_favor_of_drm_device() {
    // GFX-5: 旧物理 scanout 直通 syscall 必须保持退役, 图形控制面统一经
    // /dev/dri/card0 的 DRM/KMS legacy ioctl (UAPI 冻结于 edgine-abi::drm).
    let private_abi = include_str!("../../src/rust/edgine-abi/src/linux_syscall/private.rs");
    for suffix in ["OPEN", "MMAP", "RELEASE"] {
        let retired = format!("SYS_FB_{suffix}");
        assert!(
            !private_abi.contains(&retired),
            "遗留帧缓冲 syscall {retired} 不得重新进入私有 ABI"
        );
    }
    let other_dispatch = include_str!("../../src/kernel/functions/syscall/dispatch/other.rs");
    assert!(!other_dispatch.contains("SYS_FB_"));
    let userlib_drm = include_str!("../../src/user/lib/src/sys/drm.rs");
    assert!(userlib_drm.contains("DRM_CARD_PATH"));
    assert!(userlib_drm.contains("/dev/dri/card0"));
    assert!(userlib_drm.contains("pub use edgine_abi::drm::*;"));
}
