# EEVDF 跨核有界 lag 时基换算工程计划

> **启动（用户授权）**：2026-12-18，用户批准补上跨核 Wake / Migrate 的时基换算与有界 lag，作为原跨核 EEVDF 饥饿修复的收口项。
> 前置修复：`c989ebf9 fix(sched): 根治跨核 EEVDF 唤醒时基背离导致的饥饿`；缺陷取证见 [net-e2e-tcp-echo-flakiness.md §8](./net-e2e-tcp-echo-flakiness.md)。
> 适用范围：`src/kernel/privileged/proc/{eevdf,scheduler,process}.rs` 与 `host-tests/tests/eevdf_*`、`smp_rq_migration_test.rs`。

---

## 一、背景

`c989ebf9` 修复了跨核 **Wake** 的时基背离，但只做了单向上界封顶，且 **Migrate（负载均衡偷取）** 仍把源核绝对 `vr` 原样投进目的队列：

- 两条 per-CPU 虚拟时基互不相交，`vr` 只有相对本核 `V` 的 lag 有意义；
- 目的核非空时，源 `vr > V_dst` 会把任务落在 `vr <= V` 合格前缀之外，且空核兜底只在 `W_dst == 0` 生效；
- 源 `vr << V_dst` 则可能把无界陈旧信用带入目的核，造成公平性失真。

完整全局虚拟时基需要跨核同步/全局锁，代价与当前 per-CPU 运行队列设计冲突，不在本轮范围。本轮以「相对 lag + 有界截断 + 时基换算」消除绝对值不可比。

## 二、目标

- **G1 跨核 Wake 换算**：按源核相对 lag 换算到目的 `V`；正 lag 最多保留一个新切片，负 lag 按 0 处理，目的非空时入队即合格；同核 Wake 仍保留 E-01 全部语义。
- **G2 跨核 Migrate 换算**：源/目的双锁下用两侧 `V` 把相对 lag 截断到 ±当前 `slice_virt`；目的非空时欠账任务初始不合格距离不超过一个切片，不再永久隐形；空目的队列直接采用原落点作为新时基起点。
- **G3 时基元数据闭环**：`Process` 持久化 `eevdf_last_cpu` / `eevdf_last_avg`；离队（阻塞/冻结）时记录源 `V` 快照；落点/迁移成功后同步回写时基核与目的 `V` 快照，避免后续换算用错时间轴。
- **G4 热路径零新增开销**：唤醒仍单次进程表快照、零远端 rq 锁、零跨核 IPI；迁移只在既有双持锁临界区内计算。
- **G5 回归与门槛**：新增/更新主机回归与源码契约锁，通过七门槛与 QEMU 验证后提交推送。

## 三、方案

- **纯函数 `rebase_cross_cpu_vruntime(vr, src_avg, dst_avg, max_credit, max_debt)`**
  - 定义 `lag = V_src - vr`（正 = 领先信用，负 = 欠账），截断至 `[-max_debt, +max_credit]`，返回 `V_dst - lag`；
  - `vr <= V_src` 时保留 `min(V_src - vr, max_credit)` 信用；`vr > V_src` 时保留 `min(vr - V_src, max_debt)` 欠账；全程饱和运算；
  - 目的队列为空（`W == 0`）没有自有 `V`，由调用方跳过换算、让原落点成为新时基起点。
- **Wake 参数**：跨核 `max_credit = plan.slice_virt`（新建切片）、`max_debt = 0`；同核不调用。
- **Migrate/Requeue 参数**：跨核 `max_credit = max_debt = 当前/计划 slice_virt`；保留有界公平性且等待有界。
- **队列入口分工**：同核/首次落点走 `enqueue`（IC1 floor 对齐 + 凭证透传）；跨核走 `migrate`（插入已换算落点，不能再被目的 floor 二次改写，否则破坏有界 lag）。
- **`place_locked` 接线**：快照带出 `last_cpu` / `last_avg` / 任务 `slice_virt`；`source_cpu` 来自 `src` 或 `last_cpu`；`align_cross_cpu_plan` 在 `plan_placement` 后、`place_barrier` 前换算；屏障延迟支保留原落点交占用者本核按其原时基补投；跨核统一 `migrate`，统一回写 `vr/vd/last_cpu/last_avg`；携带语义下 `vd' = placed + (vd - vr)`。
- **`steal_locked` 接线**：离队前取 `src.avg_vruntime()`；目的 `W != 0` 时用 `rebase_cross_cpu_vruntime(vr, src_avg, dst.avg_vruntime(), slice_virt, slice_virt)`；`vd' = placed + (vd - vr)`；迁移成功后写 `last_cpu = dst_cpu` 与 `last_avg = dst.avg_vruntime()`；切片与 `slice_left` 仍原样携带，不重建。
- **`eevdf_deactivate` 接线**：`rq.dequeue` 前取 `src_avg = rq.avg_vruntime()`，与 `last_cpu = src_cpu` 一起回写；`NO_RQ_CPU` 早退支保持只补时基核、不伪造快照。

## 四、待办

- **T1 纯函数与 Process 字段**
  - 描述: `rebase_cross_cpu_vruntime` + `eevdf_last_avg` 字段/初始化/文档
  - 方案: 替换 `cap_cross_cpu_wake_vruntime`
  - 状态: [X]
- **T2 `place_locked` 跨核 Wake/Requeue 换算 + 屏障分支 + 统一回写**
  - 描述: 源码与注释同步
  - 方案: `PlacementRebase`/`PlacementWriteback` + `align_cross_cpu_plan`
  - 状态: [X]
- **T3 `steal_locked` Migrate 有界 lag 换算**
  - 描述: 双锁内换算 + `vd` 平移 + 时基元数据回写
  - 方案: 如上
  - 状态: [X]
- **T4 `eevdf_deactivate` 源时基快照**
  - 描述: 离队前记录 `last_cpu` / `last_avg`
  - 方案: 如上
  - 状态: [X]
- **T5 主机回归与源码契约锁**
  - 描述: `eevdf_cross_cpu_wake_test.rs` 扩展 Wake/Migrate/边界/负控制；同步 `eevdf_single_time_base_test.rs`、`smp_rq_migration_test.rs` 等旧形状锁
  - 方案: 见下节验收
  - 状态: [X]
- **T6 文档回填与七门槛提交推送**
  - 描述: 更新 net6 追记 §8、本计划状态、提交推送
  - 方案: 按 AGENTS.md 流程
  - 状态: [X]

## 五、验收与验证

- **R1**：源 `V=4.32B`、目的 `V=3.11B`：跨核 Wake lag=0 落目的 `V`；大信用封顶一个切片；大欠账归零；入队即进入 eligible 前缀。
- **R2**：跨核 Migrate 大信用最多领先一个切片；大欠账初始 `placed - V_after <= slice`；目的任务推进一个切片后迁入任务恢复 eligible；`tree_weight` 与 `tree_sum_w_vr` 按换算落点精确守恒。
- **R3**：目的 `W=0` 不换算，原落点立即可运行；同核 Wake 的 E-01 负 lag 测试不变。
- **R4**：源码契约锁定：`place_locked` 快照读取 `last_avg`/`slice_virt`、`align_cross_cpu_plan` 复用快照且不查 `PROCESS_TABLE`、跨核分支走 `migrate`、`steal_locked` 先换算再 `migrate`、`eevdf_deactivate` 先取 `src_avg` 再出队、`Process` 双字段持久化；负控制移除换算调用后必须失败。
- **R5**：`host-tests` 全量、双架构 `cargo check --release`、clippy、三审计、QEMU 双架构与 e2e 全部通过；提交 `fix(sched): ...` 并推送。

## 六、决策记录

- **DECISION（2026-12-18）**：不引入全局虚拟时基/全局锁；采用 per-CPU 相对 lag 有界换算。跨核 Wake 丢弃过期欠账、信用封顶一个切片；跨核 Migrate 保留 ±一个切片欠账/信用。`EevdfRunQueue::migrate` 接受调用方已换算的落点并保持不做目的 floor 二次钳制；IE5 的守恒口径改按换算后落点计（权重和守恒，目的 `Σw*vr` 增量 = `w * rebased_vr`）。

## 七、变更历史

- **2026-12-18**
  - 描述: 立项并启动实现（用户批准）。
  - 方案: 先完成代码/主机回归，再跑七门槛与文档回填。
  - 状态: [X]

***

## 八、交叉引用

- [net-e2e-tcp-echo-flakiness.md §8](./net-e2e-tcp-echo-flakiness.md) — 原始 net6 跨核 Wake 饥饿取证与前置修复。
- [archive/eevdf-scheduler.md](./archive/eevdf-scheduler.md) — E-01/IE5 冻结参考；本轮跨核时基换算是其后的调度器层扩展。
- [AGENTS.md](../../AGENTS.md) — 硬规则 F1-F9 与七门槛。
- `host-tests/tests/eevdf_cross_cpu_wake_test.rs` — 本轮主回归锁。