//! Linux aarch64 原生 syscall 编号表.
//!
//! 只收起 Edgine 已使用或明确登记在本表的 Linux 公共 syscall；数值以 Linux
//! aarch64 UAPI `asm/unistd` 头文件为准。私有 EG/SGEG 编号不在本表，
//! 见 [`super::private`]。

/// `SYS_SETXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETXATTR: u64 = 5;

/// `SYS_LSETXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_LSETXATTR: u64 = 6;

/// `SYS_FSETXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_FSETXATTR: u64 = 7;

/// `SYS_GETXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETXATTR: u64 = 8;

/// `SYS_LGETXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_LGETXATTR: u64 = 9;

/// `SYS_FGETXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_FGETXATTR: u64 = 10;

/// `SYS_LISTXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_LISTXATTR: u64 = 11;

/// `SYS_LLISTXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_LLISTXATTR: u64 = 12;

/// `SYS_FLISTXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_FLISTXATTR: u64 = 13;

/// `SYS_REMOVEXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_REMOVEXATTR: u64 = 14;

/// `SYS_LREMOVEXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_LREMOVEXATTR: u64 = 15;

/// `SYS_FREMOVEXATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_FREMOVEXATTR: u64 = 16;

/// `SYS_GETCWD` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETCWD: u64 = 17;

/// `SYS_EVENTFD2` — Linux `aarch64` 原生系统调用号.
pub const SYS_EVENTFD2: u64 = 19;

/// `SYS_EPOLL_CREATE1` — Linux `aarch64` 原生系统调用号.
pub const SYS_EPOLL_CREATE1: u64 = 20;

/// `SYS_EPOLL_CTL` — Linux `aarch64` 原生系统调用号.
pub const SYS_EPOLL_CTL: u64 = 21;

/// `SYS_EPOLL_PWAIT` — Linux `aarch64` 原生系统调用号.
pub const SYS_EPOLL_PWAIT: u64 = 22;

/// `SYS_DUP` — Linux `aarch64` 原生系统调用号.
pub const SYS_DUP: u64 = 23;

/// `SYS_DUP3` — Linux `aarch64` 原生系统调用号.
pub const SYS_DUP3: u64 = 24;

/// `SYS_FCNTL` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCNTL: u64 = 25;

/// `SYS_INOTIFY_INIT1` — Linux `aarch64` 原生系统调用号.
pub const SYS_INOTIFY_INIT1: u64 = 26;

/// `SYS_INOTIFY_ADD_WATCH` — Linux `aarch64` 原生系统调用号.
pub const SYS_INOTIFY_ADD_WATCH: u64 = 27;

/// `SYS_INOTIFY_RM_WATCH` — Linux `aarch64` 原生系统调用号.
pub const SYS_INOTIFY_RM_WATCH: u64 = 28;

/// `SYS_IOCTL` — Linux `aarch64` 原生系统调用号.
pub const SYS_IOCTL: u64 = 29;

/// `SYS_FLOCK` — Linux `aarch64` 原生系统调用号.
pub const SYS_FLOCK: u64 = 32;

/// `SYS_MKNODAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_MKNODAT: u64 = 33;

/// `SYS_MKDIRAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_MKDIRAT: u64 = 34;

/// `SYS_UNLINKAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_UNLINKAT: u64 = 35;

/// `SYS_SYMLINKAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_SYMLINKAT: u64 = 36;

/// `SYS_LINKAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_LINKAT: u64 = 37;

/// `SYS_RENAMEAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_RENAMEAT: u64 = 38;

/// `SYS_UMOUNT2` — Linux `aarch64` 原生系统调用号.
pub const SYS_UMOUNT2: u64 = 39;

/// `SYS_MOUNT` — Linux `aarch64` 原生系统调用号.
pub const SYS_MOUNT: u64 = 40;

/// `SYS_PIVOT_ROOT` — Linux `aarch64` 原生系统调用号.
pub const SYS_PIVOT_ROOT: u64 = 41;

/// `SYS_STATFS` — Linux `aarch64` 原生系统调用号.
pub const SYS_STATFS: u64 = 43;

/// `SYS_FSTATFS` — Linux `aarch64` 原生系统调用号.
pub const SYS_FSTATFS: u64 = 44;

/// `SYS_TRUNCATE` — Linux `aarch64` 原生系统调用号.
pub const SYS_TRUNCATE: u64 = 45;

/// `SYS_FTRUNCATE` — Linux `aarch64` 原生系统调用号.
pub const SYS_FTRUNCATE: u64 = 46;

/// `SYS_FALLOCATE` — Linux `aarch64` 原生系统调用号.
pub const SYS_FALLOCATE: u64 = 47;

/// `SYS_FACCESSAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_FACCESSAT: u64 = 48;

/// `SYS_CHDIR` — Linux `aarch64` 原生系统调用号.
pub const SYS_CHDIR: u64 = 49;

/// `SYS_FCHDIR` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCHDIR: u64 = 50;

/// `SYS_CHROOT` — Linux `aarch64` 原生系统调用号.
pub const SYS_CHROOT: u64 = 51;

/// `SYS_FCHMOD` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCHMOD: u64 = 52;

/// `SYS_FCHMODAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCHMODAT: u64 = 53;

/// `SYS_FCHOWNAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCHOWNAT: u64 = 54;

/// `SYS_FCHOWN` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCHOWN: u64 = 55;

/// `SYS_OPENAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_OPENAT: u64 = 56;

/// `SYS_CLOSE` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLOSE: u64 = 57;

/// `SYS_PIPE2` — Linux `aarch64` 原生系统调用号.
pub const SYS_PIPE2: u64 = 59;

/// `SYS_GETDENTS64` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETDENTS64: u64 = 61;

/// `SYS_LSEEK` — Linux `aarch64` 原生系统调用号.
pub const SYS_LSEEK: u64 = 62;

/// `SYS_READ` — Linux `aarch64` 原生系统调用号.
pub const SYS_READ: u64 = 63;

/// `SYS_WRITE` — Linux `aarch64` 原生系统调用号.
pub const SYS_WRITE: u64 = 64;

/// `SYS_READV` — Linux `aarch64` 原生系统调用号.
pub const SYS_READV: u64 = 65;

/// `SYS_WRITEV` — Linux `aarch64` 原生系统调用号.
pub const SYS_WRITEV: u64 = 66;

/// `SYS_PREAD64` — Linux `aarch64` 原生系统调用号.
pub const SYS_PREAD64: u64 = 67;

/// `SYS_PWRITE64` — Linux `aarch64` 原生系统调用号.
pub const SYS_PWRITE64: u64 = 68;

/// `SYS_PREADV` — Linux `aarch64` 原生系统调用号.
pub const SYS_PREADV: u64 = 69;

/// `SYS_PWRITEV` — Linux `aarch64` 原生系统调用号.
pub const SYS_PWRITEV: u64 = 70;

/// `SYS_SENDFILE` — Linux `aarch64` 原生系统调用号.
pub const SYS_SENDFILE: u64 = 71;

/// `SYS_PSELECT6` — Linux `aarch64` 原生系统调用号.
pub const SYS_PSELECT6: u64 = 72;

/// `SYS_PPOLL` — Linux `aarch64` 原生系统调用号.
pub const SYS_PPOLL: u64 = 73;

/// `SYS_SIGNALFD4` — Linux `aarch64` 原生系统调用号.
pub const SYS_SIGNALFD4: u64 = 74;

/// `SYS_SPLICE` — Linux `aarch64` 原生系统调用号.
pub const SYS_SPLICE: u64 = 76;

/// `SYS_READLINKAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_READLINKAT: u64 = 78;

/// `SYS_NEWFSTATAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_NEWFSTATAT: u64 = 79;

/// `SYS_FSTAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_FSTAT: u64 = 80;

/// `SYS_SYNC` — Linux `aarch64` 原生系统调用号.
pub const SYS_SYNC: u64 = 81;

/// `SYS_FSYNC` — Linux `aarch64` 原生系统调用号.
pub const SYS_FSYNC: u64 = 82;

/// `SYS_FDATASYNC` — Linux `aarch64` 原生系统调用号.
pub const SYS_FDATASYNC: u64 = 83;

/// `SYS_TIMERFD_CREATE` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMERFD_CREATE: u64 = 85;

/// `SYS_TIMERFD_SETTIME` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMERFD_SETTIME: u64 = 86;

/// `SYS_TIMERFD_GETTIME` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMERFD_GETTIME: u64 = 87;

/// `SYS_UTIMENSAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_UTIMENSAT: u64 = 88;

/// `SYS_CAPGET` — Linux `aarch64` 原生系统调用号.
pub const SYS_CAPGET: u64 = 90;

/// `SYS_CAPSET` — Linux `aarch64` 原生系统调用号.
pub const SYS_CAPSET: u64 = 91;

/// `SYS_EXIT` — Linux `aarch64` 原生系统调用号.
pub const SYS_EXIT: u64 = 93;

/// `SYS_EXIT_GROUP` — Linux `aarch64` 原生系统调用号.
pub const SYS_EXIT_GROUP: u64 = 94;

/// `SYS_WAITID` — Linux `aarch64` 原生系统调用号.
pub const SYS_WAITID: u64 = 95;

/// `SYS_SET_TID_ADDRESS` — Linux `aarch64` 原生系统调用号.
pub const SYS_SET_TID_ADDRESS: u64 = 96;

/// `SYS_UNSHARE` — Linux `aarch64` 原生系统调用号.
pub const SYS_UNSHARE: u64 = 97;

/// `SYS_FUTEX` — Linux `aarch64` 原生系统调用号.
pub const SYS_FUTEX: u64 = 98;

/// `SYS_SET_ROBUST_LIST` — Linux `aarch64` 原生系统调用号.
pub const SYS_SET_ROBUST_LIST: u64 = 99;

/// `SYS_GET_ROBUST_LIST` — Linux `aarch64` 原生系统调用号.
pub const SYS_GET_ROBUST_LIST: u64 = 100;

/// `SYS_NANOSLEEP` — Linux `aarch64` 原生系统调用号.
pub const SYS_NANOSLEEP: u64 = 101;

/// `SYS_GETITIMER` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETITIMER: u64 = 102;

/// `SYS_SETITIMER` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETITIMER: u64 = 103;

/// `SYS_KEXEC_LOAD` — Linux `aarch64` 原生系统调用号.
pub const SYS_KEXEC_LOAD: u64 = 104;

/// `SYS_TIMER_CREATE` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMER_CREATE: u64 = 107;

/// `SYS_TIMER_GETTIME` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMER_GETTIME: u64 = 108;

/// `SYS_TIMER_GETOVERRUN` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMER_GETOVERRUN: u64 = 109;

/// `SYS_TIMER_SETTIME` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMER_SETTIME: u64 = 110;

/// `SYS_TIMER_DELETE` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMER_DELETE: u64 = 111;

/// `SYS_CLOCK_SETTIME` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLOCK_SETTIME: u64 = 112;

/// `SYS_CLOCK_GETTIME` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLOCK_GETTIME: u64 = 113;

/// `SYS_CLOCK_GETRES` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLOCK_GETRES: u64 = 114;

/// `SYS_CLOCK_NANOSLEEP` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLOCK_NANOSLEEP: u64 = 115;

/// `SYS_SCHED_SETSCHEDULER` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_SETSCHEDULER: u64 = 119;

/// `SYS_SCHED_GETSCHEDULER` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_GETSCHEDULER: u64 = 120;

/// `SYS_SCHED_SETAFFINITY` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_SETAFFINITY: u64 = 122;

/// `SYS_SCHED_GETAFFINITY` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_GETAFFINITY: u64 = 123;

/// `SYS_SCHED_YIELD` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_YIELD: u64 = 124;

/// `SYS_KILL` — Linux `aarch64` 原生系统调用号.
pub const SYS_KILL: u64 = 129;

/// `SYS_TGKILL` — Linux `aarch64` 原生系统调用号.
pub const SYS_TGKILL: u64 = 131;

/// `SYS_SIGALTSTACK` — Linux `aarch64` 原生系统调用号.
pub const SYS_SIGALTSTACK: u64 = 132;

/// `SYS_RT_SIGSUSPEND` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGSUSPEND: u64 = 133;

/// `SYS_RT_SIGACTION` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGACTION: u64 = 134;

/// `SYS_RT_SIGPROCMASK` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGPROCMASK: u64 = 135;

/// `SYS_RT_SIGPENDING` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGPENDING: u64 = 136;

/// `SYS_RT_SIGTIMEDWAIT` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGTIMEDWAIT: u64 = 137;

/// `SYS_RT_SIGQUEUEINFO` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGQUEUEINFO: u64 = 138;

/// `SYS_RT_SIGRETURN` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_SIGRETURN: u64 = 139;

/// `SYS_SETPRIORITY` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETPRIORITY: u64 = 140;

/// `SYS_GETPRIORITY` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETPRIORITY: u64 = 141;

/// `SYS_REBOOT` — Linux `aarch64` 原生系统调用号.
pub const SYS_REBOOT: u64 = 142;

/// `SYS_SETREGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETREGID: u64 = 143;

/// `SYS_SETGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETGID: u64 = 144;

/// `SYS_SETREUID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETREUID: u64 = 145;

/// `SYS_SETUID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETUID: u64 = 146;

/// `SYS_SETRESUID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETRESUID: u64 = 147;

/// `SYS_GETRESUID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETRESUID: u64 = 148;

/// `SYS_SETRESGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETRESGID: u64 = 149;

/// `SYS_GETRESGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETRESGID: u64 = 150;

/// `SYS_TIMES` — Linux `aarch64` 原生系统调用号.
pub const SYS_TIMES: u64 = 153;

/// `SYS_SETPGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETPGID: u64 = 154;

/// `SYS_GETPGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETPGID: u64 = 155;

/// `SYS_GETSID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETSID: u64 = 156;

/// `SYS_SETSID` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETSID: u64 = 157;

/// `SYS_GETGROUPS` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETGROUPS: u64 = 158;

/// `SYS_SETGROUPS` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETGROUPS: u64 = 159;

/// `SYS_UNAME` — Linux `aarch64` 原生系统调用号.
pub const SYS_UNAME: u64 = 160;

/// `SYS_SETHOSTNAME` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETHOSTNAME: u64 = 161;

/// `SYS_SETDOMAINNAME` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETDOMAINNAME: u64 = 162;

/// `SYS_GETRLIMIT` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETRLIMIT: u64 = 163;

/// `SYS_SETRLIMIT` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETRLIMIT: u64 = 164;

/// `SYS_GETRUSAGE` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETRUSAGE: u64 = 165;

/// `SYS_UMASK` — Linux `aarch64` 原生系统调用号.
pub const SYS_UMASK: u64 = 166;

/// `SYS_PRCTL` — Linux `aarch64` 原生系统调用号.
pub const SYS_PRCTL: u64 = 167;

/// `SYS_GETCPU` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETCPU: u64 = 168;

/// `SYS_GETTIMEOFDAY` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETTIMEOFDAY: u64 = 169;

/// `SYS_SETTIMEOFDAY` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETTIMEOFDAY: u64 = 170;

/// `SYS_ADJTIMEX` — Linux `aarch64` 原生系统调用号.
pub const SYS_ADJTIMEX: u64 = 171;

/// `SYS_GETPID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETPID: u64 = 172;

/// `SYS_GETPPID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETPPID: u64 = 173;

/// `SYS_GETUID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETUID: u64 = 174;

/// `SYS_GETEUID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETEUID: u64 = 175;

/// `SYS_GETGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETGID: u64 = 176;

/// `SYS_GETEGID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETEGID: u64 = 177;

/// `SYS_GETTID` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETTID: u64 = 178;

/// `SYS_SYSINFO` — Linux `aarch64` 原生系统调用号.
pub const SYS_SYSINFO: u64 = 179;

/// `SYS_SOCKET` — Linux `aarch64` 原生系统调用号.
pub const SYS_SOCKET: u64 = 198;

/// `SYS_SOCKETPAIR` — Linux `aarch64` 原生系统调用号.
pub const SYS_SOCKETPAIR: u64 = 199;

/// `SYS_BIND` — Linux `aarch64` 原生系统调用号.
pub const SYS_BIND: u64 = 200;

/// `SYS_LISTEN` — Linux `aarch64` 原生系统调用号.
pub const SYS_LISTEN: u64 = 201;

/// `SYS_ACCEPT` — Linux `aarch64` 原生系统调用号.
pub const SYS_ACCEPT: u64 = 202;

/// `SYS_CONNECT` — Linux `aarch64` 原生系统调用号.
pub const SYS_CONNECT: u64 = 203;

/// `SYS_GETSOCKNAME` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETSOCKNAME: u64 = 204;

/// `SYS_GETPEERNAME` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETPEERNAME: u64 = 205;

/// `SYS_SENDTO` — Linux `aarch64` 原生系统调用号.
pub const SYS_SENDTO: u64 = 206;

/// `SYS_RECVFROM` — Linux `aarch64` 原生系统调用号.
pub const SYS_RECVFROM: u64 = 207;

/// `SYS_SETSOCKOPT` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETSOCKOPT: u64 = 208;

/// `SYS_GETSOCKOPT` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETSOCKOPT: u64 = 209;

/// `SYS_SHUTDOWN` — Linux `aarch64` 原生系统调用号.
pub const SYS_SHUTDOWN: u64 = 210;

/// `SYS_SENDMSG` — Linux `aarch64` 原生系统调用号.
pub const SYS_SENDMSG: u64 = 211;

/// `SYS_RECVMSG` — Linux `aarch64` 原生系统调用号.
pub const SYS_RECVMSG: u64 = 212;

/// `SYS_BRK` — Linux `aarch64` 原生系统调用号.
pub const SYS_BRK: u64 = 214;

/// `SYS_MUNMAP` — Linux `aarch64` 原生系统调用号.
pub const SYS_MUNMAP: u64 = 215;

/// `SYS_MREMAP` — Linux `aarch64` 原生系统调用号.
pub const SYS_MREMAP: u64 = 216;

/// `SYS_CLONE` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLONE: u64 = 220;

/// `SYS_EXECVE` — Linux `aarch64` 原生系统调用号.
pub const SYS_EXECVE: u64 = 221;

/// `SYS_MMAP` — Linux `aarch64` 原生系统调用号.
pub const SYS_MMAP: u64 = 222;

/// `SYS_MPROTECT` — Linux `aarch64` 原生系统调用号.
pub const SYS_MPROTECT: u64 = 226;

/// `SYS_MSYNC` — Linux `aarch64` 原生系统调用号.
pub const SYS_MSYNC: u64 = 227;

/// `SYS_MLOCK` — Linux `aarch64` 原生系统调用号.
pub const SYS_MLOCK: u64 = 228;

/// `SYS_MUNLOCK` — Linux `aarch64` 原生系统调用号.
pub const SYS_MUNLOCK: u64 = 229;

/// `SYS_MLOCKALL` — Linux `aarch64` 原生系统调用号.
pub const SYS_MLOCKALL: u64 = 230;

/// `SYS_MUNLOCKALL` — Linux `aarch64` 原生系统调用号.
pub const SYS_MUNLOCKALL: u64 = 231;

/// `SYS_MINCORE` — Linux `aarch64` 原生系统调用号.
pub const SYS_MINCORE: u64 = 232;

/// `SYS_MADVISE` — Linux `aarch64` 原生系统调用号.
pub const SYS_MADVISE: u64 = 233;

/// `SYS_MBIND` — Linux `aarch64` 原生系统调用号.
pub const SYS_MBIND: u64 = 235;

/// `SYS_GET_MEMPOLICY` — Linux `aarch64` 原生系统调用号.
pub const SYS_GET_MEMPOLICY: u64 = 236;

/// `SYS_SET_MEMPOLICY` — Linux `aarch64` 原生系统调用号.
pub const SYS_SET_MEMPOLICY: u64 = 237;

/// `SYS_MIGRATE_PAGES` — Linux `aarch64` 原生系统调用号.
pub const SYS_MIGRATE_PAGES: u64 = 238;

/// `SYS_RT_TGSIGQUEUEINFO` — Linux `aarch64` 原生系统调用号.
pub const SYS_RT_TGSIGQUEUEINFO: u64 = 240;

/// `SYS_ACCEPT4` — Linux `aarch64` 原生系统调用号.
pub const SYS_ACCEPT4: u64 = 242;

/// `SYS_RECVMMSG` — Linux `aarch64` 原生系统调用号.
pub const SYS_RECVMMSG: u64 = 243;

/// `SYS_WAIT4` — Linux `aarch64` 原生系统调用号.
pub const SYS_WAIT4: u64 = 260;

/// `SYS_PRLIMIT64` — Linux `aarch64` 原生系统调用号.
pub const SYS_PRLIMIT64: u64 = 261;

/// `SYS_NAME_TO_HANDLE_AT` — Linux `aarch64` 原生系统调用号.
pub const SYS_NAME_TO_HANDLE_AT: u64 = 264;

/// `SYS_OPEN_BY_HANDLE_AT` — Linux `aarch64` 原生系统调用号.
pub const SYS_OPEN_BY_HANDLE_AT: u64 = 265;

/// `SYS_SETNS` — Linux `aarch64` 原生系统调用号.
pub const SYS_SETNS: u64 = 268;

/// `SYS_SENDMMSG` — Linux `aarch64` 原生系统调用号.
pub const SYS_SENDMMSG: u64 = 269;

/// `SYS_PROCESS_VM_READV` — Linux `aarch64` 原生系统调用号.
pub const SYS_PROCESS_VM_READV: u64 = 270;

/// `SYS_PROCESS_VM_WRITEV` — Linux `aarch64` 原生系统调用号.
pub const SYS_PROCESS_VM_WRITEV: u64 = 271;

/// `SYS_SCHED_SETATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_SETATTR: u64 = 274;

/// `SYS_SCHED_GETATTR` — Linux `aarch64` 原生系统调用号.
pub const SYS_SCHED_GETATTR: u64 = 275;

/// `SYS_RENAMEAT2` — Linux `aarch64` 原生系统调用号.
pub const SYS_RENAMEAT2: u64 = 276;

/// `SYS_SECCOMP` — Linux `aarch64` 原生系统调用号.
pub const SYS_SECCOMP: u64 = 277;

/// `SYS_GETRANDOM` — Linux `aarch64` 原生系统调用号.
pub const SYS_GETRANDOM: u64 = 278;

/// `SYS_MEMFD_CREATE` — Linux `aarch64` 原生系统调用号.
pub const SYS_MEMFD_CREATE: u64 = 279;

/// `SYS_BPF` — Linux `aarch64` 原生系统调用号.
pub const SYS_BPF: u64 = 280;

/// `SYS_EXECVEAT` — Linux `aarch64` 原生系统调用号.
pub const SYS_EXECVEAT: u64 = 281;

/// `SYS_USERFAULTFD` — Linux `aarch64` 原生系统调用号.
pub const SYS_USERFAULTFD: u64 = 282;

/// `SYS_COPY_FILE_RANGE` — Linux `aarch64` 原生系统调用号.
pub const SYS_COPY_FILE_RANGE: u64 = 285;

/// `SYS_PREADV2` — Linux `aarch64` 原生系统调用号.
pub const SYS_PREADV2: u64 = 286;

/// `SYS_PWRITEV2` — Linux `aarch64` 原生系统调用号.
pub const SYS_PWRITEV2: u64 = 287;

/// `SYS_STATX` — Linux `aarch64` 原生系统调用号.
pub const SYS_STATX: u64 = 291;

/// `SYS_RSEQ` — Linux `aarch64` 原生系统调用号.
pub const SYS_RSEQ: u64 = 293;

/// `SYS_PIDFD_SEND_SIGNAL` — Linux `aarch64` 原生系统调用号.
pub const SYS_PIDFD_SEND_SIGNAL: u64 = 424;

/// `SYS_IO_URING_SETUP` — Linux `aarch64` 原生系统调用号.
pub const SYS_IO_URING_SETUP: u64 = 425;

/// `SYS_IO_URING_ENTER` — Linux `aarch64` 原生系统调用号.
pub const SYS_IO_URING_ENTER: u64 = 426;

/// `SYS_IO_URING_REGISTER` — Linux `aarch64` 原生系统调用号.
pub const SYS_IO_URING_REGISTER: u64 = 427;

/// `SYS_PIDFD_OPEN` — Linux `aarch64` 原生系统调用号.
pub const SYS_PIDFD_OPEN: u64 = 434;

/// `SYS_CLONE3` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLONE3: u64 = 435;

/// `SYS_CLOSE_RANGE` — Linux `aarch64` 原生系统调用号.
pub const SYS_CLOSE_RANGE: u64 = 436;

/// `SYS_OPENAT2` — Linux `aarch64` 原生系统调用号.
pub const SYS_OPENAT2: u64 = 437;

/// `SYS_PIDFD_GETFD` — Linux `aarch64` 原生系统调用号.
pub const SYS_PIDFD_GETFD: u64 = 438;

/// `SYS_FACCESSAT2` — Linux `aarch64` 原生系统调用号.
pub const SYS_FACCESSAT2: u64 = 439;

/// `SYS_EPOLL_PWAIT2` — Linux `aarch64` 原生系统调用号.
pub const SYS_EPOLL_PWAIT2: u64 = 441;

/// `SYS_FCHMODAT2` — Linux `aarch64` 原生系统调用号.
pub const SYS_FCHMODAT2: u64 = 452;
