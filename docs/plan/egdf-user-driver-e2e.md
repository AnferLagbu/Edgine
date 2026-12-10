# EGDF 用户态驱动 E2E（QEMU edu）

> **定位**：DP-3/DP-3b 已把 EGDF 用户态驱动的 ABI、BIND/MAP、IRQ 屏蔽/应答与独占线接通，但生产路径没有任何 `devtree_set_user_driver_capable()` 调用，所有证据停留在 host 路由单测与源码形状。本册用 QEMU `edu` 作为**真实可接管 PCI 设备**，把“枚举 → BIND → MAP → MMIO → 真实 INTx → SIGUSR1 → IRQ_ACK → UNMAP → UNBIND”压成一条可重复的 x86_64 E2E 腿。
>
> **边界**：只证明 legacy INTx（x86 IRQ `< 16`）与单 BAR MMIO；不证明 MSI/MSI-X、IOMMU/SMMU、bus-master DMA 隔离，也不把 feature-only 测试设备当成生产设备发现策略。

**基线**：`1957d669`（`fix(mm): 修复 MSYNC 写回挂载解析（L0 收口）`）。

**出口定义**：

- `scripts/egdf_user_driver_test.sh` 在 `KERNEL_FEATURES=egdf-testdev` 下构建 x86_64 镜像，QEMU 加 `-device edu -nic none`，日志必须同时出现 `[EGDF-TEST] edu node=` 与 `[EGDF-USER] PASS: bind/map/irq/ack/unbind`。
- 同一 feature 构建去掉 `-device edu` 时，内核打印 `[EGDF-TEST] QEMU edu not found`，init 打印 `[EGDF-USER] SKIP: no user-driver capable node`；普通默认构建也必须 SKIP。
- 脚本退出后恢复默认构建，feature 产物不污染后续门禁。

---

## E1 测试设备：QEMU edu

- **描述**：用 QEMU 自带的 `edu` PCI 设备提供真实 BAR0 与 INTx，不修改内核生产设备发现策略。
- **方案**：新增 `egdf-testdev` feature（`kernel` → `kernel-privileged`），仅在 `target_arch = "x86_64"` 编译 `privileged/egdf/testdev.rs`。启动期 `find_device(0x1234, 0x11e8)`，校验 PCI command memory decode、BAR0 为 Memory32/64、base 非 0 且页对齐、size ≥ 4 KiB、IRQ 在 `1..16`；随后 `egdf_register("egdf-test-edu", EGDFProto::Other, Some(base), Some(irq), null_mut())`，把 devtree 节点的 MMIO size 修正为 4 KiB，并置 `user_driver_capable`。
- **寄存器语义**：`0x00` ID 固定 `0x010000ED`；`0x04` ALIVE 读回写入值的按位反码；`0x24` IRQ 状态；`0x60` IRQ raise；`0x64` IRQ ack。
- **状态**：[X]
- **详情**：QEMU 实测节点 `device=9`、`mmio=0xFEA00000+4096`、`irq=11`；feature 关闭时 `testdev.rs` 不参与编译，默认构建无 capable 节点。

## E2 ABI 单源

- **描述**：把 syscall 号、8 个子命令、`EgdfDriverInfo` 64 字节布局与 flags 位定义收敛到 `edgine-abi`，避免内核、用户库、init 三处各写一份常量。
- **方案**：新增 `src/rust/edgine-abi/src/egdf.rs`；`kernel/functions/egdf/user_driver.rs` 与 `kernel/privileged/syscall/types.rs` 引用 ABI 常量；`src/user/lib/src/sys.rs` re-export 并新增 `egdf_driver(cmd, a0, a1, a2)` 封装。
- **状态**：[X]
- **详情**：`EG_EGDF_DRIVER = PRIVATE_BASE + 885 = 0x4000_0375`；`a0=cmd`，`a1..a3=参数`。内核 match 分支使用 `edgine_abi::egdf::EGDF_DRIVER_*` 全路径常量，避免跨 crate `use` 常量在模式位被解析成绑定变量。

## E3 用户态证明链

- **描述**：init 在 `msync_probe()` 后执行 EGDF 探针；普通构建无 capable 节点直接 SKIP，feature 构建进入完整证明链。
- **证明链**：
  1. `COUNT` → `NODE_AT(0)` → `INFO`：校验 capable、`mmio_base != 0`、`mmio_size == 4096`、`irq < 16`。
  2. `BIND`；重复 `BIND` 负控制必须被拒绝。
  3. `MAP`；`MAP` 返回用户 VA。
  4. 读 `0x00` 必须为 `0x010000ED`；`0x04` 写 `0x12345678` 必须读回 `0xEDCBA987`。
  5. `rt_sigaction(SIGUSR1)` 后写 `0x60 = 1`；等待 `EGDF_IRQ_HITS` 非零（3 s 超时）。
  6. 读 `0x24` 必须看到 bit0；写 `0x64` 清设备中断源。
  7. `INFO` 校验 `irq_seq >= 1` 且 `IRQ_MASKED` 已置位；`IRQ_ACK(a0 = irq)` 后 `INFO` 校验屏蔽位已清。
  8. `UNMAP` → `UNBIND`；最终 `INFO` 不再报告 `BOUND` / `MAPPED`。
- **状态**：[X]
- **详情**：首轮实测 `[EGDF-USER] PASS: bind/map/irq/ack/unbind`，`node=10 irq=11 seq=1`。`seq=1` 说明硬中断路径只投递一次，未出现多设备共享线串扰。

## E4 首条 IRQ 的平台线解屏蔽

- **描述**：x86 IOAPIC 初始化会把所有重定向项置为 masked；DP-3b 的 `irq_route_claim` 原本只登记路由、不解屏蔽，导致无内核 handler 的线在 bind 后永远收不到第一条 IRQ。该缺口在 E2E 首次运行前的源码复核中发现。
- **方案**：`irq_route_claim` 在 CAS 占线成功后先 `egdf_irq_mask(irq)` 静默旧线，再重置 `seq` / `pending` / `masked`，随后先发布 `masked=false`、再 `egdf_irq_unmask(irq)` 打开平台线；任一步失败回滚 `node` 槽位并返回 `ERR_INVALID_STATE`。先屏蔽再重置，避免旧路由残留的硬中断在重置窗口里抢先置位；先发布未屏蔽再解屏蔽，避免“物理已开、逻辑说已屏蔽”的窗口。`host-test` feature 下跳过硬件访问，保持路由单测可在无中断控制器环境运行。
- **状态**：[X]
- **详情**：E2E 真实 INTx 到达并经 SIGUSR1 投递，证明 claim 解屏蔽生效；未改动 `irq_route_release` 既有的“未通知路由不触碰平台控制器”策略。**缺陷注入负控制**：临时把 claim 里的 `egdf_irq_unmask` 换回 `egdf_irq_mask`（等价修复前行为）后重建，E2E 真红 `[EGDF-USER] FAIL: irq-timeout rc=0`；恢复实现后同一命令真绿。负控制证明该腿确实以“线是否解屏蔽”为判据，不靠注释或源码形状。

## 证据与负控制

| 腿 | 命令 | 判据 | 读数 |
|---|---|---|---|
| x86 E2E | `./scripts/egdf_user_driver_test.sh` | 两个标记同时出现 | PASS，`irq=11 seq=1` |
| 无 edu 负控制 | 同 feature 构建，去掉 `-device edu` | 必须 SKIP | `[EGDF-TEST] QEMU edu not found` + `[EGDF-USER] SKIP` |
| 默认构建负控制 | 默认 `make ARCH=x86_64 all` + 默认 QEMU | 必须 SKIP | `[EGDF-USER] SKIP: no user-driver capable node` |
| 解屏蔽缺陷注入 | 临时把 claim 的 `unmask` 换回 `mask` | 必须 `irq-timeout` 真红 | `[EGDF-USER] FAIL: irq-timeout rc=0` |
| 双架构构建 | `./ci/build.sh all` | 0 error / 0 warning | Passed: 6 Failed: 0 |
| 内核 host 单测 | `make test-kernel-host` | 0 failed | 766 passed; 0 failed |
| host-tests | `make test-host` | 0 failed | 全绿 |
| devmnt 布局 | `./scripts/x86_64_ahci_qd_boot_test.sh devmnt` | MSYNC/SWROOT/DEVMNT 全 PASS | 两启全 PASS，`kernel_end=0x365000`，`[EGDF-USER] SKIP` |
| full 审计 | `AUDIT_RELEASE=1 bash ci/audit.sh full` | EXIT=0，未执行腿 0 | 全部腿通过 |
| rustdoc | `make -f Makefile.ci ci-rustdoc` | 双架构 0 源码级 link 错 | PASS |

日志：`other/build/log/egdf_user_driver.log`、`other/build/log/egdf_user_driver_noedu.log`、`other/build/log/egdf_user_driver_default.log`。

## 明确不做

- **生产设备发现**：`egdf-testdev` 只是测试腿；默认生产路径仍不调用 `devtree_set_user_driver_capable()`。真实“内核未占用、可移交用户驱动”的设备发现/准入策略另册设计。
- **MSI/MSI-X**：edu 只走 legacy INTx；vector→EGDF 节点映射仍未接线。
- **IOMMU/SMMU**：用户驱动 bus-master DMA 不在本册能力内。
- **异常退出清理**：本探针正常 `UNMAP`/`UNBIND`；进程异常退出只清 `user_mapped`、不清 `user_map` 的预存缺口不在本册修，另册处理。
