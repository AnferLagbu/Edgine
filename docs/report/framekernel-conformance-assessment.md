# Edgine 与 Asterinas 框内核定义对照评估

> 结论先行：**Edgine 属于“框内核家族”的结构形态，但不是 Asterinas ATC25 意义上的严格框内核。**
> 它满足“单一地址空间 + 语言级内核内特权分离 + safe services / unsafe framework”的属概念，
> 但不满足 Asterinas 定义中的 **soundness** 与 **minimality** 两个构成性属性：
> TCB 占比 58.3%，且部分本应放在 services 的调度、网络策略、外围驱动与进程状态仍在 `privileged/`。
> 更准确的称谓是 **“纵向切片式、framekernel-inspired 的实现”**，而不是“Asterinas 等价实现”。

| 维度 | 判定 |
|---|---|
| 单一地址空间 + safe/unsafe 两层 | **满足** |
| functions 100% safe、unsafe 集中在 privileged | **满足** |
| Asterinas minimality | **不满足**：TCB 58.3%，TCB > services |
| Asterinas soundness | **未证明/有缺口**：无 Miri 级验证，IOMMU 未实装 |
| 是否框内核家族 | **是** |
| 是否严格 Asterinas 框内核 | **否** |

## 1. Asterinas 的官方定义

Asterinas 的正式定义以 USENIX ATC 2025 论文 §3 为准，APSys 2024 论文给出更早的五条分离规则。

### 1.1 ATC25 的定义

ATC25 §3 的原文结构是：

- 整个 OS 内核在**单一地址空间**内，和宏内核一样；
- 内核逻辑上分成两部分：
  - **OS Framework（OSTD）**：允许 `unsafe`，是唯一的 TCB；
  - **OS Services（Asterinas）**：完全 safe Rust，是去特权半；
- 这种“内核内特权分离”必须同时满足两个属性：
  - **Soundness**：framework 在任何情况下都不产生 UB，包括与 services、用户程序、外设交互时；
  - **Minimality**：一个组件只有“移出 framework 就无法安全实现所需功能，或会破坏 framework 的 soundness”时，才允许留在 framework。

ATC25 §4 把 OSTD 的 API 面压到很小的一组通用抽象：`UserMode` / `UserContext` / `VmSpace` / `Frame` / `Segment` / 同步原语 / `IoMem` / `IoPort` / `DmaCoherent` / `DmaStream` / `IrqLine`。进程、调度、文件系统、网络、IPC、页缓存、外围驱动都在 Asterinas services 侧。

ATC25 §6.2 的 TCB 读数：Asterinas 总代码 75,285 LoC，TCB 10,571 LoC，**14.0%**。

需要强调：**14.0% 是评估读数，不是论文定义的硬阈值。** 不能用“论文没写 14% 是门槛”来回避 minimality；minimality 是构成性属性，“哪些组件必须留在 framework”才是判据，比例只是结果。Edgine 的问题不是“58.3% > 14%”这个数字本身，而是按 minimality 判据，多个可移动组件没有移动。

### 1.2 APSys24 的五条分离规则

APSys24 §1 先给出 minimality principle，再给出五条规则：

1. **分离内核态与用户态 CPU 状态**：用户态寄存器/陷阱可由 services 操作；内核态 CPU 状态必须留在 framework。
2. **分离 typed 与 untyped memory**：内核代码/栈/堆/页表是 typed，必须由 framework 保护；用户页、DMA 缓冲是 untyped，可通过安全抽象交给 services。
3. **分离任务切换与调度**：上下文切换留在 framework；调度策略应可插拔到 services。
4. **分离事件分发与事件处理**：中断/异常注册在 framework；具体处理逻辑可下沉 services。
5. **分离系统设备与外围设备**：APIC/IOMMU 等系统设备留在 framework；磁盘/网卡/GPU 等外围设备只需暴露安全 I/O 代理，驱动在 services；framework 必须启用 IOMMU，防止外围 DMA 破坏内核内存。

这五条不是“建议”，而是 Asterinas 用来判断“什么必须留在 TCB”的可操作判据。

APSys24 原型约 50K LoC，framework 约 20%，支持 130+ syscalls；ATC25 进一步把 TCB 压到 14.0%，支持 210+ syscalls。这个轨迹说明 Asterinas 的“小 TCB”不是一开始就有，而是持续按 minimality 收敛出来的结果。

## 2. Edgine 的实际形态

### 2.1 结构上的确是一个“框”

Edgine 的两层结构是真实的：

- `src/kernel/functions/` crate 根有 `#![forbid(unsafe_code)]`，全树 0 unsafe；
- `src/kernel/privileged/` 是唯一允许 `unsafe` 的 crate，`functions` 通过 safe API 调用；
- 单一地址空间，跨层是普通函数调用，没有 IPC；
- 有 `Frame` / `VmSpace` / `UserMode` / `UserContext` / `UserPtr` / `IoMem` / `IoPort` / `DmaStream` / `IrqLine` 等安全代理；
- 有 6 条安全不变式 I1–I6 和 `audit_functions_boundary.py` 的公开 API 白名单/内部模块黑名单。

所以从“属概念”看，Edgine 不是宏内核原样，也不是微内核；它确实落在 framekernel 的家族里。

### 2.2 但 TCB 的形状是“纵向切片”，不是 OSTD 的“横向薄框架”

`src/kernel/privileged/mod.rs` 的模块表不是 OSTD 式的通用机制清单，而是按子系统纵向切开：

| 模块 | LoC（effective） | unsafe 行 | 性质 |
|---|---:|---:|---|
| `mm` | 22,766 | 492 | 页表/物理内存/分配器/swap/COW |
| `proc` | 21,730 | 249 | 进程控制块、调度器、EEVDF、信号、namespace、cgroup、seccomp、OOMD |
| `arch` | 12,483 | 347 | CPU/MMU/中断底层 |
| `net` | 12,399 | 257 | 网络设备、netfilter、route、smoltcp 适配 |
| `driver` | 10,140 | 101 | AHCI/e1000/NVMe/显示/输入等底层驱动 |
| `timer` | 8,536 | 195 | 时钟/定时器 |
| `sync` | 7,183 | 162 | 同步原语 |
| `idt` | 5,688 | 124 | 中断描述符/异常分发 |
| `egdf` | 5,643 | 49 | 块设备框架 |
| `syscall` | 5,092 | 27 | syscall 机制分发 |

这些模块里，`arch`、`mm` 的页表部分、`sync`、`timer`、`idt` 的分发部分、`dma`/`iomem`/`ioport` 是 OSTD 也会放进 TCB 的通用机制；但 `proc` 的调度器/EEVDF、`net` 的 netfilter/route、`driver` 的 AHCI/e1000/NVMe 底层、`egdf` 的块设备协议，都是**子系统特有的纵向切片**，OSTD 没有这些模块。

对照 Asterinas 0.18.1 的 `ostd/src` 顶层模块：`arch`、`boot`、`console`、`cpu`、`io`、`irq`、`log`、`mm`、`sync`、`task`、`timer`、`util`。没有 `proc`、`net`、`fs`、`driver`、`egdf`。这不是“模块命名不同”，而是**框架的职责边界不同**：OSTD 只做通用机制，Edgine 的 privileged 把每个子系统的机制都切进了 TCB。

### 2.3 量化：TCB 比 services 还大

运行 `python3 scripts/audit_tcb_ratio.py` 的当前读数：

| 指标 | Edgine | Asterinas ATC25 |
|---|---:|---:|
| TCB（privileged） | 144,254 raw / 88,664 effective | 10,571 |
| Services（functions） | 94,421 raw / 63,419 effective | 64,714 |
| TCB 占比 | **58.3%** | **14.0%** |
| unsafe 行 | 2,609 | 论文未给同口径行数 |
| privileged `pub fn` | 3,037 | OSTD API 面远小于此 |
| 项目自设阈值 | **<64%** | 论文目标 14.0% |

两个方向性事实比绝对数字更重要：

- **Edgine 的 TCB 大于 services**（144K vs 94K raw；1.53 倍）；Asterinas 的 services 约是 TCB 的 **6.1 倍**（64,714 vs 10,571）。
- 即使不拿 10,571 的论文 TCB 口径，而拿 Asterinas 整棵 `ostd/src` 约 40,958 行（含测试/注释）来比，Edgine 的 144,254 行仍是它的 **3.5 倍**。所以不是“OSTD 总量更大”，而是 **Edgine 的 privileged 总量更大**。论文的 10.5K TCB 与 OSTD 整棵源码 41K 是两个不同口径；无论用哪个，方向性结论不变。

`scripts/audit_tcb_ratio.py` 的 64% 阈值是项目自己的工程阈值，不是 Asterinas 的 14%。58.3% 能过本项目门禁，但这恰好说明它没有按 Asterinas 的 minimality 目标收敛。

### 2.4 “functions 壳化”：54 个文件只是 re-export

`src/kernel/functions/` 里有 **54 个文件**包含 `pub use crate::privileged...`，其中不少是纯兼容壳：

- `functions/proc/types.rs`：13 行，纯 re-export `privileged/proc/types.rs`；
- `functions/proc/sched_policy.rs`：纯 re-export `privileged/proc/eevdf.rs`；
- `functions/proc/oomd.rs`：纯 re-export `privileged/proc/oomd.rs`；
- `functions/proc/cgroup.rs`、`functions/proc/namespace.rs`：机制状态在 privileged，functions 只做安全入口/兼容；
- `functions/net/netfilter.rs`、`functions/net/route.rs`：同样反向 re-export。

这不是“services 拥有策略、framework 只提供机制”，而是 **TCB 拥有领域类型和策略状态，services 反向借用**。`privileged/proc/process.rs` 1,482 行、`privileged/proc/user_proc.rs` 2,919 行，`Process` 本身就在 TCB；Asterinas 的 `Process` 在 services。

### 2.5 关键政策确实留在 TCB

需要公平地说：Edgine 并非“所有策略都在 TCB”。PMM、Slab、缺页、IPC、framebuffer、FREG 等已经有 functions 侧实现的 policy trait 并注册回 privileged，说明它具备 Asterinas 式 policy injection 的能力。问题在于**最影响 TCB 体量和边界的关键路径被反转回 TCB**，而且领域类型本身也归 TCB。

几个直接违反或部分违反 Asterinas 五条规则的例子：

- **调度策略**：`privileged/proc/scheduler.rs` 3,604 行 + `privileged/proc/eevdf.rs` 1,829 行，包含 EEVDF/DL/RT 的策略、运行队列、抢占判定。`functions/proc/sched_policy.rs` 只是 re-export。Asterinas 把 `Scheduler`/`RunQueue` 作为 OSTD 的注入 trait，策略在 services；Edgine 的 `SchedPolicy` trait 虽然存在，但默认/唯一实现仍在 `privileged`。
- **网络策略**：`privileged/net/netfilter.rs` 509 行、`route.rs` 398 行，策略在 TCB；`functions/net/netfilter.rs` 只是 re-export。
- **外围驱动**：`privileged/driver/storage/ahci.rs` 371 行、`net/e1000.rs` 296 行、`storage/nvme.rs` 400 行，包含设备特有的命令/FIS/队列机制；`functions/driver` 虽有更大的完整驱动（AHCI 2,335 行、NVMe 1,490 行），但 TCB 仍保留了外围设备特有机制。按 APSys24 第五条，外围驱动应通过 `IoMem`/`IoPort`/DMA 代理整体下沉 services。
- **IOMMU**：`privileged` 只有 ACPI DMAR 解析，没有 IOMMU remapping；`docs/plan/v0.1-release-closure.md` 的 D4 明确写“默认保守 DMA 域 + 降级宣称，不在 0.1 做完整 IOMMU remapping；发布说明明确不宣称设备隔离”。这直接使 APSys24 第五条和 6 条不变式的 I6 不能成立。

### 2.6 Soundness 没有被证明

`functions` 的 `forbid(unsafe_code)` 是真实的强保证：services 写不出语言级 `unsafe`。但这只证明“services 不能直接制造语言级 UB”，不证明“framework 的 safe API 都是 sound 的”：

- `privileged` 有 2,609 行 unsafe；`audit_safety_coverage.py` 检查的是 SAFETY 注释覆盖率，不是语义 soundness；
- `docs/explain/spec-engineering.md` 明确写“**miri-tests 已删除**，UB 检测由 Rust 编译期 + 上述审计腿覆盖”；没有 Asterinas 的 KernMiri/Miri 动态 UB 检查；
- I6 的 IOMMU 面未实装，外围 DMA 可以破坏内核内存的路径没有被硬件隔离关闭；
- 因此，Edgine 的 soundness 是“按设计意图和代码审计声称”，不是“已被证明/被动态验证”。Asterinas 的 soundness 也不是形式化证明，但有 OSTD 不变量 + KernMiri 证据；Edgine 目前缺这一层。

## 3. 逐条对照

### 3.1 四条准则

| 准则 | Edgine | 判定 |
|---|---|---|
| Soundness | services 0 unsafe；但 2,609 行 unsafe 的 safe API 语义未被动态验证；IOMMU/I6 未实装 | **未达成/未证明** |
| Expressiveness | 支持进程、FS、网络、驱动、syscall 等富功能 | **达成** |
| Minimalism | TCB 58.3%，TCB > services；调度/网络策略/外围驱动在 TCB | **未达成** |
| Efficiency | 单地址空间 + 函数调用，无 IPC；设计上符合 | **基本达成**（未做对照基准） |

### 3.2 五条分离规则

| 规则 | Edgine 证据 | 判定 |
|---|---|---|
| 内核态/用户态 CPU 状态分离 | I1/I3；`privileged::arch` 内部模块被 functions 黑名单禁止；`UserMode`/`UserContext` safe API | **基本达成** |
| typed/untyped memory 分离 | `Frame`/`VmSpace`/`UserPtr`/`UFrame`/`USegment`；I2/I4 | **形状达成，API 面偏宽** |
| 任务切换与调度分离 | 上下文切换在 `privileged`；但 EEVDF/scheduler 策略也在 `privileged` | **未达成** |
| 事件分发与处理分离 | `IrqLine` + `register_irq_decision` 允许 functions 注册策略；但 `idt::handlers` 仍在 TCB | **部分达成** |
| 系统设备/外围设备分离 | APIC/IOMMU 在 TCB 合理；但 AHCI/e1000/NVMe 底层在 TCB；IOMMU 未启用 | **未达成** |

## 4. 为什么说“不算严格意义，但也在定义内”

### 4.1 在定义内：它满足属概念

如果“框内核”按结构定义：

- 单一地址空间；
- 源码层、语言级的内核内特权分离；
- 一个允许 unsafe 的 framework/TCB；
- 一个禁止 unsafe 的 services 半；
- 跨层普通函数调用，无 IPC；

那么 Edgine 全部满足。它不是“披着框内核名字的宏内核”，因为它真的把 `functions` 的 unsafe 关掉了，也真的有 safe API 边界和 6 条不变式。它属于 framekernel family。

### 4.2 不算严格：它不满足 Asterinas 的构成性属性

Asterinas 的定义不是只有“两层”，而是明确要求 **soundness + minimality**。按这两条：

- **minimality 明确不成立**：TCB 58.3%，且调度与网络策略、外围驱动机制，以及 `Process`/`NamespaceSet`/`SeccompState`/`EevdfRunQueue`/`Netfilter` 等领域状态在 TCB。按 minimality principle，这些组件大多可以像 Asterinas 的 `Scheduler`/`FrameAlloc`/`Slab` 注入一样移到 services；它们留在 TCB 不是“移出就无法实现”，而是“当前实现选择了让 TCB 持有机制状态”。
- **soundness 未证明且至少有一个明确缺口**：I6/IOMMU 未实装，0.1 文档明确不宣称设备隔离；Miri 已删除。Asterinas 的 soundness 是定义的一部分，不是可选项。

因此，**“在定义内”只在属概念层面成立；“严格意义”在种差层面不成立**。更精确的分类是：

> Edgine 是 **纵向切片式 framekernel-like 内核**：有框内核的骨架，但 TCB 是一个按子系统切开的“大特权半”，不是 OSTD 式“小而通用”的框架。

## 5. 根因：不是几个文件放错，而是边界判据不同

Edgine 有一批 `DECISION-J 归属反转`，把原本在 functions 的策略迁回 privileged，理由是“机制持有的数据结构/常量归 privileged”：

- `eevdf.rs`：EEVDF 运行队列是 scheduler 机制状态，故策略迁回；
- `oomd.rs`：OOMD 被 scheduler tick 直接驱动，故迁回；
- `netfilter.rs`：`sys_nf_*` 被 privileged syscall dispatch 直接调用，故迁回；
- `seccomp.rs`：`SeccompState` 是 Process 机制字段，故类型/检查迁回。

这个判据在“TCB 持有状态”的意义上自洽，但它和 Asterinas 的 minimality 判据相反：

- Edgine 问：“这段代码是否操作 TCB 持有的状态？”→ 是，就放 TCB；
- Asterinas 问：“把这段代码移出后，services 还能不能安全实现功能？”→ 能，就必须移出，并为它设计 safe API/不变量。

前者会让 TCB 随着子系统状态一起膨胀；后者会把策略挤到 services，把 TCB 压到通用机制。Edgine 的 58.3% 不是偶然，而是这个判据的必然结果。

另一个根因是**领域类型归属**：`Process`、`NamespaceSet`、`SeccompState`、`EevdfRunQueue`、`Netfilter` 状态都在 `privileged`，functions 只能 re-export。只要类型在 TCB，操作它的策略就很难真正离开 TCB；Asterinas 的做法是让 services 拥有 `Process`/`Scheduler` 等类型，OSTD 只提供 `Task`/`Frame` 等通用句柄和不变量。

## 6. 建议

### 6.1 表述层

在 README/对外材料中，把“基于 Asterinas 框内核架构与范式”改成更准确的两层表述：

- **保留**：“采用框内核家族的单地址空间 + 语言级内核内特权分离”；
- **限定**：“纵向切片式 TCB，尚未达到 Asterinas OSTD 的 TCB 最小化程度”；
- **避免**：“Asterinas 等价实现”“14% TCB”“small and sound TCB”这类会被论文读数直接反驳的说法。

`docs/explain/explain-framekernel.md` 里“privileged ~15K LoC（Asterinas 实测）”必须保持“这是 Asterinas 数据”的限定；`docs/plan/v0.1-claim-ledger.md` 第 14 条已经登记了这个口径风险，发布说明应引用 Edgine 自己的 `audit_tcb_ratio.py` 读数（58.3%），而不是 15K。

### 6.2 工程层（如果目标是严格框内核）

按 Asterinas 的 minimality 判据，优先级从高到低：

1. **调度策略外移**：TCB 只保留上下文切换、`is_running` 不变量、任务生命周期；EEVDF/DL/RT 策略通过 `Scheduler`/`RunQueue` trait 由 functions 实现。Asterinas 已证明这条路径可行。
2. **网络策略外移**：netfilter/route 规则与匹配逻辑移到 functions；TCB 只保留包收发、设备队列和安全代理。
3. **外围驱动机制外移**：AHCI/e1000/NVMe 的设备特有命令/FIS/队列逻辑移到 functions；TCB 只保留 `IoMem`/`IoPort`/DMA/IRQ 代理。
4. **进程策略状态外移**：`Process`/`NamespaceSet`/`SeccompState` 等 ownership 逐步迁到 functions，TCB 只保留 `Task` 句柄和必要的原子状态。
5. **补 soundness 证据**：要么实装 IOMMU remapping 并关闭 I6 缺口，要么在对外口径中明确“不宣称设备隔离”；同时恢复 Miri/KernMiri 类动态 UB 检查，至少覆盖 safe API 的关键路径。

需要提醒的是：**即使把上述策略全部搬出，Edgine 的 TCB 仍会远高于 14%**，因为 `mm`/`proc`/`arch`/`net`/`timer`/`sync`/`idt` 的机制体量本身就在那里。要成为 Asterinas 意义上的严格框内核，不是“搬几个文件”，而是要把 TCB 重新做成“通用机制薄框架 + services 拥有领域类型”的 OSTD 形态；这是一次架构级重构，不是命名问题。

## 7. 证据与复跑

```bash
cd /home/anfer/Projects/Edgine
python3 scripts/audit_tcb_ratio.py
```

当前读数：`privileged 144,254 raw / 88,664 effective`，`functions 94,421 / 63,419`，`TCB ratio 58.3%`，`unsafe 2,609`，`pub fn 3,037`。

论文：

- `other/papers/asterinas-framekernel-atc25.pdf`，USENIX ATC 2025，§3/§4/§6.2。
- `other/papers/framekernel-definition-apsys24.pdf`，APSys 2024，§1/§3。

代码证据：

- `src/kernel/functions/mod.rs` 的 `#![forbid(unsafe_code)]`；
- `src/kernel/privileged/mod.rs` 的模块表；
- `src/kernel/privileged/proc/{scheduler.rs,eevdf.rs}`；
- `src/kernel/privileged/net/{netfilter.rs,route.rs}`；
- `src/kernel/privileged/driver/{storage/ahci.rs,net/e1000.rs,storage/nvme.rs}`；
- `src/kernel/privileged/dma/`（无 IOMMU remapping）；
- `docs/plan/v0.1-release-closure.md` 的 D4；
- `docs/plan/v0.1-claim-ledger.md` 第 14 条；
- `docs/explain/spec-engineering.md` 的“miri-tests 已删除”。

## 8. 一句话总结

**Edgine 有框内核的“框”，但框里装的是纵向切开的整个特权半，而不是 Asterinas 的 OSTD 薄框架；它属于框内核家族，但不是 Asterinas 严格定义下的框内核。**
