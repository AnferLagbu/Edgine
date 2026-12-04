# privileged 边界全量逐文件判决

## 结论

P-08 对当前 `privileged` 下 **320 个生产 `.rs`** 逐文件落判决，另对 13 个 `tests` 只核对归属。判决分布：`KEEP-MECH` 266、`KEEP-ANCHOR` 43、`DEFER` 8、`SPLIT` 3。没有新的 `INTERFACE-MOVE`：P-05 已把 netfilter/route 这类“纯策略 + 清晰边界”的整块迁走；剩下的纯策略文件都卡在共享 ABI / 句柄 / 启动期注册上，强行搬移会造成 privileged → functions 反向依赖。

P-01 快照是 321 个生产文件；P-05 删除 `privileged/net/netfilter.rs`（509 行、19 个 `pub fn`）后为 320。本报告以 P-05 后的当前树为准，所以不再把 netfilter 列为 `DELETE` 行。

## 范围与方法

- 统计口径：`loc_raw` 为当前 `wc -l`；`unsafe` 取 P-01 基线的逐文件读数，P-05 改写的 `route.rs` 按 0 计；`pub fn` 取基线快照与当前 `route.rs`。逐文件 `pub fn` 合计 3,004，与 TCB 脚本的 3,009 有 5 处词法/语法汇总口径差；总量以脚本为准。
- 判据：AGENTS §4.1 的 Q1（是否必须 unsafe）+ Q1'（服务对象）+ Q2-Q3；D 类另看消费者是否在 context switch、syscall 咽喉、信号投递、exit/reap 四条路径。
- 判决码：`KEEP-MECH`、`KEEP-ANCHOR`、`DEFER`、`SPLIT`；`DELETE` 仅 P-05 已执行的 netfilter，不在当前树台账中重复。
- 机器可读台账：`docs/report/privileged-boundary-audit.csv`（320 行，字段含 path/module/loc/unsafe/pub/Q1/Q1'/owner/target/verdict/interface/risk/evidence）。

## 总量

| 指标 | 读数 |
|---|---:|
| 生产文件 | 320 |
| `loc_raw` | 143,477 |
| `unsafe_lines` | 2,609 |
| `pub fn`（TCB 脚本汇总） | 3,009 |
| tests | 13 个文件 / 6,346 行 |
| TCB 占比 | 57.9% |

## 判决分布

| 判决 | 文件数 | 含义 |
|---|---:|---|
| `KEEP-MECH` | 266 | 通用机制/领域状态；Q1 需要 unsafe，或直接维护 TCB 不变量 |
| `KEEP-ANCHOR` | 43 | FREG / SGEG / EGDF / console 功能锚点；只切策略/编排 |
| `DEFER` | 8 | 纯策略候选，但缺共享 ABI / 句柄 / 启动期注册；先保留 |
| `SPLIT` | 3 | 已按机制状态 / 策略入口切开（namespace、seccomp、route） |

## 关键判决

- **P-04 EEVDF**：`proc/eevdf.rs` 判 `KEEP-MECH`。选择器与树账、运行账、`eevdf_rq` 锁、唤醒重调度不可分；`DECISION-AF` 已记录，B 全量迁移需重写 host 契约，未实施。
- **P-05 netfilter/route**：`netfilter.rs` 已删除并整体迁 `functions`；`route.rs` 只留 `sync_route_to_smoltcp` / `rebuild_smoltcp_routes` 两个机制函数。syscall 分支已由 `functions::syscall::dispatch::dispatch_net_policy` 承接。
- **P-06 e1000**：`privileged/driver/net/e1000.rs`、`e1000_io.rs`、`dma_ring.rs` 判 `KEEP-MECH`；`functions/driver/net/e1000.rs` 已 0 unsafe 承载设备策略，试点整体判 `SPLIT`。
- **P-07 Process 矩阵**：Process 71 字段按 30 组覆盖；ThreadGroup 13 字段全 `KEEP-MECH`；Namespace/Seccomp 已在机制状态 / syscall 策略层面切开。矩阵在 `docs/design/process-state-ownership-matrix.md`，待用户评审。
- **8 项 DEFER**：`mm/numa`、`proc/cgroup`、`proc/rlimit`、`net/mcast`、`driver/hotplug`、`dtb`、`io/iouring`、`crypto/sha256`。共同前置是共享 ABI 类型或 opaque handle；没有一项可以直接搬。

## 模块汇总

| 模块 | 文件 | loc_raw | unsafe | 判决分布 |
|---|---:|---:|---:|---|
| `mm` | 33 | 22,766 | 492 | DEFER=1, KEEP-MECH=32 |
| `proc` | 32 | 21,730 | 249 | DEFER=2, KEEP-MECH=28, SPLIT=2 |
| `arch` | 20 | 12,483 | 347 | KEEP-MECH=20 |
| `net` | 27 | 11,642 | 257 | DEFER=1, KEEP-MECH=25, SPLIT=1 |
| `driver` | 26 | 10,140 | 101 | DEFER=1, KEEP-MECH=25 |
| `timer` | 15 | 8,536 | 195 | KEEP-MECH=15 |
| `sync` | 15 | 7,183 | 162 | KEEP-MECH=15 |
| `(root)` | 26 | 6,007 | 161 | DEFER=1, KEEP-MECH=25 |
| `idt` | 9 | 5,688 | 124 | KEEP-MECH=9 |
| `egdf` | 10 | 5,643 | 49 | KEEP-ANCHOR=10 |
| `syscall` | 9 | 5,072 | 27 | KEEP-MECH=9 |
| `freg` | 19 | 4,138 | 56 | KEEP-ANCHOR=19 |
| `sgeg` | 12 | 4,033 | 52 | KEEP-ANCHOR=12 |
| `debug` | 6 | 2,852 | 34 | KEEP-MECH=6 |
| `cpu` | 8 | 2,060 | 39 | KEEP-MECH=8 |
| `ipc` | 7 | 1,815 | 31 | KEEP-MECH=7 |
| `glue` | 4 | 1,813 | 69 | KEEP-MECH=4 |
| `pci` | 4 | 1,749 | 25 | KEEP-MECH=4 |
| `boot` | 4 | 1,481 | 38 | KEEP-MECH=4 |
| `klog` | 1 | 1,212 | 54 | KEEP-MECH=1 |
| `dma` | 3 | 1,205 | 10 | KEEP-MECH=3 |
| `config` | 10 | 1,155 | 0 | KEEP-MECH=10 |
| `smp` | 1 | 548 | 10 | KEEP-MECH=1 |
| `io` | 2 | 480 | 0 | DEFER=1, KEEP-MECH=1 |
| `fs` | 5 | 411 | 0 | KEEP-MECH=5 |
| `console` | 2 | 384 | 2 | KEEP-ANCHOR=2 |
| `irq` | 1 | 369 | 6 | KEEP-MECH=1 |
| `crypto` | 2 | 358 | 0 | DEFER=1, KEEP-MECH=1 |
| `sched` | 2 | 246 | 12 | KEEP-MECH=2 |
| `mem_alloc` | 3 | 196 | 7 | KEEP-MECH=3 |
| `constants` | 2 | 82 | 0 | KEEP-MECH=2 |

## 逐文件台账

部分 `DEFER` 文件的文件头仍写着“privileged 机制实现”（如 `mm/numa.rs`、`proc/rlimit.rs`、`io/iouring.rs`），那是前轮 DECISION-J 的归属声明。本节按 Q1' 服务对象重审：纯策略数据但缺共享句柄/ABI 的，仍判 `DEFER`，不沿用文件头结论。

### `src/kernel/privileged/mm`（33 个文件）

页表、PMM、slab、VMA、COW、用户拷贝与 KPTI 是通用内存机制；唯一 `DEFER` 是 `numa.rs`（纯策略，但作为 Process 字段被分配器同步读取）。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `pmm.rs` | 3454 | 52 | 是 | KEEP-MECH | 物理内存管理器 (PMM) — Buddy 分配器；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `vmm_x86_64.rs` | 2490 | 56 | 是 | KEEP-MECH | 虚拟内存管理器 (VMM)；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `vmm_aarch64.rs` | 1700 | 50 | 是 | KEEP-MECH | `AArch64` 虚拟内存管理器；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `vma.rs` | 1652 | 13 | 是 | KEEP-MECH | Virtual Memory Area (VMA) — 用户地址空间管理；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `page_fault.rs` | 1241 | 5 | 是 | KEEP-MECH | Demand Paging — 按需分页子系统；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `slab.rs` | 1180 | 69 | 是 | KEEP-MECH | Slab 分配器 (Slab Allocator) - Rust 完整实现；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `swap.rs` | 1055 | 19 | 是 | KEEP-MECH | Swap — 页面换出/换入与回收；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `kmalloc.rs` | 1030 | 46 | 是 | KEEP-MECH | 内核堆分配器 (Kmalloc)；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `kpti.rs` | 1015 | 38 | 是 | KEEP-MECH | KPTI (Kernel Page Table Isolation) — `x86_64`；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `mod.rs` | 985 | 10 | 是 | KEEP-MECH | 内存管理子系统；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `api.rs` | 760 | 50 | 是 | KEEP-MECH | 内存管理子系统 API 层；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `uffd.rs` | 732 | 1 | 是 | KEEP-MECH | userfaultfd — 用户态缺页处理机制 (T1 G4 实装)；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `cow.rs` | 726 | 28 | 是 | KEEP-MECH | Copy-on-Write (COW) — fork 内存共享与写时复制；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `pcache.rs` | 616 | 5 | 是 | KEEP-MECH | Page Cache — 文件内容缓存；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `copy_user.rs` | 580 | 5 | 是 | KEEP-MECH | 用户空间安全访问函数；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `numa.rs` | 514 | 0 | 否 | DEFER | NUMA (Non-Uniform Memory Access) — privileged 机制实现；NUMA mempolicy 是纯策略数据，但作为 Process 字段被 privileged 分配器同步读取；缺共享句柄。 |
| `frame.rs` | 389 | 10 | 是 | KEEP-MECH | `UFrame` / `USegment` — 类型安全的用户内存帧抽象；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `deferred_free.rs` | 385 | 18 | 是 | KEEP-MECH | 延迟释放 (deferred free) — 跨架构共用的 TLB shootdown 收尾机制；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `kpti_aarch64.rs` | 363 | 8 | 是 | KEEP-MECH | KPTI (Kernel Page Table Isolation) — `AArch64`；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `lazy_arena.rs` | 234 | 6 | 是 | KEEP-MECH | 惰性页池 — 按需分配 4KB 物理页的后备存储；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `cross_process.rs` | 191 | 2 | 是 | KEEP-MECH | 跨进程用户内存安全代理；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `slab_trait.rs` | 159 | 0 | 否 | KEEP-MECH | Slab 策略决策 trait — 策略-机制分离接口；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `pin.rs` | 153 | 0 | 否 | KEEP-MECH | D-2①: uaccess 的 **PA 生命周期契约** (页 pin/refcount)；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `swap_trait.rs` | 152 | 0 | 否 | KEEP-MECH | Swap 策略决策 trait — 策略-机制分离接口；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `pmm_trait.rs` | 146 | 0 | 否 | KEEP-MECH | PMM 策略决策 trait — 策略-机制分离接口；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `early_reserve.rs` | 139 | 0 | 否 | KEEP-MECH | 引导交付区早期预留 (memblock 式)；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `pressure.rs` | 132 | 0 | 否 | KEEP-MECH | 内存压力机制 — privileged 机制层；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `alloc_trait.rs` | 115 | 0 | 否 | KEEP-MECH | 物理页帧分配决策 trait — 策略-机制分离接口；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `page_fault_policy.rs` | 114 | 0 | 否 | KEEP-MECH | 缺页策略 trait — 策略-机制分离接口；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `alloc_meta.rs` | 109 | 0 | 否 | KEEP-MECH | 全局内核分配器 (`kernel::memory_allocator`) 的尾随元数据布局算式；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `anon_shared.rs` | 102 | 1 | 是 | KEEP-MECH | 匿名共享内存对象 (MM-01)；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `mechanism.rs` | 90 | 0 | 否 | KEEP-MECH | 内存管理 — 机制 API 集中导出；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |
| `arch.rs` | 63 | 0 | 否 | KEEP-MECH | 内存管理层架构抽象封装；通用内存机制（页表/PMM/slab/VMA/COW/用户拷贝）；Q1 需要 unsafe 或直接维护地址空间不变量。 |

### `src/kernel/privileged/proc`（32 个文件）

Process、调度、信号、ELF、会话与线程组是 D 类领域状态；`namespace.rs` / `seccomp.rs` 已 SPLIT；`cgroup.rs` / `rlimit.rs` 纯策略但缺共享句柄，判 DEFER。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `scheduler.rs` | 3604 | 19 | 是 | KEEP-MECH | # Framekernel 调度器；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `user_proc.rs` | 2919 | 114 | 是 | KEEP-MECH | Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `eevdf.rs` | 1829 | 0 | 否 | KEEP-MECH | EEVDF (Earliest Eligible Virtual Deadline First) — 调度策略 — privileged 机制实现；EEVDF 选择/放置与树账、运行账、rq 锁、唤醒重调度不可分；DECISION-AF 判 KEEP-MECH。 |
| `proc_ops.rs` | 1564 | 32 | 是 | KEEP-MECH | 进程操作子模块 — 进程创建/销毁/查询/操作；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `process.rs` | 1482 | 24 | 是 | KEEP-MECH | Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `signal.rs` | 1413 | 13 | 是 | KEEP-MECH | POSIX 信号投递 — privileged 层核心实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `namespace.rs` | 905 | 0 | 否 | SPLIT | Linux 兼容 Namespace 框架 (D1) — privileged 机制实现；NamespaceSet 状态与七类 ns 实例留 privileged；unshare/setns 策略已在 functions，机制/策略已分层。 |
| `elf/mod.rs` | 849 | 19 | 是 | KEEP-MECH | ELF64 程序加载器；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `cgroup.rs` | 758 | 0 | 否 | DEFER | cgroup (Control Group) — 资源限制、统计与隔离 — privileged 机制实现；cgroup 层级/归属是纯策略数据，但被 Process 与资源记账同步消费；缺 cgroup 句柄。 |
| `posix_timer.rs` | 685 | 1 | 是 | KEEP-MECH | POSIX Timer — 每进程 per-process 定时器 (TCB)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `session.rs` | 552 | 0 | 否 | KEEP-MECH | 会话 / 进程组 / 控制终端 — privileged 机制实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `thread_group.rs` | 490 | 0 | 否 | KEEP-MECH | 线程组 — 多线程进程的共享身份与成员账（K-01）；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `rlimit.rs` | 401 | 0 | 否 | DEFER | Per-process 资源限制 (rlimit) — privileged 机制实现；RlimitTable 是纯策略数据，但嵌在 Process 且被 syscall/分配检查同步读取；缺共享句柄。 |
| `seccomp.rs` | 374 | 0 | 否 | SPLIT | Seccomp — 系统调用过滤 — privileged 机制实现；SeccompState 留 privileged 供每 syscall 前置检查；seccomp/prctl syscall 策略已在 functions。 |
| `types.rs` | 364 | 0 | 否 | KEEP-MECH | 进程类型定义 — privileged 机制实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `itimer.rs` | 359 | 1 | 是 | KEEP-MECH | `ITIMER_REAL` / `alarm(2)` — 每进程实时间隔定时器 (hrtimer 驱动)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `domain.rs` | 355 | 0 | 否 | KEEP-MECH | SGEG 域级行为门控 (`DomainFlags`) — privileged 机制实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `fd_table.rs` | 317 | 0 | 否 | KEEP-MECH | Per-process 文件描述符表 — privileged 机制实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `api.rs` | 281 | 12 | 是 | KEEP-MECH | 进程管理子系统 API 层；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `madvise_mlock.rs` | 230 | 0 | 否 | KEEP-MECH | madvise / mlock / mincore 系统调用实现 — privileged 机制实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `rseq.rs` | 226 | 0 | 否 | KEEP-MECH | D7 R1: `rseq` 注册/注销与用户区清理 (机制层, TCB)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `oomd.rs` | 224 | 0 | 否 | KEEP-MECH | OOMD — 内存不足守护进程 — privileged 机制实现；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `cpu_queue.rs` | 218 | 4 | 是 | KEEP-MECH | Per-CPU `RunQueue` — SMP 调度基础；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `fs_context.rs` | 212 | 0 | 否 | KEEP-MECH | 进程文件系统上下文 — cwd / 根前缀 / umask（K-03）；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `coredump_trait.rs` | 205 | 2 | 是 | KEEP-MECH | 核心转储决策 trait — 策略-机制分离接口；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `elf/verify.rs` | 167 | 2 | 是 | KEEP-MECH | ELF 验证 — 单一来源 (P1-I-33)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `robust.rs` | 162 | 0 | 否 | KEEP-MECH | 进程退出清理 — robust futex 遍历与 CLEARTID (机制层, TCB)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `mod.rs` | 156 | 0 | 否 | KEEP-MECH | # Privileged 进程子系统 (TCB)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `sched_ops.rs` | 127 | 6 | 是 | KEEP-MECH | 调度器操作子模块 — 调度器查询/控制/初始化；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `signal_trait.rs` | 104 | 0 | 否 | KEEP-MECH | 信号决策 trait — 策略-机制分离接口；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `canary.rs` | 102 | 0 | 否 | KEEP-MECH | 用户态 Stack Canary (P1 #14)；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |
| `mechanism.rs` | 96 | 0 | 否 | KEEP-MECH | 进程管理 — 机制 API 集中导出；Process/调度/信号/ELF/会话等领域状态；消费者在 context switch、syscall 咽喉或 exit/reap 路径。 |

### `src/kernel/privileged/arch`（20 个文件）

上下文切换、MMU、GIC/APIC、GDT/TSS、异常向量与启动入口；全部直接服务硬件边界。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `x86_64/acpi.rs` | 1735 | 39 | 是 | KEEP-MECH | ACPI / RSDP / MADT / FADT / HPET / DMAR — 多核检测与硬件发现；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `x86_64/gdt.rs` | 1578 | 26 | 是 | KEEP-MECH | 全局描述符表 (Global Descriptor Table, GDT) - `x86_64` 实现；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/exception.rs` | 1135 | 22 | 是 | KEEP-MECH | `AArch64` 异常向量表 (Exception Vector Table)；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/gic.rs` | 935 | 53 | 是 | KEEP-MECH | `GICv3` (Generic Interrupt Controller v3) 初始化；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `x86_64/mod.rs` | 851 | 32 | 是 | KEEP-MECH | x86-64 架构特定实现；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/mmu.rs` | 766 | 33 | 是 | KEEP-MECH | `AArch64` MMU / 页表管理；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `shadow_stack.rs` | 680 | 14 | 是 | KEEP-MECH | Shadow Stack (CET) + 控制流完整性；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `x86_64/ioapic.rs` | 646 | 8 | 是 | KEEP-MECH | IOAPIC (I/O 高级可编程中断控制器) 驱动；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `x86_64/apic.rs` | 610 | 10 | 是 | KEEP-MECH | Local APIC (高级可编程中断控制器) 驱动；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `x86_64/smp_init.rs` | 545 | 19 | 是 | KEEP-MECH | x86_64 SMP 初始化 — BSP 经 INIT-SIPI 序列启动所有 Application Processor (AP)。；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/mod.rs` | 541 | 33 | 是 | KEEP-MECH | `AArch64` 架构实现；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `mod.rs` | 511 | 3 | 是 | KEEP-MECH | 架构相关模块；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/smp_init.rs` | 434 | 19 | 是 | KEEP-MECH | `AArch64` SMP 次核 (AP) 启动；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/context.rs` | 341 | 3 | 是 | KEEP-MECH | `AArch64` 上下文切换；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `x86_64/tss.rs` | 330 | 0 | 否 | KEEP-MECH | 任务状态段 (Task State Segment, TSS) - `x86_64` 实现；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/uart.rs` | 209 | 13 | 是 | KEEP-MECH | PL011 UART 驱动 (ARM `PrimeCell` UART)；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `gic_logic.rs` | 198 | 0 | 否 | KEEP-MECH | GICv3 初始化判据 — 架构中立纯逻辑；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/psci.rs` | 192 | 9 | 是 | KEEP-MECH | PSCI (Power State Coordination Interface) — 电源状态协调接口；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/timer.rs` | 153 | 8 | 是 | KEEP-MECH | ARM Generic Timer 配置；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |
| `aarch64/freg/mod.rs` | 93 | 3 | 是 | KEEP-MECH | `AArch64` FREG (Fault Recovery Stack) 实现；架构入口/MMU/GIC/APIC/GDT/TSS/异常向量；Q1 需要 unsafe，直接在硬件边界。 |

### `src/kernel/privileged/net`（27 个文件）

P-05 后 `netfilter.rs` 已删除、`route.rs` 只留 smoltcp 同步薄层；`mcast.rs` 纯 bookkeeping 判 DEFER；其余 smoltcp 接口、包路径与 init 均为机制。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `init/sm_fi.rs` | 2978 | 106 | 是 | KEEP-MECH | Socket FFI 公共 API (sm_* 函数)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `iface_trait.rs` | 1539 | 0 | 否 | KEEP-MECH | 网络协议栈抽象 — Framekernel Safe API；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init.rs` | 1092 | 25 | 是 | KEEP-MECH | smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/raw.rs` | 821 | 54 | 是 | KEEP-MECH | 特权子模块 (Framekernel raw): 集中 static mut 访问 (B04-09 拆分 Step A)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `syscall.rs` | 803 | 18 | 是 | KEEP-MECH | Socket 系统调用 — privileged TCB 入口；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/dns.rs` | 470 | 9 | 是 | KEEP-MECH | 静态 DNS 解析 + 真实 DNS 客户端查询 (B04-09 拆分 Step D; S2 接线 2026-10)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `wait_queue.rs` | 461 | 0 | 否 | KEEP-MECH | Socket WaitQueue 基础设施 — privileged 侧机制实现 (P2-I-41)。；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `mcast.rs` | 390 | 0 | 否 | DEFER | 组播组成员登记表 (P6 / D11 / DECISION-097)；组播引用计数是纯 bookkeeping（0 unsafe），但调用次序绑定 smoltcp 接口；缺 net 策略句柄。 |
| `save.rs` | 329 | 7 | 是 | KEEP-MECH | smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/poll_timer.rs` | 278 | 0 | 否 | KEEP-MECH | 网络轮询截止期驱动 (S-3: smoltcp `Interface::poll_at` → hrtimer)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `smoltcp_impl.rs` | 277 | 2 | 是 | KEEP-MECH | smoltcp 网络协议栈集成模块；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/dhcpv6.rs` | 230 | 0 | 否 | KEEP-MECH | `DHCPv6` 机制封装 (P6b Phase 4): UDP 字节管道 + 地址落表 + 反转钩子；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/dns_wait.rs` | 227 | 13 | 是 | KEEP-MECH | DNS 查询电平重扫等待登记 (E2 B2: 免 smoltcp async 的真异步阻塞)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/state.rs` | 223 | 2 | 是 | KEEP-MECH | 网络初始化状态管理 (B04-09 拆分 Step B, 2026-08-25)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `net_device_ops.rs` | 203 | 7 | 是 | KEEP-MECH | NetOps 安全桥 (批次 Z ④)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `api.rs` | 192 | 1 | 是 | KEEP-MECH | 网络子系统 API 层；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/query.rs` | 182 | 1 | 是 | KEEP-MECH | 网络查询/控制 API (B04-09 优化拆分 Step E, 2026-08-25)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `route.rs` | 152 | 0 | 否 | SPLIT | 路由表 smoltcp 同步机制；路由策略已迁 functions；本文件只留 smoltcp 路由同步薄层（持 NET_STATE）。 |
| `init/irq.rs` | 151 | 0 | 否 | KEEP-MECH | 网络设备中断接线 (ISSUE-SRC-008): 中断 → ISR → 底半部 → poll 收包；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/cmd.rs` | 135 | 9 | 是 | KEEP-MECH | 网络配置入口 (B04-09 优化拆分 Step G, 2026-08-25)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `socket_types.rs` | 134 | 0 | 否 | KEEP-MECH | Socket 协议 wire 类型 — privileged 机制实现；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/sockets.rs` | 95 | 2 | 是 | KEEP-MECH | Socket 存储与容量配置 (B04-09 拆分 Step C, 2026-08-25)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `slots.rs` | 92 | 0 | 否 | KEEP-MECH | Socket 槽位分配器 — smoltcp 内部资源池 (fd 对象模型阶段 3)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `mod.rs` | 87 | 0 | 否 | KEEP-MECH | 网络子系统；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `init/probe.rs` | 50 | 1 | 是 | KEEP-MECH | 网络设备探测 (B04-09 优化拆分 Step F, 2026-08-25)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `types.rs` | 46 | 0 | 否 | KEEP-MECH | 网络子系统公共类型 — privileged 机制常量与全局状态；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |
| `driver/mod.rs` | 5 | 0 | 否 | KEEP-MECH | 网络驱动模块 (已迁移至 `kernel::driver::net`)；smoltcp 接口/包路径/网络 init；Q1 需要 unsafe 或持 NET_STATE 机制不变量。 |

### `src/kernel/privileged/driver`（26 个文件）

e1000/AHCI/NVMe/virtio/display 的 MMIO、DMA、IRQ 与固件入口；e1000 试点已判 SPLIT，`hotplug.rs` 事件编排判 DEFER。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `storage/mod.rs` | 1017 | 15 | 是 | KEEP-MECH | 存储设备驱动子系统 — privileged 机制层 (Storage Mechanism Layer)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `input/keyboard.rs` | 999 | 15 | 是 | KEEP-MECH | PS/2 键盘驱动 (Rust 安全重写)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `uefi.rs` | 909 | 8 | 是 | KEEP-MECH | UEFI 运行时服务 — 固件接口抽象；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `power.rs` | 878 | 8 | 是 | KEEP-MECH | 电源管理 — privileged 机制实现；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `kexec.rs` | 723 | 6 | 是 | KEEP-MECH | kexec — 从当前内核直接引导新内核；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `display/framebuffer.rs` | 588 | 1 | 是 | KEEP-MECH | Framebuffer 驱动 (Framebuffer Driver)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `virtio/queue.rs` | 525 | 19 | 是 | KEEP-MECH | `VirtIO` virtqueue 实现 (`VirtIO` 1.0 split ring, 兼容 0.9.5 legacy)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `display/mod.rs` | 464 | 5 | 是 | KEEP-MECH | 显示子系统 (Display Subsystem)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `virtio/mod.rs` | 457 | 0 | 否 | KEEP-MECH | VirtIO MMIO 传输层；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `mod.rs` | 415 | 2 | 是 | KEEP-MECH | 设备驱动子系统 (Driver Subsystem)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `hotplug.rs` | 402 | 0 | 否 | DEFER | 设备热插拔管理器 (Device Hotplug Manager)；热插拔事件分发是纯编排（0 unsafe），但监听器与硬件事件源绑定；缺设备事件句柄。 |
| `storage/nvme.rs` | 400 | 0 | 否 | KEEP-MECH | `NVMe` wire 类型层 — privileged 机制保留面 (DECISION-H storage 专项 3 号子步)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `infra.rs` | 381 | 8 | 是 | KEEP-MECH | 设备驱动基础设施 (Driver Infrastructure)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `net/e1000_io.rs` | 378 | 0 | 否 | KEEP-MECH | E1000 网卡 MMIO 硬件访问器 (privileged 层)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `storage/ahci.rs` | 371 | 0 | 否 | KEEP-MECH | AHCI/SATA 驱动 (AHCI/SATA Driver)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `net/e1000.rs` | 296 | 13 | 是 | KEEP-MECH | 设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `display/self_test.rs` | 253 | 0 | 否 | KEEP-MECH | 设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `display/font.rs` | 162 | 0 | 否 | KEEP-MECH | 内嵌位图字体 — 在帧缓冲上绘制字形；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `display/framebuffer_ops.rs` | 112 | 0 | 否 | KEEP-MECH | 帧缓冲绘图策略 trait — 策略-机制分离接口；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `block.rs` | 103 | 0 | 否 | KEEP-MECH | 块设备抽象层；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `bus/pci.rs` | 92 | 1 | 是 | KEEP-MECH | PCI 总线驱动 (PCI Bus Driver)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `net/dma_ring.rs` | 88 | 0 | 否 | KEEP-MECH | E1000 DMA 描述符环 (硬件格式, repr(C))；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `bus/mod.rs` | 43 | 0 | 否 | KEEP-MECH | 总线驱动子系统 (Bus Driver Subsystem)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `input/mod.rs` | 38 | 0 | 否 | KEEP-MECH | 输入设备驱动子系统 (Input Device Driver Subsystem)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `char/mod.rs` | 30 | 0 | 否 | KEEP-MECH | 字符设备驱动子系统 (Character Device Driver Subsystem)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |
| `net/mod.rs` | 16 | 0 | 否 | KEEP-MECH | E1000 网卡驱动 (privileged 层)；设备 MMIO/PIO/DMA/IRQ/固件入口；Q1 需要 unsafe 或直接操作硬件窗口。 |

### `src/kernel/privileged/timer`（15 个文件）

clockevent、HRTimer、tick、校准、睡眠与 hardlockup；直接服务中断时基与定时器硬件。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `hrtimer.rs` | 2355 | 42 | 是 | KEEP-MECH | 高精度定时器框架 (High-Resolution Timer)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `tick.rs` | 1081 | 0 | 否 | KEEP-MECH | 全局 Tick 计数器和时间管理；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `rb_tree.rs` | 796 | 130 | 是 | KEEP-MECH | 侵入式红黑树 — `TimerBase` 的有序容器；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `hardlockup.rs` | 624 | 5 | 是 | KEEP-MECH | NMI 硬锁看门狗 (x86_64)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `rtc.rs` | 622 | 0 | 否 | KEEP-MECH | 实时时钟 (RTC) 读取与回写 — 墙钟 epoch 的硬件来源；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `calibration.rs` | 609 | 0 | 否 | KEEP-MECH | 硬件自由计数器频率测定与时基建立；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `sleep.rs` | 505 | 7 | 是 | KEEP-MECH | Sleep 和延时功能；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `clockevent.rs` | 433 | 0 | 否 | KEEP-MECH | 每核周期 tick 设备 (clockevent) —— `x86_64` LAPIC 定时器装配；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `pit.rs` | 364 | 5 | 是 | KEEP-MECH | PIT (Programmable Interval Timer - 8254) 驱动；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `mod.rs` | 341 | 3 | 是 | KEEP-MECH | Timer 子系统 (定时器管理)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `wait.rs` | 302 | 0 | 否 | KEEP-MECH | 有界等待原语 (墙钟截止期)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `irq.rs` | 160 | 3 | 是 | KEEP-MECH | Tick 中断处理程序 (IDT 集成)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `hardlockup_stub.rs` | 144 | 0 | 否 | KEEP-MECH | hardlockup — aarch64 观测占位 (stub)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `time_sync.rs` | 142 | 0 | 否 | KEEP-MECH | NTP/PTP 时钟同步 — 时钟调整状态承接 (TCB 状态面)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |
| `clockevent_stub.rs` | 58 | 0 | 否 | KEEP-MECH | clockevent — aarch64 观测占位 (stub)；时钟事件/HRTimer/tick/校准/睡眠机制；Q1 需要 unsafe 或直接服务中断时基。 |

### `src/kernel/privileged/sync`（15 个文件）

spinlock、mutex、rwlock、RCU、PI mutex、lockdep 与内存序；TCB 的并发不变量本身。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `lockdep.rs` | 1386 | 3 | 是 | KEEP-MECH | Lockdep — 运行时锁依赖检测器；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `pi_mutex.rs` | 988 | 12 | 是 | KEEP-MECH | Priority Inheritance Mutex (PI Mutex) — TCB 实现；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `rcu.rs` | 844 | 27 | 是 | KEEP-MECH | # RCU (Read-Copy-Update) 同步原语；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `mod.rs` | 691 | 42 | 是 | KEEP-MECH | # 同步原语 (TCB) — Framekernel `sync/` 统一入口；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `rwlock.rs` | 479 | 8 | 是 | KEEP-MECH | # 读写锁 (`RwLock`) 实现；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `spinlock.rs` | 459 | 3 | 是 | KEEP-MECH | # 自旋锁 (`SpinLock`) 实现；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `types.rs` | 454 | 0 | 否 | KEEP-MECH | 同步原语数据类型定义 — privileged 机制类型；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `mutex.rs` | 452 | 11 | 是 | KEEP-MECH | # 互斥锁 (Mutex) 实现；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `irq_spinlock.rs` | 343 | 14 | 是 | KEEP-MECH | IrqSpinLock — TCB 中断安全自旋锁；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `once_lock.rs` | 285 | 8 | 是 | KEEP-MECH | OnceLock — TCB 一次性值容器 (safe 公共 API)；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `atomic.rs` | 254 | 22 | 是 | KEEP-MECH | # 原子操作封装；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `seqlock.rs` | 214 | 4 | 是 | KEEP-MECH | `SeqLock` — 顺序锁；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `memorder.rs` | 172 | 0 | 否 | KEEP-MECH | # 内存序断言 hook + 软件弱内存模型 (A-4 乙)；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `once_cell.rs` | 85 | 8 | 是 | KEEP-MECH | OnceCellStorage — TCB 原语: 包装 `UnsafeCell<MaybeUninit<T>>`；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |
| `arch.rs` | 77 | 0 | 否 | KEEP-MECH | 同步原语层面架构抽象封装；锁/RCU/lockdep/PI mutex 同步原语；Q1 需要 unsafe 或直接维护内存序。 |

### `src/kernel/privileged`（26 个文件）

TCB 安全导出面、硬件代理与 ABI 基础类型；`dtb.rs` 纯 FDT 解析但启动早期被 arch/boot 消费，判 DEFER。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `dtb.rs` | 910 | 0 | 否 | DEFER | 扁平设备树 (Flattened Device Tree, FDT/DTB) 最小解析器；FDT 解析是纯算法（0 unsafe），但启动早期在 functions 初始化前被 arch/boot 消费；缺启动期共享库。 |
| `userptr.rs` | 696 | 14 | 是 | KEEP-MECH | `UserPtr` — 用户态裸指针的安全收敛层 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `net_socket.rs` | 608 | 72 | 是 | KEEP-MECH | 网络子系统 FFI 安全代理 — privileged TCB；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `iomem.rs` | 499 | 14 | 是 | KEEP-MECH | `IoMem` — MMIO 安全代理 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `errno.rs` | 363 | 0 | 否 | KEEP-MECH | POSIX Errno — privileged 层完整定义；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `dma_buf.rs` | 283 | 6 | 是 | KEEP-MECH | `DmaStream` / `DmaCoherent` — 安全 DMA 映射 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `ioport.rs` | 282 | 10 | 是 | KEEP-MECH | `IoPort` — x86 PIO 安全封装 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `userctx.rs` | 281 | 0 | 否 | KEEP-MECH | `UserContext` — 用户态 CPU 寄存器快照 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `error.rs` | 271 | 0 | 否 | KEEP-MECH | KernelError — privileged 层完整定义 (全内核统一错误类型)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `racy_cell.rs` | 213 | 9 | 是 | KEEP-MECH | 无锁全局可变状态容器 (`RacyCell`)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `frame.rs` | 211 | 5 | 是 | KEEP-MECH | Frame — 物理页安全抽象 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `mod.rs` | 205 | 0 | 否 | KEEP-MECH | Edgine Framekernel — 特权 OS Framework (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `vmspace.rs` | 193 | 5 | 是 | KEEP-MECH | `VmSpace` — 用户地址空间安全句柄 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `irqline.rs` | 166 | 6 | 是 | KEEP-MECH | `IrqLine` — 中断线安全句柄 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `cpu_local.rs` | 146 | 6 | 是 | KEEP-MECH | `CpuLocal` — Per-CPU 变量安全抽象 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `iobuf.rs` | 124 | 1 | 是 | KEEP-MECH | 内核态 I/O 临时缓冲框架 — `IobRegion`；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `page_table.rs` | 110 | 0 | 否 | KEEP-MECH | `PageTableChecker` — 页表安全检查器 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `usermode.rs` | 78 | 3 | 是 | KEEP-MECH | `UserMode` — 进入 Ring 3 / EL0 的安全句柄 (TCB)；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `sgeg_pwm.rs` | 70 | 0 | 否 | KEEP-MECH | SGEG PWM FFI 安全代理 — privileged TCB；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `tick_query.rs` | 55 | 3 | 是 | KEEP-MECH | 全局 tick 查询接口 — 解耦 freg 与 timer::tick；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `fd_notify.rs` | 53 | 2 | 是 | KEEP-MECH | fd 事件通知接口 — 解耦 fs 与 syscall::epoll；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `rlimit_query.rs` | 53 | 2 | 是 | KEEP-MECH | 资源限制查询接口 — 解耦 mm 与 proc::rlimit；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `proc_elf.rs` | 46 | 0 | 否 | KEEP-MECH | ELF 加载器 FFI 安全代理 — privileged TCB；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `process_cleanup.rs` | 43 | 2 | 是 | KEEP-MECH | 进程退出清理回调接口 — 解耦 proc 与 egdf；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `prelude.rs` | 30 | 0 | 否 | KEEP-MECH | Privileged prelude — functions 层可直接 import 的安全抽象；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |
| `syscall_init.rs` | 18 | 1 | 是 | KEEP-MECH | Syscall 子系统初始化 — privileged TCB；TCB 安全导出面/硬件代理/ABI 基础类型；Q1 需要 unsafe 或直接维护不变量。 |

### `src/kernel/privileged/idt`（9 个文件）

IDT 表、异常/IRQ 分发、forensic 与安全门；直接在中断入口。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `table.rs` | 1221 | 39 | 是 | KEEP-MECH | # IDT 核心管理器；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `forensic.rs` | 1157 | 20 | 是 | KEEP-MECH | IRQ/上下文帧的 fail-closed 取证校验；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `handlers.rs` | 865 | 24 | 是 | KEEP-MECH | # 异常处理器实现；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `types.rs` | 642 | 1 | 是 | KEEP-MECH | # IDT 数据类型定义；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `mod.rs` | 622 | 24 | 是 | KEEP-MECH | # Interrupt Descriptor Table (IDT) - Rust 安全重写；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `statistics.rs` | 560 | 0 | 否 | KEEP-MECH | # 中断统计与 JSON 导出模块；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `safety.rs` | 351 | 13 | 是 | KEEP-MECH | # 安全硬件操作封装；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `forensic_stub.rs` | 146 | 3 | 是 | KEEP-MECH | forensic — aarch64 取证占位 (stub)；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |
| `irq_trait.rs` | 124 | 0 | 否 | KEEP-MECH | 中断处理决策 trait — 策略-机制分离接口；IDT 表/异常与 IRQ 分发/forensic；Q1 需要 unsafe 或直接在中断入口。 |

### `src/kernel/privileged/egdf`（10 个文件）

设备框架功能锚点：注册、发现、初始化、块队列与 I/O 入口；只切策略/编排，不拆锚点。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `block_queue.rs` | 2000 | 4 | 是 | KEEP-ANCHOR | EGDF 块设备请求队列、调度策略与驱动句柄 (B-02/B-03)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `mod.rs` | 1828 | 30 | 是 | KEEP-ANCHOR | EGDF设备驱动框架 (EGDF Driver Framework) — **API 层**；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `composite.rs` | 503 | 3 | 是 | KEEP-ANCHOR | EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `devtree.rs` | 502 | 6 | 是 | KEEP-ANCHOR | EGDF设备树 (EGDF Device Tree)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `user_driver.rs` | 449 | 5 | 是 | KEEP-ANCHOR | EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `firmware.rs` | 152 | 0 | 否 | KEEP-ANCHOR | 设备固件加载 (Firmware Loader)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `proto_net.rs` | 78 | 0 | 否 | KEEP-ANCHOR | EGDF网络设备协议 (EGDF Net Protocol)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `proto_input.rs` | 59 | 1 | 是 | KEEP-ANCHOR | EGDF输入设备协议 (EGDF Input Protocol)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `proto_char.rs` | 42 | 0 | 否 | KEEP-ANCHOR | EGDF字符设备协议 (EGDF Char Protocol)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |
| `proto_block.rs` | 30 | 0 | 否 | KEEP-ANCHOR | EGDF块设备协议 (EGDF Block Protocol)；EGDF 设备框架功能锚点；注册/发现/初始化/I/O 入口不可拆。 |

### `src/kernel/privileged/syscall`（9 个文件）

syscall 回退分发、ABI 类型、epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `types.rs` | 1315 | 0 | 否 | KEEP-MECH | Syscall 类型定义和常量 — privileged 机制实现；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `dispatch.rs` | 1016 | 9 | 是 | KEEP-MECH | 系统调用分发实现；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `epoll.rs` | 733 | 0 | 否 | KEEP-MECH | epoll — 事件轮询机制 (TCB)；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `futex.rs` | 710 | 0 | 否 | KEEP-MECH | Futex — 快速用户空间互斥锁；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `timerfd.rs` | 563 | 1 | 是 | KEEP-MECH | timerfd — per-context 定时器对象 (TCB)；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `mod.rs` | 476 | 15 | 是 | KEEP-MECH | syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `api.rs` | 168 | 2 | 是 | KEEP-MECH | 系统调用 API 层；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `dispatch_trait.rs` | 82 | 0 | 否 | KEEP-MECH | 系统调用分发决策 trait — 策略-机制分离接口；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |
| `madvise_mlock.rs` | 9 | 0 | 否 | KEEP-MECH | madvise / mlock / mincore — privileged 层 re-export；syscall 回退分发/ABI 类型/epoll/futex/timerfd 等待与定时机制；消费者在 syscall 咽喉。 |

### `src/kernel/privileged/freg`（19 个文件）

19 个文件全部功能锚点：快照、恢复域、撤销日志与 reset 时序；`degrade_policy.rs` 是策略-机制分离契约，实现在 functions，锚点不拆。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `snapshot.rs` | 424 | 0 | 否 | KEEP-ANCHOR | # 设备快照机制；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `domain.rs` | 420 | 4 | 是 | KEEP-ANCHOR | FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `manager.rs` | 414 | 4 | 是 | KEEP-ANCHOR | FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `api.rs` | 360 | 23 | 是 | KEEP-ANCHOR | 故障恢复 API (Recovery FREG 对外接口)；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `recovery.rs` | 319 | 12 | 是 | KEEP-ANCHOR | `RecoveryDomain` Trait — 子系统级崩溃恢复接口；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/parallel.rs` | 274 | 0 | 否 | KEEP-ANCHOR | # 并发回滚机制；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/config.rs` | 261 | 0 | 否 | KEEP-ANCHOR | 恢复配置与类型定义 — privileged 机制配置；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `undo_log.rs` | 257 | 5 | 是 | KEEP-ANCHOR | FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/audit.rs` | 213 | 0 | 否 | KEEP-ANCHOR | # 恢复审计日志；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/bbr.rs` | 163 | 0 | 否 | KEEP-ANCHOR | # 栏基恢复 (BBR — FREG Base Recovery)；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `degrade_policy.rs` | 162 | 0 | 否 | KEEP-ANCHOR | FREG降级策略 trait — 策略-机制分离接口；FREG 降级策略-机制分离契约；trait 在 privileged、实现在 functions，默认回退保行为，锚点不拆。 |
| `reset/bsr.rs` | 159 | 1 | 是 | KEEP-ANCHOR | # 栏软重置 (BSR — FREG Soft Reset)；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/layered.rs` | 140 | 2 | 是 | KEEP-ANCHOR | # 分层恢复入口；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `mod.rs` | 131 | 0 | 否 | KEEP-ANCHOR | # FREG Stack — `Edgine` 宏内核故障恢复子系统；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `types.rs` | 131 | 2 | 是 | KEEP-ANCHOR | FREG (Fast Recovery Engine Group) 类型与常量 — 恢复域、快照、回滚事件定义。；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/bhr.rs` | 116 | 1 | 是 | KEEP-ANCHOR | # 栏硬重置 (BHR — FREG Hard Reset)；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `recoverable.rs` | 111 | 2 | 是 | KEEP-ANCHOR | FREG 可恢复对象接口与带撤销日志的互斥锁；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `reset/mod.rs` | 58 | 0 | 否 | KEEP-ANCHOR | # FREG Reset 模块；FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |
| `fault_inject.rs` | 25 | 0 | 否 | KEEP-ANCHOR | FREG 故障恢复功能锚点；恢复域状态、快照与重置时序不可拆。 |

### `src/kernel/privileged/sgeg`（12 个文件）

12 个文件全部功能锚点：身份、能力、会话、审计、安全启动与 Grant 记录表；安全判定不可下移。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `types.rs` | 950 | 0 | 否 | KEEP-ANCHOR | SGEG v1 类型定义 — privileged 层权威定义；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `secure_boot.rs` | 692 | 7 | 是 | KEEP-ANCHOR | 安全启动 + TPM 2.0 信任链；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `identity.rs` | 685 | 0 | 否 | KEEP-ANCHOR | SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `session.rs` | 579 | 0 | 否 | KEEP-ANCHOR | SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `api.rs` | 468 | 43 | 是 | KEEP-ANCHOR | SGEG 身份与权限框架 API 层；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `capability.rs` | 139 | 0 | 否 | KEEP-ANCHOR | PWM v5 能力定义 — privileged 层权威定义；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `audit.rs` | 137 | 1 | 是 | KEEP-ANCHOR | SGEG 审计日志 — 固定容量环形缓冲, 记录身份与能力相关安全事件。；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `csprng.rs` | 99 | 1 | 是 | KEEP-ANCHOR | SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `bootstrap.rs` | 81 | 0 | 否 | KEEP-ANCHOR | SGEG 引导阶段 — 首次令牌 (First Token) 的生成、使用与一次性授权凭证。；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `mod.rs` | 71 | 0 | 否 | KEEP-ANCHOR | SGEG v1 Identity & Capability System；SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `engine.rs` | 69 | 0 | 否 | KEEP-ANCHOR | SGEG 身份/能力/会话/审计功能锚点；安全判定不可下移。 |
| `grant.rs` | 63 | 0 | 否 | KEEP-ANCHOR | SGEG Grant 记录表机制；OnceLock + IrqSpinLock 持有授权状态，属能力锚点。 |

### `src/kernel/privileged/debug`（6 个文件）

eBPF 验证器、kgdb、ftrace 与 ringbuf；调试机制直接读内核状态。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `ebpf.rs` | 1604 | 16 | 是 | KEEP-MECH | eBPF — 扩展伯克利包过滤器；eBPF 验证器/kgdb/ftrace/ringbuf 调试机制；Q1 需要 unsafe 或直接读内核状态。 |
| `kgdb.rs` | 613 | 10 | 是 | KEEP-MECH | KGDB — 内核调试器桩 (TCB)；eBPF 验证器/kgdb/ftrace/ringbuf 调试机制；Q1 需要 unsafe 或直接读内核状态。 |
| `ftrace.rs` | 304 | 2 | 是 | KEEP-MECH | ftrace — 内核函数级跟踪 (TCB)；eBPF 验证器/kgdb/ftrace/ringbuf 调试机制；Q1 需要 unsafe 或直接读内核状态。 |
| `ringbuf.rs` | 209 | 5 | 是 | KEEP-MECH | 单生产者单消费者环形缓冲区 (SPSC Ring Buffer)；eBPF 验证器/kgdb/ftrace/ringbuf 调试机制；Q1 需要 unsafe 或直接读内核状态。 |
| `api.rs` | 88 | 1 | 是 | KEEP-MECH | debug 模块公共 re-export；eBPF 验证器/kgdb/ftrace/ringbuf 调试机制；Q1 需要 unsafe 或直接读内核状态。 |
| `mod.rs` | 34 | 0 | 否 | KEEP-MECH | 内核调试与跟踪基础设施 (TCB)；eBPF 验证器/kgdb/ftrace/ringbuf 调试机制；Q1 需要 unsafe 或直接读内核状态。 |

### `src/kernel/privileged/cpu`（8 个文件）

CPU 特性、MSR、TSC 与拓扑探测；直接读硬件寄存器。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 951 | 22 | 是 | KEEP-MECH | EG (`Edgine`) AMD64 CPU 驱动核心 - Rust 完整实现；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `feature.rs` | 425 | 0 | 否 | KEEP-MECH | CPU 特性标志集与特性收集模块；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `msr.rs` | 209 | 16 | 是 | KEEP-MECH | MSR (Model Specific Register) 操作；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `cache.rs` | 139 | 0 | 否 | KEEP-MECH | CPU 缓存信息检测模块；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `cpuid.rs` | 111 | 1 | 是 | KEEP-MECH | CPUID 指令封装；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `topology.rs` | 108 | 0 | 否 | KEEP-MECH | CPU 多核拓扑信息检测模块；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `arch.rs` | 82 | 0 | 否 | KEEP-MECH | CPU 层面架构抽象封装；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |
| `tsc.rs` | 35 | 0 | 否 | KEEP-MECH | TSC (Time Stamp Counter) 管理；CPU 特性/MSR/TSC/拓扑探测；Q1 需要 unsafe 或直接读硬件寄存器。 |

### `src/kernel/privileged/ipc`（7 个文件）

IPC 命名空间、资源数组、消息队列与共享内存机制；资源状态由 privileged 直接持有。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `types.rs` | 683 | 0 | 否 | KEEP-MECH | IPC 数据类型定义 — privileged 机制类型；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |
| `dynamic.rs` | 403 | 11 | 是 | KEEP-MECH | 动态 IPC 命名空间 (Dynamic IPC Namespace)；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |
| `msgq.rs` | 274 | 14 | 是 | KEEP-MECH | 消息队列 (MsgQ) 机制 + FFI 边界 — T6-1 策略已迁移至 functions/ipc/msgq.rs；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |
| `strategy.rs` | 144 | 0 | 否 | KEEP-MECH | IPC 策略 trait — 策略-机制分离接口；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |
| `mod.rs` | 133 | 1 | 是 | KEEP-MECH | IPC 子系统 (Inter-Process Communication)；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |
| `shm.rs` | 93 | 5 | 是 | KEEP-MECH | 共享内存 (SHM) FFI 边界 — T6-1 策略已迁移至 functions/ipc/shm.rs；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |
| `api.rs` | 85 | 0 | 否 | KEEP-MECH | IPC 子系统 API 层；IPC 命名空间/资源数组/消息队列/共享内存机制；Q1 需要 unsafe 或直接维护资源状态。 |

### `src/kernel/privileged/glue`（4 个文件）

C 风格字符串/内存原语；unsafe 指针操作边界。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `string.rs` | 1183 | 60 | 是 | KEEP-MECH | 基础字符串/内存操作库 (String & Memory Utilities)；C 风格字符串/内存原语；Q1 需要 unsafe 指针操作。 |
| `intcast.rs` | 332 | 0 | 否 | KEEP-MECH | 整数位级转换助手；C 风格字符串/内存原语；Q1 需要 unsafe 指针操作。 |
| `cstr.rs` | 230 | 9 | 是 | KEEP-MECH | C 字符串指针的 Rust 安全抽象 (Safe C-String Pointer Extensions)；C 风格字符串/内存原语；Q1 需要 unsafe 指针操作。 |
| `mod.rs` | 68 | 0 | 否 | KEEP-MECH | C 风格字符串/内存原语；Q1 需要 unsafe 指针操作。 |

### `src/kernel/privileged/pci`（4 个文件）

PCI 配置空间、MSI 与热插拔硬件代理；直接访问配置空间。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 740 | 22 | 是 | KEEP-MECH | PCI 总线子系统 (Rust 重写)；PCI 配置空间/MSI/热插拔硬件代理；Q1 需要 unsafe 或直接访问配置空间。 |
| `msi.rs` | 649 | 3 | 是 | KEEP-MECH | MSI/MSI-X — PCI 消息信号中断；PCI 配置空间/MSI/热插拔硬件代理；Q1 需要 unsafe 或直接访问配置空间。 |
| `hotplug.rs` | 240 | 0 | 否 | KEEP-MECH | PCI / `PCIe` 热插拔检测与事件源；PCI 配置空间/MSI/热插拔硬件代理；Q1 需要 unsafe 或直接访问配置空间。 |
| `api.rs` | 120 | 0 | 否 | KEEP-MECH | PCI 总线 API 层；PCI 配置空间/MSI/热插拔硬件代理；Q1 需要 unsafe 或直接访问配置空间。 |

### `src/kernel/privileged/boot`（4 个文件）

Multiboot/启动信息解析；直接读引导内存。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 1015 | 26 | 是 | KEEP-MECH | 启动信息模块；Multiboot/启动信息解析；Q1 需要 unsafe 或直接读引导内存。 |
| `aarch64/entry.rs` | 317 | 10 | 是 | KEEP-MECH | `AArch64` 启动入口 (Rust 侧)；Multiboot/启动信息解析；Q1 需要 unsafe 或直接读引导内存。 |
| `multiboot2_fb.rs` | 144 | 2 | 是 | KEEP-MECH | Multiboot2 帧缓冲信息解析；Multiboot/启动信息解析；Q1 需要 unsafe 或直接读引导内存。 |
| `aarch64/mod.rs` | 5 | 0 | 否 | KEEP-MECH | `AArch64` 启动模块；Multiboot/启动信息解析；Q1 需要 unsafe 或直接读引导内存。 |

### `src/kernel/privileged/klog`（1 个文件）

串口输出与 64KB 环形缓冲区；直接写硬件端口。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 1212 | 54 | 是 | KEEP-MECH | `Edgine` 内核日志系统 (`KLog`)；串口输出与环形缓冲区；Q1 需要 unsafe 或直接写硬件端口。 |

### `src/kernel/privileged/dma`（3 个文件）

一致性 DMA 管理、映射、屏障与统计；直接操作物理地址。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `engine.rs` | 755 | 10 | 是 | KEEP-MECH | DMA Engine 核心实现；一致性 DMA 管理/映射/屏障；Q1 需要 unsafe 或直接操作物理地址。 |
| `mod.rs` | 326 | 0 | 否 | KEEP-MECH | DMA Engine 子系统 (Rust 重写)；一致性 DMA 管理/映射/屏障；Q1 需要 unsafe 或直接操作物理地址。 |
| `api.rs` | 124 | 0 | 否 | KEEP-MECH | DMA 引擎 API 层；一致性 DMA 管理/映射/屏障；Q1 需要 unsafe 或直接操作物理地址。 |

### `src/kernel/privileged/config`（10 个文件）

10 个文件全部机制常量/启动自检；被 privileged 静态数组、per-CPU 布局与调度初始化直接消费，不属可替换策略。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 292 | 0 | 否 | KEEP-MECH | 系统配置中心；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `memory.rs` | 221 | 0 | 否 | KEEP-MECH | 内存布局常量 + ASLR 运行时函数 — privileged 机制常量；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `boot_image.rs` | 157 | 0 | 否 | KEEP-MECH | `ConfigSummary` 启动期编码为紧凑字节序列 — privileged 机制功能；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `caps.rs` | 136 | 0 | 否 | KEEP-MECH | 调试摘要与运行时能力查询 — privileged 机制类型与函数；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `error.rs` | 78 | 0 | 否 | KEEP-MECH | 配置校验结果类型 — privileged 机制类型；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `sched.rs` | 73 | 0 | 否 | KEEP-MECH | 调度器常量 (SCHED_\*/EEVDF_\*) — privileged 机制常量；调度/容量机制常量；被 privileged 静态数组与调度初始化直接消费，不能接口化。 |
| `validate_hook.rs` | 73 | 0 | 否 | KEEP-MECH | 配置自检策略 trait — 策略-机制分离接口 (DECISION-K 项 2)；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `kaslr.rs` | 53 | 0 | 否 | KEEP-MECH | KASLR 配置 — privileged 机制常量与全局状态；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |
| `capacity.rs` | 48 | 0 | 否 | KEEP-MECH | 系统容量常量 — privileged 机制常量；调度/容量机制常量；被 privileged 静态数组与调度初始化直接消费，不能接口化。 |
| `slab.rs` | 24 | 0 | 否 | KEEP-MECH | Slab 分配器配置常量 — privileged 机制常量；容量/布局常量与启动自检；Q1 需要 unsafe 或直接约束 TCB 布局。 |

### `src/kernel/privileged/smp`（1 个文件）

CPU 上线、IPI 与每 CPU 状态；直接操作中断/CPU 状态。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 548 | 10 | 是 | KEEP-MECH | SMP (对称多处理) 支持；CPU 上线/IPI/每 CPU 状态；Q1 需要 unsafe 或直接操作中断/CPU 状态。 |

### `src/kernel/privileged/io`（2 个文件）

`io_uring` 提交/完成策略；实例由 privileged syscall dispatch 持有，判 DEFER。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `iouring.rs` | 472 | 0 | 否 | DEFER | `io_uring` 异步 I/O 框架 — privileged 机制实现；io_uring 提交/完成策略是纯数据与队列逻辑，但实例由 privileged syscall dispatch 持有；缺 ring 句柄。 |
| `mod.rs` | 8 | 0 | 否 | KEEP-MECH | I/O 子系统；io 模块导出壳。 |

### `src/kernel/privileged/fs`（5 个文件）

privileged 只留 VFS 契约与 poll trait；具象 VFS 已在 functions。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `vfs/ops_trait.rs` | 166 | 0 | 否 | KEEP-MECH | VFS 操作契约 trait — functions 实现, privileged 消费；VFS 契约与 poll trait；privileged 只留 trait 定义，具象 VFS 已在 functions。 |
| `vfs_poll_trait.rs` | 158 | 0 | 否 | KEEP-MECH | `VfsPollable` trait 抽象 — REVAL-6.1；VFS 契约与 poll trait；privileged 只留 trait 定义，具象 VFS 已在 functions。 |
| `vfs/types_pod.rs` | 53 | 0 | 否 | KEEP-MECH | VFS 文件类型 POD — privileged 层保留；VFS 契约与 poll trait；privileged 只留 trait 定义，具象 VFS 已在 functions。 |
| `mod.rs` | 17 | 0 | 否 | KEEP-MECH | 文件系统子系统；VFS 契约与 poll trait；privileged 只留 trait 定义，具象 VFS 已在 functions。 |
| `vfs/mod.rs` | 17 | 0 | 否 | KEEP-MECH | VFS 契约机制面 — 阶段 4b 后 privileged 仅保留机制；VFS 契约与 poll trait；privileged 只留 trait 定义，具象 VFS 已在 functions。 |

### `src/kernel/privileged/console`（2 个文件）

图形控制台与 panic 紧急输出；panic 路径不得依赖 functions。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `gfx_console.rs` | 257 | 0 | 否 | KEEP-ANCHOR | 图形控制台 — 在帧缓冲上模拟文本终端；图形控制台/panic 紧急输出是特性锚点；panic 路径不得依赖 functions。 |
| `mod.rs` | 127 | 2 | 是 | KEEP-ANCHOR | 图形控制台/panic 紧急输出是特性锚点；panic 路径不得依赖 functions。 |

### `src/kernel/privileged/irq`（1 个文件）

softirq/tasklet 底部半机制；直接服务中断上下文。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `mod.rs` | 369 | 6 | 是 | KEEP-MECH | 中断底部半 (Bottom-Half / Softirq) 机制；softirq/tasklet 底部半机制；Q1 需要 unsafe 或直接服务中断上下文。 |

### `src/kernel/privileged/crypto`（2 个文件）

`sha256.rs` 纯算法但被 secure boot 同步消费，判 DEFER；`mod.rs` 为导出壳。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `sha256.rs` | 348 | 0 | 否 | DEFER | SHA-256 哈希实现 — privileged 层通用密码原语 (中立位置)；SHA256 是纯算法（0 unsafe），但被 privileged secure boot 等同步消费；缺共享 crypto 库。 |
| `mod.rs` | 10 | 0 | 否 | KEEP-MECH | privileged 通用密码原语 — 与安全策略无关的算法部件；crypto 模块导出壳。 |

### `src/kernel/privileged/sched`（2 个文件）

`Scheduler` / `Task` 契约；默认策略在 proc，P-04 已判 KEEP-MECH。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `sched_trait.rs` | 226 | 12 | 是 | KEEP-MECH | Scheduler — 调度器 trait + Task 抽象 (TCB)；Scheduler/Task 契约；默认策略在 proc，P-04 已判 KEEP-MECH。 |
| `mod.rs` | 20 | 0 | 否 | KEEP-MECH | 调度器 (TCB) — Scheduler trait / Task 抽象；Scheduler/Task 契约；默认策略在 proc，P-04 已判 KEEP-MECH。 |

### `src/kernel/privileged/mem_alloc`（3 个文件）

`FrameAlloc` / `SlabAlloc` trait 契约；直接管理物理页。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `frame_alloc.rs` | 107 | 3 | 是 | KEEP-MECH | `FrameAlloc` — 物理页分配器 trait (TCB)；FrameAlloc/SlabAlloc trait 契约；Q1 需要 unsafe 或直接管理物理页。 |
| `slab_alloc.rs` | 82 | 4 | 是 | KEEP-MECH | `SlabAlloc` — 内核对象分配器 trait (TCB)；FrameAlloc/SlabAlloc trait 契约；Q1 需要 unsafe 或直接管理物理页。 |
| `mod.rs` | 7 | 0 | 否 | KEEP-MECH | 内存分配器 (TCB) — `FrameAlloc` / `SlabAlloc` trait；FrameAlloc/SlabAlloc trait 契约；Q1 需要 unsafe 或直接管理物理页。 |

### `src/kernel/privileged/constants`（2 个文件）

TCB 内部常量与超限行为约定。

| 文件 | 行 | unsafe | Q1 | 判决 | 理由 / 服务对象 |
|---|---:|---:|---|---|---|
| `limits.rs` | 71 | 0 | 否 | KEEP-MECH | TCB 内部容量上限常量；TCB 内部常量与超限行为约定。 |
| `mod.rs` | 11 | 0 | 否 | KEEP-MECH | TCB 内部常量集中；TCB 内部常量与超限行为约定。 |

## tests 归属核对（13 个）

tests 不参与生产 TCB 统计；只核对测试对象归属，不做策略重审。

| 文件 | 行 | unsafe | 归属核对 |
|---|---:|---:|---|
| `src/kernel/privileged/tests/arch.rs` | 130 | 0 | arch 上下文/CPU 特性测试，验证 privileged 机制不变量；不进入生产 TCB |
| `src/kernel/privileged/tests/idt.rs` | 106 | 3 | IDT/异常分发测试，验证中断入口与安全门；不进入生产 TCB |
| `src/kernel/privileged/tests/mod.rs` | 471 | 8 | 测试入口与通用夹具，服务 privileged 内部用例；不进入生产 TCB |
| `src/kernel/privileged/tests/net.rs` | 25 | 0 | 网络栈冒烟测试，验证 privileged 侧接口；不进入生产 TCB |
| `src/kernel/privileged/tests/reset.rs` | 149 | 0 | reset/FREG 撤销路径测试，验证锚点时序；不进入生产 TCB |
| `src/kernel/privileged/tests/sched.rs` | 22 | 0 | 调度器最小测试，验证 `Scheduler` 契约；不进入生产 TCB |
| `src/kernel/privileged/tests/test_freg.rs` | 221 | 1 | FREG 快照/恢复域测试，验证功能锚点；不进入生产 TCB |
| `src/kernel/privileged/tests/test_freg_ext.rs` | 214 | 0 | FREG 扩展场景测试，验证撤销日志；不进入生产 TCB |
| `src/kernel/privileged/tests/test_mm.rs` | 3162 | 15 | mm 页表/PMM/VMA/COW 测试，验证内存机制；不进入生产 TCB |
| `src/kernel/privileged/tests/test_new_features.rs` | 272 | 2 | 新特性回归测试，随对应机制归属；不进入生产 TCB |
| `src/kernel/privileged/tests/test_pi_mutex.rs` | 744 | 0 | PI mutex 与锁序测试，验证 sync 机制；不进入生产 TCB |
| `src/kernel/privileged/tests/test_proc.rs` | 506 | 0 | Process/线程组状态测试，验证 D 类不变量；不进入生产 TCB |
| `src/kernel/privileged/tests/test_smp.rs` | 324 | 0 | SMP/IPI 测试，验证 per-CPU 与中断机制；不进入生产 TCB |

## 残留风险与未决项

- **P-04 改判未获用户确认**：用户先前明确选择 B“选择算法下沉”，助手按新证据改判 `KEEP-MECH` 并写入计划/`DECISION-AF`；该冲突仍未由用户裁定。若用户坚持 B 全量，需要重写 20+ host 契约测试并更新 DECISION-J 相关 explain 文档，属独立大改。
- **8 项 DEFER 不是排期**：它们只是“当前不搬”的判决；没有共享 ABI / 句柄 / 启动期注册前不进入实现。
- **netfilter 无生产包路径调用者**：`nf_hook` 只被同文件兼容封装 `hook()` 调用；本次只改归属，不补接线。
- **`route_list` 仍为零引用公共 API**：按 B-6 台账保留；是否接线或删除未定。
- **`route_add` 顺序语义**：由“先同步 smoltcp 再 push”改为“先 push 表再同步”；当前 syscall 单线程且同步无返回错误，未见回归，但更强顺序保证未验证。

## 验证

以下门禁在 P-05 代码改动后的工作树上运行；P-06~P-08 只新增/修订文档，未再改动 `src/`。

- `./ci/build.sh all`：x86_64 + aarch64 release 0 error / 0 warning，host 单测 11 passed，两架构 link passed。
- `make test-host`：全部套件 0 failed（日志 `other/build/log/p08-test-host.log`）；`make test-kernel-host`：696 passed（日志 `other/build/log/p08-test-kernel-host.log`）。
- `bash ci/audit.sh full`：`exit=0`（日志 `other/build/log/p08-audit.log`）；QEMU 双架构 2/2、P-62 feature 4/4、Lockbud 4/4、性能 24 项全在预算内。
- `make -f Makefile.ci ci-rustdoc`：双架构 0 link 错误（日志 `other/build/log/p08-rustdoc.log`）。
- `python3 tools/check_doc_paths.py`：通过；`python3 scripts/audit_functions_boundary.py`：0 违规。
- `AGENTS.md` 无 diff；本轮未改判据。

## 后续

- 请用户先裁定 P-04 的 `KEEP-MECH` 改判是否接受；这是本计划唯一未决的方向性冲突。
- 评审 P-07 矩阵；通过后再决定是否开 D 类实现批次。
- 8 项 DEFER 可按“共享 ABI / 句柄 / 启动期注册”三档拆前置，不直接改代码。
