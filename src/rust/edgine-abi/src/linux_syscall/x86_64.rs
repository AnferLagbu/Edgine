//! Linux `x86_64` 原生 syscall 编号表.
//!
//! 只收起 Edgine 已使用或明确登记在本表的 Linux 公共 syscall；数值以 Linux
//! `x86_64` UAPI `asm/unistd` 头文件为准。私有 EG/SGEG 编号不在本表，
//! 见 [`super::private`]。

/// `SYS_READ` — Linux `x86_64` 原生系统调用号.
pub const SYS_READ: u64 = 0;

/// `SYS_WRITE` — Linux `x86_64` 原生系统调用号.
pub const SYS_WRITE: u64 = 1;

/// `SYS_OPEN` — Linux `x86_64` 原生系统调用号.
pub const SYS_OPEN: u64 = 2;

/// `SYS_CLOSE` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLOSE: u64 = 3;

/// `SYS_STAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_STAT: u64 = 4;

/// `SYS_FSTAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_FSTAT: u64 = 5;

/// `SYS_LSTAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_LSTAT: u64 = 6;

/// `SYS_POLL` — Linux `x86_64` 原生系统调用号.
pub const SYS_POLL: u64 = 7;

/// `SYS_LSEEK` — Linux `x86_64` 原生系统调用号.
pub const SYS_LSEEK: u64 = 8;

/// `SYS_MMAP` — Linux `x86_64` 原生系统调用号.
pub const SYS_MMAP: u64 = 9;

/// `SYS_MPROTECT` — Linux `x86_64` 原生系统调用号.
pub const SYS_MPROTECT: u64 = 10;

/// `SYS_MUNMAP` — Linux `x86_64` 原生系统调用号.
pub const SYS_MUNMAP: u64 = 11;

/// `SYS_BRK` — Linux `x86_64` 原生系统调用号.
pub const SYS_BRK: u64 = 12;

/// `SYS_RT_SIGACTION` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGACTION: u64 = 13;

/// `SYS_RT_SIGPROCMASK` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGPROCMASK: u64 = 14;

/// `SYS_RT_SIGRETURN` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGRETURN: u64 = 15;

/// `SYS_IOCTL` — Linux `x86_64` 原生系统调用号.
pub const SYS_IOCTL: u64 = 16;

/// `SYS_PREAD64` — Linux `x86_64` 原生系统调用号.
pub const SYS_PREAD64: u64 = 17;

/// `SYS_PWRITE64` — Linux `x86_64` 原生系统调用号.
pub const SYS_PWRITE64: u64 = 18;

/// `SYS_READV` — Linux `x86_64` 原生系统调用号.
pub const SYS_READV: u64 = 19;

/// `SYS_WRITEV` — Linux `x86_64` 原生系统调用号.
pub const SYS_WRITEV: u64 = 20;

/// `SYS_ACCESS` — Linux `x86_64` 原生系统调用号.
pub const SYS_ACCESS: u64 = 21;

/// `SYS_PIPE` — Linux `x86_64` 原生系统调用号.
pub const SYS_PIPE: u64 = 22;

/// `SYS_SELECT` — Linux `x86_64` 原生系统调用号.
pub const SYS_SELECT: u64 = 23;

/// `SYS_SCHED_YIELD` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_YIELD: u64 = 24;

/// `SYS_MREMAP` — Linux `x86_64` 原生系统调用号.
pub const SYS_MREMAP: u64 = 25;

/// `SYS_MSYNC` — Linux `x86_64` 原生系统调用号.
pub const SYS_MSYNC: u64 = 26;

/// `SYS_MINCORE` — Linux `x86_64` 原生系统调用号.
pub const SYS_MINCORE: u64 = 27;

/// `SYS_MADVISE` — Linux `x86_64` 原生系统调用号.
pub const SYS_MADVISE: u64 = 28;

/// `SYS_DUP` — Linux `x86_64` 原生系统调用号.
pub const SYS_DUP: u64 = 32;

/// `SYS_DUP2` — Linux `x86_64` 原生系统调用号.
pub const SYS_DUP2: u64 = 33;

/// `SYS_PAUSE` — Linux `x86_64` 原生系统调用号.
pub const SYS_PAUSE: u64 = 34;

/// `SYS_NANOSLEEP` — Linux `x86_64` 原生系统调用号.
pub const SYS_NANOSLEEP: u64 = 35;

/// `SYS_GETITIMER` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETITIMER: u64 = 36;

/// `SYS_ALARM` — Linux `x86_64` 原生系统调用号.
pub const SYS_ALARM: u64 = 37;

/// `SYS_SETITIMER` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETITIMER: u64 = 38;

/// `SYS_GETPID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETPID: u64 = 39;

/// `SYS_SENDFILE` — Linux `x86_64` 原生系统调用号.
pub const SYS_SENDFILE: u64 = 40;

/// `SYS_SOCKET` — Linux `x86_64` 原生系统调用号.
pub const SYS_SOCKET: u64 = 41;

/// `SYS_CONNECT` — Linux `x86_64` 原生系统调用号.
pub const SYS_CONNECT: u64 = 42;

/// `SYS_ACCEPT` — Linux `x86_64` 原生系统调用号.
pub const SYS_ACCEPT: u64 = 43;

/// `SYS_SENDTO` — Linux `x86_64` 原生系统调用号.
pub const SYS_SENDTO: u64 = 44;

/// `SYS_RECVFROM` — Linux `x86_64` 原生系统调用号.
pub const SYS_RECVFROM: u64 = 45;

/// `SYS_SENDMSG` — Linux `x86_64` 原生系统调用号.
pub const SYS_SENDMSG: u64 = 46;

/// `SYS_RECVMSG` — Linux `x86_64` 原生系统调用号.
pub const SYS_RECVMSG: u64 = 47;

/// `SYS_SHUTDOWN` — Linux `x86_64` 原生系统调用号.
pub const SYS_SHUTDOWN: u64 = 48;

/// `SYS_BIND` — Linux `x86_64` 原生系统调用号.
pub const SYS_BIND: u64 = 49;

/// `SYS_LISTEN` — Linux `x86_64` 原生系统调用号.
pub const SYS_LISTEN: u64 = 50;

/// `SYS_GETSOCKNAME` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETSOCKNAME: u64 = 51;

/// `SYS_GETPEERNAME` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETPEERNAME: u64 = 52;

/// `SYS_SOCKETPAIR` — Linux `x86_64` 原生系统调用号.
pub const SYS_SOCKETPAIR: u64 = 53;

/// `SYS_SETSOCKOPT` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETSOCKOPT: u64 = 54;

/// `SYS_GETSOCKOPT` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETSOCKOPT: u64 = 55;

/// `SYS_CLONE` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLONE: u64 = 56;

/// `SYS_FORK` — Linux `x86_64` 原生系统调用号.
pub const SYS_FORK: u64 = 57;

/// `SYS_EXECVE` — Linux `x86_64` 原生系统调用号.
pub const SYS_EXECVE: u64 = 59;

/// `SYS_EXIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_EXIT: u64 = 60;

/// `SYS_WAIT4` — Linux `x86_64` 原生系统调用号.
pub const SYS_WAIT4: u64 = 61;

/// `SYS_KILL` — Linux `x86_64` 原生系统调用号.
pub const SYS_KILL: u64 = 62;

/// `SYS_UNAME` — Linux `x86_64` 原生系统调用号.
pub const SYS_UNAME: u64 = 63;

/// `SYS_FCNTL` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCNTL: u64 = 72;

/// `SYS_FLOCK` — Linux `x86_64` 原生系统调用号.
pub const SYS_FLOCK: u64 = 73;

/// `SYS_FSYNC` — Linux `x86_64` 原生系统调用号.
pub const SYS_FSYNC: u64 = 74;

/// `SYS_FDATASYNC` — Linux `x86_64` 原生系统调用号.
pub const SYS_FDATASYNC: u64 = 75;

/// `SYS_TRUNCATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_TRUNCATE: u64 = 76;

/// `SYS_FTRUNCATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_FTRUNCATE: u64 = 77;

/// `SYS_GETDENTS` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETDENTS: u64 = 78;

/// `SYS_GETCWD` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETCWD: u64 = 79;

/// `SYS_CHDIR` — Linux `x86_64` 原生系统调用号.
pub const SYS_CHDIR: u64 = 80;

/// `SYS_FCHDIR` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCHDIR: u64 = 81;

/// `SYS_RENAME` — Linux `x86_64` 原生系统调用号.
pub const SYS_RENAME: u64 = 82;

/// `SYS_MKDIR` — Linux `x86_64` 原生系统调用号.
pub const SYS_MKDIR: u64 = 83;

/// `SYS_RMDIR` — Linux `x86_64` 原生系统调用号.
pub const SYS_RMDIR: u64 = 84;

/// `SYS_CREAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_CREAT: u64 = 85;

/// `SYS_LINK` — Linux `x86_64` 原生系统调用号.
pub const SYS_LINK: u64 = 86;

/// `SYS_UNLINK` — Linux `x86_64` 原生系统调用号.
pub const SYS_UNLINK: u64 = 87;

/// `SYS_SYMLINK` — Linux `x86_64` 原生系统调用号.
pub const SYS_SYMLINK: u64 = 88;

/// `SYS_READLINK` — Linux `x86_64` 原生系统调用号.
pub const SYS_READLINK: u64 = 89;

/// `SYS_CHMOD` — Linux `x86_64` 原生系统调用号.
pub const SYS_CHMOD: u64 = 90;

/// `SYS_FCHMOD` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCHMOD: u64 = 91;

/// `SYS_CHOWN` — Linux `x86_64` 原生系统调用号.
pub const SYS_CHOWN: u64 = 92;

/// `SYS_FCHOWN` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCHOWN: u64 = 93;

/// `SYS_UMASK` — Linux `x86_64` 原生系统调用号.
pub const SYS_UMASK: u64 = 95;

/// `SYS_GETTIMEOFDAY` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETTIMEOFDAY: u64 = 96;

/// `SYS_GETRLIMIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETRLIMIT: u64 = 97;

/// `SYS_GETRUSAGE` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETRUSAGE: u64 = 98;

/// `SYS_SYSINFO` — Linux `x86_64` 原生系统调用号.
pub const SYS_SYSINFO: u64 = 99;

/// `SYS_TIMES` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMES: u64 = 100;

/// `SYS_GETUID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETUID: u64 = 102;

/// `SYS_GETGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETGID: u64 = 104;

/// `SYS_SETUID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETUID: u64 = 105;

/// `SYS_SETGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETGID: u64 = 106;

/// `SYS_GETEUID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETEUID: u64 = 107;

/// `SYS_GETEGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETEGID: u64 = 108;

/// `SYS_SETPGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETPGID: u64 = 109;

/// `SYS_GETPPID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETPPID: u64 = 110;

/// `SYS_SETSID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETSID: u64 = 112;

/// `SYS_SETREUID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETREUID: u64 = 113;

/// `SYS_SETREGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETREGID: u64 = 114;

/// `SYS_GETGROUPS` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETGROUPS: u64 = 115;

/// `SYS_SETGROUPS` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETGROUPS: u64 = 116;

/// `SYS_SETRESUID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETRESUID: u64 = 117;

/// `SYS_GETRESUID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETRESUID: u64 = 118;

/// `SYS_SETRESGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETRESGID: u64 = 119;

/// `SYS_GETRESGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETRESGID: u64 = 120;

/// `SYS_GETPGID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETPGID: u64 = 121;

/// `SYS_GETSID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETSID: u64 = 124;

/// `SYS_CAPGET` — Linux `x86_64` 原生系统调用号.
pub const SYS_CAPGET: u64 = 125;

/// `SYS_CAPSET` — Linux `x86_64` 原生系统调用号.
pub const SYS_CAPSET: u64 = 126;

/// `SYS_RT_SIGPENDING` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGPENDING: u64 = 127;

/// `SYS_RT_SIGTIMEDWAIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGTIMEDWAIT: u64 = 128;

/// `SYS_RT_SIGQUEUEINFO` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGQUEUEINFO: u64 = 129;

/// `SYS_RT_SIGSUSPEND` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_SIGSUSPEND: u64 = 130;

/// `SYS_SIGALTSTACK` — Linux `x86_64` 原生系统调用号.
pub const SYS_SIGALTSTACK: u64 = 131;

/// `SYS_MKNOD` — Linux `x86_64` 原生系统调用号.
pub const SYS_MKNOD: u64 = 133;

/// `SYS_STATFS` — Linux `x86_64` 原生系统调用号.
pub const SYS_STATFS: u64 = 137;

/// `SYS_FSTATFS` — Linux `x86_64` 原生系统调用号.
pub const SYS_FSTATFS: u64 = 138;

/// `SYS_GETPRIORITY` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETPRIORITY: u64 = 140;

/// `SYS_SETPRIORITY` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETPRIORITY: u64 = 141;

/// `SYS_SCHED_SETSCHEDULER` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_SETSCHEDULER: u64 = 144;

/// `SYS_SCHED_GETSCHEDULER` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_GETSCHEDULER: u64 = 145;

/// `SYS_MLOCK` — Linux `x86_64` 原生系统调用号.
pub const SYS_MLOCK: u64 = 149;

/// `SYS_MUNLOCK` — Linux `x86_64` 原生系统调用号.
pub const SYS_MUNLOCK: u64 = 150;

/// `SYS_MLOCKALL` — Linux `x86_64` 原生系统调用号.
pub const SYS_MLOCKALL: u64 = 151;

/// `SYS_MUNLOCKALL` — Linux `x86_64` 原生系统调用号.
pub const SYS_MUNLOCKALL: u64 = 152;

/// `SYS_PIVOT_ROOT` — Linux `x86_64` 原生系统调用号.
pub const SYS_PIVOT_ROOT: u64 = 155;

/// `SYS_PRCTL` — Linux `x86_64` 原生系统调用号.
pub const SYS_PRCTL: u64 = 157;

/// `SYS_ARCH_PRCTL` — Linux `x86_64` 原生系统调用号.
pub const SYS_ARCH_PRCTL: u64 = 158;

/// `SYS_ADJTIMEX` — Linux `x86_64` 原生系统调用号.
pub const SYS_ADJTIMEX: u64 = 159;

/// `SYS_SETRLIMIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETRLIMIT: u64 = 160;

/// `SYS_CHROOT` — Linux `x86_64` 原生系统调用号.
pub const SYS_CHROOT: u64 = 161;

/// `SYS_SYNC` — Linux `x86_64` 原生系统调用号.
pub const SYS_SYNC: u64 = 162;

/// `SYS_SETTIMEOFDAY` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETTIMEOFDAY: u64 = 164;

/// `SYS_MOUNT` — Linux `x86_64` 原生系统调用号.
pub const SYS_MOUNT: u64 = 165;

/// `SYS_UMOUNT2` — Linux `x86_64` 原生系统调用号.
pub const SYS_UMOUNT2: u64 = 166;

/// `SYS_REBOOT` — Linux `x86_64` 原生系统调用号.
pub const SYS_REBOOT: u64 = 169;

/// `SYS_SETHOSTNAME` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETHOSTNAME: u64 = 170;

/// `SYS_SETDOMAINNAME` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETDOMAINNAME: u64 = 171;

/// `SYS_GETTID` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETTID: u64 = 186;

/// `SYS_SETXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETXATTR: u64 = 188;

/// `SYS_LSETXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_LSETXATTR: u64 = 189;

/// `SYS_FSETXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_FSETXATTR: u64 = 190;

/// `SYS_GETXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETXATTR: u64 = 191;

/// `SYS_LGETXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_LGETXATTR: u64 = 192;

/// `SYS_FGETXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_FGETXATTR: u64 = 193;

/// `SYS_LISTXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_LISTXATTR: u64 = 194;

/// `SYS_LLISTXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_LLISTXATTR: u64 = 195;

/// `SYS_FLISTXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_FLISTXATTR: u64 = 196;

/// `SYS_REMOVEXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_REMOVEXATTR: u64 = 197;

/// `SYS_LREMOVEXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_LREMOVEXATTR: u64 = 198;

/// `SYS_FREMOVEXATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_FREMOVEXATTR: u64 = 199;

/// `SYS_TIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIME: u64 = 201;

/// `SYS_FUTEX` — Linux `x86_64` 原生系统调用号.
pub const SYS_FUTEX: u64 = 202;

/// `SYS_SCHED_SETAFFINITY` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_SETAFFINITY: u64 = 203;

/// `SYS_SCHED_GETAFFINITY` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_GETAFFINITY: u64 = 204;

/// `SYS_EPOLL_CREATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_EPOLL_CREATE: u64 = 213;

/// `SYS_GETDENTS64` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETDENTS64: u64 = 217;

/// `SYS_SET_TID_ADDRESS` — Linux `x86_64` 原生系统调用号.
pub const SYS_SET_TID_ADDRESS: u64 = 218;

/// `SYS_TIMER_CREATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMER_CREATE: u64 = 222;

/// `SYS_TIMER_SETTIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMER_SETTIME: u64 = 223;

/// `SYS_TIMER_GETTIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMER_GETTIME: u64 = 224;

/// `SYS_TIMER_GETOVERRUN` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMER_GETOVERRUN: u64 = 225;

/// `SYS_TIMER_DELETE` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMER_DELETE: u64 = 226;

/// `SYS_CLOCK_SETTIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLOCK_SETTIME: u64 = 227;

/// `SYS_CLOCK_GETTIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLOCK_GETTIME: u64 = 228;

/// `SYS_CLOCK_GETRES` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLOCK_GETRES: u64 = 229;

/// `SYS_CLOCK_NANOSLEEP` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLOCK_NANOSLEEP: u64 = 230;

/// `SYS_EXIT_GROUP` — Linux `x86_64` 原生系统调用号.
pub const SYS_EXIT_GROUP: u64 = 231;

/// `SYS_EPOLL_WAIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_EPOLL_WAIT: u64 = 232;

/// `SYS_EPOLL_CTL` — Linux `x86_64` 原生系统调用号.
pub const SYS_EPOLL_CTL: u64 = 233;

/// `SYS_TGKILL` — Linux `x86_64` 原生系统调用号.
pub const SYS_TGKILL: u64 = 234;

/// `SYS_MBIND` — Linux `x86_64` 原生系统调用号.
pub const SYS_MBIND: u64 = 237;

/// `SYS_SET_MEMPOLICY` — Linux `x86_64` 原生系统调用号.
pub const SYS_SET_MEMPOLICY: u64 = 238;

/// `SYS_GET_MEMPOLICY` — Linux `x86_64` 原生系统调用号.
pub const SYS_GET_MEMPOLICY: u64 = 239;

/// `SYS_KEXEC_LOAD` — Linux `x86_64` 原生系统调用号.
pub const SYS_KEXEC_LOAD: u64 = 246;

/// `SYS_WAITID` — Linux `x86_64` 原生系统调用号.
pub const SYS_WAITID: u64 = 247;

/// `SYS_INOTIFY_INIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_INOTIFY_INIT: u64 = 253;

/// `SYS_INOTIFY_ADD_WATCH` — Linux `x86_64` 原生系统调用号.
pub const SYS_INOTIFY_ADD_WATCH: u64 = 254;

/// `SYS_INOTIFY_RM_WATCH` — Linux `x86_64` 原生系统调用号.
pub const SYS_INOTIFY_RM_WATCH: u64 = 255;

/// `SYS_MIGRATE_PAGES` — Linux `x86_64` 原生系统调用号.
pub const SYS_MIGRATE_PAGES: u64 = 256;

/// `SYS_OPENAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_OPENAT: u64 = 257;

/// `SYS_MKDIRAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_MKDIRAT: u64 = 258;

/// `SYS_MKNODAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_MKNODAT: u64 = 259;

/// `SYS_FCHOWNAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCHOWNAT: u64 = 260;

/// `SYS_NEWFSTATAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_NEWFSTATAT: u64 = 262;

/// `SYS_UNLINKAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_UNLINKAT: u64 = 263;

/// `SYS_RENAMEAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_RENAMEAT: u64 = 264;

/// `SYS_LINKAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_LINKAT: u64 = 265;

/// `SYS_SYMLINKAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_SYMLINKAT: u64 = 266;

/// `SYS_READLINKAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_READLINKAT: u64 = 267;

/// `SYS_FCHMODAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCHMODAT: u64 = 268;

/// `SYS_FACCESSAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_FACCESSAT: u64 = 269;

/// `SYS_PSELECT6` — Linux `x86_64` 原生系统调用号.
pub const SYS_PSELECT6: u64 = 270;

/// `SYS_PPOLL` — Linux `x86_64` 原生系统调用号.
pub const SYS_PPOLL: u64 = 271;

/// `SYS_UNSHARE` — Linux `x86_64` 原生系统调用号.
pub const SYS_UNSHARE: u64 = 272;

/// `SYS_SET_ROBUST_LIST` — Linux `x86_64` 原生系统调用号.
pub const SYS_SET_ROBUST_LIST: u64 = 273;

/// `SYS_GET_ROBUST_LIST` — Linux `x86_64` 原生系统调用号.
pub const SYS_GET_ROBUST_LIST: u64 = 274;

/// `SYS_SPLICE` — Linux `x86_64` 原生系统调用号.
pub const SYS_SPLICE: u64 = 275;

/// `SYS_UTIMENSAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_UTIMENSAT: u64 = 280;

/// `SYS_EPOLL_PWAIT` — Linux `x86_64` 原生系统调用号.
pub const SYS_EPOLL_PWAIT: u64 = 281;

/// `SYS_SIGNALFD` — Linux `x86_64` 原生系统调用号.
pub const SYS_SIGNALFD: u64 = 282;

/// `SYS_TIMERFD_CREATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMERFD_CREATE: u64 = 283;

/// `SYS_EVENTFD` — Linux `x86_64` 原生系统调用号.
pub const SYS_EVENTFD: u64 = 284;

/// `SYS_FALLOCATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_FALLOCATE: u64 = 285;

/// `SYS_TIMERFD_SETTIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMERFD_SETTIME: u64 = 286;

/// `SYS_TIMERFD_GETTIME` — Linux `x86_64` 原生系统调用号.
pub const SYS_TIMERFD_GETTIME: u64 = 287;

/// `SYS_ACCEPT4` — Linux `x86_64` 原生系统调用号.
pub const SYS_ACCEPT4: u64 = 288;

/// `SYS_SIGNALFD4` — Linux `x86_64` 原生系统调用号.
pub const SYS_SIGNALFD4: u64 = 289;

/// `SYS_EVENTFD2` — Linux `x86_64` 原生系统调用号.
pub const SYS_EVENTFD2: u64 = 290;

/// `SYS_EPOLL_CREATE1` — Linux `x86_64` 原生系统调用号.
pub const SYS_EPOLL_CREATE1: u64 = 291;

/// `SYS_DUP3` — Linux `x86_64` 原生系统调用号.
pub const SYS_DUP3: u64 = 292;

/// `SYS_PIPE2` — Linux `x86_64` 原生系统调用号.
pub const SYS_PIPE2: u64 = 293;

/// `SYS_INOTIFY_INIT1` — Linux `x86_64` 原生系统调用号.
pub const SYS_INOTIFY_INIT1: u64 = 294;

/// `SYS_PREADV` — Linux `x86_64` 原生系统调用号.
pub const SYS_PREADV: u64 = 295;

/// `SYS_PWRITEV` — Linux `x86_64` 原生系统调用号.
pub const SYS_PWRITEV: u64 = 296;

/// `SYS_RT_TGSIGQUEUEINFO` — Linux `x86_64` 原生系统调用号.
pub const SYS_RT_TGSIGQUEUEINFO: u64 = 297;

/// `SYS_RECVMMSG` — Linux `x86_64` 原生系统调用号.
pub const SYS_RECVMMSG: u64 = 299;

/// `SYS_PRLIMIT64` — Linux `x86_64` 原生系统调用号.
pub const SYS_PRLIMIT64: u64 = 302;

/// `SYS_NAME_TO_HANDLE_AT` — Linux `x86_64` 原生系统调用号.
pub const SYS_NAME_TO_HANDLE_AT: u64 = 303;

/// `SYS_OPEN_BY_HANDLE_AT` — Linux `x86_64` 原生系统调用号.
pub const SYS_OPEN_BY_HANDLE_AT: u64 = 304;

/// `SYS_SENDMMSG` — Linux `x86_64` 原生系统调用号.
pub const SYS_SENDMMSG: u64 = 307;

/// `SYS_SETNS` — Linux `x86_64` 原生系统调用号.
pub const SYS_SETNS: u64 = 308;

/// `SYS_GETCPU` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETCPU: u64 = 309;

/// `SYS_PROCESS_VM_READV` — Linux `x86_64` 原生系统调用号.
pub const SYS_PROCESS_VM_READV: u64 = 310;

/// `SYS_PROCESS_VM_WRITEV` — Linux `x86_64` 原生系统调用号.
pub const SYS_PROCESS_VM_WRITEV: u64 = 311;

/// `SYS_SCHED_SETATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_SETATTR: u64 = 314;

/// `SYS_SCHED_GETATTR` — Linux `x86_64` 原生系统调用号.
pub const SYS_SCHED_GETATTR: u64 = 315;

/// `SYS_RENAMEAT2` — Linux `x86_64` 原生系统调用号.
pub const SYS_RENAMEAT2: u64 = 316;

/// `SYS_SECCOMP` — Linux `x86_64` 原生系统调用号.
pub const SYS_SECCOMP: u64 = 317;

/// `SYS_GETRANDOM` — Linux `x86_64` 原生系统调用号.
pub const SYS_GETRANDOM: u64 = 318;

/// `SYS_MEMFD_CREATE` — Linux `x86_64` 原生系统调用号.
pub const SYS_MEMFD_CREATE: u64 = 319;

/// `SYS_BPF` — Linux `x86_64` 原生系统调用号.
pub const SYS_BPF: u64 = 321;

/// `SYS_EXECVEAT` — Linux `x86_64` 原生系统调用号.
pub const SYS_EXECVEAT: u64 = 322;

/// `SYS_USERFAULTFD` — Linux `x86_64` 原生系统调用号.
pub const SYS_USERFAULTFD: u64 = 323;

/// `SYS_COPY_FILE_RANGE` — Linux `x86_64` 原生系统调用号.
pub const SYS_COPY_FILE_RANGE: u64 = 326;

/// `SYS_PREADV2` — Linux `x86_64` 原生系统调用号.
pub const SYS_PREADV2: u64 = 327;

/// `SYS_PWRITEV2` — Linux `x86_64` 原生系统调用号.
pub const SYS_PWRITEV2: u64 = 328;

/// `SYS_STATX` — Linux `x86_64` 原生系统调用号.
pub const SYS_STATX: u64 = 332;

/// `SYS_RSEQ` — Linux `x86_64` 原生系统调用号.
pub const SYS_RSEQ: u64 = 334;

/// `SYS_PIDFD_SEND_SIGNAL` — Linux `x86_64` 原生系统调用号.
pub const SYS_PIDFD_SEND_SIGNAL: u64 = 424;

/// `SYS_IO_URING_SETUP` — Linux `x86_64` 原生系统调用号.
pub const SYS_IO_URING_SETUP: u64 = 425;

/// `SYS_IO_URING_ENTER` — Linux `x86_64` 原生系统调用号.
pub const SYS_IO_URING_ENTER: u64 = 426;

/// `SYS_IO_URING_REGISTER` — Linux `x86_64` 原生系统调用号.
pub const SYS_IO_URING_REGISTER: u64 = 427;

/// `SYS_PIDFD_OPEN` — Linux `x86_64` 原生系统调用号.
pub const SYS_PIDFD_OPEN: u64 = 434;

/// `SYS_CLONE3` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLONE3: u64 = 435;

/// `SYS_CLOSE_RANGE` — Linux `x86_64` 原生系统调用号.
pub const SYS_CLOSE_RANGE: u64 = 436;

/// `SYS_OPENAT2` — Linux `x86_64` 原生系统调用号.
pub const SYS_OPENAT2: u64 = 437;

/// `SYS_PIDFD_GETFD` — Linux `x86_64` 原生系统调用号.
pub const SYS_PIDFD_GETFD: u64 = 438;

/// `SYS_FACCESSAT2` — Linux `x86_64` 原生系统调用号.
pub const SYS_FACCESSAT2: u64 = 439;

/// `SYS_EPOLL_PWAIT2` — Linux `x86_64` 原生系统调用号.
pub const SYS_EPOLL_PWAIT2: u64 = 441;

/// `SYS_FCHMODAT2` — Linux `x86_64` 原生系统调用号.
pub const SYS_FCHMODAT2: u64 = 452;
