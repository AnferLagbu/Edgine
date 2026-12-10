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
// B08-12: 以下符号仅 panic_handler/kernel_test 路径使用, host-test 下为死代码
#[cfg(not(feature = "host-test"))]
use core::panic::PanicInfo;
#[cfg(not(feature = "host-test"))]
use core::sync::atomic::Ordering;
// B08-12: host-test 下 panic 由 std 提供, 内核 panic_handler 仅裸机/内核测试模式生效
#[cfg(not(feature = "host-test"))]
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crate::privileged::freg::PANIC_FLAG.store(true, Ordering::SeqCst);

    panic_print_location(info);

    // 修复 (TRACK-INIT-RING3-PANIC): 中断上下文 panic 时禁止分配内存.
    // 原实现 `alloc::format!` 分配 String → k_malloc → KernelHeap IrqSpinLock,
    // 若 panic 发生在 IRQ 上下文 (如中断路径内存分配) 会递归 panic → 跳 0x0 #UD.
    // 改用栈缓冲 CursorWriter (privileged::klog, 纯 core::fmt 不分配) 格式化消息.
    let mut msg_buf = [0u8; 256];
    let mut msg_cursor: usize = 0;
    let _ = core::fmt::write(
        &mut crate::privileged::klog::CursorWriter::new(&mut msg_buf, &mut msg_cursor),
        format_args!("{info}"),
    );
    let msg: &str = core::str::from_utf8(&msg_buf[..msg_cursor]).unwrap_or("PANIC (fmt failed)");
    let bytes = msg.as_bytes();
    let len = bytes.len().min(127);
    {
        let mut panic_msg = crate::privileged::freg::PANIC_MSG.lock();
        panic_msg[..len].copy_from_slice(&bytes[..len]);
        panic_msg[len] = 0;
    }

    let (regs, cr2, cr3_val) = panic_capture_registers();

    // 1. 串口输出崩溃信息
    panic_dump_serial(msg, &regs, cr2, cr3_val);

    // 2. 图形控制台输出崩溃信息
    panic_dump_gfx(msg, &regs, cr2, cr3_val);

    panic_halt();
}

/// 崩溃寄存器名表 (顺序与 `panic_capture_registers` 返回的索引一致).
#[cfg(not(feature = "host-test"))]
static REG_NAMES: [[u8; 4]; 16] = [
    *b"RAX ", *b"RBX ", *b"RCX ", *b"RDX ", *b"RSI ", *b"RDI ", *b"RBP ", *b"RSP ", *b"R8  ",
    *b"R9  ", *b"R10 ", *b"R11 ", *b"R12 ", *b"R13 ", *b"R14 ", *b"R15 ",
];

/// 输出 panic 位置 (`file:line`) — 静态字符串, 不分配, 栈/数据被破坏时仍可用.
#[cfg(not(feature = "host-test"))]
fn panic_print_location(info: &PanicInfo) {
    // 诊断 (TRACK-INIT-RING3-PANIC): 先直接输出 panic location (file:line),
    // 绕过 PanicInfo::Display 格式化 (其内部 slice 索引在栈/数据被破坏时
    // 可能递归 panic → 无法看到原始 panic 点). location 是静态字符串, 不分配.
    if crate::privileged::klog::KLOG_INIT.load(Ordering::Acquire)
        && let Some(loc) = info.location()
    {
        crate::privileged::klog::serial_write_bytes(b"\n[PANIC LOC] ");
        crate::privileged::klog::serial_write_bytes(loc.file().as_bytes());
        crate::privileged::klog::serial_write_bytes(b":");
        let mut line_buf = [0u8; 16];
        let mut idx = 16usize;
        let mut n = u64::from(loc.line());
        if n == 0 {
            line_buf[0] = b'0';
            idx = 0;
        } else {
            while n > 0 && idx > 0 {
                idx -= 1;
                line_buf[idx] = b'0' + (n % 10) as u8;
                n /= 10;
            }
        }
        crate::privileged::klog::serial_write_bytes(&line_buf[idx..]);
        crate::privileged::klog::serial_write_bytes(b"\n");
    }
}

/// 抓取崩溃现场寄存器 (仅 x86_64 走 asm, 其余架构保持零值) 与 CR2/CR3.
#[cfg(not(feature = "host-test"))]
fn panic_capture_registers() -> ([u64; 16], u64, u64) {
    // 先捕获寄存器状态 — 仅 x86_64 可从 asm 读取, 其余架构保持零值
    #[cfg(target_arch = "x86_64")]
    let mut regs: [u64; 16] = [0; 16];
    #[cfg(target_arch = "x86_64")]
    // SAFETY: 三段 asm 只做 `mov <out(reg)>, <GPR>` 的寄存器→局部数组搬运:
    // 不访存、不改标志、不压栈, 与 `nostack` + `preserves_flags` 一致; `regs`
    // 是本函数栈上 [u64; 16], 16 个 out(reg) 各绑定互不重叠的元素。读到的是
    // 汇编插入点的寄存器值 (编译器可重排), 只作崩溃取证的近似现场, 不参与控制流。
    unsafe {
        core::arch::asm!(
            "mov {0}, rax", "mov {1}, rbx", "mov {2}, rcx",
            "mov {3}, rdx", "mov {4}, rsi", "mov {5}, rdi",
            out(reg) regs[0], out(reg) regs[1], out(reg) regs[2],
            out(reg) regs[3], out(reg) regs[4], out(reg) regs[5],
            options(nostack, preserves_flags)
        );
        core::arch::asm!(
            "mov {0}, rbp", "mov {1}, rsp", "mov {2}, r8",
            "mov {3}, r9",  "mov {4}, r10", "mov {5}, r11",
            out(reg) regs[6], out(reg) regs[7], out(reg) regs[8],
            out(reg) regs[9], out(reg) regs[10], out(reg) regs[11],
            options(nostack, preserves_flags)
        );
        core::arch::asm!(
            "mov {0}, r12", "mov {1}, r13", "mov {2}, r14", "mov {3}, r15",
            out(reg) regs[12], out(reg) regs[13], out(reg) regs[14], out(reg) regs[15],
            options(nostack, preserves_flags)
        );
    }
    #[cfg(not(target_arch = "x86_64"))]
    let regs: [u64; 16] = [0; 16];
    // cr2/cr3 仅 x86_64 有对应寄存器, 其余架构保持 0
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `mov <reg>, cr2` / `mov <reg>, cr3` 是 CPL=0 特权指令。本函数唯一
    // 调用点是同文件 `#[panic_handler] fn panic`, 运行在内核态 (x86_64 ring 0),
    // 故不会 #GP; 两条 asm 只写本块内的局部 u64, 不访存、不改栈。
    let (cr2, cr3_val): (u64, u64) = unsafe {
        let mut cr2: u64 = 0;
        let mut cr3_val: u64 = 0;
        core::arch::asm!("mov {}, cr2", out(reg) cr2);
        core::arch::asm!("mov {}, cr3", out(reg) cr3_val);
        (cr2, cr3_val)
    };
    #[cfg(not(target_arch = "x86_64"))]
    let (cr2, cr3_val): (u64, u64) = (0, 0);

    (regs, cr2, cr3_val)
}

/// 崩溃串口输出: 消息 + 寄存器/CR2/CR3 十六进制 dump (每 4 个寄存器换行).
#[cfg(not(feature = "host-test"))]
fn panic_dump_serial(msg: &str, regs: &[u64; 16], cr2: u64, cr3_val: u64) {
    if crate::privileged::klog::KLOG_INIT.load(Ordering::Acquire) {
        crate::privileged::klog::serial_write_bytes(b"\n========== KERNEL PANIC ==========\n");
        crate::privileged::klog::serial_write_bytes(msg.as_bytes());
        crate::privileged::klog::serial_write_bytes(b"\n--- Register Dump ---\n");
        for i in 0..16 {
            crate::privileged::klog::serial_write_bytes(b"  ");
            crate::privileged::klog::serial_write_bytes(&REG_NAMES[i]);
            crate::privileged::klog::serial_write_bytes(b"= 0x");
            let mut hex_buf = [0u8; 16];
            let v = regs[i];
            for (d, item) in hex_buf.iter_mut().enumerate() {
                let nibble = ((v >> (60 - d * 4)) & 0xF) as u8;
                *item = if nibble < 10 {
                    b'0' + nibble
                } else {
                    b'a' + nibble - 10
                };
            }
            crate::privileged::klog::serial_write_bytes(&hex_buf);
            if i % 4 == 3 {
                crate::privileged::klog::serial_write_bytes(b"\n");
            }
        }
        crate::privileged::klog::serial_write_bytes(b"  CR2= 0x");
        for d in 0..16 {
            let nibble = ((cr2 >> (60 - d * 4)) & 0xF) as u8;
            crate::privileged::klog::serial_write_bytes(&[if nibble < 10 {
                b'0' + nibble
            } else {
                b'a' + nibble - 10
            }]);
        }
        crate::privileged::klog::serial_write_bytes(b"  CR3= 0x");
        for d in 0..16 {
            let nibble = ((cr3_val >> (60 - d * 4)) & 0xF) as u8;
            crate::privileged::klog::serial_write_bytes(&[if nibble < 10 {
                b'0' + nibble
            } else {
                b'a' + nibble - 10
            }]);
        }
        crate::privileged::klog::serial_write_bytes(b"\n===================================\n");
    }
}

/// 崩溃图形控制台输出: 消息 + 寄存器/CR2/CR3 (逐行经 `CursorWriter`, 不分配).
#[cfg(not(feature = "host-test"))]
fn panic_dump_gfx(msg: &str, regs: &[u64; 16], cr2: u64, cr3_val: u64) {
    crate::privileged::console::gfx_console_panic_reclaim(msg);
    crate::privileged::console::gfx_console_panic_write("\n--- Register Dump ---\n");
    for i in 0..16 {
        let mut buf = [0u8; 64];
        let mut cursor: usize = 0;
        write_hex_to_buf(&mut buf, &mut cursor, regs[i]);
        // 修复 (TRACK-INIT-RING3-PANIC): 原 `alloc::format!` 在中断上下文 panic
        // 时分配内存 → 递归 panic → 栈破坏. 改用栈缓冲 CursorWriter (不分配).
        let mut line_buf = [0u8; 64];
        let mut line_cur = 0usize;
        let _ = core::fmt::write(
            &mut crate::privileged::klog::CursorWriter::new(&mut line_buf, &mut line_cur),
            format_args!(
                "  {} = {}\n",
                core::str::from_utf8(&REG_NAMES[i]).unwrap_or("?? "),
                core::str::from_utf8(&buf[..cursor]).unwrap_or("?")
            ),
        );
        let line = core::str::from_utf8(&line_buf[..line_cur]).unwrap_or("?\n");
        crate::privileged::console::gfx_console_panic_write(line);
    }
    {
        let mut cr2_str = [0u8; 32];
        let mut cur: usize = 0;
        write_hex_to_buf(&mut cr2_str, &mut cur, cr2);
        let mut line_buf = [0u8; 40];
        let mut line_cur = 0usize;
        let _ = core::fmt::write(
            &mut crate::privileged::klog::CursorWriter::new(&mut line_buf, &mut line_cur),
            format_args!(
                "  CR2= {}\n",
                core::str::from_utf8(&cr2_str[..cur]).unwrap_or("?")
            ),
        );
        let line = core::str::from_utf8(&line_buf[..line_cur]).unwrap_or("?\n");
        crate::privileged::console::gfx_console_panic_write(line);
        let mut cr3_str = [0u8; 32];
        let mut c3: usize = 0;
        write_hex_to_buf(&mut cr3_str, &mut c3, cr3_val);
        let mut line_buf2 = [0u8; 40];
        let mut line_cur2 = 0usize;
        let _ = core::fmt::write(
            &mut crate::privileged::klog::CursorWriter::new(&mut line_buf2, &mut line_cur2),
            format_args!(
                "  CR3= {}\n",
                core::str::from_utf8(&cr3_str[..c3]).unwrap_or("?")
            ),
        );
        let line2 = core::str::from_utf8(&line_buf2[..line_cur2]).unwrap_or("?\n");
        crate::privileged::console::gfx_console_panic_write(line2);
    }
}

/// 崩溃后停机/恢复: x86_64 触发 `int 0x82` 走 FREG 恢复; aarch64 尝试域回滚后 `wfi`.
#[cfg(not(feature = "host-test"))]
fn panic_halt() -> ! {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `int 0x82` 是 FREG 恢复向量, `options(noreturn)` 成立的前提是:
    // IDT 的 0x82 处理器 (`idt/table.rs` 的 `handle_recovery_vector`) 在 `iretq`
    // 之前把异常帧 RIP 重定向到 `freg::freg_halt_loop`, 故控制流不会回到本 asm
    // 之后 —— panic 上下文不可恢复执行, 恢复成功也只代表一致性已回到快照.
    unsafe {
        core::arch::asm!("int 0x82", options(noreturn));
    }
    #[cfg(target_arch = "aarch64")]
    {
        // AArch64 FREG恢复: 直接调用恢复逻辑进行域回滚
        unsafe extern "C" {
            fn recovery_try_recover_from_idt() -> i32;
        }
        // SAFETY: 该 extern 声明的符号定义在本镜像内: `freg/api.rs` 的
        // `#[unsafe(no_mangle)] pub extern "C" fn recovery_try_recover_from_idt() -> i32`,
        // 签名 (无参, 返回 i32) 与声明逐字一致, 无 ABI 错配或悬垂符号。它可在 panic
        // 上下文调用: 入口 `RECOVERY_ATTEMPTED.swap` 挡重入, 管理器用 `try_lock`
        // (忙则返回 -3 而不阻塞), `PANIC_MSG` 锁在调用方 `panic` 的作用域内已释放
        // ⇒ 无自死锁。返回 >=0 表示域已回滚到一致快照。
        let result = unsafe { recovery_try_recover_from_idt() };
        if result >= 0 {
            // 域状态已回滚到一致快照, 记录恢复事件
            crate::privileged::klog::serial_write_bytes(
                b"\n[RECOVERY] FREG-stack: domain rolled back\n",
            );
            crate::privileged::freg::PANIC_FLAG.store(false, core::sync::atomic::Ordering::SeqCst);
        } else {
            crate::privileged::klog::serial_write_bytes(
                b"\n[RECOVERY] FREG-stack: recovery failed, halting\n",
            );
        }
        loop {
            // SAFETY: `wfi` 是 EL1 可执行的等待中断指令, 只让本核进入低功耗态,
            // 不访存、不改通用寄存器; 未声明 options 属保守默认 (编译器按可能改
            // 内存/标志处理), 不构成额外风险。外层 `loop` 保证被唤醒后仍停在停机态。
            unsafe {
                core::arch::asm!("wfi");
            }
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    loop {
        unsafe {
            core::arch::asm!("wfi");
        }
    }
}

// B08-12: 仅 panic_handler 使用, host-test 下为死代码
#[cfg(not(feature = "host-test"))]
fn write_hex_to_buf(buf: &mut [u8], cursor: &mut usize, value: u64) {
    for d in 0..16 {
        if *cursor >= buf.len() {
            break;
        }
        let nibble = ((value >> (60 - d * 4)) & 0xF) as u8;
        buf[*cursor] = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + nibble - 10
        };
        *cursor += 1;
    }
}

#[cfg(not(test))]
// B08-12: host-test 下 std 自带 alloc error handler, 内核版仅裸机/内核测试模式生效
#[cfg(not(feature = "host-test"))]
#[alloc_error_handler]
fn alloc_error(layout: alloc::alloc::Layout) -> ! {
    panic!("Allocation error: {layout:?}");
}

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
    kernel_init_test_mode();

    // 1. Boot Info — 获取内存布局
    // 门控语义 (T1 G7 host 符号桩化): 真机路径 = not(any(kernel_test, host-test)),
    // kt/ht 同属"测试环境" (E-03 约定扩展). host-test 下不编译裸机引导链.
    #[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
    kernel_init_boot();
}

/// 测试模式启动路径: 只初始化测试所需机制子系统, 跑完单元测试即 QEMU 退出.
#[cfg(feature = "kernel_test")]
fn kernel_init_test_mode() {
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

/// 真机启动路径: 按依赖序推进各子系统, 最后进入用户态 (不返回).
#[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
fn kernel_init_boot() {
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
    // 空盘由内核自格式化 (egfs 无有效 uberblock 即 format), 故无需 host mkfs 工具.
    // 门控语义 (T1 G7): 真机路径 = not(any(kernel_test, host-test)).
    #[cfg(not(any(feature = "kernel_test", feature = "host-test")))]
    {
        let egfs = crate::functions::fs::egfs::entry::get_egfs();
        // init() 会自动扫描所有块设备, 发现 Edgine 签名的磁盘并挂载
        egfs.init();

        if egfs.is_disk_mode() {
            crate::functions::fs::egfs::entry::get_egfs()
                .spa
                .disk_present
                .store(true, core::sync::atomic::Ordering::Release);
            // 引导根恒为 ramfs/initramfs (Linux 式): EGFS 只挂非根挂载点 /disk, 由用户态
            // init 经 pivot_root 切进去. 抢占 "/" 会让随后的 ramfs 挂载撞 AlreadyExists,
            // initramfs 解包与 /init 读取全部落空 ⇒ 带盘反而进不了用户态.
            // 用安全接口 (自动 NUL 终止); 原 b"/".as_ptr() / b"egfs".as_ptr() 无终止符,
            // ptr_to_str 越界读 → fs_name 非 "egfs" → from_name Unknown → -EOPNOTSUPP(潜藏 bug).
            let r = crate::functions::fs::api::vfs_mount_safe("/disk", "egfs");
            if r == 0 {
                let n_drives = crate::functions::fs::egfs::entry::get_egfs()
                    .drives_discovered
                    .lock()
                    .len() as u64;
                if n_drives > 1 {
                    crate::klog_boot_info!("EGFS mounted at /disk ({} drives)", n_drives);
                } else {
                    crate::klog_boot_info!("EGFS mounted at /disk (disk)");
                }
                // D5-g: 盘上首启把载体全量安装到 /disk, 用户态 init 切根后才有可执行体.
                // 放在挂载成功之后、ramfs 挂根之前: /disk 前缀已可被 find_mount 命中,
                // 与引导根是否就位无关 (最长前缀匹配不要求 "/" 先挂).
                crate::functions::init::install_disk_root();
            } else {
                crate::klog_boot_info!("EGFS mount failed (r={})", r);
            }
        } else {
            crate::klog_boot_info!("EGFS: running in memory mode (no disk)");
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
