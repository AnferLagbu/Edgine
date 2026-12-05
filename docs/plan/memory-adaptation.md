# 双架构内存自适应

> Edgine 的物理内存模型目前把固件内存图压成一个标量 `mem_size`，并假设 `[0, mem_size)` 全是平坦可用 RAM、直射区上限是编译期常量。24 GiB 实机上这会在首次 `kmalloc` 取到 4 GiB 以上页时 #PF。本文立项 M 系列，按用户裁定的「相对完整」路径，把内存图区间化、PMM 按区间建模，并在 x86_64 / aarch64 上运行时扩展 direct map。

## 工程计划 M: 双架构内存自适应

### 背景

- **引导信息丢失可用区间**
  - 描述：`BootInfo` 只有 `mem_size`（最高可用地址）与 `mmap_entries`；MB1/MB2 解析把 type=1 的可用区间丢弃，只保留最大值；aarch64 的 `mem_size` 来自 `AARCH64_MEM_MB` 或 512 MiB 默认值，不读 DTB `/memory`。PMM 因此无法知道哪些页真的可分配。
  - 方案：M-0 在 `BootInfo` 增加有序、合并后的可用区间表；x86 从 MB1/MB2 采集，aarch64 从 DTB `/memory` 采集并保留默认回退。
  - 状态：[X]

- **PMM 把物理空洞当空闲页**
  - 描述：`mark_reserved_pages` 只标记内核、元数据、page 0 与引导交付区，不标记 E820/EFI/DTB 报告的非 RAM 空洞。PCI MMIO 洞、固件保留区都可能被 buddy 分配出去。
  - 方案：M-0 按可用区间表的补集标记 reserved；`total_pages` 与 `mem_size` 钳制到运行时直射上限。
  - 状态：[X]

- **直射区上限是编译期常量**
  - 描述：x86_64 `DIRECT_MAP_LIMIT = 4 GiB`，boot 页表只建 `PML4[256]` 的 4 个 1 GiB PD；aarch64 `= 2 GiB`，TTBR1 只映射低 1 GiB Device + 1 GiB DRAM。`phys_to_virt` 是 `PA + KERNEL_BASE`，超出上限即访问未映射地址。24 GiB 机器上 buddy 从高地址取页，`kmalloc` 首次访问 5 GiB 页触发 `CR2=0xffff80013ff00000` 的 #PF。
  - 方案：M-1/M-2 保留 `KERNEL_BASE` 与 `phys_to_virt` 的常量减法，只把「已映射物理上界」运行时化；按可用内存上界扩展页表，x86 用 2 MiB 页，aarch64 用 1 GiB block。
  - 状态：[X]

- **页表页自身不能落在未映射高地址**
  - 描述：扩展 direct map 需要新页表页；若从 buddy 取到 4 GiB 以上页，写页表项时就会 #PF。
  - 方案：扩展发生在 `pmm_init_bitmap` 之前，使用 PMM 早期线性分配器（`early_current` 从 `kernel_end` 起），页表页天然位于已映射低地址；这些页会被 `mark_reserved_pages` 按 early region 预留。
  - 状态：[X]

### 目标

- **内存图真实**
  - 描述：PMM 只知道可用区间，非 RAM 空洞永不进入 buddy；`BootInfo` 可被后续 NUMA/热插拔复用。
  - 方案：M-0。
  - 状态：[X]

- **x86_64 大内存可启动**
  - 描述：24 GiB 机器（含 4 GiB 以上 RAM）能完成 `kmalloc`、驱动初始化并进入 Ring 3；4 GiB/8 GiB QEMU 腿作为回归。
  - 方案：M-1。
  - 状态：[X]

- **aarch64 突破 2 GiB**
  - 描述：TTBR1 直射区按 DTB 内存上界扩展，2 GiB 以上 DRAM 可被 `phys_to_virt` 访问；默认 512 MiB 配置行为不变。
  - 方案：M-2。
  - 状态：[X]

- **上限语义单一**
  - 描述：所有「该物理地址是否可直射」判断走同一个运行时入口 `direct_map_limit()`，不再散落编译期常量。
  - 方案：`DIRECT_MAP_LIMIT` 保留为引导页表基线，新增原子 `MAPPED_DIRECT_LIMIT` 与 `direct_map_limit()`（运行时实际上界），所有越界判断逐点改走后者。
  - 状态：[X]

### 现状

- **24 GiB 失败已复现**
  - 描述：`-m 4096` 时 QEMU 报告 `mem=5120 MB`，日志停在 `kmalloc initialized`，`-d int` 抓到 `v=0e`、`CR2=0xffff80013ff00000`；`-m 3072` / `-m 512` 正常到 `Entering Ring 3`。
  - 方案：M-1 以该现场为验收负控制。
  - 状态：[X]

- **两套 VMM 均可写内核根**
  - 描述：x86 `KERNEL_PML4` 保存当前 CR3；aarch64 `get_kernel_pml4()` 可取 TTBR1 根。两者都已有 `map_page` / `map_huge_page`，但都走 buddy，不能用于位图就绪前的自举扩展。
  - 方案：M-1/M-2 新增架构内 `extend_direct_map(limit)`，直接写引导页表并用早期分配器取页表页。
  - 状态：[X]

### 方案

- **M-0 内存图区间化**
  - 描述：`BootInfo` 增加 `[MemRange; 32]` 与 `usable_count`，提供 `usable_ranges()`；MB1/MB2 解析把 type=1 条目写入并按 base 排序合并；aarch64 暴露 `dtb::set_memory_region/memory_region`，`entry.rs` 解析 DTB 后持久化，`BootInfo` 优先取 DTB，缺省回退 `AARCH64_MEM_MB`/512 MiB。
  - 方案：`pmm::mark_reserved_pages` 在现有预留之后，把 `[0, total_bytes)` 中未被任何可用区间覆盖的页全部置位；无区间表时退化为整段可用（保持旧行为）。
  - 状态：[X]

- **M-1 x86_64 直射区扩展**
  - 描述：`mm` 增加原子 `MAPPED_DIRECT_LIMIT`；`boot::init` 之后、`pmm_init` 之前按 `min(最高可用地址, DIRECT_MAP_MAX)` 向上取整到 1 GiB 设置上限（只增不减）。`vmm_x86_64::init` 在记录 CR3 后扩展 `PML4[256]` 的 PDPT 项 `64 + (gib - 4)`（高段窗基址 `DIRECT_MAP_HIGH_BASE = KERNEL_BASE + 64 GiB`），每项分配一页 PD 并填 512 个 `PRESENT|WRITABLE|HUGE_PAGE` 2 MiB 叶。
  - 方案：页表页用 `get_pmm().alloc_page()`（此时 `initialized=false`，走早期线性分配）；写完 `invlpg` 不需要（新映射无旧 TLB 项），但执行一次 `CR3` 重载保证 walker 看到新表。
  - 状态：[X]

- **M-2 aarch64 直射区扩展**
  - 描述：`mmu::extend_direct_map(limit)` 在 `L1_IDMAP` 上补 `[2 GiB, limit)` 的 1 GiB Normal block（`PT_TYPE_BLOCK | PT_AF | PT_ATTR_NORMAL | PT_AP_EL1_RW`），随后 `dsb ishst + tlbi vmalle1 + dsb ish + isb`。同时把 `TCR_EL1.IPS` 按 `ID_AA64MMFR0_EL1.PARange` 显式抬高（上限 48-bit）：复位值 32-bit PA 会让所有 ≥4 GiB 页表项在遍历时 translation fault，这是扩展后首个高页访问即崩的第二个独立根因。
  - 方案：扩展点放在 DTB 解析之后、`pmm_init` 之前；上限同样取 `min(DTB memory end, DIRECT_MAP_MAX)`。
  - 状态：[X]

- **M-3 收口**
  - 描述：区间合并单测、直射上限规范化单测、空洞预留负控制、双架构构建、七门槛、QEMU 4 GiB/24 GiB 回归与 plan 回填。
  - 方案：按 AGENTS.md §7 全量执行；host 测试 719 通过，`ci/audit.sh full` 与双架构 rustdoc 均绿。
  - 状态：[X]

### 详情

- **边界**
  - 描述：`DIRECT_MAP_MAX` 取 64 GiB（x86 2 MiB 页需 256 个 PD 页；aarch64 1 GiB block 需 64 个 L1 项），超出部分 PMM 不管理并显式记日志，不静默截断。MMIO 洞在扩展区内仍按原 boot 页表的 cacheable 属性映射，但 PMM 已置 reserved，不会被分配；framebuffer 等 MMIO 直射语义不变。
  - 方案：`direct_map_limit()` 返回实际上界，`DIRECT_MAP_LIMIT` 只描述 boot 页表；所有越界判断改用前者。
  - 状态：[X]

- **回退**
  - 描述：区间表为空、扩展失败（页表页分配失败或 PDPT 项已被占用）时，`direct_map_limit()` 保持 boot 基线，PMM 相应钳制；启动继续但打印告警，不把不可映射页交给 buddy。
  - 方案：`extend_direct_map` 返回 `Result<u64, &'static str>`，失败时扩展调用点 fail-closed；PMM 始终按 `direct_map_limit()` 钳制。
  - 状态：[X]

- **实测（M-0…M-2）**
  - 描述：x86_64 QEMU `-m 512` / `-m 4096` / `-m 8192` / `-m 24576` 均到 `VFS ready` 与 `Entering Ring 3`；24 GiB 腿 `Buddy ready: 6553600 total, 6206081 free (24242 MB)`、`reserved 266168 pages`（3–4 GiB PCI 洞未进 buddy）。aarch64 QEMU `-m 512` / `-m 4G` / `-m 24G` 均到 `VFS ready`；24 GiB 腿 `Buddy ready: 6291456 total, 6210405 free (24259 MB)`。aarch64 首轮 4 GiB 崩溃的独立根因是 `TCR_EL1.IPS` 未配置（复位 32-bit PA），已按 PARange 抬升后通过。
  - 方案：M-3 以上述四条 x86 腿 + 三条 aarch64 腿作为回归矩阵。
  - 状态：[X]

- **未决（不阻塞 M 系列验收）**
  - 描述：aarch64 的 `pmm::RAM_BASE` 仍是 `0x4000_0000` 的 QEMU virt 假设；DTB 只用于 `mem_size` 与第一条 `/memory` 区间，未把任意 RAM 基址与多 `/memory` 节点运行时化。真实 aarch64 板卡若 RAM 基址不是 1 GiB，PMM 的页帧编号与直射区线性窗都会错位。
  - 方案：已单独立项 [aarch64-platform-memory.md](./aarch64-platform-memory.md)（M-4）：把 RAM 基址与全部 `/memory` 节点纳入 `BootInfo`，再让 PMM 按运行时 `phys_base` 编号；本系列不静默假装已支持。
  - 状态：[]（M-4 已立项，未实施）
