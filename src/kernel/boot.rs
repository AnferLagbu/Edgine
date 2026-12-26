//! 真机启动编排.
//!
//! 从 `lib.rs` 拆出: 按依赖序推进 Boot Info / PMM / VMM / 策略注册 / 中断与定时器 /
//! 核心子系统 / 驱动 / 延迟子系统 / 根文件系统与探针 / Syscall 与首个用户进程.
//! 仅在非 `kernel_test`、非 `host-test` 构建编译.

/// 真机启动路径: 按依赖序推进各子系统, 最后进入用户态 (不返回).
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
pub(super) fn kernel_init_boot() {
    boot_memory_init();
    boot_policy_init();
    boot_interrupt_timer_init();
    boot_core_subsystems_init();
    boot_driver_init();
    boot_deferred_init();
    boot_rootfs_and_probes();
    boot_syscall_and_launch();
}

/// 引导内存基线: Boot Info → PMM → VMM 自检 → kmalloc → PMM 位图.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_memory_init() {
    // kmalloc 堆容量与 PMM 位图预留间隙 (常量前置: 作用域内项目自块起始可见)
    const KMALLOC_HEAP_SIZE: u64 = 8 * 1024 * 1024; // 8 MB (b4d: 实测全程峰值 16KB, 由 16MB 缩容)
    const GAP_SIZE: u64 = 0x0020_0000;
    const BITMAP_GAP_SIZE: u64 = 0x0020_0000;

    let boot_info = crate::privileged::boot::init();
    crate::klog_boot_info!(
        "Boot info: mem={} MB, kernel_end=0x{:X}",
        boot_info.mem_size / (1024 * 1024),
        boot_info.kernel_end
    );
    // M4: wasmi 腿据此断言 mmap 返回值落在用户 VA 区; 仅 feature 腿打印, 默认镜像不变.
    #[cfg(feature = "wasm_userspace")]
    {
        crate::klog_boot_info!(
            "[MM] user_va_lower_bound=0x{:X}",
            crate::privileged::mm::user_va_lower_bound()
        );
        // M4 强化断言: 下界 0x400000 低于旧裸页回退会返回的物理地址 (如
        // 0x1F800000), 单靠它判不出「又返物理地址」. mmap 区自身的下界
        // (mmap_base 减去 ASLR 最大偏移) 才把物理页段排除在外.
        let mmap_floor = crate::privileged::config::USER_MMAP_BASE
            - (1u64 << crate::privileged::config::ASLR_MMAP_BITS)
                * crate::privileged::config::PAGE_SIZE;
        crate::klog_boot_info!("[MM] user_mmap_lower_bound=0x{:X}", mmap_floor);
    }

    // 2. PMM — 物理内存管理器初始化
    // 直射区上界必须先于 `pmm_init` 确定: PMM 以它为总页数钳制, vmm_init 再据此扩页表.
    let direct_limit = crate::privileged::mm::set_direct_map_limit(boot_info.memory_top());
    crate::klog_boot_info!(
        "[MM] direct map limit: {} MB (firmware top {} MB)",
        direct_limit / (1024 * 1024),
        boot_info.memory_top() / (1024 * 1024)
    );
    crate::privileged::mm::pmm::pmm_init(boot_info.mem_size, boot_info.kernel_end);
    crate::klog_boot_info!("PMM initialized");

    // 2.1 引导交付区早期预留登记 (D4-h, memblock 式).
    // 引导器把载荷放在它自选的物理地址上, 与内核固定布局 (映像 + 堆窗 + 元数据六区)
    // 无协商机制. 登记须在 pmm_init_bitmap 之前: 位图建立时按表统一置位, 且与引导窗
    // 相交的 initrd 会在置位前被搬移到互斥新址. 事后补 reserve_range 只能"发现"冲突
    // (返回 Err(overlap)) 而消解不了冲突, 故那条路径已删除.
    let initrd_slot = if boot_info.initrd_size > 0 {
        Some(crate::privileged::mm::pmm::pmm_early_reserve_relocatable(
            boot_info.initrd_base,
            boot_info.initrd_size,
            "initrd",
        ))
    } else {
        None
    };
    // DTB blob 自身也占一段引导器自选的物理区; 它在 PMM 存在之前就已解析完并持久化
    // 了拓扑/PSCI/initrd, 故只预留不搬移.
    #[cfg(target_arch = "aarch64")]
    if let Some((base, size)) = crate::privileged::dtb::dtb_region() {
        let _ = crate::privileged::mm::pmm::pmm_early_reserve(base, size, "dtb");
    }
    // firmware 保留区 (D4-i 乙): 引导器内存图里 `type != 1` 的条目. PMM 把
    // [0, mem_size) 建模成平坦 RAM, 不登记就会把 ACPI 表 (RSDT/XSDT/MADT/FADT) /
    // EFI runtime / MMIO 洞所在的页当空闲页分配出去并覆写 —— 与 Linux 按 e820/EFI
    // 内存图逐项 reserve 同构. 位置由 firmware 钉死, 搬移即失效, 故只预留不搬移.
    #[cfg(target_arch = "x86_64")]
    for region in crate::privileged::boot::firmware_regions() {
        let _ = crate::privileged::mm::pmm::pmm_early_reserve(region.base, region.size, "firmware");
    }
    // MB2 信息块本体同理: ACPI 发现面在 PMM 建立**之后**才读它的 tag 14/15
    // (RSDP 内联副本), 该区必须活到内核运行期结束.
    #[cfg(target_arch = "x86_64")]
    if let Some((base, size)) = crate::privileged::boot::multiboot2_info_region() {
        let _ = crate::privileged::mm::pmm::pmm_early_reserve(base, size, "mb2-info");
    }
    // 引导器交接的帧缓冲区: GRUB/UEFI GOP 与 U-Boot simple-framebuffer 都可能把它
    // 放在平坦 RAM 内; 不预留就会被 buddy 分配出去并覆写. 若地址在 `mem_size` 外
    // (如 QEMU 常见的 0x8000_0000), 预留为空操作, 由启动页表直接映射.
    #[cfg(target_arch = "x86_64")]
    if let Some(fb) = crate::privileged::boot::multiboot2_fb::get_framebuffer_info()
        && let Some(size) = fb.size()
    {
        let _ = crate::privileged::mm::pmm::pmm_early_reserve(fb.addr, size, "framebuffer");
    }
    #[cfg(target_arch = "aarch64")]
    if let Some(fb) = crate::privileged::dtb::framebuffer() {
        let _ = crate::privileged::mm::pmm::pmm_early_reserve(fb.addr, fb.reg_size, "framebuffer");
    }

    // 3. VMM — 虚拟内存管理器初始化 (必须在PMM之后)
    crate::privileged::mm::vmm::vmm_init();
    crate::klog_boot_info!("VMM initialized");

    // 3.1 VMM 初始化后验证: 确保 GLOBAL_VMM OnceLock 已正确完成初始化.
    // 若 VMM init 内部静默失败 (如页错误导致 OnceLock 状态停留在 IN_PROGRESS),
    // 此处提前 panic 并给出明确诊断信息, 避免后续 get_vmm() 时信息不足.
    let vmm_state = crate::privileged::mm::vmm::vmm_debug_state();
    assert!(
        vmm_state == 2,
        "[VMM] initialization verification failed: OnceLock state={vmm_state} (expected 2=DONE). \
         VMM init may have panicked or been interrupted."
    );

    // 4. PMM Bitmap — 初始化位图分配器
    // 必须包含 kernel_end 与 heap_start 之间的 2MB 间隙,
    // 否则 PMM 位图会从 kmalloc 堆内分配
    // (页 7165+), alloc_table() 清零新分配页表页时会导致堆破坏
    //
    // 还必须包含 heap_end 与位图之间的 2MB 间隙,
    // 否则位图与堆共享 2MB 大页, 堆
    // 扩容时的 2MB 大页拆分会覆盖位图 PTE.
    // GAP_SIZE + KMALLOC_HEAP_SIZE + BITMAP_GAP_SIZE = 0x0020_0000 + 8MB + 0x0020_0000 = 10MB
    // 注: 堆扩容自 heap_end 向上映射, 仅能吃到尾部 BITMAP_GAP_SIZE(2MB),
    // 故堆最大容量 = KMALLOC_HEAP_SIZE + BITMAP_GAP_SIZE = 10MB.
    let reserved_after_kernel = GAP_SIZE + KMALLOC_HEAP_SIZE + BITMAP_GAP_SIZE;
    crate::privileged::mm::pmm::pmm_init_bitmap(reserved_after_kernel);
    crate::klog_boot_info!("PMM bitmap initialized");

    // 4.1 载体发布: 早期预留表里的 initrd base 此时已是最终地址 (与引导窗相交时
    // 已搬移). BootInfo 保留引导器交付的原始事实, 消费者经 initrd_blob 取当前有效区.
    if let Some(idx) = initrd_slot {
        let region = crate::privileged::mm::pmm::pmm_early_region(idx);
        crate::privileged::boot::set_initrd_carrier(region.base, region.size);
        crate::klog_boot_info!(
            "initrd carrier ready: base=0x{:X} size={} (boot module 0x{:X})",
            region.base,
            region.size,
            boot_info.initrd_base
        );
    }

    // 5. kmalloc — 内核堆初始化
    // 双架构统一为 KERNEL_BASE + 物理偏移: 堆的**物理布局**不变
    // (仍自 kernel_end + 0x0020_0000 起), 仅访问别名改走高半区直射区,
    // 从而在 TTBR0/CR3 切至 per-process 视图时堆仍经内核高半区可达
    // (aarch64 原先直取物理地址, 依赖低半区恒等, 见 L1-05)。
    //
    // 次序约束 (D4-h): 必须在 pmm_init_bitmap **之后** —— init 会往堆首写
    // HeapHeader, 而引导模块可能恰好落在堆首; 先搬移再建堆头, 归档才不会被覆写.
    // 两者互不依赖 (位图/元数据六区不经 kmalloc, 堆初始化不经 PMM), 故可换序.
    let heap_start = crate::privileged::mm::VirtAddr(
        crate::privileged::mm::KERNEL_BASE + boot_info.kernel_end + GAP_SIZE,
    );

    crate::privileged::mm::kmalloc::get_kmalloc_mut().init(heap_start, KMALLOC_HEAP_SIZE);

    crate::klog_boot_info!(
        "kmalloc initialized at 0x{:X}, size={} MB",
        heap_start.0,
        KMALLOC_HEAP_SIZE / (1024 * 1024)
    );
}

/// FREG 恢复域 → Swap → functions 内存策略 → IPC 机制与策略 (全部在中断使能前).
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_policy_init() {
    // --- FREG恢复域 (前移至中断使能前, 避免竞态) ---
    // 在中断使能前注册 PMM + PROC 域, 使定时器 IRQ
    // 不会与 RECOVERY_MANAGER 自旋锁上的域注册竞态
    crate::privileged::mm::pmm::pmm_register_freg_domain();
    crate::privileged::proc::process::proc_register_freg_domain();
    crate::klog_boot_info!("FREG-stack recovery domains registered (PMM=3, PROC=4)");

    // 5.5. Swap — 物理内存回收/换出 (B3 完整实现)
    // 必须在 PMM + VMM + kmalloc 初始化之后 (使用 pmm/vmm 接口)
    // 必须在 interrupt_late_init 之前 (softirq 注册依赖 IRQ 子系统)
    // 实际上 softirq 是 static handler 表, 不强制 init 顺序, 但保持 init 流程清晰:
    //   swap_init (PMM 之后) → kswapd_init (interrupt_late_init 之后, scheduler tick 之前)
    if crate::functions::mm::swap::swap_init() {
        crate::klog_boot_info!("Swap subsystem initialized");
    } else {
        crate::klog_boot_info!("Swap subsystem init FAILED (degraded mode)");
    }

    // 5.6. functions 内存策略注册 (T-02 / DECISION-O)
    // 位置约束: 在 privileged mm (pmm/vmm/kmalloc) 与 swap_init 之后、中断使能之前.
    // 此前无调用点, PMM/Slab/Swap/缺页/压力/分配决策策略全部停留在 privileged fallback.
    crate::functions::mm::init();
    crate::klog_boot_info!("MM policies registered");

    // 5.7. IPC 机制初始化 (kmalloc 后、中断使能前)
    // 此前无调用点: IPC_NAMESPACE 的 4 个资源数组保持空 Vec, 首次 pipe()/msgget()
    // 即越界 panic. 必须在策略注册前填充槽位, 且单线程阶段完成.
    crate::privileged::ipc::ipc_init();
    crate::klog_boot_info!("IPC namespace initialized");

    // 5.75. IPC 策略注册契约点 (DECISION-K 2026-09-12: 注册点前置)
    // 紧随 privileged ipc_init() 后立即 (kernel_init 早期, 删去 VFS 后约束) —
    // DefaultIpcStrategy 零字段构造 + static 零初始化 + OnceLock 存指针, 注册零
    // 依赖; 策略方法惰性调用 (用户态 syscall 才执行 *_safe, 彼时 VFS 早已就绪),
    // 注册点与调用点分离。未注册降级: FFI 返回 ENOSYS + 日志 (逻辑错误降级原则)。
    crate::functions::ipc::strategy::register_default_ipc_strategy()
        .expect("ipc strategy registered (kernel_init 早期契约点)");
}

/// 中断/异常 → kswapd → Timer → 单一时基 → 本核 tick 参数 → 次级核上线.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_interrupt_timer_init() {
    // 2020-01-01 UTC: 低于此值的 RTC 视为未初始化 (例如 QEMU PL031 从 0 起算),
    // 此时优先采用引导器给出的 epoch 提示; 两者都没有则保留低值, 不伪造时间.
    const MIN_PLAUSIBLE_EPOCH: u64 = 1_577_836_800;

    // 6. 中断/异常设置
    <crate::privileged::arch::CurrentArch as crate::privileged::arch::Arch>::interrupt_late_init();
    crate::klog_boot_info!("Interrupt subsystem ready");

    // 6.5. kswapd softirq 注册 (依赖 IRQ 子系统, scheduler tick 触发 wakeup)
    crate::functions::mm::swap::kswapd_init();

    // 7. Timer 初始化 (中断延后到网络就绪后启用)
    // tick 频率取 `timer::DEFAULT_INTERRUPT_FREQ_HZ` 单源: aarch64 的硬件周期
    // 由同一常量算出 (`arch::aarch64::timer::init_deferred`), 两处不得各写一份.
    match crate::privileged::timer::timer_init(crate::privileged::timer::DEFAULT_INTERRUPT_FREQ_HZ)
    {
        Ok(_freq) => {
            crate::klog_boot_info!("Timer configured");
            #[cfg(target_arch = "x86_64")]
            if let Err(msg) = crate::privileged::timer::irq::register_timer_irq() {
                crate::klog_warn!(Timer, "timer IRQ registration failed: {}", msg);
            }
        }
        Err(msg) => {
            // TD-13: 定时器初始化失败必须记录, 不允许静默丢弃. 原载体
            // `timer::timer_init_ffi` 是 0 调用者的 FFI 孤儿入口, 已随 P-8
            // init 编排收口删除 —— 记录责任由真机路径 (本分支) 承接.
            crate::klog_err!(Timer, "timer_init failed: {}", msg);
        }
    }

    // 7.5. 单一时基建立 (P-7 接线): 取硬件自由计数器频率 → 登记 → 向 tick 建锚
    // 位置约束: 必须在 `timer_init` 之后 (建锚需 tick 频率已配置), 在 scheduler
    // 之前 (调度器的周期判断以单一时基为准). 测定不依赖中断使能: x86_64 走
    // CPUID Leaf 0x15 标称值 → PIT 通道 0 实测两级回退, aarch64 读 CNTFRQ_EL0
    // (启动阶段 IF 尚未打开, 旧实现按 tick 中断计数作时间窗口会永久自旋).
    // 失败不致命: tick 保持中断计数视图, tickless 由 `timebase_is_hardware()` 拦住.
    match crate::privileged::timer::calibration::establish_boot_timebase() {
        Ok((hz, source)) => {
            crate::klog_boot_info!("Timebase: {} Hz ({})", hz, source.label());
        }
        Err(msg) => {
            crate::klog_warn!(Timer, "boot timebase not established: {}", msg);
        }
    }

    // 7.55. 墙钟 epoch 注入 (D7 T1): 读取平台 RTC, 作为 CLOCK_REALTIME /
    // gettimeofday / time() 的基准. 位置约束: 在时基建立后 (epoch 以 uptime
    // 为时间轴), 在 scheduler/用户态之前 (首个用户 syscall 即应看到真实日期).
    // RTC 失败不致命: 墙钟保持自启动计时并记录告警.
    let rtc_epoch = crate::privileged::timer::read_unix_seconds();
    #[cfg(target_arch = "aarch64")]
    let epoch_hint = crate::privileged::dtb::rtc_epoch_hint();
    #[cfg(not(target_arch = "aarch64"))]
    let epoch_hint = None;
    let wall_epoch = match rtc_epoch {
        Some(epoch) if epoch >= MIN_PLAUSIBLE_EPOCH => Some((epoch, "rtc")),
        _ => epoch_hint
            .map(|epoch| (epoch, "hint"))
            .or_else(|| rtc_epoch.map(|epoch| (epoch, "rtc"))),
    };
    match wall_epoch {
        Some((epoch, source)) => {
            let ns = epoch.saturating_mul(1_000_000_000);
            if crate::functions::timer::time_sync::TimeSyncSubsystem::set_boot_epoch(ns) {
                crate::klog_boot_info!("RTC wall clock epoch: {}s (UTC, source={})", epoch, source);
            }
        }
        None => {
            crate::klog_warn!(Timer, "RTC unavailable: wall clock falls back to uptime");
        }
    }

    // 7.6. 本核 tick 设备装配 (E-II-b, 仅 x86_64): 一次性发布全局 tick 源参
    // 数 (模式 + 每 tick 计数增量) 并装填 BSP 本核. 位置约束: 必须在 7.5 时基登记
    // 之后 (clockevent 以时基为换算窗口与截止期域), 在 scheduler (步骤 8) 与次级核
    // 上线 (7.7) 之前. aarch64 无每核 tick 参数标定需求 (Generic Timer 由
    // `start_interval` 在网络就绪后开跑), 故不占本步.
    #[cfg(target_arch = "x86_64")]
    crate::privileged::timer::clockevent::setup();

    // 7.7. 次级核上线 (自步骤 6 的中断子系统初始化拆出). 次序判据: 全局 tick 源参
    // 数先于 CPU 上线发布 (对齐 Linux clocksource_init → cpu_up) —— LAPIC 是每核
    // 私有寄存器, 只能由本核装配; AP 在 `ap_entry` 内按已发布参数自装填. 拆开后
    // 启动序列不存在"AP 先上线、参数未定"的窗口, 无需超时等待与降级分支.
    <crate::privileged::arch::CurrentArch as crate::privileged::arch::Arch>::secondary_cpu_bringup(
    );
    crate::klog_boot_info!("SMP: secondary CPUs online");
}

/// Scheduler/进程策略 → eBPF → VFS → UDS → 网络栈.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_core_subsystems_init() {
    // 8. Scheduler + 进程策略注册
    // functions::proc::init() 组合: 信号策略 (REVAL-1) + coredump sink (2J-C)
    // + privileged scheduler::init + session::init. 此前仅调 scheduler::init,
    // 信号/coredump 策略与 session 初始化从未执行 (全靠 privileged fallback).
    crate::functions::proc::init();
    crate::klog_boot_info!("Scheduler ready");

    // 8-1. eBPF — functions::debug::ebpf::init() 注册契约 (DECISION-K 统一
    // 模式): bpf_init (幂等) + 标准 verifier 注册 (T4-3 Safe Policy
    // Injection). 预存欠账修复: 此前 verifier 注册位于 scheduler_init FFI
    // (无生产调用者), 生产环境 verifier 从未注册 — 本行接通注册链路.
    crate::functions::debug::ebpf::init();

    // 9. VFS
    // functions::fs::init() — FsBackend 策略 + VFS poll 策略 + EGFS
    // FileSystem/热插拔监听器注册 (DECISION-K 项 6 注册点前置)。预存欠账:
    // 此前 functions::fs::init() 无调用者, make_ramfs_inode 钩子 (第二十三批)
    // 恒命中 FallbackFsBackend Err(NotInitialized), ramfs open/create 路径
    // 在生产环境被回退策略拦截 — 本行注册为回归修复。
    crate::functions::fs::init();
    crate::functions::fs::vfs_manager::init();
    crate::klog_boot_info!("VFS ready");

    // 9-1. UDS (AF_UNIX) — Phase C.3
    crate::functions::net::unix::uds_init();
    crate::klog_boot_info!("UDS subsystem initialized");

    // 10. Network (smoltcp + 网卡驱动)
    {
        // 阶段 3 (驱动双份合并): functions 网络驱动权威 (e1000 + virtio-net
        // 复合探测) 注册探测回调槽 (functions→privileged 单向), 实际设备
        // 探测在 eg_net_init → nic_probe_all 经槽位单向拉取。
        crate::functions::driver::net::net_init();

        crate::privileged::net::init::eg_net_init();

        crate::klog_boot_info!("Network subsystem initialized");
    }
}

/// 驱动子系统: 绘图策略 → 驱动总初始化 → 字符/块/存储/USB/显示 → EGDF 统计.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_driver_init() {
    // DP-3: 设备树根必须在任何 EGDF 设备注册前建立，否则注册路径补建节点
    // 会静默跳过（devtree_root_id == 0）。
    crate::privileged::egdf::devtree::devtree_init_boot();
    // DP-3: 注册用户态驱动进程退出清理（解绑 pid 标记），并初始化未初始化的
    // EGDF 自持驱动。必须在任何用户进程可调用 `EG_EGDF_DRIVER` 之前完成。
    crate::functions::egdf::init_all();
    // 10-10.6. Driver subsystem init
    // §6.3 绘图策略下沉: functions 侧帧缓冲绘图算法必须先于 driver init_all
    // 注册 —— 该链路内 display_init 会执行帧缓冲自检与 GfxConsole 初始化,
    // 两者均经 privileged::driver::current_framebuffer_ops 消费该策略.
    crate::functions::driver::display::init_render_policy();
    // GFX-1: 输入核心必须在 privileged 驱动 init_all 之前注册 sink, 这样
    // PS/2 键盘/鼠标初始化时才能分配 /dev/input/eventN 节点并投递 evdev 事件.
    crate::functions::driver::input::init();
    crate::privileged::driver::init_all();
    // §6.4 直接方案 B: 字符设备 (x86_64 vga/serial + aarch64 pl011) 权威迁 functions,
    // 由 crate root (合法双向编排者) 调用 functions char_init 注册进 EGDF.
    crate::functions::driver::char::char_init();
    // §6.4 直接方案 B: virtio-blk 权威迁 functions (aarch64 QEMU -M virt 主战场;
    // x86_64 走 PCI AHCI/NVMe, 此调用探测 virtio-mmio 无设备即跳过)
    crate::functions::driver::virtio::blk_init();
    // DECISION-H storage 专项 3 号子步: PCI AHCI/NVMe 权威迁 functions,
    // 由 crate root (合法双向编排者) 调用 functions storage_init 接管控制器
    // 初始化与 EGDF 注册 (privileged storage_init 仅余 ATA 回退路径)。
    #[cfg(target_arch = "x86_64")]
    crate::functions::driver::storage::storage_init();
    // 2-D USB 整体下沉: xHCI 探测/注册权威实装于 functions::driver::usb,
    // 由 crate root (合法双向编排者) 调用 functions usb_init 接管
    // PCI 发现 + EGDF 注册 (privileged 侧 usb 模块已删除)。
    crate::functions::driver::usb::usb_init();
    // MIG-008 接线补齐: 显示控制器 (HDMI/DP/DisplayManager) 权威实装于
    // functions::driver::display, 由 crate root (合法双向编排者) 调用
    // functions display_init 注册工厂回调, 再经 privileged display_probe_controllers
    // 单向拉取触发 EGDF 注册 (DECISION-K 单向注册契约)。
    crate::functions::driver::display::display_init();
    crate::privileged::driver::display_probe_controllers();
    // GFX-2: 显示帧缓冲就绪后注册 /dev/dri/card0 (无帧缓冲时跳过).
    crate::functions::driver::drm::init();
    // EGDF 用户态驱动 E2E 专项腿：把 QEMU edu 注册为可接管节点。
    #[cfg(all(feature = "egdf-testdev", target_arch = "x86_64"))]
    crate::privileged::egdf::testdev::init();
    crate::klog_boot_info!("Driver subsystem initialized");
    {
        let egdf_count = crate::privileged::egdf::egdf_count() as u64;
        let block_count =
            crate::privileged::egdf::egdf_count_by_proto(crate::privileged::egdf::EGDFProto::Block)
                as u64;
        let net_count =
            crate::privileged::egdf::egdf_count_by_proto(crate::privileged::egdf::EGDFProto::Net)
                as u64;
        let input_count =
            crate::privileged::egdf::egdf_count_by_proto(crate::privileged::egdf::EGDFProto::Input)
                as u64;
        crate::klog_boot_info!(
            "EGDF: {} device(s) [blk={} net={} input={}]",
            egdf_count,
            block_count,
            net_count,
            input_count
        );
    }
}

/// 延迟子系统编排 (P-8 init 编排收口): 单一编排点按依赖序接线 10 项子系统 init.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_deferred_init() {
    // 10.7. 延迟子系统编排 (P-8 init 编排收口) ──────────────────────────
    // 单一编排点按依赖序接线 10 项子系统 init. 此前这 10 项挂在一个
    // `extern "C"` 孤儿入口 `sched_ops::scheduler_init` 内 (无生产调用者),
    // 后果是它们在生产环境**从未执行**: NUMA 拓扑 (SYS_GETCPU / SYS_MBIND 等
    // 已在 functions dispatch 接线却无拓扑可查), cgroup, PM, SGEG/TPM, CET,
    // Tickless, TimeSync, kexec, UEFI, 以及 tick_query 解耦桥 (P-1 恒返 0 的
    // 成因). 各项 init 均自带幂等守卫 (OnceCell / AtomicBool / is_initialized).
    //
    // 路径选择: 有 functions 安全门面的项一律走门面 (crate root 是唯一合法
    // 双向编排者), 使门面成为单一路径, 不再与 privileged 直调并存; cgroup /
    // numa / pm / sgeg 的 functions 侧只是 glob re-export 兼容层 (非门面),
    // 故直调 privileged 机制.
    //
    // 依赖序: PMM (步骤 2/5) → numa; Timer (7) / Scheduler (8) → tick_query /
    // cgroup / tickless / timesync; 驱动 (10-10.6) → pm / sgeg / kexec /
    // uefi; **必须早于下方 aarch64 `start_interval`** —— Generic Timer 一旦开跑,
    // tick 路径就会查 tickless 状态, 未初始化则退化分支不可逆.
    crate::privileged::tick_query::install_builtin_tick_query();
    crate::privileged::proc::cgroup::cgroup_init();
    crate::privileged::mm::numa_init(
        crate::privileged::mm::pmm_get_total_pages() * crate::privileged::mm::PAGE_SIZE,
        crate::privileged::glue::low_u32_from_usize(crate::privileged::config::MAX_CPUS),
    );
    crate::privileged::driver::pm_init(crate::privileged::glue::low_u32_from_usize(
        crate::privileged::config::MAX_CPUS,
    ));
    crate::privileged::sgeg::sgeg_init();
    crate::functions::proc::shadow_stack::init();
    crate::functions::timer::tickless::init(crate::privileged::glue::low_u32_from_usize(
        crate::privileged::config::MAX_CPUS,
    ));
    crate::functions::timer::time_sync::init();
    crate::functions::driver::kexec::init();
    // SIMPLIFIED: UEFI 系统表地址固定传 0 (= 无 UEFI 固件, runtime services 不启用);
    // multiboot2/U-Boot 引导链当前不传递 EFI system table, 影响面 = EG_UEFI 全部
    // 命令返回未初始化错误; 待 bootloader 接入 EFI 指针后从 boot_info 取真值.
    crate::functions::driver::uefi::init(0);
    crate::klog_boot_info!("Deferred subsystems initialized");
}

/// EGFS/根文件系统挂载 → aarch64 tick 开跑 → 跨核 TLB 失效探针.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_rootfs_and_probes() {
    // EGFS + 磁盘挂载 — BlockDevice 注册表自动发现多块磁盘 (支持 ATA/NVMe/virtio-blk).
    // 双架构真机路径 (D5): aarch64 经 virtio-blk (QEMU -M virt 主战场) 消费, 去 x86-only 门控;
    // 内核 boot 只挂载已安装 EGFS (有效 uberblock); 空盘/无有效根不写盘, 回落 ramfs
    // 救援/安装介质路径, 磁盘安装归用户态安装器.
    // 门控语义 (T1 G7): 真机路径 = not(any(kernel_test, host-test)).
    #[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
    {
        let force_memory = crate::privileged::boot::cmdline::get()
            .is_some_and(|c| c.contains_token(b"egfs.memory=1"));
        let egfs = crate::functions::fs::egfs::entry::get_egfs();
        if force_memory {
            // 安装器/救援介质必须独占块设备：内核启动阶段不得扫描、挂载或
            // 自动格式化任何目标磁盘，由用户态安装器显式选择并格式化目标盘。
            crate::klog_boot_info!("EGFS: memory mode forced by egfs.memory=1");
        } else {
            // 严格启动初始化: 只探测/挂载已有有效 uberblock 的磁盘, 不格式化空盘.
            egfs.init_existing_only();

            if egfs.is_disk_mode() {
                crate::functions::fs::egfs::entry::get_egfs()
                    .spa
                    .disk_present
                    .store(true, core::sync::atomic::Ordering::Release);
                // 已安装 EGFS 直接占根: 不再挂 ramfs 与 /disk 双树, 也不在
                // 内核里解包 cpio. 已安装盘直接读盘上 /init; 安装器介质用
                // egfs.memory=1 跳过本分支, 保留 ramfs 引导环境.
                let r = crate::functions::fs::api::vfs_mount_safe("/", "egfs");
                if r == 0 {
                    let n_drives = crate::functions::fs::egfs::entry::get_egfs()
                        .drives_discovered()
                        .len() as u64;
                    if n_drives > 1 {
                        crate::klog_boot_info!("EGFS mounted at / ({} drives)", n_drives);
                    } else {
                        crate::klog_boot_info!("EGFS mounted at / (disk)");
                    }
                } else {
                    crate::klog_boot_info!("EGFS mount failed (r={})", r);
                }
            } else if !egfs.drives_discovered().is_empty() {
                // 有盘但无有效 uberblock: 内核未写盘, 留空盘给安装器; 本次走 ramfs 救援.
                crate::klog_boot_info!(
                    "EGFS: running in memory mode (no valid installed root; disks untouched)"
                );
            } else {
                crate::klog_boot_info!("EGFS: running in memory mode (no disk)");
            }
        }
    }

    // 启动定时器 (延迟到所有子系统初始化完成后)
    #[cfg(target_arch = "aarch64")]
    {
        let interval = crate::privileged::arch::aarch64::exception::TIMER_INTERVAL_TICKS
            .load(core::sync::atomic::Ordering::Relaxed);
        crate::privileged::arch::aarch64::timer::start_interval(interval);
    }

    // 11-1. 运行期跨核 TLB 失效探针 (S-13) — 多核已上线 (interrupt_late_init
    // 完成 AP 启动) 且各子系统就绪后一次性自检, 进入用户态前完成.
    // 判别力来源与注入覆盖见 docs/plan/archive/tlb-shootdown-epoch.md §5 注入 3.
    #[cfg(all(feature = "kernel_selftest", target_arch = "x86_64"))]
    if !crate::privileged::mm::tlb_probe_selftest() {
        crate::klog_kern_warn!("[SMP] TLB probe FAILED — cross-core TLB invalidation unreliable");
    }
}

/// Syscall 子系统 → 进 Ring 3 前 canary 复核 → 首个用户进程.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn boot_syscall_and_launch() {
    crate::klog_boot_info!("Edgine initialized, entering user mode...");

    // 11. Syscall 子系统初始化 (必须在 interrupt_late_init 之后, launch_first_user_process 之前)
    // 11a. privileged 层: MSR/STAR/LSTAR 配置 + epoll 回调注册
    crate::privileged::syscall_init::syscall_init();
    // 11b. functions 层: 系统调用分发策略注册
    crate::functions::syscall::init();
    crate::klog_boot_info!("Syscall subsystem ready");

    // 11.5. 进入 Ring 3 前最终 boot 栈 canary 验证.
    // 内核初始化全程 (PMM→VMM→kmalloc→中断→调度→网络→VFS→驱动→syscall)
    // 均在 boot 栈上运行, 此处做最终溢出检测, 确保进入用户态前栈完整性.
    assert!(
        crate::privileged::proc::check_boot_stack_canary(),
        "[BOOT] stack canary corrupted before Ring 3 entry! \
         Boot stack overflow during kernel init sequence. \
         Stack size=128KB."
    );
    crate::klog_boot_info!("Boot stack canary verified (pre-Ring3)");

    // 11.6. 关闭 ISR 注册窗口: 所有驱动已完成 on_interrupt, 运行期表只读.
    crate::privileged::irqline::close_registration();

    // 12. Launch first user process

    report_lockdep_coverage();
    crate::functions::init::launch_first_user_process();

    // 不可达: launch_first_user_process 不会返回
}

/// 进用户态前打一条 lockdep 覆盖面读数行 (A-1 前置 ② 已裁: 接一个真实消费者).
///
/// 判据一律取**硬零**: `detected=false` / `violations=0` / 两个粘滞失效读数为 0 —— 任一非零
/// 就说明本轮启动路径要么真触发了锁序违规、要么检测面有损 (满表丢注册 / 持栈溢出), 而这两者
/// 过去都只是内核里无人读取的字段. 消费方 = `scripts/qemu_boot_test.sh` 的双架构断言.
///
/// 出货的默认 release 构建 (A-1 全量常开, 含 lockdep) 与 `debug_assertions` 构建里
/// `classes>0`, 同一硬零判据覆盖真正的检测期; 仅 `--no-default-features` 的 release 构建
/// 门控关闭, `classes=0` 且读数全零, 该行仍证明「读数在位且为零」.
///
/// 取值走 `functions::sync::lockdep` 安全代理 (docs/explain/ref-lock-order.md 记的即该路径) ——
/// 读数本身是纯策略侧的观测, 不必让启动编排直接握 privileged 内部接口.
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn report_lockdep_coverage() {
    use crate::functions::sync::lockdep;

    let stats = lockdep::stats();
    crate::klog_boot_info!(
        "[LOCKDEP] coverage classes={} violations={} detected={} acquire_ops={} new_edges={} \
         class_table_dropped={} held_stack_overflowed={}",
        lockdep::num_classes(),
        lockdep::num_violations(),
        lockdep::deadlock_detected(),
        stats.acquire_ops,
        stats.new_edges,
        stats.class_table_dropped,
        stats.held_stack_overflowed,
    );
}
