# Process / Namespace / Seccomp 状态所有权矩阵

## 结论

D 类不做整包搬迁。Process 的绝大多数字段直接参与上下文切换、地址空间切换、信号投递、退出回收或每 syscall 咽喉检查；这些字段一旦离开 TCB，privileged 就必须反向依赖 functions，违反单向数据流。Namespace 与 Seccomp 则已经在“机制状态 / syscall 策略”层面切开：

- `NamespaceSet` 与七类 namespace 实例留在 `privileged::proc::namespace`；`unshare` / `setns` 的参数解析、权限判定与 errno 映射已在 `functions::proc::namespace`。
- `SeccompState` 与过滤器求值留在 `privileged::proc::seccomp`，因为 `privileged::syscall::dispatch` 在每个 syscall 前调用 `seccomp_check`；`seccomp` / `prctl` 的 syscall 策略入口已在 `functions::proc::seccomp`。

2026-12-11 用户裁定：原 11 组 `DEFER` 不再作为待迁移项；按稳态归属改判为 `SPLIT`（状态留 privileged、策略入口在 functions），共享 ABI 不启动，逐字段迁移不进入 0.1。

本轮矩阵的判决以“能否在不引入 privileged → functions 反向依赖的前提下接口化”为准，不以“是不是纯数据”单独判。纯数据但被每 syscall 路径同步消费的字段，只有存在稳定 safe 句柄或启动期注册回调时才可迁。

## 判据

- **Q1**：需要 unsafe 吗？需要 → privileged。
- **Q1' 服务对象**：不需要 unsafe 时，看它服务的是机制不变量，还是可替换策略。
- **Q2-Q3**：是否涉及硬件/MMU/中断/上下文切换；是否是领域状态而非通用策略。
- **D 类附加条件**：字段的消费者是否在 context switch、syscall 咽喉、信号投递、exit/reap 四条路径上；是否存在不经过 `Process` 的稳定句柄；迁移后锁序是否仍成立。

## 矩阵 A：Process 顶层字段（71 个）

`src/kernel/privileged/proc/process.rs`，1482 行。下表按语义组覆盖全部 71 个 `pub` 字段；“覆盖字段”列逐名列出，组内判决相同。

| 组 | 覆盖字段 | 类型 / 锁 | 主要消费者 | 生命周期与失败路径 | 当前 | 建议 | 判决 |
|---|---|---|---|---|---|---|---|
| 身份 | `pid`, `pwm` | `ProcessId` / `AtomicU64` | 进程表、所有 syscall、SGEG | 进程表插入时定 `pid`；`pwm` 由 SGEG 初始化/改写，0 表示未初始化 | privileged | privileged | `KEEP-MECH` |
| 生命周期 | `state`, `flags`, `ref_count`, `pending_free`, `exiting` | `AtomicU32` / `AtomicBool` | 调度器、`exit`、`wait4`、`reap_off_cpu` | 状态机非法转换返回错误；引用计数归零才释放；`exiting` 自引用防 exit/reap 竞态 | privileged | privileged | `KEEP-MECH` |
| 调度参数 | `priority`, `sched_policy`, `rt_priority`, `nice` | `AtomicU32` | `sched_*` syscall、EEVDF、tick | 参数在 syscall 侧校验；调度器每 tick / 每次 pick 读取；非法值不得进入运行队列 | privileged | privileged | `KEEP-MECH` |
| 标识与线程组 | `name`, `thread_group` | `Mutex<String>` / `Arc<ThreadGroup>` | procfs、`wait4`、信号、`getpid/getppid` | `name` 可在运行时改写；`thread_group` 共享身份，组内存随最后一个 TCB 释放 | privileged | privileged | `KEEP-MECH` |
| CPU 上下文 | `context`, `cr3`, `kernel_stack`, `kstack_pages`, `user_stack`, `tls_base` | `Mutex<ProcessContext>` / 原子量 | `switch.asm`、`iretq`、`arch_prctl` | `context` 由汇编按固定偏移读写；`cr3` 切表；内核栈按 `kstack_pages` 释放；非法栈顶直接跳过 canary 写入 | privileged | privileged | `KEEP-MECH` |
| 地址空间 | `mm` | `AtomicPtr<MmStruct>` | 缺页、`fork/clone`、`exec`、`exit` | `fork` 继承加引用；`exec` 换表；最后持有者走 `mm_release`；空指针表示未挂载 | privileged | privileged | `KEEP-MECH` |
| 退出账 | `exit_code`, `exit_signal` | `AtomicU32` | `exit`、`wait4`、线程组收割 | 首次置位生效；仅组最后成员投递 `exit_signal` | privileged | privileged | `KEEP-MECH` |
| CPU 记账 | `cpu_time`, `user_time`, `sys_time`, `tick_count` | `AtomicU64` | tick、`times()`、`schedstat` | 每 tick 累加；进程退出后仍可被父进程读取 | privileged | privileged | `KEEP-MECH` |
| 阻塞 | `block_reason`, `sleep_until` | `AtomicU32` / `AtomicU64` | 调度器 `block` / `wake`、timer | `Blocked` 状态才解释 `block_reason`；`sleep_until` 到期由 tick 扫描清零 | privileged | privileged | `KEEP-MECH` |
| EEVDF 账 | `eevdf_vruntime`, `eevdf_weight`, `eevdf_sum_exec_runtime` | `AtomicU64` | `EevdfRunQueue::pick/place`、tick | 与运行队列共用时基；权重由 `nice` 派生；账目漂移会破坏 IC1 | privileged | privileged | `KEEP-MECH` |
| 运行队列归属 | `eevdf_on_rq`, `eevdf_rq_cpu`, `eevdf_on_cpu`, `eevdf_placed_once` | `AtomicBool` / `AtomicU32` | 调度器入树/出树、跨核偷取、`reap_off_cpu` | 四者共同维护“在不在账 / 占不占核 / 是否曾入队”；错误清位会导致双核共用内核栈 | privileged | privileged | `KEEP-MECH` |
| EEVDF 切片 | `eevdf_vdeadline`, `eevdf_slice_real`, `eevdf_slice_virt`, `eevdf_slice_left`, `eevdf_requested_slice`, `eevdf_wake_ns` | `AtomicU64` | `pick_eevdf`、`plan_placement`、tick | 建账/ requeue 时写入；`eevdf_wake_ns` 只作观测，不参与决策 | privileged | privileged | `KEEP-MECH` |
| 截止时间调度 | `dl_runtime`, `dl_deadline`, `dl_period`, `dl_abs`, `dl_remaining` | `AtomicU64` | `SCHED_DEADLINE` 入队/出队、tick | 激活周期按绝对截止时刻推进；剩余预算耗尽触发出队 | privileged | privileged | `KEEP-MECH` |
| CPU 亲和性 | `cpuset_allowed` | `AtomicU64` | `select_cpu`、跨核迁移 | 默认全 1；`sched_setaffinity` 改写；调度器不得选未置位 CPU | privileged | privileged | `KEEP-MECH` |
| fd 表 | `fd_table` | `Arc<FdTable>` | VFS、所有 fd syscall | `CLONE_FILES` 共享；最后一个引用释放表 | privileged | privileged | `KEEP-MECH` |
| FS 上下文 | `fs_context` | `Arc<FsContext>` | VFS、`chdir/chroot/umask` | `CLONE_FS` 共享；fork 非共享时深拷贝；exec 保留 | privileged | privileged | `KEEP-MECH` |
| 信号待决/屏蔽 | `pending_signals`, `blocked_mask` | `AtomicU64` | 信号投递、`sigprocmask` | 位图原子置位/清除；信号投递在返回用户态前消费 | privileged | privileged | `KEEP-MECH` |
| 信号动作 | `sigaction_table` | `Arc<Mutex<[u64; 64]>>` | 信号投递、`sigaction` | `CLONE_SIGHAND` 共享；存用户 handler 地址，投递时构造帧 | privileged | privileged | `KEEP-MECH` |
| 信号栈 | `sigaltstack_addr`, `sigaltstack_size`, `sigaltstack_flags` | `AtomicU64` / `AtomicU32` | 信号投递、`sigaltstack` | 投递时判断 `SS_ONSTACK`/`SS_DISABLE`；exec 清零 | privileged | privileged | `KEEP-MECH` |
| 资源限制 | `rlimit_table` | `Mutex<RlimitTable>` | `getrlimit/setrlimit`、资源分配检查 | 表在 PCB 内；fork 继承；非法资源号返回 `EINVAL` | privileged | 状态保留；get/set 策略已在 functions；热路径如需无锁读再加原子缓存，不迁表 | `SPLIT` |
| rseq | `rseq_ptr`, `rseq_len`, `rseq_sig` | `AtomicU64` / `AtomicU32` | `rseq` syscall、signal/exit 清理 | 用户指针必须随进程失效；exec 显式清零；签名不匹配拒绝注销 | privileged | privileged | `KEEP-MECH` |
| 栈 canary | `stack_canary` | `AtomicU64` | 进程创建、fork、用户栈保护 | 每进程独立生成；fork 继承；低字节为 0 | privileged | privileged | `KEEP-MECH` |
| Seccomp | `seccomp` | `SeccompState` | 每 syscall 前置检查、`seccomp` syscall | 过滤器链只增不减；`no_new_privs` 单向置位；见矩阵 D | privileged | 状态保留；策略入口已在 functions | `SPLIT` |
| 域门控 | `domain_flags` | `AtomicU32` | SGEG 域检查、syscall 咽喉 | 默认 0；fork 继承；exec 保留；在 seccomp 之后裁决 | privileged | privileged | `KEEP-MECH` |
| Namespace | `namespaces` | `Mutex<NamespaceSet>` | `clone/unshare/setns`、路径/网络/IPC 解析 | fork 默认共享；`CLONE_NEW*` 新建；见矩阵 C | privileged | 状态保留；策略入口已在 functions | `SPLIT` |
| cgroup 归属 | `cgroup_id` | `AtomicU64` | cgroup attach、资源记账 | 默认 0；fork 继承；迁移需目标 cgroup 存在 | privileged | 状态保留；cgroup syscall 策略已在 functions；不迁 | `SPLIT` |
| NUMA 策略 | `numa_policy` | `Mutex<NumaMempolicy>` | `mm` 分配器、`set_mempolicy` | 默认 Default；fork 继承；非法节点掩码拒绝 | privileged | 状态保留；set_mempolicy/分配决策已在 functions；不迁 | `SPLIT` |
| 凭证会话 | `session`, `session_elev_stack`, `session_elev_depth` | `Mutex<PwmContext>` / `Mutex<[...;8]>` / `AtomicIsize` | SGEG、`setuid`、SUID 提权/降权 | 栈深上限 8；提权快照必须与进程生命周期绑定；溢出拒绝 | privileged | privileged | `KEEP-MECH` |
| 用户退出辅助 | `clear_child_tid` | `AtomicU64` | `exit`、futex 唤醒 | 退出时向用户地址写 0 并 futex wake；地址无效只跳过 | privileged | privileged | `KEEP-MECH` |
| robust futex | `robust_head`, `robust_len` | `AtomicU64` / `AtomicU32` | `exit`、robust list 遍历 | 退出时遍历用户链表置 `FUTEX_OWNER_DIED`；长度非法不遍历 | privileged | privileged | `KEEP-MECH` |

原 `DEFER` 三项的共同判断不是“找不到策略”，而是没有稳定的跨层句柄：`RlimitTable` / `NumaMempolicy` 是 concrete 类型，`cgroup_id` 的消费者在 privileged 资源记账路径；直接搬类型会让 `Process` 定义依赖 functions。2026-12-11 裁定不为此启动共享 ABI：三组按 `SPLIT` 收口——状态留 privileged，get/set、set_mempolicy、cgroup attach 等策略入口继续在 functions。

## 矩阵 B：ThreadGroup 字段（13 个）

`src/kernel/privileged/proc/thread_group.rs`，490 行。线程组是进程级身份与回收协议，不是可替换策略。

| 组 | 覆盖字段 | 类型 / 锁 | 主要消费者 | 生命周期与失败路径 | 判决 |
|---|---|---|---|---|---|
| 组身份 | `tgid` | `Pid`（不可变） | `getpid/getppid`、`wait4`、信号 | 组生命周期内不变；单线程进程 `tgid == pid` | `KEEP-MECH` |
| 成员账 | `members` | `IrqSpinLock<Vec<Pid>>` | `clone`、`exit`、组收割 | 只存 TID，不持有 TCB 引用；最后 TCB 释放时组内存消失 | `KEEP-MECH` |
| 父子账 | `parent`, `children` | `AtomicU32` / `IrqSpinLock<Vec<Pid>>` | `wait4`、reparent、`getppid` | 父组退出时子组改挂；重复登记会使子进程账失真 | `KEEP-MECH` |
| POSIX 关系 | `session_id`, `pgid` | `AtomicU64` / `AtomicU32` | `setsid/setpgid/getsid`、控制终端 | `pgid == 0` 回落 `tgid`；会话 ID 0 表示未加入 | `KEEP-MECH` |
| 组退出 | `exited`, `exit_code`, `exit_requested`, `requested_exit_code` | `AtomicBool` / `AtomicU32` | `exit_group`、致命信号、`wait4` | 首次置位生效，后到者不覆盖退出码 | `KEEP-MECH` |
| 收割协议 | `reap_claimed`, `exec_de_thread` | `AtomicBool` | `wait4`、`exec` 去线程 | CAS 认领失败按“已被收割”处理；`exec_de_thread` 防 exec 线程被组退出带走 | `KEEP-MECH` |
| 诊断 | `reap_diag` | `AtomicU64` | 组未收齐取证 | 只作限流签名，不参与任何收割判据 | `KEEP-MECH` |

## 矩阵 C：Namespace

`src/kernel/privileged/proc/namespace.rs`，905 行；`src/kernel/functions/proc/namespace.rs`，79 行。当前已是“状态在 privileged、syscall 策略在 functions”的分工。

| 对象 | 覆盖字段 | 类型 / 锁 | 主要消费者 | 生命周期与失败路径 | 当前 | 建议 | 判决 |
|---|---|---|---|---|---|---|---|
| `NamespaceSet` | `uts`, `ipc`, `pid`, `mount`, `user`, `net`, `cgroup`（7 个 `Arc`） | `Mutex<NamespaceSet>` 挂在 `Process` | `clone/unshare/setns`、各子系统解析 | fork 默认 `Arc::clone` 共享；`CLONE_NEW*` 新建；`unshare` 无标志返回 `EINVAL`；`CLONE_NEWUSER` 不得与其他新 namespace 同用 | privileged | 状态保留；策略入口 functions | `SPLIT` |
| UTS | `id`, `nodename`, `domainname` | `u64` / `IrqSpinLock<[u8;65]>` | `uname/sethostname/setdomainname` | `nodename` 截断到 64 字节；空名可设置 | privileged | 状态保留；unshare/setns 策略已在 functions；不迁 | `SPLIT` |
| IPC | `id`, `msg_max`, `shm_max`, `sem_max` | `u64` / `AtomicU32` | System V IPC syscall | 限额按 namespace 隔离；非法值在 syscall 侧拒绝 | privileged | 状态保留；unshare/setns 策略已在 functions；不迁 | `SPLIT` |
| PID | `id`, `parent`, `next_pid`, `nr_processes`, `level` | `u64` / `Option<Arc>` / `AtomicU32` | `clone`、PID 分配、`getpid` | `next_pid` / `nr_processes` 必须配对；当前 `alloc_pid` 无生产调用者，真实分配走 `proc_alloc_pid` | privileged | 保留（PID 身份与分配计数属机制） | `KEEP-MECH` |
| Mount | `id`, `mount_count`, `root` | `u64` / `AtomicU32` / `IrqSpinLock<String>` | mount/umount、路径解析 | `root` 是 namespace 根路径；`mount_count` 记账 | privileged | 状态保留；unshare/setns 策略已在 functions；不迁 | `SPLIT` |
| User | `id`, `parent`, `owner`, `uid_map`, `gid_map`, `level` | `u64` / `Option<Arc>` / `IrqSpinLock<Option<(...)>>` | `setuid/setgid`、权限判定 | 映射缺失返回 65534；区间溢出返回 65534；映射是安全边界 | privileged | 保留（UID/GID 映射是安全不变量） | `KEEP-MECH` |
| Net | `id`, `is_init`, `loopback_up`, `next_ephemeral_port` | `u64` / `bool` / `AtomicU32` / `AtomicU16` | socket/网络 syscall | 根 namespace `is_init = true`；临时端口按 namespace 递增 | privileged | 状态保留；unshare/setns 策略已在 functions；不迁 | `SPLIT` |
| Cgroup | `id`, `root_path` | `u64` / `IrqSpinLock<String>` | cgroup syscall、路径解析 | `root_path` 是 namespace 可见根；复制父根路径 | privileged | 状态保留；cgroup syscall 策略已在 functions；不迁 | `SPLIT` |

Namespace 的五个 leaf 原判 `DEFER`，理由是当前类型布局与 `Process` 强绑定：`NamespaceSet` 是 `Process` 的字段，七个 namespace 类型又通过 `Arc` 被 `clone/unshare/setns` 共享；要在 functions 侧拥有这些类型，必须先有共享 ABI crate 或 opaque handle，否则只能把 `Process` 定义拖进 functions，方向相反。2026-12-11 裁定不再等待共享 ABI / opaque handle，五个 leaf 按 `SPLIT` 收口；`NamespaceSet` 与各 leaf 状态留 privileged，unshare/setns 策略入口继续在 functions。

## 矩阵 D：Seccomp

`src/kernel/privileged/proc/seccomp.rs`，374 行；`src/kernel/functions/proc/seccomp.rs`，152 行。

| 对象 | 覆盖字段 | 类型 / 锁 | 主要消费者 | 生命周期与失败路径 | 当前 | 建议 | 判决 |
|---|---|---|---|---|---|---|---|
| `SeccompState` | `mode`, `filters`, `no_new_privs` | `AtomicU8` / `IrqSpinLock<Vec<SeccompFilter>>` / `AtomicU8` | `seccomp_check`（每 syscall）、`seccomp` syscall | 过滤器只追加；`no_new_privs` 单向置位；`mode` 从 Disabled 单向进入 Strict/Filter | privileged | 状态保留 | `KEEP-MECH` |
| `SeccompFilter` | `rules`, `default_action` | `Vec<SeccompRule>` / `SeccompAction` | `seccomp_check` 的 Filter 分支 | 规则按序匹配首个命中；无命中走默认动作 | privileged | 状态保留；cBPF 编译策略已在 functions；求值仍留 privileged | `SPLIT` |
| `SeccompRule` | `syscall_nr`, `arg_comparators`, `action` | `u64` / `Vec<ArgComparator>` / `SeccompAction` | `SeccompFilter::check` | 参数索引 >= 6 视为不匹配；比较器全满足才命中 | privileged | 状态保留；随过滤器留在 privileged；不迁 | `SPLIT` |
| `ArgComparator` | `index`, `op`, `value`, `mask` | 纯值类型 | `SeccompRule::matches` | `MaskedEqual` 用 `(arg & mask) == value`；其他操作符直接比较 | privileged | 状态保留；随规则留在 privileged；不迁 | `SPLIT` |

Seccomp 的关键约束是调用方向：`seccomp_check` 在 `privileged::syscall::dispatch` 的每个 syscall 前执行，privileged 不能调用 functions。若把过滤器求值搬进 functions，必须由 functions 在启动期注册一个 `fn(syscall_nr, args) -> SeccompAction` 回调，privileged 只持函数指针与 `SeccompState` 壳；这会新增间接调用与启动期注册失败路径，收益只是把纯规则数据移出 TCB，性价比低。因此本轮的稳态归属是 `SPLIT`：`SeccompState` 与过滤器求值留在 privileged，cBPF 解析/编译与安装策略留在 functions；不新增启动期回调，不搬 Filter/Rule/Comparator，也不引入 fail-open 路径。

## 判决统计与后续

- Process 71 字段：`KEEP-MECH` 覆盖 25 组、`SPLIT` 5 组（`seccomp`、`namespaces`、`rlimit_table`、`cgroup_id`、`numa_policy`）、`DEFER` 0 组。
- ThreadGroup 13 字段：全部 `KEEP-MECH`。
- Namespace：`SPLIT` 6 组（`NamespaceSet` 状态/策略分工 + UTS/IPC/Mount/Net/Cgroup 五个 leaf）、`KEEP-MECH` 2 组（PID 身份、User 映射）、`DEFER` 0 组。
- Seccomp：`KEEP-MECH` 1 组（`SeccompState`）、`SPLIT` 3 组（Filter/Rule/Comparator）、`DEFER` 0 组。
- 本轮不改代码。原 11 组 `DEFER` 已按 2026-12-11 裁定改判 `SPLIT`；共享 ABI 与逐字段迁移不进入 0.1。若未来以 TCB 收缩为目标，另按 bundle handle 方案立项，前置仍是锁序登记、host 契约测试与 syscall ABI 回归。
- 用户已确认第 1 项“D 类不做整包搬迁”；第 2-4 项已收口：11 组 `DEFER` 不做跨层迁移，按 `SPLIT` 稳态归属定稿；迁移顺序不适用；共享 ABI 设计不启动。P-07 由“矩阵完成”转为“D 类设计定稿”。

> 2026-12-04 用户裁定：上述 11 组 `DEFER` 不再作为“暂不排期”的终态；按治理工程转 P-09，在现有归属内先把消费路径接通（rlimit 检查、cgroup syscall 分层、seccomp 过滤 ABI、NUMA 分配器消费）。P-09 收口时再回填最终判决，届时若仍需跨层搬迁，另按共享 ABI 专项处理。

> P-09.1 收口：`rlimit_table` 的 `RLIMIT_NOFILE` / `RLIMIT_AS` / `RLIMIT_NPROC` 检查已分别接回 fd 分配、`mmap`/`set_brk`/`mremap` 与 `clone`；矩阵判决当时暂不变，`RLIMIT_STACK` 因 `#PF` 上下文约束单列后续设计。

> P-09.2 收口：五个 `sys_cgroup_*` 策略入口已从 privileged dispatch 迁入 `functions::proc::cgroup`，cgroup 层级/成员/控制器状态仍留 privileged；`cgroup_id` 的 `DEFER` 判决当时暂不变，状态所有权待 P-09 收口时统一回填。

> P-09.3 收口：`SECCOMP_SET_MODE_FILTER` 的 cBPF 解析与编译已落在 `functions::proc::seccomp`（`SockFprog`/`SockFilter` 解码、符号执行编译成 `SeccompFilter`），`SeccompState`/`SeccompFilter` 求值仍留 privileged（`seccomp_check` 前置检查）；`SeccompAction::from_linux` 改为未知动作返回 `None`，加载侧 fail-closed。Seccomp 三组 `DEFER` 判决当时暂不变：过滤器求值的调用方向仍要求 functions 启动期回调，本批只补加载 ABI。

> P-09.4 收口：PMM `alloc_pages` 的分配决策已接 `select_numa_node`，结果回填 `AllocContext::preferred_node`；`best_alloc_node` 改由 `functions::mm::memory_pressure` 在分配路径上消费。`numa_policy` 状态仍留 privileged（`NumaMempolicy` 由 `Process` 持有），内核默认策略静态实例也在 privileged；单节点/未初始化拓扑在 functions 侧短路 `None`，分配行为不变。任务级与 VMA 级 mempolicy 尚未进分配器（需无锁 per-process 节点提示缓存 + per-node PMM 分区），`numa_policy` 的 `DEFER` 判决当时暂不变。

> P-09 收口：四项批次的既定接线范围已全部落地（`RLIMIT_STACK` 按 P-09.1 单列、不计入本项）。P-09 只解决“能力无消费方”，不改变当时归属。2026-12-11 用户进一步裁定：P-07 的 11 组 `DEFER` 不再等待共享 ABI / opaque handle，按 `SPLIT` 稳态归属定稿；状态留 privileged，策略入口继续在 functions，不启动跨层迁移。`RLIMIT_STACK` 与任务级 NUMA mempolicy 仍受“分配/缺页上下文不能持 `PROCESS_TABLE` 锁”约束，保留各自单列设计。
