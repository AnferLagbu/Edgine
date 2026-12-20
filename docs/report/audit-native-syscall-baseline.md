# 架构原生 syscall 编号基线审计

> 当前为 x86_64 canonical 加双架构双向翻译：映射表 196 对中 184 对不同号、12 对同号；内核 300 个 `SYS_*`/`EG_*` 常量中 228 个 Linux 相关、72 个私有；发现 `SYS_MSYNC` 漏映射与用户库 `SYS_FSYNC=170` 两处基线缺陷；31 个 x86_64 遗留号均有 aarch64 原生替代路径。

## 一、盘点范围与基线读数

基线提交为 `38540319eeeb6d407a1c40dd94996488e67358bb`（`refactor(kernel): 拆分文件系统与内核域超大源文件`），盘点开始时工作树干净。

| 范围 | 路径 | 行数 | 读数 |
|---|---|---:|---|
| 编号翻译表 | `src/rust/edgine-abi/src/linux_syscall.rs` | 510 | 正向 196 项、反向 196 项，严格互逆，无重复 |
| 内核常量表 | `src/kernel/privileged/syscall/types.rs` | 1309 | 300 个 `SYS_*`/`EG_*` 常量 |
| 特权分发与入口 | `src/kernel/privileged/syscall/dispatch.rs` | 1005 | x86_64 入口 + 共享 `syscall_dispatch` 与回退分支 |
| aarch64 异常入口 | `src/kernel/privileged/arch/aarch64/exception.rs` | 1154 | `svc_handler` 在入口调用 `aarch64_to_canonical` |
| 共享策略分发 | `src/kernel/functions/syscall/dispatch/` | 2139 | `mod/fs/mm/net/other/proc/sgeg/sync` 八文件 |
| 用户库 syscall 面 | `src/user/lib/src/sys/` | 2550 | 107 个 `SYS_*` 常量，`mod.rs` 779 行 |
| ABI 边界测试 | `host-tests/tests/syscall_abi_boundary_test.rs` | 73 | 锁定 translation、legacy 段、私有号透传与未知号 fail-closed |

| 调用链环节 | 当前位置 | 观察到的事实 |
|---|---|---|
| aarch64 入口 | `src/kernel/privileged/arch/aarch64/exception.rs:604` | `frame.x8` 先经 `aarch64_to_canonical` 翻译，再以 canonical 15 判定 `rt_sigreturn` 并进入分发 |
| x86_64 入口 | `src/kernel/privileged/syscall/dispatch.rs:69` | 直接以 `frame.rax` 作为编号，无翻译 |
| 用户库 aarch64 门 | `src/user/lib/src/sys/mod.rs:274-345` | `abi_nr` 调用 `canonical_to_aarch64`；`sys0..sys6` 每调用一次翻译一次 |
| 用户库线程 clone | `src/user/lib/src/sys/thread.rs:134` | `let nr = super::abi_nr(SYS_CLONE);` 走同一翻译路径 |
| 策略分发 | `src/kernel/functions/syscall/dispatch/mod.rs` | 单份源码按 canonical 号匹配各子分发 |
| seccomp / 域门控 | `src/kernel/privileged/syscall/dispatch.rs:207,212` | 消费入口传入的编号；aarch64 当前看到的是翻译后的 canonical 号 |

全仓翻译面引用统计：`canonical_to_aarch64` / `aarch64_to_canonical` / `abi_nr` / `PRIVATE_LEGACY_BASE` 共 49 处，分布在 `linux_syscall.rs`（23）、`syscall_abi_boundary_test.rs`（15）、`user/lib/src/sys/mod.rs`（9）、`exception.rs`（1）、`thread.rs`（1）。

## 二、编号空间与映射表现状

| 区段 | 值域 | 当前含义 | 双架构关系 |
|---|---|---|---|
| Linux 公开号 | `0..0x4000_0000` | Linux UAPI 公共 syscall | 内核与用户库常量按 x86_64 号定义；aarch64 入口与用户库门双向翻译 |
| 私有号段（活动偏移 400..885） | `0x4000_0000..0x4000_2000` | EG/SGEG 私有 syscall | 双架构同号，翻译函数原样透传 |
| legacy 墓碑区 | `0x4000_1000..0x4000_2000` | x86_64 遗留号在 aarch64 的伪私有落点 | 由 `canonical_to_aarch64` 兜底生成，不属于活动私有号 |

关键常量位于 `src/rust/edgine-abi/src/linux_syscall.rs:9-18`：`PRIVATE_BASE=0x4000_0000`、`PRIVATE_LEGACY_BASE=0x4000_1000`、`PRIVATE_END=0x4000_2000`、`UNKNOWN=u64::MAX`。未映射的 canonical 公开号只要小于 `0x1000` 就落入 `PRIVATE_LEGACY_BASE + canonical`，aarch64 入口再把它还原为 canonical 号。

内核 300 个常量的构成：

| 分类 | 数量 | 说明 |
|---|---:|---|
| 映射表中的 Linux 常量 | 196 | 184 个两架构异号，12 个同号 |
| 未进入映射表的 Linux 常量 | 32 | 31 个 x86_64 遗留号 + 1 个漏映射的 `SYS_MSYNC` |
| 私有常量 | 72 | 67 个直接写成 `PRIVATE_BASE + offset`；5 个经 `edgine_abi` 单源转引（`SYS_SGEG_SCHED_SNAPSHOT`、`EG_GETADDRINFO`、`EG_DHCPV6_SET_POLICY`、`EG_DHCPV6_GET_POLICY`、`EG_EGDF_DRIVER`） |
| 合计 | 300 | 228 个 Linux 相关 + 72 个私有 |

映射表不是全量覆盖：`SYS_MSYNC` 在 `types.rs:79` 定义为 x86_64 号 26，但 `linux_syscall.rs` 没有 `26 => 227` 项。当前 aarch64 内部调用靠 legacy 兜底维持，外部 aarch64 程序发原生号 227 会得到 `UNKNOWN` 并按 `ENOSYS` 拒绝。

## 三、基线缺陷与口径漂移登记

以下事项在 NS-0 只登记，不改行为：

1. **`SYS_MSYNC` 漏映射**：`src/kernel/functions/syscall/dispatch/mm.rs:37` 有 `SYS_MSYNC` 分发臂，x86_64 号为 26，aarch64 原生号为 227；`linux_syscall.rs` 缺该项，导致外部 aarch64 原生 227 不识别。NS-1 建双架构原生表时补齐并由 host 测试锁定。
2. **用户库 `SYS_FSYNC` 错值**：`src/user/lib/src/sys/mod.rs:364` 定义 `SYS_FSYNC: u64 = 170`，内核 `types.rs:316-317` 为 74（aarch64 映射为 82）。170 在 x86_64 是 `SYS_SETHOSTNAME`（`types.rs:624-625`），aarch64 经映射是 161；`fs.rs:215-218` 的 `fsync()` 因此发错 syscall。NS-1/NS-3 将常量收归到 `edgine-abi` 原生表后消除该重复定义。
3. **绕过常量的写字面量编号**：`src/user/lib/src/sys/process.rs:39,124` 直接 `sys0(24)`（x86_64 `sched_yield`，aarch64 原生 124）；`src/user/lib/src/sys/fs.rs:190` 直接 `sys1(166, ...)`（x86_64 `umount2`，aarch64 原生 39）。它们当前依赖 `abi_nr` 翻译，NS-3 必须改为原生常量调用。
4. **文档与代码口径漂移**：`src/kernel/privileged/syscall/dispatch.rs:203` 的注释仍称“无需翻译”；`docs/explain/ref-naming.md` 与 `docs/explain/linux-compat-philosophy.md` 仍按 x86_64 单一编号与“无翻译层”描述；`docs/plan/private-abi-retirement.md:9` 记 76 个私有常量，实测 `types.rs` 为 72 个（67 直接 + 5 单源转引），31 个 legacy 单独处理的口径仍成立。上述统一在 NS-5 收口。
5. **迁移前需核对的已有参数缺口**：`signalfd`/`signalfd4` 在 `dispatch_sync` 中仅向三参 handler 转发 `a0..a2`，与 Linux `signalfd4(fd, mask, sizemask, flags)` 四参布局不一致；`unlinkat` 当前只把 `a1` 交给 `unlink_syscall`，未消费 `a3` 的 `AT_REMOVEDIR`；`mkdirat` 缺常量和编号臂。这些是 NS-2/NS-3 legacy 迁移的直接前置，不代表要新增业务语义，只补齐 ABI 入口与参数适配。

## 四、两架构 Linux 公共编号差异表

### 4.1 同号（12 项）

| 名称 | x86_64 | aarch64 |
|---|---:|---:|
| `SYS_PIDFD_SEND_SIGNAL` | 424 | 424 |
| `SYS_IO_URING_SETUP` | 425 | 425 |
| `SYS_IO_URING_ENTER` | 426 | 426 |
| `SYS_IO_URING_REGISTER` | 427 | 427 |
| `SYS_PIDFD_OPEN` | 434 | 434 |
| `SYS_CLONE3` | 435 | 435 |
| `SYS_CLOSE_RANGE` | 436 | 436 |
| `SYS_OPENAT2` | 437 | 437 |
| `SYS_PIDFD_GETFD` | 438 | 438 |
| `SYS_FACCESSAT2` | 439 | 439 |
| `SYS_EPOLL_PWAIT2` | 441 | 441 |
| `SYS_FCHMODAT2` | 452 | 452 |

### 4.2 异号（184 项）

| 名称 | x86_64 | aarch64 |
|---|---:|---:|
| `SYS_READ` | 0 | 63 |
| `SYS_WRITE` | 1 | 64 |
| `SYS_CLOSE` | 3 | 57 |
| `SYS_FSTAT` | 5 | 80 |
| `SYS_LSEEK` | 8 | 62 |
| `SYS_MMAP` | 9 | 222 |
| `SYS_MPROTECT` | 10 | 226 |
| `SYS_MUNMAP` | 11 | 215 |
| `SYS_BRK` | 12 | 214 |
| `SYS_RT_SIGACTION` | 13 | 134 |
| `SYS_RT_SIGPROCMASK` | 14 | 135 |
| `SYS_RT_SIGRETURN` | 15 | 139 |
| `SYS_IOCTL` | 16 | 29 |
| `SYS_PREAD64` | 17 | 67 |
| `SYS_PWRITE64` | 18 | 68 |
| `SYS_READV` | 19 | 65 |
| `SYS_WRITEV` | 20 | 66 |
| `SYS_SCHED_YIELD` | 24 | 124 |
| `SYS_MREMAP` | 25 | 216 |
| `SYS_MINCORE` | 27 | 232 |
| `SYS_MADVISE` | 28 | 233 |
| `SYS_DUP` | 32 | 23 |
| `SYS_NANOSLEEP` | 35 | 101 |
| `SYS_GETITIMER` | 36 | 102 |
| `SYS_SETITIMER` | 38 | 103 |
| `SYS_GETPID` | 39 | 172 |
| `SYS_SENDFILE` | 40 | 71 |
| `SYS_SOCKET` | 41 | 198 |
| `SYS_CONNECT` | 42 | 203 |
| `SYS_ACCEPT` | 43 | 202 |
| `SYS_SENDTO` | 44 | 206 |
| `SYS_RECVFROM` | 45 | 207 |
| `SYS_SENDMSG` | 46 | 211 |
| `SYS_RECVMSG` | 47 | 212 |
| `SYS_SHUTDOWN` | 48 | 210 |
| `SYS_BIND` | 49 | 200 |
| `SYS_LISTEN` | 50 | 201 |
| `SYS_GETSOCKNAME` | 51 | 204 |
| `SYS_GETPEERNAME` | 52 | 205 |
| `SYS_SOCKETPAIR` | 53 | 199 |
| `SYS_SETSOCKOPT` | 54 | 208 |
| `SYS_GETSOCKOPT` | 55 | 209 |
| `SYS_CLONE` | 56 | 220 |
| `SYS_EXECVE` | 59 | 221 |
| `SYS_EXIT` | 60 | 93 |
| `SYS_WAIT4` | 61 | 260 |
| `SYS_KILL` | 62 | 129 |
| `SYS_UNAME` | 63 | 160 |
| `SYS_FCNTL` | 72 | 25 |
| `SYS_FLOCK` | 73 | 32 |
| `SYS_FSYNC` | 74 | 82 |
| `SYS_FDATASYNC` | 75 | 83 |
| `SYS_TRUNCATE` | 76 | 45 |
| `SYS_FTRUNCATE` | 77 | 46 |
| `SYS_GETCWD` | 79 | 17 |
| `SYS_CHDIR` | 80 | 49 |
| `SYS_FCHMOD` | 91 | 52 |
| `SYS_FCHOWN` | 93 | 55 |
| `SYS_UMASK` | 95 | 166 |
| `SYS_GETTIMEOFDAY` | 96 | 169 |
| `SYS_GETRLIMIT` | 97 | 163 |
| `SYS_GETRUSAGE` | 98 | 165 |
| `SYS_SYSINFO` | 99 | 179 |
| `SYS_TIMES` | 100 | 153 |
| `SYS_GETUID` | 102 | 174 |
| `SYS_GETGID` | 104 | 176 |
| `SYS_SETUID` | 105 | 146 |
| `SYS_SETGID` | 106 | 144 |
| `SYS_GETEUID` | 107 | 175 |
| `SYS_GETEGID` | 108 | 177 |
| `SYS_SETPGID` | 109 | 154 |
| `SYS_GETPPID` | 110 | 173 |
| `SYS_SETSID` | 112 | 157 |
| `SYS_SETREUID` | 113 | 145 |
| `SYS_SETREGID` | 114 | 143 |
| `SYS_GETPGID` | 121 | 155 |
| `SYS_GETSID` | 124 | 156 |
| `SYS_CAPGET` | 125 | 90 |
| `SYS_CAPSET` | 126 | 91 |
| `SYS_SIGALTSTACK` | 131 | 132 |
| `SYS_GETPRIORITY` | 140 | 141 |
| `SYS_SETPRIORITY` | 141 | 140 |
| `SYS_SCHED_SETSCHEDULER` | 144 | 119 |
| `SYS_SCHED_GETSCHEDULER` | 145 | 120 |
| `SYS_MLOCK` | 149 | 228 |
| `SYS_MUNLOCK` | 150 | 229 |
| `SYS_MLOCKALL` | 151 | 230 |
| `SYS_MUNLOCKALL` | 152 | 231 |
| `SYS_PIVOT_ROOT` | 155 | 41 |
| `SYS_PRCTL` | 157 | 167 |
| `SYS_ADJTIMEX` | 159 | 171 |
| `SYS_SETRLIMIT` | 160 | 164 |
| `SYS_CHROOT` | 161 | 51 |
| `SYS_SYNC` | 162 | 81 |
| `SYS_SETTIMEOFDAY` | 164 | 170 |
| `SYS_MOUNT` | 165 | 40 |
| `SYS_UMOUNT2` | 166 | 39 |
| `SYS_REBOOT` | 169 | 142 |
| `SYS_SETHOSTNAME` | 170 | 161 |
| `SYS_SETDOMAINNAME` | 171 | 162 |
| `SYS_GETTID` | 186 | 178 |
| `SYS_SETXATTR` | 188 | 5 |
| `SYS_GETXATTR` | 191 | 8 |
| `SYS_LISTXATTR` | 194 | 11 |
| `SYS_REMOVEXATTR` | 197 | 14 |
| `SYS_FUTEX` | 202 | 98 |
| `SYS_SCHED_SETAFFINITY` | 203 | 122 |
| `SYS_SCHED_GETAFFINITY` | 204 | 123 |
| `SYS_GETDENTS64` | 217 | 61 |
| `SYS_SET_TID_ADDRESS` | 218 | 96 |
| `SYS_TIMER_CREATE` | 222 | 107 |
| `SYS_TIMER_SETTIME` | 223 | 110 |
| `SYS_TIMER_GETTIME` | 224 | 108 |
| `SYS_TIMER_GETOVERRUN` | 225 | 109 |
| `SYS_TIMER_DELETE` | 226 | 111 |
| `SYS_CLOCK_SETTIME` | 227 | 112 |
| `SYS_CLOCK_GETTIME` | 228 | 113 |
| `SYS_CLOCK_GETRES` | 229 | 114 |
| `SYS_CLOCK_NANOSLEEP` | 230 | 115 |
| `SYS_EXIT_GROUP` | 231 | 94 |
| `SYS_EPOLL_CTL` | 233 | 21 |
| `SYS_TGKILL` | 234 | 131 |
| `SYS_MBIND` | 237 | 235 |
| `SYS_SET_MEMPOLICY` | 238 | 237 |
| `SYS_GET_MEMPOLICY` | 239 | 236 |
| `SYS_KEXEC_LOAD` | 246 | 104 |
| `SYS_WAITID` | 247 | 95 |
| `SYS_INOTIFY_ADD_WATCH` | 254 | 27 |
| `SYS_INOTIFY_RM_WATCH` | 255 | 28 |
| `SYS_MIGRATE_PAGES` | 256 | 238 |
| `SYS_OPENAT` | 257 | 56 |
| `SYS_FCHOWNAT` | 260 | 54 |
| `SYS_NEWFSTATAT` | 262 | 79 |
| `SYS_UNLINKAT` | 263 | 35 |
| `SYS_RENAMEAT` | 264 | 38 |
| `SYS_LINKAT` | 265 | 37 |
| `SYS_SYMLINKAT` | 266 | 36 |
| `SYS_READLINKAT` | 267 | 78 |
| `SYS_FCHMODAT` | 268 | 53 |
| `SYS_FACCESSAT` | 269 | 48 |
| `SYS_PSELECT6` | 270 | 72 |
| `SYS_PPOLL` | 271 | 73 |
| `SYS_UNSHARE` | 272 | 97 |
| `SYS_SET_ROBUST_LIST` | 273 | 99 |
| `SYS_GET_ROBUST_LIST` | 274 | 100 |
| `SYS_SPLICE` | 275 | 76 |
| `SYS_UTIMENSAT` | 280 | 88 |
| `SYS_EPOLL_PWAIT` | 281 | 22 |
| `SYS_TIMERFD_CREATE` | 283 | 85 |
| `SYS_FALLOCATE` | 285 | 47 |
| `SYS_TIMERFD_SETTIME` | 286 | 86 |
| `SYS_TIMERFD_GETTIME` | 287 | 87 |
| `SYS_ACCEPT4` | 288 | 242 |
| `SYS_SIGNALFD4` | 289 | 74 |
| `SYS_EVENTFD2` | 290 | 19 |
| `SYS_EPOLL_CREATE1` | 291 | 20 |
| `SYS_DUP3` | 292 | 24 |
| `SYS_PIPE2` | 293 | 59 |
| `SYS_INOTIFY_INIT1` | 294 | 26 |
| `SYS_PREADV` | 295 | 69 |
| `SYS_PWRITEV` | 296 | 70 |
| `SYS_RECVMMSG` | 299 | 243 |
| `SYS_PRLIMIT64` | 302 | 261 |
| `SYS_NAME_TO_HANDLE_AT` | 303 | 264 |
| `SYS_OPEN_BY_HANDLE_AT` | 304 | 265 |
| `SYS_SENDMMSG` | 307 | 269 |
| `SYS_SETNS` | 308 | 268 |
| `SYS_GETCPU` | 309 | 168 |
| `SYS_PROCESS_VM_READV` | 310 | 270 |
| `SYS_PROCESS_VM_WRITEV` | 311 | 271 |
| `SYS_SCHED_SETATTR` | 314 | 274 |
| `SYS_SCHED_GETATTR` | 315 | 275 |
| `SYS_RENAMEAT2` | 316 | 276 |
| `SYS_SECCOMP` | 317 | 277 |
| `SYS_GETRANDOM` | 318 | 278 |
| `SYS_MEMFD_CREATE` | 319 | 279 |
| `SYS_BPF` | 321 | 280 |
| `SYS_EXECVEAT` | 322 | 281 |
| `SYS_USERFAULTFD` | 323 | 282 |
| `SYS_COPY_FILE_RANGE` | 326 | 285 |
| `SYS_PREADV2` | 327 | 286 |
| `SYS_PWRITEV2` | 328 | 287 |
| `SYS_STATX` | 332 | 291 |
| `SYS_RSEQ` | 334 | 293 |

## 五、x86_64 遗留号到 aarch64 原生替代映射

31 个 x86_64 遗留号不在 196 对映射表中，由 `canonical_to_aarch64` 对 `< 0x1000` 的未命中项回退到 legacy 墓碑区。aarch64 外部程序不会发这些号，迁移压力集中在 Edgine 用户库高层封装；内核侧现有 handler 复用，不复制语义实现。

| x86_64 遗留号 | aarch64 原生替代 | 原生号 x86_64 / aarch64 | 参数与行为适配 | 内核现状 |
|---|---|---|---|---|
| `SYS_OPEN (2)` | `openat` | 257 / 56 | AT_FDCWD + 原参数；mode 仅在 O_CREAT 生效 | 已实现 |
| `SYS_STAT (4)` | `newfstatat` | 262 / 79 | AT_FDCWD，flags=0 | 已实现 |
| `SYS_LSTAT (6)` | `newfstatat` | 262 / 79 | AT_FDCWD，flags=AT_SYMLINK_NOFOLLOW | 已实现 |
| `SYS_POLL (7)` | `ppoll` | 271 / 73 | timeout 毫秒→timespec；sigmask=NULL | 已实现 |
| `SYS_ACCESS (21)` | `faccessat / faccessat2` | 269 / 48；439 / 439 | AT_FDCWD；flags 非 0 用 faccessat2 | 已实现 |
| `SYS_PIPE (22)` | `pipe2` | 293 / 59 | flags=0 | 已实现 |
| `SYS_SELECT (23)` | `pselect6` | 270 / 72 | timeval→timespec；sigmask=NULL | 已实现 |
| `SYS_DUP2 (33)` | `dup3` | 292 / 24 | flags=0；oldfd==newfd 特判返回 newfd | 已实现 |
| `SYS_NICE (34)` | `getpriority + setpriority` | 140 / 141；141 / 140 | PRIO_PROCESS, who=0；按增量合成新 nice | 已实现 |
| `SYS_ALARM (37)` | `getitimer + setitimer` | 36 / 102；38 / 103 | ITIMER_REAL；旧剩余时间向上取整 | 已实现 |
| `SYS_FORK (57)` | `clone` | 56 / 220 | flags=SIGCHLD(17), stack=0, ptid=0, ctid=0, tls=0 | 已实现；fork 臂仅 x86_64 |
| `SYS_GETDENTS (78)` | `getdents64` | 217 / 61 | 用户库改按 linux_dirent64 解析，替代 UserDirEntry | 已实现旧 ABI 与新 ABI 两臂 |
| `SYS_RENAME (82)` | `renameat` | 264 / 38 | AT_FDCWD 两路径 | 已实现 |
| `SYS_MKDIR (83)` | `mkdirat` | 258 / 34 | AT_FDCWD, path, mode | 缺常量与编号臂，NS-2 补齐 |
| `SYS_RMDIR (84)` | `unlinkat` | 263 / 35 | AT_FDCWD, path, AT_REMOVEDIR(0x200) | 已实现但未接 flags，NS-2 补齐 |
| `SYS_CREAT (85)` | `openat` | 257 / 56 | AT_FDCWD, O_WRONLY\|O_CREAT\|O_TRUNC, mode | 已实现 |
| `SYS_LINK (86)` | `linkat` | 265 / 37 | AT_FDCWD 两路径，flags=0 | 已实现 |
| `SYS_UNLINK (87)` | `unlinkat` | 263 / 35 | AT_FDCWD, path, flags=0 | 已实现 |
| `SYS_SYMLINK (88)` | `symlinkat` | 266 / 36 | oldname, AT_FDCWD, newname | 已实现 |
| `SYS_READLINK (89)` | `readlinkat` | 267 / 78 | AT_FDCWD, path, buf, bufsiz | 已实现 |
| `SYS_CHMOD (90)` | `fchmodat` | 268 / 53 | AT_FDCWD, path, mode, flags=0 | 已实现 |
| `SYS_CHOWN (92)` | `fchownat` | 260 / 54 | AT_FDCWD, path, uid, gid, flags=0 | 已实现 |
| `SYS_TCGETPGRP (130)` | `ioctl(TIOCGPGRP)` | 16 / 29 | fd, TIOCGPGRP | 需核实用户库封装面 |
| `SYS_TCSETPGRP (133)` | `ioctl(TIOCSPGRP)` | 16 / 29 | fd, TIOCSPGRP, &pgrp | 需核实用户库封装面 |
| `SYS_ARCH_PRCTL (158)` | `用户态 TPIDR_EL0` | — | mrs/msr tpidr_el0；GET 经用户指针写回 | 内核 arch_prctl 仅 x86_64 保留 |
| `SYS_TIME (201)` | `clock_gettime` | 228 / 113 | CLOCK_REALTIME，返回 tv_sec | 已实现 |
| `SYS_EPOLL_CREATE (213)` | `epoll_create1` | 291 / 20 | flags=0 | 已实现 |
| `SYS_EPOLL_WAIT (232)` | `epoll_pwait` | 281 / 22 | sigmask=NULL, sigsetsize=8 | 已实现 |
| `SYS_INOTIFY_INIT (253)` | `inotify_init1` | 294 / 26 | flags=0 | 已实现 |
| `SYS_SIGNALFD (282)` | `signalfd4` | 289 / 74 | fd, mask, sizemask=8, flags=0；需对齐 4 参布局 | 已实现但当前分发仅转发 3 参 |
| `SYS_EVENTFD (284)` | `eventfd2` | 290 / 19 | initval, flags=0 | 已实现 |

## 六、NS-0 冻结的共享分发形态

- **编号单源**：`edgine-abi` 按 `x86_64` / `aarch64` 各提供一份原生 `SYS_*` 常量模块，当前目标架构经 `cfg(target_arch)` 导出；私有号保留在共享模块，入口优先按 `PRIVATE_BASE..PRIVATE_END` 分流，再进入公共匹配。
- **编译期匹配**：共享 `match num { SYS_READ => ..., SYS_WRITE => ... }` 引用按目标架构选定的常量，不引入运行时“编号到语义”解码表；同一份 `functions` handler 服务两架构。
- **架构独有分支**：x86_64 遗留 syscall 的常量只在 x86_64 表定义，分发臂用 `#[cfg(target_arch = "x86_64")]` 门控；aarch64 原生表不定义这些名字，避免误用。
- **legacy 墓碑**：`PRIVATE_LEGACY_BASE..PRIVATE_END` 停用后不复用，翻译兜底删除，旧号不再命中任何分发臂并返回 `ENOSYS`。
- **`rt_sigreturn` 常量**：x86_64 为 15，aarch64 为 139；信号 trampoline 已分别硬编码原生号（`src/kernel/privileged/proc/signal.rs:197-202`），NS-2 特殊路径直接比对本架构常量。
- **测试面**：双架构原生表可在 host 直接校验；私有号用跨架构同号断言；未知号 fail-closed；负控制验证“把 aarch64 原生号当 x86_64 号”不会命中共享分发。

## 七、`#[cfg(target_arch)]` 独有分支与参数 ABI 适配点

| 类别 | 位置 | 当前差异 | NS 包归属 |
|---|---|---|---|
| aarch64 入口翻译 | `privileged/arch/aarch64/exception.rs:604` | `frame.x8` 经 `aarch64_to_canonical` 后进入分发；`rt_sigreturn` 用 canonical 15 判定 | NS-2 改为直接取 `frame.x8`，用 aarch64 原生 139 判定 |
| x86_64 入口分支 | `privileged/syscall/dispatch.rs:69,125-128` | 直接读 `f.rax`；保留 aarch64 死分支 `139`；`debug_syscall`、`forensic::syscall_note` 仅 x86_64 | NS-2 清理入口分支；seccomp/域门控改吃原生号 |
| seccomp 架构字段 | `functions/proc/seccomp.rs:183-186` | `AUDIT_ARCH_CURRENT` 为 `0xC000_003E`（x86_64）或 `0xC000_00B7`（aarch64） | NS-4 新增原生号 seccomp 命中测试 |
| clone 参数顺序 | `functions/syscall/dispatch/proc.rs:337-346`；`user/lib/src/sys/thread.rs:68-175` | x86_64 `(flags, stack, ptid, ctid, tls)`；aarch64 `(flags, stack, ptid, tls, ctid)`，内核 `legacy_clone_tid_tls` 交换 a3/a4 | NS-2/NS-3 保留参数适配，编号改原生 56/220 |
| 进程上下文保存 | `functions/proc/clone.rs:431-448`；`privileged/proc/proc_ops.rs:1012,1195-1211`；`privileged/proc/user_proc.rs:1428-1478` | x86_64/aarch64 各自的用户帧保存与 fork/clone 子上下文初始化；x86_64 CR3 与自检分支 | NS-2 仅切编号，不合并上下文实现 |
| `stat` 布局 | `functions/fs/stat.rs:29-69,119-149` | `LinuxStat` x86_64 为 144 字节、aarch64 为 128 字节，字段顺序不同 | 留在 ABI 适配层，共享 syscall 分发 |
| `rt_sigreturn` 信号帧 | `privileged/proc/signal.rs:164-202,255,330` | `ArchSignalFrame`/`ArchUserFrame` 分架构；trampoline 为 x86_64 `mov eax,15` 7 字节 / aarch64 `movz x8,#139` 8 字节；帧头 8/0 字节，栈对齐 8/16 | NS-2 改用各架构 `SYS_RT_SIGRETURN` 常量，流程继续共享 |
| 地址上界 | `functions/syscall/brk.rs:14-18`；`functions/mm/brk.rs:20-24` | `USER_ADDR_MAX` 为 x86_64 `0x7FFF_FFFF_FFFF` / aarch64 `0x0000_FFFF_FFFF_FFFF` | 保持在架构适配层 |
| `uname` machine | `functions/proc/info.rs:136-139` | 输出 `x86_64` / `aarch64` 字符串 | 非编号差异，保持共享实现 |
| 私有磁盘安装 | `functions/syscall/dispatch/sgeg.rs:182-228` | `SYS_SGEG_DISK_INSTALL` 仅 x86_64 生产或 `kernel_test` 走实现；aarch64 生产返回 `ENOSYS` | 私有号同号规则下保留现有架构门控 |
| `arch_prctl` | `privileged/syscall/dispatch.rs:543`；`functions/proc/clone.rs:660-679` | x86_64 走 `MSR_FS_BASE`；aarch64 经 legacy 伪私有号进入同一机制写 `TPIDR_EL0` | NS-3 让 aarch64 用户库直接读写 `TPIDR_EL0`，内核保留 x86_64 syscall |
| x86_64 专属机制 | `privileged/syscall/dispatch.rs:833-838,855-913`；`privileged/syscall/api.rs:149-153`；`privileged/syscall/mod.rs:427-470` | fb mmap 解除映射、boot install、键盘/内核符号/reboot 的 IDT 与 PSCI 分支 | 留在 privileged 架构分支，不随编号表迁移 |
| 用户库 syscall 门 | `user/lib/src/sys/mod.rs:203-345`；`user/lib/src/sys/thread.rs:68-175` | 两套 `sys0..sys6` 汇编；aarch64 每门过 `abi_nr`；hlt/wfi 分支 | NS-3 删除 `abi_nr`，保留汇编 ABI 门 |
| `getdents` 双 ABI | `functions/syscall/dispatch/fs.rs:444-454`；`user/lib/src/sys/fs.rs:151-161` | 78 为 Edgine `UserDirEntry` 旧 ABI；217 为 Linux `linux_dirent64`；aarch64 当前经 legacy 兜底用 78 | NS-2 门控旧 ABI；NS-3 aarch64 `fs_readdir` 改解析 `linux_dirent64` |
| 缺 `mkdirat` / `unlinkat` 标志 | `functions/syscall/dispatch/fs.rs:238-315`；`functions/fs/access.rs:137`；`functions/fs/mode.rs:51,77` | 无 `SYS_MKDIRAT` 常量与臂；`unlinkat` 忽略 `a3` 的 `AT_REMOVEDIR` | NS-2 补编号臂并复用既有 mkdir/rmdir handler |
| `signalfd4` 参数 | `functions/syscall/dispatch/sync.rs:80-85`；`functions/fs/signalfd.rs:257` | dispatcher 只传前三参，handler 为三参签名，与 Linux 四参 `sizemask/flags` 布局不一致 | NS-3 迁移 `SYS_SIGNALFD` 封装前核对并补齐参数适配 |
| epoll/poll/select 适配 | `functions/syscall/dispatch/fs.rs:388-420`；`functions/syscall/dispatch/sync.rs:43-79` | 已有 `ppoll`/`pselect6`/`epoll_pwait`；`epoll_create1` 仅接受 flags=0 | NS-3 封装层做毫秒/`timeval` 转换与 flags=0 调用 |

## 八、后续工作包的直接输入

- **NS-1**：在 `edgine-abi` 建 `x86_64`/`aarch64` 原生表和共享私有表；补齐 `SYS_MSYNC`（26/227）；把 `thread.rs`、`sched.rs`、`arch_prctl.rs` 的 x86 canonical 常量一并迁入对应原生表；删除 `canonical_to_aarch64`、`aarch64_to_canonical`；重写 `syscall_abi_boundary_test.rs` 为双架构表 + 私有号同号测试。
- **NS-2**：改内核 `types.rs` 为按架构导出原生常量；aarch64 `svc_handler` 直接消费 `frame.x8`；`rt_sigreturn` 用各架构常量；seccomp/域门控吃原生号；给 x86_64 遗留臂加 `cfg` 门控；补 `mkdirat` 编号臂并让 `unlinkat` 消费 `AT_REMOVEDIR`。
- **NS-3**：删除用户库 `abi_nr`；先修 `SYS_FSYNC` 与两处字面量编号；按第五节表格迁移 `open/stat/lstat/access/pipe/select/poll/dup2/fork/getdents/rename/mkdir/rmdir/unlink/link/symlink/readlink/chmod/chown/epoll_create/epoll_wait/inotify_init/signalfd/eventfd` 等封装；aarch64 `arch_prctl` 改用户态 `TPIDR_EL0` 直接读写。
- **NS-4**：补原生号 seccomp/域门控命中、私有号双架构同号、原生号与错误号边界测试，以及“误把 aarch64 原生号当 x86_64 号”的负控制；跑双架构 QEMU 兼容矩阵。
- **NS-5**：清零翻译面引用，同步 `docs/explain/`、`private-abi-retirement.md` 的私有常量读数与 legacy 边界说明，删除旧表死测试。

## 九、NS-0 收尾验证读数

基线 HEAD `38540319` 上、工作树含本报告与计划文档同步改动，七门槛全部通过；NS-0 不改 `.rs`，读数即基线自身状态。

| 门槛 | 命令 | 读数 |
|---|---|---|
| 构建矩阵 | `./ci/build.sh all` | `Passed: 6 Failed: 0`（exit 0） |
| 宿主测试 | `make test-host` | 293 个 test result 段，2012 passed / 0 failed（exit 0） |
| 内核宿主测试 | `make test-kernel-host` | 782 passed / 0 failed（exit 0） |
| 文档构建 | `make -f Makefile.ci ci-rustdoc` | x86_64 / aarch64 rustdoc 均 exit 0 |
| 全量审计 | `bash ci/audit.sh full` | `AUDIT_RC=0`；QEMU 双架构启动 `2/2 通过`；P-62 feature 运行维 `4/4 通过`；Lockbud 扫描 4/4 crate 零发现；lockdep 构建面探针双架构符合；因环境缺失未执行腿数 0 |
| 文档路径检查 | `python3 tools/check_doc_paths.py` | OK（28 份文档，0 漂移） |
| 报告—计划联动 | `python3 tools/check_report_plan_links.py --strict` | 70 份报告 / 70 条登记，缺失 0 / 悬空 0 / 重复 0 |
