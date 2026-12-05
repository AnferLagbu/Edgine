//! `AArch64` MMU / 页表管理
//!
//! 双地址空间:
//!   - `TTBR0_EL1`: 用户空间 (`0x0000_0000_0000_0000` - `0x0000_FFFF_FFFF_FFFF`)
//!   - `TTBR1_EL1`: 内核空间 (`0xFFFF_0000_0000_0000` - `0xFFFF_FFFF_FFFF_FFFF`)
//!
//! 使用 4KB 页粒度, 48-bit VA, 4-level 页表 (T0SZ=T1SZ=16 ⇒ 硬件从 level 0 起遍历)。
//!
//! QEMU virt 内存布局:
//!   - DRAM: 0x40000000 - ?
//!   - UART: 0x09000000
//!   - GIC:  0x08000000

use core::ptr;

use crate::privileged::mm::{
    DIRECT_MAP_LIMIT, DIRECT_MAP_MAX, PAGE_SIZE, phys_to_virt, virt_to_phys,
};

// ============================================================================
// 页表常量 (ARMv8-A 4KB granule)
// ============================================================================

/// 页表条目常量
const PT_TYPE_TABLE: u64 = 0x3; // valid + table descriptor
const PT_TYPE_BLOCK: u64 = 0x1; // 有效位 + 块描述符 (block descriptor)
const PT_AF: u64 = 1 << 10; // Access Flag
const PT_ATTR_NORMAL: u64 = (0b0100 << 2) | (0b0100 << 8); // 普通内存, 内/外 WBWA 缓存策略
const PT_ATTR_DEVICE: u64 = 0; // Device-nGnRnE memory (AttrIndx=0, MAIR[0]=0x44)
const PT_AP_EL1_RW: u64 = 0 << 6; // EL1 read/write
const PT_AP_ALL_RW: u64 = 1 << 6; // EL1+EL0 read/write

const L2_BLOCK_SIZE: u64 = 0x20_0000; // 2MB (4KB 粒度下的 L2 块)

// ============================================================================
// 页表 (static, BSS)
// ============================================================================

/// 4KB 对齐的页表数组 (ARM 要求页表 4KB 对齐)
#[repr(align(4096))]
pub struct AlignedPageTable([u64; 512]);

/// L0 页表 (512 entries × 8 bytes = 4KB)
///
/// # Safety 不变量
///
/// - **写入时机**: 仅在 `init()` 函数中写入 (启动最早期, MMU 启用前)
/// - **运行时**: MMU 启用后硬件直接使用, 软件不可写入
/// - **并发**: 写入时系统单线程 (AP 未启动), 无竞争
/// - **对齐**: 4KB 对齐 (ARM MMU 硬件要求)
static mut L0_TABLE: AlignedPageTable = AlignedPageTable([0; 512]);

/// TTBR0 根表 (512 entries × 8 bytes = 4KB)。
///
/// `init()` 先令 `L0_IDMAP[0] → L1_IDMAP` 保留 A-2a 的低恒等；`entry()` 在
/// boot 页表清零后调用 [`retire_ttbr0_identity`] 清掉该槽，TTBR0 随之为空根，
/// 而 TTBR1 的高半区别名不受影响（高别名走 `L0_TABLE[0]`）。写入时机/并发/
/// 对齐不变量同 [`L0_TABLE`]。
static mut L0_IDMAP: AlignedPageTable = AlignedPageTable([0; 512]);

/// AP 启动 trampoline 的 TTBR0 L0 根表。
///
/// AP 在 MMU 关闭时按物理地址执行 `.text.boot` 的 `ap_entry_asm`，并读取
/// `.bootbss` 的启动槽；这两个对象都落在 `0x4000_0000` 起的 2MiB 内。AP 根只
/// 映射这一块，避免把 `[0,2GiB)` 低恒等重新带回 AP；进入 `ap_main` 后立即切到
/// 空根。写入/对齐不变量同 [`L0_TABLE`]。
static mut L0_AP_TRAMP: AlignedPageTable = AlignedPageTable([0; 512]);
/// AP trampoline 的 L1 表：`[1]` → `L2_AP_TRAMP`（VA `0x4000_0000` 的 1GiB 槽）。
static mut L1_AP_TRAMP: AlignedPageTable = AlignedPageTable([0; 512]);
/// AP trampoline 的 L2 表：`[0]` = 2MiB Normal block，覆盖 `0x4000_0000..0x4020_0000`。
static mut L2_AP_TRAMP: AlignedPageTable = AlignedPageTable([0; 512]);

/// L1 页表 (512 entries × 8 bytes = 4KB), 覆盖 0-2GB (L1 块描述符, 每项 1GB)
///
/// # Safety 不变量
///
/// - **写入时机**: 仅在 `init()` 函数中写入 (启动最早期, MMU 启用前)
/// - **运行时**: MMU 启用后硬件直接使用, 软件不可写入
/// - **并发**: 写入时系统单线程 (AP 未启动), 无竞争
/// - **对齐**: 4KB 对齐 (ARM MMU 硬件要求)
static mut L1_IDMAP: AlignedPageTable = AlignedPageTable([0; 512]);

/// L2 页表 (512 entries × 8 bytes = 4KB), 覆盖 0-1GB (L2 块描述符, 每项 2MB)
/// 用于以 Device memory 属性映射 GIC/UART 等 MMIO 区域
///
/// # Safety 不变量
///
/// - **写入时机**: 仅在 `init()` 函数中写入 (启动最早期, MMU 启用前)
/// - **运行时**: MMU 启用后硬件直接使用, 软件不可写入
/// - **并发**: 写入时系统单线程 (AP 未启动), 无竞争
/// - **对齐**: 4KB 对齐 (ARM MMU 硬件要求)
static mut L2_DEVICE: AlignedPageTable = AlignedPageTable([0; 512]);

/// aarch64 引导页表页数: `_boot_l0` / `_boot_l1` / `_boot_l2` 三页连续排布.
const BOOT_PAGE_TABLES_PAGES: usize = 3;

// SAFETY: 两个符号由链接脚本 `link/aarch64.ld` 定义为 `.bootbss` 三页 boot 页表
// 边界的**高半区别名**（`_kernel_base + PA`），Rust 代码链接在高半区，`adrp`
// 可达；运行时经 TTBR1 取址后再由 `virt_to_phys` 还原物理地址。Rust 侧只取地址
// 做范围校验与清零，不读取未初始化内容。
unsafe extern "C" {
    static boot_page_tables_start_alias: u8;
    static boot_page_tables_end_alias: u8;
}

// === unsafe 依据单源 (本文件页表写入与翻译控制寄存器位点共用) ===
//
// 类别 T「静态引导页表写入」: `L0_TABLE` / `L0_IDMAP` / `L1_IDMAP` / `L2_DEVICE` 是 BSS 中的
// `static mut AlignedPageTable`, `#[repr(align(4096))]` 满足硬件对页表 4KB 对齐的要求;
// 字段 `.0` 位于偏移 0 ⇒ `[u64; 512]` 恰 4096 字节, 故 `write_bytes(..., 0, 512)` 与
// `iter_mut()` 都落在该数组内, 无越界面. 唯一写者是 `init()`: 它在 MMU 启用前、单核
// 阶段执行 (次核要到 `interrupt_late_init` / `secondary_cpu_bringup` 才由 `smp_init::init`
// 拉起), 因此既无并发写, 也无硬件 walker 与软件写同时消费同一张表; `init_kernel_ttbr1`
// 与 `alloc_user_page_table` 只经 `&raw const` 读. 取址一律 `&raw mut` / `&raw const`
// 而非 `&` / `&mut`, 避免对 `static mut` 构造引用 (`static_mut_refs`). 表内条目存的是
// **下一级表的物理地址** (硬件按 PA 遍历), 而三张表链接于高半区 (VMA = PA + KERNEL_BASE,
// aarch64 的 KERNEL_BASE = 0xFFFF_0000_0000_0000), 故每个表地址都必须过 `mm::virt_to_phys`
// —— 它是纯 `virt - KERNEL_BASE` 减法, 不查页表, 因而能在 MMU 尚未启用时使用, 但只对
// 真正链接在高半区的地址成立.
//
// 类别 R「EL1 翻译控制寄存器 MSR + ISB」: `msr ttbr0_el1 / ttbr1_el1 / tcr_el1 /
// mair_el1 / sctlr_el1, Xt` 都是 EL1 系统寄存器 (EL0 访问会陷入), 操作数只有 `in(reg)` /
// `out(reg)` ⇒ 无指针解引用面; 未声明 `options(...)` 属保守 (编译器假定可能访存), 不构成
// UB. 每次写后必须 `isb`: 翻译控制类寄存器的写入需要上下文同步事件才对后续取指/访存生效,
// 否则流水线可能继续按旧翻译体制执行. 值的合法性由调用方承担 —— TTBR 必须是 4KB 对齐的
// 表物理地址且该表已填好, TCR/MAIR 的字段编码必须与表的粒度/层级一致.
//
// 类别 B「屏障 + TLBI 序列」: 前置 `dsb sy` 等待此前所有显式访存 (含页表条目写入) 完成,
// `tlbi vmalle1` 失效当前 VMID 下 EL1&0 的全部 stage-1 TLB 条目, 后置 `dsb sy` 等待失效
// 完成, `isb` 同步上下文使后续访问重新走表. 这些指令本身无内存操作数, 但会改变翻译缓存,
// 故次序不可省: 缺前置 DSB 会让 walker 读到陈旧表项, 缺后置 DSB/ISB 会让失效尚未生效.

// ============================================================================
// MMU 初始化
// ============================================================================

/// 初始化 identity mapping (覆盖 0-2GB) 并启用 MMU。
///
/// 同时设置 `TTBR1_EL1` 覆盖内核高地址空间 (2GB)。
///
/// 页表层级 (4KB 粒度, 48-bit VA, 4-level):
///   L0`[0]` → `L1_IDMAP`
///   
/// L1`[0]` → `L2_DEVICE` (2MB 粒度, 全部 Device memory — QEMU virt 低 1GB 无 DRAM)
/// L1`[1]` → 1GB 块: PA 0x40000000 (DRAM, kernel @ 0x40080000, Normal 内存)
///
/// 所有映射均为 EL1 RW。
///
/// # Safety
///
/// 调用前需确保：
/// - 运行在 EL1 或更高特权级
/// - 页表所在物理内存 (BSS) 可访问
/// - 在设置 TTBR0/TTBR1 前已确保旧映射一致性
pub unsafe fn init() {
    // SAFETY: 类别 T + R + B. 本块是引导页表的唯一写入点, 由 `boot/aarch64/entry.rs` 的
    // `entry` 第 2 步调用 (在 UART 之前 —— UART 走高半区别名, MMU 未启用时该地址不可达),
    // 此时单核、MMU 关闭、三张表尚无硬件消费者. 映射形状: L0[0] → L1_IDMAP; L1[0] →
    // L2_DEVICE 的 512 个 2MB **Device** 块覆盖 [0, 0x4000_0000) —— QEMU virt 低 1GB 无
    // DRAM (GIC@0x0800_0000 / UART@0x0900_0000), 以 Normal cacheable 属性访问 MMIO 会
    // 数据异常/挂死; L1[1] 是 PA 0x4000_0000 起的 1GB Normal 块, 覆盖 DRAM (内核
    // @0x4008_0000). 全部条目 `PT_AP_EL1_RW` ⇒ EL0 经本表不可访问. TCR: T0SZ=T1SZ=16 ⇒
    // 两半区都是 48-bit VA, 硬件**从 level 0 起**遍历 (故 TTBR1 也必须是 4 级根, 见
    // `init_kernel_ttbr1`); TG1=0b10 为 4KB 粒度, TG0=00 是复位值故不出现在或运算中.
    // MAIR: Attr0=0x44 (Device-nGnRnE) 对应 `PT_ATTR_DEVICE` 的 AttrIndx=0; Attr4=0xFF
    // (Normal WBWA) 对应 `PT_ATTR_NORMAL` = (0b0100<<2)|(0b0100<<8) 的 AttrIndx=4;
    // Attr1=0xFF 由 KPTI trampoline 表用于 `.vectors` 与全局量页. 次序: 表写完 →
    // dsb/isb → tlbi → dsb/isb → `enable_mmu` → `init_kernel_ttbr1`.
    unsafe {
        // 清零页表 (经 &raw mut 取裸指针, 避免对 static mut 取引用触发 static_mut_refs)
        ptr::write_bytes((&raw mut L0_TABLE.0).cast::<u64>(), 0, 512);
        ptr::write_bytes((&raw mut L0_IDMAP.0).cast::<u64>(), 0, 512);
        ptr::write_bytes((&raw mut L1_IDMAP.0).cast::<u64>(), 0, 512);
        ptr::write_bytes((&raw mut L2_DEVICE.0).cast::<u64>(), 0, 512);
        ptr::write_bytes((&raw mut L0_AP_TRAMP.0).cast::<u64>(), 0, 512);
        ptr::write_bytes((&raw mut L1_AP_TRAMP.0).cast::<u64>(), 0, 512);
        ptr::write_bytes((&raw mut L2_AP_TRAMP.0).cast::<u64>(), 0, 512);

        // 表内条目存的是**下一级表的物理地址** (硬件按 PA 遍历), 而四张 static
        // 表链接于高半区 (VMA = PA + KERNEL_BASE), 故必须经 virt_to_phys 转换。
        // 两张 L0 根表都指向同一张 L1_IDMAP：
        // - L0_TABLE 是 TTBR1 高半区根（高别名 VA[47:39]=0 ⇒ 也走 L0[0]）；
        // - L0_IDMAP 是 TTBR0 专用低恒等根。
        // 二者共享 L1/L2 只读映射；A-2b 只需清空 L0_IDMAP[0]，高半区根不受影响。
        let l1_idmap_desc =
            virt_to_phys((&raw const L1_IDMAP.0).cast::<u64>() as u64) | PT_TYPE_TABLE;
        L0_TABLE.0[0] = l1_idmap_desc;
        L0_IDMAP.0[0] = l1_idmap_desc;

        // L1[0] → L2_DEVICE: 0-1GB 用 L2 2MB 块映射, Device memory 属性
        //   因为 QEMU virt 低 1GB 无 DRAM (只有 GIC@0x08000000, UART@0x09000000),
        //   以 Normal cacheable 属性访问 MMIO 会导致数据异常/挂死。
        L1_IDMAP.0[0] = virt_to_phys((&raw const L2_DEVICE.0).cast::<u64>() as u64) | PT_TYPE_TABLE;

        // L2_DEVICE: 512 个 2MB Device 块, 覆盖 0x00000000 - 0x40000000
        // (经 &raw mut 取裸指针后解引用, 避免对 static mut 取引用触发 static_mut_refs)
        let l2_device = &raw mut L2_DEVICE.0;
        for (i, entry) in (*l2_device).iter_mut().enumerate() {
            let pa = (i as u64) * L2_BLOCK_SIZE;
            *entry = pa | PT_TYPE_BLOCK | PT_AF | PT_ATTR_DEVICE | PT_AP_EL1_RW;
        }

        // L1[1]: VA 1-2GB → PA 1-2GB (DRAM, kernel @ 0x40080000, Normal 内存)
        L1_IDMAP.0[1] = 0x4000_0000 | PT_TYPE_BLOCK | PT_AF | PT_ATTR_NORMAL | PT_AP_EL1_RW;

        // AP trampoline 根：只映射 0x4000_0000 起的 2MiB（`.text.boot` +
        // `.bootbss` 启动槽），不携带 TTBR0 的 [0,2GiB) 低恒等。
        L0_AP_TRAMP.0[0] =
            virt_to_phys((&raw const L1_AP_TRAMP.0).cast::<u64>() as u64) | PT_TYPE_TABLE;
        L1_AP_TRAMP.0[1] =
            virt_to_phys((&raw const L2_AP_TRAMP.0).cast::<u64>() as u64) | PT_TYPE_TABLE;
        L2_AP_TRAMP.0[0] = 0x4000_0000 | PT_TYPE_BLOCK | PT_AF | PT_ATTR_NORMAL | PT_AP_EL1_RW;

        // 设置 TTBR0_EL1 到独立低恒等根（TTBR1 仍由 init_kernel_ttbr1 设到 L0_TABLE）
        set_ttbr0(virt_to_phys((&raw const L0_IDMAP.0).cast::<u64>() as u64));

        // 设置 TCR_EL1 (Translation Control Register)
        // T0SZ=16 (TTBR0 用 48-bit IPA), T1SZ=16 (TTBR1 用 48-bit IPA)
        // 4KB 颗粒 (TG0=00, TG1=10, TG0 为零值故不出现在或运算中), 内部共享, Normal 可缓存
        //
        // IPS 必须按 ID_AA64MMFR0_EL1.PARange 显式抬高: 复位值为 0b000 (32-bit PA),
        // 不写则所有 ≥4 GiB 的物理地址在页表遍历时直接 translation fault (直射区
        // 扩展后高内存首访即崩). IPS 编码与 PARange 相同, 上限取 48-bit (0b101);
        // 64 GiB 直射上界只需 36-bit PA, PARange ≥ 0b001 即可覆盖.
        let mmfr0: u64;
        // SAFETY: mrs 只读 ID 寄存器, 无副作用; 当前函数本身即 unsafe fn.
        core::arch::asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0);
        let parange = mmfr0 & 0xF;
        let ips = core::cmp::min(parange, 0b101);
        let tcr: u64 = (ips << 32) // IPS: 物理地址位宽
                  | 16u64 // T0SZ: 64 - 48 = 16
                  | (16u64 << 16)   // T1SZ: 64 - 48 = 16
                  | (0b10 << 30)    // TG1: 4KB
                  | (0b11 << 12)    // SH0: Inner Shareable
                  | (0b11 << 28)    // SH1: Inner Shareable
                  | (0b01 << 10)    // ORGN0: Normal, WB, RA, WA
                  | (0b01 << 26)    // ORGN1: Normal, WB, RA, WA
                  | (0b01 << 8)     // IRGN0: Normal, WB, RA, WA
                  | (0b01 << 24); // IRGN1: Normal, WB, RA, WA
        set_tcr(tcr);

        // 设置 MAIR_EL1 (Memory Attribute Indirection Register)
        // 定义: PT_ATTR_NORMAL = (0b0100<<2)|(0b0100<<8) → AttrIndx=4
        // 定义: PT_ATTR_DEVICE = (0b0000<<2)|(0b0000<<8) → AttrIndx=0
        // MAIR[0] = 0x44 (Device-nGnRnE, 对应 PT_ATTR_DEVICE)
        // MAIR[1] = 0xFF (Normal IWBWA OWBWA, 对应 vmm_aarch64::MAIR_NORMAL_WBWA):
        //   KPTI trampoline 表以该索引映射 `.vectors` (需可取指) 与 KPTI 全局量页,
        //   未定义索引 (0x00) 会被硬件按 Device-nGnRnE 解释.
        // MAIR[4] = 0xFF (Normal IWBWA OWBWA, 对应 PT_ATTR_NORMAL)
        let mair: u64 = 0x44                     // Attr0: Device
                   | (0xFFu64 << 8)          // Attr1: Normal
                   | (0xFFu64 << 32); // Attr4: Normal
        set_mair(mair);

        // 使之前的所有页表写入和系统寄存器设置可见
        core::arch::asm!("dsb sy");
        core::arch::asm!("isb");

        // 清空 TLB (确保旧映射不影响新表)
        core::arch::asm!("tlbi vmalle1");
        core::arch::asm!("dsb sy");
        core::arch::asm!("isb");

        // 启用 MMU
        enable_mmu();

        // 设置 TTBR1 内核页表 (映射高地址 → 物理地址)
        init_kernel_ttbr1();
    }
}

/// 返回 aarch64 引导页表三页的 `[start, end)` 物理地址区间。
///
/// 仅在边界严格为三页连续、页对齐且落在低 2GiB 直射区时返回 `Some`；
/// 否则返回 `None`，调用方必须 fail-closed。
fn boot_page_tables_range() -> Option<(usize, usize)> {
    // SAFETY: 符号由 `link/aarch64.ld` 定义为 `.bootbss` 三页边界的高半区别名，
    // `addr_of!` 只取地址，不解引用；`virt_to_phys` 是纯 `VA - KERNEL_BASE` 减法.
    let start = usize::try_from(virt_to_phys(
        core::ptr::addr_of!(boot_page_tables_start_alias) as u64,
    ))
    .ok()?;
    // SAFETY: 同上，仅取 `boot_page_tables_end_alias` 的地址.
    let end = usize::try_from(virt_to_phys(
        core::ptr::addr_of!(boot_page_tables_end_alias) as u64,
    ))
    .ok()?;
    let page_size = usize::try_from(PAGE_SIZE).ok()?;
    let expected = BOOT_PAGE_TABLES_PAGES.checked_mul(page_size)?;
    if start == 0 || start % page_size != 0 {
        return None;
    }
    if end != start.checked_add(expected)? {
        return None;
    }
    if u64::try_from(end).ok()? > DIRECT_MAP_LIMIT {
        return None;
    }
    Some((start, end))
}

/// 物理清零已退役的 aarch64 引导页表 `_boot_l0` / `_boot_l1` / `_boot_l2`。
///
/// 必须在 [`init`] 已把 TTBR0/TTBR1 切到 `.bss` 运行时表之后调用；清零后
/// 三页不再被任何硬件/软件路径引用。返回 `false` 表示符号边界不符或写入
/// 后仍有非零字节，调用方必须 fail-closed。
#[must_use]
pub fn zero_boot_page_tables() -> bool {
    let Some((start, end)) = boot_page_tables_range() else {
        return false;
    };
    let len = end - start;
    let Ok(start_phys) = u64::try_from(start) else {
        return false;
    };
    // A-2b: 清零路径不再经 TTBR0 低恒等，统一走 TTBR1 高别名
    // (`phys_to_virt(PA) = KERNEL_BASE + PA`)；这样撤掉低恒等后 A-1 仍可执行.
    let start_alias = phys_to_virt(start_phys) as *mut u8;
    // SAFETY: `start..end` 已由 `boot_page_tables_range` 限定为 `.bootbss` 内
    // 连续三页、页对齐且位于低 2GiB 直射区；TTBR0/TTBR1 已切到 `.bss` 运行时表，
    // 这三页不再被硬件遍历，单核启动阶段也没有并发读者/写者；高别名由
    // `init()` 建立的 TTBR1 根覆盖.
    unsafe {
        ptr::write_bytes(start_alias, 0, len);
    }
    boot_page_tables_zeroed()
}

/// 检查 aarch64 引导页表三页是否全零。
///
/// 返回 `false` 同时覆盖“边界不符”和“仍有非零字节”两种失败形态；调用方
/// 必须在 UART 可用后据此 fail-fast，不能把清零失败当成可忽略的诊断.
#[must_use]
pub fn boot_page_tables_zeroed() -> bool {
    let Some((start, end)) = boot_page_tables_range() else {
        return false;
    };
    let len = end - start;
    let Ok(start_phys) = u64::try_from(start) else {
        return false;
    };
    let start_alias = phys_to_virt(start_phys) as *const u8;
    let mut offset = 0;
    while offset < len {
        // SAFETY: `start..end` 已由 `boot_page_tables_range` 限定为 `.bootbss` 内
        // 连续三页、页对齐且位于低 2GiB 直射区；`offset < len` 保证不越界；
        // 高别名由 `init()` 建立的 TTBR1 根覆盖.
        if unsafe { ptr::read_volatile(start_alias.add(offset)) } != 0 {
            return false;
        }
        offset += 1;
    }
    true
}

/// 初始化 `TTBR1_EL1` 内核页表。
///
/// TTBR1 覆盖高半区 VA `0xFFFF_0000_0000_0000 - 0xFFFF_FFFF_FFFF_FFFF`。
/// TCR 中 T1SZ=16 + TG1=4KB ⇒ 高半区 VA 宽 48-bit ⇒ 硬件**从 level 0 开始**遍历,
/// 因而 `TTBR1_EL1` 必须指向 4 级根表。
///
/// 本函数把 TTBR1 指向内核高半区根 [`L0_TABLE`]，与 TTBR0 的低恒等根
/// [`L0_IDMAP`] 已拆开。高半区索引与低恒等共享同一组 L1/L2 表，依据是:
/// 高半区别名 `VA = 0xFFFF_0000_0000_0000 + PA` 把 PA 放在 VA`[38:0]`,
/// VA`[47:39]` 恒为 0 ⇒ L0 索引恒为 0, 而 L1/L2/L3 索引与恒等映射 `VA = PA`
/// 完全相同。故别名与恒等走同一条遍历路径, 得到:
///   - `0xFFFF_0000_0000_0000 - 0xFFFF_0000_4000_0000` → 低 1GB MMIO (Device, 2MB 粒度)
///   - `0xFFFF_0000_4000_0000 - 0xFFFF_0000_8000_0000` → DRAM 1GB 块 (Normal;
///     含内核代码/数据/BSS/内核栈/异常向量表)
///
/// 历史: 旧实现基于「T1SZ=16 时硬件从 level 1 开始遍历」的错误认知, 令 `TTBR1_EL1`
/// 直接指向一张 L1 形态表 (仅填 `[0]`/`[1]`)。实测 (`AT S1E1R` + 根表转储) 表明
/// 该表被硬件当作 L0 消费: 高半区 DRAM 别名的物理基址被截断为 0
/// (`0xFFFF_0000_401B_F000` 解析到 PA `0x1BF000` 而非 `0x401BF000`), 导致
/// `VBAR_EL1` 指向的异常向量表不可取指 —— 内核从未进入过任何异常/中断处理
/// (串口日志中 `TIMER IRQ` 恒为 0 次)。归因与验证见
/// docs/plan/archive/kpti-complete-project.md。
// SAFETY(契约): 只能在 `init()` 的单线程启动路径、MMU 已启用且 L0/L1/L2 三张表
// 填好并经 dsb/tlbi 之后调用; 函数体各写系统寄存器与刷 TLB 步骤的依据见体内 SAFETY.
unsafe fn init_kernel_ttbr1() {
    // SAFETY: 类别 T (只读 `&raw const`) + R + B. TTBR1 使用内核高半区根 `L0_TABLE`; 高半区
    // 别名 VA = KERNEL_BASE + PA 把 PA 放在 VA[38:0], VA[47:39] 恒 0 ⇒ L0 索引恒为 0,
    // L1/L2/L3 索引与恒等映射完全相同, 故别名与恒等走同一条遍历路径. 本块的 TLBI 不与
    // `init()` 末尾那次重复: 从 `enable_mmu` 到本次 MSR 之间, CPU 可能以 TTBR1_EL1 旧值
    // 0 投机翻译高半区地址并缓存失败条目, 不失效就会在后续高半区访问命中过期条目而
    // Translation fault. `set_ttbr1` 自带 isb, 此处再补 dsb/tlbi/dsb/isb 覆盖该窗口.
    unsafe {
        // 与 TTBR0 共用 4 级根: 高半区别名与恒等映射的各级索引一致, 无需独立表。
        // TTBR 承载表物理地址, 故经 virt_to_phys 转换 (表链接于高半区)。
        set_ttbr1(virt_to_phys((&raw const L0_TABLE.0).cast::<u64>() as u64));

        // 刷新 TLB: MMU 启用后到 TTBR1_EL1 设置前的窗口期,
        // CPU 可能投机翻译 TTBR1 地址 (TTBR1_EL1 旧值为 0),
        // 缓存翻译失败条目。后续访问 TTBR1 地址会命中这些过期条目
        // 导致 Translation fault。
        // DSB 在 TLBI 前确保页表写入对 MMU walker 可见.
        core::arch::asm!("dsb sy", "tlbi vmalle1", "dsb sy", "isb");
    }
}

/// 分配用户空间页表 (返回 TTBR0 值)。
///
/// 为简单实现, 使用 BSS 静态页表。
/// Phase 6: 每进程独立页表。
#[must_use]
pub fn alloc_user_page_table() -> u64 {
    // 返回当前 identity mapping 的 TTBR0
    // Phase 6+: 实现每进程独立页表分配
    // 返回值写入 TTBR0_EL1, 必须是表物理地址 (表链接于高半区, 故经 virt_to_phys 转换)。
    // SAFETY: 类别 B. `virt_to_phys` 是 `virt - KERNEL_BASE` 的纯常量算术, 入参取
    // `&raw const L0_TABLE.0` 的链接期地址 (不构造引用、不解引用); 结果要写入
    // TTBR0_EL1, 其 4KB 对齐由 `AlignedPageTable` 的 `#[repr(align(4096))]` 保证.
    unsafe { virt_to_phys((&raw const L0_TABLE.0).cast::<u64>() as u64) }
}

// ============================================================================
// 系统寄存器读写 (inline asm)
// ============================================================================

#[inline]
// SAFETY(契约): 唯一调用方 `init()` 须传入 4KB 对齐、已填充并经 dsb/tlbi 的
// L0 表物理地址; 写入值与 ASID 前提见体内类别 R.
unsafe fn set_ttbr0(val: u64) {
    // SAFETY: 类别 R. 写低半区根表基址; 唯一调用方 `init()` 传入
    // `virt_to_phys(&raw const L0_TABLE.0)` —— 4KB 对齐的 4 级表物理地址, 且该表在本块
    // 之前已填好并经过 dsb/tlbi. 写入值高 16 位为 0 (TCR_EL1.A1 未置位 ⇒ ASID 取自
    // TTBR0_EL1[63:48], 此处即 ASID 0). 运行期每进程根表切换不经本 setter: KPTI
    // trampoline 与 `MmuArch::write_page_table_base` 各有自己的 asm.
    unsafe {
        core::arch::asm!("msr ttbr0_el1, {}", in(reg) val);
        core::arch::asm!("isb");
    }
}

#[inline]
// SAFETY(契约): 唯一调用方 `init_kernel_ttbr1()` 须传入 4KB 对齐的 4 级根表物理地址;
// T1SZ=16 决定硬件从 level 0 起遍历, 位宽/表层级依据见体内类别 R.
unsafe fn set_ttbr1(val: u64) {
    // SAFETY: 类别 R. 写高半区根表基址; 唯一调用方 `init_kernel_ttbr1()` 传入与 TTBR0
    // 相同的 `L0_TABLE` 物理地址 (共用依据见该函数). T1SZ=16 ⇒ 硬件从 level 0 起遍历,
    // 故这里必须是 4 级根而非 L1 形态表 (历史缺陷见该函数文档段).
    unsafe {
        core::arch::asm!("msr ttbr1_el1, {}", in(reg) val);
        core::arch::asm!("isb");
    }
}

#[inline]
// SAFETY(契约): 唯一调用方 `init()` 须传入与本文件页表形状一致的 tcr 值
// (T0SZ/T1SZ=16 + TG1=4KB + Inner Shareable + Normal WBWA); 详见体内类别 R.
unsafe fn set_tcr(val: u64) {
    // SAFETY: 类别 R. 写翻译控制寄存器; 唯一调用方 `init()` 传入的 tcr 与本文件页表形状
    // 绑定: T0SZ/T1SZ=16 (48-bit VA, 4 级) + TG1=4KB + SH0/SH1=Inner Shareable +
    // ORGN0/1 与 IRGN0/1=Normal WBWA. 改这些字段而不改表结构会让 walker 按错误层级/粒度
    // 消费表; 本 setter 不校验 val, 一致性由唯一调用点 `init()` 与该页表形状共同约束.
    unsafe {
        core::arch::asm!("msr tcr_el1, {}", in(reg) val);
        core::arch::asm!("isb");
    }
}

#[inline]
// SAFETY(契约): 唯一调用方 `init()` 须传入覆盖页表全部 AttrIndx 槽的 mair 值
// (槽 0=Device / 槽 1 与 4=Normal WBWA); 详见体内类别 R.
unsafe fn set_mair(val: u64) {
    // SAFETY: 类别 R. 写内存属性间接寄存器; 唯一调用方 `init()` 传入的 mair 定义了页表
    // 条目 AttrIndx 所索引的属性槽 (0=Device 0x44, 1=Normal 0xFF 供 KPTI trampoline,
    // 4=Normal 0xFF). 未写入的槽保持 0x00, 硬件按 Device-nGnRnE 解释, 故新增 AttrIndx
    // 必须同批扩 mair, 否则该索引的映射属性静默变成 Device.
    unsafe {
        core::arch::asm!("msr mair_el1, {}", in(reg) val);
        core::arch::asm!("isb");
    }
}

/// 启用 MMU: 设置 `SCTLR_EL1.M` (bit 0) + C (bit 2) + I (bit 12)
/// P3.B + F-11: 同时启用 D-cache 与 I-cache. ARM ARM 强烈建议启用 MMU 时
/// 同时启用 C/I cache 以避免 speculative 访问绕过 MMU (CVE 防御).
/// 历史版本注释 "暂不启用缓存, 后续单独处理" — 本次落地一并启用.
#[inline(never)]
// SAFETY(契约): 唯一调用方 `init()`, 且必须在页表条目、TCR/MAIR/TTBR 全部就位并经
// dsb 之后调用; 读-改-写 SCTLR_EL1 三位的依据见体内类别 R + B.
unsafe fn enable_mmu() {
    // SAFETY: 类别 R + B. 读-改-写 SCTLR_EL1 的 M(bit0) / C(bit2) / I(bit12) 三位:
    // 前置 dsb 保证页表与 TCR/MAIR/TTBR 写入对 walker 可见, 后置 isb 使新翻译体制对后续
    // 取指生效 (ARM ARM D5.10.2). 三位一并置起是 P3.B/F-11 的要求 —— 按 ARM ARM 建议,
    // 启用 MMU 时同时启用 C/I 以避免投机访问绕过 MMU. `out("x0") _` 显式声明 x0 被本 asm
    // 破坏, 编译器因此不会把活跃值分配进 x0; 1 / 4 / (1<<12) 分三步 orr 是因为 LLVM 内联
    // 汇编不接受复杂立即数表达式. 唯一调用方是 `init()`, 在表与 TCR/MAIR 就位之后.
    unsafe {
        // ARM ARM D5.10.2: 启用 MMU 前需要 DSB 确保所有之前操作可见,
        // 启用后需要 ISB 使 MMU 对后续指令生效.
        // bit 0 = M (MMU enable), bit 2 = C (D-cache), bit 12 = I (I-cache).
        // 立即数值 1 | 4 | 4096 = 4101; LLVM inline asm 不支持复杂表达式,
        // 故展开为 3 步 orr (MOV + ORR 链). 修复 F-11.
        core::arch::asm!(
            "dsb sy",
            "mrs x0, sctlr_el1",
            "orr x0, x0, #1",          // M bit
            "orr x0, x0, #4",          // C bit
            "orr x0, x0, #(1 << 12)",  // I bit (4096)
            "msr sctlr_el1, x0",
            "isb",
            out("x0") _,
        );
    }
}

// ============================================================================
// Arch trait 辅助函数 (供 Arch impl 调用)
// ============================================================================

/// 读取 `TTBR0_EL1` (低半区页表基址寄存器)。
#[inline]
#[must_use]
pub fn read_ttbr0() -> u64 {
    let val: u64;
    // SAFETY: `mrs` 只读 TTBR0_EL1 到普通寄存器 (`out(reg)`), 不写系统寄存器、
    // 不访问内存; 未声明 `options` 只是保守假设.
    unsafe {
        core::arch::asm!("mrs {}, ttbr0_el1", out(reg) val);
    }
    val
}

/// 读取 `TTBR1_EL1` (高半区页表基址寄存器)
#[inline]
#[must_use]
pub fn read_ttbr1() -> u64 {
    let val: u64;
    // SAFETY: mrs ttbr1_el1 是只读系统寄存器读取, 无副作用.
    unsafe {
        core::arch::asm!("mrs {}, ttbr1_el1", out(reg) val);
    }
    val
}

/// 返回 AP 启动 trampoline 的 `TTBR0_EL1` 物理根。
///
/// 该根只映射 `0x4000_0000..0x4020_0000`（`.text.boot` 的 `ap_entry_asm` 与
/// `.bootbss` 的 `_ap_boot_info` 所在 2MiB），供 AP 在 MMU 关闭阶段取指/读槽；
/// 不含 `[0,2GiB)` 低恒等。AP 进入 `ap_main` 后由 [`retire_ap_low_window`] 切到空根.
#[inline]
#[must_use]
pub fn ap_trampoline_ttbr0() -> u64 {
    // SAFETY: 只取 L0_AP_TRAMP 的地址交给 virt_to_phys 做纯减法; 表在 `init()`
    // 单核阶段填好后只读，AP 启动前无并发写者.
    unsafe { virt_to_phys((&raw const L0_AP_TRAMP.0).cast::<u64>() as u64) }
}

/// 撤掉 BSP 的 TTBR0 低恒等槽（`L0_IDMAP[0]`），使 TTBR0 成为空根。
///
/// 必须在该核已切到高半区、A-1 boot 页表清零完成、且不再需要低恒等之后调用；
/// 只改 TTBR0 根，TTBR1 的 `L0_TABLE[0] → L1_IDMAP` 高别名保持不变。返回读回
/// 校验结果，调用方应 fail-closed。
#[must_use]
pub fn retire_ttbr0_identity() -> bool {
    // SAFETY: slot 指向 `.bss` 中 4KB 对齐的 L0_IDMAP[0]；写 0 后以 dsb/tlbi
    // 使本核旧翻译失效，再读回确认。调用时本核已只经 TTBR1 取指/访存，清空
    // TTBR0 不影响当前执行流；AP 尚未上电，无跨核使用者.
    unsafe {
        let slot = (&raw mut L0_IDMAP.0).cast::<u64>();
        ptr::write_volatile(slot, 0);
        core::arch::asm!(
            "dsb ish",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            options(nostack)
        );
        ptr::read_volatile(slot) == 0
    }
}

/// 用 `AT S1E0R` 检查给定低半区 VA 在当前 TTBR0 下是否有可读翻译。
///
/// 该指令只做地址翻译并写 `PAR_EL1`，不产生 Data Abort；`PAR_EL1.F=1` 表示
/// 翻译失败。A-2b 在撤掉低恒等后用它对内核物理页做负控制：必须返回 `false`。
#[inline]
#[must_use]
pub fn ttbr0_maps_address(va: u64) -> bool {
    let par: u64;
    // SAFETY: at s1e0r 是只读翻译查询，不访存；输入 VA 任意，失败只置 PAR.F.
    // isb 保证 AT 完成后才读 PAR_EL1；本函数可在任意 EL1 上下文调用.
    unsafe {
        core::arch::asm!(
            "at s1e0r, {}",
            "isb",
            "mrs {}, par_el1",
            in(reg) va,
            out(reg) par,
            options(nostack),
        );
    }
    (par & 1) == 0
}

/// 检查 BSP 的 TTBR0 低恒等槽是否已清零。
#[inline]
#[must_use]
pub fn ttbr0_low_identity_retired() -> bool {
    // SAFETY: 只读 `.bss` 中 4KB 对齐的 L0_IDMAP[0]；启动期单核写者已退出.
    unsafe { ptr::read_volatile((&raw const L0_IDMAP.0).cast::<u64>()) == 0 }
}

/// AP 进入 `ap_main` 后立即把本核 TTBR0 从 2MiB trampoline 根切到空根。
///
/// 调用时 AP 已在高半区执行，后续只经 TTBR1 访问内核；清空 TTBR0 后本核不再
/// 保留任何低恒等面。本函数只切本核，且 `tlbi vmalle1` 为本核局部失效.
pub fn retire_ap_low_window() {
    // SAFETY: empty 是 `L0_IDMAP` 根的物理地址（其 [0] 已由 BSP 清零）；写
    // TTBR0 后立即 isb/tlbi，当前取指与栈均经 TTBR1 高半区，切表无低地址依赖.
    unsafe {
        let empty = virt_to_phys((&raw const L0_IDMAP.0).cast::<u64>() as u64);
        core::arch::asm!(
            "dsb ish",
            "msr ttbr0_el1, {}",
            "isb",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            in(reg) empty,
            options(nostack),
        );
    }
}

/// 写入 `TTBR0_EL1` 并执行 ISB 使改动生效。
#[inline]
pub fn write_ttbr0(val: u64) {
    // SAFETY: 类别 R. `msr ttbr0_el1` 只有 `in(reg)` 操作数, 不访存; 调用方须按本文件
    // 约定传入 4KB 对齐的根表物理地址 (运行期每进程切换另经
    // `MmuArch::write_page_table_base` 的 asm, 前提相同).
    unsafe {
        core::arch::asm!("msr ttbr0_el1, {}", in(reg) val);
    }
    // SAFETY: `isb` 只做取指流水同步, 无常规内存/架构副作用; `nomem`/`nostack`
    // 与该指令语义一致, 作用是让上一条 TTBR0 写对后续指令生效.
    unsafe {
        core::arch::asm!("isb", options(nomem, nostack));
    }
}

/// 按虚拟地址刷新 EL1 的 TLB 条目 (tlbi vaae1)。
#[inline]
pub fn tlbi_vaae1(vaddr: u64) {
    // SAFETY: 纯 TLB 维护序列: `dsb ishst` 保证先前页表写对 Inner Shareable 域可见,
    // `tlbi vaae1` 的操作数是 `vaddr >> 12` 的标量 VA 页号, `dsb ish` + `isb` 保证
    // 失效完成并对后续取指生效; 全程无指针解引用.
    unsafe {
        core::arch::asm!("dsb ishst", options(nomem, nostack));
        core::arch::asm!("tlbi vaae1, {}", in(reg) (vaddr >> 12));
        core::arch::asm!("dsb ish", options(nomem, nostack));
        core::arch::asm!("isb", options(nomem, nostack));
    }
}

/// 按运行期直射上限扩展 TTBR1 高半区 1 GiB block.
///
/// 引导页表只覆盖 `[0, 2 GiB)` (低 1 GiB Device + 次 1 GiB DRAM). 固件 `/memory`
/// 报告更多 RAM 时, 在 `[2 GiB, limit)` 逐 GiB 写入 Normal block 描述符.
/// 扩展后的 VA 仍为 `KERNEL_BASE + PA`, 与 [`crate::privileged::mm::phys_to_virt`]
/// 的 aarch64 线性口径一致.
///
/// # Errors
/// `limit` 超过 [`DIRECT_MAP_MAX`] 或超过 L1 表容量 (512 GiB) 时返回错误.
/// 调用方 (VMM init) 必须 fail-closed.
pub fn extend_direct_map(limit: u64) -> Result<u64, &'static str> {
    if limit > DIRECT_MAP_MAX {
        return Err("direct map limit exceeds architecture maximum");
    }
    // IPS=0 表示 TCR 仍按复位值 32-bit PA, [4 GiB, limit) 无法被 walker 翻译;
    // 这种情况下必须拒绝扩展, 而不是让高页在首访时 translation fault.
    let tcr: u64;
    // SAFETY: mrs 只读系统寄存器, 无副作用.
    unsafe {
        core::arch::asm!("mrs {}, tcr_el1", out(reg) tcr);
    }
    // IPS 是 TCR_EL1[34:32]; 0 表示 32-bit PA, 低 3 位全零. 直射上界 64 GiB
    // 至少需要 36-bit (IPS >= 1), 故这里只拒绝 IPS == 0 且目标跨 4 GiB 的调用.
    if limit > 4 * 1024 * 1024 * 1024 && (tcr >> 32).trailing_zeros() >= 3 {
        return Err("direct map above 4 GiB requires TCR.IPS > 32-bit PA");
    }

    let gib = 1024 * 1024 * 1024;
    let start = crate::privileged::glue::usize_from_u64(DIRECT_MAP_LIMIT / gib);
    let end = crate::privileged::glue::usize_from_u64(limit.div_ceil(gib));
    if end > 512 {
        return Err("direct map limit exceeds L1 table capacity");
    }
    if end <= start {
        return Ok(DIRECT_MAP_LIMIT);
    }

    // SAFETY: `L1_IDMAP` 是 `.bss` 中 4 KiB 对齐的 `static mut AlignedPageTable`,
    // `.0` 位于偏移 0 ⇒ `[u64; 512]` 恰一页; `start..end` 由上方 `end <= 512`
    // 约束在表内. 启动期单核执行, 无并发写者; 每个条目是 1 GiB 对齐的物理块,
    // 属性与 `init()` 写入的 DRAM block 同源 (Normal WBWA, EL1 RW).
    unsafe {
        let entries = (&raw mut L1_IDMAP.0).cast::<u64>();
        for index in start..end {
            let pa = (index as u64) * gib;
            entries
                .add(index)
                .write_volatile(pa | PT_TYPE_BLOCK | PT_AF | PT_ATTR_NORMAL | PT_AP_EL1_RW);
        }
    }

    // 页表项写入对 walker 可见后才能返回: DSB 保证表项先于 TLBI 全局可见,
    // TLBI 后补 DSB+ISB, 防后续取指/取数命中旧翻译. 全量失效覆盖本次新增块.
    // SAFETY: 仅内存屏障与 TLB 维护指令, 不访存、不改架构状态; 启动期单核.
    unsafe {
        core::arch::asm!("dsb ishst", "tlbi vmalle1", "dsb ish", "isb");
    }
    Ok(limit)
}

/// 刷新 EL1 的整个 TLB (tlbi vmalle1)。
#[inline]
pub fn tlbi_vmalle1() {
    // SAFETY: `dsb ishst` → `tlbi vmalle1` → `dsb ish` → `isb` 的固定维护序列,
    // 全部指令只操作 TLB 与流水, 无操作数、无内存访问.
    unsafe {
        core::arch::asm!("dsb ishst", options(nomem, nostack));
        core::arch::asm!("tlbi vmalle1", options(nomem, nostack));
        core::arch::asm!("dsb ish", options(nomem, nostack));
        core::arch::asm!("isb", options(nomem, nostack));
    }
}

/// 读取 `FAR_EL1` (触发页错误的故障地址寄存器)。
#[inline]
#[must_use]
pub fn read_far() -> u64 {
    let val: u64;
    // SAFETY: `mrs` 只读 FAR_EL1 (故障地址寄存器) 到普通寄存器 (`out(reg)`),
    // 不写系统寄存器、不访问内存.
    unsafe {
        core::arch::asm!("mrs {}, far_el1", out(reg) val);
    }
    val
}

/// 读取 `MAIR_EL1` (内存属性间接寄存器)
#[inline]
#[must_use]
pub fn read_mair() -> u64 {
    let val: u64;
    // SAFETY: mrs mair_el1 是只读系统寄存器读取, 无副作用.
    unsafe {
        core::arch::asm!("mrs {}, mair_el1", out(reg) val);
    }
    val
}

/// 读取 `TCR_EL1` (地址翻译控制寄存器)
#[inline]
#[must_use]
pub fn read_tcr() -> u64 {
    let val: u64;
    // SAFETY: mrs tcr_el1 是只读系统寄存器读取, 无副作用.
    unsafe {
        core::arch::asm!("mrs {}, tcr_el1", out(reg) val);
    }
    val
}

/// 读取 `SCTLR_EL1` (系统控制寄存器, 含 MMU/Cache 使能位)
#[inline]
#[must_use]
pub fn read_sctlr() -> u64 {
    let val: u64;
    // SAFETY: mrs sctlr_el1 是只读系统寄存器读取, 无副作用.
    unsafe {
        core::arch::asm!("mrs {}, sctlr_el1", out(reg) val);
    }
    val
}

// ============================================================================
// 页表权限查询 API
// ============================================================================

/// 检查页表条目是否允许 EL0 (用户态) 访问
#[must_use]
pub fn allows_el0_access(descriptor: u64) -> bool {
    let ap = (descriptor >> 6) & 0x3;
    // AP[1] = 1 表示 EL0 也可访问
    ap & 0x2 != 0
}

/// 获取页表条目的访问权限描述
#[must_use]
pub fn describe_ap(descriptor: u64) -> &'static str {
    let ap = (descriptor >> 6) & 0x3;
    match ap {
        0b00 => "EL1 RW, EL0 none",
        0b01 => "EL1 RW, EL0 RW",
        0b10 => "EL1 RO, EL0 none",
        0b11 => "EL1 RO, EL0 RO",
        _ => "unknown",
    }
}

/// 创建用户态可读写的页表条目 (使用 `PT_AP_ALL_RW`)
#[must_use]
pub fn make_user_rw_entry(phys_addr: u64, attr: u64) -> u64 {
    phys_addr | PT_TYPE_BLOCK | PT_AF | attr | PT_AP_ALL_RW
}

/// 创建内核态可读写的页表条目 (使用 `PT_AP_EL1_RW`)
#[must_use]
pub fn make_kernel_rw_entry(phys_addr: u64, attr: u64) -> u64 {
    phys_addr | PT_TYPE_BLOCK | PT_AF | attr | PT_AP_EL1_RW
}

/// 创建用户态只读的页表条目
#[must_use]
pub fn make_user_ro_entry(phys_addr: u64, attr: u64) -> u64 {
    phys_addr | PT_TYPE_BLOCK | PT_AF | attr | 0x3 << 6 // AP_EL1_RO | AP_EL0_RO
}

/// 诊断页表条目权限
pub fn diagnose_permission(descriptor: u64, label: &str) {
    let ap = (descriptor >> 6) & 0x3;
    let af = (descriptor >> 10) & 0x1;
    let xn = (descriptor >> 54) & 0x1;

    crate::klog_ffi!(
        klog_ffi_info,
        "[MMU] {} desc=0x{:016x}: ap={} af={} xn={} ({})",
        label,
        descriptor,
        ap,
        af,
        xn,
        describe_ap(descriptor)
    );
}
