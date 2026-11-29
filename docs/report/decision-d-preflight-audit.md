# 决策 D 开工前置审计：低 VMA 残留（D-1）+ 用户帧计数覆盖（D-2）

日期：2026-11-29。对象：`decision-d-kview-retirement.md` 预研结论的两道开工门。
审计方式：静态源码走查（grep + 逐处读上下文），未改任何行为。基线 HEAD `17715668`。

## 一、D-1 go/no-go：低 VMA 残留审计

**问题**：kview 低半区恒等窗口退役后，内核运行期（kview CR3 下）是否还有经低 VA
（`[0, 4GiB)` 恒等面）取指/取数的路径？零命中 ⇒ 放行 D-1 施工。

**结论：GO（有条件）。零命中不成立——命中 4 处残留，但全部可经直射区改造，
不存在"必须经低 VMA 访问"的路径，即 D-1 不被证伪。**

### 1.1 命中清单（审计期 4 处 + 施工期追加 R5/R6，见 1.6）

| # | 位置 | 形态 | 依赖自认 |
|---|---|---|---|
| R1 | `arch/x86_64/apic.rs` L96/L106 | `(base + reg) as *const/mut u32` 直接解引用 LAPIC（`0xFEE0_0000` 量级 PA 当 VA） | 无注释；调用方 `apic::get_id()` 读 `0xFEE00000`（`arch/x86_64/mod.rs` L46 注释自认 host 无映射即 SIGSEGV） |
| R2 | `arch/x86_64/ioapic.rs` L67/68/76/77 | 同上，IOAPIC（`IOAPIC_BASE_DEFAULT = 0xFEC0_0000`） | SAFETY 注释自认"该帧由**启动恒等映射**覆盖" |
| R3 | `arch/x86_64/smp_init.rs` L214 | `copy_trampoline` 的 `dst = TRAMPOLINE_BASE(0x8000) as *mut u8`，BSP 在 kview 下写 | L201 注释自认"物理地址直接当 VA 用，依赖 boot 期低半区恒等" |
| R4 | `arch/x86_64/acpi.rs` L998 一带 | 已确认**安全**（`va = phys_to_virt(addr)`，注释明说不依赖恒等窗）——列此为**改造范本** | — |
| R5 | `arch/x86_64/acpi.rs` 全表链（施工期新增） | RSDP→RSDT/XSDT→SDT→MADT/FADT/HPET 逐级 `PA as *const` 解引用，含 `parse_madt_entries`/`parse_fadt`/`parse_hpet`/`get_lapic_base`/reset-register 路径 | 逐段读上下文才发现（grep 形态②扫不出间接 PA 解引用），见 1.6 |
| R6 | `arch/x86_64/acpi.rs` `scan_ebda`（施工期新增） | BDA `0x400 as *const u16`（EBDA 段基址，PA 当 VA） | 同 R5 |

### 1.2 已安全面（复核过，不需动）

- `IoMem`（`iomem.rs`）：`mmio_virt(phys) = phys_to_virt(phys)`，VGA `0xB8000`、
  PCI BAR（`IoMem::from_pci_bar`）全部走直射区。
- MSI `0xFEE0_0000`（`pci/msi.rs` L376）：是写进设备配置的消息地址，CPU 不解引用。
- e1000 / storage ring / kmalloc 的 `as *mut u8`：源指针均为已映射 VA。
- 内核映像本身：`x86_64.ld` 的 `:kernel` 段 VMA = `0xFFFF8000_01000000 + LMA`，
  符号地址全在高半区直射区内，RIP 相对寻址天然安全；`:boot` 段（`0x100000` 起）
  只在切表前执行。multiboot 解包经 `phys_to_virt`（`boot/mod.rs` L322-325）。

### 1.3 修复面（建议作为 D-1 批次 0）

R1/R2 改为经 `phys_to_virt`（LAPIC/IOAPIC PA 均 < 4 GiB，直射区覆盖内）；
R3 的**写侧**改 `phys_to_virt(0x8000)`，AP 读侧仍按物理地址（实模式/boot 表期），
aarch64 同名路径可作参照。全部为机械改造，无语义变更。

### 1.4 对预研文档验收门的解释（提请确认）

预研 §验收矩阵写"低 VMA 审计清单为零命中；若发现残留，D-1 停在设计阶段"。
本次命中 4 处但均为可改造项，判定为 GO 的依据是该门的本意应为
"存在**必须**经低 VMA 访问的路径 ⇒ D-1 不可行"。若按字面执行，
则 D-1 停在设计阶段、待用户裁定放行。

### 1.5 未覆盖面（本轮未逐项走查）

- `isr.asm` / KPTI trampoline 内绝对地址引用形态（`.kpti_trampoline` 段在
  `_kpti_trampoline_end` 之前，与用户表共享映射，需单独一轮反汇编核对）。
  **施工期已核**：`isr.asm` 仅有 `cmp` 立即数（`0x1000`/`0x400000`）无解引用，
  `kpti.rs` 仅注释引用——无残留。
- HPET / 未在 grep 形态内出现的间接恒等解引用（函数指针传递 PA 等）。
  **施工期已落实为 R5**（HPET 归入 ACPI 表链一并改造）。
- aarch64 对照面（无 kview，理论上无关，未复核）。

### 1.6 施工期新发现与修复记录（批次 0 实施中补充）

**R5（acpi.rs 表链）与 R6（BDA 0x400）**：批次 0 施工时逐段走读 acpi.rs 上下文，
发现 RSDP→RSDT/XSDT→SDT→MADT/FADT/HPET 全链存在逐级 `PA as *const` 解引用
（`find_rsdp_from_mb2`/`scan_ebda`/`is_valid_rsdp`/`get_rsdt`/两处 `rsdp_ptr`/
两遍 SDT 遍历 header 解引用/`parse_madt_entries`/`parse_fadt`/`parse_hpet`/
`get_lapic_base`/reset-register 路径），以及 BDA `0x400 as *const u16`（R6）。
**方法论结论**：grep 形态②（`*mut u8 = base` 等直接赋值形态）扫不出表链上的
**间接** PA 解引用——本轮全部改为 `phys_to_virt` 直射区别名（`parse_madt_entries`
改由 `madt_va` 派生）。

**直射区 1 GiB 洞（重要）**：首次压测 2/2 FAIL（串口静默 26 s），现场
`[PANIC] Kernel Page Fault cr2=0xffff8000fee000f0 err=0x2`
（= `phys_to_virt(0xFEE000F0)` LAPIC 寄存器直射别名）。根因：`boot.asm` 的
直射区（PML4[256]→pdpt_high）**仅 `pd_high` 一个 PD，只映射 [0, 1 GiB)**，
而 LAPIC（`0xFEE0_0000`）/IOAPIC（`0xFEC0_0000`）在 3–4 GiB 段——直射别名缺页。
`mm/mod.rs` 注释宣称的 `DIRECT_MAP_LIMIT = 4 GiB` 属**文档漂移**（实际一直
只覆盖 1 GiB）。修复：`boot.asm` 补 `pd_high2/3/4` 三页（`pdpt_high[1..3]` +
三段 512×2 MiB 填表循环，基址 `0x40000083`/`0x80000083`/`0xC0000083`），
清零循环 `mov ecx, 8192`→`11264`（11 页）；`mm/mod.rs` 注释改真并记漂移史。
复测 thread_stress 2/2 PASS、qemu_boot x86_64 1/1 PASS。
**对 D-2 的警示**：直射区覆盖有洞是页 pin（D-2）同样会踩的坑，D-2 动手前
应以 `pdpt_high[0..3]` 四段全覆盖为不变式复查。

## 二、D-2 前置：用户帧计数覆盖盘点

**问题**：`frame_inc` 对 `cur == 0` 帧 fail-closed，用户可达帧是否全在可 pin 态？

**结论：可 pin，覆盖成立。** 依据：

1. **计数区 = PMM 管理的全部帧**：`frame_counts_pfn` 的判据是
   `pfn < total_pages`（`pmm.rs` L1853-1863），不存在"PMM 管理但区外"的帧。
2. **已映射帧恒可 inc**：帧语义为"分配即持有 1 份"（`alloc_page` 初始化 + 
   `free_page` 丢弃一份持有、归零才归还），映射中的用户帧 cur ≥ 1 ⇒ `frame_inc` 成功；
   `cur == 0` 的帧是已归还 PMM 的自由帧，本就不该 pin。
3. COW 共享帧有 `frame_cow_mark/clear/test` 配套；pcache 文件页契约
   `frame_ref_count == ref_count + 1` 成文。
4. 边界：`meta_store` 载体未就绪时 `frame_counts_read` 恒 0（fail-closed），
   但该窗口在 boot 早期，无用户帧存在，不影响 D-2 协议。

**遗留确认项**：`alloc_page` 出帧的计数初始化为 1 的确切调用点
（`pmm.rs` ~L1596 传 `1,` 的上下文）建议在 D-2 施工前用一个 host 断言钉死
（分配→inc→dec→归零恰一次），顺手补进验收矩阵。

## 三、对推进计划的更新

- D-1：GO（有条件）——批次 0（R1-R3 机械改造）+ 批次 1（kview 低半区退役 +
  K-08 断言删除 + `user_va_lower_bound` 收敛 + 1 GiB 大页拒绝）。
- D-2：前置已清，待 API 面盘点（62 文件 uaccess 调用面）与性能基线两件
  未做前置完成后即可进入协议设计。
