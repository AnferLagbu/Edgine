# privileged 边界重审基线快照

> 本报告是 `docs/plan/privileged-boundary-reaudit.md` 的 P-01 / P-02 / P-03 启动快照。记录统计口径、总量与模块级 A/B/C/D 初筛，不做逐文件归属判决；逐文件判决在 `docs/report/privileged-boundary-audit.md` 收口。

## 1. 口径

- 快照提交：`119ace87`（`main`）。
- 统计对象：`src/kernel/privileged/` 下的 `.rs` 文件。
- 生产文件：排除 `privileged/tests/` 下的测试文件；测试文件单独计数。
- `loc_raw`：文件总行数；`loc_effective`：非空且不以 `//` 或 `/*` 开头的行。
- `unsafe_lines`：非注释、非属性行中包含 `unsafe` 的行数；`pub fn` 取 `scripts/audit_tcb_ratio.py` 的口径。
- TCB 比例沿用 `scripts/audit_tcb_ratio.py`，`<64%` 只作项目趋势阈值，不作本轮验收目标。

## 2. 总量

| 项目 | 文件 | loc_raw | loc_effective | unsafe_lines | pub fn |
|---|---:|---:|---:|---:|---:|
| `privileged` 生产 | 321 | 144,254 | 88,664 | 2,609 | 3,037 |
| `privileged/tests` | 13 | 6,346 | 5,104 | 29 | — |
| 合计 | 334 | 150,600 | 93,768 | 2,638 | — |

同口径下 `functions` 为 94,421 raw / 63,419 effective，TCB 占比 58.3%，`audit_tcb_ratio.py` 状态 PASS。

计划立项时引用的是 315 个 `.rs`（302 生产 + 13 tests）；P-01 重新取快照后为 334 个（321 生产 + 13 tests）。本报告以当前快照为准，计划中的文件数口径已同步改为 334 / 321。

## 3. Top 10 模块

| 模块 | 文件 | loc_raw | loc_effective | unsafe_lines | 初筛 |
|---|---:|---:|---:|---:|---|
| `mm` | 33 | 22,766 | 13,742 | 492 | A，含 C 热点 |
| `proc` | 32 | 21,730 | 13,784 | 249 | D + C |
| `arch` | 20 | 12,483 | 7,000 | 347 | A |
| `net` | 28 | 12,399 | 7,641 | 257 | C，含 A |
| `driver` | 26 | 10,140 | 6,306 | 101 | C，含 A |
| `timer` | 15 | 8,536 | 5,189 | 195 | A |
| `sync` | 15 | 7,183 | 4,303 | 162 | A |
| `(root)` | 26 | 6,007 | 3,483 | 161 | A |
| `idt` | 9 | 5,688 | 3,694 | 124 | A |
| `egdf` | 10 | 5,643 | 4,075 | 49 | B |

Top 10 合计 112,575 raw，占生产代码约 78%；其余 21 个桶合计约 31,679 raw，见下节初筛。

## 4. 全部模块初筛

| 模块 | 文件 | 主类候选 | 判读 |
|---|---:|---|---|
| `mm` | 33 | A，含 C 热点 | 页表/PMM/slab/VMA/COW/用户拷贝是通用内存机制；`page_fault_policy`、`vma`、`swap` 的策略面待逐文件判定。 |
| `proc` | 32 | D + C | `process`/`namespace`/`seccomp`/`cgroup` 是领域状态；`scheduler`/`eevdf` 是可接口化策略。两者不能整体搬移。 |
| `arch` | 20 | A | 上下文切换、MMU、GIC/APIC、GDT/TSS、异常入口；`arch/aarch64/freg` 的边界另按 B 审查。 |
| `net` | 28 | C，含 A | `netfilter`/`route`/`init` 是策略与编排；`net_device_ops`/`smoltcp_impl`/`wait_queue` 更接近安全代理与机制。 |
| `driver` | 26 | C，含 A | e1000/AHCI/NVMe/virtio/display 设备逻辑按 C；DMA ring、IRQ、MMIO/PIO 代理按 A 保留。 |
| `timer` | 15 | A | clockevent/hrtimer/tick/time_sync 是机制；`sleep`/`wait` 的策略边界待逐文件确认。 |
| `sync` | 15 | A | spinlock/mutex/rwlock/RCU/lockdep/PI mutex，不重新论证其存在。 |
| `(root)` | 26 | A | `userptr`/`vmspace`/`iomem`/`ioport`/`dma_buf`/`page_table`/`dtb` 是 TCB 的安全导出面与硬件代理。 |
| `idt` | 9 | A | IDT 表、异常/IRQ 分发、forensic 统计。 |
| `egdf` | 10 | B | 设备注册/发现/初始化/I/O 入口是功能锚点；`user_driver`/`block_queue` 只审策略与编排边界。 |
| `syscall` | 9 | C + B | 回退分发与 `epoll`/`futex`/`timerfd` 是策略面；ABI 编号与分发契约按 B。 |
| `freg` | 19 | B | 故障恢复锚点；`degrade_policy`/`recovery` 只切策略与编排。 |
| `sgeg` | 12 | B | 身份/能力/会话/审计锚点；`grant`/`session` 的边界单独审查。 |
| `debug` | 6 | A + C | `ftrace`/`kgdb`/`ringbuf` 是调试机制；eBPF 验证器是策略面。 |
| `cpu` | 8 | A | CPU 特性/MSR/TSC/拓扑探测。 |
| `ipc` | 7 | D + C | IPC 命名空间与资源数组是 D；`strategy`/`dynamic` 是 C。 |
| `glue` | 4 | A | 内核内部 C 风格字符串/内存原语。 |
| `pci` | 4 | A | 配置空间访问、总线枚举、MSI、hotplug 硬件代理。 |
| `boot` | 4 | A | Multiboot1/2 启动信息解析。 |
| `klog` | 1 | A | 串口输出与 64KB 环形缓冲区。 |
| `dma` | 3 | A | 一致性 DMA 管理、映射、屏障与统计。 |
| `config` | 10 | A，含 C | 容量/布局常量与启动自检；`sched`/`capacity` 参数是 C 候选。 |
| `smp` | 1 | A | CPU 上线、IPI 与每 CPU 状态。 |
| `io` | 2 | C | `io_uring` 提交/完成策略。 |
| `fs` | 5 | A | privileged 只留 VFS 契约与 `vfs_poll_trait`；具象 VFS 已下沉 `functions`。 |
| `console` | 2 | B | 图形控制台是特性锚点；当前有显式单核调用约束。 |
| `irq` | 1 | A | softirq/tasklet 底部半机制。 |
| `crypto` | 2 | C | 纯 SHA256，无 unsafe；按 Q1 指向 functions，候选下沉。 |
| `sched` | 2 | A | `Scheduler`/`Task` 契约；默认策略在 `proc`，由 P-04 处理。 |
| `mem_alloc` | 3 | A | `FrameAlloc`/`SlabAlloc` trait 契约。 |
| `constants` | 2 | A | TCB 内部常量与超限行为约定。 |

## 5. 复跑

```bash
cd /home/anfer/Projects/Edgine
python3 scripts/audit_tcb_ratio.py
```

逐文件工作台账：`other/target/audit/privileged-boundary-baseline.csv`、`privileged-boundary-baseline.json`（`other/` 为 git 忽略目录，不入库）。台账字段与判决码见计划 P-02。

## 6. 下一步

- P-03 的 C/D 文件级判决并入 P-08 逐文件台账，不在模块级重复展开。
- P-04：先设计 `SchedulerPolicy` / `RunQueueOps` 契约，不直接改调度器实现。
