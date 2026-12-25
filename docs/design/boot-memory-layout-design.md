# 引导内存布局设计（长期）

> 核心立场：**内核映像大小不得成为运行时内存布局的种子**。固件内存图是唯一权威；内核映像只是被预留的一段区间，initrd、swap、页缓存与堆各自独立落位；最终由可重定位内核与 KASLR 去掉“装载地址 = 链接地址”的假设。

## 现状

当前 x86_64 `_kernel_end` 距 4 KiB 页边界只剩约 `0x458` 字节。只要 `.ltext` / `.rodata` 增长跨过一页，整条链就会平移：

- `pmm_init(mem_size, kernel_end)` 把 `kernel_end` 写进 `early_current`；
- `init_bitmap` 的元数据六区从 `early_current` 首次适配；
- initrd 与引导窗相交时，搬到 `early_current` 之后的第一个空位；
- swap 在 PMM 就绪后从低地址首次适配连续区。

因此映像多一页，initrd 目标、swap 基址、后续页缓存落位都可能跟着动。这个耦合是 EG 当前引导架构特有的放大；但“多 4 KiB 就导致带盘启动失败”不是正常内核行为，不能当成 EG 的既定特性。

## 设计立场

### 1. 固件内存图是权威

PMM 的空闲页只能来自固件报告的可用区间（x86_64 的 MB2/E820，aarch64 的 DTB `/memory`）。`mem_size` 只是上界，不是“整段平坦 RAM”的许可证；非 RAM 空洞必须被预留，元数据、initrd、swap 也不能落进空洞。

### 2. 内核映像是 reserved 区间，不是分配器种子

`[image_start, image_end)` 与固定堆窗、元数据六区一样，只是预留表中的一段。任何“从 `kernel_end` 开始线性拨”的全局游标都不应决定 initrd 或 swap 的地址。映像增长可以改变它自己的 reserved 范围，但不能改变其他 boot 对象的落位。

### 3. 两段式：先登记，再分配

沿用现有 `early_reserve` 的两段式口径：

1. 位图建立前登记所有 boot 交付区（initrd、DTB、帧缓冲、ACPI/EFI、MB2 信息块）；
2. 位图建立时统一置位；需要搬移的 initrd 在置位前搬到互斥新址。

不在位图建立后补 `reserve_range`——那条路径只能发现冲突，不能消解冲突。

### 4. 小对象 bottom-up，大对象 top-down

- 元数据六区、页表等小对象从低地址向上放，紧邻内核映像之后；
- initrd、swap 存储区等大对象从可用内存顶部向下放；
- 两者在预留表上互相避开，不共享一个“当前游标”。

这样映像多一页只会让低地址的小对象移动一页，不会把顶部的 initrd/swap 推走。若内存紧张到 top-down 放不下，启动期 fail-closed 停机，而不是静默压到内核或堆上。

### 5. boot 对象尽量由引导器放置

Linux 的 initrd 由 bootloader 放在 `initrd_addr_max` 以下，内核只 `memblock_reserve`，不负责搬移；FreeBSD 的 module 由 loader 放置；Zircon 的 ramdisk 是 ZBI item。EG 目前由内核在发现与堆窗相交时搬移 initrd，这是必要的兼容路径，但不应成为地址布局的主路径。

最终形态：引导器给什么地址就预留什么地址；只有与内核映像/固定堆窗相交时才搬移，且搬到 top-down 选出的互斥区。

### 6. 链接契约最终改为可重定位

长期不再把“装载地址 = 链接 LMA”写死：

- x86_64：内核按 PIE/可重定位方式链接，入口在应用 `.rela.dyn` 后跳转；物理装载基址由引导器/早期代码选择；
- aarch64：保留 arm64 Image 头契约，但允许 `text_offset` 之外的物理基址偏移，入口用实际基址修正 `virt_to_phys`；
- `KERNEL_BASE` 仍是高半区虚拟基址，物理基址与虚拟基址的差值改为运行时变量；
- KASLR 只在该差值可计算后启用，避免“随机化了地址但代码仍按链接地址取数”。

这是长期目标，不在第一阶段强塞；第一阶段先把布局解耦，让映像增长不再改变 initrd/swap。

### 7. swap 与 root 运行时化

Linux 的 swap 是运行时 `swapon` 的块设备/swapfile，root 由 initramfs 的 `/init` mount 后 `switch_root`；内核不在 boot 时预留连续物理 swap 区，也不负责把整份 cpio 安装进磁盘根。

EG 的磁盘根拓扑已按“已安装 EGFS 直接作 `/`”收口：有盘正常启动时 [boot.rs](../../src/kernel/boot.rs) 调用 `EgfsService::init_existing_only()`，仅在磁盘已有有效 uberblock 时把 EGFS 直接挂到 `/`，随后 [init.rs](../../src/kernel/functions/init.rs) 检查 `/init` 存在后直接装载；空盘/无有效 uberblock 时只打印 `[EGFS] No valid uberblock on <N> disk(s); leaving disks untouched (installer required)`，不格式化、不安装、不写盘，并以 `EGFS: running in memory mode (no valid installed root; disks untouched)` 回落 ramfs 救援/安装介质引导根。内核不再在 boot 临界路径解包或回读安装磁盘根，空盘首次安装已移到用户态安装器/安装介质流程；旧 `install_disk_root`、`/disk` 双根与开机期用户态 `switch_root` 均已退役。`SwapArea::init` 仍在 boot 时 `find_contig_range` 预留 16 MB，swap 运行时化仍属于 boot 编排待改项。长期剩余目标：

- swap 存储由块设备/文件后端提供，`swapon` 在 root 就绪后执行；
- 保持内核 boot 只保留“已安装根直接启动”和“无盘/安装介质/空盘 ramfs 救援”两类路径，不再把安装写盘放回 boot 临界路径。

### 8. 失败必须显式

- 可用区间为空、预留表满、top-down 放不下、映像越过预留上界，一律启动期停机；
- 不允许“先写再指望搬移能救回来”；
- 不允许用扩大 padding、缩小路由表、跳过 `[MSYNC]` 等方式让门禁变绿。

## 与固定布局内核的区别

seL4 / xv6 也使用固定链接地址，但它们把映像大小变成**构建期预算**：

- seL4 的 `ki_end` 与平台配置绑定，image 超限是构建/平台错误；
- xv6 只有 `end` 到 `PHYSTOP` 的 freelist，没有 initrd/swap 这类第二个 boot 对象。

EG 现在同时有固定 LMA、内核侧 initrd 搬移、boot 时连续 swap；内核侧磁盘根安装已移出 boot 临界路径。长期方案不是“把固定布局做得更宽”，而是继续把 initrd/swap 相关对象移出 boot 布局。

## 阶段

1. **L0**：把 `[MSYNC] PASS` 纳入带盘门禁，并修掉被假绿掩盖的隐藏写回 bug：RamFS inode 携带真实挂载槽位，`msync` 不再把“写回 0 字节”当成功。
2. **L1**：PMM 早期分配只从固件 usable 区间取页；元数据 bottom-up，initrd/swap top-down。
3. **L2**：x86_64/aarch64 可重定位内核与运行时物理基址。
4. **L3**：KASLR（物理/虚拟偏移），带负控制与布局扫描。
5. **L4**：swap 运行时化；磁盘根安装移到用户态（内核 boot 空盘不写盘 + ramfs 救援已完成；已安装盘直根两启已通过 `EGFS_INSTALLED_IMG_AARCH64` / `EGFS_INSTALLED_IMG_X86_64` 门控临时接入 `ci/audit.sh full`，缺镜像时走 `skip_leg` 台账；2026-12-25 已用安装器 v2 产出的双架构镜像各连续两启实测通过）。
6. **L5**：CI 布局扫描（+0/4/8/16/32 KiB padding）与 boot memmap 断言。

## 开放议题

- x86_64 stage1 目前按固定 LMA 建立页表；可重定位后，stage1 需要把实际装载基址传给内核，并保证 `phys_to_virt` 使用运行时偏移。
- aarch64 的 arm64 Image 头 `text_offset` 与 U-Boot `booti` 搬移契约需要与可重定位入口一起验证，不能只改链接脚本。
- 直射区上界（`direct_map_limit`）限制 PMM 可用上界；top-down 放置必须与直射区上界一致，不能把 initrd 放到映射不到的物理页。
- 低内存 `[0, 1 MiB)` 的可用区间是否纳入 PMM，需要与 stage1/real mode 的 trampoline 预留一起决定。
- 多 boot module 的放置策略：当前只取首个 module；长期应按模块表逐项登记，而不是假设只有一个 initrd。
