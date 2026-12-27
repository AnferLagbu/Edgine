# Edgine 真机引导验证指南

> 本文档给需要把 Edgine 内核放到**真实硬件**上跑起来的维护者：如何制作双架构引导介质、如何接串口、在内核日志中看到哪些里程碑才算启动成功，以及 aarch64 侧对 SoC 的硬性契约与移植边界。配套 [guide-dev.md](./guide-dev.md)（代码归属与变更流程）与 [explain-framekernel.md](./explain-framekernel.md)（架构与安全不变式）阅读。适用读者：在实体 PC / aarch64 开发板上验证内核构建产物的开发者。

## 适用范围

本指南覆盖从"构建产物"到"真机串口看到里程碑"的完整链路：

- 用 [make_boot_medium.sh](../../scripts/make_boot_medium.sh) 把 `make` 产出的内核制品打包为可写 USB 的引导介质（x86_64 GRUB2 ISO / aarch64 整盘 FAT32 镜像）；
- 双架构的串口连接参数与启动日志里程碑；
- aarch64 对 SoC 的引导契约（设备树、异常级、内存映射）与**不支持项**清单。

不涵盖：日常开发构建流程（见 [guide-dev.md](./guide-dev.md)）；QEMU 自动化验证（见 [qemu_boot_test.sh](../../scripts/qemu_boot_test.sh)，本指南只描述真机侧）。**真机验证不能替代 QEMU 回归**——QEMU 覆盖的是确定性的里程碑断言，真机覆盖的是真实固件 / 内存映射 / 时钟差异暴露的问题，两者互补。日常开发与回归以 **QEMU 为默认门禁**；真机只作为少数工程节点的验收面（引导链 / 介质、显示时序与缓存属性、VT 切换与输入、KMS modeset / page flip），不要求每轮都上真机。

## 介质制作

### 统一入口

两个架构共用同一脚本，产物落在 `other/build/boot/`：

```bash
./scripts/make_boot_medium.sh x86_64    # -> other/build/boot/edgine-x86_64.iso
./scripts/make_boot_medium.sh aarch64   # -> other/build/boot/edgine-aarch64.img
```

脚本对工具缺失**失败即停**（`require_cmd`），并打印对应 apt 包名。依赖工具随架构不同：

| 架构 | 必需工具 | 缺失时的安装包 |
|---|---|---|
| x86_64 | `grub2-mkrescue`、`xorriso` | `grub-pc-bin grub-common xorriso` |
| aarch64 | `sfdisk`、`mkfs.vfat`、`mcopy` | `util-linux` / `dosfstools` / `mtools` |

> aarch64 路径**不依赖 `mkimage`**（`u-boot-tools`）。它走 U-Boot distro boot 原生的 `extlinux/extlinux.conf`，因此只需一个能写 MBR + FAT32 的工具链即可产出可引导介质。需要 `boot.scr` 的板子见下文「手工 boot.scr」。

UEFI 目标机可直接使用原生 EFI stub + UKI 介质（不依赖 GRUB/U-Boot）：

```bash
make ARCH=x86_64 uefi-disk     # -> other/build/x86_64/edgine-uefi.img
make ARCH=aarch64 uefi-disk    # -> other/build/aarch64/edgine-uefi.img
```

镜像为标准 GPT/ESP 布局（EFI System Partition 类型 GUID `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`），内含 `/EFI/BOOT/BOOTX64.EFI`（x86_64）或 `/EFI/BOOT/BOOTAA64.EFI`（aarch64）、`/EFI/Linux/edgine.efi` 与 BLS 条目 `/loader/entries/edgine.conf`；实现与边界见下文「原生 UEFI（EFI stub + UKI）与旧 UEFI 腿」。aarch64 镜像当前使用构建期生成的 QEMU virt 最小 DTB 模板，真机平台需替换 DTB 来源策略。

### x86_64：GRUB2 multiboot2 ISO

脚本执行 `make ARCH=x86_64 iso`，该目标把内核 ELF 与用户态 initramfs cpio 装入 `other/isodir/boot/`，生成 GRUB 配置并以 `grub2-mkrescue` 打包为 `other/build/x86_64/edgine.iso`，脚本再拷贝为 `edgine-x86_64.iso`。**严格零嵌入**：内核镜像不含任何用户态字节，PID 1 只来自引导器交付的 boot-module，故 GRUB 配置必须同时给出 `multiboot2` 与 `module2` 两行（由 [Makefile](../../Makefile) `iso` 目标生成）：

```
set timeout=0
set default=0
insmod all_video
insmod gfxterm
set gfxmode=auto
terminal_output console gfxterm

menuentry "Edgine" {
    set gfxpayload=keep
    multiboot2 /boot/kernel.bin
    module2 /boot/initramfs.cpio initramfs
}
```

`terminal_output console gfxterm` 让菜单在两个终端上都可用：`gfxterm` 初始化失败（没有可用 VBE 模式的老机器）时，GRUB 不会连菜单都画不出来，而是退回 VGA 文本终端。

`module2` 即 multiboot2 的模块标签（tag 3），内核在 [boot/mod.rs](../../src/kernel/privileged/boot/mod.rs) 中解析其 `mod_start` / `mod_end` 得到 cpio 物理区间，与 CI 载体 [boot_module.sh](../../scripts/boot_module.sh) 走的是同一条路径。内核不读 ISO9660，因此介质里放裸二进制（`/bin/*.bin`）不会被看到——用户态内容只能经 cpio 进入 VFS。

`all_video` / `gfxterm` / `gfxmode` 让 GRUB 在引导阶段把 VGA 或 UEFI GOP 设成图形模式；`gfxpayload=keep` 要求切换内核时保留该模式。内核不初始化显示控制器，只消费 GRUB 经 Multiboot2 tag 8 交出的线性帧缓冲。GRUB 只有在 [boot.asm](../../src/kernel/privileged/boot/boot.asm) 的 Multiboot2 头带 **framebuffer request tag（type 5）** 时才保证回传 tag 8——两者缺一，日志会落到 `no usable framebuffer from MB2/DTB/PCI; display disabled`。需要固定分辨率时把 `gfxmode=auto` 换成如 `1024x768x32`。

**别指望 `gfxpayload=text`**：GRUB 2.12 的 multiboot2 装载器不消费这个变量——实测把 `gfxpayload` 显式设成 `1024x768x32` 或 `text`，内核收到的仍是菜单已设的 `800x600x24`。想让机器停在 VGA 文本模式，唯一可靠的做法是让内核**不请求帧缓冲**，即从 Multiboot2 头里去掉 type 5；诊断介质 `edgine-text.iso` 就是这么做的（构建期由 [mb2_strip_fb_request.py](../../scripts/mb2_strip_fb_request.py) 把该 tag 就地改写成等尺寸的信息请求 tag，装载器因此不设图形模式，机器保持固件遗留的文本模式）。

**文本兜底控制台**：内核的可见输出面有三个，互斥派发（[console/mod.rs](../../src/kernel/privileged/console/mod.rs) 的 `mirror_line`）：帧缓冲上的 `GfxConsole` 一旦建立即接管；未建立时落到 [vga_text.rs](../../src/kernel/privileged/console/vga_text.rs) 的 VGA 文本控制台（`0xB8000` 直射别名，80x25，支持滚动与 panic 红底横幅）；两者都不可用则只剩串口。它初始化为 `kernel_init` 的第一条语句，早于 `klog_init`，因此 `klog` 自举一类的极早期崩溃也看得见；`gfx_console_init` 会把它 `supersede`，不重复绘制。文本控制台按 CP437 出字，非 ASCII（含中文日志）每个 UTF-8 序列折叠成一个 `?`——ASCII 部分（模块名、十六进制地址、`Entering Ring 3` 一类里程碑）完整可读。无串口机器上"黑屏"由此可二分：屏上有字 = 内核在跑，显示路径的问题；屏上无字 = 崩在 `kernel_init` 之前（或整机不在文本模式）。

**接管时回放**：`GfxConsole` 建立时屏上是空的——接管之前已经写进串口和日志环形缓冲的行不会自己出现。`display_init` 在 `gfx_console_init` 返回「接管成功」后调 [klog::replay_to_console](../../src/kernel/privileged/klog/mod.rs)，把环里现存历史按行补画到屏上（等价于 Linux `fbcon` 接管时按 `CON_PRINTBUFFER` 回放 log buffer，见 [console/mod.rs](../../src/kernel/privileged/console/mod.rs)）；接管失败时**不**回放，否则 `mirror_line` 会退回文本控制台，把已实时显示过的行再打一遍。回放只在日志锁内取快照、锁外写控制台，与 `klog_output` 同口径。**并发边界**：图形控制台实例托管在 `GFX_CONSOLE` 锁里（[console/mod.rs](../../src/kernel/privileged/console/mod.rs)），持锁才拿得到 `&mut GfxConsole`，因此 AP 上线后任意 CPU 的日志都能继续落屏；原先「AP 启动前关闭帧缓冲镜像」的总闸已退役。锁序固定为 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER`（同层 13，先取控制台令牌再取帧缓冲锁）。**仍不在射程**的是「锁内再 log」的中断重入（NMI 一类）：那需要 per-console ownership（Linux `nbcon` 的方向），当前表现为该次输出被吞、不崩。日志侧：TLB shootdown 逐条全打、不做采样——开发期代序与目标核集合是排障主证据。曾在慢速控制台上临时采样压启动时间；控制台改为整页上翻后已撤销采样：QEMU 端到端在全量 759 条 shootdown 日志下 21.3 s（采样版 20.1 s，就绪窗口 40 s）。控制台自身也不再逐行整屏搬移：满屏后一次上翻约 1/4 屏，显存搬移从「每行一次整屏」降到「每 1/4 屏一次」——真机显存属不可缓存区间，逐行「读 + 写」整屏会把启动日志拖成分钟级扫描条（见 [basic-display-handoff.md](../plan/basic-display-handoff.md)）。

**运行期图形显示接口（GFX-5）**：引导期帧缓冲只作为内核控制台与 simpledrm 后端的来源；用户态显示控制面统一为 `/dev/dri/card0` 上的 Linux DRM/KMS legacy ioctl（布局与常量单源在 `src/rust/edgine-abi/src/drm.rs`，`src/user/lib/src/sys/drm.rs` 提供薄封装）。`fbterm` 与测试专用探针 `gfx-probe` 都经 master + dumb buffer + `SETCRTC`/`PAGE_FLIP` 呈现，不再直接映射物理 scanout；旧帧缓冲直通 syscall 已退役，私有号 720–722 留墓碑不复用。QEMU 双架构验收腿为 `scripts/qemu_gfx_probe_test.sh`：x86_64 Bochs normal、x86_64 cirrus simpledrm、x86_64 Bochs 受控 `gfx-panic-probe` panic 抢占（GUI 持权时回到 boot 模式并绘制顶部红条）以及 aarch64 DTB simpledrm + virtio 键鼠，覆盖输入/光标、VT 切走重获 master、owner 被 kill 恢复与像素断言。

诊断介质用 `make ARCH=x86_64 iso-text` 产出 `other/build/x86_64/edgine-text.iso`：GRUB 全程 `terminal_output console`、不加载 `gfxterm`，内核侧的类型 5 已被改写，装载器因此不设图形模式，机器保持固件遗留的 VGA 文本模式。该介质在 UEFI 上不会出字（UEFI 没有 VGA 文本模式），此时它退化为"无帧缓冲分支"，行为可预期但屏幕无输出。

写入 USB 后，在目标机 BIOS/UEFI 启动菜单选择该 USB 设备即可。若要直接写入块设备：

```bash
sudo ./scripts/make_boot_medium.sh x86_64 --write /dev/sdX
```

`--write` 带四重破坏性写入护栏：必须是块设备、拒绝已挂载设备、拒绝承载当前根文件系统的设备、并要求依次输入设备路径与 `YES` 二次确认。

### aarch64：整盘 FAT32 + U-Boot

脚本执行 `make ARCH=aarch64 all user`，产出 `other/build/aarch64/kernel-aarch64.img` 与 `other/build/aarch64/user/initramfs.cpio`，再把两者打成一整块磁盘镜像。**严格零嵌入**：内核 Image 不含任何用户态字节，PID 1 只来自引导器交付的 boot-module，故归档必须与 Image 一并落盘并在引导配置中声明。分区布局：

| 项 | 值 |
|---|---|
| 分区表 | MBR（`label: dos`） |
| 分区 1 | FAT32，起始扇区 2048（偏移 1 MiB），类型 `0x0c` |
| 盘大小 | 默认 128 MiB（`--size <N>M` 可调） |
| 卷标 | `EDGINE` |

分区内文件：

| 路径 | 内容 |
|---|---|
| `/Image` | arm64 Linux Image（含内嵌 Image 头，见下文） |
| `/initramfs.cpio` | 用户态 initramfs 归档（boot-module 载体，PID 1 与全部用户程序由此进入 VFS） |
| `/extlinux/extlinux.conf` | U-Boot distro boot 引导配置（主路径） |
| `/boot.cmd` | 等价的手工 `booti` 脚本（供自定义 `bootcmd` 的板子参考） |

`extlinux.conf` 内容：

```
default edgine
timeout 30
label edgine
    menu label Edgine (aarch64)
    linux /Image
    initrd /initramfs.cpio
```

U-Boot 的 distro boot（`sysboot`）会自动在分区上扫描 `/extlinux/extlinux.conf`，按 `linux /Image` 找到 arm64 Image，据 Image 头 `text_offset` 把它放置到 DRAM 基址 + `text_offset`，随后经 `booti` 跳转。由于未在 `extlinux.conf` 中显式给出 `fdt` 行，`booti` 会使用 U-Boot 自身的控制设备树（`${fdtcontroladdr}`）——内核由此获得 DTB。

`initrd` 行让 U-Boot 把归档装载到独立地址，并在交给内核的 DTB `/chosen` 节点里填 `linux,initrd-start` / `linux,initrd-end`。内核在 [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs) 的 `apply_fdt_overrides()` 中读这两项得到 cpio 物理区间，与 QEMU `-kernel Image -initrd cpio` 走的是**同一条解析路径**（D2），因此真机介质与 QEMU 验证不存在两套载体约定。少了这一行，DTB 里没有 initrd 属性，内核侧判为"无载体"，PID 1 无处可来。

`aarch64.ld` 与 QEMU `-kernel`、U-Boot `booti` 共用**同一个 Image 契约**（见 [aarch64.ld](../../src/kernel/privileged/link/aarch64.ld)），因此真机介质与 QEMU 验证是单一来源，不存在两套启动约定漂移的问题：

```bash
sudo ./scripts/make_boot_medium.sh aarch64 --load-addr 0x40080000 --write /dev/sdX
```

> **使用前提**：目标板 U-Boot 需具备 MMC + FAT + distro boot（`sysboot` / `booti`）能力，DRAM 基址为 `0x40000000` 且容量 **≥ 256 MiB**（归档装载于 `0x48000000` = 基址 + 128 MiB，须避开 Image / 内核 BSS 与 U-Boot 自搬迁区）。不满足时的处理见「aarch64 移植边界」。

## 串口 checklist

真机验证的第一步是接好串口。aarch64 的日志主要经 UART 输出，接错参数会看到乱码。

| 架构 | 串口 | 参数 |
|---|---|---|
| x86_64 | 主板 / 虚拟 COM 或 UEFI 串口 | 由固件 / GRUB 控制台决定；GRUB 控制台默认 `console` |
| aarch64 | PL011（`arm,pl011`） | **115200-8N1**（固定） |

aarch64 侧 PL011 波特率除数在 [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs) 中硬编码为 `UARTIBRD=13, UARTFBRD=0`，其前提是 **UARTCLK ≈ 24 MHz**（24000000 / (16 × 115200) ≈ 13.02）。若目标板 UART 时钟不是 24 MHz，串口会输出乱码或不输出——此时需按板的实际时钟重算除数。

接线要点：USB-TTL 适配器（3.3V 电平），适配器 TX → 板 RX、适配器 RX → 板 TX、GND 共地，按目标板手册确认串口头（aarch64 常见 3-pin 或 4-pin）。

### 观察点

aarch64 启动日志按以下顺序出现（前几行来自 [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs) 的 `uart::puts`）：

```
[BOOT] Edgine starting...
[BOOT] Setting up exception vectors...
[BOOT] Initializing GICv3...
[BOOT] Initializing timer...
[BOOT] Booting kernel...
```

随后进入统一内核初始化，直到出现子系统里程碑：`VFS ready` → `Entering EL0`（用户态 init 启动）。完整成功判据与 QEMU 一致：[qemu_boot_test.sh](../../scripts/qemu_boot_test.sh) 对 aarch64 断言 `VFS ready`、`nic: probed successfully (functions bridge)`、`Entering EL0` 与 KPTI 隔离断言。

x86_64 侧关键里程碑为 `VFS ready` → `e1000: 初始化完成` → `Entering Ring 3`（以及 KPTI 断言）。

**载体链里程碑（双架构同串，无盘/ramfs 救援引导根路径）**：严格零嵌入后，用户态能否起来完全取决于 boot-module 是否被交付并解包，故以下三行是无盘、`egfs.memory=1` 或空盘救援路径的真机验证必查项（出自 [init.rs](../../src/kernel/functions/init.rs)）；已安装 EGFS 盘直根启动改由 `[USER] EGFS root present (installed root)` 一行证明盘上根可用，见下节：

```
[USER] initramfs from boot module (<N> bytes)
[USER] initramfs: <M> files unpacked
[USER] Entering EL0 (init from /init, pid=<P>)...    # x86_64 为 Entering Ring 3
```

第一行缺失 = 引导器没交付载体（x86_64 查 GRUB `module2` 行，aarch64 查 `initrd` 行与 DTB `/chosen`）；第二行的 `<M>` 明显偏小 = 归档条目名归一或父目录补建出了问题；第三行缺失而前两行在位 = `/init` 未落盘或 ELF 装载失败。`<P>` 是数值 pid，双架构实测均为 5（内核侧任务先占号），故判据认 `init from /init` 串而非 pid 数值——门禁里的「PID 1」指的是首个用户进程这一语义，不是号。

**看不到 `[BOOT] Edgine starting...`** = 内核尚未执行到 UART 输出，问题在更早（固件装载 / Image 头 / 异常级 / MMU），不在内核逻辑。

### 带盘 aarch64 的 EGFS 直接根与空盘边界

内核 boot 不再对空盘格式化或安装根。`EgfsService::init_existing_only()` 只在磁盘已有有效 uberblock 时挂载 EGFS；无有效 uberblock 时打印 `[EGFS] No valid uberblock on <N> disk(s); leaving disks untouched (installer required)`，不注册真实块设备、不写盘，随后 [boot.rs](../../src/kernel/boot.rs) 打印 `EGFS: running in memory mode (no valid installed root; disks untouched)` 并回落 ramfs 救援/安装介质引导根；无盘则保留 `EGFS: running in memory mode (no disk)`。

有有效 uberblock 且未设 `egfs.memory=1` 时，内核在 [boot.rs](../../src/kernel/boot.rs) 直接把 EGFS 挂到 `/`（`vfs_mount_safe("/", "egfs")`，打印 `EGFS mounted at / (disk)` / `(N drives)`），不再先挂 ramfs 再挂 `/disk`，因此不存在双根并存、首启二次解压或用户态 `switch_root`。随后 [init.rs](../../src/kernel/functions/init.rs) 的 `launch_first_user_process` 按 `/` 是否已是挂载点选路：

- **已安装盘直根**：根上 `/init` 存在 ⇒ 打印 `[USER] EGFS root present (installed root)`，直接从盘上装载 `/init`，不解包 boot-module、不安装、不回读。
- **有盘但无有效根（空盘）**：`/` 未挂载 ⇒ 由 memory mode 救援路径接管并走 ramfs 引导根；内核不再在 boot 临界路径替空盘安装。
- **已挂直根但盘上 `/init` 缺失**：打印 `[USER] EGFS root missing /init (kernel install disabled; run installer)` 并返回失败，不再由内核解包 cpio 或安装根。
- **无盘 memory mode / `egfs.memory=1` 安装器或救援介质**：`/` 未挂载 ⇒ 走 ramfs 引导根：`EGFS: running in memory mode (no disk)` → `[USER] ramfs mount result=0` → 解包 cpio 一次并装载 `rdinit`/`/init`。

已安装盘直根的必查项：

```
[BOOT] EGFS mounted at / (disk)
[BOOT] [USER] root is EGFS (direct boot), skip ramfs mount
[BOOT] [USER] EGFS root present (installed root)
```

空盘边界的必查项（内核不得写盘）：

```
[BOOT] [EGFS] No valid uberblock on 1 disk(s); leaving disks untouched (installer required)
[BOOT] EGFS: running in memory mode (no valid installed root; disks untouched)
[BOOT] [USER] ramfs mount result=0
```

临时 CI 口径：[aarch64_egfs_disk_boot_test.sh](../../scripts/aarch64_egfs_disk_boot_test.sh) 默认三相（空盘首启 / 同盘二启 / 无盘负控制）验证空盘不写盘并回落 ramfs，含磁盘 SHA-256 前后一致与 `formatting first drive`、`FORMAT: Complete`、`EGFS root installed:`、`EGFS mounted at / (disk)`、`root is EGFS (direct boot)` 硬零；[x86_64_ahci_qd_boot_test.sh](../../scripts/x86_64_ahci_qd_boot_test.sh) 的 `devmnt` 同样验证空盘两启不写盘 + `/dev`/`/proc` 挂载，`ncq`/`ncq-off`/`wake`/`bench` 诊断腿改为要求 `AHCI_QD_INSTALLED_IMG` 提供用户态安装器产出的已安装盘。

受控已安装盘直根两启也已临时接入 `ci/audit.sh full` 步骤 4：设置 `EGFS_INSTALLED_IMG_AARCH64` 与/或 `EGFS_INSTALLED_IMG_X86_64` 后，audit 分别以 `AARCH64_EGFS_INSTALLED_IMG` / `AHCI_QD_INSTALLED_IMG` 驱动两条腿（x86 走 `installed` 模式）对同一外部镜像连续两启，判据为 `EGFS mounted at / (disk)`、`root is EGFS (direct boot)`、`EGFS root present (installed root)`、`[DEVMNT]/[PROCFS] PASS`，且格式化/安装/空盘回落/ramfs 挂载标记硬零；未提供镜像时调用 `skip_leg` 记入未执行腿台账（不假绿）。已安装盘根上是安装器部署的生产 `init`，不运行 `init-test` 的 `[MSYNC]` 探针，因此该探针只在空盘/ramfs 救援腿断言。2026-12-25 已用安装器 v2 无人值守流程产出的 x86_64/aarch64 已安装盘镜像实际跑通两条两启腿。单独执行：

```bash
AARCH64_EGFS_INSTALLED_IMG=/path/to/aarch64-installed.img \
  bash scripts/aarch64_egfs_disk_boot_test.sh aarch64
AHCI_QD_INSTALLED_IMG=/path/to/x86_64-installed.img \
  bash scripts/x86_64_ahci_qd_boot_test.sh installed
```

`pivot_root` 系统调用仍保留（以 `move_mount` 把旧根搬到 `put_old`），但正常磁盘启动不再依赖它在开机时切根。

## 引导交付区的地址布局与固件表

严格零嵌入把「用户态内容落在哪」整个交给了引导器：GRUB / U-Boot 把 cpio 放在**它自己选的**物理地址上，与内核的固定布局（映像 + kmalloc 堆窗 + PMM 元数据六区）之间没有任何协商机制。因此内核既不能假设载体落在窗外，也不能靠事后补预留消解冲突——对已置位区调 `reserve_range` 只返回 `Err(overlap)`，读起来像保护生效，实际载荷仍与堆共址，堆一旦分配到那一段就把归档覆写掉。现在的口径是 memblock 式两段式：**先登记，再在位图建立时统一置位并搬移**（[early_reserve.rs](../../src/kernel/privileged/mm/early_reserve.rs)），交付区不再走事后补预留那条路径。

登记方共四类，都在 [boot.rs](../../src/kernel/boot.rs#L61-L107) 里、`pmm_init_bitmap` 之前完成：

| 区 | 架构 | 标签 | 与引导窗相交时 |
|---|---|---|---|
| initramfs cpio（boot-module） | 双架构 | `initrd` | **搬移**到互斥新址并逐字节复制载荷 |
| DTB blob 自身 | aarch64 | `dtb` | 只预留（PMM 存在前已解析完并持久化拓扑 / PSCI / initrd） |
| 引导器交接的线性帧缓冲（`simple-framebuffer` / MB2 tag 8） | 双架构 | `framebuffer` | 只预留（扫描区可能落在 DRAM 内；地址在 `mem_size` 外时为空操作，由启动页表直射） |
| 内存图 `type != 1` 项（ACPI 表 / EFI runtime / MMIO 洞） | x86_64 | `firmware` | 只预留（位置由 firmware 钉死，搬移即失效） |
| MB2 信息块本体 | x86_64 | `mb2-info` | 只预留（ACPI 发现面在 PMM 之后才读它的 tag 14/15） |

「引导窗」= `[RAM_BASE, early_current)`，即内核映像 + 固定堆窗（`GAP_SIZE` 2 MiB + `KMALLOC_HEAP_SIZE` 8 MiB + `BITMAP_GAP_SIZE` 2 MiB）+ 元数据六区的全部所有地。**元数据六区与搬移目的址都经同一个预留感知分配器落位**（`early_alloc_run`）：它从 `early_current` 起扫整张预留表（含只预留不搬移的固件区），返回第一个零交集的连续段；六区跨度由布局函数 `layout_meta_at` 自身量出（与落位同一份算术，没有「每页多少字节」的经验常数），落位后再由 `verify_meta_layout` 复核「整段在 RAM 内 + 与任何登记区零交集」，违反即停机（[pmm.rs](../../src/kernel/privileged/mm/pmm.rs)）。这取代了此前「按每页固定字节数估窗口、再迭代躲开可搬移源区」的启发式——那种写法一旦六区新增按页计费的元数据就会低估，回到「先清零、后搬移只剩零页」的静默覆写（UEFI 4 GiB 实测 initrd 被抹）。表容量单源 `MAX_EARLY_REGIONS = MAX_FIRMWARE_REGIONS + 8`（[early_reserve.rs](../../src/kernel/privileged/mm/early_reserve.rs#L35) / [limits.rs](../../src/kernel/privileged/constants/limits.rs#L27)）；**表满 / 零长度 / 索引越界一律启动期 fail-closed 停机**，不静默丢条目——丢一条就等于该区被当空闲页分配出去。

四步次序本身是不变式，由 [initramfs_carrier_k07b_test.rs](../../host-tests/tests/initramfs_carrier_k07b_test.rs) 钉住：登记 → 位图（含搬移与置位）→ 载体发布 → kmalloc。任一步换序都有一条静默失效通道：登记晚于位图则交付区不被置位；载体发布早于位图则发布的是搬移**前**的原址（[boot.rs](../../src/kernel/boot.rs#L138-L149) 读回的是表内最终 base）；kmalloc 早于位图则堆首 `HeapHeader` 直接写在归档上——实测 GRUB 把模块放在 `0x6B2000`，正落在堆窗内。`BootInfo` 保留引导器交付的原始事实，消费者一律经 [initrd_blob()](../../src/kernel/privileged/boot/mod.rs#L300) 取当前有效区。

### x86_64 内存图与 ACPI 表的权威来源

MB2 的 tag 6（内存图）是**权威**，tag 4（基本内存信息）只在无图时兜底，且**与标签出现次序无关**（[boot/mod.rs](../../src/kernel/privileged/boot/mod.rs#L546)）。这条优先级曾经反过：tag 4 无条件赋值 `mem_size`，而 GRUB 在 SeaBIOS 与 OVMF 下都把 tag 4 排在 tag 6 之后；OVMF 的 tag 4 `mem_upper` 只描述 1 MiB 以上首个连续块（实测 7168 KB），于是 `-m 512` 的机器被读成 8 MB，PMM 零空闲页、启动期分配即 panic。现口径与 Linux 以 e820 / EFI 内存图为准同构。

ACPI 的 RSDP 在 UEFI 下只经 MB2 tag 14/15 交付，而这两个标签的载荷是 RSDP 的**内联副本**，不是指针（Multiboot2 spec §3.6.16/17）。按指针读会把签名 `"RSD PTR "` 读成地址 `0x2052_5450_2044_5352`（非规范 → #GP）。现在按内联副本解析，两标签并存时优先 tag 15（v2，带 XSDT）且与次序无关，v1/v2 各按自身面校验和校验，v2 校验和坏则回落 v1（[acpi.rs](../../src/kernel/privileged/arch/x86_64/acpi.rs#L210)）。前提是 MB2 信息块指针真接线到 ACPI 发现面（[multiboot_info_ptr()](../../src/kernel/privileged/boot/mod.rs#L325)）——它曾硬编码 0，后果是 UEFI 下固件表全不可见、AP 枚举为零即单核。

### 原生 UEFI（EFI stub + UKI）与旧 UEFI 腿

原生 UEFI 路径按 UB 决策 A（EFI stub + UKI 直接启动）实现，双架构共用同一套文件与磁盘布局；旧引导路径按用户裁定长期保留兼容：x86_64 为 BIOS(SeaBIOS)+GRUB2 Multiboot2 与 OVMF+GRUB2，aarch64（无传统 BIOS）为 QEMU `-kernel` 与 U-Boot extlinux。

| 构建命令 | 产物 | 说明 |
|---|---|---|
| `make ARCH=<arch> uki` | `other/build/<arch>/edgine.efi` | PE32+ UKI：骨架为 `edgine-stub.efi`，追加只读初始化 section `.linux`（内核）、`.initrd`（initramfs cpio）、`.cmdline`（命令行）；aarch64 另带 `.dtb` 与 `.dtbmeta` |
| `make ARCH=<arch> esp` | `other/build/<arch>/esp/` | ESP 树：`EFI/BOOT/BOOTX64.EFI` 或 `BOOTAA64.EFI`、`EFI/Linux/edgine.efi`、`loader/entries/edgine.conf` |
| `make ARCH=<arch> uefi-disk` | `other/build/<arch>/edgine-uefi.img` + `.manifest.json` | 64 MiB GPT + ESP 磁盘镜像，写入上述 UKI 与 BLS 条目；[make_uefi_disk.py](../../scripts/make_uefi_disk.py) 直接写出 MBR/GPT/FAT32 结构，不依赖 `mkfs.vfat` 或 root 挂载；并导出共享 `boot_manifest`（磁盘/ESP 文件清单与 `/boot/efi` 目标映射），供 UB-5 安装器接线 |

构建链路由 [make_uki.py](../../scripts/make_uki.py) 手工追加 PE32+ section（修正 `NumberOfSections`/`SizeOfImage`/`SizeOfHeaders` 与既有 section 的 `PointerToRawData`），[make_uefi_dtb.py](../../scripts/make_uefi_dtb.py) 生成 aarch64 最小 QEMU virt FDT v17 模板及 8 字节 `.dtbmeta`（`linux,initrd-start`/`linux,initrd-end` 属性值偏移，小端 u32 对）。

- **x86_64 stub**（[src/boot/uefi/x86_64.rs](../../src/boot/uefi/x86_64.rs)）：读取映像内 `.linux/.initrd/.cmdline`，校验 ELF64 `e_machine=62` 与物理基址 `0x100000`，按 `PT_LOAD` 复制到固定内核页；构造标准 Multiboot2 信息块（tag 1 cmdline、tag 3 module、tag 6 合并后的内存图 ≤256 项、tag 14/15 ACPI RSDP 内联副本、tag 0 结束），经 `cli` + MapKey 重试调用 `ExitBootServices`，把 32 位降环跳板放到固定低地址 `0x80000`、回填 ELF `e_entry`（真实入口 `0x101000`），进入既有 `_start`。
- **aarch64 stub**（[src/boot/uefi/aarch64.rs](../../src/boot/uefi/aarch64.rs)）：校验 ELF64 `e_machine=183` 与基址 `0x40080000`，固定分配内核页并用 `PT_LOAD` 复制；在 `[0x40000000,0x80000000)` DRAM 窗口内为 initrd/DTB 分配任意页；按 `.dtbmeta` 偏移以大端 u64 回填 DTB `/chosen` 的 initrd 区间；`ExitBootServices` 后清理 data cache（`dc civac`）、`ic iallu; dsb ish; isb` 并清 `SCTLR_EL1` 的 M/C/I 位，以 `x0=dtb` 跳 ELF `e_entry=0x40080040`。
- **BootInfo 收敛边界**：首版 stub 不直接在 UEFI 侧构造新 `BootInfo`，而是作为入口适配层产出内核既有入口契约——x86_64 交 MB2 信息块，aarch64 交 `x0` DTB——内核仍经既有解析路径收敛到统一的 `privileged::boot::BootInfo`。直接以 UEFI 系统表注入 BootInfo 留待后续收敛。

**双架构原生门禁**：[uefi_native_test.sh](../../scripts/uefi_native_test.sh) 以 `--probe` 发现 OVMF/AAVMF（pflash CODE 只读 + 每轮私有 VARS），构建 `SELFTEST_PAYLOAD=1 KERNEL_FEATURES=kernel_selftest uefi-disk`，用 `-nic none` 从 GPT/ESP 镜像直接启动，判据覆盖：

- x86_64：stub 横幅、`Multiboot: magic=0x36D76289 info=0x81000`、`RSDP found via Multiboot2`、firmware 保留区 ≥10、内存 ≥400 MB、`[SMP] online CPUs: 2`、`Entering Ring 3 (init from /opt/edgine-test/bin/init-test`、`[KPTI] EL0 kernel high-half access denied`、`[SCHED] SNAP END cpus=2 ... conserve=ok`；
- aarch64：stub 横幅、`entry=0000000040080040`、`Boot info: mem=512 MB`、`[SMP] online CPUs: 2`、`Entering EL0 (init from /opt/edgine-test/bin/init-test`、KPTI 拒绝、`[COW] PASS`、`[WASM] PASS: exec+run`、`[SCHED] SNAP END cpus=2 ... conserve=ok`；
- 公共负判据：无 `[UEFI] FAIL:`、内核 panic / triple fault、`conserve=BAD`。固件缺失在 [ci/audit.sh](../../ci/audit.sh) 步骤 4 走 `skip_leg "uefi_native"` 三态。

旧 **GRUB2 Multiboot2 ISO + OVMF** 腿（[uefi_boot_test.sh](../../scripts/uefi_boot_test.sh)）继续保留：它覆盖 UEFI 固件下 GRUB2 交 MB2/ACPI/内存图与用户态可达面的回归（含 firmware 声明/登记两侧对账、`[THREAD]` 硬断言等）；两者分工不同：旧腿长期保留作 GRUB 兼容路径回归（覆盖 BIOS 与 UEFI 固件），原生腿证不依赖 GRUB 的 UKI/ESP 启动链。旧腿已接 `ci/audit.sh` full 步骤 4，OVMF 缺失同样走 `skip_leg` 三态。

已知边界：

- **aarch64 DTB `/reserved-memory` 尚未纳入早期预留**——[dtb.rs](../../src/kernel/privileged/dtb.rs) 不解析该节点，当前只预留 DTB blob 自身。真机若把固件保留区放在 DRAM 内，该区仍可能被 buddy 当空闲页分配出去。
- **aarch64 UKI 的 DTB 为构建期模板**——当前 `.dtb` 由 [make_uefi_dtb.py](../../scripts/make_uefi_dtb.py) 生成的最小 QEMU virt 设备树（memory/chosen/cpus/psci/PL011/GICv3/PL031），`UKI_CMDLINE` 在构建期写入 `/chosen/bootargs`；运行时 `.cmdline` section 尚未动态回填真机平台 DTB。真机部署需改为由固件/平台提供 DTB 或建立板级模板策略。
- **aarch64 双场景真机通用化尚在计划中**——嵌入式 UEFI 板（外部板级 DTB + 动态 FDT 回填）与 ARM 服务器（UEFI + ACPI RSDP）不能由 QEMU virt 模板覆盖；`/reserved-memory`、动态 DRAM 窗口/装载地址、非 PL011 串口等缺口见 [aarch64-firmware-boot.md](../plan/aarch64-firmware-boot.md)。
- **Secure Boot、签名、密钥管理与 TPM 度量**不在首版范围；当前固件测试基线为 Secure Boot 关闭。
- **安装器 v2 写 ESP 与 FHS `/boot` 映射**：独立安装器已从旧 `wizard` 推倒重写为 `src/user/install/src/{flow,manifest,boot,disk,fsutil,console,crc32,error}.rs` 的分阶段流程：解析 `/payload/manifest` 的文件大小与 CRC-32 预检 → 选择目标盘 → GPT 分区/FAT32 ESP/EGFS 格式化 → 挂载 `/mnt` 按清单部署目标根 → 写 `/etc/hostname`、`/etc/fstab`、`/etc/os-release`、`/etc/edgine/install.conf` 与 `/var/lib/edgine/{installing,install.complete}` 状态标记 → `sys::boot_install` 写目标引导 → 重启（支持 `edgine.install=auto`、`edgine.install.disk=N`、`edgine.install.no-reboot=1`）。目标根按 FHS 3.0 建立 36 个目录并部署 `/boot/kernel.bin`、`/bin/{init,eash,fbterm,httpsrv,wasmrun}` 六个载荷文件；fstab 的 `/boot/efi` 行使用 `LABEL=EDGINE_ESP`，与安装器实际写入的 FAT32 卷标一致。`disk_partition`/`fat_format`/`disk_format`/`boot_install` 已接到真实块设备写入：GPT 固定 ESP 2048..75775（36 MiB，满足 FAT32 65525 簇下限）、EGFS 自 75776 起，`boot_install` 在 GPT 盘上从安装介质 `/boot/esp` 读取 UKI/BLS 重写 FAT32 ESP（无 GPT 的 x86_64 旧盘仍保留 privileged BIOS/MBR 路径，但当前安装器流程总是先写 GPT/ESP；aarch64 无该旧路径，返回 `ENOSYS`）；`make install-media` 生成带 `/boot/kernel.bin` 与 `/boot/esp` 的安装介质 initramfs。`make uefi-disk` 继续产出标准 GPT/ESP 镜像与共享 `boot_manifest`。安装器 v2 已在 x86_64 与 aarch64 QEMU 自动安装流程中验证目标盘二次启动；旧 BIOS + GRUB2 Multiboot2 ISO 回归路径继续由 `scripts/qemu_boot_test.sh` 覆盖。
- **旧路径长期保留兼容（用户裁定）**：x86_64 保留 BIOS(SeaBIOS)+GRUB2 Multiboot2、OVMF+GRUB2 旧 UEFI 路径；aarch64 保留 QEMU `-kernel` 与 U-Boot extlinux 旧路径；不因原生 UEFI 落地而退役，以覆盖老旧测试机与无 UEFI 固件环境。

## aarch64 SoC 契约与边界

### 引导入口与异常级

镜像文件偏移 0 处是 **arm64 Linux Image 头**（64 字节），由 [start.S](../../src/kernel/privileged/boot/aarch64/start.S) 的 `.image_header` 段定义、[aarch64.ld](../../src/kernel/privileged/link/aarch64.ld) 固定其位置。头的关键字段：文件偏移 56 处为幻数 `ARM\x64`（`0x644d5241`），`code0` 为 `b _start`，`text_offset = 0x80000`，`image_size` 由链接期符号 `_image_size` 填充。

因此：

- 装载地址 = `0x40000000` + `text_offset` `0x80000` = **`0x40080000`**。这里的 `0x40000000` 是内核假定的 DRAM 窗口起点，不要求目标板 DRAM 物理基址与之一致；但装载器必须把镜像放到 `0x40080000`，否则与链接地址不符（见下文"装载地址"）；
- 真实入口 `_start` 位于 **`0x40080040`**（Image 头之后 64 字节）。

`_start` 的**第一条指令**就把 **`x0`**（引导程序传入的设备树物理地址）存入低半区符号 `_fdt_addr`——这是 arm64 引导约定，U-Boot `booti` 与 QEMU `-kernel` 均经 `x0` 传递 DTB。

[start.S](../../src/kernel/privileged/boot/aarch64/start.S) 支持从 **EL3 / EL2 / EL1 任一异常级**进入：读 `CurrentEL` 后逐级下降（EL3 配 `SCR_EL3` → EL2 配 `HCR_EL2` → EL1），最终在 **EL1h** 建立引导页表（L0→L1→L2，覆盖低 2 GB：Device 低 1 GB + DRAM 1 GB），开启 MMU 后跳到高半区内核 VMA 的 `entry()`。这使内核既能跑在 QEMU（复位于 EL1）上，也能跑在常见从 EL2 或 EL3 入场的 SoC 上。

### 设备树探测

[dtb.rs](../../src/kernel/privileged/dtb.rs) 是**最小** FDT 解析器（遵循 Devicetree Spec v0.4，FDT 版本 17），启动期只提取四类硬件资源：

| 资源 | 设备树匹配 | 用途 |
|---|---|---|
| 物理内存 | `/memory` 的 `reg` | 记录 `memory_base` / `memory_size`（**仅记录**，不改动页表） |
| 串口 | `arm,pl011` | 覆盖 PL011 基址（`uart::set_base`） |
| 中断控制器 | `arm,gic-v3` | 覆盖 GICD / GICR 基址（`gic::set_bases`） |
| 线性帧缓冲 | `/chosen` 直接子节点且 `compatible` 含 `simple-framebuffer` | 发布给 `display_init`，由内核只读消费 |

`simple-framebuffer` 节点必需 `reg` / `width` / `height` / `stride` / `format`；解析器要求 `stride >= width * bytes_per_pixel` 且 `reg` 覆盖 `stride * height`，任一不满足即丢弃该节点（fail-closed）。支持 `r5g6b5`、`a8b8g8r8`、`x8b8g8r8`、`x8r8g8b8`、`a8r8g8b8`、`r8g8b8`、`b8g8r8`；U-Boot 的 `video` / `simple-framebuffer` 交接与 Linux `simpledrm` 是同一模型。注意：只有 `/chosen` 的**直接**子节点才算候选，`/soc/framebuffer@...` 不会被误采。

注意：只有 `/chosen` 的**直接**子节点才算候选，`/soc/framebuffer@...` 不会被误采。

帧缓冲若落在 DRAM 窗口内，TTBR1 的 1 GiB Normal block 已经覆盖它；[mm/mod.rs](../../src/kernel/privileged/mm/mod.rs) 的 `map_framebuffer()` 在 aarch64 上只返回既有别名，**不**再调用 `map_huge_page()`。后者会把 1 GiB block 当成"非表"覆盖成空 L2 表，令整段直射区瞬时失效——这是运行期验证抓到的挂死点，不能回退成二次映射。

应用条件（在 [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs) 的 `apply_fdt_overrides()` 中）：

- **DTB 物理地址**必须落在 DRAM 窗口 `[0x4000_0000, 0x8000_0000)`，且整棵树不越出该窗口，否则探测直接放弃；
- **UART / GIC 基址**必须 `< 0x4000_0000`（即落在 Device 窗口）才会被采纳，越界基址被忽略、沿用默认值。

任一条不满足（无 DTB、地址越界、解析失败、头部非法）都返回 `None`，内核**沿用内置的 QEMU virt 默认基址**（PL011 `0x0900_0000`、GICD `0x0800_0000`、GICR `0x080A_0000`），保证 QEMU 零回归。

> **探测日志的可见性差异**：`apply_fdt_overrides()` 返回 `Some` 时，启动日志经 `klog_ffi!` 输出；但此时 klog 尚未初始化，该行被**丢弃、不显示**。返回 `None` 时，走 `uart::puts`，会**显示** `[BOOT] DTB unavailable, using built-in QEMU virt defaults`。因此判断"DTB 是否被采纳"要看**是否缺失** `DTB unavailable` 那一行——不出现 `unavailable`，即说明 DTB 探测成功且已应用。

### 内存映射硬编码窗口

引导页表（[mmu.rs](../../src/kernel/privileged/arch/aarch64/mmu.rs) 与 [start.S](../../src/kernel/privileged/boot/aarch64/start.S) 4.3 节一致）在启动期只映射两个窗口：

| 窗口 | 虚拟 / 物理地址范围 | 属性 |
|---|---|---|
| Device | `[0x0000_0000, 0x4000_0000)` | Device-nGnRnE，2 MiB 块粒度 |
| DRAM | `[0x4000_0000, 0x8000_0000)` | Normal-WBWA，1 GB 块 |

高半区别名满足 `VA = PA + 0xFFFF_0000_0000_0000`，其 `VA[47:39]` 恒为 0，故 `TTBR0_EL1`（低半区恒等映射）与 `TTBR1_EL1`（高半区内核）**共用同一张 L0 表**，运行时同一物理页两种视角可达。

> **硬编码地址口径**：宽口径 = `privileged/arch/aarch64` 下所有 ≥6 位十六进制字面量（含注释、测试与 MMIO 基址），2026-12-09 实测 **36 个不同值**（报告快照 34，宽口径）；窄口径 = 仅运行期 MMIO 基址 / 页表基址常量，历史材料记为 19 项，本轮未单独重算。引用时须写明“宽 / 窄”，不得把两个读数混为同一指标。

由此得到的移植约束：**内核装载与运行必须落在 DRAM 窗口内**，**所有外设（UART / GIC）必须落在 Device 窗口内**。超出这两个窗口的设备或内存，在当前引导页表下不可访问。这两个窗口按 QEMU virt 布局选定；真实 SoC 的 UART / GIC 通常位于 `0xF000_0000` 以上，直接落在窗口之外，需扩表（见下节瑞芯微可行性核查）。

## aarch64 移植边界

以下为当前实现**明确不支持**的场景，移植到不满足条件的 SoC 需要改动源码，不是配置项：

| 限制 | 说明 | 相关源码 |
|---|---|---|
| 仅 GICv3 | 中断控制器必须是 `arm,gic-v3`；GICv2 无支持路径 | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs) |
| 仅 PL011 UART | 串口必须是 `arm,pl011`（ARM PrimeCell）；其他 IP（如 8250 / `snps,dw-apb-uart`）需另写驱动 | [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs) |
| DRAM 基址固定 `0x40000000` | 装载地址 `0x40080000` 是 `text_offset` 与 DRAM 基址的组合产物；基址不同需改链接脚本、引导页表与装载地址 | [aarch64.ld](../../src/kernel/privileged/link/aarch64.ld) |
| DRAM 窗口上限 512 MiB | 引导页表只映射 `[0x4000_0000, 0x8000_0000)`，更大内存需扩表 | [mmu.rs](../../src/kernel/privileged/arch/aarch64/mmu.rs) |
| 多核依赖 PSCI 与 EL1 入场 | QEMU SMP 已通（PSCI `CPU_ON` 逐核上线）；真机与 RT-002 偶发挂起未关闭；AP 入口只接受 EL1，若固件把 AP 投递到 EL2 则会被判为非法异常级而放弃该核 | [smp_init.rs](../../src/kernel/privileged/arch/aarch64/smp_init.rs) / [start.S](../../src/kernel/privileged/boot/aarch64/start.S) |
| 需具备 distro boot 能力的 U-Boot | 介质依赖 `sysboot` / `booti`；无 U-Boot 的裸板需自备装载器并保证经 `x0` 传入合规 DTB | [make_boot_medium.sh](../../scripts/make_boot_medium.sh) |

x86_64 侧无 DTB 契约，由 GRUB2 经 multiboot2 装载，真机仅需目标机支持 BIOS/UEFI 从 USB 或光驱引导。

## 瑞芯微卡片电脑可行性核查（RK3566 / RK3568 / RK3588）

本节回答一个具体问题：能否把当前 aarch64 镜像直接烧到瑞芯微卡片电脑（鲁班猫一类，RK3566 / RK3568 / RK3588）上真机启动。核查只读源码与设备树事实，不改代码；所有判定都给出可追溯的源码位置或外部设备树证据。

### 结论

**需移植（中等规模）**，既不是"能直接跑"，也不是"不可行"。三条必须先解的硬阻塞依次是：

1. **控制台串口**：内核只有 PL011 驱动，而瑞芯微三款 SoC 的调试串口都是 `snps,dw-apb-uart`（16550 兼容、32 位寄存器步长）；内置基址 `0x0900_0000` 在真机是未映射地址，第一批 `[BOOT]` 输出就会失败。
2. **地址空间窗口**：引导页表只映射低 1 GiB Device + `[0x4000_0000, 0x8000_0000)` DRAM，而瑞芯微 UART / GIC 位于 `0xF...`（4 GiB 附近）；同时 [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L186-L194) 会主动丢弃 ≥ `0x4000_0000` 的 UART / GIC 基址。
3. **装载与 DTB 落位**：链接地址固定 `0x40080000`，而瑞芯微 DRAM 自 `0x0` 起、低 2 MiB 被 loader/ATF 占用；镜像必须被显式放到 `0x40080000`，且 DTB 必须落在内核认可的 DRAM 窗口 `[0x4000_0000, 0x8000_0000)` 内，否则 [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L158-L170) 直接放弃探测。

中断控制器**不是**阻塞点：RK3566 / RK3568 / RK3588 的主线 Linux 设备树均声明 `arm,gic-v3`（GICv3，带 Redistributor 与 `ICC_*` 系统寄存器），与内核现有实现同代。任务前提里"瑞芯微 RK356x/RK3588 使用 GIC-400（GICv2）"的说法不成立——这是本节核查中唯一需要纠正的前提性事实。

### 逐项判定

| # | 项目 | 现状 | 真机要求 | 差距等级 | 证据 |
|---|---|---|---|---|---|
| 1 | 串口驱动 | 仅 PL011（`arm,pl011`）；基址默认 `0x0900_0000`；波特率除数写死 `IBRD=13, FBRD=0`（按 24 MHz 算） | 瑞芯微为 `snps,dw-apb-uart`（16550 兼容，寄存器 4 字节步长，`reg-shift=2`），实例基址如 RK3568 UART0 `0xfdd5_0000`、RK3588 调试口 UART2 `0xfeb5_0000`；UARTCLK 由板级时钟树决定 | **硬阻塞** | [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs#L1-L5) / [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs#L15-L16) / [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs#L97-L99)；DTB 仅识别 `arm,pl011`：[dtb.rs](../../src/kernel/privileged/dtb.rs#L412) |
| 2 | GIC 版本 | 完整 GICv3：GICD + GICR（RD/SGI frame，128 KiB 步长）、`GICR_TYPER` 亲和匹配、`ICC_*` 系统寄存器 | 三款 SoC 均为 GICv3：RK356x GICD `0xfd40_0000` / GICR `0xfd46_0000`（`0x80000`，4 帧）；RK3588 GICD `0xfe60_0000` / GICR `0xfe68_0000`（`0x100000`，8 帧） | **小**（架构匹配，仅基址与安全态配置） | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L25-L29) / [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L174-L184) / [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L373-L389)；DTB 仅识别 `arm,gic-v3`：[dtb.rs](../../src/kernel/privileged/dtb.rs#L419)；外部证据为主线 Linux DTS |
| 3 | 中断 / 定时器 | ARM Generic Timer，用 `CNTPCT_EL0` / `CNTFRQ_EL0` / `CNTP_TVAL_EL0` / `CNTP_CTL_EL0`；运行时读频率，仅在 `CNTFRQ=0` 时回退 62.5 MHz；定时器 PPI 固定 30 | 真机同样用 NS-EL1 物理定时器，INTID 30 是 GICv3 架构定义；Linux 设备树写作 `ppi 14`，经 GICv3 irq domain 的 +16 偏移即 30。`CNTFRQ` 由固件设置（常见 24 MHz） | **无** | [timer.rs](../../src/kernel/privileged/arch/aarch64/timer.rs#L14-L21) / [timer.rs](../../src/kernel/privileged/arch/aarch64/timer.rs#L100-L118) / [gic_logic.rs](../../src/kernel/privileged/arch/gic_logic.rs#L61) / [exception.rs](../../src/kernel/privileged/arch/aarch64/exception.rs#L756) |
| 4 | 引导链 | 文件偏移 0 为 arm64 Linux Image 头（`ARM\x64`、`text_offset=0x80000`、`flags=0`、`code0=b _start`）；`x0` 传 DTB；U-Boot `booti` 兼容；aarch64 无 UEFI / multiboot 路径 | 瑞芯微 U-Boot 走 `booti`；但 DRAM 自 `0x0` 起，`kernel_addr_r` 默认值不保证等于 `0x40080000`；DTB 经 `x0` 传入且必须落在内核窗口内 | **中** | [start.S](../../src/kernel/privileged/boot/aarch64/start.S#L22-L35) / [start.S](../../src/kernel/privileged/boot/aarch64/start.S#L40-L45) / [make_boot_medium.sh](../../scripts/make_boot_medium.sh#L57-L58) / [make_boot_medium.sh](../../scripts/make_boot_medium.sh#L207-L208) |
| 5 | 平台假设 | 低 1 GiB 全 Device、`0x4000_0000-0x8000_0000` 为 DRAM；PMM `RAM_BASE=0x4000_0000`；默认 512 MiB；DTB 与 UART/GIC 基址均受窗口过滤 | 外设位于 `0xF...`；DRAM 自 `0x0` 起；DTB 由 U-Boot 放在任意 DRAM 地址 | **硬阻塞** | [mmu.rs](../../src/kernel/privileged/arch/aarch64/mmu.rs#L111-L120) / [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L17-L21) / [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L158-L170) / [pmm.rs](../../src/kernel/privileged/mm/pmm.rs#L53-L59) / [boot/mod.rs](../../src/kernel/privileged/boot/mod.rs#L390-L392) |
| 6 | PSCI | conduit 从设备树 `/psci` 的 `method` 读取，缺失时回退 SMC；`CPU_ON` 用 SMC64 函数 ID | 瑞芯微三款均为 `method="smc"`（ATF 驻 EL3） | **无**（前提是 DTB 能被解析，见第 5 项） | [psci.rs](../../src/kernel/privileged/arch/aarch64/psci.rs#L20-L27) / [psci.rs](../../src/kernel/privileged/arch/aarch64/psci.rs#L37-L66) / [dtb.rs](../../src/kernel/privileged/dtb.rs#L362-L365) |
| 7 | 多核上限与亲和 | `MAX_CPUS=1024`；DTB 侧 `CPU_MPIDR_MAX=8`；拓扑取自 `/cpus/cpu@N/reg` 首个条目；`affinity_pack` 打包 Aff3..Aff0 四级亲和；Redistributor 按 `GICR_TYPER` 亲和匹配而非线性索引；PSCI `CPU_ON` 用原始 MPIDR；AP 入口只接受 EL1 | RK3588 为 8 核、跨 3 个 cluster（4×A55 + 2+2 A76），MPIDR 亲和值跨簇；RK356x 为 4 核 | **小**（8 核恰好覆盖，无余量；跨簇理论可行，需实测） | [capacity.rs](../../src/kernel/privileged/config/capacity.rs#L20) / [dtb.rs](../../src/kernel/privileged/dtb.rs#L65) / [dtb.rs](../../src/kernel/privileged/dtb.rs#L384) / [mod.rs](../../src/kernel/privileged/arch/aarch64/mod.rs#L48-L54) / [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L174-L184) / [smp_init.rs](../../src/kernel/privileged/arch/aarch64/smp_init.rs#L199) / [start.S](../../src/kernel/privileged/boot/aarch64/start.S#L250-L255) |
| 8 | 既有真机痕迹 | 仓库内无任何 `.dts` / `.dtsi` / `.dtb`，无板级配置、无"真机"计划条目；与真机相关的仅有 Image 头、`booti` 介质脚本与本篇文档 | — | —（检索结论） | `Glob **/*.{dts,dtsi,dtb}` 无命中；`docs/` 检索 `RK3566|RK3568|RK3588|rockchip|瑞芯微|鲁班猫|real hardware` 无命中 |

### 绑定 QEMU virt 的硬编码清单

下表把"只在 QEMU virt 成立"的地址与常量按文件行号列出。移植时每一项都要重新审视；标"默认值"的项可被设备树覆盖，但覆盖目前受窗口过滤限制。

| 常量 / 地址 | 值 | 位置 | 说明 |
|---|---|---|---|
| PL011 基址默认值 | `0x0900_0000` | [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs#L16) | 可被 DTB 覆盖；只认 `arm,pl011` |
| PL011 波特率除数 | `IBRD=13` / `FBRD=0` | [uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs#L97-L99) | 隐含 UARTCLK=24 MHz |
| GICD 基址默认值 | `0x0800_0000` | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L25) | 可被 DTB 覆盖；只认 `arm,gic-v3` |
| GICR 基址默认值 | `0x080A_0000` | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L27) | 高半区别名为 `0xFFFF_0000_080A_0000` |
| GICR SGI frame | RD + `0x1_0000` | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L32-L49) | 与 GICv3 规范一致，真机同样成立 |
| Redistributor 步长 | `0x2_0000`（128 KiB） | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L38) | 与 RK356x（4 帧）/ RK3588（8 帧）吻合 |
| SPI 路由目标 | `GICD_IROUTER=0`（固定 CPU0） | [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L691-L695) | QEMU 双核下可行的简化；真机需确认亲和值 0 对应 BSP |
| Device 窗口 | `[0x0, 0x4000_0000)`，2 MiB 块，Device-nGnRnE | [mmu.rs](../../src/kernel/privileged/arch/aarch64/mmu.rs#L111-L120) / [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L17) | 瑞芯微外设在 `0xF...`，当前不可达 |
| DRAM 窗口 | `[0x4000_0000, 0x8000_0000)`，1 GiB 块，Normal-WBWA | [mmu.rs](../../src/kernel/privileged/arch/aarch64/mmu.rs#L120) / [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L19-L21) | 仅映射 1 GiB；多出的 DRAM 不可用 |
| DTB 落位约束 | 必须在 `[0x4000_0000, 0x8000_0000)` 内 | [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L158-L170) | 瑞芯微 U-Boot 默认 `fdtcontroladdr` 未必落在该区间 |
| UART / GIC 基址过滤 | 必须 `< 0x4000_0000` | [entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L186-L194) | 瑞芯微基址全部被丢弃，回退 QEMU 默认值 |
| 链接 / 装载地址 | `0x40080000` | [aarch64.ld](../../src/kernel/privileged/link/aarch64.ld#L21) / [make_boot_medium.sh](../../scripts/make_boot_medium.sh#L57-L58) | 与 `text_offset=0x80000` + 假定 DRAM 基址 `0x40000000` 绑定 |
| initrd 装载地址 | `0x48000000` | [make_boot_medium.sh](../../scripts/make_boot_medium.sh#L59-L61) | DRAM 基址 + 128 MiB；要求板载 DRAM ≥ 256 MiB，瑞芯微 DRAM 自 `0x0` 起时该地址含义完全不同 |
| 物理内存基址 | `RAM_BASE=0x4000_0000` | [pmm.rs](../../src/kernel/privileged/mm/pmm.rs#L53-L59) | 瑞芯微 DRAM 自 `0x0` 起；该常量决定 PMM 覆盖哪一段 |
| 默认 RAM 大小 | 512 MiB（可用 `AARCH64_MEM_MB` 覆盖） | [boot/mod.rs](../../src/kernel/privileged/boot/mod.rs#L390-L392) | 与窗口上限一致 |
| 定时器频率回退 | `62_500_000` | [timer.rs](../../src/kernel/privileged/arch/aarch64/timer.rs#L9) | 仅 `CNTFRQ=0` 时生效 |
| 定时器 PPI | 30 | [gic_logic.rs](../../src/kernel/privileged/arch/gic_logic.rs#L61) / [exception.rs](../../src/kernel/privileged/arch/aarch64/exception.rs#L756) | GICv3 架构值，真机成立 |
| DTB CPU 上限 | `CPU_MPIDR_MAX=8` | [dtb.rs](../../src/kernel/privileged/dtb.rs#L65) | RK3588 恰好 8 核，无余量 |
| QEMU 启动参数 | `-M virt,gic-version=3 -cpu max -m 512 -smp 2` | [qemu_boot_test.sh](../../scripts/qemu_boot_test.sh#L520) | 当前验证面的全部平台假设来源 |

### 移植工作量估算

按"能真机启动并看到完整里程碑日志"这一目标估算，量级为人日，不含购板、烧录和往返调试的等待时间。

| 组别 | 工作内容 | 量级 | 依据 | 是否必须先做 |
|---|---|---|---|---|
| 驱动 | 新增 `snps,dw-apb-uart`（16550 兼容）控制台驱动：THR/IER/FCR/LCR/MCR/LSR 偏移（4 字节步长）、波特率按实际 UARTCLK 计算、与现有 `uart::puts` 接口对齐 | 2–4 人日 | 现有驱动寄存器布局是 PL011（[uart.rs](../../src/kernel/privileged/arch/aarch64/uart.rs#L41-L48)），与 dw-apb 完全不兼容；无串口即无任何可观测性 | **是**（第一优先） |
| 平台适配 | 扩引导页表覆盖 `0xF...` MMIO（如 L1[3] 1 GiB Device 块或二级表）；放宽 `apply_fdt_overrides` 的 UART/GIC 基址过滤；放宽或迁移 DTB 落位约束；核对 `RAM_BASE` / 默认内存大小与板载 DRAM 实际区间 | 3–5 人日 | [mmu.rs](../../src/kernel/privileged/arch/aarch64/mmu.rs#L94-L120) 只建 L1[0]/L1[1]；[entry.rs](../../src/kernel/privileged/boot/aarch64/entry.rs#L186-L194) 主动过滤；[pmm.rs](../../src/kernel/privileged/mm/pmm.rs#L59) 假定 RAM 基址 | **是**（第二优先） |
| 引导 | 固定装载地址到 `0x40080000`（覆盖 U-Boot `kernel_addr_r` 或显式 `booti 0x40080000`）；为 initrd 另选一个不与 Image / BSS / U-Boot 自搬迁区冲突的装载地址；控制 `fdtcontroladdr` / DTB 放置；准备板级启动介质 | 1–2 人日 | Image 头与链接地址已兼容 `booti`（[start.S](../../src/kernel/privileged/boot/aarch64/start.S#L22-L35)），剩余是装载地址、initrd 地址与 DTB 地址的工程约束 | 是（可与平台适配并行） |
| 中断 / GIC 验证 | 补写 `ICC_SRE_EL1.SRE`（当前未写，见 [gic.rs](../../src/kernel/privileged/arch/aarch64/gic.rs#L373-L389)）；确认 GICD_CTLR 的 `DS` / 安全态配置允许 NS 写 `ARE_NS` 与 Group1；验证多簇 GICR 扫描与 PPI 30 | 1–2 人日 | 架构已匹配，但真机安全态与 QEMU 不同，属"能跑起来之后"的调试项 | 否（但失败会阻断中断与定时器） |
| 多核 / PSCI 验证 | 8 核逐核上线、AP 实际入场 EL 检查、跨簇 SGI/重调度 | 1–2 人日 | [smp_init.rs](../../src/kernel/privileged/arch/aarch64/smp_init.rs#L164-L218) 与 [start.S](../../src/kernel/privileged/boot/aarch64/start.S#L250-L255) 的 EL1-only 约束需要实测确认 | 否（单核可先跑通） |

合计约 **8–15 人日**。必须先做的是"串口驱动"与"MMU/DTB 窗口"两组：前者恢复可观测性，后者决定任何 `0xF...` 外设能否被访问；其余可在单核最小启动成功后再推进。

### 替代方案对比

目标若是"低成本拿到 aarch64 真机时序证据"，四个选项的前置改造量差异很大：

| 选项 | 串口 | GIC | 其他前置改造 | 总成本排序 |
|---|---|---|---|---|
| (a) 瑞芯微卡片电脑（RK3566/68/88） | 需新增 dw-apb-uart 驱动（2–4 人日） | GICv3，**匹配**，仅基址与安全态验证 | 扩 MMU 窗口、放宽 DTB 过滤、装载地址覆盖（5–8 人日） | 第 2（真机方案中最低） |
| (b) 树莓派 5（BCM2712） | PL011，**匹配**（需扩窗映射 `0x7d...`） | **GIC-400（GICv2）**，与现有仅 GICv3 的实现硬不匹配，需新写 GICv2 分发/CPU 接口路径 | VideoCore 固件启动链、扩窗、装载地址（合计更高） | 第 4（最高） |
| (c) 云 arm64 裸金属 | 通常经 BMC / serial-over-IP，无需改驱动 | 可能为 GICv3（需按实例确认） | 需新增 UEFI 引导链（EFI stub / 装载器）；无本项目 Image 头直载路径 | 第 3 |
| (d) 放弃真机，只做 TCG | 无 | 无 | 无 | 第 1（零改造，但拿不到真机时序证据） |

排序（改造量由低到高）：**(d) < (a) < (c) < (b)**。若必须拿真机时序且只买一块板，(a) 是唯一"中断控制器代际匹配"的选择；树莓派 5 的 GICv2 会引入一个全新中断控制器驱动，成本高于瑞芯微整条移植链。

### 不确定项（需实物或厂商文档确认）

以下结论无法仅凭仓库源码断定，必须在拿到板卡、原理图或 TRM 后确认：

- **调试串口实例与基址**：瑞芯微每款 SoC 有多个 UART，鲁班猫具体把哪一路引到 USB-C 桥、基址是 `0xfdd5_0000`（RK3568 UART0）还是 `0xfeb5_0000`（RK3588 UART2）一类，需板级 DTS / 原理图确认。
- **UARTCLK**：`24 MHz` 还是 `100 MHz` 决定波特率除数；瑞芯微 BSP U-Boot 常用 `1500000` 波特率，与内核默认 `115200-8N1` 不一致，需同时改驱动初始化参数。
- **GIC 安全态**：`ICC_SRE_EL1.SRE` 初值、`GICD_CTLR.DS`、ATF 是否把中断组交给 NS-EL1，决定 `ICC_*` 访问是否 UNDEF、能否写 `ARE_NS` 与 Group1。架构代际已确定是 GICv3，但这一层必须实测。
- **AP 实际入场 EL**：PSCI `CPU_ON` 由 EL1 发起时固件通常回到 EL1，但若固件把 AP 投递到 EL2，[start.S](../../src/kernel/privileged/boot/aarch64/start.S#L250-L255) 会放弃该核，表现为多核起不来。
- **DRAM 可用区间**：瑞芯微 DRAM 自 `0x0` 起且低 2 MiB 被 loader/ATF 占用；`[0x4000_0000, 0x8000_0000)` 是否全部为可用 DRAM、以及板载容量是否 ≥ 1 GiB，需实物确认（板载小于 1 GiB 时该窗口会越界）。
- **U-Boot 环境**：`kernel_addr_r` / `fdt_addr_r` / `fdtcontroladdr` 的默认值是否可覆盖、是否启用 distro boot、SD 与 SPI 启动优先级，需板级 U-Boot 环境确认。
- **RK3588 GIC IP 细节**：主线设备树给出 GICR 区域 `0x100000`（8 帧 × 128 KiB），与 8 核拓扑吻合；具体 IP 型号与 GICR 帧数仍建议用 TRM 复核。
- **USB-C 串口桥**：板载 USB-UART 桥的芯片型号与枚举方式（CH340 / CP210x / FTDI 等）需实物确认；这决定宿主机侧是否需要额外驱动。

## 手工 boot.scr（可选）

`extlinux/extlinux.conf` 是无外部工具依赖的主路径。若目标板 U-Boot 的 `bootcmd` 不走 distro boot 而期望 `boot.scr`，可用分区内已附带的 `/boot.cmd` 打包：

```bash
mkimage -A arm64 -O linux -T script -C none -n "Edgine" -d boot.cmd boot.scr
```

`boot.cmd` 内容（脚本生成）：

```
echo "Booting Edgine (aarch64) ..."
fatload mmc 0:1 ${AARCH64_LOAD_ADDR} Image
fatload mmc 0:1 ${AARCH64_INITRD_ADDR} initramfs.cpio
booti ${AARCH64_LOAD_ADDR} ${AARCH64_INITRD_ADDR} ${fdtcontroladdr}
```

`AARCH64_LOAD_ADDR` 默认 `0x40080000`（与 Image 头 `text_offset` 一致，可用 `--load-addr` 覆盖）；`AARCH64_INITRD_ADDR` 默认 `0x48000000`（DRAM 基址 + 128 MiB）。`booti` 第二参数为 initrd 地址——U-Boot 据此在 DTB `/chosen` 填 `linux,initrd-start/end`，与 extlinux `initrd` 行等效；写成 `-` 即不带载体，PID 1 无处可来。第三参数为 DTB 地址，此处用 U-Boot 控制设备树 `${fdtcontroladdr}`；若板子有专用 DTB，替换为对应地址或文件即可。该路径需要 `u-boot-tools`（提供 `mkimage`），属于可选增强，不影响主路径。

## 故障排查

| 症状 | 可能原因 | 排查方向 |
|---|---|---|
| 串口无任何输出 | 内核未执行到 UART；固件装载 / Image 头 / 异常级 / MMU 阶段失败 | 确认介质识别为 arm64 Image（`file` 报 `Linux kernel ARM64`）；确认 U-Boot `booti` 使用的装载地址与 `text_offset` 一致 |
| 串口乱码 | UARTCLK 与硬编码除数（假设 24 MHz）不符；或波特率 / 数据位不匹配 | 确认终端为 **115200-8N1**；核对板级 UARTCLK |
| 出现 `[BOOT] DTB unavailable ...` | DTB 未被采纳：`x0` 未传 DTB、DTB 地址越界、或解析失败 | 确认 U-Boot 传入控制设备树；确认 DTB 物理地址落在 `[0x4000_0000, 0x8000_0000)` |
| 卡在 `Initializing GICv3...` | 板非 GICv3，或 GIC 基址未被探测 / 越界 | 核对设备树 `interrupt-controller` 兼容串为 `arm,gic-v3`，基址在 Device 窗口内 |
| 启动到某里程碑后挂起 | 缺少该里程碑所需的设备 / 驱动路径 | 对照上文观察点定位到具体子系统 |
| 无 `initramfs from boot module` 行 | 引导器未交付载体：x86_64 GRUB 配置缺 `module2` 行；aarch64 extlinux 缺 `initrd` 行或 `booti` 第二参数写成 `-` | 核对介质内 `/boot/initramfs.cpio`（x86_64）或 `/initramfs.cpio`（aarch64）确实存在，再核对引导配置声明；aarch64 可在 U-Boot 侧确认 DTB `/chosen` 有 `linux,initrd-start/end` |
| 归档字节数对但解包条目数偏小 | 条目名前缀不统一或嵌套目录父链未补建 | 对照 [initramfs.rs](../../src/kernel/functions/fs/initramfs.rs) 的归一与 `ensure_parent_dirs`；用 `scripts/make_initramfs_cpio.py --self-test` 复核归档本身 |
| 载体在位但 init 起不来 / 归档内容被改写 | 交付区与内核固定堆窗共址（引导器自选落点恰在堆窗内） | 查启动日志是否有 `[PMM] Early relocate 'initrd': 0x… -> 0x…` 与 `initrd carrier ready: base=0x…`；两行都在即说明已搬移到互斥区，消费者读到的是搬移后地址 |
| x86_64 无引导 | USB 未按 UEFI/BIOS 模式引导，或 GRUB 未找到内核 | 在固件启动菜单选择正确模式；用 `file` 确认 ISO 为 bootable |

## 关联文档与源码

- [guide-dev.md](./guide-dev.md)：privileged / functions 代码归属与变更流程。
- [explain-framekernel.md](./explain-framekernel.md)：框内核架构与 6 条安全不变式（I1-I6）——真机路径同样受其约束。
- [make_boot_medium.sh](../../scripts/make_boot_medium.sh)：双架构引导介质制作脚本。
- [qemu_boot_test.sh](../../scripts/qemu_boot_test.sh)：QEMU 启动回归（真机验证的自动化对照）。
- [qemu_gfx_probe_test.sh](../../scripts/qemu_gfx_probe_test.sh)：GFX-5 双架构 DRM UAPI / 输入 / VT / owner-kill / panic 抢占 QEMU 验收腿。
- `src/kernel/privileged/link/aarch64.ld`：arm64 Image 头与低半区引导区 / 高半区内核区的链接契约。
- `src/kernel/privileged/boot/aarch64/start.S`：Image 头、DTB 捕获、异常级降级、引导页表。
- `src/kernel/privileged/boot/aarch64/entry.rs`：DTB 应用与硬件基址覆盖、启动里程碑输出。
- `src/kernel/privileged/dtb.rs`：最小 FDT 解析器（memory / uart / gicv3）。
- `src/kernel/privileged/arch/aarch64/`：PL011 UART、GICv3、MMU、定时器的框架层实现。
