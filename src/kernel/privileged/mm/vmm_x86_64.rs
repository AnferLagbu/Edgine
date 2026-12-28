//! 虚拟内存管理器 (VMM)
//!
//! 使用 4 级页表 (`x86_64`) 管理虚拟内存映射.
//! 提供:
//! - 虚实地址转换
//! - 页表创建与管理
//! - 用户空间页表
//! - 大页支持 (2MB, 1GB)
//! - 内存保护与访问控制
//!
//! ## SAFETY
//!
//! `user_tables` 的内部可变性通过 `UnsafeCell` 实现,
//! 由内部 `AtomicBool` 自旋锁 (`VMM_LOCK`) 保护.
//! 所有变更都在锁内进行, 确保 `unsafe impl Sync` 的正确性.
//!
//! ### 关键不变式 (所有 `unsafe` 块都依赖):
//!
//! 1. **`KERNEL_PML4`**: 在 `init()` 中写入一次, 之后只读 (Release/Acquire).
//! 2. **`VMM_LOCK`**: 所有页表修改与 `UserPageTable` 变更都串行化.
//! 3. **`PhysAddr` → `VirtAddr`**: `phys_to_virt(pa) = pa + KERNEL_BASE` 是合法内核 VA,
//!    因为内核在 `KERNEL_BASE` 处恒等映射所有物理内存.
//! 4. **PMM 分配**: 返回的物理地址总是页对齐且合法.
//! 5. **页表指针**: 任何从 `PhysAddr::to_virt()` 派生的指针都指向 PMM 分配的
//!    完整 4KB 页, 所有 512 项遍历都安全.
//! 6. **存在位保护**: 将表项解引用为下一级指针前, 检查 `entry & 1 != 0`.
//! 7. **死锁防止**: `acquire_lock` 在调试构建中通过 `VMM_LOCK_RECURSIVE`
//!    对递归获取直接 panic, 在死锁发生前阻止.
//!
//! ## 锁顺序
//!
//! **`VMM_LOCK` 绝不能在持有时再去获取 `VMA_LOCK` (`MmStruct::vmas`).**
//! 这避免了 ABBA 死锁:
//!   线程 A: `VMM_LOCK` → `VMA_LOCK`
//!   线程 B: `VMA_LOCK` → `VMM_LOCK` (在 `MmStruct::remove_range` 中)
//!
//! 所有调用方遵守该规则:
//! - `user_driver.rs`: VMM 操作 (map/unmap) → 释放 `VMM_LOCK` → VMA 操作 (insert/remove)
//! - `page_fault.rs`: VMA 查找 (`find_vma`) → 释放 `VMA_LOCK` → VMM 操作 (`map_page`)
//! - `MmStruct::remove_range`: 持有 `VMA_LOCK` → 获取 `VMM_LOCK` (反向顺序安全)
#![deny(missing_docs)]

use super::{
    HUGE_PAGE_1G_SIZE, HUGE_PAGE_2M_SIZE, PAGE_NX, PAGE_PRESENT, PAGE_SIZE, PAGE_USER,
    PAGE_WRITABLE, PageFlags, PageSize, PageTableEntry, PageTranslation, PhysAddr, VirtAddr,
    get_pmm,
};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use crate::privileged::sync::{IrqSaveFlags, disable_interrupts, restore_interrupts};

use crate::privileged::sync::OnceLock;
pub(crate) static KERNEL_PML4: AtomicU64 = AtomicU64::new(0);

static VMM_LOCK: AtomicBool = AtomicBool::new(false);

#[cfg(debug_assertions)]
static VMM_LOCK_RECURSIVE: AtomicBool = AtomicBool::new(false);

// 延迟释放 (批次链 / pending 链 / 代追平判据 / 计数) 已抽取为架构无关公共层
// [`super::deferred_free`]; 本模块只负责"何时登记远程失效"与"何时摘链送收尾".

/// 非阻塞获取 `VMM_LOCK`: 锁已被占用时立即返回 `None`, 绝不重试或自旋.
///
/// 与 `VirtualMemoryManager::acquire_lock` 不同, 本函数只走一次
/// `compare_exchange` 即返回, **不复用** acquire 的单核可重入短路 — 该短路
/// 在多核下既非跨核互斥, 也会把"他人持锁"误判为获取成功.
/// 页表只读遍历 (`count_present_user_pages`) 用它避免与并发 map/unmap 争锁:
/// 拿不到即放弃本轮, 不阻塞调用者 (OOMD 运行在 scheduler tick 中断上下文).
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

const MAX_USER_PAGE_TABLES: usize = 256;

/// 一个用户页表槽位（PML4 物理帧 + 占用标志）。
#[derive(Clone, Copy)]
struct UserPageTable {
    pml4_phys: u64,
    in_use: bool,
}

/// x86_64 虚拟内存管理器 (管理用户页表槽位与映射 / 缺页统计).
#[repr(C)]
pub struct VirtualMemoryManager {
    user_tables: UnsafeCell<[UserPageTable; MAX_USER_PAGE_TABLES]>,
    user_table_count: AtomicUsize,
    total_maps: AtomicU64,
    total_unmaps: AtomicU64,
    page_faults: AtomicU64,
}

// SAFETY: VMM_LOCK serializes all writes to user_tables (via UnsafeCell).
// SAFETY: VMM_LOCK 自旋锁保护所有可变状态, 原子计数器使用 Relaxed 顺序 (锁内单写者).
unsafe impl Sync for VirtualMemoryManager {}

impl Default for VirtualMemoryManager {
    fn default() -> Self {
        Self::new()
    }
}

impl VirtualMemoryManager {
    /// 构造 VMM 实例: 清零页表槽位与统计计数器.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            user_tables: UnsafeCell::new(
                [UserPageTable {
                    pml4_phys: 0,
                    in_use: false,
                }; MAX_USER_PAGE_TABLES],
            ),
            user_table_count: AtomicUsize::new(0),
            total_maps: AtomicU64::new(0),
            total_unmaps: AtomicU64::new(0),
            page_faults: AtomicU64::new(0),
        }
    }

    /// 把内核直射区 `[0, 4 GiB)` 扩展到 `limit` (按 1 GiB 向上取整).
    ///
    /// 只补 `PML4[256]` 的 PDPT 项 4..N: 每项分配一页 PD, 填 512 个
    /// `Present | Writable | PS` 的 2 MiB 叶, 覆盖对应的 1 GiB 物理窗口.
    /// 页表页来自 PMM 早期线性分配器 (调用时机在位图建立前), 因此必然落在
    /// 已映射的低地址, 不会出现"写页表页自身触发 #PF"的自举悖论.
    ///
    /// # Errors
    /// `KERNEL_PML4` 未初始化、`PML4[256]` 不是表项、页表页分配失败, 或目标
    /// 超过 [`super::DIRECT_MAP_MAX`] 时返回错误; 调用方必须 fail-closed.
    #[cfg(not(feature = "host-test"))]
    fn extend_direct_map(limit: u64) -> Result<u64, &'static str> {
        if limit > super::DIRECT_MAP_MAX {
            return Err("direct map limit exceeds architecture maximum");
        }
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return Err("VMM not initialized");
        }

        let pml4_va = PhysAddr(pml4_base).to_virt().0;
        // SAFETY: `pml4_va` 指向当前 CR3 的内核根表, 经直射区别名可写; 启动期单核,
        // 且本函数只在 `init()` 内调用一次, 无并发写者.
        unsafe {
            let pml4 = pml4_va as *mut PageTableEntry;
            let pml4e = &*pml4.add(256);
            if !pml4e.is_present() {
                return Err("PML4[256] not present");
            }
            let pdpt_pa = pml4e.frame().0;
            if pdpt_pa == 0 {
                return Err("PML4[256] has no PDPT frame");
            }
            let pdpt = PhysAddr(pdpt_pa).to_virt().0 as *mut PageTableEntry;

            let low_gib = super::DIRECT_MAP_LIMIT / (1024 * 1024 * 1024);
            let high_gib =
                (super::DIRECT_MAP_HIGH_BASE - super::KERNEL_BASE) / (1024 * 1024 * 1024);
            let end_gib = limit.div_ceil(1024 * 1024 * 1024);
            for gib in low_gib..end_gib {
                // 高段直射窗从 `DIRECT_MAP_HIGH_BASE` 开始, 按 (PA - 4 GiB) 线性排布;
                // 低段 0..4 GiB 仍由 boot 页表覆盖, 此处只补 [4 GiB, limit).
                let pdpt_idx = high_gib + gib - low_gib;
                let pdpte = &*pdpt.add(crate::privileged::glue::usize_from_u64(pdpt_idx));
                if pdpte.is_present() {
                    // 前一次扩展已填; 不覆盖既有翻译.
                    continue;
                }

                let pd_pa = get_pmm()
                    .alloc_page()
                    .ok_or("failed to allocate direct map PD")?
                    .0;
                let pd_virt = PhysAddr(pd_pa).to_virt().0;
                // 新页表页必须先清零, 否则残留字节会被 walker 当成 present 项.
                core::ptr::write_bytes(
                    pd_virt as *mut u8,
                    0,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );

                let pd = pd_virt as *mut PageTableEntry;
                let base = gib * 1024 * 1024 * 1024;
                for idx in 0..512u64 {
                    let pde = &mut *pd.add(crate::privileged::glue::usize_from_u64(idx));
                    pde.set_frame(PhysAddr(base + idx * HUGE_PAGE_2M_SIZE));
                    pde.set_flags(PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::HUGE_PAGE);
                }

                // 先填叶项, 再发布 PDPTE, 避免 walker 读到未初始化的 PD.
                let target = &mut *pdpt.add(crate::privileged::glue::usize_from_u64(pdpt_idx));
                target.set_frame(PhysAddr(pd_pa));
                target.set_flags(PageFlags::PRESENT | PageFlags::WRITABLE);
            }

            // 新映射没有旧 TLB 项, 但重载 CR3 保证 walker 立即看到新表 (也覆盖
            // 固件/引导器可能留下的非全局陈旧项).
            Self::write_cr3(pml4_base);
        }

        Ok(limit)
    }

    /// 初始化 VMM: 读取 CR3 记录内核 PML4, 并按 KPTI 配置装配用户页表入口依赖面.
    ///
    /// # Panics
    /// x86_64 非 host 构建下, 若 BSP per-CPU entry area 分配/映射失败则 panic
    /// (启动期无法继续, 属于不可恢复错误).
    pub fn init() {
        // SAFETY: read_cr3() reads the CR3 control register — safe at any time
        let cr3 = unsafe { Self::read_cr3() };

        KERNEL_PML4.store(cr3, Ordering::Release);

        super::api::kernel_pml4.store(cr3, Ordering::Release);

        // 直射区运行时扩展: 引导页表只覆盖 [0, 4 GiB), 固件内存图报告更多 RAM 时
        // 必须在任何 buddy 分配发生之前补齐. 页表页经 PMM 早期线性分配器取得,
        // 此时位图尚未建立, 分配地址必在 kernel_end 之后的已映射低地址.
        #[cfg(not(feature = "host-test"))]
        {
            let limit = super::direct_map_limit();
            if limit > super::DIRECT_MAP_LIMIT {
                let extended = Self::extend_direct_map(limit)
                    .expect("[MM] direct map extension failed (fail-closed)");
                crate::klog_boot_info!(
                    "[MM] direct map extended: {} MB (requested {} MB)",
                    extended / (1024 * 1024),
                    limit / (1024 * 1024)
                );
            }
        }

        // K-1d: BSP 入口区必须在 kpti_init 之前建立 —— KPTI 用户根需要按固定
        // 高半区 VA 映射 GDT/TSS/entry stack/trampoline stack 与 SyscallPerCpu。
        // 入口区页表页由 PMM 分配，直射区使其在 VMM init 期可写。
        #[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
        assert!(
            crate::privileged::arch::x86_64::gdt::prepare_entry_area(0),
            "[K-1d] BSP entry area allocation failed"
        );

        // P1 C7: KPTI 实际页表隔离 — 分配 USER_PML4 并逐页装配入口依赖面
        // (KPTI-08 起不再复制内核高半区; 未激活时退化为整段复制)。
        // 完整功能需要汇编 entry/exit trampoline, 见 kpti.rs 模块顶部文档
        if !super::kpti::kpti_is_active()
            && crate::privileged::config::KernelCapabilities::detect()
                .mem
                .kpti
        {
            // SAFETY: KERNEL_PML4 已初始化, PMM 可用, KPTI 全局状态在 init 独占
            unsafe {
                super::kpti::kpti_init(cr3);
            }
        }
    }

    /// 映射单个 4KB 页到内核页表 (`KERNEL_PML4`), 并累加映射计数.
    ///
    /// # Errors
    /// 当 VMM 未初始化 (`KERNEL_PML4` 为空) 时返回 `Err("VMM not initialized")`;
    /// 当中间页表 (PDPT/PD/PT) 分配失败时返回 `Err("Failed to allocate PDPT")` 等错误.
    pub fn map_page(
        &self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageFlags,
    ) -> Result<(), &'static str> {
        let guard = Self::acquire_lock();

        let result = Self::map_page_internal(virt, phys, flags);

        if result.is_ok() {
            self.total_maps.fetch_add(1, Ordering::Relaxed);
        }

        Self::release_lock(guard);
        result
    }

    /// 用户 1GiB 大页 fail-closed 判据 (D-1 裁定 C: 拒绝, 不引入大页池).
    ///
    /// 零用户镜像不等于放开大页安装面: 用户映射安装路径保持 4K 粒度, 1GiB
    /// 叶会绕过既定的独立大页池路线. 自 D-1 起在安装面显式拒绝 (见
    /// `map_page_in_table_locked`; 本判据是 API 契约锁, 拦截未来的
    /// 1GiB 安装入口). aarch64 无 kview, 不适用 (EL1 视图直接镜像块描述符).
    ///
    /// # Errors
    /// `size_type` 为 [`PageSize::Size1G`] 且 `virt` 落在用户半区 (`PML4[0..255]`)
    /// 时返回 `Err`; 其余情形 `Ok`.
    pub fn reject_user_1g_huge(virt: VirtAddr, size_type: PageSize) -> Result<(), &'static str> {
        if size_type == PageSize::Size1G && virt.pml4_idx() < 256 {
            Err("user 1GiB huge pages are rejected (D-1 fail-closed)")
        } else {
            Ok(())
        }
    }

    /// 映射大页 (2MB/1GB, 或退回 4KB) 到内核页表, 并累加映射计数.
    ///
    /// # Errors
    /// 当 `virt` 落在用户半区且 `size_type` 为 1GiB 时返回
    /// `Err("user 1GiB huge pages are rejected (D-1 fail-closed)")`
    /// (见 [`Self::reject_user_1g_huge`]);
    /// 当 `virt`/`phys` 未按 `size_type` 对齐时返回 `Err("Address not aligned for huge page")`;
    /// 其余错误同 `map_page` (VMM 未初始化或中间页表分配失败);
    /// 2MB/1GB 映射在对应目录条目已被拆分为页表时也会返回 `Err`.
    pub fn map_huge_page(
        &self,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageFlags,
        size_type: PageSize,
    ) -> Result<(), &'static str> {
        Self::reject_user_1g_huge(virt, size_type)?;
        if !size_type.is_aligned(virt.0) || !size_type.is_aligned(phys.0) {
            return Err("Address not aligned for huge page");
        }

        let guard = Self::acquire_lock();

        let mut flags = flags;
        flags.insert(PageFlags::HUGE_PAGE);

        let result = match size_type {
            PageSize::Size2M => Self::map_2mb_page(virt, phys, flags),
            PageSize::Size1G => Self::map_1gb_page(virt, phys, flags),
            PageSize::Size4K => Self::map_page_internal(virt, phys, flags),
        };

        if result.is_ok() {
            self.total_maps.fetch_add(1, Ordering::Relaxed);
        }

        Self::release_lock(guard);
        result
    }

    /// 拆除内核页表中的单页翻译 (含 4KB / 2MB / 1GB 三种形态) 并触发远程 TLB 失效.
    ///
    /// 内核高半区 (`PML4[256..511]`) 受 fail-closed 保护, 命中即跳过.
    pub fn unmap_page(&self, virt: VirtAddr) {
        let guard = Self::acquire_lock();

        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            Self::release_lock(guard);
            return;
        }

        // SAFETY: pml4_base = CR3 value, KERNEL_BASE offset produces valid kernel VA
        let pml4_virt = PhysAddr(pml4_base).to_virt();

        // 安全门: 内核高半区防护
        // 禁止修改 PML4[256..511] (kernel high half).
        // 内核高半区翻译只由内核自身/KPTI 入口依赖面装配 (KPTI-08 后为逐页映射,
        // 不再与用户页表共享下层表页), 用户态页表修改路径无正当理由触碰该区间;
        // 触碰即破坏隔离边界或以错误语义改写内核翻译 ⇒ fail-closed 跳过.
        if virt.pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] unmap_page: skip kernel-half virt={:#X} pml4_idx={}",
                virt.0,
                virt.pml4_idx()
            );
            Self::release_lock(guard);
            return;
        }

        // SAFETY: VMM_LOCK held. Page table walk with present-bit guards at each level.
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;

            let pml4e = &*pml4.add(virt.pml4_idx());

            if !pml4e.is_present() {
                Self::release_lock(guard);
                return;
            }

            // SAFETY: pml4e.frame() is present & valid frame; phys_to_virt gives kernel VA
            let pdpt = pml4e.frame().to_virt().0 as *mut PageTableEntry;
            let pdpte = &*pdpt.add(virt.pdpt_idx());

            if !pdpte.is_present() {
                Self::release_lock(guard);
                return;
            }

            if pdpte.is_huge() {
                // 1GB 页: 直接清空 PDPT 项
                (*pdpt.add(virt.pdpt_idx())).set_value(0);
                // 拆除既有翻译 ⇒ 远程核可能缓存旧条目, 必须远程失效
                Self::flush_tlb_remote(pml4_base, virt.0);
            } else {
                // SAFETY: pdpte.frame() valid; present && !huge → points to PD
                let pd = pdpte.frame().to_virt().0 as *mut PageTableEntry;
                let pde = &*pd.add(virt.pd_idx());

                if !pde.is_present() {
                    Self::release_lock(guard);
                    return;
                }

                if pde.is_huge() {
                    (*pd.add(virt.pd_idx())).set_value(0);
                    // 拆除既有翻译 ⇒ 远程核可能缓存旧条目, 必须远程失效
                    Self::flush_tlb_remote(pml4_base, virt.0);
                } else {
                    // SAFETY: pde.frame() valid; present && !huge → points to PT
                    let pt = pde.frame().to_virt().0 as *mut PageTableEntry;
                    (*pt.add(virt.pt_idx())).set_value(0);
                    // 拆除既有翻译 ⇒ 远程核可能缓存旧条目, 必须远程失效
                    Self::flush_tlb_remote(pml4_base, virt.0);
                }
            }
        }

        self.total_unmaps.fetch_add(1, Ordering::Relaxed);
        Self::release_lock(guard);
    }

    /// 修改虚拟页的保护属性 (mprotect 核心实现)
    ///
    /// 遍历四级页表找到 PTE, 修改 R/W/U/NX 位, 然后 flush TLB.
    /// 如果页不存在, 静默跳过 (mprotect 对未映射页无操作).
    pub fn protect_page(virt: VirtAddr, new_flags: PageFlags) {
        let guard = Self::acquire_lock();

        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            Self::release_lock(guard);
            return;
        }

        // SAFETY: pml4_base = CR3 value, KERNEL_BASE offset produces valid kernel VA
        let pml4_virt = PhysAddr(pml4_base).to_virt();

        // 安全门: 内核高半区防护
        // 禁止修改 PML4[256..511] (kernel high half).
        // 内核高半区翻译只由内核自身/KPTI 入口依赖面装配, 用户态页表修改路径
        // 无正当理由触碰该区间 ⇒ fail-closed 跳过.
        if virt.pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] protect_page: skip kernel-half virt={:#X} pml4_idx={}",
                virt.0,
                virt.pml4_idx()
            );
            Self::release_lock(guard);
            return;
        }

        // SAFETY: VMM_LOCK held. Page table walk with present-bit guards at each level.
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;
            let pml4e = &*pml4.add(virt.pml4_idx());

            if !pml4e.is_present() {
                Self::release_lock(guard);
                return;
            }

            let pdpt = pml4e.frame().to_virt().0 as *mut PageTableEntry;
            let pdpte = &*pdpt.add(virt.pdpt_idx());

            if !pdpte.is_present() {
                Self::release_lock(guard);
                return;
            }

            if pdpte.is_huge() {
                // 1GB page: 修改 PDPT entry 的权限位
                let entry = pdpt.add(virt.pdpt_idx());
                let mut val = (*entry).value();
                // 保留物理帧地址和保留位, 仅修改权限位
                val &= !(PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                val |= new_flags.bits() & (PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                (*entry).set_value(val);
                // 权限变更 (mprotect): 远程核可能缓存旧 R/W/U/NX 位, 必须远程失效 (S-9)
                Self::flush_tlb_remote(pml4_base, virt.0);
                Self::release_lock(guard);
                return;
            }

            let pd = pdpte.frame().to_virt().0 as *mut PageTableEntry;
            let pde = &*pd.add(virt.pd_idx());

            if !pde.is_present() {
                Self::release_lock(guard);
                return;
            }

            if pde.is_huge() {
                // 2MB page: 修改 PD entry 的权限位
                let entry = pd.add(virt.pd_idx());
                let mut val = (*entry).value();
                val &= !(PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                val |= new_flags.bits() & (PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                (*entry).set_value(val);
                // 权限变更 (mprotect): 远程核可能缓存旧 R/W/U/NX 位, 必须远程失效 (S-9)
                Self::flush_tlb_remote(pml4_base, virt.0);
                Self::release_lock(guard);
                return;
            }

            // 4KB page: 修改 PT entry 的权限位
            let pt = pde.frame().to_virt().0 as *mut PageTableEntry;
            let entry = pt.add(virt.pt_idx());
            // 未建立的 PTE 必须原样跳过: 若把零值 PTE 的 present/writable/user
            // 位直接置上, 会得到"present 但物理帧为 0"的假映射 (musl pthread
            // 的 mprotect 正好覆盖尚未触碰的 TLS 页, 曾因此让 clone 的 TID
            // 回写 pin 到 pfn 0 并 EFAULT).
            if !(*entry).is_present() {
                Self::release_lock(guard);
                return;
            }
            let mut val = (*entry).value();
            val &= !(PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
            val |= new_flags.bits() & (PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
            (*entry).set_value(val);
            // 权限变更 (mprotect): 远程核可能缓存旧 R/W/U/NX 位, 必须远程失效 (S-9)
            Self::flush_tlb_remote(pml4_base, virt.0);
        }

        Self::release_lock(guard);
    }

    /// 修改**指定页表**中虚拟页的保护属性 (mprotect 显式变体)
    ///
    /// 与 [`Self::protect_page`] 的唯一区别是目标页表由调用方显式给出 (`pml4`),
    /// 而非固定为内核表 `KERNEL_PML4`. 用户地址空间的 `mprotect` 必须走此变体:
    /// 用户数据页建在**进程用户页表**上 (见 `create_user_page_table` 的说明),
    /// 两表低半区不同源, 改内核表不会影响用户页权限.
    ///
    /// 遍历四级页表找到 PTE, 修改 R/W/U/NX 位, 然后 flush TLB.
    /// 如果页不存在, 静默跳过 (mprotect 对未映射页无操作).
    pub fn protect_page_in_table(pml4: u64, virt: VirtAddr, new_flags: PageFlags) {
        if pml4 == 0 {
            return;
        }
        if virt.pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] protect_page_in_table: skip kernel-half virt={:#X} pml4_idx={}",
                virt.0,
                virt.pml4_idx()
            );
            return;
        }
        let guard = Self::acquire_lock();
        if Self::protect_page_in_table_locked(pml4, virt, new_flags) {
            Self::flush_tlb_remote(pml4, virt.0);
        }
        Self::release_lock(guard);
    }

    /// 批量修改指定页表中 `[start, end)` 范围的保护属性.
    ///
    /// 整个区间只取一次 `VMM_LOCK`, 按 2 MiB 分片清/改页表项并做本核范围
    /// `invlpg` 失效, 整段只登记一次远程 shootdown (旧逐页路径会为每页发一轮
    /// IPI). 页面未建立时跳过, 避免把零 PTE 改成假映射.
    pub fn protect_range_in_table(pml4: u64, start: VirtAddr, end: VirtAddr, new_flags: PageFlags) {
        if pml4 == 0 || end.0 <= start.0 {
            return;
        }
        let range_start = start.0 & !(PAGE_SIZE - 1);
        let range_end = end.0.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if range_end <= range_start {
            return;
        }
        let guard = Self::acquire_lock();
        let chunk_bytes = 512u64 * PAGE_SIZE;
        let mut range_va = range_start;
        let mut touched_any = false;
        while range_va < range_end {
            let boundary = (range_va & !(chunk_bytes - 1)).saturating_add(chunk_bytes);
            let chunk_end = range_end.min(boundary);
            let mut chunk_touched = false;
            let mut va = range_va;
            while va < chunk_end {
                let virt = VirtAddr(va);
                if virt.pml4_idx() >= 256 {
                    break;
                }
                if Self::protect_page_in_table_locked(pml4, virt, new_flags) {
                    chunk_touched = true;
                }
                va = va.saturating_add(PAGE_SIZE);
            }
            if chunk_touched {
                let mut flush_va = range_va;
                while flush_va < chunk_end {
                    Self::flush_tlb_local(flush_va);
                    flush_va = flush_va.saturating_add(PAGE_SIZE);
                }
                touched_any = true;
            }
            range_va = chunk_end;
        }
        if touched_any
            && crate::privileged::smp::is_enabled()
            && crate::privileged::smp::get_cpu_count() > 1
        {
            super::deferred_free::mark_remote_shootdown_for_root(pml4);
        }
        Self::release_lock(guard);
    }

    /// 在已持 `VMM_LOCK` 的临界区内修改单页权限, 不执行 TLB 失效.
    ///
    /// 返回是否实际修改了有效描述符 (未映射路径返回 false).
    fn protect_page_in_table_locked(pml4: u64, virt: VirtAddr, new_flags: PageFlags) -> bool {
        if pml4 == 0 || virt.pml4_idx() >= 256 {
            return false;
        }

        // SAFETY: pml4 是进程用户页表根物理地址; phys_to_virt 给出内核 VA.
        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: VMM_LOCK held. Page table walk with present-bit guards at each level.
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;
            let pml4e = &*pml4.add(virt.pml4_idx());

            if !pml4e.is_present() {
                return false;
            }

            let pdpt = pml4e.frame().to_virt().0 as *mut PageTableEntry;
            let pdpte = &*pdpt.add(virt.pdpt_idx());

            if !pdpte.is_present() {
                return false;
            }

            if pdpte.is_huge() {
                // 1GB page: 修改 PDPT entry 的权限位
                let entry = pdpt.add(virt.pdpt_idx());
                let mut val = (*entry).value();
                // 保留物理帧地址和保留位, 仅修改权限位
                val &= !(PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                val |= new_flags.bits() & (PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                (*entry).set_value(val);
                return true;
            }

            let pd = pdpte.frame().to_virt().0 as *mut PageTableEntry;
            let pde = &*pd.add(virt.pd_idx());

            if !pde.is_present() {
                return false;
            }

            if pde.is_huge() {
                // 2MB page: 修改 PD entry 的权限位
                let entry = pd.add(virt.pd_idx());
                let mut val = (*entry).value();
                val &= !(PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                val |= new_flags.bits() & (PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
                (*entry).set_value(val);
                return true;
            }

            // 4KB page: 修改 PT entry 的权限位
            let pt = pde.frame().to_virt().0 as *mut PageTableEntry;
            let entry = pt.add(virt.pt_idx());
            // 未建立的 PTE 必须原样跳过: 若把零值 PTE 的 present/writable/user
            // 位直接置上, 会得到"present 但物理帧为 0"的假映射 (musl pthread
            // 的 mprotect 正好覆盖尚未触碰的 TLS 页, 曾因此让 clone 的 TID
            // 回写 pin 到 pfn 0 并 EFAULT).
            if !(*entry).is_present() {
                return false;
            }
            let mut val = (*entry).value();
            val &= !(PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
            val |= new_flags.bits() & (PAGE_PRESENT | PAGE_WRITABLE | PAGE_USER | PAGE_NX);
            (*entry).set_value(val);
        }
        true
    }

    /// 在内核页表中翻译虚拟地址, 返回对应物理地址 (`None` 表示未映射).
    pub fn get_physical(virt: VirtAddr) -> Option<PhysAddr> {
        Self::get_physical_in_pml4(KERNEL_PML4.load(Ordering::Acquire), virt)
    }

    /// 在指定页表中翻译虚拟地址, 仅返回物理地址 (丢弃叶子项写位).
    ///
    /// 委托 [`Self::translate_in_pml4`], 供仅需物理地址的既有调用点使用.
    #[must_use]
    pub fn get_physical_in_pml4(pml4: u64, virt: VirtAddr) -> Option<PhysAddr> {
        Self::translate_in_pml4(pml4, virt).map(|t| t.phys)
    }

    /// 在指定页表中翻译虚拟地址, 返回物理地址与叶子项可写标志.
    ///
    /// 与 [`Self::get_physical_in_pml4`] 同一遍历逻辑, 额外透出叶子表项的写位,
    /// 供跨进程写路径判定目标页可写 (只读页拒绝写入). 未映射返回 `None`.
    #[must_use]
    pub fn translate_in_pml4(pml4: u64, virt: VirtAddr) -> Option<PageTranslation> {
        if pml4 == 0 {
            return None;
        }

        // SAFETY: pml4 is a valid PML4 physical address; phys_to_virt gives kernel VA
        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: 只读页表遍历. 在并发硬件页表遍历 (A/D 位) 下使用 volatile 读取保证正确性.
        unsafe {
            let pml4_raw = pml4_virt.0 as *const u64;
            let pml4e = pml4_raw.add(virt.pml4_idx()).read_volatile();
            if (pml4e & 1) == 0 {
                return None;
            }

            // SAFETY: pml4e present → frame bits point to valid PDPT
            let pdpt_virt = super::phys_to_virt(pml4e & 0x000F_FFFF_FFFF_F000);
            let pdpt_raw = pdpt_virt as *const u64;
            let pdpte = pdpt_raw.add(virt.pdpt_idx()).read_volatile();
            if (pdpte & 1) == 0 {
                return None;
            }

            if (pdpte & 0x80) != 0 {
                let frame = pdpte & 0x000F_FFFF_FFFF_F000;
                let offset = virt.0 & (HUGE_PAGE_1G_SIZE - 1);
                return Some(PageTranslation {
                    phys: PhysAddr(frame + offset),
                    writable: (pdpte & PAGE_WRITABLE) != 0,
                });
            }

            // SAFETY: pdpte present && !huge → valid PD pointer
            let pd_virt = super::phys_to_virt(pdpte & 0x000F_FFFF_FFFF_F000);
            let pd_raw = pd_virt as *const u64;
            let pde = pd_raw.add(virt.pd_idx()).read_volatile();
            if (pde & 1) == 0 {
                return None;
            }

            if (pde & 0x80) != 0 {
                let frame = pde & 0x000F_FFFF_FFFF_F000;
                let offset = virt.0 & (HUGE_PAGE_2M_SIZE - 1);
                return Some(PageTranslation {
                    phys: PhysAddr(frame + offset),
                    writable: (pde & PAGE_WRITABLE) != 0,
                });
            }

            // SAFETY: pde present && !huge → valid PT pointer
            let pt_page_virt = super::phys_to_virt(pde & 0x000F_FFFF_FFFF_F000);
            let pt_page_raw = pt_page_virt as *const u64;
            let pte = pt_page_raw.add(virt.pt_idx()).read_volatile();
            if (pte & 1) == 0 {
                return None;
            }

            let frame = pte & 0x000F_FFFF_FFFF_F000;
            let offset = virt.0 & (PAGE_SIZE - 1);
            Some(PageTranslation {
                phys: PhysAddr(frame + offset),
                writable: (pte & PAGE_WRITABLE) != 0,
            })
        }
    }

    /// 批量翻译连续虚拟地址范围, 输出每页物理地址 (`0` = 未映射).
    ///
    /// 以 2 MiB 页表区为粒度缓存 PT 指针, 避免逐页重走四级页表; 兼容 1 GiB /
    /// 2 MiB 大页。返回实际写入 `out` 的项数（地址回绕时提前停止）.
    #[must_use]
    pub fn get_physical_range_in_pml4(pml4: u64, va_start: u64, out: &mut [u64]) -> usize {
        if pml4 == 0 || out.is_empty() {
            return 0;
        }
        let pml4_virt = PhysAddr(pml4).to_virt();
        let mut written = 0usize;
        let mut cached_region = u64::MAX;
        let mut pt_ptr: *const u64 = core::ptr::null();
        let mut huge_size = 0u64;
        let mut huge_base = 0u64;
        let mut huge_phys = 0u64;
        // SAFETY: pml4 为非 0 有效根表物理地址; 各级表项解引用前均检查 present,
        // 索引均 & 0x1FF; 只读遍历使用 read_volatile 防并发硬件 A/D 位缓存.
        unsafe {
            let pml4_raw = pml4_virt.0 as *const u64;
            while written < out.len() {
                let Some(va) = va_start.checked_add((written as u64).saturating_mul(PAGE_SIZE))
                else {
                    break;
                };
                let virt = VirtAddr(va);
                let region = va & !(HUGE_PAGE_2M_SIZE - 1);
                let need_walk = if huge_size != 0 {
                    va < huge_base || va >= huge_base.saturating_add(huge_size)
                } else {
                    region != cached_region
                };
                if need_walk {
                    cached_region = region;
                    pt_ptr = core::ptr::null();
                    huge_size = 0;
                    let pml4e = pml4_raw.add(virt.pml4_idx()).read_volatile();
                    if (pml4e & 1) != 0 {
                        let pdpt_raw =
                            super::phys_to_virt(pml4e & 0x000F_FFFF_FFFF_F000) as *const u64;
                        let pdpte = pdpt_raw.add(virt.pdpt_idx()).read_volatile();
                        if (pdpte & 1) != 0 {
                            if (pdpte & 0x80) != 0 {
                                huge_size = HUGE_PAGE_1G_SIZE;
                                huge_base = va & !(HUGE_PAGE_1G_SIZE - 1);
                                huge_phys = pdpte & 0x000F_FFFF_FFFF_F000;
                            } else {
                                let pd_raw = super::phys_to_virt(pdpte & 0x000F_FFFF_FFFF_F000)
                                    as *const u64;
                                let pde = pd_raw.add(virt.pd_idx()).read_volatile();
                                if (pde & 1) != 0 {
                                    if (pde & 0x80) != 0 {
                                        huge_size = HUGE_PAGE_2M_SIZE;
                                        huge_base = region;
                                        huge_phys = pde & 0x000F_FFFF_FFFF_F000;
                                    } else {
                                        pt_ptr = super::phys_to_virt(pde & 0x000F_FFFF_FFFF_F000)
                                            as *const u64;
                                    }
                                }
                            }
                        }
                    }
                }
                let phys = if !pt_ptr.is_null() {
                    let pte = pt_ptr.add(virt.pt_idx()).read_volatile();
                    if (pte & 1) != 0 {
                        (pte & 0x000F_FFFF_FFFF_F000) + (va & (PAGE_SIZE - 1))
                    } else {
                        0
                    }
                } else if huge_size != 0 {
                    huge_phys + ((va - huge_base) & (huge_size - 1))
                } else {
                    0
                };
                out[written] = phys;
                written += 1;
            }
        }
        written
    }

    /// 读取 PTE 原始值 (用于 swap entry 检测)
    ///
    /// 返回 4KB 页的 PTE 原始值, 若页表层级不存在则返回 None.
    #[must_use]
    pub fn get_pte_value(pml4: u64, virt: VirtAddr) -> Option<u64> {
        if pml4 == 0 {
            return None;
        }

        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: `pml4` 已在入口判非 0, 是进程根表物理地址; `PhysAddr::to_virt` 的 HHDM 给出整页可读别名; `pml4_idx/pdpt_idx/pd_idx/pt_idx` 均 `& 0x1FF` ⇒ < 512, `add`/`read_volatile` 不越页.
        unsafe {
            let pml4_raw = pml4_virt.0 as *const u64;
            let pml4e = pml4_raw.add(virt.pml4_idx()).read_volatile();
            if (pml4e & 1) == 0 {
                return None;
            }

            let pdpt_virt = super::phys_to_virt(pml4e & 0x000F_FFFF_FFFF_F000);
            let pdpt_raw = pdpt_virt as *const u64;
            let pdpte = pdpt_raw.add(virt.pdpt_idx()).read_volatile();
            if (pdpte & 1) == 0 || (pdpte & 0x80) != 0 {
                return None;
            }

            let pd_virt = super::phys_to_virt(pdpte & 0x000F_FFFF_FFFF_F000);
            let pd_raw = pd_virt as *const u64;
            let pde = pd_raw.add(virt.pd_idx()).read_volatile();
            if (pde & 1) == 0 || (pde & 0x80) != 0 {
                return None;
            }

            let pt_page_virt = super::phys_to_virt(pde & 0x000F_FFFF_FFFF_F000);
            let pt_page_raw = pt_page_virt as *const u64;
            let pte = pt_page_raw.add(virt.pt_idx()).read_volatile();

            Some(pte)
        }
    }

    /// 直接写入 PTE 原始值 (用于 swap 替换)
    ///
    /// 沿 PML4→PDPT→PD→PT 找到最终 PTE, 写入 `raw_pte` 后 TLB flush.
    /// 与 `map_page_in_table` 的区别: 接受任意 raw PTE (含 swap entry, 即将 present=0).
    /// 若任意中间层缺失 (P 位=0), 静默返回 (不创建中间页表, swap-out 不应触发缺中间页).
    pub fn set_pte_value(pml4: u64, virt: VirtAddr, raw_pte: u64) {
        if pml4 == 0 {
            return;
        }

        let guard = Self::acquire_lock();
        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: VMM_LOCK held; 四级页表查找 PTE 并直接写入
        unsafe {
            let pml4_raw = pml4_virt.0 as *const u64;
            let pml4e = pml4_raw.add(virt.pml4_idx()).read_volatile();
            if (pml4e & 1) == 0 {
                Self::release_lock(guard);
                return;
            }

            let pdpt_virt = super::phys_to_virt(pml4e & 0x000F_FFFF_FFFF_F000);
            let pdpt_raw = pdpt_virt as *const u64;
            let pdpte = pdpt_raw.add(virt.pdpt_idx()).read_volatile();
            if (pdpte & 1) == 0 || (pdpte & 0x80) != 0 {
                Self::release_lock(guard);
                return;
            }

            let pd_virt = super::phys_to_virt(pdpte & 0x000F_FFFF_FFFF_F000);
            let pd_raw = pd_virt as *const u64;
            let pde = pd_raw.add(virt.pd_idx()).read_volatile();
            if (pde & 1) == 0 || (pde & 0x80) != 0 {
                Self::release_lock(guard);
                return;
            }

            let pt_page_virt = super::phys_to_virt(pde & 0x000F_FFFF_FFFF_F000);
            let pt_page_ptr = (pt_page_virt as *mut u64).add(virt.pt_idx());
            pt_page_ptr.write_volatile(raw_pte);

            // 替换既有翻译 (swap-in/out 改写 PTE): 远程核可能缓存旧条目, 必须远程失效 (S-9)
            Self::flush_tlb_remote(pml4, virt.0);
        }

        Self::release_lock(guard);
    }

    /// 切换 CR3 指向的页表 (加载新 PML4).
    pub fn switch_page_table(pml4: u64) {
        // SAFETY: pml4 must point to a valid PML4 table; CR3 write is privileged
        unsafe {
            Self::write_cr3(pml4);
        }
    }

    /// 创建新的用户进程页表: 装配内核"入口依赖面"必需页 (KPTI 激活时逐页显式映射,
    /// 未激活时退化为复制内核高半区), 低半区留待用户地址空间按需映射.
    ///
    /// # Panics
    /// 正常情况下不会 panic; 唯一存在的 unwrap 是
    /// `u64::from_le_bytes(buf[2..10].try_into().unwrap())`, 由于切片长度恒为 8 字节,
    /// 该 unwrap 实际不会触发 panic.
    pub fn create_user_page_table(&self) -> Option<u64> {
        let pmm = get_pmm();
        let pml4_phys = pmm.alloc_page()?;

        let pml4_virt = pml4_phys.to_virt();
        // SAFETY: pml4_phys 刚由 PMM alloc_page 分配, 尚未写入任何上级页表项、也未
        // 加载进 CR3, 故硬件 walker 与其它核都到不了它, 本核独占初始化;
        // to_virt 的 KERNEL_BASE 直射映射覆盖全部物理内存 ⇒ 整页可写.
        // 指针已 cast 为 *mut u8, write_bytes 按字节计数清 PAGE_SIZE (不是 8 页).
        unsafe {
            core::ptr::write_bytes(
                pml4_virt.0 as *mut u8,
                0,
                crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            );
        }

        let kernel_pml4 = KERNEL_PML4.load(Ordering::Acquire);

        // 装配内核映射 (KPTI-08 统一入口):
        // - KPTI 激活: 逐页装配"入口依赖面"必需内核页 (不再复制高半区整段别名);
        // - KPTI 未激活: 退化为复制 `KERNEL_PML4[256..511]` (无隔离语义不变).
        //
        // 入口代码 (`enter_user_asm` / `isr_common` / `irq_common` / `syscall_entry` /
        // KPTI 出口 stub) 在 CR3 切到本页表后仍需取指, 且切换前要访问
        // KERNEL_ROOT_SAVE / SyscallPerCpu / IDT / GDT 头区 / 各栈顶页 ⇒ 这些页必须在
        // **每进程页表**中同样映射 (`kpti_init` 只覆盖共享模板). 不映射会导致 Ring 3
        // 下首个时钟中断在 `irq_common` 写 `user_cr3` 时 #PF → Double Fault → 死锁.
        //
        // 低半部分 (PML4[0..256]) 保持全零: enter_user 在高半部分内核地址中切换
        // CR3, 不依赖低半部分映射; 用户进程的 ELF 段由加载器按需映射, 不应继承
        // 内核恒等映射.
        //
        // 每任务的内核栈顶页**不再**在此装配, 也不再随任务切换追加:
        // B 批起 TSS.RSP0 固定指向 per-CPU entry stack, 用户态中断/异常帧先落
        // 入口栈再由入口汇编搬到任务栈; 用户出口在 per-CPU trampoline 栈重建
        // iretq 帧. 任务内核栈只经内核根可达, 不出现在用户页表.
        //
        // SAFETY: pml4_phys 由 PMM 分配并已清零; boot/进程创建路径, 无并发修改本页表.
        unsafe {
            crate::privileged::mm::kpti::assemble_kernel_half(pml4_phys.as_u64(), kernel_pml4);
        }

        let guard = Self::acquire_lock();

        let idx = self.find_free_user_slot();
        if idx < MAX_USER_PAGE_TABLES {
            // SAFETY: VMM_LOCK held; exclusive access to user_tables via UnsafeCell
            unsafe {
                let tables = &mut *self.user_tables.get();
                tables[idx].pml4_phys = pml4_phys.as_u64();
                tables[idx].in_use = true;
            }
            self.user_table_count.fetch_add(1, Ordering::Relaxed);
        }
        // 忽略理由：注册表满时根保持未登记, 后续修改按全在线核 shootdown fail-closed 回退.
        let _ = crate::privileged::smp::tlb_active::register_root(pml4_phys.as_u64());

        Self::release_lock(guard);

        // GDT / IDT / TSS 头区 / 各栈顶页的内核映射已由上方 `assemble_kernel_half`
        // 统一装配 (KPTI 激活时逐页; 未激活时由复制的高半区条目覆盖), 故此前紧跟
        // 其后的内联映射块 (sgdt/sidt/get_tss_base + 逐页 map_page_in_table + RSP0
        // 的 USER 映射) 已整体删除 —— 它与 `map_kpti_data_pages` 的映射面重复, 且
        // `get_tss_base` 依赖 TSS 描述符的运行时读取 (在 `create_user_page_table`
        // 早于 `gdt_init` 的时序下不可用). B 批起 TSS.RSP0 固定指向 per-CPU
        // entry stack, 每任务内核栈顶页不再映射进用户页表.

        Some(pml4_phys.as_u64())
    }

    /// 映射单个页 —— **自持 `VMM_LOCK` 变体**
    ///
    /// 语义与锁序约束见 `Self::map_page_in_table_locked`; 本入口只负责加/解锁,
    /// 供不持 `VMM_LOCK` 的路径使用。已持锁的路径必须直接用
    /// `Self::map_page_in_table_locked`, 否则构成递归加锁 (`VMM_LOCK` 非重入)。
    pub fn map_page_in_table(pml4: u64, virt: VirtAddr, phys: PhysAddr, flags: PageFlags) {
        let guard = Self::acquire_lock();
        Self::map_page_in_table_locked(pml4, virt, phys, flags);
        Self::release_lock(guard);
    }

    /// 映射单个页 —— **要求调用方已持 `VMM_LOCK`**
    ///
    /// 完整 4 级页表遍历 (按需创建中间级), 写入叶项并按"是否替换既有映射"决定
    /// 本地/远程 TLB 失效。`flush_tlb_remote` 只置位"本临界区需远程失效"标志,
    /// 实际代发布与定向 IPI 在 `release_lock` 出口统一进行, 故本函数可安全用于
    /// 持锁路径 (如 COW fault 的判定-映射原子化)。
    pub(crate) fn map_page_in_table_locked(
        pml4: u64,
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageFlags,
    ) {
        if pml4 == 0 {
            return;
        }

        // 安全门 1: 内核高半区防护
        // 禁止修改 PML4[256..511] (kernel high half).
        // 该区间在进程用户页表中只由 KPTI 入口依赖面装配 (KPTI-08 后为逐页映射,
        // 不再共享下层表页), 用户态映射路径在此处 map 会以错误的权限/语义改写
        // 装配面 ⇒ fail-closed 跳过.
        // user half (PML4[0..255]) 不在此限制内, 由 user 自己的 PDPT/PD 承载.
        if virt.pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] map_page_in_table: skip kernel-half virt={:#X} pml4_idx={}",
                virt.0,
                virt.pml4_idx()
            );
            return;
        }

        // SAFETY: pml4 is a valid PML4 address; VMM_LOCK held
        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: 完整 4 级页表遍历与按需创建.
        // VMM_LOCK 串行化所有页表修改.
        unsafe {
            let pml4_ptr = pml4_virt.0 as *mut PageTableEntry;

            let (pdpt, split_pdpt) =
                Self::get_or_create_table_entry(pml4_ptr.add(virt.pml4_idx()), true, 0);
            if pdpt.is_null() {
                return;
            }

            let (pd, split_pd) =
                Self::get_or_create_table_entry(pdpt.add(virt.pdpt_idx()), true, HUGE_PAGE_2M_SIZE);
            if pd.is_null() {
                return;
            }

            let (pt, split_leaf) =
                Self::get_or_create_table_entry(pd.add(virt.pd_idx()), true, PAGE_SIZE);
            if pt.is_null() {
                crate::klog_boot_info!(
                    "[VMM] map_page_in_table: failed to get/create PT for {:#x}",
                    virt.0
                );
                return;
            }

            if flags.contains(PageFlags::USER) {
                // SAFETY: ptr.add(idx) stays within the 512-entry table.
                // 此处 pml4_idx < 256 (上方门检查保证), pdpt/PD 是 user 自己的页表,
                // 不与 kernel 共享 (低半区从不共享), 设 USER 位安全.
                (*pml4_ptr.add(virt.pml4_idx())).set_user(true);
                (*pdpt.add(virt.pdpt_idx())).set_user(true);
                (*pd.add(virt.pd_idx())).set_user(true);
            }

            let pte = &mut *pt.add(virt.pt_idx());
            let leaf_was_present = pte.is_present();
            pte.set_frame(phys);
            pte.set_flags(flags);

            // 判定"本次写入是否为替换" (叶项原本存在 / 本次拆分了巨页) ⇒ 远程失效;
            // 纯新建 (用户地址空间该 VA 首次映射, 或进程页表首次建立中间级) ⇒ 仅本核 (S-9).
            if split_pdpt || split_pd || split_leaf || leaf_was_present {
                Self::flush_tlb_remote(pml4, virt.0);
            } else {
                Self::flush_tlb_local(virt.0);
            }
        }

        // K-1c 起 per-process kview 已退役; 全局根不含用户条目, 没有第二份镜像需要同步.
    }

    /// 在指定页表中拆除单页翻译并触发远程失效; `pml4 == 0` 为空操作.
    ///
    /// 内核高半区受 fail-closed 保护, 命中即跳过.
    pub fn unmap_page_in_table(&self, pml4: u64, virt: VirtAddr) {
        if pml4 == 0 {
            return;
        }
        if virt.pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] unmap_page_in_table: skip kernel-half virt={:#X} pml4_idx={}",
                virt.0,
                virt.pml4_idx()
            );
            return;
        }
        let guard = Self::acquire_lock();
        let mut batch = super::RangeReleaseBatch::new();
        if Self::unmap_page_in_table_locked(pml4, virt, &mut batch) {
            Self::flush_tlb_local(virt.0);
            batch.release_after_flush();
            self.total_unmaps.fetch_add(1, Ordering::Relaxed);
            if crate::privileged::smp::is_enabled() && crate::privileged::smp::get_cpu_count() > 1 {
                super::deferred_free::mark_remote_shootdown_for_root(pml4);
            }
        }
        Self::release_lock(guard);
    }

    /// 在指定页表中批量拆除 `[start, end)` 范围内的翻译.
    ///
    /// 整个区间只取一次 `VMM_LOCK`, 按 2 MiB 页表分片处理: 每片清页表项并暂存
    /// 待释放帧, 本核范围 TLB 失效后再结算延迟释放; 整段只登记一次远程
    /// shootdown, 避免旧逐页路径对 3 MiB 映射产生 768 次锁/远程 IPI.
    pub fn unmap_range_in_table(&self, pml4: u64, start: VirtAddr, end: VirtAddr) {
        if pml4 == 0 || end.0 <= start.0 {
            return;
        }
        let range_start = start.0 & !(PAGE_SIZE - 1);
        let range_end = end.0.saturating_add(PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        if range_end <= range_start {
            return;
        }

        let guard = Self::acquire_lock();
        let chunk_bytes = 512u64 * PAGE_SIZE;
        let mut range_va = range_start;
        let mut processed_total = 0u64;
        while range_va < range_end {
            let boundary = (range_va & !(chunk_bytes - 1)).saturating_add(chunk_bytes);
            let chunk_end = range_end.min(boundary);
            let mut batch = super::RangeReleaseBatch::new();
            let mut chunk_touched = false;
            let mut va = range_va;
            while va < chunk_end {
                let virt = VirtAddr(va);
                if virt.pml4_idx() >= 256 {
                    break;
                }
                if Self::unmap_page_in_table_locked(pml4, virt, &mut batch) {
                    chunk_touched = true;
                    processed_total = processed_total.saturating_add(1);
                }
                va = va.saturating_add(PAGE_SIZE);
            }
            if chunk_touched {
                let mut flush_va = range_va;
                while flush_va < chunk_end {
                    Self::flush_tlb_local(flush_va);
                    flush_va = flush_va.saturating_add(PAGE_SIZE);
                }
                batch.release_after_flush();
            }
            range_va = chunk_end;
        }

        if processed_total > 0 {
            self.total_unmaps
                .fetch_add(processed_total, Ordering::Relaxed);
            if crate::privileged::smp::is_enabled() && crate::privileged::smp::get_cpu_count() > 1 {
                super::deferred_free::mark_remote_shootdown_for_root(pml4);
            }
        }
        Self::release_lock(guard);
    }

    /// 在已持 `VMM_LOCK` 的临界区内拆单页, 不执行 TLB 失效也不立即归还帧.
    ///
    /// 返回是否到达有效叶子/表项并完成拆除 (与旧单页路径的 flush/计数判据一致).
    /// 用户数据帧与变空的页表帧先暂存 `batch`, 由调用方在本批本核 TLB 失效后
    /// 统一结算 (`release_after_flush`), 避免在陈旧翻译仍可达时写延迟链节点.
    fn unmap_page_in_table_locked(
        pml4: u64,
        virt: VirtAddr,
        batch: &mut super::RangeReleaseBatch,
    ) -> bool {
        if pml4 == 0 || virt.pml4_idx() >= 256 {
            return false;
        }

        // SAFETY: pml4 = process CR3 value. phys_to_virt gives valid kernel VA.
        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: 各级带存在位保护的只读页表遍历.
        // VMM_LOCK 串行化所有页表修改.
        let processed = unsafe {
            let pml4_tbl = pml4_virt.0 as *mut PageTableEntry;

            // SAFETY: pml4_tbl.add(idx) stays within the 4KB PML4 page
            let pml4e = &*pml4_tbl.add(virt.pml4_idx());

            if pml4e.is_present() {
                // SAFETY: pml4e.frame() is present & valid frame; phys_to_virt gives kernel VA
                let pdpt = pml4e.frame().to_virt().0 as *mut PageTableEntry;
                let pdpte = &*pdpt.add(virt.pdpt_idx());

                if !pdpte.is_present() {
                    false
                } else if pdpte.is_huge() {
                    // 1GB 页: 直接清空 PDPT 项
                    (*pdpt.add(virt.pdpt_idx())).set_value(0);
                    true
                } else {
                    // SAFETY: pdpte.frame() valid; present && !huge → points to PD
                    let pd = pdpte.frame().to_virt().0 as *mut PageTableEntry;
                    let pde = &*pd.add(virt.pd_idx());

                    if !pde.is_present() {
                        false
                    } else if pde.is_huge() {
                        // 2MB 页: 直接清空 PDE 项
                        (*pd.add(virt.pd_idx())).set_value(0);
                        true
                    } else {
                        // SAFETY: pde.frame() valid; present && !huge → points to PT
                        let pt = pde.frame().to_virt().0 as *mut PageTableEntry;
                        let pt_idx = virt.pt_idx();
                        // SAFETY: pt_idx 在 4KB PT 页范围内
                        let old_pte = (*pt.add(pt_idx)).value();
                        (*pt.add(pt_idx)).set_value(0);

                        // §8.1 规则 3: 拆除 USER leaf 即注销该映射持有的一份帧引用,
                        // 归零才延迟释放. **必须过滤 USER 位**: KPTI 入口依赖面的
                        // supervisor 页 (GDT/IDT/TSS/IST/trampoline/内核栈顶) 以
                        // PRESENT|WRITABLE (无 USER) 逐页映射进每个用户页表, 这些页的
                        // 物理帧归内核所有, 参与计数会被计入零 → 误释放内核页;
                        // 设备/MMIO 映射的 pfn 越界, frame_dec 侧 fail-closed 拒绝.
                        if old_pte & PAGE_PRESENT != 0 && old_pte & PAGE_USER != 0 {
                            batch.push_data(old_pte & 0x000F_FFFF_FFFF_F000);
                        }

                        // 摘除空的中间页表 (帧延迟到 TLB 失效后再归还).
                        if Self::is_table_empty(pt) {
                            let pt_phys = pde.frame().as_u64();
                            (*pd.add(virt.pd_idx())).set_value(0);
                            batch.push_table(pt_phys);

                            if Self::is_table_empty(pd) {
                                let pd_frame_phys = pdpte.frame().as_u64();
                                (*pdpt.add(virt.pdpt_idx())).set_value(0);
                                batch.push_table(pd_frame_phys);

                                if Self::is_table_empty(pdpt) {
                                    let pdpt_phys = pml4e.frame().as_u64();
                                    (*pml4_tbl.add(virt.pml4_idx())).set_value(0);
                                    batch.push_table(pdpt_phys);
                                }
                            }
                        }
                        true
                    }
                }
            } else {
                false
            }
        };

        // K-1c 起 per-process kview 已退役; 全局根不含用户条目, 没有第二份镜像需要同步.
        processed
    }

    /// 把指定 CPU 的 entry area 入口页补映射进所有现存用户根（AP 热插拔）。
    ///
    /// K-1d：AP 入口区在 SIPI 前分配；若此时已有用户根，必须逐份补映射，否则该
    /// CPU 上的用户态中断/syscall 入口按固定 VA 取 GDT/TSS/栈时 #PF。
    ///
    /// 本函数只改页表，**不负责 TLB 失效**；调用方（`gdt::alloc_ap_gdt`）必须在
    /// 返回后发布一次 entry area VA 范围的跨核失效。原因：同一 VA 同时出现在内核
    /// 根与多份用户根，入口页可能被不同 PCID 缓存，且其它在线核可能已缓存该 VA
    /// 的非 present 中间项；单靠本核 invlpg 不足以覆盖。
    pub fn map_entry_area_in_all_user_roots(&self, cpu: u32) {
        #[cfg(feature = "host-test")]
        {
            let _ = (self, cpu);
        }
        #[cfg(not(feature = "host-test"))]
        {
            let guard = Self::acquire_lock();
            // SAFETY: VMM_LOCK 独占 user_tables 与所有用户页表修改.
            unsafe {
                let tables = &*self.user_tables.get();
                for table in tables.iter().filter(|t| t.in_use) {
                    super::kpti::map_entry_area_in_user_pml4(table.pml4_phys, cpu);
                }
            }
            Self::release_lock(guard);
        }
    }

    /// 销毁指定用户页表: 拆除映射并延迟释放其占用的页帧; `pml4 == 0` 为空操作.
    pub fn destroy_page_table(&self, pml4: u64) {
        if pml4 == 0 {
            return;
        }

        // 埋点基线: 与函数末尾的差值为本次调用真正送入延迟释放链的帧数.
        let admitted_before = super::deferred_free::admitted();

        let guard = Self::acquire_lock();

        // SAFETY: pml4 valid; VMM_LOCK held
        let pml4_virt = PhysAddr(pml4).to_virt();

        // SAFETY: 遍历 4 级释放页表.
        // 仅用户空间项 (0..255); 内核项由内核自身/KPTI 入口依赖面装配, 本函数不动.
        //
        // 帧持有计数处理 (现由 PMM 计数面承载, 原 COW_REFS 已删除, 契约见
        // docs/plan/archive/cr3-lifetime-ownership.md §8.1 文档的计数规则):
        // fork 时 clone_user_page_table_cow_inner 对每个被共享的物理页 frame_inc,
        // 每个 USER leaf 持有其帧一份引用。拆除整表即逐 leaf frame_dec, 归零才
        // defer_free。若子进程立即 exit 且未触发 COW fault, 该帧就此归还而不泄漏。
        // 锁序: VMM_LOCK 已持有, frame_dec 内部取 PMM 锁 (VMM → PMM 单向);
        // 禁止倒置 — 即禁止先取 PMM 锁再取 VMM_LOCK.
        //
        // 每张 PT 的 512 个 leaf 先收集到定长批次, 再以单次 PMM 锁批量注销;
        // 单批容量与页表项数严格相等, 不会溢出.
        let mut data_frames = [PhysAddr(0); super::RANGE_UNMAP_PAGE_CAP];
        // SAFETY: VMM_LOCK 已持有, pml4/pdpt/pd/pt 指针均由已校验的 present
        // 页表描述符物理帧经 to_virt 得到, 遍历边界限定在 4 KiB 页表内 512 项.
        unsafe {
            let pml4_ptr = pml4_virt.0 as *mut PageTableEntry;

            for i in 0..256usize {
                // SAFETY: pml4_ptr.add(i) within the 4KB PML4 page
                let pml4e = &*pml4_ptr.add(i);

                if pml4e.is_present() {
                    let pdpt_phys = pml4e.frame().as_u64();
                    let pdpt_virt = PhysAddr(pdpt_phys).to_virt();
                    let pdpt = pdpt_virt.0 as *mut PageTableEntry;

                    for j in 0..512usize {
                        // SAFETY: pdpt.add(j) within the 4KB PDPT page
                        let pdpte = &*pdpt.add(j);

                        if pdpte.is_present() && !pdpte.is_huge() {
                            let pd_phys = pdpte.frame().as_u64();
                            let pd_virt = PhysAddr(pd_phys).to_virt();
                            let pd = pd_virt.0 as *mut PageTableEntry;

                            for k in 0..512usize {
                                // SAFETY: pd.add(k) within the 4KB PD page
                                let pde = &*pd.add(k);

                                if pde.is_present() && !pde.is_huge() {
                                    let pt_table_phys = pde.frame().as_u64();
                                    let pt_table_virt = PhysAddr(pt_table_phys).to_virt();
                                    let pt = pt_table_virt.0 as *mut PageTableEntry;

                                    // 遍历 leaf PTE 释放用户数据物理页 (仅 4KB USER 页).
                                    //
                                    // §8.1 规则 3: 每个 USER leaf 持有其帧一份引用 ⇒ 拆除即
                                    // frame_dec, 归零才延迟释放. **必须过滤 USER 位**:
                                    // KPTI 入口依赖面的 supervisor 页 (GDT/IDT/TSS/IST/
                                    // trampoline/内核栈顶) 以 PRESENT|WRITABLE (无 USER)
                                    // 逐页映射进每个用户页表, 这些页的物理帧归内核所有,
                                    // 若参与计数会被计入零 → 误释放内核页.
                                    let mut data_count = 0usize;
                                    for l in 0..512usize {
                                        // SAFETY: pt.add(l) within the 4KB PT page
                                        let pte = &*pt.add(l);
                                        if pte.is_present() && pte.is_user() {
                                            data_frames[data_count] = pte.frame();
                                            data_count += 1;
                                        }
                                    }
                                    super::release_data_frames_locked(
                                        &mut data_frames[..data_count],
                                    );

                                    super::release_table_frame_locked(PhysAddr(pt_table_phys));
                                }
                            }

                            super::release_table_frame_locked(PhysAddr(pd_phys));
                        }
                    }

                    super::release_table_frame_locked(PhysAddr(pdpt_phys));
                }
            }

            super::release_table_frame_locked(PhysAddr(pml4));
        }

        // SAFETY: VMM_LOCK held; only mutation is clearing user_tables slot
        let tables = unsafe { &mut *self.user_tables.get() };
        for table in &mut tables[..MAX_USER_PAGE_TABLES] {
            if table.pml4_phys == pml4 && table.in_use {
                table.in_use = false;
                table.pml4_phys = 0;
                self.user_table_count.fetch_sub(1, Ordering::Relaxed);
                break;
            }
        }

        // 拆除地址空间页表即移除映射, 且上述帧已进入延迟释放队列: 若在线他核仍持有
        // 经陈旧映射缓存的 TLB 项, 帧被重分配后他核可能访问到他人占用的物理页.
        // 故必须登记"需远程失效", 由 release_lock 出临界区后先发布新代 + 定向 IPI,
        // 待全部在线核追平该代 (即均已彻底失效 TLB) 后再真正释放这些帧.
        // (本函数唯一早退在 acquire_lock 之前, 到此必已拆除映射.)
        if crate::privileged::smp::is_enabled() && crate::privileged::smp::get_cpu_count() > 1 {
            super::deferred_free::mark_remote_shootdown_for_root(pml4);
        }
        crate::privileged::smp::tlb_active::unregister_root(pml4);

        Self::release_lock(guard);

        // 埋点 (见 docs/plan/archive/tlb-shootdown-epoch.md S-10): "销毁路径是否被走到" 是释放
        // 覆盖判别的第一分位 —— 整轮日志无本行 ⇒ 进程从未被回收 (`Process::drop` 未运行),
        // 而非"帧入链但代未追平". 本行 `deferred_in_call=0` 则说明走到了但无可延迟帧.
        crate::klog_info!(
            Memory,
            "[VMM] destroy_page_table: cr3={:#X} deferred_in_call={}",
            pml4,
            super::deferred_free::admitted() - admitted_before
        );
    }

    /// P8 取证: 返回 `virt` 四级页表的帧地址 `[pml4, pdpt, pd, pt]`.
    ///
    /// 只读遍历, 不取 `VMM_LOCK`, 不改页表; 任一级缺失返回 `None`.
    #[must_use]
    pub fn debug_table_frames(pml4: u64, virt: VirtAddr) -> Option<[u64; 4]> {
        if pml4 == 0 {
            return None;
        }
        let mask = 0x000F_FFFF_FFFF_F000u64;
        // SAFETY: pml4 为用户页表物理根, 经 `PhysAddr::to_virt` 的 HHDM 恒等映射可读;
        // `pml4_idx()` 必在 0..512, 只读一个 8 字节槽位, 不越页.
        let pml4e = unsafe {
            (PhysAddr(pml4).to_virt().0 as *const u64)
                .add(virt.pml4_idx())
                .read_volatile()
        };
        if pml4e & 1 == 0 || pml4e & 0x80 != 0 {
            return None;
        }
        let pdpt = pml4e & mask;
        // SAFETY: `pdpt` 取自 present 且非大页的 PML4 项, 是有效页表帧; 索引在
        // 0..512, 只读一个槽位, 不越页.
        let pdpte = unsafe {
            (PhysAddr(pdpt).to_virt().0 as *const u64)
                .add(virt.pdpt_idx())
                .read_volatile()
        };
        if pdpte & 1 == 0 || pdpte & 0x80 != 0 {
            return None;
        }
        let pd = pdpte & mask;
        // SAFETY: `pd` 取自 present 且非大页的 PDPT 项, 是有效页表帧; 索引在
        // 0..512, 只读一个槽位, 不越页.
        let pde = unsafe {
            (PhysAddr(pd).to_virt().0 as *const u64)
                .add(virt.pd_idx())
                .read_volatile()
        };
        if pde & 1 == 0 || pde & 0x80 != 0 {
            return None;
        }
        let pt = pde & mask;
        Some([pml4 & mask, pdpt, pd, pt])
    }

    /// 返回 (映射次数, 拆除次数, 缺页次数) 统计快照.
    pub fn get_stats(&self) -> (u64, u64, u64) {
        (
            self.total_maps.load(Ordering::Relaxed),
            self.total_unmaps.load(Ordering::Relaxed),
            self.page_faults.load(Ordering::Relaxed),
        )
    }

    // ==================== 私有方法 ====================

    fn map_page_internal(
        virt: VirtAddr,
        phys: PhysAddr,
        flags: PageFlags,
    ) -> Result<(), &'static str> {
        crate::klog_boot_info!("[VMM] map_page: virt={:#X} phys={:#X}", virt.0, phys.0);

        // 安全门: 禁止在 KERNEL_PML4 中修改内核高半区页表.
        // 内核高半区 (PML4[256..511]) 由 boot.asm 建立恒等映射 (1GB),
        // 后续只允许 map_page_in_table (via user PML4) 操作 user half.
        // 此门与 map_page_in_table 中的门对称, 防止 map_page/map_huge_page
        // 间接调用本函数时分裂内核大页导致 PDE 损坏.
        if virt.pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] map_page_internal: skip kernel-half virt={:#X} pml4_idx={}",
                virt.0,
                virt.pml4_idx()
            );
            return Ok(());
        }

        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return Err("VMM not initialized");
        }

        // SAFETY: KERNEL_PML4 valid; caller holds VMM_LOCK (via map_page/map_huge_page)
        let pml4_virt = PhysAddr(pml4_base).to_virt();

        // SAFETY: Full 4-level page table walk with creation under VMM_LOCK
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;

            let (pdpt, split_pdpt) =
                Self::get_or_create_table_entry(pml4.add(virt.pml4_idx()), true, 0);
            if pdpt.is_null() {
                return Err("Failed to allocate PDPT");
            }

            let (pd, split_pd) =
                Self::get_or_create_table_entry(pdpt.add(virt.pdpt_idx()), true, HUGE_PAGE_2M_SIZE);
            if pd.is_null() {
                return Err("Failed to allocate PD");
            }

            let (pt, split_leaf) =
                Self::get_or_create_table_entry(pd.add(virt.pd_idx()), true, PAGE_SIZE);
            if pt.is_null() {
                return Err("Failed to allocate PT");
            }

            let pte = &mut *pt.add(virt.pt_idx());
            let leaf_was_present = pte.is_present();
            pte.set_frame(phys);
            pte.set_flags(flags);

            // 判定"本次写入是否为替换": 叶子项原本已存在 (覆盖), 或本次调用拆分了巨页
            // (旧巨页条目被换成下一级表指针). 二者皆否 = 纯新建 (该 VA 此前无翻译),
            // 远程核不可能缓存陈旧条目 ⇒ 只失效本核, 不登记远程需求 (S-9).
            if split_pdpt || split_pd || split_leaf || leaf_was_present {
                Self::flush_tlb_remote(pml4_base, virt.0);
            } else {
                Self::flush_tlb_local(virt.0);
            }
        }

        Ok(())
    }

    /// 在全局内核根（`KERNEL_PML4`）的固定高半区入口区槽位映射单个 4KiB 页。
    ///
    /// K-1d 专用：入口区位于 `KERNEL_BASE` 直射窗之外，不能用普通 `map_page`
    /// （高半区 fail-closed 门会静默跳过）。本函数在 `VMM_LOCK` 下手工创建下层页表，
    /// 只映射 PRESENT|WRITABLE（不设 USER），供 GDT/TSS/entry stack/trampoline
    /// stack 与 `SyscallPerCpu` 常驻。
    ///
    /// 返回 `false` 表示页表分配失败或目标 VA 已被不同物理页占用。
    #[must_use]
    pub fn map_kernel_entry_area_page(virt: u64, phys: u64) -> bool {
        let guard = Self::acquire_lock();
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            Self::release_lock(guard);
            return false;
        }
        let va = VirtAddr(virt);
        // SAFETY: KERNEL_PML4 为有效根表; VMM_LOCK 保证独占修改; 只触碰高半区
        // 入口区槽位 (PML4[256]/PDPT[4] 起), 不分裂 boot 直射大页.
        let ok = unsafe {
            let pml4 = PhysAddr(pml4_base).to_virt().0 as *mut PageTableEntry;
            let (pdpt, _) = Self::get_or_create_table_entry(pml4.add(va.pml4_idx()), true, 0);
            if pdpt.is_null() {
                false
            } else {
                let (pd, _) = Self::get_or_create_table_entry(
                    pdpt.add(va.pdpt_idx()),
                    true,
                    HUGE_PAGE_2M_SIZE,
                );
                if pd.is_null() {
                    false
                } else {
                    let (pt, _) =
                        Self::get_or_create_table_entry(pd.add(va.pd_idx()), true, PAGE_SIZE);
                    if pt.is_null() {
                        false
                    } else {
                        let pte = &mut *pt.add(va.pt_idx());
                        if pte.is_present() && pte.frame().as_u64() != phys {
                            false
                        } else {
                            pte.set_frame(PhysAddr(phys));
                            pte.set_flags(PageFlags::PRESENT | PageFlags::WRITABLE);
                            Self::flush_tlb_local(virt);
                            true
                        }
                    }
                }
            }
        };
        Self::release_lock(guard);
        ok
    }

    /// K-1e/K-1f 补: 把 runtime 全局内核根的低半区内核镜像恒等映射清零，
    /// 并物理清零 K-1e 已解除引用的 `pd_low2..pd_low4` 三页低半区 PD。
    ///
    /// 只保留 [`super::BOOT_TRAMPOLINE_BASE`] 这一页的 4KiB 恒等映射：AP 在
    /// 实模式 / MMU 关闭阶段按物理 `0x8000` 取指，SIPI 向量固定为 0x08，无法
    /// 改为高半区别名。其余低半区（含内核映像 LMA、boot 栈、boot IDT、旧
    /// 4GiB 直射低半区副本）全部清零。
    ///
    /// 根表清零后，`pdpt_low[1..]` 与 `PML4[1..256]` 已解除对 `pd_low2..pd_low4`
    /// 的引用；本函数继续经直射区把这三页物理写零。`pml4` / `pdpt_low` /
    /// `pd_low` / `pdpt_high` / `pd_high*` 是当前 runtime 根的活跃页表，不能清零。
    ///
    /// 调用前提（启动期单线程，由 `interrupt_late_init` / `kernel_test` 架构初始化
    /// 末尾保证）：
    /// 1. 当前 RSP 已在 `KERNEL_BASE + boot_stack` 高半区（boot.asm 已切换）；
    /// 2. `idt_init` 已把 IDTR.BASE 指向高半区 IDT，trampoline IDT 不再使用；
    /// 3. boot 页表已不再被任何核/`CR3` 取用（生产在 AP 上线前；`kernel_test` 在
    ///    `smp::init` 完成后）；本函数只由 BSP 单线程调用。
    ///
    /// 返回 `false` 表示根表结构不符合 boot 恒等布局（未初始化 / `PML4[0]` 非表 /
    /// 拆分 2MiB 页失败）或 boot 页表符号布局不符预期，调用方必须 fail-closed；
    /// 不得静默继续。
    #[must_use]
    pub fn retire_boot_identity_low_half() -> bool {
        let guard = Self::acquire_lock();
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            Self::release_lock(guard);
            return false;
        }

        // SAFETY: KERNEL_PML4 是有效根表；VMM_LOCK 保证独占修改；只操作低半区
        // 页表项；拆分 2MiB 页使用与普通映射相同的 PMM 分配路径。
        let ok = unsafe {
            let pml4 = PhysAddr(pml4_base).to_virt().0 as *mut PageTableEntry;
            let pml4_entry0 = &*pml4;
            if !pml4_entry0.is_present() || pml4_entry0.is_huge() {
                false
            } else {
                let pdpt = pml4_entry0.frame().to_virt().0 as *mut PageTableEntry;
                // PDPT[0] -> PD（0..1GiB）。PD[0] 是 2MiB 大页，先拆成 4KiB PT，
                // 再把除 0x8000 外的 4KiB 项清零。
                let (pd, _) = Self::get_or_create_table_entry(pdpt.add(0), true, HUGE_PAGE_2M_SIZE);
                if pd.is_null() {
                    false
                } else {
                    let (pt, _) = Self::get_or_create_table_entry(pd.add(0), true, PAGE_SIZE);
                    if pt.is_null() {
                        false
                    } else {
                        for i in 0..512 {
                            (*pt.add(i)).set_value(0);
                        }
                        let trampoline =
                            &mut *pt.add(VirtAddr(super::BOOT_TRAMPOLINE_BASE).pt_idx());
                        trampoline.set_frame(PhysAddr(super::BOOT_TRAMPOLINE_BASE));
                        trampoline.set_flags(PageFlags::PRESENT | PageFlags::WRITABLE);

                        // PD[1..] = 2MiB..1GiB；PDPT[1..] = 1GiB..4GiB；
                        // PML4[1..256] = 4GiB..128TiB。全部清为 not-present。
                        for i in 1..512 {
                            (*pd.add(i)).set_value(0);
                            (*pdpt.add(i)).set_value(0);
                        }
                        for i in 1..256 {
                            (*pml4.add(i)).set_value(0);
                        }

                        // 全量刷新本核 TLB（当前仍是 boot 根；换 CR3 会清除非全局项）。
                        Self::write_cr3(Self::read_cr3());
                        true
                    }
                }
            }
        };
        // K-1f 补: 根表已切换/低半区已清，静态 boot 页表不再被任何核取用；
        // 仅在根表清理成功时清零，布局不符则保留现场供 fail-closed 诊断。
        #[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
        if ok {
            let boot_tables_zeroed = zero_boot_low_identity_pd_tables();
            Self::release_lock(guard);
            return boot_tables_zeroed;
        }
        Self::release_lock(guard);
        ok
    }

    fn map_2mb_page(virt: VirtAddr, phys: PhysAddr, flags: PageFlags) -> Result<(), &'static str> {
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return Err("VMM not initialized");
        }

        let pml4_virt = PhysAddr(pml4_base).to_virt();

        // SAFETY: 2MB huge page mapping at PD level. VMM_LOCK held by caller.
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;

            let (pdpt, _) = Self::get_or_create_table_entry(pml4.add(virt.pml4_idx()), true, 0);
            if pdpt.is_null() {
                return Err("Failed to allocate PDPT");
            }

            // 安全门: 如果 PDPT 条目是 1GB 大页且已映射, 禁止覆盖
            // (2MB 映射到已有 1GB 页的区域需拆分该 PDPTE; 拆分只改 KERNEL_PML4 的
            //  下一级表页, 与用户页表无共享关系 (KPTI-08 后 USER_PML4 只含入口
            //  依赖面逐页映射), 但拆分会改变内核自身翻译, 仍按不变更处理.)
            let pdpte = &*pdpt.add(virt.pdpt_idx());
            if pdpte.is_present() && pdpte.is_huge() {
                // 已有 1GB 大页覆盖此范围, 无需再映射 2MB
                return Ok(());
            }

            // 上方门已令 present 的 1GB PDPTE 提前返回 ⇒ 本次不会拆分巨页, 拆分标志恒 false.
            let (pd, _) =
                Self::get_or_create_table_entry(pdpt.add(virt.pdpt_idx()), true, HUGE_PAGE_2M_SIZE);
            if pd.is_null() {
                return Err("Failed to allocate PD");
            }

            let pde = &mut *pd.add(virt.pd_idx());
            if pde.is_present() && !pde.is_huge() {
                return Err("PD entry already split to PT, cannot map 2MB page");
            }
            if pde.is_present() && pde.is_huge() {
                // 已有 2MB 映射, 不覆盖 (保持既有翻译不变)
                return Ok(());
            }
            pde.set_frame(phys);
            pde.set_flags(flags);

            // 到达此处的前提: 两条守卫已排除"PD 叶项 present"的两种情形, 且本次无巨页拆分
            // ⇒ 该 VA 此前不存在 2MB 翻译, 远程核不可能缓存陈旧条目 ⇒ 仅失效本核 (S-9).
            Self::flush_tlb_local(virt.0);
        }

        Ok(())
    }

    fn map_1gb_page(virt: VirtAddr, phys: PhysAddr, flags: PageFlags) -> Result<(), &'static str> {
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return Err("VMM not initialized");
        }

        let pml4_virt = PhysAddr(pml4_base).to_virt();

        // SAFETY: 1GB huge page mapping at PDPT level. VMM_LOCK held by caller.
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;

            let (pdpt, _) = Self::get_or_create_table_entry(pml4.add(virt.pml4_idx()), true, 0);
            if pdpt.is_null() {
                return Err("Failed to allocate PDPT");
            }

            let pdpte = &mut *pdpt.add(virt.pdpt_idx());
            if pdpte.is_present() && !pdpte.is_huge() {
                return Err("PDPT entry already split, cannot map 1GB page");
            }
            if pdpte.is_present() && pdpte.is_huge() {
                // 已有 1GB 映射, 不覆盖
                return Ok(());
            }
            pdpte.set_frame(phys);
            pdpte.set_flags(flags);

            // 两条守卫已排除"PDPT 叶项 present"的两种情形, PML4 级又不含巨页 ⇒ 该 VA 此前
            // 不存在 1GB 翻译, 远程核不可能缓存陈旧条目 ⇒ 仅失效本核 (S-9).
            Self::flush_tlb_local(virt.0);
        }

        Ok(())
    }

    /// 取 (必要时创建) `entry` 指向的下一级页表, 返回 `(表指针, 本次是否拆分巨页)`.
    ///
    /// 第二个返回值供调用方判定"本次叶子写入是否为替换": 拆分把既有巨页条目换成下一级
    /// 表指针, 属**替换** (远程核可能缓存旧巨页条目 ⇒ 必须远程失效). 该事实不能从叶子
    /// 存在位隐式推得, 故由本函数显式回报 (见 docs/plan/archive/tlb-shootdown-epoch.md S-9).
    unsafe fn get_or_create_table_entry(
        entry: *mut PageTableEntry,
        create: bool,
        huge_step: u64,
    ) -> (*mut PageTableEntry, bool) {
        unsafe {
            // SAFETY: 调用方须保证 `entry` 指向 PMM 分配的页表页内合法 PageTableEntry.
            // 解引用通过 512 项表大小做边界检查.
            let e = &*entry;

            if e.is_present() && !e.is_huge() {
                // SAFETY: Present && !huge → frame 位是合法的下一级表物理地址.
                // phys_to_virt 给出合法内核 VA.
                (e.frame().to_virt().0 as *mut PageTableEntry, false)
            } else if create {
                let pmm = get_pmm();

                pmm.alloc_page()
                    .map_or((core::ptr::null_mut(), false), |page| {
                        let page_virt = page.to_virt();
                        let pt = page_virt.0 as *mut PageTableEntry;
                        core::ptr::write_bytes(
                            pt.cast::<u8>(),
                            0,
                            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                        );

                        let split = e.is_huge();
                        if split {
                            // 拆分巨页: 从巨页帧填充 512 个子条目
                            // step = PAGE_SIZE → PD→PT (2MB→4KB), 新 PT 条目不需要 HUGE_PAGE
                            // step = HUGE_PAGE_2M_SIZE → PDPT→PD (1GB→2MB), 新 PD 条目需要 HUGE_PAGE
                            let huge_frame = e.frame();
                            let huge_flags = e.flags();
                            let step = if huge_step > 0 { huge_step } else { PAGE_SIZE };
                            let mut new_flags =
                                (huge_flags & !PageFlags::HUGE_PAGE) | PageFlags::PRESENT;
                            if step == HUGE_PAGE_2M_SIZE {
                                // PDPT→PD 拆分: 新 PD 条目必须标记为 2MB 巨页,
                                // 否则 CPU 会将帧地址解释为 PT 指针, 导致页表遍历读取垃圾数据.
                                new_flags |= PageFlags::HUGE_PAGE;
                            }
                            crate::klog_boot_info!(
                                "[VMM] huge split: entry={:#X} frame={:#X} new_pt={:#X} step={:#X}",
                                entry as u64,
                                huge_frame.as_u64(),
                                page.as_u64(),
                                step
                            );
                            for i in 0..512 {
                                // SAFETY: pt points to a full 4KB page; add(i) stays within bounds
                                let pte = &mut *pt.add(i);
                                pte.set_frame(PhysAddr(huge_frame.as_u64() + i as u64 * step));
                                pte.set_flags(new_flags);
                            }
                        }

                        // SAFETY: `entry` 是合法 PDE/PDPTE 指针; 使用 set_value 一次性写入
                        // 新帧地址 + 标志, 避免 set_frame→set_flags 两步操作中间出现
                        // "帧=新PT, 标志=旧值(含HUGE)" 的瞬时不一致状态.
                        // 单次原子 store 保证 CPU 页表遍历器不会观察到中间态.
                        // 修复 (TRACK-INIT-RING3-PDE): 中间页表条目禁止设置 NX.
                        // PDE 的 NX 位语义是"该条目覆盖的整个区域不可执行" (2MB/1GB),
                        // 原 M9 修复 (16667750) 在此加 NX 意图防"用户态执行页表页",
                        // 但实际导致用户代码区 (0x400000 所在 PDE) 整体禁执行 →
                        // 用户态取指 #PF (e=0x15, P=1 U=1 I/D=1). 页表页的安全性由
                        // "用户页表低半区不映射页表页帧" 保证, 无需中间条目 NX.
                        let new_val = (page.as_u64() & 0x000F_FFFF_FFFF_F000)
                            | (PageFlags::PRESENT | PageFlags::WRITABLE).bits();
                        (*entry).set_value(new_val);

                        (page_virt.0 as *mut PageTableEntry, split)
                    })
            } else {
                (core::ptr::null_mut(), false)
            }
        }
    }

    /// 将内核页表中的 2MB 巨页拆分为 4KB 页.
    ///
    /// # Errors
    /// 当 VMM 未初始化时返回 `Err("VMM not initialized")`;
    /// 当目标地址位于内核高半区 (PML4[256..511]) 时返回
    /// `Err("Cannot split kernel-half 2MB page (KPTI shared)")`;
    /// 当 PDPT/PD 不存在或 PD 条目未映射时分别返回 `Err("PDPT not present")`,
    /// `Err("PD not present")`, `Err("PD entry not present")`;
    /// 当分配新的页表页失败时返回 `Err("Failed to allocate PT")`.
    pub fn split_2mb_page(virt: u64) -> Result<(), &'static str> {
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return Err("VMM not initialized");
        }

        // 安全门: 内核高半区防护
        // 禁止拆分内核高半区的 2MB 巨页 (PML4[256..511]).
        // 该区间由 boot.asm 建立的 1GB 恒等映射与内核自身装配承载, 拆分它会改变
        // 内核自身翻译; 且用户页表**不**继承该巨页映射 (KPTI-08 后入口依赖面为
        // 逐页映射), 无任何调用方需要拆分内核巨页 ⇒ fail-closed 拒绝.
        if VirtAddr(virt).pml4_idx() >= 256 {
            crate::klog_boot_info!(
                "[VMM] split_2mb_page: skip kernel-half virt={:#X} pml4_idx={}",
                virt,
                VirtAddr(virt).pml4_idx()
            );
            return Err("Cannot split kernel-half 2MB page (KPTI shared)");
        }

        let guard = Self::acquire_lock();

        let result: Result<(), &'static str> = (|| {
            let pml4_virt = PhysAddr(pml4_base).to_virt();
            let v = VirtAddr(virt);

            // SAFETY: 将 2MB 巨页拆分为 512 个 4KB 页.
            // VMM_LOCK 已持有, 所有页表修改串行化.
            unsafe {
                let pml4 = pml4_virt.0 as *mut PageTableEntry;
                // create=false: 只取现有表, 不创建也不拆分 ⇒ 拆分标志恒 false.
                let (pdpt, _) = Self::get_or_create_table_entry(pml4.add(v.pml4_idx()), false, 0);
                if pdpt.is_null() {
                    return Err("PDPT not present");
                }

                let (pd, _) = Self::get_or_create_table_entry(pdpt.add(v.pdpt_idx()), false, 0);
                if pd.is_null() {
                    return Err("PD not present");
                }

                let pd_entry = &mut *pd.add(v.pd_idx());
                if !pd_entry.is_present() {
                    return Err("PD entry not present");
                }
                if !pd_entry.is_huge() {
                    return Ok(());
                }

                let huge_frame = pd_entry.frame();
                let huge_flags = pd_entry.flags();

                let pmm = get_pmm();
                let Some(pt_page) = pmm.alloc_page() else {
                    return Err("Failed to allocate PT");
                };
                let pt = pt_page.to_virt().0 as *mut PageTableEntry;
                core::ptr::write_bytes(
                    pt.cast::<u8>(),
                    0,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );

                for i in 0..512 {
                    // SAFETY: pt is a full 4KB PT page; add(i) stays in bounds
                    let pte = &mut *pt.add(i);
                    pte.set_frame(PhysAddr(huge_frame.as_u64() + i as u64 * PAGE_SIZE));
                    pte.set_flags((huge_flags & !PageFlags::HUGE_PAGE) | PageFlags::PRESENT);
                    pte.set_present(true);
                }

                pd_entry.set_frame(pt_page);
                let new_flags = (huge_flags & !PageFlags::HUGE_PAGE) | PageFlags::PRESENT;
                pd_entry.set_flags(new_flags);

                // 巨页拆分: 2MB PDE 被替换为 4KB 页表, 拆分前已缓存的 2MB 条目必须远程失效 (S-9)
                Self::flush_tlb_remote(pml4_base, virt);
            }

            Ok(())
        })();

        Self::release_lock(guard);
        result
    }

    /// 确保 `virt` 所在 PML4 项置 USER 位 (内核高半区跳过并触发远程失效).
    pub fn ensure_pml4_user(virt: u64) {
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return;
        }

        let v = VirtAddr(virt);

        // 安全门: KPTI 权限隔离
        // 禁止对内核高半区 (PML4[256..511]) 设置 USER 位.
        // 内核页表条目设 USER 位会允许用户态代码访问内核内存,
        // 破坏 Meltdown 缓解 (KPTI) 的安全边界.
        if v.pml4_idx() >= 256 {
            return;
        }

        let pml4_virt = PhysAddr(pml4_base).to_virt();
        // 页表项读-改-写必须串行化: `KERNEL_PML4` 是全局共享根表, 同索引并发
        // 进入本函数若无锁即产生两个 `&mut PageTableEntry` 别名.
        let guard = Self::acquire_lock();
        // SAFETY: pml4_base 非空 (上方提前返回) 且是已初始化的 KERNEL_PML4 物理地址,
        // to_virt 的 KERNEL_BASE 直射映射使该页可访问; v.pml4_idx() < 256 由上方 KPTI
        // 安全门保证, 故 add(idx) 落在该页 512 项内. VMM_LOCK 已持有, 所有页表修改
        // 串行化. 写后 flush_tlb_remote 失效远端缓存的无 U 位旧条目 (S-9; 本临界区的
        // 远程失效需求由 `release_lock` 统一执行).
        unsafe {
            let pml4 = pml4_virt.0 as *mut PageTableEntry;
            let entry = &mut *pml4.add(v.pml4_idx());
            if entry.is_present() && !entry.is_user() {
                entry.set_user(true);
                // 权限变更 (设 USER 位): 远程核可能缓存无 U 位的旧条目, 必须远程失效 (S-9)
                Self::flush_tlb_remote(pml4_base, virt);
            }
        }
        Self::release_lock(guard);
    }

    /// 确保 `virt` 的 PML4 → PDPT → PD 各级均置 USER 位 (内核高半区跳过).
    pub fn ensure_path_user(virt: u64) {
        let pml4_base = KERNEL_PML4.load(Ordering::Acquire);
        if pml4_base == 0 {
            return;
        }

        let v = VirtAddr(virt);

        // 安全门: KPTI 权限隔离
        // 禁止对内核高半区 (PML4[256..511]) 设置 USER 位.
        // 内核页表条目设 USER 位会允许用户态代码访问内核内存,
        // 破坏 Meltdown 缓解 (KPTI) 的安全边界.
        if v.pml4_idx() >= 256 {
            return;
        }

        let pml4_virt = PhysAddr(pml4_base).to_virt();

        // 与 `ensure_pml4_user` 同理: 各级页表槽位的读-改-写必须在 VMM_LOCK 内,
        // 否则同索引并发即两个 `&mut PageTableEntry` 别名. 用闭包包住早退路径,
        // 保证所有分支都在 `release_lock` 之前退出临界区.
        let guard = Self::acquire_lock();
        let apply = || {
            // SAFETY: 遍历 PML4 → PDPT → PD, 各级设 USER 位.
            // 各级都有存在位保护. 索引由 VA 位计算; VMM_LOCK 已持有, 页表修改串行化.
            unsafe {
                let pml4 = pml4_virt.0 as *mut PageTableEntry;

                let pml4e = &mut *pml4.add(v.pml4_idx());
                if !pml4e.is_present() {
                    return;
                }
                pml4e.set_user(true);

                let pdpt = pml4e.frame().to_virt().0 as *mut PageTableEntry;
                let pdpte = &mut *pdpt.add(v.pdpt_idx());
                if !pdpte.is_present() {
                    return;
                }
                pdpte.set_user(true);

                if pdpte.is_huge() {
                    // 权限变更 (设 USER 位): 远程核可能缓存无 U 位的旧条目, 必须远程失效 (S-9)
                    Self::flush_tlb_remote(pml4_base, virt);
                    return;
                }

                let pd = pdpte.frame().to_virt().0 as *mut PageTableEntry;
                let pde = &mut *pd.add(v.pd_idx());
                if !pde.is_present() {
                    return;
                }
                pde.set_user(true);
            }

            // 权限变更 (设 USER 位): 远程核可能缓存无 U 位的旧条目, 必须远程失效 (S-9)
            Self::flush_tlb_remote(pml4_base, virt);
        };
        apply();
        Self::release_lock(guard);
    }

    /// 以 `parent_pml4` 为模板克隆用户页表 (COW 前置), 返回子页表物理地址.
    ///
    /// `parent_pml4 == 0` 返回 `None`.
    pub fn clone_user_page_table(parent_pml4: u64) -> Option<u64> {
        if parent_pml4 == 0 {
            return None;
        }

        let guard = Self::acquire_lock();

        let pmm = get_pmm();
        let Some(child_pml4_phys) = pmm.alloc_page() else {
            Self::release_lock(guard);
            return None;
        };
        let child_pml4_base = child_pml4_phys.to_virt().0 as *mut u64;

        // SAFETY: child_pml4_phys from PMM, phys_to_virt valid
        unsafe {
            core::ptr::write_bytes(
                child_pml4_base,
                0,
                crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            );
        }

        let kernel_pml4 = KERNEL_PML4.load(Ordering::Acquire);
        // 装配内核高半区 (KPTI-08 统一入口): 与 `create_user_page_table` / COW fork
        // 同源 —— KPTI 激活时逐页装配"入口依赖面"必需内核页, 未激活时整段复制
        // `KERNEL_PML4[256..511]`. 此前本处直接整段复制, 在 KPTI 激活下会把完整
        // 内核高半区别名重新注入子进程页表 (Meltdown 隔离缺口), 故统一到同一入口.
        //
        // SAFETY: kernel_pml4 由 vmm_init 写入; child_pml4_phys 由 PMM 分配并已清零;
        // 本函数持 VMM_LOCK, 无并发修改子页表.
        unsafe {
            super::kpti::assemble_kernel_half(child_pml4_phys.as_u64(), kernel_pml4);
        }

        // SAFETY: parent_pml4 is a valid user PML4; VMM_LOCK held
        let parent_pml4_virt = PhysAddr(parent_pml4).to_virt().0 as *const u64;

        // SIMPLIFIED: 深克隆中途 OOM 时保留已建子树帧 (不逐帧回滚) —— 本入口仅
        // 服务遗留 FFI 深拷贝路径, OOM 下进程创建已失败, 泄漏换取回滚路径最小化;
        // 何时需扩展: 若该入口重新进入热路径, 补与 cow.rs `free_child_page_table_tree`
        // 同构的回滚.
        if Self::clone_pml4_user_half(parent_pml4_virt, child_pml4_base).is_none() {
            Self::release_lock(guard);
            return None;
        }

        Self::release_lock(guard);
        Some(child_pml4_phys.as_u64())
    }

    /// COW 克隆的 PML4 层: 用户半区 (i = 0..256) 每项分配子 PDPT 并写入子 PML4.
    fn clone_pml4_user_half(parent_pml4: *const u64, child_pml4: *mut u64) -> Option<()> {
        let pmm = get_pmm();
        for i in 0..256u16 {
            // SAFETY: i in 0..255 within PML4 page; volatile for hardware-updated bits
            let parent_pml4e = unsafe { parent_pml4.add(i as usize).read_volatile() };
            if (parent_pml4e & 1) == 0 {
                continue;
            }

            let child_pdpt_phys = pmm.alloc_page()?;
            let child_pdpt = child_pdpt_phys.to_virt().0 as *mut u64;
            // SAFETY: child_pdpt from PMM, phys_to_virt valid
            unsafe {
                core::ptr::write_bytes(
                    child_pdpt,
                    0,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );
            }

            let mut child_pml4e = parent_pml4e;
            child_pml4e =
                (child_pml4e & 0xFFF) | (child_pdpt_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
            // SAFETY: child_pml4_base 是合法的 4KB PML4 页; volatile 写以保证 TLB 一致性
            unsafe {
                child_pml4.add(i as usize).write_volatile(child_pml4e);
            }

            // SAFETY: parent_pml4e present → frame bits point to valid PDPT
            let parent_pdpt_virt = super::phys_to_virt(parent_pml4e & 0x000F_FFFF_FFFF_F000);
            let parent_pdpt = parent_pdpt_virt as *const u64;

            Self::clone_pdpt_level(parent_pdpt, child_pdpt)?;
        }
        Some(())
    }

    /// COW 克隆的 PDPT 层: 跳过 1GB 巨页项, 每项分配子 PD 并写入子 PDPT.
    fn clone_pdpt_level(parent_pdpt: *const u64, child_pdpt: *mut u64) -> Option<()> {
        let pmm = get_pmm();
        for j in 0..512u16 {
            // SAFETY: j in 0..511 within PDPT page; volatile read
            let parent_pdpte = unsafe { parent_pdpt.add(j as usize).read_volatile() };
            if (parent_pdpte & 1) == 0 {
                continue;
            }
            if (parent_pdpte & 0x80) != 0 {
                continue;
            }

            let child_pd_phys = pmm.alloc_page()?;
            let child_pd = child_pd_phys.to_virt().0 as *mut u64;
            // SAFETY: child_pd from PMM
            unsafe {
                core::ptr::write_bytes(
                    child_pd,
                    0,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );
            }

            let mut child_pdpte_v = parent_pdpte;
            child_pdpte_v =
                (child_pdpte_v & 0xFFF) | (child_pd_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
            // SAFETY: child_pdpt valid; volatile write
            unsafe {
                child_pdpt.add(j as usize).write_volatile(child_pdpte_v);
            }

            // SAFETY: parent_pdpte present → valid PD pointer
            let parent_pd_virt = super::phys_to_virt(parent_pdpte & 0x000F_FFFF_FFFF_F000);
            let parent_pd = parent_pd_virt as *const u64;

            Self::clone_pd_level(parent_pd, child_pd)?;
        }
        Some(())
    }

    /// COW 克隆的 PD 层: 2MB 巨页整体深拷贝, 普通项分配子 PT 并写入子 PD.
    fn clone_pd_level(parent_pd: *const u64, child_pd: *mut u64) -> Option<()> {
        let pmm = get_pmm();
        for k in 0..512u16 {
            // SAFETY: k in 0..511 within PD page; volatile read
            let parent_pde = unsafe { parent_pd.add(k as usize).read_volatile() };
            if (parent_pde & 1) == 0 {
                continue;
            }

            if (parent_pde & 0x80) != 0 {
                // 深拷贝 2MB 巨页
                let huge_phys = pmm.alloc_pages(512)?;
                let huge_virt = PhysAddr(huge_phys.as_u64()).to_virt().0;
                let parent_huge = super::phys_to_virt(parent_pde & 0x000F_FFFF_FFFF_F000);
                // SAFETY: 上方已判 present(bit0) 且 PS(bit7) 置位 ⇒ parent_pde 是 2MB
                // 巨页描述符, 掩码取出的帧地址按硬件要求 2MB 对齐, 加 KERNEL_BASE 后
                // 落在直射映射内, 2MB 可读. 目的 huge_phys 刚由 alloc_pages(512) 分配
                // (512 × 4KB = 2MB 连续), 尚未挂入任何页表 ⇒ 整段可写且与源帧互不重叠,
                // 满足 copy_nonoverlapping 的不重叠前提.
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        parent_huge as *const u8,
                        huge_virt as *mut u8,
                        2 * 1024 * 1024,
                    );
                }
                let mut child_pde_v = parent_pde;
                child_pde_v = (child_pde_v & 0xFFF) | (huge_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
                // SAFETY: child_pd valid; volatile write
                unsafe {
                    child_pd.add(k as usize).write_volatile(child_pde_v);
                }
                continue;
            }

            let child_table_phys = pmm.alloc_page()?;
            let child_table = child_table_phys.to_virt().0 as *mut u64;
            // SAFETY: child_table from PMM
            unsafe {
                core::ptr::write_bytes(
                    child_table,
                    0,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );
            }

            let mut child_pde_v = parent_pde;
            child_pde_v =
                (child_pde_v & 0xFFF) | (child_table_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
            // SAFETY: child_pd valid; volatile write
            unsafe {
                child_pd.add(k as usize).write_volatile(child_pde_v);
            }

            // SAFETY: parent_pde present && !huge → valid PT pointer
            let parent_table_virt = super::phys_to_virt(parent_pde & 0x000F_FFFF_FFFF_F000);
            let parent_table = parent_table_virt as *const u64;

            Self::clone_pt_level(parent_table, child_table)?;
        }
        Some(())
    }

    /// COW 克隆的 PT 层: 每个存在的叶子项分配子物理页并整体深拷贝.
    fn clone_pt_level(parent_table: *const u64, child_table: *mut u64) -> Option<()> {
        let pmm = get_pmm();
        for l in 0..512u16 {
            // SAFETY: l in 0..511 within PT page; volatile read
            let parent_leaf = unsafe { parent_table.add(l as usize).read_volatile() };
            if (parent_leaf & 1) == 0 {
                continue;
            }

            let child_page_phys = pmm.alloc_page()?;
            let child_page_virt = PhysAddr(child_page_phys.as_u64()).to_virt().0;
            // SAFETY: parent_page_virt is valid kernel VA from PTE
            let parent_page_virt = super::phys_to_virt(parent_leaf & 0x000F_FFFF_FFFF_F000);

            // SAFETY: Both addresses are valid 4KB kernel VAs
            unsafe {
                core::ptr::copy_nonoverlapping(
                    parent_page_virt as *const u8,
                    child_page_virt as *mut u8,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );
            }

            let mut child_leaf_v = parent_leaf;
            child_leaf_v =
                (child_leaf_v & 0xFFF) | (child_page_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
            // SAFETY: child_table valid; volatile write
            unsafe {
                child_table.add(l as usize).write_volatile(child_leaf_v);
            }
        }
        Some(())
    }

    fn find_free_user_slot(&self) -> usize {
        // SAFETY: Read-only access to user_tables via UnsafeCell under VMM_LOCK.
        let tables = unsafe { &*self.user_tables.get() };
        for (i, table) in tables[..MAX_USER_PAGE_TABLES].iter().enumerate() {
            if !table.in_use {
                return i;
            }
        }
        MAX_USER_PAGE_TABLES
    }

    #[inline]
    /// 获取 VMM 锁 (关中断 + CAS 自旋).
    ///
    /// 本锁是**非重入**自旋锁: 调用方不得在持锁期间进入任何会再次获取 `VMM_LOCK`
    /// 的路径. 经核实全部 21 处临界区 (x86_64 13 + aarch64 7 + cow.rs 1) 区内都不访问
    /// 用户地址、也不嵌套调用任何会再次取 `VMM_LOCK` 的公有方法, 故不存在同核递归路径.
    ///
    /// 此前存在的"单核可重入短路" (`if VMM_LOCK.load(..) { return flags; }`) 已移除:
    /// 该短路在多核下既非跨核互斥 (他核持锁时本核被误判为获取成功而直接进临界区),
    /// 其配套的 `release_lock` 又会无条件 `store(false)` 释放他人持有的锁; 运行时插桩
    /// 亦证实该短路在单核全测试套/单核完整启动/2 核启动下命中均为 0, 无保留必要.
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
    /// 释放 `VMM_LOCK`: 摘走本临界区延迟释放批次, 执行待决远程 TLB 失效并恢复中断状态.
    pub fn release_lock(flags: IrqSaveFlags) {
        let _ = Self::release_lock_with_epoch(flags);
    }

    #[inline]
    /// 释放 `VMM_LOCK` 并返回本次释放产生的 TLB 代/目标核集合凭证 (供 COW 延迟清标复用).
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
        // `tlb_gen_publish_and_shoot_targets` 会向对端发 IPI, 持锁等待会与被本锁挡住的对端互等死锁.
        super::deferred_free::release_tail(shootdown_needed, targets, batch)
    }

    #[inline]
    // SAFETY: 读取本核 CR3 是特权指令; 无内存解引用、无副作用, 返回当前页表基址供调用方按页表布局解释.
    unsafe fn read_cr3() -> u64 {
        // SAFETY: Reading CR3 is always safe; returns current page table base
        crate::arch!(read_page_table_base())
    }

    #[inline]
    // SAFETY: val 必须指向有效 PML4 页表; 调用方须保证页表分配后保持有效.
    unsafe fn write_cr3(val: u64) {
        // SAFETY: val must point to a valid PML4 table; caller guarantees this
        crate::arch!(write_page_table_base(val));
    }

    #[inline]
    /// 本核页级 TLB 失效, **不**登记远程失效需求.
    ///
    /// 仅用于"目标 VA 此前不存在翻译"的**纯新建**映射: x86 不缓存"不存在"的翻译,
    /// 远程核不可能持有该 VA 的陈旧条目, 远程失效无对象 (若一律登记, 每次新建映射都会
    /// 向全部在线核发一轮 IPI —— 过度失效, 见 docs/plan/archive/tlb-shootdown-epoch.md S-9).
    fn flush_tlb_local(addr: u64) {
        crate::arch!(tlb_flush_page(crate::privileged::glue::usize_from_u64(
            addr
        )));
    }

    #[inline]
    /// 本核页级 TLB 失效 + 登记"本临界区需远程失效".
    ///
    /// 用于**替换/覆盖既有翻译** (拆除、重映射、巨页拆分、swap 替换) 与**权限变更**
    /// (mprotect / 设 USER 位): 远程核可能已缓存旧条目, 不失效即读到陈旧翻译.
    fn flush_tlb_remote(pml4: u64, addr: u64) {
        crate::arch!(tlb_flush_page(crate::privileged::glue::usize_from_u64(
            addr
        )));

        // SIMPLIFIED: 远程失效粒度取全量 `tlb_flush_all` (对端重载 CR3) 而非页级地址载荷;
        // 影响面为 shootdown 触发时远程核全量 TLB 失效 (性能开销, 非正确性问题);
        // 何时需扩展: shootdown 成为热路径或页级失效收益显现时, 引入地址载荷
        // (需同时解决载荷复制/溢出回退/并发写者规避).
        if crate::privileged::smp::is_enabled() && crate::privileged::smp::get_cpu_count() > 1 {
            // 本函数在 VMM_LOCK 临界区内被调用: 此处只登记"本临界区需远程失效",
            // 真正的"发布代 + 定向 IPI"由 release_lock 出临界区后执行
            // (临界区内等对端响应会与被本锁挡住的对端互等死锁). 目标核取自
            // pml4 根的活跃集合, 未注册根由 mark 接口 fail-closed 回退全在线核.
            super::deferred_free::mark_remote_shootdown_for_root(pml4);
        }
    }

    fn is_table_empty(table: *mut PageTableEntry) -> bool {
        for i in 0..512usize {
            // SAFETY: `table` 是 PMM 分配的页表页 `to_virt` 别名; `0..512` 恰覆盖整页 512 个 `PageTableEntry`, `add(i)` 不越页; 只调用 `is_present()` 读标志位.
            unsafe {
                if (*table.add(i)).is_present() {
                    return false;
                }
            }
        }
        true
    }
}

static GLOBAL_VMM: OnceLock<VirtualMemoryManager> = OnceLock::new();

/// 初始化全局 VMM 单例 (幂等).
pub fn vmm_init() {
    GLOBAL_VMM.get_or_init(|slot| {
        let vmm = VirtualMemoryManager::new();
        VirtualMemoryManager::init();
        slot.write(vmm);
    });
}

/// 获取全局 VMM 单例 (未初始化则 panic).
pub fn get_vmm() -> &'static VirtualMemoryManager {
    GLOBAL_VMM.get_or_panic("VMM")
}

/// 返回 `GLOBAL_VMM` `OnceLock` 的内部状态机原始值 (仅用于诊断).
///
/// 返回值: 0=未初始化, 1=初始化中, 2=已完成.
/// 与 `get_vmm()` 不同, 本函数不会 panic, 可在 VMM 初始化前安全调用.
pub fn vmm_debug_state() -> u8 {
    GLOBAL_VMM.debug_state()
}

/// 返回内核 PML4 物理地址.
pub fn get_kernel_pml4() -> u64 {
    KERNEL_PML4.load(Ordering::Acquire)
}

/// K-1e: 清零 runtime 全局根低半区内核镜像恒等（只保留 AP trampoline 0x8000）。
///
/// 自由函数包装 [`VirtualMemoryManager::retire_boot_identity_low_half`]，供
/// 启动编排 / `kernel_test` 架构初始化调用；返回 `false` 表示根表不符合 boot
/// 恒等布局，调用方必须 fail-closed。
#[must_use]
pub fn retire_boot_identity_low_half() -> bool {
    VirtualMemoryManager::retire_boot_identity_low_half()
}

/// K-1e 后已解除引用的低半区 PD 页数 (`pd_low2..pd_low4`).
///
/// `pml4` / `pdpt_low` / `pd_low` / `pdpt_high` / `pd_high*` 仍是 runtime
/// `KERNEL_PML4` 的活跃页表，不能清零；K-1e 已清掉它们的低半区项，并把
/// `pdpt_low[1..]` 清零，使 `pd_low2..pd_low4` 三页成为孤儿.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
const ORPHANED_BOOT_LOW_PD_PAGES: usize = 3;

// boot.asm 导出的孤儿低半区 PD 页边界（`pd_low2..pd_low4`）.
//
// `.bootbss` 的 VMA == LMA == PA，故符号地址可直接当物理地址；runtime 只能经
// `phys_to_virt` 直射区访问，低半区恒等已在 K-1e 清零.
// SAFETY: 符号由 boot.asm `global` 导出、链接脚本固定 .bootbss 区间；仅取地址，
// 不解引用，地址即物理地址.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
unsafe extern "C" {
    static boot_low_identity_pd_start: u8;
    static boot_low_identity_pd_end: u8;
}

#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
#[inline]
fn orphaned_boot_low_pd_range() -> Option<(usize, usize)> {
    // SAFETY: 符号由 boot.asm 导出，addr_of! 只取地址，不解引用.
    let start = core::ptr::addr_of!(boot_low_identity_pd_start) as usize;
    let end = core::ptr::addr_of!(boot_low_identity_pd_end) as usize;
    let page_size = usize::try_from(super::PAGE_SIZE).ok()?;
    let expected = ORPHANED_BOOT_LOW_PD_PAGES.checked_mul(page_size)?;
    if start == 0
        || end <= start
        || end - start != expected
        || !start.is_multiple_of(page_size)
        || end as u64 > super::DIRECT_MAP_LIMIT
    {
        return None;
    }
    Some((start, end))
}

/// K-1f 补: 物理清零 K-1e 已解除引用的 `pd_low2..pd_low4` 三页低半区 PD.
///
/// `retire_boot_identity_low_half` 清掉 `pdpt_low[1..]` 与 `PML4[1..256]` 后，
/// 这三页已无根表引用，只剩旧 1GiB..4GiB 恒等页表内容. 本函数在 BSP 单线程、
/// boot 页表不再被任何核取用后，经高半区直射区把它们整段写零.
///
/// **不**清零 `pml4` / `pdpt_low` / `pd_low` / `pdpt_high` / `pd_high*`：
/// 这些页就是 runtime `KERNEL_PML4` 及其高半区活跃枝，清零会立即自毁当前地址空间.
/// 返回 `false` 表示链接符号布局不符合预期，调用方必须 fail-closed.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
#[must_use]
pub fn zero_boot_low_identity_pd_tables() -> bool {
    let Some((start, end)) = orphaned_boot_low_pd_range() else {
        return false;
    };
    let len = end - start;
    let va = super::phys_to_virt(start as u64) as *mut u8;
    // SAFETY: start/end 由链接符号界定，已校验页对齐、3 页长度且落在直射区
    // [0, DIRECT_MAP_LIMIT) 内；`phys_to_virt` 给出该物理区的唯一高半区别名.
    // 调用前提（三页已无根表引用、BSP 单线程）由 `retire` 的调用契约保证.
    unsafe {
        core::ptr::write_bytes(va, 0, len);
    }
    true
}

/// K-1f 补: `kernel_test` 断言三页孤儿低半区 PD 已物理清零.
#[cfg(all(
    target_arch = "x86_64",
    not(feature = "host-test"),
    feature = "kernel_test"
))]
#[must_use]
pub fn boot_low_identity_pd_tables_zeroed() -> bool {
    let Some((start, end)) = orphaned_boot_low_pd_range() else {
        return false;
    };
    let va = super::phys_to_virt(start as u64) as *const u8;
    // SAFETY: 区间同 `zero_boot_low_identity_pd_tables`；清零后该区只读扫描，不越界.
    unsafe { (0..end - start).all(|i| core::ptr::read_volatile(va.add(i)) == 0) }
}

/// 返回当前任务的**用户**根表物理地址 (无用户地址空间时回退内核根表).
///
/// K-1a 起不再按 CR3 反查内核视图标记: 用户任务在上下文切换 / 进入用户态时
/// 由 `gdt_set_user_cr3` 把用户根显式写入本核 `SyscallPerCpu.user_pml4`；内核态
/// syscall/中断即使内核态 CR3 已切到全局根，本函数也直接读该字段。字段为 0 (内核线程 /
/// idle) 时 fail-closed 回退 `KERNEL_PML4`。低 12 位一并掩去 (PCID 低位非帧号).
pub fn get_current_pml4() -> u64 {
    #[cfg(not(feature = "host-test"))]
    {
        let saved = crate::privileged::arch::gdt::gdt_peek_user_cr3() & !0xFFF;
        if saved != 0 {
            return saved;
        }
        KERNEL_PML4.load(Ordering::Acquire)
    }
    #[cfg(feature = "host-test")]
    {
        // host-test 无 GS 上下文且 KPTI 不启；保持旧的 CR3 直读语义供单测使用.
        let cr3 = crate::arch!(read_page_table_base()) & !0xFFF;
        if cr3 == 0 {
            KERNEL_PML4.load(Ordering::Acquire)
        } else {
            cr3
        }
    }
}

/// 运行期跨核 TLB 失效探针 (S-13) —— 引导期一次性自检.
///
/// **判别力来源**: 不比对 shootdown 计数, 而是要求每个**远程核**在 `0xFD` 接收
/// 路径内 ([`crate::privileged::smp::tlb_probe_report`]) 读本探针的专用探测页
/// (`TLB_PROBE_VA`) 并按 (代, 观测字节) 报告. 因此能确定性检出三类注入:
/// - `flush_tlb_remote` 不置位 (无远程失效登记 ⇒ 无 IPI) ⇒ 远程核永不报告 ⇒ FAIL;
/// - 定向 IPI 未送达 ⇒ 同上 ⇒ FAIL;
/// - `tlb_flush_all` 退化为空操作 ⇒ 远程核报告陈旧字节 (帧 A = `0xAA`) ⇒ FAIL.
///
/// 见 `docs/plan/archive/tlb-shootdown-epoch.md` §5 注入 3 / 注入 4.
///
/// **不设 GLOBAL 位**: `tlb_flush_all` 的实现是重载 CR3, 而重载 CR3 **不失效
/// GLOBAL 页** —— 探测页一旦带 GLOBAL 位, 远程核会跨 flush 保留陈旧翻译,
/// 探针随即失去判别力 (字节比对恒为旧值).
///
/// 返回 `true` = 通过 (含单核 / SMP 未启用下的跳过); `false` = 判别性失败.
/// 仅 `kernel_selftest` 构建编入（docs/plan/kernel-selftest-gating.md G3）.
#[cfg(feature = "kernel_selftest")]
#[must_use]
pub fn tlb_probe_selftest() -> bool {
    use crate::privileged::smp;

    // 单核 / SMP 未启用: 无远程核可观测, 探针无判别对象 ⇒ 跳过 (不构成失败).
    if !smp::is_enabled() || smp::get_cpu_count() <= 1 {
        crate::klog_boot_info!("[SMP] TLB probe SKIP (single core / SMP disabled)");
        return true;
    }

    let Some(frame_a) = get_pmm().alloc_page() else {
        crate::klog_boot_info!("[SMP] TLB probe FAIL (alloc frame A)");
        return false;
    };
    let Some(frame_b) = get_pmm().alloc_page() else {
        get_pmm().free_page(frame_a);
        crate::klog_boot_info!("[SMP] TLB probe FAIL (alloc frame B)");
        return false;
    };

    // 播种两个数据帧: A = 0xAA, B = 0xBB (经内核直接映射 VA 写入).
    // SAFETY: frame_a / frame_b 由 PMM 分配, 各为完整 4KB 页; `to_virt` 给出合法
    // 内核直接映射 VA; 探针尚未装备 (`tlb_probe_arm` 未调用), 接收侧不访问该页,
    // 无并发读者.
    unsafe {
        core::ptr::write_volatile(frame_a.to_virt().0 as *mut u8, 0xAA);
        core::ptr::write_volatile(frame_b.to_virt().0 as *mut u8, 0xBB);
    }

    let probe_va = VirtAddr(crate::privileged::mm::TLB_PROBE_VA);
    let vmm = get_vmm();
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE;

    // 建映射到帧 A. 该 VA 此前无翻译 ⇒ `map_page_internal` 走"纯新建"分支 (仅本核
    // 失效, 不登记远程), 故下面显式发布一次 shootdown 作为 seq=1 的触发源.
    if vmm.map_page(probe_va, frame_a, flags).is_err() {
        get_pmm().free_page(frame_a);
        get_pmm().free_page(frame_b);
        crate::klog_boot_info!("[SMP] TLB probe FAIL (map frame A)");
        return false;
    }

    // seq=1: 装备探针 → 显式发布代 + 广播 0xFD → 远程核应在接收路径读到帧 A (0xAA).
    smp::tlb_probe_arm(1);
    smp::tlb_gen_publish_and_shoot();
    let miss1 = smp::tlb_probe_wait_remotes(1, 0xAA);

    // seq=2: **先装备, 再重映射**到帧 B —— 叶子已存在 ⇒ `map_page_internal` 必经
    // `flush_tlb_remote` (登记远程失效), 由 `map_page` 出临界区时发布代 + 广播 IPI.
    // 此为注入 3 的检出点: 若 `flush_tlb_remote` 不置位则无 IPI, 远程核永不报告
    // seq=2. 装备必须先于重映射 (IPI 在重映射之后的 release_lock 内才发出).
    smp::tlb_probe_arm(2);
    let remap_ok = vmm.map_page(probe_va, frame_b, flags).is_ok();
    let miss2 = smp::tlb_probe_wait_remotes(2, 0xBB);

    // 先收起探针再拆除映射: 拆除本身会广播 IPI, 若此刻仍装备, 接收侧将去读一个
    // 正被清零的页 (缺页). 收起后接收侧对探测页零访问.
    smp::tlb_probe_disarm();

    // 完整回收 (零残留): `unmap_page_in_table` 清叶子 + 远程失效 + 递归释放变空的
    // PT/PD/PDPT 三个表页 + 清零 `KERNEL_PML4[255]`. 叶子非 USER ⇒ 其回收路径不做
    // frame_dec, 两个数据帧须自行归还.
    vmm.unmap_page_in_table(get_kernel_pml4(), probe_va);
    super::release_frame(frame_a);
    super::release_frame(frame_b);

    if miss1 == 0 && miss2 == 0 && remap_ok {
        crate::klog_boot_info!(
            "[SMP] TLB probe PASS (remotes observed seq1=0xAA, seq2=0xBB; cpu_count={})",
            smp::get_cpu_count()
        );
        true
    } else {
        crate::klog_boot_info!(
            "[SMP] TLB probe FAIL (miss1={} miss2={} remap_ok={} cpu_count={})",
            miss1,
            miss2,
            remap_ok,
            smp::get_cpu_count()
        );
        false
    }
}

/// 统计进程页表中已映射的用户页数 (4 KiB 粒度, RSS 近似) — **非阻塞**.
///
/// 只读遍历 PML4 用户半区 (`0..256`). 遍历前经 `try_acquire_lock` **非阻塞**
/// 获取 `VMM_LOCK`: 锁被并发 map/unmap 占用时**立即返回 `None`, 不做任何遍历**,
/// 调用方应跳过本轮 (不得将 `None` 当作 0 参与比较). 持锁遍历期间并发
/// `unmap_page_in_table` 无法递归释放变空的中间页表 (`get_pmm().free_page`),
/// 消除踩野指针的竞态 (供 OOMD 在内存紧急时挑选占用最大的进程).
///
/// # Arguments
/// * `cr3` — 进程页表根物理地址 (`Process::cr3`); 0 表示无用户页表.
///
/// # Returns
/// * `Some(页数)` — 成功持锁遍历所得 (大页按其覆盖的 4 KiB 页数折算);
///   `cr3 == 0` 时返回 `Some(0)`.
/// * `None` — `VMM_LOCK` 被占用, 未做遍历, 调用方应跳过本轮.
///
/// # 调用约束
/// 调用方不得在已持 `VMM_LOCK` 的情况下调用本函数.
#[must_use]
pub fn count_present_user_pages(cr3: u64) -> Option<u64> {
    if cr3 == 0 {
        return Some(0);
    }

    // 非阻塞获取: 锁被占用则不遍历, 直接放弃本轮.
    let flags = try_acquire_lock()?;

    let mut pages = 0u64;
    let pml4_ptr = PhysAddr(cr3).to_virt().0 as *const PageTableEntry;

    // SAFETY: cr3 为进程有效 PML4 物理地址, 经直接映射转为可读虚拟地址;
    // 仅读取 4 级页表结构不做修改; 各层索引均限制在 4 KiB 表内 (< 256 / < 512);
    // 全程持 VMM_LOCK, 中间页表不会被并发 unmap 递归释放, 指针在遍历期间有效.
    unsafe {
        for i in 0..256usize {
            let pml4e = &*pml4_ptr.add(i);
            if !pml4e.is_present() {
                continue;
            }
            let pdpt_ptr = pml4e.frame().to_virt().0 as *const PageTableEntry;

            for j in 0..512usize {
                let pdpte = &*pdpt_ptr.add(j);
                if !pdpte.is_present() {
                    continue;
                }
                if pdpte.is_huge() {
                    // PDPTE 级大页 = 1 GiB = 512 × 512 个 4 KiB 页
                    pages += 512 * 512;
                    continue;
                }
                let pd_ptr = pdpte.frame().to_virt().0 as *const PageTableEntry;

                for k in 0..512usize {
                    let pde = &*pd_ptr.add(k);
                    if !pde.is_present() {
                        continue;
                    }
                    if pde.is_huge() {
                        // PDE 级大页 = 2 MiB = 512 个 4 KiB 页
                        pages += 512;
                        continue;
                    }
                    let pt_page_ptr = pde.frame().to_virt().0 as *const PageTableEntry;

                    for l in 0..512usize {
                        if (&*pt_page_ptr.add(l)).is_present() {
                            pages += 1;
                        }
                    }
                }
            }
        }
    }

    VirtualMemoryManager::release_lock(flags);
    Some(pages)
}
