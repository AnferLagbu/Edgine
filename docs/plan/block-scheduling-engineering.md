# 块层 I/O 调度工程册（机械盘优先）

> **定位**：独立存储子工程，接在 [storage-stack-audit-remediation.md](./storage-stack-audit-remediation.md) 的 S4（`BlockDevice` 批量语义）之后。目标不是复刻 Linux blk-mq，而是给 Edgine 补上“每设备请求队列 + 可插拔策略 + 机械盘 deadline + AHCI 队列深度”这条最小可用链路。
>
> **目标**：先保证正确性、锁序和批量语义，再谈吞吐；机械盘只追求接近盘体上限，不把 HDD 当 SSD 用。第一阶段允许只做 `none` + 合并，不引入任何重排风险。
>
> **来源**：用户要求规划调度算法工程册；前序结论为 Windows / Linux / BSD 体系对比，以及 Edgine 选择 `none` + `deadline` 精简版、`C-LOOK` 只作内部扫描方向。用户 2026-12-03 裁定 D8=乙、D10=进入 0.1 且 `deadline` 一期收。
>
> **关联**：[storage-stack-audit-remediation.md](./storage-stack-audit-remediation.md)（S4 前置）、[ref-lock-order.md](../explain/ref-lock-order.md)（块设备锁层级）、[spec-engineering.md](../explain/spec-engineering.md)（编码规范）、[v0.1-release-closure.md](./v0.1-release-closure.md)（里程碑边界）。

## 1. 决策记录

| 决策 | 选择 | 说明 |
|---|---|---|
| D1 工程形态 | **独立存储子工程** | 不并入 S1-S5 审计整改册；S4 是前置依赖，不是本工程本身 |
| D2 调度层位置 | **EGDF 块层，每设备一个队列；EGDF 只做注册/入口，策略独立** | 驱动只报能力（最大扇区数、队列深度），不在 ATA/AHCI/NVMe 里各写一套策略；也不把 `deadline` 写进 `egdf/mod.rs` |
| D3 默认策略 | **`none`** | 所有设备先按提交顺序；SSD/NVMe 长期默认；不重排、不引入额外延迟 |
| D4 机械盘策略 | **`deadline` 精简版** | 读/写分开，LBA 有序树 + 截止期 FIFO + 写饥饿守卫；`mq-deadline` 的最小内核版 |
| D5 纯 C-LOOK | **只作 `deadline` 的批内扫描方向** | 不单独作为顶层策略；纯 C-LOOK 没有截止期，会饿死远端请求 |
| D6 BFQ | **后置，默认不做** | 只有明确要做桌面交互公平/多用户 QoS 时再评估；per-process 预算和启发式复杂度高 |
| D7 CFQ / kyber | **不实现** | CFQ 已不在现代 Linux blk-mq 集合；kyber 面向低延迟快设备，不是 HDD 寻道方案 |
| D8 实施深度 | **乙（已裁定）** | 用户 2026-12-03 裁定：做到 `deadline` + AHCI NCQ；按“相对完整”定义收口，不追求 Linux 全量语义 |
| D9 锁与所有权 | **`EGDF_DEVICES` 只做查找，不跨 I/O 持有** | 队列锁、驱动锁、完成路径的层级必须进 `ref-lock-order.md` 和锁序单源；硬件等待不持队列锁 |
| D10 0.1 范围 | **进入 0.1；连 `deadline` 一期收** | 用户 2026-12-03 裁定：0.1 含 B-01～B-04 的批量/队列/`deadline`/AHCI 队列深度链路；BFQ 仍不做 |
| D11 B-04.1 完成等待 | **内核线程轮询 + 进程睡眠** | 启动期内核线程在 IF=0 上下文，`Scheduler::block` 保存的 RFLAGS 不含 IF，完成 MSI 无法在阻塞窗口投递；内核线程走轮询，用户进程保留完成中断唤醒 |

> D8/D10 已由用户 2026-12-03 裁定：**乙，进入 0.1，`deadline` 一期收口**。后续不再把“简易 vs 相对完整”作为开放项；B-00 直接按乙冻结口径。

## 2. 现状（源码依据）

- **块设备契约只有单扇区语义**：`BlockDevice` 仅有 `blk_read` / `blk_write`（[mod.rs](../../src/kernel/privileged/egdf/mod.rs)），没有 `buf.len()` 必须是 512 倍数的定义，也没有一次多扇区的入口。S4 尚未闭合。
- **EGDF 入口在全局锁内做同步 I/O**：`egdf_blk_read` / `egdf_blk_write` 在 `EGDF_DEVICES` 锁内直接 trait dispatch；`egdf_blk_read_sectors` / `egdf_blk_write_sectors` 在单次锁持有期内逐扇区循环（[mod.rs](../../src/kernel/privileged/egdf/mod.rs)）。跨设备也被这把锁串行化。
- **ATA PIO 是单扇区轮询**：`read_sector` / `write_sector` 每次发一条单扇区命令，`wait_bsy` / `wait_drq` 轮询，写后立即 `FLUSH CACHE`（[ata.rs](../../src/kernel/functions/driver/storage/ata.rs)）。
- **AHCI 已有批量能力但 BlockDevice 固定 `count=1`**：`AhciBlockDevice::blk_read/blk_write` 固定传 1；`submit_dma_command` 只用 slot 0 并轮询 `PX_IS`；`MAX_SECTORS_PER_CMD = 128` 已存在，NCQ 的 `ReadFpdmaQueued` / `WriteFpdmaQueued` 常量未使用（[ahci.rs](../../src/kernel/functions/driver/storage/ahci.rs)）。
- **NVMe 驱动支持 `count`，但 BlockDevice 适配仍是单扇区**：`NvmeController::read/write` 有 `count: u16`，而块设备适配没有把多扇区能力暴露出去（[nvme.rs](../../src/kernel/functions/driver/storage/nvme.rs)）。
- **VirtIO 块设备是单扇区请求**：`read_sector` / `write_sector` 固定一个 `BLK_SECTOR_SIZE`，描述符链和 DMA 缓冲也按单扇区构造（[blk.rs](../../src/kernel/functions/driver/virtio/blk.rs)）。
- **没有磁盘调度器**：全仓没有 FCFS/SSTF/SCAN/C-LOOK/LOOK/CFQ/BFQ/mq-deadline 的块层实现，也没有请求合并、LBA 排序、预读或队列深度管理。CPU 的 EEVDF 是进程调度，与本工程无关。
- **当前能力上限是 QD1**：在任何时刻，一个块设备只有一个同步请求在飞；多盘也被 `EGDF_DEVICES` 全局锁串行。调度算法此时没有可排序的输入。

## 3. 设计立场

### 3.1 机制与策略分离

`BlockDevice` 只负责“把一段 LBA 读写完”，属于机制；`BlockScheduler` 负责“下一个发谁”，属于策略；`EGDF` 负责设备注册、生命周期和句柄查找。策略不写进 ATA/AHCI/NVMe 驱动，否则同一套 `deadline` 会在三个驱动里各长一遍，且无法按设备类型统一选择。

### 3.2 请求模型

新增内核内部请求对象，至少包含：

- `lba: u64`
- `sectors: u16`
- `op: Read | Write | Flush`
- `buffer`：调用方缓冲区的拥有者/借用凭据
- `deadline: Tick`（读/写分开）
- `state: Queued | InFlight | Done | Failed`
- `request_id: u64`（用于等待与完成）

同步 API（`egdf_blk_read` / `egdf_blk_write`）可以“入队后等待”，缓冲区在调用返回前一直有效；异步 API 以后若要暴露，缓冲区必须 pin 住或由内核持有，不能把用户栈指针带进完成路径。

### 3.3 顺序与屏障

调度器可以重排不同 LBA 的请求，但必须守住三条：

1. **同 LBA 顺序**：同一 LBA 的写后读、写后写不得重排；否则文件系统会读到旧数据。
2. **Flush 屏障**：`Flush` 之前的所有写必须完成，`Flush` 不得被电梯扫描插到写前面；否则持久化语义被破坏。
3. **合并边界**：只合并同 op、连续 LBA、总长度不超过设备上限的请求；不跨 Flush、不跨同 LBA 依赖。

没有这三条，`deadline` 的吞吐收益不值得冒数据正确性的风险。

### 3.4 队列、锁与完成路径

- 每设备一个 `BlockQueue`，不设全局请求队列。
- `EGDF_DEVICES` 锁只用于按 `drive` 查到设备句柄；查到后立即释放，再操作队列。禁止在 `EGDF_DEVICES` 锁内等待硬件。
- `BlockQueue` 锁只保护队列状态和请求状态迁移；`pop` 请求后释放锁，再调用驱动；完成路径重新取锁标记 `Done`，在锁外唤醒等待者。
- 队列锁作为新的锁类 `BLOCK_QUEUE` 登记到 `scripts/lock_class_order.json` 与 [ref-lock-order.md](../explain/ref-lock-order.md)。B-00 冻结层级：`BLOCK_QUEUE` 与 `EGDF_DEVICES`、`AHCI_CONTROLLERS` / `NVME_CONTROLLERS` / `ATA_CONTROLLERS` 同属 level 14，但**禁止 queue 锁与 registry/controller 锁嵌套**；B-02 登记独立类并跑锁序审计。
- 中断上下文只做“完成标记 + 唤醒”，不在 IRQ 里分配 `BTreeMap` 节点、不调用可能睡眠的锁。

### 3.5 设备能力

`BlockDevice` 增加默认方法，驱动按能力覆盖：

- `blk_max_sectors(&self) -> u16`：默认 1。
- `blk_queue_depth(&self) -> u16`：默认 1。
- `blk_read_multi(&mut self, lba, buf) -> i32`：默认按 512 字节循环调用 `blk_read`，最多处理 `blk_max_sectors()` 个扇区；超过上限由调用方（EGDF）按上限分块，旧驱动不改也能跑。
- `blk_write_multi(&mut self, lba, buf) -> i32`：同上。
- 可选 `blk_flush(&mut self) -> i32`：默认成功；ATA/AHCI/NVMe/VirtIO 覆盖为真实 `FLUSH CACHE`/`Flush` 命令。
- 可选 `blk_is_rotational(&self) -> bool`：默认 `false`；ATA/AHCI 用 IDENTIFY word 217 覆盖，供 B-03 选择 `deadline` 策略。

这样 B-01 可以先让 ATA/AHCI/NVMe 覆盖多扇区，其他驱动走默认循环，不需要一次性改完所有实现。

### 3.6 算法矩阵

| 算法 | 来源 | 在 Edgine 的角色 | 是否实现 | 阶段 |
|---|---|---|---|---|
| `none` | Linux blk-mq | 默认策略；SSD/NVMe；按提交顺序 | 是 | B-02 |
| `deadline` | Linux `mq-deadline` | 机械盘默认；读/写树 + 截止期 + 饥饿守卫 | 是 | B-03 |
| C-LOOK | 经典电梯 / BSD disksort | `deadline` 批内单向扫描方向，不单独成策略 | 作为细节 | B-03 |
| BFQ | Linux | 桌面交互公平；per-process 预算 | 后置 | B-06 |
| CFQ | Linux 旧单队列 | 不实现；已被 blk-mq 淘汰 | 否 | — |
| kyber | Linux | 面向 NVMe/低延迟，不是 HDD 寻道方案 | 否 | — |
| StorPort 队列 | Windows | 参考“每 LUN 队列 + 深度/流控”，不照搬 | 参考 | — |
| `bufq` / `bioq` | BSD | 参考“轻量队列 + disksort/NSCAN”，不照搬 | 参考 | — |

### 3.7 `deadline` 精简版口径

- 读、写各一棵按 LBA 排序的 `BTreeMap<u64, VecDeque<Request>>`（或等价安全容器）。
- 每个请求入队时记录 `deadline = now + timeout`；读默认 500 ms、写默认 5 s，常量集中定义，按 tick 换算，不在各处散落。
- 正常路径按 LBA 从小到大扫描（C-LOOK 方向），形成批内电梯；有请求到期时立即插队。
- 读优先，但设置 `read_batch` 上限和 `write_starved` 计数：连续放行 N 个读后强制放一个写，防止写饿死。
- `Flush` 作为屏障请求：先排空所有更早的写，再发 flush；flush 完成前不放行后续写。
- 队列深度不必追 32：机械盘 QD 4-16 更常见，QD32 只作为 AHCI 上限和吞吐测试点。

### 3.8 EGDF 在这里的角色

**EGDF 不是磁盘调度器，而是块设备的注册表、生命周期边界和请求前门。** 本工程必须把它的职责与 `BlockScheduler` 分开；否则 `egdf/mod.rs` 会同时承担设备管理、锁、策略和硬件等待，重新变成一个大杂烩。

| 职责 | 归属 | 具体内容 |
|---|---|---|
| 设备枚举与注册 | EGDF | `egdf_register_block_dev` 建立 `drive` 索引；ATA/AHCI/NVMe/VirtIO/Composite 都经这里出现 |
| 生命周期 | EGDF | `Ready` / `Busy` / `Removed`；设备墓碑化后拒绝新请求，并让队列失败所有未完成请求 |
| 能力透传 | EGDF + `BlockDevice` | 把 `blk_max_sectors` / `blk_queue_depth` 交给调度器；EGDF 不解释 ATA/AHCI 细节 |
| 请求前门 | EGDF | `egdf_blk_read_sectors` / `egdf_blk_write_sectors` 把上层 I/O 变成 `BlockRequest`；单扇区 API 变成一扇区请求 |
| 调度策略 | `BlockScheduler` | `none` / `deadline` / 合并 / 排序 / 截止期；不写进 `egdf/mod.rs` |
| 硬件执行 | `BlockDevice` 驱动 | ATA PIO、AHCI、NVMe、VirtIO 只负责“把这段 LBA 读写完” |
| 复合设备 | `CompositeBlockDevice` | RAID0/RAID1 仍是 `BlockDevice`，但不建立自己的调度队列；`blk_read/blk_write` 直接向子设备拆分，子设备 I/O 再经 EGDF 进入各自队列（B-00 已选路线②） |

具体边界：

- **`drive` 索引是 EGDF 的稳定身份**。调度器按 `drive` 持有每设备队列；设备移除后索引保留为墓碑，队列不能再向已移除设备派发。
- **`EGDF_DEVICES` 锁只做查找**。`egdf_blk_read_sectors` 查到设备/队列句柄后立即释放注册表锁，再入队、等待；禁止在锁内做硬件 I/O。这是 D9，也是 B-02 的第一条改造。
- **EGDF 保留兼容入口**。`egdf_blk_read` / `egdf_blk_write` 仍接收单扇区，内部转成 `BlockRequest`；文件系统继续用 `egdf_blk_read_sectors`，不被迫改调用面。
- **EGDF 不拥有策略**。`deadline` 的读/写树、截止期、写饥饿守卫、C-LOOK 方向都在 `BlockScheduler`；EGDF 只决定“这个设备用哪个策略”（按设备类型/能力）。
- **复合设备路线已选②：复合设备不建立自己的调度队列，子盘各自入队**。`CompositeBlockDevice` 的 `blk_read/blk_write` 仍在 EGDF 入口被调用，但它没有 `BlockQueue`；它向下拆分后，子盘的 `egdf_blk_read/write` 进入子盘队列。反例：若给复合设备建队列，父请求在队列上下文里等待子盘 I/O，子盘又入自己的队列并等待，而父完成依赖子完成，形成“队列等待队列”甚至死锁。B-02 必须断言复合设备没有队列、`deadline` 不挂在复合设备上；B-00 只冻结路线，不改生产代码。

一句话：**EGDF 负责“设备是谁、还活着吗、请求从哪进来”；调度器负责“下一个发谁”；驱动负责“怎么发”。** 三者混在一起，后面既测不了调度，也保不住锁序。

## 4. 工程计划（分阶段）

### B-00 设计与口径冻结

- **描述**：冻结请求模型、`BlockDevice` 扩展、EGDF/`BlockScheduler`/驱动三者边界、队列锁层级、同 LBA/Flush 顺序规则、`deadline` 常量与验收指标；本阶段不改生产代码。
- **方案**：已落地 host 侧纯模型 `host-tests/src/block_sched_model.rs` 与对拍 `host-tests/tests/block_sched_model_test.rs`（12 项，不碰硬件、不改生产代码）：确定性时钟、`none`/`deadline`、合并、同 LBA 依赖、Flush 全屏障、读批次/写饥饿、队列深度、设备移除。复合设备路线冻结为②：不建自己的队列，子盘 I/O 进子盘队列。队列锁层级冻结为 `BLOCK_QUEUE` 与 registry/controller 同属 level 14 且禁止嵌套；B-02 登记。
- **验收**：模型已覆盖空队列、单请求、相邻合并、同 LBA 依赖、Flush 屏障、读写混合、写饥饿、超时、设备移除；随机 FIFO 序列不丢不重；`cargo test --manifest-path host-tests/Cargo.toml --test block_sched_model_test` 12/12 通过，模型与测试的 pedantic clippy 0 warning。EGDF 注册表移除、复合设备反例测试在 B-02 落地；本阶段不改生产代码。
- **门禁备注**：B-00 首次 full 审计被既有 `AnonShared::pages` 两个未分类锁点阻断；定位为真实倒序（VMA 锁内析构带 `Arc<AnonShared>` 的 VMA → `AnonShared::drop` 取 `pages` 锁与 PMM）。已把 `remove_range` / `insert_vma` 的退休 VMA 移到 VMA 锁外释放，并将 `AnonShared.pages` 登记为 level 1（与 PMM 同层，只允许 `pages → PMM`）。修复后 `deadlock_matrix` 0 违规、Lockbud 0 发现，双架构构建、内核/host 测试与 rustdoc 均通过。之后 full 又复现 x86 initramfs `timerfd` 偶发 `EAGAIN`：根因是调度器 `schedule()` 快路径在“任务已被提前唤醒为 `Ready`、本轮不换栈”时未恢复 `Running`，使后续 `block()` 的 `Ready→Blocked` 被状态机拒绝；修复快路径状态复位后，x86 连跑 12/12、双架构 initramfs 与 `bash ci/audit.sh full` 全部通过（负控制：修复前 x86 稳定复现 `block()` 返回 `Illegal process state transition`，`timerfd` 读返回 `EAGAIN`）。
- **依赖**：D8/D10 已裁定；S4 作为 B-01 的前置项，由 B-00 冻结契约后进入实现。
- **状态**：[X]

### B-01 批量契约与请求合并

- **描述**：补齐 S4：定义 `buf.len() % 512 == 0`、最大请求扇区数、多扇区 `blk_read_multi` / `blk_write_multi`；EGDF 入口只负责形成请求，相邻合并由 `BlockScheduler` 做。
- **方案**：已落地对 S4 的最小闭环。
  - `BlockDevice` 新增 `blk_max_sectors`（默认 1）、`blk_read_multi` / `blk_write_multi` 默认实现；批量缓冲区必须非空且为 512 的整数倍，超过 `blk_max_sectors` 的请求返回 `InvalidArgument`（`-22`），由 EGDF 按驱动上限分块。单扇区入口要求缓冲区恰好 512 字节；超过 512 字节不再静默忽略，多扇区一律走批量入口。
  - EGDF `egdf_blk_read_sectors` / `egdf_blk_write_sectors` 增加 `count != 0`、`buf.len() % 512 == 0`、`buf.len() >= count * 512` 与起始扇区溢出校验；按 `blk_max_sectors()` 切块调用 `blk_read_multi` / `blk_write_multi`，替代原逐扇区循环。
  - ATA 新增 `read_sectors` / `write_sectors`：8 位/16 位 sector count 寄存器、LBA28/LBA48 按“结束地址”切换、单次上限 128 扇区、整批写完只发一次 `FLUSH CACHE`；`read_sector` / `write_sector` 保留为 `count = 1` 包装。
  - AHCI 复用既有 `MAX_SECTORS_PER_CMD = 128` 与 `port.read/write(count)`，仍为 slot 0 单命令；NVMe 复用 `read/write(count)`，单命令上限取 8 扇区（当前只填 `PRP1`，一页 4 KiB），4Kn 命名空间在注册期 fail-closed；VirtIO 未覆盖批量入口，走默认逐扇区循环。
  - 单扇区入口在 ATA/AHCI/NVMe/VirtIO 驱动侧补 `>= 512` 且 512 倍数的长度校验，防御直接 trait 调用与 AHCI/NVMe 短缓冲区 DMA 越界；EGDF 入口已收紧为恰好 512 字节，只向驱动传单扇区缓冲区。
  - EGFS `EgfsVdev::read_sectors` / `write_sectors` 的逐扇区循环改为每次传恰好 512 字节切片，不再依赖“宽缓冲区只取首扇区”的旧语义。
- **验收**：
  - 新增 `host-tests/tests/block_device_contract_test.rs` 4 项：旧驱动默认 1 扇区、声明上限后默认循环、非 512 倍数/空缓冲区拒绝、超上限拒绝。
  - EGDF 新增 3 项：10 扇区按上限 4 分块为 `[4,4,2]`、1 MiB（2048 扇区）按 128 分块为 16 次、非法长度（513 / 1024 / 空缓冲区）拒绝且不进入驱动。
  - 驱动新增 6 项：ATA/AHCI/NVMe 的批量长度契约与单扇区缓冲区契约；ATA 既有 LBA 边界测试扩展到“跨 2^28 的批量请求必须切 EXT”。
  - 命令数：EGDF mock 证据为 1 MiB 从 2048 次单扇区调用降到 16 次批量调用（ATA/AHCI 上限 128）；NVMe 受单 PRP 限制为 256 次 8 扇区命令，仍比旧路径少 8 倍。真实硬件/QEMU 未挂载可写数据盘，命令数未做硬件计数。
  - 负控制：临时把 EGDF 分块上限改为 64 后，`test_t4_1_one_mib_uses_batch_chunks` 实测 `left: 32, right: 16` 失败；恢复后通过。
- **边界**：本阶段只做“单次请求内多扇区”，未实现生产 `BlockRequest` / `BlockQueue` / `BlockScheduler`，跨请求相邻合并在 B-02；B-01 未新增 `blk_flush` trait 方法，真实 Flush 入口与 ATA/AHCI/NVMe 实现在 B-03 补入；`CompositeBlockDevice` 仍在 EGDF 锁内递归调用 `egdf_blk_read/write`，该预存锁风险随 B-02 D9 的锁边界改造处理。
- **依赖**：B-00。
- **门禁备注**（2026-12-03）：
  - `./ci/build.sh all`：x86_64/aarch64 release 构建、链接与 host 测试全过（`Passed: 6  Failed: 0`）；仅有 core/sha2 的 future-incompat 提示，无 rustc warning。
  - `make test-kernel-host`：`cargo test --workspace --features host-test --lib` 1452 passed / 0 failed（kernel-functions 770、kernel-privileged 670、kernel 12）。
  - `make test-host`：全绿。
  - `bash ci/audit.sh full`：全绿；TCB 58.1%（<64%）、deadlock_matrix 0 违规、Lockbud 4/4 crate 零发现、QEMU 双架构 2/2、性能 24 项全在预算内、文档路径/命名/SAFETY 等腿均通过。
  - `make -f Makefile.ci ci-rustdoc`：x86_64/aarch64 双架构 `0 源码级 link 错误 + 0 私有项链接`。
  - `cargo clippy --workspace --features host-test --lib -- -D warnings -D clippy::pedantic`（内核）与 host-tests `--all-targets` pedantic 均 0 warning；`rustfmt --edition 2024 --check` 本次 6 个文件 0 漂移。
  - 新增 3 个 EGDF 测试带 9 个 test-only 取锁点（`EGDF_DEVICES` 6、`EGDF_TEST_LOCK` 3），已按 `--update-lock-order-baseline` 显式登记，仅改 `scripts/lock_order_static.baseline.json` 两行。
  - `cargo fmt --all` 在 `src/kernel` 仍会因 vendored `smoltcp/utils/packet2pcap.rs` 缺失而失败，改用 `rustfmt --edition 2024` 对本次文件做 `--check`，未改 vendored 源码。
  - 单扇区入口收紧后复跑：`egfs_disk_persist_test` 首轮 8/9 失败（`EgfsVdev` 仍向单扇区入口传宽缓冲区），改为每次传 512 字节切片后 9/9 通过；随后上述构建、host/kernel 测试、full 审计与 rustdoc 门槛全部重跑通过。
- **状态**：[X]

### B-02 请求队列 + `none` 基线

- **描述**：引入每设备 `BlockQueue`，把 `egdf_blk_read/write` 改成“入队 + 等待完成”；先实现 `none`（FIFO，不重排），把队列基础设施跑通。
- **方案**：`EGDF_DEVICES` 查找后释放锁；队列锁保护入队/出队；同步调用者在完成等待队列上睡眠；驱动调用在队列锁外；设备移除时失败所有排队请求。此阶段不追求性能，只验证生命周期、锁序、错误路径。
- **实现**（2026-12-03）：
  - 前置修正 `sync::lockdep::IRQ_DEPTH` 为 **per-CPU**：原全局计数在 SMP 上会把其他核的 IRQ 误判为当前 CPU 的中断上下文，使 `egdf_blk_*` 在无关核中断时错误返回 `Busy`，并让进程上下文的 sleep-lock 获取被报成 IRQ 违规。D5 aarch64 EGFS 首启写盘（`write_bp` 一次 208 扇区）暴露为 `rc=-16`；改为逐核深度后通过。
  - 新增 `privileged/egdf/block_queue.rs`：`BlockRequest`（`id/op/lba/sectors/buf_addr/buf_len/completion`）、`BlockCompletion`（`done/result/pid` 三原子 + 丢弃唤醒闭窗等待）、`BlockQueue`（`BLOCK_QUEUE_DEPTH = 256`，FIFO `pick_next`，单 runner）、`BlockHandle`（驱动互斥 + 队列 + 容量/批量上限快照）。
  - `egdf_blk_read/write` 与 `egdf_blk_read_sectors/write_sectors` 只在校内克隆 `Arc<BlockHandle>`，释放 `EGDF_DEVICES` 后入队/直通；单扇区与批量都走同一 `BlockHandle::run`。批量按 `blk_max_sectors` 分块，块间失败保留已完成后缀的可见前缀语义。
  - 等待路径与 `wait4` 同构：登记 pid → `scheduler_block(WaitingForIo)` → 复核完成标记 → 需要时 `scheduler_unblock(self)` 撤销阻塞；`scheduler_unblock` 在队列锁外调用。无进程上下文（pid 0）只允许在空队列上成为 runner，否则立即 `Busy`；IRQ 上下文由 `BlockHandle::run` 直接返回 `Busy`。
  - 单盘驱动锁为 `BLOCK_DRIVER.block_driver`，复合设备直通门为 `COMPOSITE_DRIVER.composite_dev`；两者与 `BLOCK_QUEUE.block_queue` 同属 level 14，驱动调用/完成唤醒都不持队列锁。复合设备 `blk_is_composite() == true`，`BlockHandle` 不建队列，向下拆分后由子盘各自入队（B-00 路线②）。
  - 设备移除：`egdf_unregister_block` 在注册表锁内置 `Removed` 并摘除句柄，锁外 `BlockQueue::remove` 把待执行请求以 `Busy` 完成并唤醒；在飞请求由 `Arc<BlockHandle>` 保活到驱动返回。`egdf_unregister` / `egdf_set_state(Removed)` 同样在锁外清队列，避免通用生命周期入口漏掉等待者。
  - 块设备代理 `block_device_list` 在注册表锁内只克隆句柄与名称，锁外查询容量；`block_device_state.io_count` 改为待执行 + 在飞计数。
  - host-test 构建没有真实调度器且测试线程会并发共享设备，`BlockQueue::submit` 在该 feature 下允许 pid 0 排队后忙等完成；生产二进制不启用 `host-test`，仍保持“pid 0 只允许空队列直通”。
  - 无竞争快路径 `BlockQueue::try_direct`：队列完全空闲时由当前调用者直接执行一次驱动，不分配 `Arc<BlockCompletion>`、不写 `VecDeque`；有竞争时才走 `submit` + runner。直通期间 `running/in_flight` 仍置位，其他请求入队并等待，直通结束后排空。该路径把 `blk_dev_dispatch` 从 436.7 ns/op 降到 258.0 ns/op（预算 280 ns/op，full 审计读数 92.1%）。
- **验收**：多线程并发读写无丢失/重复/越界；设备移除时等待者全部返回 `Busy`/`Io`；lockdep 无新违规；`none` 与旧路径行为等价（除并发度）。
- **测试**：`cargo test --workspace --features host-test --lib egdf::` 30 passed / 0 failed。其中队列 6 项覆盖 FIFO + 完成、容量 256 + 移除失败、非阻塞拒绝、无竞争直通、4 线程 × 32 请求无丢失/重复、复合设备无队列；原 EGDF 17 项回归全部通过。
- **锁序**：`BLOCK_QUEUE.block_queue` / `BLOCK_DRIVER.block_driver` / `COMPOSITE_DRIVER.composite_dev` 已登记 `scripts/lock_class_order.json` 与 `docs/explain/ref-lock-order.md` 层级 14；`python3 scripts/audit_deadlock_matrix.py` 0 违规（锁类 22/64，静态未分类 859 vs 基线 880，新增 0）。
- **门禁（2026-12-03）**：`./ci/build.sh all` 双架构通过；内核 clippy pedantic（x86_64 + aarch64）与 host-tests / src/user / 壳 / edgine-abi clippy 通过；`rustfmt --check` 0 差异；`make test-host` 退出 0；`make test-kernel-host` 12 + 770 + 676 = 1458 passed / 0 failed；`bash ci/audit.sh full` 通过（QEMU 2/2、D5 aarch64 EGFS 三相、Lockbud 4/4 零发现、性能全表在预算内）；`make -f Makefile.ci ci-rustdoc` 双架构 0 源码级 link 错误 / 0 私有项链接；`audit_deadlock_matrix.py` 0 违规。
- **依赖**：B-01。
- **状态**：[X]

### B-03 `deadline` 机械盘策略

- **描述**：在 B-02 的队列上实现 `deadline` 精简版，机械盘默认启用；SSD/NVMe 仍默认 `none`。
- **方案**：读/写两棵 LBA 有序树 + 截止期 FIFO + 批内 C-LOOK 方向 + 写饥饿守卫 + Flush 屏障；按设备能力选择策略，策略可编译期固定，先不做运行时切换。
- **实现**（2026-12-03）：
  - `BlockQueue` 增加 `BlockPolicy::{None, Deadline}` 与 `BlockOp::Flush`；`BlockHandle::new` 在注册时只读一次 `blk_is_rotational()`：旋转介质固定 `deadline`，非旋转/未知默认固定 `none`，不做运行时切换。
  - `DeadlineQueue`：读/写各一棵 `BTreeMap<lba, VecDeque<BlockRequest>>`；`read_expiry` / `write_expiry` 为 `(deadline_ms, id) -> lba` 的到期索引；`read_cursor` / `write_cursor` 做 C-LOOK 单向扫描；常量 `DEADLINE_READ_MS = 500`、`DEADLINE_WRITE_MS = 5_000`、`DEADLINE_READ_BATCH = 16`。
  - 选择顺序：最早 Flush 先作为全屏障（B-00 冻结口径，需此前读写全部完成）；到期请求按 `(deadline, id)` 插队；正常路径 C-LOOK；连续 16 个读后强制可执行写；到期读同样受写饥饿守卫约束。依赖判定按半开区间 `[lba, lba + sectors)` 做跨 op 重叠检查，后提交请求不得越过先提交的重叠请求。
  - 只重排等待队列；`try_direct()` 仍只在队列空闲时直通；单 runner 仍是唯一执行者；不抢占已下发给 ATA/AHCI/NVMe 的 I/O；生产队列仍未实现请求合并。
  - 媒体识别：ATA `IDENTIFY words[216]`、AHCI `buf[434..436]` 解析 word 217；`1` 为非旋转，`0` 未报告按旋转盘保守处理，其他转速值按旋转盘。NVMe/virtio/未知驱动保持默认 `none`。
  - Flush 接线：`BlockDevice::blk_flush` 及其 ATA `FLUSH CACHE`、AHCI `0xE7`（PRDTL=0）、NVMe `0x00`、VirtIO `VIRTIO_BLK_T_FLUSH` 实现；复合设备逐子盘下发；EGFS `write_uberblock_to_disk` 在 uberblock 写完成后调用 `hdd_flush`，flush 失败使本次 sync 返回错误。
- **验收**：随机 4K QD32 的 IOPS 不低于同盘 `none` 基线；p99 不出现秒级恶化；写请求在持续读压力下仍有服务；同 LBA 顺序与 Flush 语义有专门回归；负控制（去掉截止期/去掉饥饿守卫/去掉 Flush 屏障）能让对应测试变红。
- **验收口径说明**：B-03 收口时队列为单 runner QD1；QD32/随机 4K IOPS/p99 的实测按原计划与 B-04 同批推进，不在 B-03 声称完成。B-04 已提供块队列/驱动级 QD32 探针与 NCQ 通路，系统级 IOPS/p99 仍归 B-05。请求合并同样未在 B-02/B-03 生产队列落地，B-00 host 模型中的合并语义留待后续阶段（B-05 前）决定是否移植。
- **测试**：
  - `cargo test --workspace --features host-test --lib egdf::`：41 passed / 0 failed；其中 `egdf::block_queue` 17 项，覆盖 `none` FIFO/直通/并发/复合无队列，以及 `deadline` 的 C-LOOK 回卷、到期插队、写饥饿、同 LBA 与重叠区间顺序、Flush 全屏障、Flush 后高优先级读、移除失败、随机顺序保持。
  - `make test-kernel-host`：退出 0；`12 + 771 + 689 = 1472 passed / 0 failed`（kernel-functions 771、kernel-privileged 689、kernel 12）。
  - `make test-host`：退出 0，全部 suite 通过。
  - 负控制（临时改源码、跑对应单项、恢复）：让 `pick_expired` 返回 `None` → `test_deadline_expired_request_jumps_scan` 变红（left 100 / right 300）；把写饥饿阈值短路为 `false` → `test_deadline_write_starvation_guard` 变红（left 16 / right 1000）；让 Flush 不取屏障 id → `test_deadline_flush_blocks_later_high_priority_read` 变红（left Read / right Write）。三次均已恢复并复跑绿。
- **锁序**：未新增锁类；仍为 level 14 的 `BLOCK_QUEUE.block_queue` / `BLOCK_DRIVER.block_driver` / `COMPOSITE_DRIVER.composite_dev`；`python3 scripts/audit_deadlock_matrix.py` 与 Lockbud 4/4 由 full 审计覆盖。
- **门禁（2026-12-03）**：`./ci/build.sh all` 双架构 `Passed: 6 Failed: 0`；内核 clippy pedantic（x86_64/aarch64）与 host-tests / src/user / 壳 / edgine-abi 全通过；`rustfmt --edition 2024 --check` 本次修改文件 0 漂移；`make test-host` 退出 0；`make test-kernel-host` 1472 passed / 0 failed；`bash ci/audit.sh full` 全绿（双架构 check、clippy 四树、审计腿 17/17、性能 24 项在预算内、Lockbud 4/4、QEMU 2/2、D5 aarch64 EGFS 三相、thread-stress 6/6、initramfs/reboot 全过）；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0 / 0 源码级 link 错误。
- **风险/边界**：AHCI/VirtIO 的 Flush 命令已在 QEMU 磁盘启动腿覆盖；NVMe 的 Flush 仅完成 host 单测与双架构编译，未做真机掉电/缓存一致性实验；当前 `Flush` 的队列屏障语义有 host 回归，硬件落盘保证只到“驱动成功执行 FLUSH 命令”这一层。请求合并、QD32 性能与真机 p99 仍为后续项。
- **依赖**：B-02；性能验收与 B-04 同批，否则 QD1 会掩盖收益。
- **状态**：[X]

### B-04 AHCI 队列深度与 NCQ

- **描述**：把 AHCI 从“slot 0 + 单命令 + 轮询”推进到“多 slot + 多命令 + 完成中断”，为机械盘提供 QD32 的在飞能力。
- **方案**：命令表/命令列表按 slot 分配；`PxSACT`/`PxCI` 与完成中断配合；实现 `Read FPDMA Queued` / `Write FPDMA Queued`；错误路径做端口复位与请求失败收敛；先单队列，不做多队列。B-03 已落地 AHCI `FLUSH CACHE`（0xE7，无数据阶段），本阶段只补 NCQ 多命令能力。
- **实现**（2026-12-03）：
  - 块层批量契约：`BlockDevice` 新增 `blk_queue_depth() -> u16`（默认 1）与 `blk_execute_batch(&mut [BlockBatchRequest])`；`BlockBatchOp::{Read, Write, Flush}` 与 `BlockBatchRequest{op,lba,sectors,buf_addr,buf_len,result}` 作为驱动批量入口。默认实现按请求顺序复用 `blk_read`/`blk_write`/`blk_read_multi`/`blk_write_multi`/`blk_flush`，未覆盖的驱动语义不变。
  - 队列批派发：`BlockQueue` 增加定长 `BlockBatch`（`[Option<BlockRequest>; 32]`），`BlockHandle::drain` 循环 `next_batch(queue_depth)` → 锁外调用 `blk_execute_batch` → 按元素 `result` 逐个 `complete`；`in_flight` 由批大小递减，不再在单请求完成时归零。`DeadlineQueue`/`PendingQueue` 的 `pick_batch` 保证 Flush 独占批、后续数据不能越过屏障；队列深度在注册期只读一次。
  - QD1 快路径：`queue_depth == 1` 时保留 `try_direct` 直通，但直通结束先走 `end_direct()` 判空，空队列不构造 32 槽 `BlockBatch`，把 `blk_dev_dispatch` 从 334 ns/op 拉回 253.6 ns/op（预算 280）。
  - AHCI 多 slot：命令表由单张 256 B 改为 32 张连续独立表（8 KiB），命令列表仍 32 个 Command Header；`AhciCmdListHandle` 提供按 slot 的 `cmd_table_virt_for/phys_for`。`AhciPort::execute_batch` 在 NCQ 可用时把每个请求填入独立命令表，`tag = slot`，置 `PxSACT` 后一次置 `PxCI`，等待 `PxCI | PxSACT` 对应位清零。
  - NCQ FIS：新增 `READ FPDMA QUEUED`（0x60）/`WRITE FPDMA QUEUED`（0x61）；tag 放 `Sector Count[7:3]`，16 位扇区数放 `Features` 低/高字节。`device` 字段修正到 H2D FIS 偏移 7、`lba3` 移到偏移 8，并补 `test_h2d_fis_layout` 锁布局；单 Flush 仍走既有 `0xE7`（PRDTL=0）单命令路径。
  - NCQ 门控：只有 HBA `GHC_CAP.SNCQ` 与 IDENTIFY word 76 bit 8 同时成立才启用；深度取 word 75 低 5 位 + 1，上限 32，否则 1。`AhciBlockDevice::blk_queue_depth` 返回注册期探测值；`!ncq` 时 `execute_batch` 逐请求走 `execute_one` 单命令回退。
  - 完成中断：`probe_ahci` 尝试 MSI，成功则注册 `ahci_msi_irq_handler` 并给活动端口写 `PxIE`；ISR 只做 `AHCI_IRQ_EPOCH`/`AHCI_IRQ_COUNT` 原子更新与限频日志，不取锁、不分配、不 ack；`PxIS` 由进程上下文批量/单命令路径应答。B-04 当批 I/O 完成仍由同步轮询 `PxCI|PxSACT` 收口；B-04.1 把 ISR 改成 raise Block softirq，并由 softirq 唤醒等待者（见下）。无 MSI 保持轮询，未实现 INTx 电平 ack。
  - 错误收敛：NCQ 批的完成条件包含超时、`PX_IS_TFE`、`TFD.ERR`、`PxSERR != 0`；失败统一 `recover_port`（清 `PxSERR/PxIS`、停 `PxCMD.ST`、COMRESET、重新 `enable` 并恢复 `PxIE`），整批返回 `-EIO`；复位失败把端口标记为不可用，后续请求快速失败。驱动侧对超过 32 的批直接整批 `-EINVAL`，避免 `1u32 << slot` 越界。
  - 诊断腿：新增 `ahci-qd-probe` 诊断 feature、`BlockHandle::qd_probe(32)` 与 `scripts/x86_64_ahci_qd_boot_test.sh`；日常镜像不编译探针。
- **验收**：
  - **QD32 并发完成**：QEMU q35 + ich9-ahci + 128 MiB ide-hd 上，`AHCI QD probe: submitted=32 completed=32`；同一批 32 个 tag 由一次 `PxSACT/PxCI` 发布，全部完成。日志见 `other/build/log/ahci_qd_boot_format.log` / `..._remount.log`。
  - **完成中断**：同腿 `AHCI: MSI completion IRQ enabled, vector=65`，并观测到 `[AHCI] completion IRQ N fired`。
  - **数据通路**：空盘首启经 NCQ 写完成 `FORMAT: Complete`；同盘复启读回 `Valid uberblock found (txg=2)`，`EGFS mounted at /disk`，`[SWROOT] PASS`。
  - **错误/超时/热插拔 slot 收敛**：代码路径统一走 `recover_port` + 整批 `-EIO`，端口复位清 `PxCI/PxSACT`；QEMU 腿未做故障注入，slot 回收为静态路径与复位后重启验证，未见泄漏。
  - **NCQ 关闭回退**：`ahci_ncq_depth` 六组门控单测覆盖 HBA 无 SNCQ、设备无 NCQ、深度 1/16/32/截断；`!self.ncq` 分支逐请求 `execute_one`。未做“无 NCQ 真盘”负控制，回退路径未在 QEMU 真跑中点亮。
  - **QEMU AHCI 腿**：`./scripts/x86_64_ahci_qd_boot_test.sh` PASS（format + remount 两启）；真机腿可选，本轮未验真盘。
- **测试**：
  - `make test-kernel-host`：`12 + 772 + 694 = 1478 passed / 0 failed`；新增 `test_ahci_ncq_depth_gate`、`test_h2d_fis_ncq_tag_and_count`、`test_h2d_fis_layout`、`test_batch_dispatch_multiple_requests`、`test_batch_stops_at_flush_barrier`、`test_end_direct_clears_idle_but_keeps_pending`。
  - `make test-host`：全部 suite 通过。
  - `bash ci/audit.sh full`：见门禁；性能 24 项在绝对预算内（`blk_dev_dispatch` 253.6 ns/op / 280）。
  - QEMU 默认启动 `./scripts/qemu_boot_test.sh x86_64`：1/1 通过；AHCI 腿见上。
- **锁序**：未新增锁类；`BLOCK_QUEUE.block_queue` / `BLOCK_DRIVER.block_driver` / `COMPOSITE_DRIVER.composite_dev` / `AHCI_CONTROLLERS` 仍为 level 14；批量派发在队列锁外取驱动锁，ISR 不取锁。`python3 scripts/audit_deadlock_matrix.py` 与 Lockbud 由 full 审计覆盖。
- **门禁（2026-12-03）**：`./ci/build.sh all` 双架构 `Passed: 6 Failed: 0`；clippy pedantic 双架构 + host-tests/src/user/壳/edgine-abi 通过；`rustfmt` 零漂移；`make test-kernel-host` 1478/0；`bash ci/audit.sh full` 全绿；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0。
- **风险/边界**：
  - 完成中断只接 MSI；无 MSI 回退轮询，INTx 电平中断未实现。B-04 当批 ISR 只计数/推进纪元；完成唤醒与 NCQ-off 负控制在 B-04.1 收口。
  - NCQ 批量只覆盖 AHCI 单端口单队列；未做多队列、请求合并、NCQ 错误日志（READ LOG EXT）解析。
  - EGFS `spa.read_bp` 仍在 vdev 锁内做同步块 I/O，用户态文件读无法把队列压到 QD32；QD32 证据是块队列/驱动级探针，不是文件系统 IOPS。B-05 再做系统级基准。
  - 真机 SATA HDD/SSD 未验；QEMU `ide-hd` 的 NCQ 时序与真实盘可能不同。
- **依赖**：B-02/B-03；系统级 QD32 IOPS/p99 归 B-05。
- **状态**：[X]

### B-04.1 边界收口：NCQ 强制关闭负控制与完成中断唤醒

- **描述**：把 B-04 遗留的两条边界收口：一是用诊断 feature 强制关闭 NCQ，在 QEMU 上跑通“单命令回退”负控制；二是把完成中断从“只观测”推进到“ISR → Block softirq → 唤醒等待者”，同时保持 `BLOCK_DRIVER` 睡眠锁外等待。
- **方案**：
  - **NCQ-off 负控制**：`src/kernel/Cargo.toml` 与 `functions/Cargo.toml` 增加 `ahci-ncq-off` feature；`ahci_ncq_depth` 在该 feature 下直接返回 1，忽略 `CAP.SNCQ`/IDENTIFY 能力位。默认构建不含此 feature，生产能力探测不变。单测分为默认 `test_ahci_ncq_depth_gate` 与 `#[cfg(feature = "ahci-ncq-off")] test_ahci_ncq_forced_off`。
  - **QEMU 双模式**：`scripts/x86_64_ahci_qd_boot_test.sh` 支持 `ncq` / `ncq-off`；负控制用 `KERNEL_FEATURES="ahci-qd-probe ahci-ncq-off"`，日志名带模式，断言 `NCQ 回退单命令 depth=1`、`QD probe: submitted=1 completed=1`、`FORMAT: Complete`、复启 `Valid uberblock`/`EGFS mounted`/`[SWROOT] PASS`，并 forbid `NCQ 启用 depth=32` 与 `submitted=32 completed=32`；正控制保留 depth=32、QD32、MSI 与两启数据通路断言。
  - **批等待句柄**：`BlockDevice::blk_batch_begin` 返回 `Option<BlockBatchWait>`；`BlockBatchWait` 包 `BlockBatchWaitState`（`wait`/`finish`）。`BlockHandle::drain` 只在 `BLOCK_DRIVER.block_driver` 锁内做 `begin`，`wait` 与 `finish` 都在锁外；队列单 runner 保证同一设备串行，AHCI 内部用 `AHCI_CONTROLLERS` 串行化。
  - **AHCI 令牌**：`AhciBatchState{mask,dma_bufs}` + `AhciBatchWait{controller_index,port_index,state}`；`start_batch` 负责校验/分配 DMA/`clear_sata_error`/ack/`issue_ncq_commands`，`finish_ncq_batch` 负责 pending/TFE/ERR/SERR 判定、`recover_port`、ack、读请求回拷与结果回填。`blk_execute_batch` 保留为 begin+wait+finish 兼容包装。
  - **完成中断唤醒**：`AHCI_IRQ_WAITERS[16]` 固定原子槽；`ahci_irq_register_waiter`/`unregister` 做 pid 幂等 CAS；ISR 只推进 `AHCI_IRQ_EPOCH`、计数并 `raise_softirq(Block)`；`block_softirq_handler → ahci_irq_softirq` 先清槽再 `scheduler_unblock(pid)`，前 5 次打印 `completion IRQ woke pid=`。ISR 不取锁、不分配、不 ack 设备，`PxIS` 仍由进程上下文 `finish_ncq_batch`/`recover_port` 应答。
  - **中断使能修正**：AHCI `PxIE` 增加 `SDBE`（Set Device Bits，NCQ 完成 FIS 使用 bit 3；只开 `DHRE|TFEE` 会收不到 NCQ 完成）；每次 `start_batch`/`finish`/`recover_port` 同时应答端口 `PxIS` 与全局 `GHC_IS`，避免全局状态锁存后 MSI 只投递一次。
  - **IF=0 等待边界**：`process_current_is_kernel()` + 启动期 pid 判据让内核线程走 `poll_until_ms`，不让 IF=0 上下文进入睡眠阻塞；用户进程保留 `process_block_prepare`/`process_block_finish` 睡眠等待，并在完成/超时后 `unregister` + `process_sleep_until_clear`，避免残留 `sleep_until` 误唤醒。
- **验收**：
  - QEMU `ncq`：PASS；`NCQ 启用 depth=32`、`AHCI: MSI completion IRQ enabled`、`AHCI QD probe: submitted=32 completed=32`、首启 `FORMAT: Complete`、复启 `Valid uberblock found (txg=2)` + `EGFS mounted at /disk` + `[SWROOT] PASS`。
  - QEMU `ncq-off`：PASS；`NCQ 回退单命令 depth=1`、`QD probe: submitted=1 completed=1`、首启 `FORMAT: Complete`、复启 `Valid uberblock found` + `EGFS mounted` + `[SWROOT] PASS`；未出现 `depth=32` 或 `submitted=32 completed=32`。
  - **唤醒证据口径**：本次 QEMU 正控制观测到 `completion IRQ N fired` 真实投递，但启动期 EGFS init 是内核线程（IF=0），等待走轮询，未出现 `woke pid=`；因此 QEMU 腿不断言该日志，改由 host 单测 `driver::storage::ahci_waiter_tests::test_softirq_clears_waiter_and_counts_wake` 与 `test_register_waiter_is_idempotent` 覆盖“ISR→softirq→清槽→wake count”的等待者记账。用户进程的睡眠唤醒路径保留，但本轮没有可复现的慢 I/O 使其在 QEMU 点亮，列为边界而非已验。
- **测试**：
  - `make test-kernel-host`：`12 + 772 + 696 = 1480 passed / 0 failed`；含 `test_softirq_clears_waiter_and_counts_wake`、`test_register_waiter_is_idempotent`。普通测试配方不点亮 `ahci-ncq-off`，`test_ahci_ncq_forced_off` 由独立 feature 腿执行：`cargo test --workspace --features host-test,ahci-ncq-off --lib test_ahci_ncq_forced_off` → `1 passed / 0 failed`。
  - `./scripts/x86_64_ahci_qd_boot_test.sh ncq` 与 `... ncq-off`：两模式各 format/remount 两启 PASS；正控制日志 `completion IRQ 1..5 fired`。
  - 其余六门槛见下。
- **锁序**：未新增锁类；`BLOCK_QUEUE.block_queue` / `BLOCK_DRIVER.block_driver` / `COMPOSITE_DRIVER.composite_dev` / `AHCI_CONTROLLERS` 仍为 level 14。新增约束是 `BLOCK_DRIVER` 的 `begin` 后立即释放，`wait`/`finish` 不再取 `BLOCK_DRIVER`；AHCI 的 `AHCI_CONTROLLERS` 只在 `start/finish/ncq_batch_done` 短临界区持有。QEMU lockdep 未再出现 `releasing lock ... not held` 或 `acquiring sleep lock in IRQ context`。
- **门禁（2026-12-04）**：七门槛全绿。`./ci/build.sh all` 双架构 `Passed: 6 Failed: 0`；`make test-host` 全部 suite `0 failed`；`make test-kernel-host` `12 + 772 + 696 = 1480 passed / 0 failed`；`bash ci/audit.sh full` 全绿（17/17 审计腿、P-49 11/11；clippy pedantic 双架构 + host-tests/src/user/壳/edgine-abi、rustfmt、Lockbud、QEMU 双架构 2/2、线程压力 3×2、载体/EGFS/UEFI/reboot 腿均通过）；`make -f Makefile.ci ci-rustdoc` x86_64/aarch64 均 exit 0；`./scripts/x86_64_ahci_qd_boot_test.sh ncq` 与 `... ncq-off` 均 PASS（各 format/remount 两启）。`ahci-ncq-off` feature 单测独立腿 `1 passed / 0 failed`。
- **风险/边界**：
  - 内核线程 IF=0 轮询意味着启动期即使完成中断已投递，也不会用睡眠等待；这是当前调度器 `process_switch_asm` 先 `cli` 再 `pushfq` 保存 RFLAGS 的直接结果，不是 AHCI 特例。要真正让内核线程睡眠等待，需要另立调度器/上下文切换项，不在 B-04.1 范围。
  - QEMU `ide-hd` 的 NCQ 完成时序与真实 SATA 盘不同；真机 SATA 仍未验，保持“未验真盘”声明。
  - 完成中断只接 MSI；无 MSI/INTx 仍回退轮询。`SDBE` 与 `GHC_IS` 应答是 AHCI 1.3.1 标准路径；QEMU 错误/超时注入归 B-04.2，真机错误注入仍未验。
  - EGFS `spa.read_bp` 仍在 vdev 锁内同步块 I/O，QD32 证据仍是块队列/驱动级探针，不是文件系统 IOPS；系统级基准与 EGFS 异步化归 B-05。
- **依赖**：B-04；完成路径硬化归 B-04.2，系统级 QD32 IOPS/p99 与 EGFS 异步化归 B-05。
- **状态**：[X]

### B-04.2 完成路径硬化：用户进程唤醒与错误/超时注入

- **描述**：把 B-04.1 的“QEMU 未点亮用户进程睡眠唤醒”和“未做错误/超时注入”两条证据缺口收口；不改 IF=0 内核线程轮询（属调度器/上下文切换项）。
- **方案**：
  - **双盘测试拓扑**：`scripts/x86_64_ahci_qd_boot_test.sh` 增加 `wake` / `wake-fault` 模式；q35 ich9-ahci 的 `ide.1` 挂 128 MiB `ide-hd`（`ahci0-p1`），启动盘 `ide.0` 不节流；第二盘用启动期 `throttling.iops-total=20` 把单次完成拉到跨调度窗口。`-boot order=d` 固定从 CD 启动，避免格式化后的磁盘 MBR 抢先。
  - **用户进程等待**：`SYS_AHCI_QD_WAKE = PRIVATE_BASE + 750` 在用户上下文对最后一块 AHCI 盘做 128 次单扇区读；`wait_ncq_batch` 不再用 `process_current_is_kernel()` 降级用户子进程，pid>4 走 `process_block_prepare` / `process_block_finish` 睡眠路径。当时以 `irq_reset_process_context()` 在 CPL3 入口与 `process_block_finish` 后归零 IRQ 嵌套深度修复“IRQ handler 内切任务导致深度泄漏 → `-EBUSY`”；该边界兜底已在 LC-0-d 根治中移除（挂起重调度统一移至 `irq_exit()` 之后，嵌套内由 `in_irq_context()` 守卫延后消费；信号的停止等待/致命退出同样由 `do_signal_deliver -> bool` 标记后经冷路径 `finish_signal_post()` 在 `irq_exit()` 之后落定）。
  - **完成中断应答**：ISR 先经无锁 HBA 登记表应答 `PxIS.DHRS|SDBS`，再推进完成 epoch；避免电平 MSI 在慢 I/O 窗口形成 IRQ 风暴。`completion IRQ woke pid=` 前 64 次全部记录，之后每 1000 次记录一次。
  - **完成竞态负控制**：`SYS_AHCI_QD_RACE = PRIVATE_BASE + 752` 在 `process_block_prepare` 成功后人为推进完成 epoch，精确构造“完成落在 `ncq_batch_done` 检查与置 Blocked 之间”；等待循环必须靠 epoch 复核撤销阻塞并重新登记，随后同批 I/O 仍成功。
  - **错误/超时注入**：`SYS_AHCI_QD_FAULT = PRIVATE_BASE + 751` 在同一批 **全部完成之后** 强制按超时返回（`AHCI_FORCE_POST_COMPLETION_FAULT_ONCE`），驱动走 `recover_port`（COMRESET + 重新使能），整批返回 `-EIO`；不用在途强制超时（该形态在 QEMU 中会使 tag 失效并触发内核 `[FAULT]` 循环，已回退）。
- **验收**：
  - `wake` 模式 PASS：二启日志含 `[AHCI-WAKE] PASS completed=128`、`completion IRQ woke pid=11`（15 次）、`[AHCI-WAKE] RACE`/`FAULT` 不出现失败；QMP `sd1 rd_operations 16 → 144`（+128），`sd0` 不变。
  - `wake-fault` 模式 PASS：日志含 `injected post-completion timeout`、`端口 1 NCQ 批失败: completed=false ... CI=0 SACT=0`、`[AHCI-WAKE] FAULT PASS`、`injected completion race`、`[AHCI-WAKE] RACE PASS`、`[AHCI-WAKE] PASS completed=128`；复位后同盘 128 次读全部成功，无内核 `[FAULT]` 循环。
  - `make test-kernel-host` 不回归（`12 + 772 + 696 = 1480 passed / 0 failed`）。
  - 七门槛全绿，文档回填。
- **锁序**：不新增锁类；`AHCI_CONTROLLERS` 仍只做短临界区，ISR/softirq 不取锁；HBA 应答表为无锁原子数组。
- **风险/边界**：
  - `wake` 二启固定 `-smp 1`：`-smp 2` 下 QEMU 偶发 AP 定时器早停（`CPUs: 1/1024`、`c1` 冻结、60 s 不到 READY），与本项代码无因果；单 vCPU 足以验证用户进程睡眠/完成中断唤醒，避免把 AP 抖动混进判据。
  - 超时注入是“完成后超时”而非真在途超时；`blkdebug` 未接入，写错误未单独注入。两者均归“QEMU 未验真盘错误时序”，不冒充真机能力。
  - IF=0 内核线程仍走轮询；本项只证明用户进程睡眠唤醒，不改变调度器 RFLAGS 语义。
  - 真机 SATA 与真机错误注入仍未验。
- **依赖**：B-04.1。
- **状态**：[X]

### B-05 系统级评测与 EGFS 异步化

- **描述**：建立可重复的系统级块层基准，并完成 EGFS `spa.read_bp` 的 vdev 锁内同步 I/O 收口，作为 **0.1 的性能收口口**；不把 QEMU 数字冒充真机。
- **方案**：
  - **EGFS 异步化**：把 `spa.read_bp` 的同步块 I/O 移出 vdev 锁等待，复用 B-04.1 的 `BlockBatchWait`；保持 vdev 生命周期与锁序，补 host 单测和 QEMU 文件读回归。目标是用户态文件读能形成多请求在途，而不是只测块队列探针。
  - **基准**：host 侧调度模型 + QEMU AHCI 启动/读写腿 + 可选真机 SATA HDD/SSD；测顺序 1 MiB QD1、随机 4K QD1/QD32、70/30 混合、1-8 线程；记录 IOPS、MB/s、p50/p99、CPU%。
  - **口径**：分别报告裸设备与 EGFS 文件读；QD32 若因 vdev 锁/单队列无法达成，明确写上限与瓶颈，不用块队列探针代替文件系统读数。
- **验收**：报告写清硬件型号、队列深度、请求大小、裸设备/文件系统口径；至少一组 EGFS 文件读的 QD1/QD32 读数（若异步化未达成则明确写“未达 QD32”及原因）；没有真机明确写“未验真盘”；结论只声明实测范围。
- **依赖**：B-04.2 完成路径硬化；B-01/B-02/B-03/B-04/B-04.1。
- **状态**：[X]
- **详情**：`spa.read_bp` 在锁内取 vdev config、锁外 `read_dva`；新增 `read_bp_range` 支持对象内区间读；`vdev.read_sectors_with_config` 一次多扇区，不再逐 512 B；`egfs_data.read` 按 4 KiB 块循环。host `egfs_disk_persist_test` 11 用例全过，含锁外并发 `max_active == 2` 与区间读。QEMU `bench` 腿首启六相 PASS，报告见 [block-system-bench.md](../report/block-system-bench.md)。已知限制：EGFS 单 BP 对象不能持久化 4 MiB 文件，基准只跑首启；QD8 3,200 IOPS 为 QD1 的 1.33×，QD32 反降 2,169 IOPS，深队列未扩展；70/30 为只读混合，写路径短写单列；CPU% 未采集（目标内核 `getrusage` 不支持子进程统计）；无真机。

### B-06 BFQ 评估（触发式，默认不启动）

- **描述**：只有出现“桌面交互公平/多用户 QoS”明确需求时才评估 BFQ 类策略；不在 0.1 默认范围。
- **方案**：先做 per-process/cgroup 队列和预算模型，再决定是否进内核；如果 CPU 开销或复杂度超过收益，明确否决。
- **验收**：有对比数据证明交互延迟改善，且吞吐/CPU 不出现不可接受退化；否则不做。
- **依赖**：B-03 稳定运行一段时间。
- **状态**：[]

## 5. 测试与验收口径

- **模型测试**：host 侧纯模型，确定性时钟，随机请求序列 + 暴力重算；覆盖合并、排序、截止期、饥饿、屏障、设备移除。
- **契约测试**：`buf.len()` 非 512 倍数、超过设备最大扇区、跨设备边界、LBA 溢出、零长度请求。
- **负控制**：分别关闭合并、截止期、写饥饿守卫、Flush 屏障，确认对应测试会红；不能只测“全绿”。
- **锁序**：新队列锁入 `scripts/lock_class_order.json`，跑 `scripts/audit_deadlock_matrix.py` 与 lockdep 腿；禁止在 `EGDF_DEVICES` 锁内等 I/O。
- **QEMU**：AHCI 启动 + 裸设备读写 + 文件系统读写；至少跑一轮设备移除/超时注入。
- **真机（可选）**：SATA HDD、SATA SSD、NVMe 各一块；没有真机就在报告里写“未验真盘”，不得用 QEMU 数字替代。
- **指标**：顺序吞吐、4K 随机 IOPS（QD1/QD32）、70/30 混合 p99、CPU 占用、命令数/合并率。验收用相对基线，不硬编码与硬件无关的绝对 IOPS。

## 6. 风险与回滚

| 风险 | 处理 |
|---|---|
| 重排破坏同 LBA / Flush 语义 | 队列层强制依赖与屏障；B-03 专门回归；负控制必须红 |
| `EGDF_DEVICES` 锁跨 I/O 导致死锁/串行 | D9 固定为“只查找、不跨 I/O”；B-02 先改这一处 |
| 缓冲区生命周期越界 | 同步 API 栈上等待；异步 API 未设计前不暴露；完成路径不碰用户指针 |
| AHCI NCQ 错误恢复复杂 | B-04 单独阶段；端口复位/超时/热插拔专项；保留单命令回退 |
| 队列深度增加 p99 | HDD 默认 QD 4-16；QD32 只做吞吐测试；deadline 优先保截止期 |
| `BTreeMap` 在 IRQ 分配 | IRQ 只标记完成；入队/分配在进程上下文 |
| 复合设备递归调度 | B-00 已选路线②：复合设备不建自己的队列，子盘入子盘队列；B-02 断言复合设备无队列，0.1 不给复合设备挂 `deadline` |
| BFQ 范围失控 | B-06 触发式；D6 默认不做；不进入 0.1 |
| 用 QEMU 数字宣称真盘能力 | B-05 强制写硬件与口径；无真机写“未验真盘” |

**回滚**：策略按设备类型编译期选择；`deadline` 出问题可切回 `none`，不保留死代码开关。B-04 的 NCQ 必须保留“单命令回退”路径；B-01 的多扇区入口必须保留默认单扇区循环，旧驱动不被强制改。

## 7. 待裁定

1. **`deadline` 默认值**：读 500 ms / 写 5 s 是否直接采用，还是按 Edgine tick 与负载另定。
2. **策略切换面**：编译期固定，还是 devtree/启动参数按设备选择；0.1 建议不做运行时切换。
3. **队列深度**：ATA PIO 固定 1；AHCI 先 8 还是直接 32；NVMe 何时接多队列。
4. **复合设备路线（已裁定）**：选②——复合设备不建自己的调度队列，子盘 I/O 进子盘队列；B-02 落地“复合设备无队列”断言，0.1 不给复合设备挂 `deadline`。
5. **BFQ 是否存在真实需求**：没有明确桌面交互/多用户 QoS 需求就不启动 B-06。

## 8. 变更历史

| 日期 | 变更 |
|---|---|
| 2026-12-03 | 初稿：三家族体系对比后的 Edgine 调度工程册；冻结 D1-D7/D9，D8/D10 待裁定；未改生产代码 |
| 2026-12-03 | 用户裁定 D8=乙、D10=进入 0.1 且 `deadline` 一期收；新增 §3.8 EGDF 角色与复合设备递归风险，B-00 验收同步 |
| 2026-12-03 | B-00 收口：host 参考模型 12 项通过；复合设备路线选②（不建自己的队列，子盘入队）；B-00 `[X]` |
| 2026-12-03 | B-01 收口：`BlockDevice` 批量契约、EGDF 分块、ATA/AHCI/NVMe 多扇区路径与 host/内核测试落地；B-01 `[X]` |
| 2026-12-04 | 按用户裁定拆两条：新增 B-04.2 完成路径硬化（用户进程唤醒 + 错误/超时注入）；B-05 改为系统级评测与 EGFS 异步化，依赖 B-04.2 |
| 2026-12-04 | B-05 收口：`read_bp` 锁外化、`read_bp_range` 与多扇区读落地；QEMU 首启六相基准 PASS；报告 `docs/report/block-system-bench.md`；QD32 未线性、单 BP 不可持久化 4 MiB 文件等限制已写明 |
