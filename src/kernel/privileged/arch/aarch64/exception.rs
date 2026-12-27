//! `AArch64` 异常向量表 (Exception Vector Table)
//!
//! ARMv8-A 异常级别 EL1 (内核) 异常向量表。
//! 每个异常类型有 4 个入口: 同异常级别使用 `SP_EL0/SP_ELx`, 不同异常级别使用 `SP_EL0/SP_ELx`。
//! 本文件 cast 多为异常返回码/中断号转换, 硬件已知安全.
//!
//! 向量表布局 (`VBAR_EL1)`:
//! | 偏移 | 类型 | 级别 | 说明 |
//! |------|------|------|------|
//! | +0x000 | Synchronous | EL1t | current EL, SP_EL0 |
//! | +0x080 | IRQ | EL1t | — |
//! | +0x100 | FIQ | EL1t | — |
//! | +0x180 | SError | EL1t | — |
//! | +0x200 | Synchronous | EL1h | current EL, SP_ELx |
//! | +0x280 | IRQ | EL1h | — |
//! | +0x300 | FIQ | EL1h | — |
//! | +0x380 | SError | EL1h | — |
//! | +0x400 | Synchronous | EL0 in AArch64 | — |
//! | +0x480 | IRQ | EL0 in AArch64 | — |
//! | +0x500 | FIQ | EL0 in AArch64 | — |
//! | +0x580 | SError | EL0 in AArch64 | — |
//! | +0x600 | Synchronous | EL0 in AArch32 | — |
//! | +0x680 | IRQ | EL0 in AArch32 | — |
//! | +0x700 | FIQ | EL0 in AArch32 | — |
//! | +0x780 | SError | EL0 in AArch32 | — |

use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};

/// 定时器中断间隔 (ticks), 在 boot 时由 `timer::init()` 设置
pub static TIMER_INTERVAL_TICKS: AtomicU64 = AtomicU64::new(0);

// ============================================================================
// 异常向量表 (global_asm)
// ============================================================================

global_asm!(
    r#"
// ============================================================
// AArch64 异常向量表 (VBAR_EL1, 每个入口 32 条指令 = 128 bytes)
// ARM 要求向量表按 2KB (2048 bytes) 对齐
//
// 关键设计: 每个 128-byte 槽位只放一条 b 指令跳转到外部 handler,
// 确保所有 16 个入口精确处于 VBAR + idx*128 偏移处, 不会溢出错位。
// ============================================================
.section .vectors, "ax"
.balign 2048
.global exception_vector_table
exception_vector_table:

// -------- EL1t: 当前 EL, 使用 SP_EL0 --------
.balign 128
    b   unexpected_exception       // curr_el_sp0_sync
.balign 128
    b   unexpected_exception       // curr_el_sp0_irq
.balign 128
    b   unexpected_exception       // curr_el_sp0_fiq
.balign 128
    b   unexpected_exception       // curr_el_sp0_serror

// -------- EL1h: current EL with SP_ELx (标准内核路径) --------
.balign 128
    b   handle_el1h_sync           // curr_el_spx_sync
.balign 128
    b   handle_el1h_irq            // curr_el_spx_irq
.balign 128
    b   unexpected_exception       // curr_el_spx_fiq
.balign 128
    b   unexpected_exception       // curr_el_spx_serror

// -------- EL0 in AArch64 --------
.balign 128
    b   handle_el0_sync            // lower_el_aarch64_sync
.balign 128
    b   handle_el0_irq             // lower_el_aarch64_irq
.balign 128
    b   unexpected_exception       // lower_el_aarch64_fiq
.balign 128
    b   unexpected_exception       // lower_el_aarch64_serror

// -------- EL0 in AArch32 (未使用) --------
.balign 128
    b   unexpected_exception       // lower_el_aarch32_sync
.balign 128
    b   unexpected_exception       // lower_el_aarch32_irq
.balign 128
    b   unexpected_exception       // lower_el_aarch32_fiq
.balign 128
    b   unexpected_exception       // lower_el_aarch32_serror

// ============================================================
// Handler code (位于向量表外部, 不受 128-byte 槽位限制)
// ============================================================

// -------- EL1h 同步异常处理 --------
handle_el1h_sync:
    sub  sp, sp, #(8 * 35)
    stp  x0, x1, [sp, #(8 * 0)]
    stp  x2, x3, [sp, #(8 * 2)]
    stp  x4, x5, [sp, #(8 * 4)]
    stp  x6, x7, [sp, #(8 * 6)]
    stp  x8, x9, [sp, #(8 * 8)]
    stp  x10, x11, [sp, #(8 * 10)]
    stp  x12, x13, [sp, #(8 * 12)]
    stp  x14, x15, [sp, #(8 * 14)]
    stp  x16, x17, [sp, #(8 * 16)]
    stp  x18, x19, [sp, #(8 * 18)]
    stp  x20, x21, [sp, #(8 * 20)]
    stp  x22, x23, [sp, #(8 * 22)]
    stp  x24, x25, [sp, #(8 * 24)]
    stp  x26, x27, [sp, #(8 * 26)]
    stp  x28, x29, [sp, #(8 * 28)]
    str  x30, [sp, #(8 * 30)]

    mrs  x0, elr_el1
    mrs  x1, spsr_el1
    stp  x0, x1, [sp, #(8 * 31)]
    mov  x1, sp
    add  x1, x1, #(8 * 35)
    str  x1, [sp, #(8 * 33)]

    mov  x0, sp
    bl   sync_exception_handler

    // P-32 修复 (ERET-return-window): 同 handle_el1h_irq —— 屏蔽异步异常,
    // 防其在 `msr elr/spsr` 与 `ERET` 之间覆写 ELR_EL1/SPSR_EL1.
    msr  daifset, #0xf

    ldr  x30, [sp, #(8 * 30)]
    ldp  x0, x1, [sp, #(8 * 31)]
    msr  elr_el1, x0
    msr  spsr_el1, x1
    ldp  x0, x1, [sp, #(8 * 0)]
    ldp  x2, x3, [sp, #(8 * 2)]
    ldp  x4, x5, [sp, #(8 * 4)]
    ldp  x6, x7, [sp, #(8 * 6)]
    ldp  x8, x9, [sp, #(8 * 8)]
    ldp  x10, x11, [sp, #(8 * 10)]
    ldp  x12, x13, [sp, #(8 * 12)]
    ldp  x14, x15, [sp, #(8 * 14)]
    ldp  x16, x17, [sp, #(8 * 16)]
    ldp  x18, x19, [sp, #(8 * 18)]
    ldp  x20, x21, [sp, #(8 * 20)]
    ldp  x22, x23, [sp, #(8 * 22)]
    ldp  x24, x25, [sp, #(8 * 24)]
    ldp  x26, x27, [sp, #(8 * 26)]
    ldp  x28, x29, [sp, #(8 * 28)]
    add  sp, sp, #(8 * 35)
    eret

// -------- EL1h IRQ handler --------
handle_el1h_irq:
    sub  sp, sp, #(8 * 35)
    stp  x0, x1, [sp, #(8 * 0)]
    stp  x2, x3, [sp, #(8 * 2)]
    stp  x4, x5, [sp, #(8 * 4)]
    stp  x6, x7, [sp, #(8 * 6)]
    stp  x8, x9, [sp, #(8 * 8)]
    stp  x10, x11, [sp, #(8 * 10)]
    stp  x12, x13, [sp, #(8 * 12)]
    stp  x14, x15, [sp, #(8 * 14)]
    stp  x16, x17, [sp, #(8 * 16)]
    stp  x18, x19, [sp, #(8 * 18)]
    stp  x20, x21, [sp, #(8 * 20)]
    stp  x22, x23, [sp, #(8 * 22)]
    stp  x24, x25, [sp, #(8 * 24)]
    stp  x26, x27, [sp, #(8 * 26)]
    stp  x28, x29, [sp, #(8 * 28)]
    str  x30, [sp, #(8 * 30)]

    mrs  x0, elr_el1
    mrs  x1, spsr_el1
    stp  x0, x1, [sp, #(8 * 31)]
    mov  x1, sp
    add  x1, x1, #(8 * 35)
    str  x1, [sp, #(8 * 33)]

    mov  x0, sp
    bl   irq_handler

    // P-32 根因修复 (ERET-return-window 竞态): `irq_handler` 子树 (do_softirq 开
    // 中断 / run_pending_resched 上下文切换) 可能使本 handler 返回时 PSTATE.I 处于
    // 放行态. 若在下方 `msr elr_el1/spsr_el1` 与 `ERET` 之间再进来一条异步异常,
    // 硬件会把刚写好的 ELR_EL1/SPSR_EL1 覆写成嵌套现场 ⇒ 外层 `ERET` 返回错误
    // 上下文 → illegal ERET 级联 (实测崩溃 PC 恒落此窗口). 返回序列全程屏蔽异步
    // 异常, 挂起项留待 `ERET` 依 SPSR 恢复放行后投递.
    msr  daifset, #0xf

    ldr  x30, [sp, #(8 * 30)]
    ldp  x0, x1, [sp, #(8 * 31)]
    msr  elr_el1, x0
    msr  spsr_el1, x1
    ldp  x0, x1, [sp, #(8 * 0)]
    ldp  x2, x3, [sp, #(8 * 2)]
    ldp  x4, x5, [sp, #(8 * 4)]
    ldp  x6, x7, [sp, #(8 * 6)]
    ldp  x8, x9, [sp, #(8 * 8)]
    ldp  x10, x11, [sp, #(8 * 10)]
    ldp  x12, x13, [sp, #(8 * 12)]
    ldp  x14, x15, [sp, #(8 * 14)]
    ldp  x16, x17, [sp, #(8 * 16)]
    ldp  x18, x19, [sp, #(8 * 18)]
    ldp  x20, x21, [sp, #(8 * 20)]
    ldp  x22, x23, [sp, #(8 * 22)]
    ldp  x24, x25, [sp, #(8 * 24)]
    ldp  x26, x27, [sp, #(8 * 26)]
    ldp  x28, x29, [sp, #(8 * 28)]
    add  sp, sp, #(8 * 35)
    eret

// -------- EL0 sync handler (SVC / 数据异常) --------
// 入口时刻 (TTBR0 = 用户表, TTBR1 = tramp 表) 内核栈**不可达** —— 其 VA 在高半区,
// 故必须**先切两条 TTBR 再压帧**. 本段位于 .vectors (高半区) ⇒ 切表后取指不受影响.
// 切表序列需 2 个 scratch 寄存器 (x3/x4), 而此刻 x0-x30 全是用户态活跃值 (帧尚未
// 落栈), 故先借 TPIDRRO_EL0 (EL1 可写 / EL0 只读, 内核无用途; `msr` 不消耗 GPR)
// 中转用户 x3. 本核 KPTI 槽基址由 TPIDR_EL1 提供 (上电路径按核绑定, 见
// `mm/kpti_aarch64.rs::kpti_bind_cpu`), 槽页在 trampoline 表内恒可达.
handle_el0_sync:
    msr  tpidrro_el0, x3                // 中转保住用户 x3
    mrs  x3, tpidr_el1                  // x3 ← 本核 KPTI 槽基址 (用户 x3 已在 TPIDRRO)
    str  x4, [x3, #8]                   // tramp_save0 ← 用户 x4
    mrs  x4, tpidrro_el0
    str  x4, [x3, #16]                  // tramp_save1 ← 用户 x3
    msr  tpidrro_el0, xzr               // 清中转 (防 EL0 经 TPIDRRO_EL0 读内核残留)

    // 第一步: 切空内核根 (TTBR0, ASID 0) + 完整内核 TTBR1 (ASID 0). 这是**读取
    // 保留槽的前提** —— A-2b 后 kernel_ttbr0 是空根，不再承载低恒等；内核映像/
    // 栈/页表只经 TTBR1 高别名可达，TTBR0 仅用于随后精化为本进程 EL1 视图.
    // TM-2: 用户页表携带非零 ASID，与内核 ASID 0 / tramp ASID 255 隔离，切表
    // 无需 `tlbi vmalle1is`（不同 ASID 的 TLB 项互不命中）.
    mrs  x4, ttbr0_el1                  // 旧 TTBR0 = 用户页表（含 ASID）
    str  x4, [x3, #0]                   // 本核 user_ttbr0（完整 TTBR0 值）
    // kernel_ttbr0 / kernel_ttbr1 属 boot 期只读单实例全局量 (x4 兼作基址与取值).
    adrp x4, {kpti_globals}
    add  x4, x4, #:lo12:{kpti_globals}
    ldr  x4, [x4, #16]                  // kernel_ttbr0 (裸根, ASID 0)
    cbz  x4, 1f
    dsb  ish
    msr  ttbr0_el1, x4
    isb
1:
    adrp x4, {kpti_globals}
    add  x4, x4, #:lo12:{kpti_globals}
    ldr  x4, [x4, #8]                   // kernel_ttbr1 (裸根, ASID 0)
    cbz  x4, 2f
    dsb  ish
    msr  ttbr1_el1, x4
    isb
2:
    ldr  x4, [x3, #8]                   // 取回用户 x4
    ldr  x3, [x3, #16]                  // 取回用户 x3

    // 第二步: 落异常帧 (280 字节). 此刻内核栈已可达 (见上), 帧内为真实用户值.
    sub  sp, sp, #(8 * 35)
    stp  x0, x1, [sp, #(8 * 0)]
    stp  x2, x3, [sp, #(8 * 2)]
    stp  x4, x5, [sp, #(8 * 4)]
    stp  x6, x7, [sp, #(8 * 6)]
    stp  x8, x9, [sp, #(8 * 8)]
    stp  x10, x11, [sp, #(8 * 10)]
    stp  x12, x13, [sp, #(8 * 12)]
    stp  x14, x15, [sp, #(8 * 14)]
    stp  x16, x17, [sp, #(8 * 16)]
    stp  x18, x19, [sp, #(8 * 18)]
    stp  x20, x21, [sp, #(8 * 20)]
    stp  x22, x23, [sp, #(8 * 22)]
    stp  x24, x25, [sp, #(8 * 24)]
    stp  x26, x27, [sp, #(8 * 26)]
    stp  x28, x29, [sp, #(8 * 28)]
    str  x30, [sp, #(8 * 30)]

    mrs  x0, elr_el1
    mrs  x1, spsr_el1
    stp  x0, x1, [sp, #(8 * 31)]
    mrs  x1, sp_el0
    str  x1, [sp, #(8 * 33)]

    // 第三步: TTBR0 精化为**本进程 EL1 视图** (方案 S3). 用户表**保留槽 index 1**
    // 存有视图根物理地址, 只写地址不置 bits[1:0] ⇒ 硬件视为无效描述符 (该 VA 段
    // 保持未映射), 软件却可直接读出. 视图 = 用户半区 (进程页可达), 供 copy_from_user
    // 等直接解引用用户裸指针; 内核镜像/栈经 TTBR1 高半区可达, 不在本视图内 (L1-05).
    // 保留槽为 0 (视图未建) 时保持完整内核表 —— 退化为旧行为.
    // TM-2: user_ttbr0 保存完整 TTBR0 值（PA | ASID）；读保留槽前必须剥离高
    // 16 位 tag（否则别名地址错误），读出视图根后再与同一用户 ASID 打包写回,
    // 避免切换视图时丢掉 ASID 或误刷全量 TLB.
    mrs  x3, tpidr_el1                  // x3 ← 本核 KPTI 槽基址
    ldr  x2, [x3, #0]                   // 本核 user_ttbr0（PA | ASID）
    lsr  x6, x2, #48
    lsl  x6, x6, #48                    // x6 = 用户 ASID tag (bits 63:48)
    movz x7, #0xF000
    movk x7, #0xFFFF, lsl #16
    movk x7, #0xFFFF, lsl #32           // x7 = 0x0000_FFFF_FFFF_F000
    and  x2, x2, x7                     // x2 = 用户根 PA（剥离 ASID）
    // 用户表所在物理页经**高半区别名**读取 (此刻 TTBR1 已是完整内核表):
    // 表链接于高半区后, TTBR0 恒等面不再保证覆盖该 PA, 别名面则恒可达.
    movz x5, #0xFFFF, lsl #48
    add  x2, x2, x5                     // x2 = 别名地址 (仅用于读, 值仍为 PA)
    ldr  x4, [x2, #8]                   // 保留槽 = 视图根 PA
    cbz  x4, 3f
    and  x4, x4, x7
    orr  x4, x4, x6                     // 视图根 | 同一用户 ASID
    dsb  ish
    msr  ttbr0_el1, x4
    isb
3:

    // 检查 ESR_EL1.EC 判断异常类型
    mrs  x0, esr_el1
    lsr  x0, x0, #26        // EC = ESR[31:26]
    cmp  x0, #0x15          // SVC from AArch64
    beq  handle_svc

    // 其他 EL0 同步异常 → sync_exception_handler
    mov  x0, sp
    bl   sync_exception_handler
    b    el0_return

handle_svc:
    // SVC #0: x8 = Linux syscall 号, x0-x5 = 参数 (与下方 `svc_handler` 的读取一致)
    mov  x0, sp             // x0 = ExceptionFrame*
    bl   svc_handler

    // 把返回值存入帧内 x0
    str  x0, [sp, #(8 * 0)]
    // fallthrough → el0_return

// -------- EL0 统一出口: 切回 (用户表 + tramp 表) 后 eret --------
// 必须在高半区 (.vectors) 内切 TTBR0 —— 切换后低半区代码即不可取指.
// 切表后内核栈即不可达 (其 VA 在高半区), 故**先**把帧读回; 唯独 x3/x4 (切表序列
// 的 scratch) 先暂存进全局量槽, 切表后再从 (tramp 表映射的) 全局量页取回.
el0_return:
    mrs  x3, tpidr_el1                  // x3 ← 本核 KPTI 槽基址
    ldr  x4, [sp, #(8 * 4)]
    str  x4, [x3, #8]                   // tramp_save0 ← 帧内用户 x4
    ldr  x4, [sp, #(8 * 3)]
    str  x4, [x3, #16]                  // tramp_save1 ← 帧内用户 x3

    // 恢复除 x3/x4 外的全部寄存器 (此刻内核栈仍可达).
    ldr  x1, [sp, #(8 * 33)]
    msr  sp_el0, x1
    // P-32 修复 (ERET-return-window): `msr elr/spsr` 到末尾 `ERET` 之间夹着
    // KPTI 切表 / tlbi 的长窗口; svc / el0_irq 子树 (do_softirq) 若令 PSTATE.I 放行,
    // 期间进来的异步异常会覆写 ELR_EL1/SPSR_EL1 ⇒ 返回用户错乱. 全程屏蔽,
    // `ERET` 依用户 SPSR (I 放行) 自动恢复.
    msr  daifset, #0xf
    ldr  x30, [sp, #(8 * 30)]
    ldp  x0, x1, [sp, #(8 * 31)]
    msr  elr_el1, x0
    msr  spsr_el1, x1
    ldp  x0, x1, [sp, #(8 * 0)]
    ldr  x2, [sp, #(8 * 2)]
    ldr  x5, [sp, #(8 * 5)]
    ldp  x6, x7, [sp, #(8 * 6)]
    ldp  x8, x9, [sp, #(8 * 8)]
    ldp  x10, x11, [sp, #(8 * 10)]
    ldp  x12, x13, [sp, #(8 * 12)]
    ldp  x14, x15, [sp, #(8 * 14)]
    ldp  x16, x17, [sp, #(8 * 16)]
    ldp  x18, x19, [sp, #(8 * 18)]
    ldp  x20, x21, [sp, #(8 * 20)]
    ldp  x22, x23, [sp, #(8 * 22)]
    ldp  x24, x25, [sp, #(8 * 24)]
    ldp  x26, x27, [sp, #(8 * 26)]
    ldp  x28, x29, [sp, #(8 * 28)]
    add  sp, sp, #(8 * 35)

    // 切回 (用户表 + tramp 表). tramp_ttbr1 属 boot 期只读单实例全局量;
    // user_ttbr0 取自本核槽 (TPIDR_EL1 寻址). 本段位于 .vectors (高半区)
    // ⇒ 切换后取指不受影响; 仅用 x4 作 scratch (用户 x3/x4 已入暂存槽).
    adrp x4, {kpti_globals}
    add  x4, x4, #:lo12:{kpti_globals}
    ldr  x4, [x4, #0]                   // tramp_ttbr1 (切 TTBR1 前必须读出)
    cbz  x4, 3f
    dsb  ish
    msr  ttbr1_el1, x4
    isb
3:
    ldr  x4, [x3, #0]                   // 本核 user_ttbr0
    cbz  x4, 4f
    dsb  ish
    msr  ttbr0_el1, x4
    isb
4:
    // TM-2: 用户 ASID 与 tramp ASID 255 / 内核 ASID 0 隔离，切表无需全量失效.
    // 取回用户 x3/x4: 本核槽页经 tramp 表仍可达 (x3 尚为本核槽基址).
    ldr  x4, [x3, #8]
    ldr  x3, [x3, #16]
    eret

// -------- EL0 IRQ handler --------
handle_el0_irq:
    // KPTI 入口: 与 handle_el0_sync 同构 (先切两条 TTBR 再压帧; x3/x4 经
    // TPIDRRO_EL0 中转存入本核槽暂存槽; 本核槽基址由 TPIDR_EL1 提供).
    msr  tpidrro_el0, x3                // 中转保住用户 x3
    mrs  x3, tpidr_el1                  // x3 ← 本核 KPTI 槽基址
    str  x4, [x3, #8]                   // tramp_save0 ← 用户 x4
    mrs  x4, tpidrro_el0
    str  x4, [x3, #16]                  // tramp_save1 ← 用户 x3
    msr  tpidrro_el0, xzr               // 清中转

    mrs  x4, ttbr0_el1                  // 旧 TTBR0 = 用户页表（含 ASID）
    str  x4, [x3, #0]                   // 本核 user_ttbr0（完整 TTBR0 值）
    adrp x4, {kpti_globals}
    add  x4, x4, #:lo12:{kpti_globals}
    ldr  x4, [x4, #16]                  // kernel_ttbr0 (空内核根)
    cbz  x4, 5f
    dsb  ish
    msr  ttbr0_el1, x4
    isb
5:
    adrp x4, {kpti_globals}
    add  x4, x4, #:lo12:{kpti_globals}
    ldr  x4, [x4, #8]                   // kernel_ttbr1
    cbz  x4, 6f
    dsb  ish
    msr  ttbr1_el1, x4
    isb
6:
    ldr  x4, [x3, #8]                   // 取回用户 x4
    ldr  x3, [x3, #16]                  // 取回用户 x3

    sub  sp, sp, #(8 * 35)
    stp  x0, x1, [sp, #(8 * 0)]
    stp  x2, x3, [sp, #(8 * 2)]
    stp  x4, x5, [sp, #(8 * 4)]
    stp  x6, x7, [sp, #(8 * 6)]
    stp  x8, x9, [sp, #(8 * 8)]
    stp  x10, x11, [sp, #(8 * 10)]
    stp  x12, x13, [sp, #(8 * 12)]
    stp  x14, x15, [sp, #(8 * 14)]
    stp  x16, x17, [sp, #(8 * 16)]
    stp  x18, x19, [sp, #(8 * 18)]
    stp  x20, x21, [sp, #(8 * 20)]
    stp  x22, x23, [sp, #(8 * 22)]
    stp  x24, x25, [sp, #(8 * 24)]
    stp  x26, x27, [sp, #(8 * 26)]
    stp  x28, x29, [sp, #(8 * 28)]
    str  x30, [sp, #(8 * 30)]

    mrs  x0, elr_el1
    mrs  x1, spsr_el1
    stp  x0, x1, [sp, #(8 * 31)]
    mrs  x1, sp_el0
    str  x1, [sp, #(8 * 33)]

    // 第二步: TTBR0 精化为本进程 EL1 视图 (保留槽 index 1)
    // TM-2: 同 handle_el0_sync，先剥离 user_ttbr0 的 ASID 再取别名读保留槽,
    // 随后把同一 ASID 打包回视图根写 TTBR0，无需全量失效.
    mrs  x3, tpidr_el1
    ldr  x2, [x3, #0]                   // 本核 user_ttbr0（PA | ASID）
    lsr  x6, x2, #48
    lsl  x6, x6, #48                    // x6 = 用户 ASID tag
    movz x7, #0xF000
    movk x7, #0xFFFF, lsl #16
    movk x7, #0xFFFF, lsl #32           // x7 = 0x0000_FFFF_FFFF_F000
    and  x2, x2, x7                     // x2 = 用户根 PA
    // 同 handle_el0_sync: 用户表页经高半区别名读取 (TTBR0 恒等面不再保证覆盖)
    movz x5, #0xFFFF, lsl #48
    add  x2, x2, x5
    ldr  x4, [x2, #8]                   // 保留槽 = 本进程 EL1 视图根 PA
    cbz  x4, 7f
    and  x4, x4, x7
    orr  x4, x4, x6                     // 视图根 | 同一用户 ASID
    dsb  ish
    msr  ttbr0_el1, x4
    isb
7:

    mov  x0, sp
    bl   irq_handler_el0
    b    el0_return

// ============================================================
// KPTI 进入 EL0 trampoline (必须位于 .vectors: 由 TTBR1 高半区取指)
// 入参: sp_el0 / elr_el1 / spsr_el1 / sp_el1 已由 Rust 侧写好, x0 = 用户参数
// 出口: 切 TTBR0 → 用户页表, TTBR1 → tramp 表后 eret
//
// 寄存器约定: x8 / x12-x18 由调用方 (context_switch_asm 的 EL0 路径) 就地
// 恢复, 本 trampoline 不触碰; x9/x10/x11 是切表序列的 scratch, 同时也是
// syscall ABI 保留的用户活跃值, 故调用方先把用户值暂存到本核 KPTI 槽
// @24/32/40, 本段切表后经 tramp 表映射的槽页取回.
// ============================================================
.global kpti_enter_user_trampoline
kpti_enter_user_trampoline:
    mrs  x9, tpidr_el1                  // x9 ← 本核 KPTI 槽基址
    ldr  x11, [x9, #0]                  // 本核 user_ttbr0
    adrp x9, {kpti_globals}
    add  x9, x9, #:lo12:{kpti_globals}
    ldr  x10, [x9, #0]                  // tramp_ttbr1 (切 TTBR1 前必须读出)
    cbz  x11, 7f
    dsb  ish
    msr  ttbr0_el1, x11
    isb
7:
    cbz  x10, 8f
    dsb  ish
    msr  ttbr1_el1, x10
    isb
8:
    // TM-2: 目标用户 ASID 与 tramp TTBR1 ASID 255 均已在进入/退出路径隔离,
    // trampoline 切表无需全量 `tlbi vmalle1is`.
    // 恢复用户 x9/x10/x11 (切表前已暂存; 本核槽页经 tramp 表仍可达).
    // 顺序: x10/x11 先取, x9 最后覆盖基址.
    mrs  x9, tpidr_el1
    ldr  x10, [x9, #32]
    ldr  x11, [x9, #40]
    ldr  x9, [x9, #24]
    eret

// -------- 未预期异常处理 --------
unexpected_exception:
    mrs  x0, esr_el1
    mrs  x1, elr_el1
    mrs  x2, far_el1
    wfi
    b    unexpected_exception
"#,
    kpti_globals = sym crate::privileged::mm::kpti::KPTI_GLOBALS,
);

// ============================================================================
// 异常上下文 (保存/恢复)
// ============================================================================

/// 异常帧 (保存在 `SPSR_EL1` + `ELR_EL1`)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ExceptionFrame {
    pub x0: u64,
    pub x1: u64,
    pub x2: u64,
    pub x3: u64,
    pub x4: u64,
    pub x5: u64,
    pub x6: u64,
    pub x7: u64,
    pub x8: u64,
    pub x9: u64,
    pub x10: u64,
    pub x11: u64,
    pub x12: u64,
    pub x13: u64,
    pub x14: u64,
    pub x15: u64,
    pub x16: u64,
    pub x17: u64,
    pub x18: u64,
    pub x19: u64,
    pub x20: u64,
    pub x21: u64,
    pub x22: u64,
    pub x23: u64,
    pub x24: u64,
    pub x25: u64,
    pub x26: u64,
    pub x27: u64,
    pub x28: u64,
    pub x29: u64, // FP
    pub x30: u64, // LR
    pub elr: u64,
    pub spsr: u64,
    pub sp: u64,
}

// ============================================================================
// 异常向量表导出 (供 boot 入口设置 VBAR_EL1)
// ============================================================================

// SAFETY: C ABI 互操作，函数签名与外部代码约定一致
unsafe extern "C" {
    /// 异常向量表起始地址 (定义在 asm)
    pub static exception_vector_table: u8;
}

// SAFETY: C ABI 互操作，符号由本文件 global_asm 定义 (.vectors 段)
unsafe extern "C" {
    /// KPTI 进入 EL0 的 trampoline 入口 (位于 `.vectors` 段, 高半区链接地址)
    pub(crate) static kpti_enter_user_trampoline: u8;
}

/// 返回 KPTI 进入 EL0 trampoline 的**高半区**地址.
///
/// 该 trampoline 位于 `.vectors` 段 (链接于高半区), 进入 EL0 前 `TTBR0` 仍指向
/// 内核恒等表、`TTBR1` 指向 tramp 表, 故该高半区地址经 `TTBR1` 可达, 保证切换
/// `TTBR0` 后当前指令流不被 Prefetch Abort.
#[must_use]
pub fn kpti_enter_user_trampoline_high() -> u64 {
    &raw const kpti_enter_user_trampoline as u64
}

// ============================================================================
// 异常处理函数
// ============================================================================

/// SVC 系统调用处理。
///
/// EL0 SVC 系统调用处理器。
/// 从 EL0 通过 `svc #0` 进入。
/// 入口遵循 Linux aarch64 ABI: `x8=syscall_num`, `x0-x5=args`, 返回 x0。
/// 编号直接使用本架构原生 Linux 编号与 EG/SGEG 私有号, 不做跨架构翻译;
/// 分发器按目标架构编译期常量匹配。
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn svc_handler(frame: &mut ExceptionFrame) -> u64 {
    // APS-05: 双核并发 EL0 观测 (有界诊断, 每核前若干次) —— EL0 syscall 入口.
    crate::privileged::syscall::observe_el0_syscall();

    let syscall_num = frame.x8;

    // KPTI-17 D1: 把 EL0 用户寄存器快照写入当前进程 Process.context.
    // aarch64 的 syscall 路径不经 `syscall_dispatch_from_frame` (x86_64 B05-55
    // 捕获点), 故在此补齐: fork/clone 复制 context 时才能得到真实用户状态,
    // 子进程首次被调度时从正确的用户返回点继续.
    // 必须在 rt_sigreturn 处理前捕获 (sigreturn 会恢复 signal 帧).
    let cur_pid = crate::privileged::proc::process_get_current_pid();
    if cur_pid != 0 {
        crate::privileged::proc::proc_save_user_regs_aarch64(cur_pid, frame);
    }

    // rt_sigreturn 特殊处理: 需要直接修改 frame, 不走正常 dispatch.
    // aarch64 原生号沿用 Linux UAPI 139 (由 trampoline 以 `movz x8, #139` 发起),
    // 与共享恢复流程 `restore_user_signal_frame` 对接.
    if crate::privileged::syscall::types::is_rt_sigreturn(syscall_num) {
        // 用户栈信号帧不可读 (munmap/越界) 时按 SIGSEGV 终止线程组,
        // 不带着未恢复的帧返回用户态.
        if !crate::privileged::proc::restore_user_signal_frame(frame) {
            crate::privileged::proc::process_exit_group(11u32 << 8 | 0x7f);
        }
        // sigreturn 不返回值: x0 已由信号帧恢复为原用户值
        return frame.x0;
    }

    let arg0 = frame.x0;
    let arg1 = frame.x1;
    let arg2 = frame.x2;
    let arg3 = frame.x3;
    let arg4 = frame.x4;
    let arg5 = frame.x5;

    // 调用通用 syscall 分发器 (syscall 模块已全局化); 未落入 Linux 公开区
    // 或私有区的编号按 Linux 语义返回 ENOSYS. `x8` 原生号原样进入 seccomp/
    // 域门控与共享分发, 观测面看到的是用户真实发出的编号.
    let result = if crate::privileged::syscall::types::is_linux_nr(syscall_num)
        || crate::privileged::syscall::types::is_private_nr(syscall_num)
    {
        // SAFETY: `syscall_dispatch` 的契约 (见 `syscall/dispatch.rs` 的 `# Safety`) 是
        // 「从中断上下文调用, 全部寄存器值来自被打断的用户上下文」. 本处在 EL1 异常入口
        // (EL0 `svc #0`) 内调用, 六个实参逐字取自 `ExceptionFrame` 的 x0..x5 —— 即硬件在
        // 陷入瞬间保存的 EL0 现场; 函数只收标量, 没有裸指针形参.
        unsafe {
            crate::privileged::syscall::syscall_dispatch(
                syscall_num,
                arg0,
                arg1,
                arg2,
                arg3,
                arg4,
                arg5,
            )
        }
    } else {
        -38i64
    };

    // 返回值写入 x0 后再做返回用户态前的信号投递: 投递会快照当前帧
    // (含此返回值), `rt_sigreturn` 恢复后 x0 即系统调用结果.
    frame.x0 = result.cast_unsigned();
    // 系统调用出口 IRQ_DEPTH 为 0: 立即落定停止等待/致命退出等收尾动作.
    if crate::privileged::proc::do_signal_deliver(frame) {
        let frame_addr = core::ptr::from_mut(&mut *frame).cast::<()>() as u64;
        crate::privileged::proc::finish_signal_post(frame_addr);
    }
    frame.x0
}

/// 内核 IRQ 统一分发 (`EL1h` 与 EL0 两条异常路径的**唯一**实现)。
///
/// 中断可在核处于 EL1 (内核态) 或 EL0 (用户态) 时到达; SGI/PPI 的**接收语义与
/// 异常级无关**, 二者必须等价处置。历史缺陷: EL0 路径曾自带一份裁剪过的分发
/// (仅处理 Timer PPI 与设备 SPI), 丢弃内核 SGI 7/13/14 —— 目标核在 EL0 时跨核
/// TLB 失效 (SGI 13) 被静默 ACK/EOI, 该核 `CPU_TLB_GEN` 永不推进, 以
/// [`crate::privileged::smp::tlb_gen_min_online`] 为判据的延迟释放页帧永久滞留
/// (并保留陈旧 TLB 项)。收敛为单一入口后两条路径不可能再分叉。
///
/// `from_el0` 仅用于 Timer 诊断日志区分来源入口, 不改变任何路由或处置逻辑。
///
/// A-10: 中断出口与系统调用出口共用同一信号投递检查点 —— EL0 来源的中断在
/// 路由完成后先投递待处理信号. 挂起重调度不在本函数内执行: 必须由入口包装在
/// `irq_exit()` 之后调用, 保证 `IRQ_DEPTH` 归零后才允许任务切换.
fn handle_irq(from_el0: bool, frame: Option<&mut ExceptionFrame>) -> bool {
    handle_irq_inner(from_el0);
    if from_el0 && let Some(f) = frame {
        // 信号投递只在本函数内改写用户帧/落停止状态; 停止等待或致命退出必须在
        // 入口包装 `irq_exit()` 之后由 `finish_signal_post` 在深度 0 执行.
        crate::privileged::proc::do_signal_deliver(f)
    } else {
        false
    }
}

/// `handle_irq` 的路由主体.
fn handle_irq_inner(from_el0: bool) {
    // 诊断计数器置于语句之前 (避免 items_after_statements)。
    static IRQ_COUNT: AtomicU64 = AtomicU64::new(0);
    static TIMER_COUNT: AtomicU64 = AtomicU64::new(0);
    static SGI_COUNT: AtomicU64 = AtomicU64::new(0);
    // ISSUE-RT-005: EL0 来源 IRQ 计数 (有界打印, 见下).
    static EL0_IRQ_COUNT: AtomicU64 = AtomicU64::new(0);

    // GIC ACK
    let intid = super::gic::acknowledge();

    // 诊断: 记录前若干次 IRQ 以追踪崩溃点
    let count = IRQ_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 10 {
        crate::klog_info!(Boot, "IRQ: intid={} count={}", intid, count);
    }

    if intid >= 1020 {
        // 伪中断, 无需 EOI
        return;
    }

    // ISSUE-RT-005 正向证据: `enter_user` / 调度恢复路径清 SPSR.I 后, EL0 期可
    // 接收 IRQ ⇒ 本 EL0 入口不再运行期不可达. 首次由 EL0 投递即打印里程碑 (有界),
    // 供 QEMU fail-closed 断言 (缺失即 EL0 中断再次不可达/回归).
    if from_el0 {
        let c = EL0_IRQ_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if c <= 5 {
            crate::klog_info!(Boot, "IRQ: delivered from EL0 count={}", c);
        }
    }

    // 内核 SGI 接收诊断 (有界): 打印接收入口 (EL1h/EL0) 与 intid, 为
    // ISSUE-RT-002 的"EL0 路径与内核态等价路由内核 SGI"提供正向运行期证据。
    if intid == super::gic::FREG_RECOVERY_SGI
        || intid == super::gic::TLB_SHOOTDOWN_SGI
        || intid == super::gic::RESCHEDULE_SGI
    {
        let c = SGI_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if c <= 10 {
            crate::klog_info!(
                Boot,
                "SGI intid={} origin={} count={}",
                intid,
                if from_el0 { "EL0" } else { "EL1h" },
                c
            );
        }
    }

    // ── FREG恢复 SGI 7 (aarch64 等价于 x86_64 int 0x82) ─────────────────
    if intid == super::gic::FREG_RECOVERY_SGI {
        let result = super::freg::freg_sgi_handler();
        if result < 0 {
            crate::klog_info!(Boot, "FREG recovery SGI failed: {}", result);
        }
        super::gic::end_of_interrupt(intid);
        return;
    }

    // ── 跨核 TLB 失效 SGI 13 (aarch64 等价于 x86_64 向量 0xFD) ──────────
    if intid == super::gic::TLB_SHOOTDOWN_SGI {
        // 收敛入口 `smp::tlb_catch_up_local` 完成
        // "先读当前代 → 全量刷新本核 TLB → 声明本核已追平该代", 次序不可颠倒
        // (先 flush 后读代会读到 flush 之后新发布的代, 把本次 flush 未覆盖的批次
        // 误判为已追平); 随后登记运行期探针观测 (未装备时为空操作).
        crate::privileged::smp::tlb_catch_up_local();
        crate::privileged::smp::tlb_probe_report();
        super::gic::end_of_interrupt(intid);
        return;
    }

    // ── 跨核重新调度 SGI 14 (aarch64 等价于 x86_64 向量 0xFE) ───────────
    if intid == super::gic::RESCHEDULE_SGI {
        // 复用既有 IPI 入口登记本核挂起重调度 (fire-and-forget, 不等确认);
        // EOI 之后经统一调度点执行切换 (见 `run_pending_resched` 文档).
        crate::privileged::proc::cpu_queue::resched_ipi_handler();
        super::gic::end_of_interrupt(intid);
        // 挂起重调度由入口包装在 irq_exit() 之后统一执行 (见 `irq_handler`).
        return;
    }

    // Timer interrupt (PPI 30 = non-secure physical timer)
    if intid == 30 {
        // DP-3: 到期后是否续周期由 clockevent 每核状态决定。tickless 单次装填
        // 置 AUTO_CONTINUE=false，本 ISR 不再 reload；退出 tickless 时
        // arm_periodic 重新装填并置真。
        crate::privileged::timer::clockevent::rearm_local();

        let tcount = TIMER_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
        if tcount <= 5 {
            crate::klog_info!(
                Boot,
                "TIMER IRQ{} count={} ready={}",
                if from_el0 { " (EL0)" } else { "" },
                tcount,
                crate::privileged::net::NET_READY.load(core::sync::atomic::Ordering::Acquire)
            );
        }

        crate::privileged::timer::on_timer_interrupt();

        // I-50: hrtimer_run_queues 已在 on_timer_interrupt 内统一触发, 此处不再显式调用.

        // smoltcp: 始终轮询（DHCP 需要在 poll 中完成握手）
        #[cfg(not(feature = "kernel_test"))]
        // SAFETY: `poll_network` 的 `# Safety` 只要求内部对 smoltcp 单例的访问经
        // `NET_STATE` 互斥保护, 且不得在持有该锁时进入. 本处位于 IRQ 分发路径、
        // 不持 `NET_STATE`, 函数内部以 `try_lock` 取锁并在失败时立即返回, 故 ISR
        // 上下文不会阻塞 (锁序与互斥事实见 `net/init.rs` 同名函数).
        unsafe {
            crate::privileged::net::poll_network();
        }

        // 仅当 scheduler 已初始化时触发调度
        if crate::privileged::proc::SCHEDULER_READY.load(Ordering::Acquire) {
            // SAFETY: scheduler_tick 由框架调度器提供, 中断路径触发调度
            unsafe extern "C" {
                fn scheduler_tick();
            }
            // SAFETY: `scheduler_tick` 由 `proc/sched_ops.rs` 以 C ABI 导出, 无指针形参、
            // 无返回值, 内部只对当前 CPU 的调度器状态做 per-CPU 记账 (`Scheduler::tick`
            // 取 `get_current_cpu()`). 本处已在 IRQ 上下文且 `SCHEDULER_READY` 为真,
            // 正是该函数声明的唯一调用时机.
            unsafe {
                scheduler_tick();
            }
        }
    }

    // 设备 SPI 分发 (须在 EOI 前: 电平触发中断需先完成设备侧 ack)
    let handled = super::gic::dispatch_device_spi(intid);
    if !handled {
        // DP-3b: 无内核 handler 的 SPI 在返回前先由 EGDF 屏蔽该线并排队
        // 投递；`intid` 直接按 u32 传入，不再受 u8 截断。无路由时返回 false。
        let _ = crate::privileged::egdf::user_driver::egdf_irq_notify(intid);
    }

    super::gic::end_of_interrupt(intid);

    crate::privileged::irq::do_softirq();
}

/// EL0 IRQ 处理器 (用户态中断入口)。
///
/// 与 `EL1h` 的 [`irq_handler`] 共用 `handle_irq`: 中断接收语义与异常级无关,
/// EL0 期到达的内核 SGI (7/13/14) 必须与内核态同样处置 (历史缺陷见 `handle_irq`)。
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn irq_handler_el0(frame: &mut ExceptionFrame) {
    // Lockdep: 标记中断上下文 (仅诊断构建; 默认 boot 零开销). 与 x86_64
    // `idt::irq_handler` 同构, 包裹共用的 `handle_irq`.
    #[cfg(any(debug_assertions, feature = "lockdep"))]
    crate::privileged::sync::lockdep::irq_enter();
    let signal_post = handle_irq(true, Some(frame));
    #[cfg(any(debug_assertions, feature = "lockdep"))]
    crate::privileged::sync::lockdep::irq_exit();
    // 根治不变量: 信号停止/致命退出以及挂起重调度都必须在 irq_exit() 之后执行,
    // 任务切换不携带未配对的 IRQ 嵌套深度.
    if signal_post {
        let frame_addr = core::ptr::from_mut(&mut *frame).cast::<()>() as u64;
        crate::privileged::proc::finish_signal_post(frame_addr);
    }
    crate::privileged::proc::cpu_queue::run_pending_resched();
}

/// 默认同步异常处理 (`EL1h` / EL0)
///
/// 两条调用路径共用本函数: `handle_el1h_sync` (内核态同 EL 异常) 与
/// `handle_el0_sync` (EL0 非 SVC 同步异常)。行为按异常来源分派:
///
/// - **EL0 缺页射程内** (`SPSR.M[3:0] == 0` 且 `ESR` 解码为翻译/权限故障)：进
///   `mm::page_fault::handle_user_page_fault` 共用入口 (与 x86_64
///   `idt::handlers::PageFaultHandler` 同一实现)。返回 `Fixed` 即**直接返回**, 由
///   `handle_el0_sync` 以未改动的 `ELR_EL1` eret ⇒ 重试触发异常的那条指令 (写保护
///   复制 / 匿名页首访 / 栈增长三类).
/// - **EL0 射程外** (取指故障、AF/对齐/外部同步、或缺页入口未修复)：用户态越权访问、
///   未定义指令等 —— 一律**终止当前进程**并调度离去。不得返回 EL0: `ELR` 仍指向
///   触发异常的那条指令, 返回即再次触发同一异常 (死循环)。
/// - **EL1** (内核态)：默认保持"打印现场 + 停机"。内核态同步异常是内核缺陷, 必须
///   暴露而不能被当作"某个进程的故障"掩盖 (对照 KPTI-17 的 `ESR=0x96000061`
///   即 EC=0x25 同 EL 数据异常)。唯一例外是**核态 uaccess 写命中 fork 的 COW 只读页**
///   (`ESR=0x9600004F` 形态): ARM 的 `AP[2]` 对 EL1 同样生效, 该故障有确定解释与确定修复
///   动作 ⇒ 由 `mm::page_fault::break_cow_for_kernel_uaccess` 破 COW 后返回重试;
///   其判据不含任一"猜测"分支, 不满足即原样停机。
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn sync_exception_handler(frame: &ExceptionFrame) {
    let esr: u64;
    let far: u64;
    let elr: u64;
    // SAFETY: 三条 `mrs` 只把 EL1 只读系统寄存器 (ESR_EL1 / FAR_EL1 / ELR_EL1) 读入
    // 普通寄存器, 每个操作数都是 `out(reg)`; 不写任何系统寄存器、不访问内存,
    // 未声明 `options(...)` 只是让编译器保守假设可能影响内存, 不构成 UB.
    unsafe {
        core::arch::asm!("mrs {}, esr_el1", out(reg) esr);
        core::arch::asm!("mrs {}, far_el1", out(reg) far);
        core::arch::asm!("mrs {}, elr_el1", out(reg) elr);
    }

    // ── 缺页恢复射程: EL0 来源 + 翻译/权限故障 ────────────────────────────
    // 两条判据缺一不可:
    // - EL0 来源 (判据与下方终止分支同一写法): 内核态故障是内核缺陷, 不得当作
    //   "某个进程的缺页"来处理.
    // - 故障类: 只有翻译故障 (未映射 ⇒ 按需分页/栈增长, 含 EL0 取指翻译以支持
    //   文件映射代码页首次执行) 与权限故障 (写保护 ⇒ COW) 有恢复语义;
    //   AF / 对齐 / 外部同步 / 取指权限保持原有处置 (见 `A64FaultClass`).
    //
    // `Fixed` 表示页表已按**真用户根** (`read_user_cr3_asm` 取本核 KPTI 槽的
    // `user_ttbr0`, 而非当前 TTBR0 —— 后者此刻是本进程 EL1 视图根, 经它建映射会与
    // 用户表分叉) 改好, 返回即重试. 其余 `PfResult` (含 `UffdWait`) 一律不恢复:
    // uffd 的出口需"x86 侧标记 Blocked + 置 need_reschedule 后返回"的配套, aarch64
    // 未接线, 故沿用本函数今日的终止语义 (非回归 —— 本架构此前不存在缺页恢复路径).
    //
    // 裸 UART 现场打印在恢复判定**之后**: 常规 COW 与匿名页首访都是高频事件, 若沿用
    // "先打 `SYNC!` 再处置"的次序, 每次正常缺页都会刷控制台. `SYNC!` 行由此成为
    // "未被恢复的同步异常"专属签名 (既有取证判据的语义不变); 唯一分流是 KPTI 预期
    // 高半区拒绝, 它打 `[KPTI] EL0 high-half fault:`，不参与内核故障硬零计数.
    //
    // 核态 uaccess 支路由 `page_fault::UaccessRecoveryBudget` 按
    // `(CR3/TTBR0, RIP, fault_addr)` 限制连续恢复次数；超过上限即回落到下方的
    // 内核故障停机，不再无限重试。EL0 正常缺页不在该预算内 (它不应在同一指令上
    // 连续失败而不产生可观察进展).
    if frame.spsr.trailing_zeros() >= 4
        && crate::privileged::mm::page_fault::A64FaultClass::from_esr(esr).is_demand_pageable()
    {
        let pf_info = crate::privileged::mm::PageFaultInfo::from_esr(esr, far);
        let action = crate::privileged::mm::handle_user_page_fault(pf_info);
        if action == crate::privileged::mm::PfResult::Fixed {
            return;
        }
    }

    // ── 核态 uaccess 写命中 COW 只读 → 破 COW 后重试 ──────────────────────
    // 为什么"内核态故障"也有恢复语义 (与上面"内核态故障是内核缺陷"的立场不冲突):
    // ARM stage-1 的 AP[2] 同时管 EL1 与 EL0 的写权限, 页表里没有"EL0 只读 / EL1 可写"
    // 这一组合 ⇒ fork 的 COW 写保护把内核写用户页的那条 store 一起挡了 (x86_64 无此形).
    // 判据 (解码面四条 + 页侧二选一: 用户 leaf 且「页表已可写 ⇒ 陈旧 TLB」或
    // 「只读 + 本帧带 COW 待破标 ⇒ 真 COW」) 全在
    // `mm::page_fault::break_cow_for_kernel_uaccess` 内单点收窄; 不满足即返回 false,
    // 下面"打印现场 + 停机"的内核故障兜底一字未改.
    //
    // 该支路只改**已映射**页的权限位 (计数 1 就地恢复可写 / >1 复制新页), 与 EL0 侧 COW
    // 同一入口, 故帧记账口径不分叉; 重试同样以帧内未改动的 `ELR` eret, 汇编侧无需改动.
    if crate::privileged::mm::page_fault::break_cow_for_kernel_uaccess(esr, far, elr) {
        return;
    }

    let kpti_el0 = frame.spsr.trailing_zeros() >= 4 && far >= crate::privileged::mm::KERNEL_BASE;

    // 直接 UART 输出以确保能观察同步异常
    //
    // 前缀按来源分流：EL0 对内核高半区的访问是 KPTI 的设计性拒绝（KPTI-09 负向
    // 探针固定打这一形），用 `[KPTI]` 行而不是裸 `SYNC!`，避免把预期负控制读成
    // 内核故障；其余未被恢复的异常仍保留 `SYNC!` 原签名（内核故障硬零判据不变）。
    // SAFETY: 类别 X (见本文件「unsafe 依据单源」): 此处处于 EL1 同步异常兜底路径,
    // `uart::putc` 的前提「UART 已 init 且基址在当前翻译体制下可达」由启动流程保证
    // (PL011 基址在首次进入 EL0 前已改为高半区别名, EL1 异常入口已切回完整内核表).
    unsafe {
        let prefix: &[u8] = if kpti_el0 {
            b"[KPTI] EL0 high-half fault: "
        } else {
            b"SYNC! "
        };
        for &byte in prefix {
            super::uart::putc(byte);
        }
        super::uart::putc(b'E');
        super::uart::putc(b'S');
        super::uart::putc(b'R');
        super::uart::putc(b'=');
        exc_puthex(esr);
        super::uart::putc(b' ');
        super::uart::putc(b'F');
        super::uart::putc(b'A');
        super::uart::putc(b'R');
        super::uart::putc(b'=');
        exc_puthex(far);
        super::uart::putc(b' ');
        super::uart::putc(b'E');
        super::uart::putc(b'L');
        super::uart::putc(b'R');
        super::uart::putc(b'=');
        exc_puthex(elr);
        super::uart::putc(b'\r');
        super::uart::putc(b'\n');
    }

    // ── EL0 同步异常 → 终止当前进程 (KPTI-09) ──────────────────────────────
    // `SPSR_EL1.M[3:0] == 0` (EL0t) 即异常取自用户态。此时内核入口已完成
    // TTBR0/TTBR1 切换到本进程 EL1 视图 (见 `handle_el0_sync` 前置段), 故可
    // 直接复用 syscall 退出路径的终止原语 —— 与 x86_64 `idt::execute_recovery_action`
    // 的 `TerminateProcess` 口径一致 (退出码 = pid)。
    //
    // `process_exit` 内部经 `SCHEDULER.exit` 末尾的 `schedule()` 切离本栈, 本函数
    // 因此不会返回; 其后的 `scheduler_yield` 与停机循环为防御性兜底。
    //
    // SIMPLIFIED: 到这里的故障一律 terminate, 不按 ESR 生成 siginfo 投递具体信号;
    // 影响: 用户态无法区分 SIGSEGV/SIGILL/SIGBUS (与 x86_64 侧"终止而不投递具体信号"
    // 现状一致); 何时需扩展: 需要按 ESR→signum 映射投递时 —— 信号帧构建与 sigreturn
    // 恢复已就绪 (A-10), 尚缺的只是 ESR→signum 映射.
    //
    // SPSR_EL1.M[3:0] == 0 (EL0t) ⟺ 低 4 位全零 ⟺ `trailing_zeros() >= 4`;
    // 该判据用于区分 EL0 来源与内核态同 EL 异常 (内核态异常必须停机而非杀进程).
    if frame.spsr.trailing_zeros() >= 4 {
        let pid = crate::privileged::proc::process_get_current_pid();
        crate::klog_err!(
            Boot,
            "EL0 sync fault: pid={} ESR={:#X} FAR={:#X} ELR={:#X} -> terminate",
            pid,
            esr,
            far,
            elr
        );
        if pid != 0 {
            crate::privileged::proc::process_exit(pid);
            crate::privileged::proc::scheduler_yield();
            // L-2 取证: 走到这里说明终止路径没有切离本核, 当前 TCB 仍是死态;
            // 随后进入的 `wfi` 停机循环不再返回用户态, 但读数与 x86_64 同口径.
            crate::privileged::proc::scheduler::redispatch_diag_iret();
        }
    }

    loop {
        // SAFETY: `wfi` 只让当前核进入低功耗等待, 不访存; `nomem` / `nostack`
        // 与该指令语义一致. 此循环是内核故障终止段的停机点, 不再返回用户态.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
    }
}

// === unsafe 依据单源 (本文件诊断输出与向量表/DAIF 设置位点共用) ===
//
// 类别 V「EL1 系统寄存器 MSR + ISB」: `msr vbar_el1, Xt` 与 `msr daifclr, #imm` 都是
// EL1 系统寄存器写 (EL0 访问会陷入), 操作数只有 `in(reg)` 或立即数 ⇒ 无指针解引用面;
// 未声明 `options(...)` 属保守, 不构成 UB. `vbar_el1` 写后必须 `isb`: VBAR 决定异常入口
// 的取指地址, 不做上下文同步则后续异常可能仍按旧值取指. `daifclr` 是立即数形态, 立即数
// 位与 DAIF 寄存器位的对应见 `arch/aarch64/mod.rs` 的类别 I (imm bit3=D / bit2=A /
// bit1=I / bit0=F).
//
// 类别 X「异常上下文直写 UART」: 诊断兜底路径不经 klog (此时控制台/锁可能不可用), 直接
// 调 `uart::putc` 与本模块 `exc_puthex`, 其 MMIO 依据见 `uart.rs` 的类别 U. 前提是 UART
// 已 init 且基址在**当前翻译体制**下可达: EL1 异常入口已把 TTBR1 切回完整内核表, 而
// `PL011_BASE` 在首次进入 EL0 前已被 `switch_to_high_half` 改成高半区别名, 故 EL0 来源
// 的异常同样能输出.

/// 辅助函数: 通过 UART 以十六进制输出 u64
// SAFETY: 唯一的调用方是本文件 `sync_exception_handler` 的内核故障兜底段, 已处于
// 异常上下文且 UART 就绪 (类别 X); 函数体自身的 UART 访问依据见体内 SAFETY.
unsafe fn exc_puthex(val: u64) {
    // SAFETY: 类别 X. 块内只有位运算与 `uart::putc` (pub unsafe fn) 调用, 自身无指针
    // 解引用也无 asm. 循环 shift 取 15..0 共 16 轮, 每轮 4 bit ⇒ 恰好覆盖 u64 全宽,
    // 高位先出; nibble ≤ 15 ⇒ `b'0'+nibble` 与 `b'A'+nibble-10` 都落在 ASCII 数字/大写
    // 字母区间, 无算术溢出. 调用方是本文件 `sync_exception_handler` 的内核故障兜底段
    // (打印 ESR/FAR/ELR), 处于异常上下文且 UART 已就绪.
    unsafe {
        for shift in (0..16).rev() {
            let nibble = ((val >> (shift * 4)) & 0xF) as u8;
            let c = if nibble < 10 {
                b'0' + nibble
            } else {
                b'A' + nibble - 10
            };
            super::uart::putc(c);
        }
    }
}

// 跨核 TLB 失效 / 重新调度 SGI 编号集中定义于 `gic` (GIC 资源归属), 见其 `*_SGI` 常量:
// 发送侧 `send_ipi(target, 0xFD|0xFE)` 把 `vector & 0xF` 编码进 `ICC_SGI1R_EL1[27:24]`
// (见 arch/aarch64/mod.rs 的 `send_ipi`), GIC 交付的 INTID 即低 4 位
// (TLB 失效 = 13, 重新调度 = 14), 与FREG SGI 7 及 timer PPI 30 均不冲突。
// 使能由每核入口 `gic::init_per_cpu` 统一完成, 本模块只负责接收路由。

/// 默认 IRQ 处理 (`EL1h`, 内核态中断入口)。
///
/// 与 EL0 的 [`irq_handler_el0`] 共用 `handle_irq`。
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn irq_handler(_frame: &ExceptionFrame) {
    // Lockdep: 标记中断上下文 (仅诊断构建; 默认 boot 零开销). 与 EL0 入口同构.
    #[cfg(any(debug_assertions, feature = "lockdep"))]
    crate::privileged::sync::lockdep::irq_enter();
    // EL1h 来源不投递用户信号 (无用户帧可改写).
    let signal_post = handle_irq(false, None);
    #[cfg(any(debug_assertions, feature = "lockdep"))]
    crate::privileged::sync::lockdep::irq_exit();
    // 与 EL0 入口同构: irq_exit() 之后才消费信号收尾与挂起重调度.
    if signal_post {
        crate::privileged::proc::finish_signal_post(0);
    }
    crate::privileged::proc::cpu_queue::run_pending_resched();
}

/// 默认 FIQ 处理 (`EL1h`)
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn fiq_handler(_frame: &ExceptionFrame) {}

/// 默认 `SError` 处理 (`EL1h`)
// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
#[unsafe(no_mangle)]
pub extern "C" fn serror_handler(_frame: &ExceptionFrame) {
    loop {
        // SAFETY: `wfi` 只让当前核进入低功耗等待, 不访存; `nomem` / `nostack`
        // 与该指令语义一致. SError 兜底路径无其他可做之事.
        unsafe {
            core::arch::asm!("wfi", options(nomem, nostack));
        }
    }
}

/// 设置 `VBAR_EL1` 指向异常向量表 (仅设寄存器, 不开中断)
///
/// # Safety
///
/// 仅在启动阶段调用，调用前需确保向量表已链接到内核镜像中。
///
/// `VBAR_EL1` 必须使用 TTBR1 高地址 (`0xFFFF_0000`_...), 因为进入 EL0 后
/// `TTBR0_EL1` 指向用户页表, 低地址无法通过 TTBR0 访问。
/// 向量表链接于高半区 (VMA = PA + `KERNEL_BASE`), 符号地址本身即高地址。
///
/// `VBAR_EL1` 是 **per-CPU** 寄存器: BSP 与每个 AP 均须各自调用本函数.
/// AP 侧刻意不在此时开中断 (延后至 per-CPU 状态就绪, 见 `smp_init::ap_main`).
pub unsafe fn init_vectors() {
    // SAFETY: 类别 V. `&raw const exception_vector_table` 取的是本文件 global_asm 在
    // `.vectors` 段定义的符号地址, `.balign 2048` 满足 VBAR_EL1 的 2KB 对齐要求; 该符号
    // 声明为 `u8` 只用于取址, 不读其内容 ⇒ 无类型/对齐解引用面. 向量表链接于高半区,
    // 故地址本身即 TTBR1 别名 (进入 EL0 后 TTBR0 是用户表, 低地址不可达). VBAR_EL1 是
    // per-CPU 寄存器: BSP 经 `init()` 调用本函数, 每个 AP 在 `smp_init::ap_main` 内各自
    // 调用; 所有任务共用同一张向量表, 故上下文切换不需要保存/恢复它.
    unsafe {
        let vbar = &raw const exception_vector_table as u64;
        core::arch::asm!("msr vbar_el1, {}", in(reg) vbar);

        // ISB 确保写 VBAR 在取指前完成
        core::arch::asm!("isb");
    }
}

/// 初始化异常: 设置 `VBAR_EL1` 指向向量表, 清除 DAIF (开中断)
///
/// # Safety
///
/// 仅在启动阶段调用，调用前需确保向量表已链接到内核镜像中。
pub unsafe fn init() {
    // SAFETY: 类别 V. 组合块: 先 `init_vectors()` 装好 VBAR_EL1, 再 `msr daifclr, #0xF`
    // 一次清 D/A/I/F 四个屏蔽位 (立即数 0xF = 四位全清). 次序不可颠倒 —— 先开中断后装
    // 向量表会让首个异常按旧 VBAR 值取指. 唯一调用方是 `boot/aarch64/entry.rs::entry`
    // 第 4 步, 早于第 5 步 `gic::init`: 此时 GIC 交付通路尚未打开, 故清 I 位不会立即收到
    // 中断. AP 侧刻意不走本函数 (只调 `init_vectors`, 开中断延后到 per-CPU 状态就绪).
    unsafe {
        init_vectors();
        // 清除 DAIF (Debug/SError/IRQ/FIQ 掩码), 使能中断
        core::arch::asm!("msr daifclr, #0xF");
    }
}
