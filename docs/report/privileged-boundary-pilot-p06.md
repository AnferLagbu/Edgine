# privileged 边界试点：e1000 驱动

## 结论

P-06 判 `SPLIT`，且该分裂在现有代码中已经成立，不需要再改代码。e1000 的机制面与策略面不是“准备下沉”，而是已经按 safe API 分开：

- **privileged 机制层**：`e1000_io.rs` 是 MMIO 安全代理；`e1000.rs` 的 `TxRing` / `RxRing` 封装 DMA 描述符环的全部裸指针操作；`dma_ring.rs` 只放 `repr(C)` 硬件描述符与位常量。
- **functions 策略层**：`functions/driver/net/e1000.rs` 承载复位、链路探测、描述符环配置、收发、PCI 探测与 `NetDeviceOps` 桥接，`#![deny(unsafe_code)]`，实际 0 处 unsafe。
- **不可接口化的部分**：DMA 描述符环的裸指针、`volatile` 访问、`Send` 不变量与 MMIO 窗口是硬件/内存安全边界，按 Q1 必须留在 privileged；它们已经以安全 API 暴露，继续上移只会把 unsafe 带进 functions。

因此 P-06 的验收价值不是“再迁多少行”，而是证明这条边界可运行、可回归、没有隐藏的 privileged → functions 反向依赖。

## 文件判决

| 文件 | 行数 | unsafe | 判决 | 理由 |
|---|---:|---:|---|---|
| `src/kernel/privileged/driver/net/e1000.rs` | 296 | 11 个 `unsafe {}` + 2 个 `unsafe impl Send` | `KEEP-MECH` | DMA 描述符环安全包装；裸指针、`volatile`、DMA 地址与 `Send` 不变量不可接口化 |
| `src/kernel/privileged/driver/net/e1000_io.rs` | 378 | 0 | `KEEP-MECH` | MMIO 安全代理与寄存器视图；硬件窗口必须由 TCB 持有 |
| `src/kernel/privileged/driver/net/dma_ring.rs` | 88 | 0 | `KEEP-MECH` | 硬件 `repr(C)` 描述符布局与状态/命令位，属 DMA 机制定义 |
| `src/kernel/functions/driver/net/e1000.rs` | 458 | 0 | `SPLIT`（已落地） | 设备初始化与收发策略，全部经 privileged safe API |

## 读数

P-06 不改代码，TCB 读数与 P-05 收口一致：

- privileged raw：143,477
- privileged effective：88,157
- TCB 占比：57.9%
- privileged unsafe：2,609
- privileged `pub fn`：3,009

驱动试点没有可归因于本次改动的性能变化；本项只做边界取证，不引入间接层。

## 回归证据

- `./ci/build.sh all`：x86_64 + aarch64 release 0 error / 0 warning，host 单测 11 passed，两架构 link passed。
- `make test-host`：全部套件通过，含 `driver_e1000_ctrl_bits_test`、`driver_e1000_eeprom_test`、`intx_ioapic_wiring_test`、`ci_uefi_boot_leg_test`。
- `bash ci/audit.sh full`：`exit=0`；QEMU 双架构 2/2 通过，P-62 feature 运行维 4/4 通过。
- x86_64 QEMU 启动日志 `other/build/log/qemu_boot_x86_64.log` 记录：
  - `e1000: 链路就绪 speed=1000 duplex=FD`
  - `e1000: 初始化完成`
  - `e1000: 探测成功 MAC 52:54:00:12:34:56`
  - `e1000: INTx irq=11 已接通 IOAPIC, 切换中断驱动收包`

## 边界与后续

- 本次不引入 `NicOps` 一类新 trait。e1000 已有 `NetDeviceOps` 安全桥；再包一层 trait 只会增加空转接口，不改变 unsafe 归属。
- `e1000.rs` 的 2 个 `unsafe impl Send` 是 DMA 环跨 CPU 转移的契约，必须与环内裸指针和物理地址绑定；若未来改 MSI-X 或多队列，先重审该 `Send` 契约，不直接搬到 functions。
- 驱动试点的结论不外推到 NVMe / AHCI：它们的队列深度、命令模型与 e1000 不同，按 P-08 逐文件判。
