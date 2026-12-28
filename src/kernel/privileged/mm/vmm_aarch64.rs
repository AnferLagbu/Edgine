//! `AArch64` 虚拟内存管理器
//!
//! 实现与 x86_64 vmm.rs 相同的 FFI 接口, 提供:
//! - 内核高半区页表 (`TTBR1_EL1`) 管理
//! - 用户空间页表 (`TTBR0_EL1`) 创建/映射
//! - 页表遍历/克隆/销毁
//!
//! 架构: ARMv8-A 4KB granule, 48-bit VA
//! - `TTBR0_EL1`: 用户空间 (`0x0000_0000_0000_0000` .. `0x0000_FFFF_FFFF_FFFF`)
//! - `TTBR1_EL1`: 内核空间 (`0xFFFF_0000_0000_0000` .. `0xFFFF_FFFF_FFFF_FFFF`)
//!
//! 页表级: L0 (512GB) → L1 (1GB) → L2 (2MB) → L3 (4KB)

// 显式导入 mm 父模块符号 (2026-09-12 方案 B: 消除 glob 导入, 满足 clippy::wildcard_imports)
// 背景: 既有 commit a7851509 删除本文件 glob allow 导致 aarch64 clippy 回归, 用户裁决改显式导入.
// 说明: `super::kpti::kpti_init` 走显式路径, 无需在此导入 (PA→VA 换算见上方
// `super::phys_to_virt`, L1-04 收敛后不再本地重复定义).
use super::{
    PAGE_NX, PAGE_SIZE, PAGE_USER, PAGE_WRITABLE, PageFlags, PageSize, PageTranslation, PhysAddr,
    VirtAddr, get_pmm, is_user_leaf, phys_to_virt,
};
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::privileged::sync::{IrqSaveFlags, disable_interrupts, restore_interrupts};

use crate::privileged::sync::OnceLock;

use super::asid_aarch64;

// ─── ARM 描述符常量 ────────────────────────────────────────

/// 描述符类型
const DESC_VALID: u64 = 1 << 0;
const DESC_TYPE_TABLE: u64 = 0b11; // 表描述符 (L0/L1/L2)
const DESC_TYPE_BLOCK: u64 = 0b01; // 块描述符 (L1/L2)
const DESC_TYPE_PAGE: u64 = 0b11; // 页描述符 (L3, 与 TABLE 位相同)

/// 内存属性索引 (与 mmu.rs 中 `MAIR_EL1` 设定对应)
const MAIR_DEVICE_NGNRNE: u64 = 0; // Device memory
const MAIR_NORMAL_WBWA: u64 = 1; // 普通可缓存内存 (内核)
const MAIR_NORMAL_NC: u64 = 2; // Normal non-cacheable
const MAIR_USER_NORMAL: u64 = 4; // 用户页的 Normal WBWA (回写缓存)

/// 访问权限位 `[7:6]` (描述符中)
const AP_EL1_RW: u64 = 0 << 6; // EL1 读写, EL0 不可访问
const AP_BOTH_RW: u64 = 1 << 6; // EL1 读写, EL0 读写
const AP_EL1_RO: u64 = 2 << 6; // EL1 只读, EL0 不可访问
const AP_BOTH_RO: u64 = 3 << 6; // EL1 只读, EL0 只读

/// 属性索引移位 (位 `[4:2]`)
const ATTR_SHIFT: u64 = 2;

/// 访问标志 (位 10)
const AF: u64 = 1 << 10;

/// XN (Execute Never) 位
const UXN: u64 = 1 << 54; // EL0 不可执行
const PXN: u64 = 1 << 53; // EL1 不可执行

// Stage 1 共享性 (位 8 内, 位 9 外) — Stage 1 不严格需要

/// 每级页表项数
const TABLE_ENTRIES: usize = 512;

/// 单次范围 TLB 失效的页数阈值: 超过该页数用一次按目标根的 ASID 广播
/// `tlbi aside1is`（整 ASID），避免大范围 unmap/mprotect 退化成逐页 `tlbi vae1is`
/// （aarch64 上每条广播 + 屏障在跨核场景代价显著）；小范围逐页 `vae1is` 不误伤
/// 其它地址的 TLB 项；未登记 ASID 的根才退回 `vmalle1is`/`vaae1is`.
const TLB_RANGE_FULL_FLUSH_THRESHOLD_PAGES: u64 = 32;

/// 用户 L0 表的**保留槽**下标 (VA `0x0000_0080_0000_0000` = 512 GiB).
///
/// 该 VA 段用户态从不使用 (实测用户面仅占 L0 索引 0/170/255), 故借它关联本进程的
/// **EL1 视图**根表物理地址 (见 [`Aarch64Vmm::build_el1_view`]).
///
/// 存法刻意与普通表项不同: 只写物理地址, **不置 `bits[1:0]`** ⇒ 硬件读到的是
/// 一枚**无效描述符**, VA 512 GiB~1 TiB 在用户态保持未映射, 行为与全零槽一致;
/// `destroy_page_table` / `count_present_user_pages` / COW 克隆的遍历均以
/// `bits[1:0] == 0b11` 过滤, 天然跳过本槽.
///
/// 以此换取的收益: EL0→EL1 入口汇编只需 `ldr x4, [x2, #8]` (x2 = 当前 `TTBR0`)
/// 即可取到本进程的 EL1 视图 —— 关联**随当前页表一起切换**, 无需全局槽,
/// 也就不存在"调度后忘记更新全局槽 ⇒ 用错视图"的陈旧值风险.
const EL1_VIEW_SLOT: usize = 1;

/// 描述符输出地址掩码 (bits `[47:12]`).
const DESC_ADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;

/// 块映射粒度: L1 1 GiB / L2 2 MiB.
const HUGE_PAGE_1G_SIZE: u64 = 1 << 30;
const HUGE_PAGE_2M_SIZE: u64 = 1 << 21;

// ─── 地址提取宏 ───────────────────────────────────────

#[inline]
fn l0_index(vaddr: u64) -> usize {
    ((vaddr >> 39) & 0x1FF) as usize
}

#[inline]
fn l1_index(vaddr: u64) -> usize {
    ((vaddr >> 30) & 0x1FF) as usize
}

#[inline]
fn l2_index(vaddr: u64) -> usize {
    ((vaddr >> 21) & 0x1FF) as usize
}

#[inline]
fn l3_index(vaddr: u64) -> usize {
    ((vaddr >> 12) & 0x1FF) as usize
}

#[inline]
fn is_kernel_addr(vaddr: u64) -> bool {
    vaddr >= 0xFFFF_0000_0000_0000
}

// ─── 页标志转换 (x86 → ARM) ──────────────────────────────

/// 将 x86 风格页标志转换为 ARM L3 页描述符 (4KB 页)
fn page_flags_to_descriptor(flags: u64, paddr: u64) -> u64 {
    let mut desc = paddr & 0x0000_FFFF_FFFF_F000; // Output address [47:12]
    desc |= DESC_TYPE_PAGE; // bits [1:0] = 0b11
    desc |= AF; // Access flag

    // Access permission
    let user = (flags & PAGE_USER) != 0;
    let writable = (flags & PAGE_WRITABLE) != 0;

    if user && writable {
        desc |= AP_BOTH_RW;
    } else if user && !writable {
        desc |= AP_BOTH_RO;
    } else if !user && writable {
        desc |= AP_EL1_RW;
    } else {
        desc |= AP_EL1_RO;
    }

    // Memory type
    if user {
        desc |= MAIR_USER_NORMAL << ATTR_SHIFT;
    } else {
        desc |= MAIR_NORMAL_WBWA << ATTR_SHIFT;
    }

    // Execute never
    let nx = (flags & PAGE_NX) != 0;
    if nx {
        desc |= UXN;
        if !user {
            desc |= PXN;
        }
    }

    desc
}

/// 将 x86 风格页标志转换为 ARM L1/L2 块描述符 (1GB/2MB 块)
fn block_flags_to_descriptor(flags: u64, paddr: u64, _level: u8, output_mask: u64) -> u64 {
    let mut desc = paddr & output_mask;
    desc |= DESC_TYPE_BLOCK;
    desc |= AF;

    let user = (flags & PAGE_USER) != 0;
    let writable = (flags & PAGE_WRITABLE) != 0;

    if user && writable {
        desc |= AP_BOTH_RW;
    } else if user && !writable {
        desc |= AP_BOTH_RO;
    } else if !user && writable {
        desc |= AP_EL1_RW;
    } else {
        desc |= AP_EL1_RO;
    }

    // Kernel blocks use MAIR index 1 (WBWA), device blocks use 0
    if user {
        desc |= MAIR_USER_NORMAL << ATTR_SHIFT;
    } else {
        desc |= MAIR_NORMAL_WBWA << ATTR_SHIFT;
    }

    let nx = (flags & PAGE_NX) != 0;
    if nx {
        desc |= UXN;
        if !user {
            desc |= PXN;
        }
    }

    desc
}

/// 创建指向下一级表的表描述符
fn table_descriptor(next_table_paddr: u64) -> u64 {
    (next_table_paddr & 0x0000_FFFF_FFFF_F000) | DESC_TYPE_TABLE
}

static VMM_LOCK: AtomicBool = AtomicBool::new(false);

#[cfg(debug_assertions)]
static VMM_LOCK_RECURSIVE: AtomicBool = AtomicBool::new(false);

/// 非阻塞获取 `VMM_LOCK`: 锁已被占用时立即返回 `None`, 绝不重试或自旋.
///
/// 与 `Aarch64Vmm::acquire_lock` 不同, 本函数只走一次 `compare_exchange`
/// 即返回. 页表只读遍历 (`count_present_user_pages`) 用它避免与并发 map/unmap
/// 争锁: 拿不到即放弃本轮, 不阻塞调用者 (OOMD 运行在 scheduler tick 中断上下文).
///
/// 成功时关中断, 并在调试构建中置 `VMM_LOCK_RECURSIVE` (与 acquire 的 debug 语义一致).
fn try_acquire_lock() -> Option<IrqSaveFlags> {
    let flags = disable_interrupts();
    if VMM_LOCK
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        // 未取得锁: 恢复进入时的中断状态, 不留副作用.
        restore_interrupts(flags);
        return None;
    }
    #[cfg(debug_assertions)]
    {
        // 成功获取时 VMM_LOCK_RECURSIVE 必为 false; 为 true 说明锁状态不一致 (死锁)
        assert!(
            !VMM_LOCK_RECURSIVE.swap(true, Ordering::Relaxed),
            "VMM_LOCK: recursive acquisition detected (deadlock)"
        );
    }
    Some(flags)
}

// ─── AArch64 Virtual Memory Manager ──────────────────────────────────

/// aarch64 虚拟内存管理器 (持有内核 L0 页表与用户页表追踪计数器).
pub struct Aarch64Vmm {
    /// Physical address of kernel L0 table (for `TTBR1_EL1`)
    kernel_l0: u64,
    /// User page table counter (KPTI 页表隔离追踪)
    next_table_id: core::sync::atomic::AtomicU64,
}

impl Default for Aarch64Vmm {
    fn default() -> Self {
        Self::new()
    }
}

impl Aarch64Vmm {
    /// 构造未初始化的 VMM 实例 (内核 L0 表地址 0, 用户页表计数器 0).
    #[must_use]
    pub fn new() -> Self {
        Self {
            kernel_l0: 0,
            next_table_id: core::sync::atomic::AtomicU64::new(0),
        }
    }

    #[inline]
    /// 获取 VMM 锁 (关中断 + CAS 自旋).
    ///
    /// 本锁是**非重入**自旋锁: 调用方不得在持锁期间进入任何会再次获取 `VMM_LOCK`
    /// 的路径. 语义与 x86_64 `VirtualMemoryManager::acquire_lock` 保持一致
    /// (两者均为关中断 + CAS 自旋, 均无"单核可重入短路").
    ///
    /// # Panics
    /// 在 `debug_assertions` 构建下, 若检测到 `VMM_LOCK` 被递归获取 (死锁), 触发 `assert!`
    /// panic, 错误信息为 "`VMM_LOCK`: recursive acquisition detected (deadlock)".
    pub fn acquire_lock() -> IrqSaveFlags {
        let flags = disable_interrupts();
        while VMM_LOCK
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        #[cfg(debug_assertions)]
        {
            // 不可恢复: VMM_LOCK 递归获取意味着死锁, 继续执行只会挂起系统
            assert!(
                !VMM_LOCK_RECURSIVE.swap(true, Ordering::Relaxed),
                "VMM_LOCK: recursive acquisition detected (deadlock)"
            );
        }
        flags
    }

    #[inline]
    /// 释放 VMM 锁并恢复中断标志; 释放后执行延迟释放收尾 (发布新代 + 定向 IPI + 机会式归还已追平帧).
    pub fn release_lock(flags: IrqSaveFlags) {
        let _ = Self::release_lock_with_epoch(flags);
    }

    #[inline]
    /// 释放 VMM 锁并返回本次释放产生的 TLB 代/目标核集合凭证 (供 COW 延迟清标复用).
    pub(crate) fn release_lock_with_epoch(
        flags: IrqSaveFlags,
    ) -> super::deferred_free::ReleaseEpoch {
        // 仍持锁时读取并清除"本临界区需远程失效"标志与累积目标位图: VMM_LOCK 是
        // 全局锁, 此刻本核是唯一写者, 故读-清不会漏掉本临界区自身的置位.
        let (shootdown_needed, targets) = super::deferred_free::clear_shootdown_state();

        // 仍持锁时整条摘走本临界区批次链 (链头置 0). 摘走必须在同一临界区内完成:
        // 先释放锁再摘会漏摘他核进入临界区后新增的帧.
        let batch = super::deferred_free::take_batch();

        #[cfg(debug_assertions)]
        {
            VMM_LOCK_RECURSIVE.store(false, Ordering::Relaxed);
        }
        VMM_LOCK.store(false, Ordering::Release);
        restore_interrupts(flags);

        // 释放锁且恢复中断之后再做收尾 (发布新代 + 定向 IPI + 机会式归还已追平帧):
        // 与 x86_64 共用同一收尾 (见 [`super::deferred_free`] 模块级锁序约束);
        // aarch64 的定向 IPI 编码为 SGI 13, 接收侧 `tlb_catch_up_local` 补上下文同步.
        super::deferred_free::release_tail(shootdown_needed, targets, batch)
    }

    // ─── 初始化 ──────────────────────────────────────────────

    /// 初始化内核高半区页表 (`TTBR1_EL1`).
    /// 不重建 mmu.rs 已建立的内核高半区根与直射别名.
    ///
    /// # Panics
    /// 固件报告的 RAM 上界超过 2 GiB 且直射区扩展失败 (超出架构上限、页表
    /// 容量不足或 32-bit PA) 时停机: 继续运行会在高页首访时 translation fault.
    pub fn init(&self) {
        // A-2b 后 BSP 的 TTBR0 已是空根；内核代码/数据/MMIO 一律经 TTBR1
        // 高别名访问，不能再把 TTBR0 当内核锚点.

        // 直射区运行时扩展: 引导页表只覆盖 [0, 2 GiB), 固件报告更多 RAM 时
        // 必须先补 L1 block, 否则 PMM 分配到 2 GiB 以上页会立即 #PF.
        let limit = super::direct_map_limit();
        if limit > super::DIRECT_MAP_LIMIT {
            let extended = crate::privileged::arch::mmu::extend_direct_map(limit)
                .expect("[MM] aarch64 direct map extension failed (fail-closed)");
            crate::klog_boot_info!(
                "[MM] aarch64 direct map extended: {} MB",
                extended / (1024 * 1024)
            );
        }

        // 读取当前 TTBR1_EL1 (mmu.rs 建立的独立内核高半区根 `L0_TABLE`).
        // TTBR0 现在是空根 `L0_IDMAP`，不能再把它当 `kernel_l0` —— 内核
        // map_page/protect_page/build_el1_view 都必须以高半区根为锚.
        // TM-2 起剥离 ASID tag，`kernel_l0` 始终保存裸页表物理地址.
        let current_ttbr1_raw: u64;
        // SAFETY: mrs ttbr1_el1 是系统寄存器读取指令，无副作用；
        // 声明 options(nomem, preserves_flags) 防止编译器重排。
        unsafe {
            core::arch::asm!("mrs {}, ttbr1_el1", out(reg) current_ttbr1_raw);
        }
        let current_ttbr1 = asid_aarch64::strip_ttbr_address(current_ttbr1_raw);

        // 存储内核高半区 L0 地址 (TTBR1 root, 用于高半区映射与 EL1 视图)
        let kernel_l0_ptr = (&raw const self.kernel_l0).cast_mut();
        // SAFETY: kernel_l0_ptr 指向 self.kernel_l0 (类型对齐的 u64)；
        // write_volatile 防止编译器优化掉对页表硬件的写。
        unsafe {
            ptr::write_volatile(kernel_l0_ptr, current_ttbr1);
        }

        // 初始化 KPTI: 创建 trampoline TTBR1 页表.
        // 在用户态运行时, TTBR1_EL1 指向最小化页表 (仅含异常入口),
        // 减少内核地址空间泄露面. 异常入口时切换回完整内核页表.
        // SAFETY: current_ttbr1 是 mmu::init 写入 TTBR1_EL1 的有效页表物理地址;
        // KPTI 全局状态在 boot 阶段被独占写入; PMM 已初始化.
        unsafe {
            super::kpti::kpti_init(current_ttbr1);
        }
    }

    // ─── Allocate a Page Table ───────────────────────────────────────

    fn alloc_table() -> Option<u64> {
        let paddr = get_pmm().alloc_page()?;
        // Zero the table
        // SAFETY: `paddr` 来自 `get_pmm().alloc_page()` 的整页帧; `phys_to_virt` 的 HHDM 恒等映射给出可写内核别名, 清零 PAGE_SIZE 字节不越界; 该页尚未挂入任何页表, 无别名读者.
        unsafe {
            ptr::write_bytes(
                phys_to_virt(paddr.as_u64()) as *mut u8,
                0,
                crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            );
        }
        Some(paddr.as_u64())
    }

    /// 归还一个页表页 —— **立即归还变体** (调用方**不持** `VMM_LOCK`).
    ///
    /// 仅限"该页从未被任何核的页表遍历可达"的路径 (分配失败清理): 页刚由
    /// [`Self::alloc_table`] 分配, 尚未安装进任何 `TTBR` / 未挂入任何父表项, 故任何
    /// 远程核都不可能缓存其翻译 —— 立即 `free_page` 无 UAF 风险.
    ///
    /// 曾被其他核可达的页表页 (unmap / destroy) **必须**走 [`Self::free_table_locked`].
    fn free_table(paddr: u64) {
        if paddr != 0 {
            get_pmm().free_page(PhysAddr(paddr));
        }
    }

    /// 归还一个页表页 —— **延迟归还变体, 要求调用方已持 `VMM_LOCK`**.
    ///
    /// 用于"页表页曾被其他核的页表遍历可达"的路径 (unmap 递归回收 / destroy 整表):
    /// 与数据帧同理, 立即归还的页被重分配后, 仍持有陈旧 TLB 的远程核可能经旧翻译
    /// 访问他人物理页 (UAF). 故与帧归还统一走延迟释放, 等全部在线核 TLB 代追平后
    /// 才真正归还 PMM.
    ///
    /// 表帧与数据帧同属需计数帧 (经 [`Self::alloc_table`] → `alloc_page` 计数 1),
    /// 故走 [`super::release_table_frame_locked`] 的 `frame_dec` 单一归零门: 只有恰好
    /// 把计数减到 0 的那一次才入链, fail-closed 地保证「同一表帧只入链一次」.
    ///
    /// 锁序: 与数据帧归还一致, 须在持 `VMM_LOCK` 期间调用 (批次链单写者前提).
    fn free_table_locked(paddr: u64) {
        if paddr != 0 {
            super::release_table_frame_locked(PhysAddr(paddr));
        }
    }

    // ─── Kernel Page Map ─────────────────────────────────────────────

    /// 在内核高半区 L0 表映射单个 4KB 页 (低半区地址 virt >> 48 == 0 直接返回).
    pub fn map_page(&self, virt: VirtAddr, phys: PhysAddr, flags: PageFlags) {
        if virt.as_u64() >> 48 == 0 {
            return;
        }
        Self::map_page_in_table(self.kernel_l0, virt, phys, flags);
    }

    /// 在内核高半区映射页, 按 `size_type` 分派 4KB 页映射或 2MB 块映射.
    ///
    /// # Errors
    /// 页表条目写入所需的中间表不可用或目标地址未满足 `size_type` 对齐要求时
    /// 返回 `Err`。
    pub fn map_huge_page(
        &self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageFlags,
        size_type: PageSize,
    ) -> Result<(), &'static str> {
        if virt.as_u64() >> 48 == 0 {
            return Ok(());
        }
        match size_type {
            PageSize::Size4K => {
                self.map_page(virt, phys, flags);
                Ok(())
            }
            PageSize::Size2M => {
                let guard = Self::acquire_lock();

                let vaddr = virt.as_u64();
                let paddr = phys.as_u64();
                let raw_flags = flags.bits();

                let l0 = phys_to_virt(self.kernel_l0) as *mut u64;
                let l0_idx = l0_index(vaddr);
                let l1 = match Self::ensure_next_level(l0, l0_idx) {
                    Ok(t) => t,
                    Err(e) => {
                        Self::release_lock(guard);
                        return Err(e);
                    }
                };
                let l1_idx = l1_index(vaddr);
                let l2 = match Self::ensure_next_level(l1, l1_idx) {
                    Ok(t) => t,
                    Err(e) => {
                        Self::release_lock(guard);
                        return Err(e);
                    }
                };
                let l2_idx = l2_index(vaddr);

                let desc = block_flags_to_descriptor(raw_flags, paddr, 2, 0x0000_FFFF_FFE0_0000);
                // SAFETY: l2 是 ensure_next_level 返回的 L2 页表物理基地址
                // (转换后虚拟地址)；l2_idx < 512 落在表项数内；write_volatile
                // 写硬件页表，禁用编译器优化。
                unsafe {
                    ptr::write_volatile(l2.add(l2_idx), desc);
                }

                Self::release_lock(guard);
                Ok(())
            }
            PageSize::Size1G => {
                let guard = Self::acquire_lock();

                let vaddr = virt.as_u64();
                let paddr = phys.as_u64();
                let raw_flags = flags.bits();

                let l0 = phys_to_virt(self.kernel_l0) as *mut u64;
                let l0_idx = l0_index(vaddr);
                let l1 = match Self::ensure_next_level(l0, l0_idx) {
                    Ok(t) => t,
                    Err(e) => {
                        Self::release_lock(guard);
                        return Err(e);
                    }
                };
                let l1_idx = l1_index(vaddr);

                let desc = block_flags_to_descriptor(raw_flags, paddr, 1, 0x0000_FFFF_C000_0000);
                // SAFETY: l1 是 ensure_next_level 返回的 L1 页表基地址；
                // l1_idx < 512；write_volatile 写硬件页表。
                unsafe {
                    ptr::write_volatile(l1.add(l1_idx), desc);
                }

                Self::release_lock(guard);
                Ok(())
            }
        }
    }

    /// 卸载单个虚拟页映射 (aarch64 上为空操作, 与 x86_64 接口对齐).
    pub fn unmap_page(_virt: VirtAddr) {}

    /// 修改虚拟页的保护属性 (mprotect 核心实现)
    ///
    /// 遍历 aarch64 页表, 找到目标页/块描述符, 保留物理地址,
    /// 仅修改 AP (访问权限) 和 UXN/PXN (执行权限) 位, 然后 TLB invalidate.
    pub fn protect_page(&self, virt: VirtAddr, new_flags: PageFlags) {
        let guard = Self::acquire_lock();

        let vaddr = virt.as_u64();
        let raw_flags = new_flags.bits();

        // SAFETY: KERNEL_L0 是内核 L0 页表物理地址, phys_to_virt 转换为内核 VA.
        let l0 = phys_to_virt(self.kernel_l0) as *mut u64;
        let l0_idx = l0_index(vaddr);

        let l1 = Self::get_next_level(l0, l0_idx);
        if l1.is_null() {
            Self::release_lock(guard);
            return;
        }
        let l1_idx = l1_index(vaddr);

        // 检查 L1 块映射 (1GB)
        // SAFETY: l1 是已验证的 L1 页表基地址; l1_idx < 512.
        unsafe {
            let l1_entry = ptr::read_volatile(l1.add(l1_idx));
            if (l1_entry & 0b11) == DESC_TYPE_BLOCK {
                // L1 块映射 (1GB): 修改权限位
                let paddr = l1_entry & 0x0000_FFFF_FFFF_F000;
                let new_desc =
                    block_flags_to_descriptor(raw_flags, paddr, 1, 0x0000_FFFF_FFFF_F000);
                ptr::write_volatile(l1.add(l1_idx), new_desc);
                Self::flush_tlb_page_locked(self.kernel_l0, vaddr);
                Self::release_lock(guard);
                return;
            }
        }

        let l2 = Self::get_next_level(l1, l1_idx);
        if l2.is_null() {
            Self::release_lock(guard);
            return;
        }
        let l2_idx = l2_index(vaddr);

        // 检查 L2 块映射 (2MB)
        // SAFETY: l2 是已验证的 L2 页表基地址; l2_idx < 512.
        unsafe {
            let l2_entry = ptr::read_volatile(l2.add(l2_idx));
            if (l2_entry & 0b11) == DESC_TYPE_BLOCK {
                // L2 块映射 (2MB): 修改权限位
                let paddr = l2_entry & 0x0000_FFFF_FFFF_F000;
                let new_desc =
                    block_flags_to_descriptor(raw_flags, paddr, 2, 0x0000_FFFF_FFFF_F000);
                ptr::write_volatile(l2.add(l2_idx), new_desc);
                Self::flush_tlb_page_locked(self.kernel_l0, vaddr);
                Self::release_lock(guard);
                return;
            }
        }

        let l3 = Self::get_next_level(l2, l2_idx);
        if l3.is_null() {
            Self::release_lock(guard);
            return;
        }
        let l3_idx = l3_index(vaddr);

        // L3 页描述符 (4KB): 修改权限位
        // SAFETY: l3 是已验证的 L3 页表基地址; l3_idx < 512.
        unsafe {
            let l3_entry = ptr::read_volatile(l3.add(l3_idx));
            if l3_entry == 0 {
                // 页未映射, 无需修改
                Self::release_lock(guard);
                return;
            }
            let paddr = l3_entry & 0x0000_FFFF_FFFF_F000;
            let new_desc = page_flags_to_descriptor(raw_flags, paddr);
            ptr::write_volatile(l3.add(l3_idx), new_desc);
        }
        Self::flush_tlb_page_locked(self.kernel_l0, vaddr);

        Self::release_lock(guard);
    }

    /// 修改**指定页表**中虚拟页的保护属性 (mprotect 显式变体)
    ///
    /// 与 [`Self::protect_page`] 的唯一区别是目标页表根由调用方显式给出
    /// (`root_paddr`), 而非固定为内核表 `self.kernel_l0`. 用户地址空间的
    /// `mprotect` 必须走此变体: 用户数据页建在**进程用户页表**上,
    /// 改内核表不会影响用户页权限.
    ///
    /// 遍历 aarch64 页表, 找到目标页/块描述符, 保留物理地址,
    /// 仅修改 AP (访问权限) 和 UXN/PXN (执行权限) 位, 然后 TLB invalidate.
    pub fn protect_page_in_table(root_paddr: u64, virt: VirtAddr, new_flags: PageFlags) {
        if root_paddr == 0 {
            return;
        }
        let guard = Self::acquire_lock();
        let page = virt.as_u64() & !(PAGE_SIZE - 1);
        if Self::protect_page_in_table_locked(root_paddr, page, new_flags.bits()) {
            Self::flush_tlb_range_locked(root_paddr, page, page.saturating_add(PAGE_SIZE));
        }
        Self::release_lock(guard);
    }

    /// 批量修改指定页表中 `[start, end)` 范围的页面保护属性.
    ///
    /// 整个区间只取一次 `VMM_LOCK` 并按 2 MiB 分片做范围 TLB 失效: 小范围按目标
    /// 根的 ASID 逐页 `tlbi vae1is`（未登记根退回 `tlbi vaae1is`）且只做首尾一组
    /// 屏障；大范围按目标 ASID 单条 `tlbi aside1is`（未登记根退回 `vmalle1is`）,
    /// 避免大 VMA `mprotect` 退化成逐页加锁 + 逐页广播失效且不误刷无关 mm.
    pub fn protect_range_in_table(
        root_paddr: u64,
        start: VirtAddr,
        end: VirtAddr,
        new_flags: PageFlags,
    ) {
        if root_paddr == 0 || end.as_u64() <= start.as_u64() {
            return;
        }
        let range_start = start.as_u64() & !(PAGE_SIZE - 1);
        let range_end = end.as_u64().saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if range_end <= range_start {
            return;
        }
        let guard = Self::acquire_lock();
        let raw_flags = new_flags.bits();
        let chunk_bytes = (TABLE_ENTRIES as u64) * PAGE_SIZE;
        let mut range_va = range_start;
        while range_va < range_end {
            let boundary = (range_va & !(chunk_bytes - 1)).saturating_add(chunk_bytes);
            let chunk_end = range_end.min(boundary);
            let mut touched = false;
            let mut va = range_va;
            while va < chunk_end {
                touched |= Self::protect_page_in_table_locked(root_paddr, va, raw_flags);
                va = va.saturating_add(PAGE_SIZE);
            }
            if touched {
                Self::flush_tlb_range_locked(root_paddr, range_va, chunk_end);
            }
            range_va = chunk_end;
        }
        Self::release_lock(guard);
    }

    /// 在已持 `VMM_LOCK` 的临界区内改单页权限, 不执行 TLB 失效.
    ///
    /// 返回是否实际修改了某个有效描述符 (未映射路径返回 false).
    fn protect_page_in_table_locked(root_paddr: u64, vaddr: u64, raw_flags: u64) -> bool {
        // SAFETY: root_paddr 是调用方指定的 L0 页表物理地址, phys_to_virt 转换为内核 VA.
        let l0 = phys_to_virt(root_paddr) as *mut u64;
        let l0_idx = l0_index(vaddr);

        let l1 = Self::get_next_level(l0, l0_idx);
        if l1.is_null() {
            return false;
        }
        let l1_idx = l1_index(vaddr);

        // 检查 L1 块映射 (1GB)
        // SAFETY: l1 是已验证的 L1 页表基地址; l1_idx < 512.
        unsafe {
            let l1_entry = ptr::read_volatile(l1.add(l1_idx));
            if (l1_entry & 0b11) == DESC_TYPE_BLOCK {
                let paddr = l1_entry & 0x0000_FFFF_FFFF_F000;
                let new_desc =
                    block_flags_to_descriptor(raw_flags, paddr, 1, 0x0000_FFFF_FFFF_F000);
                ptr::write_volatile(l1.add(l1_idx), new_desc);
                return true;
            }
        }

        let l2 = Self::get_next_level(l1, l1_idx);
        if l2.is_null() {
            return false;
        }
        let l2_idx = l2_index(vaddr);

        // 检查 L2 块映射 (2MB)
        // SAFETY: l2 是已验证的 L2 页表基地址; l2_idx < 512.
        unsafe {
            let l2_entry = ptr::read_volatile(l2.add(l2_idx));
            if (l2_entry & 0b11) == DESC_TYPE_BLOCK {
                let paddr = l2_entry & 0x0000_FFFF_FFFF_F000;
                let new_desc =
                    block_flags_to_descriptor(raw_flags, paddr, 2, 0x0000_FFFF_FFFF_F000);
                ptr::write_volatile(l2.add(l2_idx), new_desc);
                return true;
            }
        }

        let l3 = Self::get_next_level(l2, l2_idx);
        if l3.is_null() {
            return false;
        }
        let l3_idx = l3_index(vaddr);

        // L3 页描述符 (4KB): 修改权限位
        // SAFETY: l3 是已验证的 L3 页表基地址; l3_idx < 512.
        unsafe {
            let l3_entry = ptr::read_volatile(l3.add(l3_idx));
            if l3_entry == 0 {
                // 页未映射, 无需修改
                return false;
            }
            let paddr = l3_entry & 0x0000_FFFF_FFFF_F000;
            let new_desc = page_flags_to_descriptor(raw_flags, paddr);
            ptr::write_volatile(l3.add(l3_idx), new_desc);
        }
        true
    }

    /// 拆分 2MB 块映射 (aarch64 上为空操作: 可并存 4KB 页, 仅为与 x86_64 接口对齐).
    pub fn split_2mb_page(_virt: u64) {
        // 在 aarch64 上, L2 块 (2MB) 是块映射的默认.
        // 无需拆分 — 可直接分配 L3 表并使用 4KB 页.
        // 此函数仅为与 x86 兼容而保留.
    }

    // ─── 页表遍历 / 映射 ───────────────────────────────────────

    /// 从 `root_paddr` 遍历页表, 按需创建中间级, 设置最终页描述符 —— **自持 `VMM_LOCK` 变体**
    ///
    /// 语义与锁序约束见 `Self::map_page_in_table_locked`; 本入口只负责加/解锁,
    /// 供不持 `VMM_LOCK` 的路径使用。已持锁的路径必须直接用
    /// `Self::map_page_in_table_locked`, 否则构成递归加锁 (`VMM_LOCK` 非重入)。
    pub fn map_page_in_table(root_paddr: u64, virt: VirtAddr, phys: PhysAddr, flags: PageFlags) {
        let guard = Self::acquire_lock();
        Self::map_page_in_table_locked(root_paddr, virt, phys, flags);
        Self::release_lock(guard);
    }

    /// 从 `root_paddr` 遍历页表, 按需创建中间级, 设置最终页描述符 ——
    /// **要求调用方已持 `VMM_LOCK`**
    pub(crate) fn map_page_in_table_locked(
        root_paddr: u64,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageFlags,
    ) {
        let vaddr = virt.as_u64();
        let paddr = phys.as_u64();
        let raw_flags = flags.bits();

        let l0 = phys_to_virt(root_paddr) as *mut u64;
        let l0_idx = l0_index(vaddr);

        let Ok(l1) = Self::ensure_next_level(l0, l0_idx) else {
            return;
        };
        // KPTI 方案 S3: 该 L0 槽位可能是本轮才新建 (用户栈 L0[255] / PIE L0[170] 均在
        // `create_user_page_table` 之后映射), 须同步进本进程 EL1 视图.
        Self::mirror_l0_slot_to_el1_view(l0, l0_idx);
        let l1_idx = l1_index(vaddr);

        let Ok(l2) = Self::ensure_next_level(l1, l1_idx) else {
            return;
        };
        let l2_idx = l2_index(vaddr);

        let Ok(l3) = Self::ensure_next_level(l2, l2_idx) else {
            return;
        };
        let l3_idx = l3_index(vaddr);

        let desc = page_flags_to_descriptor(raw_flags, paddr);
        // SAFETY: l3 是 ensure_next_level 返回的 L3 页表基地址；
        // l3_idx < 512；write_volatile 写硬件页表。
        let replaced = unsafe {
            // 先读旧项: 判定本次是"替换既有翻译"还是"纯新建" (合法描述符 bit[1:0] != 0).
            let old = ptr::read_volatile(l3.add(l3_idx));
            ptr::write_volatile(l3.add(l3_idx), desc);
            old & 0b11 != 0
        };

        // 按 root_paddr 的 ASID 定向失效（未登记的内核/trampoline 根退回全 ASID）.
        Self::flush_tlb_page_locked(root_paddr, vaddr);

        // 仅"替换/覆盖既有翻译"登记远程失效: 纯新建映射的 VA 此前无翻译, 远程核不可能
        // 缓存条目 (若一律登记, 每次新建映射都会广播一轮 IPI —— 过度失效). aarch64 的
        // `tlbi vaae1is` 虽已硬件广播覆盖映射变更本身, 但同一临界区内若有帧进入延迟
        // 释放链 (如 COW 换叶), 仍须发布代并让对端 `dsb` 追平后才能安全回收该帧.
        if replaced
            && crate::privileged::smp::is_enabled()
            && crate::privileged::smp::get_cpu_count() > 1
        {
            super::deferred_free::mark_remote_shootdown_for_root(root_paddr);
        }
    }

    /// Ensure the next-level page table exists at `table[idx]`.
    /// Returns a pointer to the next-level table.
    fn ensure_next_level(table: *mut u64, idx: usize) -> Result<*mut u64, &'static str> {
        // SAFETY: `table` 是 `alloc_table`/`get_next_level` 返回的页表页基址 (经 `phys_to_virt` 的 HHDM 映射); `idx` 由 `l0_index`..`l3_index` 从 vaddr 取出, 恒 `< TABLE_ENTRIES` (512), `add`/`read_volatile`/`write_volatile` 均落在该页内.
        unsafe {
            let entry = ptr::read_volatile(table.add(idx));
            if entry & 0b11 == 0b11 {
                let paddr = entry & 0x0000_FFFF_FFFF_F000;
                Ok(phys_to_virt(paddr) as *mut u64)
            } else {
                let new_paddr =
                    Self::alloc_table().ok_or("[VMM] Out of physical memory for page table")?;

                let desc = table_descriptor(new_paddr);
                ptr::write_volatile(table.add(idx), desc);
                core::arch::asm!("dsb ishst");

                Ok(phys_to_virt(new_paddr) as *mut u64)
            }
        }
    }

    /// 在指定根页表中卸载单个虚拟页映射 (根地址为 0 时直接返回).
    ///
    /// 与 x86_64 同名接口保持 `&self` 方法形态，调用方统一经 `get_vmm()` 使用.
    pub fn unmap_page_in_table(&self, root_paddr: u64, virt: VirtAddr) {
        debug_assert_ne!(self.kernel_l0, 0, "unmap_page_in_table: VMM 未初始化");
        let page = virt.as_u64() & !(PAGE_SIZE - 1);
        Self::unmap_range_in_table(
            root_paddr,
            VirtAddr(page),
            VirtAddr(page.saturating_add(PAGE_SIZE)),
        );
    }

    /// 在指定根页表中批量卸载 `[start, end)` 范围内的映射.
    ///
    /// 整个区间只取一次 `VMM_LOCK`, 按 2 MiB 页表分片处理: 每片先在锁内清页表项
    /// 并暂存待释放帧, 完成该片的范围 TLB 失效后才把帧送入延迟释放链, 最后整段
    /// 只登记一次远程 shootdown. 这样 3 MiB 映射的 768 页拆除不再产生 768 次
    /// 锁/广播 TLBI/远程 IPI, 而是每片一次范围失效 (小范围按目标 ASID `vae1is`,
    /// 大范围按目标 ASID `aside1is`; 未登记根退回 `vaae1is`/`vmalle1is`).
    pub fn unmap_range_in_table(root_paddr: u64, start: VirtAddr, end: VirtAddr) {
        if root_paddr == 0 || end.as_u64() <= start.as_u64() {
            return;
        }
        let range_start = start.as_u64() & !(PAGE_SIZE - 1);
        let range_end = end.as_u64().saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if range_end <= range_start {
            return;
        }

        let guard = Self::acquire_lock();
        let chunk_bytes = (TABLE_ENTRIES as u64) * PAGE_SIZE;
        let mut range_va = range_start;
        let mut touched_any = false;
        while range_va < range_end {
            let boundary = (range_va & !(chunk_bytes - 1)).saturating_add(chunk_bytes);
            let chunk_end = range_end.min(boundary);
            let mut batch = super::RangeReleaseBatch::new();
            let mut chunk_touched = false;
            let mut va = range_va;
            while va < chunk_end {
                chunk_touched |= Self::unmap_page_in_table_locked(root_paddr, va, &mut batch);
                va = va.saturating_add(PAGE_SIZE);
            }
            if chunk_touched {
                Self::flush_tlb_range_locked(root_paddr, range_va, chunk_end);
                batch.release_after_flush();
                touched_any = true;
            }
            range_va = chunk_end;
        }

        if touched_any
            && crate::privileged::smp::is_enabled()
            && crate::privileged::smp::get_cpu_count() > 1
        {
            super::deferred_free::mark_remote_shootdown_for_root(root_paddr);
        }
        Self::release_lock(guard);
    }

    /// 对 `root_paddr` 的单页执行 TLB 失效 (调用方已持 `VMM_LOCK` 或处于单页路径).
    ///
    /// 已登记的用户根使用目标 ASID 的 `tlbi vae1is`（不误刷其它进程 mm）；
    /// 未登记的内核/trampoline/临时根退回 All-ASID `tlbi vaae1is`.
    fn flush_tlb_page_locked(root_paddr: u64, vaddr: u64) {
        if let Some(asid) = asid_aarch64::asid_for_root(root_paddr) {
            asid_aarch64::flush_page_asid(asid, vaddr);
            return;
        }
        // SAFETY: 标准 TLB 页失效序列；ARM 要求 tlbi vaae1is 操作数为 VA 右移 12 位.
        unsafe {
            core::arch::asm!(
                "dsb ishst",
                "tlbi vaae1is, {}",
                "dsb ish",
                "isb",
                in(reg) vaddr >> 12,
            );
        }
    }

    /// 对 `root_paddr` 的 `[start, end)` 执行范围 TLB 失效 (调用方已持 `VMM_LOCK`).
    ///
    /// 页数不超过阈值时：已登记用户根逐页 `tlbi vae1is`（目标 ASID），未登记根
    /// 逐页 `tlbi vaae1is`（All-ASID）；两者都只做一次 `dsb ishst` 前置与一次
    /// `dsb ish; isb` 收尾. 超过阈值时：已登记用户根单条 `tlbi aside1is`
    /// （只刷目标 ASID 的全地址），未登记根退回 `tlbi vmalle1is`.
    fn flush_tlb_range_locked(root_paddr: u64, start: u64, end: u64) {
        let start = start & !(PAGE_SIZE - 1);
        let end = end.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if end <= start {
            return;
        }
        let asid = asid_aarch64::asid_for_root(root_paddr);
        let pages = (end - start) / PAGE_SIZE;
        if pages > TLB_RANGE_FULL_FLUSH_THRESHOLD_PAGES {
            if let Some(asid) = asid {
                asid_aarch64::flush_asid(asid);
            } else {
                // SAFETY: 未登记根（内核/临时表）沿用全量广播，覆盖其全部翻译.
                unsafe {
                    core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb");
                }
            }
            return;
        }
        if let Some(asid) = asid {
            let asid_bits = (u64::from(asid) & 0xFF) << asid_aarch64::ASID_SHIFT;
            // SAFETY: 标准 ASID 范围 TLB 失效序列；操作数 = ASID[63:48] | VA[43:0].
            // 前置 dsb ishst 与循环外的 dsb ish/isb 只各做一次.
            unsafe {
                core::arch::asm!("dsb ishst");
                let mut va = start;
                while va < end {
                    core::arch::asm!("tlbi vae1is, {}", in(reg) asid_bits | (va >> 12));
                    va += PAGE_SIZE;
                }
                core::arch::asm!("dsb ish", "isb");
            }
            return;
        }
        // SAFETY: 未登记根（内核/临时表）沿用原 All-ASID 逐页范围失效序列.
        unsafe {
            core::arch::asm!("dsb ishst");
            let mut va = start;
            while va < end {
                core::arch::asm!("tlbi vaae1is, {}", in(reg) va >> 12);
                va += PAGE_SIZE;
            }
            core::arch::asm!("dsb ish", "isb");
        }
    }

    /// 在已持 `VMM_LOCK` 的临界区内卸载单页, 不执行 TLB 失效也不立即归还帧.
    ///
    /// 返回是否走到了 L3 页表并完成叶子处理 (与旧单页函数的失效登记判据一致).
    /// 用户 leaf 帧与变空后摘下的页表帧只暂存到 `batch`, 由调用方在本批范围
    /// TLB 失效之后统一结算 —— 不能在失效前写帧前 16 字节的延迟链节点.
    fn unmap_page_in_table_locked(
        root_paddr: u64,
        vaddr: u64,
        batch: &mut super::RangeReleaseBatch,
    ) -> bool {
        // SAFETY: phys_to_virt(root_paddr) gives kernel VA for page table walk.
        let l0 = phys_to_virt(root_paddr) as *mut u64;
        let l0_idx = l0_index(vaddr);

        let l1 = Self::get_next_level(l0, l0_idx);
        if l1.is_null() {
            return false;
        }
        let l1_idx = l1_index(vaddr);

        let l2 = Self::get_next_level(l1, l1_idx);
        if l2.is_null() {
            return false;
        }
        let l2_idx = l2_index(vaddr);

        let l3 = Self::get_next_level(l2, l2_idx);
        if l3.is_null() {
            return false;
        }
        let l3_idx = l3_index(vaddr);

        // 清除 L3 页描述符, 保留旧值以判定是否为用户 leaf (帧持有计数面)
        // SAFETY: l3 是已验证的 L3 页表基地址；l3_idx < 512。
        let old_entry = unsafe {
            let entry = ptr::read_volatile(l3.add(l3_idx));
            ptr::write_volatile(l3.add(l3_idx), 0);
            entry
        };

        // §8.1 规则 3: 拆除用户 leaf 即注销该映射持有的一份帧引用, 归零才释放.
        // **必须过滤用户 leaf**: KPTI supervisor 页与内核页表共享同一物理帧, 参与计数
        // 会误释放; 设备/MMIO 映射的 pfn 越界, frame_dec 侧 fail-closed 拒绝.
        // 真正注销与入延迟链推迟到本批范围 TLB 失效之后 (`release_after_flush`).
        if is_user_leaf(old_entry) {
            batch.push_data(old_entry & 0x0000_FFFF_FFFF_F000);
        }

        // 摘除空的中间页表页, 避免 unmap 间内存泄漏 (destroy_page_table 仅在
        // 进程销毁时执行). 页表帧同样先暂存, 待本批 TLB 失效后再归还.
        if Self::is_table_empty(l3) {
            // SAFETY: 读取/清除 L2 中指向 L3 的表项；l2_idx < 512。
            let l3_paddr = unsafe {
                let l2_entry = ptr::read_volatile(l2.add(l2_idx));
                ptr::write_volatile(l2.add(l2_idx), 0);
                l2_entry & 0x0000_FFFF_FFFF_F000
            };
            // SAFETY: dsb ishst 是数据同步屏障，确保前面的页表写完成。
            unsafe {
                core::arch::asm!("dsb ishst");
            }
            batch.push_table(l3_paddr);

            // Check L2 recursively
            if Self::is_table_empty(l2) {
                // SAFETY: 读取/清除 L1 中指向 L2 的表项；l1_idx < 512。
                let l2_paddr = unsafe {
                    let l1_entry = ptr::read_volatile(l1.add(l1_idx));
                    ptr::write_volatile(l1.add(l1_idx), 0);
                    l1_entry & 0x0000_FFFF_FFFF_F000
                };
                // SAFETY: dsb ishst 使上方对 L1 槽位的清零在 inner-shareable 域内先于
                // 后续观测完成, 其它核的 walker 不会再取到指向 L2 的旧表项.
                unsafe {
                    core::arch::asm!("dsb ishst");
                }
                batch.push_table(l2_paddr);

                // Check L1 recursively
                if Self::is_table_empty(l1) {
                    // SAFETY: 读取/清除 L0 中指向 L1 的表项；l0_idx < 512。
                    let l1_paddr = unsafe {
                        let l0_entry = ptr::read_volatile(l0.add(l0_idx));
                        ptr::write_volatile(l0.add(l0_idx), 0);
                        l0_entry & 0x0000_FFFF_FFFF_F000
                    };
                    // SAFETY: dsb ishst 保证 L0 槽位清零先于后续归还可见.
                    unsafe {
                        core::arch::asm!("dsb ishst");
                    }
                    // KPTI 方案 S3: 清空必须同步到 EL1 视图 —— 否则视图残留指向即将
                    // 归还的 L1 页的陈旧表项 (UAF).
                    Self::mirror_l0_slot_to_el1_view(l0, l0_idx);
                    batch.push_table(l1_paddr);
                }
            }
        }

        true
    }

    /// 当一个页表页的全部 512 项均为 0 时返回 true.
    fn is_table_empty(table: *mut u64) -> bool {
        // SAFETY: `table` 是页表页基址 (HHDM 映射); 遍历 `0..TABLE_ENTRIES` 恰好覆盖整页 512 项, 不越界; 本函数只在 `unmap_page_in_table` 持 `VMM_LOCK` 的临界区内调用.
        unsafe {
            for i in 0..TABLE_ENTRIES {
                if ptr::read_volatile(table.add(i)) != 0 {
                    return false;
                }
            }
        }
        true
    }

    /// 遍历表项到下一级 (只读, 不分配).
    /// 若该表项不是合法的表描述符则返回 null.
    fn get_next_level(table: *mut u64, idx: usize) -> *mut u64 {
        // SAFETY: `table` 是页表页基址 (HHDM 映射); `idx` 由 `l0_index`..`l3_index` 取出, 恒 `< TABLE_ENTRIES` (512), 该次 `read_volatile` 落在页内且不解引用表项内容.
        unsafe {
            let entry = ptr::read_volatile(table.add(idx));
            if entry & 0b11 == 0b11 {
                let paddr = entry & 0x0000_FFFF_FFFF_F000;
                phys_to_virt(paddr) as *mut u64
            } else {
                core::ptr::null_mut()
            }
        }
    }

    // ─── 用户页表操作 ──────────────────────────────────

    /// 为用户空间 (`TTBR0_EL1`) 分配并返回一张干净的 L0 页表物理地址; 分配失败返回 None.
    pub fn create_user_page_table(&self) -> Option<u64> {
        // 为用户空间 (TTBR0_EL1) 分配一张干净的 L0 表
        let user_l0 = Self::alloc_table()?;

        // 为用户空间项分配新的 L1 表.
        // 不与内核共享 L1_IDMAP/L2_DEVICE — 这些表对 MMIO 区使用
        // Device 内存属性, 不适合用户代码执行. 共享它们也会导致
        // 用户页表修改 (例如把 2MB BLOCK 替换为 TABLE 描述符) 破坏
        // 内核恒等映射.
        let Some(user_l1) = Self::alloc_table() else {
            Self::free_table(user_l0);
            return None;
        };

        // KPTI 方案 S3: 用户低区 L2 必须 **eager** 建立.
        // EL1 视图的 `L1_el1[0]` 直接指向本页 (与用户视图 `L1_u[0]` 同页共享 ⇒
        // 零同步); 若留待 `map_page_in_table` 惰性创建, EL1 视图将长期持有
        // stale 项 (指向 0), 内核态解引用用户裸指针即翻译失败.
        let Some(user_l2) = Self::alloc_table() else {
            Self::free_table(user_l1);
            Self::free_table(user_l0);
            return None;
        };

        let kernel_l0 = phys_to_virt(self.kernel_l0) as *const u64;
        let user_l0_ptr = phys_to_virt(user_l0) as *mut u64;
        let user_l1_desc = table_descriptor(user_l1);

        // SAFETY: `user_l0_ptr`/`user_l1`/`user_l2` 是 `alloc_table` 刚分配并清零的页表页 (HHDM 映射); `kernel_l0` 来自 `self.kernel_l0` 的有效内核根表; 槽位 0 与 index 256..512 均在页内, 只做 `write/read_volatile`.
        unsafe {
            // L0[0] → 新的用户 L1 表 (干净, 不共享)
            ptr::write_volatile(user_l0_ptr.add(0), user_l1_desc);
            // L1_u[0] → 新的用户 L2 表 (用户低区 0-1 GiB 的低 8 MiB 段)
            ptr::write_volatile(
                (phys_to_virt(user_l1) as *mut u64).add(0),
                table_descriptor(user_l2),
            );

            // 从内核 L0 复制 TTBR1 项 (索引 256..511).
            // 它们覆盖高半区内核地址空间
            // (0xFFFF_0000_0000_0000 .. 0xFFFF_FFFF_FFFF_FFFF).
            // 切换 TTBR0_EL1 到用户页表后, 内核代码必须仍可通过
            // TTBR1_EL1 访问 — TTBR1 项保证内核自身页表仍可用于
            // 异常处理与其他内核态操作.
            for i in 256..TABLE_ENTRIES {
                let entry = ptr::read_volatile(kernel_l0.add(i));
                ptr::write_volatile(user_l0_ptr.add(i), entry);
            }
        }
        // SAFETY: dsb ishst 确保上面的页表写入对 MMU walker 可见 (后续
        // build_el1_view 要按该结构反推 L2_u 描述符).
        unsafe {
            core::arch::asm!("dsb ishst");
        }

        // TM-2: 在根表发布前登记 ASID（可能触发代际 rollover 的全量失效）.
        // 失败则整棵树尚未对外可见, 可立即按分配失败路径回滚.
        if asid_aarch64::register_root(user_l0).is_none() {
            Self::free_table(user_l2);
            Self::free_table(user_l1);
            Self::free_table(user_l0);
            return None;
        }
        // 忽略理由：注册表满时根保持未登记, 后续修改按全在线核 shootdown fail-closed 回退.
        let _ = crate::privileged::smp::tlb_active::register_root(user_l0);

        // KPTI 方案 S3: 建立本进程的 EL1 视图 (用户半区 ∪ 内核恒等) 并登记进保留槽.
        // 失败即 fail-closed: 无 EL1 视图的用户进程无法从内核态返回 EL0 (入口/栈面).
        // D-2②/③ 与批次 8 后 `copy_*_user` / 窗口 API / 残余结构体助手均已走页表
        // 遍历 + 直射区别名, 不再依赖本视图做数据访问 — 但视图本身仍是 KPTI
        // 全切换模型的运行基础.
        if self.build_el1_view(user_l0).is_none() {
            asid_aarch64::unregister_root(user_l0);
            crate::privileged::smp::tlb_active::unregister_root(user_l0);
            Self::free_table(user_l2);
            Self::free_table(user_l1);
            Self::free_table(user_l0);
            return None;
        }

        // 分配唯一页表 ID (用于 KPTI 页表隔离追踪)
        let _table_id = self.next_table_id.fetch_add(1, Ordering::Relaxed);

        Some(user_l0)
    }

    /// 为用户页表 `user_root` 建立配套的 **EL1 视图** (KPTI 方案 S3), 并把根表
    /// 物理地址登记进 `user_root` 的保留槽 `EL1_VIEW_SLOT`.
    ///
    /// # 为什么需要 EL1 视图
    ///
    /// 全切换模型下 EL0 与 EL1 使用不同的 `TTBR0`: EL0 只能看见用户映射
    /// (Meltdown 面最小), 但内核态必须**同时**看见内核镜像与用户页 ——
    /// 返回 EL0 的入口/栈面要求用户页在内核态可译.
    /// D-2②/③ 与批次 8 后 `copy_*_user` / `UserReadPtr` 改为页表遍历 + 直射区别名
    /// (`copy_user.rs` / `userptr.rs`), **不再**依赖本视图做数据访问;
    /// x86_64 侧的用户项装配 (`ensure_pml4_user`) 属同归因的另一架构实现.
    ///
    /// # 结构与代价
    ///
    /// 与 EL0 视图的差异只在 L0/L1 两级 (L2 以下全部共享):
    /// - `L0_el1[0] → L1_el1`; `L0_el1[170]/[255]` 与用户表同值 (PIE / mmap 栈)
    /// - `L1_el1[0] → L2_u` —— 与用户视图 `L1_u[0]` **指向同一页** ⇒ 后续
    ///   map/unmap 用户页对两侧同时生效, 零同步成本
    ///
    /// **视图只承载用户页** (L1-05): 内核镜像/数据/BSS/内核栈在迁移后链接于高半区,
    /// 经 `TTBR1` 可达, 不占用 `TTBR0` ⇒ 本视图不再含 DRAM 块 (L1-05 前曾以
    /// `L1_el1[1]` = `L1_IDMAP[1]` DRAM 1 GiB 块纳入, 迁移完成后为冗余面).
    ///
    /// **刻意不含 Device**: 内核 MMIO 统一走高半区别名 (`IoMem` 的 `virt`),
    /// 若把 0-1 GiB 的 Device 页并入本视图, 用户进程页表就会带上 MMIO 面,
    /// 每进程还要多一级 L2. 故每进程仅多 2 页 (`L0_el1` + `L1_el1`).
    ///
    /// # 返回
    ///
    /// 成功返回 EL1 视图根表物理地址; 前置结构缺失或内存不足时返回 `None`
    /// (试探性失败不留残留页).
    pub fn build_el1_view(&self, user_root: u64) -> Option<u64> {
        if user_root == 0 || self.kernel_l0 == 0 {
            return None;
        }

        let user = phys_to_virt(user_root) as *mut u64;

        // 前置: 用户视图 L0[0] → L1_u → L2_u 必须已建立 (共享对象)
        let l1_u = Self::get_next_level(user, 0);
        if l1_u.is_null() {
            return None;
        }
        // SAFETY: l1_u 是已存在的 L1 表页; 读槽位 0.
        let l2_u_desc = unsafe { ptr::read_volatile(l1_u) };
        if l2_u_desc & 0b11 != 0b11 {
            return None;
        }

        let el1_l0 = Self::alloc_table()?;
        let Some(el1_l1) = Self::alloc_table() else {
            Self::free_table(el1_l0);
            return None;
        };

        let el1_l0_ptr = phys_to_virt(el1_l0) as *mut u64;
        let el1_l1_ptr = phys_to_virt(el1_l1) as *mut u64;
        // SAFETY: `el1_l0`/`el1_l1` 是刚分配并清零的表页; 各索引均 < 512;
        // 写入后在切换 TTBR0 前经 `tlbi` 生效 (见 exception.rs 入口汇编).
        unsafe {
            // ① 共享用户 L0 的有效项 (PIE / mmap 栈).
            //    保留槽自身位 [1:0] = 0 ⇒ 不满足 0b11, 天然跳过.
            for i in 1..256 {
                let entry = ptr::read_volatile(user.add(i));
                if entry & 0b11 == 0b11 {
                    ptr::write_volatile(el1_l0_ptr.add(i), entry);
                }
            }
            // ② L0_el1[0] → L1_el1
            ptr::write_volatile(el1_l0_ptr, table_descriptor(el1_l1));
            // ③ L1_el1[0] → L2_u (共享). L1-05: 不再写 L1_el1[1] DRAM 块 ——
            //    内核经 TTBR1 高半区可达, 本视图只承载用户页.
            ptr::write_volatile(el1_l1_ptr, l2_u_desc);
            // ④ 登记关联: 用户表保留槽 = EL1 视图根 (不置位 ⇒ 硬件视为无效项)
            ptr::write_volatile(user.add(EL1_VIEW_SLOT), el1_l0);
            core::arch::asm!("dsb ishst");
        }

        Some(el1_l0)
    }

    /// 拆除 `user_root` 配套的 EL1 视图: **仅释放视图自身的 `L0_el1/L1_el1` 两页**.
    ///
    /// 不得递归: `L0_el1[170]/[255]` 与 `L1_el1[0] → L2_u` 都与用户视图**共享**,
    /// 递归释放会与 `destroy_page_table` 的用户半区遍历重复释放 (双释放 / UAF).
    fn destroy_el1_view(user_root: u64) {
        if user_root == 0 {
            return;
        }
        let user = phys_to_virt(user_root) as *mut u64;
        // SAFETY: user_root 是有效用户 L0 表页; 保留槽内值仅取输出地址位.
        let el1_l0 = unsafe { ptr::read_volatile(user.add(EL1_VIEW_SLOT)) } & DESC_ADDR_MASK;
        if el1_l0 == 0 {
            return;
        }
        // SAFETY: el1_l0 是本进程 EL1 视图根表页, 槽位 0 为 → L1_el1 的表描述符.
        let el1_l1 =
            unsafe { ptr::read_volatile(phys_to_virt(el1_l0) as *const u64) } & DESC_ADDR_MASK;
        Self::free_table_locked(el1_l1);
        Self::free_table_locked(el1_l0);
    }

    /// 把用户表 L0 的槽位 `idx` 镜像到本进程 EL1 视图的同一槽位 (KPTI 方案 S3 同步点).
    ///
    /// EL1 视图的 L0 是**用户 L0 槽位 1..255 的副本** (下级 L1/L2/L3 与用户视图共享),
    /// 而用户栈 (VA `0x7FFF_FFFF_F000` ⇒ L0\[255\]) 与 PIE (L0\[170\]) 都是
    /// `create_user_page_table` **之后**才经 `map_page_in_table` 惰性映射的. 视图若不同步
    /// 这些槽位, 就会停留在建视图时刻的快照 (全 0): 内核态按当前地址空间访问该槽位
    /// 的用户页 (EL0 入口/栈面) 将触发 level-0 翻译故障.
    ///
    /// 槽位 0 由视图自身占用 (`L0_el1[0] → L1_el1`, 仅承载用户页), 保留槽
    /// [`EL1_VIEW_SLOT`] 存放视图根地址, 二者都不镜像; 高半区槽位 (≥ 256) 于用户表恒为
    /// 内核 L0 的副本, 不参与映射变更, 同样不镜像.
    ///
    /// 无 EL1 视图时 (保留槽为 0, 如内核表 / trampoline 表) 为空操作; 全部调用点均在
    /// `VMM_LOCK` 持锁路径内, 与视图构建互斥.
    fn mirror_l0_slot_to_el1_view(user_l0: *mut u64, idx: usize) {
        if idx == 0 || idx == EL1_VIEW_SLOT || idx >= 256 {
            return;
        }
        // SAFETY: user_l0 是有效 L0 表页; idx 与 EL1_VIEW_SLOT 均 < 512;
        // el1_l0 取自保留槽, 是本进程 EL1 视图根表页 (由 build_el1_view 写入).
        unsafe {
            let el1_l0 = ptr::read_volatile(user_l0.add(EL1_VIEW_SLOT)) & DESC_ADDR_MASK;
            if el1_l0 == 0 {
                return;
            }
            let entry = ptr::read_volatile(user_l0.add(idx));
            ptr::write_volatile((phys_to_virt(el1_l0) as *mut u64).add(idx), entry);
            core::arch::asm!("dsb ishst");
        }
    }

    /// 确保路径上的表项带 USER 位 (aarch64 上为空操作: 用户/内核表经 TTBR0/TTBR1 天然分离).
    pub fn ensure_pml4_user(_virt: u64) {
        // 在 aarch64 上, 内核与用户表是分离的 (TTBR0 vs TTBR1).
        // 内核表项无需 USER 位 — 用户访问走 TTBR0, 内核走 TTBR1.
        // 对 aarch64 而言此函数为空操作.
    }

    /// 确保虚拟地址路径上的中间表项存在 (aarch64 上由 `map_page_in_table` 保证, 本函数仅保留接口).
    pub fn ensure_path_user(virt: u64) {
        // 在 aarch64 上, 仅当路径位于用户页表才相关.
        // 由于用户表在 TTBR0 且天然用户可访问, 只需确保所有
        // 中间表描述符存在 (map_page_in_table 已处理).
        if is_kernel_addr(virt) {
            // 内核页无需 USER 标志
        }
        // 用户表中的用户空间地址, 已在 map_page_in_table 中保证项合法
    }

    /// 切换用户页表: 写入 `TTBR0_EL1`.
    ///
    /// 已登记用户根写入 `物理地址 | ASID` 且**不做全局全刷**（不同 ASID 的翻译
    /// 互不冲突，ASID 复用前已由注册表做目标 ASID 全量失效）；未登记根（内核
    /// 根/临时表）保持旧行为写裸地址并全量失效，避免破坏既有调用点语义.
    pub fn switch_page_table(ttbr0: u64) {
        if ttbr0 == 0 {
            return;
        }
        if let Some(asid) = asid_aarch64::asid_for_root(ttbr0) {
            let value = asid_aarch64::pack_ttbr(ttbr0, asid);
            // SAFETY: `msr ttbr0_el1` 仅写本核 TTBR0; 目标 ASID 已由注册表在
            // 复用前失效，切换无需全量 tlbi；dsb/isb 保证页表写入与切换生效.
            unsafe {
                core::arch::asm!(
                    "dsb ish",
                    "msr ttbr0_el1, {}",
                    "isb",
                    in(reg) value,
                );
            }
            return;
        }
        // SAFETY: 未登记根保持原全量失效路径（仅内核根/临时表调用）.
        unsafe {
            core::arch::asm!(
                "dsb ish",
                "msr ttbr0_el1, {}",
                "isb",
                "tlbi vmalle1is",
                "dsb ish",
                "isb",
                in(reg) ttbr0,
            );
        }
    }

    /// 在内核 L0 表中翻译虚拟地址并返回物理地址 (未映射返回 None).
    #[must_use]
    pub fn get_physical(virt: VirtAddr) -> Option<PhysAddr> {
        Self::get_physical_in_pml4(get_kernel_pml4(), virt)
    }

    /// 在指定页表中翻译虚拟地址, 仅返回物理地址 (丢弃叶子项写位).
    ///
    /// 委托 [`Self::translate_in_pml4`], 供仅需物理地址的既有调用点使用.
    #[must_use]
    pub fn get_physical_in_pml4(root_paddr: u64, virt: VirtAddr) -> Option<PhysAddr> {
        Self::translate_in_pml4(root_paddr, virt).map(|t| t.phys)
    }

    /// 在指定页表中翻译虚拟地址, 返回物理地址与叶子项可写标志.
    ///
    /// 与 [`Self::get_physical_in_pml4`] 同一遍历逻辑, 额外透出叶子表项的写位,
    /// 供跨进程写路径判定目标页可写 (只读页拒绝写入). 未映射返回 `None`.
    ///
    /// 可写判据: 叶子描述符 `AP[2]` (bit 7) == 0 表示可写.
    #[must_use]
    pub fn translate_in_pml4(root_paddr: u64, virt: VirtAddr) -> Option<PageTranslation> {
        if root_paddr == 0 {
            return None;
        }

        let vaddr = virt.as_u64();

        let l0 = phys_to_virt(root_paddr) as *const u64;
        let l0_idx = l0_index(vaddr);
        // SAFETY: `l0` 是 `phys_to_virt(root_paddr)` 的 HHDM 恒等映射; `l0_idx = l0_index(vaddr) < 512`; 只读 `read_volatile`, 不构造引用.
        let l0_entry = unsafe { ptr::read_volatile(l0.add(l0_idx)) };
        if l0_entry & 0b11 != 0b11 {
            return None;
        }

        let l1 = phys_to_virt(l0_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
        let l1_idx = l1_index(vaddr);
        // SAFETY: l0_entry 已判 `& 0b11 == 0b11` (table descriptor), 其帧地址位域是
        // 有效 PA, phys_to_virt 转内核直射 VA; l1_index 是 `(vaddr >> 30) & 0x1FF`
        // ⇒ < 512, add 落在该页 512 项内. read_volatile 防编译器缓存页表内容.
        let l1_entry = unsafe { ptr::read_volatile(l1.add(l1_idx)) };
        if l1_entry & 0b11 == 0b01 {
            // L1 block (1GB)
            return Some(PageTranslation {
                phys: PhysAddr((l1_entry & 0x0000_FFFF_C000_0000) | (vaddr & 0x3FFF_FFFF)),
                writable: (l1_entry & (1 << 7)) == 0,
            });
        }
        if l1_entry & 0b11 != 0b11 {
            return None;
        }

        let l2 = phys_to_virt(l1_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
        let l2_idx = l2_index(vaddr);
        // SAFETY: l1_entry 已排除 block(`0b01`) 并判 `& 0b11 == 0b11`, 故其帧地址位域
        // 指向有效 L2 表; l2_index 是 `(vaddr >> 21) & 0x1FF` ⇒ < 512, 不越页.
        // read_volatile 防编译器缓存页表内容.
        let l2_entry = unsafe { ptr::read_volatile(l2.add(l2_idx)) };
        if l2_entry & 0b11 == 0b01 {
            // L2 block (2MB)
            return Some(PageTranslation {
                phys: PhysAddr((l2_entry & 0x0000_FFFF_FFE0_0000) | (vaddr & 0x1F_FFFF)),
                writable: (l2_entry & (1 << 7)) == 0,
            });
        }
        if l2_entry & 0b11 != 0b11 {
            return None;
        }

        let l3 = phys_to_virt(l2_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
        let l3_idx = l3_index(vaddr);
        // SAFETY: l2_entry 已排除 block(`0b01`) 并判 `& 0b11 == 0b11`, 故其帧地址位域
        // 指向有效 L3 表; l3_index 是 `(vaddr >> 12) & 0x1FF` ⇒ < 512, 不越页.
        // read_volatile 防编译器缓存页表内容.
        let l3_entry = unsafe { ptr::read_volatile(l3.add(l3_idx)) };
        if l3_entry & 0b11 != 0b11 {
            return None;
        }

        Some(PageTranslation {
            phys: PhysAddr((l3_entry & 0x0000_FFFF_FFFF_F000) | (vaddr & 0xFFF)),
            writable: (l3_entry & (1 << 7)) == 0,
        })
    }

    /// 批量翻译连续虚拟地址范围, 输出每页物理地址 (`0` = 未映射).
    ///
    /// 以 2 MiB 页表区为粒度缓存 L3 指针, 避免逐页重走四级页表; 兼容 1 GiB /
    /// 2 MiB block。返回实际写入 `out` 的项数（地址回绕时提前停止）.
    #[must_use]
    pub fn get_physical_range_in_pml4(root_paddr: u64, va_start: u64, out: &mut [u64]) -> usize {
        if root_paddr == 0 || out.is_empty() {
            return 0;
        }
        let mut written = 0usize;
        let mut cached_region = u64::MAX;
        let mut l3_ptr: *const u64 = core::ptr::null();
        let mut block_size = 0u64;
        let mut block_base = 0u64;
        let mut block_phys = 0u64;
        // SAFETY: root_paddr 为非 0 有效根表物理地址; `phys_to_virt` 拿到 HHDM
        // 直射地址; 每级描述符读取前按 `& 0b11` 判类型, 索引由 l*_index 限定
        // < 512; 只读使用 read_volatile 匹配硬件页表遍历.
        unsafe {
            let l0 = phys_to_virt(root_paddr) as *const u64;
            while written < out.len() {
                let Some(va) = va_start.checked_add((written as u64).saturating_mul(PAGE_SIZE))
                else {
                    break;
                };
                let region = va & !(HUGE_PAGE_2M_SIZE - 1);
                let need_walk = if block_size != 0 {
                    va < block_base || va >= block_base.saturating_add(block_size)
                } else {
                    region != cached_region
                };
                if need_walk {
                    cached_region = region;
                    l3_ptr = core::ptr::null();
                    block_size = 0;
                    let l0_entry = ptr::read_volatile(l0.add(l0_index(va)));
                    if l0_entry & 0b11 == 0b11 {
                        let l1 = phys_to_virt(l0_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
                        let l1_entry = ptr::read_volatile(l1.add(l1_index(va)));
                        if l1_entry & 0b11 == 0b01 {
                            block_size = HUGE_PAGE_1G_SIZE;
                            block_base = va & !(HUGE_PAGE_1G_SIZE - 1);
                            block_phys = l1_entry & 0x0000_FFFF_C000_0000;
                        } else if l1_entry & 0b11 == 0b11 {
                            let l2 = phys_to_virt(l1_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
                            let l2_entry = ptr::read_volatile(l2.add(l2_index(va)));
                            if l2_entry & 0b11 == 0b01 {
                                block_size = HUGE_PAGE_2M_SIZE;
                                block_base = region;
                                block_phys = l2_entry & 0x0000_FFFF_FFE0_0000;
                            } else if l2_entry & 0b11 == 0b11 {
                                l3_ptr =
                                    phys_to_virt(l2_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
                            }
                        }
                    }
                }
                let phys = if !l3_ptr.is_null() {
                    let l3_entry = ptr::read_volatile(l3_ptr.add(l3_index(va)));
                    if l3_entry & 0b11 == 0b11 {
                        (l3_entry & 0x0000_FFFF_FFFF_F000) | (va & 0xFFF)
                    } else {
                        0
                    }
                } else if block_size != 0 {
                    block_phys | ((va - block_base) & (block_size - 1))
                } else {
                    0
                };
                out[written] = phys;
                written += 1;
            }
        }
        written
    }

    /// 读取 L3 页表项原始值 (用于 swap entry 检测)
    #[must_use]
    pub fn get_pte_value(root_paddr: u64, virt: VirtAddr) -> Option<u64> {
        let vaddr = virt.as_u64();

        let l0 = phys_to_virt(root_paddr) as *const u64;
        let l0_idx = l0_index(vaddr);
        // SAFETY: `l0` 是 `phys_to_virt(root_paddr)` 的 HHDM 恒等映射; `l0_idx = l0_index(vaddr) < 512`; 只读 `read_volatile`, 不构造引用.
        let l0_entry = unsafe { ptr::read_volatile(l0.add(l0_idx)) };
        if l0_entry & 0b11 != 0b11 {
            return None;
        }

        let l1 = phys_to_virt(l0_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
        let l1_idx = l1_index(vaddr);
        // SAFETY: `l1` 是上一级 table descriptor 帧地址经 `phys_to_virt` 的 HHDM 映射; `l1_idx = l1_index(vaddr) < 512`; 只读 `read_volatile`.
        let l1_entry = unsafe { ptr::read_volatile(l1.add(l1_idx)) };
        if l1_entry & 0b11 != 0b11 {
            return None;
        }

        let l2 = phys_to_virt(l1_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
        let l2_idx = l2_index(vaddr);
        // SAFETY: `l2` 是上一级 table descriptor 帧地址经 `phys_to_virt` 的 HHDM 映射; `l2_idx = l2_index(vaddr) < 512`; 只读 `read_volatile`.
        let l2_entry = unsafe { ptr::read_volatile(l2.add(l2_idx)) };
        if l2_entry & 0b11 != 0b11 {
            return None;
        }

        let l3 = phys_to_virt(l2_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
        let l3_idx = l3_index(vaddr);
        // SAFETY: `l3` 是上一级 table descriptor 帧地址经 `phys_to_virt` 的 HHDM 映射; `l3_idx = l3_index(vaddr) < 512`; 只读 `read_volatile`.
        let l3_entry = unsafe { ptr::read_volatile(l3.add(l3_idx)) };

        Some(l3_entry)
    }

    /// 直接写入 L3 PTE 原始值 (用于 swap 替换)
    ///
    /// 沿 L0→L1→L2→L3 找到最终 PTE, 写入 `raw_pte` 后 TLB invalidate.
    /// 与 `map_page_in_table` 的区别: 接受任意 raw PTE (含 swap entry, 即 valid=0).
    /// 若任意中间层缺失 (valid=0), 静默返回 (不创建中间页表, swap-out 不应触发缺中间页).
    pub fn set_pte_value(root_paddr: u64, virt: VirtAddr, raw_pte: u64) {
        let vaddr = virt.as_u64();

        let guard = Self::acquire_lock();

        // SAFETY: VMM_LOCK held; 四级页表查找 PTE 并直接写入
        unsafe {
            let l0 = phys_to_virt(root_paddr) as *const u64;
            let l0_idx = l0_index(vaddr);
            let l0_entry = ptr::read_volatile(l0.add(l0_idx));
            if l0_entry & 0b11 != 0b11 {
                Self::release_lock(guard);
                return;
            }

            let l1 = phys_to_virt(l0_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
            let l1_idx = l1_index(vaddr);
            let l1_entry = ptr::read_volatile(l1.add(l1_idx));
            if l1_entry & 0b11 != 0b11 {
                Self::release_lock(guard);
                return;
            }

            let l2 = phys_to_virt(l1_entry & 0x0000_FFFF_FFFF_F000) as *const u64;
            let l2_idx = l2_index(vaddr);
            let l2_entry = ptr::read_volatile(l2.add(l2_idx));
            if l2_entry & 0b11 != 0b11 {
                Self::release_lock(guard);
                return;
            }

            let l3 = phys_to_virt(l2_entry & 0x0000_FFFF_FFFF_F000) as *mut u64;
            let l3_idx = l3_index(vaddr);
            let l3_ptr = l3.add(l3_idx);
            ptr::write_volatile(l3_ptr, raw_pte);
        }
        Self::flush_tlb_page_locked(root_paddr, vaddr);

        Self::release_lock(guard);
    }

    // ─── Clone / Destroy User Page Table ────────────────────────────

    /// 复制父进程用户页表 (逐项拷贝 L0 表), 返回子表物理地址; 分配失败返回 None.
    #[must_use]
    pub fn clone_user_page_table(parent_paddr: u64) -> Option<u64> {
        let child_paddr = Self::alloc_table()?;

        // SAFETY: phys_to_virt converts page table physical addresses to kernel VAs
        let parent = phys_to_virt(parent_paddr) as *const u64;
        let child = phys_to_virt(child_paddr) as *mut u64;

        for i in 0..256 {
            // SAFETY: parent_paddr 是调用方传入的已注册用户页表根, child_paddr 刚由
            // alloc_table 分配并清零, 两者经 phys_to_virt 都落在内核直射映射内;
            // i < 256 只覆盖 L0 用户半区 (内核高半区不复制), add(i) 不越页.
            // 并发面: 本函数自身不取 VMM_LOCK, 子表尚未发布故写侧只有本核; 父表读侧
            // 无锁保护 —— 其唯一入口是 FFI 导出 vmm_clone_user_page_table, 全仓无调用方
            // (活体 fork 走 COW 版 clone_user_page_table_cow), 故该缺口尚未被触发.
            unsafe {
                let entry = ptr::read_volatile(parent.add(i));
                ptr::write_volatile(child.add(i), entry);
            }
        }

        if asid_aarch64::register_root(child_paddr).is_none() {
            Self::free_table(child_paddr);
            return None;
        }
        // 忽略理由：注册表满时根保持未登记, 后续修改按全在线核 shootdown fail-closed 回退.
        let _ = crate::privileged::smp::tlb_active::register_root(child_paddr);
        Some(child_paddr)
    }

    /// 销毁指定用户页表并归还其占用帧 (根地址为 0 时直接返回).
    pub fn destroy_page_table(root_paddr: u64) {
        if root_paddr == 0 {
            return;
        }

        // 埋点基线: 与函数末尾的差值为本次调用真正送入延迟释放链的帧数.
        let admitted_before = super::deferred_free::admitted();

        // 拆除整表会逐 leaf 注销帧引用并归还各级页表页 (经延迟释放, 见
        // `free_table_locked`), 与 x86_64 的 `destroy_page_table` 同语义: 全程持
        // `VMM_LOCK` 串行化页表改动, 并保证帧入批次链的"锁内单写者"前提.
        let guard = Self::acquire_lock();

        // 释放前先失效本地址空间的全部 TLB 项：已登记用户根只刷目标 ASID
        // (`aside1is`)，不误伤其它进程；未登记根保持原全局失效兜底.
        if let Some(asid) = asid_aarch64::asid_for_root(root_paddr) {
            asid_aarch64::flush_asid(asid);
        } else {
            // SAFETY: 未登记根（内核/临时表）的标准系统级 TLB 失效序列.
            unsafe {
                core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb");
            }
        }

        // SAFETY: phys_to_virt converts root_paddr to kernel VA
        let l0 = phys_to_virt(root_paddr) as *mut u64;

        for i in 0..256 {
            // SAFETY: root_paddr 非空 (上方提前返回) 且经 phys_to_virt 落在内核直射
            // 映射内; i < 256 只遍历 L0 用户半区, add(i) 不越页. 上方已 acquire_lock
            // 取 VMM_LOCK 并做过系统级 TLB 失效序列, 故本核独占改表、其它核已不再用
            // 该表; 仅对 `& 0b11 == 0b11` 的 table descriptor 递归, block/无效项跳过.
            unsafe {
                let entry = ptr::read_volatile(l0.add(i));
                if entry & 0b11 == 0b11 {
                    let l1_paddr = entry & 0x0000_FFFF_FFFF_F000;
                    Self::destroy_l1_table(l1_paddr);
                }
            }
        }

        // KPTI 方案 S3: 先拆除配套 EL1 视图 —— **仅释放视图自身的 L0_el1/L1_el1 两页**,
        // 不递归. 视图的 L0 有效项 (PIE / mmap 栈) 与 L1_el1[0] → L2_u 均与用户视图
        // **共享页表页**, 递归释放会与下面的用户半区遍历重复释放 (双释放 / UAF);
        // 且保留槽 (EL1_VIEW_SLOT) 的位 [1:0] = 00 不满足 0b11 ⇒ 上面的遍历天然跳过它.
        Self::destroy_el1_view(root_paddr);

        Self::free_table_locked(root_paddr);
        // TM-2: 页表已从 TLB 失效且即将延迟归还，注销 ASID 槽；若仍被某核标记
        // 为活跃，注册表 fail-closed 保留槽位并告警（不得立即复给新根）.
        asid_aarch64::unregister_root(root_paddr);

        // 拆除地址空间页表即移除映射, 且上述帧/页表帧已进入延迟释放队列: 若在线他核
        // 仍持有经陈旧映射缓存的 TLB 项, 页被重分配后他核可能访问到他人占用的物理页.
        // 故必须登记"需远程失效", 由 release_lock 出临界区后先发布新代 + 定向 IPI,
        // 待全部在线核追平该代 (即均已彻底失效 TLB) 后再真正释放这些帧.
        if crate::privileged::smp::is_enabled() && crate::privileged::smp::get_cpu_count() > 1 {
            super::deferred_free::mark_remote_shootdown_for_root(root_paddr);
        }
        crate::privileged::smp::tlb_active::unregister_root(root_paddr);

        Self::release_lock(guard);

        // 埋点 (见 docs/plan/archive/tlb-shootdown-epoch.md S-10): "销毁路径是否被走到" 是释放
        // 覆盖判别的第一分位 —— 整轮日志无本行 ⇒ 进程从未被回收, 而非"帧入链但代未追平".
        // 本行 `deferred_in_call=0` 则说明走到了但无可延迟帧.
        crate::klog_info!(
            Memory,
            "[VMM] destroy_page_table: cr3={:#X} deferred_in_call={}",
            root_paddr,
            super::deferred_free::admitted() - admitted_before
        );
    }

    fn destroy_l1_table(paddr: u64) {
        let l1 = phys_to_virt(paddr) as *mut u64;
        for i in 0..512 {
            // SAFETY: `l1` 是 `phys_to_virt(paddr)` 的 HHDM 映射, paddr 来自上一级 table descriptor 的帧位域; 遍历 0..512 恰覆盖整页; 调用方 `destroy_page_table` 已持 `VMM_LOCK`.
            unsafe {
                let entry = ptr::read_volatile(l1.add(i));
                if entry & 0b11 == 0b11 {
                    let l2_paddr = entry & 0x0000_FFFF_FFFF_F000;
                    Self::destroy_l2_table(l2_paddr);
                }
            }
        }
        Self::free_table_locked(paddr);
    }

    fn destroy_l2_table(paddr: u64) {
        let l2 = phys_to_virt(paddr) as *mut u64;
        for i in 0..512 {
            // SAFETY: `l2` 是 `phys_to_virt(paddr)` 的 HHDM 映射, paddr 来自上一级 table descriptor 的帧位域; 遍历 0..512 恰覆盖整页; 调用方 `destroy_page_table` 已持 `VMM_LOCK`.
            unsafe {
                let entry = ptr::read_volatile(l2.add(i));
                if entry & 0b11 == 0b11 {
                    let l3_paddr = entry & 0x0000_FFFF_FFFF_F000;
                    Self::destroy_l3_table(l3_paddr);
                }
            }
        }
        Self::free_table_locked(paddr);
    }

    /// 销毁 L3 表: 逐**用户 leaf** 注销帧引用 (归零才释放), 随后释放 L3 页表页本身.
    ///
    /// §8.1 规则 3 的拆除侧: 每个用户 leaf 持有其帧一份引用 ⇒ 拆除即 `frame_dec`,
    /// 与 fork 的 +1 侧 (`cow::clone_user_page_table_cow_inner`) 同集.
    /// 归零时的归还时机与语义见 `mm::release_frame_locked` (与 `x86_64` 统一走延迟
    /// 释放, 由本函数调用方 `destroy_page_table` 持 `VMM_LOCK` 保证前置).
    /// 大页 leaf (L2 块描述符 `0b01`) 不参与计数, 与 `x86_64` 一致.
    fn destroy_l3_table(paddr: u64) {
        let l3 = phys_to_virt(paddr) as *mut u64;
        let mut data_frames = [PhysAddr(0); super::RANGE_UNMAP_PAGE_CAP];
        let mut data_count = 0usize;
        for i in 0..512 {
            // SAFETY: `l3` 是 `phys_to_virt(paddr)` 的 HHDM 映射, paddr 来自上一级 table descriptor 的帧位域; 遍历 0..512 恰覆盖整页; 调用方 `destroy_page_table` 已持 `VMM_LOCK`.
            let entry = unsafe { ptr::read_volatile(l3.add(i)) };
            if is_user_leaf(entry) {
                data_frames[data_count] = PhysAddr(entry & 0x0000_FFFF_FFFF_F000);
                data_count += 1;
            }
        }
        super::release_data_frames_locked(&mut data_frames[..data_count]);
        Self::free_table_locked(paddr);
    }
}

// ─── 全局 VMM 实例 ─────────────────────────────────────────────

static GLOBAL_VMM: OnceLock<Aarch64Vmm> = OnceLock::new();

/// 初始化全局 VMM 单例 (幂等).
pub fn vmm_init() {
    GLOBAL_VMM.get_or_init(|slot| {
        let vmm = Aarch64Vmm::new();
        vmm.init();
        slot.write(vmm);
    });
}

/// 获取全局 VMM 单例 (未初始化则 panic).
pub fn get_vmm() -> &'static Aarch64Vmm {
    GLOBAL_VMM.get_or_panic("VMM")
}

/// 返回 `GLOBAL_VMM` `OnceLock` 的内部状态机原始值 (仅用于诊断).
///
/// 返回值: 0=未初始化, 1=初始化中, 2=已完成.
/// 与 `get_vmm()` 不同, 本函数不会 panic, 可在 VMM 初始化前安全调用.
pub fn vmm_debug_state() -> u8 {
    GLOBAL_VMM.debug_state()
}

/// 返回内核 L0 页表物理地址 (供 `TTBR1_EL1` 使用).
#[must_use]
pub fn get_kernel_pml4() -> u64 {
    get_vmm().kernel_l0
}

/// 返回当前生效的 L0 页表物理地址 (读 `TTBR0_EL1`; 为 0 时回退内核表).
#[must_use]
pub fn get_current_pml4() -> u64 {
    let ttbr0: u64;
    // SAFETY: `mrs TTBR0_EL1` 只把本核系统寄存器读入 `out(reg)` 输出, 无内存访问/副作用; 返回值按下方逻辑判 0 后回退内核根表.
    unsafe {
        core::arch::asm!("mrs {}, TTBR0_EL1", out(reg) ttbr0);
    }
    // TM-2: TTBR0 高位携带 ASID tag，调用方要求裸页表物理地址，必须剥离.
    let root = asid_aarch64::strip_ttbr_address(ttbr0);
    if root != 0 { root } else { get_vmm().kernel_l0 }
}

/// 返回用户页表根对应的完整 `TTBR0_EL1` 值（物理地址 | ASID）.
///
/// 已登记根返回带 ASID 的值；未登记根（内核根/临时表/root=0）原样返回裸地址，
/// 供进程上下文保存与首次进入路径使用.
#[must_use]
pub fn user_ttbr0_for_root(root: u64) -> u64 {
    if root == 0 {
        return 0;
    }
    asid_aarch64::asid_for_root(root).map_or(root, |asid| asid_aarch64::pack_ttbr(root, asid))
}

/// 返回用户页表根配套的 **EL1 视图**完整 `TTBR0_EL1` 值（视图根物理地址 | 用户根 ASID）.
///
/// 用户根未登记 ASID 或尚未建立 EL1 视图（保留槽为 0）时返回 `None`.
#[must_use]
pub fn view_ttbr0_for_root(root: u64) -> Option<u64> {
    let asid = asid_aarch64::asid_for_root(root)?;
    if root == 0 {
        return None;
    }
    let user = phys_to_virt(root) as *const u64;
    // SAFETY: root 是已登记用户页表 L0 物理地址，保留槽 EL1_VIEW_SLOT < 512；
    // 只读该槽，值仅收集视图根物理地址位.
    let view_root = unsafe { ptr::read_volatile(user.add(EL1_VIEW_SLOT)) } & DESC_ADDR_MASK;
    if view_root == 0 {
        None
    } else {
        Some(asid_aarch64::pack_ttbr(view_root, asid))
    }
}

/// 统计进程页表中已映射的用户页数 (4 KiB 粒度, RSS 近似) — **非阻塞**.
///
/// 只读遍历 L0 用户半区 (`0..256`). 遍历前经 `try_acquire_lock` **非阻塞**
/// 获取 `VMM_LOCK`: 锁被并发 map/unmap 占用时**立即返回 `None`, 不做任何遍历**,
/// 调用方应跳过本轮 (不得将 `None` 当作 0 参与比较). 持锁遍历期间并发
/// `unmap_page_in_table` 无法递归释放变空的中间页表 (`get_pmm().free_page`),
/// 消除踩野指针的竞态 (供 OOMD 在内存紧急时挑选占用最大的进程).
///
/// # Arguments
/// * `root_paddr` — 进程页表根 (TTBR0) 物理地址; 0 表示无用户页表.
///
/// # Returns
/// * `Some(页数)` — 成功持锁遍历所得 (2 MiB block 按其覆盖的 4 KiB 页数折算);
///   `root_paddr == 0` 时返回 `Some(0)`.
/// * `None` — `VMM_LOCK` 被占用, 未做遍历, 调用方应跳过本轮.
///
/// # 调用约束
/// 调用方不得在已持 `VMM_LOCK` 的情况下调用本函数.
#[must_use]
pub fn count_present_user_pages(root_paddr: u64) -> Option<u64> {
    if root_paddr == 0 {
        return Some(0);
    }

    // 非阻塞获取: 锁被占用则不遍历, 直接放弃本轮.
    let flags = try_acquire_lock()?;

    let mut pages = 0u64;
    let l0_ptr = phys_to_virt(root_paddr) as *const u64;

    // SAFETY: root_paddr 为进程有效 L0 表物理地址, 经 phys_to_virt 转为可读虚拟地址;
    // 仅读取 4 级页表结构不做修改; 各层索引均限制在 4 KiB 表内 (< 256 / < 512);
    // 全程持 VMM_LOCK, 中间页表不会被并发 unmap 递归释放, 指针在遍历期间有效.
    unsafe {
        for i in 0..256usize {
            let l0e = ptr::read_volatile(l0_ptr.add(i));
            if l0e & 0b11 != 0b11 {
                continue;
            }
            let l1_ptr = phys_to_virt(l0e & 0x0000_FFFF_FFFF_F000) as *const u64;

            for j in 0..512usize {
                let l1e = ptr::read_volatile(l1_ptr.add(j));
                if l1e & 0b11 != 0b11 {
                    continue;
                }
                let l2_ptr = phys_to_virt(l1e & 0x0000_FFFF_FFFF_F000) as *const u64;

                for k in 0..512usize {
                    let l2e = ptr::read_volatile(l2_ptr.add(k));
                    if l2e & 0b11 == 0b01 {
                        // L2 block descriptor = 2 MiB = 512 个 4 KiB 页
                        pages += 512;
                        continue;
                    }
                    if l2e & 0b11 != 0b11 {
                        continue;
                    }
                    let l3_ptr = phys_to_virt(l2e & 0x0000_FFFF_FFFF_F000) as *const u64;

                    for l in 0..512usize {
                        if ptr::read_volatile(l3_ptr.add(l)) & 0b11 == 0b11 {
                            pages += 1;
                        }
                    }
                }
            }
        }
    }

    Aarch64Vmm::release_lock(flags);
    Some(pages)
}

// ============================================================================
// 诊断和页表查询 API
// ============================================================================

/// 检查描述符是否有效 (valid bit)
#[must_use]
pub fn is_desc_valid(descriptor: u64) -> bool {
    descriptor & DESC_VALID != 0
}

/// 获取描述符类型
#[must_use]
pub fn desc_type(descriptor: u64) -> u64 {
    descriptor & 0x3
}

/// 检查描述符是否为表描述符
#[must_use]
pub fn is_desc_table(descriptor: u64) -> bool {
    (descriptor & 0x3) == DESC_TYPE_TABLE
}

/// 检查描述符是否为块描述符
#[must_use]
pub fn is_desc_block(descriptor: u64) -> bool {
    (descriptor & 0x3) == DESC_TYPE_BLOCK
}

/// 检查描述符是否为页描述符
#[must_use]
pub fn is_desc_page(descriptor: u64) -> bool {
    (descriptor & 0x3) == DESC_TYPE_PAGE
}

/// 获取描述符中的物理地址 (去除属性位)
#[must_use]
pub fn desc_physical_addr(descriptor: u64) -> u64 {
    descriptor & 0x0000_FFFF_FFFF_F000
}

/// 检查描述符是否为设备内存映射 (MAIR index = 0)
#[must_use]
pub fn is_desc_device_memory(descriptor: u64) -> bool {
    let mair_idx = (descriptor >> 2) & 0x7;
    mair_idx == MAIR_DEVICE_NGNRNE
}

/// 检查描述符是否为非缓存 Normal 内存 (MAIR index = 2)
#[must_use]
pub fn is_desc_non_cacheable(descriptor: u64) -> bool {
    let mair_idx = (descriptor >> 2) & 0x7;
    mair_idx == MAIR_NORMAL_NC
}

/// 诊断页表条目
pub fn diagnose_descriptor(descriptor: u64, level: u8) {
    if !is_desc_valid(descriptor) {
        crate::klog_ffi!(
            klog_ffi_info,
            "[VMM] L{} descriptor 0x{:016x}: invalid (valid=0)",
            level,
            descriptor
        );
        return;
    }

    let type_str = match desc_type(descriptor) {
        0b00 => "invalid",
        0b01 => "block",
        0b10 => "reserved",
        0b11 => "table/page",
        _ => "unknown",
    };

    let phys = desc_physical_addr(descriptor);
    let mair_idx = (descriptor >> 2) & 0x7;
    let ap = (descriptor >> 6) & 0x3;
    let af = (descriptor >> 10) & 0x1;
    let xn = (descriptor >> 54) & 0x1;

    crate::klog_ffi!(
        klog_ffi_info,
        "[VMM] L{} descriptor 0x{:016x}: type={} phys=0x{:x} mair={} ap={} af={} xn={}",
        level,
        descriptor,
        type_str,
        phys,
        mair_idx,
        ap,
        af,
        xn
    );
}
