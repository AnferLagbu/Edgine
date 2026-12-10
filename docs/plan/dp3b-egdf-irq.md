# DP-3b EGDF 用户态 IRQ 应答与独占线

> **定位**：DP-3 的 EGDF 接线只做到“无主 IRQ 的信号通知”，缺少停线/应答、共享线仲裁与通知上下文隔离。DP-3b 把这条通道提升为“可用的无主、非共享、电平/边沿线用户态 IRQ 路径”，不追求 VFIO 级隔离。
>
> **边界**：本册只做 EGDF 与 arch 中断控制器可闭合的部分。MSI/MSI-X vector 路由、IOMMU/SMMU 隔离、内核已占用设备移交不在本册内；它们仍是 EGDF 之外的前置条件。

**基线**：`0d83543a`（DP-3 netfilter/EGDF/opt-in tickless 已本地提交，未推送）。

**出口定义**：B1–B3 全部 `[X]`；双架构构建、full 审计、host-tests、kernel-host、rustdoc、QEMU 全绿；`EGDF_DRIVER_IRQ_ACK` 真实接线；路由独占、释放、进程退出清理与 ACK 负控制由 host 单测覆盖；共享线与内核占用线在 bind 阶段明确拒绝。**真实 IRQ 线注入**由后续 `docs/plan/egdf-user-driver-e2e.md` 的 QEMU edu 测试设备补上：`mask → notify → ack → unmask` 已在 x86_64 真线端到端通过，本册不把该 E2E 的证明面重复计入自身出口。

---

## B1 IRQ 路由表与独占线

- **描述**：把“按 `devtree_find_by_irq` 查节点”改成“按 IRQ 查路由表”，避免硬中断里取 `DEV_TREE` 锁；同一条线只允许一个用户节点持有。
- **方案**：新增 `MAX_EGDF_IRQ = 1024` 的 `IrqRoutes`（`node` / `seq` / `masked` / `pending` 四个原子数组），整块用 `alloc_zeroed` 从内核堆分配并由 `AtomicPtr` 发布一次，不释放；路由表延迟到首个 `bind` 才分配，避免启动期堆分配改变 initrd/磁盘缓冲落位（QEMU 带盘腿对该布局敏感，已用对照实验确认）。`bind` 时校验节点 `interrupts`、`DEVICE_CAP_IRQ`、内核 handler 占用与第二用户节点占用，成功后 `compare_exchange(0, node_id)` 占线；`unbind` 与进程退出按 `node_id` CAS 释放并在必要时解屏蔽。`pid` 不单独建表，softirq 通过 `devtree_get_user_mapped(node_id)` 解析，避免 bind 与首条中断的发布竞态。x86 只接受 legacy `<16`；aarch64 接受合法 SPI。
- **状态**：[X]
- **详情**：已落地。`kernel_irq_owned` 在 x86 走 `IdtManager::irq_has_handler`（`irq >= 128` fail-closed，`>=16` 直接按已占用拒绝），aarch64 走 `gic::device_spi_has_handler`；`egdf_irq_maskable` x86 仅 `<16`，aarch64 要求合法 SPI。`irq_route_claim` 用 `ensure_irq_routes` 懒分配，CAS 占线成功后先 `egdf_irq_mask` 静默旧线，再清 `seq/pending/masked`，最后先发布 `masked=false`、再 `egdf_irq_unmask` 打开平台线（x86 IOAPIC 启动期全 masked，未解屏蔽会丢首条 IRQ）；任一步失败回滚 `node` 槽并返回 `ERR_INVALID_STATE`。先屏蔽再重置避免旧路由残留硬中断抢置状态位，先发布未屏蔽再解屏蔽避免“物理已开、逻辑说已屏蔽”的窗口。`host-test` feature 下跳过硬件访问，路由单测仍可在无中断控制器环境运行。`irq_route_kick` 在 `user_mapped` 发布后补抬首条中断的 pending。`irq_route_release` 只在 `masked.swap(false)` 为真时 `unmask`，避免未通知的路由触碰平台控制器；`irq_route_release_by_pid` 供进程退出清理。路由表为堆上单次发布、永不释放，未初始化时硬中断/查询安全返回 `false` / `None`。`IrqRoutes` 三个“未初始化”路径（alloc 失败、并发发布落败、未 claim）均有显式分支。**边界**：`devtree_create_device_node` 的生产签名仍是 `irq: Option<u8>`，aarch64 SPI>255 的生产节点尚未真正打开；x86 仍只做 legacy `<16`。

## B2 mask/ack 与软中断延迟投递

- **描述**：硬中断先屏蔽线、记数、抬 softirq；softirq 再投递信号；用户处理完设备后显式 `IRQ_ACK` 解屏蔽。避免 EOI 后电平风暴，也避免在 IRQ 上下文直接改进程信号位。
- **方案**：新增 `SoftirqVec::EgdfIrq`；`egdf_irq_notify(irq: u32)` 只做原子路由查找、`mask`、`pending` 置位与 `raise_softirq`；softirq 扫描 pending 槽投递 `SIGUSR1`；`egdf_irq_ack` 校验 pid 所有权后 `unmask`。x86 复用 `IdtManager::disable_irq/enable_irq`，aarch64 复用 `gic::disable_spi/enable_spi`。
- **状态**：[X]
- **详情**：`SoftirqVec::EgdfIrq = 10`，`SoftirqVec::Count = 11`，`MAX_SOFTIRQS` 仍 11；`from_u8(10)` 已映射。`egdf_irq_notify` 对每次到达递增 `seq`（即使已 pending），首次到达 `mask` 后置 `masked`；mask 后再检查 `node` 是否已被 release 摘除，若是则撤回 `masked/pending` 并 `unmask`，与 `irq_route_release` 的 CAS 竞态闭合。`egdf_irq_softirq` 消费 pending：`node_id==0` 跳过；`user_mapped` 尚未发布时保留 pending 等 `kick`；进程不存在/无 PWM/缺 `DEVICE_CAP_IRQ` 时释放路由并解屏蔽；否则 `process_signal_pending_set(pid, SIGUSR1)`。`egdf_irq_ack` 校验路由存在、`user_mapped` 等于当前 pid、`DEVICE_CAP_IRQ`，未 masked 时幂等 `Ok`；否则 CAS `masked true→false` 后 `unmask`，**不清 pending**（避免与正在 mask/排队的 notify 竞态丢事件；代价是最多一次多余信号），解屏蔽后若 pending 仍在则补抬 softirq。x86 的 legacy 回退去掉 `u8` 截断，aarch64 未处理 SPI 直接以 `u32 intid` 进路由。

## B3 ABI、状态暴露与测试

- **描述**：给用户驱动一个明确的 ACK 入口与可观测状态，避免“收到信号却不知道是否还该处理下一条”。
- **方案**：新增 `EGDF_DRIVER_IRQ_ACK`（`a0 = irq`）；`EgdfDriverInfo.flags` 增加 bit3=`irq masked`、bit4=`irq pending`，`reserved[0]` 暴露 `irq_seq`；补路由表单测（独占、释放、进程退出清理）、ACK 负控制（非 owner / 无路由 / 无 IRQ 能力）；QEMU 双架构回归。
- **状态**：[X]
- **详情**：`EGDF_DRIVER_IRQ_ACK = 7`，`a0 = irq`，走 `current_pid()/current_pwm()` 进 `egdf_irq_ack`。`EgdfDriverInfo` 仍 64 字节：`reserved` 改为 `irq_seq` + `reserved`，偏移 56..60 为 `irq_seq`、60..64 保留；flags 增加 bit3 masked、bit4 pending。新增 host 单测 `irq_route_is_exclusive_and_releasable`、`irq_route_released_on_process_cleanup`、`irq_ack_without_device_cap_is_denied`（负控制改用非占线 pid，因为 `pwm=0` 在 host 测试里等价全能力）。布局单测断言 `irq_seq=9`、保留字段为 0。**真实 IRQ 端到端**已由 `docs/plan/egdf-user-driver-e2e.md` 的 QEMU edu 腿补上：用户态读 ID/ALIVE、写 `IRQ_RAISE` 触发 INTx、收到 SIGUSR1、读 `IRQ_STATUS`、写设备 ACK、`IRQ_ACK` 解屏蔽，首轮 `[EGDF-USER] PASS`、`irq=11 seq=1`。该腿同时暴露并修复了 `irq_route_claim` 未解屏蔽 IOAPIC 线导致首条 IRQ 丢失的缺口。

## 验证与布局约束

- **双架构构建**：`./ci/build.sh all` → `Passed: 6  Failed: 0`。
- **x86 clippy pedantic**：`cargo clippy ... -- -D warnings -D clippy::pedantic -D clippy::undocumented_unsafe_blocks` 通过。
- **aarch64 clippy pedantic**：同上，目标 `aarch64-unknown-none-softfloat`，通过。
- **内核 host 单测**：`make test-kernel-host` → `766 passed; 0 failed`；三条 IRQ 单测均执行并通过。
- **带盘腿**：`scripts/x86_64_ahci_qd_boot_test.sh devmnt` → PASS；`[SWROOT] PASS`（`read /init bytes=64`）。此前 `[MSYNC] full-sync rc=-5` / `[SWROOT] SKIP` 的失败曾按**引导期内存布局敏感**收敛：纯净 HEAD PASS；HEAD 仅加 4KB BSS 或 `.data` 即 FAIL；完整代码把 `MAX_EGDF_IRQ` 缩到 8 又 PASS。最终把路由表改为堆分配，并**延迟到首个 bind** 才分配，避免启动期堆分配改变 initrd/磁盘缓冲落位；同时精简 `irq_route_claim` 的两条日志，使带盘腿恢复 PASS。**后续复核修正**：b7 与 b4 的 initrd/swap 同地址仍 FAIL，且纯净 HEAD 日志已有 `[MSYNC] readback rc=32`，说明布局只是触发器，不是唯一根因；长期解耦与 MSYNC 门禁见 `docs/plan/boot-layout-longterm.md`。
- **布局余量**：DP-3b 完成时 x86 `_kernel_end = 0x364000`，`__bss_end = 0x363ba8`，距 4KB 页边界仅约 `0x458`；任何新增代码/静态数据都可能把 `.ltext`/`.rodata` 推过页边界。L1 解耦后 `_kernel_end` 已到 `0x365000`，initrd/swap 改为顶部落位，`devmnt` 仍 PASS；后续改动仍必须重跑 `devmnt`，不能只看单测。
- **full 审计**：`AUDIT_RELEASE=1 bash ci/audit.sh full` → exit 0；25 个 `✓` 腿全过，含双架构 QEMU 2/2、thread-stress 6/6、UEFI、带盘 devmnt、aarch64 EGFS 三相、R2、Lockbud、rustdoc。此前第一版静态路由表版本的唯一失败项就是带盘腿，现已修复。
- **host-tests**：`make test-host` exit 0。
- **rustdoc**：`make -f Makefile.ci ci-rustdoc` exit 0，x86_64 / aarch64 两腿均 `0 源码级 link 错误 + 0 私有项链接`。
- **真实 IRQ 端到端**：已做，见 `docs/plan/egdf-user-driver-e2e.md`；QEMU edu `1234:11e8` 的 INTx 11 经 `IRQ_RAISE` 触发，用户态收到 SIGUSR1 后读 `IRQ_STATUS`、写设备 ACK、`EGDF_DRIVER_IRQ_ACK` 解屏蔽；首轮 `[EGDF-USER] PASS`，`node=10 irq=11 seq=1`。无 edu 负控制打印 `[EGDF-USER] SKIP`。

## 明确不做

- **MSI/MSI-X**：当前 `pci::msi` 只有内核 handler 注册路径，没有 vector→EGDF 节点映射；x86 `irq >= 16` 的 EGDF 回退也未接线。本册不把“MSI-X 表项 mask”伪装成已支持。
- **IOMMU/SMMU**：`acpi` 只解析 DMAR/DRHD，没有 VT-d 编程；aarch64 无 SMMU。bus-master 用户驱动的 DMA 隔离不在 EGDF 能力内，后续以独立子系统或“无 IOMMU 拒绝 bus-master”准入闸门处理。
- **内核已占用设备移交**：仍要求内核驱动显式 release/共享协议；EGDF 不单方面抢线。
