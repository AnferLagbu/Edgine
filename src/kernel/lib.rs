//! Edgine 内核 (纯 Rust 实现) — 框内核 (Framekernel)
//!
//! ## 架构概览 (Asterinas OSTD 范式)
//!
//! ```text
//! kernel/
//! ├── privileged/   # 【唯一 TCB / 唯一允许 unsafe】底层硬件基座
//! │   ├── arch/      架构特定 (GDT/IDT/APIC/MMU/GIC)
//! │   ├── boot/      引导协议 (Multiboot2/UEFI/...)
//! │   ├── cpu/       CPU 探测 (CPUID/MSR/TSC/缓存/拓扑)
//! │   ├── mm/        物理/虚拟内存 (PMM/VMM/Slab/Kmalloc)
//! │   ├── irq/       中断控制器底层
//! │   ├── idt/       中断描述符表
//! │   ├── dma/       DMA 引擎
//! │   ├── driver/    原生硬件驱动 (寄存器/时序)
//! │   ├── net/       网络硬件 + 协议栈
//! │   ├── fs/        文件系统底层 (VFS 抽象 + 块设备层)
//! │   ├── ipc/       IPC 底层 (内核态通道)
//! │   ├── sgeg/     身份/密码学硬件
//! │   ├── egdf/    设备框架底层
//! │   ├── freg/   弹性恢复底层
//! │   ├── console/   串口/终端硬件
//! │   ├── klog/      日志硬件输出
//! │   ├── config/    硬件相关配置
//! │   ├── smp/       多核支持
//! │   ├── lib/       底层工具
//! │   ├── link/      链接脚本
//! │   ├── mem_alloc/ 全局分配器 (P-71: 原名 alloc/, 避免与 `extern crate alloc` 同名)
//! │   ├── sync/      同步原语 TCB (11 子模块: spinlock/mutex/rwlock/rcu/atomic/seqlock/types/arch/once_lock/once_cell/irq_spinlock)
//! │   ├── proc/      进程管理 TCB (types/process/session/elf/api/scheduler/eevdf/cpu_queue/oomd/user_proc)
//! │   ├── sched/     调度器特质
//! │   ├── syscall/   系统调用底层
//! │   ├── timer/     时钟底层
//! │   ├── pci/       PCI 设备底层
//! │   ├── tests/     框架单元测试
//! │   └── frame.rs/vmspace.rs/usermode.rs/userctx.rs/userptr.rs
//! │     iomem.rs/ioport.rs/irqline.rs/dma_buf.rs/page_table.rs
//! │     cpu_local.rs/racy_cell.rs
//! │     net_socket.rs/sgeg_pwm.rs/proc_elf.rs/syscall_init.rs
//! │
//! └── functions/    # 【全 safe / #![deny(unsafe_code)]】业务层
//!     ├── driver/    设备驱动 safe wrapper
//!     ├── fs/        文件系统业务 (VFS + 4 FS 实现)
//!     ├── net/       网络业务 (socket)
//!     ├── ipc/       IPC 业务
//!     ├── proc/      进程子系统
//!     ├── sync/      同步原语业务封装
//!     ├── syscall/   系统调用分发
//!     ├── sgeg/     身份/密码学业务
//!     ├── egdf/    用户态驱动框架
//!     ├── freg/   弹性归因业务
//!     ├── console/   控制台业务 (functions 实际通过 privileged::console 复用)
//!     ├── klog/      日志业务 (functions 实际通过 privileged::klog 复用)
//!     └── ...
//! ```
//!
//! ## 设计理念
//!
//! - **TCB 收拢**: 所有 `unsafe` 与硬件裸操作集中于 `privileged/`
//! - **业务隔离**: `functions/` 全目录 `#![deny(unsafe_code)]`, 100% safe
//! - **类型安全**: 利用枚举、Option、Result 消除不安全代码
//! - **零成本抽象**: 关键路径性能与 C 版本相当
//! - **模块化**: 每个子系统独立可测试

// B08-12: 顶层约束按 host-test feature 门控 — host 编译 (std) 时剥离裸机专属约束:
// no_std → std (host-test 下启用 std 提供 panic/alloc handler); no_main → 测试 harness 提供 main;
// alloc_error_handler 为 no_std 专属 nightly feature, host-test 下 std 自带.
#![cfg_attr(not(feature = "host-test"), no_std)]
#![cfg_attr(not(feature = "host-test"), no_main)]
#![cfg_attr(not(feature = "host-test"), feature(alloc_error_handler))]
// I-09: 移除 `#![feature(asm)]`. nightly 1.97 中 `core::arch::asm!` 已稳定,
// 源码中所有 asm 调用已走 `core::arch::asm!`, 顶层 feature gate 不再需要.
// ============================================================================
// ✅ 全局警告抑制配置 (内核开发环境特有)
// ============================================================================

// 允许的警告类别 (符合 OS 内核开发最佳实践)

// I-09: 移除 `#![allow(stable_features)]` — 该 allow 仅用于 asm feature
// 声明, 已一并移除, 不再有 unstable 特性走 stable 路径.

// 1. 全局单例模式 - 内核中常见且必要
// 32个: TRUST_CHAIN, TOKEN_MANAGER 等全局可变静态

// 2. C 语言兼容性 - 与原有 C 代码保持一致的命名风格

// 4. FFI 边界 - C/Rust 互操作不可避免
// 3个: IrqSaveFlags, FFI 类型

// 5. 安全相关 - 已迁出 (2026-09-26 F9 裁决: 150+ 处冗余 unsafe 块全量清理, 移除 crate 级 allow(unused_unsafe))

// P-64 第十六批: clippy 族 crate 级豁免已全部撤销, 一律改码服从 lint.
// 历史条目与逐条理由见 docs/plan/net-e2e-tcp-echo-flakiness.md 的 P-64 变更历史.
// 无需豁免族的清理记录亦在该处 (如 unreadable_literal / large_stack_arrays / cast_ptr_alignment).

// B08-12 注: host-test (std) 下 alloc 经 extern prelude 可见, 此处无条件声明不会产生
// 重复 lang item — 之前观察到的 E0152 duplicate lang item 是 src/rust/.cargo/config.toml
// 的 build-std 配置在 src/rust 目录内运行时的假象 (host-tests 从仓库根/host-tests 构建时
// 不加载该 config). 门控掉 extern crate alloc 反而导致 std 模式下 alloc:: 路径不可解析.
extern crate alloc;

// B08-12: 全局分配器 (KernelAllocator) 为裸机专属 — host-test (std) 下禁用,
// 避免 Rust 全局分配 (含 std 自身初始化) 走内核 kmalloc → IrqSpinLock → cli (SIGSEGV).
#[cfg(not(feature = "host-test"))]
mod memory_allocator;
// ============================================================================
// 顶层声明: 两个子 crate 的再导出 + 跨层测试
// ============================================================================

// P-71: privileged 已独立为 `kernel-privileged` crate (TCB, 唯一允许 unsafe).
// 既有 `crate::privileged::…` 调用点零改写: 此处把子 crate 根重新导出为同名模块.
pub use kernel_privileged as privileged;

// P-71: privileged 导出宏的再导出 — 本 crate 的 `crate::klog_*!` / `crate::slog_*!`
// 调用点 (含 functions 子树) 继续成立.
pub use kernel_privileged::{
    arch, klog_boot_info, klog_err, klog_ffi, klog_kern_warn, klog_warn, slog, slog_crit,
    slog_debug, slog_err, slog_info, slog_warn,
};
// P-71: 测试注册宏仅随 privileged::tests 编译 (与被再导出宏的定义处门控同步).
#[cfg(any(feature = "kernel_test", feature = "host-test"))]
pub use kernel_privileged::register_tests_inner;

/// Functions 层 — 去特权 100% safe Rust (框内核架构)
///
/// P-71: functions 已独立为 `kernel-functions` crate; 此处重新导出为同名模块,
/// 使全仓 `crate::functions::…` / `kernel::functions::…` 路径零改写.
pub use kernel_functions as functions;

/// 跨层测试 (P-71 上移出 TCB): 同时依赖 privileged 与 functions 的用例载体.
///
/// `privileged` 独立成 crate 后不能再反向依赖 functions, 故这些用例改由本 crate 注册
/// 到同一 `privileged::tests::runner()`; 与 privileged 侧注册入口合并后执行集不变.
#[cfg(any(feature = "kernel_test", feature = "host-test"))]
pub mod kernel_tests;

// ============================================================================
// 启动子模块: 崩溃路径 / kernel_test 启动 / 真机启动编排
// ============================================================================

// B08-12: host-test 下 panic 由 std 提供, 内核 panic_handler 仅裸机/内核测试模式生效
#[cfg(not(feature = "host-test"))]
mod panic;

#[cfg(feature = "kernel_test")]
mod test_boot;

#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
mod boot;

/// 内核启动入口 (引导跳转目标).
///
/// 按依赖顺序初始化各子系统: `KLog` → Boot 栈 canary 校验 → 配置校验 →
/// 架构初始化 → 内存/进程/网络等子系统 → 进入用户态.
///
/// # Panics
/// Boot 栈 canary 校验失败 (栈溢出至栈底) 时立即 panic, 断言内核状态不可信.
#[unsafe(no_mangle)]
pub extern "C" fn kernel_init() {
    // 0. VGA 文本兜底控制台 — 必须是第一条语句.
    //
    // 真机上引导器可能没交可用线性帧缓冲 (BIOS `gfxpayload=text` / 无 VBE LFB /
    // 布局被拒), 此时 `display_init` 只会往串口写一行 warn 就继续无显示地跑;
    // 没有串口时 "内核崩了" 与 "显示关了" 在屏幕上是同一个现象 (全黑). 文本显存
    // (`0xB8000`, 直射区别名) 与帧缓冲/GPU 全部无关, 只要机器在 VGA 文本模式就能
    // 出字, 因此把它放在 klog 之前 —— klog 自举失败一类的极早期崩溃也看得见.
    // 帧缓冲控制台建立后 (`gfx_console_init`) 本控制台自动让位.
    #[cfg(target_arch = "x86_64")]
    crate::privileged::console::vga_text::init();

    // 0. KLog — 自举串口驱动, 必须先于所有子系统
    // SAFETY: `klog_init` 的契约是「先于任何日志输出、且只调用一次」。本块是
    // `kernel_init` 的首条语句, 引导器 (x86_64 `boot.asm` trampoline64_high /
    // aarch64 `entry.rs`) 单次跳入本入口, 此前无 klog 调用点; 串口硬件由该 fn
    // 自身 `serial_impl::serial_init()` 自举, 不依赖其它子系统已初始化。
    // (其 `# Safety` 段写「串口硬件就绪」与实装次序相反, 实质契约是单次性与次序。)
    unsafe {
        crate::privileged::klog::klog_init();
    }
    crate::klog_boot_info!("Edgine starting");

    // 0.05. Boot 栈 canary 验证 — 检测 trampoline → kernel_init 路径上的栈溢出.
    // canary 在 boot.asm trampoline64_high (x86_64) 或 entry.rs (aarch64) 写入 stack_bottom,
    // 若被覆盖则说明 boot 栈已溢出至栈底, 内核状态不可信, 立即 panic.
    assert!(
        crate::privileged::proc::check_boot_stack_canary(),
        "[BOOT] stack canary corrupted! Boot stack overflow detected. \
         Stack size=256KB, canary at stack_bottom was overwritten \
         during trampoline→kernel_init transition."
    );
    crate::klog_boot_info!("Boot stack canary verified");

    // 0.05. ConfigValidateHook 注册契约点 (DECISION-K 项 2: 机制 init 后立即注册策略)
    // 注册在 privileged config::init() 之前 — functions validate 依赖闭包轻 (smp/arch
    // 查询 + slog), 可极早注册; 未注册时 config::init() 跳过校验 + 日志 (启动增强,
    // 逻辑错误降级原则, 不 panic)。
    crate::functions::config::validate::register_default_config_validate_hook()
        .expect("config validate hook registered (kernel_init 早期契约点)");

    // 0.1. Config validation — 验证系统配置一致性
    // 必须在 klog_init 之后调用, 以便错误上报
    crate::privileged::config::init();
    crate::klog_boot_info!("Configuration validated");

    // 测试模式: 跳过常规初始化, 运行单元测试
    #[cfg(feature = "kernel_test")]
    test_boot::kernel_init_test_mode();

    // 1. Boot Info — 获取内存布局
    // 门控语义 (T1 G7 host 符号桩化): 真机路径 = not(any(kernel_test, host-test)),
    // kt/ht 同属"测试环境" (E-03 约定扩展). host-test 下不编译裸机引导链.
    #[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
    boot::kernel_init_boot();
}
