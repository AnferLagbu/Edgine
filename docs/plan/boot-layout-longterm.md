# 引导布局长期根治计划

> 把“内核映像大小”从运行时内存布局的输入里去掉：先让 initrd/swap 不再随 `_kernel_end` 移动，再进入可重定位内核 + KASLR + 运行时 swap/root。

## 工程计划 L0: MSYNC 门禁与隐藏写回 bug

### 背景

- **纯净 HEAD 已有 MSYNC 红**
  - 描述：`devmnt` 的纯净 HEAD 日志已有 `[MSYNC] FAIL: readback rc=32`，但脚本只要求 `[SWROOT] PASS`，审计因此是假绿。
  - 方案：先把 `[MSYNC] PASS` 纳入带盘门禁，再定位 ramfs 页缓存/映射别名或写回语义问题。
  - 状态：[X]

- **根因：RamFS inode 硬编码 mount_idx=0**
  - 描述：探针 `/msync-probe` 的 fd 在 RamFS 上，`ftruncate` 后 `lseek(SEEK_END)` 确认 inode 大小为 4096；但 `msync` 写回按 VMA 的 `mount_idx=0` 调 `vfs_writeback_inode`，此时 0 号挂载槽已是 **EGFS**。`fs_resolve_inode(32, 0)` 在 EGFS 上解析到 `size=0`，写回 0 字节；旧 `msync_syscall` 只把 `written < 0` 当 EIO，于是返回成功，独立 fd 读回 `rc=32` 但内容错。
  - 方案：RamFS `fs_open`/`fs_create` 不再硬编码 0，改带 `RamFsData.mount_idx`；`vfs_mount_internal` 通过新增的 `VfsManager::mount_with_fs_idx` 记录真实槽位；`msync` 对脏页 `written <= 0` 一律返回 EIO，禁止“什么都没写”当成功。EGFS 的 `fs_resolve_inode` 仍是 fd/路径绑定，按数字 id 无法正确写回，故在 EGFS 提供对象 id 寻址前对 `vfs_writeback_inode` fail-closed.
  - 状态：[X]

- **b7 同地址仍 FAIL**
  - 描述：b7 与 b4 的 `kernel_end`、initrd 目标、swap 基址完全相同，仅改 AHCI 单命令扇区数，仍然 `[MSYNC] full-sync rc=-5` / `[SWROOT] SKIP`。
  - 方案：不把“地址移动”当成唯一根因；MSYNC 与 disk root install 分两条线定位。
  - 状态：[X]

### 目标

- **门禁不再掩盖 MSYNC**
  - 描述：`devmnt` 同时要求 `[MSYNC] PASS`、`[SWROOT] PASS`、`[DEVMNT] PASS`。
  - 方案：`scripts/x86_64_ahci_qd_boot_test.sh` 增加 need/forbid 判据；先在纯净 HEAD 上确认会红。
  - 状态：[X]

### 方案

- **定位 readback 内容错误**
  - 描述：探针写入 `[0xA5;32]` 后 `msync`/`munmap`/`close`/重开读回；`rc=32` 表示长度对、内容不匹配。
  - 方案：在 `msync_syscall` 与 `pcache_read_to_slice` 之间加诊断计数/校验和，确认用户 PTE 实际映射的物理页是否就是 pcache 帧；若 PTE 是另一页，修 `pcache_acquire_for_va`/缺页映射的别名；若 pcache 内容错，修填充路径。
  - 结果：PTE、pcache 帧、`page_buf` 三者内容一致（`0xA5`），排除了映射别名与 pcache 内容错；真正断点是按 `mount_idx=0` 解析到了 EGFS。
  - 状态：[X]

- **对齐 Linux msync 语义**
  - 描述：Linux `MAP_SHARED` 映射的就是 page cache，`msync` 只 flush 脏页；ramfs 没有后端，`msync` 基本是 no-op。EG 的 `vfs_writeback_inode` 用 `inode.write` 再抄一遍，不是主流语义。
  - 方案：明确 page cache 与 inode 数据谁是真源；对 ramfs 优先让 page cache 成为唯一真源，`msync` 不再走 `inode.write` 重复写；对磁盘后端保留 writeback。
  - 状态：[]（L0 只修寻址与门禁，语义重构留到后续）

## 工程计划 L1: 可用区间感知的早期分配器与 top-down initrd/swap

### 背景

- **早期分配可能落进非 RAM 空洞**
  - 描述：`early_alloc_run` 原实现从 `early_current` 到 `RAM_BASE + mem_size` 线性扫描，可能落进非 RAM 空洞；`verify_meta_layout` 只校验上界与预留区，不校验 usable。
  - 方案：用 `BootInfo.usable_ranges()` 的交集做候选；无 BootInfo 时退化为平坦窗口，仅供 host。
  - 状态：[X]

- **initrd 搬移由 kernel_end 决定**
  - 描述：`relocate_early_regions` 原实现把 initrd 搬到 `early_current` 之后，映像增长会推走它。
  - 方案：搬移目标改用 `early_alloc_run_top`，从可用内存顶部向下找第一段互斥区。
  - 状态：[X]

- **swap 由低地址首次适配**
  - 描述：`SwapArea::init` 原用 `find_contig_range` 从低地址首次适配，映像/initrd 落位变化会改变 swap 基址。
  - 方案：增加 `find_contig_range_top` 并从高地址扫描；swap 仍暂用内存模拟，但地址不再由低地址空闲链决定。
  - 状态：[X]

### 目标

- **映像增长不移动 initrd/swap**
  - 描述：`_kernel_end` 增加一页时，initrd 目标与 swap 基址保持不变，`devmnt` 仍 PASS。
  - 方案：元数据保持 bottom-up，initrd/swap 改 top-down；两者在预留表上互相避开，不共享游标。
  - 状态：[X]

### 方案

- **早期分配双方向**
  - 描述：小对象从低地址向上，大对象从高地址向下；候选只取固件 usable 区间。
  - 方案：新增 `early_alloc_bottom_up_in` / `early_alloc_top_down_in`，`early_alloc_run` 与 `early_alloc_run_top` 分别调用。
  - 状态：[X]
  - 详情：`src/kernel/privileged/mm/pmm.rs`；`early_alloc_run_top` 搬移后**不推进** `early_current`，顶部区由预留表保护。

- **swap 顶部落位**
  - 描述：swap 是 16 MB 大对象，不应由低地址首次适配决定。
  - 方案：`find_contig_range_top` 从 `total_pages` 向下扫 bitmap，返回第一个足够长的连续空闲 run。
  - 状态：[X]
  - 详情：`src/kernel/privileged/mm/swap.rs`。

### 现状

- **L1 已落地**
  - 描述：基线 `_kernel_end=0x365000`，initrd `0x1FAFB000`，swap `0x1EA00000`，`devmnt` PASS。
  - 方案：临时 +4 KiB 映像验证 `_kernel_end=0x366000`、boot module `0x62F000 -> 0x630000` 时，initrd/swap 仍为 `0x1FAFB000`/`0x1EA00000`，`devmnt` PASS。
  - 状态：[X]
  - 详情：x86_64/aarch64 QEMU 启动、`make test-kernel-host` (766)、`make test-host`、双架构 clippy/fmt 均通过；临时 padding 已移除。

### 待办

- **补布局扫描**
  - 描述：当前只验证了 +4 KiB 一个变体，不能证明更大增长仍不移动关键地址。
  - 方案：构建 +0/4/8/16/32 KiB padding 变体，逐一跑 `devmnt`；全部通过才把 L1 升级为“布局不敏感”。
  - 状态：[]

## 工程计划 L2: 可重定位内核

### 背景

- **固定 LMA 与常量 KERNEL_BASE**
  - 描述：当前 x86_64 `relocation-model=static`，链接 LMA 固定在 `0x100000` 附近；`virt_to_phys` 用常量 `KERNEL_BASE`，实际物理基址一变就错。
  - 方案：改 PIE 链接，入口应用 `.rela.dyn`；把实际物理基址写入全局 `PHYS_BASE`。
  - 状态：[]

- **aarch64 入口假设固定基址**
  - 描述：arm64 Image 头 `text_offset=0x80000`，入口假定 `0x40080000`。
  - 方案：保留 Image 头契约，但在入口读取实际 `_start` PC 并计算物理基址偏移；先做物理基址可变的版本，再评估虚拟 KASLR。
  - 状态：[]

### 目标

- **物理基址单源**
  - 描述：`boot_info.kernel_end`、`_kernel_end`、`virt_to_phys`、页表映射各自假设固定差值。
  - 方案：新增 `BootInfo.phys_base` / `image_start` / `image_end`，所有物理换算走单源；启动日志打印链接基址与实际基址。
  - 状态：[]

### 方案

- **x86_64 PIE / 自重定位**
  - 描述：入口在应用 `.rela.dyn` 前必须保持位置无关；Rust 代码在跳转前不能依赖绝对地址。
  - 方案：stage1 按实际装载基址建页表并传递；Rust 入口只做重定位，随后进入 `kernel_main`。
  - 状态：[]

- **aarch64 可重定位入口**
  - 描述：U-Boot `booti` 按 Image 头放置；入口不能假定 `_start` 的运行时地址等于链接地址。
  - 方案：入口用 `adr` 读取实际 PC，计算与链接地址的差值，写入 `PHYS_BASE`；页表按实际基址建立。
  - 状态：[]

## 工程计划 L3: KASLR

### 背景

- **现有 kaslr feature 不是真 KASLR**
  - 描述：`src/kernel/privileged/config/kaslr.rs` 有偏移存储与 caps 位，但 `set_kaslr_offset` 没有生产调用方；启动只打印 `kaslr off`。
  - 方案：在 L2 的 `PHYS_BASE` 基础上选对齐随机偏移；先做物理 KASLR，再评估虚拟 KASLR。
  - 状态：[]

### 目标

- **可重复的随机偏移**
  - 描述：KASLR 的 bug 容易变成偶发；只测“能启动”不够。
  - 方案：固定种子 + 多偏移启动；断言每个偏移下 `[MSYNC] PASS` / `[SWROOT] PASS`；关闭 KASLR 时偏移必须为 0。
  - 状态：[]

### 方案

- **物理偏移选择**
  - 描述：从固件保留区之外的可用区间选一个 2 MiB 对齐的物理基址。
  - 方案：启动早期用 RDRAND/RNDR 或固定种子；把实际基址传给 `pmm_init` 与 `virt_to_phys`。
  - 状态：[]

- **负控制**
  - 描述：不能只跑一个随机种子。
  - 方案：`KASLR_SEED` 可注入；CI 跑 4 个种子 + 1 个关闭实例，任一失败即红。
  - 状态：[]

## 工程计划 L4: swap 与 root 运行时化

### 背景

- **boot 时连续 swap**
  - 描述：当前 `SwapArea` 是 16 MB 预留内存模拟，boot 时 `find_contig_range_top`。
  - 方案：引入块设备/文件后端，`swapon` 在 root 就绪后建立；boot 不再预留连续物理区。
  - 状态：[]

- **内核侧磁盘根安装**
  - 描述：`install_disk_root` 在内核/引导期把 cpio 全量写入 EGFS，失败会与 PMM 布局共用临界路径。
  - 方案：内核只提供块设备与挂载；用户态 init 负责安装/切换根，失败可回退到 ramfs shell。
  - 状态：[]

### 目标

- **磁盘路径可失败且可回退**
  - 描述：磁盘根安装失败不应影响 ramfs 的 MSYNC/基本启动。
  - 方案：把磁盘根安装移出内核临界路径，作为独立用户态阶段；失败时保留 ramfs shell。
  - 状态：[]

### 方案

- **swap 后端化**
  - 描述：swap slot 不再假设物理连续。
  - 方案：用块设备读写 slot；保留现有 `SwapArea` 作为内存后端，新增磁盘后端。
  - 状态：[]

- **用户态 switch_root**
  - 描述：Linux 的 initramfs `/init` mount 后 `switch_root`；EG 可复用这一形状。
  - 方案：init 进程 mount `/disk`，安装/校验 `/disk/init`，再 `pivot_root`/`chroot`；内核不写 EGFS 文件。
  - 状态：[]

## 工程计划 L5: CI 布局扫描

### 背景

- **单点启动不能证明布局不敏感**
  - 描述：只测当前映像，无法证明“映像增长不改变关键地址”。
  - 方案：构建 padding 变体，逐一跑 `devmnt` 与 `[MSYNC] PASS`。
  - 状态：[]

### 目标

- **所有 padding 变体全绿**
  - 描述：+0/4/8/16/32 KiB 五档全部 `[MSYNC] PASS` / `[SWROOT] PASS`。
  - 方案：CI full 档跑五档；quick 档至少跑 +0/+4 两档。
  - 状态：[]

### 方案

- **boot memmap 断言**
  - 描述：启动日志需证明 kernel/initrd/swap/heap/DMA 无重叠。
  - 方案：启动期打印各段 `[base, end)` 并断言两两不交；CI 解析日志做交叉校验。
  - 状态：[]

### 待办

- **接入 `ci/audit.sh full`**
  - 描述：布局扫描尚未进入正式审计。
  - 方案：新增一个 `✓` 检查项，读取五档日志并校验地址不变/无重叠。
  - 状态：[]

## 决策记录

- **DECISION-BL-001：不继续 shave 代码**
  - 描述：把余量从 `0x458` 扩到几 KB 只是把悬崖往后挪，不改变 `_kernel_end` 仍是布局种子的事实。
  - 方案：只作为 L1 落地前的临时止血；长期必须解耦。
  - 状态：[X]

- **DECISION-BL-002：先 L1 再 KASLR**
  - 描述：地址随机化会让布局 bug 变成偶发，反而更难定位。
  - 方案：先让 initrd/swap 与映像尺寸解耦，再上可重定位/KASLR。
  - 状态：[X]
