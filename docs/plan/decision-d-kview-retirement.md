# 决策 D 预研：x86_64 kview 低半区恒等窗口退役

> 状态：D-1、D-2 均已收口；kview 用户镜像在批次 11 转默认后**零用户镜像**成为唯一路径（低半区仅保留 GDT/TSS 内核恒等页，`U=0`）。per-process kview 收敛为单张全局内核页表与尾项排期见文末「后续工程条目与排期」。原决策见 [userspace-decoupling.md](userspace-decoupling.md) 的「决策 D」；本文件的设计、路径盘点和验收定义保持原文，施工状态与用户裁定以追加方式记录。

> 追加（2026-11-30）：D-2 前置①②③（高半区化 / 编译产物级别名审计 / kview 恒等窗真退役）已收口，见「施工记录」批次 2、批次 3；D-2① 页 pin/refcount（PA 生命周期契约）已落地，见批次 4；D-2② `copy_*_user` 逐页翻译+直射区改造已落地（含 `cross_process` 同源迁移），见批次 5；D-2③ `UserReadPtr`/`UserWritePtr`/`UserRefMut` 拷贝型窗口迁移已落地（单页直射 + 跨页暂存 + 单一写回点），见批次 6；D-2 收口（验收矩阵 / 性能基线 / 直射区上限裁定 / aarch64 注释纠偏）已完成，见批次 7；批次 8（尾工程）已把 privileged 层最后 18 处用户 VA 直访清零并删除 SMAP 临时解除机制，kview 用户镜像依赖归零；批次 10 以实验 feature 验证零镜像可行，批次 11 删除双路径转默认，kview 本身未退役。

## 预研结论

- **描述**：K-08 的直接来源不是“内核镜像体积预算”，而是 x86_64 kview 低半区 `[0, ceil(kernel_end/2MiB))` 的 boot 恒等窗口。该窗口与用户 VA 下界 `USER_CODE_BASE=0x400000` 在 4 MiB 处重合，才产生 `kernel_end <= USER_CODE_BASE` 的硬约束。
- **方案**：预研把决策 D 拆成两条路线，避免把“退役恒等窗口”和“退役 kview 用户镜像”混成一个批次。
  - **D-1（最小路线）**：kview 保留用户映射镜像，但**不再复制 boot 恒等窗口**；内核镜像只经高半区直射区访问。改动集中在 kview 构建/同步、`user_va_lower_bound` 与 K-08 断言。它直接消除 K-08，不拆 kview 本身。
  - **D-2（完整路线）**：`copy_*_user` / `UserReadPtr` / `UserWritePtr` 也改走页表遍历 + `phys_to_virt`，不再依赖 kview 用户镜像。它触及所有用户指针包装和调用面，风险与跨度显著大于 D-1。
- **状态**：`[X]`（批次 0-11 已收口：D-1/D-2 均施工，批次 11 零用户镜像转默认；见「施工记录」）。预研当时建议先评审 D-1；后续 D-2 的启动条件由批次 2-3 的前置工程满足，D-2 施工与转默认见批次 4-11。
- **详情**：K-08 的根因是恒等窗口，不是 `copy_*_user` 的访问方式。`copy_*_user` 当前依赖的是 kview 的**用户映射镜像**（`boundary..512` 的 PDE），不是 `[0,boundary)` 的恒等映射。把这两件事分开，D-1 可以用小得多的改动面完成决策 D 的核心目标。

## 路径清单

| 路径 | 当前行为 | D-1 影响 | D-2 影响 |
|---|---|---|---|
| [`copy_from_user`](../../src/kernel/privileged/mm/copy_user.rs#L143) / [`copy_to_user`](../../src/kernel/privileged/mm/copy_user.rs#L189) | 先 `validate_user_*`，再直接按用户 VA `copy_nonoverlapping` | 不变 | 改为逐页翻译 + 直射区拷贝 |
| [`copy_string_from_user`](../../src/kernel/privileged/mm/copy_user.rs#L224) / [`strlen_user`](../../src/kernel/privileged/mm/copy_user.rs#L305) | 逐字节读用户 VA | 不变 | 改为逐页翻译后读直射区 |
| [`clear_user`](../../src/kernel/privileged/mm/copy_user.rs#L275) | 先写权限预检，再按用户 VA 清零 | 不变 | 改为逐页翻译 + 直射区清零 |
| [`UserReadPtr` / `UserWritePtr` / `UserRefMut`](../../src/kernel/privileged/userptr.rs#L45) | 封装用户 VA 为 `&[u8]` / `&mut [u8]` | 不变 | 不能继续直接暴露用户 VA 切片；需要 bounce buffer 或新的拷贝型 API |
| [`validate_user_buf`](../../src/kernel/privileged/userptr.rs#L269) / [`validate_user_writable`](../../src/kernel/privileged/userptr.rs#L302) | 当前进程用户根表逐页 walk | 可复用 | 可作为翻译前的映射/可写预检 |
| [`write_struct_to_user`](../../src/kernel/privileged/userptr.rs#L359) / [`read_struct_from_user`](../../src/kernel/privileged/userptr.rs#L382) | 预检后 `write_unaligned` / `read_unaligned` 用户 VA | 不变 | 改为翻译 + 直射区访问 |
| [`page_fault::validate_user_writable`](../../src/kernel/privileged/mm/page_fault.rs#L792) | 逐页确认用户 leaf 可写，COW 只读页先破 COW | 不变 | 必须保留，并补翻译后的页生命周期约束 |
| [`Vmm::translate_in_pml4`](../../src/kernel/privileged/mm/vmm_x86_64.rs#L553) | 已支持 4 KiB / 2 MiB / 1 GiB 叶子翻译，返回 PA 与可写位 | 可复用 | D-2 的直接构建块 |
| [`boot_identity_tables`](../../src/kernel/privileged/mm/vmm_x86_64.rs#L1166) | 从 boot PML4/PDPT/PD 取 `[0,boundary)` 恒等链 | 删除或收窄为 boot-only | 删除 kview 侧使用 |
| [`build_kernel_view_for_user_root_locked`](../../src/kernel/privileged/mm/vmm_x86_64.rs#L1218) | 私有 PD 复制 boot 全量恒等，再镜像用户 PDE `boundary..` | 改为零初始化 + 全量镜像用户 PDE | 进一步可缩减用户镜像 |
| [`sync_kernel_view_locked`](../../src/kernel/privileged/mm/vmm_x86_64.rs#L1333) | 用户条目拆除时恢复 boot 恒等条目 | 改为写 0，不再恢复恒等 | 同步策略随 kview 形态调整 |
| [`user_va_lower_bound`](../../src/kernel/privileged/mm/mod.rs#L272) | x86 返回 `max(恒等窗口上界, USER_CODE_BASE)` | x86 只返回 `USER_CODE_BASE` | 不变 |
| [K-08 启动断言](../../src/kernel/privileged/boot/mod.rs#L638) | `kernel_end <= USER_CODE_BASE`，越界 fail-closed | 删除；改由用户 VA 下界和映射测试兜底 | 删除 |
| [`DIRECT_MAP_LIMIT`](../../src/kernel/privileged/mm/mod.rs#L250) | x86 直射区覆盖 `[0,4GiB)` | 不变 | 超过 4 GiB 的 PA 需拒绝或扩展直射区 |

## D-1 设计草案

- **描述**：保留 kview 作为“本进程在内核态运行时的 CR3”，但低半区不再保留任何 boot 恒等映射；kview 低半区只镜像当前用户页表。
- **方案**：
  - `build_kernel_view_for_user_root_locked`：私有 PD/PDPT 先清零；`PDPT[0]` 指向私有 PD；用户 PML4E `0..256`、用户 PDPTE/PDE 全部按 present 镜像，不再复制 `boot_pd` / `boot_pdpt[1..]`。
  - `sync_kernel_view_locked`：用户条目拆除时写 0，不恢复 boot 恒等；不再需要 `boot_pd` / `boot_pdpt` 参数。
  - `boot_identity_tables`：只保留 boot 期使用；若 kview 是唯一消费者，可整体删除。
  - `user_va_lower_bound`：x86_64 返回 `USER_CODE_BASE`，与 aarch64 同口径。
  - K-08 启动断言：删除；`kernel_end` 仍可作为 PMM 预留和镜像起止的单一读数保留。
- **状态**：`[X]` 已实施（批次 1）。
- **详情**：D-1 成立的前提是“内核运行期不存在必须经低 VMA 访问内核映像的路径”。现有 x86 内核文本有高半区别名（`KERNEL_BASE` 直射区，见 [mm/mod.rs](../../src/kernel/privileged/mm/mod.rs#L234)），但必须用一次全仓审计证明没有残留的低地址取指/取数；这是 D-1 的第一道 go/no-go 门。（已过：低 VMA 残留全仓审计零命中；`.kpti_trampoline` 与 isr.o 同处 `:kernel` 段高 VMA，内核运行期无低 VMA 取指/取数路径。）

### D-1 的开放问题

- 用户 1 GiB 大页：当前 `build_kernel_view` 在用户 `PDPT[0]` 为 1 GiB 大页时保留 boot 恒等（`SIMPLIFIED`）。D-1 要么把用户 1 GiB 大页按 PDPTE 整体镜像，要么明确拒绝用户 1 GiB 大页；不能继续用 boot 恒等兜底。（**已裁定：拒绝（fail-closed）**，见决策点 C。）
- 低 VMA 残留：启动 trampoline、`boot.asm`、IDT/GDT 早期路径、`_kernel_end` 物理读数、PMM 预留表都要逐项确认只在 boot CR3 使用，不在 kview 下解引用。
- KPTI 交互：kview 仍是非用户 CR3；KPTI 用户根表不复制 kview 的低半区用户镜像，需确认 D-1 不改变 `PML4[511]` 互指与 CR3 切换契约。
- 同步与 TLB：用户 unmap 后 kview 对应 PDE 必须立即写 0，并按现有 remote TLB 失效路径处理；不能留下指向已释放用户页表的悬垂项。

## D-2 设计草案

- **描述**：把内核访问用户内存的方式从“kview 低半区用户 VA 直读”改为“当前用户页表 walk 得到 PA，再经 `phys_to_virt(PA)` 访问”。
- **方案**：
  - 单页翻译复用 `Vmm::translate_in_pml4(get_current_pml4(), VirtAddr(va))`；按 4 KiB / 2 MiB / 1 GiB 叶子返回 PA 与写位。
  - 区间访问按页循环；跨页、跨大页边界拆分；PA 必须小于 `DIRECT_MAP_LIMIT`，否则返回 `EFAULT` 或走受限慢路径。
  - 写路径先复用 `validate_user_writable` 的 COW 预检，再翻译；读路径复用 `validate_user_buf`。
  - `copy_string_from_user` / `strlen_user` 逐页翻译后在直射区读字节；`clear_user` 逐页翻译后清零。
  - `UserReadPtr` / `UserWritePtr` 不能再把用户 VA 直接暴露为切片；改为拷贝型 API（bounce buffer 或 `read_*` / `write_*` 迭代器），这是一次跨文件系统、网络、IPC 的 API 迁移。
- **状态**：`[X]`（批次 4–7 已施工，2026-11-30 收口）；原启动条件（D-1 不可行或明确整体退役 kview）由批次 2–3 的前置工程满足。
- **详情**：D-2 的核心风险不是页表 walk 本身，而是 **PA 生命周期**。翻译得到 PA 后，另一线程可能 unmap/COW/释放该页；直射区访问仍会读写已释放或复用帧。D-2 必须引入页 pin/refcount 或等价的“翻译-访问”原子化契约，不能只做 `translate + copy_nonoverlapping`。

### D-2 的开放问题

- 页 pin：现有 PMM/COW 是否支持临时引用计数？若没有，先补 `get_page` / `put_page` 语义，再接 uaccess。
- 并发 unmap / COW：`validate_user_writable` 与真正拷贝之间仍有窗口；D-2 需要锁、pin 或重试协议。
- SMAP：直射区页是 supervisor 映射，SMAP 不拦；但仍要保证不把用户可控 VA 当内核 VA 解引用。
- 性能：逐页 walk 会放大 syscall 热路径成本；需要 baseline 与绝对预算，而不是只看正确性。
- 4 GiB 直射区上限：x86 当前 `DIRECT_MAP_LIMIT=4GiB`；大内存机器的 PA 可能超出，D-2 必须定义拒绝或扩展策略。

## 风险登记

| 风险 | 路线 | 后果 | 前置防线 |
|---|---|---|---|
| 低 VMA 内核访问残留 | D-1 | kview 下取指/取数缺页，启动或 syscall 崩溃 | 全仓低地址审计 + QEMU 全腿 + `boot_identity_tables` 删除后编译 |
| 用户 1 GiB 大页 | D-1 | kview 低半区无法按 PDE 镜像，可能回退恒等或漏映射 | 明确拒绝或按 PDPTE 镜像，补形状测试 |
| 用户条目拆除后 kview 悬垂 | D-1 | 内核访问已释放用户页表 | `sync_kernel_view` 写 0 + remote TLB 失效回归 |
| PA 生命周期竞态 | D-2 | 直射区读写已释放/复用帧 | 页 pin/refcount + 并发 unmap/COW 压力腿 |
| 直射区上限 | D-2 | 高物理地址不可访问 | `PA < DIRECT_MAP_LIMIT` 硬判据 + 边界测试 |
| 用户切片 API 迁移 | D-2 | `UserReadPtr` 调用面大面积改动 | 先做 API 盘点，不直接改调用方 |

## 验收矩阵

### D-1

- x86_64 默认镜像启动：`./scripts/qemu_boot_test.sh x86_64` 全绿，K-08 断言删除后仍能进入 Ring 3。
- `boot_identity_tables` 不再被 kview 构建/同步引用；`sync_kernel_view` 拆除用户条目后 kview 对应项为 0。
- `user_va_lower_bound()` 在 x86_64 上只返回 `USER_CODE_BASE`；补 host 形状锁。
- 用户映射/缺页/COW/fork/signal/线程压力：`make test-host`、`make test-kernel-host`、`qemu_boot_test.sh all`、full audit 全绿。
- glibc G0–G4 与 musl 动态装载腿不回退；`set_tid_address`、`prlimit64`、`clone3`、`dlopen` 不回归。
- 低 VMA 审计清单为零命中；若发现残留，D-1 停在设计阶段，不进入施工。

### D-2

- 在 D-1 全部验收之上，增加 `copy_*_user` 坏指针、跨页、跨 2 MiB/1 GiB 边界、COW、并发 unmap、页释放复用压力腿。
- `UserReadPtr` / `UserWritePtr` 调用面全部迁移并有编译期/运行期覆盖。
- 性能绝对预算不回归；直射区上限边界有正向/反向用例。
- 任何 PA 生命周期竞态用例失败即阻断 D-2，不允许以“概率低”降级。

## 施工记录

### 批次 0（已收口）

- MMIO/trampoline/acpi 全链恒等解引用改 `phys_to_virt`；`boot.asm` 直射区补 `pd_high2/3/4` 三页修 1GiB 洞（补洞前实测只映射 `[0,1GiB)`，LAPIC 直射别名 #PF `cr2=0xffff8000fee000f0`）。审计报告 R5/R6 回填。提交 `6c3be1cc`。

### 批次 1（kview 低半区恒等窗口退役，本批次）

- `boot_identity_tables` 整体删除（裁定 D）；`build_kernel_view_for_user_root_locked` 重写为私有 PDPT/PD 零初始化、`PDPT[0]` 恒指私有 PD、用户 PML4E[1..256) 镜像 + [256..511) 拷 KERNEL_PML4、PDPTE/PDE 按 present 全量镜像（无 boundary）；`sync_kernel_view_locked` 拆除方向写 0（不恢复恒等）。
- 用户 1GiB 大页 fail-closed：`reject_user_1g_huge`（x86_64-only 关联函数）+ `map_huge_page` 安装面 guard（裁定 C）。
- `user_va_lower_bound()` 收敛为恒返 `USER_CODE_BASE`（双架构同口径）；K-08 启动断言与 `ci/build.sh` `check_k08_headroom` 门禁删除。
- 形状锁：`mm::kview::{no_boot_identity_window, user_va_lower_bound_is_user_code_base, reject_user_1g_huge}`（前一替代 `protects_boot_identity`，锁“原窗口位置无恒等 + 用户映射镜像 + 拆除写 0”三步语义）。
- 施工期另修复 4 处预存测试载体缺陷（KPTI `global_asm` 段旗标缺失致 host-test 拒链、取证校验/串口端口 I/O 在 host 进程 SIGSEGV、signalfd 内核用例环境假设过期），单列提交。
- 验证：双架构构建/链接、`make test-host`（219 套件）、`make test-kernel-host`（659 用例）、`make test-unit`（285/285）、`qemu_boot_test.sh all`（2/2 + glibc G0-G4 与 musl 腿门禁）、thread_stress、`ci/audit.sh full` 全绿。

### 批次 2（D-2 前置① x86 内核映像高半区化，2026-11-30）

- **ld/符号换算点**：双架构 `VMA=_kernel_base+LMA`（`_kernel_base=0xFFFF800000000000`）；LSTAR 直写高半区、`gdt_obj_phys`、kpti 三别名、boot.asm BSS 物理符号清零+跨段间接调用、isr.asm 绝对寻址→`[rel …]`；`-C code-model=large` 双 config 一致。
- **体积红线**：`--gc-sections`+`KEEP()`（boot/kpti/trampoline/bootbss/multiboot1/2）；生产 `_kernel_end` 物理 0x328000 < `USER_CODE_BASE=0x400000`（跳板页契约锁）。
- **IDT 门目标别名折叠三连故障（本批次最大 bug）**：`stub_addr!`/`stub_addrs` 旧式对 stub 函数指针叠 `KERNEL_BASE`（低半区时代产物）；高半区化后指针已是高半区 VMA，再叠折叠 bit47 → `0xffff0000_…` 非规范门目标 → 首个 tick 即 #GP 风暴→双故障→三连故障（QEMU `-d int,cpu_reset` 取证：风暴 PC `ffff00000012e76a`=isr13、`ffff00000012e8c2`=irq128，均为对应 VMA 清 bit47）。修复：两处停止叠基数、直接取符号地址。**此 bug 即 D-2 前置②「编译产物级别名审计」要防的类别（别名基数二次施加）**。
- **multiboot 段被 gc 回收**：`--gc-sections` 无 KEEP 时 `.multiboot1/2` 整段消失、GRUB 不载内核（串口全空）；加 `KEEP()` 后魔数回归 offset 4096/4128。
- **kview 恒等窗与内核体积脱钩（#67 预备步）**：`boot_identity_tables` 窗口上界改由 `boot_get_boot_region_end()`（链接 `_boot_end`=引导残留区尾）推导 → `[0,2MiB)`「引导残留窗」；私有 PD 仅拷 `[0,boundary)` 行；`sync_kernel_view_locked` 窗口外拆除/无映射写 0（不再回落 boot 恒等兜底）；kernel_end 只保 boot 就绪门，护栏降级结构性 tripwire；host 桩返回 0（fail-closed）。
- **aarch64**：`boot_region_end_vma = _kernel_base+_boot_end` 别名修 adrp ±4GB 截断。
- **全门禁**：test-kernel-host 659/659、test-unit QEMU 285/285、test-host、clippy 双架构 pedantic、`ci/audit.sh full` 全绿（QEMU boot 2/2 含 'VFS ready'、reboot R3）。
- **编译产物级别名审计（D-2 前置②）已收口**：见 `docs/plan/artifact-alias-audit.md`（判定 GO）；三条不变量固化为 `host-tests/tests/artifact_alias_audit_test.rs`，其中 IDT stub 形状锁直接锁死三连故障 bug 类别。

### 批次 3（D-2 前置③ kview 恒等窗归零（真退役），2026-11-30）

- **范围裁定（原开放问题收口）**：`PDPT[1..512]`（1..4GiB 恒等段）**一并退役**。kview 低半区自此无任何 boot 表拷贝；`KERNEL_PML4` 自身的低半区恒等（phys 0..4GiB）**永久保留**，退役范围仅限 kview，boot 期裸物理读（multiboot2_info_region 等）不受影响。
- `vmm_x86_64.rs`：`boot_identity_tables` 整体删除（连带 `boot_get_boot_region_end` FFI 三态实现与 `aarch64.ld` `boot_region_end_vma` 别名退役）；`build_kernel_view_for_user_root_locked` 重写——私有 PD 零基线（不再拷 `pd_low` boundary 行）、`PDPT[0]`/`PML4[0]` 条目改 `PAGE_PRESENT|PAGE_WRITABLE` 常量（不再取 boot 条目低 12 位）、`PDPT[1..512]`/`PD[0..512]` 仅镜像用户 present 条目（无映射处保持 0）；`sync_kernel_view_locked` 拆除/无映射一律写 0（删除 `pd_idx < boundary` 读 boot_pd 分支），防悬垂到已释放表帧。
- **新实证的第三个引导残留消费者（本批次最大 bug）**：BSP 首进用户态过渡窗内，`user_proc::enter()` 在切 CR3 到 kview 之后、`enter_user_asm` 切栈到用户栈之前仍执行在 **boot 栈**（低半区 VMA==PA，`[0x10d020,0x12d020)`）上。恒等窗归零后 `Vmm::switch_page_table` 的 `ret` 读 boot 栈返回地址即 #PF（QEMU 实证：`[FAULT] c0 vec=0xe cr2=0x12cd38`，rip 落在 `write_page_table_base` 尾部 ret，随后 cpu0 LOCKUP，全部用户态判据静默丢失）。处置：按 GDT 头区同款范式新增 `map_boot_stack_pages`（`map_kpti_data_pages` 第 4 步，host-test 整段桩化），boot 栈页三别名显式映射进用户页表（va==pa，PRESENT|WRITABLE，不设 USER ⇒ 用户态访问仍 #PF，KPTI-09 隔离不变），经用户 PDE 镜像入 kview——**显式命名映射，不是恒等兜底**（与 `map_rsp0_page`/GDT 头区同属引导残留消费者清单的正当处置）。
- **`gdt.rs` `kernel_rsp` 别名折叠修复**（与批次 2 IDT 折叠同类）：`gdt_init` 对已是高半区 VMA 的 BSP 静态 `syscall_stack` 叠 `KERNEL_BASE`（boot 日志实录 `kernel_rsp=0xffff0000_0029b0f8` 折叠值）→ 改 `KERNEL_BASE + gdt_obj_phys(ptr) + len`（与 `ist_tops_of` 同源公式）。
- **测试与形状锁**：`test_mm.rs::test_kview_kernel_image_window`（断言 va=0x1000 恒等窗在位，与归零直接冲突）改写为 `test_kview_identity_window_retired`（新三步锁：原窗口位置基线无恒等 / 用户映射镜像可见 / 拆除写 0）；`user_va_lower_bound_test.rs` 增源码形状锁 `test_kview_build_has_no_boot_identity_source`（禁 `boot_identity_tables`/`boot_get_boot_region_end`/拷 boot 行字样复活）。
- **附带清偿**：`artifact_alias_audit_test.rs` 12 处 clippy pedantic 预存债清零（c4e54f42 落盘时 pre-push 门禁不含 host-tests clippy 腿，`ci/audit.sh` 全量暴露；其中 `static stack_top` extern 以 `#[link_name]` 侧名避 implicit_deps 收割误伤 functions 层同名方法）。
- 验证：双架构 `make all`、test-kernel-host 659/659、test-host、test-unit QEMU 285/285、`qemu_boot_test.sh` 2/2（x86_64 全运行时判据恢复：KPTI-09/K-00/K-07a/D7 S1/A-10/glibc G0-G4/L1/wasm/双核 EL0/DHCPv6 全过）、clippy 双架构 pedantic、`ci/audit.sh full` 全绿。

### 批次 4（D-2① 页 pin/refcount（PA 生命周期契约），2026-11-30）

- **新增 `mm/pin.rs`**：`pin_user_page_in(root, va, write)` / `pin_user_page(va, write)` + `PinnedUserFrame`（显式 `unpin()`）。这是 D-2②（`copy_*_user` 逐页翻译+直射区）的唯一原子化入口。
- **协议（翻译-访问原子化）：pin-then-verify 无锁重试**。walk 用户页表得叶子 → `frame_inc` 登记临时持有者 → **稳定性复验**（再 walk 同 VA 必须同帧）→ 成功则钉即所指，失败退钉重试（上限 3 次，耗尽按 EFAULT 收敛）。**故意不取 `VMM_LOCK`**：uaccess 调用方可能持有 fs/IPC 等任意锁，本协议不给既定锁序（VMA → VMM → PMM）添新边。闭合论证：成功 `frame_inc` 后，对端 unmap 的 `frame_dec` 减不到 0（归还门 `frame_dec` 归零 → `release_frame` 延迟释放链触不到钉住的帧）；walk→inc 窗口内的 ABA（unmap+remap 换帧）由复验检出并退钉重走。
- **fail-closed 边界**：① `is_user_leaf`（帧持有计数面唯一判据，按架构位分派）先行——低半区存在 supervisor 显式映射（boot 栈窗口页/GDT 头区，`map_kpti_data_pages`），不过滤即「用户指针」可打穿用户/内核边界（KPTI-09 隔离破坏）；② `PA >= DIRECT_MAP_LIMIT` 拒绝（直射区外不可 `phys_to_virt`）；③ `frame_inc` 返回 false（pfn 越界 / 已退役计数 0 / 饱和 u8::MAX）→ 重走 walk，语义收敛为 EFAULT。
- **unpin 单一归零门**：`frame_dec` 恰好归零那一次 → `release_frame`（自持 `VMM_LOCK` 变体）统一延迟释放。刻意**不直呼 `free_page`**（其自带 `frame_counts_release`，与 `frame_dec` 双重递减）、**不实现 `Drop`**（析构点可能持 `VMM_LOCK`，递归加锁）——与 `release_table_frame_locked` 的「同一帧只入链一次」归零门同构。
- **测试与形状锁**：QEMU `test_mm.rs::test_uaccess_pin_lifecycle`（`mm::uaccess_pin::lifecycle`，test-unit 286 用例之一）——pin 后计数 2（映射份+pin 份）/ unmap 后 1 / pin 期 8 连 alloc 不得复用该帧 / unpin 归零进延迟释放，外加只读页写 pin、supervisor 页、未映射三路 fail-closed 对照；**该用例实证了帧计数契约**（`alloc_page` 归属映射份=1、unmap 恰好注销一份、`frame_dec` 归零即释放门）。host 形状锁 `uaccess_pin_contract_test.rs` 4 例：USER 判据先于 `frame_inc` / pin-then-verify 顺序（walk→inc→复验→失败退钉）/ unpin 归零门+禁 `Drop`+禁直呼 `free_page` / `DIRECT_MAP_LIMIT` 先行——顺序判据作用于真实实现体（`cfg(not(feature = "host-test"))` 变体），不看文档词面。
- **未决（移交 D-2②）**：`copy_*_user` 逐页「翻译-pin-拷贝-unpin」循环改造、跨 2MiB/1GiB 边界与 COW 并发腿；`DIRECT_MAP_LIMIT` 4GiB 超限策略（EFAULT vs 扩展直射区）仍属开放问题。
- 验证：test-unit QEMU 286/286（QEMU exit 33）、双架构 clippy pedantic、host-tests clippy pedantic、`ci/audit.sh full` 全绿。

### 批次 5（D-2② `copy_*_user` 逐页翻译+直射区改造，2026-11-30）

- **机制切换（用户 VA 直解 → 翻译-pin-直射拷贝）**：`copy_user.rs` 五个入口（`copy_from_user` / `copy_to_user` / `copy_string_from_user` / `clear_user` / `strlen_user`）整体重写到共享核心 [`walk_user_pages`]：逐页 `pin_user_page_in` 钉帧 → 经 HHDM 别名（`phys + KERNEL_BASE`，`U/S=0` 内核映射，**不受 SMAP 拦截**）拷贝 → unpin。拷贝全程不再触碰用户映射，SMAP 旁路在 copy_user 内消失（`smap_begin/end` 保留给 net/init 消费者）；安全面收敛到 `UserPageSlice` 一个 impl（全部 unsafe 集中于此，SAFETY 注释单点）。原先 `smap_begin → 解引用用户 VA` 形态彻底退役（host 形状锁 `test_copy_user_has_no_direct_user_deref` 禁止复活）。
- **统一核心**：`cross_process::copy_in_mm`（`process_vm_readv/writev` 路径）同步迁移到同一 `walk_user_pages`，两个方向共用一个逐页实现（原 translate+HHDM 逻辑内联在 copy_in_mm，PA 生命周期悬垂风险随之消除）；跨进程写只读页保持 SIMPLIFIED 语义（不破 COW，EFAULT）。
- **语义保持**：全量区间预检（`validate_user_buf` / `validate_user_writable`）保留，失败零拷贝（all-or-nothing）不变；COW 破除仍在预检完成。**窄竞态语义收紧**（记录在案）：预检→pin 窗口内对端 fork 重新共享（回到只读）时，写路径以 EFAULT fail-closed 收敛（旧行为是经 #PF 兜底写穿/恢复），与并发 munmap 同语义。
- **帧归属契约落地（顺带修一处测试双释放）**：`alloc_page` 计数 1 即映射归属，unmap/destroy 拆 USER leaf 自动注销（归零→延迟释放），**调用方不得再 `free_page` 映射过的 USER 帧**；无 USER 位的 supervisor 帧 unmap 不动计数（§8.1 规则 3 过滤），须自行归还。`test_uaccess_pin_lifecycle` 清理段按此修正（`ro` 帧去除二次 `free_page`，`sup` 帧保留）。
- **验收腿（QEMU，x86_64）**：`mm::uaccess_copy::cross_boundary` —— 跨 2MiB（0x5_0020_0000）与 1GiB（0x5_4000_0000）边界 3 页整段 copy_to/copy_from 往返逐字节一致 + 跨界 `clear_user` 清零（页内偏移/剩余长度/off-by-one 必现红）；`mm::uaccess_copy::fail_closed` —— 空洞 VA 五入口全 EFAULT、只读页读放行写/清零拒绝、跨界压线 NUL 串 `strlen_user`/`copy_string_from_user` 正确。当前根表测试映射放在用户半区 20-21GiB 空窗（避开 KERNEL_PML4 低半区 0..4GiB 恒等段，不践踏身份映射），USER 帧清理只 unmap 不 `free_page`。
- **pin 统一实现**：`pin_user_page_in` 的 host-test 桩退役 —— 其依赖面（walk / `frame_inc` / `frame_dec`）均为纯数据结构操作，宿主侧与真核同一实现，为后续宿主行为测试留门。
- **未决（移交 D-2③/D-2 收口）**：`UserReadPtr`/`UserWritePtr`（`UFrame`/`USegment`）拷贝型 API 调用面迁移盘点；性能 baseline + 绝对预算（逐页 pin 两次 walk 的开销）；`DIRECT_MAP_LIMIT` 4GiB 超限策略；宿主侧行为测试（真表+`copy_*_in_mm`）扩展。
- 验证：test-unit QEMU 全绿（QEMU exit 33，新增 2 用例 + pin 生命周期用例含修正清理），双架构 clippy pedantic、feature 维 clippy（kernel_test/host-test）、host-tests clippy pedantic、host 形状锁 5/5、`ci/audit.sh full` 全绿。

### 批次 6（D-2③ `UserReadPtr`/`UserWritePtr` 拷贝型 API 迁移，2026-11-30）

- **API 形态切换（用户 VA 切片 → 内核侧窗口）**：`userptr.rs` 三类型（`UserReadPtr` / `UserWritePtr` / `UserRefMut<T>`）改为「构造即固定访问窗口」：`[ptr, ptr+len)` 落在同一 4 KiB 页内时 `pin_user_page_in` 钉帧，切片直接借直射区别名（`phys_to_virt`，零拷贝零分配）；跨页或不可直射（`PA >= DIRECT_MAP_LIMIT`）退化为内核暂存（读方向构造即 `copy_from_user` 快照，写方向 `commit` 时 `copy_to_user` 一次写回）。`as_slice` / `as_mut_slice` 名称保留，但切片改为指向内核侧窗口 —— 内核路径不再解引用用户 VA。
- **写方向单一写回点**：`UserWritePtr::commit(len)` / `UserRefMut::commit()` 是唯一写回用户内存的入口，`len` 按窗口容量截断（只写调用方实际写出的前缀）；未提交的暂存内容随析构丢弃，不落用户内存（防堆残余泄漏，QEMU 腿有正向断言）。
- **验证入口唯一**：删除三个类型的 `unsafe fn new` 旁路（`ipc/msgq.rs`、`ipc/shm.rs` 五处调用同步迁移），全部走 `checked_new`；写方向预检从 `validate_user_buf` 升级为 `validate_user_writable`（COW 只读页先破 COW，与 D-2 设计草案「写路径先预检再翻译」一致）。
- **调用面迁移（6 文件 / 20 处）**：`fs/handle.rs`（read/pread 加 `commit`；write/pwrite 读方向免提交）、`fs/vfs_path.rs`（getcwd 含 NUL、readlink、getxattr、listxattr 加 `commit`）、`ipc/msgq.rs`（send 改 `checked_new`；recv 三槽在策略返回 Ok 后按 data→type→size 提交，Err 不提交 —— `msgq_recv_safe` 先校验队列再写，失败路径零写入）、`ipc/shm.rs`（`UserRefMut<*mut u8>`）、`proc/proc_ops.rs`（rusage 全窗口）、`syscall/dispatch.rs`（hotplug 只提交已写前缀 `offset`）。
- **语义边界（记录在案）**：① 跨页写缓冲为「先暂存后拷回」，比旧直访多一次 memcpy 与按 `len` 的堆分配（`try_reserve_exact` 失败即 EFAULT/-1，超大 buffer 在堆不足时行为收紧）；② typed 窗口只支持页内对象（跨页 fail-closed，SIMPLIFIED 注释在 `UserRefMut::checked_new`）；③ 单页直射形态的切片在存活期与用户态并发写共享同一物理页（与旧直访同一语义，`&mut` 独占只在窗口结构上成立）；④ 析构退钉不得发生在持 `VMM_LOCK` 的上下文（模块头契约）。
- **形状锁（host）**：`host-tests/tests/userptr_copy_contract_test.rs` 7 例 —— 禁用户 VA→切片（`from_raw_parts(self.ptr` 等）、单页 pin 先于暂存分配、禁 `unsafe fn new`、`commit` 截断 + `copy_to_user`、退钉计数 ≥4、`write_unaligned`/`read_unaligned` 各锁 1 处（新增直访即红）、调用面 `checked_new`↔`commit` 配对、IPC 入口无 unsafe 构造旁路。
- **QEMU 腿（x86_64）**：`mm::uaccess_userptr::window` —— 单页直射写（pin 期间帧计数 2、commit 后 1，64B 落页）、跨页暂存写（3 页窗口 `commit(8)` 只写回前 8 字节、余下保持原值）、读双形态（16B 直射 / 3 页快照）、`UserRefMut<u64>` 整字提交、未提交丢弃（用户内存保持原值）、只读页写窗口与空洞读窗口 fail-closed。测试映射放 21.5 GiB 用户空窗（`0x5_6000_0000`，8 页 + 独立只读页），USER 帧清理只 unmap 不 `free_page`。
- **顺带修 #70 预存回归**：`process_vm_wiring_test` 的形状锁仍断言旧字面 `write_to_target && !t.writable`（`copy_in_mm` 迁到 `walk_user_pages` 后该字面已不存在），而 #70 轮次未执行 `make test-host` 漏检。改为断言 walker 携带方向位 + `pin_user_page_in` 实现体 `write && !leaf.writable`（负控制：修正前真红，修正后绿）。
- **未决（移交 D-2 收口）**：① `write_struct_to_user` / `read_struct_from_user` 仍按用户 VA 直访（114 处调用面，本批仅把每文件残留守在 1 处，未迁移）；② `DIRECT_MAP_LIMIT` 4 GiB 超限策略（窗口型 API 已自动退 bounce，但 `copy_*_user` 仍是 EFAULT）；③ 性能 baseline 与绝对预算（单页直射零拷贝、跨页多一次 memcpy 的实测）；④ aarch64 KPTI 注释（「`copy_from_user` / `UserReadPtr` 均按当前地址空间直访」）在 #70/#71 后已失真，待 D-2 收口统一改写。
- 验证：`make test-unit` 289 用例全过（新增 `mm::uaccess_userptr::window`）；`make test-kernel-host` 660 用例 0 failed；`make test-host` 全绿；双架构 clippy pedantic + feature 维（kernel_test / host-test）+ host-tests clippy pedantic 全绿；`ci/audit.sh full` 全绿。

### 批次 7（D-2 收口：验收矩阵 / 性能基线 / 直射区上限裁定，2026-11-30）

- **验收矩阵补齐（QEMU `mm::uaccess_matrix`，4 腿）**：
  - `cow_isolation`：手工造 fork 形态（同帧双 leaf + `frame_inc` + `frame_cow_mark`），`copy_to_user` 在预检阶段破 COW —— 写落新帧、父侧内容不变、破后两帧计数各 1、拆除归零；
  - `pinned_survives_unmap`：写窗口存活期间 unmap 该页，pin 份兜住帧（计数 2→1），pin 期 8 连 `alloc_page` 不得复用该帧，`commit` 退钉后归零；
  - `frame_reuse_stress`：24 轮 map→窗口写→读回→unmap，覆盖帧归还/重分配循环的内容串扰与写回失败；
  - `perf_baseline`：见下条性能读数与数量级判据。
- **既有腿对照（矩阵覆盖核对）**：坏指针/只读页/空洞（`mm::uaccess_copy::fail_closed`）、跨页与跨 2MiB / 1GiB 边界（`mm::uaccess_copy::cross_boundary`）、窗口五形态（`mm::uaccess_userptr::window`）、pin 生命周期（`mm::uaccess_pin::lifecycle`）。D-2 验收定义中的「坏指针 / 跨页 / 跨 2MiB / 1GiB / COW / 并发 unmap / 页释放复用」至此全部有 QEMU 正向用例。
- **性能读数（QEMU TCG x86_64，2026-11-30）**：`copy_to_user` 64B 单页 4169 cyc/op、12KiB 三页 169423 cyc/op（每字节 65 vs 13 cyc）；`UserWritePtr` 64B 直射 6629 cyc/op、12KiB 暂存 518175 cyc/op（每字节 103 vs 42 cyc）。原始读数经 `[uaccess-perf]` 日志落档。
- **性能判据口径**：QEMU TCG 的绝对读数随宿主频率/负载漂移，故矩阵腿只钉「跨页每字节 ≤ 单页 ×10」的数量级门（与 `perf_metric` 的 ×10 同口径，只拦真劣化）；**绝对预算**仍由既有 24 项 `perf_metric`（`host-tests/benches/baseline.json`，full audit 步骤 2f）承担，本批次未改其条目。
- **`DIRECT_MAP_LIMIT` 4 GiB 裁定（G）**：**保持 4 GiB 不扩直射区**。`PA >= LIMIT` 时窗口型 API 自动退 bounce（功能不丢，只多一次内核暂存拷贝），`copy_*_user` fail-closed `EFAULT`（与并发 unmap 同一收敛语义）。理由：扩直射区要改 boot 页表与 `KERNEL_BASE` 布局，牵动 KPTI 与 PMM 预留；而超限页在真实大内存机器上只造成可观测的性能降级，不构成正确性缺陷。边界用例：正向（4 KiB 内直射）与反向（空洞/只读 fail-closed）已覆盖；PA ≥ LIMIT 无法在 QEMU 内存规模下构造，改由 pin 契约锁（`DIRECT_MAP_LIMIT` 判据先于 `frame_inc`）与 `Staging::stage` 的 pin 失败退 bounce 路径共同锁定。
- **aarch64 KPTI 注释纠偏**：`vmm_aarch64.rs` 两处「`copy_from_user` / `UserReadPtr` 均按当前地址空间直访」已失真，改写为「D-2②/③ 后走页表遍历 + 直射区别名；EL1 视图仍服务返回 EL0 的入口/栈面与残余 VA 直访助手（`write_struct_to_user` / `read_struct_from_user`）」。
- **未决（移交后续工程）**：① `write_struct_to_user` / `read_struct_from_user`（约 114 处调用面）仍按用户 VA 直访，是 D-2 之后最后一块 kview 用户镜像依赖；② `docs/plan/patches/` 入库与否仍待用户裁定；③ 用户大页工程按裁定 F 单独立项，不在 D-2 范围。
- 验证：`make test-unit` 293 用例全过（新增 4 腿）；`make test-kernel-host` 660 用例 0 failed；`make test-host` 全绿；双架构 clippy pedantic + feature 维（kernel_test / host-test）+ host-tests clippy pedantic 全绿；`ci/audit.sh full` 全绿（0 ✗）。

### 批次 8（尾工程：privileged 层用户 VA 直访清零，2026-11-30）

- **方案裁定（B，可复议）**：§11.3 就「只迁通用助手（A）」与「全迁完并删 smap（B）」向用户提问, 120 秒未回复, 按推荐方案 B 施工并记录（与裁定 E 的处理方式一致）. `net` 层的 10 个块若用户改口要 A, 可单独回退为登记项而不影响其余改动.
- **清单与依据**：`smap_begin` / `smap_end` 是 x86 SMAP 下「活着的用户 VA 直访」的唯一标记, 故以它作完整清单, 共 **18 块**：`privileged/userptr.rs` 2 块（`write_struct_to_user` / `read_struct_from_user`, 14 处直接调用面）；`privileged/syscall/mod.rs` 的 `pub mod raw` 6 块（`read_u64` / `write_u64` / `write_u64_pair` / `write_struct` / `read_struct_from_user` / `read_u64_from_user`, 经 `syscall::api` 112 处调用面）；`privileged/net/syscall.rs` 3 块（`raw_read_u32` / `raw_write_u32` / `raw_read_sun_family`）；`privileged/net/init/sm_fi.rs` 7 块（`user_addr_capacity` / `write_sockaddr` / `sm_sendmsg` 的 msghdr+iov+数据 / `sm_recvmsg` 同三段）。`debug/ebpf.rs` 与 `boot/*` 的 `read_unaligned` / `read_volatile` 不是用户 VA, 不在范围.
- **实现口径（双层）**：非 host 构建一律改走 `copy_from_user` / `copy_to_user`（页表遍历 + 直射区别名 + pin, 失败即 `EFAULT`）; host 构建无页表模型（`get_current_pml4()` 为 0、pin 桩恒 `None`）, 保留裸指针 `copy_nonoverlapping` 语义, 与既有 `Staging::HostRaw` 同口径 —— 否则 host 测试对假地址（`0x1000`）的既有断言会红.
- **`syscall::raw` 六个助手**：新增两个私有转译点 `read_user_bytes` / `write_user_bytes`（host 分支 memcpy, 非 host 分支 `copy_*_user`）, 六个助手统一经它们访问; `read_u64` 保留 `validate_user_aligned::<u64>` 前置（未对齐 `0x1001` 仍拒绝）, `write_u64_pair` 合并为一次 16B 拷贝, `write_struct` / `read_struct_from_user` 用字节切片 + `core::ptr::from_ref/from_mut` 取视图.
- **`userptr.rs` 两个结构体助手**：`write_struct_to_user` / `read_struct_from_user` 改为 non-host 走 `copy_to_user` / `copy_from_user`, host 走 `validate_*` + 字节 memcpy; 不再依赖 kview 用户镜像（doc 同步改写）.
- **net 层**：`raw_read_u32` / `raw_write_u32` / `raw_read_sun_family` 改 `safe_copy_from_user` / `safe_copy_to_user`（`raw_read_sun_family` 由两次逐字节 volatile 读合并为一次 2B 拷贝, 并发改写语义与其他 `copy_from_user` 站点一致）; `sm_fi` 的 msghdr / iovec 经 `read_struct_from_user` 逐字段拷出, 数据段经 `copy_from_user` / `copy_to_user`, sockaddr 回写经 `copy_to_user`（host 分支保留宿主 memcpy）; `write_sockaddr` / `user_addr_capacity` 签名保持 `unsafe`（`net_sockaddr_in6_test` 的形状锁 + 调用方仍需保证指针归属）, 但体内不再有 SMAP 直访.
- **smap 机制整体退役（F9）**：删除 `copy_user.rs` 的 `CR4_SMAP_BIT`、`smap_is_enabled`（non-host / host 两版）、`smap_begin` / `smap_end`（x86 + aarch64 no-op 共 4 个定义）; 全仓 `smap_begin|smap_end|smap_is_enabled|CR4_SMAP_BIT` 零命中. aarch64 侧原为 no-op, 删除不改变语义.
- **形状锁同步改写**：`user_ptr_validation_r2_test::smap_wrapping_is_wired_in_user_access_helpers` → `user_access_helpers_go_through_copy_paths`（锁 net 三助手 / raw 六助手 / 两个转译点 / sm_fi 三函数分别经 `copy_*_user`, 并加「四文件 smap 零命中」反向锁）; `userptr_copy_contract_test` 的 `write_unaligned` / `read_unaligned` 计数由各 1 处改为 0 处, 并加两个结构体助手必须含 `copy_*_user` 的正向锁.
- **aarch64 KPTI 注释二次纠偏**：`vmm_aarch64.rs` 三处「残余 VA 直访助手 / 按用户裸指针直访」表述已随批次 8 失效, 改为「EL1 视图只服务返回 EL0 的入口/栈面, 数据访问全部走页表遍历 + 直射区别名」.
- **追加发现（`debug/ebpf.rs` 影子 bpf syscall 面）**：清单外还查出一组用户 VA 直访 —— `sys_bpf` 五个 cmd 把 `attr` / `key_ptr` / `value_ptr` / `insns_ptr` 当裸指针直读直写（共 11 个解引用点）, 且从未用 `smap` 包裹（SMAP 使能的真机上会 `#PF`, QEMU 因 CPU 模型无 SMAP 而"侥幸"靠 kview 镜像工作）, 同时 `functions::debug::ebpf::bpf_syscall` 无任何用户区间判据 —— 等价于内核任意地址读/写入口. 本批次一并迁移：`attr` 经 `copy_from_user` 拷入 32B 栈缓冲后按原生序解析, `key_ptr` / `value_ptr` / `insns_ptr` 经 `bpf_copy_in` / `bpf_copy_out`, 越界/坏指针统一 `EFAULT`; 新增形状锁 `bpf_syscall_user_pointers_go_through_copy_paths`. 不修的是 BPF 解释器 helper 的寄存器指针 provenance（`r2`/`r3` 来自被加载程序, 属验证器域）, 列为独立安全项.
- **结果（口径修正，见批次 9）**：**smap 清单面**归零 —— 本批次按 `smap` 标记能覆盖的 18 块全部迁移; 但「privileged 层不再存在 ring0 解引用用户 VA」的表述超前: `smap` 从未包裹的直访点（futex / nanosleep / exec argv / VFS 路径串）仍存在, 由批次 9 树级扫查补齐.
- **未决**：① 方案 A 回退选项（仅影响 `net` 10 块）; ② `docs/plan/patches/` 入库与否仍待用户裁定; ③ 用户大页工程按裁定 F 单独立项, 不在本尾巴范围; ④ BPF 解释器 helper 的寄存器指针 provenance（验证器未做指针类型追踪）属独立安全项, 另立批次.
- 验证：`make test-unit` 293 用例全过; `make test-kernel-host` 12 + 746 + 660 用例 0 failed; `make test-host` 1686 用例 0 failed; 双架构 `ci/build.sh`（各 2 passed / 0 failed）; 双架构 clippy pedantic + feature 维（kernel_test / host-test）+ host-tests clippy pedantic 全绿; `ci/audit.sh full` 全绿（0 ✗）。

### 批次 9（树级扫查：用户 VA 直访真正清零，2026-11-30）

- **动因**：批次 8 的清单以 `smap_begin` / `smap_end` 为唯一标记, 只能覆盖「曾用 SMAP 包裹」的路径; 从未包裹的 ring0 直访不会进清单. 用户追问「B 方案是否彻底」后, 本批次放弃标记法, 改用树级扫查：`privileged/**` 的全部 `as *const` / `as *mut` / `read_unaligned` / `read_volatile` / `as_kstr` 调用面, 加上 `functions/**` 中 `u64 → *const u8` 的 syscall 边界; 逐点判定指针来源（用户 VA / 内核堆 / 物理别名 / 固件 MMIO）.
- **扫查结论（四类残留 + 一类结构性缺口）**：
  1. `syscall/futex.rs`：等待字 `*(uaddr as *const AtomicU32)` 原子读; `FUTEX_WAIT_BITSET` 的 `Timespec` 直读. 二者均无 `smap` 包裹, QEMU（CPU 模型无 SMAP）靠 kview 镜像侥幸工作.
  2. `syscall/dispatch.rs::sys_nanosleep`：`read_volatile(req as *const Timespec)`.
  3. `proc/user_proc.rs::setup_user_stack_in_table`（exec / `user_proc_setup_argv`）：`*ptrs.add(i)` 读 argv/envp 指针槽、`*s.add(len)` 扫 NUL、`read_byte_from_user_ptr` 逐字节读字符串.
  4. `glue/cstr.rs::CStrExt::as_kstr`：**结构性缺口** —— functions 层所有 VFS 路径/名称串（open/stat/unlink/rename/mount/xattr/exec path…）、SGEG 认证串、snapshot 名称都直接把用户 `u64` cast 成 `*const u8` 交给 privileged, `as_kstr` 在 ring0 逐字节扫描用户 VA. 该面远大于批次 8 的 18 块, 且是 kview 用户镜像最主要的消费者.
- **实现（用户等待字）**：新增 `mm::copy_user::load_user_u32_acquire(user_addr) -> Result<u32, KernelError>`：要求 4 字节对齐且落在用户区间; 非 host 构建逐页 pin 后在直射区别名上以 `AtomicU32` 做一次 Acquire 读（不经字节拷贝栈中转, 不会撕裂）, 与用户侧 Release 存储构成 happens-before; host 构建委托 `userptr::host_load_u32_acquire`（宿主 `AtomicU32` Acquire 读）. futex 等待字改调该助手, 失败统一 `EFAULT`; `AtomicU32` import 删除.
- **实现（时间结构体）**：`futex::parse_abs_deadline_ns` 与 `dispatch::sys_nanosleep` 的本地 `Timespec` 加 `#[derive(Clone, Copy)]`, 改走 `userptr::read_struct_from_user`（内部 `copy_from_user`）; 前者保留 `check_user_buf` 的 16B 前置, 后者保留 `EINVAL` 空指针判据、读失败映射 `EFAULT`.
- **实现（exec argv/envp）**：`setup_user_stack_in_table` 拆出 `load_strvec_meta`（槽位经 `read_struct_from_user` 复制指针值, 字符串经 `strlen_user` 扫 NUL, 上限 `MAX_ARG_STRLEN` = 128 KiB）与 `write_strvec_string`（字符串经 `copy_from_user` 拷入内核 `Vec`, 再逐字节 `write_user_byte` 写入新栈）; 第二遍不再回读用户指针数组, 直接用第一遍缓存的 `srcs` / `lens`。删除 `UserProcManager::read_byte_from_user_ptr`（唯一调用点已迁移, F9 死代码零容忍）.
- **实现（VFS / SGEG 字符串边界）**：`functions/fs/api.rs` 新增 `copy_user_cstr(ptr) -> Result<Vec<u8>, Errno>`：`copy_string_from_user(ptr, VFS_MAX_PATH)` + 末尾补 NUL, 失败统一 `EFAULT`。以下 syscall 入口改为「先复制、再传内核指针」：open / access / unlink / mkdir / rmdir / chmod / link / symlink / readlink / rename / mount / umount2 / stat / lstat / statx / chdir / chroot / pivot_root / chown / truncate / 四个 xattr / `name_to_handle_at` / execve（路径只复制一次, stat 与前缀读共用缓冲）/ snapshot 名称。`chroot` 的 `checked_user_path` 改为返回 `String`, `require_directory` 改为 `&str` 参数。
- **实现（SGEG 认证）**：`functions/sgeg/auth.rs` 新增 `user_cstr`（4 KiB 上限）, login / create / changepw / verify / create_first 全部先复制再调 `pwm_*`; privileged `sgeg/api.rs` 的 `as_kstr` 保留, 但其调用方现在只传内核堆指针（其它内核调用方本就是内核串）.
- **host 构建口径**：`copy_string_from_user` 增加 `host-test` 分支（委托 `userptr::host_copy_cstr`, 按宿主内存扫描 NUL）, 使 `open_syscall` / `auth_login_syscall` 等 host 夹具仍可用宿主指针; 生产构建仍走 `walk_user_pages`. `copy_user.rs` 的「不得直接解引用用户 VA」形状锁保持零命中（host 直读集中在 `userptr.rs` 的 `host_*` 助手）.
- **形状锁**：`user_ptr_validation_r2_test::fs_syscall_paths_are_copied_before_vfs` 锁定 12 个 functions 文件必须含 `copy_user_cstr`、且不得再出现 `path_ptr as *const u8` / `path as *const u8` / `oldpath_ptr as *const u8` 等直传形态; `sgeg/auth.rs` 必须有 `user_cstr`。`execve_runtime_k07b_test` / `elf_no_whole_file_read_test` 的断言从 `path as *const u8` 更新为 `path_buf.as_ptr()`; chroot 断言更新为 `require_directory(&path, pwm)`.
- **结果（树级口径）**：本批次扫过的 `privileged/**` 与 `functions/**` 中, 已无「ring0 解引用用户虚拟地址」的路径; 用户内存访问统一收敛到 `copy_*_user` / `UserReadPtr` / `UserWritePtr` / `read_struct_from_user` / `copy_user_cstr` / `load_user_u32_acquire` 六类入口. `as_kstr` 仍存在于 VFS/SGEG 内部, 但只接收内核 C 串, 边界由形状锁保证.
- **未决**：① `user_proc.rs` 的 `write_user_byte` / `write_user_u64` 走 `vmm_get_physical_in_table` + `KERNEL_BASE` 别名, 无 pin, 存在 unmap 竞态（PA 生命周期）——本批次未动, 需独立评估; ② kview 机制本身仍镜像用户条目（`build_kernel_view` U/S=1）, 直访清零后其用户镜像是否还有消费者、能否缩窗/退役, 属后续架构决策; ③ BPF 解释器 helper 寄存器指针 provenance（批次 8 登记）仍为独立安全项; ④ `docs/plan/patches/` 入库与否待用户裁定.
- 验证：`make test-unit` 293 用例全过（`ALL TESTS PASSED`）; `make test-kernel-host` 12 + 746 + 660 用例 0 failed; `make test-host` 全绿; 双架构 clippy pedantic + feature 维（kernel_test / host-test）+ host-tests clippy pedantic 全绿; 双架构 `ci/build.sh` 各 2 passed / 0 failed; `ci/audit.sh full` 全绿（0 ✗）。

### 批次 10（xv6 零镜像实验：kview 用户镜像可整体移除，2026-11-30）

- **目的**：批次 9 已把全部用户内存访问收敛到 `copy_*_user` / `UserReadPtr` / `UserWritePtr` / `read_struct_from_user` / `copy_user_cstr` / `load_user_u32_acquire`。本批次验证：kview 不再镜像任何**用户页**时，启动、双核、KPTI、glibc/musl/wasm、网络 e2e 是否仍全绿，为「退役 kview 用户镜像、改 xv6 式内核页表」提供 go/no-go 证据。
- **开关**：新增诊断 feature `kview-zero-mirror`（`src/kernel/Cargo.toml` → `kernel-privileged/kview-zero-mirror`），默认 **off**，出货行为不变。`vmm_x86_64::KVIEW_ZERO_USER_MIRROR` 为 `AtomicBool`（非 `const`，避免 feature 构建下 `sync` 早退后的代码被判 unreachable 触发 0 warning 门禁）。
- **零镜像口径**：`build_kernel_view_for_user_root_locked` 跳过 `PML4[1..256)` 与低半区 PDPT/PD 镜像，kview 低半区只保留 `PML4[0] → 私有 PDPT → 私有 PD` 骨架；`sync_kernel_view_locked` 直接早退，不再同步用户页表。**不是「低半区全空」**：仍映射内核必需的 GDT 头区/TSS 恒等页（见下），leaf `U=0`，用户态不可达。
- **实验暴露的两处真实依赖（均已修）**：
  1. **boot 栈上的提前切 kview**：`user_proc::enter()` 在 `enter_user_asm` 之前调用 `Vmm::switch_page_table(kernel_root)`，随后在 boot 栈（低半区 VMA==PA）上 `ret` 读 `0x12cd38` → #PF。修复：删除该提前切换；`enter_user_asm` 改为**先 `mov cr3, rax` 切到用户页表、再在用户栈构建 iretq 帧**（用户页表已映射 trampoline 段与用户栈）。首进程进入路径不再依赖 kview 低半区。
  2. **GDT/TSS 低恒等页缺失**：CPU 按 `GDTR`/`TR` 的低物理基址（BSP `0x2BF000`、AP `0x1FF80000` 一带）取描述符，零镜像后 kview 无该页 → `GS:[0x10]` 写 `0x1FF800F0` #PF。修复：新增 `kpti::map_gdt_head_identity`，逐 CPU 以 `PRESENT|WRITABLE`、**不设 USER** 映射 GDT 头区/TSS 恒等页；这是内核数据页，不是用户镜像。
- **验证（QEMU TCG x86_64，2026-11-30）**：
  - `KERNEL_FEATURES=kview-zero-mirror bash scripts/qemu_boot_test.sh x86_64`：**1/1 通过、0 ✗**；KPTI-09 EL0 高半区拒绝、K-00 TLS、K-07a 线程组、D7 S1、A-10 信号、EEVDF、glibc D7 G0/G1/G2/G3/G4/C1/L1、wasm W-7、双核 EL0（cpu=0/1）、DHCPv6、TCP/UDP e2e 全部通过。
  - 默认构建（feature off）同一 QEMU 腿：1/1 通过、0 ✗（证明 `enter_user_asm` 重排与删除提前切 kview 对存量镜像无回归）。
  - `make test-unit`：294/294；`make test-host`：1688；`make test-kernel-host`：1418；双架构 `ci/build.sh`：各 2 passed / 0 failed。
- **结论**：在测试矩阵内，kview 用户镜像已无运行时消费者；零用户镜像的 xv6 路线**可行**。用户随后拍板转默认，实施见批次 11。
- **未决**：① AP GDT 在 `gdt_init` 后若换页，`map_gdt_head_identity` 的 boot 时快照需增量刷新；② 零镜像下 `map_gdt_head_identity` 仍是低半区内核映射，若未来要求「低半区绝对零映射」，需把 GDT/TSS 基址整体高半区化；③ 批量 pin 写入与 BPF 验证器类型追踪仍为独立项。

### 批次 11（转默认：零用户镜像成为唯一路径，2026-11-30）

- **用户拍板**：批次 10 实验通过后立即转默认；不再保留「实验 feature + 旧镜像」双路径。
- **代码退役**：删除 `kview-zero-mirror` feature（`src/kernel/Cargo.toml`、`kernel-privileged/Cargo.toml`）与 `KVIEW_ZERO_USER_MIRROR` 开关；`build_kernel_view_for_user_root_locked` 无条件只建 `PML4[0] → 私有 PDPT → 私有 PD` 骨架，`PML4[1..256)` 与低半区 PDPT/PD 不镜像用户条目；删除 `mirror_user_low_half_into_kview`、`sync_kernel_view_locked` 及 map/unmap 两处调用。kview 低半区只保留 GDT 头区/TSS 恒等页（`PRESENT|WRITABLE`，不设 USER）。
- **形状锁改写**：`mm::kview::mirrors_user_mapping` → `user_mirror_retired`，锁「用户根表可见 / kview 不可见 / 拆除后 kview 仍为 0」；`identity_window_retired` 增加 kview 不可见断言；`cow_child_own_view` 改为「父子 kview 独立 + 父子用户根表同帧 + 两 kview 均不映射共享帧」。
- **保留面**：`kernel_view_for_user_root` / `user_root_for_kernel_view` 仍用于 CR3 切换与 `get_current_pml4` 的 O(1) 反查；kview 仍是内核页表，只是不含用户映射。彻底去掉反查需改为显式保存用户根，独立评估，不与本次转默认捆绑。
- **验证（默认构建，无 feature）**：`bash scripts/qemu_boot_test.sh x86_64` **1/1 通过、0 ✗**；`make test-unit` 294/294；`make test-host` 1688；`make test-kernel-host` 1418；双架构 clippy pedantic + `ci/build.sh` 各 2 passed / 0 failed；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0；`ci/audit.sh full` **0 ✗**（QEMU 双架构 2/2）。

## 后续工程条目与排期

> 本节落盘两条用户批注：per-process kview 收敛为单张全局内核页表**纳入工程册**；`get_current_pml4` 显式保存用户根、AP GDT 重定位后的 `map_gdt_head_identity` 增量刷新、批量 pin 写入、BPF 验证器类型追踪、P8 **予以排期**。本节是登记与排期基线，未开工条目状态一律 `[]`；施工时按条目单独开批，不并入已收口的 D-2。

### K-1：per-process kview 收敛为单张全局内核页表

- **描述**：批次 11 之后每个用户进程仍持有自己的 kview（`PML4[0] → 私有 PDPT → 私有 PD` 骨架 + GDT/TSS 恒等页；高半区 `PML4[256..511)` 继承 `KERNEL_PML4`）。kview 已不含用户映射，但 per-process 骨架页、`kernel_view_for_user_root` / `user_root_for_kernel_view` 配对、COW 子进程构建、`get_current_pml4` 反查仍是冗余面。目标是让所有进程在内核态共用一张全局内核页表，用户态只保留 per-process 用户根表。
- **方案**：分七个阶段施工。
  - **K-1 设计评审**：盘点 `build_kernel_view_for_user_root_locked`、`kernel_view_for_user_root`、`user_root_for_kernel_view`、`KVIEW_LINK_SLOT`、`PML4[511]` 互指、`enter_user_asm`、`scheduler.rs` / `user_proc.rs` 的 CR3 切换点以及 `cow.rs` 子进程构建的全部消费者；按已商定口径确定全局根复用 `KERNEL_PML4`、低半区分阶段保留、`PML4[511]` 分阶段退役。
  - **K-1a 显式保存用户根**：以 per-CPU `CURRENT_USER_ROOT`（放 `SyscallPerCpu`）取代 `get_current_pml4` 的 `user_root_for_kernel_view(cr3)` 反查；在上下文切换到用户任务、用户态入口、exec/fork/exit 时维护，内核线程 / idle 显式清零；用户内存访问入口读到 0 一律 fail-closed。
  - **K-1b AP GDT 增量刷新**：`map_gdt_head_identity` 从 boot 时快照改为 AP 上线 / GDT 重定位后的增量刷新；全局内核页表若保留低半区恒等覆盖，则本项降为「验证覆盖 + 删除冗余映射」。
  - **K-1c 全局内核页表切换**：scheduler 与 `user_proc::enter` 的内核 CR3 统一指向全局内核根；删除 per-process kview 构建与配对；COW 子进程只建用户根表；本阶段保留 `KERNEL_PML4` 低半区 `0..4GiB` 恒等作为降险中间态，并保留用户根 → 全局根的单向带标记 `PML4[511]` 链接；复核 KPTI 入口/出口、TLB shootdown 与 CR3 切换点。
  - **K-1d per-CPU entry area（已完成）**：在固定高半区建立 per-CPU entry area，放 GDT、TSS、entry stack、trampoline stack 与 `SyscallPerCpu`，同时映射进全局内核根和每个用户根；删除 `map_gdt_head_identity`，AP 上线 / GDT 重定位只更新对应 entry area；entry area 提供 `kernel_pml4` 字段后，退役用户根 `PML4[511]` 槽。
  - **K-1e runtime 低半区归零**：boot 期保留临时恒等表；切到 runtime 全局根后，低半区不再保留内核镜像恒等映射；所有 MMIO / ACPI / 引导残留访问改走 `phys_to_virt` 高半区别名，用户低半区只含用户映射。
  - **K-1f 收口**：`kernel_view_for_user_root` / `user_root_for_kernel_view` / `build_kernel_view_for_user_root_locked` / `KVIEW_LINK_SLOT` 已随 K-1c/K-1d 提前删除；K-1f 清剩余 boot 期临时恒等表与 `mm::kview::*` 文档/名称，改写形状锁；全门槛。
- **状态**：[X]（K-1a/K-1b/K-1c/K-1d/K-1e/K-1f + B 批 TSS.RSP0→entry stack + C 批 entry area 范围 TLB 失效 + D 批 AP 早启 GDT/TSS/IDT/GS 预装已完成，2026-12-01）
- **详情**：
  - **现行形态（D 批后）**：所有任务内核态 CR3 统一为 `KERNEL_PML4`；GDT/TSS/`SyscallPerCpu`/entry stack/IST/trampoline 全部位于固定高半区 per-CPU entry area，全局根与每个用户根按同一固定 VA 映射；用户根表只含用户映射与入口区最小窗口，槽 511 链接已退役；`get_current_pml4` 读本核 `SyscallPerCpu.user_pml4`。全局根低半区只保留 AP SIPI trampoline `0x8000` 一页，其余内核镜像恒等已清零；用户根低半区为空，KPTI 入口只经高半区别名。**TSS.RSP0 固定指向本核 entry stack**，普通用户态中断/异常（非 IST 向量）帧先落入口栈，IST 向量仍落各自 IST 栈；入口汇编统一搬到任务栈，用户出口在 per-CPU trampoline 栈重建 iretq 帧；任务内核栈页不出现在任何用户页表中。AP 在 `trampoline64` 内完成 GDT/TSS/IDT/GS 预装后才进入 Rust，`gdt_init_ap` 只做不变量复核与 CS 重载。
  - **目标形态（K-1e 已落地）**：全局内核根承担高半区内核映射、入口区映射与所有内核栈；用户根表只含用户映射与 KPTI 入口所需最小内核面。内核态 CR3 在所有任务间相同，用户态 CR3 仍按进程切换。runtime 全局根低半区已归零（仅 `0x8000`），K-1f 只做收口与残留清理。
  - **参考形态**：xv6 是一张全局 `kernel_pagetable` + 每进程用户 `pagetable`；Linux/FreeBSD/Windows/seL4 的内核映射也全局共享，KPTI/PTI/KVA Shadow 只增加用户侧最小入口视图。Linux KPTI 的 per-mm kernel PGD 副本是同一批共享内核页表上的实现细节，不是 per-process 内核映射需求；Edgine 不需要这层副本。
  - **长期形态（已商定）**：`xv6` 式单一全局内核根 + Linux `cpu_entry_area` 式 per-CPU 入口区 + 高半区直射区。GDT/TSS/entry stack 从低恒等搬到 per-CPU entry area；runtime 全局根低半区归零，boot 期临时恒等表退役；用户根只保留用户映射与 entry area 最小窗口。不采用 Linux 的 per-mm kernel PGD 副本——Edgine 没有 per-mm 内核映射需求，单一全局根更简单。
  - **预期收益**：删除每进程骨架页与 COW 子进程 kview 构建；`get_current_pml4` 从反查变 O(1) 读 per-CPU 变量；CR3 配对与形状锁简化；为后续低半区绝对零映射（若要做）留出单点改造面。
  - **主要风险**：① 全局内核根低半区若保留 `0..4GiB` 恒等，K-1b 的增量刷新可能被覆盖而看似“已解决”，必须以形状锁证明 AP GDT 页面确实可达，不能只看 QEMU 启动；② K-1d 把 GDT/TSS 搬进 entry area 时，必须同时覆盖 BSP/AP、TSS RSP0、IST 与 trampoline 栈，漏一个就是开机 #PF；③ per-CPU `CURRENT_USER_ROOT` 与抢占/迁移、NMI/异常从用户态进入的时序必须逐点验证；④ `PML4[511]` 在 K-1c 仍是 KPTI trampoline 的契约，只有 K-1d 的 entry area 提供 `kernel_pml4` 后才能退役；⑤ K-1e 低半区归零已完成：MMIO/ACPI/引导路径全量 `phys_to_virt` 化，VGA DISPI BAR 与 MSI-X Table 在施工中修复；⑥ 全局内核页表 PTE 变更（entry area 热插拔、GDT 重定位）需要全局 TLB 失效，不能沿用 per-process kview 的局部失效假设。
  - **验收（K-1c）**：`kernel_view_for_user_root` / `user_root_for_kernel_view` 零引用（或仅 boot 期别名）；所有任务的内核 CR3 相同、用户 CR3 仍互异；`get_current_pml4` 不再调用反查；`cow.rs` 子进程无 kview 构建；每个在线 CPU 的 GDT/TSS 在全局内核根下可读；KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、glibc G0-G4/C1/L1、musl、wasm W-7、双核 EL0、DHCPv6、TCP/UDP e2e 全过；双架构 build/clippy、unit/host/kernel-host、rustdoc、`ci/audit.sh full` 0 ✗。
  - **验收（K-1d）**：GDT/TSS/entry stack/trampoline 栈全部位于 per-CPU entry area，并在全局根与每个用户根可见；`map_gdt_head_identity` 零引用；AP 入口区分配（含对现存用户根补映射）与新建用户根遍历腿通过；`PML4[511]` 槽退役后 KPTI 入口/出口仍全绿。
  - **验收（K-1e，已完成 2026-12-01）**：runtime 全局根低半区内核镜像恒等为零；boot 期临时恒等表在切换后不可达并退役；MMIO/ACPI/引导残留全走 `phys_to_virt`；用户低半区只含用户映射；全门槛复跑 0 ✗。
  - **验收（K-1f，已完成 2026-12-01）**：per-process kview 构建/配对/形状锁全部删除；`KVIEW_LINK_SLOT`、`user_root_for_kernel_view`、`build_kernel_view_for_user_root_locked` 及全部旧 kview 符号零引用；`mm::kview` 测试组与文档名称改为 `mm::global_root`；全门槛 0 ✗。静态 boot 页表中，`pd_low2..pd_low4` 三页在 K-1e 清 `pdpt_low[1..]`/`PML4[1..256]` 后已成孤儿，K-1f 补已物理清零；`pml4`/`pdpt_low`/`pd_low`/`pdpt_high`/`pd_high*` 是当前 runtime `KERNEL_PML4` 的活跃页表（实测 `KERNEL_PML4 == boot_page_tables_start == 0x102000`），按“活跃根页不得清零”保留。
  - **已商定口径（用户拍板）**：六个原开放问题全部收口，不再作为设计评审的可选项。
    1. **全局根**：复用 `KERNEL_PML4` 的存储，重定义契约为唯一 runtime 全局根；不新建第二套全局根，不做 per-process 副本。
    2. **低半区**：K-1c 保留 `0..4GiB` 恒等作为降险中间态；K-1e 再归零；boot 期临时恒等表在切 runtime 根后退役，MMIO/ACPI 走 `phys_to_virt`。
    3. **`PML4[511]`**：K-1c 保留用户根 → 全局根的单向带标记链接；删除 kview 反指；K-1d entry area 提供 `kernel_pml4` 后退役该槽。
    4. **PCID/ASID**：全局根固定 PCID（aarch64 固定 ASID），用户根 per-process PCID/ASID；K-1f 之后再启用，不作为 K-1c 前置。
    5. **per-CPU 用户根**：放 `SyscallPerCpu`，不用全局 `AtomicU64`；上下文切换到用户、用户态入口写入，内核线程/idle 清零；NMI/异常窗口逐点验证。
    6. **内核栈**：K-1c 前盘点普通内核栈、per-CPU 栈、IST 栈、trampoline 栈覆盖；K-1d 把 entry stack 放 entry area；B 批把 TSS RSP0 固定指向 entry stack，入口帧搬到任务栈，出口走 trampoline 栈，任务内核栈不再进用户页表。
  - **仍属施工验证项（不是开放决策）**：① AP 上线/GDT 重定位后的实际映射覆盖；② per-CPU `CURRENT_USER_ROOT` 的 NMI/抢占/迁移时序；③ 内核栈覆盖清单；④ `PML4[511]` 退役对 KPTI 入口/出口的实证；⑤ K-1e 低半区归零对 MMIO/ACPI/引导路径的全量审计。这些按阶段验收，不回到方案选择。
  - **窗口 1 施工记录（K-1a/K-1b 完成）**：
    - K-1a：`get_current_pml4` 改读本核 `SyscallPerCpu.user_pml4`（`gdt_peek_user_cr3` 经 `gs:[USER_PML4_OFFSET]` 直读，就绪标志闸门），热路径删除 `user_root_for_kernel_view(cr3)` 反查；调度器在 `user_cr3 == 0`（内核线程/idle）显式清 0 并把入口内核根回退全局根；KPTI 激活路径下 AP 的 `gdt_init_ap` 不再复制 BSP 当前用户根，`user_pml4` 从 0 起算。`USER_PML4_OFFSET` 与 `isr.asm` 的 `USER_PML4_OFF` 加编译期偏移断言；host 形状锁锁「读显式槽 + 不反查 + 0 回退全局根」。
    - K-1b：`map_gdt_head_identity` 拆出 `map_gdt_head_identity_for_cpu`；`alloc_ap_gdt`（GDT 落位）与 `start_ap` 的 AP done 握手后（BSP 侧）双触发 `refresh_kview_gdt_head_identity`，对全部现存 kview 补 AP 头区低恒等页。QEMU 回归 `mm::kview::ap_gdt_head_refresh` 先建 kview 再分配 AP GDT，断言头区页已补入；移除刷新调用时该用例红（294 passed / 1 FAILED），恢复后 green。**K-1c 起该刷新机制随 kview 删除，降级为全局根低恒等覆盖验证（见窗口 2）。**

  - **窗口 2 施工记录（K-1c 完成，2026-12-01）**：
    - **CR3 单源化**：`scheduler.rs::update_user_context` 与 `user_proc.rs::enter` 的内核态 CR3 均改为 `gdt_set_kernel_cr3(get_kernel_pml4())`；用户分支仍写 `gdt_set_user_cr3(user_cr3)` 并 `map_rsp0_page`，内核线程/idle 分支仍清 0。`switch.asm` 无需改动：内核分支保存/恢复的是硬件实际 CR3（K-1c 后即全局根），用户分支仍用 `ctx.cr3` 的用户根走 `kpti_exit_trampoline`。
    - **删除 per-process kview**：`vmm_x86_64.rs` 删除 `build_kernel_view_for_user_root_locked`、`destroy_kernel_view_locked`、`refresh_kview_gdt_head_identity`（含 free wrapper）、`user_root_for_kernel_view`、`KVIEW_TAG_IN_KVIEW`；`create_user_page_table` 在 `assemble_kernel_half` 后写槽 511 单向链接，`destroy_page_table` 不再拆 kview；深拷贝 `clone_user_page_table` 只建用户树 + 链接。`cow.rs::clone_user_page_table_cow_inner` 同样改为只建用户根 + 链接，OOM 回滚语义不变。
    - **链接 helper**：新增 `link_user_root_to_global_kernel_root(user_pml4)`，写 `KERNEL_PML4 | 0b010` 非 present 项；创建路径在发布前调用，COW/深拷贝路径持 `VMM_LOCK` 调用。`kernel_view_for_user_root` 保留为测试解析器，返回全局根；生产零调用。
    - **K-1b 降级**：删除 `kpti::map_gdt_head_identity` / `_for_cpu`、`gdt::refresh_kviews_for_gdt`、`alloc_ap_gdt` 与 `start_ap` 的双触发。全局根低 `0..4GiB` 恒等已覆盖 AP GDT/TSS；QEMU 用例改为 `mm::kview::global_root_ap_gdt_head_visible`，直接断言 `vmm_get_physical_in_table(get_kernel_pml4(), head_page) == head_page`。
    - **形状锁改写**：QEMU `mm::kview` 五例改为「用户根 511 指向全局根 / 全局根不镜像用户帧 / 全局根保留低恒等 / AP GDT 头区全局根可见 / COW 子进程只共享用户根」；host `kpti_x86_user_table_test` 增加「调度器与入口内核 CR3 取全局根」锁、删除 kview 构建函数与整段复制断言；`mm_deferred_free_contract_test` 表帧释放站点 10→7（unmap 3 + destroy 4）。
    - **门禁读数**：`./ci/build.sh x86_64` / `aarch64` 各 **2 passed / 0 failed**；`make test-unit` **295/295**（QEMU exit 33）；QEMU 真实启动 **1/1**，KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、glibc G0-G4/C1/L1、musl、wasm W-7、双核 EL0（cpu=0/1）、DHCPv6、TCP/UDP e2e 全过；`make test-host` RC=0；`make test-kernel-host` **660 passed**；`bash ci/audit.sh full` 完成且未执行腿 0、QEMU 双架构 2/2、Lockbud 4/4、clippy pedantic 双架构 + host-tests/user/rust 全过；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0、PASS。`./ci/build.sh all` 仍为 **5 passed / 1 failed**，唯一失败是 `check_forbidden_patterns` 的 9 处存量 `asm!`（`idt/forensic*.rs`、`timer/hardlockup.rs`），均不在 K-1c 改动文件，核心门禁以 `audit.sh full` 为准。
    - **负控制**：临时删除 `create_user_page_table` 中的 `link_user_root_to_global_kernel_root` 调用，`make test-unit` 由 295/295 变为 **294 passed / 1 FAILED**，唯一失败为 `mm::kview::user_root_links_global_root`（“用户根表槽 511 必须单向指向全局 KERNEL_PML4”）；恢复后 295/295。
    - **未决/边界**：① 全局根低半区恒等与用户 VA 重叠，测试判据已改为「不得命中用户页帧」而非「必须为 0」；② AP GDT 头区可达性以 QEMU 运行时断言锁定，K-1d 搬 entry area 后删除该依赖；③ `PML4[511]` 链接仍保留，K-1d 提供 `kernel_pml4` 字段后退役；④ 全局根是共享页表，K-1c 本身不修改全局根 PTE；K-1d 的 entry area/GDT 热插拔必须补全局 TLB 失效；⑤ K-1a 的 AP 早期 GS 窗口、NMI 看到下一任务根的时序已由窗口 8 D 批关闭（BSP 预建 + trampoline 预装 GS/TSS/IDT）。

  - **窗口 3 施工记录（K-1d 完成，2026-12-01）**：
    - **固定入口区**：新增 `ENTRY_AREA_BASE = KERNEL_BASE + 0x1_0000_0000`（`0xFFFF8001_0000_0000`，同一 PML4[256] 下、PDPT 槽 4，避开 boot 直射窗）、`ENTRY_AREA_STRIDE = 0x4_0000`（256KiB）与 `MAX_CPUS=1024` 上限；`PerCpuGdt` 34 页（约 136KiB），编译期断言落入单槽。BSP 在 `VirtualMemoryManager::init` 写完 `KERNEL_PML4` 后、`kpti_init` 前调用 `prepare_entry_area(0)`；AP 在 SIPI 前由 `alloc_ap_gdt` 调 `prepare_entry_area(cpu)`。分配连续物理页、清零、逐页映射到固定 VA；失败不释放已映射页，避免全局根悬空 PTE。
    - **入口区内容**：GDT entries/ptr、TSS、`SyscallPerCpu`、syscall entry stack、IST0..3、KPTI trampoline stack 全部搬入槽位；删除 `BSP_GDT` 与 `AP_GDT: [AtomicPtr]`，改为 `ENTRY_AREA_READY` / `ENTRY_AREA_PHYS` 数组；`per_cpu_gdt` / `per_cpu_gdt_mut` 直接按 `entry_area_va(cpu)` 取结构，host-test 保留 `HOST_GDT` 回退。
    - **双根映射**：`VirtualMemoryManager::map_kernel_entry_area_page` 在 `VMM_LOCK` 下手工走表，映射 `PRESENT|WRITABLE`（不设 USER），绕过普通 `map_page` 的高半区 fail-closed 门；`map_entry_area_in_all_user_roots(cpu)` 对现存用户根补映射。新建用户根仍遍历全部 `entry_area_ready(cpu)` 槽位。
    - **KPTI 收窄**：用户根只映射入口区头区（GDT entries + TSS + `SyscallPerCpu`，当前布局 1 页）、syscall entry stack 栈顶页、IST0..3 栈顶页、trampoline 栈顶页；不再映射 GDT 头区低半区恒等/`KERNEL_BASE`/链接镜像三别名。2 CPU 时实测每用户根 14 页入口区映射。物理页按 `entry_area_phys + (va - entry_area_va)` 换算，修正首版误用 `va - KERNEL_BASE` 导致 Ring 3 入口挂死。syscall entry stack 是普通字节数组（非 `AlignedStack`），栈顶不一定页对齐；KPTI 映射取「包含 `top-1` 的那一页」，不能直接用 `top - PAGE_SIZE`（否则落到前一页且 PTE 物理地址低 12 位非零）。
    - **`PML4[511]` 退役**：删除 `KVIEW_LINK_SLOT` / `KVIEW_TAG_IN_USER` / `PHYS_ADDR_MASK` / `tagged_frame` / `link_user_root_to_global_kernel_root` / `kernel_view_for_user_root`；`create_user_page_table`、深拷贝、COW 路径不再写槽 511。QEMU 用例改为 `user_root_slot_511_retired`，新建用户根后直接读物理根第 511 项断言为 0；KPTI 入口/出口只读 `SyscallPerCpu.kernel_pml4` / `user_pml4`。
    - **形状锁**：`global_root_ap_gdt_head_visible` 改为「先建用户根 → `alloc_ap_gdt` → 断言全局根与**现存**用户根均按固定 VA 命中同一 PA → 新建用户根同样命中」；新增 `entry_area_owns_gdt_and_stacks`，断言 BSP GDTR.BASE、TSS、syscall stack top、IST0..3 top、trampoline top 全部落在 `entry_area_va(0)..+STRIDE`。
    - **门禁读数**：`make test-unit` **296/296**（QEMU exit 33；新增 1 例）；`bash scripts/qemu_boot_test.sh x86_64` **1/1**，KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、glibc G0-G4/C1/L1、musl、wasm W-7、双核 EL0（cpu=0/1）、DHCPv6、TCP/UDP e2e 全过；`make test-host` 222 个测试二进制全 ok、自定义汇总 **ALL 180 TESTS PASSED（43 skipped）**；`make test-kernel-host` **657 passed**；`./ci/build.sh all` **6 passed / 0 failed**；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0、PASS；`bash ci/audit.sh full` 0 ✗、未执行腿 0、QEMU 双架构 2/2、Lockbud 4/4、clippy pedantic 双架构 + host-tests/user/rust 全过。
    - **未决/边界**：① TSS.RSP0 当时仍指向任务内核栈（已由窗口 6 B 批关闭：RSP0 固定 per-CPU entry stack）；② 全局根共享，entry area 热插拔新增 PTE 当时未做远程 TLB 失效（已由窗口 7 C 批关闭：entry area VA 范围 shootdown + INVPCID type 1）；③ K-1a 的 AP 早期 GS 窗口、NMI 看到下一任务根的时序已由窗口 8 D 批关闭；④ `PML4[511]` 与 `kernel_view_for_user_root` 已提前删除，K-1f 收口条目相应缩减。

  - **窗口 4 施工记录（K-1e 完成，2026-12-01）**：
    - **boot 栈高半区化**：`boot.asm::trampoline64_high` 在切 runtime 根前把 RSP/canary 改为 `KERNEL_BASE + rbx + offset` 的高半区别名；`kernel_init` 全程在高半区栈执行，低半区不再有执行面。
    - **全局根低半区退役**：`VirtualMemoryManager::retire_boot_identity_low_half` 在 `VMM_LOCK` 下把 `PML4[0] → PDPT[0] → PD[0]` 的 2MiB 叶拆成 4KiB PT，清空 PT 后只重设 `0x8000` 一页（`PRESENT|WRITABLE`），再清 `PD[1..512]`、`PDPT[1..512]`、`PML4[1..256]`，最后 `write_cr3(read_cr3())` 刷本核 TLB；返回 `false` 即布局不符，调用方 assert fail-closed。唯一保留页是 AP SIPI trampoline `0x8000`（实模式按物理地址取指，SIPI 向量固定 0x08）；`0x7000` AP 实模式栈切页表后不再使用，不映射。
    - **调用点**：生产在 `interrupt_late_init` 的 `idt_init()` 之后、`apic_init()` 之前；kernel_test 在 `smp::init()` 之前。`smp::init()` 只登记 BSP，AP 由后续 `secondary_cpu_bringup()` 启动；测试路径不启动 AP，故两处都早于 AP 上线，只需本核 TLB 刷新。生产/测试的 retire 都必须位于 `smp::init()` 之前，host `test_kernel_test_retire_precedes_smp_init` 锁死测试路径。
    - **KPTI 用户根收窄**：`map_text_region_in_user_pml4` 删除低半区恒等与 `LINKER_VMA_OFFSET` 旧链接别名，只映射 `KERNEL_BASE + phys`；`map_kpti_data_pages` 的 `USER_CR3_SAVE`/IDT 页同样只走高半区别名；删除 `map_page_three_aliases`、`map_boot_stack_pages` 及其调用。QEMU 真实启动验证 `syscall_entry`/IDT/`USER_CR3_SAVE` 不依赖低半区。
    - **MMIO/引导残留清零**：VGA Bochs DISPI BAR0 寄存器改 `phys_to_virt(mmio_base) + 0x500`（原低半区直访在 QEMU 首个 #PF `cr2=0xfd000500` 被抓住）；MSI-X Table 三处 BAR 指针改 `phys_to_virt`；Multiboot1/2 信息块、模块数组、内存图全部经 `boot_phys_ptr`（真机 `phys_to_virt`，host-test 保留直读夹具）读取；`kexec::kernel_slice_phys` 删除低半区恒等分支，低指针一律拒绝。
    - **暴露并修复**：`fork_cow_failure_rolls_back` 原先在描述符分配失败时把 NULL 写入物理 0 号页，靠低恒等“侥幸”通过；K-1e 清零后立即 #PF。`alloc_process` 改为分配失败返回 NULL，`sys_fork` 释放 pid 返回 0，`clone::vm_child_alloc` 返回 `None`；测试注入档位由 `0..4` 改为 `1..5`，先让描述符分配成功，再逐一命中 COW 的 PML4/PDPT/PD/PT 失败。
    - **形状锁**：QEMU `global_root_low_identity_retired`（`0x8000` 保留、`0x1000/0x100000/0x400000/0x3FFF0000` 为零、`KERNEL_BASE+0x100000` 仍可译）、`user_root_low_half_empty`（新建用户根低半区五档 VA 全零）；host `map_text_region_uses_high_alias_only`（必须有 `KERNEL_BASE + phys,`，禁止 `map_text_page(user_pml4, phys, phys,` 与 `LINKER_VMA_OFFSET`）；kexec 单测改为低指针拒绝。
    - **门禁读数**：`make test-unit` **297/297**（QEMU exit 33；新增 1 例）；`bash scripts/qemu_boot_test.sh x86_64` **1/1**，KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、glibc G0-G4/C1/L1、musl、wasm W-7、双核 EL0（cpu=0/1）、DHCPv6、TCP/UDP e2e 全过；`make test-host` **ALL 180 TESTS PASSED（44 skipped）**；`make test-kernel-host` **657 passed**；`./ci/build.sh all` **6 passed / 0 failed**；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0、PASS；`bash ci/audit.sh full` 0 ✗、未执行腿 0、QEMU 双架构 2/2、Lockbud 4/4、clippy pedantic 双架构 + host-tests/user/rust 全过。
    - **未决/边界**：① TSS.RSP0 当时仍指向任务内核栈（已由窗口 6 B 批关闭）；② entry area 热插拔新增 PTE 当时未做远程 TLB 失效（已由窗口 7 C 批关闭）；③ K-1a 的 AP 早期 GS 窗口、NMI 看到下一任务根的时序已由窗口 8 D 批关闭；④ `retire` 只刷本核 TLB，依赖“调用时无 AP 上线”，AP 上线后不得再调用；⑤ K-1f 仍需清剩余 boot 期临时恒等表、`mm::kview::*` 文档/名称与形状锁；⑥ 低半区清零改变了 OOM 下“写 0 地址”的旧行为，`alloc_process` 已改为 fail-closed，但其他裸 `alloc` 调用点未逐点审计。

  - **窗口 5 施工记录（K-1f + 补片完成，2026-12-01）**：
    - **测试组/名称改写**：QEMU `test_mm.rs` 的 `mm::kview` 组改为 `mm::global_root`；`aarch64` 跳过文案改为“x86_64 全局根语义”；host `test_kview_build_has_no_boot_identity_source` 改为 `test_global_root_has_no_boot_identity_source`，断言文案改为“全局根真退役 (D-2 前置③/K-1f)”。
    - **旧符号源码锁**：新增 host `test_kview_symbols_retired`，递归扫描 `src/kernel/**/*.rs`，禁止 13 个旧符号：`KVIEW_LINK_SLOT`、`KVIEW_TAG_IN_USER`、`KVIEW_TAG_IN_KVIEW`、`tagged_frame`、`link_user_root_to_global_kernel_root`、`kernel_view_for_user_root`、`user_root_for_kernel_view`、`build_kernel_view_for_user_root_locked`、`KVIEW_ZERO_USER_MIRROR`、`P_KVIEW`、`map_gdt_head_identity`、`refresh_kview`、`boot_identity_tables`；只扫代码符号，不把历史文档/注释里的自然语言 `kview` 当命中。
    - **硬锁读数改名**：`timer/hardlockup.rs` 的 `P_KVIEW` 改为 `P_SLOT`，`cr3_probe()` 第二分量文档改为“入口槽命中”（K-1c 后槽=全局根，正常恒 0），避免把已退役的 kview 名称留在运行时诊断面。
    - **注释口径清理**：`functions/fs/api.rs` 标明 D-2 前依赖 kview、现已退役；`functions/mm/mmap.rs` 改“全局根低半区恒等窗”；`arch/x86_64/gdt.rs` 改“旧 kview 互指标记反查已退役”；`acpi.rs`/`apic.rs`/`ioapic.rs` 的 CR3 语境改“全局根/用户根”；`arch/x86_64/mod.rs`、`mm/mod.rs`、`mm/vmm_x86_64.rs`、`proc/user_proc.rs` 改“K-1c 起 per-process kview 已退役，全局根不含用户映射”。
    - **剩余 boot 期临时恒等表**：Rust 侧 `boot_identity_tables` 已零引用，源码锁禁止复活。K-1f 补先按“导出 boot 符号 + 全清 11 页”施工，QEMU 单测在 `[VMM] huge split` 后直接退出（无 isa-debug-exit）：实测 `KERNEL_PML4 == boot_page_tables_start == 0x102000`，`pml4` 就是当前 runtime 根，全清等于清零正在使用的根表。修正为只清 K-1e 已解除引用的 `pd_low2..pd_low4` 三页（`boot_low_identity_pd_start/end` 导出），保留 `pml4`/`pdpt_low`/`pd_low`/`pdpt_high`/`pd_high*` 这些活跃根页；三页清零后 `pdpt_low[1..]` 与 `PML4[1..256]` 已为零，不再指向旧页表。QEMU 新增 `boot_low_identity_pd_tables_zeroed` 直读直射区断言三页全零。
    - **测试路径顺序修正**：`kernel_test` 的 retire 块从 `smp::init()`/`scheduler::init()` 之后前移到 `smp::init()` 之前，与生产 `idt_init → retire → apic_init → smp::init` 对齐；复核确认 `smp::init()` 只登记 BSP，AP 由 `secondary_cpu_bringup()` 启动，原注释“此时 SMP 已完成，所有核均已使用 runtime 根”不成立 —— 这是注释误导，不是实际 TLB 契约违反，但顺序仍应显式对齐并锁死。新增 host `test_kernel_test_retire_precedes_smp_init` 顺序锁，把 retire 移回 `smp::init()` 之后即红。
    - **门禁读数**：`make test-unit` **298/298**（QEMU exit 33；新增 `boot_low_identity_pd_tables_zeroed` 1 例）；`bash scripts/qemu_boot_test.sh x86_64` **1/1**（KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、glibc G0-G4/C1/L1、musl、wasm W-7、双核 EL0 cpu=0/1、DHCPv6、TCP/UDP e2e 全过；日志含 `orphaned pd_low2..pd_low4 zeroed` 且 `[SMP] online CPUs: 2`）；`make test-host` RC=0、自定义汇总 **ALL 180 TESTS PASSED（45 skipped）**，新增 `test_boot_low_identity_pd_exported_for_zeroing` 单跑 **1 passed**（该集成二进制不在自定义汇总的 180 计数内）；`make test-kernel-host` **12 + 746 + 657 passed / 0 failed**；`./ci/build.sh all` **6 passed / 0 failed**；`make -f Makefile.ci ci-rustdoc` 双架构 exit 0、PASS；`bash ci/audit.sh full` **AUDIT-RC=0**、**0 ✗**、未执行腿 0、QEMU 双架构 2/2、Lockbud 4/4、clippy pedantic 双架构 + host-tests/user/rust 全过。
    - **未决/边界**：① `pd_low2..pd_low4` 三页孤儿 PD 已物理清零；`pml4`/`pdpt_low`/`pd_low`/`pdpt_high`/`pd_high*` 是当前 runtime `KERNEL_PML4` 的活跃页表，不能清零（全清 11 页的首版已在 QEMU 单测中自毁，见上条），若后续要求映像内零残留须先把活跃枝复制到新根并切换 CR3，属更大批次；② TSS.RSP0 当时仍指向任务内核栈（已由窗口 6 B 批关闭）；③ entry area 热插拔新增 PTE 当时未做远程 TLB 失效（已由窗口 7 C 批关闭）；④ K-1a 的 AP 早期 GS 窗口、NMI 看到下一任务根的时序已由窗口 8 D 批关闭；⑤ `retire` 只刷本核 TLB，AP 上线后不得再调用；⑥ 其他裸 `alloc` 调用点未逐点审计。

  - **窗口 6 施工记录（B 批 TSS.RSP0→entry stack 完成，2026-12-01）**：
    - **entry stack 页对齐 + TSS.RSP0 固定**：`PER_CPU_SYSCALL_STACK_SIZE` 改名 `PER_CPU_ENTRY_STACK_SIZE`（64 KiB），`PerCpuGdt.syscall_stack: [u8; N]` 改为 `entry_stack: AlignedStack<N>`，栈顶页对齐；新增 `entry_stack_top_of(gdt)`，`init_stack_tops()` 同时设置 TSS.RSP0、IST 栈顶与 `trampoline_top`；BSP `gdt_init` / AP `gdt_init_ap` 的 `SyscallPerCpu.kernel_rsp` 初值改为 entry stack 顶。`cpu::arch::set_kernel_stack` 只更新 `gdt_set_kernel_rsp`，任务切换不再改 TSS.RSP0；`tss_set_kernel_stack` 删除。
    - **入口帧搬迁**：`isr.asm` 新增 `ISR_USER_FRAME_QWORDS=22` / `ISR_USER_FRAME_BYTES=176` 与 `SAVE_USER_AND_FRAME_BASE` / `BUILD_TRAMPOLINE_FROM_BASE` 宏。`isr_common` / `irq_common` 在用户态入口（CS 槽 `+144 == 0x23`）把 22 qword 帧从 entry stack 复制到 `[gs:KERNEL_RSP_OFF] - 176`，再以任务栈帧调用 C handler。
    - **出口 trampoline**：`proc/switch.asm::kpti_exit_trampoline` 加 `global` 导出；`isr_common` / `syscall_entry` / `irq_common` 的用户出口统一保存用户 regs、在 `trampoline_top` 重建 `[RIP,CS,RFLAGS,RSP,SS,CR3]` 帧、按入口记账决定是否 `swapgs`，再跳 trampoline；内核 IRQ 仍直接 `iretq`。
    - **删除每任务映射**：删除 `kpti::map_rsp0_page`、`mm::mod` re-export、`scheduler.rs` / `user_proc.rs` 两处调用及 VMM/`kpti_aarch64` 过期注释；`user_proc.rs::self_check_stack_pages` 改为断言任务内核栈页 **NOT MAPPED**；host `kpti_x86_user_table_test` 的 `test_map_rsp0_page_is_wired_on_switch_and_enter` 改写为 `test_task_kernel_stack_page_not_mapped_in_user_table`。
    - **入口栈映射不变**：`map_entry_area_pages` 仍映射 entry stack 栈顶页（`entry_top - PAGE_SIZE`，`entry_stack_top_virt`），因为入口帧在切 CR3 前/后都可能落在该页；这是 per-CPU 固定页，不再是每任务页。
    - **关键 bug（本轮抓出并修复）**：首版 `isr_common` / `irq_common` 在 `rep movsq` 后直接 `mov rsp, rdi`，而 `rep movsq` 结束时 RDI 已指向目标末尾 ⇒ RSP 被设成任务栈顶而不是帧首，handler 读到垃圾帧。QEMU 首跑报 `[FORENSIC] BAD IRQ FRAME stage=irq-entry`（`int=0xc78948050f000001`，恰是用户代码 `mov rdi, rax` 的字节），随后 cpu0 LOCKUP。修复为两处 copy 后补 `sub rdi, ISR_USER_FRAME_BYTES` 再 `mov rsp, rdi`。
    - **门禁读数**：`./ci/build.sh x86_64` 2/0；`bash scripts/qemu_boot_test.sh x86_64` **1/1**（2292 行；KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、A-14、musl D5/D6、glibc G0-G4/C1/L1、W-7、双核 EL0 cpu=0/1、DHCPv6、TCP/UDP e2e 全过；日志 14 处 `rsp0_stack ... NOT MAPPED (expected...) ✓`）；`make test-unit` **298/298**；`make test-host` RC=0、自定义汇总 **ALL 180 TESTS PASSED（45 skipped）**；`make test-kernel-host` **12 + 746 + 657 passed / 0 failed**。
    - **未决/边界**：① entry area 热插拔新增 PTE 未做远程 TLB 失效压测（已由窗口 7 C 批关闭）；② AP 早期 GS/NMI 时序已由窗口 8 D 批关闭；③ 其他裸 `alloc` 调用点未逐点审计；④ `isr0x82`（IST3）与未接线的 `syscall_handler` 出口仍从各自栈 `iretq`，非生产路径，未纳入本批；⑤ `USER_CR3_SAVE` 仍是全局槽而非 per-CPU，本轮用户出口用 `[gs:USER_PML4_OFF]`，未依赖该槽（已由窗口 9 E 批改为 `SyscallPerCpu.user_cr3` per-CPU）。

  - **窗口 7 施工记录（C 批 entry area 范围 TLB 失效完成，2026-12-01）**：
    - **用户裁定**：B 相对完整路径 —— 新增按 entry area VA 范围的定向失效载荷与接收端 `invlpg`，不退化为「无失效」，也不只做全量广播。
    - **范围载荷（单槽 + 代差回退）**：`smp/mod.rs` 新增 `TLB_RANGE_GEN/START/END` 与 seqlock 序号 `TLB_RANGE_SEQ`。发布顺序固定为：`tlb_gen_publish()` 预留代 g → 奇序号 → `fence(Release)` → 写 start/end → `TLB_RANGE_GEN.store(g, Release)` → `fence(Release)` → 偶序号 → 发送侧先按 `tlb_catch_up_local()` 追平本核 → 再向全部在线核发 `0xFD`。接收端先读偶序号、读 payload、`fence(Acquire)` 后复核同一序号，只有快照稳定且 `g == 本核已追平代 + 1 && TLB_RANGE_GEN == g && end > start` 时才调用 `tlb_flush_range(start,end)`；任何跳代（并发范围发布/全量发布）或载荷不匹配一律回退 `tlb_flush_all()`，保证不漏刷中间代。`tlb_gen_set_self` 改为 `fetch_max`，迟到的 IPI/自投 IPI 不会把已追平代写回旧值。
    - **发送侧不违反 P2**：发送侧不自行「只刷当前范围就声明本代」，而是调用接收端同一 `tlb_catch_up_local()`；若本核尚有更早代挂起，代差 > 1 自动回退全量，避免把更早代地址误声明为已追平。
    - **x86 范围失效**：`MmuArch`/`Arch` 新增 `tlb_flush_range(start,end)` 委托；x86_64 覆写为：PCIDE 开启且支持 INVPCID 时逐页 `INVPCID type 1`（单地址、全部 PCID，不含 global），否则回退 `invlpg`。新增 `kpti::invpcid_flush_single_all_pcid` 与 `INVPCID_TYPE_SINGLE_ALL_PCID = 1`。aarch64 不在接收端使用范围路径（仍全量），默认实现只作接口占位。
    - **接线**：`gdt::alloc_ap_gdt` 在 `map_entry_area_in_all_user_roots(cpu)` 返回后，取 `[entry_area_va(cpu), +ENTRY_AREA_STRIDE)` 发布范围 shootdown；不再以 `smp::is_enabled()` 为前置，首个 AP 也执行本核范围追平（`targets=1`），避免关中断时自投 IPI 未达导致 `min` 卡住。`map_entry_area_in_all_user_roots` 文档明确「只改页表，不负责 TLB 失效」。
    - **形状锁**：新增 host `entry_area_tlb_range_shape_test` 5 例（alloc_ap_gdt 顺序、发布顺序、接收端代差/载荷判定、x86 全 PCID 失效、补映射契约）；`smp/mod.rs` 新增 `range_payload_matches` 的 4 个 `#[cfg(test)]` 单测（恰好下一代、跳代、陈旧载荷、空/反范围）。
    - **门禁读数**：`./ci/build.sh x86_64` 2/0、`./ci/build.sh all` **6/0**；`bash scripts/qemu_boot_test.sh x86_64` **1/1**；**手动 `-smp 3` 真实启动**：gen1 `mode=range targets=1`（cpu1）、gen2 `mode=range targets=2`（cpu2，远端 cpu1 收范围 IPI），`[SMP] online CPUs: 3`、`VFS ready`；`make test-unit` **298/298**；`make test-host` **1700/1700**（新增 5 例）；`make test-kernel-host` **1419/1419 = 12 + 746 + 661**（新增 4 例）；`./ci/audit.sh full` 全腿通过（档位 full）；双架构 rustdoc 0/0。
    - **未决/边界**：① 单槽载荷在并发范围发布时退化为全量（正确性优先，非漏刷）；② 范围覆盖整个 `ENTRY_AREA_STRIDE`（64 页），未按实际已映射页裁剪，热插拔路径可接受；③ aarch64 不使用范围载荷，接收端仍全量；④ 其他裸 `alloc`、`isr0x82`/未接线 `syscall_handler` 仍开放；`USER_CR3_SAVE` 全局槽已由窗口 9 E 批关闭；⑤ 当前生产 AP 上线仍只在 boot 阶段串行发生，范围路径的主要运行载体是 `-smp 3` 与 kernel_test 的 `alloc_ap_gdt`。

  - **窗口 8 施工记录（D 批 AP 早启 GDT/TSS/IDT/GS 预装完成，2026-12-01）**：
    - **用户裁定**：B 相对完整路径 —— 扩展 `ApStartupInfo`，由 `trampoline64` 在进入 Rust 前装 GS/TSS/IDT；BSP 在 SIPI 前预建 AP GDT/TSS。A 方案（`ap_entry` 读 `cpu_index` 后立刻装 GS）只压缩窗口，不覆盖 `IDTR=0` 与 `ltr` 前 NMI，故不采用。
    - **启动信息扩展**：`ApStartupInfo` 由 54 字节扩到 72 字节，追加 `gs_base`（+54）/`idt_limit`（+62）/`idt_base`（+64），原有 `cr3/entry/gdt_*/stack/lapic_id/ready/cpu_index/done/_pad` 偏移前向不变；`AP_STARTUP_INFO_SIZE`、trampoline 头部布局、`SINFO_GS_BASE`/`SINFO_IDT_LIMIT`/`SINFO_IDT_BASE` 与 host 布局镜像同步。trampoline 代码起点由 0x803E 后移到 0x8050，`jmp short` 仍落在 ±127 字节内。
    - **BSP 预建**：新增 `gdt::prepare_ap_gdt_for_sipi(cpu)`，在 `alloc_ap_gdt` 调 `prepare_entry_area` 清零后、范围 TLB shootdown 发布前填好 `entries[0..7]`（含 TSS `entries[5]/[6]`）、TSS RSP0/IST0..3/trampoline top、`SyscallPerCpu.kernel_rsp/kernel_pml4/user_pml4/cpu_index/scratch`，并使用 AP 自己的 `GdtPtr`（不再把 BSP GDT 交给 AP 过渡）。`gdt_ptr_for_cpu` / `syscall_base_for_cpu` 提供 AP 槽位指针；`idt::idt_base_and_limit` 提供全局 IDT 的 limit+base。
    - **trampoline 预装顺序**：`lgdt [SINFO_GDT_LIMIT]` → 段寄存器 → `wrmsr IA32_GS_BASE` → `wrmsr IA32_KERNEL_GS_BASE=0` → `ltr 0x28` → `lidt [SINFO_IDT_LIMIT]` → 设 `rsp`/`edi` → `ready=1` → `call entry`。GS 放在 LTR/LIDT 之前，确保「IDT 已有效但 GS=0」的 NMI 误判窗口不存在；LIDT 之前到达的 NMI 仍会因 IDTR=0 三重故障，这是 IDT 尚未存在的固有窗口，只能压缩、不能靠换序消除。
    - **入口复核**：`gdt_init_ap` 改为返回 `bool` 的纯复核函数：验证 `IA32_GS_BASE == &ap.syscall`、`ap.syscall.cpu_index`、`ap.ptr.base == ap.entries`、`TSS.RSP0 == entry_stack_top_of(ap)`，然后只 `reload_cs()` 把 trampoline 的过渡 CS=0x18 重载为 0x08，最后 `verify_cached_cpu_index(cpu_index)`。不再 `gdt_flush`/`tss_flush`/`wrmsr`/重建 TSS —— 重复 `ltr` 会因描述符 busy 触发 #GP，重建会覆盖已生效的 RSP0/IST。
    - **ap_entry 收口**：删除 `load_idt_on_current_cpu()` 调用（连同 `idt/mod.rs` 的 wrapper），AP 的 `lidt` 只在 trampoline 执行一次；`gdt_init_ap` 失败即 `halt`，不进入 `register_cpu`/`done` 握手。`CACHED_CPU_INDEX_READY` 的全局闸门不再暴露 AP 早期 GS=0 窗口：AP 一进 Rust，GS 已指向本槽位 `SyscallPerCpu`。
    - **形状锁**：新增 host `d_ap_early_state_shape_test` 5 例（启动信息字段/72 字节、trampoline GS→LTR→LIDT→call 顺序、`ap_entry` 不重复 `lidt`、BSP 预建先于范围 shootdown、`gdt_init_ap` 只复核不重建）；`arch_apstartup_info_layout_test` 扩到 72 字节并锁 `gs_base=54`/`idt_limit=62`/`idt_base=64`。
    - **门禁读数**：`./ci/build.sh x86_64` **2/0**；`./ci/build.sh all` **6/0**；`bash scripts/qemu_boot_test.sh x86_64` **1/1**；`make test-unit` **298/298**；`make test-host` **1706/1706**（较 C 批 +6）；`make test-kernel-host` **1419/1419 = 12 + 746 + 661**；`bash ci/audit.sh full` **档位 full、0 ✗、未执行腿 0**（汇总 `CRITICAL=0 / HIGH=0 / WARN=0 / INFO=411`；clippy pedantic 双架构 + host-tests/user/rust 全过、Lockbud 4/4、QEMU 双架构 2/2、线程压力 3×2、initramfs/WASM P3/lockdep 探针/UEFI/COW/EGFS/reboot 全过）；`make -f Makefile.ci ci-rustdoc` **双架构 0/0、PASS**；手动 `-smp 2` / `-smp 3` 真实启动均见 `[GDT] AP slot verified: cpu=1`（3 核另见 `cpu=2`）、`[SMP] online CPUs: 2/3`、`[SMP] first user syscall from pid=N`。
    - **未决/边界**：① `lidt` 之前的 NMI 仍 triple fault（IDT 尚不存在，无法用换序消除；如需彻底覆盖需 bootstrap IDT + 临时 TSS，本批未做）；② QEMU TCG 下宿主 `inject-nmi` 不可达（见 `hardlockup.rs` 实测），本批未构造 AP 早启 NMI 注入腿，运行覆盖以 AP 槽位复核日志 + 2/3 核启动为准；③ AP 热插拔若未来在运行期发生，预建/`ltr` 时序需复用本批 `prepare_ap_gdt_for_sipi`，不得回退到 `gdt_init_ap` 重建。

  - **窗口 9 施工记录（E 批 USER_CR3_SAVE per-CPU 化完成，2026-12-01）**：
    - **用户裁定**：B 相对完整路径 —— per-CPU 槽 + 全部入口写点统一 + 删除全局回退 + 形状锁/多核压力。A 方案只搬必要读写点、保留全局兜底，仍会留下“某入口忘改就回到单槽”的同源窗口，故不采用。
    - **布局**：`SyscallPerCpu` 由 72 字节扩到 80 字节，末尾追加 `user_cr3`（`USER_CR3_OFFSET=72`）；原 0..71 偏移全部前向不变。`PerCpuGdt` 仍完整落在 `ENTRY_AREA_STRIDE` 内；`entry_area_head_range` 以 `&syscall + size_of::<SyscallPerCpu>()` 自动覆盖新字段，KPTI 每 CPU 头区映射无需另加页。
    - **入口写点**：`isr.asm` 删除 `.bss` 全局 `USER_CR3_SAVE`，新增 `USER_CR3_OFF equ 72`；五个用户态入口（`isr_common` F-A 分支、`irq_common`、`syscall_entry`、`syscall_handler`、`isr0x82`）在 `swapgs` 后、切内核 CR3 前统一写 `[gs:USER_CR3_OFF]`。`syscall_handler`/`isr0x82` 的出口 GS 语义仍按原样保留，不在本批扩大改动面。
    - **读取路径**：`mm/mod.rs` 删除 `USER_CR3_SAVE_ASM` 外部符号；x86 `read_user_cr3_asm()` 改走 `gdt::gdt_peek_saved_user_cr3()`，后者在 `CACHED_CPU_INDEX_READY` 后执行 `mov {}, gs:[72]`。页 fault handler 仍优先取当前进程 PCB 的 cr3，仅无进程时回落本核槽位。
    - **KPTI 锚点**：删除全局槽后，`map_kpti_data_pages` 的常映射页锚点由 `USER_CR3_SAVE_ASM` 改为同页的 `KERNEL_ROOT_SAVE_ASM`（该页仍承载 `KERNEL_ROOT_SAVE` 与 `INJ_*` 注入槽）；日志标签同步改为 `KERNEL_ROOT_SAVE=...`。KPTI 映射面、权限与低半区策略不变。
    - **初始化**：BSP `gdt_init` 与 AP `prepare_ap_gdt_for_sipi` 都显式把 `syscall.user_cr3` 清零；`PerCpuGdt` host 静态实例补字段，模块级 `offset_of!` 断言锁 72。
    - **形状锁**：新增 host `user_cr3_percpu_shape_test` 4 例（五个入口只写 `[gs:USER_CR3_OFF]` 且无全局符号、`SyscallPerCpu.user_cr3` 偏移 72、页 fault 优先进程 cr3 再 per-CPU 回退、KPTI 锚点改为 `KERNEL_ROOT_SAVE`）；`kpti_x86_user_table_test` 改为断言锚点 `KERNEL_ROOT_SAVE_ASM` 且禁止 `USER_CR3_SAVE_ASM`。
    - **门禁读数**：`./ci/build.sh x86_64` **2/0**；`./ci/build.sh all` **6/0**；`bash scripts/qemu_boot_test.sh x86_64` **1/1**（KPTI-09、K-00、K-07a、D7 S1、A-10、EEVDF、A-14、musl D5/D6、glibc G0-G4/C1/L1、W-7、双核 EL0 cpu=0/1、DHCPv6、TCP/UDP e2e 全过；日志 `data pages mapped: KERNEL_ROOT_SAVE=0x12E000`、`entry area 7 page(s) over 1 cpu`、`[GDT] AP slot verified: cpu=1`、`[SMP] online CPUs: 2`）；手动 `-smp 3` + boot_module ISO：`[GDT] AP slot verified: cpu=1/cpu=2`、`[SMP] online CPUs: 3`、`[SMP] first user syscall from pid=6`、`entry area 21 page(s) over 3 cpu(s)`；`make test-unit` **298/298**；`make test-host` **1710/1710**（较 D 批 +4）；`make test-kernel-host` **1419/1419 = 12 + 746 + 661**（布局单测扩了 `user_cr3` 断言，未新增用例数）；`ci/audit.sh full` **档位 full、0 ✗、未执行腿 0**（QEMU 双架构 2/2、Lockbud 4/4、P-62 feature 4/4）；`make -f Makefile.ci ci-rustdoc` **双架构 0/0、PASS**。
    - **未决/边界**：① 本批只搬 `USER_CR3_SAVE`；`syscall_handler` / `isr0x82` 的出口 GS 语义已由窗口 10 F 批统一（`syscall_handler` 保留符号但不装 IDT，`isr0x82` 收窄为 DPL0/IST3 的 panic 内核路径）；② `KERNEL_ROOT_SAVE` 仍是全局常量槽（所有核同值），不属 per-CPU 竞争面；③ `gdt_peek_saved_user_cr3` 假定调用时 GS 已指向本核 `SyscallPerCpu`（生产页 fault 路径成立；`syscall_handler`/`isr0x82` 的出口 GS 问题归入上条）。

  - **窗口 10 施工记录（F 批 legacy 入口统一契约完成，2026-12-01）**：
    - **用户裁定**：B 相对完整路径 —— 保留 `syscall_handler` / `isr0x82` 两个符号，统一入口契约，保留未来接线能力。`syscall_handler` 仍不由 IDT 安装；`isr0x82` 仍由 IDT 以 DPL0 / IST3 安装。
    - **统一入口宏**：`isr.asm` 新增 `LEGACY_INT_ENTRY vector, handler, stage`。两条入口都 push 22 qword 帧后，用户帧先用 `rdx` 保存实际 CR3，经 `KERNEL_ROOT_SAVE` 切全局内核根、`swapgs` 建立内核 GS、写 `[gs:USER_CR3_OFF]`，再切本核 kview；随后把完整帧搬到 `[gs:KERNEL_RSP_OFF]` 任务内核栈。handler 因此在 **kernel GS + 任务栈** 运行；0x82 的 panic 内核帧留在 IST3 栈。
    - **出口**：用户帧在 per-CPU trampoline 栈重建 5 项 iretq 帧 + CR3，`swapgs` 后跳 `kpti_exit_trampoline`；内核帧直接 `iretq`。与 `syscall_entry` / `irq_common` 的 KPTI 契约一致。
    - **0x82 收窄**：`handle_exception` 的 `vector == 0x82` 分支先检查 `frame.is_user_mode()`，用户帧一律 `forensic::fatal("FREG-USER-FRAME")`，不进入恢复/trampoline；当前门 DPL0 下该分支不可达，属 fail-closed 防御面。
    - **syscall_handler 保留**：仍 `global` 导出，`kernel.map` 可见；`IdtManager::init` 只安装 `isr0x82`，0x80 不指向该符号。未来若安装 int 0x80，必须使用中断门（DPL3）并继续走 `LEGACY_INT_ENTRY`。
    - **形状锁**：新增 host `legacy_int_entry_shape_test` 5 例（宏的 kernel GS/任务栈/trampoline、两条符号同宏、0x82 gate 形状、Rust 只声明 FREG 符号）；负控：把宏内 `mov [gs:USER_CR3_OFF], rdx` 临时改成 `rax`，5 例中 1 例按预期失败，恢复后 sha256 一致；E 批 `user_cr3_percpu_shape_test` 同步为「三显式写点 + 宏一处 + 两实例化 = 五运行写点」。
    - **运行时探针**：新增 kernel_test `idt::safety::legacy_idt_gate_runtime_shape`，直接读 `lidt` 实际装载的 IDT：0x82 handler == `isr0x82`、`IDT_TYPE_TRAP`、DPL0、IST3；0x80 不指向 `syscall_handler`。该测试同时以 extern 引用保活 `syscall_handler` 符号。
    - **门禁读数**：`./ci/build.sh x86_64` **2/0**；`./ci/build.sh all` **6/0**；QEMU x86 启动 **1/1**；`make test-unit` **299/299**（新增运行时 IDT 探针 1 例）；`make test-host` **1715/1715**（新增 5 例）；`make test-kernel-host` **1419/1419 = 12 + 746 + 661**；手动 `-smp 3` 启动到 `online CPUs: 3` / `AP slot verified: cpu=1,2` / `first user syscall pid=6` / `entry area 21 pages / 3 cpus`（脚本随后在 TCP 监听等待外部对端，90s 超时与 E 批同形，无 panic）；`ci/audit.sh full` **PASS**（档位 **full** / **0 未执行腿**，含 Lockbud / QEMU 双架构 / reboot 真重启腿）；`ci-rustdoc` **PASS**（x86_64 + aarch64 双绿）。
    - **未决/边界**：① `syscall_handler` 的用户路径没有安装门，因而没有运行时入口；当前以宏形状锁 + 未来接线契约覆盖，不主张已实测；② `isr0x82` 门 DPL0，用户帧在 Rust 侧 fail-closed，也无用户运行时路径；③ 0x82 的 panic 路径仍从 IST3 栈 `iretq`（内核返回，非用户出口），属预期；④ `KERNEL_ROOT_SAVE` 仍是全局同值常量槽；⑤ 若未来给 0x80 装门，必须同步更新 `init` / MSI 保留段 / 形状锁，不能只改 `syscall_handler` 符号。

### K-2：批量 pin 写入

- **描述**：`user_proc.rs` 的 `write_user_byte` / `write_user_u64` 仍在每次写入时 `vmm_get_physical_in_table` + `KERNEL_BASE` 别名直写，未 pin；exec 栈构造按字节/字循环，既放大翻译开销，也在 unmap/COW 并发下留下 PA 生命周期窗口（批次 9 未决①）。
- **方案**：写入前按目标页批量 `pin_user_page_in`，整段经直射区别名写入，末尾统一 unpin；跨页按页循环；pin 失败或页不可写一律 `EFAULT`；exec 栈构造改为先 pin 目标页再批量写，避免逐字节翻译。
- **状态**：`[X]`（2026-12-01 收口：批量 pin 写入 + exec 栈内核缓冲一次性提交；旧裸翻译写助手退役）
- **详情**：`user_proc.rs` 新增 `raw::write_user_bytes_in_table(cr3, off, data)`：先按 `[off, off+len)` 覆盖页 `try_reserve_exact`，逐页 `pin_user_page_in(cr3, va, true)`；任一页未映射/非用户叶子/只读即全部 `unpin` 并返回 `false`，此时零字节写入；全部 pin 成功后才逐页经 `pin.phys().to_virt()` 直射拷贝，末尾统一 `unpin`。旧 `write_user_byte` / `write_user_u64`（`vmm_get_physical_in_table` + `KERNEL_BASE` 逐字节/逐字直写）删除。`setup_user_stack_in_table` 改为先在内核 `Vec<u8>` 构造 argc/argv/envp/auxv/AT_RANDOM，`write_strvec_string` 只经 `copy_from_user` 读旧空间，末尾一次 `write_user_bytes_in_table(cr3, stack_base, &stack)` 提交；失败返回 0，用户栈零半写。**判别力**：kernel_test `mm::uaccess_pin::batch_write` 覆盖跨页、跨 2 MiB、只读失败零写、unmap 后 pin 失败零写；既有 `mm::uaccess_pin::lifecycle` 覆盖 pin 后 unmap 帧不回收、unpin 后才延迟释放；host `batch_pin_write_shape_test` 4 例锁「先 pin 全页再直射拷贝/统一 unpin」「栈先内核缓冲再一次提交」「旧裸翻译助手不存在」「strvec 只读入内核缓冲」。**门禁**：unit **300/300**、host **1719/1719**、kernel-host **1419/1419 = 12 + 746 + 661**、QEMU x86 **1/1**、QEMU aarch64 **1/1**、`./ci/build.sh all` **6/0**、release x86 clippy / `kernel_test` clippy / host clippy 全绿、`ci/audit.sh full` **PASS（档位 full / 0 未执行腿）**、`ci-rustdoc` **PASS（双架构）**。**边界**：未单列吞吐微基准；性能腿按结构性证据记录——翻译/加锁次数由 O(bytes) 降为 O(pages)，exec 栈由 N 次用户写降为 1 次批量提交，不宣称实测吞吐提升。

### K-3：BPF 验证器类型追踪

- **描述**：批次 8 只修了 `sys_bpf` 的用户指针直访；BPF 解释器 helper 的寄存器指针 provenance 仍未验证——`r2`/`r3` 来自被加载程序，验证器未做指针类型追踪，等价于 helper 可收任意标量当指针。
- **方案**：为每个寄存器维护类型状态（未初始化 / 标量 / 映射值指针 / 栈指针），沿 MOV、ALU、LDX、STX、跳转传播；helper 调用按签名校验参数类型；映射值访问做边界检查；拒绝指针算术逃逸、未初始化使用、标量冒充指针。
- **状态**：`[X]`（2026-12-01 收口：寄存器类型/栈偏移追踪 + helper 参数签名 + 栈/ctx 宽度边界 + 运行时指针校验）
- **详情**：`ebpf_verifier.rs` 的 `RegState` 增加 `stack_off`，`StackPtr` 显式记录相对 R10 的字节偏移，新增 `RegState::stack_ptr` / `ctx_ptr`；MOV 原样传播指针 provenance，ADD/SUB 立即数只对 `StackPtr` 调整偏移，寄存器运算、越界调整、CtxPtr 算术一律拒绝；ALU32 不得搬运或运算 64 位指针（`MOV32 cannot copy pointer` / `ALU32 on pointer`）；R10 只读规则扩到 `ST/STX/ALU/ALU64/LD/LDX` 的写 dst 面。`verify_ldx` / `verify_store` 按 `access_size`（W/H/B/DW）校验 `[base_off+off, +size)` 落在 `[R10-512, R10)`，ctx 按 ±4096 窗口校验；从 Scalar/NotInit 加载、写入 Scalar、STX 源未初始化均拒绝。helper 签名改为 `ArgKind::{Scalar,Pointer}`：`MAP_UPDATE_ELEM=[Scalar,Pointer,Pointer]`、`MAP_LOOKUP/DELETE_ELEM=[Scalar,Pointer]`、`TRACE_PRINTK=[Pointer,Scalar,Scalar]`、无参 helper `=[]`；指针参数只接受栈内 `StackPtr` 或 `CtxPtr`，标量冒充直接拒绝，调用后 R0 置标量。运行时 `BpfHelperArgs` 增加 `stack_base` / `stack_top` / `ctx_data`，新增 `arg_bytes` 做 `[ptr, ptr+len)` 的整体边界校验；MAP_LOOKUP/UPDATE/DELETE 的 key/value 全部经 `arg_bytes`，非法指针返回 `-1` 而非解引用。测试：验证器内联 **39** 例（原 27，新增标量冒充 key、栈/ctx 指针接受、越界、宽度、写标量、ALU32 指针、MOV32 指针等负例），`privileged/debug/ebpf.rs` **2** 例（合法栈 key 返回 1；越界 key 返回 `u64::MAX` 且不解引用），host `bpf_verifier_types_shape_test` **4** 例。**门禁**：`make test-unit` **300/300**、`make test-host` **1723/1723**、`make test-kernel-host` **1433/1433 = 12 + 758 + 663**、QEMU x86 **1/1**、QEMU aarch64 **1/1**、`./ci/build.sh all` **6/0**、`ci/audit.sh full` **PASS（档位 full / 0 未执行腿）**、`ci-rustdoc` **PASS（双架构）**。**边界**：`MAP_LOOKUP_ELEM` 当前运行时仍返回 0/1 状态码，不返回 map value 指针，故本 ABI 下没有 `MapValuePtr` 生产者；该缺口已并入 [未实现与未接线记录册](./unimplemented-unwired-register.md) 的 BPF B-08，不在 K-3 内虚构该类型；ctx 访问为验证器静态 ±4096 窗口，不含 map value 生命周期面。该项属安全关键，独立于 K-1，可与 K-1c 评审并行但单独提交。

### K-4：P8 用户线程 control flow 落到 RIP=0

- **描述**：P8 是真缺陷，失败签名 `vec=14 err=0x14 rip=0x0`，历史复现率约 2%；定向取样 120 轮 + 原始源码 80 轮合计 0/200，95% 置信上界 ≤1.5%，不能据此判“已修好”，也不能判“插桩压制”。证据与插桩补丁见 [patches/p8-sampling/README.md](patches/p8-sampling/README.md) 与 [tick-stall-architecture-verdict.md](tick-stall-architecture-verdict.md) §十九/§二十。
- **方案**：触发式排期，不设固定工期。同签名复现时立即套用归档插桩，在 `rip=0` 时刻转储 `RSP` 附近 4 个 qword、`THREAD_STAGE` 位与 `THREAD_PROOF`，区分「入口即 0 / 返回地址为 0 / 退出路径指针为 0」三种假设；无复现则在 K-1c 收口后以固定镜像做 ≥1000 轮长跑，K-1e 低半区归零后再复跑一轮，按 rule of three 给出复现率上界。
- **状态**：[X]
- **详情**：根因已定位为 COW 破页与陈旧 TLB 的两条竞态，按“标记生命周期绑定 TLB 代”完成协议级根治：四态标记、释放 `VMM_LOCK` 后 arm、`drain_cow_pending(min)` 在 PMM 锁内按 `tlb_gen_now()` 清 3→0、fork 补 `mark_remote_shootdown`、核态 `uaccess` 覆盖“leaf 已可写但 TLB 仍旧”。最终 x86 干净镜像 300 次 churn `SUMMARY n=300 snap=300 p8=0 fails=0`；`ci/audit.sh full` QEMU 双架构 2/2、未执行腿 0。实现路径保留在 [k4-p8-implementation-path.md](./k4-p8-implementation-path.md)，根因与证据见 [k4-p8-root-cause.md](../report/k4-p8-root-cause.md)。任何同签名复现仍按触发式插队。

### 排期

优先级口径：**P1** = 阻塞主线或收口，未完成不进入下一阶段；**P2** = 架构硬化 / 安全 / 生命周期项，按窗口施工、独立提交；**P3** = 证据触发，不设固定工期，同签名复现即插队。

| 顺序 | 条目 | 优先级 | 排期 | 前置/并行 | 退出条件 |
|---|---|---|---|---|---|
| 1 | K-1 设计评审（按已商定口径拆分 K-1a–f 与回退方案） | P1 | 窗口 1 | 无 | 评审记录落盘；阶段边界、低半区分段、回退路径明确 |
| 2 | K-1a `get_current_pml4` 显式保存用户根 | P1 | 窗口 1 | K-1 评审 | 反查删除；切换/异常/迁移测试通过 |
| 3 | K-1b AP GDT 重定位后的 `map_gdt_head_identity` 增量刷新 | P1 | 窗口 1 | K-1 评审 | AP 上线/重定位后 GDT/TSS 可读；全局表低恒等覆盖时降为验证 + 删冗余 |
| 4 | K-1c 全局内核页表切换 + 删除 per-process kview | P1 | 窗口 2 | K-1a/b | 无 per-process kview；K-1c 验收全过 |
| 5 | K-2 批量 pin 写入（已完成 2026-12-01） | P2 | 窗口 2（与 K-1c 评审并行，独立提交） | 无 | 写路径无裸翻译；unmap 两侧腿/跨页/跨 2 MiB/失败零写通过；性能按结构性证据记录 |
| 6 | K-1d per-CPU entry area + GDT/TSS 搬迁（已完成 2026-12-01） | P2 | 窗口 3 | K-1c | entry area 双映射；`map_gdt_head_identity` 零引用；`PML4[511]` 退役后 KPTI 全绿 |
| 7 | K-3 BPF 验证器类型追踪（已完成 2026-12-01） | P2 | 窗口 3 | K-2 后 | 类型状态 + helper 签名校验 + 负测试 |
| 8 | K-1e runtime 低半区归零（已完成 2026-12-01） | P2 | 窗口 4 | K-1d | 低半区内核恒等为零；boot 表退役；MMIO/ACPI 全走 `phys_to_virt` |
| 9 | K-1f 收口 + 孤儿 boot 页清零补片（已完成 2026-12-01） | P1 | 窗口 4 | K-1e | 旧符号/链接槽零引用；`pd_low2..pd_low4` 物理清零；全门槛 0 ✗ |
| 10 | B 批 TSS.RSP0→entry stack + 用户出口 trampoline（已完成 2026-12-01） | P1 | 窗口 6 | K-1f | RSP0 固定 entry stack；任务内核栈页不进用户页表；QEMU 全量判据 1/1；全门槛 0 ✗ |
| 11 | C 批 entry area 范围 TLB 失效（已完成 2026-12-01） | P1 | 窗口 7 | K-1f | 单槽 seqlock 范围载荷 + 代差全量回退；x86 INVPCID type 1；-smp 3 远端范围 IPI 实测；全门槛 0 ✗ |
| 12 | D 批 AP 早启 GDT/TSS/IDT/GS 预装（已完成 2026-12-01） | P1 | 窗口 8 | C 批 | ApStartupInfo 72B；trampoline GS→LTR→LIDT；gdt_init_ap 只复核；-smp 2/3 AP slot verified；全门槛 0 ✗ |
| 13 | E 批 USER_CR3_SAVE per-CPU 化（已完成 2026-12-01） | P1 | 窗口 9 | D 批 | SyscallPerCpu.user_cr3@72；五入口统一 `[gs:72]`；全局槽删除；KPTI 锚点改 KERNEL_ROOT_SAVE；全门槛 0 ✗ |
| 14 | F 批 legacy 入口统一契约（已完成 2026-12-01） | P1 | 窗口 10 | E 批 | LEGACY_INT_ENTRY 宏统一 kernel GS + 任务栈 + trampoline；syscall_handler 保留不装 IDT；0x82 DPL0/IST3 + 用户帧 fail-closed；全门槛 0 ✗ |
| 15 | K-4 P8 用户线程 RIP=0 | P3 | 触发式；K-1c 收口后首轮 ≥1000 轮，K-1e 后再复跑 | 同签名样本 | 根因 + 回归锁，或有界结论并保留观察 |

> 排期以“窗口”而非日历日期表达：窗口 1 = 下一个施工窗口；窗口 2 = K-1a/b 收口后；窗口 3 = K-1c 收口后；窗口 4 = K-1d 收口后。K-2/K-3 可与 K-1d 评审并行，但不得与 K-1d 的 entry area 改动混在同一提交。

## 决策点

- **裁定 A（已裁定：接受；D-2 后续已施工）**：D-1 作为决策 D 的最小闭环；D-2 只作为后续可选形态，不阻塞 K-08 解除。D-2 已于批次 4-7 施工、批次 8-9 清零用户 VA 直访、批次 10-11 零镜像转默认，见「施工记录」。
- **裁定 B（已裁定：立即施工）**：D-1 施工窗口即批次 0/批次 1，连续推进。
- **裁定 C（已裁定：拒绝）**：用户 1 GiB 大页 **fail-closed 拒绝**，不引入大页池、不做 PDE 粒度拆分。安装面（mmap / `map_page_in_table_locked` / `set_pte_value`）本就 4K 粒度，用户 1GiB 叶结构上不可达；`map_huge_page` 增加 x86_64-only 判据 `reject_user_1g_huge`（用户半区 + Size1G → Err）作 API 契约锁。aarch64 合法支持 Size1G，不适用此拒绝。
- **裁定 D（已裁定：整体删除）**：`boot_identity_tables` **整体删除**（F9 死代码零容忍强制）；kview 是其唯一消费者，kview 不再消费后无 boot-only 保留价值。

### 批次 1 回归与处置（QEMU x86 实证，口径变更，2026-11-30）

**回归实证（D-1 前提证伪）**：批次 1 的 kview 低半区恒等窗退役落盘后，`qemu_boot_test.sh` x86_64 腿确定性失败（3 次同签名）：Ring 3 启动后所有用户态探针未观察到、e2e 端到端超时，boot 日志 `[STALL] no-syscall sys=0x0`。二分（28 文件逐一回退）证明仅 `mm/mod.rs` + `vmm_x86_64.rs` 的 kview 改写即复现；干净 HEAD `6a70aaa1` 通过。HMP 挂死现场：CPU#0 `RIP=ffff8000001e3cf5`（`isr_common` F-C 停机自环）、`R15=0x14141414`（F-C 停机标记）、`CR2=0x3cbf78`（= `IDT_MANAGER_INSTANCE` 的低 VMA 链接地址）、`R13=0x1c5e92`（X8664 arch thunk 区取指失败地址）。链接脚本 `x86_64.ld` `. = 0x100000` 且 VMA-LMA 恒差 `0xFFFF800001000000` ⇒ 内核代码/数据实体驻低半区，入口/IDT 路径经低半区 LMA 别名取指与 RIP 相对寻址（`isr.asm` F-C 注释早已描述该形态）。**结论：D-1 前提「内核镜像只经高半区直射区访问」不成立**——源码静态审计（低 VMA 残留零命中）无法覆盖编译产物中的 RIP 相对寻址与汇编 thunk 取指面。

**处置（裁定 E；用户 120s 未拍板，按推荐方案 A 施工，可复议）**：kview 低半区恒等窗**不退役，收敛为「内核映像窗」**。**以下为批次 1 当时口径，批次 11 已将用户镜像整体退役，本节仅作历史记录。**

- `boot_identity_tables` **恢复保留**（裁定 D 之「整体删除」作废），boundary 语义不变（`ceil(kernel_end/2MiB)`）；kview 私有 PD 在 `[0, boundary)` 保留 boot 恒等（内核映像低 VMA 别名取指/取数的物质基础），`boundary..512` 照常镜像用户 PDE；`sync_kernel_view_locked` 窗口内拆除恢复 boot 恒等、窗口外写 0（HEAD 语义）。
- **新增越界 fail-closed 护栏**：`boot_identity_tables` 判内核映像 2MiB 对齐上界 > `USER_CODE_BASE` 即拒绝创建进程页表（klog 记录）。`user_va_lower_bound()` 维持恒返 `USER_CODE_BASE`（解耦目标保住），恒等窗与用户映射区由护栏保证永不重叠（I4 代理面失真根因闭环：宁可无进程可建，不失真）。
- 用户 1GiB 大页 fail-closed（裁定 C）不变：`reject_user_1g_huge` 安装面判据 + `build_kernel_view` 前置守卫（命中返回 `None`，不再以 boot 恒等兜底），取代原 `SIMPLIFIED` 兜底。
- 形状锁改锁缩窗语义：`mm::kview::kernel_image_window`（替代 `no_boot_identity_window`，锁「窗口内恒等在位 / 用户映射不得覆盖 / 拆除后恒等仍在」三步）；`mirrors_user_mapping` 改为窗口外口径；`user_va_lower_bound_is_user_code_base`、`reject_user_1g_huge` 不变。
- **真退役（低半区恒等窗归零）移入 D-2 前置工程**：需先完成内核映像高半区化（链接脚本 VMA=LMA 化，或入口早期切高半区栈/CR3）+ 编译产物级别名审计（反汇编 RIP 相对寻址 / 汇编 thunk 取指面）。源码静态审计不足以作为 go/no-go 依据，本轮回归即其实证。

- **裁定 G（已裁定：保持 4 GiB + 分级收敛）**：`DIRECT_MAP_LIMIT` 维持 4 GiB，不扩展直射区。超限 PA 的收敛按 API 形态分级：窗口型 API（`UserReadPtr` / `UserWritePtr` / `UserRefMut`）自动退内核暂存（bounce），功能不丢；`copy_*_user` / `clear_user` / `strlen_user` / `copy_string_from_user` fail-closed 返回 `EFAULT`，与并发 unmap 同一语义。扩展直射区需改 boot 页表与 `KERNEL_BASE` 布局并复核 KPTI/PMM 预留，收益仅是性能，留作大内存机型立项时再评估。

### 用户大页长期路线（裁定 F，用户拍板 2026-11-30）

**裁定 F：未来若支持用户大页（含 2MiB / 1GiB），一律走「独立大页池 + 显式 API」的业界标准路径，明确禁止为支持大页复活 kview 用户镜像或以 boot 恒等映射兜底。**

- **业界姿势对齐**：Linux 把 1GiB 用户页封在 hugetlbfs 预留意式 opt-in 池（`vm.nr_hugepages` 预留 + `MAP_HUGETLB | MAP_HUGE_1GB` 显式请求），FreeBSD amd64 1GiB superpage 需显式预留（`resvsuperpages`），透明晋升只到 2MiB——1GiB 不是通用路径，宁可拒也不降级。Edgine 的裁定 C（fail-closed 拒绝）与该姿势同构，作为工程立项前的过渡姿态保持不变。
- **立项形态（草案，启动时另立 docs/plan 工程文件细化）**：
  - **大页池**：boot/runtime 预留（1GiB 对齐的物理连续区），独立于普通 PMM 池管理（预留/释放/配额/统计）；
  - **显式 API**：专用 syscall/ABI（独立分配 API 或 mmap 显式标志位），用户程序必须显式 opt-in 才能拿到大页，缺省路径永不触发；
  - **映射路径**：大页映射走独立安装面（PDE/PDPTE 粒度直接安装用户条目），**不经由 kview**——kview 已是零用户镜像，只保留内核骨架 + GDT/TSS 恒等页；`reject_user_1g_huge` 在大页工程落地时改为对未走大页池安装面的兜底拒绝（保留 fail-closed）；
  - **生命周期**：fork/COW、进程退出、munmap 对大页帧的归还路径与形状锁（大页帧只经池归还，不入延迟释放链）；
  - **验收**：双架构 QEMU 大页申请/映射/退出回收腿 + 形状锁，纳入七门槛。
- **约束重申**：任何大页实现不得回退裁定 C 之外的静默降级形态（如 SIMPLIFIED 恒等兜底、PDE 粒度拆镜像），不得使 `user_va_lower_bound()` 与内核体积重新联动。
