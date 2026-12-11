# privileged 边界重审与归属台账

> 在不修改 AGENTS 的前提下，按 Q1-Q3 对 privileged 的 334 个 `.rs`（P-01 快照 321 个生产 + 13 个 tests；P-05 删除 netfilter 后 320 个生产）做逐文件归属重审；产出 A/B/C/D 台账，先做 C 类试点，D 类先设计，不设 TCB 比例硬目标。

## 工程计划 A: privileged 边界重审与归属台账

### 背景

- **触发**
  - 描述：`docs/report/framekernel-conformance-assessment.md` 的结论是“宽定义内、严格 Asterinas 意义不成立”。当前 privileged 144,254 LoC raw / 88,664 effective，TCB 占比 58.3%，2,609 行 unsafe；`mm` / `proc` / `arch` / `net` / `driver` 五个模块占 TCB 的绝大多数。外部容易只看到 58.3%，看不到哪些厚是功能锚点、哪些厚是未下沉策略。
  - 方案：不把 58.3% 当失败，也不把“厚 TCB”默认合理化。按 AGENTS §4.1 的 Q1-Q3，加上 `framekernel-paradigm-enforcement.md` §2 的 Q1' 服务对象准则，对 privileged 做一次逐文件归属重审；产出可复核的台账，而不是直接改代码。
  - 状态：[X]

- **已有治理基础**
  - 描述：`framekernel-paradigm-enforcement.md` 已完成一轮 F/S 分层整治：VFS 整体下沉、USB / 多数驱动下沉、反向依赖归零；`DECISION-AA` 已把“TCB <30% 硬目标”退役为趋势指标，验收口径改为“privileged 只保留机制 / 契约 / 安全代理”的逐文件判定。
  - 方案：本次重审不推翻 `DECISION-AA`，也不重启比例战争；只重审“逐文件判定”本身，特别是 `DECISION-J` 中以“机制状态”为由留下的策略逻辑。
  - 状态：[X]

- **约束**
  - 描述：AGENTS 本身不需要改。Q1-Q3 已经足够；问题在执行的例外过宽，不在规则缺失。
  - 方案：本轮只产出审查台账、试点结果和设计矩阵；不改 AGENTS，不做全量重写，不把 FREG / SGEG / EGDF 的功能锚点一起拆掉。
  - 状态：[X]

### 目标

- **逐文件判决**
  - 描述：320 个生产文件每个都有明确判决和理由（P-01 快照 321，P-05 删除 netfilter 后为 320）；13 个 tests 只核对归属，不做策略重审。
  - 方案：用统一台账字段记录 Q1 / Q1' 服务对象 / Q2-Q3 / 当前归属 / 建议归属 / 需要的接口 / 风险 / 证据。
  - 状态：[X]

- **A/B/C/D 分类**
  - 描述：把 privileged 文件分成通用机制（A）、功能锚点（B）、可接口化策略（C）、领域状态（D），避免“一刀切下沉”和“一刀切保留”。
  - 方案：A 类抽查，B 类只切策略/编排，C 类逐文件重审，D 类先做状态所有权矩阵。
  - 状态：[X]

- **C 类试点**
  - 描述：先做三个有代表性的切口：scheduler/EEVDF、netfilter/route、一个驱动（e1000 或 NVMe）。
  - 方案：为每项设计 trait / safe API，验证“接口化后能否下沉、TCB 是否下降、性能是否回归、功能是否保持”。
  - 状态：[X]

- **D 类设计**
  - 描述：Process / Namespace / Seccomp 不能被整体搬走；先切“TCB 必须持有的句柄/不变量”与“functions 可持有的策略字段”。
  - 方案：产出状态所有权矩阵，明确每个字段的消费者、锁、生命周期、失败路径；设计通过后再动代码。
  - 状态：[X]

- **门槛与度量**
  - 描述：不以 14% 或 30% 作为本轮验收；以“每个文件有判决、C 类无无理由 KEEP、D 类有矩阵、试点有数据”为验收。
  - 方案：保留 `audit_tcb_ratio.py` 作为趋势读数；新增“策略型 TCB / 功能锚点 TCB / 通用机制 TCB”分类统计，比例只作参考。
  - 状态：[X]

### 现状

- **规模与分布**
  - 描述：按当前快照，privileged 334 个 `.rs`（321 生产 + 13 tests），144,254 LoC raw / 88,664 effective，2,609 行 unsafe，3,037 个 `pub fn`。Top 模块：`mm` 22,766、`proc` 21,730、`arch` 12,483、`net` 12,399、`driver` 10,140、`timer` 8,536、`sync` 7,183、`idt` 5,688、`egdf` 5,643、`syscall` 5,092、`freg` 4,138、`sgeg` 4,033。
  - 方案：启动时重新取一次 `find` / `wc` / `audit_tcb_ratio.py` 快照，台账以启动快照为准，避免文件数漂移。
  - 状态：[X]

- **已下沉与仍保留**
  - 描述：VFS、USB、ATA、e1000 业务、多数驱动已经下沉 functions；仍保留的大项集中在 `mm` / `proc` / `arch` / `net` / `driver` 的机制、契约、领域状态，以及 `DECISION-J` 反转的机制常量/类型。
  - 方案：不重复审查已下沉项；只审仍在 privileged 的文件，重点看“安全导出面”“功能锚点”“机制内策略”“领域状态”四类。
  - 状态：[X]

- **当前判据的盲点**
  - 描述：`DECISION-J` 的“机制持有的数据结构/常量归 privileged”在类型/常量层面成立，但容易被扩展成“操作这些状态的策略也留下”。`scheduler.rs` / `eevdf.rs`、`netfilter.rs` / `route.rs`、部分驱动逻辑都属这一类。
  - 方案：重审时把“状态定义”和“状态上的策略”分开：状态定义可 `KEEP-MECH`；策略逻辑必须回答“能否通过 trait / 回调 / safe API 接口化”，能则 `INTERFACE-MOVE`。
  - 状态：[X]

### 方案

**阶段 0：冻结基线与台账格式**

- 描述：取一次 privileged 文件清单、LoC、unsafe、模块分布、当前 TCB 读数；确定台账字段和判决码。
- 方案：台账字段固定为 `path / module / kind / loc_raw / loc_effective / unsafe_lines / pub_fn / Q1 / Q1' 服务对象 / Q2-Q3 / 当前归属 / 建议归属 / 判决 / 需要的接口 / 风险 / 证据`。判决码固定为 `KEEP-MECH`、`KEEP-ANCHOR`、`INTERFACE-MOVE`、`SPLIT`、`DEFER`、`DELETE`。
- 状态：[X]

**阶段 1：模块级盘点**

- 描述：先按模块聚类，不平行阅读 321 个文件；用 LoC、unsafe、消费者、是否被 privileged 直接调用做初筛。
- 方案：A 类（arch / 页表 / sync / timer / IDT / DMA / IRQ 代理）抽查；B 类（FREG / SGEG / EGDF）只审核心机制与策略边界；C 类（scheduler / netfilter / route / 通用驱动逻辑）全审；D 类（Process / Namespace / Seccomp）先列字段矩阵。
- 状态：[X]

**阶段 2：C 类试点**

- 描述：选三个切口，验证“接口化 + 下沉”是否真的成立。
- 方案：
  - scheduler/EEVDF：定义 `SchedulerPolicy` / `RunQueueOps` 契约，TCB 只留上下文切换、`is_running`、运行队列不变量；策略由 functions 实现并注册。
  - netfilter/route：定义 `NetfilterOps` / `RouteOps` 注册面，TCB 只留 hook 点与包路径；规则匹配、NAT、路由选择在 functions。
  - 驱动：选 e1000 或 NVMe，把设备逻辑经 `IoMem` / `IoPort` / `DmaStream` 下沉 functions；TCB 只留 DMA 环、IRQ、FFI 薄层。
- 状态：[X]

**阶段 3：D 类状态所有权矩阵**

- 描述：Process / Namespace / Seccomp 的字段按“谁消费、谁加锁、谁负责生命周期、失败是否可恢复”逐项判定。
- 方案：TCB 保留任务/线程句柄、地址空间、CPU 上下文、必要的原子不变量；策略字段（seccomp 过滤链、cgroup 归属、部分 namespace 策略）经 safe API 逐步下沉。矩阵先评审，再决定是否动代码。
- 状态：[X]

**阶段 4：全量判决**

- 描述：对 320 个生产文件逐文件落判决（P-01 快照 321，P-05 删除 netfilter 后为 320）；13 个 tests 只核对归属与测试对象。
- 方案：每个 `INTERFACE-MOVE` 必须有接口设计和前置条件；每个 `KEEP-MECH` / `KEEP-ANCHOR` 必须写“为什么不能接口化”或“为什么是功能锚点”；每个 `DEFER` 必须写阻塞项和复核条件。
- 状态：[X]

**阶段 5：收口**

- 描述：产出审查报告，更新相关 plan 状态；不修改 AGENTS，不做全量重构。
- 方案：报告落 `docs/report/privileged-boundary-audit.md`（新报告，正文只读）；如发现判据歧义，另开文档记录，不擅自改 AGENTS。
- 状态：[X]

### 待办

- **P-01 基线快照**
  - 描述：取 privileged 文件清单、LoC、unsafe、模块分布、TCB 读数。
  - 方案：`find` + `wc` + `python3 scripts/audit_tcb_ratio.py`，输出冻结快照。
  - 状态：[X]
  - 详情：启动快照为 334 个 `.rs`（321 生产 + 13 tests）；144,254 raw / 88,664 effective；2,609 行 unsafe；3,037 个 `pub fn`；TCB 58.3%。逐文件台账工作产物落 `other/target/audit/privileged-boundary-baseline.{csv,json}`（git 忽略）。计划立项时引用的 315 / 302 与当前快照不一致，后续一律以 334 / 321 为准。P-05 删除 `privileged/net/netfilter.rs` 后，当前树为 320 个生产文件；P-08 以 320 行台账收口，P-01 的 321 保留为历史快照。

- **P-02 台账模板**
  - 描述：确定字段、判决码、证据格式。
  - 方案：先在计划中固定模板；P-08 审查报告开头沿用；每行一个文件，模块汇总另表。
  - 状态：[X]
  - 详情：字段固定为 `path / module / kind / loc_raw / loc_effective / unsafe_lines / pub_fn / Q1 / Q1' 服务对象 / Q2-Q3 / 当前归属 / 建议归属 / 判决 / 需要的接口 / 风险 / 证据`；判决码固定为 `KEEP-MECH`、`KEEP-ANCHOR`、`INTERFACE-MOVE`、`SPLIT`、`DEFER`、`DELETE`。C 类必须填写“能否接口化”；`KEEP-*` 必须填写“为什么不能接口化”或“为什么是功能锚点”；tests 只核对归属与测试对象。

- **P-03 模块级初筛**
  - 描述：完成模块级 A/B/C/D 初分类。
  - 方案：先看 Top 10 模块，再补长尾；A/B 抽查，C/D 按模块全量覆盖，文件级判决留 P-08。
  - 状态：[X]
  - 详情：31 个模块桶均有主类候选，完整表落 `docs/report/privileged-boundary-baseline.md`；C/D 文件级判决并入 P-08 逐文件台账，不在模块级重复展开。

- **P-04 scheduler/EEVDF 试点**
  - 描述：验证 `SchedulerPolicy` 接口化与策略下沉。
  - 方案：先设计契约，再迁移策略，最后跑双架构、host、QEMU、audit 门槛。
  - 状态：[X]
  - 详情：结论 `KEEP-MECH`。`EevdfRunQueue::pick_eevdf` 不是可独立搬走的纯选择函数：它把胜者从 `tree_ledger` 搬进 `running_ledger`（`activate_tree_task` 私有），并与 `eevdf_rq` 锁、`current`、`need_reschedule`、负载均衡偷取窗口共享状态；host-tests 有 20+ 处直接调用 `pick_eevdf`，且多处源码形状锁要求 `eevdf.rs` 保留 `pub fn pick_eevdf(`、`pick_eevdf_task` 含 `pick_eevdf`。B 全量迁移需要重写这些契约并推翻 DECISION-J，风险超出 P-04 试点；本轮不改调度器代码。C 类判据不是“必须下沉”，而是“能否接口化”；EEVDF 选择器是队列机制入口，判 `KEEP-MECH`，接口化留待运行队列所有权重设计（DEFER 到 D 类/后续专项）。用户已明确选择选项 1，追认该判决；P-04 收口。

- **P-05 netfilter/route 试点**
  - 描述：验证 `NetfilterOps` / `RouteOps` 注册面。
  - 方案：把 `sys_nf_*` 直接调用改为接口调用，再下沉规则匹配与路由选择。
  - 状态：[X]
  - 详情：netfilter 509 行整体迁 `functions::net::netfilter`（0 unsafe；规则链、钩子、`sys_nf_*`），`privileged/net/netfilter.rs` 删除；route 拆为 `functions::net::route`（`RouteEntry`/CRUD/CIDR/`sys_route_*`，0 unsafe）与 `privileged::net::route`（仅 smoltcp 同步两函数，机制层自取 `NET_STATE`）。`privileged::syscall::dispatch` 的 5 个分支迁 `functions::syscall::dispatch::dispatch_net_policy`。TCB 读数：raw 144,254 → 143,477（-777），effective 88,664 → 88,157（-507），占比 58.3% → 57.9%；unsafe 2,609 不变（netfilter/route 本来 0 unsafe）。验证：`./ci/build.sh all` 双架构 0w0e + 11 个 host 单测通过；`make test-kernel-host` 696 passed。锁序修正：`route_add`/`route_del` 先释放 `KERNEL_ROUTE_TABLE`，同步层自取 `NET_STATE`，消除 `raw::stack_mut` 契约违反。试点数据与边界见 `docs/report/privileged-boundary-pilot-p05.md`。

- **P-06 驱动试点**
  - 描述：选 e1000 或 NVMe，验证设备逻辑经 safe API 下沉。
  - 方案：TCB 留 DMA/IRQ/FFI 薄层，functions 实现设备逻辑；记录性能与回归。
  - 状态：[X]
  - 详情：判 `SPLIT`，且现状已成立，不改代码。`privileged/driver/net/e1000.rs`（296 行，11 个 `unsafe {}` + 2 个 `unsafe impl Send`）保留 DMA 描述符环安全包装；`e1000_io.rs`（378 行，0 unsafe）保留 MMIO 安全代理；`dma_ring.rs`（88 行）保留硬件 `repr(C)` 描述符。`functions/driver/net/e1000.rs`（458 行，0 unsafe）承载初始化、链路、环配置、收发与 PCI 探测。TCB 读数与 P-05 收口一致（143,477 raw / 88,157 effective / 57.9%），本项无代码改动、无可归因性能变化。回归：`./ci/build.sh all`、`make test-host`（含 e1000 位域/EEPROM/INTx 契约测试）、`bash ci/audit.sh full` `exit=0`，x86_64 QEMU 记录 `e1000: 初始化完成` 与 INTx 接通。试点记录见 `docs/report/privileged-boundary-pilot-p06.md`。

- **P-07 Process 状态矩阵**
  - 描述：完成 Process / Namespace / Seccomp 字段级所有权矩阵与稳态归属。
  - 方案：先评审矩阵，不先改代码；矩阵通过后按稳态归属收口，不拆迁移批次。
  - 状态：[X]
  - 详情：矩阵落 `docs/design/process-state-ownership-matrix.md`。Process 71 字段按 30 组覆盖：`KEEP-MECH` 25 组、`SPLIT` 5 组（`seccomp`、`namespaces`、`rlimit_table`、`cgroup_id`、`numa_policy`）、`DEFER` 0；ThreadGroup 13 字段全 `KEEP-MECH`；Namespace 8 组为 `SPLIT` 6 / `KEEP-MECH` 2 / `DEFER` 0；Seccomp 4 组为 `KEEP-MECH` 1 / `SPLIT` 3 / `DEFER` 0。结论：D 类不做整包搬迁；原 11 组 `DEFER` 按 `DECISION-AK` 改判 `SPLIT`，状态留 privileged、策略入口在 functions，共享 ABI 与逐字段迁移不启动。P-09.1–P-09.4 的既定接线批次已收口（各自遗留边界见 P-09 详情），作为“能力可用”证据保留，不改变归属。本轮不改代码；D 类设计定稿。

- **P-08 全量判决与报告**
  - 描述：完成 320 个生产文件判决，输出审查报告。
  - 方案：按模块汇总 + 逐文件表；报告落 `docs/report/privileged-boundary-audit.md`。
  - 状态：[X]
  - 详情：报告落 `docs/report/privileged-boundary-audit.md`，机器台账 `docs/report/privileged-boundary-audit.csv`（320 行）。判决：`KEEP-MECH` 266、`KEEP-ANCHOR` 43、`DEFER` 8、`SPLIT` 3。8 项 DEFER 为 `mm/numa`、`proc/cgroup`、`proc/rlimit`、`net/mcast`、`driver/hotplug`、`dtb`、`io/iouring`、`crypto/sha256`；共同前置是共享 ABI / 句柄 / 启动期注册。当前树 `loc_raw` 143,477、`unsafe_lines` 2,609、TCB 57.9%。报告正文为提交时快照；P-04 已由 `DECISION-AH` 追认，P-07 全部 11 组已由 `DECISION-AK` 改判 `SPLIT`，P-08 的 5 个文件级 `DEFER`（`dtb`、`sha256`、`hotplug`、`iouring`、`mcast`）仍另行复核，均以本计划为准。

- **P-09 治理缺口接线**
  - 描述：把 P-07 / P-08 已识别但未接线的 privileged 能力接回真实消费路径，不以 `DEFER` 作为终态。
  - 方案：四项独立批次，逐项验收；先接消费路径，不先做跨层类型搬迁；每批保持双架构构建、host、kernel-host、`ci/audit.sh full` 门槛。
  - 状态：[X]
  - 详情：
    - P-09.1 rlimit 检查接线：NOFILE 接 fd 分配（`FdTable` 上限与 `RLIMIT_NOFILE` 取小）；AS 接 mmap / VMA 总量（含 `MAP_FIXED` 替换差值）；NPROC 接 clone/fork 的进程数检查；STACK 接缺页栈扩展策略，因 `#PF` 上下文不能持 `PROCESS_TABLE` 锁，需 per-process 原子缓存，单列设计。验收：超限分别返回 `EMFILE` / `ENOMEM` / `EAGAIN`，并有正/负控制测试。
    - P-09.2 cgroup syscall 分层：5 个 `sys_cgroup_*` 从 `privileged::syscall::dispatch` 迁入 `functions::proc::cgroup`，cgroup 层级/成员状态仍留 privileged；`functions/proc/cgroup.rs` 从 re-export 壳改为策略入口。验收：syscall 编号与返回码不变，privileged dispatch 不再直调 `sys_cgroup_*`。
    - P-09.3 seccomp 过滤器 ABI：`SECCOMP_SET_MODE_FILTER` 解析用户过滤器并构造 `SeccompFilter` / `SeccompRule` / `ArgComparator`；`seccomp_check` 继续在 privileged 求值。验收：空过滤器、非法比较器、超长规则、`no_new_privs` 门槛均有负控制；每 syscall 路径无新增堆分配。
    - P-09.4 NUMA 分配器接线：`select_numa_node` 接入 PMM 分配决策；当前单节点返回 `None`，per-node PMM 是后续前置；`best_alloc_node` 从“无生产调用者”改为被分配路径消费。验收：单节点行为不变，策略查询路径有 host 契约测试，`select_numa_node` 有真实调用点。
    - 用户 2026-12-04 裁定“按照治理工程，这些应该接线”。P-07 的 11 组 `DEFER` 与 P-08 文件级 `proc/cgroup.rs`、`proc/rlimit.rs`、`mm/numa.rs` 纳入本项；其余 5 个文件级 `DEFER`（`dtb`、`sha256`、`hotplug`、`iouring`、`mcast`）另行复核，不在本项范围。
    - 进度：P-09.1、P-09.2、P-09.3、P-09.4 已全部收口（见下条）；本项四项批次完成，其余 5 个文件级 `DEFER` 按上条另行复核，不在本项范围。

- **P-09.1 rlimit 检查接线（NOFILE / AS / NPROC）**
  - 描述：把 `RLIMIT_NOFILE` / `RLIMIT_AS` / `RLIMIT_NPROC` 接回 fd 分配、地址空间增长与 fork/clone 三条真实消费路径；`RLIMIT_STACK` 因 `#PF` 上下文不能持 `PROCESS_TABLE` 锁，单列设计，不在本批。
  - 方案：`FdTable::alloc_fd` 以 `RLIMIT_NOFILE` 与 `MAX_FDS_PER_PROCESS` 取小作为 fd 编号硬上界（分配锁内逐槽判定），并保留计数闸；`MmStruct` 新增 VMA 总量与区间重叠查询，`mmap`（含 `MAP_FIXED` 重叠扣减）、`set_brk`、`mremap` 在插入/扩展前检查 AS；`ProcessTable::used_count` 经 `api::proc_used_count` 门面供 `clone_syscall` 在非线程 clone 前检查 NPROC。超限分别返回 `EMFILE` / `ENOMEM` / `EAGAIN`。
  - 状态：[X]
  - 详情：改动 9 个文件：`privileged/proc/fd_table.rs`（NOFILE 上界、`used_count`、`alloc_fd_bounded`、单测）、`privileged/mm/vma.rs`（`total_vma_bytes`、`range_overlap_bytes`、`set_brk` / `mremap` AS 检查、单测）、`functions/mm/mmap.rs`（`check_mmap_as_limit`、mmap 入口调用、AS 负控制）、`privileged/proc/process.rs`（`ProcessTable::used_count`、单测）、`privileged/proc/api.rs`（`proc_used_count` 门面）、`functions/proc/clone.rs`（非线程 clone 的 NPROC 检查）、`functions/fs/timerfd.rs`（NOFILE 负/正控制；容量用例 32→28 适配默认 `RLIMIT_NOFILE=32`）、`functions/proc/sysinfo.rs`（NPROC 的 EAGAIN 负控制）、`scripts/lock_order_static.baseline.json`（登记测试锁点增量和 `pid_bitmap` 只读点）。测试：`test_fd_table_alloc_respects_limit`、`syscall_create_respects_nofile_limit`、`total_vma_bytes_and_overlap_count_vma_ranges`、`test_mmap_respects_as_limit`、`process_table_used_count_tracks_pid_bitmap`、`test_clone_nproc_limit_returns_eagain`。验证：`./ci/build.sh all` Passed 6 / Failed 0；`make test-host` 0 failed；`make test-kernel-host` 1492 passed / 0 failed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`bash ci/audit.sh full` 全绿。
  - 已知口径：NPROC 按全部已占用 PID 槽位计数（含线程，非按用户/线程组），并发 clone 仍有 check-then-allocate 窗口，进程表满由 `clone_impl` 的 `ENOMEM` 兜底；STACK 未接线，仍需 per-process 原子缓存，单列后续设计。

- **P-09.2 cgroup syscall 分层**
  - 描述：把五个 `sys_cgroup_*` 的 syscall 策略从 `privileged::syscall::dispatch` 迁入 `functions::proc::cgroup`；cgroup 层级、成员迁移、四个资源控制器与全局管理器仍留 privileged，不在本批搬状态。
  - 方案：`functions::proc::cgroup` 从纯 re-export 壳改为策略入口，定义 `sys_cgroup_create` / `destroy` / `attach` / `set_limit` / `get_stat`，参数解释、控制器/统计项编号映射与负 errno 返回码在 functions 完成；privileged 只保留机制类型与 `cgroup_is_initialized` / `cgroup_subsystem` 查询入口。functions dispatch 新增 `dispatch_proc_cgroup` 五臂，privileged dispatch 删除同名五臂。
  - 状态：[X]
  - 详情：改动 5 个生产文件：`functions/proc/cgroup.rs`（策略入口 + 2 个内核单测）、`functions/syscall/dispatch.rs`（`dispatch_proc_cgroup` 接线与迁移清单）、`privileged/syscall/dispatch.rs`（删除五臂与 `EG_CGROUP_*` 导入）、`privileged/proc/cgroup.rs`（删除五个 syscall 包装，保留机制状态）、`privileged/proc/mod.rs`（re-export 收敛为机制查询入口）。新增 `host-tests/tests/cgroup_syscall_layer_test.rs` 三臂结构锁：privileged dispatch 不得再有 `EG_CGROUP_* =>`、functions dispatch 必须持有五臂并调用 functions 侧策略入口、五个 `pub fn sys_cgroup_*` 只在 functions 定义。行为读数：`make test-kernel-host` 1503 passed / 0 failed（含 `proc::cgroup::tests` 2 例）；`make test-host` 1760 passed / 0 failed；`./ci/build.sh all` Passed 6 / Failed 0；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`bash ci/audit.sh full` 全绿（本轮因环境缺失未执行腿数 0，含 QEMU 双架构、UEFI、Lockbud）。
  - 已知口径：`sys_cgroup_create` 仍沿用迁移前的行为，忽略 `name_ptr` / `name_len`，以 `cg_<parent_id>` 生成名称；本批只做分层，不改变用户可见语义。cgroup 状态所有权仍在 privileged，P-09 收口时再回填最终判决。

- **P-09.3 seccomp 过滤器 ABI**
  - 描述：`SECCOMP_SET_MODE_FILTER`（含 `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER, ...)`）从用户空间读取 `struct sock_fprog` 与 `struct sock_filter` 数组，编译成机制侧 `SeccompFilter` / `SeccompRule` / `ArgComparator` 后安装；`seccomp_check` 继续由 privileged 分发前置求值，过滤器求值不搬到 functions。
  - 方案：functions 侧定义 `SockFprog`（16 字节）/ `SockFilter`（8 字节）两个 `repr(C)` ABI 结构，`read_filter_from_user` 逐条 `read_struct_from_user` 解码用户程序，`compile_filter` 用显式栈做符号执行把 cBPF 路径归并成规则与默认动作；privileged 侧只补两处机制能力——`CmpOp::MaskedNotEqual`（承载 `JSET` 与掩码取反）与 `SeccompState::install_filter`（模式兼容 + `MAX_FILTERS` 上限 + 原子切模式），并把 `SeccompAction::from_linux` 由未知回落 `Allow` 改为返回 `Option`，加载侧 fail-closed。`prctl(PR_SET_SECCOMP, 2, fprog)` 把 arg3 透传给 `seccomp_syscall`。
  - 状态：[X]
  - 详情：接受的是 seccomp 常用的 syscall 分派子集（其余形状 `EINVAL`）：`LD W ABS` 只认 `nr`@0 / `arch`@4 / `args[i]`@`16+8i`；`JMP` 只认 `JA/JEQ/JGT/JGE/JSET` 且源必须是 `K`，跳转只许前向且必须落在程序内；`nr` 上只许 `JEQ`（真分支钉 `nr == k`，假分支累积 `nr != k` 并裁掉矛盾路径）；`arch` 按编译期 `AUDIT_ARCH` 常量折叠、不匹配侧整条不可达；`ALU AND K` 只允许把 `args[i]` 变掩码载入，`JEQ` 编译成 `MaskedEqual` / `MaskedNotEqual`、`JGT/JGE` 编译成严格/非严格比较、`JSET` 编译成 `(arg & k) != 0` / `(arg & k) == 0`；`RET K` 严格匹配 `KILL_THREAD/KILL_PROCESS/TRAP/ERRNO/LOG/ALLOW`，未知动作拒绝。上限：`BPF_MAXINSNS` 4096、`MAX_RULES` 256、同时存活路径 1024、单路径参数比较器 16、路径展开预算 65536 步，全部 fail-closed。改动文件：`functions/proc/seccomp.rs`（ABI 结构 + 解码 + 编译 + `prctl` arg3 透传 + 17 例单测）、`privileged/proc/seccomp.rs`（`MaskedNotEqual`、`install_filter`、`from_linux -> Option`、`seccomp_check` 多过滤器取最严动作）。负控制覆盖：空程序、落空到末尾、未载入就比较、未知 action、非法载入偏移、非法 ALU、`nr` 上非 `JEQ`、跳转越界、`BPF_X`、规则超限、指令超限、路径爆炸、`nr` 约束冲突分支、未置 `no_new_privs` 的 `EACCES`、非法 flags、空指针 `EFAULT`、`STRICT` 下拒绝叠加、`MAX_FILTERS` 后 `ENOMEM`。求值路径仍是零堆分配（`seccomp_check` 只做线性扫描与比较，本批未引入分配）。`scripts/lock_order_static.baseline.json` 按工具许可路径刷新：登记 `functions/proc/seccomp.rs::FS_GLOBAL_TEST_LOCK` 6 处，并收缩 wasm/netfilter/route 等已迁走文件的陈旧键。读数：`make test-kernel-host` 1520 passed / 0 failed（kernel-functions 800，含 seccomp 17 例）；双架构 clippy pedantic 0 诊断；`./ci/build.sh all` Passed 6 / Failed 0；`make test-host` 1760 passed / 0 failed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`bash ci/audit.sh full` 全绿（未执行腿 0，含 QEMU 双架构、UEFI、Lockbud、reboot 真重启）。
  - 已知口径：只支持 `flags = 0`（`TSYNC` / `LOG` / `NEW_LISTENER` 未实装，显式 `EINVAL`）；不支持 `BPF_X`、非 `ABS` 载入、`nr` 上的范围比较与 BPF 的 `MISC` 指令；`arch` 折叠按编译目标而非运行期 `seccomp_data.arch` 值（当前内核只跑单架构用户态，与 Linux 单 arch 过滤器同口径）；多过滤器叠加按 `SECCOMP_RET_ACTION` 有符号 32 位取最严，与 Linux `seccomp_run_filters` 一致，但规则级 `ERRNO` 与 `TRAP` 的优先仍按各自 action 值；`install_filter` 的 `ENOMEM` 沿用迁移前的 `MAX_FILTERS` 语义。

- **P-09.4 NUMA 分配器接线**
  - 描述：把 PMM 批量分配入口接回 NUMA 节点选择：`alloc_pages` 在压力决策前调用 `select_numa_node`，把结果回填 `AllocContext::preferred_node`；`best_alloc_node` 从零生产调用者改为被分配路径消费。当前单一全局 buddy 无 per-node 分区，单节点拓扑返回 `None`，分配行为不变。
  - 方案：`privileged::mm::alloc_trait` 保持策略接口形态不变（`select_numa_node` 的返回值由 PMM 回填进决策上下文再交给 `decide_alloc`）；`functions::mm::memory_pressure::PressureAwareAllocPolicy::select_numa_node` 在 `num_nodes() <= 1` 时先短路 `None`（不读 CPU 索引、不取拓扑锁），多节点时用 privileged 只读默认策略 `default_alloc_policy()` 经 `NumaTopology::best_alloc_node` 把当前 CPU 映射为节点号；`NumaMempolicy::new` 改 `const fn` 以支持 privileged 内静态默认策略实例；节点选择结果只作为决策上下文传递，按节点取页仍待 per-node PMM 分区。
  - 状态：[X]
  - 详情：改动 5 个生产文件：`privileged/mm/alloc_trait.rs`（`preferred_node` 契约说明）、`privileged/mm/pmm.rs`（`alloc_pages` 先 `select_numa_node(base_ctx)` 再 `decide_alloc(ctx)`）、`privileged/mm/numa.rs`（`NumaMempolicy::new` → `const fn`；`DEFAULT_ALLOC_POLICY` 静态实例 + `default_alloc_policy()` 只读出口；`best_alloc_node` 与 `effective_policy_for` 注释口径）、`functions/mm/memory_pressure.rs`（`select_numa_node` 实现 + `numa_node_hint` 私有助手 + 2 例内核 host 单测）、`functions/mm/numa.rs`（`mbind` 的 SIMPLIFIED 注释更新）。新增 `host-tests/tests/numa_alloc_wiring_test.rs` 三臂结构锁：PMM 必须调用 `select_numa_node(base_ctx)` 并回填 `preferred_node`，且不得绕过策略直调 `best_alloc_node`；functions 策略必须经 `best_alloc_node(default_alloc_policy(), current_cpu)` 消费并保留单节点短路；默认策略静态实例只在 privileged。新增 `host-tests/tests/numa_alloc_policy_host_test.rs` 3 例策略契约测试：默认策略的 CPU→节点映射、`Bind` 掩码覆盖 CPU 本地节点、单节点回落节点 0。内核 host 单测覆盖：全局单节点/未初始化拓扑下 `select_numa_node == None`、多节点拓扑（本地 `NumaTopology`）CPU→节点映射。验证：`./ci/build.sh all` Passed 6 / Failed 0；`make test-host` 1766 passed / 0 failed；`make test-kernel-host` 1522 passed / 0 failed（kernel-functions 802）；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`bash ci/audit.sh full` 全绿（未执行腿 0，含 QEMU 双架构、UEFI、Lockbud、reboot 真重启）；`python3 tools/check_doc_paths.py` OK；四树 fmt 0 漂移；双架构 clippy pedantic 0 诊断。
  - 已知口径：当前生产形态只有 `numa_init` 的 UMA 单节点（ACPI SRAT 解析未实装，`NumaTopology::add_node` 除单测外无调用者），因此 `select_numa_node` 在生产恒为 `None`，多节点行为以契约测试为准；`alloc_page` 单页快路径沿用 T-02 既有口径，不进入 `decide_alloc` / `select_numa_node`；任务级（`set_mempolicy`）与 VMA 级（`mbind`）策略仍未进分配器——分配上下文可在任意持锁点发生，不能安全取 `PROCESS_TABLE` / mm 锁，需先把进程节点提示改为无锁原子缓存，并与 per-node PMM 分区一并落地；`nearest_free_node` 的 SLIT 距离回退未接入本路径。

### 决策记录

- **DECISION-AB：AGENTS 不变，Q1-Q3 + Q1' 是唯一判据**
  - 描述：本轮不修改 AGENTS；如遇歧义，记录为待裁定，不擅自改规则。
  - 方案：以 AGENTS §4.1 和 `framekernel-paradigm-enforcement.md` §2 的服务对象准则为准；`DECISION-J` 的“机制状态”只用于类型/常量，不自动覆盖策略逻辑。
  - 状态：[X]

- **DECISION-AC：不设 TCB 比例硬目标**
  - 描述：不以 14% / 30% 作为验收；以逐文件判决、C 类试点、D 类矩阵为验收。
  - 方案：保留 TCB 比例作为趋势读数；新增“策略型 / 功能锚点 / 通用机制”分类统计。
  - 状态：[X]

- **DECISION-AD：C 类试点范围**
  - 描述：先做 scheduler/EEVDF、netfilter/route、一个驱动；不同时铺开 Process。
  - 方案：三个切口各自独立验证，任一失败不阻塞其余；全部通过后再评估扩大。
  - 状态：[X]

- **DECISION-AE：A/B 类不重新审判**
  - 描述：通用机制（arch / 页表 / sync / timer / IDT / DMA / IRQ 代理）和功能锚点（FREG / SGEG / EGDF）只做抽查与策略边界审查，不重新论证其存在。
  - 方案：A 类 `KEEP-MECH`；B 类 `KEEP-ANCHOR` 或 `SPLIT`；避免把重审变成全量重构。
  - 状态：[X]

- **DECISION-AF：EEVDF 选择器判 KEEP-MECH**
  - 描述：`pick_eevdf` / `plan_placement` 与 `EevdfRunQueue` 的树账、运行账、运行队列锁、唤醒重调度状态不可分；不是可独立下沉的纯策略。
  - 方案：P-04 不迁选择器，不新增空转 `SchedulerPolicy` 契约；若未来要迁整棵运行队列，先重设计锁/账目所有权与 host 契约测试，另开专项。
  - 状态：[X]

- **DECISION-AG：netfilter/route 推翻 DECISION-J 反转**
  - 描述：netfilter 规则/钩子与 route 表 CRUD/CIDR/syscall 均为 0 unsafe 纯策略；“被 privileged syscall dispatch 调用”是调用位置，不是归属判据，不能替代 Q1。
  - 方案：netfilter 整体迁 `functions::net::netfilter`；route 拆为 functions 策略层 + privileged smoltcp 同步薄层；syscall 分支由 functions dispatch 承接。本决定只覆盖 netfilter/route，不外推到其他 DECISION-J 项。
  - 状态：[X]

- **DECISION-AH：P-04 用户追认 KEEP-MECH**
  - 描述：用户明确选择 P-04 选项 1，追认 EEVDF 选择器保留在 privileged；不按原 B 方案迁移选择算法。
  - 方案：P-04 收口，不改调度器代码；接口化仅在未来“运行队列所有权重设计”专项中重新评估。
  - 状态：[X]

- **DECISION-AI：P-07 第 1 项通过**
  - 描述：用户确认 D 类不做整包搬迁；Process / ThreadGroup / Namespace / Seccomp 的领域状态留在 privileged，策略入口按矩阵已切分的边界处理。
  - 方案：第 2-4 项（`DEFER` 排期、迁移顺序、共享 ABI 设计授权）继续待定；评审全部通过前不进入 D 类代码阶段。该待定状态已由后续 `DECISION-AK` 收口。
  - 状态：[X]

- **DECISION-AJ：未接线能力按治理工程接线**
  - 描述：用户裁定，P-07 / P-08 中已识别但未接线的 privileged 能力（rlimit 检查、cgroup syscall 分层、seccomp 过滤器 ABI、NUMA 分配器消费）应按治理工程接回真实消费路径；`DEFER` 只保留给有明确外部前置且本轮不施工的项，不作为功能缺口的终态。
  - 方案：新开 P-09，四项独立批次、逐项验收；P-07 的 11 组 `DEFER` 与 P-08 的 `proc/cgroup.rs`、`proc/rlimit.rs`、`mm/numa.rs` 不再按“暂不排期”收口，转入 P-09；P-08 报告正文保持只读快照，不追改。
  - 状态：[X]

- **DECISION-AK：P-07 第 2-4 项按稳态归属收口**
  - 描述：用户裁定 11 组 `DEFER` 不做跨层迁移；状态继续留 privileged，策略入口继续留 functions，按 `SPLIT` 稳态归属定稿；共享 ABI 不启动。
  - 方案：矩阵与 P-07 详情改判 `DEFER=0`；0.1 不引入 `proc-abi`、registry 或逐字段/bundle handle，不改 D 类代码；若未来以 TCB 收缩为目标，另按 bundle handle 专项立项。
  - 状态：[X]

### 验收标准

- **台账完整**
  - 描述：320 个生产文件全部有判决、理由、证据；13 个 tests 有归属核对（P-01 快照 321，P-05 删除 netfilter 后为 320）。
  - 方案：用脚本检查台账行数与文件清单一一对应；缺行即不通过。
  - 状态：[X]

- **C 类无无理由 KEEP**
  - 描述：所有 C 类文件要么 `INTERFACE-MOVE`，要么有明确的 `DEFER` 理由；不允许“因为 privileged 直接调用”就 `KEEP`。
  - 方案：审查报告逐条列出 C 类判决；用户抽查。
  - 状态：[X]

- **试点有数据**
  - 描述：scheduler、netfilter/route、驱动试点至少各有一份“TCB 变化 + 性能 + 回归”记录。
  - 方案：每项试点跑双架构构建、host、kernel-host、`ci/audit.sh full`、QEMU；记录基线对比。
  - 状态：[X]
  - 详情：netfilter/route 见 `docs/report/privileged-boundary-pilot-p05.md`（TCB 143,477 / 88,157 / 57.9%，删除 509 行 / 19 个 `pub fn`）；e1000 见 `docs/report/privileged-boundary-pilot-p06.md`（三文件 762 行 / 11 unsafe，functions 侧 458 行 0 unsafe）；scheduler 为判决试点，P-04 判 `KEEP-MECH` 未改代码，TCB 变化 0，未产生性能/回归差异，判决依据与 host 契约测试清单在计划 P-04 条目。

- **D 类有矩阵**
  - 描述：Process / Namespace / Seccomp 的字段级所有权矩阵完成并通过评审。
  - 方案：矩阵列清消费者、锁、生命周期、失败路径、建议归属；按稳态归属收口后进入设计定稿。
  - 状态：[X]
  - 详情：矩阵已落 `docs/design/process-state-ownership-matrix.md`，覆盖 Process 71 字段 / 30 组、ThreadGroup 13 字段、Namespace 8 组、Seccomp 4 组；2026-12-11 用户裁定按 `DECISION-AK` 将 11 组 `DEFER` 改判 `SPLIT`，`DEFER=0`；D 类设计定稿，不进入跨层迁移。

- **不改 AGENTS**
  - 描述：本轮结束时 `AGENTS.md` 无 diff。
  - 方案：用 `git diff -- AGENTS.md` 核对；如发现规则歧义，另开文档记录。
  - 状态：[X]

### 风险与非目标

- **风险 1：服务对象例外被滥用**
  - 描述：把“被 privileged 直接调用”当成永久 KEEP 理由，重审退化为形式。
  - 方案：C 类判决必须回答“能否接口化”；能接口化就 `INTERFACE-MOVE`，不能才 `DEFER` / `KEEP`。

- **风险 2：重审变成比例战争**
  - 描述：审着审着回到“必须 <30% / 14%”，导致范围失控。
  - 方案：本轮不设比例验收；只认逐文件判决和试点数据。

- **风险 3：D 类动到 FREG / SGEG 的锚点**
  - 描述：Process / Namespace / Seccomp 与恢复域、安全判定耦合，整体搬移可能破坏不变量。
  - 方案：D 类先矩阵、后设计、再分批；FREG / SGEG / EGDF 核心机制不动。

- **风险 4：C 类试点性能回归**
  - 描述：trait 化 / safe API 可能带来间接层开销。
  - 方案：每项试点先记基线；回归需在报告中说明原因与是否接受，不静默通过。

- **非目标：不改 AGENTS**
  - 描述：AGENTS 是判据，不是本轮修改对象。

- **非目标：不做全量 OSTD 化**
  - 描述：不把 privileged 重写成 Asterinas OSTD；只做逐文件归属重审和有限试点。

- **非目标：不追求 14% / 30%**
  - 描述：比例只作趋势；不以数字验收。

- **非目标：不拆 FREG / SGEG / EGDF 核心锚点**
  - 描述：功能锚点保留；只切策略/编排。

### 变更历史

> 由 git 提交历史承载；本册不写日期段。
