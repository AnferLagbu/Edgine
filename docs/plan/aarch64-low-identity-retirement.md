# aarch64 低恒等退役（A-1 / A-2）

> 本册承接 [decision-d-kview-retirement.md](./decision-d-kview-retirement.md) 的 x86_64
> 低半区收口，处理 aarch64 侧的两级残留：**A-1** 清零 `mmu::init()` 后已无引用的三页
> boot 页表；**A-2** 设计并实施 `[0,2GiB)` 低恒等退役。A-1 已完成，A-2 仍为设计项。

---

## A-1：三页死 boot 页表物理清零

- **描述**：`boot/aarch64/start.S` 在 `.bootbss` 建 `_boot_l0` / `_boot_l1` / `_boot_l2`
  三页引导页表；`entry()` 调 `mmu::init()` 在 `.bss` 重建 `L0_TABLE` / `L1_IDMAP` /
  `L2_DEVICE` 并重装 TTBR0/TTBR1 后，这三页不再被任何硬件/软件路径引用，但一直留在
  内核映像中。A-1 要求像 x86 K-1f 一样物理清零，并做写结果 + 读回自检。
- **方案**：
  1. `start.S` 导出连续三页边界 `boot_page_tables_start/end`；
  2. `link/aarch64.ld` 暴露其高半区别名（低半区符号距高半区内核代码超出 `adrp` ±4GB），
     Rust 侧经别名取址后用 `virt_to_phys` 还原物理地址；
  3. `arch/aarch64/mmu.rs` 新增 `boot_page_tables_range`（严格三页、页对齐、低 2GiB 直射区）、
     `zero_boot_page_tables`（`ptr::write_bytes` 清零 + 读回）与 `boot_page_tables_zeroed`；
  4. `entry.rs` 在 `mmu::init()` 之后、`uart::init()` 之前调用清零；UART 可用后同时检查
     写结果与读回，失败打印 `FATAL` 并停机；
  5. QEMU aarch64 腿新增 `[BOOT] aarch64 boot page tables zeroed` 硬里程碑。
- **状态**：[X]
- **详情**：不把三页归还 PMM —— 它们位于 `.bootbss`，PMM 仍按内核映像 reserved 管理，
  清零只消除映像内残留，不产生可分配页；A-2 若需要回收，另行设计 `.bootbss` 生命周期。
  形状锁 `host-tests/tests/aarch64_boot_page_table_zeroing_test.rs` 覆盖汇编导出、链接别名、
  清零/读回入口、`entry.rs` 调用顺序与 fatal/成功里程碑。QEMU 实测：`SMP online CPUs: 2`
  与全部 EL0 判据仍通过，说明 AP 启动不依赖这三页。

## A-2：`[0,2GiB)` 低恒等退役（设计/实施）

- **描述**：aarch64 当前 `mmu::init()` 仍保留 `[0,2GiB)` 恒等：`L1[0] → L2_DEVICE`
  覆盖 `[0,1GiB)` Device 窗口，`L1[1]` 用 1GiB Normal block 覆盖 `[1GiB,2GiB)`；
  `vmm_aarch64::init()` 明确注释“不替换 mmu.rs 已建立的低半区恒等映射”，TTBR0/TTBR1
  共用同一张 `L0_TABLE`。与 x86 K-1e/K-1f 后只剩 `0x8000` 的形态不同，aarch64 仍是
  全程低恒等。
- **方案**：待设计。硬前提是拆出独立的 TTBR0 内核恒等根与 TTBR1 高半区根，并逐项审计
  AP 入口（`ApBootInfo.ttbr0/ttbr1`）、`kernel_l0`、KPTI `kernel_ttbr0`、MMIO/DTB/UART
  早期消费者、`DIRECT_MAP_LIMIT = 2GiB` 的 `phys_to_virt` 契约。不能用“清表项”代替
  根表拆分：TTBR0/TTBR1 共用根时清低半区会同时打断高半区别名。
- **状态**：[]
- **详情**：可选优化（不属于 A-2 验收）：`L2_DEVICE` 覆盖 1GiB Device 窗口，实际设备稀疏；
  若确认 `[0,1GiB)` 全同属性，可用 L1 的 1GiB Device block 替代 `L2_DEVICE`，省 1 页。
  该优化与低恒等退役独立，先不做。
