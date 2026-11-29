# tick 停摆根治工程

> **状态: 已结案（2026-11-29）。本文件是排查过程的历史记录与证据链，不是待执行计划。**
>
> - 停摆已由 **F-A2**（`syscall_entry` 入口/出口 KPTI 中间态收口）根治，
>   见 `tick-stall-architecture-verdict.md` §二十八 与 `stall-external-brief.md` §9。
> - **§四「批次 0–4」与 §五「提交拆分」已作废**：那套方案建立在"续期前移 / 停机前
>   装填自检 / 硬件周期模式"的假设上，实测根因不在定时器侧，照它执行是走回头路。
> - **§九 的勾选清单已作废**，不再维护。
> - 仍有效并被他文引用：§0.7–§0.11 的入口/出口状态机分析与三条前置查证（证据链）。
> - 更早的 §一「三处主体错配」已被实测推翻，保留作历史记录；现行定性见 §零。

## 零、定性更正（本轮实测，推翻"hlt 睡死"）

### 0.1 用外部视角看 cpu0，看到的不是 `hlt`

停摆后由 QEMU HMP 从**宿主机侧**读 vCPU 状态（`info registers` + `info lapic`，现场 `/tmp/lw_r11.lapic.txt`）:

```text
CPU#0  RIP=ffff80000012b42c  RFL=00000083 (IF=0)  HLT=0  CPL=0
       CR2=ffff8000001b5725  CR3=000000001f304000      ← 用户页表
LVTT   0x30 one-shot vec48      Timer initial=95136 current=0
ISR    (none)                   IRR 48
```

`0x12b42c` 是 `isr14`(#PF) 入口，`CR2` 与故障 RIP 相同 ⇒ **取指 #PF**。`CR3=0x1f304000` 是 KPTI 的用户 PML4，内核正文不在其中。`HLT=0`。

`nm` 定位 `0x1b5725` = `IdtManager::instance`（12 字节），即 `exception_handler` 的第一条 `call`（`0x12b0c4`）。

### 0.2 `-d int` 给出完整因果链

失败样本（`/tmp/qint_fail_2.log`）中第一次内核态 #PF 之前:

```text
14294: v=02 (NMI) cpl=0 IP=0008:ffff80000012b42c CR3=000000001f29c000  ← 已在 isr14 入口, CR3 仍是用户页表
14295: v=0e (#PF) cpl=0 IP=0008:ffff8000001b5725 CR2=ffff8000001b5725  ← 在 IdtManager::instance 取指
之后同一行无限重复
```

`0x12b42c < isr14 < 0x12b434`，桩体只有 `cli; jmp isr_common` 两条指令。`isr_common` 的 KPTI 切换（`boot/isr.asm:106`）是:

```asm
cmp word [rsp+24], 0x23     ; 用"被打断现场的 CS"判断是否来自用户态
jne .isr_no_kpti_enter      ; CS=0x08 即认为"已在内核页表", 跳过切换
swapgs
... mov rax, [gs:KERNEL_PML4_OFF]; mov cr3, rax
```

### 0.3 根因: KPTI 入口存在"CS 已是内核、CR3 仍是用户"的窗口

1. 用户态 #PF（`0x40e71a`，CR2 在用户栈上）→ CPU 进入 `isr14`，此时 **CS=0x08 但 CR3 仍是用户 PML4**；
2. `isr_common` 距 `mov cr3` 还有约 10 条指令，这个窗口里 **CS 判定已经失效**；
3. NMI 正好落进该窗口（NMI 不可屏蔽，只有它能进）→ 走 `.isr_no_kpti_enter` 分支，**带着用户 CR3** 调 `exception_handler`；
4. `exception_handler` 第一条 `call IdtManager::instance` 在用户 PML4 下不可取指 → #PF；
5. 这个 #PF 的现场 CS 也是 0x08 → 仍跳过 CR3 切换 → **再 #PF → 无限循环**。

循环一旦成立，该核**任何**中断（timer / IPI / NMI）进来都在同一条 `call` 上取指失败 —— 这同时解释了本轮 §35 里"`nmi` 计数与 `c0` 同一时刻冻结、`ne==nx`"那条硬事实：不是 NMI 没送达，是 **NMI 处理器自己也跑不起来**。

### 0.4 与"睡死"旧结论的关系

旧结论来自 gdb 采样到 `idle_entry` 的 `sti;hlt;jmp` + 内核 CR3。两者不矛盾: 那是**另一个样本/另一个构建**的状态。本样本的寄存器是宿主机侧一次读出的原子快照，且与 `-d int` 的因果链自洽，判据强度高于此前的 gdb 两帧采样。`[HB] h0=71/70` 也不再是"睡死"证据 —— 差值 1 只说明"最后一次 hlt 之后 hlt_exit 尚未执行"，中断恰好在这两条指令之间到达。

### 0.5 修法（未落地，先定形状）

- **F1（根治）**: 把 CR3 装填改成**无条件、幂等**，CS 判定只用于 `swapgs` 与保存用户 CR3。嵌套进入时 `mov rax,[gs:KERNEL_PML4_OFF]; mov cr3,rax` 重复执行无害 —— 窗口消失，第 3 步不再走错分支。五个入口（`isr_common`/`irq_common`/`syscall_entry`/`isr0x82`）同族，需一起改。
- **F2（必须同时确认）**: 出口路径的 `swapgs` 与 `mov cr3` 顺序。若出口先 `swapgs` 再切 CR3，则"CS=0x08 + 用户 GS"是另一个窗口，F1 的 `[gs:...]` 会在那里读用户内存。**这一点没查清之前不动汇编** —— 本仓已有"裸写 ICR 5/5 打死系统"的前科。
- **F3（失败即响）**: 内核态取指 #PF（`CR2 == RIP`）应 panic 并打印现场，而不是返回重试。当前形态把一次可诊断的故障放大成静默停摆，这一条独立于 F1 都该做。

### 0.6 A/B 结果（已做，改一个开关即可复现）

在 `hardlockup` 里加入 `TRIGGER` 位与 `arm_observe_only()`：`ARMED=1` 保留全部记账与每拍采样，但**不写 CMOS PIE、不写 IOAPIC GSI8**，且 `rearm_irq()` 因 `TRIGGER=0` 直接返回。这样把"NMI 投递"与"采样开销"拆成两个自变量。

| 配置 | NMI 触发 | 每拍采样 | 结果 |
|---|---|---|---|
| 现状（`arm()`） | 有 | 有 | **5 / 24 失败**（≈21%: 10 轮 1 失败、8 轮 1 失败、`-d int` 6 次 3 失败） |
| 只观测（`arm_observe_only()`） | 无 | 有 | **10 / 10 通过** |
| 全关（`arm_disabled_ab()`） | 无 | 无 | **16 / 16 通过** |

结论两条:

1. **采样开销无罪** —— 只观测模式把每拍 10 次 MMIO 读全开着，26 轮 0 失败；
2. **NMI 是触发器** —— 关掉它，20% 的失败率直接归零（p≈0.02～0.1，量级足够，且与 §0.2 的因果链互相印证）。

镜像已恢复成 `arm()` 基线（工作树回到"可复现故障"的状态），`arm_observe_only()` 保留在源码里，供回归时再切。

---

## 一、三处主体错配（已被 §零 推翻，保留作历史记录）


已证事实（本轮，不再重复推导）：

1. 停摆是**单核**的 —— 失败样本 `c0` 冻结、`c1` 稳定 1000 Hz；"串口整体静默"是心跳由 cpu1 打印造成的错觉。
2. cpu0 **睡死而非死锁** —— gdb 两次采样 RIP 不动，落在 `idle_entry` 的 `sti; hlt; jmp` 循环，`rflags=0x283`（IF=1），`cr3` 为内核 AS。
3. **NMI 同时停** —— `nmi` 计数与 `c0` 同刻冻结，`ne == nx` 恒等，排除"NMI 处理器卡死"。
4. **死前 0.1 s LAPIC 健康** —— 最后一帧 `EN=1 / AS=1 / LVT 未屏蔽 / mode=COUNT`。
5. 新口径复现率: 8 次独立启动 3 失败。

由此定位三处结构缺陷，都不是"写错一行"，是**职责放错了主体**：

**缺陷 A·续期排在可能不返回的工作之后。**
`rearm_local()` 是 `timer_tick_handler` 的最后一条语句（`timer/irq.rs:72`），前面夹着 `net::poll_network()` 与 `scheduler_tick()` —— 两者都要取锁、都可能长阻塞或异常返回。而"续期"是**每拍都必须成功一次**的动作：丢一次，该核此后不再有 timer 中断。
`irq.rs:70` 为尾部放置给出的理由是"周期从本轮工作完成起算，不被本轮耗时吃掉" —— 该理由已被 `rearm_local` 自身否证：它按 `EXPIRY + period` 推进（`timer/clockevent.rs:378`），不按 `now + period`，因此**挪到入口不改变周期**。这条注释是本次前移的合法依据。

**缺陷 B·停机无条件。**
`idle_entry`（`proc/scheduler.rs:388`）是无条件 `sti; hlt` 循环，不检查"下一拍是否已装填"。A + B 合成:**一次续期丢失 = 该核永久停机**。

**缺陷 C·检测主体是被检测者。**
`stalled()`（`timer/hardlockup.rs:301`）由收到 NMI 的那颗核判断**自己**；而 GSI8 的 NMI 目的地钉死 BSP（`hardlockup.rs:238`）。cpu0 正是 BSP —— 受害者同时是观察者和触发目的地。这与 Windows `CLOCK_WATCHDOG_TIMEOUT`、Linux RCU stall 的方向相反：那两者都是**活核判死核**。

结论: 是架构问题。要根治的不是"某条指令写错"，是"谁承担续期、谁承担判断"。

## 二、为什么下一刀不是"再加日志"

本工程已经作废过三套判据（等 `TIDCLEAR PASS`、300 轮 0 复现、tick 不推进 + 串口 12 s 静默），共同点都是**观测点选错**：心跳在 tick 入口打印，`tc0` 必然是 0 或接近满，无论续期成没成都长这样。所以第一批任务是把观测点搬到有判别力的位置，否则后续每一次 A/B 都得不到可证结论。

## 三、验收口径（先定判据，再谈实现）

| # | 判据 | 观测点 | 阈值 | 观测主体 |
|---|---|---|---|---|
| V1 | 停摆 | `TICKS[c]` 不推进 | 墙钟 2.5 s | **另一核**（旁检） |
| V2 | 续期健康 | 续期尾部 `TMICT` 回读 | `∈ (0, counts_per_tick]` | 本核 |
| V3 | 真阳性 | `selftest_spin(4000)` 制造停摆 | 另一核 ≤3 s 报出 | 旁检 |
| V4 | 误报 | 健康运行 30 min | 0 条 `[STALL]` | 旁检 |
| V5 | 回归 | 新口径 200 轮 + 旧口径 300 轮 | 0 停摆 / 0 复现 | 脚本 |
| V6 | 不退化 | `[SCHED] SNAP END` 时刻 | ≥9.5 s 基线 ±10% | 脚本 |

V2 是新增的：现有 `[HB]` 的 `ed0/tc0` 在 tick 入口采，**无判别力**。

## 四、批次

### 批次 0・观测归位（无行为改动，0.5 天）

**0.1 双点采样。** `note_tick` 入口采一帧（"中断到达时的定时器状态"），`rearm_local` 尾部 `write_expiry` 之后采一帧（"装填后的状态"），每拍都采。新增读回: `ISR`(0x100)、`IRR`(0x200)、`TPR`(0x80)、`TMICT`(0x380)。现有 `snapshot_apic` 只读 4 个寄存器且 100 拍一次，够不着致命那一拍。

**0.2 `hlt` 进/出计数。** `idle_entry` 在 `sti; hlt` 前后各一次 per-CPU 原子自增，心跳打印 `hen/hx`。差值恒为 1 即"睡死后没醒过"，把"睡死"钉到指令级。

**0.3 有界 IPI 探针（判定实验，可关）。** cpu1 每 100 ms 向 cpu0 发 fixed 投递 IPI（专用向量，不经调度），发送前轮询 **ICR bit12**，超 100 µs 放弃并单独计数；cpu0 的处理器只自增一个计数并 EOI。这是分清"只有 timer 死"与"LAPIC 整体失聪"的唯一手段。**必须带 bit12 轮询**：裸写 ICR 已实测 5/5 打死系统（与本轮 §34.4 同因）。

判读表（批次 1/3 的选型唯一依据）:

| 现场 | 结论 | 去向 |
|---|---|---|
| 装填尾部 `TMICT ∈ (0, period]`，此后无 tick | 装填成功、未投递 | (b) → 批次 3 |
| 装填尾部 `TMICT == 0` 或 `== u32::MAX` | 装填失败 / 被截到极长单次 | (a) → 批次 1 |
| `ISR` bit `0x30` 常驻 | 该向量未 EOI | 查 EOI 路径 |
| `TPR > 0x30` | 优先级闸门被抬高 | 查 TPR 写点 |
| IPI 探针能唤醒 cpu0 | LAPIC 能投递 fixed，只有 timer 失聪 | (a) |
| IPI 探针不能唤醒 | LAPIC 整体失聪 | (b)，批次 3 是唯一根治 |

验收: 3 个失败样本各自落到表中某一行。**若出现表外组合，不加修复，先补观测** —— 这是本工程唯一允许"停下来"的条件。

### 批次 1・结构修复: 续期前移 + 停机前自检（0.5 天）

**1a 续期前移。** `rearm_local()` 移到 handler 入口（紧跟 `on_timer_interrupt()`，在 `net`/`sched` 之前）。周期语义不变（见缺陷 A 的论证）。收益: 把"尾部不执行 → 永久停 tick"整类消掉；handler 超时则下一拍在 IRR 里合并，最多丢一拍，现状是永久丢。

**1b 停机前自检。** `idle_entry` 在 `hlt` 之前 `cli` 包一段检查: 读本核 LVT + 当前计数，若 `mode == COUNT` 且未屏蔽 且计数为 0（已到期且未装填）→ 当场重装一个 period，并自增 `idle_rearm`。收益: 把"永久睡死"降级为"最多丢一拍"。
注意: 检查必须在 `sti; hlt` **之前**、且不能插进那条融合 asm 内部（融合本身是现有正确设计，`scheduler.rs` 注释已说明理由）。

**可证伪预测**: 若主因是"尾部未执行"，V5 应直接归零；若不归零，主因在 LAPIC 侧，转批次 3。**预测被否证也是结论**，写入报告。

验收: V2 成立、V5 通过、V6 不劣化。

### 批次 2・检测归位: 旁检（1 天）

**2.1** 每核在自己的 tick 里每 100 拍检查**另一核**的 `TICKS` 与 `LAST_NS`，超 2.5 s 未推进 → 打印 `[STALL] victim=0 by=1 seen=... snap={isr,irr,tpr,tmict,lvt}`。不依赖 IPI、不依赖 NMI，受害者无从致盲。

**2.2 打印必须可失败。** console/klog 取锁改为 `try_lock` + 有界自旋，失败则退化为不取锁的裸串口写。**这是硬约束**：受害者可能死在 console 锁里，看门狗若在锁上无限等，自己会把系统变成静默 —— 正是本轮 §34.4 那类自伤。

**2.3** NMI 保留为**采样通道**（能到就多一份现场），不再作为判据的唯一来源。`POKE_INTERVAL` 维持 0。

验收: V1/V3/V4 全过；外加一次"受害者持锁停摆"演练 —— 人为让 cpu0 持 console 锁空转，cpu1 仍须报出。

### 批次 3・模式根治: LAPIC 硬件周期（0.5–1 天）

新增 `MODE_PERIODIC`: 启动时写一次 LVT bit17 + 初值，此后硬件自装填；`rearm_local()` 退化为 `TICK_DELIVERED++` 与漂移记账，不再写硬件。`apic.rs` 的 `TimerMode::Periodic` 与 `LVT_TIMER_PERIODIC` 已存在，缺的只是模式选择与 `hardware_mode()` 的映射。

依据: Linux `CONFIG_HZ_PERIODIC` 走的就是这条路（`setup_APIC_timer` 的 `TICKDEV_MODE_PERIODIC`）；`tsc-deadline=False` 的机器上，这是唯一的"零续期"选项。
代价: 失去 tickless。当前 tickless 无生产消费者（`auto_continue` 取证显示 `ac0/ac1` 恒为 1），代价为零；将来要做 `NOHZ` 时再按核切回 one-shot，模式是每核状态，不冲突。

与批次 1 的关系: 1a 是 one-shot 下的兜底，3 是让"续期"这个动作不存在；两条都上，1a 成本接近零。

验收: tick 率误差 <0.1%（`get_uptime_ns` 与 `TICKS` 比值）、V5、`[HB]` 的 `ac0/ac1` 语义改写并标注。

### 批次 4・降级（可选，需单独批准，1–2 天）

判定停摆核 → 标 offline、迁走任务、不再投递。等价 Linux `cpu_down` / Windows processor parking。要动 runqueue 归属与迁移协议，**超出"不改调度语义"的边界**，默认不做，仅在批次 3 之后仍有残余停摆时才提。

## 五、提交拆分

| # | 提交 | 内容 | 可独立回退 |
|---|---|---|---|
| 1 | `fix(x86_64): 内核入口清 DF` | `SFMASK_CLEAR` + 五入口 `cld` + `PendingReports` 整块清零（已完成，20/20） | 是 |
| 2 | `feat(timer): 续期前移与停机前装填自检` | 批次 1a/1b | 是 |
| 3 | `feat(timer): LAPIC 硬件周期模式` | 批次 3 | 是 |
| 4 | `feat(watchdog): 旁检停摆报告与失败安全打印` | 批次 2 + 批次 0 的双点采样/`hlt` 计数 | 是 |
| 5 | `chore(scripts): 压测保活判据` | `thread_stress_test.sh` 的 `HOLD` | 是 |

**明确排除**（取证配置，不进上述任何提交）: AP disable、GfxConsole SMP gate、`iretq` 末帧校验、`copy_kstack` fail-closed。建议单列 `debug(forensics):` 一支，或长期留在工作树。

## 六、边界（不做）

- 不改 `THREAD_STRESS_TIMEOUT`、`-M q35 -m 512 -smp 2`、`-cpu`、E-4、调度语义。
- 不恢复 NMI IPI 互戳作判据（改写后也只作采样）。
- 不把 `net::poll_network()` / `scheduler_tick()` 移出 hardirq —— 那本身是长尾来源，属另一个工程，需单独立项。本册只保证"它们失败不再致命"。

## 七、什么叫"根治"

不是 200 轮 0 复现。三条同时成立:

1. **机理上不存在"每拍都必须成功的续期"**，或它失败也不致命（批次 1 + 3）；
2. **任何残余停摆在 3 s 内由非受害者报出并带现场**（批次 2）；
3. 第三方口径下 200 轮 0 停摆、30 min 0 误报（V5/V4）。

只做到 3 不叫根治，那叫"这轮没复现" —— 本工程前面已经栽过两次。

## 八、工作量

批次 0–3 加回归合计约 3.5–4 个工作日；批次 4 另计 1–2 天。

## 九、状态

> **已作废**：问题由 F-A2 修复（见 `tick-stall-architecture-verdict.md` §二十八），
> 下列批次不再执行，清单仅保留当时的推进顺序。

- [x] 批次 0・观测归位（已完成，并据此推翻"hlt 睡死"）
- [ ] 批次 0 判读：定性落到表中某一行
- [ ] 批次 1・续期前移 + 停机自检
- [ ] 批次 2・旁检与失败安全打印
- [ ] 批次 3・硬件周期模式
- [ ] 批次 4・降级（可选，待批准）
- [ ] 提交拆分 1–5 与门禁（`ci/build.sh all`、`ci/audit.sh full`、host-tests、QEMU boot）

---

## 0.7 入口/出口状态机全表（F2 结论，2026-11-28）

### 0.7.1 判定依据

当前所有入口靠 **被打断现场的 CS** 判断两件事，出口靠固定顺序做两件事：

- 入口（`boot/isr.asm`）：`cmp word [rsp+24], 0x23; jne .isr_no_kpti_enter` →
  CS=0x23 才 `swapgs` 并 `mov cr3,[gs:KERNEL_PML4_OFF]`。**CS 与 CR3 被当作同一件事。**
- 出口（`isr_common` 尾部）：`cmp word [rsp+8],0x23` →
  `push rax; mov rax,[gs:USER_PML4_OFF]; mov cr3,rax; pop rax; swapgs`。
  **先切 CR3，后 swapgs。**
- 用户入口（`proc/switch.asm::user_entry_trampoline`）：`mov ds/es/fs/gs, 0x23` 之后才 `mov cr3,[rel user_entry_cr3]`。
  **先换 GS，后切 CR3。**
- 任务出口（`proc/switch.asm::kpti_exit_trampoline`）：从 iretq 帧取 CR3 直接 `mov cr3`，此处不 swapgs（swapgs 已在更早的 `switch_to` 里按 `cs==0x23` 做掉）。

### 0.7.2 三个窗口（都是"CS=0x08 但 GS/CR3 不配套"）

| 窗口 | 位置 | 那一刻的 (CS, GS, CR3) | NMI 落进去的后果 |
|---|---|---|---|
| **W1 入口** | stub 入口 → `mov cr3` 之前（约 10 条） | (0x08, 内核, **用户**) | 跳过 CR3 切换 → `call exception_handler` 用用户页表取指 → #PF 自旋。**已实测命中** |
| **W2 中断出口** | `mov cr3,user` 之后 → `swapgs` 之前（3 条） | (0x08, 内核, **用户**) | 同 W1，形态完全一致 |
| **W3 用户入口** | `mov gs,0x23` 之后 → `mov cr3` 之前 | (0x08, **用户(GS base→0)**, 内核) | 入口走 CS 判定 → 不 swapgs → `[gs:KERNEL_PML4_OFF]` 读 **用户内存/地址 8** → `mov cr3` 装入垃圾 |

W3 是本次纠察的新发现，也是最危险的一条：它不需要 NMI 与 KPTI 组合，**只要一次普通中断落在 `user_entry_trampoline` 的这两条指令之间**，就会用 0x8 处的值去写 CR3。

### 0.7.3 结论：错的不是某个偏移，是"代理变量"

三处窗口的共同点：用 **CS** 代理 **GS 状态**，用 **CS** 代理 **CR3 状态**。而 CS 在整段内核代码里恒为 0x08，这两个代理在窗口内同时失真。因此：

- 只改 W1（无论换多少次判断方式）都不够；
- 正确的不变量是：**入口必须能从机器自身的真实状态收敛到内核状态，且该收敛不依赖 GS、不依赖 CS、幂等。**

### 0.7.4 修法：两个自描述来源，互不依赖

| 需要判断 | 现状（代理） | 改为（真实来源） | 可行性 |
|---|---|---|---|
| 要不要换 GS | CS==0x23 | `rdmsr 0xC0000101`（IA32_GS_BASE），**`==0` 即用户 GS** | 已证：用户 GS base 恒为 0（见 0.7.5-①） |
| 要不要换 CR3 | CS==0x23 | `mov rax,cr3; and rax,~0xFFF; cmp rax,[KERNEL_PML4_ABS]`，不等即用户表 | 已证：低 12 位是 PCID（PCIDE=1），掩码后内核表与任何用户表必不相等（见 0.7.5-②） |

配合一个**固定映射的全局** `KERNEL_CR3_ABS`（不经过 GS）。已核实：`gdt.rs:930` `ap.syscall.kernel_pml4 = bsp.syscall.kernel_pml4` —— **全 CPU 共用同一内核 PML4**，故单个全局值成立。

这样五个入口统一成同一段前置：

1. `rdmsr 0xC0000101` → 若在高半区，GS 已正确，跳过 `swapgs`（W3 被覆盖）；
2. `mov rax,cr3` → 若无 PTI 位，CR3 已正确，跳过换表（W2、W3 被覆盖）；若有，从 `KERNEL_CR3_ABS` 换入（不碰 GS，W1/W2 被覆盖）；
3. 之后才允许 `[gs:...]`。

代价：每次入口 1 次 `rdmsr`（~25 周期）。1kHz tick × 2 核可忽略；若今后在意，可退化为"per-CPU 标志 + 该标志在窗口内被两端同向写"，但那又会引入新窗口，不建议。

### 0.7.5 前置已查清（2026-11-28，两条都消解）

**① GS 判定可以精确，不需要地址区间猜测。**
- `cpu/mod.rs:712-719` 的 CR4 只置 OSFXSR(9)/OSXMMEXCPT(10)/SMEP(20)/SMAP(21)，**FSGSBASE(16) 未开** → 用户态无法执行 `wrgsbase`；
- `syscall/dispatch.rs:553`：`ARCH_SET_GS` / `ARCH_GET_GS` 一律返回 `EINVAL` → 内核从不给用户设非零 GS base；
- `proc/switch.asm` 的用户入口用 `mov gs, 0x23`，该选择子 base=0。
→ **用户态 GS base 恒为 0**，故 `rdmsr 0xC0000101; test rax,rax; jz 需要 swapgs` 是精确判定，无启发式。

**② 不需要 PTI 标记位，也不需要动页表。**
- `cr3_with_pcid()`（`kpti.rs:120`）= `pml4_phys & 0x000F_FFFF_FFFF_F000 | pcid`，PCIDE 已开 → 低 12 位是 PCID（`PCID_KERNEL=1`、`PCID_USER=2`）；
- 内核 PML4 与任一用户 PML4 是**不同的物理页**，掩掉低 12 位后必不相等 → 直接做掩码比较即可，不必在 CR3 里塞标记位；
- 换表目标 `KERNEL_PML4_ABS` 需要一个**不经过 GS** 的固定地址副本。核实：`gdt.rs:930` `ap.syscall.kernel_pml4 = bsp.syscall.kernel_pml4` → **全 CPU 同一内核 PML4**，单个全局值成立。

**③ `KERNEL_PML4_ABS` 放哪：与 `USER_CR3_SAVE` 同页（已证可读可写）。**
- `kpti.rs:846-874` 把 `USER_CR3_SAVE` 所在页逐页映射进每份用户 PML4（supervisor，剥掉 USER 位）；
- `isr.asm:118` 在 **CR3 仍是用户表**时就写 `mov [USER_CR3_SAVE], rax` 并正常工作 → 该页在用户页表下**可写**已是既成事实；
- 做法：在 `isr.asm` 里用 `align 4096` 把 `USER_CR3_SAVE` 与 `KERNEL_PML4_ABS` 放进**同一个 4KB 页**，保证同页映射，避免依赖链接器把两个 .bss 符号排在一起。

**④ 改写时必须保留的既有语义（别顺手改掉）。**
- 入口 `isr.asm:112-118`：先 `mov rax,cr3; mov [USER_CR3_SAVE],rax` 再换表 —— 这段顺序必须保持（换成新判定后，仍要在**换表前**把用户 CR3 存下来）；
- `USER_CR3_SAVE` 是单槽全局，SMP 下双核会互相覆盖 —— **既有缺陷**（`page_fault.rs:260` 已因此改用 PCB cr3），本次不引入也不负责修；
- 现有 prologue 靠 `[rsp+24]` 定位 CS（stub 已先压 int_no+err_code）。新 prologue 要 `push rax/rcx/rdx` 后再 `rdmsr`，帧偏移会整体移动；既然不再读 CS，这个耦合正好一并消失。

**⑤ W3 必须同批修**：`user_entry_trampoline` 的 `mov gs,0x23` 与 `mov cr3` 之间只有 2 条指令，但**不需要 NMI 就能崩**。修 W1 不修 W3 = 三个洞只堵一个。

**验收判据（新增 V7/V8）**：
- V7：`arm()` 基线 30 轮 0 失败（当前 21% → 0），且 `-d int` 口径同样 0 失败；
- V8：在 W1/W2/W3 各插一个 `int 2`（或 `int 0x82` 自陷）复现器 —— 人为把 NMI 精确落在窗口内 200 次，系统必须存活且 `c0` 继续增长。

---

## 0.8 第一次落地尝试：负结果（2026-11-28，已回退）

### 0.8.1 做了什么

按 §0.7.4 的"两个自描述来源"，只改 `isr_common` 一个入口：

- GS 判定：`rdmsr 0xC0000102`（IA32_KERNEL_GS_BASE），`==0` 判内核、非 0 判用户 → `swapgs`；
- CR3 判定：`mov rax,cr3; and rax,~0xFFF; cmp rax,[gs:KERNEL_PML4_OFF]`（同掩码），不等即换表；
- 只在"确实是用户页表"时写 `USER_CR3_SAVE`。

### 0.8.2 结果：更糟，且是另一种故障

`THREAD_STRESS_ARCH=x86_64 ./scripts/thread_stress_test.sh 10` → **7/10 通过、3 失败**（基线 21%，无改善）。
更关键的是失败形态变了：日志在 **2.09s** 处被截断在一行中间（基线故障在 8–11s）。脚本带 `-no-reboot` ⇒ 这是**三重故障后 QEMU 直接退出**，不是原来的静默停摆。

已回退 `isr.asm`，基线 ISO 重建（18:31）。

### 0.8.3 由此证伪的三条（都是硬事实）

**① 内核 PML4 不是全局唯一。** `gdt_set_kernel_cr3` 在**每次上下文切换**写本核，值是**目标进程的 kview**：
- `proc/scheduler.rs:1862`、`proc/user_proc.rs:1424` 调用；
- `kernel_root = kernel_view_for_user_root(user_cr3).unwrap_or_else(get_kernel_pml4)` —— 每个用户地址空间一份 kview。

`gdt.rs:930` 的 `ap.syscall.kernel_pml4 = bsp.syscall.kernel_pml4` 只是**上电默认值**，不是稳态值。§0.7.5-② 据此得出的"单个全局可代表当前内核 CR3"**作废**。

**② 内核线程根本不读该槽。** `proc/switch.asm` 的内核分支直接装 `ctx.cr3`（全局根表），`gs:KERNEL_PML4_OFF` 保持上一个用户任务的值。所以"硬件 CR3 ≠ `[gs:KERNEL_PML4_OFF]`"在内核态是**常态**，不是异常 —— 我的"不等就换"会把内核线程的 CR3 换成陈旧 kview，而该内核栈不在那份表里 → #PF → DF → 三重故障。这就是 2.09s 那次死亡。

**③ `(GS_BASE, KERNEL_GS_BASE)` 不能区分"用户态"与"内核已 swapgs 的尾段"。** `switch_to` 尾部、`user_entry_trampoline` 都处在 `(0, per_cpu)`，与用户态完全同形。所以 GS 判定也不能只靠 MSR —— 这类状态下 `[gs:...]` 读到的是地址 8。

### 0.8.4 修正后的模型

**「入口猜状态」这条路本身是错的。** 无论用 CS、用 MSR、用 CR3 值，都只能覆盖部分状态组合，因为内核里同时存在四种 `(GS, CR3)` 组合而 CS 恒为 0x08。正确做法是**对称记账**：

1. 入口只做"我欠了什么"的记录：是否 swapgs、是否换过 CR3、换之前的值是多少；
2. 把这份记录存进**本帧**（内核栈），不用全局槽（`USER_CR3_SAVE` 单槽在 SMP 下已被 `page_fault.rs:260` 判定不可靠）；
3. 退出按记录原路还原，**不再用 CS 判第二次**。

这样入口不需要知道"我在哪"，只要"我欠了就还"。当前 `isr_common` 出口用 `cmp [rsp+8],0x23` 再猜一次，正是 W2/W3 的成因。

**仍需一个新原语**：CR3 侧必须能区分"用户页表"与"任意内核页表"（因为内核线程用的是全局根表，不等于任何 kview）。唯一干净做法是给用户 PML4 的物理地址打一个**标记位**（Linux `PTI_USER_PGTABLE_BIT` 同法），在 `kpti_init` 造表时置位；入口测这一位，不测"与谁相等"。

### 0.8.5 待办

- [ ] 确认 QEMU/硬件忽略 CR3 高位（bit 63）还是只能用 PCID 段内保留位 —— 决定标记位选在哪
- [ ] 帧内记账的具体布局（`InterruptFrame` 尾部加一字，或复用 `int_no` 高位）
- [ ] 五个入口 + 五条出口一起改，单点改无意义（本次已证）

---

## 0.9 三条前置的查证结果（2026-11-28）

### 0.9.1 PCID 标记位这条路：不存在（推翻 §0.7.5-②）

QMP `query-cpu-model-expansion` 查 `qemu64`：

```
"pcid": false   "invpcid": false   "pdpe1gb": false
```

`kpti.rs:350` 的 `pcid_enabled = if has_invpcid() { ... }` ⇒ **本机 PCIDE=0**。
所以 CR3 低 12 位**必须为 0**，不能承载任何标记。§0.7.5-② 说"低 12 位是 PCID、掩码后比较即可"对本配置**不成立**（掩码本身无害，但"内核根表唯一"这个前提才是致命错，见 §0.8.3-①）。

日志侧印证：`user pml4=0x1F64C000`、`kview=0x1F663000`、r11 现场 `CR3=0x1f304000` —— 低 12 位全 0。

### 0.9.2 仓库里**已有**自描述标记原语（新发现，可复用）

`mm/vmm_x86_64.rs` 的 kview 双向关联，不依赖任何全局登记槽：

| 位置 | 值 | 常量 |
|---|---|---|
| 用户 PML4[511] | `kview_phys \| 0b010` | `KVIEW_TAG_IN_USER` |
| kview PML4[511] | `user_phys \| 0b100` | `KVIEW_TAG_IN_KVIEW` |
| 全局内核 PML4[511] | `0` | 注释明写"恒为 0，不承载内核映射" |

`tagged_frame()` 用 `entry & 0b111 == tag` 判别，bit0=0 使硬件视为非 present，不参与翻译、不被 COW/销毁遍历选中。设计意图正是"关联随页表自身存放，不存在全局槽忘记更新的陈旧值风险"。

**但不能直接用在入口**：读 PML4[511] 需要经直映访问该物理页，而**用户页表里没有直映**（只有 entry 页 + `USER_CR3_SAVE` 页 + IDT + GDT 头）。入口在换表前读不到它。这条原语可用于**换表之后**的校验，不能用于"要不要换"的判定。

### 0.9.3 GS 判定：我上一轮的否定意见本身是错的（更正 §0.8.3-③）

§0.8.3-③ 说"MSR 分不清用户态与内核尾段"，那是针对 **IA32_KERNEL_GS_BASE**（0xC0000102）说的。改用 **IA32_GS_BASE**（0xC0000101）就没有这个问题：

- 内核态（含 `switch_to` 尾段之外的所有内核代码）：`GS_BASE = per_cpu ≠ 0`
- 用户态、以及 W3（`mov gs,0x23` 之后）：`GS_BASE = 0`

而"用户 GS base 恒为 0"已由三条事实证明（CR4.FSGSBASE 未开 / `ARCH_SET_GS` 返回 EINVAL / 用户选择子 base=0）。故：

```
rdmsr 0xC0000101 ; test rax,rax ; jz → 需要 swapgs
```

**是精确判定，且把 W3 一并覆盖**（W3 正是 GS_BASE=0 而 CS=0x08）。GS 这一半可以定案。

### 0.9.4 CR3 判定：两值比较，剩一个窗口待验证

GS 正确之后 `[gs:KERNEL_PML4_OFF]` 可安全读取。内核可用根表的集合是 `{全局 KERNEL_PML4} ∪ {各任务 kview}`，于是：

```
cr3 == 全局根表(常映射全局量)        → 内核表，跳过   (内核线程)
cr3 == [gs:KERNEL_PML4_OFF]         → 内核表，跳过   (用户任务在内核态)
否则                                 → 用户表，存旧值并换表
```

穷尽性成立的依据：`switch.asm` 内核分支装 `ctx.cr3`（内核线程恒为全局根表）；用户任务的内核态 CR3 就是其 kview，而 kview 由 `scheduler.rs:1862` 写入本核槽。

**剩余风险（未验证，不可当已证）**：`scheduler.rs` 在 `switch_to` **之前**就把槽写成 next 的 kview，此刻硬件 CR3 仍是 prev 的 kview ⇒ 两值都不等 ⇒ 会被判成用户表并换成 next kview。是否致命，取决于 **kview 是否含完整内核高半区**（若含，prev 的内核栈仍可写，换表可存活；若不含，就是又一次三重故障）。

→ 下一步唯一要查的事实：`kernel_view_for_user_root` / kview 构造是否复制完整内核高半区（`assemble_kernel_half` 与 kview build 的关系）。这条查清之前不动汇编。

### 0.9.5 记账仍必须做

即使上面两值比较成立，出口那句 `cmp [rsp+8],0x23` 仍是独立的第二个猜测点（W2）。入口把"我是否 swapgs / 是否换过 CR3 / 旧值"记进本帧，出口按记录还原，这部分与判定方式无关，必须一起做。

### 0.9.6 剩余风险已排除：kview 含完整内核高半区（已证）

`vmm_x86_64.rs` kview 构造第 3 步：

```rust
// 3. kview 根表: [0] 私有 PDPT; [1..256) 镜像用户 PML4E;
//    [256..511) 拷贝内核高半区 (511 留给互指标记).
core::ptr::copy_nonoverlapping(boot_pml4.add(256), kview.add(256), 255);
```

⇒ **每份 kview 的 PML4[256..511) 与全局内核表逐项相同**，内核高半区（含直映、全部内核栈）在任意 kview 中都可写。

因此 §0.9.4 那个"切换窗口里被判成用户表、换成 next kview"的情形**不致命**：prev 的内核栈是高半区 VA，在 next kview 里同样可达。两值比较方案安全性成立。

唯一附带条件：该拷贝发生在 kview 建立时，若此后内核高半区**新增 PML4 级条目**（新的 512GiB 区），旧 kview 会陈旧。当前内核栈都在 boot 建立的直映区内，不触发该条件；作为契约记下来即可。

### 0.9.7 设计定案（全部前置已闭合）

| 部件 | 做法 | 依据 |
|---|---|---|
| GS 判定 | `rdmsr 0xC0000101; test; jz → swapgs` | §0.9.3，用户 GS base 恒 0（三条事实） |
| CR3 判定 | 与「常映射全局根表」和 `[gs:KERNEL_PML4_OFF]` 两值比较，皆不等才换 | §0.9.4 + §0.9.6 |
| 全局根表副本 | 放 `USER_CR3_SAVE` 同页（`align 4096`），该页在每份用户表已映射且可写 | §0.7.5-③ |
| 出口还原 | 按**本帧记账**还原 swapgs / CR3，删掉 `cmp [rsp+8],0x23` | §0.9.5 |
| 覆盖面 | 五入口 + 五出口同批改 | §0.8.2 已证单点无效 |

不再需要：PCID 标记位（本机无 PCID）、改页表构造、改分配器、改调度语义。

---

## 0.10 独立复验：用实测轨迹检验，而非重述论证（2026-11-28）

方法：不再读代码推断，直接对三份 `-d int` 全量轨迹（`qint_fail_2/3/6`，共 ~715MB）逐记录提取
`(CPL, GS base, CR3, CR4)` 做统计。每条记录含 `cpl=` 头行与 `GS =` / `CR0=…CR3=…CR4=` 寄存器行。

### 0.10.1 PCIDE=0（实测，推翻"低 12 位是 PCID"）

`CR4` 在全部 175621 条记录中**只有一个值：`0x620`** = PAE(5) + OSFXSR(9) + OSXMMEXCPT(10)。
bit17 (PCIDE) = 0，bit20/21 (SMEP/SMAP) 亦为 0。⇒ CR3 低 12 位必须为 0，PCID 标记位方案彻底不可行。
（与 QMP `pcid=false / invpcid=false` 一致，两条独立证据。）

### 0.10.2 GS 判定：先出现"反例"，查明是采样假象

初次统计（未排除故障自旋）：

```
CPL=0: GS base==0 → 156462 条,  !=0 → 15277 条
```

看起来 91% 的内核态 GS base 为 0，足以否定 `rdmsr GS_BASE` 方案。**但按 RIP 归类后，这 156462 条
全部是 `RIP=ffff8000001b5725`（`IdtManager::instance`）—— 即故障发生后的无限 #PF 自旋本身**，
不是正常内核上下文。把它们排除后，三份日志各自独立给出：

| 日志 | 排除自旋记录 | CPL=3 GS0 / GSk | CPL=0 GS0 / GSk |
|---|---|---|---|
| qint_fail_2 | 156461 | 3882 / 0 | **1** / 15277 |
| qint_fail_3 | 189000 | 4900 / 0 | **1** / 15603 |
| qint_fail_6 | 124039 | 2687 / 0 | **1** / 8801 |

⇒ 正常上下文里 **GS base 与 CPL 100% 对应**：用户态恒 0，内核态恒非 0。三份日志各剩**恰好 1 条**
内核态 GS0 记录 —— 那一条就是窗口。

### 0.10.3 那一条记录 = 故障现场，且本方案能正确处理它

`qint_fail_2.log` 第 14294 条：

```
v=02(NMI) cpl=0 IP=0008:ffff80000012b42c   ← isr14 stub
CR3=000000001f29c000                       ← 用户页表
GS base = 0                                ← 用户 GS
CR4=00000620
```

即 NMI 落在 W1 时的真实三元组是 **(CS=0x08, GS=0, CR3=用户表)**。
比之前判读更精确：NMI 命中的是 `swapgs` **之前**的位置（此前只知道"CR3 仍是用户表"）。

按 §0.9.7 定案逐步代入：
1. `rdmsr GS_BASE` = 0 ⇒ 判"需要 swapgs" ⇒ **正确**（旧实现看 CS=0x08 跳过，错）；
2. CR3=0x1f29c000 ≠ 全局根表 0x102000，≠ gs 槽 kview ⇒ 判"用户表，换" ⇒ **正确**。

⇒ 定案对**实测那一条致命记录**给出正确动作。这是比"30 轮不失败"更强的判据。

### 0.10.4 内核态 CR3 取值集合（穷尽性的实测侧证）

`qint_fail_2` 内核态 CR3 共 11 个不同值，其中：

- `0x102000`（全局内核表）：15249 条，全部 GS≠0 —— 印证"内核线程用全局根表且 GS 可读"；
- 8 个低频值（1–14 条，`0x1f7e9000`/`0x1ee6b000`/…）：全部 GS≠0，形态与 per-task kview 一致；
- 2 个值同时出现在 CPL=3 与 CPL=0（用户表漏进内核态）：即窗口与自旋。

### 0.10.5 证据分级（避免把推断当已证）

**已实测**：PCIDE=0；GS base 与 CPL 的 100% 对应（3 份日志、约 4 万条正常记录）；
致命记录的精确三元组；内核线程 CR3=全局根表。

**仍只有代码级依据**（不可当实测）：
- "用户任务内核态 CR3 恒等于 gs 槽 kview" —— 依据 `scheduler.rs:1862` 的写入点，轨迹只能证明取值集合形态相符，不能证明每一瞬间相等；
- "kview 内核高半区与全局表逐项相同" —— 依据 `copy_nonoverlapping(boot_pml4.add(256), kview.add(256), 255)`。

这两条若要升级为实测，需要在入口加只读断言（不改控制流）跑一轮，把"CR3 ∉ {全局, gs 槽}"的样本打出来。
**建议把这条断言作为落地前的最后一个观测批次**，而不是直接改控制流。

---

## 0.11 只读断言批次：穷尽性前提已获实测支持（2026-11-28）

### 0.11.1 加了什么（纯观测，零控制流改动）

- `arch/x86_64/gdt.rs`：新增 `gdt_peek_kernel_cr3()`，只读本核 `syscall.kernel_pml4`；
- `timer/hardlockup.rs`：新增 `P_GLOBAL / P_KVIEW / P_ODD / P_ODD_CR3 / P_ODD_SLOT` 与 `probe_cr3()`，
  在 `note_tick` 里每拍采一次（受 `ARMED` 门控，与其它计数一致）；
- `timer/tick.rs`：HB 末尾新增 `p=全局命中/kview命中/反例数/末例cr3/末例slot`。

判据：`odd == 0` ⇒ 采样面上"内核态 CR3 ∈ {全局根表, 本核入口槽}"成立；`odd > 0` ⇒ 两值比较方案必须修正。

### 0.11.2 结果：约 5 万次采样，反例 0

`THREAD_STRESS_KEEP_LOG=1`，10 轮 → **8/10 通过、2 失败**（与基线 ~21% 同量级 ⇒ 探针非侵入性得到侧证）。

| 日志 | 末帧 `p=` | 反例 |
|---|---|---|
| fail_1（c0=1153 冻结） | `19207/792/0/0/0` | **0** |
| fail_4（c0=1107 冻结） | `23909/1090/0/0/0` | **0** |
| iter（通过轮） | `2387/2613/0/0/0` | **0** |

两点旁证：
- 失败样本里 `kview` 命中数在 c0 冻结后**不再增长**（792 / 1090 定格），此后全部计入 `global` ——
  与"cpu0 已死、cpu1 只跑内核线程/idle"一致；
- 通过轮里 `kview`(2613) > `global`(2387)，与"两核都在跑用户任务"一致。

### 0.11.3 这条证据的边界（不可越界宣称）

**能证明**：稳态内核上下文里不存在第三种 CR3。约 5 万拍采样、覆盖两核、含失败与通过两种结局。

**不能证明**：入口窗口**内部**那一瞬间。探针运行在 tick 处理器里，即入口 prologue **之后**；
W1/W2/W3 那 10 条指令宽的窗口它看不到。窗口内的正确性由 §0.10.3 那条实测致命记录单独承担
（该记录代入定案后两步判定均正确）。

⇒ 两条证据互补：§0.11 管"稳态穷尽性"，§0.10.3 管"窗口内那一次"。合起来才构成落地依据。

### 0.11.4 仍未实测的一条

"kview 内核高半区与全局表逐项相同"仍只有 `copy_nonoverlapping(boot_pml4.add(256), kview.add(256), 255)`
这一行代码依据。它只在"切换窗口误判换表"这一条路径上被用到；若要把风险降到零，可在落地时
**对该路径改为不换表**（CR3 既非全局也非槽值时，仅装 GS、不动 CR3，并把该事件计入 ODD），
这样即使前提不成立也不会三重故障。此为更保守的落地形态，建议采用。
