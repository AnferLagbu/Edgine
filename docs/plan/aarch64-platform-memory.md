# aarch64 平台内存图运行时化（M-4）

> 本册承接 [memory-adaptation.md](./memory-adaptation.md) 末尾的「未决」项：PMM 的
> `RAM_BASE = 0x4000_0000`、DTB 只取第一条 `/memory`、引导页表固定
> `[0,1GiB)` Device / `[1GiB,2GiB)` Normal，仍是 QEMU virt 假设。M-4 的目标不是
> 再写一组 QEMU 常量，而是让 aarch64 的物理内存基址、全部 `/memory` 区间与
> MMIO/RAM 页表属性都来自平台描述，并在信息不足时 fail-closed。

## 工程计划 M-4：aarch64 平台内存图运行时化

### 背景

- **页帧原点写死**
  - 描述：`pmm::phys_to_page()` / `page_to_phys()` 以编译期 `RAM_BASE` 为 0 号帧；
    `BootInfo.mem_size` 也按它折算。RAM 基址不是 1 GiB 时，页帧编号、早期预留窗、
    gap 扫描与直射区上界会一起错位。
  - 方案：M-4a 把 `phys_base` 变成 `BootInfo` 的运行时事实，PMM 只以它做页帧原点；
    `mem_size` 收敛为 `phys_top - phys_base` 的派生量。
  - 状态：[]

- **DTB 内存图只取第一条**
  - 描述：`dtb.rs` 用 `memory_size == 0` 短路，只记录第一条 `/memory` 的第一对
    `(base,size)`；多节点或单节点多 `reg` 的后半段全部丢失。
  - 方案：M-4a 把 `DtbInfo` 的标量改为定长区间表，遍历全部 `device_type="memory"`
    或 `memory@...` 节点，并按 `#address-cells/#size-cells` 解出每条 `reg` 的全部
    `(base,size)` 对；`BootInfo.usable` 接收完整表。
  - 状态：[]

- **引导页表固定 QEMU virt 窗口**
  - 描述：`start.S` 与 `mmu::init()` 固定 `[0,1GiB)` Device、`[1GiB,2GiB)` Normal；
    `entry.rs` 只接受 DTB 落在 `[1GiB,2GiB)`、MMIO 基址 `<1GiB`。真实板卡的 DTB
    常在 RAM 顶部（可能 >2GiB），会在 UART 初始化前被丢弃；RAM 基址为 0 或
    `0x8000_0000` 时，内核可能落在 Device 块或未映射块。
  - 方案：M-4b 把引导页表改为「保守可读窗 + DTB 解析后按平台重建」：先映射足够大的
    线性窗（内核与 DTB 所在块 Normal，其余 Device），DTB 解析完成后把 RAM 区间改
    Normal、UART/GIC/RTC/framebuffer/PCI 改 Device，再初始化 UART。
  - 状态：[]

- **链接/加载地址仍是 QEMU 假设**
  - 描述：`link/aarch64.ld` 与 `start.S` 的加载地址固定在 `0x4008_0000` 附近；真实
    板卡可能把内核装到 `0x0`、`0x8000_0000` 或其他地址。只把 `RAM_BASE` 运行时化，
    不解决加载地址不匹配。
  - 方案：M-4b 先显式校验「实际加载地址落在内核映像期望区间」，不匹配即 fail-closed；
    通用重定位（PIE/relocate）另立后续项，不与本册混做。
  - 状态：[]

### 目标

- **物理内存图单一来源**
  - 描述：aarch64 的 `phys_base`、`phys_top`、全部可用区间、DTB 自身区间、initrd
    区间都进入 `BootInfo`；PMM 不再读编译期 `RAM_BASE`。
  - 方案：M-4a。
  - 状态：[]

- **任意 RAM 基址不静默跑错**
  - 描述：RAM 基址、DTB 位置或 MMIO 窗口超出引导页表能力时，启动明确停机并打印
    地址，而不是继续按 QEMU 假设跑到首次 #PF/translation fault。
  - 方案：M-4a 加基址一致性校验；M-4b 加引导窗能力校验。
  - 状态：[]

- **多 `/memory` 节点可启动**
  - 描述：两条以上 `/memory`（含空洞）时，PMM 只把真实 RAM 交给 buddy，空洞保持
    reserved；`memory_top()` 取最高区间上界。
  - 方案：M-4a 的区间表 + 既有 `reserve_non_ram_gaps`。
  - 状态：[]

- **真实 aarch64 板卡可验收**
  - 描述：在 RAM 基址与加载地址均非 QEMU virt 的板卡上，内核能完成 MMU、UART、
    GIC、PMM、VFS 到用户态启动；不能只用 QEMU `-m` 变更容量冒充基址验证。
  - 方案：M-4c 用真实板卡 DTB 与串口日志验收；QEMU 只做回归与负控制。
  - 状态：[]

### 现状

- **M-0…M-3 已完成**
  - 描述：双架构直射区运行时扩展、非 RAM 空洞预留、24 GiB QEMU 回归已落地；本册
    只处理残留的 aarch64 平台基址假设，不回退 M 系列成果。
  - 方案：M-4 以当前 `main` 为基线，独立提交。
  - 状态：[X]

- **PMM 元数据会覆写低地址 initrd 源区**
  - 描述：`FREE_LINKS` / 所有权槽 / COW 标记按页计费，4 GiB 时元数据约 64 MiB。
    原布局从 `kernel_end` 起排，UEFI 4 GiB 下 GRUB 把 initrd 放在 `0x1780000`
    （24 MiB），源区先被元数据清零，随后搬移只能拷到零页，`initramfs: 0 files
    unpacked`；BIOS 4 GiB 因模块落在 `0x5AB000` 未命中该窗口而侥幸通过。
  - 方案：已在 `plan_meta_layout` 增加「元数据上界预判」：若元数据窗压到
    `relocate=true` 的源区，则把布局起点推到源区之后；未命中保持旧布局与
    「窗外不搬移」快路径。UEFI/BIOS 4 GiB 与 24 GiB 均已复测到 Ring 3。
    **该启发式已被下一条「结构收敛」取代，保留为历史读数。**
  - 状态：[X]

- **PMM 元数据布局结构收敛（M-4 前置批）**
  - 描述：上一条的上界预判依赖「每页 64 字节」这个经验系数，而六区实际已到
    50.1 B/页（bitmap 0.125 + `buddy_meta` 1 + `FREE_LINKS` 16 + 计数 1 + 所有权
    16 + COW 16）。再加一个按页计费的元数据区、或调宽任一字段，预判就低估，覆写
    复发且没有任何断言会红。判据不是「这次躲过了」，而是「结构上撞不上」。
  - 方案：三件事一起做，全在 `pmm.rs`。① **精确跨度**：`layout_meta_at()` 是六区
    布局的纯函数，同一份算术既在 0 基址上量跨度、又用于最终落位，删掉 64 B/页
    常数，跨度不可能与实现漂移；② **预留感知落点**：`early_alloc_run()` 从
    `early_current` 起扫整张预留表（含 `relocate=false` 的固件区），返回第一个
    零交集的连续段，元数据六区与搬移目的址共用它；③ **落位后硬校验**：
    `verify_meta_layout()` 断言整段在 `[RAM_BASE, RAM_BASE+mem_size)` 内、且与任何
    登记区零交集，违反即停机。回归四例：`metadata_layout_skips_non_relocatable_region`
    （固件区不得被覆写）、`metadata_that_cannot_fit_fails_closed`（装不下停机，
    不靠 `.min(total_pages)` 越界静默截断）、`verify_rejects_layout_overlapping_early_region`
    （硬校验负控制）、以及原有的 512 MiB 源区搬移用例。负控制读数：把
    `early_alloc_run` 临时改回「只避让 `relocate=true`」的旧口径，新用例在
    `verify_meta_layout` 的重叠断言处变红（`0x400000..0xEC9000` vs
    `0xE08000..0xE09000`）。
  - 状态：[X]

### 方案

- **M-4a BootInfo 与 PMM 页帧基址运行时化**
  - 描述：`BootInfo` 增加 `phys_base` 与 `phys_top`；`memory_top()` 直接返回
    `phys_top`；`mem_size` 仅保留为 `phys_top - phys_base` 的派生字段或删除。
    `pmm_init` 接收 `phys_base`/`phys_top`，`phys_to_page`/`page_to_phys` 读运行时
    基址；`early_reserve` 引导窗、`reserve_phys_gap`、`reserve_non_ram_gaps`
    与所有 `RAM_BASE + read_mem_size()` 上界逐点改走同一对运行时值。
  - 方案：x86 保持 `phys_base = 0`，行为不变；aarch64 的 `phys_base` 取所有可用
    区间最小 base 向下 4 KiB 对齐，`phys_top` 取最大 end。`phys_base` 低于
    `kernel_end` 是硬前提，不满足即 fail-closed。
  - 状态：[]

- **M-4a DTB 多节点、多 `reg` 解析**
  - 描述：`DtbInfo.memory_base/memory_size` 改为定长 `MemRange` 表 + count；
    `MEMORY_REGION: OnceLock<(u64,u64)>` 改为整表；解析器去掉 `memory_size == 0`
    短路，遍历全部 `/memory` 节点，并对每个 `reg` 解出全部 `(base,size)` 对。
  - 方案：`MemRange` 下沉到 `mm` 或 boot 公共类型，避免 `dtb` 反向依赖 boot；
    `BootInfo.usable` 沿用 `UsableRegions` 的排序合并；多节点直接进入 PMM 的
    区间补集预留，不新增第二套内存图。
  - 状态：[]

- **M-4b 引导页表按平台描述重建**
  - 描述：`start.S` 不再固定 0–2 GiB，改为覆盖足够大地址空间的保守线性窗：内核
    映像与 DTB 所在 1 GiB 块用 Normal，其余先用 Device；`entry` 在 `mmu::init()`
    之前完成 DTB 解析，`mmu::init()` 接收平台内存图后重建运行时表。
  - 方案：`mmu::init()` 对每条可用 RAM 区间写 Normal（非 1 GiB 对齐边界拆 2 MiB
    或 4 KiB），对 UART/GIC/RTC/framebuffer/PCI ECAM 写 Device，对空洞不映射或
    保持 Device；重建后执行 `dsb ishst + tlbi vmalle1 + dsb ish + isb`。删除
    `DEVICE_WINDOW_END` / `DRAM_WINDOW_BASE/END` 的固定判断，改为校验地址落在
    引导窗内。
  - 状态：[]

- **M-4b 直射区扩展接续**
  - 描述：`extend_direct_map()` 在重建后的页表上把直射区扩到 `phys_top`，仍受
    `DIRECT_MAP_MAX = 64 GiB` 钳制；`TCR_EL1.IPS` 继续按 `PARange` 抬升，IPS=0
    时拒绝 >4 GiB 扩展。
  - 方案：复用 M-2 的 `set_direct_map_limit()`、`MAPPED_DIRECT_LIMIT` 与
    1 GiB 向上取整逻辑；不新增第二套上限。
  - 状态：[]

- **M-4c 验收与负控制**
  - 描述：QEMU virt 的 RAM 基址固定 1 GiB，只能验证容量与多节点解析，不能验证
    任意基址启动；真实板卡必须看 DTB 的 `/memory` 与串口里程碑。
  - 方案：host 侧覆盖 `phys_base=0`、`phys_base=0x8000_0000`、两段不连续区间、
    单节点多 `reg`、重叠/乱序区间、空表回退；QEMU 保留 512 MiB/4 GiB/24 GiB
    到 `VFS ready` 与 24 GiB 到 Ring 3；真实板卡记录 DTB 基址、内核加载地址、
    `[BOOT]` 与 `[PMM] Buddy ready` 日志。
  - 状态：[]

### 详情

- **边界**
  - 描述：M-4a 不改变 QEMU virt 的页表属性，只把页帧原点与内存图变成运行时值；
    因此 M-4a 单独不会让 RAM 基址为 0 的板卡启动，但它是 M-4b 的地基。M-4b 才
    解决 Device/Normal 属性与 DTB 位置；两者不能互相冒充。
  - 方案：按 M-4a → M-4b → M-4c 顺序提交，每批独立过七门槛。
  - 状态：[]

- **回退**
  - 描述：`phys_base` 与 `phys_top` 非法（空表、base ≥ top、base > kernel_end、
    超出 `DIRECT_MAP_MAX`）时停机，不静默截断；页表重建失败时保持引导页表并
    fail-closed，不把未映射 RAM 交给 buddy。
  - 方案：所有失败路径打印具体地址与原因；启动日志保留 `[BOOT]` 前缀，便于串口
    验收。
  - 状态：[]

- **元数据布局的剩余边界**
  - 描述：前置批只保证「元数据六区与搬移目的址不与任何已登记区相交」。initrd 落进
    固定堆窗（`kernel_end+2 MiB` 起 8 MiB）时仍需搬移，故 `relocate_early_regions`
    保留；要让搬移整个消失，得让 kmalloc 堆窗也从可用区间里挑，而堆依赖「堆末尾
    上方 2 MiB 缺口」向上生长，改动会扩散到分配器契约。
  - 方案：前置批不做堆窗动态化，另立工程。MB2 信息块 / ACPI 表（`relocate=false`）
    如今已被落点扫描覆盖，不再依赖「ACPI 解析早于堆长出」这一时序假设。
  - 状态：[X]

- **不做**
  - 描述：本册不实现 UEFI/ACPI 启动协议、内核 PIE 重定位、NUMA 节点化或热插拔；
    真实服务器若走 UEFI/ACPI，需要另立 boot protocol 工程。
  - 方案：M-4b 只校验加载地址匹配，不假装支持任意加载地址。
  - 状态：[]
