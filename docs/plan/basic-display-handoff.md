# 基本显示交接：x86_64 与 aarch64

> 不引入 GPU 驱动，先让双架构消费引导器已经设好的线性帧缓冲；显示模式切换留在 GRUB / U-Boot / 固件侧。

## 工程计划: 基本显示交接

### 背景
- **现状缺口**
  - 描述：内核已有 `Framebuffer` / `GfxConsole`，但 x86_64 只搭了 MB2 tag 8 的消费者，GRUB 配置不保证产生该 tag；aarch64 只有串口，没有 `/chosen/simple-framebuffer` 路径。
  - 方案：先补引导交接，不写 GPU 驱动。
  - 状态：[X]
- **外部对标**
  - 描述：Linux `simpledrm` / `simple-framebuffer`、`efifb`、`vesafb`，FreeBSD `vt_efifb`，U-Boot 动态 DTB 注入，SerenityOS `graphics_subsystem_mode=limited`，以及本机 Asterinas 源码，都把"设模式"放在固件/引导器，内核只读线性帧缓冲描述。
  - 方案：沿用同一模型；x86_64 用 Multiboot2 tag 8，aarch64 用 DTB `/chosen/simple-framebuffer`。
  - 状态：[X]

### 目标
- **x86_64**
  - 描述：GRUB 在 BIOS 与 UEFI 两条腿都设图形模式并回传 tag 8；内核按真实 RGB 通道解析格式，不再硬编码红 16 / 绿 8 / 蓝 0。
  - 方案：GRUB 加 `all_video` / `gfxterm` / `gfxmode` / `gfxpayload=keep`；Multiboot2 头加 framebuffer request tag（type 5）；`infer_pixel_format()` 只接受字节对齐布局，未知布局 fail-closed。
  - 状态：[X]
- **aarch64**
  - 描述：从 DTB 读取 `/chosen/simple-framebuffer`，校验 `reg` / `width` / `height` / `stride` / `format`，发布给 `display_init`。
  - 方案：在 `dtb.rs` 增加 `SimpleFbFormat` / `SimpleFramebuffer`，解析后 `dtb::set_framebuffer()`；`display_init()` 统一走 `BootFb::from_dtb()`。
  - 状态：[X]
- **内存安全**
  - 描述：帧缓冲落在 DRAM 内时不能被 buddy 分配；落在直射区时不能重复拆分页表。
  - 方案：`boot_memory_init()` 对 MB2 / DTB 帧缓冲调用 `pmm_early_reserve("framebuffer")`；aarch64 `map_framebuffer()` 只返回已有 1 GiB 直射别名。
  - 状态：[X]

### 方案
- **x86_64 引导交接**
  - 描述：GRUB 2.12 在缺少 type 5 请求 tag 时不保证产生 tag 8；仅配 `gfxterm` 不够。
  - 方案：[boot.asm](../../src/kernel/privileged/boot/boot.asm) 的 Multiboot2 头加 type 5 framebuffer request tag（width/height/depth 全 0，不指定偏好），后接 4 字节对齐 padding。
  - 状态：[X]
- **PCI 回退**
  - 描述：没有 MB2 tag 时，允许对已知 Bochs/QEMU VGA 走 DISPI；真实 GPU 绝不能被当线性帧缓冲写入。
  - 方案：只接受 `0x1234:0x1111` / `0x80EE:0xBEEF`；BAR0 必须是 Memory32/64 且覆盖 DISPI 寄存器区；DISPI 未启用时由内核编程 `1024x768x32`（MMIO 失败回退 port I/O）；仍失败则 fail-closed。
  - 状态：[X]
- **aarch64 映射**
  - 描述：`map_huge_page()` 遇到 1 GiB block 会覆盖成空 L2 表，导致直射区瞬时失效。
  - 方案：aarch64 的 `map_framebuffer()` 不做二次映射，直接返回 `phys_to_virt()`；帧缓冲已在 `[0x4000_0000, 0x8000_0000)` 的 1 GiB Normal block 内。
  - 状态：[X]
- **图形控制台记录边界**
  - 描述：`klog_output_baremetal()` 原先只把日志正文 `msg` 喂给 `gfx_console_write()`，丢掉已组装的时间戳/级别/分类与行尾 `\n`，导致相邻日志首尾粘连，只能按 8px 字体列宽硬折行，看起来像"不会换行"。
  - 方案：改喂整行 `line`，与串口 sink 同口径；图形控制台现在逐条日志独立成行，超宽行仍按列宽软换行。
  - 状态：[X]
- **VT 延迟换行**
  - 描述：Linux VT 在右边界只置 `vc_need_wrap`，等下一个可打印字符才 `cr()+lf()`，避免整行刚好填满时因随后的 `\n` 多出一个空行；`GfxConsole` 原先立即换行，存在这个边界差异。
  - 方案：`GfxConsole` 增加 `need_wrap`，可打印字符到来时才折行；`\n`/`\r`/`\t`/`\b` 按 VT 语义消费 pending wrap，panic 模式保持不滚屏。
  - 状态：[X]
- **文档**
  - 描述：真机引导指南需要写清 x86 GRUB 视频配置、aarch64 DTB 节点格式与帧缓冲预留。
  - 方案：更新 [guide-hardware-boot.md](../explain/guide-hardware-boot.md)。
  - 状态：[X]

- **VGA 文本兜底控制台**
  - 描述：内核只有「串口 + 帧缓冲」两个输出面，`display_init` 拿不到可用帧缓冲时只往串口打一行 warn 就继续跑。真机无串口时，"内核崩了"与"显示关了"在屏幕上是同一个现象（全黑），无法二分——本仓真机试跑即栽在这里：GRUB 打印 `Welcome to GRUB` 后走完引导即黑屏，无从判断是崩溃还是显示驱动。
  - 方案：新增 [vga_text.rs](../../src/kernel/privileged/console/vga_text.rs)，直接写 `0xB8000` 的 80x25 文本显存（`phys_to_virt` 直射别名，与帧缓冲/GPU/显示控制器无关），支持换行/折行/滚动/`\t`/`\b` 与 panic 红底横幅；非 ASCII 逐 UTF-8 序列折叠为 `?`（CP437 无中文字形）。初始化为 `kernel_init` 第一条语句（早于 `klog_init`）；`klog` 的镜像路径改为 [console/mod.rs](../../src/kernel/privileged/console/mod.rs) 的 `mirror_line`，按「帧缓冲控制台 → 文本控制台」互斥派发，`gfx_console_init` 让文本控制台 `supersede`；panic 两条入口同样带文本兜底。
  - 状态：[X]
  - 详情：单测 8 例覆盖 ASCII 落格/换行/整行折行/滚动/`\t` 对齐/UTF-8 折叠/退格/panic 属性；QEMU 实测（`-vga cirrus`，PCI 探测不认该卡 → 无帧缓冲）屏上完整滚动出 ACPI/IOAPIC 日志，串口同步显示 `no usable framebuffer from MB2/DTB/PCI; display disabled` 与 `Entering Ring 3`。
- **纯文本诊断介质**
  - 描述：菜单里加一条"文本模式"条目做不到——GRUB 2.12 的 multiboot2 装载器不消费 `gfxpayload`，实测显式请求 `1024x768x32` 与 `text` 均沿用菜单已设的 `800x600x24`；而只要内核头部带 type 5，装载器就会主动设图形模式。
  - 方案：[Makefile](../../Makefile) 增 `iso-text` 目标，产 `other/build/x86_64/edgine-text.iso`：GRUB 全程 `terminal_output console`、不加载 `gfxterm`；内核副本由 [mb2_strip_fb_request.py](../../scripts/mb2_strip_fb_request.py) 把 20 字节的帧缓冲请求 tag 就地改写成同尺寸的信息请求 tag（`4/5/6`，装载器默认即提供），于是装载器不设图形模式、机器保持固件遗留的文本模式，内核落到 VGA 文本控制台。脚本对头部校验和零影响（校验和只覆盖前三个字），找不到 tag 或尺寸不符时 fail-closed 不产出。
  - 状态：[X]
  - 详情：QEMU BIOS 腿（`-vga cirrus`）导出 `0xB8000` 显存逐格解码，25 行滚动内容与串口日志一致；默认 ISO 腿回归不变（`800x600x24 @ 0xFD000000`，`GfxConsole initialized`，`Entering Ring 3`）。该介质只在 BIOS/VGA 文本模式出字，UEFI 上退化为无帧缓冲分支。
- **控制台接管时回放日志**
  - 描述：`GfxConsole` 建立之前的日志只进了串口与 klog 环形缓冲，屏上历史从接管那一刻才开始 —— 无串口机器上早段整段缺失（ARM 侧尤其明显：帧缓冲控制台是唯一可见面）。Linux 的对应机制是 console 注册时按 `CON_PRINTBUFFER` 回放 log buffer。
  - 方案：[klog/mod.rs](../../src/kernel/privileged/klog/mod.rs) 新增 `replay_to_console()`：在 `LOG_EMIT_LOCK` 内按偏移取环快照，锁外逐行交 `mirror_line`（不引入日志锁 → 控制台锁的嵌套边）；`gfx_console_init` 改为返回「是否真正接管到帧缓冲」，[display/mod.rs](../../src/kernel/privileged/driver/display/mod.rs) 只在为真时回放，避免接管失败时退回文本控制台把已实时显示过的行重复打一遍。
  - 状态：[X]
  - 详情：单测 4 例（多行按序/尾部半行留待下轮/整块无换行不交付/空输入）钉行切分口径，`console_replay_wiring_test` 钉接线与锁序；QEMU 文本腿回归确认无重复输出。**已收窄**：`disable_gfx_console_for_smp` 原先在 AP 启动前切断全部可见控制台镜像（多核机器上屏上输出停在 SMP 时刻，回放也不会触发）—— 现只切 `GfxConsole`，见下两条。
- **SMP 门控收窄到帧缓冲控制台**
  - 描述：`disable_gfx_console_for_smp` 原来是一行总闸，`mirror_line` 在函数开头即 `return`，于是 `GfxConsole` 与 VGA 文本控制台一起被切断。QEMU 抓屏实证：同一张 `edgine.iso` 在 `-smp 2` 下屏上从始至终只有显示自检图案（`GfxConsole initialized` 之后一条日志都没有），`-smp 1` 正常；无帧缓冲的真机（文本介质）反而因此失去唯一可见面。
  - 方案：[console/mod.rs](../../src/kernel/privileged/console/mod.rs) 把门控判点留在两个帧缓冲访问器（`with_console` / `with_console_try`）内部，`mirror_line` 不再自查；帧缓冲没写成（含门控关闭）时照常落 `vga_text::write_bytes` —— 其状态在 `SCREEN: IrqSpinLock` 内，跨核安全，锁竞争时丢弃该块而不阻塞。`disable_gfx_console_for_smp` 语义随之收窄为「只关帧缓冲控制台」，串口与文本控制台不受影响。
  - 状态：[X]
  - 详情：`console_smp_gate_scope_test` 三例钉住「`mirror_line` 不碰门控 / 两个访问器各保留一个判点 / 切门只翻标志」；QEMU `-smp 2` 文本腿实测屏上越过了 AP 上线点，一路到 `Entering Ring 3`。图形腿当时仍只剩串口；下一条把 `GfxConsole` 收进锁之后，门控整体退役。
- **图形控制台跨 SMP（`GfxConsole` 锁托管，SMP 门控退役）**
  - 描述：`GfxConsole` 原先只有「BSP 单线程调用」的口头契约，AP 上线前靠 `disable_gfx_console_for_smp` 切断输出——图形介质在多核机器上屏上停在 AP 上线那一刻，之后只能靠串口。Linux 的对应层是 `console_lock`（所有 console 驱动输出在锁下串行，任意 CPU 可写）。
  - 方案：[console/mod.rs](../../src/kernel/privileged/console/mod.rs) 把实例收进 `static GFX_CONSOLE: IrqSpinLock<Option<&'static mut GfxConsole>>`：持锁才拿得到 `&mut GfxConsole`，因此任意 CPU 都能安全输出；`GFX_CONSOLE_PTR` 与 unsafe 解引用一并删除。锁序固定为 `GFX_CONSOLE` → `GLOBAL_FRAMEBUFFER`（同层 13，先令牌后帧缓冲），登记进 [lock_class_order.json](../../scripts/lock_class_order.json) 与 [ref-lock-order.md](../explain/ref-lock-order.md)。panic 路径两把锁都 try，拿不到就退文本控制台/串口。`disable_gfx_console_for_smp` 与其调用点删除。
  - 状态：[X]
  - 详情：`console_smp_lock_wiring_test` 五例钉住「锁托管形态 / 访问器先令牌后帧缓冲 / panic 用 try / 初始化交锁 / 门控与裸指针零残留」；QEMU `-smp 2` 图形腿 `-vga std` 抓屏可见 AP 上线后的 `[SMP] TLB shootdown` 行（改前同一位置只有自检图案），`Entering Ring 3` 墙钟 4.2 s → 6.4 s。配套收口（**已回退**）：TLB shootdown 曾改采样（前 32 次 Info，其后 2 的幂次与每 256 次）以压慢速控制台；控制台整页上翻后恢复全量逐条——759 条 shootdown 下端到端 21.3 s（采样版 20.1 s，窗口 40 s），见下一条。**边界**：锁内重入的中断（NMI）会丢该次输出，per-console ownership 属后续。

- **图形控制台整页上翻（真机慢屏）**
  - 描述：真机（R5-3500U，HDMI 接小屏）上同一张 `edgine.iso` 内核启动正常，但屏幕自上而下缓慢刷新、像一条扫描条在爬，约 3 分钟仍未出完。根因是每来一行日志就整屏 `memmove`：帧缓冲在真机上是不可缓存区间，一次整屏「读 + 写」要数十毫秒，1000+ 行启动日志把可见面拖成分钟级；QEMU 里同一机制把端到端就绪拖到 34.9 s（`-smp 2`，800x600x24）。
  - 方案：[gfx_console.rs](../../src/kernel/privileged/console/gfx_console.rs) 的换行到屏底后不再逐行滚动，改为整页上翻：保留可用区域底部约 3/4 行，只把最旧的 1/4 顶出屏幕（`page_shift`），显存搬移从「每行一次整屏」降到「每 1/4 屏一次」。`Framebuffer::scroll_rows_up` 保持原样。
  - 状态：[X]
  - 详情：`page_shift` 四例单测（3/4 保留 / 顶部边距 / 单行退化 / 1..200 行边界扫描）；QEMU 实测 `[DISPLAY] OK` → `GfxConsole initialized` 2.8 s → 1.6 s，端到端 `[tcp] Listening` 34.9 s → 20.1 s。真机复测（2026-12-06，R5-3500U，`1280x720x32 @ 0xFD000000`，size=3686400）：45 s 视频只走到日志第 51 行（`[KPTI] map_text_region`），`[DISPLAY] OK` 在第 144 行；首屏 45 行 0.25–0.5 s 填满，之后约 2.8 s/行、31 s/页；一页 memmove 5.57 MB（读+写），折 ~180 KB/s。屏上重复块是搬移撕裂，不是日志重复。结论：整页上翻只降频不降读，需写-only 重绘（RAM 文本网格，不读显存）+ WC。

- **日志限频不做（开发期日志优先）**
  - 描述：慢屏曾用「TLB shootdown 采样」压启动时间。用户裁定：Edgine 现阶段日志信息对开发更重要，日志限频/降噪不作为方向，慢屏只从显存映射与绘制路径解决。
  - 方案：[smp/mod.rs](../../src/kernel/privileged/smp/mod.rs) 撤销 `shootdown_logged` 采样判据，`log_shootdown` 逐条按 Info 输出；删除对应单测。后续不再以 quiet / 降 loglevel / 采样作为控制台性能手段。
  - 状态：[X]
  - 详情：QEMU `-smp 2` 全量 759 条 `TLB shootdown` 下端到端 21.3 s（采样版 20.1 s，窗口 40 s）；`qemu_boot_test.sh x86_64` 全绿；`make test-kernel-host` 738（原 739，删 1 例采样判据单测）。

### 待办
- **真机黑屏二分（已定位到 ACPI 表项越读）**
  - 描述：目标机 BIOS、无串口。`edgine-text.iso` 在真机上把全部日志打到了 VGA 文本屏上，停在 `[ACPI] HPET: base=0xFED00000 ...` 之后、`Table scan complete` 之前，随后是 `GPF external=false idt_flag=false table=IDT index=0`（错误码 0 = 无段选择子）与两条 `[FREG] Rollback ... result=-1`。根因：RSDT/XSDT 表项数按 `length - 12` 计算，而表项从 36 字节表头之后开始 —— XSDT 越读 3 项 / RSDT 越读 6 项（24 字节）到表尾之后；QEMU 表尾恰为 0 被当空项跳过，真机表尾是固件残留，读出的"表指针"经 `phys_to_virt` 变成非规范地址，解引用即 GPF（错误码 0）。
  - 方案：① 表项数改由 `size_of::<SdtHeader>()`（36）计算并 `saturating_sub`，两处调用点（`find_madt` / `parse_all_tables`）统一；② 表指针与表长双重 fail-closed 校验（`table_ptr_plausible` / `table_len_plausible`：非零、不低页、整表不越直射区上界），不合格的条目跳过并 `klog_warn` 留痕；③ `parse_dmar` 改用 `phys_to_virt` 直射区别名（原实现直接按物理地址解引用，低半区恒等窗 K-1e 退役后必挂）；④ GPF 日志补 RIP/RSP/CS；⑤ 新增 `[ACPI] XSDT/RSDT length=N entries=M` 取证行。
  - 状态：[X]
  - 详情：负控制 — 把表项数算式临时换回旧式后，`sdt_entry_count_counts_from_full_36_byte_header` 实测 `left: 6, right: 3` 真红，恢复后绿；QEMU 读数 `RSDT length=52 entries=4`（旧式会算成 10），文本腿与图形腿均照常到 `Entering Ring 3`。真机复测待用户烧录新介质；判据：文本介质屏上有字 = 内核在跑（问题转到显示路径/缓存属性），屏上无字 = 崩在 `kernel_init` 之前或整机不是 BIOS 文本模式（UEFI）。
- **帧缓冲缓存属性（MTRR WC）**
  - 描述：写-only 重绘把真机从「2.8 s/行」提升到突发约 64 行/s（45 行/0.7 s），但整屏 3.69 MB 仍按 UC 写，反推显存写带宽仅约 21 MB/s、每 8 B 存储约 374 ns；每 11 行一次整屏重绘表现为周期性「刷一下」，不如 Linux 连续滚动。帧缓冲线性排列，无硬件 panning，滚屏必须整屏重写，唯一出路是把帧缓冲从 UC 提到 WC。
  - 方案：新增 [arch/x86_64/mtrr.rs](../../src/kernel/privileged/driver/display/mtrr.rs)，在显示自检之后、控制台接管之前改 MTRR。策略：为包含帧缓冲的 2 的幂区间（3.5 MiB → `[0xFD000000, 0xFD400000)`）写一条 WC 变量区间；若该区间被 UC 变量区间压着，则失效这些 UC 区间；若默认类型不是 UC，则把 `IA32_MTRR_DEF_TYPE` 改成 UC，让同一 MMIO hole 内其余设备寄存器由默认 UC 兜底（避免拆成多条 2 的幂区间，VCNT 仅 8）。安全门（全部 fail-closed）：改默认 UC 前逐条校验可用 RAM + 内核映像 + initrd 均被 WB/WT 变量区间覆盖；WC 覆盖区间不得与任何 RAM 相交；没有空槽则不改；写 MSR 后逐条回读，默认类型/失效/WC 任一写不进去即回滚并如实报告。PAT 不用改：直射区 2MB 页的 PTE 无 PCD/PWT，PAT=WB 与 MTRR WC 组合生效为 WC；`sys_fb_mmap` 用户映射带 PWT（WT），不受影响。
  - 状态：[]
  - 详情：QEMU 读数（`qemu_boot_x86_64.log`）：`cap=0x508 vcnt=8 def=0xC06 (E=1 FE=1 type=WB)`，`var0=0x80000000-0x100000000 type=UC`，无 WB 变量区间——改默认 UC 会让 1 MiB–2 GiB 的 RAM 变 UC，按门禁拒绝（`applied=0 reason=RAM not fully WB-covered`），并打印 `uncovered RAM` 缺口；QEMU 行为不变，证明 fail-closed 生效。真机 MTRR 布局未知（固件可能是 `DEF=UC + WB 变量区间`，此时无需改默认类型，直接加 WC 区间；也可能像 QEMU 一样 `DEF=WB + UC 大区间`，则当前策略会拒绝），需新 ISO 的 `[MTRR]` 日志确认。真机判据：日志出现 `MTRR WC: applied=1 reason=WC applied` 与 `fb write probe` 前后周期比明显下降；屏上翻页不再有整屏「刷一下」。`x86_64` 真机启动可行性已确认；WC 是否生效与写带宽收益按节点复测，不作为日常开发门禁——日常回归以 QEMU 为准。
- **x86_64 UEFI/OVMF 腿复测**
  - 描述：BIOS 腿实测 `800x600x24 @ 0xFD000000`；UEFI/OVMF 腿已用新 GRUB 配置真跑，GOP 路径产出 tag 8，内核日志为 `got framebuffer from Multiboot2: 800x600x24 @ 0x80000000`，自检与 `GfxConsole` 均通过（`other/build/log/uefi_boot_x86_64.log`，`ci/audit.sh full` 的 UEFI 腿同轮通过）。
  - 方案：已跑 `scripts/uefi_boot_test.sh` 与 `ci/audit.sh` full 的 UEFI 腿；后续改动 GRUB 视频配置时沿用该腿。
  - 状态：[X]
- **aarch64 真机 / U-Boot 验证**
  - 描述：QEMU 合成 DTB 已实测 640x480x32 @ `0x5F000000`；真机 U-Boot 尚未验证。
  - 方案：用 U-Boot `video` / `simple-framebuffer` 交接的板子启动，检查 `got framebuffer from DTB simple-framebuffer`。
  - 状态：[]
- **UEFI GOP 自有 stub**
  - 描述：当前内核运行在 `ExitBootServices` 之后，无法调用 GOP 协议；若坚持内核内 GOP 调用，需要 Edgine 自有 UEFI stub 在退出前抓 `Mode->Info` / `FrameBufferBase`。
  - 方案：单独立项，涉及 x86_64 PE/COFF 与 arm64 stub、构建产物和测试链，不与本次基本显示混做。
  - 状态：[]
- **图形栈路线：VT + KMS**
  - 描述：GUI 目标形态取 FreeBSD / Linux 路线——内核保留 VT 与 KMS 机制，控制台是 VT 的一个客户端，GUI 通过 KMS 拥有显示，VT 切换时控制台重画；不取 macOS 式 GUI 独占、无 VT 路线。当前仍以 boot framebuffer + `GfxConsole` 为唯一可见面，本条目只登记路线，不启动实现。
  - 方案：按 P0 所有权抽象 → P1 VT 层 → P2 fbcon 等价重绘 → P3 最小 KMS（virtio-gpu / Bochs 起步）→ P4 用户态合成器 → P5 加速 / 多显示器推进；设计立场与边界见 [display-stack-design.md](../design/display-stack-design.md)。
  - 状态：[]
- **P0：显示权令牌与可挂起/恢复后端**
  - 描述：`GfxConsole` 原先一旦初始化就永久拥有屏幕，没有「谁当前持有 scanout」的显式状态，也没有挂起/恢复语义；VT / KMS 无法安全接管。P0 只做所有权抽象，不改变用户可见行为。
  - 方案：[console/mod.rs](../../src/kernel/privileged/console/mod.rs) 新增 `DISPLAY_OWNER`（`Unclaimed` / `Gfx`）与 `mirror_line` 的令牌判定；`gfx_console_init` 先 `resume`，成功后才认领显示并让 VGA 文本控制台让位；[gfx_console.rs](../../src/kernel/privileged/console/gfx_console.rs) 给 `GfxConsole` 增加 `active` / `needs_repaint`，`suspend` 让出显示，`resume` 按需从 RAM 网格整屏重绘；panic 接管前调用 `suspend` 结束正常模式。
  - 状态：[X]
  - 详情：初始状态 `active=false` / `needs_repaint=false`，因此首次 `resume` 只置位、不重绘，显示自检图案不会被擦掉；`resume` 的重绘复用既有写-only `repaint`，不读显存。回归锁 [console_display_owner_test.rs](../../host-tests/tests/console_display_owner_test.rs) 四例覆盖令牌判定、认领顺序、挂起/恢复与 panic 让位；既有 `console_smp_lock_wiring_test` / `console_replay_wiring_test` 同步新判据。`make test-kernel-host` 759 passed、`make test-host` 全绿、`./ci/build.sh all` 6/0、`scripts/qemu_boot_test.sh x86_64` 1/1（`GfxConsole initialized` 2.04 s、`Entering Ring 3` 2.50 s，与改前同量级）、`bash ci/audit.sh full` RC=0、`make -f Makefile.ci ci-rustdoc` 双架构 0 链接错误。
- **P1：VT 层（16 槽位 + 按需分配 + 键盘切换）**
  - 描述：P0 只让单控制台可挂起/恢复；P1 引入 VT 槽位表，0 号保留 dummy、用户 1..16，启动只建 VT 1，其余按需分配；`Ctrl+Alt+F1..F12` 切换 active VT，`Alt+Left/Right` 在 1..16 循环，`VT_ACTIVATE` 只激活已分配号。P1 先只做文本 VT，不引入 tty 输入队列与滚动历史。
  - 方案：[console/vt.rs](../../src/kernel/privileged/console/vt.rs) 用 `[Option<Vt>; 17]` 托管槽位，`VtTable` 由 `GFX_CONSOLE` 锁保护；`switch` 在表锁外 `GfxConsole::try_new`，失败返回 false；`activate` 在 `GLOBAL_FRAMEBUFFER` 锁内对旧 VT `suspend`、新 VT `resume`。键盘 IRQ 只写 `PENDING_VT` 并 raise `SoftirqVec::Console`，softirq 中执行切换；`DevFsInode` 对 `/dev/tty`、`/dev/console` 的 open/drop 维护每 VT 引用计数，非 active 且归零的槽位锁外回收。新增 `console_vt_wiring_test` 九例锁住容量/懒分配/切换/键盘/循环/ioctl/引用计数。
  - 状态：[X]
  - 详情：已完成 16+1 槽位、VT 1 启动安装、按需分配与 `try_reserve` fail-closed、旧/新后端 suspend/resume、`Ctrl+Alt+F1..F12` 直达 1..12、`Alt+Left/Right` 1..16 循环、`VT_ACTIVATE`（未分配 `ENXIO`）、tty open/close 引用计数与槽位回收。QEMU `sendkey` 真按键验证通过：IRQ1 需同时注册 IDT handler 并写 IOAPIC 重定向表，修复后串口出现 `[VT] switch: active=2` / `active=3` / `active=1`；回归腿为 `scripts/qemu_vt_test.sh`，已接入 `ci/audit.sh full` 步骤 4。
  - 真实用户态：`functions::fs::init` 注册 DevFS 标准设备；生产 init 在 `switch_root_probe` 之后由 `dev_mount()` 把 devfs 挂到最终根 `/dev`（无盘为 `/dev`，带盘 pivot 后为 `/disk/dev`），并以 `open("/dev/null")` 自证；启动门禁断言 `[DEVMNT] PASS`；该断言在双架构的**带盘**启动腿上同样生效（aarch64 首启/二启/无盘三腿；x86_64 由 `scripts/x86_64_ahci_qd_boot_test.sh devmnt` 跑出货默认镜像并接入 `ci/audit.sh full`）。测试 init 探针（仅在 cpio 带 `/bin/vt-ioctl` 标记时执行）不再自建挂载，直接在已挂好的 `/dev` 上跑：先由 QEMU monitor 切到 VT2，再 `open("/dev/tty")` → `ioctl(0x5606, 1)` → close → 在 VT1 上 `ioctl(0x5606, 2)` 得 `ENXIO`，证明 tty 引用释放后 VT2 被回收。QEMU 腿输出 `[DEVMNT] PASS` / `[VT-USER] open vt2 fd=3` / `activate(1)=0` / `close vt2=0` / `activate(2)=-6` / `PASS`。
  - 挂载点根前缀：`vfs_mount_internal` / `vfs_umount_internal` 统一经 `resolve_user_path` 归一 target 后再落挂载表（挂载表按真实路径登记与最长前缀匹配），否则切根后 `/dev` 永远命中不到字面登记的 `/dev` 挂载点；回归锁 `host-tests/tests/mount_root_prefix_test.rs` 两例，负控制（去掉归一）两例全红。fstab 解析、`/proc` 等其余挂载仍留待后续；真机键盘节点验收仍待做，重点确认真实扫描码集与实体 Ctrl/Alt/方向键组合。
