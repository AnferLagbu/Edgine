# MSI 向量段修复（已合并）

**状态：已合并于 `15cf20d3`（2026-11-30）。** 原暂存补丁已删除，代码与测试见该提交。

## 这是什么

2026-11-29 纠察 MSI 向量段时发现三处缺陷，修法与实测验证都已完成。
原计划与「单核停摆」缺陷一并提交；该停摆已由 `dda7b653` 收口，故本修复单独合并。

## 与暂存补丁的差异

P3 原方案同时删除 `0x80`/`0x82` 两扇门。落地时确认 `0x82` 是 **FREG panic 恢复入口**
（`src/kernel/lib.rs` 的 `int 0x82`，`handle_recovery_vector` 依赖它），不是死门，
因此改为：

- 只删除 `0x80`（系统调用只走 `syscall` 指令）；
- `0x82` 由 `IdtManager::init` 安装为 FREG 门（IST=3）；
- `init_msi_idt` 跳过 `0x82`，避免再被 MSI stub 覆盖；
- 两者仍在 MSI 分配器中永久保留，设备拿不到 `0x80/0x82`。

## 改了什么（三处缺陷）

| 编号 | 位置 | 缺陷 | 修法 |
| --- | --- | --- | --- |
| P1 | `pci/msi.rs` | 96 个向量用 `AtomicU32` 存位图：第 33 次分配起位移塌回低位，**分配器在第 33 次返回 None**，0x60–0x9F 共 64 个向量永远发不出去（带 overflow-checks 则 panic） | 改成 `[AtomicU64; 2]` 96 位；越界位永久置 1；保留位初始置 1 |
| P2 | `idt/table.rs` | `init_msi_idt` 按 112 个 stub 安装 0x40–0xAF，但 `handle_irq` 用 `irq_descriptors[128]` 直接索引；0xA0–0xAF 对应 irq 128–143，一旦投递即越界 panic | 按 `MSI_VECTOR_COUNT` 安装 95 个 MSI 门（跳过 0x82）+ `debug_assert` 表长 |
| P3 | `idt/table.rs` | `0x80` 死门落在 `irq_descriptors[96]` 有效下标内，ring0 执行 `int 0x80` 会被静默分发给设备处理器；`0x82` 是 FREG 恢复门但被 MSI 覆盖 | 删 `0x80`；`0x82` 保留为 FREG 门（IST=3）并由 MSI 安装跳过；2 个向量永久保留；`handle_irq` 命中即 `fatal(b"RESERVED-VECTOR")` |

## 验证记录

- 原补丁时代的运行时 IDT 读数（HMP 直读 IDTR）：`0x80 → irq80`、`0x82 → irq82`、
  `0xA0/0xAF` present=0；这组读数证明的是**修复前**状态，落地后未重跑 HMP。
- 原补丁时代压测：10/10、3/3 通过。
- `make test-unit` **294/294 通过**，`msi::vector_exhaustion` PASS（94 个可分配、
  无重复、不含 0x80/0x82、末位 0x9F、耗尽返回 None）；host / kernel-host 测试全过；
  双架构 clippy + feature 维 clippy 全绿。

## 不能宣称的

本修复与「单核停摆」缺陷无关，是独立缺陷；修完不改变停摆结论。
