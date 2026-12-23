# Linux 用户态兼容矩阵与维护

> 本册承接 `docs/plan/dynamic-linker-project.md` 的 T7/D7 收口结果，不重开 T7/D7。目标是把“hello / busybox / 定向探针能跑”推进到“真实 musl/glibc 用户态程序能跑”，并把兼容深度按真实消费者逐项补齐。本册按条目状态逐项推进，`[]` 为未开工，`[X]` 为已收口。

## 0. 边界与口径

- **T7/D7 已收口，本册不重开**
  - 描述：T7 已按方案一以双架构 musl 静态/动态装载与失败路径收口；D7 的 `D7-DEFERRED` 表 9 项全部 `[X]`，延后项剩余 0。本册只处理收口之后的兼容广度与深度，不把已闭项重新打开。
  - 方案：引用 T7/D7 的既有报告作为基线；本册新增条目独立编号、独立验收，不复制其状态字段。
  - 状态：[X]
  - 详情：基线见 `docs/report/t7-external-musl-hello.md`、`docs/report/d7-a1-glibc-aarch64.md` 与 `docs/report/d7-v1-vdso-evaluation.md`。

- **“真实应用”指外部发行版二进制，不是自建 hello**
  - 描述：只有外部 rootfs 中的 musl/glibc 程序、带真实依赖链和真实运行时路径，才计入本册的“真实应用”面；自建探针只用于定位单点 ABI。
  - 方案：夹具放在 `scripts/fixtures/`，记录来源、版本、大小与 `SHA256SUMS`；构建期不联网，运行期由 QEMU 启动 Edgine 执行。
  - 状态：[X]
  - 详情：现有 musl/busybox 与 glibc 夹具已按此口径保存；后续新增夹具沿用同一形态。

- **兼容深度按真实触发补齐，不做“字段好看”式实装**
  - 描述：VDSO、hwcaps、clone3 高级字段、扩展 rseq、匿名共享内存都只在具名程序或具名系统能力触发时才开工；没有消费者时保持 fail-closed 或显式 `ENOSYS`，并在本册记录触发条件。
  - 方案：每个深度条目必须有“触发证据 + 消费者 + 回退行为”三件套；缺一件不进入施工。
  - 状态：[X]
  - 详情：VDSO 沿用 `D7-V1` 的结论：`AT_SYSINFO_EHDR=0` 下现有载荷全部 syscall fallback，五项触发条件均未触发，因此不默认实现。

- **单一验收口径**
  - 描述：所有条目先 x86_64、后 aarch64，不混线；每条必须有宿主单测、双架构 QEMU 串口标记和 fail-closed 断言，禁止只凭“程序退出码 0”判绿。
  - 方案：用户态统一打 `[COMPAT]` 前缀标记；`scripts/qemu_boot_test.sh` 对必需标记做 fail-closed 校验，对应 FAIL 标记出现即红。
  - 状态：[X]
  - 详情：沿用现有 `[EXEC]`、`[DYN]`、`[GLIBC]` 的 fail-closed 风格；新标记不得和旧标记复用同名语义。

- **编号口径（native syscall 工程收口后）**
  - 描述：当前公共 syscall 按目标架构使用 Linux 原生编号表（`edgine-abi::linux_syscall` 的 `x86_64`/`aarch64` 模块），共享分发按目标架构常量匹配，不再维护 canonical 编号与运行时双向翻译；EG/SGEG 私有号保持 `0x4000_0000 + offset` 双架构同号。
  - 方案：本册既有条目的“canonical / 双向翻译 / `PRIVATE_LEGACY_BASE`”等表述是当时实施记录，现状以 [native-syscall-numbering-project.md](./native-syscall-numbering-project.md) 与本条为准。
  - 状态：[X]

## 1. 现状

### 1.1 已收口基线

| 面 | 当前读数 | 结论 |
|---|---|---|
| musl 静态 | Zig 0.13 外部 hello，x86_64/aarch64 均 `hello from external musl` + `[EXEC] PASS` | 双架构静态装载链路已通 |
| musl 动态 | x86_64 `hello_dyn` + Alpine loader；aarch64 Alpine busybox 动态 PIE；均 `[DYN] PASS` | 双架构动态装载主链路已通 |
| musl 失败路径 | `missing interp -> ENOENT`、`bad interp`、`relative interp -> ENOEXEC`、`malformed interp` 均 `NEG/FMT PASS` | 解释器缺失/畸形路径已覆盖 |
| musl 多库 | 双架构默认链 `/lib/libone.so` → `/usr/lib/libtwo.so` 返回 101；`LD_LIBRARY_PATH=/opt/lc1d/override` 两级同时覆盖返回 202，`[COMPAT] MUSL CHAIN` 全绿 | 多级 `NEEDED` 与默认/覆盖搜索链已通 |
| glibc x86_64 | Fedora 45 glibc 2.44：`true`、`hello`、`G2`、`TIME`、`PTHREAD`、`CLONE3`、`DLOPEN` 全绿 | 定向 ABI 探针已通 |
| glibc aarch64 | Debian 13 glibc 2.41：同一组七个探针全绿 | 双架构 glibc 定向 ABI 已通 |
| glibc 静态 | 双架构静态 ET_EXEC 探针：TLS、`brk`、stdio、`getrandom` 全绿，`[COMPAT] GLIBC STATIC` 双架构通过 | 不经过 loader 的静态 glibc 路径已通 |
| glibc 小型用户态 | 双架构 Debian 13 (trixie) `ls/cat/cp/mv/rm`、`bash -c`、`python3.13 -c` 最小 stdlib：七项 `[COMPAT] LC2C <APP> PASS` 与汇总 PASS | 首批真实发行版程序组合已通 |
| VDSO | `AT_SYSINFO_EHDR=0`，时间/CPU 路径全部 syscall fallback | 有意不实现，不是漏项 |
| 匿名共享内存 | `MM-01` 已登记，`mmap` 匿名 `MAP_SHARED` 在构造 VMA 前显式 `ENOTSUP` | 维持 fail-closed，等真实载荷 |

### 1.2 当前未被基线覆盖的缺口

| 缺口 | 影响 | 现状 |
|---|---|---|
| `poll/ppoll` 正超时 | 事件循环立即返回 0，`poll(-1)` 也会忙轮询 | `poll_syscall` 忽略 `_timeout`；`ppoll` 注释仍为 SIMPLIFIED |
| `epoll_wait` 正超时 | 带有限超时的事件循环立刻超时 | `timeout > 0` 直接返回 0，只有 `-1` 真阻塞 |
| `select` ABI | `select` 的 `nfds/fd_set/timeout` 参数被按 `poll` 解释 | `SYS_SELECT` 的 dispatch 直接把 `a0/a1/a2` 传给 `poll_syscall` |
| `pselect6` | 真实 libc 的 `select` 包装可能直接落 `ENOSYS` | 只有 `SYS_PSELECT6` 常量，dispatch 表无入口 |
| glibc 多库/dlopen 广度 | 只覆盖固定 loader + libc + 一个 `.so` | 无 `RTLD_GLOBAL`、构造/析构、TLS 卸载、多级 `NEEDED` |
| 完整发行版用户态 | 超出 `LC-2-c` 首批范围 | 只覆盖 coreutils/bash/python 指定任务，不含包管理器/桌面，后续按触发式条目推进 |
| 平台深度 | VDSO/hwcaps/`AT_PLATFORM`、clone3 `set_tid/cgroup`、扩展 rseq 未覆盖 | 均为显式延后或 `ENOSYS`，需触发条件 |

### 1.3 事件等待面的源码证据

- `src/kernel/functions/fs/file_ops.rs:81`：`poll_syscall` 的 `_timeout` 未使用，扫描一次就返回。
- `src/kernel/functions/fs/file_ops.rs:141`：`ppoll` 解析 timespec 后仍委托同一扫描，注释明确标为 SIMPLIFIED。
- `src/kernel/privileged/syscall/epoll.rs:375`：`timeout > 0` 直接返回 0，不注册定时唤醒。
- `src/kernel/functions/syscall/dispatch.rs:410`：`SYS_SELECT` 进入 `poll_syscall`，`select` 的 `readfds` 被当成 `pollfd` 数组、`nfds` 被当成数组长度，参数布局不成立。
- `src/kernel/privileged/syscall/types.rs:511`：`SYS_PSELECT6` 只有常量；dispatch 表无入口，当前走 `ENOSYS` 兜底。

这组缺口不在 T7/D7 的验收面内：hello、busybox echo 和现有 glibc 探针都不会触发带超时的多路复用。但任何真实事件循环、网络客户端或 OH 用户态服务都会先碰到它。

## 2. 目标与优先级

| 优先级 | 轨道 | 目标 | 出口 |
|---|---|---|---|
| P0 | `LC-0` 共同底座 | 事件等待/超时/信号中断语义 | 双架构超时、唤醒、`EINTR` e2e |
| P1 | `LC-1` musl 真实应用 | 线程、动态插件、多 applet、多库 | 一组 Alpine 真实程序稳定跑完 |
| P2 | `LC-2` glibc 兼容深度 | 静态 glibc、多库、dlopen 广度、小型用户态 | glibc 从探针级进入小型用户态级 |
| P3 | `LC-3` 平台 ABI 深度 | VDSO/hwcaps、clone3 高级字段、扩展 rseq、匿名共享内存 | 每个特性有真实消费者与触发证据 |

`LC-0` 是 `LC-1` 和 `LC-2` 的共同前置；`LC-3` 不允许先于前两者的触发证据开工。

## 3. 工作分解

### 3.1 `LC-0` 事件等待语义

- **`LC-0-a` poll/ppoll 超时与等待队列**
  - 描述：让 `poll` 在无就绪事件时按毫秒超时阻塞，`timeout < 0` 无限等待，`timeout == 0` 立即返回；`ppoll` 正确解析 `timespec`，并在等待期间应用临时信号掩码。
  - 方案：扫描 `pollfd` 数组，无就绪则把当前进程登记到相关文件的 poll 等待队列，使用现有 timed block 能力休眠到截止点；被事件唤醒或超时后重新扫描。信号到达时按 Linux 语义返回 `EINTR` 并恢复旧掩码。
  - 状态：[X]
  - 详情：删除 `poll_syscall` 的 `_timeout` 忽略路径与 `ppoll` 的 SIMPLIFIED 注释；补宿主单测覆盖负超时、零超时、正超时、事件早到、信号中断五类。
  - 施工步骤（§10 调研收口后的实现要点）：① 等待登记：poll 等待者按对象接入唤醒源——pipe 端点登记进 pipe 自身 `read_wait`/`write_wait`（`pipe_write_safe`/`pipe_read_safe` 已持 `PIPE_LOCK` 唤醒，跨进程正确），timerfd 走 `wake_token`，其余对象走 `fd_notify` 分发扩展（新增 poll 唤醒回调槽，与既有 `epoll_pwake` 并列）；② timed block：正超时 `process_block_prepare(pid, BlockReason::Sleeping, get_ticks() + ms_to_ticks(ms))`（`ms_to_ticks` 向上取整，不早退），无限等待 `WaitingForIo + 0`；③ 防丢唤醒次序（futex 模式）：持登记锁内「入队 + `process_block_prepare`」原子完成，解锁后 `process_block_finish`，提前醒来 `process_sleep_until_clear` 撤销超时登记；④ EINTR 判据：醒后存在可投递 pending 信号（`signal_pending_get() & !blocked_mask` 非零）即返 `Errno::Eintr`，`ppoll` 的 `with_temporary_sigmask` 已在闭包返回后无条件恢复旧掩码。
  - 验证项：五类宿主单测（负超时无限等不误退 / 零超时立即返 / 正超时耗时落在窗口且不忙轮询 / 事件早到提前返就绪数 / 信号中断返 EINTR）+ 负控制（回退 `_timeout` 忽略路径后正超时用例必红）。
  - 实施记录（2026-12-08，已落码、宿主判据绿）：① 防丢唤醒次序改为「先 `process_block_prepare` 置 Blocked → 再登记 → 置 Blocked 后权威复扫」——poll 同时等多个对象，无法把全部源锁进同一锁域；`prepare` 先行使任何后续唤醒都落在 Blocked 之后，两步之间到达的事件由复扫兜住，仍无事件才 `process_block_finish`；② 唤醒源三条腿：pipe 端点队列（新增 `pipe_register_waiter`/`pipe_purge_waiter`，读写路径 `wake_one`→`wake_all` 修欠唤醒）、`privileged::syscall::poll_wait` 的 token 表（timerfd 到期与 `release`/`Drop` 双点唤醒）、`fd_notify` 第二槽 `register_pwake_secondary`（只匹配同进程 `(pid, fd)`，跨进程由前两条腿承担）；③ `WaitQueue::remove(pid)` 补齐，超时/EINTR 统一走 `unregister + purge + process_unblock + process_sleep_until_clear`；④ EINTR 判据用 `signal_interrupts_wait`（剔除 `SIG_IGN`/默认忽略，避免 SIGCHLD 类伪中断），`ppoll` 临时掩码由既有 `with_temporary_sigmask` 无条件恢复；⑤ 无任何可登记源时降级 10ms 周期重扫（不永久睡），`nfds == 0` 按 `poll(NULL,0,t)` 纯超时语义；无效 fd 报 `POLLNVAL`。宿主判据 9 项（`host-tests/tests/poll_wait_lc0_test.rs`）绿；五类中「正超时窗口 / 无限等待 / 信号中断」需真实 tick 与调度切换，归 `LC-0-d` 的 `[COMPAT]` e2e，未验前本项不转 `[X]`。

- **`LC-0-b` epoll_wait/epoll_pwait 正超时**
  - 描述：`epoll_wait` 的 `timeout > 0` 必须至少等到超时或事件就绪，不能立即返回 0；`epoll_pwait` 同时处理信号掩码。
  - 方案：复用 `LC-0-a` 的 timed block 与等待队列；在 epoll 现有唤醒路径上增加“事件就绪唤醒”，在 hrtimer 到期路径上增加“超时唤醒”；返回前重新收集就绪链表。
  - 状态：[X]
  - 详情：保留 `timeout == -1` 的无限等待行为；补“无事件正超时”“事件先到”“信号中断”“零超时”四类 e2e。
  - 施工步骤：① `sys_epoll_wait` 的 `timeout > 0` 分支接入与 LC-0-a 同源的 timed block（`BlockReason::Sleeping + sleep_until`），删除「超时直接返回 0」路径；② 无限等待换用统一防丢唤醒次序：持 `EPOLL_INSTANCES` 锁内「`wait_queue.add` + `process_block_prepare`」原子完成，解锁后 `process_block_finish`；③ 醒后循环重扫 `interest_list` 收集就绪链表（事件就绪→返回、截止→返 0、可投递信号→`EINTR`），不再单次扫描定结果；④ `epoll_pwait` 保持 `with_temporary_sigmask` 包裹不变。
  - 验证项：四类 e2e（无事件正超时耗时在窗口 / 事件先到提前返就绪数且时序可区分 / 信号中断返 `EINTR` / 零超时立即返回）。
  - 实施记录（2026-12-08，已落码、宿主判据绿）：① 抽出 `privileged::syscall::wait_core::wait_until` 作为 poll 与 epoll 共用的等待核心（「置 Blocked → 登记 → 权威复扫 → 入睡 → 收尾」+ `signal_interrupts_wait` 判 EINTR），`LC-0-a` 的 `wait_for_events`/`sleep_for_timeout` 改为委托，原 9 项判据仍绿；② `sys_epoll_wait` 重写为扫描/登记/回滚三助手（`scan_ready_events`/`register_epoll_waiter`/`unregister_epoll_waiter`）+ 等待核心：`timeout > 0` 走 `Sleeping + sleep_until`、`timeout < 0` 无限等、`timeout == 0` 单扫，醒后循环重扫直到事件/到期/`EINTR`；入口先判实例存在（`EBADF`）；③ 次序偏离：计划原文「持 `EPOLL_INSTANCES` 锁内 `wait_queue.add` + `process_block_prepare` 原子」不可行（`scan` 也要同一把锁、且 poll 侧已定 prepare 先行），实际沿用「prepare 先行 → 锁内登记 → 置 Blocked 后权威复扫」；登记返回 0（队列满/实例已销毁）时撤销 Blocked 并按 10ms 周期重扫，不允许带着"无唤醒源"入睡；④ `WaitQueue::contains(pid)` 新增（幂等登记判据），`epoll_destroy` 先摘出 `wait_queue` 再删实例、锁外 `scheduler_unblock`，避免等待方永久睡眠；⑤ `epoll_pwait` 协议不变（既有 `with_temporary_sigmask` 包裹），EINTR 统一由核心判定。宿主判据 9 项（`host-tests/tests/epoll_wait_lc0_test.rs`）绿；四类 e2e 需真实 tick 到期与调度切换，归 `LC-0-d` 的 `[COMPAT]` 腿，未验前本项不转 `[X]`。

- **`LC-0-c` select/pselect6 ABI**
  - 描述：`select` 按 `nfds + readfds/writefds/exceptfds + timeval` 解析；`pselect6` 按 `nfds + 三组 fd_set + timespec + sigmask` 解析；两者都不能再走 `poll` 的参数布局。
  - 方案：实现 fd_set 与 `pollfd` 的互转或独立扫描路径；`select` 的 `timeval` 转单调截止点，`pselect6` 的 `sigmask` 在等待期间生效并在返回时恢复；移除 `SYS_SELECT → poll_syscall` 的错误别名。
  - 状态：[X]
  - 详情：补 fd_set 边界（`nfds` 跨 64 的整字边界）、空 fd_set 纯超时、`EINTR`、`pselect6` 掩码恢复测试；`SYS_PSELECT6` 必须有真实 dispatch 入口。
  - 施工步骤：① dispatch 拆分 `SYS_POLL | SYS_SELECT` 共用分支为独立两臂（select 参数 `(nfds, readfds, writefds, exceptfds, timeval*)`），新增 `SYS_PSELECT6` 分发臂（常量 270 与 `edgine-abi` 双向映射 270↔72 已就绪，仅缺 dispatch）；② 实现 fd_set 位图 ↔ pollfd 互转核心（64 位字边界、尾字越界位忽略并清零、`nfds` 上限 1024 超限 `EINVAL`），复用 LC-0-a 等待核心；`timeval` 校验 `tv_usec < 1e6`，转单调截止点；③ `pselect6` 解析 `timespec` + 第 6 参指向的 `{sigmask 指针, sigsetsize}` 二元组（Linux ABI 与 `ppoll` 的直接传参不同），经 `with_temporary_sigmask` 等待期生效、返回恢复；④ 语义收口：返回三集合就绪位计数、就地清零未就绪位，`POLLERR|POLLHUP` 报告进全部已请求集合，被信号打断一律 `EINTR`。
  - 实施记录（2026-12-08，已落码、宿主判据绿）：① dispatch 已拆成三条独立臂：`SYS_POLL`（不变）、`SYS_SELECT`（`nfds, readfds, writefds, exceptfds, timeval*`）、`SYS_PSELECT6`（多出 `timespec*` 与二元组指针），旧的 `SYS_POLL | SYS_SELECT` 共用臂删除；② 新增 `functions/fs/select.rs`：`fd_set` 按 `(nfds+63)/64` 个字读入（尾字 `nfds` 之后的位置清零）、三集合按 fd 聚合成一条 `PollFd`（同 fd 事件位取并集，只登记一项），复用 `poll_wait::wait_for_events` 与新增的 `register_poll_fds`；返回时按位拆回三集合、未就绪位就地清零，计数按「每集合每就绪 fd」（同一 fd 读+写同时就绪计 2，与 Linux 一致）；③ 语义：`nfds ∉ [0,1024]` → `EINVAL`；集合中出现无效 fd → `EBADF`（POSIX，与 `poll` 的 `POLLNVAL` 刻意不同）；`timeval` 的 `usec < 1e6`、`timespec` 的 `nsec < 1e9`，负值一律 `EINVAL`，分值向上取整、秒级溢出饱和到 `i32::MAX`；`NULL` 超时=无限，`nfds == 0` 或三集合全空=纯超时睡眠；`POLLERR|POLLHUP|POLLNVAL` 计入全部已请求集合，`POLLPRI` 只进 `exceptfds`；④ `pselect6` 第 6 参按 `{sigset_t *ss; size_t ss_len;}` 二元组解析（`ss == NULL` 不替换、`ss != NULL && ss_len != 8` → `EINVAL`），经既有 `with_temporary_sigmask` 在等待期生效；`EINTR` 由等待核心统一判定。宿主判据 8 项（`host-tests/tests/select_pselect_lc0_test.rs`）+ 源侧 3 项单测（超时折算/位图收发/就绪位归类）绿；真实位图读写与超时窗口 e2e 归 `LC-0-d`，未验前本项不转 `[X]`。

- **`LC-0-d` `[COMPAT]` 双架构验收腿**
  - 描述：在 init 中增加统一的兼容探针入口，输出 `[COMPAT]` 标记；QEMU 启动脚本对每条标记做 fail-closed 断言。
  - 方案：探针用 pipe/socketpair 构造“无事件”“延迟事件”“信号中断”三类场景；记录单调时钟差值，超时误差设上限；x86_64 先绿，再复制到 aarch64。
  - 状态：[X]
  - 详情：新增标记不得复用 `[EXEC]`/`[DYN]`/`[GLIBC]`；任何一条 `[COMPAT] FAIL` 出现即整腿失败；宿主单测与 QEMU e2e 同时绿才可转 `[X]`。

  - 实施记录（2026-12-08，双架构 e2e 已绿）：① init 新增 `compat_probe()` 五腿：`poll` 正超时(40ms)/零超时/事件先到，`select`/`pselect6` 正超时(40ms)+事件先到（并校验超时时位图被清零、就绪时位图保留 fd 位），`epoll_wait` 正超时(40ms)+子进程延迟 25ms 写管道唤醒（校验 `events` 与 `data` 回填），`EINTR` 腿用 `rt_sigaction(10)` + 子进程 30ms 后 `tgkill` 打断父进程 300ms `poll`，期望 `-4` 且中断后同一 fd 可正常非阻塞重扫；全过只打印一行 `[COMPAT] PASS: poll/select/pselect6/epoll timeout+ready+EINTR`，失败打印 `[COMPAT] FAIL: <tag> rc=… ms=…`。② `scripts/qemu_boot_test.sh` 在 x86_64 与 aarch64 各加一条 fail-closed 断言（PASS 缺失或出现任一 FAIL 即整腿红，不受 `FAIL_OK` 放宽）。③ **e2e 抓出并修掉两个真实缺陷**：`PipeEndpointInode::poll` 原先无条件返回请求的 `IN|OUT`（空管道也报可读，导致 poll/select/pselect6/epoll 超时腿全部立即返回），改为按 `pipe_poll_state` 真实队列状态求值（空读端不可读、满写端不可写、写者全关 `HUP`、读者全关 `ERR`），并让 `fd_poll_special`/`open_file_poll` 对管道端点绕过恒报就绪的 `VfsPollPolicy`；`SYS_EPOLL_CREATE1` 原先与 `epoll_create` 共用臂把 flags 当 size，`epoll_create1(0)` 被误判 `EINVAL`，改为 flags 必须为 0 后按 `size=1` 建实例。④ 补 `VfsOps::fd_wait_register/unregister` 钩子与 epoll 对象级唤醒登记，覆盖"监听管道读端、写端在另一进程/另一 fd 写入"的跨端点唤醒。⑤ 读数：x86_64 与 aarch64 QEMU 启动门禁均 `1/1 通过`、`RC=0`，串口均见 `[COMPAT] PASS`；宿主集成测试 1860 项全绿（新增管道 poll 状态 3 项、epoll/select/poll LC-0 判据 27 项）；host/kernel/user 双架构 clippy、五包 fmt、TD-22 注释审计与 `ci/audit.sh full` 均绿。⑥ 门禁侧车同步：`scripts/lock_order_static.baseline.json` 显式登记 5 个新增未分类取锁点（`PIPE_LOCK` 5→8、等待队列 `lock` 4→6、`EPOLL_INSTANCES` 11→13、`FD_WAITERS`/`TOKEN_WAITERS` 0→3）；`scripts/audit_coupling.baseline.json` 将 `privileged proc ↔ syscall` 由 7/3 重铸为 7/5——新增的是 `wait_core` 与 `poll_wait` 两处声明级 `use crate::privileged::proc`（阻塞/解除阻塞原语），无新环。

### 3.2 `LC-1` musl 真实应用

- **`LC-1-a` musl pthread**
  - 描述：用真实 musl 工具链构建 pthread 探针，覆盖 `pthread_create`、`pthread_join`、TLS、mutex、detach、栈边界。
  - 方案：夹具预编译为 x86_64/aarch64 两份，记录 `SHA256SUMS`；init 通过 `execve` 运行，串口输出 `[COMPAT] MUSL PTHREAD PASS`。
  - 状态：[X]
  - 详情：① 探针源码 `scripts/fixtures/dynamic-musl-{x86_64,aarch64}/musl_pthread.c`，用 Zig 0.13 的 musl 头文件/crt 编译对象，再由 `build_musl_pthread.sh` 以 `-pie --dynamic-linker` 手工链接现有 Alpine musl loader/libc；覆盖主线程 key=99 与子线程 TSD 为 NULL 的区分、`__thread` 主/子线程独立值、128 KiB 栈下限、create/join 返回值、detach 等待、mutex 保护共享计数。夹具哈希：x86_64 `972ff578...f17583`、aarch64 `72af720b...bafcf`。② init 新增 `musl_pthread_probe()`，`execve` 后按 `wait_pid_status` 收割，成功打印 `[MUSL] PTHREAD PASS`；`qemu_boot_test.sh` 双架构各加 fail-closed 断言，要求 `[COMPAT] MUSL PTHREAD PASS` 与 `[MUSL] PTHREAD PASS` 同时出现，任一 `FAIL` 即红。③ e2e 抓出并修掉四个真实兼容缺陷：x86_64 `clone` 把 `child_stack` 强制 16 字节对齐，误杀 musl `and -16; sub 8` 的 8 mod 16 栈顶（改 8 字节对齐并抽纯函数 + 2 项宿主测试）；aarch64 旧式 `clone` 第 4/5 参是 `(tls, child_tid)` 而非 x86 的 `(child_tid, tls)`，内核分发与 `src/user/lib` 的 `clone_thread` 同步按架构还原，否则 ctid 指针会被写进 `TPIDR_EL0`、子线程首次访问 TSD 即 FAR=0；x86_64 用户页表 `protect_page_in_table` 与内核表 `protect_page` 对未建立 PTE 也改权限位，`mprotect` 覆盖未触碰 TLS 页时生成 `phys=0` 的假 present PTE，补 `is_present` 静默跳过；内核写用户结构体此前只接受已驻留页，新增 `prepare_user_write_range` 对“可写匿名 VMA 内未驻留页”按需建页，host-test 构建保留原区间判据。④ 验证：`make test-host`、`make test-kernel-host`（771 项）、`./scripts/qemu_boot_test.sh all`（2/2，双架构 K-07a 与 LC-1-a 均绿）、`./ci/build.sh all`（6/6）、`ci/audit.sh full`、`make -f Makefile.ci ci-rustdoc` 全绿。⑤ 本项只证明 musl pthread 基线；dlopen/多 applet/多库仍由 `LC-1-b`/`LC-1-c`/`LC-1-d` 承担，不把本结论外推为通用 musl 应用兼容。

- **`LC-1-b` musl dlopen**
  - 描述：用 musl 编译主程序与独立 `libdlprobe.so`，覆盖 `dlopen(RTLD_NOW|RTLD_LOCAL)`、`dlsym`、缺失符号、`dlclose`、重新装载。
  - 方案：共享对象放在 rootfs 的固定路径；主程序通过 `PT_INTERP=/lib/ld-musl-*.so.1` 启动；串口输出 `[COMPAT] MUSL DLOPEN PASS`。
  - 状态：[X]
  - 详情：① 夹具源码 `scripts/fixtures/dynamic-musl-{x86_64,aarch64}/musl_dlopen.c` 与 `libdlprobe.c`；主程序 `PT_INTERP=/lib/ld-musl-*.so.1`、`NEEDED=libc.musl-*.so.1`，固定装载 `/lib/libdlprobe.so`；共享对象为 ET_DYN、`SONAME=libdlprobe.so`，只有单级 `NEEDED=libc.musl-*.so.1`，导出 `probe_counter`/`probe_add`/`probe_get`/`probe_strlen`，其中 `probe_strlen` 实际调用 libc `strlen`。② 构建脚本 `scripts/fixtures/build_musl_dlopen.sh` 用 Zig 0.13 的 musl 头文件/crt 编译，再手工 `ld.lld -pie --dynamic-linker` 链接现有 Alpine loader/libc；夹具哈希：x86_64 `musl_dlopen` `34de330b237c7b71f5500dfc2352250b05dd8d9e5526d4535b0e102a5d51e413`、`libdlprobe.so` `a7e36d6ab602034cabfae20ddf9fa826c93d3316894e008d8ce8efb1d28f9487`，aarch64 `musl_dlopen` `04251cba30015ccdc7870f70d11ee17b63bded5f8de8cc8ab5122c38208b0fe8`、`libdlprobe.so` `83b7be5b69fa21ea39c514135f4f93cf478961106c8c4f5b4cf6a672fa65de91`。③ init 新增 `musl_dlopen_probe()`，`execve` 后按 `wait_pid_status` 收割，成功打印 `[MUSL] DLOPEN PASS`；`Makefile` 与 `scripts/make_initramfs_cpio.py` 接线 `bin/musl_dlopen` 与 `lib/libdlprobe.so`；`qemu_boot_test.sh` 双架构各加 fail-closed 断言，要求 `[COMPAT] MUSL DLOPEN PASS` 与 `[MUSL] DLOPEN PASS` 同时出现，任一 `FAIL` 即红。④ **实测语义**：Alpine musl 1.2.5 的 `dlclose` 是兼容性 no-op（返回 0 但不卸载映射），因此重装载后 `probe_counter` 保持 12；探针按真实语义断言，不把 glibc 的“卸载后重新初始化”外推到 musl。多级 `NEEDED` 与 `RTLD_GLOBAL` 留给 `LC-2`。⑤ 验证：`./ci/build.sh all`（6/0）、`ci/audit.sh full`（RC=0）、`make test-host`、`make test-kernel-host`（771 项）、`./scripts/qemu_boot_test.sh all`（2/2，双架构 LC-1-b 均绿）、`make -f Makefile.ci ci-rustdoc` 全绿。

- **`LC-1-c` Alpine 多 applet/多应用**
  - 描述：在 Alpine minirootfs 中运行一组真实 busybox applet 与至少一个独立动态程序，验证 VFS、进程、信号、管道、目录遍历的组合路径。
  - 方案：首批选 `sh -c`、`ls`、`cp`、`grep`、`sed`、`awk`、`find` 七类 applet；独立程序选 `lua` 或 `sqlite3` 中体积较小者，执行一段无网络脚本。
  - 状态：[X]
  - 详情（2026-12-12，七门槛全绿）：① 夹具：`scripts/fixtures/dynamic-musl-x86_64/{busybox,lua}` 与 `dynamic-musl-aarch64/{busybox,lua}`；x86_64 busybox 808,712 B（Alpine 3.20.3 minirootfs，SHA256 `42de2975...f611b49`），aarch64 busybox 919,232 B（Alpine 3.20.3，`15dc4982...21a008`，同时承担 D5 的 `bin/dyntest`）；Lua 5.4.6 由 `scripts/fixtures/build_musl_lua.sh` 用 Zig 0.13 musl 头文件/crt 构建并手工 `ld.lld -s -pie --dynamic-linker`，x86_64 263,352 B/`60f9f55e...be76d0d`、aarch64 255,936 B/`d73e8945...e45f3f22`，均只 `NEEDED=libc.musl-<arch>.so.1`。上游 tarball `lua-5.4.6.tar.gz` SHA256 `7d5ea1b9...3b3ad88` 记入构建脚本，CI 只复制预编译产物。② `Makefile` 增 `USER_MUSL_BUSYBOX`/`USER_MUSL_LUA` 并接入 `DYN_CPIO_DEPS`，`make_initramfs_cpio.py` 归档 `bin/busybox`、`bin/lua`。③ init 新增 `lc1c_applet_probe()`：父进程建 `/tmp/lc1c/{,sub}` 与 `input.txt`（`alpha/beta/gamma`）后，每个 applet 独立 `fork/exec`，stdout 重定向到 `/tmp/lc1c/<app>.out`，`wait_pid_status` 收割后读回内容断言，不只看退出码；断言覆盖 `sh` 重定向、`ls` 列举、`cp` 字节一致、`grep -n`、`sed` 替换、`awk` 行宽求和 14、`find` 命中 `nested.txt`、Lua `-e` 输出 `lua-ok 385` 且 `_VERSION=='Lua 5.4'`。结果行走 `LineWriter` 单次 `write`，每个程序独立打 `[COMPAT] APP <name> PASS`。④ **e2e 抓出并修掉六处真实缺陷**：aarch64 initramfs 8.64–8.75 MB 超过 ramfs 8 MB 上限，`RAMFS_MAX_BLOCKS` 2048→4096（两份常量副本）；busybox `cp` 的 `open(..., S_IFREG|0644)` 被旧 `mode` 全值校验误判 EINVAL，改为 `mode & 0o7777`；`vfs_stat_core` 把“不存在”压成 EIO 导致 `cp` 预 `stat` 失败，新增保留 `KernelError` 的 `vfs_stat_core_result()`/`vfs_stat_result_safe()` 并映射 ENOENT/EACCES/ENOTSUP；`getdents` 把内核 `VfsDirEntry` 原样回写，布局不符 Linux `struct linux_dirent64`，新增 `vfs_readdir_linux()` 按 `d_ino/d_off/d_reclen/d_type/name` 打包且 8 字节对齐；现代 musl 走 `getdents64`（canonical 217，aarch64 61）而内核只分发 x86 旧号 78，补 `SYS_GETDENTS64` 与 `edgine-abi` 双向翻译，旧 78 保留给 `userlib::fs_readdir` 的 Edgine 结构 ABI；缓冲不足时旧实现先推进目录偏移再判容量会永久跳过该条，改为放不下不推进偏移、空缓冲返回 EINVAL。⑤ 验证：`./ci/build.sh all` 6/0；`ci/audit.sh full` RC=0；`make test-host` RC=0；`./scripts/qemu_boot_test.sh all` 2/2、RC=0，双架构 LC-1-c 断言 8/8 且无 `[COMPAT] APP ... FAIL`；`make test-kernel-host` 771 项全绿；`ci-rustdoc` 双架构 0 错误；pre-push 双架构构建通过。⑥ `d_ino` 与目录游标已根治（2026-12-12 补丁）：`Inode::readdir` 返回 `(name, type, inode, next_offset)`，`next_offset == 0` 表示目录结束；ramfs 从目录项 `raw_entry.node` 带出节点号，overlay 透传，`vfs_readdir_linux()` 用该值填 `d_ino`，旧 `vfs_readdir_internal()` 同步填 `VfsDirEntry.node`。`ls` 探针改为 `ls -1i` 并新增非零 inode 断言。剩余限制是多级 `NEEDED`/`/usr/lib`/`LD_LIBRARY_PATH`，留给 `LC-1-d`。⑦ 多后端目录枚举同批补齐（2026-12-12）：统一游标契约为 `(name, type, inode, next_offset)`，VFS 不再硬编码 `RamFsDirEntry` 步长；`tmpfs` 复用 ramfs 目录布局并实现 `Inode::readdir`；`ext2` 新增 `Ext2DirEntry::vfs_file_type()`（磁盘码 2→Dir、3/4→Dev、7→Symlink），修正 `ls -l` 把目录显示成设备；`devfs` 补根目录 Inode（`is_dir`、`fs_open("/dev")`、`fs_stat`）、`Inode::readdir`，目录项类型固定写 `VfsFileType::Dev`；`exfat` 修正 `ExfatDirEntry.data` 相对磁盘 byte 1 的整体偏移，新增 `ExfatDirItem`/`parse_items()` 按 `SecondaryCount` 合并文件条目、0xC0 流扩展与 0xC1 文件名条目（`NameLength` 取磁盘 byte 3），`lookup_path` 改为按目录项遍历并返回 `(cluster, is_dir)`，`fs_readdir` 不再输出 `entry_N` 假名。联合验证：三组宿主单测（exFAT 解析 4 项、ext2 类型映射 2 项、devfs 目录/设备形状 2 项）；`lc1c_devfs_probe()` 在双架构真实 `/dev` 上执行 `ls -1 /dev` 并断言 `null/console/tty`，`qemu_boot_test.sh` 双架构把 `[COMPAT] APP devfs PASS` 纳入 fail-closed，LC-1-c 8/8 + devfs 同绿。边界：EGFS 只有扁平根目录索引、`fs_readdir` 仍 `NotSupported`，后续随 EGFS 工程处理；procfs 已由 PF-5 注册为 VFS `FileSystem` 并由生产 init 挂到 `/proc`，双架构用户态 e2e 通过；PF-7 起范围为只读子集加三个写节点（`/proc/<pid>/comm`、`/proc/sys/kernel/{hostname,domainname}`），PF-8 起无写后端 `EIO`、`chmod` / `chown` `EPERM`，PF-9 起 `/proc/self` 提供 `readlink` 与 `self/<子项>` 路径别名、`/proc/<pid>/limits` 读取真实 `RlimitTable`；PF-10 起 `/proc/filesystems` 读取运行时 FS 注册表并输出 `nodev` 标记，PF-11 起 `/proc/cmdline` 输出 boot 层持久化的引导器原始命令行，其余仍只读，见 [procfs VFS 挂载工程](./procfs-vfs-project.md)。`d_ino` 对无稳定节点号的后端仍按 trait 约定返回 0。

- **`LC-1-d` musl 多库与 rootfs 布局**
  - 描述：构造“主程序 → 一级 `.so` → 二级 `.so`”的最小依赖链，验证 musl loader 在真实路径布局下的 `NEEDED` 解析。
  - 方案：库放在 `/lib` 与 `/usr/lib` 两个默认路径；同时测试 `LD_LIBRARY_PATH` 覆盖；不修改内核 loader 逻辑，只验证用户态 loader + VFS 的组合。
  - 状态：[X]
  - 详情（2026-12-17，七门槛全绿）：① 夹具：双架构 `musl_chain`、`libone.so`、`libtwo.so`、`libone_override.so`、`libtwo_override.so`；`musl_chain` 的 `PT_INTERP=/lib/ld-musl-<arch>.so.1`、`NEEDED=libc.musl-<arch>.so.1, libone.so`，`libone.so`/`libone_override.so` 同 `SONAME=libone.so` 且只 `NEEDED=libtwo.so`，`libtwo.so`/`libtwo_override.so` 同 `SONAME=libtwo.so` 且只 `NEEDED=libc.musl-<arch>.so.1`（实际调用 libc `strlen`）。默认库与覆盖副本用 `1+100=101`、`2+200=202` 的返回值区分；只覆盖一级为 102、只覆盖二级为 201，均判失败。构建脚本 `scripts/fixtures/build_musl_chain.sh` 用 Zig 0.13 的 musl 头文件/crt/lld，CI 只复制预编译产物并核对 `SHA256SUMS`。② 打包与接线：`Makefile` 增 `USER_MUSL_CHAIN`/`USER_MUSL_LIBONE`/`USER_MUSL_LIBTWO`/`USER_MUSL_LIBONE_OVERRIDE`/`USER_MUSL_LIBTWO_OVERRIDE` 并接入 `DYN_CPIO_DEPS`；`make_initramfs_cpio.py` 归档 `bin/musl_chain`、`/lib/libone.so`、`/usr/lib/libtwo.so`、`/opt/lc1d/override/{libone,libtwo}.so` 及 `usr`/`usr/lib`/`opt/lc1d/override` 目录；init 新增 `musl_chain_probe()` 两腿独立 `fork/exec`：默认环境期望 101，覆盖腿注入 `LD_LIBRARY_PATH=/opt/lc1d/override` 并传 `override` 期望 202，子进程分别打印 `[COMPAT] MUSL CHAIN default|override PASS`，父进程按两腿 `wstatus==0` 打印 `[MUSL] CHAIN PASS`。③ 门禁：`qemu_boot_test.sh` 双架构 fail-closed 要求两条 `[COMPAT]` PASS 与 `[MUSL] CHAIN PASS` 同时出现，任一 `[COMPAT] MUSL CHAIN FAIL` / `[MUSL] CHAIN FAIL` 即红；宿主测试 `host-tests/tests/musl_chain_lc1d_test.rs` 2 例（解析双架构 ELF64 的 `PT_INTERP`/`NEEDED`/`SONAME` 与 `SHA256SUMS`；锁定 cpio 条目与双架构门禁标记计数）。④ 负控制（宿主 qemu-user）：删 `/usr/lib/libtwo.so` 时 loader 报 `Error loading shared library libtwo.so` rc=127；覆盖目录只放一级库时得到 102（期望 202）并打印 `[COMPAT] MUSL CHAIN FAIL` rc=1，证明 202 必须来自两级都命中覆盖目录。⑤ 内核零改动：现有 VFS `openat/stat/mmap/read` 与 Alpine musl loader 的 `/lib`、`/usr/lib`、`LD_LIBRARY_PATH` 搜索链直接通过；搜索逻辑留在用户态加载器，不塞进内核。⑥ 验证：`./ci/build.sh all` 6/0；`ci/audit.sh full` RC=0（145 ✓ / 0 ✗、审计腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、P-62 feature 4/4）；`make test-host` 269 binary / 1,926 passed；`./scripts/qemu_boot_test.sh all` 2/2；`make test-kernel-host` 1,656 passed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；文档检查全通过。边界：只验证 musl 默认两路径与 `LD_LIBRARY_PATH`；`/etc/ld-musl-*.path`、RPATH/RUNPATH、glibc `/etc/ld.so.cache` 等留给 `LC-2-d`；initramfs 不支持 symlink，仍以同字节副本落盘。

### 3.3 `LC-2` glibc 兼容深度

- **`LC-2-a` 静态 glibc**
  - 描述：用 Debian/Fedora 的静态 glibc 程序验证不经过动态 loader 的 TLS、`brk`、stdio、`getrandom` 路径。
  - 方案：优先选发行版自带的静态 `true` 或自编译 `-static` hello；x86_64 与 aarch64 各一份，记录来源与哈希。
  - 状态：[X]
  - 详情（2026-12-17，七门槛全绿）：① 夹具：`scripts/fixtures/dynamic-glibc-{x86_64,aarch64}/glibc_static` 为静态 ET_EXEC（无 `PT_INTERP`/`PT_DYNAMIC`/`SHT_DYNAMIC`、无 `NEEDED`），x86_64 741,840 B（SHA256 `9fe60ce8b3defc3fd9fbd49b90d8fc7435e13b1d8a3103ebaab9dbaaf865eec7`，宿主 GCC 16.2.1 + Fedora 45 `glibc-static 2.44-3.fc45` 的 `libc.a`），aarch64 599,288 B（SHA256 `93495b9e0dbcb17d5af65da9ebb6ae16f766d0a0bde4f2c0eedef48c59ccef3d`，Fedora 45 交叉 `gcc-aarch64-linux-gnu 16.2.1` + Debian 13 arm64 sysroot `libc6-dev 2.41-12+deb13u5`）；均用 `-O2 -static -s -no-pie -Wl,--build-id=none` 编译，`scripts/fixtures/build_glibc_static.sh` 可重建，CI 只复制预编译产物并核对 `SHA256SUMS`。② 探针 `glibc_static.c` 不经过动态 loader，依次验证 `__thread` TLS 初值/改写、`sbrk(0)`→`sbrk(64 KiB)` 扩展与页写入 + `malloc(64 KiB)`、`snprintf`/`fputs`/`fflush`/`printf` stdio 与 `getrandom(2)` 32 字节非零；子进程打印 `[STATIC] TLS/BRK/STDIO/GETRANDOM/PASS` 与 `[COMPAT] GLIBC STATIC PASS`，任一失败打印 FAIL 并退出 1。③ 打包与接线：`Makefile` 增 `USER_GLIBC_STATIC` 并接入 `GLIBC_CPIO_DEPS`，`make_initramfs_cpio.py` 归档 `bin/glibc_static`；init 新增 `glibc_static_probe()`，`fork/exec` 后按 `wait_pid_status == 0` 打印 `[GLIBC] STATIC PASS`（失败为 `[GLIBC] STATIC FAIL: status=... reap=...`）；`qemu_boot_test.sh` 双架构 fail-closed 要求四段 `[STATIC] ... PASS`、`[STATIC] PASS`、`[COMPAT] GLIBC STATIC PASS`、`[GLIBC] STATIC PASS` 同时出现，任一 `[STATIC] ... FAIL`/`[COMPAT] GLIBC STATIC FAIL`/`[GLIBC] STATIC FAIL` 即红。④ 宿主测试 `host-tests/tests/glibc_static_lc2a_test.rs` 2 例：解析双架构 ELF64 确认 `ET_EXEC`、`e_machine`、无 `PT_INTERP`/`PT_DYNAMIC`/`SHT_DYNAMIC`、体积 < 1 MiB 并核对 `SHA256SUMS`；锁定 cpio 条目、`Makefile` 复制规则、QEMU 标记计数与 init 接线。⑤ 负控制（真实 QEMU）：把 x86_64 载荷替换为强制 `GETRANDOM FAIL` 的静态变体后，QEMU 门禁 `RC=1` 并打印 `! [x86_64] 静态 glibc 探针未通过 (LC-2-a)`，串口同时出现 `[STATIC] GETRANDOM FAIL`/`[STATIC] FAIL`/`[COMPAT] GLIBC STATIC FAIL`/`[GLIBC] STATIC FAIL: status=256 reap=78`；恢复默认构建后复绿。⑥ 内核零改动：静态 glibc 直接走现有 ELF 装载、TLS、`brk`/`mmap` 与 `getrandom` syscall，不引入新内核接口。⑦ 验证：`./ci/build.sh all` 6/0；`ci/audit.sh full` RC=0（145 ✓ / 0 ✗、审计腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、P-62 feature 4/4）；`make test-host` 270 binary / 1,928 passed；`./scripts/qemu_boot_test.sh all` 2/2（P-62 4/4）；`make test-kernel-host` 1,656 passed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；文档四项检查全通过。边界：探针覆盖单线程 TLS 与四条路径，不等同于 glibc 真实应用；静态 glibc 与动态 glibc 版本不同（x86_64 2.44 / aarch64 2.41），不据此推断动态 loader 行为。

- **`LC-2-b` glibc dlopen 广度**
  - 描述：在现有 `RTLD_NOW|RTLD_LOCAL` 基础上补 `RTLD_GLOBAL`、构造/析构、`dlclose` 后 TLS 卸载、缺失依赖、两个共享对象互相引用。
  - 方案：扩展现有 `libdlprobe.so` 与主探针；每个场景单独打 `[COMPAT] GLIBC DLOPEN <case> PASS`；失败不得靠“进程还活着”判绿。
  - 状态：[X]
  - 详情（2026-12-17，七门槛全绿）：① 夹具与构建：`scripts/fixtures/dynamic-glibc-x86_64/glibc_dlopen.c` 扩展 L1 腿并新增五场景，同目录新增 `libdlglobal.c`、`libdlconsumer.c`、`libdlctor_dep.c`、`libdlctor.c`、`libdltls.c`、`libdlmissing.c`、`libdlmutuala.c`、`libdlmutualb.c` 八个无 libc 依赖共享对象源码；`scripts/fixtures/build_glibc_dlopen.sh` 用宿主 GCC + aarch64 交叉 GCC/ Debian sysroot 生成双架构产物，主程序加 `-Wl,--export-dynamic` 导出 `dlprobe_append`/`dlprobe_ctor_log`/`dlprobe_ctor_log_len`。x86_64 `glibc_dlopen` 15,256 B（SHA256 `e09d3476...178e3d`）、aarch64 68,024 B（`2e76e4c1...db4f12`）；八个 `.so` 哈希写入两目录 `SHA256SUMS`，`.gitignore` 增加对应例外。② 五场景：`GLOBAL` 先断言无 provider 时 `libdlconsumer.so`（自身无 `libdlglobal.so` NEEDED）`dlopen` 返回 NULL 且 `dlerror` 非空，再以 `RTLD_NOW|RTLD_GLOBAL` 装载 provider，验证 consumer 解析 `probe_global_value` 且 `RTLD_DEFAULT` 查询返回 41/42；`CTOR_DTOR` 验证依赖链构造日志 `AB`、`probe_ctor_sum()==73`、析构日志 `ba`；`TLS_UNLOAD` 验证 `__thread probe_tls_counter` 从 10→15，`dlclose` 后重装载回到 10；`MISSING_DEP` 验证缺 `libdlmissingdep.so.1` 时 `dlopen` 返回 NULL 且 `dlerror` 含该名字；`MUTUAL` 验证 `libdlmutuala.so`/`libdlmutualb.so` 双向 `DT_NEEDED` 并互调符号（`a(5)==13`、`b(5)==12`）。③ 路径适配：aarch64 loader 默认搜索 `/lib`，探针新增 `LC2B_LIB_DIR`（aarch64 `/lib`、其余 `/lib64`），原有 L1 `/lib64/libdlprobe.so` 路径不变；缺失依赖桩 `libdlmissingdep.so.1` 只在临时构建目录生成，不入仓、不进 initramfs。④ 接线与门禁：`Makefile` 新增八个 `USER_*` 并接入 `GLIBC_CPIO_DEPS`；`make_initramfs_cpio.py` 增 `LC2B_GLIBC_LIBS`、双架构 `/lib64` 与 `/lib` 条目并互相排除相反架构目录；init-test 复用现有 `/bin/glibc_dlopen` 探针；`qemu_boot_test.sh` 双架构 fail-closed 要求五条 `[COMPAT] GLIBC DLOPEN GLOBAL|CTOR_DTOR|TLS_UNLOAD|MISSING_DEP|MUTUAL PASS` 同时出现并拒绝 `[COMPAT] GLIBC DLOPEN .* FAIL`，旧 `[DLOPEN] PASS`/`[DLOPEN] FAIL` 仍保留。⑤ 宿主测试 `host-tests/tests/glibc_dlopen_lc2b_test.rs` 2 例：解析双架构 ELF64 校验主程序 `ET_DYN`/`PT_INTERP`/`NEEDED=libc.so.6` 与导出符号、八个 `.so` 的 `SONAME`/`NEEDED`/导入导出符号及 `SHA256SUMS`；锁定 cpio 条目、`Makefile` 接线、QEMU 正反标记计数与缺失桩不落盘。⑥ 负控制（真实 QEMU x86_64）：临时替换 `libdlglobal.so` 使 `probe_global_value()` 返回 0 后，门禁 `RC=1` 并打印 `! [x86_64] glibc dlopen 广度未通过 (LC-2-b)`，串口同时出现 `[DLOPEN] GLOBAL FAIL: consumer=1 global=0`、`[COMPAT] GLIBC DLOPEN GLOBAL FAIL`、`[DLOPEN] FAIL: GLOBAL`；恢复原夹具并重建后复绿。⑦ 内核零改动：五场景全部复用已有 ELF 装载、VMA、TLS 与 syscall 路径，不新增内核接口。⑧ 验证：`./ci/build.sh all` 6/0；`make test-host` 271 binary / 1,930 passed；`./scripts/qemu_boot_test.sh all` 2/2（P-62 4/4）；`make test-kernel-host` 1,656 passed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`ci/audit.sh full` RC=0（145 ✓ / 0 ✗、审计腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、P-62 feature 4/4）；文档四项检查全通过。边界：只覆盖五类定向 dlopen 语义，不等同于真实 glibc 应用；x86_64/aarch64 动态 glibc 版本分别 2.44/2.41，不据此外推全部 loader 行为；`LC-2-c` 与 `LC-2-d` 均已收口。

- **`LC-2-c` glibc 小型用户态**
  - 描述：运行发行版 coreutils 子集、`bash -c`、`python3 -c`，把定向 ABI 探针推进到真实程序组合。
  - 方案：首批 coreutils 选 `ls/cat/cp/mv/rm`；bash 只跑无作业控制脚本；python3 只跑 `-c` 的 stdlib 子集；逐项记录所需 syscall 与失败点。
  - 状态：[X]
  - 详情（2026-12-17，七门槛全绿）：① 夹具与构建：新增 `scripts/fixtures/build_glibc_lc2c.sh`，从 Debian 13 (trixie) 原包解出双架构 `scripts/fixtures/lc2c-glibc-{x86_64,aarch64}/`（各 36 个文件、约 11 MiB）：`bin/{ls,cat,cp,mv,rm,bash}`、`usr/bin/python3.13`、`usr/lib/python3.13/` 22 个最小 stdlib 源文件、7 个闭包依赖库（x86_64 落 `lib64/`，aarch64 落 `lib/`）；libc/loader/libm/libz 复用 `dynamic-glibc-<arch>` 既有夹具。x86_64 `python3.13` 6,832,784 B（SHA256 `889c603f...55d797d9`）、`bash` 1,298,416 B（`223fe856...716e4c47f`），aarch64 `python3.13` 6,673,712 B（`273cb29e...e60975c`）、`bash` 1,412,096 B（`ccbd5106...918b1413a`）；两目录 `SHA256SUMS` 各 36 项并 `sha256sum -c` 通过。② 七程序与真实任务：`ls -1 /tmp/lc2c` 输出含 `input.txt`；`cat` 回读 `alpha\nbeta\ngamma\n`；`cp` 保持源内容并生成副本；`mv` 保留内容且删除旧路径；`rm` 删除目标；`bash -c` 经显式 loader 执行 `x=lc2c; n=$((20+22)); echo "$x-$n"` 写文件得 `lc2c-42\n`；`python3.13 -c` 经显式 loader 在 `PYTHONHOME=/usr`、`PYTHONDONTWRITEBYTECODE=1`、`PATH=/usr/bin:/bin` 下执行 `import json, math, os; ...` 得 `LC2C-PY 12 {"k": 10} 1\n`；逐项打 `[COMPAT] LC2C <APP> PASS`，全过汇总 `[COMPAT] LC2C PASS: coreutils bash python3`，失败打 `FAIL rc=...` 或 `FAIL: setup`。③ syscall 面与真实失败点：`ls` 走 `statx`/`getdents64`，首跑把目录操作数当普通文件打印——`Statx::from_vfs_stat` 直接透传仅含权限位的 `VfsStat.mode`，缺 `S_IFMT` 类型位；修复为 `linux_mode_from_vfs` 单源供 `stat`/`statx` 共用（宿主单测 `statx_mode_carries_file_type_bits` 锁定）。`cat`/`cp`/Python 目录遍历走 `openat`/`read`/`write`/`getdents64`，首跑 `cat` 与 Python `os.listdir` 报 `Bad address`——glibc `malloc` 对未触碰匿名 `mmap`（及 Python `DIR` 的 `brk` 堆）缓冲在 uaccess 预检被判 EFAULT；修复 `page_fault.rs` 新增对称 `prepare_user_read_range`、`ensure_user_page_present_or_fault(addr, write)`、按架构 `pte_present`，允许 `VmaType::Anonymous | VmaType::Heap` 按需补页，`userptr::user_range_mapped` 走读方向、`validate_user_writable` 走写方向；文件/只读/guard 仍 fail-closed。`cp`/`mv`/`rm` 复用文件状态、内容与存在性断言，无新增内核特判。`bash`/`python3.13` 主 ELF 超过 1 MiB 可加载前缀预算（不抬高 `ELF_MAX_SIZE`），经显式 `ld.so <program> -c ...` 调用，覆盖 `execve` argv/envp、loader `mmap` 文件映射与缺页。④ 容量修复：x86 cpio 19,132,608 B、aarch64 22,308,316 B 超过旧 ramfs 16 MiB（4096 页）上限，两处 `RAMFS_MAX_BLOCKS` 4096→8192（32 MiB，节点 256 不变）；Python 单文件约 6.6 MiB 加 loader/glibc/库使旧 page cache 64 桶×16 条（1024 页/4 MiB）桶满并返回 `PfResult::Oom`，按 `R4-2-D2` 触发口径扩为 128 桶×64 条（8192 页/32 MiB 上限），并在 `docs/plan/report-findings-register.md` 同步 page cache 已触发收口、swap 仍债务。 同批还修掉一个被 Python 导入机制暴露的 ramfs 块号 0 哨兵冲突：`RamFsData::mount` 把根目录块分配为块号 0，而 `direct_blocks` / 间接表以 0 表示“未分配”，Python 启动 import 对 cwd `/` 执行 `getdents64` 时 `ramfs.read` 经 `get_or_alloc_block` 把根目录块误当空洞重新分配并清零，导致 `/` 下全部条目不可见、后续 `wasm_probe` 打开 `/bin/hello.wasm` 得 `ENOENT`；修复为块号 0 永久保留（`block_is_free`/`block_set_used`/`block_set_free` 对 0 拒绝，分配循环从 1 起，`mount` 的 `free_blocks` 初值改 `RAMFS_MAX_BLOCKS - 1`），新增内核单测 `test_root_dir_block_is_nonzero_and_read_preserves_entries` 锁定“根块非 0 且读根目录不丢条目”。同批还根治了 `x86_64_ahci_qd_boot_test.sh devmnt` 在盘上安装 6.8MB `python3.13` 时的确定性 #GP（串口先出现 `DHCP deconfigured`，随后 CPU1 在 `smoltcp::iface::interface::Interface::socket_egress` 间接跳转越界）：根因是 `EgfsSpa::write_bp` 为尾部扇区/4K 对齐分配整文件大小的 `padded`（6,836,224 B），`GlobalAlloc` 请求 1,669 连续页时 `PmmPolicy::count_to_order` 把超过 `MAX_BUDDY_ORDER=9`（512 页/2MB）的请求截断为 2MB 且仍返回块，`Vec::resize` 按 6.8MB 清零直接写穿相邻物理页并覆写 `SOCKET_STORAGE`（DHCP 状态归零 + `Socket` 判别值越界）。修复：① `EgfsSpa::write_bp` 改走 `write_padded_sectors` —— 完整扇区直接引用 `buf` 下发，仅末尾不足一个 4K 块的部分用 512 字节栈缓冲逐扇区补零，不为文件分配 `padded`；② `PMM::alloc_pages`/`free_pages` 在 `count_to_order` 截断后 `npages < count` 时 fail-closed 拒绝（超 buddy 最大块返回 `None`，归还亦不部分释放），杜绝“给 2MB 却按更大尺寸使用”。回归：`spa.rs` 新增 `test_write_padded_sectors_tail_zero_fill`/`test_write_padded_sectors_exact_block`，`pmm_buddy_host_test.rs` 新增 `pmm_alloc_pages_over_max_order_fails_closed`（513 页返回 `None`、空闲页数不变、超限 `free_pages` 整体拒绝）。⑤ 打包、探针与门禁：`Makefile` 增 `LC2C_FIXTURE_DIR`/`LC2C_FIXTURE_FILES`/`USER_LC2C_STAMP`/`LC2C_CPIO_DEPS` 整树复制进 `user/lc2c`；`make_initramfs_cpio.py` 增 `LC2C_GLIBC_EXTRA_LIBS`/`LC2C_PY_STDLIB_FILES` 归档 `bin/{ls,cat,cp,mv,rm,bash}`、`usr/bin/python3.13`、`usr/lib/python3.13` 22 文件与 `lib64|lib` 7 库（双架构互斥）；init-test 新增 `lc2c_real_probe()` 与 `lc2c_loader_run()`；`qemu_boot_test.sh` 双架构 fail-closed 要求七项逐应用 PASS、汇总 PASS 且无 `[COMPAT] LC2C .*FAIL`；因 x86_64 串口整轮至 LC2C 汇总约 83.6s、DHCPv6 约 87.8s，`TIMEOUT_QEMU` 默认 60→120s（注释与宿主契约锁同步），aarch64 仍 15s 内完成。 专项门禁隔离：`lc2c_real_probe()` 后移到 `wasm_probe()`/`wasmi_probe()`/`wasi_p3_probe()` 之后（仍在 `runtime_probes` 忙等子进程 fork 之前），避免 90s 的 wasmi 专项门禁被 x86_64 TCG 上十余秒的 Python 探针拖超时；`glibc_lc2c_test.rs` 增顺序契约锁。⑥ 宿主测试：`host-tests/tests/glibc_lc2c_test.rs` 4 例（双架构 36 文件布局/ELF `PT_INTERP`/NEEDED/体积边界与 `sha256sum -c`；构建脚本与 cpio stdlib/闭包单源及 Makefile 接线；init-test 标记与双架构门禁正反计数/120s 超时锁；ramfs/page cache/uaccess/statx/1 MiB 预算内核不变量）；`kernel-functions` 新增 `statx_mode_carries_file_type_bits`、`test_root_dir_block_is_nonzero_and_read_preserves_entries` 与 `spa::tests::test_write_padded_sectors_*` 2 例；`pmm_buddy_host_test.rs` 新增 `pmm_alloc_pages_over_max_order_fails_closed`（PMM 超 buddy 最大块 fail-closed + EGFS 尾扇区写回归），宿主新增 `host-tests/tests/sched_barrier_owner_wake_test.rs` 3 例（屏障延迟投送占用者核 kick 回归锁，含负控制，来自 x86_64 e2e 就绪超时根因）。⑦ 负控制（真实 QEMU x86_64，120s 超时）：临时把 x86_64 `bin/cat` 替换为 `bin/ls` 后重跑 `./scripts/qemu_boot_test.sh x86_64`，门禁 RC=1，打印 `! [x86_64] glibc 小型用户态未全量通过: 6/7 (LC-2-c)`，串口为 `[COMPAT] LC2C CAT FAIL rc=0 out=/tmp/lc2c/input.txt` 与汇总 `[COMPAT] LC2C FAIL`，其余六项均 PASS；恢复原夹具（`sha256sum -c` 通过）并重建后复绿。⑧ 验证：`./ci/build.sh all` 6/0；`ci/audit.sh full` RC=0（145 ✓ / 0 ✗、审计腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、P-62 feature 4/4）；`make test-host` 276 binary / 1,950 passed；`make test-kernel-host` 1,660 passed；`./scripts/qemu_boot_test.sh all` 2/2（P-62 4/4）；`./scripts/x86_64_ahci_qd_boot_test.sh devmnt` PASS（带盘安装 118 文件、双启复跑）；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；文档检查全通过。边界：不追求完整发行版用户态（不含包管理器/桌面）；`bash`/`python3.13` 走显式 loader 而非直接 exec（保持 1 MiB 前缀预算）；依赖 Debian trixie 首批载荷与 7 个闭包库；只证明“能启动、完成真实任务、正常退出”的首批程序矩阵，不据此外推全部发行版二进制；initramfs 不支持 symlink，仍以同字节副本落盘。

- **`LC-2-d` glibc 多库与 loader 搜索链**
  - 描述：验证 `/etc/ld.so.cache`、默认库路径、`RPATH/RUNPATH`、`LD_LIBRARY_PATH` 与多级 `NEEDED`。
  - 方案：构造带 `libm`/`libz` 的最小 rootfs；先不放 cache，验证默认路径；再生成 cache，验证 cache 命中；内核侧不为 loader 搜索新增专门 syscall。
  - 状态：[X]
  - 详情：库搜索是用户态 loader 的职责；本条目验收的是“内核文件语义足够让 loader 完成搜索”，不是在内核里实现 `ldconfig`。
  - 详情（2026-12-17，七门槛全绿）：① 夹具与构建：新增 `scripts/fixtures/build_glibc_search.sh`，双架构共用 `scripts/fixtures/dynamic-glibc-x86_64/{glibc_search,glibc_runpath,glibc_rpath,glibc_cache,liblc2d_leaf,liblc2d_mid,liblc2d_top,liblc2d_route,liblc2d_cache}.c`，在 `dynamic-glibc-{x86_64,aarch64}` 各落盘 14 个 LC-2-d 文件：`glibc_search`（无 RPATH/RUNPATH，`NEEDED=libm.so.6/libz.so.1/liblc2d_top.so/libc.so.6`）、`glibc_runpath`（`DT_RUNPATH=/opt/lc2d/runpath`）、`glibc_rpath`（`DT_RPATH=/opt/lc2d/runpath`）、`glibc_cache`（只 `NEEDED=liblc2d_cache.so`）、真实 `libm.so.6`/`libz.so.1`、三级 NEEDED 链 `liblc2d_leaf.so`/`liblc2d_mid.so`/`liblc2d_top.so`、三份同 SONAME 的 route 副本（`201/301/401`）、cache 库（`501`）与 `ld.so.cache`。x86_64 `libm` 取 Fedora 45 glibc 2.44（1,174,800 B）、`libz` 为 zlib-ng compat 1.3.1（169,536 B）；aarch64 `libm` 取 Debian 13 glibc 2.41（591,960 B）、`libz` 为 Debian 1.3.1（133,600 B）；两目录 `SHA256SUMS` 已追加并 `sha256sum -c` 通过，`.gitignore` 增加 `liblc2d_*.so` 例外。② 搜索链语义：`glibc_search` 校验 `cos(0)==1.0`、`sqrt(9)==3.0`、`zlibVersion` 以 `'1'` 开头、`crc32("123456789")==0xCBF43926` 与三级链 `top->mid->leaf`（`121`），打印 `[COMPAT] GLIBC SEARCH DEFAULT|LIBM_Z|MULTI_NEEDED PASS`；`glibc_runpath` 默认命中 301、注入 `LD_LIBRARY_PATH=/opt/lc2d/override` 命中 401（`LD_LIBRARY_PATH PASS`）；`glibc_rpath` 默认与注入 override 均命中 301（`RPATH PASS`/`RPATH_PRECEDENCE PASS`，证明 `DT_RPATH` 优先于 env）；`glibc_cache` 仅靠 `/etc/ld.so.cache` 命中 `/opt/lc2d/cachelib/liblc2d_cache.so` 返回 501（`CACHE PASS`）。暂存 cache 只登记 cachelib 库（及 libc/loader），不登记默认路径上的 libm/libz/链库/route，避免默认与 RPATH/RUNPATH 腿靠 cache 伪装。③ 正反对照与接线：init-test 新增 `glibc_search_probe()` 与 `glibc_loader_inhibit_cache_run()`，用 loader `--inhibit-cache` 直跑 `/bin/glibc_search` 必须成功、直跑 `/bin/glibc_cache` 必须失败（`[GLIBC] SEARCH CACHE_MISSING PASS`），全过才打印 `[GLIBC] SEARCH PASS`；`Makefile` 增 14 个 `USER_*` 并接入 `GLIBC_CPIO_DEPS`，`make_initramfs_cpio.py` 归档 `/etc/ld.so.cache`、四个探针、默认路径库、`/opt/lc2d/{cachelib,runpath,override}` 并做架构互斥；`qemu_boot_test.sh` 双架构 fail-closed 要求 8 条 `[COMPAT] GLIBC SEARCH <case> PASS`、`[GLIBC] SEARCH CACHE_MISSING PASS` 与 `[GLIBC] SEARCH PASS` 同时出现，并拒绝 `[COMPAT] GLIBC SEARCH .* FAIL` 与 `[GLIBC] SEARCH FAIL`。④ 宿主测试 `host-tests/tests/glibc_search_lc2d_test.rs` 2 例：解析双架构 ELF64 校验探针 `PT_INTERP`/`NEEDED`/RPATH/RUNPATH、链库 SONAME 与 route 三副本同 SONAME、cache 魔数及只登记 cachelib、`SHA256SUMS` 与 `.gitignore`；锁定 cpio 条目、Makefile 变量计数、init 接线与双架构门禁正反标记计数。⑤ 负控制（真实 QEMU x86_64）：将 `liblc2d_cache.so` 临时替换为同 SONAME、返回值改为 201 的变体并重建镜像后，门禁 `RC=1` 并打印 `! [x86_64] glibc 多库与 loader 搜索链未通过 (LC-2-d)`，串口出现 `[COMPAT] GLIBC SEARCH CACHE FAIL: got=201` 与 `[GLIBC] SEARCH FAIL: ... cache=256 ...`；恢复原夹具（`sha256sum -c` 通过）并重建后复绿。⑥ 内核零改动：搜索逻辑全在用户态 glibc loader，内核仅沿用现有 `openat/stat/mmap/read` 文件语义，不新增 syscall。⑦ 验证：`./ci/build.sh all` 6/0；`make test-host` 272 binary / 1,932 passed；`./scripts/qemu_boot_test.sh all` 2/2（P-62 4/4）；`make test-kernel-host` 1,656 passed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`ci/audit.sh full` RC=0（145 ✓ / 0 ✗、审计腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、P-62 feature 4/4）；文档四项检查全通过。边界：只验证 glibc loader 的默认路径、cache、RPATH/RUNPATH 与 `LD_LIBRARY_PATH` 优先级，不等同于完整发行版用户态；`ld.so.cache` 为预生成夹具，不在 guest 内运行 `ldconfig`；x86_64/aarch64 动态 glibc 版本分别 2.44/2.41，不据此推断其他版本；initramfs 不支持符号链接，仍以同字节副本落盘。

### 3.4 `LC-3` 平台 ABI 深度（2026-12-22 直接落地）

> 原为触发式（仅具名消费者出现才开工）；2026-12-22 用户明确要求不再等待消费者，直接完成 `LC-3-a/b/c`。`LC-3-d`（`MM-01`）已由 R1-3 收口。

- **`LC-3-a` VDSO/hwcaps/`AT_PLATFORM`**
  - 描述：映射只读可执行的最小 vDSO 页并填充 auxv 平台能力，使 glibc/程序可读取 `AT_SYSINFO_EHDR`/`AT_HWCAP*`/`AT_PLATFORM`。
  - 方案：内核生成 4 KiB ELF64 `ET_DYN` 共享页，导出时间/CPU 符号桩（直接转发 syscall），每进程装载时映射并写 auxv。
  - 状态：[X]
  - 详情（2026-12-22）：① 新增 `privileged/mm/vdso.rs`：固定基址 `VDSO_ADDR=0x0000_7FFF_F600_0000`（`USER_MMAP_BASE` 下 16 MiB，避开向下 ASLR 后的 mmap 基址与栈/PIE/堆），首次按页向 PMM 分配并生成 ELF64 `ET_DYN`（`PT_LOAD` RX + `PT_DYNAMIC`、SysV hash、symtab/strtab、`LINUX_2.6` 版本段）。x86_64 导出 `__vdso_clock_gettime/gettimeofday/time/clock_getres/getcpu` 及无前缀别名，aarch64 无 `SYS_TIME` 故导出 4 组；桩由 `mov eax/rax`+`syscall`/`svc`+`ret` 组成，直接转发对应 Linux syscall。② 映射：`load_elf_images` 在装载主/解释器映像后调用 `vdso::map_into(cr3, &mm)`，建立 `VmaType::Vdso` VMA、登记帧引用并写入页表；失败返回 `None`，由唯一 `discard_unrun_process` 回滚入口清理。③ 能力与 auxv：`privileged/cpu/mod.rs` 新增 `platform_string()`（x86_64 `x86_64` / aarch64 `aarch64`）与 `hwcaps()`（x86_64 CPUID EDX/AT_HWCAP2；aarch64 `ID_AA64PFR0_EL1`/`ID_AA64ISAR0_EL1`/`ID_AA64ISAR1_EL1` 映射 FP/ASIMD/AES/PMULL/SHA1/SHA2/CRC32/ATOMICS/SHA512/SHA3/SM3/SM4/ASIMDDP/ASIMDFHM/JSCVT/FCMA/LRCPC 等真实位）；`user_proc.rs` auxv 扩为 21 项，加入 `AT_PLATFORM=15`、`AT_HWCAP=16`、`AT_HWCAP2=26`、`AT_RSEQ_FEATURE_SIZE=27=33`、`AT_RSEQ_ALIGN=28=32`、`AT_SYSINFO_EHDR=33=vdso_address()`，并写平台字符串到初始栈。④ e2e：`glibc_clone3` 夹具新增 LC-3-a 腿，`getauxval` 断言平台串、hwcap 非零、`AT_SYSINFO_EHDR` 指向可读 ELF64 且 `e_machine` 与架构一致，打印 `[LC3] AUXV ... PASS`；`qemu_boot_test.sh` 双架构 fail-closed 要求出现且拒绝 FAIL。夹具哈希双架构更新并 `sha256sum -c` 通过；双架构 e2e 读数 `platform` 分别为 `x86_64`/`aarch64`，`hwcap=2`/`0xbef1fb`、`hwcap2=0`、`vdso=0x7ffff6000000` 且 ELF `e_machine` 校验通过。边界：vDSO 固定地址（不含 ASLR），页表只置 `PRESENT|USER`（只读、未置 `NX` 即可执行）；`vmm_map_page_in_table` 既有 void 失败语义未改，极端页表 OOM 下由后续取指失败暴露，不引入伪装成功路径。

- **`LC-3-b` clone3 高级字段**
  - 描述：落地 `set_tid`/`set_tid_size` 与 `CLONE_INTO_CGROUP` 的 `cgroup` 字段校验和进程创建接线。
  - 方案：支持 Edgine 根 PID namespace；`cgroup` 按 Linux 语义从 cgroupfs 目录 fd 解析 cgroup id，`set_tid_size` 只能 0/1，请求 PID 精确占用并在失败路径归还。
  - 状态：[X]
  - 详情（2026-12-22）：① `functions/proc/clone.rs` 新增公开 `CloneExtras { requested_pid, cgroup_id }` 与 `clone3_syscall(...)`；legacy `clone_syscall` 委托共享 `clone_with_extras` 默认参数，原安全组合校验（`CLONE_THREAD⇒CLONE_VM⇒CLONE_SIGHAND`、`CLONE_FILES`/`CLONE_FS` 简化口径、8 字节栈对齐、`exit_signal<=64`）保持不变。② `functions/syscall/dispatch/proc.rs`：`read_clone3_args` 读取 set_tid/set_tid_size/cgroup；`clone3_requested_pid` 规定 `set_tid_size=0` 忽略 `set_tid`，`>1` 或 `set_tid=0` 配 size>0 返回 `EINVAL`，读 `i32 pid_t` 非正或 >=`MAX_PROCESSES=256` 返回 `EINVAL`；`clone3_target_cgroup` 规定未置 `CLONE_INTO_CGROUP` 却传非零 cgroup 返回 `EINVAL`；置标志时按 fd 表解析：无效/关闭 fd 或非 cgroupfs 目录返回 `EBADF`，已打开普通文件返回 `ENOTDIR`，目录对应 cgroup 已删除返回 `ENOENT`，成功返回 cgroup id。完整 `SYS_CLONE3` 逻辑抽为 `dispatch_clone3`，复用 pidfd 校验/CLOEXEC 与栈换算。③ privileged：`ProcessTable::allocate_pid_at(pid)` 精确占用 PID；`sys_fork_with_exit_signal_ex` 按 requested_pid 分配、入表前迁移 cgroup 并写 `child.cgroup_id`，失败路径撤销 cgroup 成员并归还 PID；aarch64 保留 EL1 视图 fail-closed 回滚；`proc_ops.rs` 抽取 `alloc_fork_child_pid`/`init_fork_child_context`/`attach_fork_child_cgroup`/`detach_child_cgroup` 控制行数。④ cgroupfs 真接入 VFS：`privileged/proc/cgroup.rs` 增加 `create_named_child`/`child_by_name`/`children_snapshot` 及合法命名/重名校验；`functions/fs/cgroupfs.rs` 重写为 `FileSystem` 后端，目录树映射 `CgroupSubsystem`，目录节点 id 携带 cgroup id，`Inode::cgroup_id()` 供 clone3 解析；mkdir/rmdir 要求系统管理员权限，只暴露目录（不伪造 `cgroup.procs` 等未实现控制文件）；`FsType::CgroupFs` 注册进 VFS 并将 `FS_REGISTRY_MAX_ENTRIES` 扩到 12。⑤ 夹具 `glibc_clone3`：`set_tid` 请求 PID 200 并验证子进程返回 200；`set_tid_size=2` 期望 `EINVAL`；挂载 cgroupfs 后 mkdir 目录、open 目录 fd、以该 fd 传 `CLONE_INTO_CGROUP` 创建并等待子进程，另覆盖普通文件 fd `ENOTDIR`、关闭 fd `EBADF`、打开后 rmdir 的目录 `ENOENT` 与未置标志带非零 cgroup `EINVAL`；双架构重编并更新哈希。⑥ 语义边界：cgroupfs 当前仅提供目录层级（无控制接口文件、全 uid 0 基线下 root 0755）；`CAP_CHECKPOINT_RESTORE` 权限检查因现版 SGEG 已冻结待重写而暂缓，留待 SGEG v2 权限模型对接。SGEG v2 对接约定（已裁定，见 [sgeg-design.md](../design/sgeg-design.md)）：核心不固化 Linux 位号，由 Linux ABI 适配层识别能力并映射为语义权限；`CAP_CHECKPOINT_RESTORE` 与 `CAP_SYS_ADMIN` 任一满足即放行，检查落在 `clone3` 的 `set_tid` 路径，失败返回 `EPERM`。验证见 `scripts/qemu_boot_test.sh` 双架构 `[CLONE3] ... PASS`/无 `FAIL` fail-closed 断言。

- **`LC-3-c` 扩展 rseq**
  - 描述：将 rseq 用户区从 32B legacy 扩到 33B feature 布局，写回 `node_id` 与 `mm_cid`。
  - 方案：注册长度仍接受 32..=4096 且要求 32 字节对齐；`len>=28` 时写扩展字段，刷新路径同步更新；`mm_cid` 为 per-mm 并发小整数 ID。
  - 状态：[X]
  - 详情（2026-12-22）：① `privileged/proc/rseq.rs` 声明 `RSEQ_FEATURE_SIZE=33`、`RSEQ_ALIGN=32`、`RSEQ_NODE_ID_OFFSET=20`、`RSEQ_MM_CID_OFFSET=24`、`RSEQ_EXT_FIELDS_END=28`；注册仍要求 `RSEQ_ORIG_SIZE..=RSEQ_MAX_SIZE`（32..=4096）且指针 32 字节对齐，`write_runtime_state` 先写 CPU 对再按长度写 `node_id`（`numa_topology().cpu_to_node(cpu)`）与 `mm_cid`；信号/中断返回刷新同样更新扩展字段，注销写回未初始化 CPU 并清 `rseq_cs`。② per-mm `mm_cid`：`MmStruct` 增加 256 槽位原子位图（`MM_CID_SLOTS=256`，1..=256，0 表示未分配），`alloc_mm_cid`/`release_mm_cid` 无锁 CAS/清位；`Process` 持有本任务 `mm_cid`，`fork/clone` 继承同一 `MmStruct` 时分配新编号，`exec` 在进程表锁内清旧 cid → 换 mm → 分配新 cid，临时装载进程清 mm 前释放，`Drop` 在 `mm_release` 前释放；rseq 注册/刷新读取 `Process.mm_cid`，不再用线程 PID 充当。③ `user_proc.rs` auxv 增 `AT_RSEQ_FEATURE_SIZE=27`（33）与 `AT_RSEQ_ALIGN=28`（32）。④ 用户态探针：`userlib::sys::{Rseq, rseq}` 封装 32 字节对齐 64B 探针区；init-test `lc3_rseq_probe()` 注册 `len=33` 后断言 `cpu_id!=u32::MAX`、`node_id!=u32::MAX`、`mm_cid` 非 0/`u32::MAX`，再 fork 共享同一 mm 的子进程注册并返回其 cid，断言子 cid 非 0/`u32::MAX` 且与父 cid 不同，最后以 `flags=1` 注销；打印 `[COMPAT] LC3 RSEQ PASS`，`qemu_boot_test.sh` 双架构 fail-closed 要求且拒绝 FAIL。⑤ 兼容性：legacy 32B 注册仍成功且不要求扩展字段可写；`RSEQ_FEATURE_SIZE` 仅通过 auxv 通告，既有 32B 布局不变。

- **验证（2026-12-22）**：七门槛全绿 —— `./ci/build.sh all` 6/6 通过；`make test-host` 2028 passed / 0 failed；`make test-kernel-host` 1695 passed / 0 failed（12 + 891 + 792）；`./ci/audit.sh full` exit 0（双架构 check + clippy pedantic + rustfmt + 核心审计 + QEMU/VT/lockdep 等，未执行腿 0）；`make -f Makefile.ci ci-rustdoc` 双架构通过；`./scripts/qemu_boot_test.sh all` 2/2 通过、P-62 4/4，双架构日志含 `[LC3] AUXV ... PASS`、`[CLONE3] cgroup PASS`、`[COMPAT] LC3 RSEQ PASS`。夹具 `sha256sum -c` 双架构通过；`scripts/lock_order_static.baseline.json` 登记 cgroupfs 重写后 `cgroup.rs::groups` 5→6、`cgroup.rs::name` 2 处、移除旧 `cgroupfs.rs::fs`；`scripts/mm_swap_points.json` 登记 `inherit_mm_from` 分配失败回滚使 `process.rs` release 1→2。UEFI 腿实测 guest 约 147s 才到 `[SCHED] SNAP END`（LC-2-c Python 加入后原 120s 默认预算已无余量），`scripts/uefi_boot_test.sh` 默认等待上限调至 240s，判据未改。

- **`LC-3-d` `MM-01` 匿名共享内存**
  - 描述：匿名 `MAP_SHARED` 在 0.1 前曾于 VMA 构造前显式 `ENOTSUP`；R1-3 已按真实程序矩阵触发并转实装。
  - 方案：在程序矩阵中记录匿名共享映射命中；触发后按 `MM-01` 启动共享内存对象、COW/写回与生命周期语义；未触发时保持 fail-closed。
  - 状态：[X]
  - 详情：`MM-01` 功能、QEMU 父子 e2e 与退出帧计数已由 R1-3 收口，登记见 `docs/plan/unimplemented-unwired-register.md`；本条目只负责触发与启动，不重复登记。

## 4. 验收矩阵

| ID | 场景 | 通过判据 |
|---|---|---|
| `LC-0-1` | `poll` 无事件正超时 | 返回 0，耗时落在超时窗口内；不早退、不忙轮询 |
| `LC-0-2` | `poll` 无限等待 + 延迟事件 | 事件到达后唤醒并返回就绪数；不因超时路径提前返回 |
| `LC-0-3` | `ppoll` 信号中断 | 返回 `EINTR`，旧信号掩码恢复，进程可继续运行 |
| `LC-0-4` | `epoll_wait` 正超时/事件先到 | 超时返回 0 或事件返回就绪数，二者时序可区分 |
| `LC-0-5` | `select` fd_set 边界 | `nfds` 跨 64 位边界仍正确；空集合纯超时正确 |
| `LC-0-6` | `pselect6` 掩码 | 等待期间掩码生效，返回后恢复；`ENOSYS` 消失 |
| `LC-1-1` | musl pthread | create/join/TLS/mutex/detach 全通过，双架构 `[COMPAT]` 标记 |
| `LC-1-2` | musl dlopen | 单级 `.so` 装载、`dlsym`、缺失符号、`dlclose` 调用与重装载全通过（musl `dlclose` 实测为 no-op） |
| `LC-1-3` | Alpine applet 组 | 七类 applet + 一个独立动态程序全部完成真实任务 |
| `LC-1-4` | musl 多库链 | 一级/二级 `NEEDED` 解析成功；`LD_LIBRARY_PATH` 覆盖生效 |
| `LC-2-1` | 静态 glibc | 不经过 loader 的 TLS/brk/stdio/getrandom 路径通过 |
| `LC-2-2` | glibc dlopen 广度 | `RTLD_GLOBAL`、构造/析构、TLS 卸载、缺失依赖逐项通过 |
| `LC-2-3` | glibc 小型用户态 | coreutils 子集、bash 脚本、python3 `-c` 首批任务完成 |
| `LC-2-4` | glibc 多库/cache | 默认路径、`ld.so.cache`、`RPATH/RUNPATH` 至少两条路径命中 |
| `LC-3-1` | 深度触发表 | 每个拟实装特性都有具名消费者、失败证据与回退行为 |

## 5. 依赖与批次

- **批次 0：`LC-0`**
  - 先做 `LC-0-a`/`LC-0-b`/`LC-0-c`，再接 `LC-0-d`。事件等待面是两条应用线的共同前置；不先绿，后续失败容易误判成线程或 loader 问题。
- **批次 1：`LC-1`**
  - `LC-1-a`/`LC-1-b` 可与 `LC-0` 后半段并行开发，但必须在 `LC-0-d` 绿后才允许转 `[X]`；`LC-1-c`/`LC-1-d` 依赖前两项的 pthread/dlopen 基础。
- **批次 2：`LC-2`**
  - 建议顺序：`LC-2-a` 静态 glibc → `LC-2-b` dlopen 广度 → `LC-2-d` 多库/cache → `LC-2-c` 小型用户态。静态腿先隔离 loader，多库腿再引入搜索链，最后上真实程序。
- **批次 3：`LC-3`**
  - 只在 `LC-1`/`LC-2` 程序矩阵产出触发证据后启动；未触发的条目保持 `[]`，不阻塞前两批收口。
- **关联工程：OH standard 用户态**
  - binder/netlink/uevent、OH init/samgr 不列入本册施工；它们是独立工程，本册只提供其所需的 Linux ABI 底座。

## 6. 非目标

- 不自研 linker/libc，不恢复 `elfld` 改写链；`PT_INTERP` 保持真实路径。
- 不把“能跑完整 GNU 发行版”作为本册出口；`LC-2` 只到小型用户态，不承诺包管理器/桌面。
- 不把完整 glibc testsuite 作为首批门槛；先用外部程序和定向探针收敛，测试套件按需引入。
- 不在没有真实消费者时实现 VDSO、clone3 `set_tid/cgroup`、扩展 rseq、匿名共享内存。
- 不为单个应用加内核特判；所有程序走同一套 syscall/ABI 路径。
- 不修改 `docs/report/` 的既有验收正文；新证据写新报告。

## 7. 风险与回退

- **`LC-0` 触及调度/等待队列**：定时阻塞、唤醒与锁序是高风险面；必须补锁序审计与双架构超时 e2e，失败时回退到现有“立即返回”行为并保留 `[ ]`，不得假绿。
- **`LC-1` dlopen 暴露 mm/VFS 旧账**：动态装载会放大 `mmap/mprotect/munmap` 与文件映射边界；匿名 `MAP_SHARED` 仍保持 `ENOTSUP`，不因 dlopen 失败而顺手开 shmem。
- **`LC-2` glibc 版本漂移**：x86_64 2.44 与 aarch64 2.41 不同版；夹具必须记录来源、版本、大小与 `SHA256SUMS`，不以“同发行版”口头代替。
- **`LC-3` 投机实装**：没有触发证据就开工，容易造出无载荷兼容层；触发表为空时条目保持 `[]`，这是正确状态，不是进度落后。
- **initramfs 体积**：Alpine/Debian rootfs 可能超过现有 initramfs 预算；超限时改用磁盘 root 或分卷，不把大 rootfs 硬塞进 cpio。
- **“hello 通过”误判**：所有新条目必须以真实程序/真实任务为出口；hello 只用于定位单点，不计入应用面。

## 8. 文档与台账

- 本册是 `LC-*` 条目的唯一状态源；施工后在对应条目回填 `[X]` 与报告路径，不把状态散落到报告正文。
- 新验收报告放 `docs/report/`，文件名 kebab-case、不带日期；报告正文只读，勘误另写新报告或在计划中登记。
- 新增未实现 syscall/能力时，同步 `docs/plan/unimplemented-unwired-register.md`；`MM-01` 不重复登记。
- `docs/plan/progress-active-tasks.md` 的活跃任务总表在首批施工提交时补本册一行；该表已有口径漂移，本册建册不触发整表重算。
- 所有条目先 x86_64、后 aarch64；aarch64 未复跑前不得写“双架构通过”。

## 9. 隐性缺陷追查补记

- **`LC-0-d` aarch64 `eintr-poll` 偶发 `rc=0 ms=0`（IRQ 嵌套深度泄漏，已根治）**
  - 现象：`LC-2-d` 收口期 `audit.sh full` 首次运行中，aarch64 `LC-0-d` 偶发 `[COMPAT] FAIL: eintr-poll rc=0 ms=0`（另一次为 `rc=0 ms=1`），复跑全绿；LC-2-d 自身双架构均通过。探针期望 300ms `poll` 被信号打断返回 `-EINTR`，而 `rc=0 ms=0` 说明 `poll` 在 `wait_until` 的守卫分支直接返回了 0 个就绪 fd（早先 30ms 后发信号的竞态只能产生 `rc=0 ms≈300` 或 `rc=-4 ms≈0`，解释不了该读数）。
  - 取证：临时在 `wait_core::wait_until` 的 `timeout_ms == 300` 早退路径打印原因，aarch64 e2e 第二轮复现 `[WAITDBG] early-guard pid=5 irq=true cur=Some(5)` 与 `[COMPAT] FAIL: eintr-poll rc=0 ms=2`；证实是 `in_irq_context()` 误判为真。
  - 根因：aarch64 `irq_handler`/`irq_handler_el0` 在 `irq_enter()` 之后调用 `handle_irq`，其出口 `run_pending_resched()` 可能在 `irq_exit()` 之前执行任务切换，原任务挂起的 `irq_exit` 使 per-CPU `IRQ_DEPTH` 保持 > 0；后续任务进入 `svc_handler` 时未像 x86_64 `syscall_dispatch_from_frame` 的 CPL3 入口那样调用 `irq_reset_process_context()` 归零，于是 `poll` 在 `wait_until` 的 `in_irq_context()` 守卫处把用户进程误判为中断上下文并立即返回 `Ok(0)`。
  - 初次边界处置（已由根治取代）：在 aarch64 `svc_handler` 入口加入 `irq_reset_process_context()`（与 x86_64 CPL3 入口同义），仅归零泄漏的嵌套深度、不改变等待语义；随后用户要求根治。
  - 根治（当前实现）：
    - 调度点移出 IRQ 嵌套：aarch64 `irq_handler_el0`/`irq_handler` 与 x86_64 `idt::irq_handler` 统一为 `irq_enter() → handle_irq()/manager.handle_irq() → irq_exit() → run_pending_resched()`；aarch64 `handle_irq`/`handle_irq_inner` 与 x86_64 `IdtManager::handle_irq` 不再内嵌任何 `run_pending_resched()`。任务切换因而只发生在 `IRQ_DEPTH == 0`，不会再挂起原任务的 `irq_exit`。
    - 嵌套延迟消费：`run_pending_resched()` 入口增加 `in_irq_context()` 守卫；`do_softirq()` 开中断期间的内层 IRQ 退出时只保留 `need_reschedule` 标志，不消费、不切换，最外层 IRQ 包装在 `irq_exit()` 后无条件调用并消费。x86_64 `handle_exception` 的 IRQ 向量分支不经 `irq_handler` 包装，保留显式 `run_pending_resched()` 调用（嵌套时同样由守卫延后）。
    - 移除症状兜底：删除 `lockdep::irq_reset_process_context()` 及其全部 6 处调用（aarch64 `svc_handler`、x86_64 CPL3 syscall 入口、`process_block_finish` 后、AHCI 诊断 feature 3 处），不再静默掩盖泄漏或下溢。
    - 第二条同根路径（信号收尾延后）：第一轮根治后 x86_64 VT QEMU 出现约 3/17 的随机挂死（`[JS]` 的 `kill(SIGKILL)` 后双核 idle、父进程阻塞于 `wait4`），定位为 `do_signal_deliver()` 处理 `SIG_DFL Stop`（循环调度至 `SIGCONT`）或致命信号（Core+`terminate_from_fatal_signal`）时从 IRQ 出口内切任务，同样在 IRQ 嵌套内卸下 `IRQ_DEPTH` 并导致后续调度/唤醒丢失。修复：`do_signal_deliver()` 不再内联任何调度/退出，默认动作只落状态并给出待落定动作；动作编码存入 per-CPU `SIGNAL_POST_PENDING` 槽位，`do_signal_deliver()` 对外只返回 `bool` 热路径标志；冷路径 `#[cold] #[inline(never)] finish_signal_post(frame_addr)` 在系统调用出口（深度 0）或 IRQ 入口包装完成 `irq_exit()` 之后消费，停止等待/致命退出（含 Core dump，帧地址仅冷路径附带）在该处执行。aarch64 `svc_handler` 与 EL0/EL1 IRQ 包装、x86_64 syscall 出口、`idt::irq_handler`、`IdtManager::handle_irq` 的 MSI/legacy 分支与 `handle_exception` IRQ 分支全部按此接线，任务切换不再携带未配对的 `IRQ_DEPTH`。
    - 热路径性能收口：信号收尾初版因每个 syscall/IRQ 出口构造并传递复合返回值导致 x86_64 启动约 15% 回退并踩到 60s QEMU boot 门限；改为 bool 标志 + per-CPU 冷槽位后，手动短时 QEMU 测点 `[PROCFS]/[SIG]/[DYN] PASS` 为 3.21 / 4.70 / 6.03-6.06s，对照基线 3.09 / 4.52 / 5.78s（约 +4.5%，初版信号收尾为 6.67s 约 +15%），`./scripts/qemu_boot_test.sh x86_64` 60s 门限恢复通过。
  - 回归与负控制：删除旧 `aarch64_svc_irq_context_test.rs`，新增 `host-tests/tests/irq_resched_outside_irq_context_test.rs`（双架构 IRQ 包装次序、`handle_irq` 内无重调度、x86_64 异常路径显式退出点、`run_pending_resched` 嵌套守卫、源码无 reset 兜底残留，以及信号投递不得在 IRQ 上下文内调度/终止且包装在 `irq_exit()` 后调用 `finish_signal_post` 的源码锁）；同步更新 `a10_signal_delivery_test.rs` 适配重调度外移与 `do_signal_deliver -> bool` 返回。首轮负控制 ① 临时把 aarch64 `run_pending_resched()` 移回 `irq_exit()` 前 → `aarch64_irq_wrappers_reschedule_after_irq_exit` FAILED；负控制 ② 临时删去 `run_pending_resched` 的 `in_irq_context()` 守卫 → `run_pending_resched_defers_when_nested_in_irq_context` FAILED；第二轮负控制临时在 `do_signal_deliver` 内加入 `Scheduler::schedule()` → `signal_delivery_never_schedules_inside_irq_context` FAILED；均按备份复原。
  - 后续补记（x86_64 探针竞态）：x86_64 QEMU 连续出现 `eintr-poll rc=0 ms≈300`；日志显示子进程 30ms 信号早于父进程进入 `poll`，属探针竞态而非内核缺陷。子进程延迟改为 150ms（仍在 5–400ms 判窗内），并同步 `scripts/qemu_boot_test.sh` 的 `E2E_READY_TIMEOUT` 默认值 120s→180s（慢宿主全量 init 探针约 110s）。
  - 门槛读数：`./ci/build.sh all` RC=0（6/0）；`make test-host` RC=0；`make test-kernel-host` 782 passed / 0 failed；`./scripts/qemu_boot_test.sh all` RC=0（双架构 2/2、P-62 feature 4/4）；`./scripts/qemu_vt_test.sh` 连跑 8/8 通过（信号收尾结构优化版）；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`bash ci/audit.sh full` RC=0（145 ✓ / 0 ✗、审计腿 19/19、P-49 11/11、未执行 0、QEMU 2/2、P-62 feature 4/4）。

## 10. 基础 POSIX/Linux syscall 缺口补齐（2026-12-21）

- **已补齐入口与实现**
  - 文件系统：`statfs/fstatfs`（ramfs/tmpfs/ext2/exfat/egfs 均给出 `fs_statfs` 统计；`VfsStatFs` 统一骨架）、`fchdir`（打开时记录视图路径快照，句柄重开无快照返回 `ENOTSUP`）、`mknod/mknodat`（仅支持普通文件与 FIFO 标记节点；设备节点/Socket 返回 `ENOTSUP`，`mknodat` 非 `AT_FDCWD` 相对路径返回 `ENOTSUP`）。
  - xattr：在原有路径 syscall 上补齐 `lsetxattr/lgetxattr/llistxattr/lremovexattr` 与 `fsetxattr/fgetxattr/flistxattr/fremovexattr` 入口。边界：VFS 不解析末级符号链接，`l*` 与路径版本同义；`f*` 依赖打开路径快照，unlink 后仍打开的文件不保证生效。
  - 凭据与附加组：`getgroups/setgroups`（`setgroups` 需 euid=0，上限 65536）、`getresuid/setresuid/getresgid/setresgid`（未设置项以 `u32::MAX` 表示保持；非特权只能切换到当前 real/effective/saved 集合内）。
  - 信号等待与排队：`pause`、`rt_sigsuspend`、`rt_sigpending`、`rt_sigtimedwait`、`rt_sigqueueinfo`、`rt_tgsigqueueinfo`；统一修正 pending 位图为 Linux 标准 `1 << (sig-1)` 位序。边界：信号处理器第三参数 siginfo 仍未传递；排队 siginfo 仅保存最近原始载荷供 `rt_sigtimedwait` 消费，未实现完整每 RT 信号 FIFO 队列。
  - `prctl`：补齐 `PR_SET/GET_PDEATHSIG`、`PR_SET/GET_DUMPABLE`、`PR_SET/GET_CHILD_SUBREAPER`、`PR_SET/GET_TIMERSLACK`、`PR_GET_TID_ADDRESS`。父线程组退出时按组投递 `PDEATHSIG`，孤儿重挂到最近存活的 subreaper 祖先（无则 pid 1）；`PR_GET_TID_ADDRESS` 返回当前 `clear_child_tid` 槽位保存的地址值（简化，见源码 `SIMPLIFIED:`）。
- **完整化收口（同日）**
  - `mknod/mknodat`：`VfsFileType`/`VfsStat` 增加块设备、Socket 与 `rdev`；`mknod` 支持常规文件、FIFO、字符/块设备、Socket 类型与 `umask` 权限裁剪，`st_rdev`/statx 的 major/minor 全链落盘并修正 icache 命中丢失 `rdev`；`mknodat` 的非 `AT_FDCWD` 目录 fd 走相对路径解析。RamFS/TmpFS 持久化 `rdev` 与全部节点类型；EXT2/exFAT/EGFS 等后端仍显式返回 `ENOTSUP`（不伪装支持）。
  - xattr：EGFS 增加对象号入口与 inode 级 xattr 操作，修复 unlink 后 `f*` 失效；符号链接按分量解析（上限 40 层，超限 `ELOOP`），`l*` 不跟随末级、普通与 `f*` 跟随；支持 `buf_len == 0` 长度查询、缓冲不足 `ERANGE`、缺失 `ENODATA`，以及 `XATTR_CREATE`/`XATTR_REPLACE` flags 校验；修复 EGFS symlink 路径/目标写入与 `readlink` 读取。
  - 信号：处理器入口按 `sigaction` 32 字节 ABI 传 `siginfo_t*`/`ucontext_t*`（双架构布局），支持 `SA_SIGINFO`/`SA_ONSTACK`/`SA_RESTART`/`SA_NODEFER`/`SA_RESETHAND`/`SA_NOCLDSTOP` 与 `sa_mask`；标准信号保留最早负载，实时信号每信号 FIFO 排队（上限 256，满返回 `EAGAIN`）；`rt_sigaction` 校验 `sigsetsize == 8` 并拒绝不可捕获信号改写；用户库补 `rt_sigaction_full`/`rt_sigprocmask`/`sigaltstack` 包装。
  - `dumpable`：`dumpable=0` 跳过 core 采集且关闭同主体 `/proc/<pid>` 访问，`execve` 重置 `dumpable=1`；`coredump_allowed()` 同步纳入 dumpable 判据。
  - 验证：新增 `host-tests/tests/syscall_boundaries_complete_test.rs`（mknod 全类型/`rdev`/umask/dirfd、xattr `l*`/`f*`/flags/FD 身份）与 `host-tests/tests/signal_dumpable_complete_test.rs`（siginfo/ucontext/SA flags/掩码恢复/替代栈/RT FIFO/dumpable 门控），均已通过。
  - 门槛读数（终态）：`./ci/build.sh all` 6/0；`bash ci/audit.sh full` EXIT=0（clippy/fmt、Lockbud 4/4、QEMU 双架构 2/2、P-62 feature 4/4、VT 与线程压测均通过）；`make test-host` 全绿；`make test-kernel-host` 12 + 888 + 789 passed / 0 failed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0。
- **编号冲突修正**：x86_64 原生表删除原与 Linux 原生号冲突的 `SYS_NICE(34)`、`SYS_TCGETPGRP(130)`、`SYS_TCSETPGRP(133)` 伪项（对应 Linux 号现为 `pause`、`rt_sigsuspend`、`mknod`）；`nice` 与终端前台进程组分别经 `getpriority/setpriority` 与 `TIOCGPGRP/TIOCSPGRP` 提供。
- **验证**：新增 `host-tests/tests/syscall_followup_host_test.rs` 锁定双架构编号、dispatch 接线、prctl/调度器与 statfs/信号等待族形状；同步更新 K-04/K-06 与信号位序相关宿主锁。
