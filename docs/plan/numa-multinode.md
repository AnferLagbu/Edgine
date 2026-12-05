# NUMA 多节点与 mempolicy 语义

> Edgine 的目标是通用内核，NUMA 不是嵌入式专属场景。P-09.4 只接线了「内核默认策略 → 分配器」，拓扑发现、per-node 分区、任务/VMA 级策略的生效面与页迁移仍是欠账，且既有 mempolicy syscall 存在 ABI 错位与「假装成功」。本文立项 N 系列，按用户裁定的「相对完整」路径收口。

## 工程计划 N: NUMA 多节点与 mempolicy 语义补全

### 背景

- **拓扑恒为 UMA 单节点**
  - 描述：`boot_deferred_init` 无条件调 `numa_init(total, MAX_CPUS)` → `init_uma`；`NumaTopology::add_node` / `set_distance` 除单测外零生产调用者，ACPI SRAT/SLIT 未解析。多路 / 多 Die 机器上 `cpu_to_node` 恒 0、`nearest_free_node` 无消费意义。
  - 方案：N-1 从 ACPI SRAT（节点 + CPU/内存亲和）与 SLIT（距离矩阵）构建拓扑；无表时保留 UMA 回退。
  - 状态：[]

- **mempolicy syscall 与 Linux ABI 不一致**
  - 描述：`set_mempolicy` 曾用 `NumaPolicy::from_u8` 解 Linux 模式值，而枚举判别值 `Bind=1 / Interleave=2 / Preferred=3` 与 `MPOL_PREFERRED=1 / MPOL_BIND=2 / MPOL_INTERLEAVE=3` 错位——三个非默认模式全部解错；三处 syscall 只从分发层收到 `a0/a1`；`get_mempolicy` 读出 `(mode, mask)` 后丢弃、不写用户缓冲，libnuma 会读到未初始化内存；`migrate_pages` 恒返 0。
  - 方案：N-0 对齐 ABI 与 fail-closed（已落地）。
  - 状态：[X]

- **PMM 没有 per-node 分区**
  - 描述：单一全局 buddy，`preferred_node` 算出节点号后无处落地，`select_numa_node` 的结果在分配侧被忽略。这是「策略能查不能生效」的单点阻塞。
  - 方案：N-2 把 buddy 按节点切分（用户裁定「相对完整」= 真分区）。
  - 状态：[]

- **策略不参与用户页分配决策**
  - 描述：`alloc_page` 不查策略是正确口径，但缺页 / `mmap` 预取等用户页分配路径同样未消费 VMA 级或任务级策略；`effective_policy_for` 无生产调用者。
  - 方案：N-3 在分区就绪后接入 VMA 级策略（缺页手上已有 VMA）与进程级无锁节点提示。
  - 状态：[]

- **页迁移未实装**
  - 描述：`mbind` 的 `MPOL_MF_MOVE` / `MPOL_MF_MOVE_ALL`、`migrate_pages` 均无迁移机制，`move_pages` 编号也未注册。
  - 方案：N-4 基于 rmap 的页迁移 + 页表改写 + 范围 TLB 失效。
  - 状态：[]

### 目标

- **拓扑真实性**
  - 描述：`NumaTopology` 反映固件描述的真实节点 / CPU 归属 / 距离；单节点机器上行为与当前完全一致。
  - 方案：N-1 解析 SRAT/SLIT；解析失败保留 UMA 回退。
  - 状态：[]

- **ABI 诚实**
  - 描述：用户态（libnuma / numactl）能正确读写进程 mempolicy；未实装能力显式报错，不静默成功。
  - 方案：N-0（mempolicy 三 syscall + `mbind` flags 已对齐）。
  - 状态：[X]

- **策略可生效**
  - 描述：`Bind` / `Preferred` / `Interleave` 在用户页分配上真正改变取页节点；`Default` 取当前 CPU 所在节点。
  - 方案：N-2 + N-3。
  - 状态：[]

### 现状

- **P-09.4 已完成的接线**
  - 描述：`PMM::alloc_pages` 经 `select_numa_node` 取内核默认策略节点；`default_alloc_policy()` 单例；`numa_alloc_wiring_test` 结构锁与 `numa_alloc_policy_host_test` 契约测试。
  - 方案：N-0 在此之上修 syscall 面，不改分配口径。
  - 状态：[X]

### 方案

- **N-0 ABI 对齐与诚实化**（本批）
  - 描述：`set_mempolicy(mode, nodemask, maxnode)` / `get_mempolicy(mode, nodemask, maxnode, addr, flags)` / `migrate_pages(pid, maxnode, old, new)` 按 Linux 签名接线；mode 经 `from_linux_mode` 解码、回写经 `to_linux_mode` 编码；nodemask 按 `min(maxnode, MAX_NUMA_NODES)` 位宽逐字节收发，避免 `maxnode < 64` 时越界读写；Bind/Interleave 空掩码 EINVAL；掩码含不存在节点 EINVAL；`migrate_pages` 与 `mbind` 的 MOVE 位返 ENOSYS；`get_mempolicy` 支持 `flags = 0 / MPOL_F_ADDR / MPOL_F_MEMS_ALLOWED`，`MPOL_F_NODE` 返 ENOSYS、未知位返 EINVAL。
  - 方案：删 `NumaPolicy::from_u8`（唯一调用点即缺陷点）；`mbind` 的 `MPOL_MF_VALID` 由 0xF 收为 0x7（0x8 是 Linux 内部位，用户态不可传）。
  - 状态：[X]
  - 详情：Linux 语义依据 `mpol_new` / `do_get_mempolicy`——DEFAULT 忽略掩码、get 的 nodemask 只在非 NULL 时写、`MPOL_F_MEMS_ALLOWED` 只写掩码不写 mode。

- **N-1 SRAT/SLIT 拓扑来源**
  - 描述：ACPI 表解析（RSDT/XSDT → SRAT/SLIT），生成 `NumaNode` 与距离矩阵；CPU 亲和取 SRAT 的 APIC/x2APIC 条目。
  - 方案：表缺失或校验失败回退 `init_uma`；解析点须早于 PMM 需要节点内存范围处，必要时在 boot 阶段做表快照。
  - 状态：[]

- **N-2 per-node PMM 分区（相对完整）**
  - 描述：每节点一套 buddy 元数据（或全局数组 + 节点区间索引），`alloc_pages(preferred_node)` 在目标节点取页、失败按 SLIT 距离顺序回退；`free_pages` 按物理地址反查节点；`reserve_range` 跨节点时逐段预留。
  - 方案：用户裁定走真分区。`alloc_page`（单页内核分配）保留本地节点快路径、不查策略。
  - 状态：[]

- **N-3 策略生效面**
  - 描述：缺页路径按 VMA 级 `mbind` 策略决定节点；进程级策略经 `Process` 内无锁节点提示（原子字段）供分配上下文读取，不取 `PROCESS_TABLE` / mm 锁。
  - 方案：`select_numa_node` 扩展为「显式提示 > 进程提示 > 当前 CPU 节点」；Interleave 用 per-process 原子游标。
  - 状态：[]

- **N-4 MOVE 语义**
  - 描述：`mbind(MPOL_MF_MOVE*)` 迁移已触达页；`migrate_pages` 全量迁移；`move_pages` 按页迁移并回写 status。
  - 方案：rmap 反查 + 新页分配 + 页表改写 + 范围 TLB 失效；`MPOL_MF_STRICT` 决定部分失败时的错误码。
  - 状态：[]

### 待办

- **N-0 落地**
  - 描述：实现 + 内核单测（maxnode 截断、空掩码、非法节点、ENOSYS 负控制）+ 七门槛 + 提交。
  - 方案：已执行（`privileged/mm/numa.rs` 5 例 + `functions/mm/numa.rs` 2 例）。
  - 状态：[X]

- **N-1 预研**
  - 描述：确认 ACPI 表在内核当下的可读窗口（是否已被 boot 释放、是否需要 early 快照）。
  - 方案：先读 `privileged/boot` 的 ACPI 处理，再定快照点。
  - 状态：[]

### 决策记录

- **DECISION-N01**
  - 描述：N-2 走「相对完整」路径——per-node 真分区，不做「全局 buddy + 节点提示」的软约束。
  - 方案：用户裁定（通用内核定位，嵌入式只是场景之一）；软约束下 Bind/Interleave 没有真实语义。
  - 状态：[X]

- **DECISION-N02**
  - 描述：mempolicy 只约束用户页分配；`alloc_page`（slab 页 / 页表 / 内核对象）不查策略。
  - 方案：对齐 Linux `GFP_KERNEL` 不受 mempolicy 约束的口径，同时避免分配上下文取进程/mm 锁。
  - 状态：[X]

- **DECISION-N03**
  - 描述：未实装能力一律 fail-closed，不以 0 假装成功。
  - 方案：`migrate_pages`、`mbind(MOVE*)`、`get_mempolicy(MPOL_F_NODE)` 返 ENOSYS，待 N-3 / N-4 实装后放开。
  - 状态：[X]

### 变更历史

> 变更历史由 git 提交记录承载，本文档不写日期段。如需追溯，使用 `git log -- <path>` 或 `git blame`。
