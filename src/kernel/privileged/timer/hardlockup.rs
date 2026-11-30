//! NMI 硬锁看门狗 (x86_64).
//!
//! ## 为什么需要它
//!
//! 残余的"系统级静默停摆"表现为**串口整体归零**: 两核都不再产生内核活动,
//! 连每 2.5s 一条的心跳 `[HB] tick=` 也停。这类现场用任何"取锁打印"的路径都
//! 采不到 —— console/klog 锁本身可能就是死锁对象。唯一能在 `IF=0` 与
//! 持锁自旋中仍被投递的中断是 **NMI**。
//!
//! ## 触发源 (实测约束下的唯一可行解)
//!
//! 固定镜像 `-M q35 -m 512 -smp 2`, CPU 模型 `qemu64`:
//! - `pmu = False`   → 没有性能计数器, PMU 溢出转 NMI 不可用;
//! - `x2apic = False`、`tsc-deadline = False` → 只能走 xAPIC MMIO;
//! - 宿主 `inject-nmi` 在 TCG 下返回成功但客户机收不到 (实测两次, 0 条 `[NMI]`)。
//!
//! 因此触发源必须由客户机自己产生、且不依赖 `IF`:
//! RTC 周期中断 (2 Hz) → IOAPIC GSI8 → **NMI 投递模式** → 物理目的地 BSP。
//!
//! ### 为什么不广播给两核
//!
//! IOAPIC 重定向表项只有 8 位目的地字段, 逻辑模式下它是**与逻辑 APIC ID 按位与**
//! 的掩码, 不是"核的位图"。实测本机 `LDR=0x0`(`DFR=0xffffffff`, flat), 逻辑 ID 为 0,
//! 故 `dest=0xFF` 匹配不到任何核 —— 实测 2.5s 内 0 次 NMI。改物理目的地 0 后
//! 同样条件下 8 次 NMI。结论: 硬件广播不可用, **每核覆盖靠 CPU 间互相戳**。
//!
//! ## 覆盖矩阵 (两核互保)
//!
//! - 每核 tick 里每 `POKE_INTERVAL` 个 tick 向另一核发一次 **NMI IPI**;
//! - BSP 另由 RTC 2Hz 直接 NMI。
//!
//! | 故障 | 谁发现 |
//! |---|---|
//! | 单核卡死 | 另一核的 IPI 戳到它 |
//! | 两核同时卡死 (真实停摆形态) | RTC 的 NMI 仍落在 BSP 上 |
//! | 单核 `IF=0` 长段 | IPI / RTC 都不受 `IF` 影响 |
//!
//! ## 判定与噪声
//!
//! NMI 到达时比较本核 tick 计数较上次 NMI 是否推进: 有推进就**静默返回**
//! (健康运行零串口输出, 不扰动时序), 连续 2 拍无推进才打印 `[NMI] cpu=N LOCKUP ...`。
#![cfg(target_arch = "x86_64")]

use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// 覆盖 SMP2 并留余量; 不按 `MAX_CPUS=1024` 展开以省 BSS.
const MAX_CPUS: usize = 16;
/// 向另一核发 NMI IPI 的间隔 (tick 数). **0 = 关闭互戳**.
///
/// 实测: 打开互戳后 5/5 次启动都在 25s 内静默死掉 (禁用时同镜像 20/20 通过)。
/// 机制高度指向 `send_nmi_ipi` 不判 ICR 投递状态就写 `ICR_LOW`, 与内核自己的
/// TLB shootdown IPI 抢同一个寄存器 → 丢一次 shootdown → 等待方永久自旋。
/// 因此默认关闭; 需要单核覆盖时再改用"判 ICR bit12 空闲后再发"的版本。
const POKE_INTERVAL: u64 = 0;

/// 每核 tick 计数 (`note_tick` 自增).
static TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 武装时记下的 BSP APIC ID. 重装置位时必须用它, **不能**用 `apic::get_id()`
/// —— 后者返回"当前正在跑的那颗核"的 id, 会让 GSI8 的 NMI 目的地随心跳在
/// 两核之间来回跳, cpu0 卡死时看门狗会看着健康的 cpu1 永远不报.
static BSP_APIC_ID: AtomicU64 = AtomicU64::new(0);
/// 是否已武装 (未武装时 NMI 一律按启动期自测打印).
static ARMED: AtomicU8 = AtomicU8::new(0);
/// 是否允许产生 NMI 触发源 (RTC → IOAPIC GSI8). 0 = 只记账与采样, 不投递 NMI.
///
/// 存在的唯一目的是 A/B: 把"看门狗的可观测开销"与"NMI 本身"拆成两个自变量.
/// `rearm_irq` 每次心跳都会重装 GSI8, 所以必须在它里面也判这一位, 否则只观测模式
/// 会被心跳悄悄重新武装.
static TRIGGER: AtomicU8 = AtomicU8::new(0);

/// 凭据阶段 (0 = 本核还没收到过 NMI).
static PHASE: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];
/// 上一次 tick 推进时的墙钟 (ns).
static LAST_NS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 上一次看到的 tick 值.
static SEEN_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 本核已报告次数 (防刷屏).
static REPORTS: [AtomicU8; MAX_CPUS] = [const { AtomicU8::new(0) }; MAX_CPUS];

/// 判定为卡死所需的"tick 完全不动"墙钟时长.
const STALL_NS: u64 = 2_500_000_000;
/// 每核最多打印几条 LOCKUP (之后保持沉默, 避免刷穿串口).
const MAX_REPORTS: u8 = 3;

/// 每核 `IA32_APIC_BASE` (MSR 0x1B) 快照 — bit11 EN=0 即该核 APIC 被整体关闭.
static APIC_BASE_SNAP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 每核 SVR (0xF0) 快照 — bit8 AS=0 即 LAPIC 软件关闭.
static SVR_SNAP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 每核 LAPIC 定时器当前计数 (0x390) 快照 — 接近 `u32::MAX` 说明被装了一个
/// 极长的单次到期, 该核会长时间不再 tick.
static TCUR_SNAP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 每核 LVT Timer (0x320) 快照 — bit16 mask=1 即本核周期 tick 被屏蔽.
static LVT_SNAP: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// 取证: 本核 LAPIC 定时器当前计数.
pub fn timer_count(cpu: usize) -> u64 {
    if cpu < MAX_CPUS {
        TCUR_SNAP[cpu].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// 取证: 本核 APIC 三件套 (`APIC_BASE`, `SVR`, `LVT_TIMER`).
pub fn apic_snap(cpu: usize) -> (u64, u64, u64) {
    if cpu < MAX_CPUS {
        (
            APIC_BASE_SNAP[cpu].load(Ordering::Relaxed),
            SVR_SNAP[cpu].load(Ordering::Relaxed),
            LVT_SNAP[cpu].load(Ordering::Relaxed),
        )
    } else {
        (0, 0, 0)
    }
}

#[inline]
fn snapshot_apic(cpu: usize) {
    let lo: u32;
    let hi: u32;
    // SAFETY: rdmsr 读 IA32_APIC_BASE 在 ring 0 合法, 无副作用.
    unsafe {
        core::arch::asm!("rdmsr", in("ecx") 0x1Bu32, out("eax") lo, out("edx") hi,
                         options(nomem, nostack, preserves_flags));
    }
    let base = (u64::from(hi) << 32) | u64::from(lo);
    let svr = crate::privileged::arch::x86_64::apic::apic_read(0x0F0);
    let lvt = crate::privileged::arch::x86_64::apic::apic_read(0x320);
    let tcur = crate::privileged::arch::x86_64::apic::apic_read(0x390);
    APIC_BASE_SNAP[cpu].store(base, Ordering::Relaxed);
    SVR_SNAP[cpu].store(u64::from(svr), Ordering::Relaxed);
    LVT_SNAP[cpu].store(u64::from(lvt), Ordering::Relaxed);
    TCUR_SNAP[cpu].store(u64::from(tcur), Ordering::Relaxed);
}

// ---------------------------------------------------------------------------
// 双点采样: 中断入口帧 / 续期尾部帧
//
// 单点采样的判别力问题: 心跳在 tick 入口打印, 此刻上一拍到期的定时器已停,
// `tcur` 必为 0、`lvt` 必未屏蔽 —— 续期成功与否都长这样 (3 个失败样本末帧
// 完全一致, 因此那一帧不能作为"...装填是对的"的证据). 只有把装填动作**之后**
// 的 `TMICT` (0x380, 定时器初值寄存器, 可回读) 读回来, 才能判定续期究竟有没有
// 把下一次到期写进硬件, 以及写进去的是不是一个人等不到的值.
//
// 两侧都**每拍**采: 停摆落在哪一拍不可预知, 100 拍一采会让致命那一拍落在采样
// 空档里, 于是永远只能看到"死前 0.1s 还健康". 代价是每拍约 10 次 LAPIC MMIO
// 读, 由 SNAP END 时刻回归兜底 (V6).
// ---------------------------------------------------------------------------

/// 中断入口帧: LVT Timer (0x320).
static EN_LVT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 中断入口帧: 当前计数 (0x390).
static EN_TCUR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 中断入口帧: 任务优先级 (0x80) — 高于向量优先级即形成投递闸门.
static EN_TPR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 中断入口帧: 在服务寄存器低两字 (0x100/0x110) — bit `0x30` 常驻即该向量未 EOI.
static EN_ISR0: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static EN_ISR1: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// 续期尾部帧: LVT Timer (0x320).
static TL_LVT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 续期尾部帧: 当前计数 (0x390) — 装填刚完成时应接近初值.
static TL_TCUR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 续期尾部帧: 初值寄存器回读 (0x380) — **本次装了多大的到期**.
static TL_TMICT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 续期尾部帧: 任务优先级 (0x80).
static TL_TPR: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 中断入口帧对应的 tick 序号.
static EN_SEQ: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 续期尾部帧对应的 tick 序号 — **判定"致命那一拍有没有走到续期"的唯一凭据**:
/// 停摆后若 `tail.seq == 冻结的 tick 数`, 说明续期执行过; 若比它小 1, 说明那一拍
/// 在续期之前就没有再执行. 两者外观 (lvt/tmict) 完全相同, 只看寄存器值分不开.
static TL_SEQ: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

// ── CR3 归属只读断言 (纯观测, 不改控制流) ────────────────────────────────
// 待检命题: "内核态硬件 CR3 恒 ∈ {全局内核根表, 本核 gs:KERNEL_PML4_OFF}".
// 该命题是"两值比较即可判定要不要换页表"的穷尽性前提, 此前只有代码级依据.
// 每拍在 tick 处理器里采一次: K-1c 起内核态（含用户态中断刚经入口切页表后）
// 应恒命中全局内核根；槽值只作为反例的诊断参照，不再作为独立合法值。
// 两者皆不中即 ODD, 记录当时的 CR3 与槽值, 供判读是"窗口"还是"陈旧槽".
/// CR3 == 全局内核根表的次数 (两核合计).
static P_GLOBAL: AtomicU64 = AtomicU64::new(0);
/// CR3 == 本核入口槽值 (K-1c 后槽=全局根, 正常恒 0) 的次数 (两核合计).
static P_KVIEW: AtomicU64 = AtomicU64::new(0);
/// 两者皆不等的次数 —— 命题的反例计数.
static P_ODD: AtomicU64 = AtomicU64::new(0);
/// 最后一个反例的硬件 CR3.
static P_ODD_CR3: AtomicU64 = AtomicU64::new(0);
/// 最后一个反例的本核入口槽值.
static P_ODD_SLOT: AtomicU64 = AtomicU64::new(0);

/// 一帧 LAPIC 定时器读数 (取证). 入口帧的 `tmict` 与尾部帧的 `isr*` 恒为 0.
#[derive(Clone, Copy, Default)]
pub struct TickSnap {
    /// LVT Timer (0x320): bit16 屏蔽, bit17 周期模式, 低 8 位向量.
    pub lvt: u64,
    /// 当前计数 (0x390).
    pub tcur: u64,
    /// 初值寄存器 (0x380): 只对尾部帧有意义.
    pub tmict: u64,
    /// 任务优先级 (0x80).
    pub tpr: u64,
    /// 在服务寄存器低两字: 只对入口帧有意义.
    pub isr0: u64,
    /// 在服务寄存器高两字: 只对入口帧有意义.
    pub isr1: u64,
    /// 该帧对应的 tick 序号.
    pub seq: u64,
}

/// 中断入口帧 (由 [`note_tick`] 每拍采).
#[must_use]
pub fn entry_snap(cpu: usize) -> TickSnap {
    if cpu >= MAX_CPUS {
        return TickSnap::default();
    }
    TickSnap {
        lvt: EN_LVT[cpu].load(Ordering::Relaxed),
        tcur: EN_TCUR[cpu].load(Ordering::Relaxed),
        tmict: 0,
        tpr: EN_TPR[cpu].load(Ordering::Relaxed),
        isr0: EN_ISR0[cpu].load(Ordering::Relaxed),
        isr1: EN_ISR1[cpu].load(Ordering::Relaxed),
        seq: EN_SEQ[cpu].load(Ordering::Relaxed),
    }
}

/// 续期尾部帧 (由 `clockevent::rearm_local` 在装填之后每拍采).
#[must_use]
pub fn tail_snap(cpu: usize) -> TickSnap {
    if cpu >= MAX_CPUS {
        return TickSnap::default();
    }
    TickSnap {
        lvt: TL_LVT[cpu].load(Ordering::Relaxed),
        tcur: TL_TCUR[cpu].load(Ordering::Relaxed),
        tmict: TL_TMICT[cpu].load(Ordering::Relaxed),
        tpr: TL_TPR[cpu].load(Ordering::Relaxed),
        isr0: 0,
        isr1: 0,
        seq: TL_SEQ[cpu].load(Ordering::Relaxed),
    }
}

/// 中断入口帧采样: 定时器中断刚到达时的硬件状态.
#[inline]
fn snap_entry(cpu: usize) {
    let lvt = crate::privileged::arch::x86_64::apic::apic_read(0x320);
    let tcur = crate::privileged::arch::x86_64::apic::apic_read(0x390);
    let tpr = crate::privileged::arch::x86_64::apic::apic_read(0x080);
    let isr0 = crate::privileged::arch::x86_64::apic::apic_read(0x100);
    let isr1 = crate::privileged::arch::x86_64::apic::apic_read(0x110);
    EN_LVT[cpu].store(u64::from(lvt), Ordering::Relaxed);
    EN_TCUR[cpu].store(u64::from(tcur), Ordering::Relaxed);
    EN_TPR[cpu].store(u64::from(tpr), Ordering::Relaxed);
    EN_ISR0[cpu].store(u64::from(isr0), Ordering::Relaxed);
    EN_ISR1[cpu].store(u64::from(isr1), Ordering::Relaxed);
    EN_SEQ[cpu].store(TICKS[cpu].load(Ordering::Relaxed), Ordering::Relaxed);
}

/// 续期尾部帧采样: 装填动作之后的硬件状态.
///
/// 续期被丢弃 (`AUTO_CONTINUE` 为假) 的分支也要采 —— 那正是"本核此后不会再有
/// tick"的现场, 恰恰是最需要留下证据的一帧.
#[inline]
pub fn snap_tail(cpu: usize) {
    if ARMED.load(Ordering::Relaxed) == 0 || cpu >= MAX_CPUS {
        return;
    }
    let lvt = crate::privileged::arch::x86_64::apic::apic_read(0x320);
    let tcur = crate::privileged::arch::x86_64::apic::apic_read(0x390);
    let tmict = crate::privileged::arch::x86_64::apic::apic_read(0x380);
    let tpr = crate::privileged::arch::x86_64::apic::apic_read(0x080);
    TL_LVT[cpu].store(u64::from(lvt), Ordering::Relaxed);
    TL_TCUR[cpu].store(u64::from(tcur), Ordering::Relaxed);
    TL_TMICT[cpu].store(u64::from(tmict), Ordering::Relaxed);
    TL_TPR[cpu].store(u64::from(tpr), Ordering::Relaxed);
    TL_SEQ[cpu].store(TICKS[cpu].load(Ordering::Relaxed), Ordering::Relaxed);
}

/// 每核 `hlt` 进入次数 (即将停机).
static HLT_IN: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 每核 `hlt` 退出次数 (被唤醒).
static HLT_OUT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// 停机记账: `enter - exit == 1` 恒成立即"睡死后没再醒过", 把停摆钉到指令级.
#[must_use]
pub fn hlt_counts(cpu: usize) -> (u64, u64) {
    if cpu >= MAX_CPUS {
        return (0, 0);
    }
    (
        HLT_IN[cpu].load(Ordering::Relaxed),
        HLT_OUT[cpu].load(Ordering::Relaxed),
    )
}

/// `idle_entry` 即将停机前记账 (未武装时只有一条 Relaxed 读).
#[inline]
pub fn hlt_enter() {
    if ARMED.load(Ordering::Relaxed) == 0 {
        return;
    }
    let cpu = crate::privileged::smp::current_cpu_index() as usize;
    if cpu < MAX_CPUS {
        HLT_IN[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// `idle_entry` 从停机被唤醒后记账.
#[inline]
pub fn hlt_exit() {
    if ARMED.load(Ordering::Relaxed) == 0 {
        return;
    }
    let cpu = crate::privileged::smp::current_cpu_index() as usize;
    if cpu < MAX_CPUS {
        HLT_OUT[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// 每核 NMI 处理器进入次数 (取证: enter != exit 说明卡在处理器内部).
static NMI_ENTER: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
/// 每核 NMI 处理器退出次数.
static NMI_EXIT: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// 累计收到的 NMI 数 (取证统计).
pub static NMI_SEEN: AtomicU64 = AtomicU64::new(0);
/// 累计判定为硬锁的次数 (取证统计).
pub static LOCKUPS: AtomicU64 = AtomicU64::new(0);

#[inline]
fn outb(port: u16, v: u8) {
    // SAFETY: `out` 到固定端口在 ring 0 合法; 不访存、不改栈、不影响标志.
    unsafe {
        core::arch::asm!("out dx, al", in("dx") port, in("al") v,
                         options(nomem, nostack, preserves_flags));
    }
}

#[inline]
fn inb(port: u16) -> u8 {
    let v: u8;
    // SAFETY: `in` 自固定端口在 ring 0 合法; 不访存、不改栈.
    unsafe {
        core::arch::asm!("in al, dx", out("al") v, in("dx") port,
                         options(nomem, nostack, preserves_flags));
    }
    v
}

fn cmos_read(reg: u8) -> u8 {
    outb(0x70, reg);
    inb(0x71)
}

fn cmos_write(reg: u8, v: u8) {
    outb(0x70, reg);
    outb(0x71, v);
}

/// 应答 RTC 周期中断: 读 reg C 清 IRQF 并释放中断线.
///
/// 不读 reg C 时中断线会一直保持有效, 之后不再产生新的边沿 —— 实测表现为
/// "武装后头 1~2 秒有 NMI, 之后永久静默", 看门狗形同虚设。
#[inline]
pub fn ack_rtc() {
    let _ = cmos_read(0x0C);
}

/// 看门狗是否已武装 (武装门闩非零).
pub fn is_armed() -> bool {
    ARMED.load(Ordering::Acquire) != 0
}

/// 每 tick 一次的本核记账; 顺带每隔 `POKE_INTERVAL` 个 tick 戳一下另一核.
///
/// 未武装时只有一条 Relaxed 读就返回。
#[inline]
pub fn note_tick() {
    if ARMED.load(Ordering::Relaxed) == 0 {
        return;
    }
    let cpu = crate::privileged::smp::current_cpu_index() as usize;
    if cpu >= MAX_CPUS {
        return;
    }
    let n = TICKS[cpu].fetch_add(1, Ordering::Relaxed) + 1;
    // 中断入口帧每拍采: 停摆落在哪一拍不可预知, 抽采会让致命那一拍落在空档里.
    snap_entry(cpu);
    // CR3 归属只读断言 (纯观测): 检验"两值比较"的穷尽性前提.
    #[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
    probe_cr3();
    // 慢变量 (APIC_BASE / SVR / LVT / 当前计数) 每 100 tick (≈0.1s) 存一次:
    // 这些值只在装配期变化, 抽采不影响判读, 而 rdmsr 比 MMIO 读贵.
    if n.is_multiple_of(100) {
        snapshot_apic(cpu);
    }
    if POKE_INTERVAL != 0 && n.is_multiple_of(POKE_INTERVAL) {
        let other = u8::from(cpu == 0);
        crate::privileged::arch::x86_64::apic::send_nmi_ipi(other);
    }
}

/// 幂等重装 IOAPIC GSI8 的 NMI 投递项.
///
/// 用来对抗"别处把 IRQ8 屏蔽/改路由"导致看门狗静默失明: 每次心跳重写一遍,
/// 代价是一条 IOAPIC 写 (2.5s 一次).
pub fn rearm_irq() {
    // 交付模式 NMI (ICR bits 10:8 = 0b100). 常量须先于语句声明 (items_after_statements).
    const DELIVERY_NMI: u64 = 0b100 << 8;
    if !is_armed() || TRIGGER.load(Ordering::Relaxed) == 0 {
        return;
    }
    crate::privileged::arch::x86_64::ioapic::set_irq_with_mode(
        8,
        0,
        // 目的字段是 8 位 (xAPIC 重定向表硬件宽度): 掩码即显式收窄契约.
        (BSP_APIC_ID.load(Ordering::Relaxed) & 0xFF) as u8,
        false,
        DELIVERY_NMI,
    );
}

/// 武装看门狗: RTC 2 Hz 周期中断经 IOAPIC GSI8, 以 NMI 投递到 BSP.
///
/// 必须在 `ioapic::init_from_acpi()` 之后调用 (否则 `set_irq_with_mode`
/// 因 IOAPIC 未初始化而静默不生效)。
/// A/B 用: 完全等价于不武装 (不写 CMOS / 不写 IOAPIC / 不置 ARMED),
/// 返回 `Err` 以明示「未武装」—— fail-closed, 不谎报已武装 (与 aarch64 stub 同形)。
///
/// # Errors
///
/// 恒返回 `Err("hardlockup watchdog arming is disabled (A/B control)")`。
pub fn arm_disabled_ab() -> Result<(), &'static str> {
    Err("hardlockup watchdog arming is disabled (A/B control)")
}

/// A/B 用: 开记账与采样 (ARMED=1), 但**不产生任何 NMI 触发源**.
///
/// 与 [`arm`] 的差别只有一条: 不写 CMOS (PIE) 也不写 IOAPIC GSI8, 且 [`rearm_irq`]
/// 因 `TRIGGER=0` 直接返回. 用来把"采样开销"从"NMI 投递"里分离出来.
///
/// # Errors
///
/// `is_armed()` 为真时返回 `Err("hardlockup watchdog already armed")` ——
/// 已武装状态下重复武装是装配错误 (fail-closed; 周期重写路由走 [`rearm_irq`])。
pub fn arm_observe_only() -> Result<(), &'static str> {
    if is_armed() {
        return Err("hardlockup watchdog already armed");
    }
    TRIGGER.store(0, Ordering::Relaxed);
    ARMED.store(1, Ordering::Release);
    Ok(())
}

/// 武装看门狗 (NMI 触发源): RTC 2 Hz 周期中断经 IOAPIC GSI8 投递到 BSP。
///
/// 必须在 `ioapic::init_from_acpi()` 之后调用 (否则 `set_irq_with_mode`
/// 因 IOAPIC 未初始化而静默不生效)。
///
/// # Errors
///
/// `is_armed()` 为真时返回 `Err("hardlockup watchdog already armed")` ——
/// 已武装状态下重复武装是装配错误 (fail-closed; 周期重写路由走 [`rearm_irq`])。
pub fn arm() -> Result<(), &'static str> {
    // 交付模式 NMI (ICR bits 10:8 = 0b100). 常量须先于语句声明 (items_after_statements).
    const DELIVERY_NMI: u64 = 0b100 << 8;
    if is_armed() {
        return Err("hardlockup watchdog already armed");
    }
    // RTC: 32.768 kHz 分频, rate=15 → 2 Hz; 打开周期中断 (reg B bit6 = PIE),
    // 保持 24 小时制 (bit1) 与二进制 (bit2). 不碰 SET 位 (bit7).
    let a = cmos_read(0x0A);
    cmos_write(0x0A, (a & 0x80) | 0x2F);
    let b = cmos_read(0x0B);
    cmos_write(0x0B, (b & 0x80) | 0x40 | 0x06);

    // 物理目的地 = BSP 的 APIC ID (钉死).
    BSP_APIC_ID.store(
        u64::from(crate::privileged::arch::x86_64::apic::get_id()),
        Ordering::Release,
    );
    crate::privileged::arch::x86_64::ioapic::set_irq_with_mode(
        8,
        0,
        // 目的字段是 8 位 (xAPIC 重定向表硬件宽度): 掩码即显式收窄契约.
        (crate::privileged::arch::x86_64::apic::get_id() & 0xFF) as u8,
        false,
        DELIVERY_NMI,
    );
    TRIGGER.store(1, Ordering::Relaxed);
    ARMED.store(1, Ordering::Release);
    Ok(())
}

/// 取证: NMI 处理器进入/退出计数 (cpu0).
pub fn nmi_gate(cpu: usize) -> (u64, u64) {
    if cpu < MAX_CPUS {
        (
            NMI_ENTER[cpu].load(Ordering::Relaxed),
            NMI_EXIT[cpu].load(Ordering::Relaxed),
        )
    } else {
        (0, 0)
    }
}

/// NMI 入口取证埋点: 本核进入计数加一 (`cpu` 越界时静默丢弃).
#[inline]
pub fn nmi_enter(cpu: usize) {
    if cpu < MAX_CPUS {
        NMI_ENTER[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// NMI 出口取证埋点: 本核退出计数加一 (`cpu` 越界时静默丢弃).
#[inline]
pub fn nmi_exit(cpu: usize) {
    if cpu < MAX_CPUS {
        NMI_EXIT[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// 累计收到的 NMI 数 (取证).
pub fn nmi_seen() -> u64 {
    NMI_SEEN.load(Ordering::Relaxed)
}

/// CR3 归属只读断言: 每拍采样一次, 只读寄存器与 per-CPU 字段, 不写任何 CPU 状态.
///
/// 判读: `odd == 0` ⇒ "两值比较"穷尽性在采样面上成立; `odd > 0` ⇒ 存在第三种
/// 内核态 CR3, 该方案必须修正 (末例的 cr3/slot 供定位是窗口还是陈旧槽).
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn probe_cr3() {
    let cr3 = crate::arch!(read_page_table_base()) & !0xFFF;
    let global = crate::privileged::mm::get_kernel_pml4() & !0xFFF;
    let slot = crate::privileged::arch::gdt::gdt_peek_kernel_cr3() & !0xFFF;
    if cr3 == global {
        P_GLOBAL.fetch_add(1, Ordering::Relaxed);
    } else if cr3 == slot {
        P_KVIEW.fetch_add(1, Ordering::Relaxed);
    } else {
        P_ODD.fetch_add(1, Ordering::Relaxed);
        P_ODD_CR3.store(cr3, Ordering::Relaxed);
        P_ODD_SLOT.store(slot, Ordering::Relaxed);
    }
}

/// CR3 归属断言读数: `(global 命中, kview 命中, 反例数, 末例 cr3, 末例 slot)`.
#[must_use]
pub fn cr3_probe() -> (u64, u64, u64, u64, u64) {
    (
        P_GLOBAL.load(Ordering::Relaxed),
        P_KVIEW.load(Ordering::Relaxed),
        P_ODD.load(Ordering::Relaxed),
        P_ODD_CR3.load(Ordering::Relaxed),
        P_ODD_SLOT.load(Ordering::Relaxed),
    )
}

/// 本核累计 tick 数 (0 = 尚未武装/尚未计数).
pub fn ticks_of(cpu: usize) -> u64 {
    if cpu < MAX_CPUS {
        TICKS[cpu].load(Ordering::Relaxed)
    } else {
        0
    }
}

/// NMI 入口记账: `true` 表示本核在**墙钟**上已 2.5s 没有推进 tick (判定硬锁).
///
/// 判据用"墙钟 + tick 双变量"而不是"连续几拍没推进":
/// 拍距取决于对端核的 IPI 频率与 RTC, 而启动期各阶段长度差异很大; 只用拍数
/// 会把"pokes 来得快、tick 还没到"误判成硬锁 (实测 30s 健康运行误报 11 条).
/// 以 `get_uptime_ns()` (无锁, TSC) 作为墙钟, 只有 tick 在 2.5s 内一次都没动
/// 才算卡死。
pub fn stalled(cpu: usize) -> bool {
    NMI_SEEN.fetch_add(1, Ordering::Relaxed);
    if cpu >= MAX_CPUS {
        return false;
    }
    let now = crate::privileged::timer::tick::get_uptime_ns();
    let ticks = TICKS[cpu].load(Ordering::Relaxed);
    if PHASE[cpu].swap(1, Ordering::Relaxed) == 0 {
        SEEN_TICKS[cpu].store(ticks, Ordering::Relaxed);
        LAST_NS[cpu].store(now, Ordering::Relaxed);
        return false;
    }
    if SEEN_TICKS[cpu].swap(ticks, Ordering::Relaxed) != ticks {
        LAST_NS[cpu].store(now, Ordering::Relaxed);
        return false;
    }
    if now.saturating_sub(LAST_NS[cpu].load(Ordering::Relaxed)) < STALL_NS {
        return false;
    }
    if REPORTS[cpu].load(Ordering::Relaxed) >= MAX_REPORTS {
        return false;
    }
    REPORTS[cpu].fetch_add(1, Ordering::Relaxed);
    LAST_NS[cpu].store(now, Ordering::Relaxed);
    LOCKUPS.fetch_add(1, Ordering::Relaxed);
    true
}

/// 自测钩子: 关中断空转 `ms` 毫秒, 让看门狗把本核判成硬锁.
///
/// **只在取证构建里由启动编排临时调用**, 正常构建不调用 —— 它会故意制造
/// 秒级 `IF=0` 空转并留下 `[NMI] ... LOCKUP`。保留为 `pub` 便于下次回归验证
/// "看门狗真能报" 而不必重新写一遍。
pub fn selftest_spin(ms: u64) {
    if !is_armed() {
        return;
    }
    let start = crate::privileged::timer::tick::get_uptime_ns();
    let target = start + ms * 1_000_000;
    // SAFETY: ring 0 下关/开中断合法; 循环内只读 TSC.
    unsafe { core::arch::asm!("cli", options(nomem, nostack)) };
    while crate::privileged::timer::tick::get_uptime_ns() < target {
        core::hint::spin_loop();
    }
    // SAFETY: 恢复中断使能.
    unsafe { core::arch::asm!("sti", options(nomem, nostack)) };
}
