//! EG/SGEG 私有 syscall 编号表（双架构同号）.
//!
//! 私有命名空间为 `0x4000_0000` 起的高位段，`x86_64` 与 aarch64 使用同一编号。
//! 这些编号不属于任何 Linux 公共表，入口按 [`PRIVATE_BASE`] 与 [`PRIVATE_END`]
//! 区间优先分流。

/// 私有 syscall 基址：所有 EG/SGEG 私有号 = 本基址 + 旧私有编号.
pub const PRIVATE_BASE: u64 = 0x4000_0000;

/// 私有段上界（不含）.
pub const PRIVATE_END: u64 = PRIVATE_BASE + 0x2000;

/// `SYS_SGEG_LOGIN` — EG/SGEG 私有系统调用号（offset 400，双架构同号）.
pub const SYS_SGEG_LOGIN: u64 = PRIVATE_BASE + 400;

/// `SYS_SGEG_LOGOUT` — EG/SGEG 私有系统调用号（offset 401，双架构同号）.
pub const SYS_SGEG_LOGOUT: u64 = PRIVATE_BASE + 401;

/// `SYS_SGEG_CREATE_IDENTITY` — EG/SGEG 私有系统调用号（offset 402，双架构同号）.
pub const SYS_SGEG_CREATE_IDENTITY: u64 = PRIVATE_BASE + 402;

/// `SYS_SGEG_DELETE_IDENTITY` — EG/SGEG 私有系统调用号（offset 403，双架构同号）.
pub const SYS_SGEG_DELETE_IDENTITY: u64 = PRIVATE_BASE + 403;

/// `SYS_SGEG_IDENTITY_INFO` — EG/SGEG 私有系统调用号（offset 404，双架构同号）.
pub const SYS_SGEG_IDENTITY_INFO: u64 = PRIVATE_BASE + 404;

/// `SYS_SGEG_CHANGE_PASSWORD` — EG/SGEG 私有系统调用号（offset 405，双架构同号）.
pub const SYS_SGEG_CHANGE_PASSWORD: u64 = PRIVATE_BASE + 405;

/// `SYS_SGEG_VERIFY_PASSWORD` — EG/SGEG 私有系统调用号（offset 406，双架构同号）.
pub const SYS_SGEG_VERIFY_PASSWORD: u64 = PRIVATE_BASE + 406;

/// `SYS_SGEG_CREATE_FIRST` — EG/SGEG 私有系统调用号（offset 407，双架构同号）.
pub const SYS_SGEG_CREATE_FIRST: u64 = PRIVATE_BASE + 407;

/// `SYS_SGEG_GRANT` — EG/SGEG 私有系统调用号（offset 408，双架构同号）.
pub const SYS_SGEG_GRANT: u64 = PRIVATE_BASE + 408;

/// `SYS_SGEG_REVOKE` — EG/SGEG 私有系统调用号（offset 409，双架构同号）.
pub const SYS_SGEG_REVOKE: u64 = PRIVATE_BASE + 409;

/// `SYS_SGEG_CHECK_CAP` — EG/SGEG 私有系统调用号（offset 410，双架构同号）.
pub const SYS_SGEG_CHECK_CAP: u64 = PRIVATE_BASE + 410;

/// `SYS_SGEG_GET_CAPS` — EG/SGEG 私有系统调用号（offset 411，双架构同号）.
pub const SYS_SGEG_GET_CAPS: u64 = PRIVATE_BASE + 411;

/// `SYS_SGEG_GET_PWM` — EG/SGEG 私有系统调用号（offset 412，双架构同号）.
pub const SYS_SGEG_GET_PWM: u64 = PRIVATE_BASE + 412;

/// `SYS_SGEG_SET_PWM` — EG/SGEG 私有系统调用号（offset 413，双架构同号）.
pub const SYS_SGEG_SET_PWM: u64 = PRIVATE_BASE + 413;

/// `SYS_SGEG_GET_DOMAIN_FLAGS` — EG/SGEG 私有系统调用号（offset 414，双架构同号）.
pub const SYS_SGEG_GET_DOMAIN_FLAGS: u64 = PRIVATE_BASE + 414;

/// `SYS_SGEG_SET_DOMAIN_FLAGS` — EG/SGEG 私有系统调用号（offset 415，双架构同号）.
pub const SYS_SGEG_SET_DOMAIN_FLAGS: u64 = PRIVATE_BASE + 415;

/// `SYS_SGEG_DISK_LIST` — EG/SGEG 私有系统调用号（offset 420，双架构同号）.
pub const SYS_SGEG_DISK_LIST: u64 = PRIVATE_BASE + 420;

/// `SYS_SGEG_DISK_INFO` — EG/SGEG 私有系统调用号（offset 421，双架构同号）.
pub const SYS_SGEG_DISK_INFO: u64 = PRIVATE_BASE + 421;

/// `SYS_SGEG_DISK_FORMAT` — EG/SGEG 私有系统调用号（offset 422，双架构同号）.
pub const SYS_SGEG_DISK_FORMAT: u64 = PRIVATE_BASE + 422;

/// `SYS_SGEG_DISK_PARTITION` — EG/SGEG 私有系统调用号（offset 423，双架构同号）.
pub const SYS_SGEG_DISK_PARTITION: u64 = PRIVATE_BASE + 423;

/// `SYS_SGEG_DISK_INSTALL` — EG/SGEG 私有系统调用号（offset 453，双架构同号）.
pub const SYS_SGEG_DISK_INSTALL: u64 = PRIVATE_BASE + 453;

/// `SYS_SGEG_FAT_FORMAT` — EG/SGEG 私有系统调用号（offset 454，双架构同号）.
pub const SYS_SGEG_FAT_FORMAT: u64 = PRIVATE_BASE + 454;

/// `SYS_SGEG_PROC_LIST` — EG/SGEG 私有系统调用号（offset 455，双架构同号）.
pub const SYS_SGEG_PROC_LIST: u64 = PRIVATE_BASE + 455;

/// `SYS_SGEG_PROC_SETPRI` — EG/SGEG 私有系统调用号（offset 456，双架构同号）.
pub const SYS_SGEG_PROC_SETPRI: u64 = PRIVATE_BASE + 456;

/// `SYS_SGEG_PROC_SLEEP` — EG/SGEG 私有系统调用号（offset 457，双架构同号）.
pub const SYS_SGEG_PROC_SLEEP: u64 = PRIVATE_BASE + 457;

/// `SYS_SGEG_PROC_CPUTIME` — EG/SGEG 私有系统调用号（offset 458，双架构同号）.
pub const SYS_SGEG_PROC_CPUTIME: u64 = PRIVATE_BASE + 458;

/// `SYS_SGEG_GETHOSTNAME` — EG/SGEG 私有系统调用号（offset 459，双架构同号）.
pub const SYS_SGEG_GETHOSTNAME: u64 = PRIVATE_BASE + 459;

/// `SYS_SGEG_SETHOSTNAME` — EG/SGEG 私有系统调用号（offset 460，双架构同号）.
pub const SYS_SGEG_SETHOSTNAME: u64 = PRIVATE_BASE + 460;

/// `SYS_SGEG_BOOT_CHECK` — EG/SGEG 私有系统调用号（offset 461，双架构同号）.
pub const SYS_SGEG_BOOT_CHECK: u64 = PRIVATE_BASE + 461;

/// `SYS_SGEG_REBOOT` — EG/SGEG 私有系统调用号（offset 462，双架构同号）.
pub const SYS_SGEG_REBOOT: u64 = PRIVATE_BASE + 462;

/// `SYS_SGEG_HOTPLUG_STATUS` — EG/SGEG 私有系统调用号（offset 463，双架构同号）.
pub const SYS_SGEG_HOTPLUG_STATUS: u64 = PRIVATE_BASE + 463;

/// `SYS_SGEG_SCHED_SNAPSHOT` — EG/SGEG 私有系统调用号（offset 464，双架构同号）.
pub const SYS_SGEG_SCHED_SNAPSHOT: u64 = PRIVATE_BASE + 464;

/// `SYS_SETEUID` — EG/SGEG 私有系统调用号（offset 597，双架构同号）.
pub const SYS_SETEUID: u64 = PRIVATE_BASE + 597;

/// `SYS_SETEGID` — EG/SGEG 私有系统调用号（offset 598，双架构同号）.
pub const SYS_SETEGID: u64 = PRIVATE_BASE + 598;

/// `SYS_FB_OPEN` — EG/SGEG 私有系统调用号（offset 720，双架构同号）.
pub const SYS_FB_OPEN: u64 = PRIVATE_BASE + 720;

/// `SYS_FB_MMAP` — EG/SGEG 私有系统调用号（offset 721，双架构同号）.
pub const SYS_FB_MMAP: u64 = PRIVATE_BASE + 721;

/// `SYS_FB_RELEASE` — EG/SGEG 私有系统调用号（offset 722，双架构同号）.
pub const SYS_FB_RELEASE: u64 = PRIVATE_BASE + 722;

/// `EG_FW_LOAD` — EG/SGEG 私有系统调用号（offset 730，双架构同号）.
pub const EG_FW_LOAD: u64 = PRIVATE_BASE + 730;

/// `EG_FW_GET` — EG/SGEG 私有系统调用号（offset 731，双架构同号）.
pub const EG_FW_GET: u64 = PRIVATE_BASE + 731;

/// `EG_FW_GET_INFO` — EG/SGEG 私有系统调用号（offset 732，双架构同号）.
pub const EG_FW_GET_INFO: u64 = PRIVATE_BASE + 732;

/// `EG_FW_DETACH` — EG/SGEG 私有系统调用号（offset 733，双架构同号）.
pub const EG_FW_DETACH: u64 = PRIVATE_BASE + 733;

/// `EG_GET_CANARY` — EG/SGEG 私有系统调用号（offset 747，双架构同号）.
pub const EG_GET_CANARY: u64 = PRIVATE_BASE + 747;

/// `SYS_AHCI_QD_WAKE` — EG/SGEG 私有系统调用号（offset 750，双架构同号）.
pub const SYS_AHCI_QD_WAKE: u64 = PRIVATE_BASE + 750;

/// `SYS_AHCI_QD_FAULT` — EG/SGEG 私有系统调用号（offset 751，双架构同号）.
pub const SYS_AHCI_QD_FAULT: u64 = PRIVATE_BASE + 751;

/// `SYS_AHCI_QD_RACE` — EG/SGEG 私有系统调用号（offset 752，双架构同号）.
pub const SYS_AHCI_QD_RACE: u64 = PRIVATE_BASE + 752;

/// `EG_FTRACE_ENABLE` — EG/SGEG 私有系统调用号（offset 800，双架构同号）.
pub const EG_FTRACE_ENABLE: u64 = PRIVATE_BASE + 800;

/// `EG_FTRACE_DISABLE` — EG/SGEG 私有系统调用号（offset 801，双架构同号）.
pub const EG_FTRACE_DISABLE: u64 = PRIVATE_BASE + 801;

/// `EG_FTRACE_READ` — EG/SGEG 私有系统调用号（offset 802，双架构同号）.
pub const EG_FTRACE_READ: u64 = PRIVATE_BASE + 802;

/// `EG_FTRACE_STAT` — EG/SGEG 私有系统调用号（offset 803，双架构同号）.
pub const EG_FTRACE_STAT: u64 = PRIVATE_BASE + 803;

/// `EG_KGDB_ENTER` — EG/SGEG 私有系统调用号（offset 804，双架构同号）.
pub const EG_KGDB_ENTER: u64 = PRIVATE_BASE + 804;

/// `EG_ROUTE_ADD` — EG/SGEG 私有系统调用号（offset 807，双架构同号）.
pub const EG_ROUTE_ADD: u64 = PRIVATE_BASE + 807;

/// `EG_ROUTE_DEL` — EG/SGEG 私有系统调用号（offset 808，双架构同号）.
pub const EG_ROUTE_DEL: u64 = PRIVATE_BASE + 808;

/// `EG_ROUTE_QUERY` — EG/SGEG 私有系统调用号（offset 809，双架构同号）.
pub const EG_ROUTE_QUERY: u64 = PRIVATE_BASE + 809;

/// `EG_NF_ADD_RULE` — EG/SGEG 私有系统调用号（offset 810，双架构同号）.
pub const EG_NF_ADD_RULE: u64 = PRIVATE_BASE + 810;

/// `EG_NF_DEL_RULE` — EG/SGEG 私有系统调用号（offset 811，双架构同号）.
pub const EG_NF_DEL_RULE: u64 = PRIVATE_BASE + 811;

/// `EG_GETADDRINFO` — EG/SGEG 私有系统调用号（offset 812，双架构同号）.
pub const EG_GETADDRINFO: u64 = PRIVATE_BASE + 812;

/// `EG_IO_URING_SUBMIT` — EG/SGEG 私有系统调用号（offset 815，双架构同号）.
pub const EG_IO_URING_SUBMIT: u64 = PRIVATE_BASE + 815;

/// `EG_DHCPV6_SET_POLICY` — EG/SGEG 私有系统调用号（offset 816，双架构同号）.
pub const EG_DHCPV6_SET_POLICY: u64 = PRIVATE_BASE + 816;

/// `EG_DHCPV6_GET_POLICY` — EG/SGEG 私有系统调用号（offset 817，双架构同号）.
pub const EG_DHCPV6_GET_POLICY: u64 = PRIVATE_BASE + 817;

/// `EG_CGROUP_CREATE` — EG/SGEG 私有系统调用号（offset 830，双架构同号）.
pub const EG_CGROUP_CREATE: u64 = PRIVATE_BASE + 830;

/// `EG_CGROUP_DESTROY` — EG/SGEG 私有系统调用号（offset 831，双架构同号）.
pub const EG_CGROUP_DESTROY: u64 = PRIVATE_BASE + 831;

/// `EG_CGROUP_ATTACH` — EG/SGEG 私有系统调用号（offset 832，双架构同号）.
pub const EG_CGROUP_ATTACH: u64 = PRIVATE_BASE + 832;

/// `EG_CGROUP_SET_LIMIT` — EG/SGEG 私有系统调用号（offset 833，双架构同号）.
pub const EG_CGROUP_SET_LIMIT: u64 = PRIVATE_BASE + 833;

/// `EG_CGROUP_GET_STAT` — EG/SGEG 私有系统调用号（offset 834，双架构同号）.
pub const EG_CGROUP_GET_STAT: u64 = PRIVATE_BASE + 834;

/// `EG_PM` — EG/SGEG 私有系统调用号（offset 860，双架构同号）.
pub const EG_PM: u64 = PRIVATE_BASE + 860;

/// `EG_SECURE_BOOT` — EG/SGEG 私有系统调用号（offset 870，双架构同号）.
pub const EG_SECURE_BOOT: u64 = PRIVATE_BASE + 870;

/// `EG_TPM` — EG/SGEG 私有系统调用号（offset 871，双架构同号）.
pub const EG_TPM: u64 = PRIVATE_BASE + 871;

/// `EG_CET` — EG/SGEG 私有系统调用号（offset 880，双架构同号）.
pub const EG_CET: u64 = PRIVATE_BASE + 880;

/// `EG_TICKLESS` — EG/SGEG 私有系统调用号（offset 881，双架构同号）.
pub const EG_TICKLESS: u64 = PRIVATE_BASE + 881;

/// `EG_TIMESYNC` — EG/SGEG 私有系统调用号（offset 882，双架构同号）.
pub const EG_TIMESYNC: u64 = PRIVATE_BASE + 882;

/// `EG_UEFI` — EG/SGEG 私有系统调用号（offset 884，双架构同号）.
pub const EG_UEFI: u64 = PRIVATE_BASE + 884;

/// `EG_EGDF_DRIVER` — EG/SGEG 私有系统调用号（offset 885，双架构同号）.
pub const EG_EGDF_DRIVER: u64 = PRIVATE_BASE + 885;
