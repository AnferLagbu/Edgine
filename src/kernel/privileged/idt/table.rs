//! # IDT 核心管理器
//!
//! 全局中断描述符表管理，提供线程安全的 IDT 操作接口。
//!
//! ## 架构设计
//!
//! ```text
//! IdtManager (全局单例)
//!   ├── inner: IrqSpinLock<IdtState>   (中断安全, 锁内自动 cli)
//!   │     ├── entries`[256]`    (IDT 门描述符)
//!   │     ├── handlers`[256]`   (异常/IRQ 处理函数)
//!   │     └── irq_desc`[16]`    (IRQ 扩展信息)
//!   ├── stats: InterruptStatistics (无锁统计)  ← Phase 1
//!   ├── detailed_stats: DetailedStatistics      ← Phase 3
//!   └── exception_handlers: Trait objects       ← Phase 3
//! ```
//!
//! ## 安全性
//!
//! - `state` 字段为 `IrqSpinLock` (来自 `privileged::sync::irq_spinlock`),
//!   锁内自动屏蔽中断, 防止中断处理程序与线程争用同一锁导致死锁.
//! - 中断上下文 (`handle_irq`/`handle_exception`) 仅获取 `IrqSpinLock`,
//!   禁止使用第三方 `spin::Mutex`.

use core::sync::atomic::{AtomicU64, Ordering};

use super::handlers::{RecoveryAction, create_handler};
use super::statistics::DetailedStatistics;
#[cfg(target_arch = "x86_64")]
use super::types::IdtPtr;
use super::types::{
    GDT_KERNEL_CODE, IDT_ENTRIES, IDT_TYPE_INTERRUPT, IDT_TYPE_TRAP, IRQ_BASE, IRQ_FLAG_SHARED,
    IdtEntry, InterruptFrame, InterruptStatistics, IrqDescriptor,
};
use crate::privileged::sync::IrqSpinLock;

use crate::klog_info;
use crate::privileged::sync::OnceLock;
// 内联硬件操作函数 (避免跨模块导入问题)
/// 从端口读字节
#[inline]
// SAFETY(契约): 调用方须保证 `port` 对应实际存在的设备且处于 Ring 0; 本函数只经
// `arch!(inb)` 发 IN 指令, 入参出参均为 u8/u16, 无指针面 (类别 P).
unsafe fn port_inb(port: u16) -> u8 {
    crate::arch!(inb(port))
}

/// 向端口写字节
#[inline]
// SAFETY(契约): 同 `port_inb` 的 Ring 0 与设备存在前提; 副作用是设备 I/O
// (legacy PIC 会改变中断屏蔽/命令状态), 次序由各调用点的 8259A 序列保证.
unsafe fn port_outb(port: u16, value: u8) {
    crate::arch!(outb(port, value));
}

// I-25: legacy 8259A PIC 假性 IRQ 计数 (仅 x86_64, APIC 路径下不递增).
#[cfg(target_arch = "x86_64")]
static SPURIOUS_IRQ_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 读取 8259A 假性 IRQ 计数 (用于调试/procfs).
#[cfg(target_arch = "x86_64")]
pub fn spurious_irq_count() -> u64 {
    SPURIOUS_IRQ_COUNT.load(core::sync::atomic::Ordering::Relaxed)
}

/// 8259A PIC 假性 IRQ 检测 (I-25).
///
/// 仅对 IRQ7 (master) / IRQ15 (slave) 进行检查; 其他 IRQ 返回 `None` 表示"非假性
/// 候选, 直接进入正常路径". 真实判定通过 `OCW3 = 0x0B` 读 ISR 寄存器, 对应 bit
/// 为 0 即为假性中断.
///
/// 返回 `Some(true)` = 假性 IRQ, 调用方应跳过 handler / softirq;
/// 返回 `Some(false)` = 真实 IRQ, 进入正常路径;
/// 返回 `None` = 非 IRQ7/IRQ15 候选, 跳过检测.
#[cfg(target_arch = "x86_64")]
fn detect_spurious_8259_irq(irq: u8) -> Option<bool> {
    if irq != 7 && irq != 15 {
        return None;
    }
    // SAFETY: `read_8259_isr` 要求 Ring 0 且端口 0x20/0xA0 属 legacy PIC; 本调用点
    // 只在 irq 7/15 的假性中断判定中读 ISR, 平台具备 8259A (x86_64 兼容芯片组).
    let isr = unsafe { read_8259_isr(irq >= 8) };
    let bit = 1u8 << 7; // IRQ7 / IRQ15 都是 bit 7
    Some(isr & bit == 0)
}

/// legacy IRQ 线 (<16) 当前是否由 IOAPIC 投递 (单一真源).
///
/// 投递侧 (`enable_irq`/`disable_irq` 选 IOAPIC vs 8259A) 与
/// EOI 侧 (`send_eoi_legacy` 选 LAPIC EOI vs 8259A EOI) **必须** 采用
/// 同一判据. 否则会出现"8259A 投递却只发 LAPIC EOI", 导致 PIC ISR 位
/// 永不清除, 该类 IRQ 在首次投递后永久停投.
///
/// 仅 x86_64 存在 IOAPIC; 调用点全部位于 `#[cfg(target_arch = "x86_64")]`
/// 分支, 故本函数同样仅在该架构编译 (其他架构既无 IOAPIC 也无调用者).
#[cfg(target_arch = "x86_64")]
#[inline]
fn legacy_irq_via_ioapic() -> bool {
    crate::privileged::arch::ioapic::is_initialized()
}

/// 读取 8259A 主/从 ISR (In-Service Register).
/// 通过 OCW3 = 0x0B 触发读 ISR (vs IRR); 返回 8-bit 当前在服务中断位图.
// SAFETY(契约): 调用方须保证 Ring 0 且 `slave` 选择的 0x20/0xA0 端口存在; 本函数
// 只做端口读 (类别 P), 无指针面.
#[cfg(target_arch = "x86_64")]
#[inline]
unsafe fn read_8259_isr(slave: bool) -> u8 {
    let cmd_port: u16 = if slave { 0xA0 } else { 0x20 };
    // SAFETY: 类别 P. 先写 OCW3=0x0B (选择读 ISR), 再读同一命令口; 端口地址由
    // `slave` 二选一, 均为 8259A 固定 I/O 地址, 值是 u8, 无指针面. 写后立即读的
    // 次序是 8259A 寄存器选择语义要求.
    unsafe {
        port_outb(cmd_port, 0x0B);
        port_inb(cmd_port)
    }
}

// === unsafe 依据单源 (8259A 端口 I/O 两处共用: io_wait / remap_pic) ===
//
// 类别 P「legacy PIC 端口读写」: 全部操作经 `port_inb` / `port_outb` 两个 unsafe
// fn 落到 IN/OUT 指令 —— 特权指令, 须 Ring 0; 端口地址是 8259A 的固定 I/O 地址
// (主 0x20/0x21, 从 0xA0/0xA1, 延时 0x80), x86_64 平台上恒存在 (芯片组兼容逻辑).
// 这两点块内无法证明, 由外层 unsafe fn 的调用方契约传入. 块内**无指针解引用**:
// 入参出参都是 u8/u16 值, 故无别名、对齐或生命周期面; 风险全在「写硬件状态」的
// 语义侧 (重映射改变 IRQ→向量映射, 掩码停投中断), 由调用时序与末尾全屏蔽兜住.

/// I/O 等待
#[inline]
// SAFETY(契约): 调用方须保证 Ring 0 (OUT 是特权指令); 本函数只写诊断端口 0x80,
// 该端口在 x86_64 兼容芯片组上恒存在且写被硬件丢弃 (类别 P).
unsafe fn io_wait() {
    // SAFETY: 类别 P. 写 POST 诊断端口 0x80 (硬件丢弃该写), 唯一目的是产生一次
    // I/O 周期延时, 供 8259A 初始化序列在两条命令之间满足芯片要求的间隔;
    // 不读回、不触任何内核内存.
    unsafe {
        port_outb(0x80, 0);
    }
}

/// 重映射 8259A PIC: IRQ0-7→vec32-39, IRQ8-15→vec40-47
// SAFETY(契约): 唯一调用点 `IdtManager::init` 须在启动期单线程、门编程与 `load_idt`
// 之前调用, 且平台具备 8259A; 端口与命令次序依据见体内类别 P.
unsafe fn remap_pic() {
    // SAFETY: 类别 P. 按 ICW1(0x11)→ICW2(偏移)→ICW3(级联)→ICW4(0x01) 顺序初始化
    // 主从两片, 每条命令后插 `io_wait` 满足芯片间隔; 主偏移 0x20 / 从 0x28 与
    // `IRQ_BASE = 32` 一致 (IRQ0-7→vec32-39, IRQ8-15→vec40-47). 末尾把两片掩码
    // 置 0xFF **屏蔽全部 legacy IRQ**, 故重映射后到 `enable_irq` 逐条放开之间
    // 不会有 IRQ 投递到尚未编程的门上. 本函数**不读旧掩码**: 末尾的 0xFF 是全量
    // 覆盖写, 旧值没有任何消费点; `enable_irq` / `disable_irq` 各自先读当前掩码
    // 再改单 bit, 因此基线由本函数的 0xFF 给出正是预期语义. 唯一调用点是
    // `IdtManager::init` 的启动期块, 在门编程与 `load_idt` 之前.
    unsafe {
        port_outb(0x20, 0x11);
        io_wait();
        port_outb(0xA0, 0x11);
        io_wait();
        port_outb(0x21, 0x20);
        io_wait();
        port_outb(0xA1, 0x28);
        io_wait();
        port_outb(0x21, 0x04);
        io_wait();
        port_outb(0xA1, 0x02);
        io_wait();
        port_outb(0x21, 0x01);
        io_wait();
        port_outb(0xA1, 0x01);
        io_wait();
        port_outb(0x21, 0xFF);
        port_outb(0xA1, 0xFF);
    }
}

/// 禁用中断
#[inline]
// SAFETY(契约): 调用方须处于 Ring 0; `cli` 经 `crate::arch!(interrupt_disable())`
// 清 IF, 只改 RFLAGS 的中断位, 不访存.
unsafe fn cli() {
    let _ = crate::arch!(interrupt_disable());
}

/// Halt 循环 (永不返回)
fn halt_loop() -> ! {
    loop {
        crate::arch!(halt());
    }
}

/// IDT 状态 (受 Mutex 保护)
pub(crate) struct IdtState {
    /// IDT 条目表
    pub entries: [IdtEntry; IDT_ENTRIES],
    /// 异常处理函数指针表
    /// `x86_64` 上 wrapper 函数(asm stub 跳转)用 `extern "C"`,等价于平台 sysv64 ABI
    pub handlers: [Option<extern "C" fn(*mut InterruptFrame)>; IDT_ENTRIES],
    /// IRQ 描述符扩展信息 (B07: 16 → 128, 覆盖 MSI vector 32-127)
    pub irq_descriptors: [IrqDescriptor; 128],
}

impl Default for IdtState {
    fn default() -> Self {
        // 手动初始化 irq_descriptors 数组 (IrqDescriptor 不是 Copy)
        let irq_descs = [const {
            IrqDescriptor {
                handler: None,
                name: "",
                description: "",
                flags: 0,
                call_count: core::sync::atomic::AtomicU64::new(0),
                error_count: core::sync::atomic::AtomicU64::new(0),
            }
        }; 128];

        Self {
            entries: [IdtEntry::default(); IDT_ENTRIES],
            handlers: [None; IDT_ENTRIES],
            irq_descriptors: irq_descs,
        }
    }
}

/// 全局 IDT 管理器
pub struct IdtManager {
    /// 内部状态 (`IrqSpinLock` 保护, 中断安全)
    ///
    /// 锁内自动屏蔽中断, 防止中断处理程序与线程争用同一锁导致死锁.
    /// 所有中断上下文访问 (`handle_irq`/`handle_exception`) 仅使用本字段.
    pub(crate) state: IrqSpinLock<IdtState>,
    /// 基础统计 (Phase 1)
    pub stats: InterruptStatistics,
    /// 详细统计 (Phase 3)
    pub detailed_stats: DetailedStatistics,
    /// 嵌套中断计数
    pub nested_count: AtomicU64,
    /// 当前正在处理的中断向量
    current_vector: AtomicU64,
}

// 全局单例实例
static IDT_MANAGER_INSTANCE: OnceLock<IdtManager> = OnceLock::new();

/// 返回 IDT 条目表的链接地址 (与 `lidt` 装载的 `IDTR.BASE` 同源)。
///
/// KPTI 收窄后用户页表须显式映射该页: 用户态触发中断/异常时, CPU 在切换 CR3
/// **之前**就经 `IDTR.BASE` 取门描述符。D-2 前置高半区化后该地址即
/// `KERNEL_BASE + 物理装载地址`, 由 `kpti::map_kpti_data_pages` 按物理归一映射
/// 恒等 / `KERNEL_BASE` / 链接镜像三别名 (本函数返回值直接给 `load_idt` 用,
/// 保持链接地址语义, 不做物理换算)。
///
/// 可在 `idt_init` 之前调用: 单例存储位于静态区, 地址链接期确定, 本函数只取
/// 地址 (不依赖门已填充, `get_or_init` 此处仅做零值初始化)。
#[cfg(target_arch = "x86_64")]
#[must_use]
pub fn idt_entries_base_lma() -> u64 {
    let state = IdtManager::instance().state.lock();
    core::ptr::from_ref(&state.entries).cast::<u8>() as u64
}

/// 返回当前全局 IDT 的 `(limit, base)`，供 AP trampoline 在进入 Rust 前 `lidt`.
///
/// 表由 BSP 的 `IdtManager::init()` 一次性填充，所有 CPU 共享同一张表；基址复用
/// [`idt_entries_base_lma`] 的既有取锁点，本函数只补算长度，不新增锁序节点。
#[cfg(target_arch = "x86_64")]
#[must_use]
pub fn idt_base_and_limit() -> (u16, u64) {
    let base = idt_entries_base_lma();
    let limit = crate::privileged::glue::low_u16_from_usize(
        IDT_ENTRIES * core::mem::size_of::<IdtEntry>() - 1,
    );
    (limit, base)
}

impl IdtManager {
    /// 获取全局 IDT 管理器实例
    #[must_use]
    pub fn instance() -> &'static Self {
        IDT_MANAGER_INSTANCE.get_or_init(|slot| {
            slot.write(Self {
                state: IrqSpinLock::new(IdtState::default()),
                stats: InterruptStatistics::new(),
                detailed_stats: DetailedStatistics::new(), // Phase 3
                nested_count: AtomicU64::new(0),
                current_vector: AtomicU64::new(0xFFFF_FFFF_FFFF_FFFF),
            });
        })
    }

    /// 初始化 IDT 子系统
    ///
    /// # Arguments
    /// * `isr_table` - ISR handler 地址表 (32 个异常)
    /// * `irq_table` - IRQ handler 地址表 (16 个 IRQ)
    /// * `isr0x82` - FREG 恢复门 (`int 0x82`) 地址
    ///
    /// 系统调用**只有** `syscall` 指令一条入口 (见 §16), 不再安装 `int 0x80` 门;
    /// `int 0x82` 保留给 FREG 恢复, 其门由本函数安装, `init_msi_idt` 跳过该向量.
    ///
    /// 启动顺序契约 (I-24) 的校验由 x86_64 专属的
    /// `Self::validate_boot_order` 承担, 调用方须在调用本函数前完成校验。
    pub fn init(&self, isr_table: &[u64; 32], irq_table: &[u64; 16], isr0x82: u64) {
        // I-24 启动顺序契约的校验见 x86_64 专属的 `validate_boot_order`
        // (TSS init (set_ist[0..4]) 必须在 IDT init 之前完成).

        // SAFETY: `remap_pic` 须在启动期单线程、门编程与 `load_idt` 之前调用, 且平台
        // 具备 8259A; 本处正是 `IdtManager::init` 的启动期块 (后续步骤 1-6 才编程并加载门).
        unsafe {
            remap_pic();
        }

        let mut state = self.state.lock();

        // 1. 清空所有条目
        for i in 0..IDT_ENTRIES {
            state.entries[i] = IdtEntry::default();
            state.handlers[i] = None;
        }

        // 2. 设置异常门描述符 (向量 0-31)
        for i in 0..32u8 {
            Self::set_gate_internal(
                &mut state,
                i,
                isr_table[i as usize],
                GDT_KERNEL_CODE,
                IDT_TYPE_INTERRUPT,
            );
        }

        // 2a. 为关键异常设置 IST 专用栈 (格式: IDT IST=N → TSS ist[N-1])
        // Double Fault (#DF, 向量 8) → IDT IST=1 → TSS ist[0]
        state.entries[8] = IdtEntry::new_with_ist(
            isr_table[8],
            GDT_KERNEL_CODE,
            IDT_TYPE_INTERRUPT,
            1, // IDT IST=1 → TSS ist[0]
        );
        // NMI (vector 2) → IDT IST=2 → TSS ist[1]
        state.entries[2] = IdtEntry::new_with_ist(
            isr_table[2],
            GDT_KERNEL_CODE,
            IDT_TYPE_INTERRUPT,
            2, // IDT IST=2 → TSS ist[1]
        );
        // Page Fault (#PF, 向量 14) → IDT IST=4 → TSS ist[3]
        // 独立 IST 栈防止 COW/page fault 处理中的递归嵌套导致三重故障
        state.entries[14] = IdtEntry::new_with_ist(
            isr_table[14],
            GDT_KERNEL_CODE,
            IDT_TYPE_INTERRUPT,
            4, // IDT IST=4 → TSS ist[3]
        );

        // 3. 设置 IRQ 门描述符 (向量 32-47)
        for i in 0..16u8 {
            let vector = IRQ_BASE + i;
            Self::set_gate_internal(
                &mut state,
                vector,
                irq_table[i as usize],
                GDT_KERNEL_CODE,
                IDT_TYPE_INTERRUPT,
            );
        }

        // 4. 安装 FREG 恢复门 (`int 0x82`, IST=3 → TSS ist[2]).
        //
        // 运行时的 0x82 曾被 `init_msi_idt` 写成 irq82 stub, 导致 `isr0x82` 与
        // IST=3 从未生效; 现在 `init_msi_idt` 跳过 0x82, 本门得以保留.
        // `int 0x80` 不再安装: 系统调用只走 `syscall` 指令, 且 0x80 在 MSI
        // 分配器中永久保留, ring0 误用会落空描述符而不是设备处理器.
        state.entries[0x82] = IdtEntry::new_with_ist(
            isr0x82,
            GDT_KERNEL_CODE,
            IDT_TYPE_TRAP,
            3, // IDT IST=3 → TSS ist[2]
        );
        drop(state); // 释放锁，准备加载 IDT

        // 6. 加载 IDT 到 CPU
        #[cfg(target_arch = "x86_64")]
        // SAFETY: `load_idt` 要求门描述符已全部写入且 IDT 静态存储生命周期覆盖运行期;
        // 本处步骤 1-5 已完成 entries/handlers 填充与 TSS 校验, 是唯一加载点.
        unsafe {
            self.load_idt();
        }
    }

    /// 校验启动顺序契约 (I-24): TSS init (`set_ist[0..4]`) 必须在 IDT init 之前完成.
    ///
    /// 校验关键 IST (0-3) 已填充非零栈顶, 避免 #DF/NMI/#PF/0x82 触发时切换到 0 栈顶.
    /// 注释格式: IDT IST=N → `TSS ist[N-1]`
    ///   #DF  (vec 8)  → IDT IST=1 → `TSS ist[0]`
    ///   NMI  (vec 2)  → IDT IST=2 → `TSS ist[1]`
    ///   #PF  (vec 14) → IDT IST=4 → `TSS ist[3]`
    ///   0x82 (恢复)   → IDT IST=3 → `TSS ist[2]`
    ///
    /// # Errors
    /// 关键 IST (0-3) 未填充非零栈顶时返回 `Err` 的描述文本。
    #[cfg(target_arch = "x86_64")]
    pub fn validate_boot_order() -> Result<(), &'static str> {
        // SAFETY: `get_tss_mut` 的契约是「初始化后调用, 调用点保证并发安全」; 本函数
        // 只在启动期 IDT init 的串行路径做 I-24 顺序校验, 期间无其他核访问该 TSS.
        let tss = unsafe { crate::privileged::arch::gdt::get_tss_mut() };
        if !tss.ist_validated() {
            return Err("IDT init: TSS IST[0..3] not initialized (call set_ist first)");
        }
        crate::klog_info!(Kernel, "IDT init: TSS IST validated ok");
        Ok(())
    }

    /// 编程 MSI 向量 IDT 条目 (向量 0x40-0x9F, 共 96 个)
    ///
    /// 实际安装 `MSI_VECTOR_COUNT - 1` 个门: `0x82` 是 FREG 恢复门, 由
    /// [`Self::init`] 安装, 本函数跳过, 避免被 MSI stub 覆盖.
    /// 门数量与 `irq_descriptors` 的可寻址范围 (vector 32..159 ⇒ irq 0..127) 对齐。
    ///
    /// 原实现按 112 个 stub 循环 (0x40-0xAF), 多装了 0xA0-0xAF 共 16 个门:
    /// 这些向量对应 irq 128..143, 超出 `irq_descriptors[128]`, 一旦被投递就会
    /// 在 `handle_irq` 的 `[irq as usize]` 直接越界 panic (数组索引带检查)。
    /// MSI 分配器上限是 96, 所以这 16 个门「装得上、永远用不到」—— 纯属把
    /// 不可达的 OOB 路径留在了 IDT 里, 现按 COUNT 精确安装.
    pub fn init_msi_idt(&self, msi_table: &[u64]) {
        let count = usize::from(crate::privileged::pci::msi::MSI_VECTOR_COUNT);
        let base = crate::privileged::pci::msi::MSI_VECTOR_BASE;
        debug_assert!(msi_table.len() >= count, "MSI stub 表长度不足");
        let mut state = self.state.lock();
        let mut installed = 0usize;
        for (i, &handler_addr) in msi_table.iter().take(count).enumerate() {
            let vector = base + crate::privileged::glue::low_u8_from_usize(i);
            if vector == 0x82 {
                continue; // FREG 恢复门, 由 `init` 安装, 不能被 MSI stub 覆盖
            }
            installed += 1;
            Self::set_gate_internal(
                &mut state,
                vector,
                handler_addr,
                GDT_KERNEL_CODE,
                IDT_TYPE_INTERRUPT,
            );
        }
        crate::klog_info!(
            Kernel,
            "IDT: MSI vectors {:#04x}-{:#04x} programmed ({} stubs, 0x82 reserved for FREG)",
            base,
            base + crate::privileged::glue::low_u8_from_usize(count - 1),
            installed
        );
    }

    /// 编程 IPI 向量 IDT 条目 (向量 0xFD TLB 失效 / 0xFE reschedule)
    ///
    /// 两个 IPI 向量使用与传统 IRQ 相同的 `irq_common` 入口, DPL0 且不占用 IST.
    /// 分发由 `handle_irq` 的向量前置分支承担, 不进入 `irq_descriptors` 表.
    // 有意窄化: 硬件字段宽度, 寄存器/MMIO 定义保证
    pub fn init_ipi_idt(&self, ipi_table: [u64; 2]) {
        let mut state = self.state.lock();
        for (i, &handler_addr) in ipi_table.iter().enumerate() {
            let vector = 0xFD + crate::privileged::glue::low_u8_from_usize(i);
            Self::set_gate_internal(
                &mut state,
                vector,
                handler_addr,
                GDT_KERNEL_CODE,
                IDT_TYPE_INTERRUPT,
            );
        }
        crate::klog_info!(Kernel, "IDT: IPI vectors 0xFD/0xFE programmed (2 stubs)");
    }

    /// 编程单个本地向量 IDT 门 (向量段 0x30-0x3F)
    ///
    /// 本地向量 = 由本核 LAPIC LVT 直接投递、不经 8259/IOAPIC 的中断源。当前
    /// 仅一个: tick (`TICK_VECTOR`, LAPIC 定时器)。与 MSI 段的区分不在门类型
    /// (同用 `irq_common` 入口、中断门 DPL0), 而在分发路径: 本地向量的
    /// irq 槽落在 16-31, `handle_irq` 走 descriptor + LAPIC EOI 分支。
    pub fn init_local_vector(&self, vector: u8, handler_addr: u64) {
        let mut state = self.state.lock();
        Self::set_gate_internal(
            &mut state,
            vector,
            handler_addr,
            GDT_KERNEL_CODE,
            IDT_TYPE_INTERRUPT,
        );
        crate::klog_info!(Kernel, "IDT: local vector {:#04x} programmed", vector);
    }

    /// 内部函数: 设置门描述符 (需要 &mut state)
    fn set_gate_internal(
        state: &mut IdtState,
        num: u8,
        handler: u64,
        selector: u16,
        type_attr: u8,
    ) {
        let entry = &mut state.entries[num as usize];
        *entry = IdtEntry::new(handler, selector, type_attr);
    }

    /// 加载 IDT 到 CPU (lidt 指令)
    ///
    /// # Safety
    /// 调用方需保证 IDT 表已初始化, 且当前 CPU 的中断已屏蔽.
    #[cfg(target_arch = "x86_64")]
    pub(crate) unsafe fn load_idt(&self) {
        // SAFETY: ① 「中断已屏蔽」由 `self.state.lock()` 满足 —— `IrqSpinLock`
        // 锁内自动 cli, 同时保证取基址期间 `entries` 不被并发改写; 「表已初始化」
        // 由本 fn `# Safety` 传入. ② `entries` 是 `IdtState` 内的定长 256 项数组,
        // 而 `IdtManager` 存于 `static IDT_MANAGER_INSTANCE: OnceLock<…>`
        // (`instance() -> &'static Self`) ⇒ 该内存整个内核生命周期存活, lidt 之后
        // CPU 持续按 IDTR.BASE 取门描述符不会读到已释放内存. ③ base 取的是
        // `entries` 的**链接地址** (D-2 前置高半区化后即 `KERNEL_BASE + 物理`),
        // 故 KPTI 收窄后用户页表须显式映射该页 (见 `idt_entries_base_lma` 的说明).
        // ④ `IdtPtr` 是 `#[repr(C, packed)]` 的 10 字节 limit+base, 用
        // `&raw const idt_ptr` 只取地址、不构造引用 ⇒ 不触 packed 字段引用 UB.
        // ⑤ asm 只声明 options(nostack, preserves_flags) 而**不声明 nomem**:
        // lidt 确实要读那 10 字节内存, 必须让编译器保留该读; 它只写 CPU 的 IDTR
        // (per-CPU 状态, 不影响其他核), 不写内存、不动栈、不改标志.
        unsafe {
            let state = self.state.lock();
            let base_addr = state.entries.as_ptr() as u64;

            let idt_ptr = IdtPtr::new(base_addr);

            core::arch::asm!(
                "lidt [{0}]",
                in(reg) &raw const idt_ptr,
                options(nostack, preserves_flags)
            );
        }
    }

    /// 注册异常处理函数
    pub fn set_exception_handler(&self, vector: u8, handler: extern "C" fn(*mut InterruptFrame)) {
        if vector < crate::privileged::glue::low_u8_from_usize(IDT_ENTRIES) {
            let mut state = self.state.lock();
            state.handlers[vector as usize] = Some(handler);
        }
    }

    /// 注册 IRQ 处理函数
    /// # Errors
    /// IRQ 编号大于等于 128 时返回 Err。
    ///
    /// B07 MSI-X: 范围扩展到 128 项 (irq 0-127). 传统 PIC IRQ 0-15 (vector 32-47)
    /// 与 MSI vector 32-127 (vector 64-175, 即 MSI 0x40-0x9F) 共用同一数组.
    /// MSI-X 用户应使用 `register_msi_irq` (绕过 8259 spurious 检测).
    pub fn register_irq(
        &self,
        irq: u8,
        handler: extern "C" fn(*mut InterruptFrame),
        name: &'static str,
        flags: u32,
    ) -> Result<(), &'static str> {
        if irq >= 128 {
            return Err("Invalid IRQ number");
        }

        let mut state = self.state.lock();
        let vector = (IRQ_BASE + irq) as usize;

        // 检查是否已有 handler (非共享模式下警告)
        if (flags & IRQ_FLAG_SHARED) == 0 && state.handlers[vector].is_some() {
            // Log warning (Phase 3 实现)
        }

        // 更新 descriptor
        state.irq_descriptors[irq as usize] = IrqDescriptor {
            handler: Some(handler),
            name,
            description: "",
            flags,
            call_count: AtomicU64::new(0),
            error_count: AtomicU64::new(0),
        };

        // 注册 handler
        state.handlers[vector] = Some(handler);

        Ok(())
    }

    /// 注册 MSI-X IRQ 处理函数
    ///
    /// 与 `register_irq` 区别:
    /// - irq 范围扩展到 32-127 (MSI vector 0x40-0x9F)
    /// - 不进行 8259 spurious 检测 (MSI 不走 8259)
    /// - EOI 走 LAPIC (APIC 已初始化时), 兜底走 8259 EOI
    /// # Errors
    /// IRQ 编号大于等于 128 或小于 32 时返回 Err。
    pub fn register_msi_irq(
        &self,
        irq: u8,
        handler: extern "C" fn(*mut InterruptFrame),
        name: &'static str,
    ) -> Result<(), &'static str> {
        if irq >= 128 {
            return Err("Invalid MSI IRQ number");
        }
        if irq < 32 {
            return Err("MSI irq must be >= 32 (vector 0x40+); use register_irq for PIC IRQ");
        }
        self.register_irq(irq, handler, name, 0)
    }

    /// 注销 IRQ 处理函数
    /// # Errors
    /// IRQ 编号大于等于 128 时返回 Err。
    pub fn unregister_irq(
        &self,
        irq: u8,
        handler: extern "C" fn(*mut InterruptFrame),
    ) -> Result<(), &'static str> {
        if irq >= 128 {
            return Err("Invalid IRQ number");
        }

        let mut state = self.state.lock();
        let vector = (IRQ_BASE + irq) as usize;

        // 匹配 handler 后注销
        if let Some(registered) = state.handlers[vector] {
            let registered_ptr = registered as *const ();
            let input_ptr = handler as *const ();

            if registered_ptr == input_ptr {
                state.handlers[vector] = None;
                state.irq_descriptors[irq as usize] = IrqDescriptor::empty();
                return Ok(());
            }
        }

        Err("Handler not found")
    }

    /// 返回指定 IRQ 是否已注册内核 handler.
    ///
    /// 用于 EGDF 用户驱动 bind 时的独占线准入：内核已占用的线不得再交给
    /// 用户态，否则同一线上的设备会互相遮蔽。`irq >= 128` 超出描述符表，
    /// 按“已占用”处理（fail-closed）。
    #[must_use]
    pub fn irq_has_handler(irq: u8) -> bool {
        let state = Self::instance().state.lock();
        state
            .irq_descriptors
            .get(irq as usize)
            .is_some_and(|desc| desc.handler.is_some())
    }

    /// 启用指定 IRQ
    pub fn enable_irq(irq: u8) {
        // 使用 GSI 路由, 不再限制 irq < 16
        #[cfg(target_arch = "x86_64")]
        {
            if legacy_irq_via_ioapic() {
                crate::privileged::arch::ioapic::unmask_irq(irq);
                return;
            }
        }
        // 兜底: 传统 PIC (8259A), 仅 irq < 16
        if irq >= 16 {
            return;
        }
        // SAFETY: 类别 P. `irq < 16` 已判, 掩码端口 (主 0x21 / 从 0xA1) 存在且 Ring 0;
        // 读-改-写只清单个 IRQ 位, 从片额外放开主片级联位 IRQ2; 值是 u8, 无指针面.
        unsafe {
            if irq < 8 {
                let mask = port_inb(0x21) & !(1 << irq);
                port_outb(0x21, mask);
            } else {
                let slave_mask = port_inb(0xA1) & !(1 << (irq - 8));
                port_outb(0xA1, slave_mask);

                let master_mask = port_inb(0x21) & !(1 << 2);
                port_outb(0x21, master_mask);
            }
        }
    }

    /// 禁用指定 IRQ
    pub fn disable_irq(irq: u8) {
        // 使用 GSI 路由, 不再限制 irq < 16
        #[cfg(target_arch = "x86_64")]
        {
            if legacy_irq_via_ioapic() {
                crate::privileged::arch::ioapic::mask_irq(irq);
                return;
            }
        }
        // 兜底: 传统 PIC (8259A), 仅 irq < 16
        if irq >= 16 {
            return;
        }
        // SAFETY: 类别 P. `irq < 16` 已判, 掩码端口存在且 Ring 0; 读-改-写只置单个
        // IRQ 位; 值是 u8, 无指针面.
        unsafe {
            if irq < 8 {
                let mask = port_inb(0x21) | (1 << irq);
                port_outb(0x21, mask);
            } else {
                let mask = port_inb(0xA1) | (1 << (irq - 8));
                port_outb(0xA1, mask);
            }
        }
    }

    /// 处理异常 (从 `exception_handler` FFI 调用)
    ///
    /// # Safety
    /// `frame` 必须指向异常入口构建的、结构完整且对齐的 `InterruptFrame`。
    pub unsafe fn handle_exception(&self, frame: *mut InterruptFrame) {
        if frame.is_null() {
            return;
        }

        // SAFETY: 本函数 `# Safety` 要求 `frame` 指向中断入口构建的完整对齐
        // `InterruptFrame`; 首行已判非空. 块内所有 `*frame` / `&*frame` 访问都是对该
        // 帧的只读检查 (int_no 与各寄存器), 与 asm 入口压栈布局一致.
        unsafe {
            let vector = crate::privileged::glue::low_u8_from_u64((*frame).int_no);

            // H-RF 判别取证 (§17.5): #GP(13)/#PF(14) 每核计数 + 末例现场.
            // 只写本核 .bss 槽 (5 次 store), 不打印/不加锁/不改分发;
            // 用于区分「停在 kernel_panic 等死」与「fault→iretq→再 fault 无限环」.
            #[cfg(target_arch = "x86_64")]
            if vector == 13 || vector == 14 {
                crate::privileged::idt::forensic::fault_record(
                    u64::from(vector),
                    (*frame).err_code,
                    (*frame).rip,
                    if vector == 14 {
                        super::safety::read_cr2()
                    } else {
                        0
                    },
                );
            }

            // NMI (vector 2): 宿主侧看门狗注入的硬锁现场. 只落串口并原样返回,
            // 不进入异常恢复/终止语义 —— NMI 不是 fault, 返回后 iretq 继续执行
            // 被打断的那条指令. 必须在嵌套计数与 stats 之前返回, 保持账目平衡.
            #[cfg(target_arch = "x86_64")]
            if vector == 2 {
                // P15: 被 poke 的那一拍先落样本槽 (只在本核 pending 时写),
                // 再走原有的 NMI 报告. 两者都只读/只记, 不改变返回语义.
                crate::privileged::idt::forensic::nmi_sample_record(&*frame);
                crate::privileged::idt::forensic::nmi_report(&*frame);
                return;
            }

            // #UD (vector 6) 在内核态: 这是当前静默抖动的最终现场. 先于
            // create_handler/panic 落串口, 保证即使 panic 路径被锁住也能读到
            // rip/cs/rsp/ss. 用户态 #UD 仍走原 TerminateProcess 语义.
            #[cfg(target_arch = "x86_64")]
            if vector == 6 && !(*frame).is_user_mode() {
                crate::privileged::idt::forensic::fatal_exception(b"ud", &*frame);
            }

            let nesting = self.nested_count.fetch_add(1, Ordering::SeqCst);
            self.current_vector
                .store(u64::from(vector), Ordering::SeqCst);

            self.stats.record_exception(vector);
            self.detailed_stats.record_exception(vector, &*frame);
            self.detailed_stats.record_nested(nesting + 1);

            // FREG 恢复向量先行处理 (仅 x86_64 有 int 0x82); 随后的
            // `vector < 32` 分发链对 0x82 走"其他向量"分支, 不会重复处理.
            #[cfg(target_arch = "x86_64")]
            if vector == 0x82 {
                // 0x82 门在 IDT 中是 DPL0/IST3, 正常只从 panic 内核上下文进入.
                // F 批统一入口契约把 handler 放在内核 GS + 任务/IST 栈上; 但若
                // 门配置被改成用户可达, `handle_recovery_vector` 会把 RIP 改到
                // 内核 halt 点, 再按用户 CS 走 trampoline 出口会形成非法返回.
                // 因此用户帧一律 fail-closed, 不尝试恢复.
                if (*frame).is_user_mode() {
                    crate::privileged::idt::forensic::fatal(b"FREG-USER-FRAME", &*frame);
                }
                // 回滚恢复域并把返回帧 RIP 重定向到停机点. panic 上下文不可恢复
                // 执行, 故恢复成功/失败都只停机 (与 aarch64 的 `wfi` 分支同语义),
                // 这也使 `panic_halt` 的 `options(noreturn)` 成立.
                // SAFETY: frame 由 handle_exception 的契约保证有效.
                Self::handle_recovery_vector(frame);
            }

            if vector < 32 {
                let exception_handler = create_handler(vector);

                let action = exception_handler.handle(frame);

                // 埋点 (见 docs/plan/archive/tlb-shootdown-epoch.md S-10): 用户态异常现场.
                // `handlers.rs` 对用户态 #DE/#GPF 一律 `TerminateProcess(1)`, 对用户态
                // #PF 用 `TerminateProcess(pid)` —— 故 "exit code=1" 与 "exit code=pid"
                // 指向完全不同的异常源. 异常处理器自身不打印现场, 无本行就无法把
                // "进程以 code=1 终止" 归因到具体异常向量与 RIP. 内核态异常另有 Panic
                // 路径 (不在此重复).
                //
                // 仅在**未被恢复**时打印: 用户态缺页含大量正常路径 (fork 后 COW 写
                // 共享页 / 栈扩展 / demand paging), 处理器返回 `Recovered` 后原指令
                // 重试即成功, 属正常执行而非异常; 一律按 ERR 打印会把正常缺页误判为故障.
                if (*frame).is_user_mode() && !matches!(action, RecoveryAction::Recovered) {
                    // 帧为 packed 结构, 字段须先取出到局部变量再按值传参 (E0793).
                    let err = (*frame).err_code;
                    let rip = (*frame).rip;
                    let rsp = (*frame).rsp;
                    let cr2 = InterruptFrame::fault_address();
                    crate::klog_err!(
                        Kernel,
                        "[IDT] user exception: vec={} err={:#X} rip={:#X} rsp={:#X} cr2={:#X}",
                        vector,
                        err,
                        rip,
                        rsp,
                        cr2
                    );
                    // P8: 用户 RIP 落到低地址时, 追加 syscall/CLEARTID 环与故障栈
                    // `[rsp-64, rsp+64)`. 只读取证, 不改变 TerminateProcess 语义.
                    #[cfg(target_arch = "x86_64")]
                    if vector == 14 && rip < 0x10000 {
                        crate::privileged::idt::forensic::p8_dump(&*frame);
                    }
                }

                self.detailed_stats.record_recovery_action(&action);

                Self::execute_recovery_action(&action, &*frame);

                if let Some(c_handler) = self.state.lock().handlers[vector as usize] {
                    c_handler(frame); // C handler 可能会执行额外的副作用
                }
            } else if (vector as usize) >= IRQ_BASE as usize
                && (vector as usize) < IRQ_BASE as usize + 16
            {
                // IRQ 处理. 异常入口不经过 idt::irq_handler 的包装, 此处补齐
                // irq_enter/irq_exit 配对; 信号收尾与挂起重调度都在 irq_exit()
                // 之后执行 (若嵌套在 IRQ 内则由 in_irq_context 守卫延后到最外层).
                #[cfg(any(debug_assertions, feature = "lockdep"))]
                crate::privileged::sync::lockdep::irq_enter();
                let signal_post = self.handle_irq(frame, vector);
                #[cfg(any(debug_assertions, feature = "lockdep"))]
                crate::privileged::sync::lockdep::irq_exit();
                if signal_post {
                    crate::privileged::proc::finish_signal_post(frame as u64);
                }
                crate::privileged::proc::cpu_queue::run_pending_resched();
            } else {
                // 其他向量 (syscall 0x80 等) 由各自处理器处理, 此处忽略
            }

            // 恢复嵌套计数
            self.nested_count.fetch_sub(1, Ordering::SeqCst);
            self.current_vector
                .store(0xFFFF_FFFF_FFFF_FFFF, Ordering::SeqCst);
        }
    }

    /// FREG 恢复向量 (`int 0x82`): 尝试域回滚, 并把返回帧 RIP 重定向到停机点.
    ///
    /// # Safety
    /// `frame` 必须指向异常入口构建的、结构完整且对齐的 `InterruptFrame`.
    #[cfg(target_arch = "x86_64")]
    unsafe fn handle_recovery_vector(frame: *mut InterruptFrame) {
        // SAFETY: C ABI 与同仓 `freg/api.rs` 的定义逐字一致 (无参, 返回 i32);
        // 该函数内部用 `try_lock` 不阻塞, 可在中断上下文调用.
        unsafe extern "C" {
            fn recovery_try_recover_from_idt() -> i32;
        }

        // SAFETY: `frame` 由 `handle_recovery_vector` 的调用方契约保证指向完整对齐的
        // `InterruptFrame`; 本块只写该帧内字段 (重定向 RIP 到停机点), 不触碰其他内存.
        unsafe {
            // 恢复结果 (0 成功 / 负值失败或已尝试) 不改变落点: panic 上下文无法
            // 恢复执行, 无论回滚是否成功都必须停机; 若 iretq 回到 `int 0x82` 的
            // 下一条指令, `panic_halt` 的 `options(noreturn)` 断言即落空.
            let _ = recovery_try_recover_from_idt();
            // iretq 的返回地址指向停机循环, 而不是 `int 0x82` 的下一条指令.
            (*frame).rip = crate::privileged::freg::freg_halt_loop_addr();
        }
    }

    /// 执行恢复动作 (Phase 3 结构化错误处理)
    fn execute_recovery_action(action: &RecoveryAction, frame: &InterruptFrame) {
        match action {
            RecoveryAction::Recovered => {
                // 成功恢复，无需额外操作
            }

            RecoveryAction::TerminateProcess(exit_code) => {
                // User-mode 异常：终止进程
                // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
                unsafe extern "C" {
                    fn process_exit(code: u32);
                }
                // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
                unsafe extern "C" {
                    fn scheduler_yield();
                }

                // SAFETY: 两个 C ABI 符号都无指针形参; `process_exit(code)` 终止当前
                // 进程, `scheduler_yield()` 切换本核 —— 前提是当前处于中断/内核上下文
                // 且有有效当前任务, 由本异常分发路径保证.
                unsafe {
                    process_exit(*exit_code);
                    scheduler_yield();
                }
                // L-2 取证: 终止路径若能返回到此处, 说明 `process_exit` +
                // `scheduler_yield` 没有把本核切离 (或死 TCB 又被调度回来),
                // 紧接着的异常出口会把僵尸上下文原样 IRET 回用户态.
                crate::privileged::proc::scheduler::redispatch_diag_iret();
            }

            RecoveryAction::DomainRecovery => {
                // 尝试域级恢复 (freg-stack)
                // SAFETY: C ABI 互操作，函数签名与外部代码约定一致
                unsafe extern "C" {
                    fn recovery_try_recover_from_idt() -> i32;
                }

                // SAFETY: `recovery_try_recover_from_idt` 是无参 C ABI 函数, 返回 i32
                // 状态码; 前提是当前 0x82 恢复向量上下文可回滚 (由 `handle_recovery_vector`
                // 在调用前建立), 本块只按返回值分支, 不触碰未校验内存.
                unsafe {
                    let result = recovery_try_recover_from_idt();
                    match result {
                        0 => {} // Recovery 成功
                        -2 => {
                            // 已尝试过，拒绝循环 → panic
                            // vec=0xff 表示"本调用点未提供向量号"(区别于合法向量 0).
                            Self::kernel_panic("Recovery already attempted", 0xff, frame.rip);
                        }
                        _ => {
                            // Recovery 失败 → panic
                            Self::kernel_panic("Domain recovery failed", 0xff, frame.rip);
                        }
                    }
                }
            }

            RecoveryAction::Panic(info) => {
                // 无法恢复 → kernel panic
                Self::kernel_panic(info.reason, info.vector, info.rip);
            }
        }
    }

    /// Kernel panic (停止系统)
    ///
    /// 诊断补全 (不改终止语义): 原实现 `let _ = message;` 把原因连同向量号/故障 RIP
    /// 一起丢弃, 随后 `cli` + `hlt` 循环 —— 外部只能观测到 "IF=0 的 hlt", 串口无任何
    /// 输出, 无法区分 "内核 panic" 与 "idle 停机". 这里在关中断前把第一现场写 COM1,
    /// 终止序列本身 (`cli(); halt_loop();`) 逐字保留.
    fn kernel_panic(message: &str, vector: u8, rip: u64) {
        // 可见面先行: 无串口机器上异常路径 panic 若只写 COM1, 现场就是"最后一屏
        // 日志冻住", 与死循环不可区分. 横幅/消息走 GfxConsole, 未建立时落 VGA 文本.
        crate::privileged::console::gfx_console_panic_reclaim(message);
        crate::privileged::klog::serial_write_bytes(b"\n[PANIC] ");
        crate::privileged::klog::serial_write_bytes(message.as_bytes());
        super::forensic::field(b"vec", u64::from(vector));
        super::forensic::field(b"rip", rip);
        // SAFETY: ring 0 读 CR2 合法; 只读, 不改 CPU 状态. 此处尚未 cli,
        // 但 #PF 处理器已在 IST 上运行, CR2 仍是被诊断故障的值.
        super::forensic::field(b"cr2", unsafe { super::safety::read_cr2() });
        crate::privileged::klog::serial_write_bytes(b"\n");
        // 现场快照: 页表归属 (cr3 vs user/kern/root) + 最近 8 帧心跳.
        // 这是「自然 panic 也能直接判读」的关键: 不必再靠事后日志推测
        // panic 时内核跑在哪张页表上、哪一核先停.
        super::forensic::panic_snapshot();

        // SAFETY: 终止序列先 `cli` 关中断, 再进 `halt_loop` 的 hlt 循环 —— 满足 `halt`
        // 「调用前已关中断」的契约; 两者都是 Ring 0 特权指令, 只改 CPU 状态不访存.
        unsafe {
            cli();
            halt_loop();
        }
    }

    /// 保留向量命中: 打印现场后停机.
    ///
    /// `0x80` 已从 IDT 删除; `0x82` 是 FREG 专用门, 正常不会进入 IRQ 路径.
    /// 能到这里只可能是门未安装/被覆盖, 不能当成 IRQ96/98 交给设备处理器.
    #[cfg(target_arch = "x86_64")]
    fn fatal_reserved_vector(frame: *mut InterruptFrame) -> ! {
        // SAFETY: `handle_irq` 契约保证 `frame` 指向完整对齐的 `InterruptFrame`.
        let f = unsafe { &*frame };
        crate::privileged::idt::forensic::fatal(b"RESERVED-VECTOR", f)
    }

    /// 入口帧取证校验 (只读, 正常路径零副作用).
    #[cfg(target_arch = "x86_64")]
    fn validate_irq_entry(frame: *mut InterruptFrame) {
        // SAFETY: `handle_irq` 契约保证 `frame` 指向完整对齐的 `InterruptFrame`.
        let f = unsafe { &*frame };
        crate::privileged::idt::forensic::validate_irq_frame(b"irq-entry", f);
    }

    /// IPI 出口帧取证校验 (只读).
    #[cfg(target_arch = "x86_64")]
    fn validate_irq_exit_ipi(frame: *mut InterruptFrame) {
        // SAFETY: `handle_irq` 契约保证 `frame` 指向完整对齐的 `InterruptFrame`.
        let f = unsafe { &*frame };
        crate::privileged::idt::forensic::validate_irq_frame(b"irq-exit-ipi", f);
    }

    /// 处理 IRQ
    ///
    /// # Safety
    /// `frame` 必须指向中断入口构建的、结构完整且对齐的 `InterruptFrame`。
    pub unsafe fn handle_irq(&self, frame: *mut InterruptFrame, vector: u8) -> bool {
        // Phase 2 取证: 入口帧只读校验. 正常路径零副作用; 非法帧直接落串口后
        // halt, 不让它进入后续 iretq 变成静默 #UD.
        #[cfg(target_arch = "x86_64")]
        Self::validate_irq_entry(frame);
        // IPI 分支: 必须前置于 `vector - IRQ_BASE` 之前.
        // IRQ_BASE=32, 对 0xFD/0xFE 得 221/222, 越界直索
        // irq_descriptors[128] ⇒ 中断上下文 panic.
        // 0xFD (TLB 失效): 收敛入口 `smp::tlb_catch_up_local` 完成
        // "先读当前代 → 全量刷新本核 TLB → 声明本核已追平该代" (次序不可颠倒,
        // 否则"假追平"); 随后登记运行期探针观测 (未装备时为空操作).
        // 不进入 do_softirq/信号投递路径.
        if vector == 0xFD {
            crate::privileged::smp::tlb_catch_up_local();
            crate::privileged::smp::tlb_probe_report();
            Self::send_eoi_local();
            return false;
        }
        // 0xFE (reschedule): 接线既有 resched_ipi_handler 登记本核挂起重调度;
        // reschedule 天然 fire-and-forget, 不等 ack. EOI 之后由入口包装在
        // irq_exit() 后统一消费挂起标志 (本路径不进 do_softirq/信号投递).
        if vector == 0xFE {
            crate::privileged::proc::cpu_queue::resched_ipi_handler();
            Self::send_eoi_local();
            #[cfg(target_arch = "x86_64")]
            Self::validate_irq_exit_ipi(frame);
            return false;
        }

        #[cfg(target_arch = "x86_64")]
        if vector == 0x80 || vector == 0x82 {
            Self::fatal_reserved_vector(frame);
        }

        let irq = vector - IRQ_BASE;

        // B07 MSI-X: irq >= 16 走本地/MSI 投递域 (不经 8259, 无需 spurious 检测,
        // EOI 走 LAPIC). irq 16 已由 tick (`TICK_IRQ`) 占用, irq 17-31 仍预留,
        // irq 32+ 为 MSI 向量.
        if irq >= 16 {
            // 本地/MSI 分支: vector 由 LAPIC 直接投递 (tick 走 LVT Timer,
            // MSI 走 0x40+), 不经过 8259A. 跳过 spurious 检测, 直接查 handler 表.
            // SAFETY: frame 由中断入口 stub 传入, 指向完整对齐的 InterruptFrame; helper 只读取该帧并调用描述符已登记的 handler.
            unsafe { self.dispatch_irq_descriptor(irq, frame, false) };

            // MSI EOI: LAPIC 路径
            Self::send_eoi_local();

            crate::privileged::irq::do_softirq();

            // 信号投递 (同传统 IRQ 路径).
            let signal_post = Self::deliver_idt_signal(frame);

            // 信号收尾与挂起重调度由 irq_handler 在 irq_exit() 之后统一执行.
            #[cfg(target_arch = "x86_64")]
            {
                // SAFETY: handle_irq 契约保证 frame 指向完整对齐的 InterruptFrame.
                let f = unsafe { &*frame };
                crate::privileged::idt::forensic::validate_irq_frame(b"irq-exit-msi", f);
            }
            return signal_post;
        }

        if irq < 16 {
            // I-25: legacy 8259A PIC 假性 IRQ 检测.
            // IRQ7 (master) 与 IRQ15 (slave) 在级联时可能产生假性中断;
            // 8259A 通过 OCW3=0x0B 读 ISR 寄存器确认: 若对应 bit 为 0 即为假性.
            // 假性 IRQ 不应调用 handler, 也不计入 irq_counts 有效统计.
            // - master 假性 (IRQ7): 无需 EOI (不发送 0x20, 否则会误清 pending IRQ)
            // - slave 假性 (IRQ15): 仅向 master 发送 EOI (0x20), 不向 slave 发送 (0xA0)
            #[cfg(target_arch = "x86_64")]
            {
                // IOAPIC 投递时不读 8259A ISR: PIC 已被全掩蔽, ISR 位恒 0,
                // 会把经 IOAPIC 到达的 IRQ7/15 误判为假性中断并丢弃.
                if !legacy_irq_via_ioapic()
                    && let Some(spurious) = detect_spurious_8259_irq(irq)
                    && spurious
                {
                    SPURIOUS_IRQ_COUNT.fetch_add(1, Ordering::Relaxed);
                    if irq >= 8 {
                        // slave 假性: 仅 EOI master, 避免误清 slave 上未决的
                        // 真实 IRQ
                        // SAFETY: 类别 P. 只向主片命令口 0x20 写 OCW2=0x20 (非特异 EOI),
                        // 用于清除从片假性中断在主片上的在服务位; 端口存在且 Ring 0.
                        unsafe {
                            port_outb(0x20, 0x20);
                        }
                    }
                    // master 假性: 不发送 EOI; 两者均跳过 handler / softirq
                    return false;
                }
            }

            // SAFETY: frame 由中断入口 stub 传入, 指向完整对齐的 InterruptFrame; helper 只读取该帧并调用描述符已登记的 handler.
            unsafe { self.dispatch_irq_descriptor(irq, frame, true) };

            Self::send_eoi_legacy(irq);

            crate::privileged::irq::do_softirq();

            // 返回用户态前检查待投递信号 (IDT 路径仅 x86_64).
            let signal_post = Self::deliver_idt_signal(frame);

            // 信号收尾与挂起重调度由 irq_handler 在 irq_exit() 之后统一执行.
            #[cfg(target_arch = "x86_64")]
            {
                // SAFETY: handle_irq 契约保证 frame 指向完整对齐的 InterruptFrame.
                let f = unsafe { &*frame };
                crate::privileged::idt::forensic::validate_irq_frame(b"irq-exit-legacy", f);
            }
            signal_post
        } else {
            // MSI 向量 (0x40-0x7F → irq 0x10-0x3F): 通过 ISR_TABLE 分发
            crate::privileged::irqline::dispatch_irq(vector);
            Self::send_eoi_local();
            false
        }
    }

    /// 记录 IRQ 统计并调用描述符 handler; `notify_egdf` 时无内核 handler 的
    /// legacy IRQ 转交用户态驱动通知.
    ///
    /// # Safety
    /// `frame` 必须指向中断入口构建的完整对齐 `InterruptFrame`.
    unsafe fn dispatch_irq_descriptor(
        &self,
        irq: u8,
        frame: *mut InterruptFrame,
        notify_egdf: bool,
    ) {
        self.stats.record_irq(irq);

        let handler_opt = {
            let state = self.state.lock();
            let handler = state.irq_descriptors[irq as usize].handler;
            if let Some(desc) = state.irq_descriptors.get(irq as usize) {
                desc.call_count.fetch_add(1, Ordering::Relaxed);
            }
            handler
        };

        if let Some(handler) = handler_opt {
            handler(frame);
        } else if notify_egdf {
            // DP-3b: 无内核 handler 的 legacy IRQ 交给已绑定该线的用户态
            // 驱动；`egdf_irq_notify` 在投递前先屏蔽该线，避免 EOI 后
            // 电平设备仍拉高造成中断风暴。无匹配路由时返回 false。
            let _ = crate::privileged::egdf::user_driver::egdf_irq_notify(u32::from(irq));
        }
    }

    /// 在返回用户态前投递待处理信号; 返回 true 表示有收尾动作待
    /// `irq_exit()` 之后由 [`crate::privileged::proc::finish_signal_post`] 落定.
    fn deliver_idt_signal(frame: *mut InterruptFrame) -> bool {
        #[cfg(target_arch = "x86_64")]
        // SAFETY: frame 由 handle_irq 的异常入口帧指针传入, 指向完整对齐的 InterruptFrame; 仅在返回用户态时读取 cs 并投递信号.
        unsafe {
            let f = &mut *frame;
            f.cs & 0x3 == 0x3 && crate::privileged::proc::do_signal_deliver(f)
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            let _ = frame;
            false
        }
    }

    /// 发送本地 APIC EOI (IPI / MSI 恒由 LAPIC 投递).
    ///
    /// `apic::eoi` 内部自带 `is_initialized` 检查, 未初始化时为 no-op.
    fn send_eoi_local() {
        #[cfg(target_arch = "x86_64")]
        {
            crate::privileged::arch::apic::eoi();
        }
    }

    /// 发送 legacy IRQ (<16) 的 EOI.
    ///
    /// 判据与投递侧一致 (单一真源 `legacy_irq_via_ioapic`):
    /// - IOAPIC 投递 ⇒ LAPIC EOI;
    /// - 8259A PIC 投递 ⇒ 传统 PIC EOI (从片先于主片).
    fn send_eoi_legacy(irq: u8) {
        #[cfg(target_arch = "x86_64")]
        {
            if legacy_irq_via_ioapic() {
                crate::privileged::arch::apic::eoi();
                return;
            }
        }
        // 兜底: 对老式系统回退到传统 PIC EOI
        // SAFETY: 类别 P. 按 irq 是否 ≥ 8 先向从片 (0xA0) 再向主片 (0x20) 写
        // OCW2=0x20 非特异 EOI; 两端口均为 8259A 固定地址且 Ring 0, 无指针面.
        unsafe {
            if irq >= 8 {
                port_outb(0xA0, 0x20);
            }
            port_outb(0x20, 0x20);
        }
    }

    /// 导出状态信息 (用于调试)
    pub fn dump_state(&self) {
        let state = self.state.lock();

        // 打印嵌套中断计数
        let nesting = self.nested_count.load(Ordering::Relaxed);
        let current_vec = self.current_vector.load(Ordering::Relaxed);

        // TD-12: klog 替代原 let _ = ...
        klog_info!(
            Kernel,
            "IDT dump: nesting={} current_vec={} descriptors={}",
            nesting,
            current_vec,
            state.irq_descriptors.len()
        );
    }

    /// 获取中断计数
    pub fn get_interrupt_count(&self, vector: u8) -> u64 {
        self.stats.get_count(vector)
    }

    /// 打印统计信息
    pub fn print_statistics(&self) {
        // TD-12: klog 格式化输出统计 (替换原 let _ = ...)
        klog_info!(Kernel, "IDT statistics:");
        for v in 0..32u8 {
            let count = self.stats.exception_counts[v as usize].load(Ordering::Relaxed);
            if count > 0 {
                klog_info!(Kernel, "  exception[{}] = {}", v, count);
            }
        }
        for i in 0..16u8 {
            let count = self.stats.irq_counts[i as usize].load(Ordering::Relaxed);
            if count > 0 {
                klog_info!(Kernel, "  irq[{}] = {}", i, count);
            }
        }
        let nested = self.stats.nested_interrupts.load(Ordering::Relaxed);
        if nested > 0 {
            klog_info!(Kernel, "  nested_interrupts = {}", nested);
        }
    }
}
