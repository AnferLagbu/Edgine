# 根文件系统 FHS 对齐工程

> 当前情况：FHS 3.0 是 Linux Foundation 托管的用户态目录约定，Edgine 内核不建立也不强制目录树；仓库现状只沿用了部分 Linux 路径（`/lib`、`/lib64`、`/usr/lib`、`/opt`），initramfs 与安装器仍存在明显非 FHS 布局。用户已拍板 RF-2：安装后目标根采用 FHS 3.0，ESP 挂载点定为 `/boot/efi`，`/boot` 保留旧引导路径产物；initramfs 维持最小启动树并显式登记例外。本批已落地 RF-3：测试探针/数据迁入 `/opt/edgine-test/{bin,share}`，最小启动树补齐基础 FHS 目录，`/bin` 只保留生产入口；RF-4、RF-5 待施工。

## 工程计划 RF: 根文件系统 FHS 对齐

### 背景

- **FHS 是用户态约定，不是内核 ABI**
  - 描述：Linux 内核只提供 rootfs、initramfs 解包、VFS 路径解析与挂载树；`/bin`、`/etc`、`/usr/lib` 等目录由 initramfs/根文件系统镜像、安装器、init、包管理器建立。FHS 3.0 由 Linux Foundation 维护，描述发行版与用户态软件应如何组织目录。
  - 方案：本工程只收敛 Edgine 的用户态/根镜像与脚本布局，不改内核目录策略，不把 FHS 检查塞进内核。
  - 状态：[X]

- **现有文档口径强于实现**
  - 描述：`docs/explain/ref-naming.md` 写明路径层级“采用 Linux 标准路径层级……与 Linux 完全一致”，但当前 initramfs 与安装器目录并未逐条遵循 FHS。把该表述当作现状会掩盖真实缺口。
  - 方案：先盘点实际目录树与文档表述的差距，再决定是收敛代码还是收窄文档口径；在施工完成前不把“部分兼容”写成“完全一致”。本批已把 `docs/explain/ref-naming.md` 的“完全一致”改为如实说明目标与现状差距。
  - 状态：[~]

- **测试载荷与生产布局混在一起**
  - 描述：当前 initramfs 把 `hello.wasm`、`wasi_p3.wasm`、各类兼容性探针与测试标记放在 `/bin`，`/init` 位于根，缺少 `/etc`、`/run`、`/var`、`/usr/bin`、`/usr/share` 等 FHS 常见层次；这不是可持续的发行版根布局。
  - 方案：把“最小启动 initramfs 所需布局”与“完整 FHS 根文件系统目标”分开建模，再决定测试载荷归宿（如 `/opt/edgine-test` 或 `/usr/libexec`）。
  - 状态：[X]
  - 详情：RF-3 已把测试可执行程序迁到 `/opt/edgine-test/bin`，测试数据/标记迁到 `/opt/edgine-test/share`；`/bin` 只保留 `eash`、`install`、`fbterm`、`httpsrv`、`wasmrun` 五个生产入口。`/opt/lc1d`、`/opt/lc2d`、`/usr/bin/python3.13`、`/usr/lib/python3.13` 属于动态链接夹具的既有 FHS 路径，保留原位置作为受控例外。

- **安装器已形成自有目录体系**
  - 描述：`src/user/install/src/wizard/config.rs` 与 `deploy.rs` 在目标根下建立 `cfg/`、`app/`、`data/`、`gui/`、`temp/` 等目录，并部署到 `cfg/boot/kernel.bin`、`app/sys/init`、`app/sys/eash` 等路径，和 FHS 的 `/boot`、`/etc`、`/usr`、`/var` 不一致。
  - 方案：将安装器体系列为独立决策点：要么迁到 FHS 路径，要么明确保留为 Edgine 自有布局并修改文档中的“完全一致”口径。
  - 状态：[]

### 目标

- **明确 FHS 合规范围**
  - 描述：区分并分别定标两类目录树：① initramfs 最小启动树；② 安装后的目标根文件系统。对每类明确采用 FHS 3.0 全量、FHS 兼容子集，还是 Edgine 自有布局。
  - 方案：输出一张根目录/二级目录归属表，逐项标注“FHS 必须/可选/Edgine 自有/仅测试载荷”，作为后续审计输入。
  - 状态：[]

- **消除非标准路径与载荷混放**
  - 描述：按定标结果迁移测试载荷、配置目录与安装目标目录；暂不迁移的项必须登记理由和影响面，不能用文档美化代替。
  - 方案：分小批改动 cpio 生成、Makefile 复制规则、init 探针路径、安装器与 QEMU 断言；每批保留旧路径回归或在同批完成全量切换。
  - 状态：[~]
  - 详情：initramfs 侧的 `/bin` 测试载荷清理与基础目录补齐已由 RF-3 完成；安装器 `cfg/app/data/gui/temp` 映射仍待 RF-4。

- **建立可阻断的目录审计**
  - 描述：目录合规不能只靠人工阅读脚本；需要能在宿主侧对 initramfs/安装器生成路径做清单检查，并对文档口径做对账。
  - 方案：新增宿主检查（目录清单、禁止路径、缺失层级、文档声明对账），接入现有七门槛/审计腿；新布局变动同步更新 `docs/explain/ref-naming.md` 等现状文档。
  - 状态：[]

### 现状

- **已沿用 FHS 风格的路径**
  - 描述：`/lib`、`/lib64` 放 loader/libc，`/usr/lib` 放共享库，`/opt/lc1d/override` 放附加测试包；`/dev` 在 cpio 中，`/proc`、`/tmp` 运行时挂载或创建。
  - 方案：保留这些路径与动态链接兼容性基线，不在未评估前改动 loader 搜索链。
  - 状态：[X]

- **当前偏离项**
  - 描述：根目录 `/init` 属 initramfs 约定而非 FHS 系统布局；`/bin` 混入测试探针与非可执行数据；缺少 `/etc`、`/sbin`、`/run`、`/var`、`/home`、`/root` 等标准顶层目录；`/usr` 仅有 `usr/lib`；安装器使用 `cfg`、`app`、`data`、`gui`、`temp` 自有目录。
  - 方案：作为 RF-1 的输入逐项定标，不在立项阶段直接改码。
  - 状态：[~]
  - 详情：RF-3 已消除 `/bin` 测试载荷混放并补入 `/run`、`/var`、`/var/log`、`/var/tmp`、`/usr/share`、`/opt/edgine-test/{bin,share}`；`/init`、`/sbin`、`/home`、`/root` 与安装器自有目录仍按 RF-1/RF-4 口径继续盘点或登记例外。

### 方案

- **先立项盘点，再分批收敛**
  - 描述：先冻结当前 initramfs 与安装器的完整目录清单，避免边改边丢基线；随后按“不影响启动兼容性的低风险项 → 影响脚本/探针的迁移项 → 安装器体系决策”排序。
  - 方案：RF-1 产出现状表与差异表；RF-2 定义目标目录归属；RF-3 以后逐项施工并跑七门槛。
  - 状态：[]
  - 详情：本工程与 LC 线分开记账；按 DECISION-002，RF-1..RF-5 在 LC 线全部收口后再启动，不因本立项阻塞 LC。

- **关联工程：UEFI 原生引导与统一启动标准（UB）**
  - 描述：UB 已按 A 方案落地双架构 EFI stub + UKI、标准 GPT/ESP 与 BLS 条目（`/EFI/Linux/edgine.efi`、`/EFI/BOOT/BOOTX64.EFI|BOOTAA64.EFI`、`/loader/entries/edgine.conf`）；旧 GRUB2 Multiboot2 ISO 与 aarch64 `-kernel` 保留过渡。详见 [uefi-boot-standardization.md](./uefi-boot-standardization.md)。
  - 方案：本 RF 仍只负责用户态根目录与安装器目录布局；RF-2 已定 ESP 挂载点 `/boot/efi` 与 FHS `/boot` 边界。UB-5a 已在 `scripts/make_uefi_disk.py` 导出共享 `boot_manifest`（磁盘/ESP 文件清单 + `/boot/efi` 映射），安装器写入与新安装器存储栈接口待 RF-4/UB-5b 接线。
  - 状态：[~]（UEFI 布局与共享 manifest 已落；安装器写 ESP 与 `/boot` 映射待安装器存储栈施工）

- **优先解决“测试根”与“产品根”混淆**
  - 描述：initramfs 测试根需要短路径与探针载荷，产品根需要可维护的发行版层级；两者混成一个布局会让 FHS 讨论反复摇摆。
  - 方案：方案候选 A：initramfs 保留最小树并明确“测试载荷目录”例外，安装根严格按 FHS 3.0 规划；候选 B：两层都向 FHS 3.0 收敛，用 `/opt/edgine` 或 `/usr/libexec` 收纳自有内容；候选 C：明确 Edgine 自有根布局，仅保留动态链接所需的 FHS 路径。用户已拍板方案 A（见 DECISION-003）。
  - 状态：[X]

### 待办

- **RF-1：冻结 initramfs 与安装器目录现状清单**
  - 描述：从 `scripts/make_initramfs_cpio.py` 和 `src/user/install/src/wizard/` 提取实际目录/文件清单，对照 FHS 3.0 输出差异表。
  - 方案：宿主脚本或人工表；不改任何运行路径。
  - 状态：[]

- **RF-2：定标目标根布局（A/B/C 三案选一）**
  - 描述：确认 initramfs 与安装后根各自遵循 FHS 的程度、例外项及符号链接策略（当前 initramfs 不支持 symlink，usrmerge 需先评估）。
  - 方案：输出决策记录与验收矩阵；写回本册与相关现状文档。
  - 状态：[X]（用户裁定方案 A：安装后目标根采用 FHS 3.0；initramfs 保留最小启动树并登记 `/init` 与测试载荷为例外；`/boot` 放旧引导内核/initrd，`/boot/efi` 挂 ESP，UKI 与 BLS 位于 `/boot/efi/EFI/Linux/edgine.efi`、`/boot/efi/loader/entries/edgine.conf`；usrmerge 与符号链接策略待 RF-3 先补 symlink 能力后评估）

- **RF-3：清理 `/bin` 测试载荷并补齐目标目录**
  - 描述：按 RF-2 结论迁移探针/数据文件，决定是否补 `/etc`、`/run`、`/var`、`/usr/bin`、`/usr/share` 等目录；同步 `Makefile`、cpio、init 探针路径与 QEMU 门禁。
  - 方案：小批提交，保留 fail-closed 断言；每批跑相关 QEMU 与宿主测试。
  - 状态：[X]
  - 详情：cpio 布局新增 `run`、`var`、`var/log`、`var/tmp`、`usr/share`、`opt/edgine-test/{bin,share}` 目录条目；测试探针/数据/标记路径同步到 `Makefile`、QEMU/UEFI/init 门禁与宿主契约测试；WASM P3 夹具内嵌路径同步并重生成 fixture；cpio 自测钉住新增目录与 `/bin` 生产白名单（仅 eash/install/fbterm/httpsrv/wasmrun）。

- **RF-4：处理安装器 `cfg/app/data/gui/temp` 体系**
  - 描述：若选 FHS，映射为 `/etc`、`/usr`、`/var`、`/boot` 等并提供迁移/兼容期；若保留自有体系，明确记录例外并修正文档“完全一致”表述。
  - 方案：先列部署路径映射表，再改 installer 与首启依赖；同步 `docs/explain/ref-naming.md`。
  - 状态：[]

- **RF-5：目录合规审计与文档对账门禁**
  - 描述：新增宿主检查锁定目录清单、例外项、关键 probe 路径与 QEMU 断言计数；检查文档中“完全一致”等声明是否与实现一致。
  - 方案：独立 host test + 接入 `ci/audit.sh full`/`make test-host`；七门槛复跑后收口。
  - 状态：[]

### 决策记录

- **DECISION-001**
  - 描述：先立项登记 FHS 差距，不立即改目录树。
  - 方案：原因是当前正在推进 LC 兼容线，目录迁移会同时影响 cpio、init 探针、安装器与 QEMU 门禁，需先冻结清单并让用户拍板 A/B/C 目标；替代方案“边写代码边定标准”会导致探针路径与文档反复漂移，放弃。
  - 状态：[X]

- **DECISION-002**
  - 描述：RF 施工整体排在 LC 兼容线全部完成之后，LC 未收口前不启动 RF-1..RF-5。
  - 方案：先完成 LC-1、LC-2、LC-3 与 LC 线验收；期间 RF 只保留立项与现有事实记录，不改 initramfs/安装器目录。原因是 LC 批次仍在新增/调整探针与夹具路径，提前迁目录会造成重复改动和门禁漂移。替代方案“与 LC 并行改目录”会增加跨线冲突，放弃。
  - 状态：[X]

- **DECISION-003**
  - 描述：用户拍板 RF-2：采用方案 A（安装后目标根严格按 FHS 3.0，initramfs 保持最小启动树并登记例外），ESP 挂载点定为 `/boot/efi`，`/boot` 保留旧引导路径内核/initrd 产物。
  - 方案：安装器（RF-4）把 `cfg/app/data/gui/temp` 映射到 FHS 路径并在 fstab 写入 `/boot/efi`；UB-5 由 `scripts/make_uefi_disk.py` 的 `boot_manifest` 统一磁盘与 ESP 文件清单，安装器不得另造一套路径；usrmerge 与 `/bin`、`/sbin`、`/lib*` 符号链接策略待 RF-3 先评估 cpio symlink 支持后再定。
  - 状态：[X]

### 变更历史
> 变更历史由 git 提交记录承载，本文档不写日期段。如需追溯，使用 `git log -- <path>` 或 `git blame`。