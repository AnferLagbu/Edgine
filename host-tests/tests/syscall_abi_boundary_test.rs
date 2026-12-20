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
        private::SYS_FB_OPEN,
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
