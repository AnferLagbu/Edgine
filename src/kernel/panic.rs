//! 内核 panic / `alloc_error` 崩溃路径.
//!
//! 从 `lib.rs` 拆出, 负责 panic handler、崩溃寄存器/串口/图形输出、停机恢复以及
//! `alloc_error` handler. 本模块仅在非 `host-test` 构建编译 (`host-test` 由 std 提供
//! panic/alloc 处理). 崩溃路径禁止分配内存, 统一走栈缓冲与 `CursorWriter`.

use core::panic::PanicInfo;
use core::sync::atomic::Ordering;

// B08-12: 以下符号仅 panic_handler/kernel_test 路径使用, host-test 下为死代码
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
