//! `AArch64` 架构实现
//!
//! 子模块:
//! - context:   上下文切换 (`context_switch_asm`)
//! - mmu:       MMU/页表管理 (identity mapping, `TTBR0_EL1`)
//! - 寄存器值转换 (DAIF/SPSR/ELR) 多为 u64 ↔ usize 已知安全
//! - exception: 异常向量表 + handler (`VBAR_EL1`)
//! - gic:       `GICv3` 中断控制器初始化
//! - psci:      PSCI 电源管理 (关机/重启)
//! - `smp_init`:  SMP 次核 (AP) 启动 (BSP init + AP `ap_main`)
//! - timer:     ARM Generic Timer
//! - uart:      PL011 UART 驱动
//!
//! ## 实现状态
//! - [x] `impl CoreArch for Aarch64` — 基础核心能力
//! - [x] `impl InterruptArch for Aarch64` — DAIF + `GICv3` SGI 中断
//! - [x] `impl MmuArch for Aarch64` — TTBR0/1 + 上下文切换 + eret
//! - [x] `impl SystemArch for Aarch64` — PSCI + port IO 桩
//! - [x] `impl Arch for Aarch64` — 超 trait (空)
//! - [x] `freg` — FREG恢复 (SGI 7 替代 int 0x82)

pub mod context;
pub mod exception;
pub mod freg;
pub mod gic;
pub mod mmu;
pub mod psci;
pub mod smp_init;
pub mod timer;
pub mod uart;

use core::arch::asm;

/// `AArch64` CPU 架构实现 (Aarch64 结构体)
pub struct Aarch64;

use crate::privileged::arch::{Arch, CoreArch, InterruptArch, MmuArch, SystemArch};

/// 将 `MPIDR_EL1` 原始值打包为紧凑亲和 id (每级 8 bit, 合计 32 bit)。
///
/// 布局 `(Aff3<<24)|(Aff2<<16)|(Aff1<<8)|Aff0`, 忽略 `MT`(bit31) 与保留位。
/// 作为本核硬件 id 参与逻辑索引反查 (见 `smp::CPU_HW_IDS`), 并由 [`Aarch64`] 的
/// `InterruptArch::send_ipi` 还原为 `ICC_SGI1R_EL1` 的 Aff1/Aff2/Aff3 字段。
///
/// 取完整 4 级亲和 (而非仅 Aff0) 的原因: 稀疏/多簇拓扑下仅 Aff0 无法唯一标识
/// 一个核, 会与其它簇同 Aff0 的核碰撞。
#[inline]
pub(crate) fn affinity_pack(mpidr: u64) -> u32 {
    let aff0 = (mpidr & 0xFF) as u32;
    let aff1 = ((mpidr >> 8) & 0xFF) as u32;
    let aff2 = ((mpidr >> 16) & 0xFF) as u32;
    let aff3 = ((mpidr >> 32) & 0xFF) as u32;
    (aff3 << 24) | (aff2 << 16) | (aff1 << 8) | aff0
}

// ── CoreArch: 基础核心 ──────────────────────────────────────────────────

impl CoreArch for Aarch64 {
    /// 获取当前核硬件 id: `MPIDR_EL1` 的紧凑亲和编码 (见 `affinity_pack`)。
    #[inline]
    fn cpu_id() -> u32 {
        let mpidr: u64;
        // SAFETY: mrs mpidr_el1 是只读系统寄存器，无副作用。
        unsafe {
            asm!("mrs {}, mpidr_el1", out(reg) mpidr);
        }
        affinity_pack(mpidr)
    }

    /// 获取高精度时间戳 (`CNTPCT_EL0`)。
    #[inline]
    fn timestamp() -> u64 {
        let cnt: u64;
        // SAFETY: mrs cntpct_el0 是只读系统寄存器。
        unsafe {
            asm!("mrs {}, cntpct_el0", out(reg) cnt, options(nomem, nostack));
        }
        cnt
    }

    /// 序列化时间戳读取: `isb` 上下文同步屏障后读计数器。
    ///
    /// 用于精确时间测量 (TSC 频率校准等), 比 `timestamp()` 慢。
    #[inline]
    fn timestamp_serialized() -> u64 {
        let cnt: u64;
        // SAFETY: isb 是上下文同步屏障 (不声明 nomem, 阻止编译器重排),
        // mrs cntpct_el0 是只读系统寄存器; 序列保证读数不早于先前指令.
        unsafe {
            asm!(
                "isb",
                "mrs {}, cntpct_el0",
                out(reg) cnt,
                options(nostack, preserves_flags)
            );
        }
        cnt
    }

    /// CPU 暂停等待中断 (wfi)。
    #[inline]
    fn halt() {
        // SAFETY: wfi 是标准 CPU 暂停指令，无内存副作用。
        unsafe {
            asm!("wfi", options(nomem, nostack));
        }
    }

    /// 全内存屏障 (dsb sy)。
    #[inline]
    fn fence() {
        // SAFETY: dmb sy 是 aarch64 全系统内存屏障。
        unsafe {
            asm!("dmb sy", options(nomem, nostack));
        }
    }

    /// 写内存屏障 (dmb st)。
    #[inline]
    fn fence_w() {
        // SAFETY: dmb st 是 aarch64 写内存屏障。
        unsafe {
            asm!("dmb st", options(nomem, nostack));
        }
    }

    /// 读内存屏障 (dmb ld)。
    #[inline]
    fn fence_r() {
        // SAFETY: dmb ld 是 aarch64 读内存屏障。
        unsafe {
            asm!("dmb ld", options(nomem, nostack));
        }
    }
}

// ── InterruptArch: 中断 + IPI ────────────────────────────────────────

impl InterruptArch for Aarch64 {
    /// 禁用 IRQ (DAIF bit 1) 并返回 DAIF。
    #[inline]
    fn interrupt_disable() -> usize {
        let daif: u64;
        // SAFETY: mrs daif 读取 + msr daifset #2 禁用 IRQ；都使用立即数，
        // 无内存副作用。必须在关中断前返回原 DAIF。
        unsafe {
            asm!("mrs {}, daif", out(reg) daif);
            asm!("msr daifset, #2");
        }
        crate::privileged::glue::usize_from_u64(daif)
    }

    // === unsafe 依据单源 (本文件 DAIF 与 WFI 位点共用) ===
    //
    // 类别 I「DAIF 屏蔽位读写」: `mrs {}, daif` 把 PSTATE 屏蔽位读进一个通用寄存器
    // (`out(reg)`); `msr daifset/daifclr, #imm` 是**立即数**形态, 只改 PSTATE 的
    // D/A/I/F 四个屏蔽位. 两者都不访问内存、无指针解引用面, 故不存在别名或对齐
    // 风险; 未声明 `options(...)` 属保守 (编译器假定可能访存), 不构成 UB.
    // 立即数与寄存器位的对应是 `imm = (DAIF >> 6) & 0xF`: DAIF 寄存器 bit9=D /
    // bit8=A / bit7=I / bit6=F, 立即数 bit3=D / bit2=A / bit1=I / bit0=F ⇒
    // `#8`=Debug、`#4`=SError、`#2`=IRQ、`#1`=FIQ. 语义侧: 清 I 位即刻开放本核 IRQ
    // 投递, 调用点须保证向量表与 GIC 已就绪; `interrupt_restore` 必须逐位还原
    // `interrupt_disable` 保存的完整 DAIF, 只还原 I 位会丢掉 D/A/F 的屏蔽状态
    // (P3.C + F-14).
    //
    // 类别 W「WFI 兜底循环」: `wfi` 是 hint 指令, 只让本核进入低功耗等待, 不访问
    // 内存也不动栈 (故声明 `options(nomem, nostack)`); 它**可能被伪唤醒立即返回**,
    // 所以必须包在 `loop` 里. 两处都在 `shutdown` / `reboot` 的 PSCI SMC 之后作
    // 兜底: 固件未实现 SYSTEM_OFF/SYSTEM_RESET 时 SMC 会返回, 不能让控制流落回
    // 调用者 (两函数都是 `-> !`). 执行前提是 EL1 —— EL0 执行 WFI 在
    // SCTLR_EL1.NTWI=0 时会陷入 EL1, 而这两个入口只在内核关机/重启路径调用.

    /// 恢复完整 DAIF 屏蔽位 (D/A/I/F).
    ///
    /// P3.C + F-14: 历史版本仅恢复 IRQ (bit 7), 不恢复 D/A/F 位,
    /// 与 x86_64 RFLAGS 完整保存/恢复不对称. 本版本恢复 4 位完整 DAIF,
    /// 使用 4 次 `msr daifclr, #imm` / `msr daifset, #imm` 立即数指令组合
    /// (QEMU 上 `msr daif, Xt` 会挂起, 拆分避免该问题).
    ///
    /// DAIF 位布局 (msr daifclr/daifset 立即数):
    ///   bit 3 = D (Debug mask),  bit 2 = A (`SError` mask),
    ///   bit 1 = I (IRQ mask),    bit 0 = F (FIQ mask).
    #[inline]
    fn interrupt_restore(flags: usize) {
        // SAFETY: msr daifset/daifclr 是立即数指令, 无内存副作用.
        // flags 由 interrupt_disable 保存的完整 DAIF (低 8 位有效).
        let daif = flags as u64;
        // D (Debug) — bit 3 in immediate
        if (daif & (1 << 9)) == 0 {
            // SAFETY: 类别 I. 立即数 #8 = bit3=D, 清 DAIF.D 解除Debug 异常屏蔽; 判据取
            // saved DAIF 的 bit9 (D 位), 与立即数一一对应. 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifclr, #8");
            }
        } else {
            // SAFETY: 类别 I. 立即数 #8 = bit3=D, 置 DAIF.D 恢复Debug 异常屏蔽 (saved bit9
            // 非 0 ⇒ 原本屏蔽). 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifset, #8");
            }
        }
        // A (SError) — bit 2 in immediate
        if (daif & (1 << 8)) == 0 {
            // SAFETY: 类别 I. 立即数 #4 = bit2=A, 清 DAIF.A 解除SError屏蔽; 判据取
            // saved DAIF 的 bit8 (A 位), 与立即数一一对应. 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifclr, #4");
            }
        } else {
            // SAFETY: 类别 I. 立即数 #4 = bit2=A, 置 DAIF.A 恢复SError屏蔽 (saved bit8
            // 非 0 ⇒ 原本屏蔽). 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifset, #4");
            }
        }
        // I (IRQ) — bit 1 in immediate
        if (daif & (1 << 7)) == 0 {
            // SAFETY: 类别 I. 立即数 #2 = bit1=I, 清 DAIF.I 解除IRQ屏蔽; 判据取
            // saved DAIF 的 bit7 (I 位), 与立即数一一对应. 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifclr, #2");
            }
        } else {
            // SAFETY: 类别 I. 立即数 #2 = bit1=I, 置 DAIF.I 恢复IRQ屏蔽 (saved bit7
            // 非 0 ⇒ 原本屏蔽). 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifset, #2");
            }
        }
        // F (FIQ) — bit 0 in immediate
        if (daif & (1 << 6)) == 0 {
            // SAFETY: 类别 I. 立即数 #1 = bit0=F, 清 DAIF.F 解除FIQ屏蔽; 判据取
            // saved DAIF 的 bit6 (F 位), 与立即数一一对应. 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifclr, #1");
            }
        } else {
            // SAFETY: 类别 I. 立即数 #1 = bit0=F, 置 DAIF.F 恢复FIQ屏蔽 (saved bit6
            // 非 0 ⇒ 原本屏蔽). 只改 PSTATE, 无内存面.
            unsafe {
                asm!("msr daifset, #1");
            }
        }
    }

    /// 启用 IRQ (msr daifclr)。
    #[inline]
    fn interrupt_enable() {
        // SAFETY: msr daifclr #2 启用 IRQ (清除 I 屏蔽位)。
        unsafe {
            asm!("msr daifclr, #2");
        }
    }

    /// 检查 I (IRQ mask) bit。
    #[inline]
    fn is_interrupt_enabled() -> bool {
        let daif: u64;
        // SAFETY: mrs daif 是只读系统寄存器读取。
        unsafe {
            asm!("mrs {}, daif", out(reg) daif);
        }
        (daif & (1 << 7)) == 0
    }

    /// `GICv3` SGI 单播 (`ICC_SGI1R_EL1`)。
    ///
    /// `target_cpu` 是目标的紧凑亲和 id (见 `affinity_pack`); 本函数把 Aff1/2/3
    /// 填回 `ICC_SGI1R_EL1` 的 `[23:16]`/`[39:32]`/`[55:48]`, 并把 Aff0 编码为
    /// `TargetList` 的对应位 (`1 << Aff0`) —— 误置于 `[23:16]` (Aff1) 会寻址到不存在
    /// 的簇, SGI 永不投递。TargetList 仅覆盖簇内 Aff0 ∈ `[0,15]`, 故 Aff0 取低 4 位。
    fn send_ipi(target_cpu: u32, vector: u8) {
        // ICC_SGI1R_EL1 字段: Aff3[55:48], Aff2[39:32], INTID[27:24], Aff1[23:16],
        // TargetList[15:0]。
        let aff0 = target_cpu & 0xFF;
        let aff1 = (target_cpu >> 8) & 0xFF;
        let aff2 = (target_cpu >> 16) & 0xFF;
        let aff3 = (target_cpu >> 24) & 0xFF;
        let sgi: u64 = (u64::from(aff3) << 48)
            | (u64::from(aff2) << 32)
            | (u64::from(vector & 0xF) << 24)
            | (u64::from(aff1) << 16)
            | (1u64 << (aff0 & 0xF));
        // SAFETY: msr icc_sgi1r_el1 触发 GICv3 SGI；
        // 各字段已 mask 至 ICC_SGI1R_EL1 的合法位宽。
        unsafe {
            asm!("msr icc_sgi1r_el1, {}", in(reg) sgi);
        }
    }

    /// `GICv3` SGI 广播 (IRM=1)。
    fn broadcast_ipi(vector: u8) {
        let sgi: u64 = (1u64 << 40) | u64::from(vector & 0xF) << 24;
        // SAFETY: msr icc_sgi1r_el1 广播 SGI；IRM bit 40 设置为 1 触发广播。
        unsafe {
            asm!("msr icc_sgi1r_el1, {}", in(reg) sgi);
        }
    }

    fn interrupt_early_init() {
        // GICv3 + VBAR_EL1 已由 entry.rs / bootloader 配置
    }

    fn interrupt_late_init() {
        // GICv3 + 异常向量 + 定时器已由 entry.rs 配置; 次核上线见
        // `secondary_cpu_bringup` (与 x86_64 同一次序约束).
        crate::privileged::smp::init();
    }

    /// PSCI `CPU_ON` 拉起次级核; AP 在 `ap_main` 内自装配本核 Generic Timer.
    fn secondary_cpu_bringup() {
        smp_init::init();
    }
}

// ── MmuArch: MMU + 上下文 + 用户态 ───────────────────────────────────

impl MmuArch for Aarch64 {
    /// TLBI VA 单页刷新。
    #[inline]
    fn tlb_flush_page(vaddr: usize) {
        // SAFETY: 标准 TLB 单页失效序列；
        // vaddr 是有效内核虚拟地址 (>> 12 取页号)。
        unsafe {
            asm!("dsb ishst", options(nomem, nostack));
            asm!("tlbi vaae1, {}", in(reg) (vaddr as u64 >> 12));
            asm!("dsb ish", options(nomem, nostack));
            asm!("isb", options(nomem, nostack));
        }
    }

    /// TLBI VMALL 全刷新。
    #[inline]
    fn tlb_flush_all() {
        // SAFETY: 标准 TLB 全失效序列 (VMALL E1)。
        unsafe {
            asm!("dsb ishst", options(nomem, nostack));
            asm!("tlbi vmalle1", options(nomem, nostack));
            asm!("dsb ish", options(nomem, nostack));
            asm!("isb", options(nomem, nostack));
        }
    }

    /// 读取 `TTBR0_EL1`。
    #[inline]
    fn read_page_table_base() -> u64 {
        mmu::read_ttbr0()
    }

    /// 写入 `TTBR0_EL1` + ISB。
    #[inline]
    fn write_page_table_base(paddr: u64) {
        // SAFETY: msr ttbr0_el1 写入新页表基址 + isb 同步流水线。
        unsafe {
            asm!("msr ttbr0_el1, {}", in(reg) paddr);
            asm!("isb", options(nomem, nostack));
        }
    }

    /// 读取 `FAR_EL1`。
    #[inline]
    fn read_fault_address() -> usize {
        crate::privileged::glue::usize_from_u64(mmu::read_far())
    }

    /// 写入 EL0 的 TLS 基址 (`TPIDR_EL0`) + ISB。
    ///
    /// `TPIDR_EL1` 已被 KPTI 每核槽占用, `TPIDRRO_EL0` 仅在异常入口瞬用,
    /// `TPIDR_EL0` 是留给用户态 TLS 的寄存器。
    #[inline]
    fn set_user_tls_base(base: u64) {
        // SAFETY: 内核态写 TPIDR_EL0 (用户态 TLS 基址) + isb 同步流水线;
        // 仅影响当前 CPU, 用户态在 eret 后才能观察到.
        unsafe {
            asm!("msr tpidr_el0, {}", in(reg) base);
            asm!("isb", options(nomem, nostack));
        }
    }

    /// 读取 EL0 的 TLS 基址 (`TPIDR_EL0`)。
    #[inline]
    fn read_user_tls_base() -> u64 {
        let base: u64;
        // SAFETY: 只读 EL1 可访问的 TPIDR_EL0, 不写内存, 不影响流水线.
        unsafe {
            asm!("mrs {}, tpidr_el0", out(reg) base, options(nomem, nostack));
        }
        base
    }

    /// `AArch64` 上下文切换 (x19-x30 + SP + TTBR0 + SPSR + ELR)。
    ///
    /// `TPIDR_EL0` 不参与切换汇编保存/恢复, 且切换路径不读写该寄存器,
    /// 故在切换前直接写入即将上核任务的 TLS 基址即可。
    ///
    /// # Safety
    /// `from` 和 `to` 必须指向有效的 `ProcessContext` 内存。
    unsafe fn context_switch(from: *mut u8, to: *const u8, user_tls_base: u64) {
        <Self as MmuArch>::set_user_tls_base(user_tls_base);
        // SAFETY: context::switch 是底层上下文切换函数；
        // from/to 由调度器提供保证指向有效 Process。
        unsafe {
            context::switch(from, to);
        }
    }

    /// 进入 EL0 (KPTI 全切换模型).
    ///
    /// 除装载用户态入口寄存器外, 还必须完成三件事:
    /// 1. 激活用户页表根的 ASID 并记录完整 `TTBR0`（根 PA | ASID）到**本核**
    ///    KPTI 槽（异常出口据此切回；root ASID 同时登记为本核活跃根）;
    /// 2. 设置 `SP_EL1 = kstack` —— EL0→EL1 异常入口在切换 `TTBR0` **之前**
    ///    就把 280 字节异常帧压入内核栈, 故内核栈顶页必须提前就位;
    /// 3. 跳转到 `.vectors` 内的高半区 trampoline 完成 `TTBR0/TTBR1` 切换后 eret
    ///    (切换必须在高半区执行, 否则切 `TTBR0` 后低半区代码立即 Prefetch Abort).
    ///
    /// `user_tls_base` 在 eret 前写入 `TPIDR_EL0` (0 表示未设置).
    fn enter_user(
        entry: usize,
        stack: usize,
        arg: usize,
        user_cr3: u64,
        kstack: u64,
        user_tls_base: u64,
    ) -> ! {
        <Self as MmuArch>::set_user_tls_base(user_tls_base);
        // SPSR_EL1: EL0t (M[3:0]=0000), D/A/F 屏蔽但 **I 位清零**.
        // 清 I ⇒ EL0 可接收 IRQ (定时器 PPI / 跨核 SGI), 使 aarch64 用户态
        // 可被抢占, 与 x86_64 用户态 `RFLAGS.IF=1` 对齐 (见 arch/x86_64/mod.rs
        // iretq 帧 `push 0x202`); 对照 ISSUE-RT-005 (EL0 中断此前运行期不可达).
        // 0x340 = (0b1101 << 6) | 0b0000 (D=1,A=1,I=0,F=1).
        let spsr: u64 = 0x340;

        // 内核 MMIO 统一走 TTBR1 高别名 (KPTI 方案 S3: EL1 视图刻意不含 Device 段).
        // 进入 EL0 后 TTBR0 即为用户视图, 内核态 (EL1) 若仍按低半区地址 0x0900_0000
        // 访问 PL011 会触发 L2 翻译故障; 故在用户态初始化前把 PL011_BASE 切到高别名 —
        // EL1 入口汇编已把 TTBR1 切回完整内核表, 其 L1_IDMAP[0] → L2_DEVICE 覆盖 0-1 GiB.
        uart::switch_to_high_half();

        // TM-2: 激活本核用户根（分配/复用 ASID，并在代际 rollover 后必要时
        // 重新分配），把完整 TTBR0（页表 PA | ASID）记录到本核 KPTI 槽:
        // 异常出口 (el0_return) 与 trampoline 均从该槽读取.
        let user_ttbr0 = crate::privileged::mm::asid_aarch64::activate_current_cpu(user_cr3)
            .expect("[ASID] enter_user 激活用户根失败");
        crate::privileged::mm::kpti::kpti_set_user_ttbr0(user_ttbr0);
        // 本路径无 `ProcessContext` 快照可装载用户 x9-x11 (trampoline 的切表
        // scratch); 置 0 避免残留上一个进程写进本核槽的用户寄存器值.
        crate::privileged::mm::kpti::kpti_stage_enter_regs(0, 0, 0);
        let tramp = exception::kpti_enter_user_trampoline_high();

        // SAFETY: 进入 EL0 的最后一步:
        // - sp_el0/elr_el1/spsr_el1 均为 EL1 可写系统寄存器, 取值由本 fn 的 `# Safety` 段约束合法;
        // - 内核栈经 "SPSel=1 + mov sp" 写入 SP_EL1 (见下);
        // - x0 承载用户态首个参数; `br` 目标为 .vectors 内 trampoline 的高半区别名,
        //   该地址在切换前 (完整内核 TTBR1) 与切换后 (tramp 表) 均可取指;
        // - trampoline 完成切换后 eret 到 EL0, 不会返回.
        // options(noreturn): 本函数不会返回.
        unsafe {
            asm!(
                "msr sp_el0, {sp}",
                "msr elr_el1, {entry}",
                "msr spsr_el1, {spsr}",
                // SP_EL1 不用 `msr sp_el1` 写: 该编码 (S3_4_C4_C1_0) 在 EL1 为
                // UNDEFINED (EL2 已实现时的既有行为, QEMU `max`/`cortex-a72` 实测
                // 均报 Undefined Instruction). 架构等价写法是先置 PSTATE.SP=1,
                // 此时 `mov sp` 即写入 SP_EL1. 该 `mov sp` 会切换当前栈, 故必须
                // 位于本 asm 块最后一条 (其后只剩纯寄存器操作的 `br`).
                "msr spsel, #1",
                "mov sp, {kstack}",
                "br  {tramp}",
                sp = in(reg) stack as u64,
                entry = in(reg) entry as u64,
                spsr = in(reg) spsr,
                kstack = in(reg) kstack,
                in("x0") arg as u64,
                tramp = in(reg) tramp,
                options(noreturn),
            );
        }
    }

    /// 返回 EL0 (eret)。
    fn return_to_user() {
        // TTBR1_EL1 保持 mmu::init 设置不动. KPTI 激活后由异常出口
        // 汇编 (handle_el0_sync/handle_el0_irq 的 eret 前) 负责切换.
        // SAFETY: eret 是 aarch64 标准异常返回指令；
        // options(noreturn) 标识函数不会返回。
        unsafe {
            asm!("eret", options(noreturn));
        }
    }
}

// ── SystemArch: 端口 IO + 电源管理 ───────────────────────────────────

impl SystemArch for Aarch64 {
    fn outb(_port: u16, _value: u8) {}
    fn inb(_port: u16) -> u8 {
        0xFF
    }
    fn outl(_port: u16, _value: u32) {}
    fn inl(_port: u16) -> u32 {
        0xFFFF_FFFF
    }

    /// PSCI `SYSTEM_OFF` (SMC)。
    fn shutdown() -> ! {
        // SAFETY: smc #0 是 aarch64 安全监控调用；PSCI SYSTEM_OFF
        // 不会返回；loop + wfi 兜底防止固件未实现时的意外返回。
        unsafe {
            let func: u64 = 0x8400_0008;
            asm!("smc #0", in("x0") func, options(nostack));
        }
        loop {
            // SAFETY: 类别 W. 固件未实现 PSCI SYSTEM_OFF 时上方 SMC 会返回 (故那个
            // 块不声明 noreturn), 本循环兜住控制流不外泄 —— `shutdown` 是 `-> !`.
            // wfi 可能被伪唤醒立即返回, 故必须循环; 只声明 nomem/nostack 因为它不
            // 访存不动栈. 本路径在 EL1 执行, 不触 EL0 的 WFI 陷入.
            unsafe {
                asm!("wfi", options(nomem, nostack));
            }
        }
    }

    /// PSCI `SYSTEM_RESET` (SMC)。
    fn reboot() -> ! {
        // SAFETY: smc #0 + PSCI SYSTEM_RESET；不会返回。
        unsafe {
            let func: u64 = 0x8400_0009;
            asm!("smc #0", in("x0") func, options(nostack));
        }
        loop {
            // SAFETY: 类别 W. 同 `shutdown` 的兜底口径: PSCI SYSTEM_RESET 未实现时
            // SMC 返回, 本循环保证 `reboot` (`-> !`) 不把控制流交回调用者. wfi 可
            // 伪唤醒立即返回故必须循环; nomem/nostack 与它不访存不动栈一致.
            // 本路径在 EL1 执行.
            unsafe {
                asm!("wfi", options(nomem, nostack));
            }
        }
    }
}

// ── Arch: 超 trait (空 body) ─────────────────────────────────────────

impl Arch for Aarch64 {}
