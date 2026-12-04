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

### 待办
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
