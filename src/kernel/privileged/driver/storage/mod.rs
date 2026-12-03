//! 存储设备驱动子系统 — privileged 机制层 (Storage Mechanism Layer)
//!
//! DECISION-H storage 专项 3 号子步 (storage_init 退位) 后的职责边界:
//! - **机制保留**: NVMe wire 类型 / 队列 DMA 分配 / 提交与排空 safe wrapper /
//!   AHCI DMA fill 原语 / xHCI TRB 原语 / NVMe MSI-X ISR 编排 (IDT 注册 +
//!   functions 分发契约槽)
//! - **业务退位**: PCI AHCI/NVMe 控制器探测、初始化、块设备注册已迁
//!   `functions::driver::storage::storage_init` (functions 权威, crate root 编排)
//! - **ATA 回迁**: 传统 ATA PIO 驱动已迁 `functions::driver::storage::ata`
//!   (经 privileged `IoPort` safe 代理做端口 I/O)
//!
//! ## 初始化流程 (退位后)
//!
//! ```text
//! storage_init()  [functions, x86_64]
//!   ├── PCI::scan_all_buses()
//!   ├── for each AHCI device  → functions AhciController + AhciBlockDevice 注册
//!   ├── for each NVMe device  → functions NvmeController (MSI-X) + NvmeBlockDevice 注册
//!   └── ATA PIO 探测 → functions AtaController + AtaBlockDevice 注册 (ata0-3)
//! ```

pub mod ahci;
pub mod nvme;

// 为 driver/mod.rs 方便而重导出关键类型 (机制 wire 类型; 控制器业务已迁 functions)
pub use ahci::H2dFis;
pub use nvme::{NvmeCommand, NvmeCompletion};

#[cfg(target_arch = "x86_64")]
use crate::privileged::arch::InterruptArch;
use crate::privileged::dma_buf::{DmaDirection, DmaStream};
use crate::privileged::error::KernelError;
use crate::privileged::iomem::IoMem;

#[cfg(target_arch = "x86_64")]
/// B07 MSI-X 完整接入: `NVMe` 中断路径 (端到端).
///
/// `register_nvme_msix_isr(irq, msi_vector)` 通过 `IdtManager::register_msi_irq`
/// 注册 `NVMe` 中断处理, ISR 经注册契约分发 functions `handle_interrupt`
/// 处理完成队列 (框架仅持 IDT/MSI-X 编排机制, DECISION-H 3 号子步).
///
/// # Safety
///
/// `frame` 由 IDT 中断入口压栈, 指向保存的寄存器. `NVMe` ISR 不读取 frame
/// 内容, 仅作 IDT 签名要求.
extern "C" fn nvme_msix_irq_handler(_frame: *mut crate::privileged::idt::InterruptFrame) {
    // B07: handle_irq 已自动 EOI (LAPIC 路径), 这里只需 dispatch 给 controller.
    // MSIX-03: 中断触发计数 — 首次 + 每 1000 次打印, 验证真实 MSI-X 投递路径.
    let count = NVME_MSIX_IRQ_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if count <= 5 || count.is_multiple_of(1000) {
        crate::klog_info!(Driver, "[NVMe] MSI-X IRQ {} fired (total {})", count, count);
    }
    // DECISION-H storage 专项 3 号子步 (storage_init 退位): privileged 控制器业务
    // 已删, ISR 编排仅转发 functions 分发契约 (控制器状态机在 functions 注册表).
    if let Some(dispatch) = NVME_FUNCTIONS_DISPATCH.get() {
        dispatch();
    }
}

/// functions 层 `NVMe` MSI-X 分发回调槽 (DECISION-H storage 专项 2 号子步)
///
/// 注册契约 (DECISION-K 模式, 同 `register_pressure_classifier)`: privileged 持有
/// IDT/MSI-X 编排机制 (机制留 privileged), functions 注册业务分发函数
/// (无捕获函数指针). 未注册时 handler 跳过 functions 分发 (fail-quiet).
#[cfg(target_arch = "x86_64")]
static NVME_FUNCTIONS_DISPATCH: crate::privileged::sync::OnceLock<fn()> =
    crate::privileged::sync::OnceLock::new();

/// 注册 functions 层 `NVMe` MSI-X 分发回调 (functions 可调用的 0 unsafe 入口)
///
/// # Errors
///
/// 回调槽已被占用 (重复注册) 时返回 `Err(已注册回调)`.
#[cfg(target_arch = "x86_64")]
pub fn nvme_register_functions_msix_dispatch(dispatch: fn()) -> Result<(), fn()> {
    NVME_FUNCTIONS_DISPATCH.set(dispatch)
}

/// 在开启中断的窗口内执行闭包 (MSIX-03 functions 自测路径专用机制原语)
///
/// boot 上下文 `storage_init` 运行于 IF=0 (框架约定), 而 MSI-X 中断路径验证
/// 需要 IF=1 让 LAPIC 投递完成中断。本原语进入时开 IF, 返回前恢复关 IF —
/// 与 privileged 版 MSIX-03 hook 的手写 enable/disable 序列等值, 收敛为
/// 单一安全入口供 functions 复用 (0 unsafe)。
///
/// # 契约
///
/// 仅限 boot 单线程存储初始化上下文调用 (与 privileged hook 同约束);
/// `f` 内不得调用可能依赖 IF=0 语义的低层机制。
#[cfg(target_arch = "x86_64")]
pub fn nvme_with_interrupts_enabled<R>(f: impl FnOnce() -> R) -> R {
    crate::privileged::arch::CurrentArch::interrupt_enable();
    let r = f();
    crate::privileged::arch::CurrentArch::interrupt_disable();
    r
}

/// `NVMe` MSI-X ISR 触发计数 (MSIX-03 验证)
///
/// 仅 x86_64 (MSI-X 路径专属, 与 `nvme_msix_irq_handler` 同 cfg).
#[cfg(target_arch = "x86_64")]
static NVME_MSIX_IRQ_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// 注册 `NVMe` MSI-X ISR (functions 可调用的 0 unsafe 入口, DECISION-H 2 号子步)
///
/// privileged 持有 IDT/MSI-X 编排机制: `msi_vector` 是 `msix_enable` 分配的
/// LAPIC 向量号, 内部换算 IDT 索引 (`irq = vector - IRQ_BASE`) 后注册统一
/// `nvme_msix_irq_handler` (双注册表分发, 见 handler 注释).
///
/// # Errors
///
/// `IdtManager::register_msi_irq` 失败 (irq 范围错) 时返回错误.
#[cfg(target_arch = "x86_64")]
pub fn nvme_register_msix_isr(msi_vector: u8) -> Result<(), &'static str> {
    use crate::privileged::idt::IdtManager;
    let irq = msi_vector - crate::privileged::idt::IRQ_BASE;
    let manager = IdtManager::instance();
    manager.register_msi_irq(irq, nvme_msix_irq_handler, "nvme-msix")?;
    // enable_irq 用于 PIC IRQ 路径; MSI vector 不需 enable (LAPIC 已 mask).
    // 但 IDT 抽象统一要求 enable_irq (否则 vector 被屏蔽). 调用以保持一致性.
    IdtManager::enable_irq(irq);
    crate::klog_info!(
        Driver,
        "NVMe MSI-X ISR registered: vector={}, irq={}",
        msi_vector,
        irq
    );
    Ok(())
}

// ============================================================================
// AHCI 完成中断 (B-04)
// ============================================================================

/// AHCI 完成中断纪元 (ISR 每次投递自增).
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_EPOCH: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// AHCI 完成中断计数 (首次 + 每 1000 次打印).
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// AHCI 完成中断唤醒等待者的固定槽数 (无堆分配, 可从中断/softirq 访问).
#[cfg(target_arch = "x86_64")]
const AHCI_IRQ_WAITER_SLOTS: usize = 16;

/// 等待 AHCI 完成中断的进程 pid 槽 (0 = 空).
///
/// 只做原子 CAS/读, 不取锁; 中断侧只读并 `scheduler_unblock`, 不在此表内
/// 做设备 ack 或内存分配.
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_WAITERS: [core::sync::atomic::AtomicU32; AHCI_IRQ_WAITER_SLOTS] =
    [const { core::sync::atomic::AtomicU32::new(0) }; AHCI_IRQ_WAITER_SLOTS];

/// 成功由 AHCI 完成中断唤醒的累计次数 (观测用).
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_WAKE_COUNT: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

/// AHCI MSI ISR: 只推进纪元、计数并 raise Block softirq.
///
/// 设备 ack 与 `PxIS` 应答仍由持有 `AHCI_CONTROLLERS` 的进程上下文完成;
/// 等待者唤醒下沉到 Block softirq (`ahci_irq_softirq`), 因而 ISR 不触碰
/// functions 注册表, 也没有 IRQ 锁序风险.
#[cfg(target_arch = "x86_64")]
extern "C" fn ahci_msi_irq_handler(_frame: *mut crate::privileged::idt::InterruptFrame) {
    // 先应答完成位, 阻止电平 MSI 在慢 I/O 窗口持续重入.
    ahci_irq_ack_completion();
    AHCI_IRQ_EPOCH.fetch_add(1, core::sync::atomic::Ordering::Release);
    let count = AHCI_IRQ_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
    if count <= 5 || count.is_multiple_of(1000) {
        crate::klog_info!(
            Driver,
            "[AHCI] completion IRQ {} fired (total {})",
            count,
            count
        );
    }
    crate::privileged::irq::raise_softirq(crate::privileged::irq::SoftirqVec::Block);
}

/// 注册 AHCI MSI ISR (functions 可调用的 0 unsafe 入口).
///
/// # Errors
///
/// `msi_vector` 小于 IDT 基向量或 `register_msi_irq` 拒绝时返回错误.
#[cfg(target_arch = "x86_64")]
pub fn ahci_register_msi_isr(msi_vector: u8) -> Result<(), &'static str> {
    use crate::privileged::idt::{IRQ_BASE, IdtManager};
    if msi_vector < IRQ_BASE {
        return Err("AHCI MSI vector below IDT IRQ base");
    }
    let irq = msi_vector - IRQ_BASE;
    let manager = IdtManager::instance();
    manager.register_msi_irq(irq, ahci_msi_irq_handler, "ahci-msi")?;
    IdtManager::enable_irq(irq);
    crate::klog_info!(
        Driver,
        "AHCI MSI ISR registered: vector={}, irq={}",
        msi_vector,
        irq
    );
    Ok(())
}

/// AHCI HBA MMIO 基址登记 (仅完成中断应答使用).
///
/// MSI 在 QEMU/部分控制器上是电平语义: `PxIS.DHRS/SDBS` 未应答会持续拉高
/// 中断线, 在慢 I/O 窗口形成 IRQ 风暴, 使等待者的纪元每轮都变化而无法入睡.
/// ISR 需要在不取 `AHCI_CONTROLLERS` 睡眠锁的前提下应答完成位, 因此初始化时
/// 把 HBA 的虚拟基址与端口数登记到无锁表.
#[cfg(target_arch = "x86_64")]
const AHCI_IRQ_HBA_MAX: usize = 8;
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_HBA_BASE: [core::sync::atomic::AtomicUsize; AHCI_IRQ_HBA_MAX] =
    [const { core::sync::atomic::AtomicUsize::new(0) }; AHCI_IRQ_HBA_MAX];
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_HBA_PORTS: [core::sync::atomic::AtomicU32; AHCI_IRQ_HBA_MAX] =
    [const { core::sync::atomic::AtomicU32::new(0) }; AHCI_IRQ_HBA_MAX];
#[cfg(target_arch = "x86_64")]
static AHCI_IRQ_HBA_COUNT: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(0);

/// 登记一个 AHCI HBA 的 MMIO 虚拟基址与已实现端口数.
#[cfg(target_arch = "x86_64")]
pub fn ahci_irq_register_hba(mmio_virt: usize, ports: u32) {
    let index = AHCI_IRQ_HBA_COUNT.fetch_add(1, core::sync::atomic::Ordering::Release);
    if index < AHCI_IRQ_HBA_MAX {
        AHCI_IRQ_HBA_PORTS[index].store(ports, core::sync::atomic::Ordering::Relaxed);
        AHCI_IRQ_HBA_BASE[index].store(mmio_virt, core::sync::atomic::Ordering::Release);
    }
}

/// ISR 级完成位应答: 只清 `PxIS.DHRS | PxIS.SDBS`, 保留错误位供进程上下文诊断.
///
/// 不取任何锁, 不做内存分配; 未登记的控制器直接跳过.
#[cfg(target_arch = "x86_64")]
pub fn ahci_irq_ack_completion() {
    const PX_IS_DHRS: u32 = 1 << 0;
    const PX_IS_SDBS: u32 = 1 << 3;
    const PORT_BASE: usize = 0x100;
    const PORT_STRIDE: usize = 0x80;
    const PX_IS: usize = 0x10;
    let count = AHCI_IRQ_HBA_COUNT
        .load(core::sync::atomic::Ordering::Acquire)
        .min(AHCI_IRQ_HBA_MAX);
    for index in 0..count {
        let base = AHCI_IRQ_HBA_BASE[index].load(core::sync::atomic::Ordering::Acquire);
        if base == 0 {
            continue;
        }
        let ports = AHCI_IRQ_HBA_PORTS[index].load(core::sync::atomic::Ordering::Relaxed);
        for port in 0..32usize {
            if ports & (1u32 << port) == 0 {
                continue;
            }
            let addr = base + PORT_BASE + port * PORT_STRIDE + PX_IS;
            // SAFETY: addr 由 AHCI 初始化时登记的 HBA MMIO 虚拟基址与固定
            // 端口布局计算, 映射在整个 HBA 生命周期内有效; PxIS 是写1清零
            // 的 32 位寄存器, ISR 与进程上下文的重复应答是幂等的.
            unsafe {
                (addr as *mut u32).write_volatile(PX_IS_DHRS | PX_IS_SDBS);
            }
        }
    }
}

/// 当前 AHCI 完成中断纪元 (供 functions 等待路径观测).
#[cfg(target_arch = "x86_64")]
#[must_use]
pub fn ahci_irq_epoch() -> u64 {
    AHCI_IRQ_EPOCH.load(core::sync::atomic::Ordering::Acquire)
}

/// 诊断: 人为推进完成 epoch, 模拟完成中断落在“检查完成 → 置 Blocked”之间.
#[cfg(target_arch = "x86_64")]
#[doc(hidden)]
pub fn ahci_irq_test_bump_epoch() {
    AHCI_IRQ_EPOCH.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
}

/// 非 x86_64 上 AHCI 不接 MSI, 保留同签名供调用方按 cfg 选择.
#[cfg(not(target_arch = "x86_64"))]
#[must_use]
pub fn ahci_irq_epoch() -> u64 {
    0
}

/// 登记当前进程为 AHCI 完成中断等待者 (仅 x86_64 有 MSI).
///
/// 返回登记的 pid; `None` 表示无进程上下文 (pid 0) 或 16 个槽已满,
/// 调用方应回退到轮询等待. 本函数只做原子 CAS, 不取锁、不分配,
/// 可在进程上下文调用.
#[cfg(target_arch = "x86_64")]
#[must_use]
pub fn ahci_irq_register_waiter() -> Option<u32> {
    register_waiter_pid(crate::privileged::proc::process_get_current_pid())
}

/// 按显式 pid 登记等待者 (生产入口固定取当前进程; 测试可注入).
#[cfg(target_arch = "x86_64")]
fn register_waiter_pid(pid: u32) -> Option<u32> {
    if pid == 0 {
        return None;
    }
    // 幂等: 软中断唤醒后会清槽, 等待循环每轮重新登记前先认领已有槽.
    for slot in &AHCI_IRQ_WAITERS {
        if slot.load(core::sync::atomic::Ordering::Acquire) == pid {
            return Some(pid);
        }
    }
    for slot in &AHCI_IRQ_WAITERS {
        if slot
            .compare_exchange(
                0,
                pid,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            return Some(pid);
        }
    }
    None
}

/// 注销 AHCI 完成中断等待者 (清对应 pid 槽).
#[cfg(target_arch = "x86_64")]
pub fn ahci_irq_unregister_waiter(pid: u32) {
    if pid == 0 {
        return;
    }
    for slot in &AHCI_IRQ_WAITERS {
        if slot
            .compare_exchange(
                pid,
                0,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
        {
            return;
        }
    }
}

/// Block softirq 的 AHCI 完成处理: 唤醒所有登记等待者.
///
/// 由 `driver::block_softirq_handler` 在 softirq 上下文调用. 只读原子槽并
/// 逐个 `scheduler_unblock`; 不取 `AHCI_CONTROLLERS`, 不碰 MMIO, 不分配.
/// `scheduler_unblock` 明确支持中断上下文 (只置 pending-resched, 由 IRQ 退出
/// 路径完成切换), 故这里不引入调度器锁序问题.
#[cfg(target_arch = "x86_64")]
pub fn ahci_irq_softirq() {
    for slot in &AHCI_IRQ_WAITERS {
        let pid = slot.load(core::sync::atomic::Ordering::Acquire);
        if pid == 0 {
            continue;
        }
        // 先清槽再唤醒: 等待循环醒来后按需重新登记; 若进程在等待中被杀死,
        // 清槽保证不会永久占住 16 个固定槽之一.
        if slot
            .compare_exchange(
                pid,
                0,
                core::sync::atomic::Ordering::AcqRel,
                core::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            continue;
        }
        crate::privileged::proc::scheduler_unblock(pid);
        let count = AHCI_IRQ_WAKE_COUNT.fetch_add(1, core::sync::atomic::Ordering::Relaxed) + 1;
        // B-04.2: 前 64 次全部记录, 覆盖启动期 pid 5 占满前 5 条后的
        // 用户进程唤醒证据; 之后每 1000 次记录一次防刷屏.
        if count <= 64 || count.is_multiple_of(1000) {
            crate::klog_info!(Driver, "[AHCI] completion IRQ woke pid={}", pid);
        }
    }
}

/// 测试专用: 按指定 pid 登记等待者 (不依赖当前调度上下文).
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) fn ahci_irq_test_register(pid: u32) -> Option<u32> {
    register_waiter_pid(pid)
}

/// 测试专用: 等待者表中是否仍持有指定 pid.
#[cfg(all(test, target_arch = "x86_64"))]
pub(crate) fn ahci_irq_test_contains(pid: u32) -> bool {
    AHCI_IRQ_WAITERS
        .iter()
        .any(|slot| slot.load(core::sync::atomic::Ordering::Acquire) == pid)
}

#[cfg(all(test, target_arch = "x86_64"))]
mod ahci_waiter_tests {
    use super::*;

    /// ISR 只 raise Block softirq; softirq 必须清掉等待槽并累计唤醒次数.
    #[test]
    fn test_softirq_clears_waiter_and_counts_wake() {
        let pid = 0x00A0_A0A0;
        assert!(ahci_irq_test_register(pid).is_some());
        assert!(ahci_irq_test_contains(pid));
        let before = AHCI_IRQ_WAKE_COUNT.load(core::sync::atomic::Ordering::Acquire);
        ahci_irq_softirq();
        assert!(!ahci_irq_test_contains(pid));
        assert!(
            AHCI_IRQ_WAKE_COUNT.load(core::sync::atomic::Ordering::Acquire) > before,
            "softirq 唤醒路径必须累计 wake count"
        );
    }

    /// 同一 pid 重复登记必须幂等, 不占第二个槽.
    #[test]
    fn test_register_waiter_is_idempotent() {
        let pid = 0x00A0_A0A1;
        assert_eq!(ahci_irq_test_register(pid), Some(pid));
        assert_eq!(ahci_irq_test_register(pid), Some(pid));
        ahci_irq_unregister_waiter(pid);
        assert!(!ahci_irq_test_contains(pid));
    }
}

/// 非 x86_64 无 MSI 完成中断: 不登记等待者.
#[cfg(not(target_arch = "x86_64"))]
#[must_use]
pub fn ahci_irq_register_waiter() -> Option<u32> {
    None
}

/// 非 x86_64 无 MSI 完成中断: 注销为空操作.
#[cfg(not(target_arch = "x86_64"))]
pub fn ahci_irq_unregister_waiter(_pid: u32) {}

/// 非 x86_64 无 MSI 完成中断: softirq 唤醒为空操作.
#[cfg(not(target_arch = "x86_64"))]
pub fn ahci_irq_softirq() {}

// ============================================================================
// Safe queue wrapper API (functions 层可调用的 0 unsafe 入口)
//
// 将 privileged 中 unsafe 的队列操作封装为 safe 函数,
// 使 functions 层可执行完整的 NVMe/AHCI 驱动逻辑而不引入 unsafe。
// ============================================================================

// ── 队列布局常量 (从 nvme.rs/ahci.rs 的权威定义派生, 避免副本漂移) ──

/// Admin/I/O 队列深度
const NVME_QD: u32 = crate::privileged::glue::low_u32_from_usize(nvme::QUEUE_DEPTH);
/// SQ 条目大小
const NVME_SQ_ENTRY: usize = core::mem::size_of::<nvme::NvmeCommand>();
/// CQ 条目大小
const NVME_CQ_ENTRY: usize = core::mem::size_of::<nvme::NvmeCompletion>();
/// `NVMe` Doorbell 基址
const NVME_DB_BASE: usize = 0x1000;
/// AHCI 命令槽数量
const AHCI_CMD_SLOTS: usize = 32;
/// AHCI 命令头大小
const AHCI_CMD_HDR_SIZE: usize = core::mem::size_of::<ahci::AhciCommandHeader>();
/// AHCI 命令表大小
const AHCI_CMD_TBL_SIZE: usize = core::mem::size_of::<ahci::AhciCommandTable>();

/// `NVMe` 命令完成等待的墙钟预算 (毫秒; 与 Linux admin 命令超时同量级)
const NVME_CMD_TIMEOUT_MS: u64 = 5_000;
/// `NVMe` 命令完成轮询的迭代上限 (时基不可用时的回退; 与原实现同值)
const NVME_CMD_POLL_ITERS: u32 = 5_000_000;

/// 分配 `NVMe` Admin 队列 (SQ + CQ DMA 内存)
///
/// 返回 `((sq_virt, sq_phys), (cq_virt, cq_phys))` — 虚拟地址供 CPU 侧队列
/// 访问 (direct-map, `virt = phys + KERNEL_BASE`), 物理地址供设备侧寄存器/
/// 命令写入。失败返回 None (DMA 分配不足)。
#[must_use]
pub fn nvme_alloc_admin_queues() -> Option<((u64, u64), (u64, u64))> {
    use crate::privileged::dma::get_dma;

    let dma = get_dma();
    if !dma.is_initialized() {
        return None;
    }

    let sq_size = NVME_QD as usize * NVME_SQ_ENTRY;
    let cq_size = NVME_QD as usize * NVME_CQ_ENTRY;

    let (sq_virt, sq_phys) = dma.alloc_coherent(sq_size)?;
    let (cq_virt, cq_phys) = dma.alloc_coherent(cq_size)?;

    Some(((sq_virt.0, sq_phys.0), (cq_virt.0, cq_phys.0)))
}

/// 分配 `NVMe` I/O 队列 (SQ + CQ DMA 内存)
///
/// 返回 `((sq_virt, sq_phys), (cq_virt, cq_phys))` — 虚拟地址供 CPU 侧队列
/// 访问, 物理地址供 Create CQ/SQ Admin 命令。
#[must_use]
pub fn nvme_alloc_io_queues() -> Option<((u64, u64), (u64, u64))> {
    use crate::privileged::dma::get_dma;

    let dma = get_dma();
    if !dma.is_initialized() {
        return None;
    }

    let sq_size = NVME_QD as usize * NVME_SQ_ENTRY;
    let cq_size = NVME_QD as usize * NVME_CQ_ENTRY;

    let (sq_virt, sq_phys) = dma.alloc_coherent(sq_size)?;
    let (cq_virt, cq_phys) = dma.alloc_coherent(cq_size)?;

    Some(((sq_virt.0, sq_phys.0), (cq_virt.0, cq_phys.0)))
}

/// 分配 DMA 缓冲区 (RAII 句柄) — `NVMe` / AHCI / xHCI 共用入口。
///
/// 物理页由 `BuddyFrameAlloc` 分配并清零, 句柄析构即按持有计数归还物理帧
/// (取代原 `alloc_coherent` + `free_coherent` 双键反查路径)。
fn alloc_dma_buffer(size: usize) -> Option<DmaStream> {
    use crate::privileged::mem_alloc::frame_alloc::{BuddyFrameAlloc, FrameAlloc};
    use crate::privileged::mm::PAGE_SIZE;

    if size == 0 {
        return None;
    }
    let pages = size.div_ceil(crate::privileged::glue::usize_from_u64(PAGE_SIZE));
    let frame = BuddyFrameAlloc.alloc_pages(pages)?;
    // 清零: 设备读到的初值必须是已定义数据
    frame.zero();
    let stream = DmaStream::from_frame(frame, DmaDirection::Bidirectional).ok()?;
    // 保持既有 alloc_coherent 的"清零对设备可见"语义
    // (x86_64: CLFLUSH 循环; aarch64: DC CVAU + dsb ish)
    crate::privileged::dma::engine::DmaEngine::cache_flush(
        stream.dma_addr().to_virt(),
        stream.size(),
    );
    Some(stream)
}

/// 分配 DMA 缓冲区, 返回持有该缓冲区的 RAII 句柄 —
/// 实际分配大小按页向上取整 (`DmaStream::size()` 可能大于 `size`)。
#[must_use]
pub fn nvme_alloc_dma_buffer(size: usize) -> Option<DmaStream> {
    alloc_dma_buffer(size)
}

/// `NVMe` 命令提交参数
///
/// 同时供 Admin SQ 与 I/O SQ 提交路径使用; I/O 路径另需传入队列门铃偏移。
pub struct NvmeCmdSubmit<'a> {
    /// SQ DMA 区域虚拟地址
    pub cmd_ptr: u64,
    /// CQ DMA 区域虚拟地址
    pub cq_ptr: u64,
    /// 要提交的命令 (cid 会被覆盖)
    pub cmd: nvme::NvmeCommand,
    /// 当前 SQ tail, 提交后更新为 (tail+1) % depth
    pub tail: &'a mut u32,
    /// 当前 CQ head, 完成后更新
    pub cq_head: &'a mut u32,
    /// CQ phase bit, 完成后可能翻转
    pub phase: &'a mut u16,
    /// 队列深度
    pub depth: u32,
    /// `NVMe` BAR0 `IoMem` 句柄
    pub iomem: &'a IoMem,
    /// 命令标识符
    pub cid: u16,
}

/// 向 `NVMe` Admin SQ 提交命令并等待完成
///
/// `args.cmd_ptr` — SQ DMA 区域虚拟地址
/// `args.cq_ptr` — CQ DMA 区域虚拟地址
/// `args.cmd` — 要提交的命令 (cid 会被覆盖)
/// `args.tail` — 当前 SQ tail, 提交后更新为 (tail+1) % depth
/// `args.cq_head` — 当前 CQ head, 完成后更新
/// `args.phase` — CQ phase bit, 完成后可能翻转
/// `args.depth` — 队列深度
/// `args.iomem` — `NVMe` BAR0 `IoMem` 句柄
///
/// 返回: `Ok(status_code)` 或 `Err(KernelError::Io)` (超时/错误)
/// # Errors
/// 命令超时或设备返回非零状态码时返回 Err。
pub fn nvme_submit_admin_cmd(args: NvmeCmdSubmit<'_>) -> Result<u16, KernelError> {
    let NvmeCmdSubmit {
        cmd_ptr,
        cq_ptr,
        cmd,
        tail,
        cq_head,
        phase,
        depth,
        iomem,
        cid,
    } = args;
    // SAFETY: cmd_ptr/cq_ptr 由 DMA 分配保证有效; IoMem 确保 MMIO 安全
    unsafe {
        // 写入 SQ entry
        let sq = cmd_ptr as *mut nvme::NvmeCommand;
        let mut entry = cmd;
        entry.cid = cid;
        core::ptr::write_volatile(sq.add(*tail as usize), entry);

        // 更新 tail 并敲门铃
        let new_tail = (*tail + 1) % depth;
        *tail = new_tail;

        let db_offset = NVME_DB_BASE;
        iomem.write_u32(db_offset, new_tail);

        // 等待 CQ 完成 (墙钟 5 s)
        let cq = cq_ptr as *const nvme::NvmeCompletion;
        let mut deadline =
            crate::privileged::timer::Deadline::after_ms(NVME_CMD_TIMEOUT_MS, NVME_CMD_POLL_ITERS);
        loop {
            let entry = core::ptr::read_volatile(cq.add(*cq_head as usize));
            if (entry.status & 0x01) == *phase {
                // 更新 head
                let new_head = (*cq_head + 1) % depth;
                *cq_head = new_head;
                if new_head == 0 {
                    *phase ^= 1;
                }
                // 敲 CQ 门铃
                iomem.write_u32(db_offset + 4, new_head);

                let sc = (entry.status >> 1) & 0x7FF;
                if sc == 0 {
                    return Ok(sc);
                }
                crate::klog_warn!(
                    Driver,
                    "nvme_submit_admin_cmd: device error cid={cid} sc={sc:#X}",
                );
                return Err(KernelError::Io);
            }
            if deadline.expired() {
                crate::klog_warn!(
                    Driver,
                    "nvme_submit_admin_cmd: timeout cid={cid} cq_head={cq_head} phase={}",
                    *phase
                );
                return Err(KernelError::Io);
            }
            core::hint::spin_loop();
        }
    }
}

/// 向 `NVMe` I/O SQ 提交命令并等待完成
///
/// `args`: 命令提交参数 (见 [`NvmeCmdSubmit`])
/// `io_queue_db_offset`: I/O SQ 门铃偏移 (CQ 门铃 = 此值 + 4)
/// # Errors
/// 命令超时或设备返回非零状态码时返回 Err。
pub fn nvme_submit_io_cmd(
    args: NvmeCmdSubmit<'_>,
    io_queue_db_offset: usize,
) -> Result<(), KernelError> {
    let NvmeCmdSubmit {
        cmd_ptr,
        cq_ptr,
        cmd,
        tail,
        cq_head,
        phase,
        depth,
        iomem,
        cid,
    } = args;
    // SAFETY: cmd_ptr/cq_ptr 由 DMA 分配保证有效; IoMem 确保 MMIO 安全
    unsafe {
        let sq = cmd_ptr as *mut nvme::NvmeCommand;
        let mut entry = cmd;
        entry.cid = cid;
        core::ptr::write_volatile(sq.add(*tail as usize), entry);

        let new_tail = (*tail + 1) % depth;
        *tail = new_tail;

        // I/O SQ doorbell
        iomem.write_u32(io_queue_db_offset, new_tail);

        // 等待 CQ 完成 (墙钟 5 s)
        let cq = cq_ptr as *const nvme::NvmeCompletion;
        let mut deadline =
            crate::privileged::timer::Deadline::after_ms(NVME_CMD_TIMEOUT_MS, NVME_CMD_POLL_ITERS);
        loop {
            let entry = core::ptr::read_volatile(cq.add(*cq_head as usize));
            if (entry.status & 0x01) == *phase {
                let new_head = (*cq_head + 1) % depth;
                *cq_head = new_head;
                if new_head == 0 {
                    *phase ^= 1;
                }
                // I/O CQ doorbell
                iomem.write_u32(io_queue_db_offset + 4, new_head);

                let sc = (entry.status >> 1) & 0x7FF;
                if sc == 0 {
                    return Ok(());
                }
                return Err(KernelError::Io);
            }
            if deadline.expired() {
                return Err(KernelError::Io);
            }
            core::hint::spin_loop();
        }
    }
}

/// 向 `NVMe` I/O SQ 提交命令但不等待完成 (MSI-X 中断路径, DECISION-H 2 号子步)
///
/// 仅写 SQ entry + 敲 SQ 门铃, 完成处理由 ISR 侧 [`nvme_drain_completions`]
/// 执行。`sq_virt` 为 SQ DMA 区域**虚拟地址** (CPU 侧访问)。
pub fn nvme_submit_io_cmd_noblock(
    sq_virt: u64,
    cmd: nvme::NvmeCommand,
    tail: &mut u32,
    depth: u32,
    iomem: &IoMem,
    cid: u16,
    io_sq_db_offset: usize,
) {
    // SAFETY: sq_virt 由 DMA 分配保证有效; IoMem 确保 MMIO 安全
    unsafe {
        let sq = sq_virt as *mut nvme::NvmeCommand;
        let mut entry = cmd;
        entry.cid = cid;
        core::ptr::write_volatile(sq.add(*tail as usize), entry);

        let new_tail = (*tail + 1) % depth;
        *tail = new_tail;

        // I/O SQ doorbell
        iomem.write_u32(io_sq_db_offset, new_tail);
    }
}

/// 从 `NVMe` CQ 排空已完成条目 (ISR 侧 0 unsafe 入口, DECISION-H 2 号子步)
///
/// 语义与 privileged `NvmeController::handle_interrupt` 等值: 按 phase bit 循环
/// 收割完成条目, 推进 head (回绕翻转 phase), 排空后敲一次 CQ 门铃。
/// `cq_virt` 为 CQ DMA 区域**虚拟地址** (CPU 侧访问)。
///
/// 返回 `(排空条目数, 最后完成条目 status 原始字段; 无条目时为 0)`。
pub fn nvme_drain_completions(
    cq_virt: u64,
    cq_head: &mut u32,
    phase: &mut u16,
    depth: u32,
    iomem: &IoMem,
    cq_db_offset: usize,
) -> (usize, u16) {
    // SAFETY: cq_virt 来自 NVMe 队列的 DMA 分配 (alloc_coherent), 大小 = depth * 16;
    // cq_head/phase 由调用处持 NVMe 队列锁独占推进, 同一队列无第二个推进者.
    // read_volatile 因控制器以 DMA 写完成条目.
    unsafe {
        let cq = cq_virt as *const nvme::NvmeCompletion;
        let mut drained: usize = 0;
        let mut last_status: u16 = 0;
        loop {
            let entry = core::ptr::read_volatile(cq.add(*cq_head as usize));
            if (entry.status & 0x01) != *phase {
                break;
            }
            last_status = entry.status;
            let new_head = (*cq_head + 1) % depth;
            *cq_head = new_head;
            if new_head == 0 {
                *phase ^= 1;
            }
            drained += 1;
        }
        if drained > 0 {
            // 敲 CQ 门铃, 通知控制器已完成条目被处理
            iomem.write_u32(cq_db_offset, *cq_head);
        }
        (drained, last_status)
    }
}

/// 复制数据到 DMA 缓冲区 (write 路径)
///
/// `src` 为源地址 (调用方保证有效且长度匹配 `len`; 以地址值传递以保持 functions
/// 层无需 unsafe, 见 P-64 第十六批).
pub fn nvme_copy_to_dma(dst_vaddr: u64, src: u64, len: usize) {
    // SAFETY: dst_vaddr 来自 alloc_dma_buffer 的 DmaStream 虚拟地址; src 为
    // 调用方借入的切片首址, len ≤ 该切片长度.
    unsafe {
        core::ptr::copy_nonoverlapping(src as *const u8, dst_vaddr as *mut u8, len);
    }
}

/// 从 DMA 缓冲区复制数据 (read 路径)
///
/// `dst` 为目标地址 (调用方保证有效且长度匹配 `len`; 以地址值传递以保持 functions
/// 层无需 unsafe, 见 P-64 第十六批).
pub fn nvme_copy_from_dma(dst: u64, src_vaddr: u64, len: usize) {
    // SAFETY: src_vaddr 来自 alloc_dma_buffer 的 DmaStream 虚拟地址; dst 为
    // 调用方借出的切片首址, len ≤ 该切片长度.
    unsafe {
        core::ptr::copy_nonoverlapping(src_vaddr as *const u8, dst as *mut u8, len);
    }
}

/// 清零 DMA 缓冲区
pub fn nvme_zero_dma(vaddr: u64, len: usize) {
    // SAFETY: vaddr 由 DMA 分配保证有效
    unsafe {
        core::ptr::write_bytes(vaddr as *mut u8, 0, len);
    }
}

/// AHCI 命令列表句柄 — functions 层持有的 safe 句柄
pub struct AhciCmdListHandle {
    /// 命令列表 DMA 虚拟地址
    pub cmd_list_virt: u64,
    /// 命令列表 DMA 物理地址
    pub cmd_list_phys: u64,
    /// FIS 接收缓冲区 DMA 虚拟地址
    pub fis_virt: u64,
    /// FIS 接收缓冲区 DMA 物理地址
    pub fis_phys: u64,
    /// 命令表 DMA 虚拟地址 (slot 0 基址)
    pub cmd_table_virt: u64,
    /// 命令表 DMA 物理地址 (slot 0 基址)
    pub cmd_table_phys: u64,
    /// 相邻命令表槽位的字节步长
    pub cmd_table_stride: u64,
}

impl AhciCmdListHandle {
    /// 命令列表物理地址 (64-bit)
    #[must_use]
    pub fn cmd_list_phys(&self) -> u64 {
        self.cmd_list_phys
    }

    /// FIS 缓冲区物理地址 (64-bit)
    #[must_use]
    pub fn fis_phys(&self) -> u64 {
        self.fis_phys
    }

    /// 指定命令槽的命令表虚拟地址
    #[must_use]
    pub fn cmd_table_virt_for(&self, slot: usize) -> u64 {
        self.cmd_table_virt + self.cmd_table_stride * slot as u64
    }

    /// 指定命令槽的命令表物理地址
    #[must_use]
    pub fn cmd_table_phys_for(&self, slot: usize) -> u64 {
        self.cmd_table_phys + self.cmd_table_stride * slot as u64
    }
}

/// 分配 AHCI 端口 DMA 资源 (命令列表 + FIS 缓冲区 + 命令表)
#[must_use]
pub fn ahci_alloc_port_dma() -> Option<AhciCmdListHandle> {
    use crate::privileged::dma::get_dma;
    use crate::privileged::mm::PAGE_SIZE;

    let dma = get_dma();
    if !dma.is_initialized() {
        return None;
    }

    let cmd_list_size = AHCI_CMD_SLOTS * AHCI_CMD_HDR_SIZE;
    let fis_size = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
    let cmd_table_size = AHCI_CMD_TBL_SIZE;
    // B-04: 每个命令槽一张独立命令表, 32 槽共 8 KiB; 一次连续分配保证
    // 槽位地址可由 base + slot * stride 算出.
    let all_tables_bytes = cmd_table_size * AHCI_CMD_SLOTS;

    let (cmd_list_v, cmd_list_phys) = dma.alloc_coherent(cmd_list_size)?;
    let (fis_v, fis_phys) = dma.alloc_coherent(fis_size)?;
    let (cmd_table_v, cmd_table_phys) = dma.alloc_coherent(all_tables_bytes)?;

    Some(AhciCmdListHandle {
        // 虚拟地址必须真实保留: functions 经 cmd_list_virt 填充命令头,
        // 置 0 会把命令头写到虚拟地址 0 (页 0 野写), 设备侧读到全零
        // 命令头 (CFL=0/CTBA=0) 静默丢弃命令 (首次带盘冒烟实证)
        cmd_list_virt: cmd_list_v.0,
        cmd_list_phys: cmd_list_phys.0,
        fis_virt: fis_v.0,
        fis_phys: fis_phys.0,
        cmd_table_virt: cmd_table_v.0,
        cmd_table_phys: cmd_table_phys.0,
        cmd_table_stride: cmd_table_size as u64,
    })
}

/// AHCI DMA buffer 分配 (用于读写数据传输), 返回 RAII 句柄
#[must_use]
pub fn ahci_alloc_dma_buffer(size: usize) -> Option<DmaStream> {
    alloc_dma_buffer(size)
}

/// 复制数据到 AHCI DMA 缓冲区
pub fn ahci_copy_to_dma(dst_vaddr: u64, src: u64, len: usize) {
    // SAFETY: dst_vaddr 来自 ahci_alloc_dma_buffer 的 DmaStream 虚拟地址; src 为
    // 调用方借入的切片首址, len ≤ 该切片长度.
    unsafe {
        core::ptr::copy_nonoverlapping(src as *const u8, dst_vaddr as *mut u8, len);
    }
}

/// 从 AHCI DMA 缓冲区复制数据
pub fn ahci_copy_from_dma(dst: u64, src_vaddr: u64, len: usize) {
    // SAFETY: src_vaddr 来自 ahci_alloc_dma_buffer 的 DmaStream 虚拟地址; dst 为
    // 调用方借出的切片首址, len ≤ 该切片长度.
    unsafe {
        core::ptr::copy_nonoverlapping(src_vaddr as *const u8, dst as *mut u8, len);
    }
}

/// 填充 AHCI Command Header (slot 0)
pub fn ahci_fill_cmd_header(
    cmd_list_virt: u64,
    slot: u32,
    fis_len_dwords: u32,
    is_write: bool,
    prdt_len: u16,
    cmd_table_phys: u64,
) {
    use core::ptr::addr_of_mut;
    // SAFETY: cmd_list_virt 由 DMA 分配保证有效; slot < CMD_SLOTS
    unsafe {
        let hdr = (cmd_list_virt as *mut ahci::AhciCommandHeader).add(slot as usize);
        // DW0 位域 (AHCI 1.3.1 §4.2.2): 位 0-4 = CFL (FIS 长度, DW 计),
        // 位 6 = W (写方向), 位 12-15 = PMP, 位 16-31 = PRDTL (表项数)
        let flags: u32 = fis_len_dwords | (if is_write { 1 << 6 } else { 0 });
        let dw0_val = flags | (u32::from(prdt_len) << 16);
        addr_of_mut!((*hdr).dw0).write_volatile(dw0_val);
        // DW1 = PRDBC (已传字节, 硬件维护) 软件清零;
        // DW2/DW3 = 命令表基址低/高 32 位
        addr_of_mut!((*hdr).prdbc).write_volatile(0u32);
        addr_of_mut!((*hdr).ctba)
            .write_volatile(crate::privileged::glue::low_u32_from_u64(cmd_table_phys));
        addr_of_mut!((*hdr).ctbau).write_volatile((cmd_table_phys >> 32) as u32);
    }
}

/// 填充 AHCI H2D FIS 到命令表 CFIS 区域
///
/// 使用字节拷贝避免 packed struct 对齐问题。
/// `fis_src` — FIS 源指针, `fis_size` — 字节大小
pub fn ahci_fill_h2d_fis(cmd_table_virt: u64, fis_src: usize, fis_size: usize) {
    // SAFETY: cmd_table_virt 来自 ahci_alloc 的 DMA 命令表区域; fis_src 为
    // 调用方借入的 FIS 字节序列首址, fis_size 为其长度 (≤ CFIS 容量).
    unsafe {
        let cfis = cmd_table_virt as *mut u8;
        let src = fis_src as *const u8;
        core::ptr::copy_nonoverlapping(src, cfis, fis_size);
    }
}

/// 填充 AHCI PRDT entry (数据缓冲区物理地址 + 字节数)
pub fn ahci_fill_prdt(
    cmd_table_virt: u64,
    entry_index: usize,
    data_phys: u64,
    byte_count: u32,
    ioc: bool,
) {
    // SAFETY: cmd_table_virt 由 DMA 分配保证有效; entry_index < 8
    unsafe {
        let table = cmd_table_virt as *mut ahci::AhciCommandTable;
        (*table).prdt[entry_index] = ahci::PhysicalRegionDescriptor {
            dba: crate::privileged::glue::low_u32_from_u64(data_phys),
            dbau: (data_phys >> 32) as u32,
            rsvd: 0,
            dbc: (byte_count - 1) | (if ioc { 1u32 << 31 } else { 0 }),
        };
    }
}

// ============================================================================
// xHCI Transfer Ring safe wrapper API (functions 层可调用的 0 unsafe 入口)
//
// 将 privileged 中 unsafe 的 Transfer Ring 操作封装为 safe 函数,
// 使 functions 层可执行完整的 USB 传输逻辑而不引入 unsafe。
// ============================================================================

/// 向 Transfer Ring 写入一个 TRB (16 字节).
///
/// `ring_vaddr` — Transfer Ring DMA 虚拟地址
/// `index` — TRB 索引 (0-based)
/// `trb_src` — 源 TRB 地址 (调用方保证指向有效 16 字节内存; 以地址值传递)
pub fn xhci_write_trb(ring_vaddr: u64, index: u32, trb_src: u64) {
    // SAFETY: ring_vaddr 来自 xHCI Transfer Ring 的 DMA 分配; trb_src 为
    // 调用方借入的 16 字节 TRB 首址 (长度固定 16).
    unsafe {
        let dst = (ring_vaddr as *mut u8).add((index as usize) * 16);
        core::ptr::copy_nonoverlapping(trb_src as *const u8, dst, 16);
    }
}

/// 从 Transfer Ring 读取一个 TRB (16 字节) 到缓冲区.
///
/// `ring_vaddr` — Transfer Ring DMA 虚拟地址
/// `index` — TRB 索引 (0-based)
/// `dst` — 目标缓冲区地址 (至少 16 字节; 以地址值传递)
pub fn xhci_read_trb(ring_vaddr: u64, index: u32, dst: u64) {
    // SAFETY: ring_vaddr 来自 xHCI Transfer Ring 的 DMA 分配; dst 为
    // 调用方借出的 16 字节缓冲首址 (长度固定 16).
    unsafe {
        let src = (ring_vaddr as *const u8).add((index as usize) * 16);
        core::ptr::copy_nonoverlapping(src, dst as *mut u8, 16);
    }
}
