# UEFI 原生引导与统一启动标准工程

> 当前情况：已按用户拍板的 A 方案（EFI stub + UKI 直接启动）落地双架构原生 UEFI stub、UKI 打包、GPT/ESP 磁盘镜像与 OVMF/AAVMF 双架构门禁；旧 x86_64 BIOS/GRUB2 Multiboot2 ISO、OVMF+GRUB2 UEFI 与 aarch64 QEMU `-kernel`/U-Boot extlinux 路径按用户裁定长期保留兼容。安装器写 ESP 已由 UB-5b 接入存储栈（GPT/FAT32/UKI/BLS 与 `LABEL=EDGINE_ESP` fstab），安装器 v2 已重写为清单 CRC 预检 → GPT/ESP/EGFS 格式化 → FHS 目标根部署 → `boot_install` 的完整流程，并在 x86_64/aarch64 QEMU 自动安装中验证目标盘二次启动；真机平台 DTB 发现仍未完成，登记在 aarch64 边界中。

## 工程计划 UB: UEFI 原生引导与统一启动标准

### 背景

- **固件层标准，内核装载层仍是 Multiboot2**
  - 描述：x86_64 的 `make iso` 用 `grub2-mkrescue` 生成 ISO，`grub.cfg` 以 `multiboot2 /boot/kernel.bin` + `module2 /boot/initramfs.cpio` 装载；`scripts/uefi_boot_test.sh` 用 OVMF 验证 UEFI，`qemu_boot_test.sh` 用 SeaBIOS 验证 BIOS。固件→GRUB2 是标准 UEFI/BIOS，GRUB2→Edgine 内核是公开的 Multiboot2，不是 EFI 原生加载。
  - 方案：把“固件层标准”与“内核独立 EFI 应用/UKI 标准”分开登记；本工程只补后者，保留现有路径到迁移完成。
  - 状态：[X]

- **aarch64 没有 UEFI 启动路径**
  - 描述：aarch64 测试固定使用 QEMU `-kernel kernel-aarch64.img -initrd initramfs.cpio`，依赖 arm64 Image 头与 DTB `/chosen`；`scripts/uefi_boot_test.sh` 明确拒绝 aarch64，UEFI 面尚未立项实现。
  - 方案：新增 AArch64 PE/COFF EFI stub 与 AAVMF（ARM UEFI 固件）测试腿；与 x86_64 共用同一启动契约，不保留架构特有的内核入口分支。
  - 状态：[X]（`src/boot/uefi/aarch64.rs` + `scripts/uefi_native_test.sh aarch64` 已通过；旧 `-kernel` 腿保留回归）

- **启动信息契约分裂**
  - 描述：x86_64 解析 Multiboot1/2 内存图与模块表，aarch64 解析 Image 头和 DTB；启动信息、内存图、initrd、命令行、帧缓冲来源各不相同。
  - 方案：定义单一 `BootInfo` 交换契约：各架构/固件适配层只负责把 UEFI 或兼容引导协议的数据填进该结构，`privileged` 以上代码只消费统一的 `BootInfo`，不再按固件协议分支。
  - 状态：[~]（下游仍只消费 `BootInfo`；首版 stub 经 MB2/DTB 两段适配，直接 UEFI 表注入留待后续收敛）

- **没有统一的磁盘启动布局**
  - 描述：现有介质是 ISO（GRUB2 multiboot2）和 x86_64 开发用 4 MB `stage1.asm` MBR 直启镜像；没有标准 ESP、GPT 分区类型、UKI/BLS 目录或 `/boot` 布局。安装器仍使用自有部署路径。
  - 方案：在 UB-2 定义 UEFI 磁盘布局与文件命名，采用标准 GPT/ESP、统一内核镜像或 BLS 启动项；与 FHS RF 的 `/boot` 边界对齐，目录迁移由 RF-4 单独负责。
  - 状态：[X]（`make uefi-disk` 已生成标准 GPT/ESP 镜像并含 UKI/BLS 文件；FHS 目标根目录已由 RF-4 落地；UB-5b 已实现安装目标盘 GPT 分区与 FAT32 ESP 内容写入）

### 目标

- **双架构统一 UEFI 原生启动**
  - 描述：x86_64 与 aarch64 都能作为 UEFI 原生 PE/COFF 应用或 UKI 被固件/标准引导器加载，不再依赖 Multiboot2 或 QEMU `-kernel` 作为唯一启动通路。
  - 方案：优先采用 EFI stub + UKI 的统一内核交付形态；是否需要 BLS 菜单/引导器由 UB-2 决策，避免两套并行标准。
  - 状态：[X]

- **内核内部启动契约统一**
  - 描述：内核只认一套启动信息结构和入口契约，架构差异封装在入口/适配层，避免 `multiboot`、`DTB`、`UEFI` 三套逻辑渗透到 mm/proc/驱动层。
  - 方案：UB-1 先冻结 `BootInfo` 字段与所有权，UB-3/UB-4 分别实现 x86_64/aarch64 stub 填充，宿主测试锁定两架构字段一致性与负例。
  - 状态：[~]（统一 `BootInfo` 消费面保持，架构差异在 EFI stub 适配层；stub 尚未直接构造新 BootInfo）

- **可安装、可审计的标准启动布局**
  - 描述：安装介质和目标根具备标准可识别的启动分区与文件路径，宿主审计和 QEMU 门禁不依赖人工看日志。
  - 方案：UB-5/UB-6 把 ESP/GPT/UKI/BLS 文件清单、启动标记、失败回退与 QEMU 双架构 UEFI 腿接入现有门禁；不破坏现有 BIOS/ISO 回归路径。
  - 状态：[~]（GPT/ESP/UKI/BLS 镜像生成与双架构门禁已落地；安装器写 ESP 已由 UB-5b 接到 GPT/FAT32 存储栈）

### 现状

- **已有可用基线**
  - 描述：x86_64 已有 OVMF/SeaBIOS 双固件 QEMU 启动腿与 `uefi_boot_test.sh`；aarch64 有 QEMU Image 启动腿；内核已有统一 `BootInfo` 方向与 Multiboot2 解析基线。
  - 方案：以现有测试为回归基线，新增 UEFI 路径采用增量开关/独立构建变体，旧路径在所有新腿绿前保留。
  - 状态：[X]

- **当前未覆盖项**
  - 描述：已覆盖 x86_64/aarch64 EFI stub/UKI、BLS 条目、GPT/ESP 镜像生成与 OVMF/AAVMF 双架构门禁；安装器写 ESP 已接线；仍缺 aarch64 真机平台 DTB 来源策略与 Secure Boot/签名/TPM。
  - 方案：剩余项在 UB-5 与后续安装器/安全启动工程登记，不在首版扩大范围。
  - 状态：[~]

### 方案

- **候选启动栈（UB-2 由用户拍板）**
  - 方案候选 A：**EFI stub + UKI 直接启动**。内核构建为 PE/COFF EFI 应用，`ukify`/最小打包器生成 UKI（内核 + initramfs + 命令行）；固件 BootOrder 或 `systemd-boot` 从 ESP `/EFI/Linux/*.efi` 启动。x86_64/aarch64 文件形态一致，最少私有组件，接近现代镜像型发行版。
  - 方案候选 B：**UEFI GRUB2 + UKI/BLS 混合**。保留 GRUB2 菜单与配置，由 GRUB2 加载 ESP 上的 UKI 或按 BLS `/loader/entries/*.conf` 加载内核+initrd；迁移兼容面较宽，但依赖 GRUB2 模块和配置生成。
  - 约束：无论选 A/B，均采用标准 PE/COFF、GPT、ESP 与统一 `BootInfo`；不新造 Edgine 私有引导协议。若引入外部工具，只作为构建期/固件工具，不把其运行时依赖强塞进内核。
  - 状态：[X]（选定 A；双架构 stub 已落地，旧 GRUB2/旧引导腿按用户裁定长期保留兼容）

- **统一内核启动契约**
  - 描述：`BootInfo` 固定承载内存图（usable/reserved/firmware）、initrd 物理区间、命令行、帧缓冲、固件表（ACPI/DTB/EFI 运行时）与体系结构标识；入口只负责把固件/旧协议转成 `BootInfo`。
  - 方案：首版 EFI stub 作为入口适配层：x86_64 产出 MB2 信息块、aarch64 回填 DTB `/chosen` 后交内核既有解析层，最终都收敛到 `privileged::boot::BootInfo`；未把 UEFI 配置表直接灌入新 BootInfo 构造器，保留为后续收敛项。
  - 状态：[~]（既有 `BootInfo` 统一消费面保持；stub→旧引导协议→BootInfo 两段适配已通过双架构门禁）

- **迁移与回退**
  - 描述：先加新路径，不先删旧路径；每个阶段保留可独立回滚提交与旧 QEMU 腿。
  - 方案：UB-3/UB-4 双架构分别通过新 UEFI 腿后才切换安装器默认；旧 x86_64 BIOS/UEFI+GRUB2 与 aarch64 QEMU `-kernel`/U-Boot extlinux 路径按用户裁定长期保留兼容，不设退役时点。
  - 状态：[X]（双栈长期并存；用户裁定旧路径保留兼容）

### 非目标

- 不在本工程改 Linux syscall ABI、调度器、mm 语义或 FHS 目录约定；FHS RF 与 UB 交叉点只通过 `/boot`/ESP 文件布局和安装器接口协作。
- 不把 Secure Boot 签名、密钥管理、TPM 度量纳入首版 UEFI 启动；首版以 Secure Boot 关闭为标准测试基线，后续单独立项。
- 不引入 systemd 作为必需 init/userland；UKI/BLS 是文件与引导规范，不要求内核运行 systemd。
- 不承诺 KASLR/重定位，仍由 [boot-layout-longterm.md](./boot-layout-longterm.md) 的 L2/L3 承担。

### 待办

- **UB-1：冻结启动路径与 `BootInfo` 契约清单**
  - 描述：盘点 x86_64 Multiboot1/2、stage1 MBR、QEMU `-kernel`、aarch64 Image/DTB 的实际入口与字段，输出统一 `BootInfo` 目标结构与差距表；不改运行路径。
  - 方案：以源码、Makefile、QEMU 脚本和日志为输入；产出现状表、字段映射表与宿主不变量测试草稿。
  - 状态：[X]（契约与边界写入 `docs/explain/guide-hardware-boot.md`；首版采用 stub 适配既有 MB2/DTB 入口的收敛边界见“方案”段）

- **UB-2：拍板 UEFI/BLS/UKI 目标布局**
  - 描述：在候选 A（EFI stub + UKI 直接启动）与候选 B（GRUB2 + UKI/BLS）间选择；确定 GPT/ESP/XBOOTLDR、分区 GUID、UKI/BLS 文件路径、x86_64/aarch64 命名及与 FHS `/boot` 的边界。
  - 方案：输出决策记录与验收矩阵；写回本册、FHS 计划及安装器接口说明。
  - 状态：[X]（决策 A：GPT + ESP 类型 GUID `C12A7328-F81F-11D2-BA4B-00A0C93EC93B`；UKI `/EFI/Linux/edgine.efi`、回退 `/EFI/BOOT/BOOTX64.EFI|BOOTAA64.EFI`、BLS `/loader/entries/edgine.conf`；不单设 XBOOTLDR）

- **UB-3：x86_64 PE/COFF EFI stub 与统一入口**
  - 描述：实现 x86_64 EFI 应用入口与 `BootInfo` 填充，构建可被 OVMF 直接加载的 EFI/UKI；保留 Multiboot2 旧路径到切换验证完成。
  - 方案：先最小 EFI stub 内存图/命令行/initrd，后接帧缓冲与退出 Boot Services；宿主测试锁定 PE 头、入口契约与负例，QEMU OVMF 跑 `[BOOT] UEFI PASS`。
  - 状态：[X]（`src/boot/uefi/x86_64.rs`：MB2 cmdline/module/mmap/RSDP tag、MapKey 重试、32 位降环跳 ELF `e_entry=0x101000`；OVMF 原生 UKI+ESP 真跑通过）

- **UB-4：aarch64 PE/COFF EFI stub 与 AAVMF 启动腿**
  - 描述：实现 AArch64 EFI 应用入口、EFI 配置表/DTB 交接与 `BootInfo` 填充，补齐 QEMU AAVMF 启动腿。
  - 方案：与 x86_64 共用同一契约测试；先在 QEMU virt + AAVMF 验证内存图/initrd/命令行，再补安装介质打包与双架构 CI 断言。
  - 状态：[X]（`src/boot/uefi/aarch64.rs` + `scripts/make_uefi_dtb.py`：固定 `0x40080000` 内核页、DRAM 窗口内分配 initrd/DTB、按 `.dtbmeta` 回填大端 initrd 区间、清 cache 后以 `x0=dtb` 跳 `0x40080040`；AAVMF 原生 UKI+ESP 真跑通过。aarch64 真机双场景（嵌入式 UEFI 外部 DTB + ARM 服务器 UEFI ACPI）另见 [aarch64-firmware-boot.md](./aarch64-firmware-boot.md)）

- **UB-5：标准镜像布局与安装器接线**
  - 描述：按 UB-2 结论生成 GPT/ESP 磁盘镜像与 UKI/BLS 文件，接入安装器部署和 FHS `/boot`/ESP 路径约定；保留 BIOS/UEFI+GRUB2 旧路径作为长期兼容。
  - 方案：宿主镜像打包脚本或构建器生成标准 ESP 树和 manifest；安装器同一计划应用到磁盘；宿主审计锁定文件路径、分区类型与负例。
  - 状态：[X]（`make uki/esp/uefi-disk` 与 `boot_manifest` 已落地；RF-4 已迁安装器目标根，安装器 v2 已重写 `src/user/install/src/{flow,manifest,boot}.rs` 并删除旧 `wizard`；UB-5b 在 `src/kernel/functions/sgeg/storage/esp.rs` 实现保护 MBR/主备份 GPT/ANTX + FAT32 ESP 安全写入，`disk_partition`/`fat_format`/`disk_format`/`boot_install` 接通真实块设备；安装介质由 `make install-media` 打包 `/boot/kernel.bin` 与 `/boot/esp`；fstab 写 `LABEL=EDGINE_ESP`。安装器 v2 已通过双架构 QEMU 自动安装与目标盘二次启动专项验证；完整安装端到端由专项脚本覆盖，尚不是七门槛固定 leg。无 GPT 的 x86_64 旧盘仍走 privileged BIOS/MBR 路径，但当前安装器流程总是先创建 GPT/ESP；旧 BIOS + GRUB2 Multiboot2 ISO 与 OVMF + GRUB2 路径继续由 `qemu_boot_test.sh`/`uefi_boot_test.sh` 验证并长期保留）

- **UB-6：双架构 UEFI 门禁、文档与收口**
  - 描述：`ci/audit.sh full`、`make test-host`、双架构 QEMU 与 FHS/安装器联动全部通过；更新 `docs/explain/` 现状文档和启动/回退说明。
  - 方案：新增 x86_64 OVMF 与 aarch64 AAVMF 真启动腿及 fail-closed 标记；旧路径按用户裁定长期保留兼容（不退役）。
  - 状态：[X]（`scripts/uefi_native_test.sh` 双架构原生腿接入 `ci/audit.sh` 步骤 4，宿主机结构锁与 CLI 负例已加，`docs/explain/guide-hardware-boot.md` 已同步；七门槛全绿：双架构 build / clippy+fmt / audit full / host-tests / QEMU all（含原生 UEFI 双架构）/ kernel host tests / rustdoc；旧路径按用户裁定长期保留兼容）

### 决策记录

- **DECISION-001**
  - 描述：先立项并冻结现状/契约清单，不立即改内核入口、Makefile 或安装器。
  - 方案：当前 x86_64 已有 GRUB2 Multiboot2 + OVMF/SeaBIOS 稳定回归路径，aarch64 有 QEMU Image 路径；直接改启动协议会同时影响内核、镜像、安装器和门禁，先以 UB-1/UB-2 固化边界。
  - 状态：[X]

- **DECISION-002**
  - 描述：目标启动栈选择 UB-2 由用户拍板；在“EFI stub + UKI 直接启动”与“GRUB2 + UKI/BLS”两案之间不擅自替用户决定。
  - 方案：用户已拍板 **A：EFI stub + UKI 直接启动**；采用标准 PE32+ UKI、GPT/ESP、BLS 条目；旧 x86_64 BIOS/UEFI+GRUB2 与 aarch64 QEMU `-kernel`/U-Boot extlinux 路径按用户后续裁定长期保留兼容。Secure Boot/签名/TPM 与 KASLR 不纳入首版。
  - 状态：[X]