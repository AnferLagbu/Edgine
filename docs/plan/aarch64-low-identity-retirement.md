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
- **方案**：按“先拆根、后撤映射”落地，A-2a/A-2b 均已完成。硬前提是拆出独立的 TTBR0 内核恒等根与 TTBR1 高半区根，并逐项审计
  AP 入口（`ApBootInfo.ttbr0/ttbr1`）、`kernel_l0`、KPTI `kernel_ttbr0`、MMIO/DTB/UART
  早期消费者、`DIRECT_MAP_LIMIT = 2GiB` 的 `phys_to_virt` 契约。不能用“清表项”代替
  根表拆分：TTBR0/TTBR1 共用根时清低半区会同时打断高半区别名。
- **实施前定位的硬前置**（均已在 A-2a/A-2b 解决）：
  1. **BSP boot 栈仍在低半区**：`start.S` 4.8 只把 PC 切到高 VMA，`sp` 仍是
     `_boot_stack_top`（`.bootbss`，低半区）；撤掉低恒等后，任何一次栈访问都会 fault。
     需在 `entry` 前把 `sp` 切到 `KERNEL_BASE + PA`，或先建立高半区 boot 栈。
     **解决（A-2a）**：`start.S` 开 MMU 后把 `sp` 切到 `_boot_stack_top + KERNEL_BASE`。
  2. **AP 入口在低 `.text.boot` 执行到开 MMU 之后**：`ap_entry_asm` 在
     `msr sctlr_el1` 后下一条低地址取指仍依赖 TTBR0 恒等；若 TTBR0 为空根，会在
     `br x14` 前 fault。需保留 AP 低窗、或让 AP 的 `TTBR0` 先指向高根、
     进入 `ap_main` 后再切空根。
  3. **`vmm_aarch64::init` 把 TTBR0 的根存成 `kernel_l0`**：`map_page` /
     `build_el1_view` / `create_user_page_table` 都依赖该字段；拆根后必须改为
     TTBR1 高根，并新增独立的空/用户 TTBR0 根。
  4. `zero_boot_page_tables` 当前经低恒等写；A-2 撤掉低恒等后需改走高别名
     `phys_to_virt(start)`，否则 A-1 的清零路径会先 fault。
     **解决（A-2b）**：清零与读回均改走 `phys_to_virt(PA)` 高别名。
- **建议分两批**：
  - **A-2a 结构准备（不改变外部行为）**：`[X]` boot 栈高半区化、TTBR0/TTBR1 根表拆分、
    `kernel_l0` 改 TTBR1 高根；低恒等仍保留，所有现有腿保持绿。AP 侧经既有
    `ApBootInfo.ttbr0/ttbr1` 双槽自然分流到两张根；AP 最小低窗 trampoline 归 A-2b。
  - **A-2b 真退役**：`[X]` 撤 TTBR0 低恒等，只保留 AP 2MiB trampoline；UART 先切
    TTBR1 高别名、A-1 清零改走高别名、KPTI `kernel_ttbr0` 为空根；双架构全腿与
    `AT S1E0R` 负控制均通过。
- **状态**：[X] A-2a + A-2b 已完成。
- **A-2a 落地读数（2026-12-02）**：
  - `start.S` 在 `msr sctlr_el1` 后把 `sp` 切到 `_boot_stack_top + KERNEL_BASE` 高别名；
  - `mmu.rs` 新增 `L0_IDMAP` 作 TTBR0 低恒等根，`L0_TABLE` 作 TTBR1 高根，二者共享
    `L1_IDMAP/L2_DEVICE`；`vmm_aarch64::init()` 改读 `ttbr1_el1` 写入 `kernel_l0`；
  - 形状锁 `host-tests/tests/aarch64_low_identity_split_test.rs` 3/3；
  - `./ci/build.sh all` 6/0；`ci/audit.sh full` RC=0（QEMU 2/2、未执行腿 0）；
    `make test-kernel-host` 663/663；`make test-unit` QEMU 全过；
  - aarch64 COW 真启动 4/4，`[SMP] online CPUs: 2`、`[TLS] PASS`、`[COW] PASS`。
- **A-2b 落地读数（2026-12-02）**：
  - BSP：`entry` 在 boot 页表清零后调用 `retire_ttbr0_identity()` 清 `L0_IDMAP[0]`，
    再用 `AT S1E0R` 对 `0x4008_0000` 做负控制（必须 PAR.F=1），启动日志
    `[BOOT] aarch64 TTBR0 low identity retired`；
  - AP：`L0_AP_TRAMP/L1_AP_TRAMP/L2_AP_TRAMP` 只映射 `0x4000_0000..0x4020_0000`
    的 2MiB；`ap_main` 首步 `retire_ap_low_window()` 切空根并做同一负控制；
  - UART：`entry` 在 DTB 覆盖后、`uart::init()` 前 `switch_to_high_half()`，不再经
    TTBR0 低恒等访问 PL011；
  - 清零：`zero_boot_page_tables`/`boot_page_tables_zeroed` 改走
    `phys_to_virt(PA)` 高别名，A-1 在撤低恒等后仍可执行；
  - 形状锁：`host-tests/tests/aarch64_low_identity_retirement_test.rs` 3/3；
  - 门禁：`./ci/build.sh all` 6/0；`ci/audit.sh full` RC=0（QEMU 2/2、未执行腿 0、
    P-62 4/4）；`make test-kernel-host` 12+758+663 全过；`make test-unit` QEMU 全过；
    aarch64 COW 4/4，`[SMP] online CPUs: 2`、`[TLS] PASS`、`[COW] PASS`。
    证据：`other/build/a2b_build_all4.log`、`a2b_audit5.log`、`a2b_kernel_host2.log`、
    `a2b_unit2.log`、`a2b_cow3.log`。
- **详情**：可选优化（不属于 A-2 验收）：`L2_DEVICE` 覆盖 1GiB Device 窗口，实际设备稀疏；
  若确认 `[0,1GiB)` 全同属性，可用 L1 的 1GiB Device block 替代 `L2_DEVICE`，省 1 页。
  该优化与低恒等退役独立，先不做。
