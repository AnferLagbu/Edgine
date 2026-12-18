//! `kernel_test` 模式启动路径.
//!
//! 从 `lib.rs` 拆出: 测试模式只初始化测试所需的内存/架构/调度子系统, 跑完
//! 单元测试即退出 QEMU. 仅在 `kernel_test` feature 下编译.

use core::sync::atomic::Ordering;

/// 测试模式启动路径: 只初始化测试所需机制子系统, 跑完单元测试即 QEMU 退出.
#[cfg(feature = "kernel_test")]
pub(super) fn kernel_init_test_mode() {
    kernel_init_test_memory();
    kernel_init_test_arch();

    crate::kernel_tests::test_runner_init();
    crate::klog_boot_info!("Tests complete");

    let r = crate::privileged::tests::runner();
    let failed = r.failed.load(Ordering::SeqCst);
    crate::privileged::debug::qemu_exit(failed == 0);
}

/// 测试模式内存基线: kmalloc 堆 / PMM 位图布局与页表自检.
#[cfg(feature = "kernel_test")]
fn kernel_init_test_memory() {
    // J-01 (2026-09-08): 三个 const 集中块首 (items_after_statements 清理) —
    // kmalloc 堆大小与 PMM bitmap 间隙布局常量, 供下方初始化步骤使用
    const KMALLOC_HEAP_SIZE: u64 = 16 * 1024 * 1024;
    const GAP_SIZE: u64 = 0x0020_0000;
    const BITMAP_GAP_SIZE: u64 = 0x0020_0000;

    // 测试模式下也校验配置一致性
    crate::privileged::config::init();

    <crate::privileged::arch::CurrentArch as crate::privileged::arch::InterruptArch>::interrupt_disable(
    );

    let boot_info = crate::privileged::boot::init();
    // 直射区上界必须先于 `pmm_init` 确定: PMM 以它为总页数钳制, vmm_init 再据此扩页表.
    let _direct_limit = crate::privileged::mm::set_direct_map_limit(boot_info.memory_top());
    crate::privileged::mm::pmm::pmm_init(boot_info.mem_size, boot_info.kernel_end);
    crate::privileged::mm::vmm::vmm_init();
    let heap_start = crate::privileged::mm::VirtAddr(
        crate::privileged::mm::KERNEL_BASE + boot_info.kernel_end + GAP_SIZE,
    );

    crate::privileged::mm::kmalloc::get_kmalloc_mut().init(heap_start, KMALLOC_HEAP_SIZE);

    // 诊断: kmalloc init 后检查页表
    {
        let read_u64 = |phys: u64, idx: usize| -> u64 {
            let va = phys + crate::privileged::mm::KERNEL_BASE + idx as u64 * 8;
            // SAFETY: `va` = boot 页表页物理地址 + `KERNEL_BASE` + idx*8, 走内核线性映射
            // (与 `memory_allocator.rs` 的 `phys + KERNEL_BASE` 同口径), 上方 `vmm_init()` 已
            // 建立该映射; 本处两个调用点 idx=24/63 ⇒ 偏移 192/504 字节, 与页对齐的 phys 相加
            // 后仍 8 字节对齐且落在同一 4KB 页内。`read_volatile` 只读 8 字节按值返回 u64,
            // 不构造引用、不写页表 (纯诊断读)。
            unsafe { core::ptr::read_volatile(va as *const u64) }
        };
        let pd24 = read_u64(0x0010_9000, 24);
        let pd63 = read_u64(0x0010_9000, 63);
        crate::klog_boot_info!(
            "[PAGETABLE] after kmalloc: pd[24]=0x{:016X} pd[63]=0x{:016X}",
            pd24,
            pd63
        );
    }
    // 必须包含 kernel_end 到 heap_start 之间的 2MB 间隙，
    // 否则 PMM bitmap 会放在 kmalloc 堆内部，导致 bitmap 与堆数据互相覆盖。
    // 必须包含 heap_end 到 bitmap 之间的 2MB 间隙，
    // 否则 bitmap 与 heap 共享同一个 2MB 块，heap 扩展拆分 2MB 巨页时会覆盖 bitmap 的 PTE。
    // GAP_SIZE + KMALLOC_HEAP_SIZE + BITMAP_GAP_SIZE = 0x0020_0000 + 16MB + 0x0020_0000 = 20MB
    crate::privileged::mm::pmm::pmm_init_bitmap(GAP_SIZE + KMALLOC_HEAP_SIZE + BITMAP_GAP_SIZE);

    // 诊断: dump 页表关键条目 (PML4[256]→pdpt_high[0]→pd[24]/[63])
    {
        let read_u64 = |phys: u64, idx: usize| -> u64 {
            let va = phys + crate::privileged::mm::KERNEL_BASE + idx as u64 * 8;
            // SAFETY: 同上方诊断闭包: `va` 经内核线性映射指向 boot 页表页 (pml4 0x10_2000 /
            // pdpt 0x10_4000 / pd 0x10_9000), `vmm_init()` 已建立映射; 本处五个调用点
            // idx=256/0/24/63 ⇒ 偏移 2048/0/192/504 字节, 均 8 字节对齐且不越出该 4KB 页。
            // `read_volatile` 只读按值取 u64, 不构造引用、不写页表。
            unsafe { core::ptr::read_volatile(va as *const u64) }
        };
        let pml4_256 = read_u64(0x0010_2000, 256);
        let pdpt_0 = read_u64(0x0010_4000, 0);
        let pd24 = read_u64(0x0010_9000, 24);
        let pd63 = read_u64(0x0010_9000, 63);
        let pd0 = read_u64(0x0010_9000, 0);
        crate::klog_boot_info!(
            "[PAGETABLE] pml4[256]=0x{:016X} pdpt[0]=0x{:016X} pd[0]=0x{:016X} pd[24]=0x{:016X} pd[63]=0x{:016X}",
            pml4_256,
            pdpt_0,
            pd0,
            pd24,
            pd63
        );
    }
}

/// 测试模式架构基线: GDT/TSS → 中断早初始化 → 定时器与时基 → 低半区退役
/// → SMP 登记 → 调度器 (顺序契约见 I-24; 定时器/时基位置对齐生产启动步骤 7/7.5).
#[cfg(feature = "kernel_test")]
fn kernel_init_test_arch() {
    // I-24 启动顺序契约: GDT/TSS init (set_ist[0..4]) 必须在 IDT init 之前.
    // cpu_init() 在 gdt_init() 之前调用 (kpti_init 依赖 has_invpcid() → get_cpu_info() → cpu_init).
    // 正常路径由 interrupt_late_init 处理; 测试模式需显式调用.
    #[cfg(target_arch = "x86_64")]
    {
        crate::privileged::cpu::cpu_init();
        if crate::privileged::arch::x86_64::gdt::gdt_init() < 0 {
            crate::klog_err!(Boot, "GDT/TSS init failed in test mode");
        }
    }

    <crate::privileged::arch::CurrentArch as crate::privileged::arch::Arch>::interrupt_early_init();
    crate::klog_boot_info!("Test mode: interrupt early init done");

    // ISSUE-RT-008: 测试模式须复刻生产启动的定时器/时基契约, 否则
    // `timer::calibration` / `timer::tick` 的启动接线用例没有真实读数可断言.
    // `timer_init` 在 x86_64 上还是 `calibrate_counter_hz` 的 PIT 前置
    // (CPUID 标称频率不可得时走 PIT 实测回退). 失败不致命, 与生产路径同语义.
    match crate::privileged::timer::timer_init(crate::privileged::timer::DEFAULT_INTERRUPT_FREQ_HZ)
    {
        Ok(_freq) => {
            crate::klog_boot_info!("Test mode: timer configured");
        }
        Err(msg) => {
            crate::klog_err!(Timer, "test mode timer_init failed: {}", msg);
        }
    }
    match crate::privileged::timer::calibration::establish_boot_timebase() {
        Ok((hz, source)) => {
            crate::klog_boot_info!("Test mode: timebase {} Hz ({})", hz, source.label());
        }
        Err(msg) => {
            crate::klog_warn!(Timer, "test mode boot timebase not established: {}", msg);
        }
    }

    // K-1e: 测试模式同样在 arch 初始化末尾退役低半区内核镜像恒等，使
    // `test_global_root_low_identity_retired` 能直接读 KERNEL_PML4 验证。
    // 前提与生产路径一致：boot 栈已高半区化、IDT 已高半区化；K-1f 补同时
    // 物理清零 pd_low2..pd_low4 三页孤儿 PD。必须位于 `smp::init()` 之前：
    // `smp::init()` 只登记 BSP，AP 由后续 `secondary_cpu_bringup()` 启动；
    // `retire` 只刷本核 TLB，本路径不启动 AP，故与生产
    // `idt_init → retire → apic_init → smp::init` 的“AP 上线前调用”契约一致。
    #[cfg(all(target_arch = "x86_64", feature = "kernel_test"))]
    {
        let retired = crate::privileged::mm::retire_boot_identity_low_half();
        assert!(
            retired,
            "[K-1e] test-mode retire_boot_identity_low_half failed"
        );
        crate::klog_boot_info!(
            "[MM] test-mode boot identity low half retired: only 0x8000 AP trampoline page remains; orphaned pd_low2..pd_low4 zeroed"
        );
    }

    crate::privileged::smp::init();
    crate::klog_boot_info!("Test mode: SMP BSP registered");
    crate::privileged::proc::scheduler::init();
    crate::klog_boot_info!("Test mode: Scheduler ready");

    #[cfg(feature = "fault_injection")]
    {
        let rate = option_env!("FAULT_RATE")
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(50);
        crate::privileged::freg::fault_inject::FAULT_INJECTION_RATE
            .store(rate, core::sync::atomic::Ordering::Relaxed);
        crate::klog_boot_info!("[CHAOS] Fault injection enabled, rate={}/1000", rate);
    }
}
