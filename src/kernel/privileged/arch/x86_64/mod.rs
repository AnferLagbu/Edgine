//! x86-64 架构特定实现
//!
//! 包含 GDT, TSS, APIC, IOAPIC 等x86-64特有逻辑。
//!
//! ## 实现状态
//! - [x] `impl CoreArch for X8664` — 基础核心能力
//! - [x] `impl InterruptArch for X8664` — 中断 + IPI
//! - [x] `impl MmuArch for X8664` — MMU + 上下文 + 用户态
//! - [x] `impl SystemArch for X8664` — 端口IO + 电源管理
//! - [x] `impl Arch for X8664` — 超 trait (空)

// ============================================================================
// 保留现有模块 (不动任何实现代码)
// ============================================================================

pub mod acpi;
pub mod apic;
pub mod gdt;
pub mod ioapic;
pub mod smp_init;
pub mod tss;

// ============================================================================
// X8664 架构类型
// ============================================================================

/// `x86_64` 架构标记类型。
///
/// 零大小类型，通过子 trait 提供所有 `x86_64` 硬件操作。
pub struct X8664;

// ============================================================================
// 子 trait 实现 — 拆分自原 Arch trait (Phase 8 refactor)
// 每个 trait 互不依赖，可独立单元测试。
// ============================================================================

use crate::privileged::arch::{Arch, CoreArch, InterruptArch, MmuArch, SystemArch};

// ── CoreArch: 基础核心 ──────────────────────────────────────────────────

impl CoreArch for X8664 {
    /// 获取当前 CPU ID (Local APIC ID)。
    #[inline]
    fn cpu_id() -> u32 {
        // E-04 (2026-09-06): 测试运行器双端适配 — host-test 下无 APIC MMIO,
        // apic::get_id() 读 0xFEE00000 物理地址 → SIGSEGV (host 无映射, 非 panic,
        // catch_unwind 无法捕获). 桩化为 0 (单核语义, 与 B08-14 中断桩化同模式).
        // 仅 host-test feature 生效, kernel_test 行为不变.
        #[cfg(feature = "host-test")]
        {
            0
        }
        #[cfg(not(feature = "host-test"))]
        {
            use crate::privileged::arch::x86_64::apic;
            let id = apic::get_id();
            if id != 0 {
                return id;
            }
            let (_, ebx, _, _) = crate::privileged::cpu::cpuid::cpuid(1, 0);
            ebx >> 24
        }
    }

    /// 获取当前 CPU 逻辑索引的 GS 缓存 (热路径单条 `gs:[64]` 读)。
    #[inline]
    fn cached_cpu_index() -> Option<u32> {
        crate::privileged::arch::x86_64::gdt::cached_cpu_index()
    }

    /// 获取高精度时间戳 (rdtsc)。
    #[inline]
    fn timestamp() -> u64 {
        let lo: u32;
        let hi: u32;
        // SAFETY: rdtsc 不是序列化指令 (不等待先前指令完成), 仅写 EAX/EDX;
        // 声明 nostack/nomem/preserves_flags 防止编译器在指令间重排或溢出状态.
        // 需要"先序完成"语义的精确测量请用 `timestamp_serialized()`.
        unsafe {
            core::arch::asm!(
                "rdtsc",
                out("eax") lo,
                out("edx") hi,
                options(nostack, nomem, preserves_flags)
            );
        }
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// 序列化时间戳读取: `lfence` 确保先前指令全部完成后 `rdtsc` 才执行。
    ///
    /// 用于精确时间测量 (TSC 频率校准等), 比 `timestamp()` 慢。
    #[inline]
    fn timestamp_serialized() -> u64 {
        let lo: u32;
        let hi: u32;
        // SAFETY: lfence 排序先前 load/store (不声明 nomem, 作为编译器内存屏障),
        // rdtsc 写 EAX/EDX; 序列保证读数不早于先前指令. 参照 Linux rdtsc_ordered.
        unsafe {
            core::arch::asm!(
                "lfence",
                "rdtsc",
                out("eax") lo,
                out("edx") hi,
                options(nostack, preserves_flags)
            );
        }
        (u64::from(hi) << 32) | u64::from(lo)
    }

    /// CPU 暂停等待中断 (hlt)。
    #[inline]
    fn halt() {
        // SAFETY: hlt 暂停 CPU 至下一次中断; 不触及 Rust 可见的内存或寄存器.
        // nomem/nostack 标注正确.
        unsafe {
            core::arch::asm!("hlt", options(nomem, nostack));
        }
    }

    /// 全内存屏障 (mfence)。
    #[inline]
    fn fence() {
        // SAFETY: mfence 排序所有 load/store; 未声明寄存器 clobber, preserves_flags 正确.
        unsafe {
            core::arch::asm!("mfence", options(nostack, preserves_flags));
        }
    }

    /// 写内存屏障 (sfence)。
    #[inline]
    fn fence_w() {
        // SAFETY: sfence orders stores; no memory reads, no stack use.
        unsafe {
            core::arch::asm!("sfence", options(nostack, preserves_flags));
        }
    }

    /// 读内存屏障 (lfence)。
    #[inline]
    fn fence_r() {
        // SAFETY: lfence orders loads; correct memory model freg.
        unsafe {
            core::arch::asm!("lfence", options(nostack, preserves_flags));
        }
    }
}

// ── InterruptArch: 中断 + IPI ────────────────────────────────────────

impl InterruptArch for X8664 {
    /// 禁用中断并返回 RFLAGS (含 IF 位)。
    #[inline]
    fn interrupt_disable() -> usize {
        // E-04 (2026-09-06): 测试运行器双端适配 — host-test 下 cli 为特权指令,
        // 用户态执行 → SIGSEGV. 桩化返回 0 (与 B08-14 sync::disable_interrupts 桩一致).
        // 仅 host-test feature 生效, kernel_test 行为不变.
        #[cfg(feature = "host-test")]
        {
            0
        }
        #[cfg(not(feature = "host-test"))]
        {
            let flags: u64;
            // SAFETY: pushfq 压入 RFLAGS, pop 弹出到通用寄存器, 然后 cli 关中断.
            // nomem/nostack/preserves_flags 全部由该指令序列满足.
            unsafe {
                core::arch::asm!(
                    "pushfq",
                    "pop {}",
                    "cli",
                    out(reg) flags,
                    options(nomem, nostack, preserves_flags)
                );
            }
            crate::privileged::glue::usize_from_u64(flags)
        }
    }

    /// 恢复中断状态，仅当 flags 中 IF 位为 1 时才启用。
    #[inline]
    fn interrupt_restore(flags: usize) {
        // E-04 (2026-09-06): 测试运行器双端适配 — host-test 下 sti 为特权指令,
        // 用户态执行 → SIGSEGV. 桩化 no-op (与 B08-14 sync::restore_interrupts 桩一致).
        // 仅 host-test feature 生效, kernel_test 行为不变.
        #[cfg(feature = "host-test")]
        {
            let _ = flags;
        }
        #[cfg(not(feature = "host-test"))]
        {
            if (flags as u64) & (1 << 9) != 0 {
                // SAFETY: sti 启用中断; nomem/nostack 成立, 对内存无可观察副作用.
                unsafe {
                    core::arch::asm!("sti", options(nomem, nostack));
                }
            }
        }
    }

    /// 启用中断 (sti)。
    #[inline]
    fn interrupt_enable() {
        // E-04 (2026-09-06): 测试运行器双端适配 — host-test 下 sti 为特权指令,
        // 用户态执行 → SIGSEGV (如 do_softirq 内 arch!(interrupt_enable())).
        // 桩化 no-op. 仅 host-test feature 生效, kernel_test 行为不变.
        #[cfg(feature = "host-test")]
        {
            // 桩化 no-op (空块即返回值 ())
        }
        #[cfg(not(feature = "host-test"))]
        {
            // SAFETY: sti enables interrupts; no memory access, no stack use.
            unsafe {
                core::arch::asm!("sti", options(nomem, nostack));
            }
        }
    }

    /// 检查 IF 位 (RFLAGS bit 9)。
    #[inline]
    fn is_interrupt_enabled() -> bool {
        let flags: u64;
        // SAFETY: pushfq/pop 序列仅将 RFLAGS 读入寄存器; 对调用方 flags 保持不变.
        // 不触及内存或栈.
        unsafe {
            core::arch::asm!(
                "pushfq",
                "pop {}",
                out(reg) flags,
                options(nomem, nostack, preserves_flags)
            );
        }
        (flags & (1 << 9)) != 0
    }

    /// 向目标 CPU 发送 IPI (通过 Local APIC)。
    #[inline]
    fn send_ipi(target_cpu: u32, vector: u8) {
        use crate::privileged::arch::x86_64::apic;
        apic::send_ipi(crate::privileged::glue::low_u8_from_u32(target_cpu), vector);
    }

    /// 广播 IPI 到所有 CPU (不含自身)。
    #[inline]
    fn broadcast_ipi(vector: u8) {
        use crate::privileged::arch::x86_64::apic;
        apic::broadcast_ipi(vector);
    }

    fn interrupt_early_init() {
        crate::privileged::idt::idt_init();
    }

    fn interrupt_late_init() {
        // cpu_init 必须在 gdt_init 之前调用:
        // kpti_init 依赖 has_invpcid() → get_cpu_info() → cpu_init
        crate::privileged::cpu::cpu_init();

        if crate::privileged::arch::x86_64::gdt::gdt_init() < 0 {
            crate::klog_err!(
                Boot,
                "GDT/TSS init failed; interrupt setup continues at risk"
            );
        }

        // 配置 SYSCALL/SYSRET 指令
        // 设置 EFER.SCE, STAR, LSTAR (高半部分地址), SFMASK
        #[cfg(target_arch = "x86_64")]
        {
            const IA32_EFER: u32 = 0xC000_0080;
            const IA32_STAR: u32 = 0xC000_0081;
            const IA32_LSTAR: u32 = 0xC000_0082;
            const IA32_SFMASK: u32 = 0xC000_0084;
            const EFER_SCE: u64 = 1 << 0;

            // SAFETY: MSR 写入在 boot 阶段单线程执行
            unsafe {
                // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
                unsafe extern "C" {
                    fn syscall_entry();
                }
                let efer = crate::privileged::cpu::msr::read_msr(IA32_EFER);
                crate::privileged::cpu::msr::write_msr(IA32_EFER, efer | EFER_SCE);

                // STAR: [63:48] = SYSRET CS base (0x10), [47:32] = SYSCALL CS base (0x08)
                let star = (0x10u64 << 48) | (0x08u64 << 32);
                crate::privileged::cpu::msr::write_msr(IA32_STAR, star);

                // LSTAR: syscall 入口点 (高半部分地址, KPTI 用户页表只映射高半区)
                // D-2 前置: 内核映像高半区化后函数指针**即**高半区 VMA
                // (_kernel_base + 物理装载地址), RIP-relative/GOT 数据引用天然落在
                // 同布局 VMA 上 (旧 TRACK-INIT-RING3-DATA-GOT 的"LMA 低址 + 补
                // KERNEL_BASE"形态只在低 VMA 链接布局下成立, 该布局已退役).
                let entry_lma = syscall_entry as *const () as u64;
                let entry_hi = entry_lma;
                crate::klog_boot_info!(
                    "[SYSCALL] syscall_entry LMA={:#X}, LSTAR VMA={:#X}",
                    entry_lma,
                    entry_hi
                );
                crate::privileged::cpu::msr::write_msr(IA32_LSTAR, entry_hi);

                // SFMASK: 进入内核时清 TF|DF|IF|IOPL|AC|NT (Linux 同值 0x47700).
                // 只清 IF 会让 DF/TF/AC/NT 从用户态漏进内核 (DF 漏入即静默抖动根因).
                crate::privileged::cpu::msr::write_msr(
                    IA32_SFMASK,
                    crate::privileged::cpu::msr::SFMASK_CLEAR,
                );
            }
        }

        crate::privileged::idt::idt_init();

        // K-1e: IDT 已切到高半区、boot 栈已在 boot.asm 切到高半区别名、
        // 低半区不再有任何执行面。此处清零全局根低半区内核镜像恒等，只保留
        // AP SIPI trampoline 的 0x8000 页（实模式按物理地址取指，无法改别名）。
        // K-1f 补: 随后把 K-1e 已解除引用的 pd_low2..pd_low4 三页物理清零
        // （此时尚无 AP 上线；pml4/pdpt_low/pd_low/pd_high* 仍是 runtime 根，不能清）。
        // 失败即 fail-closed：继续带低恒等运行会掩盖后续低半区残留访问。
        #[cfg(target_arch = "x86_64")]
        {
            let retired = crate::privileged::mm::retire_boot_identity_low_half();
            assert!(
                retired,
                "[K-1e] retire_boot_identity_low_half failed: global root low half not in boot-identity layout"
            );
            crate::klog_boot_info!(
                "[MM] boot identity low half retired: only 0x8000 AP trampoline page remains; orphaned pd_low2..pd_low4 zeroed"
            );
        }

        crate::privileged::arch::x86_64::apic::apic_init();
        crate::privileged::smp::init();
        // 次级核上线不在此处: 见 `secondary_cpu_bringup` —— LAPIC 是每核私有寄存器,
        // AP 上线后第一件事是自装配本核 tick, 而全局 tick 源参数必须先于该时刻发布.
    }

    /// 上线次级核 (MADT 解析 + INIT-SIPI-SIPI); 由启动编排排在全局 tick 源参数
    /// 发布 (`clockevent::setup`) 之后、调度器之前调用.
    fn secondary_cpu_bringup() {
        crate::privileged::arch::x86_64::smp_init::init();
        // NMI 硬锁看门狗: 必须在 ioapic::init_from_acpi() (smp_init 内) 之后武装.
        let _ = crate::privileged::timer::hardlockup::arm();
    }
}

// ── MmuArch: MMU + 上下文 + 用户态 ───────────────────────────────────

impl MmuArch for X8664 {
    /// 刷新单个虚拟地址的 TLB (invlpg)。
    #[inline]
    fn tlb_flush_page(vaddr: usize) {
        // SAFETY: invlpg takes the virtual address in a register and
        // invalidates the TLB entry; the address is a kernel VA.
        unsafe {
            core::arch::asm!(
                "invlpg [{}]",
                in(reg) vaddr,
                options(nostack, preserves_flags)
            );
        }
    }

    /// 刷新全部 TLB (重载 CR3)。
    #[inline]
    fn tlb_flush_all() {
        // SAFETY: 读再写 CR3 触发完整 TLB 刷新; 中间寄存器使用是 GPR 与 CR3 间的直接搬运.
        unsafe {
            core::arch::asm!(
                "mov rax, cr3",
                "mov cr3, rax",
                out("rax") _,
                options(nostack, preserves_flags)
            );
        }
    }

    /// 刷新 `[start, end)` 范围内所有 4KiB 页的 TLB 条目。
    ///
    /// PCIDE 开启时 `invlpg` 只覆盖当前 PCID；entry area 页同时出现在内核根与
    /// 各用户根（不同 PCID），必须用 `INVPCID` type 1 按地址全 PCID 失效。
    #[inline]
    fn tlb_flush_range(start: u64, end: u64) {
        let mut va = start & !0xFFF;
        let end = end.saturating_add(0xFFF) & !0xFFF;
        let all_pcid = crate::privileged::mm::kpti::pcid_is_enabled()
            && crate::privileged::mm::kpti::has_invpcid();
        while va < end {
            if all_pcid {
                // SAFETY: PCIDE 已开启蕴含 CPU 支持 INVPCID; va 为页对齐内核 VA.
                unsafe {
                    crate::privileged::mm::kpti::invpcid_flush_single_all_pcid(va);
                }
            } else {
                // 内核仅支持 64 位目标; 32 位下 u64 VA 不可表示, 直接停止而非 panic.
                let Ok(vaddr) = usize::try_from(va) else {
                    break;
                };
                <Self as crate::privileged::arch::MmuArch>::tlb_flush_page(vaddr);
            }
            va += 0x1000;
        }
    }

    /// 读取当前页表基地址 (mov rax, cr3)。
    #[inline]
    fn read_page_table_base() -> u64 {
        let cr3: u64;
        // SAFETY: `mov {}, cr3` 只把控制寄存器 CR3 读入通用寄存器 (`out(reg)`);
        // `nostack`/`preserves_flags` 与该指令不改栈、不改标志的语义一致.
        unsafe {
            core::arch::asm!(
                "mov {}, cr3",
                out(reg) cr3,
                options(nostack, preserves_flags)
            );
        }
        cr3
    }

    /// 切换页表 (mov to cr3)。
    #[inline]
    fn write_page_table_base(paddr: u64) {
        // SAFETY: `mov cr3, paddr` 切换当前核页表根; 唯一操作数是 `in(reg)`. 调用方
        // 须保证 paddr 为物理 PML4 地址 (低 12 位按 PCID 语义编码), 且新页表已映射
        // 后续取指/栈 —— 该时序义务由调用点承担, 本处只发单条指令.
        unsafe {
            core::arch::asm!(
                "mov cr3, {}",
                in(reg) paddr,
                options(nostack, preserves_flags)
            );
        }
    }

    /// 读取页故障地址 (mov rax, cr2)。
    #[inline]
    fn read_fault_address() -> usize {
        let cr2: u64;
        // SAFETY: `mov {}, cr2` 只把页故障线性地址寄存器读入通用寄存器 (`out(reg)`);
        // `nostack`/`preserves_flags` 与该指令语义一致.
        unsafe {
            core::arch::asm!(
                "mov {}, cr2",
                out(reg) cr2,
                options(nostack, preserves_flags)
            );
        }
        crate::privileged::glue::usize_from_u64(cr2)
    }

    /// 读取当前 CPU 的用户态 FS 段基址 (`IA32_FS_BASE`)。
    #[inline]
    fn read_user_tls_base() -> u64 {
        #[cfg(feature = "host-test")]
        {
            0
        }
        #[cfg(not(feature = "host-test"))]
        {
            const IA32_FS_BASE: u32 = 0xC000_0100;
            let low: u32;
            let high: u32;
            // SAFETY: 内核态 (CPL=0) 读 IA32_FS_BASE MSR; 仅读, 不改状态.
            unsafe {
                core::arch::asm!(
                    "rdmsr",
                    in("ecx") IA32_FS_BASE,
                    out("eax") low,
                    out("edx") high,
                    options(nomem, nostack)
                );
            }
            u64::from(low) | (u64::from(high) << 32)
        }
    }

    /// 写入当前 CPU 的用户态 FS 段基址 (`IA32_FS_BASE`)。
    #[inline]
    fn set_user_tls_base(base: u64) {
        // host-test 无硬件 MSR 语义, 与 context_switch 的桩化同模式.
        #[cfg(feature = "host-test")]
        {
            let _ = base;
        }
        #[cfg(not(feature = "host-test"))]
        {
            /// `IA32_FS_BASE` MSR 地址 (用户态 FS 段基址).
            const IA32_FS_BASE: u32 = 0xC000_0100;
            // SAFETY: 内核态 (CPL=0) 写 IA32_FS_BASE; 仅影响当前 CPU 用户态 FS 基址,
            // 内核自身不使用 FS.
            unsafe {
                crate::privileged::cpu::msr::write_msr(IA32_FS_BASE, base);
            }
        }
    }

    /// 进程上下文切换 (`process_switch_asm`)。
    ///
    /// `user_tls_base` 由汇编在装载 `fs` 段选择子**之后**写入 `IA32_FS_BASE` ——
    /// `mov fs, sel` 会把基址重置为描述符基址 (0), 故只能在段装载后写。
    ///
    /// # Safety
    /// `from` 和 `to` 必须指向有效的 `ProcessContext` 内存。
    #[inline]
    unsafe fn context_switch(from: *mut u8, to: *const u8, user_tls_base: u64) {
        // E-04 (2026-09-06): 测试运行器双端适配 — host-test (std) 下无裸机上下文切换.
        // process_switch_asm 由 proc/switch.asm 在裸机构建时汇编链接, host 无此符号,
        // 直接 extern 调用会链接报 undefined symbol. 桩化为 no-op (host 无硬件切换语义,
        // 与 B08-14 IrqSpinLock 中断桩化同模式). 仅 host-test feature 生效, kernel_test 不变.
        #[cfg(feature = "host-test")]
        {
            let _ = (from, to, user_tls_base);
        }
        #[cfg(not(feature = "host-test"))]
        {
            // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
            unsafe extern "C" {
                fn process_switch_asm(prev: *mut u8, next: *const u8, user_tls_base: u64);
            }
            // SAFETY: `process_switch_asm` 是 C ABI 汇编上下文切换入口, 三参含义见
            // 上方 `# Safety` 段; `from`/`to` 由调度器保证指向互不重叠的有效上下文块,
            // 本块只转交指针, 不自行解引用.
            unsafe {
                process_switch_asm(from, to, user_tls_base);
            }
        }
    }

    /// 进入用户态 (iretq)。
    ///
    /// 通过 `global_asm!` 在汇编层面定义，确保在 `.kpti_trampoline` section。
    /// 切换到用户页表后，CPU 需要继续执行当前指令（构建 iretq 帧并执行 iretq），
    /// 如果不在 trampoline 区域，用户页表中该地址没有 USER 位，会导致 #PF。
    ///
    /// 调用约定 (System V AMD64 ABI):
    /// - rdi = entry (用户态 RIP)
    /// - rsi = stack (用户态 RSP)
    /// - rdx = arg (用户态参数，当前未使用)
    /// - rcx = `user_cr3` (用户页表物理地址)
    /// - r8 = kstack (内核栈高半区地址)
    /// - r9 = `user_tls_base` (用户态 FS 段基址)
    #[inline(never)]
    fn enter_user(
        entry: usize,
        stack: usize,
        arg: usize,
        user_cr3: u64,
        kstack: u64,
        user_tls_base: u64,
    ) -> ! {
        // SAFETY: 调用方须保证: `entry` 落在用户页表已映射的可执行页内, `stack` 为
        // 用户栈顶 (System V ABI 16 字节对齐), `user_cr3` 为用户 PML4 物理地址 (低 12
        // 位按 PCID 语义), `kstack` 指向当前任务内核栈. `enter_user_asm` 由
        // `global_asm!` 定义于 `.kpti_trampoline` section, 按寄存器约定接收六参并
        // 切页表后 `iretq` 进入用户态, 不返回.
        unsafe {
            // SAFETY: enter_user_asm 由 global_asm! 定义于 .kpti_trampoline section,
            // 参数 (entry/stack/user_cr3/kstack/user_tls_base) 有效性由上方 SAFETY 保证.
            unsafe extern "C" {
                fn enter_user_asm(
                    entry: usize,
                    stack: usize,
                    arg: usize,
                    user_cr3: u64,
                    kstack: u64,
                    user_tls_base: u64,
                ) -> !;
            }
            enter_user_asm(entry, stack, arg, user_cr3, kstack, user_tls_base)
        }
    }

    /// 返回用户态 (iretq)。
    #[inline]
    fn return_to_user() {
        // SAFETY: `iretq` 从当前栈弹出 SS/RSP/RFLAGS/CS/RIP 返回; `noreturn` 声明
        // 与指令语义一致. 调用前栈顶必须已按该顺序布置好五元组 (调用约定见本 trait 文档).
        unsafe {
            core::arch::asm!("iretq", options(noreturn));
        }
    }
}

// ============================================================================
// enter_user 汇编实现 (KPTI trampoline)
// ============================================================================

// 进入用户态的汇编实现。
//
// 必须放在 `.kpti_trampoline` section，因为切换到用户页表后，
// CPU 需要继续执行当前指令（构建 iretq 帧并执行 iretq）。
// 如果不在 trampoline 区域，用户页表中该地址没有 USER 位，会导致 #PF。
//
// 调用约定 (System V AMD64 ABI):
// - rdi = entry (用户态 RIP)
// - rsi = stack (用户态 RSP)
// - rdx = arg (用户态参数，当前未使用)
// - rcx = user_cr3 (用户页表物理地址)
// - r8 = kstack (内核栈高半区地址)
//
// P2.B + F-13 (DECISION-051): GDT 选择子强绑定.
// SELECTOR_USER_DATA = 0x18, SELECTOR_USER_CODE = 0x20 (gdt.rs).
// 汇编不再硬编码 0x1B/0x23, 而用 extern + +3 推导 DPL=3 编码,
// GDT 描述符顺序调整后立即生效.
//
// 执行流程:
// 1. 诊断输出 (CPL=0, 内核栈)
// 2. 切换到用户栈 (CPL=0, 仍可访问高半区)
// 3. 在用户栈构建 iretq 帧
// 4. 切换 CR3 到用户页表 (CPL=0, 高半区 trampoline 可执行)
// 5. 加载用户段寄存器 (CPL→3)
// 6. iretq (从用户栈读取帧)
core::arch::global_asm!(
    r#"
    // 段旗标必须与 switch.asm 的 `section .kpti_trampoline progbits alloc exec
    // nowrite` 对齐 ("ax" = SHF_ALLOC|SHF_EXECINSTR). 缺旗标时该段在目标文件里
    // 是非 alloc 段, 裸机 GNU ld 链接不受影响, 但 host-test 的 rust-lld PIE 链接
    // 在非 alloc 重定位路径不认 PLT32 (call enter_user_bad_rip/iretq_bad_frame),
    // 会以 `unknown relocation (4)` 拒链.
    .section .kpti_trampoline, "ax"
    .global enter_user_asm
    .type enter_user_asm, @function
    // P2.B + F-13 (DECISION-051): 引用 Rust 端 gdt.rs 选择子常量.
    // 由 linker 解析为外部符号; 后续 push SELECTOR_* + 3 编码 DPL=3.
    .extern SELECTOR_USER_DATA
    .extern SELECTOR_USER_CODE
enter_user_asm:
    // 参数: rdi=entry, rsi=stack, rdx=arg, rcx=user_cr3, r8=kstack, r9=tls_base
    cli

    // 保存 user_cr3 到 rax (在清除寄存器前)
    mov rax, rcx

    // 保存 entry 到 r12 (在清除寄存器前)
    mov r12, rdi

    // 保存 tls_base 到 r13 (r13 不在下方清零列表内, 直到段装载后才用)
    mov r13, r9

    # ── Phase 3: 首进程入口最终校验 ──────────────────────────────────
    # 与 process_switch_asm 同理, 在切栈/切 CR3 之前按实际 r12 值 fail-closed.
    # 若入口不在用户文本区, 先落串口再 halt, 避免 iretq 到 3 后静默 #UD.
    cmp r12, 0x400000
    jb .bad_user_entry
    mov r10, 0x0000800000000000
    cmp r12, r10
    jae .bad_user_entry
    jmp .user_entry_ok
.bad_user_entry:
    mov rdi, r12
    mov rdx, rcx
    call enter_user_bad_rip
    ud2
.user_entry_ok:

    // 清除寄存器 (防止泄露内核信息到用户态)
    // 注意：rax 保存 user_cr3，稍后用于切换 CR3
    // 注意：rsi 保存用户栈地址，稍后用于切换 RSP
    mov r8, rsi                     // 暂存用户栈到 r8
    xor ecx, ecx        // 清 rcx
    xor esi, esi        // 清 rsi
    xor edi, edi        // 清 rdi
    xor ebp, ebp        // 清 rbp
    xor r9d, r9d        // 清 r9
    xor r10d, r10d      // 清 r10
    xor r11d, r11d      // 清 r11

    // 切换到用户栈 (CPL=0, 仍可访问高半区)
    mov rsp, r8

    // ═══ 关键修复 (TRACK-INIT-RING3): 更新 SyscallPerCpu.user_pml4 ═══
    // 中断/异常返回路径使用 [gs:USER_PML4_OFF] 切换回用户页表.
    // 若不更新, 仍为 KPTI 初始化时的共享页表, 非当前进程的专用页表,
    // 导致用户代码/栈页不可访问 → #PF → Triple Fault.
    // 此时 IA32_GS_BASE = per_cpu_addr, [gs:USER_PML4_OFF] 可安全写入.
    // rax = user_cr3 (当前进程的用户页表物理地址)
    mov gs:[0x10], rax                  // USER_PML4_OFF = 16, 写入 user_pml4

    // ═══ swapgs: 必须在加载 GS 段寄存器之前执行! ═══
    // 根因: mov gs, cx 会从 GDT 描述符加载隐藏基址到 IA32_GS_BASE.
    // 用户数据段描述符 base=0, 导致 IA32_GS_BASE 被清零.
    // 若 swapgs 在 mov gs 之后, 两个 MSR 都为 0, syscall [gs:0] → #PF → Triple Fault.
    // 正确顺序: swapgs (IA32_GS_BASE=0, IA32_KERNEL_GS_BASE=per_cpu_addr)
    //           → mov gs, cx (IA32_GS_BASE 保持 0, IA32_KERNEL_GS_BASE 不受影响)
    swapgs

    // 加载用户态段寄存器 (必须在 mov cr3 之前!).
    // 原因: mov ds/es/fs/gs 需要读取 GDT, GDT 在高半区.
    // 切换 CR3 到用户页表后, 高半区未映射, 无法访问 GDT → #PF.
    // 此时 CPL=0, 内核页表仍有效, GDT 可访问.
    // 注意: mov gs, cx 会将 GDT 描述符的 base(=0) 写入 IA32_GS_BASE,
    // 但 swapgs 已在上方执行, IA32_GS_BASE 已为 0, 不受影响.
    // IA32_KERNEL_GS_BASE 不受 mov gs 指令影响, 保持 per_cpu_addr.
    mov cx, 0x1B
    mov ds, cx
    
    
    mov es, cx
    
    
    mov fs, cx

    mov gs, cx
    

    // ⚠ 关键修复 (TRACK-INIT-RING3):
    // 先切 CR3 到用户页表, 再在用户栈上构建 iretq 帧.
    // K-1d 起全局根不再映射任何用户页 —— 若仍按旧顺序在全局根下写用户栈,
    // 首次进入用户态即 #PF. 用户页表已映射本 trampoline 段
    // (map_text_region_in_user_pml4) 与用户栈, 故切后仍可取指/压帧.
    // rax 保存 user_cr3.
    mov cr3, rax

    // 在用户栈构建 iretq 帧
    // ⚠ 关键修复 (TRACK-INIT-RING3):
    // iretq 帧必须在用户栈上, 而非内核栈.
    // 原因: 切换 CR3 到 USER_PML4 后, 内核栈页面没有 USER 位,
    // iretq 尝试从内核栈读取帧数据会触发 #PF.
    // P2.B + F-13 (DECISION-051 简化方案): SS = 用户数据段 (DPL=3).
    // 单一来源: src/kernel/privileged/link/x86_64.ld SELECTOR_USER_DATA_RPL3 与
    // gdt.rs pub const SELECTOR_USER_DATA 同步 (host-tests 校验).
    push 0x1B    // SS (用户数据段)
    push r8      // RSP (用户栈, 当前 RSP 值)
    push 0x202   // RFLAGS (IF 位)
    push 0x23    // CS (用户代码段, 见 SELECTOR_USER_CODE)
    push r12     // RIP (用户入口, 使用保存的 r12)

    // ── 用户态 TLS 基址 (IA32_FS_BASE) ────────────────────────────────
    // `mov fs` 已把 FS 基址重置为描述符基址 (0), 故必须在段装载之后写 MSR.
    // r13 = tls_base; rax 此时仍持有 user_cr3, 借 r8/r9 暂存 rax/rdx.
    // 帧已压栈, r8 不再需要保存用户栈.
    mov r8, rax
    mov r9, rdx
    mov rax, r13
    mov rdx, r13
    shr rdx, 32
    mov ecx, 0xC0000100
    wrmsr
    mov rax, r8
    mov rdx, r9
    xor r8d, r8d
    xor r9d, r9d

    // 清除 rax (防止泄露)
    xor eax, eax

    // iretq 返回用户态
    // iretq 从用户栈恢复: RIP, CS, RFLAGS, RSP, SS
    // swapgs 已在段寄存器加载前执行, IA32_KERNEL_GS_BASE = per_cpu_addr
    iretq
    .size enter_user_asm, . - enter_user_asm
"#
);

// ── SystemArch: 端口 IO + 电源管理 ───────────────────────────────────

impl SystemArch for X8664 {
    /// 向 I/O 端口写入字节 (out dx, al)。
    #[inline]
    fn outb(port: u16, value: u8) {
        // SAFETY: `out dx, al` 把 al 写到 dx 指定的 I/O 端口, 两个操作数都是 `in`;
        // 副作用是设备 I/O, 端口有效性由 `IoPort` 构造时的 `# Safety` 契约保证;
        // `nostack`/`preserves_flags` 与该指令语义一致.
        unsafe {
            core::arch::asm!(
                "out dx, al",
                in("dx") port,
                in("al") value,
                options(nostack, preserves_flags)
            );
        }
    }

    /// 从 I/O 端口读取字节 (in al, dx)。
    #[inline]
    fn inb(port: u16) -> u8 {
        let value: u8;
        // SAFETY: `in al, dx` 从 dx 端口读一字节到 al (`out("al")`); 端口有效性由
        // `IoPort` 构造契约保证; 指令不改栈、不隐式改标志.
        unsafe {
            core::arch::asm!(
                "in al, dx",
                out("al") value,
                in("dx") port,
                options(nostack, preserves_flags)
            );
        }
        value
    }

    /// 向 I/O 端口写入双字 (out dx, eax)。
    #[inline]
    fn outl(port: u16, value: u32) {
        // SAFETY: `out dx, eax` 把 eax 写到 dx 端口, 两个操作数都是 `in`; 副作用是
        // 设备 I/O, 端口与位宽有效性由 `IoPort` 构造时的 `# Safety` 契约保证.
        unsafe {
            core::arch::asm!(
                "out dx, eax",
                in("dx") port,
                in("eax") value,
                options(nostack, preserves_flags)
            );
        }
    }

    /// 从 I/O 端口读取双字 (in eax, dx)。
    #[inline]
    fn inl(port: u16) -> u32 {
        let value: u32;
        // SAFETY: `in eax, dx` 从 dx 端口读双字到 eax (`out("eax")`); 端口与位宽
        // 有效性由 `IoPort` 构造契约保证; 指令不改栈、不隐式改标志.
        unsafe {
            core::arch::asm!(
                "in eax, dx",
                out("eax") value,
                in("dx") port,
                options(nostack, preserves_flags)
            );
        }
        value
    }

    /// 关机 (8042 + triple fault 回退)。
    fn shutdown() -> ! {
        // SAFETY: 向 8042 键盘控制器命令口 0x64 写 0xFE (pulse reset line) 请求关机;
        // 操作数为立即数/寄存器, 不访常规内存, `nomem`/`nostack` 与指令语义一致.
        unsafe {
            core::arch::asm!("mov al, 0xFE", "out 0x64, al", options(nomem, nostack));
        }
        // SAFETY: 兜底路径: `lidt [0]` 装入零地址处的伪 IDT 描述符, 随后 `int 3`
        // 触发 triple fault 迫使复位; 这是**故意**的故障, 不依赖有效内存.
        unsafe {
            core::arch::asm!("lidt [0]", "int 3", options(nomem, nostack));
        }
        loop {
            core::hint::spin_loop();
        }
    }

    /// 重启 (键盘控制器 8042 → CPU reset)。
    fn reboot() -> ! {
        while <Self as SystemArch>::inb(0x64) & 2 != 0 {
            core::hint::spin_loop();
        }
        <Self as SystemArch>::outb(0x64, 0xFE);
        loop {
            <Self as CoreArch>::halt();
        }
    }
}

// ── Arch: 超 trait (空 body) ─────────────────────────────────────────

impl Arch for X8664 {}
