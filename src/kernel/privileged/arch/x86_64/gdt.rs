//! 全局描述符表 (Global Descriptor Table, GDT) - `x86_64` 实现
//!
//! ## 功能概览
//!
//! - **类型安全**: 使用枚举和常量替代魔法数字
//! - **编译时检查**: 常量泛型确保描述符格式正确
//! - **零成本**: 所有检查都在编译期完成, 运行时无开销
//!
//! ## GDT 结构 (x86-64 长模式)
//!
//! ```text
//! Index | Selector | Description
//! ------|----------|------------------------------------------
//! 0     | 0x00     | Null Descriptor (必须)
//! 1     | 0x08     | Kernel Code Segment (64-bit)
//! 2     | 0x10     | Kernel Data Segment
//! 3     | 0x18     | User Data Segment (Ring 3) — 与 User Code 互换以适配 SYSRET 规则
//! 4     | 0x20     | User Code Segment (Ring 3)
//! 5     | 0x28     | TSS Descriptor (64-bit, 占用2个槽位)
//! 6     | 0x30     | TSS High (自动生成)
//! ```
//!
//! ## 对比 C 版本 (gdt.c, 71行)
//!
//! **功能复刻 + 增强**:
//! ✅ Descriptor 结构体 (替代 raw struct)
//! ✅ Access Byte 枚举 (编译时验证)
//! ✅ Granularity 标志 (类型安全位操作)
//! ✅ TSS 描述符 (自动处理高32位)
//! ✅ lgdt 汇编封装 (safe wrapper)

#![deny(missing_docs)]

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(feature = "host-test")]
use crate::privileged::racy_cell::RacyCell;

// ============================================================================
// 常量定义
// ============================================================================

/// GDT 最大条目数 (x86-64 通常需要 7 个)
pub const GDT_MAX_ENTRIES: usize = 7;

/// Per-CPU IST 栈大小 (16KB)
const PER_CPU_IST_SIZE: usize = 16384;

/// Per-CPU KPTI 用户态出口 trampoline 栈大小 (4KB, 单页)
///
/// KPTI-08 收窄后用户页表不再复制内核高半区别名, `process_switch_asm` 的用户态
/// 出口**不能**再在 prev 内核栈上构建 iretq 帧 (该栈不在 next 用户页表中).
/// 改用本栈: 其栈顶页由 `kpti::map_kernel_pages_in_user_pml4` 显式映射进每份
/// 用户页表, 出口 stub 在切 CR3 后仍能 pop/iretq.
const PER_CPU_TRAMPOLINE_SIZE: usize = 4096;

/// 页对齐栈容器 (KPTI-08)
///
/// IST 栈与 KPTI trampoline 栈必须 4KB 对齐: `TSS.ist[]` 与 `trampoline_top`
/// 取的都是"栈顶"地址, 而 CPU (中断交付) / 出口 stub 会在切换 CR3 **之前**
/// 用该地址压入帧; 栈顶页须能以单一页面精确映射 (公式 `top - PAGE_SIZE`).
/// 栈顶若非页对齐, 帧会跨页 ⇒ 必须映射 2 页, 映射面与公式均不再确定.
#[repr(C, align(4096))]
struct AlignedStack<const N: usize>([u8; N]);

/// 空选择子值 (必须为 0)
pub const SELECTOR_NULL: u16 = 0x00;

/// 内核代码段选择子
pub const SELECTOR_KERNEL_CODE: u16 = 0x08;

/// 内核数据段选择子
pub const SELECTOR_KERNEL_DATA: u16 = 0x10;

/// 用户数据段选择子 (Ring 3)
/// 注: 与用户代码段互换位置以适配 SYSRET 指令的段选择规则
pub const SELECTOR_USER_DATA: u16 = 0x18;

/// 用户代码段选择子 (Ring 3)
pub const SELECTOR_USER_CODE: u16 = 0x20;

/// TSS 选择子 (低32位)
pub const SELECTOR_TSS: u16 = 0x28;

// P2.B + F-13 (DECISION-051): GDT 选择子单一来源策略.
// 双重单一来源: Rust 端 pub const 是 Rust 代码单一来源; x86_64.ld
// ABSOLUTE 符号是汇编代码单一来源. 二者数值必须一致. 未来 GDT 重排
// 需同时修改 gdt.rs 与 x86_64.ld (DECISION-051 已登记).
// 不在 Rust 端用 #[link_name] 导出: 链接器符号名仍受 Rust mangling
// 影响, 实践上不稳定; 直接用链接脚本 ABSOLUTE 更简洁可靠.

// ============================================================================
// 位域定义 (Access Byte + Granularity)
// ============================================================================

/// 访问权限字节 (Access Byte) 标志
#[derive(Debug, Clone, Copy)]
pub struct AccessByte(pub(crate) u8);

impl AccessByte {
    /// 已访问 (Accessed) - CPU 设置此位
    pub const ACCESSED: u8 = 1 << 0;
    /// 可读/写 (对于代码段=可读, 数据段=可写)
    pub const READABLE_WRITABLE: u8 = 1 << 1;
    /// 方向/符合 (Direction/Conforming)
    pub const DIRECTION_CONFORMING: u8 = 1 << 2;
    /// 可执行 (Executable)
    /// - 0: 数据段 (Data Segment)
    /// - 1: 代码段 (Code Segment)
    pub const EXECUTABLE: u8 = 1 << 3;
    /// 描述符类型 (Descriptor Type)
    /// 必须为 1 (System=0 在 LDT 中使用)
    pub const TYPE_SYSTEM: u8 = 1 << 4;
    /// 特权级 (DPL, Descriptor Privilege Level) - bits 6:5
    /// - 00: Ring 0 (内核)
    /// - 11: Ring 3 (用户)
    pub const DPL_MASK: u8 = 0b0110_0000;
    /// 存在位 (Present) - 必须为 1 才有效
    pub const PRESENT: u8 = 1 << 7;

    /// 创建内核代码段访问字节
    #[inline]
    #[must_use]
    pub const fn kernel_code() -> Self {
        // P=1, DPL=00, S=1, E=1, RW=1, A=0 => 0x9A
        Self(Self::PRESENT | Self::TYPE_SYSTEM | Self::EXECUTABLE | Self::READABLE_WRITABLE)
    }

    /// 创建内核数据段访问字节
    #[inline]
    #[must_use]
    pub const fn kernel_data() -> Self {
        // P=1, DPL=00, S=1, E=0, RW=1, A=0 => 0x92
        Self(Self::PRESENT | Self::TYPE_SYSTEM | Self::READABLE_WRITABLE)
    }

    /// 创建用户代码段访问字节 (Ring 3)
    #[inline]
    #[must_use]
    pub const fn user_code() -> Self {
        // P=1, DPL=11, S=1, E=1, RW=1, A=0 => 0xFA
        Self(
            Self::PRESENT
                | Self::DPL_MASK
                | Self::TYPE_SYSTEM
                | Self::EXECUTABLE
                | Self::READABLE_WRITABLE,
        )
    }

    /// 创建用户数据段访问字节 (Ring 3)
    #[inline]
    #[must_use]
    pub const fn user_data() -> Self {
        // P=1, DPL=11, S=1, E=0, RW=1, A=0 => 0xF2
        Self(Self::PRESENT | Self::DPL_MASK | Self::TYPE_SYSTEM | Self::READABLE_WRITABLE)
    }

    /// 创建 TSS 访问字节
    #[inline]
    #[must_use]
    pub const fn tss() -> Self {
        // P=1, DPL=00, S=0 (System), Type=1001 (TSS Available), Busy=0 => 0x89
        Self(0x89)
    }
}

/// 粒度标志 (Granularity Byte) 标志
#[derive(Debug, Clone, Copy)]
pub struct Granularity(pub(crate) u8);

impl Granularity {
    /// 段限制单位 (Limit granularity)
    /// - 0: 1 字节粒度
    /// - 1: 4KB 页粒度
    pub const PAGE_GRANULARITY: u8 = 1 << 7;
    /// 默认操作数大小 (Default Operation Size)
    /// - 0: 16-bit 保护模式
    /// - 1: 32-bit 保护模式 (在 64-bit 长模式下忽略)
    pub const SIZE_32BIT: u8 = 1 << 6;
    /// 64-bit 代码段标志 (Long Mode)
    /// 仅对代码段有效, 设置后启用 64-bit 模式
    pub const LONG_MODE: u8 = 1 << 5;

    /// 创建 64-bit 代码段粒度 (4KB 粒度, Long Mode)
    #[inline]
    #[must_use]
    pub const fn code_64bit() -> Self {
        Self(Self::PAGE_GRANULARITY | Self::LONG_MODE)
    }

    /// 创建数据段粒度 (4KB 粒度, 32-bit)
    #[inline]
    #[must_use]
    pub const fn data_32bit() -> Self {
        Self(Self::PAGE_GRANULARITY | Self::SIZE_32BIT)
    }

    /// 创建 TSS 粒度 (字节粒度, 64-bit)
    #[inline]
    #[must_use]
    pub const fn tss_64bit() -> Self {
        Self(Self::LONG_MODE)
    }
}

// ============================================================================
// 数据结构定义
// ============================================================================

/// GDT 条目 (64位, 8字节)
///
/// 内存布局:
/// ```text
/// Bits   Field
/// ----   ---------------------------
/// 0-15   Limit (bits 15:0)
/// 16-31  Base (bits 15:0)
/// 32-39  Base (bits 23:16)
/// 40-43  Type (4 bits)
/// 44-45  S (System, 1 bit)
/// 46-47  DPL (2 bits)
/// 48     P (Present, 1 bit)
/// 49-51  Limit (bits 19:16)
/// 52     AVL (Available, 1 bit)
/// 53     L (Long mode, 1 bit)
/// 54     D/B (Size, 1 bit)
/// 55     G (Granularity, 1 bit)
/// 56-63  Base (bits 31:24)
/// ```
#[derive(Debug, Clone, Copy, Default)]
#[repr(C, packed)]
pub struct GdtEntry {
    limit_low: u16,
    base_low: u16,
    base_middle: u8,
    access: u8,
    granularity_limit_high: u8,
    base_high: u8,
}

impl GdtEntry {
    /// 创建空描述符 (Null Descriptor)
    #[inline]
    #[must_use]
    pub const fn null() -> Self {
        Self {
            limit_low: 0,
            base_low: 0,
            base_middle: 0,
            access: 0,
            granularity_limit_high: 0,
            base_high: 0,
        }
    }

    /// 创建标准段描述符 (代码或数据)
    ///
    /// # Arguments
    /// * `base` - 段基地址 (在长模式下通常为 0)
    /// * `limit` - 段限制 (最大 4GB 如果使用页粒度)
    /// * `access` - 访问权限字节
    /// * `gran` - 粒度标志字节
    #[inline]
    #[must_use]
    pub const fn new_segment(base: u32, limit: u32, access: AccessByte, gran: Granularity) -> Self {
        Self {
            limit_low: (limit & 0xFFFF) as u16,
            base_low: (base & 0xFFFF) as u16,
            base_middle: ((base >> 16) & 0xFF) as u8,
            access: access.0,
            granularity_limit_high: (((limit >> 16) & 0x0F) as u8) | (gran.0 & 0xF0),
            base_high: ((base >> 24) & 0xFF) as u8,
        }
    }

    /// 创建 TSS 描述符 (低64位)
    ///
    /// TSS 描述符占用两个 GDT 槽位:
    /// - 第一个槽位: bits 63:0 of base + limit
    /// - 第二个槽位: bits 127:64 of base
    ///
    /// # Arguments
    /// * `tss_addr` - TSS 结构体的 64 位地址
    /// * `tss_size` - TSS 结构体大小 (bytes)
    #[inline]
    #[must_use]
    pub const fn tss_low(tss_addr: u64, tss_size: u16) -> Self {
        let base_low = crate::privileged::glue::low_u32_from_u64(tss_addr);

        Self {
            limit_low: tss_size,
            base_low: (base_low & 0xFFFF) as u16,
            base_middle: ((base_low >> 16) & 0xFF) as u8,
            access: AccessByte::tss().0,
            granularity_limit_high: 0x00, // TSS 不使用粒度标志
            base_high: ((base_low >> 24) & 0xFF) as u8,
        }
    }

    /// 创建 TSS 描述符的高64位 (base`[63:32]`)
    #[inline]
    #[must_use]
    pub const fn tss_high(tss_addr: u64) -> Self {
        let base_high32 = (tss_addr >> 32) as u32;

        Self {
            limit_low: (base_high32 & 0xFFFF) as u16,
            base_low: ((base_high32 >> 16) & 0xFFFF) as u16,
            base_middle: 0,
            access: 0,
            granularity_limit_high: 0,
            base_high: 0,
        }
    }
}

/// GDTR 寄存器结构 (用于 lgdt 指令)
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct GdtPtr {
    /// GDT 大小限制 (bytes - 1)
    pub limit: u16,
    /// GDT 基地址 (64位指针)
    pub base: u64,
}

// ============================================================================
// Per-CPU GDT 数据结构
// ============================================================================

/// Syscall 入口 per-CPU 数据 (通过 swapgs + GS 段访问)
///
/// 布局: 汇编代码通过 `[gs:OFFSET]` 访问各字段,
/// 因此字段顺序与偏移必须与 isr.asm 中的常量一致。
///
/// | 偏移 | 字段         | 汇编常量          |
/// |------|-------------|-------------------|
/// | 0    | `kernel_rsp`  | `KERNEL_RSP_OFF`    |
/// | 8    | `kernel_pml4` | `KERNEL_PML4_OFF`   |
/// | 16   | `user_pml4`   | `USER_PML4_OFF`     |
/// | 24   | `user_rsp`    | `USER_RSP_OFF`      |
/// | 32   | `trampoline_top` | `TRAMPOLINE_TOP_OFF` |
/// | 40   | `scratch_r12` | `SCRATCH_R12_OFF`   |
/// | 48   | `scratch_r14` | `SCRATCH_R14_OFF`   |
/// | 56   | `scratch_r15` | `SCRATCH_R15_OFF`   |
/// | 64   | `cpu_index`   | `CPU_INDEX_OFFSET` (仅 Rust 快路径读, 汇编不用) |
/// | 72   | `user_cr3`    | `USER_CR3_OFF`      |
///
/// `user_rsp` (TRACK-INIT-RING3-SYSCALL-RET): syscall 入口保存当前用户 RSP,
/// 供 iretq 帧的 RSP 槽位使用. 与 `kernel_rsp` 分离, 避免覆盖 (原实现复用
/// `gs:0`, 导致首次 syscall 后 `kernel_rsp` 丢失, 后续 syscall 用错内核栈).
///
/// `trampoline_top` (KPTI-08): 本 CPU KPTI trampoline 栈顶 VA (高半区).
/// `process_switch_asm` 的用户态出口在 `swapgs` 前读入该值, 切换到 trampoline
/// 栈后再构建 iretq 帧 (该栈页已映射进 next 的用户页表).
///
/// `scratch_r12/r14/r15` (SYSCALL-CLOBBER-R12R14R15): syscall 入口的 KPTI 切
/// CR3 窗口无可用栈, 需借通用寄存器作临时量; 而 r12/r14/r15 属用户态
/// callee-saved 寄存器, 直接复用会污染 `InterruptFrame`, 使 syscall 返回后用户
/// r12/r14/r15 变成内核值. 故入口先把三者存入本暂存区 (该页在用户页表中已
/// 映射, 未切 CR3 也可写), 压帧时再从暂存区取回, 保证用户寄存器跨 syscall
/// 完整. 仅 `syscall_entry` 使用, 每次入口写后读, 无跨 CPU 复用.
///
/// `user_cr3` (E 批): 中断/异常/syscall 入口在切换 CR3 前保存的本 CPU 用户
/// 页表根. 原先使用 `.bss` 全局单槽 `USER_CR3_SAVE`, SMP 下会被其他 CPU
/// 覆盖; 改为 per-CPU 后, 各核只读写自己的槽位, 页 fault handler 回落读取
/// 时不再串地址空间.
#[repr(C)]
pub struct SyscallPerCpu {
    /// syscall 入口使用的内核栈顶
    pub kernel_rsp: u64,
    /// 内核页表 CR3 (高半区)
    pub kernel_pml4: u64,
    /// 用户页表 CR3
    pub user_pml4: u64,
    /// 保存的用户栈指针
    pub user_rsp: u64,
    /// 蹦床栈顶
    pub trampoline_top: u64,
    /// r12 暂存 (KPTI 切 CR3 窗口)
    pub scratch_r12: u64,
    /// r14 暂存 (KPTI 切 CR3 窗口)
    pub scratch_r14: u64,
    /// r15 暂存 (KPTI 切 CR3 窗口)
    pub scratch_r15: u64,
    /// 本 CPU 的**逻辑索引** (`smp::current_cpu_index` 快路径经 `gs:[64]` 直读)。
    ///
    /// 启动期一次性写入 (`gdt_init` 写 0 / `gdt_init_ap` 写传入索引), 运行期只读;
    /// 缓存的是逻辑索引而非硬件 id, 使热路径免去 LAPIC MMIO 读与 `CPU_HW_IDS` 扫描。
    pub cpu_index: u64,
    /// 本 CPU 在最近一次用户态入口保存的用户页表根 (CR3 物理地址)。
    ///
    /// 入口汇编在切换内核 CR3 前写 `[gs:USER_CR3_OFF]`; 页 fault handler 仅在
    /// 调度器尚未建立当前进程时回落读取本槽. 每 CPU 独占, 无跨核覆盖.
    pub user_cr3: u64,
}

/// `SyscallPerCpu.cpu_index` 的字节偏移 — 与 [`cached_cpu_index`] 内联汇编的
/// `gs:[64]` 位移**同源**; 偏移漂移由模块级 const 断言在编译期拦截.
pub const CPU_INDEX_OFFSET: usize = 64;

/// `SyscallPerCpu.user_pml4` 的字节偏移 — 与 `isr.asm` 的 `USER_PML4_OFF`
/// 同源; 偏移漂移由模块级 const 断言在编译期拦截.
pub const USER_PML4_OFFSET: usize = 16;

/// `SyscallPerCpu.user_cr3` 的字节偏移 — 与 `isr.asm` 的 `USER_CR3_OFF`
/// 同源; 入口在切 CR3 前写该槽, 页 fault handler 回落读取.
pub const USER_CR3_OFFSET: usize = 72;

const _: () = assert!(
    core::mem::offset_of!(SyscallPerCpu, cpu_index) == CPU_INDEX_OFFSET,
    "SyscallPerCpu.cpu_index 偏移必须与 cached_cpu_index 的 gs:[64] 一致"
);

const _: () = assert!(
    core::mem::offset_of!(SyscallPerCpu, user_pml4) == USER_PML4_OFFSET,
    "SyscallPerCpu.user_pml4 偏移必须与 isr.asm 的 USER_PML4_OFF 一致"
);

const _: () = assert!(
    core::mem::offset_of!(SyscallPerCpu, user_cr3) == USER_CR3_OFFSET,
    "SyscallPerCpu.user_cr3 偏移必须与 isr.asm 的 USER_CR3_OFF 一致"
);

/// GS 基址是否已指向本 CPU 已初始化的 `SyscallPerCpu` (快路径可用性闸门)。
///
/// BSP 在 `gdt_init` 写完 `IA32_GS_BASE` 后置位; AP 的 GS 基址由
/// `trampoline64` 在进入 `ap_entry` 前按 `ApStartupInfo.gs_base` 写入, 因此
/// 全局标志对 AP 同样成立 —— AP 一进入 Rust 就能走 `gs:[64]` 快路径, 不再有
/// 「BSP 已置位、AP 的 GS 仍为 0」的窗口.
static CACHED_CPU_INDEX_READY: AtomicBool = AtomicBool::new(false);

/// 经 GS 基址读取本 CPU 缓存逻辑索引的快路径。
///
/// 返回 `None` 表示缓存不可用 (BSP `gdt_init` 之前 / host-test 无 GS 上下文),
/// 调用方应回落硬件 id 反查。就绪标志置位后单次调用 = 一条 `gs:[64]` 读,
/// 不触及 LAPIC MMIO, 也不做 `CPU_HW_IDS` 线性扫描。
#[inline]
#[must_use]
pub fn cached_cpu_index() -> Option<u32> {
    #[cfg(feature = "host-test")]
    {
        // host 侧无 GS 基址 (无内核上下文), 恒走回落路径.
        None
    }
    #[cfg(not(feature = "host-test"))]
    {
        if !CACHED_CPU_INDEX_READY.load(Ordering::Acquire) {
            return None;
        }
        let idx: u64;
        // SAFETY: 就绪标志仅在 GS 基址指向本 CPU 已初始化 SyscallPerCpu 之后置位;
        // gs:[CPU_INDEX_OFFSET] 落在该结构体内 (上方 const 断言锁偏移), 只读无副作用.
        unsafe {
            core::arch::asm!(
                "mov {}, gs:[64]",
                out(reg) idx,
                options(nostack, readonly, preserves_flags)
            );
        }
        Some(crate::privileged::glue::low_u32_from_u64(idx))
    }
}

/// 快路径逐核自校验: 比对 GS 缓存值与期望逻辑索引。
///
/// 不一致说明汇编位移/布局契约破裂 — 关闭全局快路径并告警, 让全部核回落
/// 硬件 id 反查 (正确性不降级), 而非带着错索引继续运行。
fn verify_cached_cpu_index(expected: u32) {
    if let Some(idx) = cached_cpu_index()
        && idx == expected
    {
        crate::klog_boot_info!("[GDT] cpu_index fast path armed: cpu={}", idx);
        return;
    }
    CACHED_CPU_INDEX_READY.store(false, Ordering::Release);
    crate::klog_err!(
        Boot,
        "[GDT] cached cpu_index self-check FAILED (expect {}, disables fast path)",
        expected
    );
}

/// 每个 CPU 独立的入口栈大小 (64KB; 用户态中断/异常入口与首个 syscall 共用).
///
/// TSS.RSP0 固定指向本栈栈顶: 用户态中断/异常的硬件帧先落在本栈, 入口汇编
/// 随即把完整帧搬到当前任务内核栈. 本栈不再承担任务 syscall 栈的角色
/// (`SyscallPerCpu.kernel_rsp` 由调度器更新为任务内核栈).
///
/// 与内核栈容量惯例对齐 (`KERNEL_STACK_SIZE` / `AP_STACK_SIZE` 均为 64KB).
/// 实证: 8KB 回归测试中 fork 路径三重故障 (脚本 -no-reboot, 日志止于 X),
/// 64KB 下 fork 连续回归稳定 — d8330ef9 增大栈容量为 fork 必要条件而非临时诊断.
const PER_CPU_ENTRY_STACK_SIZE: usize = 65536;

/// 每个 CPU 独立的 GDT + TSS + IST 栈 + syscall 数据
///
/// 所有 CPU 共享相同的段描述符 (flat model)，
/// 但 TSS 描述符必须指向各自的 TSS 实例。
///
/// # Safety: repr(C) 强制
///
/// `#[repr(C)]` 保证字段按声明顺序排列且偏移可预测。
/// 去掉 repr(C) 时 Rust 编译器可能将大数组 (`entry_stack`) 重排到
/// entries 之前, 导致 `kernel_rsp` == GDT base, 栈 push 覆盖 GDT
/// entries → CPU 取指到 RIP=0x3 → #UD.
#[repr(C)]
struct PerCpuGdt {
    entries: [GdtEntry; GDT_MAX_ENTRIES],
    ptr: GdtPtr,
    tss: super::tss::TaskStateSegment,
    syscall: SyscallPerCpu,
    entry_stack: AlignedStack<PER_CPU_ENTRY_STACK_SIZE>,
    ist0: AlignedStack<PER_CPU_IST_SIZE>,
    ist1: AlignedStack<PER_CPU_IST_SIZE>,
    ist2: AlignedStack<PER_CPU_IST_SIZE>,
    ist3: AlignedStack<PER_CPU_IST_SIZE>,
    trampoline_stack: AlignedStack<PER_CPU_TRAMPOLINE_SIZE>,
}

// ============================================================================
// 全局状态 (Per-CPU)
// ============================================================================

/// 每个 CPU 的固定入口区基址（高半区，避开 `KERNEL_BASE` 的 0..4GiB 直射窗）。
///
/// K-1d：GDT/TSS/entry stack/trampoline stack 与 `SyscallPerCpu` 统一搬入该区，
/// 使 KPTI 用户根只需按同一组固定 VA 映射入口页，不再依赖 GDT 对象的物理布局。
pub const ENTRY_AREA_BASE: u64 = crate::privileged::mm::KERNEL_BASE + 0x1_0000_0000;

/// 每个 CPU 入口区的 VA 步长（256KiB，覆盖 `PerCpuGdt` 及其 4KiB 对齐栈）。
pub const ENTRY_AREA_STRIDE: u64 = 0x4_0000;

const _: () = assert!(
    core::mem::size_of::<PerCpuGdt>() as u64 <= ENTRY_AREA_STRIDE,
    "PerCpuGdt 必须完整落入单个 per-CPU entry area 槽位"
);

/// 入口区槽位是否已经分配并映射（BSP 在 VMM init 期、AP 在 SIPI 前置位）。
static ENTRY_AREA_READY: [AtomicBool; crate::privileged::config::MAX_CPUS] =
    [const { AtomicBool::new(false) }; crate::privileged::config::MAX_CPUS];

/// 入口区槽位的物理基址（诊断与形状锁使用；0 表示未分配）。
static ENTRY_AREA_PHYS: [AtomicU64; crate::privileged::config::MAX_CPUS] =
    [const { AtomicU64::new(0) }; crate::privileged::config::MAX_CPUS];

/// host-test 无页表/PMM 上下文，保留一个静态实例供纯逻辑 API 编译与调用。
#[cfg(feature = "host-test")]
static HOST_GDT: RacyCell<PerCpuGdt> = RacyCell::new(PerCpuGdt {
    entries: [GdtEntry::null(); GDT_MAX_ENTRIES],
    ptr: GdtPtr { limit: 0, base: 0 },
    tss: super::tss::TaskStateSegment::zeroed(),
    syscall: SyscallPerCpu {
        kernel_rsp: 0,
        kernel_pml4: 0,
        user_pml4: 0,
        user_rsp: 0,
        trampoline_top: 0,
        scratch_r12: 0,
        scratch_r14: 0,
        scratch_r15: 0,
        cpu_index: 0,
        user_cr3: 0,
    },
    entry_stack: AlignedStack([0u8; PER_CPU_ENTRY_STACK_SIZE]),
    ist0: AlignedStack([0u8; PER_CPU_IST_SIZE]),
    ist1: AlignedStack([0u8; PER_CPU_IST_SIZE]),
    ist2: AlignedStack([0u8; PER_CPU_IST_SIZE]),
    ist3: AlignedStack([0u8; PER_CPU_IST_SIZE]),
    trampoline_stack: AlignedStack([0u8; PER_CPU_TRAMPOLINE_SIZE]),
});

/// 返回指定 CPU 的入口区 VA（槽位未分配时地址仍可计算，调用方须先查 ready）。
#[inline]
#[must_use]
pub fn entry_area_va(cpu: u32) -> u64 {
    ENTRY_AREA_BASE + u64::from(cpu) * ENTRY_AREA_STRIDE
}

/// 入口区槽位是否已分配并映射。
#[inline]
#[must_use]
pub fn entry_area_ready(cpu: u32) -> bool {
    ENTRY_AREA_READY[gdt_slot(cpu)].load(Ordering::Acquire)
}

/// 入口区槽位物理基址（未分配返回 0）。
#[inline]
#[must_use]
pub fn entry_area_phys(cpu: u32) -> u64 {
    ENTRY_AREA_PHYS[gdt_slot(cpu)].load(Ordering::Acquire)
}

/// 分配并映射指定 CPU 的入口区（幂等）。
///
/// 必须在 `gdt_init` / `gdt_init_ap` 之前调用：BSP 由 `VirtualMemoryManager::init`
/// 在 `kpti_init` 之前准备（KPTI 需要按固定 VA 映射入口页），AP 由 `alloc_ap_gdt`
/// 在 SIPI 之前准备。分配失败返回 `false`，调用方不得继续上线该 CPU。
#[must_use]
pub fn prepare_entry_area(cpu: u32) -> bool {
    let idx = gdt_slot(cpu);
    if ENTRY_AREA_READY[idx].load(Ordering::Acquire) {
        return true;
    }
    #[cfg(feature = "host-test")]
    {
        let _ = cpu;
        false
    }
    #[cfg(not(feature = "host-test"))]
    {
        let page = crate::privileged::glue::usize_from_u64(crate::privileged::mm::PAGE_SIZE);
        let pages = core::mem::size_of::<PerCpuGdt>().div_ceil(page);
        let Some(phys) = crate::privileged::mm::pmm_alloc_pages_phys(pages) else {
            return false;
        };

        // SAFETY: PMM 返回连续、页对齐的独占物理页；直射区恒等映射使其在 boot 期可写；
        // 清零后该槽位才发布 ready。
        unsafe {
            core::ptr::write_bytes(phys.to_virt().0 as *mut u8, 0, pages * page);
        }

        for i in 0..pages {
            let va = entry_area_va(cpu) + (i as u64) * crate::privileged::mm::PAGE_SIZE;
            let pa = phys.as_u64() + (i as u64) * crate::privileged::mm::PAGE_SIZE;
            if !crate::privileged::mm::vmm::VirtualMemoryManager::map_kernel_entry_area_page(va, pa)
            {
                crate::klog_err!(
                    Boot,
                    "[GDT] entry area map failed: cpu={} va={:#x} pa={:#x}",
                    cpu,
                    va,
                    pa
                );
                // 映射可能部分成功，PTE 已指向这些页；不得释放后留悬空翻译。
                // 启动期失败即放弃该 CPU，泄漏仅发生在不可恢复路径。
                return false;
            }
        }

        ENTRY_AREA_PHYS[idx].store(phys.as_u64(), Ordering::Release);
        ENTRY_AREA_READY[idx].store(true, Ordering::Release);
        crate::klog_boot_info!(
            "[GDT] per-CPU entry area armed: cpu={} va={:#x} phys={:#x} pages={}",
            cpu,
            entry_area_va(cpu),
            phys.as_u64(),
            pages
        );
        true
    }
}

/// 将 CPU 编号映射到 GDT 槽位下标.
///
/// 槽位容量与 `MAX_CPUS` 一致; 取模仅为防御越界 (越界时退化为槽位别名而非 UB).
#[inline]
fn gdt_slot(cpu: u32) -> usize {
    (cpu as usize) % crate::privileged::config::MAX_CPUS
}

/// 获取指定 CPU 的 GDT 不可变引用.
///
/// # 不变量
///
/// 调用方保证目标槽位已分配 (`prepare_entry_area` 由 VMM init / `alloc_ap_gdt`
/// 在 `gdt_init` 之前完成)。未分配槽位回退 BSP 入口区仅为避免 null 解引用；
/// 该情形只可能出现在 BSP 初始化之前的诊断路径。
#[inline]
fn per_cpu_gdt(cpu: u32) -> &'static PerCpuGdt {
    #[cfg(feature = "host-test")]
    {
        let _ = cpu;
        // SAFETY: HOST_GDT 为静态实例，host 侧无并发初始化。
        unsafe { HOST_GDT.get() }
    }
    #[cfg(not(feature = "host-test"))]
    {
        let idx = if entry_area_ready(cpu) {
            gdt_slot(cpu)
        } else {
            0
        };
        // SAFETY: 槽位由 prepare_entry_area 映射为常驻内核高半区地址；只读访问。
        unsafe {
            &*(entry_area_va(crate::privileged::glue::low_u32_from_usize(idx)) as *const PerCpuGdt)
        }
    }
}

/// 获取指定 CPU 的 GDT 可变引用.
///
/// # 不变量
///
/// 同 `per_cpu_gdt`: 调用方保证对目标槽位独占访问 (启动期单线程 / 运行期本核).
#[inline]
fn per_cpu_gdt_mut(cpu: u32) -> &'static mut PerCpuGdt {
    #[cfg(feature = "host-test")]
    {
        let _ = cpu;
        // SAFETY: HOST_GDT 为静态实例；写入侧由串行调用契约保证独占。
        HOST_GDT.get_mut().into_inner()
    }
    #[cfg(not(feature = "host-test"))]
    {
        let idx = if entry_area_ready(cpu) {
            gdt_slot(cpu)
        } else {
            0
        };
        // SAFETY: 槽位由 prepare_entry_area 映射为常驻内核高半区地址；独占访问由调用契约保证。
        unsafe {
            &mut *(entry_area_va(crate::privileged::glue::low_u32_from_usize(idx))
                as *mut PerCpuGdt)
        }
    }
}

/// 获取当前 CPU 的 GDT 不可变引用
#[inline]
fn current_per_cpu_gdt() -> &'static PerCpuGdt {
    let cpu = crate::privileged::smp::get_current_cpu();
    per_cpu_gdt(cpu)
}

/// 获取当前 CPU 的 GDT 可变引用
#[inline]
fn current_per_cpu_gdt_mut() -> &'static mut PerCpuGdt {
    let cpu = crate::privileged::smp::get_current_cpu();
    per_cpu_gdt_mut(cpu)
}

/// 初始化 per-CPU GDT 的段描述符 (所有 CPU 共享相同段描述符)
// SAFETY(契约): `entries` 必须是本核 GDT 槽内独占的 `&mut` (由 `per_cpu_gdt_mut`
// 在启动期单线程 / 运行期本核上下文给出); 函数只按索引写普通内存, 越界由定长数组
// 类型 `[GdtEntry; GDT_MAX_ENTRIES]` 在编译期排除.
unsafe fn init_gdt_entries(entries: &mut [GdtEntry; GDT_MAX_ENTRIES]) {
    entries[0] = GdtEntry::null();

    entries[1] = GdtEntry::new_segment(
        0,
        0xFFFF_FFFF,
        AccessByte::kernel_code(),
        Granularity::code_64bit(),
    );

    entries[2] = GdtEntry::new_segment(
        0,
        0xFFFF_FFFF,
        AccessByte::kernel_data(),
        Granularity::data_32bit(),
    );

    entries[3] = GdtEntry::new_segment(
        0,
        0xFFFF_FFFF,
        AccessByte::user_data(),
        Granularity::data_32bit(),
    );

    entries[4] = GdtEntry::new_segment(
        0,
        0xFFFF_FFFF,
        AccessByte::user_code(),
        Granularity::code_64bit(),
    );
}

/// 初始化本槽位的入口栈顶、IST 栈顶、KPTI trampoline 栈顶 (均为高半区 VA).
///
/// `TSS.RSP0` 固定指向本槽位 `entry_stack` 栈顶: 用户态中断/异常交付时 CPU 在
/// `isr_common`/`irq_common` 切内核页表**之前**就把硬件帧压入该栈; 入口汇编随后
/// 把完整帧搬到当前任务内核栈. 因此该栈顶页必须能在**用户页表**中按同一 VA
/// 访问 —— 由 `kpti::map_kernel_pages_in_user_pml4` 逐 CPU 显式映射栈顶页
/// (KPTI-08: 用户页表不再复制内核高半区别名).
///
/// IST 栈顶同样在切内核页表前被 CPU 使用; trampoline 栈顶供用户态出口在切 CR3
/// 前后构建/读取 iretq 帧. 三类栈都必须取高半区 VA.
///
/// 若改用低半区恒等 VA, 就必须把内核栈页恒等映射进用户页表低半区, 那份映射会与
/// 用户 ELF 装载区 (0x400000) 争用同一 VA — 内核静态布局一旦漂移到该地址, ELF
/// 代码段便无法映射 → Ring 3 取指 #PF. 故统一走高半区 VA.
fn init_stack_tops(gdt: &mut PerCpuGdt) {
    gdt.tss.set_kernel_stack(entry_stack_top_of(gdt));
    let tops = ist_tops_of(gdt);
    for (i, top) in tops.iter().enumerate() {
        gdt.tss.set_ist(i, *top);
    }
    gdt.syscall.trampoline_top = trampoline_top_of(gdt);
}

/// 对象地址归一为物理地址 (D-2 前置: 内核映像高半区化后的符号地址换算).
///
/// - entry area 槽位: 高半区固定 VA (`ENTRY_AREA_BASE + cpu * stride`) ⇒ 减 `KERNEL_BASE`
///   后仅为物理页偏移口径，供诊断/形状锁使用；映射本身按 `entry_area_phys` 加偏移换算。
#[inline]
fn gdt_obj_phys(addr: u64) -> u64 {
    if addr >= crate::privileged::mm::KERNEL_BASE {
        addr - crate::privileged::mm::KERNEL_BASE
    } else {
        addr
    }
}

/// 由静态布局推导指定槽位的入口栈顶 VA (高半区, 页对齐).
///
/// 与 `init_stack_tops` 共用同一公式: 该函数写入 `TSS.RSP0`, 本函数供 KPTI 在
/// **`gdt_init` 之前** (见 `kpti_init` 的调用时序) 计算待映射的栈顶页 —— 那时
/// `TSS.RSP0` 仍为 0, 不能读运行时字段.
#[inline]
fn entry_stack_top_of(gdt: &PerCpuGdt) -> u64 {
    let s = &gdt.entry_stack.0;
    crate::privileged::mm::KERNEL_BASE + gdt_obj_phys(s.as_ptr() as u64) + s.len() as u64
}

/// 由静态布局推导指定槽位的 IST0..3 栈顶 VA (高半区, 页对齐).
///
/// 与 `init_stack_tops` 共用同一公式: 该函数写入 `TSS.ist[]`, 本函数供 KPTI 在
/// **`gdt_init` 之前** (见 `kpti_init` 的调用时序) 计算待映射的栈顶页 —— 那时
/// `TSS.ist[]` 仍为 0, 不能读运行时字段.
#[inline]
fn ist_tops_of(gdt: &PerCpuGdt) -> [u64; 4] {
    let bias = crate::privileged::mm::KERNEL_BASE;
    let top = |s: &AlignedStack<PER_CPU_IST_SIZE>| {
        bias + gdt_obj_phys(s.0.as_ptr() as u64) + s.0.len() as u64
    };
    [
        top(&gdt.ist0),
        top(&gdt.ist1),
        top(&gdt.ist2),
        top(&gdt.ist3),
    ]
}

/// 由静态布局推导指定槽位的 KPTI trampoline 栈顶 VA (高半区, 页对齐).
///
/// 同 `ist_tops_of`: 公式与 `init_stack_tops` 一致, 可在 `gdt_init` 之前调用.
#[inline]
fn trampoline_top_of(gdt: &PerCpuGdt) -> u64 {
    let s = &gdt.trampoline_stack.0;
    crate::privileged::mm::KERNEL_BASE + gdt_obj_phys(s.as_ptr() as u64) + s.len() as u64
}

// ============================================================================
// 公共 API
// ============================================================================

/// 初始化 BSP 的 GDT 和 TSS
///
/// **必须在内核启动早期调用**, 在 IDT 初始化之前。
///
/// # 功能
/// 1. 设置标准段描述符 (Null, Kernel CS/DS, User CS/DS)
/// 2. 初始化 per-CPU TSS 结构体
/// 3. 设置 TSS 描述符 (占用2个槽位)
/// 4. 加载 GDTR (lgdt 指令)
/// 5. 加载 TR (ltr 指令, 任务寄存器)
#[must_use]
pub fn gdt_init() -> i32 {
    static OK_MSG: &[u8] = b"GDT and TSS initialized successfully (BSP)\0";
    use crate::privileged::klog::{LogCategory, LogLevel, klog_write};

    static INIT_MSG: &[u8] = b"Initializing GDT and TSS (BSP)...\0";
    // SAFETY: `klog_write` 的 `# Safety` 要求 `fmt` 为 NUL 结尾的有效 C 串;
    // `INIT_MSG` 是显式以 `\0` 结尾的静态字节串, 地址在 .rodata 有效; `_file`/`_func`
    // 传空指针 — 该函数对空指针提前返回/跳过, 不解引用.
    unsafe {
        klog_write(
            LogLevel::Info as u8,
            LogCategory::Boot as u8,
            core::ptr::null(),
            core::ptr::null(),
            0,
            INIT_MSG.as_ptr().cast::<u8>(),
        );
    }

    // K-1d: BSP 入口区必须在 KPTI init 之前就绪; VMM init 已准备, 此处为幂等兜底.
    if !prepare_entry_area(0) {
        crate::klog_err!(Boot, "[GDT] BSP entry area unavailable");
        return -1;
    }

    // SAFETY: 启动期 BSP 单线程, `per_cpu_gdt_mut(0)` 返回槽 0 的独占 `&mut`
    // (契约见该函数 `# 不变量`). 块内先填 `ptr.limit/base` 与段描述符, 再填 TSS
    // 描述符, 最后 `gdt_flush`/`tss_flush` 才 `lgdt`/`ltr` —— 加载时被指向的结构已完整.
    unsafe {
        const IA32_GS_BASE: u32 = 0xC000_0101;
        const IA32_KERNEL_GS_BASE: u32 = 0xC000_0102;
        let gdt = per_cpu_gdt_mut(0);

        gdt.ptr.limit = crate::privileged::glue::low_u16_from_usize(
            core::mem::size_of::<[GdtEntry; GDT_MAX_ENTRIES]>() - 1,
        );
        gdt.ptr.base = gdt.entries.as_ptr() as u64;

        init_gdt_entries(&mut gdt.entries);

        gdt.tss = super::tss::TaskStateSegment::zeroed();

        // IST 栈顶 / KPTI trampoline 栈顶统一取高半区 VA (理由见 init_stack_tops).
        init_stack_tops(gdt);

        gdt.tss.iomap_base = crate::privileged::glue::low_u16_from_usize(core::mem::size_of::<
            super::tss::TaskStateSegment,
        >());

        let tss_addr = &raw const gdt.tss as u64;
        let tss_size = crate::privileged::glue::low_u16_from_usize(
            core::mem::size_of::<super::tss::TaskStateSegment>() - 1,
        );

        gdt.entries[5] = GdtEntry::tss_low(tss_addr, tss_size);
        gdt.entries[6] = GdtEntry::tss_high(tss_addr);

        gdt_flush(gdt.ptr);
        tss_flush(SELECTOR_TSS);

        // 统一内核栈契约 (D5): `kernel_rsp` 恒为**高半区 VA**.
        // 运行期由 `gdt_set_kernel_rsp` (经 `cpu::arch::set_kernel_stack`) 按当前
        // 任务内核栈更新; TSS.RSP0 已由 `init_stack_tops` 固定为 per-CPU
        // `entry_stack` 栈顶, 不再与任务内核栈同值. 此处初值指向本 CPU
        // `entry_stack` 的高半区别名, 仅覆盖"首个任务被调度之前"这一窗口 ——
        // 该窗口内不可能出现用户态 syscall (用户态首次进入由 `enter_user` /
        // 调度器完成).
        //
        // 地址换算与 `entry_stack_top_of` 同源: 先 `gdt_obj_phys` 归一再加
        // `KERNEL_BASE`. entry area 已是高半区 VA, 直接叠基数会折叠 bit47 产生
        // 非规范栈顶 (D-2 前置③ 实证: 初值被打印为 `0xffff0000_…`), 必须经
        // `gdt_obj_phys` 归一.
        gdt.syscall.kernel_rsp = entry_stack_top_of(gdt);

        // 本核逻辑索引 0 (BSP): 热路径经 gs:[CPU_INDEX_OFFSET] 直读.
        gdt.syscall.cpu_index = 0;
        // E 批: 入口保存槽初值 0; 首次用户态入口写入本核用户 CR3.
        gdt.syscall.user_cr3 = 0;

        // 读取当前 CR3 作为 PML4 初始值
        // KPTI 激活后, kernel_pml4/user_pml4 已由 kpti_init 通过
        // gdt_set_kpti_pml4 正确设置 (含 PCID 编码), 不应覆盖.
        // 仅在 KPTI 未激活时用当前 CR3 初始化.
        if !crate::privileged::mm::kpti::kpti_is_active() {
            let current_cr3: u64;
            core::arch::asm!("mov {}, cr3", out(reg) current_cr3, options(nomem, nostack));
            gdt.syscall.kernel_pml4 = current_cr3;
            gdt.syscall.user_pml4 = current_cr3;
        }

        // IA32_GS_BASE — 内核态 GS 基地址 (swapgs 前)
        // IA32_KERNEL_GS_BASE — 用户态 GS 基地址 (swapgs 后)
        //
        // 本内核 GS 约定:
        //   内核态: IA32_GS_BASE = per_cpu_addr, IA32_KERNEL_GS_BASE = 0
        //   用户态: IA32_GS_BASE = 0, IA32_KERNEL_GS_BASE = per_cpu_addr
        //
        // 进入 enter_user_asm 时在内核态, IA32_GS_BASE = per_cpu_addr.
        // 执行 swapgs 后, IA32_GS_BASE = 0 (用户态), IA32_KERNEL_GS_BASE = per_cpu_addr.
        // 用户态执行 syscall 时, syscall_entry 的 swapgs 将其换回 per_cpu_addr.
        crate::privileged::cpu::msr::write_msr(IA32_GS_BASE, &raw const gdt.syscall as u64);
        crate::privileged::cpu::msr::write_msr(IA32_KERNEL_GS_BASE, 0);

        // GS 基址已就位: 解锁快路径并自校验一条 gs:[64] 读, 偏移/布局破裂时
        // verify 会关闭全局快路径并告警 (全部核回落硬件 id 反查).
        CACHED_CPU_INDEX_READY.store(true, Ordering::Release);
        verify_cached_cpu_index(0);

        // 诊断: 验证 write_msr 后 IA32_GS_BASE 的实际值
        let gs_base_readback = crate::privileged::cpu::msr::read_msr(IA32_GS_BASE);
        let kernel_gs_base_readback = crate::privileged::cpu::msr::read_msr(IA32_KERNEL_GS_BASE);
        crate::klog_boot_info!(
            "[GDT] GS MSR verify: IA32_GS_BASE={:#x} (expect {:#x}), IA32_KERNEL_GS_BASE={:#x} (expect 0)",
            gs_base_readback,
            &raw const gdt.syscall as u64,
            kernel_gs_base_readback
        );

        crate::klog_boot_info!(
            "[GDT] syscall base={:#x}, kernel_rsp={:#x}, kernel_pml4={:#x}, user_pml4={:#x}",
            &raw const gdt.syscall as u64,
            gdt.syscall.kernel_rsp,
            gdt.syscall.kernel_pml4,
            gdt.syscall.user_pml4,
        );
    }

    // SAFETY: `klog_write` 的 `# Safety` 要求 `fmt` 为 NUL 结尾的有效 C 串;
    // `OK_MSG` 是显式以 `\0` 结尾的静态字节串, 地址在 .rodata 有效; 其余指针参数
    // 传空指针, 该函数对空指针不解引用.
    unsafe {
        klog_write(
            LogLevel::Info as u8,
            LogCategory::Boot as u8,
            core::ptr::null(),
            core::ptr::null(),
            0,
            OK_MSG.as_ptr().cast::<u8>(),
        );
    }

    0
}

/// SIPI 之前由 BSP 在目标 AP 槽位内预建 GDT 段/TSS 描述符与 `SyscallPerCpu`.
///
/// 调用前提: [`prepare_entry_area`] 已成功映射并清零该槽位. 本函数只写目标槽位,
/// 不执行 `lgdt`/`ltr`/`lidt`/`wrmsr` —— 这些动作由 AP 的 `trampoline64` 在
/// 长模式、分页开启后按 `ApStartupInfo` 里的指针完成. 提前在 BSP 侧填好描述符,
/// 是为了让 AP 在进入 Rust 之前就能以合法 GDT/TSS/IDT/GS 交付 NMI, 而不是等到
/// `gdt_init_ap` 才建立这些状态.
fn prepare_ap_gdt_for_sipi(cpu_index: u32) -> bool {
    if !entry_area_ready(cpu_index) {
        return false;
    }
    // SAFETY: 槽位由 `prepare_entry_area` 独占分配并清零; SIPI 尚未发出, 目标 AP
    // 不可能并发访问. `per_cpu_gdt_mut` 的独占契约由本函数的唯一调用点
    // (`alloc_ap_gdt`, BSP 串行启动循环) 满足.
    unsafe {
        let ap = per_cpu_gdt_mut(cpu_index);

        ap.ptr.limit = crate::privileged::glue::low_u16_from_usize(
            core::mem::size_of::<[GdtEntry; GDT_MAX_ENTRIES]>() - 1,
        );
        ap.ptr.base = ap.entries.as_ptr() as u64;

        init_gdt_entries(&mut ap.entries);

        ap.tss = super::tss::TaskStateSegment::zeroed();
        init_stack_tops(ap);
        ap.tss.iomap_base = crate::privileged::glue::low_u16_from_usize(core::mem::size_of::<
            super::tss::TaskStateSegment,
        >());

        let tss_addr = &raw const ap.tss as u64;
        let tss_size = crate::privileged::glue::low_u16_from_usize(
            core::mem::size_of::<super::tss::TaskStateSegment>() - 1,
        );
        ap.entries[5] = GdtEntry::tss_low(tss_addr, tss_size);
        ap.entries[6] = GdtEntry::tss_high(tss_addr);

        // `kernel_rsp` 与 TSS.RSP0 同取本槽位 entry stack 栈顶; `user_rsp` /
        // scratch 槽保持全零, 首个用户任务由调度器显式写入.
        ap.syscall.kernel_rsp = entry_stack_top_of(ap);
        ap.syscall.user_rsp = 0;
        ap.syscall.scratch_r12 = 0;
        ap.syscall.scratch_r14 = 0;
        ap.syscall.scratch_r15 = 0;
        ap.syscall.cpu_index = u64::from(cpu_index);
        // E 批: 入口保存槽初值 0; 首次用户态入口写入本核用户 CR3.
        ap.syscall.user_cr3 = 0;

        // AP 启动时 `cr3` 取全局内核根; KPTI 激活时内核根/用户根必须分开,
        // AP 首个用户任务上线前 `user_pml4 = 0` (K-1a). 非 KPTI 两者同值.
        if crate::privileged::mm::kpti::kpti_is_active() {
            let bsp = per_cpu_gdt(0);
            ap.syscall.kernel_pml4 = bsp.syscall.kernel_pml4;
            ap.syscall.user_pml4 = 0;
        } else {
            let current_cr3: u64;
            core::arch::asm!("mov {}, cr3", out(reg) current_cr3, options(nomem, nostack));
            ap.syscall.kernel_pml4 = current_cr3;
            ap.syscall.user_pml4 = current_cr3;
        }
    }
    true
}

/// 为指定 AP 分配并映射入口区 (SIPI 之前调用).
///
/// K-1d 起 AP 的 GDT/TSS/栈与 `SyscallPerCpu` 不再落在低半区物理页，而是落在
/// `ENTRY_AREA_BASE + cpu * ENTRY_AREA_STRIDE` 的固定高半区槽位；本函数从 PMM
/// 分配连续页、在全局内核根映射该槽位并清零。返回 `false` 表示分配/映射失败，
/// 调用方应放弃启动该 AP。
///
/// D 批起本函数在清零后立即调用 `prepare_ap_gdt_for_sipi` 预建 AP 的 GDT/TSS/
/// `SyscallPerCpu`, 使 AP 的 trampoline 能在进入 Rust 前完成 `lgdt`/`ltr`/`lidt`/
/// GS MSR 装载, 消除「GS=0 但 IDT 已有效」的 NMI 误判窗口.
#[must_use]
pub fn alloc_ap_gdt(cpu_index: u32) -> bool {
    if gdt_slot(cpu_index) == 0 {
        // 槽位 0 保留给 BSP 入口区.
        return false;
    }
    if !prepare_entry_area(cpu_index) || !prepare_ap_gdt_for_sipi(cpu_index) {
        return false;
    }
    // K-1d 热插拔：若已有用户根，把该 CPU 的入口页补映射进去；新 root 在创建时
    // 会自行遍历全部 ready 槽位。补映射完成后必须对 entry area VA 范围做一次
    // 跨核失效：同一 VA 同时进内核根与多份用户根，且可能分属不同 PCID，只靠
    // `map_kernel_entry_area_page` 的本核 invlpg 不足以覆盖其它在线核。
    crate::privileged::mm::get_vmm().map_entry_area_in_all_user_roots(cpu_index);
    let start = entry_area_va(cpu_index);
    let end = start + ENTRY_AREA_STRIDE;
    crate::privileged::smp::tlb_gen_publish_range_and_shoot(start, end);
    crate::klog_boot_info!(
        "[GDT] entry area range shootdown: cpu={} va={:#x}-{:#x}",
        cpu_index,
        start,
        end
    );
    true
}

/// 复核 AP 的 per-CPU GDT/TSS/GS 预装状态，并把 trampoline 的过渡 CS 重载为 0x08.
///
/// D 批起 GDT entries/TSS 描述符由 BSP 在 [`alloc_ap_gdt`] 内预建，IDT/GS 由 AP
/// 的 `trampoline64` 在进入本函数前装载。因此本函数**不再** `gdt_flush` /
/// `tss_flush` / `wrmsr`：重复 `ltr` 会因 TSS 描述符已 busy 触发 #GP，而重建
/// TSS 会覆盖已生效的 RSP0/IST。这里只验证关键不变量、重载 CS 并逐核自校验。
#[must_use]
pub fn gdt_init_ap(cpu_index: u32) -> bool {
    if !entry_area_ready(cpu_index) {
        crate::klog_err!(
            Boot,
            "[GDT] gdt_init_ap without entry area: cpu={}",
            cpu_index
        );
        return false;
    }

    let ap = per_cpu_gdt(cpu_index);
    let expected_gs = &raw const ap.syscall as u64;
    let gdt_base = ap.ptr.base;
    let rsp0 = ap.tss.get_kernel_stack();
    // SAFETY: rdmsr 只读 IA32_GS_BASE, 无内存副作用; 本函数运行在 AP 自身上下文.
    let actual_gs = unsafe { crate::privileged::cpu::msr::read_msr(0xC000_0101) };

    if actual_gs != expected_gs
        || ap.syscall.cpu_index != u64::from(cpu_index)
        || gdt_base != ap.entries.as_ptr() as u64
        || rsp0 != entry_stack_top_of(ap)
    {
        crate::klog_err!(
            Boot,
            "[GDT] AP slot verify FAILED: cpu={} gs={:#x}/{:#x} gdt={:#x} rsp0={:#x}",
            cpu_index,
            actual_gs,
            expected_gs,
            gdt_base,
            rsp0
        );
        return false;
    }

    // SAFETY: trampoline 以 CS=0x18 进入长模式, 而当前 GDTR 已由 `lgdt` 指向 AP
    // 槽位 (entry[1] 是 64-bit 内核代码段 0x08). 本调用只做 push/push/retfq,
    // 栈深度不变; 中断仍处于 ap_entry 首行 `cli` 之后的关闭状态.
    unsafe {
        reload_cs();
    }

    // 逐核自校验: 本核 gs:[64] 必须读回传入的逻辑索引.
    verify_cached_cpu_index(cpu_index);
    crate::klog_boot_info!("[GDT] AP slot verified: cpu={}", cpu_index);
    true
}

/// 获取指定 CPU 的入口区**头区** [start, end) **VA**。
///
/// 头区 = `entries` + `ptr` + `tss` + `syscall`, 是 KPTI 用户页表在中断交付
/// 路径上必须可达的全部 GDT 侧对象: CPU 读 IDT 门目标 CS 的描述符 (GDT entries)、
/// RSP0/IST 栈指针 (TSS), swapgs 后读内核 PML4 (`SyscallPerCpu`)。
///
/// 返回区间而非单个"基址页": 头区字段可能随布局调整跨页; 由调用方按页逐页
/// 映射。当前布局头区约 248 字节, 落在入口区首页内。
#[must_use]
pub fn entry_area_head_range(cpu: u32) -> (u64, u64) {
    let g = per_cpu_gdt(cpu);
    let start = core::ptr::from_ref(g) as u64;
    let end = core::ptr::from_ref(&g.syscall) as u64 + core::mem::size_of::<SyscallPerCpu>() as u64;
    (start, end)
}

/// 获取指定 CPU 的 `PerCpuGdt` 头区 [start, end) **物理地址**。
///
/// 仅用于诊断/形状锁；KPTI 装配直接使用 [`entry_area_head_range`] 的固定 VA。
#[must_use]
pub fn per_cpu_gdt_head_range(cpu: u32) -> (u64, u64) {
    let (start, end) = entry_area_head_range(cpu);
    let virt_base = entry_area_va(cpu);
    let phys_base = entry_area_phys(cpu);
    (
        phys_base + (start - virt_base),
        phys_base + (end - virt_base),
    )
}

/// 获取指定 CPU 的入口栈栈顶 VA（高半区）。
///
/// 该栈是 `AlignedStack`，栈顶页对齐；KPTI 用户根映射 **`top - PAGE_SIZE`** 一页，
/// 供 TSS.RSP0 在切内核页表前接收用户态中断/异常硬件帧。入口汇编随后把完整帧
/// 搬到当前任务内核栈，运行期 `kernel_rsp` 仍指向任务内核栈。
#[must_use]
pub fn entry_stack_top_virt(cpu: u32) -> u64 {
    entry_stack_top_of(per_cpu_gdt(cpu))
}

/// 获取指定 CPU 的 IST0..3 栈顶 VA (高半区, 页对齐)。
///
/// 供 KPTI 逐页映射其**栈顶页**: 用户态异常交付时 CPU 在切内核页表之前就用
/// `TSS.ist[N-1]` 压入异常帧。由**静态布局推导** (而非读 `TSS.ist[]`), 使
/// `kpti_init` 能在 `gdt_init` 之前调用本函数 —— 那时 `TSS.ist[]` 仍为 0。
/// 公式与写入 `TSS.ist[]` 的 `init_stack_tops` 同源 (见 `ist_tops_of`)。
#[must_use]
pub fn ist_tops_virt(cpu: u32) -> [u64; 4] {
    ist_tops_of(per_cpu_gdt(cpu))
}

/// 获取指定 CPU 的 KPTI trampoline 栈顶 VA (高半区, 页对齐)。
///
/// 汇编出口 (`process_switch_asm`) 在 swapgs 前经 `[gs:TRAMPOLINE_TOP_OFF]` 读取
/// `SyscallPerCpu.trampoline_top`, 而本函数由静态布局推导同一值 (见
/// `trampoline_top_of`), 故"映射的页"与"汇编使用的栈"同源, 且可在 `gdt_init`
/// 之前调用。
#[must_use]
pub fn trampoline_top_virt(cpu: u32) -> u64 {
    trampoline_top_of(per_cpu_gdt(cpu))
}

/// 获取 GDT 表的引用 (调试用途)
///
/// # Safety
/// 返回的引用在整个程序生命周期有效。
#[inline]
#[must_use]
pub unsafe fn get_gdt_table() -> &'static [GdtEntry; GDT_MAX_ENTRIES] {
    &current_per_cpu_gdt().entries
}

/// 获取 BSP 的 GDT 指针 (用于 AP trampoline 过渡阶段)
///
/// Trampoline 在 16→64 过渡时使用此 GDT 加载段寄存器，
/// 进入长模式后 AP 会切换到自己的 per-CPU GDT。
#[must_use]
pub fn get_gdt_ptr() -> &'static GdtPtr {
    &per_cpu_gdt(0).ptr
}

/// 取指定 CPU 已预建的 GDT 指针 (SIPI 前由 `alloc_ap_gdt` 写入).
///
/// # Panics
/// `cpu` 槽位尚未 `prepare_entry_area` 时 `per_cpu_gdt` 会回落到槽位 0; 调用方
/// (`start_ap`) 必须紧接 `alloc_ap_gdt(cpu) == true` 之后调用本函数.
#[must_use]
pub fn gdt_ptr_for_cpu(cpu: u32) -> GdtPtr {
    per_cpu_gdt(cpu).ptr
}

/// 取指定 CPU 的 `SyscallPerCpu` 基址, 供 trampoline 写入 `IA32_GS_BASE`.
#[must_use]
pub fn syscall_base_for_cpu(cpu: u32) -> u64 {
    core::ptr::from_ref(&per_cpu_gdt(cpu).syscall) as u64
}

/// 获取当前 CPU 的 TSS 可变引用 (用于设置栈指针等)
///
/// # Safety
/// 应该在初始化后调用, 且注意并发安全。
#[inline]
#[must_use]
pub unsafe fn get_tss_mut() -> &'static mut super::tss::TaskStateSegment {
    &mut current_per_cpu_gdt_mut().tss
}

/// 更新指定 CPU 的 KPTI PML4 字段
///
/// KPTI init 完成后调用, 设置 `kernel_pml4` 和 `user_pml4`.
/// PCID 启用时, 值为 `PML4_PHYS` | PCID; 未启用时为纯 PML4 物理地址.
/// KPTI 未激活时 `user_pml4 == kernel_pml4`, 汇编中 `mov cr3` 无实际切换效果.
///
/// # Safety
///
/// 调用方保证: `cpu_index` 合法; 仅在 boot 阶段或所有 CPU 已停止调度时调用.
pub unsafe fn gdt_set_kpti_pml4(cpu_index: u32, kernel_pml4: u64, user_pml4: u64) {
    let gdt = per_cpu_gdt_mut(cpu_index);
    gdt.syscall.kernel_pml4 = kernel_pml4;
    gdt.syscall.user_pml4 = user_pml4;
}

/// 更新当前 CPU 的 per-CPU 用户页表 CR3 值 (`gs:USER_PML4_OFF`).
///
/// 每个用户进程有独立的用户页表, syscall/中断返回用户态时
/// 从 `gs:USER_PML4_OFF` 读取 CR3, 因此必须在进入用户态前
/// 将当前进程的用户页表物理地址写入该字段.
///
/// # Safety
///
/// 调用方保证: `user_cr3` 是有效的用户页表 PML4 物理地址，或为 0；
/// 0 表示当前 CPU 没有用户地址空间 (内核线程 / idle)，供
/// `get_current_pml4` fail-closed 回退全局内核根表.
/// 仅在当前 CPU 独占访问时调用 (中断上下文或调度器持锁).
#[inline]
pub unsafe fn gdt_set_user_cr3(user_cr3: u64) {
    let gdt = current_per_cpu_gdt_mut();
    gdt.syscall.user_pml4 = user_cr3;
}

/// 只读窥视本核显式保存的用户根表 (`gs:USER_PML4_OFF`).
///
/// 返回 0 表示当前 CPU 没有用户地址空间 (内核线程 / idle / 启动早期).
/// 这是 `get_current_pml4` 的唯一正常路径来源，替代旧 kview 互指标记反查（kview 已退役）.
#[cfg(not(feature = "host-test"))]
#[must_use]
pub fn gdt_peek_user_cr3() -> u64 {
    if !CACHED_CPU_INDEX_READY.load(Ordering::Acquire) {
        return 0;
    }
    let value: u64;
    // SAFETY: 就绪标志仅在 GS 基址指向本 CPU 已初始化的 SyscallPerCpu 之后置位;
    // gs:[USER_PML4_OFFSET] 落在该结构体内 (上方 const 断言锁偏移), 只读无副作用.
    unsafe {
        core::arch::asm!(
            "mov {}, gs:[{}]",
            out(reg) value,
            const USER_PML4_OFFSET,
            options(nostack, readonly, preserves_flags)
        );
    }
    value
}

/// 只读窥视本核最近一次用户态入口保存的用户页表根 (`gs:USER_CR3_OFF`).
///
/// 入口汇编在切换内核 CR3 前写入本槽; 页 fault handler 仅在调度器尚未建立
/// 当前进程时回落读取。返回 0 表示本核尚未从用户态进入过 (或快路径未就绪).
#[cfg(not(feature = "host-test"))]
#[must_use]
pub fn gdt_peek_saved_user_cr3() -> u64 {
    if !CACHED_CPU_INDEX_READY.load(Ordering::Acquire) {
        return 0;
    }
    let value: u64;
    // SAFETY: 就绪标志仅在 GS 基址指向本 CPU 已初始化的 SyscallPerCpu 之后置位;
    // gs:[USER_CR3_OFFSET] 落在该结构体内 (上方 const 断言锁偏移), 只读无副作用.
    unsafe {
        core::arch::asm!(
            "mov {}, gs:[{}]",
            out(reg) value,
            const USER_CR3_OFFSET,
            options(nostack, readonly, preserves_flags)
        );
    }
    value
}

/// 更新当前 CPU 的 syscall/中断入口内核根表 (`gs:KERNEL_PML4_OFF`).
///
/// 与 `gdt_set_user_cr3` 成对使用: K-1c 起所有任务在内核态统一使用全局
/// `KERNEL_PML4`，本字段恒写全局内核根；用户根只供 KPTI 出口与用户内存访问
/// 使用。入口汇编 (`isr_common` / `syscall_entry`) 从本字段读取切换目标，故
/// 两者必须在同一临界区内一并更新。
///
/// # Safety
///
/// 调用方保证 `kernel_cr3` 是有效的 PML4 物理地址; 仅在当前 CPU 独占访问时
/// 调用 (中断上下文或调度器持锁).
#[inline]
pub unsafe fn gdt_set_kernel_cr3(kernel_cr3: u64) {
    let gdt = current_per_cpu_gdt_mut();
    gdt.syscall.kernel_pml4 = kernel_cr3;
}

/// 只读窥视本核 syscall/中断入口内核根表 (`gs:KERNEL_PML4_OFF`).
///
/// 取证专用: 不写任何状态, 供"内核态 CR3 是否恒 ∈ {全局根表, 本核槽}"的只读断言使用.
#[must_use]
pub fn gdt_peek_kernel_cr3() -> u64 {
    current_per_cpu_gdt().syscall.kernel_pml4
}

/// 更新当前 CPU 的 syscall 入口内核栈顶 (`gs:KERNEL_RSP_OFF`).
///
/// 该字段是 `syscall` 指令入口读取内核栈顶的唯一来源 (见 `boot/isr.asm`)。
/// 契约 (D5 统一内核栈契约): 恒为**当前任务内核栈的高半区栈顶 VA**
/// (`Process::allocate_kernel_stack` 写入的 `phys + KERNEL_BASE + KERNEL_STACK_SIZE`)。
/// 自 B 批起 TSS.RSP0 **不再**与本字段同值: TSS.RSP0 固定指向 per-CPU
/// `entry_stack`, 仅 `kernel_rsp` 随任务切换更新。
///
/// 若漏掉本字段, syscall 会落到每 CPU 共享的 `entry_stack`: 任务在 syscall 中
/// 被让出后, 其内核栈帧会被同一核上后续任务的 syscall 覆盖, 恢复时局部量与
/// 返回地址失真.
#[inline]
pub fn gdt_set_kernel_rsp(rsp: u64) {
    current_per_cpu_gdt_mut().syscall.kernel_rsp = rsp;
}

// ============================================================================
// 内联汇编封装 (硬件指令)
// ============================================================================

/// 执行 LGDT 指令 (Load Global Descriptor Table Register)
///
/// # Arguments
/// * `gdt_ptr` - `GdtPtr` 结构体 (按值传入, 由 `lgdt` 从栈上内存操作数读取)
///
/// # Safety
/// 此函数修改 GDTR 寄存器, 会立即影响内存分段行为。
#[inline]
unsafe fn gdt_flush(gdt_ptr: GdtPtr) {
    // SAFETY: lgdt 是 Ring-0 指令, 从内存操作数读 10 字节 GDTR 映像 (limit u16 + base u64).
    // `gdt_ptr` **按值**传入 ⇒ `&raw const gdt_ptr` 指向本函数栈帧内的副本, asm 执行期间
    // 恒有效; 只取裸指针不构造引用. `GdtPtr` 是 `#[repr(C, packed)]` (limit@0 / base@2,
    // 共 10 字节无填充), 与硬件布局逐字节一致 —— packed 使 base 落在非 8 对齐偏移, 而
    // x86 的 lgdt 内存操作数不要求对齐, 故无对齐故障面.
    // 唯一 Rust 调用方 `gdt_init` (BSP) 在调用前填好 ptr.limit =
    // size_of::<[GdtEntry; GDT_MAX_ENTRIES]>() - 1 与 ptr.base = entries.as_ptr(), 并已
    // 写完 `init_gdt_entries` 与 entries[5]/[6] 的 TSS 描述符对; AP 的 `lgdt` 由
    // `trampoline64` 在长模式下按 `ApStartupInfo.gdt_limit/base` 执行, 不经过本函数.
    // GDT 本体是 per-CPU 常驻
    // 存储 (per-CPU entry area 槽位), 生命周期覆盖内核运行, 且按固定高半区 VA 映射进
    // 全局根与每个用户根 ⇒ CPU 后续按 GDTR.base 取描述符不缺页.
    // options 只声明 nostack + preserves_flags, **不声明 nomem**: lgdt 真读那 10 字节.
    // 本指令只换 GDTR, 不重载 CS 等段寄存器 (AP 路径随后必须调 `reload_cs`).
    unsafe {
        core::arch::asm!(
            "lgdt [{0}]",
            in(reg) &raw const gdt_ptr,
            options(nostack, preserves_flags),
        );
    }
}

/// 执行 LTR 指令 (Load Task Register)
///
/// # Arguments
/// * `selector` - TSS 选择子 (如 0x28)
///
/// # Safety
/// 此函数加载新的 TSS 到任务寄存器, 会标记 TSS 为 busy。
#[inline]
unsafe fn tss_flush(selector: u16) {
    // SAFETY: ltr 是 Ring-0 指令, 把选择子装入 TR 并由 CPU 将对应 TSS 描述符置 busy.
    // 唯一实参 SELECTOR_TSS = 0x28 ⇒ 描述符索引 0x28 >> 3 = 5, 正是 BSP `gdt_init`
    // 在**本次 gdt_flush 之后**写入的 entries[5]/[6] 那对 64-bit TSS 描述符
    // (`tss_low` + `tss_high`): base = 本核 `gdt.tss` 地址, limit =
    // size_of::<TaskStateSegment>() - 1, 覆盖整个 TSS; 该 TSS 已 `zeroed` 并经
    // `init_stack_tops` 填好 RSP0 / IST 栈顶, 存储与 GDT 同属 per-CPU 常驻区.
    // AP 的 `ltr 0x28` 由 `trampoline64` 在 `lgdt` 之后执行, 描述符由
    // `prepare_ap_gdt_for_sipi` 预建.
    // 次序硬约束: 必须先 gdt_flush 再 tss_flush (TR 装载按当前 GDTR 解析描述符);
    // 每核只调一次 (BSP 由本函数, AP 由 trampoline), 装载后描述符即 busy, 不具幂等性.
    // TSS 此后被 CPU 在每次特权级切换时读 (RSP0 / IST), 故须保持映射并随任务更新
    // (运行期由 `gdt_set_kernel_rsp` 与 `cpu::arch::set_kernel_stack` 维护).
    // `in(reg) selector` 以 16 位寄存器形态传入 (`{0:x}`), 指令本身无内存操作数;
    // options 声明 nostack + preserves_flags, 不声明 nomem (ltr 经 GDTR 真读描述符).
    unsafe {
        core::arch::asm!(
            "ltr {0:x}",
            in(reg) selector,
            options(nostack, preserves_flags),
        );
    }
}

/// 将 CS 重载为内核代码段选择子 (0x08)
///
/// lgdt 仅更新 GDTR, 不重载 CS; CPU 会继续使用 CS 缓存的旧描述符, 直到
/// 下一次 CS 装载才按新 GDT 校验. AP 经 trampoline 进入长模式时 CS=0x18,
/// 该值在 trampoline GDT 中是 64-bit 代码段, 但在内核 per-CPU GDT 中
/// entry[3] (0x18) 是 `user_data` 数据段, 故装载内核 GDT 后必须重载 CS.
///
/// 实现: far return 重载 CS — 依次压入选择子与返回 RIP, `retfq` 先弹 RIP
/// 再弹 CS. 返回 RIP 用 `lea [rip + 2f]` 取运行时地址 (AP 经 trampoline
/// 运行时 RIP 位于低地址别名, 写死 link-time 地址会跳错).
///
/// # Safety
/// 调用方保证当前 GDTR 已加载, 且 `SELECTOR_KERNEL_CODE` 在其中是合法的
/// 64-bit 代码段; 本函数用 far return 改写 CS, 不改变栈深度.
unsafe fn reload_cs() {
    // SAFETY: 压入的 0x08 在当前 GDTR 中为合法 64-bit 代码段, 返回地址由
    // `lea [rip + 2f]` 取运行时地址并指向本汇编块内紧随其后的标签 `2`;
    // 栈上净效果为 push/push + retfq 弹两次, 深度不变.
    unsafe {
        core::arch::asm!(
            "push {sel}",
            "lea {tmp}, [rip + 2f]",
            "push {tmp}",
            "retfq",
            "2:",
            sel = in(reg) u64::from(SELECTOR_KERNEL_CODE),
            tmp = lateout(reg) _,
        );
    }
}

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_gdt_entry_null() {
        let null_desc = GdtEntry::null();
        // SAFETY: 读栈上本地 `GdtEntry` 的 8 字节 (`repr(C, packed)` 值类型, 总宽 8);
        // 指针来自本函数局部变量, 有效且起始对齐, `read_volatile` 只读.
        let bytes = unsafe { core::ptr::read_volatile(&null_desc as *const _ as *const u64) };
        assert_eq!(bytes, 0, "Null descriptor should be all zeros");
    }

    #[test]
    fn test_access_byte_constants() {
        assert_eq!(AccessByte::kernel_code().0, 0x9A);
        assert_eq!(AccessByte::kernel_data().0, 0x92);
        assert_eq!(AccessByte::user_code().0, 0xFA);
        assert_eq!(AccessByte::user_data().0, 0xF2);
        assert_eq!(AccessByte::tss().0, 0x89);
    }

    #[test]
    fn test_granularity_constants() {
        let code_gran = Granularity::code_64bit();
        assert!(code_gran.0 & Granularity::PAGE_GRANULARITY != 0);
        assert!(code_gran.0 & Granularity::LONG_MODE != 0);

        let data_gran = Granularity::data_32bit();
        assert!(data_gran.0 & Granularity::PAGE_GRANULARITY != 0);
        assert!(data_gran.0 & Granularity::SIZE_32BIT != 0);
    }

    #[test]
    fn test_selector_values() {
        assert_eq!(SELECTOR_NULL, 0x00);
        assert_eq!(SELECTOR_KERNEL_CODE, 0x08);
        assert_eq!(SELECTOR_KERNEL_DATA, 0x10);
        assert_eq!(SELECTOR_USER_DATA, 0x18);
        assert_eq!(SELECTOR_USER_CODE, 0x20);
        assert_eq!(SELECTOR_TSS, 0x28);
    }

    /// `SyscallPerCpu` 布局 = 汇编 `[gs:OFF]` 常量 + 快路径 `gs:[64]` 的共同来源.
    #[test]
    fn syscall_per_cpu_layout_matches_asm_offsets() {
        use core::mem::offset_of;
        assert_eq!(offset_of!(SyscallPerCpu, kernel_rsp), 0, "KERNEL_RSP_OFF");
        assert_eq!(offset_of!(SyscallPerCpu, kernel_pml4), 8, "KERNEL_PML4_OFF");
        assert_eq!(offset_of!(SyscallPerCpu, user_pml4), 16, "USER_PML4_OFF");
        assert_eq!(offset_of!(SyscallPerCpu, user_rsp), 24, "USER_RSP_OFF");
        assert_eq!(
            offset_of!(SyscallPerCpu, trampoline_top),
            32,
            "TRAMPOLINE_TOP_OFF"
        );
        assert_eq!(
            offset_of!(SyscallPerCpu, scratch_r12),
            40,
            "SCRATCH_R12_OFF"
        );
        assert_eq!(
            offset_of!(SyscallPerCpu, scratch_r14),
            48,
            "SCRATCH_R14_OFF"
        );
        assert_eq!(
            offset_of!(SyscallPerCpu, scratch_r15),
            56,
            "SCRATCH_R15_OFF"
        );
        assert_eq!(
            offset_of!(SyscallPerCpu, cpu_index),
            CPU_INDEX_OFFSET,
            "快路径 gs:[64] 位移"
        );
        assert_eq!(
            offset_of!(SyscallPerCpu, user_cr3),
            USER_CR3_OFFSET,
            "入口保存槽 gs:[72] 位移"
        );
    }

    /// host 侧无 GS 基址: 快路径必须自报不可用, 让调用方回落慢路径.
    #[test]
    fn cached_cpu_index_unavailable_without_gs_context() {
        assert_eq!(cached_cpu_index(), None, "host-test 下不得尝试读 gs:[64]");
    }
}
