//! IRQ/上下文帧的 fail-closed 取证校验.
//!
//! 只读检查，不改变正常调度语义；命中时用 COM1 原始输出落第一现场，然后
//! halt 本 CPU。用于把“静默抖动 / RIP=0x3 #UD”变成可读的帧字段。
#![cfg(target_arch = "x86_64")]

use super::InterruptFrame;
use crate::privileged::klog::serial_write_bytes;
use core::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};

/// 调度器在进入 `process_switch_asm` 前写入的目标 pid, 供汇编侧最终校验
/// 命中时打印. 只是诊断槽, 不参与调度决策.
static LAST_SWITCH_PID: AtomicU64 = AtomicU64::new(0);

const USER_TEXT_MIN: u64 = 0x0000_0000_0040_0000;
const USER_TOP: u64 = 0x0000_8000_0000_0000;
/// 内核低半区恒等/LMA 代码的最低合法地址 (trampoline 0x8000, 内核 LMA 0x100000).
/// 只用于拒绝 RIP=0x3/0 这类空指针跳转; 不强迫内核 RIP 必须走高半区别名.
const KERNEL_LOW_TEXT_MIN: u64 = 0x1000;

fn hex(v: u64) {
    let mut buf = [0u8; 18];
    buf[0] = b'0';
    buf[1] = b'x';
    let mut i = 0;
    while i < 16 {
        let shift = (15 - i) * 4;
        let nibble = ((v >> shift) & 0xF) as u8;
        buf[2 + i] = if nibble < 10 {
            b'0' + nibble
        } else {
            b'a' + (nibble - 10)
        };
        i += 1;
    }
    serial_write_bytes(&buf);
}

pub(crate) fn field(name: &[u8], v: u64) {
    serial_write_bytes(b" ");
    serial_write_bytes(name);
    serial_write_bytes(b"=");
    hex(v);
}

/// 调度器在 `context_switch` 前记录目标 pid (只写一个原子槽).
pub fn record_switch_target(pid: u64) {
    LAST_SWITCH_PID.store(pid, Ordering::Release);
}

fn last_switch_target() -> u64 {
    LAST_SWITCH_PID.load(Ordering::Acquire)
}

// ============================================================================
// NMI 硬锁现场 (宿主 `inject-nmi` 触发)
// ============================================================================

fn read_cr3() -> u64 {
    let v: u64;
    // SAFETY: `mov r64, cr3` 在 ring 0 合法; 只读控制寄存器, 不访存/不改栈.
    unsafe {
        core::arch::asm!("mov {}, cr3", out(reg) v, options(nomem, nostack, preserves_flags));
    }
    v
}

fn dec(mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = 20;
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    serial_write_bytes(&buf[i..]);
}

/// NMI 现场直落 COM1, 然后原样返回.
///
/// 为什么必须裸写: 本函数要工作在两核都已停止产生内核活动的场景里 —— 任何
/// klog/console/调度器锁都可能正是死锁对象. 因此只做端口 I/O 逐字节输出,
/// 不取锁、不分配、不格式化 (只有十六/十进制展开), 也不读除帧与 CR3 之外的
/// 任何内存.
///
/// 语义: NMI 不是 fault, `handle_exception` 在本函数返回后直接 `iretq`, 继续
/// 执行被 NMI 打断的那条指令, 对被观测系统零副作用. 同一次卡死可由宿主反复
/// 注入, 得到同一 `rip` 的多个样本 —— 这是区分 "关中断自旋" 与 "hlt 等中断"
/// 的唯一不依赖被观测代码配合的手段.
pub fn nmi_report(frame: &InterruptFrame) {
    let cpu = crate::privileged::smp::current_cpu_index();
    // 取证: 进/出埋点 —— enter 比 exit 多 1 就说明该核卡在 NMI 处理器内部.
    crate::privileged::timer::hardlockup::nmi_enter(cpu as usize);
    // 已武装时这是"看门狗拍点": 本核 tick 有推进就静默返回 (健康运行零输出);
    // 未武装时 (启动早期自测) 一律打印, 用于验证 NMI 链路本身是通的.
    let armed = crate::privileged::timer::hardlockup::is_armed();
    if armed {
        // 必须先应答 RTC, 否则中断线保持有效, 后续边沿不再产生.
        crate::privileged::timer::hardlockup::ack_rtc();
    }
    if armed && !crate::privileged::timer::hardlockup::stalled(cpu as usize) {
        crate::privileged::timer::hardlockup::nmi_exit(cpu as usize);
        return;
    }
    serial_write_bytes(b"\n[NMI] cpu=");
    dec(u64::from(cpu));
    if armed {
        serial_write_bytes(b" LOCKUP");
    }
    field(b"rip", frame.rip);
    field(b"rsp", frame.rsp);
    field(b"rflags", frame.rflags);
    field(b"cr3", read_cr3());
    field(b"cs", frame.cs);
    serial_write_bytes(b"\n");
    if armed {
        // 只有判定 LOCKUP 时才 dump 判别环: 健康轮询问路径零输出.
        fault_ring_dump();
    }
    crate::privileged::timer::hardlockup::nmi_exit(cpu as usize);
}

// ============================================================================
// 发射路径面包屑环 (纯诊断, 不改控制流)
// ============================================================================
/// 面包屑槽位数 (固定 4 格, 覆盖 SMP2 并留余量; 不按 `MAX_CPUS=1024` 展开以省 BSS).
const CKPT_CPUS: usize = 4;
/// 每 CPU 保留的面包屑条数.
const CKPT_N: usize = 24;

static CKPT_SEQ: [AtomicU64; CKPT_CPUS] = [const { AtomicU64::new(0) }; CKPT_CPUS];
static CKPT_TAG: [[AtomicU64; CKPT_N]; CKPT_CPUS] =
    [const { [const { AtomicU64::new(0) }; CKPT_N] }; CKPT_CPUS];
static CKPT_RSP: [[AtomicU64; CKPT_N]; CKPT_CPUS] =
    [const { [const { AtomicU64::new(0) }; CKPT_N] }; CKPT_CPUS];

/// 面包屑槽位 = cpu % `CKPT_CPUS`.
#[inline]
fn ckpt_slot() -> Option<usize> {
    let cpu = crate::arch!(cpu_id()) as usize;
    if cpu >= crate::privileged::config::MAX_CPUS {
        None
    } else {
        Some(cpu % CKPT_CPUS)
    }
}

/// 读当前 RSP (只读寄存器, 无副作用).
#[inline]
#[must_use]
pub fn read_rsp() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let rsp: u64;
        // SAFETY: 只读栈指针寄存器.
        unsafe { core::arch::asm!("mov {}, rsp", out(reg) rsp, options(nomem, nostack)) };
        rsp
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

/// 记一条面包屑 (tag + 当前 RSP). 只写两个原子槽: 不关中断、不加锁、不打印,
/// 用于在不抑制故障的前提下定位"哪个 ret 把控制流送到 1".
/// 取证结束后置为 no-op: 每次 acquire 3 次原子写会把压测拖到超时.
#[inline(always)]
pub fn ckpt(_tag: u32) {}

/// 把本 CPU 的面包屑环按时间顺序落串口 (最近 16 条, 每条 tag:rsp).
pub fn dump_ckpt() {
    let Some(cpu) = ckpt_slot() else {
        return;
    };
    let seq = CKPT_SEQ[cpu].load(Ordering::Relaxed);
    let seq_usize = usize::try_from(seq).unwrap_or(usize::MAX);
    let n = if seq_usize > CKPT_N {
        CKPT_N
    } else {
        seq_usize
    };
    let start = if n == CKPT_N { seq_usize % CKPT_N } else { 0 };
    let shown = if n > CKPT_N { CKPT_N } else { n };
    serial_write_bytes(b"\n ckpt(cpu=");
    hex(cpu as u64);
    serial_write_bytes(b",seq=");
    hex(seq);
    serial_write_bytes(b"):");
    let mut k = n - shown;
    while k < n {
        let i = (start + k) % CKPT_N;
        serial_write_bytes(b" ");
        hex(CKPT_TAG[cpu][i].load(Ordering::Relaxed));
        serial_write_bytes(b":");
        hex(CKPT_RSP[cpu][i].load(Ordering::Relaxed));
        k += 1;
    }
    serial_write_bytes(b"\n");
}

/// 取证终局: 中断帧校验失败的现场按 `stage` 标签全字段转储, 随后停机不返回.
#[inline(never)]
pub fn fatal(stage: &[u8], f: &InterruptFrame) -> ! {
    serial_write_bytes(b"\n[FORENSIC] BAD IRQ FRAME stage=");
    serial_write_bytes(stage);
    field(b"int", f.int_no);
    field(b"err", f.err_code);
    field(b"rip", f.rip);
    field(b"cs", f.cs);
    field(b"rsp", f.rsp);
    field(b"ss", f.ss);
    field(b"rflags", f.rflags);
    serial_write_bytes(b"\n");
    loop {
        crate::arch!(halt());
    }
}

/// 取证终局: 进程上下文校验失败的现场按 `tag` 标签转储, 随后停机不返回.
#[inline(never)]
pub fn fatal_context(
    tag: &[u8],
    pid: u64,
    c: &crate::privileged::proc::types::ProcessContext,
) -> ! {
    serial_write_bytes(b"\n[FORENSIC] BAD PROCESS CONTEXT tag=");
    serial_write_bytes(tag);
    field(b"pid", pid);
    field(b"rip", c.rip);
    field(b"rsp", c.rsp);
    field(b"cs", c.cs);
    field(b"ss", c.ss);
    field(b"cr3", c.cr3);
    field(b"rflags", c.rflags);
    serial_write_bytes(b"\n");
    loop {
        crate::arch!(halt());
    }
}

/// #UD 第一现场: 异常入口帧在内核态且向量=6 时直接落串口并停机.
/// 这条路径独立于 IRQ 帧校验, 用于捕获"IRQ 退出帧未被改写、但更晚的控制流
/// 把 RIP 带到 0x3"一类异常 —— 此时只有异常帧能说明 CPU 到底停在哪.
pub fn fatal_exception(stage: &[u8], f: &InterruptFrame) -> ! {
    crate::privileged::klog::serial_write_bytes(b"\n[FORENSIC] BAD KERNEL EXCEPTION stage=");
    crate::privileged::klog::serial_write_bytes(stage);
    field(b" cpu=", u64::from(crate::arch!(cpu_id())));
    field(
        b" pid=",
        u64::from(crate::privileged::proc::process_get_current_pid()),
    );
    field(b" last_switch=", last_switch_target());
    field(b" frame=", core::ptr::from_ref(f) as u64);
    field(b" rbp=", f.rbp);
    field(b" rsi=", f.rsi);
    field(b" rdi=", f.rdi);
    field(b" int=", f.int_no);
    field(b" err=", f.err_code);
    field(b" rip=", f.rip);
    field(b" cs=", f.cs);
    field(b" rsp=", f.rsp);
    field(b" ss=", f.ss);
    field(b" rflags=", f.rflags);
    #[cfg(target_arch = "x86_64")]
    {
        let cr3: u64;
        // SAFETY: 只读当前 CR3.
        unsafe { core::arch::asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)) };
        field(b" cr3=", cr3);
    }
    crate::privileged::klog::serial_write_bytes(b"\n");
    // 目标 RSP-8/RSP-16: 区分 ret 弹出 1 与间接 jmp 到 1.
    if f.rsp >= 0xffff_8000_0000_0000 && f.rsp < 0xffff_ffff_ffff_ffff - 0x20 {
        let sp = f.rsp as *const u64;
        // SAFETY: rsp 已判位于内核高半区, 按内核栈指针使用; 其下 2 u64 同栈映射, 只读取证.
        field(b" rsp_m16=", unsafe { core::ptr::read_volatile(sp.sub(2)) });
        // SAFETY: 同上判据, 其下 1 u64 同栈映射, 只读取证.
        field(b" rsp_m8=", unsafe { core::ptr::read_volatile(sp.sub(1)) });
        crate::privileged::klog::serial_write_bytes(b"\n");
    }
    // 只读取内核栈上 8 个 qword, 供识别调用者/返回地址; 地址不合法时不读.
    if f.rsp >= 0xffff_8000_0000_0000 && f.rsp < 0xffff_ffff_ffff_ffff - 64 {
        let sp = f.rsp as *const u64;
        let mut i = 0usize;
        while i < 8 {
            serial_write_bytes(if i == 0 { b" stack:" } else { b" " });
            // SAFETY: 仅在 rsp 位于内核高半区且留出 64 字节余量时只读.
            hex(unsafe { core::ptr::read_volatile(sp.add(i)) });
            i += 1;
        }
        serial_write_bytes(b"\n");
    }
    // 宽窗口: rsp-0x40 起 32 个 qword, 用于在无 gdb 情况下还原调用链.
    if f.rsp >= 0xffff_8000_0000_0000 + 0x40 && f.rsp < 0xffff_ffff_ffff_ffff - 0x100 {
        let sp = f.rsp as *const u64;
        let mut i = -8isize;
        while i < 24 {
            serial_write_bytes(if i == -8 { b" wide:" } else { b" " });
            // SAFETY: 仅在 rsp 位于内核高半区且留出余量时只读.
            hex(unsafe { core::ptr::read_volatile(sp.offset(i)) });
            i += 1;
        }
        serial_write_bytes(b"\n");
    }
    // 目标寄存器 rsi 可能仍指向 process_switch_asm 的 next ProcessContext.
    // 只读 dump +0x38(rip)/+0x40(rsp)/+0x50(cr3)/+0x58(cs)/+0x60(ss) 周边,
    // 判断 "jmp [rsi+56] 读到 1" 是否成立; 地址不合法时不读.
    let rsi = f.rsi;
    if (0xffff_8000_0000_0000..0xffff_ffff_ffff_ffff - 0x80).contains(&rsi) {
        let ctx = rsi as *const u64;
        let mut i = 0usize;
        while i < 16 {
            serial_write_bytes(if i == 0 { b" rsi_ctx:" } else { b" " });
            // SAFETY: 仅在高半区内核地址且留出 0x80 字节余量时只读.
            hex(unsafe { core::ptr::read_volatile(ctx.add(i)) });
            i += 1;
        }
        serial_write_bytes(b"\n");
    }
    // RBP 链: 内核态 #UD 时通常指向当前函数栈帧, [rbp]=上一帧, [rbp+8]=返回地址.
    if f.rbp >= 0xffff_8000_0000_0000 && f.rbp < 0xffff_ffff_ffff_ffff - 48 {
        let bp = f.rbp as *const u64;
        let mut i = 0usize;
        while i < 6 {
            serial_write_bytes(if i == 0 { b" rbp_chain:" } else { b" " });
            // SAFETY: 仅在内核高半区且有 48 字节余量时只读.
            hex(unsafe { core::ptr::read_volatile(bp.add(i)) });
            i += 1;
        }
        serial_write_bytes(b"\n");
    }
    dump_ckpt();
    loop {
        crate::arch!(halt());
    }
}

/// 汇编侧最终校验: `process_switch_asm` 在恢复 next 上下文前按**实际内存值**
/// 再查一次. 若调度器校验与汇编读取之间发生并发改写, 只有这里能看到最终值.
///
/// # Safety
/// `ctx` 必须指向有效的 `ProcessContext`; 由汇编在 `rsi` 中传入.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn process_switch_bad_ctx(
    ctx: *const crate::privileged::proc::types::ProcessContext,
) -> ! {
    serial_write_bytes(b"\n[FORENSIC] BAD SWITCH CTX assembly pid=");
    hex(last_switch_target());
    serial_write_bytes(b" ctx=");
    hex(ctx as usize as u64);
    if !ctx.is_null() {
        // SAFETY: 上行已判非空; ctx 由 `process_switch_asm` (switch.asm) 传入本核保存的
        // `ProcessContext`, 此处仅只读字段, 不写回.
        let c = unsafe { &*ctx };
        field(b"rip", c.rip);
        field(b"rsp", c.rsp);
        field(b"cs", c.cs);
        field(b"ss", c.ss);
        field(b"cr3", c.cr3);
        field(b"rflags", c.rflags);
    }
    serial_write_bytes(b"\n");
    loop {
        crate::arch!(halt());
    }
}

/// 首进程 `enter_user_asm` 入口前的最终校验: 用户入口必须落在用户文本区.
/// 命中时打印入口/栈/CR3 并停机, 不返回.
#[unsafe(no_mangle)]
pub extern "C" fn enter_user_bad_rip(rip: u64, stack: u64, cr3: u64) -> ! {
    serial_write_bytes(b"\n[FORENSIC] BAD ENTER USER rip=");
    hex(rip);
    field(b"stack", stack);
    field(b"cr3", cr3);
    serial_write_bytes(b"\n");
    loop {
        crate::arch!(halt());
    }
}

/// `iretq` 前的最终帧校验: 汇编把 `rsp` (指向 RIP 槽) 与 stage 传入.
/// stage 编码: 1=`isr_common` (公共中断入口), 2=`syscall_entry` (系统调用入口),
/// 3=`irq_common` (公共 IRQ 入口).
///
/// # Safety
/// `rip_slot` 必须指向当前内核栈上的 RIP 槽 (其下为 int/err 槽), 由
/// `isr.asm` / `switch.asm` / `enter_user_asm` 在 `iretq` 前传入; 该栈在
/// CR3 切换前可读. 仅汇编侧调用.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn iretq_bad_frame(stage: u64, rip_slot: *const u64) -> ! {
    serial_write_bytes(b"\n[FORENSIC] BAD IRETQ FRAME stage=");
    hex(stage);
    if !rip_slot.is_null() {
        // SAFETY: 汇编在 iretq 前传入当前栈上的 RIP 槽; 该栈在 CR3 切换前可读.
        unsafe {
            field(b" int", core::ptr::read_unaligned(rip_slot.sub(2)));
            field(b" err", core::ptr::read_unaligned(rip_slot.sub(1)));
            field(b" rip", core::ptr::read_unaligned(rip_slot));
            field(b" cs", core::ptr::read_unaligned(rip_slot.add(1)));
            field(b" rflags", core::ptr::read_unaligned(rip_slot.add(2)));
            field(b" rsp", core::ptr::read_unaligned(rip_slot.add(3)));
            field(b" ss", core::ptr::read_unaligned(rip_slot.add(4)));
        }
    }
    serial_write_bytes(b"\n");
    loop {
        crate::arch!(halt());
    }
}

/// 内核栈拷贝重叠取证: `copy_kstack` 的 src/dst 若重叠, 会触发
/// `copy_nonoverlapping` 的 UB, 并可能把父栈中的 1 复制到子栈的返回地址槽.
pub fn fatal_kstack_copy(dst: u64, src: u64, size: u64) -> ! {
    serial_write_bytes(b"\n[FORENSIC] BAD KSTACK COPY overlap");
    field(b" dst", dst);
    field(b" src", src);
    field(b" size", size);
    serial_write_bytes(b"\n");
    loop {
        crate::arch!(halt());
    }
}

/// 校验硬件/IRQ 帧的 CS:RIP 是否落在合法半区。
///
/// - CS=0x23: RIP 必须在用户区 [0x400000, 0x800000000000)
/// - CS=0x08: RIP 必须在低半区 LMA/trampoline 或高半区内核文本 (>=0x1000)
/// - 其他 CS: 视为帧已写坏
///
/// 正常路径不改变任何状态；非法时打印后 halt，避免继续 iretq 把静默带进
/// 下一次异常。
pub fn validate_irq_frame(stage: &[u8], f: &InterruptFrame) {
    // IRQ 只可能从用户代码段 0x23 或内核代码段 0x08 进入; 其他 CS 说明
    // 帧本身已被写坏 (典型: 0 值被当成内核路径), 必须在 iretq 前 fail-closed.
    if f.cs != 0x23 && f.cs != 0x08 {
        fatal(stage, f);
    }
    let user = f.cs == 0x23;
    let ok = if user {
        f.rip >= USER_TEXT_MIN && f.rip < USER_TOP
    } else {
        // 内核代码存在低半区恒等/LMA 与高半区别名两种合法视图, 不能只认高半区.
        f.rip >= KERNEL_LOW_TEXT_MIN
    };
    if !ok {
        fatal(stage, f);
    }
}

/// 校验即将被 `process_switch_asm` 恢复的上下文。
///
/// 只接受 0x23/0x08 两个代码段选择子；CS=0 等未初始化形态一律 fail-closed。
/// 用户上下文出现 RIP=0x3 会在切换前被拦截，而不是等 `process_switch_asm`
/// 按内核路径 `jmp [rip]` 后在 ring0 触发 #UD。
#[cfg(target_arch = "x86_64")]
pub fn validate_process_context(pid: u64, c: &crate::privileged::proc::types::ProcessContext) {
    if c.cs == 0x23 {
        if c.rip < USER_TEXT_MIN || c.rip >= USER_TOP || c.rsp < USER_TEXT_MIN || c.rsp >= USER_TOP
        {
            fatal_context(b"user", pid, c);
        }
    } else if c.cs == 0x08 {
        if c.rip < KERNEL_LOW_TEXT_MIN {
            fatal_context(b"kernel", pid, c);
        }
    } else {
        // cs=0 (未初始化) 或任何非 0x23/0x08 选择子: process_switch_asm 会
        // 按内核路径 jmp [rip], 若 rip 同时是脏值就会在 ring0 直接 #UD.
        fatal_context(b"bad-cs", pid, c);
    }
}

// ============================================================================
// panic 黑匣子: 「panic 那一刻」的页表归属 + 最近若干帧心跳 (纯只读诊断)
// ============================================================================
//
// 为什么需要它: `[PANIC]` 链路已被 P5 确定性实验证实可达 (见 verdict §十四),
// 但自然发生的 panic 一次也没抓到 —— 因为事后日志只能看到「panic 之后」,
// 看不到「panic 之前那一帧心跳」和「panic 时到底跑在哪张页表上」。
// 这里把这两件事在 panic 入口一次性打印出来, 让下一次自然命中即可判定:
//   cr3 与 user 同帧 ⇒ 内核正跑在用户页表上 (窗口缺陷直接命中);
//   cr3 与 kern/root 同帧 ⇒ 页表是对的, 该往向量/帧内容方向查。

/// 心跳快照环深度 (足够覆盖 8 × HB 间隔 = 40s, 远超单轮压测时长).
const HB_RING_N: usize = 8;
/// 每帧快照字段数: tick, nmi, ne, nx, ne1, nx1, c0, c1.
const HB_RING_F: usize = 8;

/// seqlock 序号: 奇数 = 正在写, 偶数 = 已写完可读.
static HB_SEQ: AtomicU64 = AtomicU64::new(0);
static HB_RING: [[AtomicU64; HB_RING_F]; HB_RING_N] =
    [const { [const { AtomicU64::new(0) }; HB_RING_F] }; HB_RING_N];

/// 记一帧心跳快照. 只做 9 次 Relaxed 原子写, 不打印/不加锁/不关中断,
/// 因此不会改变压测时序 (这是它和 `ckpt` 的区别 —— 后者曾因开销被置空).
pub fn hb_record(f: [u64; HB_RING_F]) {
    let s = HB_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    let slot = (((s - 1) / 2) as usize) % HB_RING_N;
    let mut i = 0;
    while i < HB_RING_F {
        HB_RING[slot][i].store(f[i], Ordering::Relaxed);
        i += 1;
    }
    HB_SEQ.store(s + 1, Ordering::Release);
}

fn read_cs() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let v: u16;
        // SAFETY: 只读段寄存器; `nomem/nostack` 成立 (不改内存与栈).
        unsafe {
            core::arch::asm!("mov {:x}, cs", out(reg) v, options(nomem, nostack, preserves_flags));
        }
        u64::from(v)
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

fn read_rflags() -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        let v: u64;
        // SAFETY: 压栈再弹回同一寄存器, 净栈变化为 0; 只读标志寄存器.
        unsafe {
            core::arch::asm!("pushfq; pop {}", out(reg) v, options(nomem));
        }
        v
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        0
    }
}

/// panic 入口快照: 本核现场 + 页表归属 + 最近心跳环. 只读, 不改任何状态.
pub fn panic_snapshot() {
    let cpu = u64::from(crate::privileged::smp::current_cpu_index());
    let cr3 = read_cr3();
    let root = crate::privileged::mm::read_kernel_root_asm();
    let user = crate::privileged::mm::read_user_cr3_asm();
    let kern = crate::privileged::mm::kpti::kpti_kernel_pml4();

    serial_write_bytes(b"[PANIC-SNAP]");
    field(b"cpu", cpu);
    field(b"cs", read_cs());
    field(b"rflags", read_rflags());
    field(b"rsp", read_rsp());
    field(b"cr3", cr3);
    field(b"root", root);
    field(b"user", user);
    field(b"kern", kern);

    // 归属判定: 只比页帧号 (低 12 位是 PCID/PWT 等标志位, 不参与归属).
    let mask = !0xFFFu64;
    let tag: &[u8] = if user != 0 && (cr3 & mask) == (user & mask) {
        b"USER-TABLE"
    } else if (kern != 0 && (cr3 & mask) == (kern & mask))
        || (root != 0 && (cr3 & mask) == (root & mask))
    {
        b"KERNEL-TABLE"
    } else {
        b"OTHER"
    };
    serial_write_bytes(b" table=");
    serial_write_bytes(tag);

    let (e0, x0) = crate::privileged::timer::hardlockup::nmi_gate(0);
    let (e1, x1) = crate::privileged::timer::hardlockup::nmi_gate(1);
    field(b"ne0", e0);
    field(b"nx0", x0);
    field(b"ne1", e1);
    field(b"nx1", x1);
    field(b"nmi", crate::privileged::timer::hardlockup::nmi_seen());
    field(b"ticks0", crate::privileged::timer::hardlockup::ticks_of(0));
    field(b"ticks1", crate::privileged::timer::hardlockup::ticks_of(1));
    serial_write_bytes(b"\n");

    // 最近心跳环: 从最新一帧倒序打印 (被 panic 打断前的最后几帧).
    let seq = HB_SEQ.load(Ordering::Acquire);
    let done = if seq.is_multiple_of(2) { seq } else { seq - 1 };
    let frames = (done / 2) as usize;
    let n = if frames > HB_RING_N {
        HB_RING_N
    } else {
        frames
    };
    serial_write_bytes(b"[PANIC-HB]");
    let mut k = 0;
    while k < n {
        let idx = (frames - 1 - k) % HB_RING_N;
        serial_write_bytes(if k == 0 { b" last=" } else { b"," });
        field(b"t", HB_RING[idx][0].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"nmi", HB_RING[idx][1].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"ne", HB_RING[idx][2].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"nx", HB_RING[idx][3].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"ne1", HB_RING[idx][4].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"nx1", HB_RING[idx][5].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"c0", HB_RING[idx][6].load(Ordering::Relaxed));
        serial_write_bytes(b"/");
        field(b"c1", HB_RING[idx][7].load(Ordering::Relaxed));
        k += 1;
    }
    if n == 0 {
        serial_write_bytes(b" none");
    }
    serial_write_bytes(b"\n");
    // 同一份现场里附带 #PF/#GP 判别环, 让终止型/重试型一次就能分开.
    fault_ring_dump();
}

// ============================================================================
// H-RF 判别环: #GP/#PF 每核计数 + 末例现场 (只写 .bss, 不改分发)
// ============================================================================
//
// 目的: 把「静默停摆」拆成两类互斥机制 ——
//   终止型: 走到 kernel_panic → cli;hlt (§14 已证链路可达)
//   重试型: fault → 处理器 → iretq → 同一指令再 fault 的无限环 (H-RF, §17.5)
// 判据: 冻结核的 #PF/#GP 计数若单调暴涨且末例 rip/cr2 恒定 ⇒ H-RF 成立.
// 成本: 每次 fault 5 次 store, 不打印、不加锁、不关中断, 不改异常分发.

const FR_CPUS: usize = 4;
const FR_N: usize = 4;

static FR_SEQ: [AtomicU64; FR_CPUS] = [const { AtomicU64::new(0) }; FR_CPUS];
static FR_PF: [AtomicU64; FR_CPUS] = [const { AtomicU64::new(0) }; FR_CPUS];
static FR_GP: [AtomicU64; FR_CPUS] = [const { AtomicU64::new(0) }; FR_CPUS];
static FR_RIP: [[AtomicU64; FR_N]; FR_CPUS] =
    [const { [const { AtomicU64::new(0) }; FR_N] }; FR_CPUS];
static FR_ERR: [[AtomicU64; FR_N]; FR_CPUS] =
    [const { [const { AtomicU64::new(0) }; FR_N] }; FR_CPUS];
static FR_CR2: [[AtomicU64; FR_N]; FR_CPUS] =
    [const { [const { AtomicU64::new(0) }; FR_N] }; FR_CPUS];
static FR_VEC: [[AtomicU64; FR_N]; FR_CPUS] =
    [const { [const { AtomicU64::new(0) }; FR_N] }; FR_CPUS];

/// 记一次 #GP(13)/#PF(14). 只允许在异常入口调用.
pub fn fault_record(vector: u64, err: u64, rip: u64, cr2: u64) {
    let cpu = (crate::arch!(cpu_id()) as usize) % FR_CPUS;
    match vector {
        14 => {
            FR_PF[cpu].fetch_add(1, Ordering::Relaxed);
        }
        13 => {
            FR_GP[cpu].fetch_add(1, Ordering::Relaxed);
        }
        _ => return,
    }
    let s = FR_SEQ[cpu].fetch_add(1, Ordering::Relaxed);
    let i = usize::try_from(s).unwrap_or(usize::MAX) % FR_N;
    FR_VEC[cpu][i].store(vector, Ordering::Relaxed);
    FR_RIP[cpu][i].store(rip, Ordering::Relaxed);
    FR_ERR[cpu][i].store(err, Ordering::Relaxed);
    FR_CR2[cpu][i].store(cr2, Ordering::Relaxed);
}

/// 打印每核 #PF/#GP 计数与最近一例. 供 NMI LOCKUP / panic 快照调用.
pub fn fault_ring_dump() {
    let mut cpu = 0;
    while cpu < FR_CPUS {
        let pf = FR_PF[cpu].load(Ordering::Relaxed);
        let gp = FR_GP[cpu].load(Ordering::Relaxed);
        // 只打印有记录的核, 避免 SMP2 下两行噪声.
        if pf != 0 || gp != 0 {
            let s = FR_SEQ[cpu].load(Ordering::Relaxed);
            let last = if s == 0 {
                None
            } else {
                Some(usize::try_from(s - 1).unwrap_or(usize::MAX) % FR_N)
            };
            serial_write_bytes(b"[FAULT] c");
            dec(cpu as u64);
            field(b"pf", pf);
            field(b"gp", gp);
            if let Some(i) = last {
                field(b"vec", FR_VEC[cpu][i].load(Ordering::Relaxed));
                field(b"rip", FR_RIP[cpu][i].load(Ordering::Relaxed));
                field(b"err", FR_ERR[cpu][i].load(Ordering::Relaxed));
                field(b"cr2", FR_CR2[cpu][i].load(Ordering::Relaxed));
            }
            serial_write_bytes(b"\n");
        }
        cpu += 1;
    }
}

// ── 二十一、P13: 静默停摆自描述 (心跳驱动, 常态零输出) ────────────────────
//
// 压测在 25s 上限处只会报一行超时, 无法区分「所有任务都阻塞」与「某任务在
// 用户态空转」—— 前者是内核丢唤醒, 后者是用户代码死循环, 处置完全不同.
// 本装置用一条最便宜的判据把两者分开:
//
//   **连续 2 个心跳周期 (HEARTBEAT_INTERVAL_TICKS=5000, 约 5s/周期) 零 syscall**
//
// 命中时打印两核各自的「当前任务 PID」与「最近若干次 syscall 的
// (pid, 用户 rip, 用户 rsp)」. 读法:
//   - 某核 current 非空且其最后一次 syscall 的 rip 落在用户区间 → 空转/死循环;
//   - 两核 current 都是空闲任务, 而环形里还有 5 号进程的现场 → 全阻塞,
//     卡点就在它最后一次 syscall 之后.
//
// 成本: 每次 syscall 5 条无锁原子操作 (1 计数 + 4 落位). **不取任何锁** ——
// 心跳跑在中断上下文且 IF=0, 一旦去抢 `process.context` / `PROCESS_TABLE` 的锁,
// 与本核被中断时正持锁的情形互等即死锁.
const SW_CPUS: usize = 4;
const SW_N: usize = 8;
/// 连续多少个心跳周期零 syscall 才判定停摆 (2 ≈ 10s, 远高于任何正常静默).
const STALL_MISS_LIMIT: u32 = 2;
/// 每轮最多打印几次, 防止停摆后每个心跳刷屏淹没串口.
const STALL_REPORT_LIMIT: u32 = 3;

static SYSCALL_SEQ: AtomicU64 = AtomicU64::new(0);
static SW_SEQ: [AtomicU64; SW_CPUS] = [const { AtomicU64::new(0) }; SW_CPUS];
static SW_PID: [[AtomicU64; SW_N]; SW_CPUS] =
    [const { [const { AtomicU64::new(0) }; SW_N] }; SW_CPUS];
static SW_RIP: [[AtomicU64; SW_N]; SW_CPUS] =
    [const { [const { AtomicU64::new(0) }; SW_N] }; SW_CPUS];
static SW_RSP: [[AtomicU64; SW_N]; SW_CPUS] =
    [const { [const { AtomicU64::new(0) }; SW_N] }; SW_CPUS];
/// 每次 syscall 的入口编号 (P10-1); 与 `SW_PID/SW_RIP/SW_RSP` 同槽位.
static SW_NR: [[AtomicU64; SW_N]; SW_CPUS] =
    [const { [const { AtomicU64::new(0) }; SW_N] }; SW_CPUS];
static STALL_LAST_SEQ: AtomicU64 = AtomicU64::new(0);
static STALL_MISS: AtomicU32 = AtomicU32::new(0);
static STALL_REPORTS: AtomicU32 = AtomicU32::new(0);

/// syscall 入口落位. 只读语义: 不参与任何调度/退出判定.
///
/// `nr` 是入口 `rax` (syscall 号), 必须在 dispatch 改写返回值之前取值.
pub fn syscall_note(pid: u64, nr: u64, rip: u64, rsp: u64) {
    SYSCALL_SEQ.fetch_add(1, Ordering::Relaxed);
    let cpu = (crate::arch!(cpu_id()) as usize) % SW_CPUS;
    let s = SW_SEQ[cpu].fetch_add(1, Ordering::Relaxed);
    let i = usize::try_from(s).unwrap_or(usize::MAX) % SW_N;
    SW_PID[cpu][i].store(pid, Ordering::Relaxed);
    SW_NR[cpu][i].store(nr, Ordering::Relaxed);
    SW_RIP[cpu][i].store(rip, Ordering::Relaxed);
    SW_RSP[cpu][i].store(rsp, Ordering::Relaxed);
}

/// 心跳钩子: 判据成立时自描述一次 (每轮最多 `STALL_REPORT_LIMIT` 次).
pub fn stall_watch(tick: u64) {
    let seq = SYSCALL_SEQ.load(Ordering::Relaxed);
    if seq != STALL_LAST_SEQ.load(Ordering::Relaxed) {
        // 有进展: 清空 miss 账. 记录值同时前移, 下个周期从新基线比较.
        STALL_LAST_SEQ.store(seq, Ordering::Relaxed);
        STALL_MISS.store(0, Ordering::Relaxed);
        return;
    }
    let miss = STALL_MISS.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    if miss < STALL_MISS_LIMIT {
        return;
    }
    if STALL_REPORTS.fetch_add(1, Ordering::Relaxed) >= STALL_REPORT_LIMIT {
        return;
    }
    stall_dump(tick, seq, miss);
}

/// 停摆现场: 两核 (current, 最近 syscall 环形). 只读原子, 不取锁.
fn stall_dump(tick: u64, seq: u64, miss: u32) {
    serial_write_bytes(b"\n[STALL] no-syscall tick=");
    dec(tick);
    serial_write_bytes(b" miss=");
    dec(u64::from(miss));
    field(b"sys", seq);
    serial_write_bytes(b"\n");
    let mut cpu = 0;
    let online = crate::privileged::smp::get_cpu_count() as usize;
    while cpu < SW_CPUS && cpu < online {
        let n = SW_SEQ[cpu].load(Ordering::Relaxed);
        let cur = crate::privileged::proc::scheduler::Scheduler::current_on(
            u32::try_from(cpu).unwrap_or(u32::MAX),
        );
        if n != 0 || cur.is_some() {
            serial_write_bytes(b"[STALL] c");
            dec(cpu as u64);
            serial_write_bytes(b" cur=");
            match cur {
                Some(pid) => dec(u64::from(pid)),
                None => serial_write_bytes(b"-"),
            }
            field(b"n", n);
            // 最近的在前: k=0 是最后一次 syscall.
            let mut k = 0u64;
            while k < SW_N as u64 && k < n {
                let idx = usize::try_from(n - 1 - k).unwrap_or(usize::MAX) % SW_N;
                serial_write_bytes(b" | ");
                dec(SW_PID[cpu][idx].load(Ordering::Relaxed));
                serial_write_bytes(b":");
                hex(SW_RIP[cpu][idx].load(Ordering::Relaxed));
                serial_write_bytes(b":");
                hex(SW_RSP[cpu][idx].load(Ordering::Relaxed));
                serial_write_bytes(b":");
                dec(SW_NR[cpu][idx].load(Ordering::Relaxed));
                k += 1;
            }
            serial_write_bytes(b"\n");
        }
        cpu += 1;
    }
}

// ── 二十一之二、P8: CLEARTID 环与用户 #PF 现场 ─────────────────────────────
//
// P8 的失败签名是用户态取指缺页 `rip=0/cr2=0`; P13 的 syscall 环只能回答
// "最后一次 syscall 的用户 rip/rsp", 不能回答 "退出清理是否把 CLEARTID 写到
// 线程栈". 本段补一条独立的 per-CPU CLEARTID 环, 并在用户 #PF 且 RIP 落在
// 低地址时把两条环 + 故障栈 `[rsp-64, rsp+64)` 一次性落串口.
//
// 约束同 P13: 只做常量次原子写, 不分配、不取锁、不解引用用户指针; 故障栈
// 通过 `copy_from_user` 的逐页 pin 路径读取, 失败输出 NA。

const CT_CPUS: usize = 4;
const CT_N: usize = 8;

static CT_SEQ: [AtomicU64; CT_CPUS] = [const { AtomicU64::new(0) }; CT_CPUS];
static CT_PID: [[AtomicU64; CT_N]; CT_CPUS] =
    [const { [const { AtomicU64::new(0) }; CT_N] }; CT_CPUS];
static CT_TID: [[AtomicU64; CT_N]; CT_CPUS] =
    [const { [const { AtomicU64::new(0) }; CT_N] }; CT_CPUS];

/// 退出清理读取到非零 CLEARTID 时落位; 只记原始用户地址, 不读该地址.
pub fn clear_tid_note(pid: u64, clear_tid: u64) {
    let cpu = (crate::arch!(cpu_id()) as usize) % CT_CPUS;
    let s = CT_SEQ[cpu].fetch_add(1, Ordering::Relaxed);
    let i = usize::try_from(s).unwrap_or(usize::MAX) % CT_N;
    CT_PID[cpu][i].store(pid, Ordering::Relaxed);
    CT_TID[cpu][i].store(clear_tid, Ordering::Relaxed);
}

/// P8 用户 #PF 现场: 异常帧 + 本核 syscall/CLEARTID 环 + `[rsp-64, rsp+64)`.
///
/// 只由 `idt/table.rs` 在 `vector == 14 && user && rip < 0x10000` 时调用.
/// 输出走 COM1 裸写, 不依赖 klog 锁; 任何环为空/栈读取失败都显式打印 NA/0.
pub fn p8_dump(frame: &InterruptFrame) {
    let cpu = (crate::arch!(cpu_id()) as usize) % SW_CPUS;
    let rip = frame.rip;
    let rsp = frame.rsp;
    let err = frame.err_code;
    // SAFETY: 由 IDT #PF 处理器在 Ring 0 的中断上下文调用, CR2 即本次异常现场.
    let cr2 = unsafe { InterruptFrame::fault_address() };

    serial_write_bytes(b"\n[P8] fault");
    field(b"rip", rip);
    field(b"rsp", rsp);
    field(b"err", err);
    field(b"cr2", cr2);

    let n = SW_SEQ[cpu].load(Ordering::Relaxed);
    serial_write_bytes(b"\n[P8] sys");
    field(b"cpu", cpu as u64);
    field(b"n", n);
    let mut k = 0u64;
    while k < SW_N as u64 && k < n {
        let idx = usize::try_from(n - 1 - k).unwrap_or(usize::MAX) % SW_N;
        serial_write_bytes(b"\n[P8] s");
        dec(k);
        field(b"pid", SW_PID[cpu][idx].load(Ordering::Relaxed));
        field(b"nr", SW_NR[cpu][idx].load(Ordering::Relaxed));
        field(b"rip", SW_RIP[cpu][idx].load(Ordering::Relaxed));
        field(b"rsp", SW_RSP[cpu][idx].load(Ordering::Relaxed));
        k += 1;
    }

    let cn = CT_SEQ[cpu].load(Ordering::Relaxed);
    serial_write_bytes(b"\n[P8] clear");
    field(b"n", cn);
    let mut j = 0u64;
    while j < CT_N as u64 && j < cn {
        let idx = usize::try_from(cn - 1 - j).unwrap_or(usize::MAX) % CT_N;
        serial_write_bytes(b"\n[P8] c");
        dec(j);
        field(b"pid", CT_PID[cpu][idx].load(Ordering::Relaxed));
        field(b"tid", CT_TID[cpu][idx].load(Ordering::Relaxed));
        j += 1;
    }

    let root = crate::privileged::mm::vmm::get_current_pml4();
    p8_dump_page(root, rsp);
    p8_dump_stack(root, rsp);
    serial_write_bytes(b"\n");
}

/// P8 取证: 故障栈页的 PTE / 物理帧 / 帧计数 / COW 标记与四级页表帧归属.
fn p8_dump_page(root: u64, rsp: u64) {
    // P8 追加：故障栈页的 PTE / 物理帧 / 帧计数 / COW 标记，用于区分
    // “COW 复制漏拷” 与 “帧被提前归还后重用”。只读页表与 PMM 元数据。
    let page = rsp & !0xFFF;
    serial_write_bytes(b"\n[P8] page");
    field(b"va", page);
    field(b"cr3", read_cr3());
    field(b"uroot", root);
    if let Some(pte) =
        crate::privileged::mm::Vmm::get_pte_value(root, crate::privileged::mm::VirtAddr(page))
    {
        field(b"pte", pte);
    }
    if let Some(t) =
        crate::privileged::mm::Vmm::translate_in_pml4(root, crate::privileged::mm::VirtAddr(page))
    {
        let phys = t.phys.as_u64() & 0x000F_FFFF_FFFF_F000;
        field(b"phys", phys);
        field(b"w", u64::from(t.writable));
        let pmm = crate::privileged::mm::pmm::get_pmm();
        field(
            b"ref",
            u64::from(pmm.frame_ref_count(crate::privileged::mm::PhysAddr(phys))),
        );
        field(
            b"cow",
            u64::from(pmm.frame_cow_test(crate::privileged::mm::PhysAddr(phys))),
        );
        let (af, al, rf, rl) = pmm.frame_owner_report(crate::privileged::mm::PhysAddr(phys));
        serial_write_bytes(b" alloc=");
        serial_write_bytes(af.as_bytes());
        serial_write_bytes(b":");
        field(b"", u64::from(al));
        serial_write_bytes(b" free=");
        serial_write_bytes(rf.as_bytes());
        serial_write_bytes(b":");
        field(b"", u64::from(rl));
    }

    // P8 追加：0x40D000 四级页表帧的归属（谁分配/谁归还）。若 PT 帧
    // 的 free 槽有值或 alloc 站点来自别的进程建表路径，即页表帧被提前归还/重用。
    if let Some(frames) =
        crate::privileged::mm::Vmm::debug_table_frames(root, crate::privileged::mm::VirtAddr(page))
    {
        serial_write_bytes(b"\n[P8] tables");
        for (i, f) in frames.iter().enumerate() {
            serial_write_bytes(b" t");
            dec(u64::try_from(i).unwrap_or(0));
            field(b"", *f);
            let pmm = crate::privileged::mm::pmm::get_pmm();
            field(
                b"ref",
                u64::from(pmm.frame_ref_count(crate::privileged::mm::PhysAddr(*f))),
            );
            let (af, al, rf, rl) = pmm.frame_owner_report(crate::privileged::mm::PhysAddr(*f));
            serial_write_bytes(b" alloc=");
            serial_write_bytes(af.as_bytes());
            serial_write_bytes(b":");
            field(b"", u64::from(al));
            serial_write_bytes(b" free=");
            serial_write_bytes(rf.as_bytes());
            serial_write_bytes(b":");
            field(b"", u64::from(rl));
        }
    }
}

/// P8 取证: 只经页表 + 直接映射读故障栈窗口, 不走 `copy_from_user`
/// (后者在页缺失时会触发匿名缺页并清零整页, 抹掉旧栈内容).
fn p8_dump_stack(root: u64, rsp: u64) {
    // 只经页表 + 直接映射读物理帧, 绝不走 copy_from_user: 后者会在页缺失时
    // 触发匿名缺页并清零整页, 把待取证的旧栈内容抹掉.
    let read_phys = |va: u64| -> u64 {
        let page_va = va & !0xFFF;
        let Some(pte) = crate::privileged::mm::Vmm::get_pte_value(
            root,
            crate::privileged::mm::VirtAddr(page_va),
        ) else {
            return 0;
        };
        if pte & 1 == 0 {
            return 0;
        }
        let phys = (pte & 0x000F_FFFF_FFFF_F000) + (va & 0xFFF);
        // SAFETY: phys 来自当前用户页表 present leaf, 直接映射可读.
        unsafe {
            core::ptr::read_volatile(
                crate::privileged::mm::PhysAddr(phys).to_virt().0 as *const u64,
            )
        }
    };
    let mut below = [0u64; 8];
    let mut above = [0u64; 8];
    let mut i = 0usize;
    while i < 8 {
        if rsp >= 64 {
            below[i] = read_phys(rsp - 64 + (i as u64) * 8);
        }
        above[i] = read_phys(rsp + (i as u64) * 8);
        i += 1;
    }
    serial_write_bytes(b"\n[P8] stack");
    field(b"rsp", rsp);
    serial_write_bytes(b" below=");
    for word in below {
        field(b"q", word);
    }
    serial_write_bytes(b" above=");
    for word in above {
        field(b"q", word);
    }
    serial_write_bytes(b"\n");
}

// ── 二十二、P15: 停摆核的 NMI 取样 (判「内核自旋」还是「宿主没调度」) ──────────
//
// P13 只能证明「该核整段时间没进 syscall」, 剩下两种物理解释在客机侧完全同形:
//   (a) 宿主没把这个 vCPU 调度到物理核 → 客机一条指令都没执行;
//   (b) 客机在该核上 IF=0 自旋 → 有指令在跑, 但永不返回.
// 唯一区别是「那一瞬间的 RIP」, 而 IF=0 的核不会被定时器打断, 只有 NMI 能落进去.
//
// 做法: 心跳里发现某核 tick 连续 2 个周期(≈10s)零推进 → 从本核向它发**一次**
// NMI 并等待 ICR 投递完成; NMI 处理器把被打断点的 CS/RIP/RFLAGS/RSP 落槽,
// 下一个心跳回读打印. 判读:
//   - 槽位有值且 rip 落在内核区间 → (b), 该 RIP 就是卡死点;
//   - 槽位有值且 rip 落在 idle 的 hlt 自环 → 该核只是空闲, 不是停摆;
//   - poke 后 2 个心跳(≈10s)槽位仍空 → NMI 根本到不了 ⇒ (a) 宿主没调度该 vCPU.
//
// 边界: 只取样. 不打印 LOCKUP, 不改任何判据, 不影响整轮结果; 每核每个停摆片段
// 至多 1 次 poke + 1 行输出, tick 一有推进即清零, 正常轮零输出.
// 必须用 `send_nmi_ipi_wait`: 不等 ICR 空闲的版本会与 TLB shootdown 抢同一个
// 寄存器, 实测能在 25s 内把整机拖死 (见 hardlockup.rs 的 POKE_INTERVAL 注释).
const NS_CPUS: usize = 4;
/// 连续多少个心跳周期零 tick 才 poke (2 ≈ 10s: 正常轮整段才 5.5s, 不会误触).
const NS_POKE_MISS: u32 = 2;
/// poke 之后再等多少个心跳仍无样本则判 MISS (4 ≈ poke 后 2 个周期).
const NS_MISS_LIMIT: u32 = 4;

static NS_PENDING: [AtomicU8; NS_CPUS] = [const { AtomicU8::new(0) }; NS_CPUS];
static NS_GAVEUP: [AtomicU8; NS_CPUS] = [const { AtomicU8::new(0) }; NS_CPUS];
static NS_MISS: [AtomicU8; NS_CPUS] = [const { AtomicU8::new(0) }; NS_CPUS];
static NS_LASTTICK: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_SEQ: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_PRINTED: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_CS: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_RIP: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_RFL: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_RSP: [AtomicU64; NS_CPUS] = [const { AtomicU64::new(0) }; NS_CPUS];
static NS_POKES: AtomicU64 = AtomicU64::new(0);
static NS_MISSES: AtomicU64 = AtomicU64::new(0);

/// NMI 处理器内的取样落盘: 只在本核「被 poke 过且尚未回样」时写.
///
/// 常态的 RTC 2Hz NMI 不带 pending, 只做一次 Relaxed 读就返回, 不扰动时序.
pub fn nmi_sample_record(frame: &InterruptFrame) {
    let cpu = (crate::arch!(cpu_id()) as usize) % NS_CPUS;
    if NS_PENDING[cpu].load(Ordering::Acquire) == 0 {
        return;
    }
    NS_CS[cpu].store(frame.cs, Ordering::Relaxed);
    NS_RIP[cpu].store(frame.rip, Ordering::Relaxed);
    NS_RFL[cpu].store(frame.rflags, Ordering::Relaxed);
    NS_RSP[cpu].store(frame.rsp, Ordering::Relaxed);
    NS_SEQ[cpu].fetch_add(1, Ordering::Release);
    NS_PENDING[cpu].store(0, Ordering::Release);
}

/// 心跳钩子: 每核 tick 停滞超阈值就 poke 一次并回读样本. 常态零输出.
pub fn nmi_sample_watch() {
    let online = crate::privileged::smp::get_cpu_count() as usize;
    let me = crate::privileged::smp::current_cpu_index() as usize;
    let mut cpu = 0;
    while cpu < NS_CPUS && cpu < online {
        let t = crate::privileged::timer::hardlockup::ticks_of(cpu);
        let prev = NS_LASTTICK[cpu].swap(t, Ordering::Relaxed);

        // 先回读: 样本到达就打印一次并消费本片段.
        let seq = NS_SEQ[cpu].load(Ordering::Acquire);
        if seq != NS_PRINTED[cpu].load(Ordering::Relaxed) {
            NS_PRINTED[cpu].store(seq, Ordering::Relaxed);
            ns_dump(cpu, t, seq);
            NS_GAVEUP[cpu].store(1, Ordering::Relaxed);
            NS_MISS[cpu].store(0, Ordering::Relaxed);
        }

        // 无基线 (该核还没起来) 不下结论; 本核由别处负责, 不自己戳自己.
        if prev == 0 || t == 0 || cpu == me {
            cpu += 1;
            continue;
        }
        if t != prev {
            // 有推进: 本片段结束, 清账.
            NS_PENDING[cpu].store(0, Ordering::Relaxed);
            NS_GAVEUP[cpu].store(0, Ordering::Relaxed);
            NS_MISS[cpu].store(0, Ordering::Relaxed);
            cpu += 1;
            continue;
        }
        if NS_GAVEUP[cpu].load(Ordering::Relaxed) != 0 {
            cpu += 1;
            continue;
        }
        let m = u32::from(NS_MISS[cpu].fetch_add(1, Ordering::Relaxed)) + 1;
        if m == NS_POKE_MISS && NS_PENDING[cpu].load(Ordering::Acquire) == 0 {
            let hw = crate::privileged::smp::get_hw_id(u32::try_from(cpu).unwrap_or(u32::MAX));
            if hw != 0xFFFF {
                // 目的字段是 8 位 (xAPIC 重定向表硬件宽度): 掩码即显式收窄契约.
                crate::privileged::arch::x86_64::apic::send_nmi_ipi_wait((hw & 0xFF) as u8);
                NS_PENDING[cpu].store(1, Ordering::Release);
                let n = NS_POKES.fetch_add(1, Ordering::Relaxed) + 1;
                serial_write_bytes(b"\n[NMI-SAMP] c");
                dec(cpu as u64);
                field(b"tick", t);
                field(b"poke", n);
                serial_write_bytes(b" sent\n");
            }
        } else if m >= NS_MISS_LIMIT && NS_PENDING[cpu].load(Ordering::Acquire) != 0 {
            NS_PENDING[cpu].store(0, Ordering::Relaxed);
            NS_GAVEUP[cpu].store(1, Ordering::Relaxed);
            NS_MISSES.fetch_add(1, Ordering::Relaxed);
            serial_write_bytes(b"\n[NMI-SAMP] c");
            dec(cpu as u64);
            field(b"tick", t);
            serial_write_bytes(b" MISS: no nmi in 2 hb (host did not schedule vcpu)\n");
        }
        cpu += 1;
    }
}

fn ns_dump(cpu: usize, tick: u64, seq: u64) {
    serial_write_bytes(b"\n[NMI-SAMP] c");
    dec(cpu as u64);
    field(b"tick", tick);
    field(b"n", seq);
    field(b"cs", NS_CS[cpu].load(Ordering::Relaxed));
    field(b"rip", NS_RIP[cpu].load(Ordering::Relaxed));
    field(b"rfl", NS_RFL[cpu].load(Ordering::Relaxed));
    field(b"rsp", NS_RSP[cpu].load(Ordering::Relaxed));
    serial_write_bytes(b"\n");
}

/// P15 装置自测 (已知答案验证用): 给本核挂 pending 并向自己发一次 NMI.
///
/// 一次调用即可验证整条链: ICR 写 → NMI 投递 (IF=0 也成立) → vector 2 →
/// `nmi_sample_record` 落槽 → 下个心跳 `ns_dump` 打印. 只在临时验证构建里被调.
pub fn p15_selftest() {
    let me = crate::privileged::smp::current_cpu_index();
    let hw = crate::privileged::smp::get_hw_id(me);
    serial_write_bytes(b"\n[NMI-SAMP] selftest arm c");
    dec(u64::from(me));
    field(b"hw", u64::from(hw));
    serial_write_bytes(b"\n");
    if hw == 0xFFFF {
        return;
    }
    NS_PENDING[(me as usize) % NS_CPUS].store(1, Ordering::Release);
    // 目的字段是 8 位 (xAPIC 重定向表硬件宽度): 掩码即显式收窄契约.
    crate::privileged::arch::x86_64::apic::send_nmi_ipi_wait((hw & 0xFF) as u8);
}
