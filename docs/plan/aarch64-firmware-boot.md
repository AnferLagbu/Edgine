# aarch64 固件启动双场景工程（嵌入式 UEFI DTB + 服务器 ACPI）

> 当前情况：原生 UEFI stub 的 aarch64 路径已在 QEMU virt + AAVMF 真跑通过，但仍只面向单一 `QEMU virt` 模板：构建期固定 `.dtb`/`.dtbmeta`，stub 假定 DRAM 窗口 `[0x4000_0000, 0x8000_0000)` 与 `0x4008_0000` 装载地址，内核只解析 DTB 设备树。用户已确认 Edgine 是通用内核，aarch64 真机必须同时顾及嵌入式 UEFI 板（外部板级 DTB）与 ARM 服务器（UEFI + ACPI）两种场景；本册单独立项跟踪，不把首版 QEMU 验证当作真机通用化完成。

## 工程计划 A64F: aarch64 双场景固件启动

### 背景

- **模板 DTB 绑死 QEMU virt**
  - 描述：`scripts/make_uefi_dtb.py` 生成构建期 DTB 模板并嵌入 UKI 的 `.dtb`/`.dtbmeta`；`src/boot/uefi/aarch64.rs` 直接复制该模板并按固定偏移回填 initrd。嵌入式板卡需要固件/板级提供的真实设备树，服务器往往只提供 ACPI。
  - 方案：把“DTB 来源”“DTB 动态修补”“ACPI 引导”拆成独立项，先定义统一启动固件表交接契约，再分别接线。
  - 状态：[X]

- **启动地址与内存窗口偏窄**
  - 描述：`aarch64.rs` 固定 `KERNEL_MIN=0x4008_0000`、`RAM_BASE/RAM_END=0x4000_0000..0x8000_0000`；`docs/explain/guide-hardware-boot.md` 记录引导页表只映射 1 GiB、DTB 落位必须在该区间、UART/GIC 基址过滤 `< 0x4000_0000`、PL011 串口与瑞芯微 dw-apb-uart 不兼容。不同 ARM 服务器的 DRAM 基址/容量与外设窗口也不相同。
  - 方案：动态化入口/引导页表/平台设备基址与内存映射；重定位与 KASLR 仍归 [boot-layout-longterm.md](./boot-layout-longterm.md) 的 L2/L3，本册只消费其可重定位能力并负责固件表与设备树/ACPI 输入。
  - 状态：[]

- **内核启动层只消费 DTB**
  - 描述：`src/kernel/privileged/dtb.rs` 解析 memory/UART/GICv3/framebuffer/CPU 拓扑等，但未解析 `/reserved-memory`；x86_64 的 ACPI RSDP 读取只在 `src/boot/uefi/common.rs` 一侧使用，aarch64 尚无 ACPI 启动路径。
  - 方案：内核启动入口收敛到 `BootInfo` 的固件表抽象：DTB 与 ACPI 都提供内存图、串口/中断控制器等平台描述，二者不同时强行复制一套驱动；保留“无固件表时回退内置参数”的现有调试路径。
  - 状态：[]

### 目标

- **统一双场景启动契约**
  - 描述：嵌入式 UEFI 板以外部板级 DTB 为准（不再依赖 UKI 内置 QEMU virt 模板作为真机主路径）；ARM 服务器以 UEFI 提供的 ACPI 表为准；QEMU virt 模板仅保留为开发回归与无外部 DTB 时的显式调试回退。
  - 方案：stub 探测固件表：优先读取 `EFI_DTB_TABLE_GUID`（若固件提供），再视场景使用构建期 DTB（仅在显式允许时）或 ACPI RSDP；在启动日志明确打印选用的固件表与来源，失败可诊断。
  - 状态：[]

- **内核设备描述不再硬编码 QEMU 基址**
  - 描述：内存区间、串口、GIC、帧缓冲、`/reserved-memory` 都从选定固件表（DTB/ACPI）进入 `BootInfo`/平台初始化，避免把 `0x4000_0000`、PL011 默认基址写死为通用真机前提。
  - 方案：先补 `/reserved-memory` 与内存图合并，再动态化引导页表与平台基址过滤；驱动缺口（如 dw-apb-uart 16550 兼容串口）按板卡证据再入册，不提前写死某个 SoC。
  - 状态：[]

### 待办

- **A64F-1：冻结双场景启动契约与现状清单**
  - 描述：盘点 `src/boot/uefi/aarch64.rs`、`scripts/make_uefi_dtb.py`、`src/kernel/privileged/dtb.rs`、`src/kernel/privileged/boot/aarch64/` 对固定地址/DTB 的依赖，写出 DTB 与 ACPI 两种输入的 `BootInfo` 字段对照表。
  - 方案：不改运行路径，先补宿主结构锁；把“QEMU virt 模板仅回归/调试回退”的口径写回 `docs/explain/guide-hardware-boot.md` 与本册。
  - 状态：[]

- **A64F-2：aarch64 外部板级 DTB 与动态 FDT 回填**
  - 描述：支持从 UEFI 固件配置表（`EFI_DTB_TABLE_GUID`）或安装介质读取外部板级 DTB，取消对构建期 `.dtb` 模板的强制依赖；stub 在运行时复制并修补 `/chosen` 的 `linux,initrd-start/end` 与 `bootargs`（消费当前未使用的 `.cmdline`）。
  - 方案：宿主保留内嵌模板作为显式回退；新增宿主/模拟 stub 测试锁定“无内嵌 DTB + 外部 DTB 成功”“坏 DTB 拒绝”“initrd 区间写入大端 u64”“bootargs 传递”；嵌入式的具体板级 DTB 放入测试介质，不进内核树。
  - 状态：[]

- **A64F-3：`/reserved-memory` 与内存图统一**
  - 描述：解析 DTB `/reserved-memory` 并合并到物理内存图（usable/reserved/firmware），确保固件保留区、DTB 自举区、initrd、stub 自身映像不被分配器复用。
  - 方案：在 `privileged::dtb` 增加解析并写入统一 `BootInfo` 内存图；宿主单测覆盖 `/reserved-memory` 子节点与非对齐区间；QEMU 双架构回归确认可用内存读数不回退。
  - 状态：[]

- **A64F-4：aarch64 ARM 服务器 UEFI + ACPI 引导路径**
  - 描述：stub 在无 DTB（服务器典型）时读取 `EFI_ACPI_TABLE_GUID` / ACPI RSDP 并交给内核；内核 aarch64 启动层按 ACPI 提供的内存图与平台表初始化，不要求设备的 DTB。
  - 方案：复用 `src/boot/uefi/common.rs` 的 RSDP 读取辅助，定义 aarch64 ACPI 表集合（至少 RSDP + MADT/GIC + SPCR/串口 + 内存图来源）；QEMU aarch64 virt + AAVMF 提供 ACPI 表作为门禁靶，真机服务器证据后续按测试机补充。明确与 x86_64 ACPI 消费层的共享边界，避免复制两套解析器。
  - 状态：[]

- **A64F-5：动态内存窗口与平台设备基址通用化**
  - 描述：放宽 `aarch64.rs` 固定 DRAM 区间与 `0x4008_0000` 装载假定，引导页表覆盖按固件表内存区间构建，UART/GIC 基址不再用 `< 0x4000_0000` 的 QEMU 过滤；与引导重定位/KASLR 计划衔接。
  - 方案：先做引导期页表与设备基址动态化（不改变内核链接地址的过渡期路径保留 QEMU virt 回归），再消费 [boot-layout-longterm.md](./boot-layout-longterm.md) L2/L3 的可重定位内核；板级串口驱动按真机缺口单独排期，不在本项硬塞 SoC 特例。
  - 状态：[]

- **A64F-6：双场景门禁、文档与收口**
  - 描述：宿主契约测试、QEMU AAVMF（DTB 与 ACPI 两腿）与嵌入式/服务器真机验证记录齐备；`docs/explain/guide-hardware-boot.md` 与 `uefi-boot-standardization.md` 同步当前状态与边界。
  - 方案：扩展 `scripts/uefi_native_test.sh` 增加 ACPI 腿与外部 DTB 注入负例；旧 x86_64 与 aarch64 QEMU `-kernel`/U-Boot 路径继续长期保留兼容。
  - 状态：[]

### 决策记录

- **DECISION-001**
  - 描述：用户明确 Edgine 作为通用内核，aarch64 必须同时顾及嵌入式 UEFI 板（DTB）与 ARM 服务器（UEFI + ACPI）两种场景，不只服务 QEMU virt 模板。
  - 方案：双场景并列立项：嵌入式以外部板级 DTB + 动态 FDT 回填为路径，服务器以 UEFI ACPI RSDP 为路径；两者统一到 `BootInfo` 固件表抽象，不在内核中写死单一 SoC 或 QEMU 地址。
  - 状态：[X]

- **DECISION-002**
  - 描述：首版 UEFI 启动已落地的 `QEMU virt` 模板不作为真机通用性完成标准。
  - 方案：保留模板作为开发回归/显式调试回退；A64F-2..A64F-5 完成并具备双场景门禁后，才把 aarch64 真机通用启动视为收口。
  - 状态：[X]