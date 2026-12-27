//! Demand Paging — 按需分页子系统
//!
//! 与 VMA、VMM、PMM 协作实现真正的按需分页：
//!
//! ## 处理流程
//!
//! ```text
//! #PF 异常 → handle_page_fault(mm, info)
//!   ├── find_vma(addr)
//!   │   ├── Found → handle_vma_fault
//!   │   │   ├── Write+ReadOnly → COW copy
//!   │   │   └── Normal → alloc + map
//!   │   └── Not Found
//!   │       ├── Stack region → handle_stack_expansion
//!   │       └── Else → SIGSEGV
//!   └── Return PfResult
//! ```
//!
//! 另有一条**只由 aarch64 调用**的窄支路 [`break_cow_for_kernel_uaccess`]: ARM 的页写保护
//! 位对 EL1 同样生效, 故 fork 的 COW 写保护会让内核写用户页的 store 一起故障, 该支路负责
//! 把这一种 (且仅这一种) 核态故障破 COW 后重试。
//!
//! ## SAFETY
//!
//! - 本模块在 #PF 中断上下文中运行。所有操作必须无阻塞。
//! - PMM 分配的物理页通过 `KERNEL_BASE` 转为有效虚拟地址后清零，
//!   确保用户态不会看到脏数据（信息泄漏防护）。
//! - `PAGE_FAULT_COUNT` 使用 `AtomicU64`, 无竞争条件。

#![deny(missing_docs)]

use super::page_fault_policy::current_page_fault_policy;
use super::pmm;
use super::vma::{MmStruct, Vma, VmaType};
use super::vmm;
use super::{PAGE_SIZE, PageFlags, PhysAddr, VirtAddr};
use crate::privileged::config::MAX_CPUS;
use core::sync::atomic::{AtomicU8, AtomicU64, Ordering};

/// 缺页处理结果: 指示 #PF 处理器应采取的处置动作.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PfResult {
    /// 缺页已修复，处理器可直接返回用户态。
    Fixed = 0,
    /// 需向进程投递 `SIGSEGV`。
    SignalSegv = 1,
    /// 需向进程投递 `SIGBUS`。
    SignalBus = 2,
    /// 物理内存不足，缺页无法修复。
    Oom = 3,
    /// 未识别的缺页，交由上层兜底处理。
    Unhandled = 4,
    /// userfaultfd: 缺页已登记事件并入队, 当前进程需转入阻塞等待用户态提供页
    ///
    /// 处理落点见 `idt::handlers::PageFaultHandler`: 仅标记 `Blocked` + 置
    /// `need_reschedule` 后 iretq (见 `privileged::mm::uffd` 模块文档).
    UffdWait = 5,
}

/// 缺页错误码中的访问属性 (W/R、U/S、I/D 位)
#[derive(Debug, Clone, Copy)]
pub struct AccessFlags {
    /// 错误码 W/R 位：是否为写访问。
    pub write: bool,
    /// 错误码 U/S 位：是否来自用户态。
    pub user: bool,
    /// 错误码 I/D 位：是否为取指访问。
    pub instruction: bool,
}

/// 缺页错误码中的页状态 (P、RSVD 位)
#[derive(Debug, Clone, Copy)]
pub struct FaultPageStatus {
    /// 错误码 P 位：页是否已存在。
    pub present: bool,
    /// 错误码 RSVD 位：是否使用保留位。
    pub reserved: bool,
}

/// 缺页错误信息: 故障地址与错误码解码后的标志位.
#[derive(Debug, Clone, Copy)]
pub struct PageFaultInfo {
    /// 触发缺页的虚拟地址（CR2）。
    pub fault_addr: u64,
    /// 访问属性标志 (写 / 用户态 / 取指)。
    pub access: AccessFlags,
    /// 页状态标志 (已存在 / 保留位)。
    pub page: FaultPageStatus,
}

impl PageFaultInfo {
    /// 由 x86_64 缺页错误码解码出各标志位。
    #[must_use]
    pub fn from_error_code(fault_addr: u64, error_code: u64) -> Self {
        Self {
            fault_addr,
            access: AccessFlags {
                write: error_code & 0x02 != 0,
                user: error_code & 0x04 != 0,
                instruction: error_code & 0x10 != 0,
            },
            page: FaultPageStatus {
                present: error_code & 0x01 != 0,
                reserved: error_code & 0x08 != 0,
            },
        }
    }

    /// 由 aarch64 `ESR_EL1` + `FAR_EL1` 解码, 产出与 x86 `from_error_code` **同一结构**.
    ///
    /// 位段: `EC = ESR[31:26]` 定异常来源异常级与取指/数据; `WnR = ISS[6]` 定读写;
    /// `ISS[5:0]` 的高 4 位经 [`A64FaultClass::from_esr`] 归类后决定 `page.present`.
    ///
    /// `page.reserved` 恒 `false`: aarch64 stage-1 翻译没有"访问了保留位"这一独立故障类
    /// (描述符里的非法位组合由硬件按翻译/权限故障上报), 故 `PfResult::SignalBus` 分支在
    /// 本架构上不可达.
    #[must_use]
    pub fn from_esr(esr: u64, fault_addr: u64) -> Self {
        let ec = esr >> 26;
        let class = A64FaultClass::from_esr(esr);
        Self {
            fault_addr,
            access: AccessFlags {
                write: esr & (1 << A64_WNR_BIT) != 0,
                user: matches!(ec, EC_INSTR_ABORT_LOWER_EL | EC_DATA_ABORT_LOWER_EL),
                instruction: matches!(ec, EC_INSTR_ABORT_SAME_EL | EC_INSTR_ABORT_LOWER_EL),
            },
            page: FaultPageStatus {
                // 只有翻译故障意味着"描述符不存在"; 权限/AF 故障的页在表里, 外部/对齐
                // 一类不参与恢复 (由调用方按 `A64FaultClass::is_demand_pageable` 拦下).
                present: !matches!(class, A64FaultClass::Translation),
                reserved: false,
            },
        }
    }
}

/// aarch64 `ESR_EL1` 故障类 (按数据异常 `DFSC` 归类).
///
/// 供 `arch::aarch64::exception::sync_exception_handler` 判定"本次异常是否落在可按
/// 缺页恢复的类别"里: 只有 [`Self::Translation`] (未映射) 与 [`Self::Permission`]
/// (写保护) 进入恢复路径. 故障**层级** (L0..L3, `ISS[1:0]`) 不参与判定, 故不入枚举.
///
/// 归类只在 `EC` 为**数据异常** (`0x24` 低 EL / `0x25` 同 EL) 时给出非
/// [`Self::Other`] 的类别: 取指异常 (`0x20`/`0x21`) 的 IFSC 在"翻译 (`0b0001LL`)"与
/// "AF (`0b0010LL`)"两段与 DFSC **同形**, 须先按 `EC` 排除, 见 [`Self::from_esr`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum A64FaultClass {
    /// 翻译故障 (`DFSC[5:2] == 0b0001`): 路径上缺描述符 ⇒ `page.present = false`,
    /// 对应匿名页首次访问 (按需分页) 与用户栈增长.
    Translation,
    /// 访问标志故障 (`0b0010`): 描述符存在但 AF 未置. 本内核建映射恒置 AF,
    /// 出现即属非预期形态, 不恢复.
    AccessFlag,
    /// 权限故障 (`0b0011`): 描述符存在而访问权限不符 ⇒ `page.present = true`,
    /// 对应 COW 写保护页被写.
    Permission,
    /// 其余故障类 (地址大小 / 外部同步 / 对齐 / TLB 冲突 / 取指权限 / 实现定义):
    /// 不属缺页射程.
    Other,
}

impl A64FaultClass {
    /// 由 `ESR_EL1` 归类: 先按 `EC` 分出数据异常 / EL0 取指异常, 再看 `ISS[5:0]` 的高 4 位.
    ///
    /// `EC` 前置判不可省: 取指异常的 IFSC 与数据异常的 DFSC 在"翻译 (`0b0001LL`)"与
    /// "AF (`0b0010LL`)"两段**同形**, 只看 ISS 会混淆来源.
    ///
    /// EL0 取指**翻译故障**允许进入恢复路径: aarch64 glibc loader 用 `mmap` 按需映射
    /// `libc.so.6`, 首次取指即 `EC=0x20` 翻译故障; 恢复动作仍由
    /// `handle_user_page_fault` 按 VMA 合法性收窄 —— 无 VMA 的 PC 继续 `SIGSEGV`,
    /// NX VMA 由 `handle_vma_fault_with_mm` 拒绝, 不会为任意跳转地址建页.
    /// 取指权限故障 (含 NX) 与同 EL 取指异常保持射程外.
    #[must_use]
    pub fn from_esr(esr: u64) -> Self {
        let ec = esr >> 26;
        let subcode = (esr & 0x3F) >> 2;
        if ec == EC_INSTR_ABORT_LOWER_EL {
            return if subcode == 0b0001 {
                Self::Translation
            } else {
                Self::Other
            };
        }
        if !matches!(ec, EC_DATA_ABORT_LOWER_EL | EC_DATA_ABORT_SAME_EL) {
            return Self::Other;
        }
        match subcode {
            0b0001 => Self::Translation,
            0b0010 => Self::AccessFlag,
            0b0011 => Self::Permission,
            _ => Self::Other,
        }
    }

    /// 是否落在缺页恢复射程内 (翻译 / 权限故障).
    #[must_use]
    pub fn is_demand_pageable(self) -> bool {
        matches!(self, Self::Translation | Self::Permission)
    }
}

/// `ISS[6]` (WnR): 置位 = 写访问.
const A64_WNR_BIT: u64 = 6;
// `EC` 段的 "同 EL / 低 EL" 分配是**反直觉**的一侧: ARMv8 把 `0b1000xx` / `0b1001xx`
// 的**偶数**编码给"来自低异常级", **奇数**编码给"异常级不变" —— 与位序直觉相反.
// 实机读数钉住口径 (aarch64 QEMU, init 的 KPTI 高半区探针与核态 uaccess 写各一条):
// - EL0 取内核高半区 → `ESR=0x92000006` (`EC=0x24`, ELR 是**用户** PC, SPSR.M=EL0t);
// - 内核写用户 COW 页 → `ESR=0x9600004F` (`EC=0x25`, ELR 是**内核** .text, SPSR.M=EL1h).
// 两组读数的 ELR/SPSR 与这里的命名互相印证, 写反即 `user` 位与恢复射程整体倒置.
/// `EC` 0x20: 低异常级 (EL0) 取指异常.
const EC_INSTR_ABORT_LOWER_EL: u64 = 0x20;
/// `EC` 0x21: 同异常级取指异常.
const EC_INSTR_ABORT_SAME_EL: u64 = 0x21;
/// `EC` 0x24: 低异常级 (EL0) 数据异常.
const EC_DATA_ABORT_LOWER_EL: u64 = 0x24;
/// `EC` 0x25: 同异常级 (内核态) 数据异常 —— 核态 uaccess 写命中 COW 只读即此编码.
const EC_DATA_ABORT_SAME_EL: u64 = 0x25;

// 用户栈扩展参数已策略化 (page_fault_policy trait, §6.3 拆分接口).
// #PF 中断上下文: current_page_fault_policy() 是纯决策读取, 无阻塞/分配.

/// 栈保护页结束地址 (栈底向下 guard 页边界), 缺页地址低于此值即 SIGSEGV
#[inline]
fn stack_guard_end() -> u64 {
    let p = current_page_fault_policy();
    let base = p.stack_top() - p.stack_default_size();
    base + p.stack_guard_pages() * PAGE_SIZE
}

/// 基于给定地址空间 (`MmStruct`) 处理一次缺页, 返回处置结果.
pub fn handle_page_fault(mm: &MmStruct, info: PageFaultInfo) -> PfResult {
    let addr = crate::privileged::glue::usize_from_u64(info.fault_addr);

    if info.page.reserved {
        return PfResult::SignalBus;
    }

    // 内核内部路径: 调用方保证 CR3 正确, 使用硬件 CR3
    let user_cr3 = vmm::get_current_pml4();

    if let Some(vma) = mm.find_vma(addr) {
        if vma.is_guard() {
            return PfResult::SignalSegv;
        }
        return handle_vma_fault_with_mm(mm, &vma, &info, user_cr3);
    }

    if info.access.user && is_stack_expansion_candidate(addr) {
        return handle_stack_expansion(mm, addr, user_cr3);
    }

    PfResult::SignalSegv
}

/// 用户态缺页简化入口 (无需传递 MmStruct，直接分配并映射)
///
/// 从本核 `SyscallPerCpu.user_cr3` 读取用户页表 PML4 物理地址.
/// 入口汇编在 KPTI 切换前将硬件 CR3 写入该 per-CPU 槽.
pub fn handle_user_page_fault(info: PageFaultInfo) -> PfResult {
    // 以当前进程 PCB 的 cr3 为准; 仅在调度器尚未建立当前进程时回退到
    // 中断入口保存值 (早期/内核态路径). E 批起保存值为 per-CPU, SMP 下
    // 不会被其他 CPU 覆盖.
    let current_cr3 = crate::privileged::proc::process_get_current_cr3();
    let user_cr3 = if current_cr3 != 0 {
        current_cr3
    } else {
        super::read_user_cr3_asm()
    };
    let addr = crate::privileged::glue::usize_from_u64(info.fault_addr);

    if info.page.reserved {
        return PfResult::SignalBus;
    }

    // Swap-in: PTE 为 swap entry (present=0 但非零)
    if !info.page.present && info.access.user {
        let pml4 = user_cr3;
        if let Some(pte) = super::Vmm::get_pte_value(pml4, VirtAddr(info.fault_addr))
            && super::swap::is_swap_pte(pte)
        {
            let result = super::swap::handle_swap_fault(pml4, info.fault_addr);
            if result == PfResult::Fixed {
                PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
            }
            return result;
        }
    }

    // P0-I-26 / B13-FL-01 修复: 先查 VMA, 确认地址合法性后再处理 COW.
    // 若 COW 路径先于 VMA 查找, 已 munmap 但 PTE 未刷新的地址会被错误地
    // 授予 WRITABLE 权限 (延迟 TLB 刷新场景下存在安全风险).
    let mm = super::vma::get_current_mm();
    if let Some(mm) = mm
        && let Some(vma) = mm.find_vma(addr)
    {
        if vma.is_guard() {
            return PfResult::SignalSegv;
        }
        return handle_vma_fault_with_mm(mm, &vma, &info, user_cr3);
    }

    // COW: 写已存在但只读的页 (VMA 未覆盖的 fallback 路径,
    // 例如 fork 后子进程写 COW 页但 VMA 尚未同步)
    if info.access.write && info.page.present {
        let pml4 = user_cr3;
        return match super::cow::cow_handle_fault(pml4, info.fault_addr) {
            Some(_) => {
                PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
                PfResult::Fixed
            }
            None => PfResult::SignalSegv,
        };
    }

    // 仅对不存在的页做栈扩展; 已存在页的保护/取指故障不得重映射覆盖原页.
    // 错误码 present=0 可能来自陈旧 TLB / 并发映射窗口, 此时页表叶项实际已存在:
    // 若仍按缺页分配新零页并覆盖 PTE, 会抹掉原栈页内容, 返回后直接 RIP=0 崩溃.
    if info.access.user
        && !info.page.present
        && !info.access.instruction
        && is_stack_expansion_candidate(addr)
    {
        let pte_present = super::Vmm::get_pte_value(user_cr3, VirtAddr(info.fault_addr))
            .is_some_and(|pte| (pte & 1) != 0);
        if pte_present {
            super::arch::tlb_flush_page(addr);
            return PfResult::Fixed;
        }
        return handle_stack_expansion_simple(addr, user_cr3);
    }

    PfResult::SignalSegv
}

fn handle_stack_expansion_simple(addr: usize, user_cr3: u64) -> PfResult {
    let page_aligned = addr & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

    if (page_aligned as u64) < stack_guard_end() {
        return PfResult::SignalSegv;
    }

    let pmm_inst = pmm::get_pmm();
    let Some(phys) = pmm_inst.alloc_page() else {
        return PfResult::Oom;
    };

    let phys_virt = phys.to_virt();
    // SAFETY: PMM 分配的有效页
    unsafe {
        core::ptr::write_bytes(
            phys_virt.0 as *mut u8,
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    crate::privileged::mm::Vmm::map_page_in_table(
        user_cr3,
        VirtAddr(page_aligned as u64),
        phys,
        flags,
    );

    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

/// 处理匿名共享对象（DRM dumb / memfd）的缺页：取共享页并映射到当前 leaf.
fn handle_anon_shared_fault(
    vma: &Vma,
    shared: &super::AnonShared,
    info: PageFaultInfo,
    aligned: usize,
    user_cr3: u64,
) -> PfResult {
    if info.access.write && !vma.flags.contains(PageFlags::WRITABLE) {
        return PfResult::SignalSegv;
    }
    if aligned < vma.start {
        return PfResult::SignalSegv;
    }
    let fault_addr = crate::privileged::glue::usize_from_u64(info.fault_addr);
    if fault_addr < vma.start {
        return PfResult::SignalSegv;
    }
    let delta = u64::try_from(aligned - vma.start).unwrap_or(u64::MAX);
    let delta_fault = u64::try_from(fault_addr - vma.start).unwrap_or(u64::MAX);
    let Some(object_offset) = vma
        .offset
        .checked_add(delta)
        .and_then(|off| usize::try_from(off).ok())
    else {
        return PfResult::SignalSegv;
    };
    let Some(fault_byte_offset) = vma
        .offset
        .checked_add(delta_fault)
        .and_then(|off| usize::try_from(off).ok())
    else {
        return PfResult::SignalSegv;
    };
    // 精确到触发地址判 EOF：memfd 缩容/映射越过文件末尾按 SIGBUS，
    // 不能把尾页内越界访问静默放行.
    if !shared.contains_offset(fault_byte_offset) {
        return PfResult::SignalBus;
    }
    let Some(phys) = shared.get_or_alloc(object_offset) else {
        return PfResult::Oom;
    };
    // 同一 leaf 的重复缺页（如 TLB 竞态）不再重复计数.
    if let Some(existing) = super::Vmm::get_physical_in_pml4(user_cr3, VirtAddr(aligned as u64))
        && existing == phys
    {
        return PfResult::Fixed;
    }
    let pmm_inst = pmm::get_pmm();
    if !pmm_inst.frame_inc(phys) {
        return PfResult::Oom;
    }
    let flags = vma.flags | PageFlags::PRESENT;
    crate::privileged::mm::Vmm::map_page_in_table(user_cr3, VirtAddr(aligned as u64), phys, flags);
    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

fn handle_vma_fault_with_mm(
    mm: &MmStruct,
    vma: &Vma,
    info: &PageFaultInfo,
    user_cr3: u64,
) -> PfResult {
    let aligned = crate::privileged::glue::usize_from_u64(info.fault_addr)
        & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

    // PROT_NONE / 无 PRESENT 的 VMA: 该区间只占地址, 不允许任何访问.
    // 必须在按需分配之前拦截: 否则缺页路径会把 guard 页"修复"成可读页.
    if !vma.flags.contains(PageFlags::PRESENT) {
        return PfResult::SignalSegv;
    }

    // 取指故障落在 NX VMA: 没有合法恢复动作. 若继续按匿名页分配, 会反复
    // 映射同一 NX 页并重试, 每轮进入 VMM 临界区并广播 TLB shootdown, 最终
    // 变成取指缺页风暴. 数据 VMA 上的取指必须按 SIGSEGV 终止.
    //
    // 可执行 VMA 的 not-present 取指仍走下方按需分配 (JIT/匿名 PROT_EXEC
    // 语义); 这里只拦 VMA 明确标记 NX 的情形.
    if info.access.instruction && vma.flags.contains(PageFlags::NX) {
        return PfResult::SignalSegv;
    }

    // ── userfaultfd (T1 G4): 已注册区间的匿名页缺页交由用户态处理 ──
    // 仅拦截 not-present 的用户态缺页 (MISSING 模式); COW/文件映射不受影响.
    if info.access.user && !info.page.present {
        let uffd_flags = if info.access.write {
            super::uffd::UFFD_PAGEFAULT_FLAG_WRITE
        } else {
            0
        };
        match super::uffd::fault_notify(aligned as u64, uffd_flags) {
            super::uffd::UffdFaultOutcome::NotRegistered => {}
            super::uffd::UffdFaultOutcome::Waiting => return PfResult::UffdWait,
            super::uffd::UffdFaultOutcome::Ready => {
                return handle_uffd_provided(vma, aligned, user_cr3);
            }
        }
    }

    // ── COW: 写入只读页 ──
    // 判据必须是“目标帧仍带 COW 待破标”。延迟清标保证该标在
    // `tlb_gen_min_online` 追平破页代之前不清，所以另一核用旧只读 TLB 写同一页
    // 时仍能看到标；不能再像旧补丁那样用“PTE 已可写 ⇒ 刷页重试”兜底：文件私有
    // 映射的 PTE 也可能已可写而 TLB 仍旧，直接重试会把 page cache 帧写脏
    // (D7 C1 的 glibc stdio 崩即此形态).
    if info.access.write
        && !vma.shared
        && info.page.present
        && let Some(old) = super::Vmm::get_physical_in_pml4(user_cr3, VirtAddr(aligned as u64))
        && super::pmm::get_pmm().frame_cow_test(old)
    {
        return match super::cow::cow_handle_fault(user_cr3, info.fault_addr) {
            Some(_) => {
                PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
                PfResult::Fixed
            }
            None => PfResult::SignalSegv,
        };
    }

    // ── FileBacked VMA: 从 Page Cache 获取缓存页 ──
    if vma.kind == VmaType::FileBacked
        && let Some(inode_id) = vma.inode_id
    {
        return handle_file_fault(mm, vma, inode_id, info, aligned, user_cr3);
    }

    if info.access.write && !vma.flags.contains(PageFlags::WRITABLE) && vma.anon_shared.is_none() {
        return do_cow_copy_with_mm(mm, vma, aligned, user_cr3);
    }

    // ── 匿名 MAP_SHARED: 从共享对象取页 ──
    if let Some(shared) = vma.anon_shared.as_ref() {
        return handle_anon_shared_fault(vma, shared, *info, aligned, user_cr3);
    }

    // ── 普通匿名页分配 ──
    let pmm_inst = pmm::get_pmm();
    let Some(phys) = pmm_inst.alloc_page() else {
        return PfResult::Oom;
    };

    let phys_virt = phys.to_virt();
    // SAFETY: PMM 分配的有效页, 清零防信息泄漏
    unsafe {
        core::ptr::write_bytes(
            phys_virt.0 as *mut u8,
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let flags = vma.flags | PageFlags::PRESENT;
    let pml4 = user_cr3;

    crate::privileged::mm::Vmm::map_page_in_table(pml4, VirtAddr(aligned as u64), phys, flags);

    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

/// userfaultfd: 用户态已提供数据的页 → 分配物理页 + 填充 + 按 VMA 权限映射
///
/// 由 `handle_vma_fault_with_mm` 在 `UffdFaultOutcome::Ready` 时调用.
fn handle_uffd_provided(vma: &Vma, aligned: usize, user_cr3: u64) -> PfResult {
    let pmm_inst = pmm::get_pmm();
    let Some(phys) = pmm_inst.alloc_page() else {
        return PfResult::Oom;
    };

    if !super::uffd::fill_provided_page(aligned as u64, phys) {
        // 状态在分配与填充之间被改变 (如 UFFDIO_WAKE): 释放物理页并退回等待
        pmm_inst.free_page(phys);
        return PfResult::UffdWait;
    }

    let flags = vma.flags | PageFlags::PRESENT;
    crate::privileged::mm::Vmm::map_page_in_table(user_cr3, VirtAddr(aligned as u64), phys, flags);

    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

/// 文件映射缺页处理: 从 Page Cache 获取/创建缓存页
///
/// `inode_id` 由调用方从 VMA 取出 (`Option` 已解构): 本函数只在文件后端
/// 存在时被调用, 内部不再重复判空.
fn handle_file_fault(
    _mm: &MmStruct,
    vma: &Vma,
    inode_id: u32,
    info: &PageFaultInfo,
    aligned: usize,
    user_cr3: u64,
) -> PfResult {
    let page_index = ((aligned - vma.start) as u64 + vma.offset) / PAGE_SIZE;

    // 建立侧唯一入口 (§8.1 规则 2): 登记「本 VA 映射持有该文件缓存页」.
    // 入口内含幂等判据 (该 VA 已持有 ⇒ 不重复登记) 与被替换旧帧的注销,
    // 与拆除侧 `pcache_release_for_va` 共用同一判据实现.
    let Some((cache_phys, newly_inserted)) =
        super::pcache::pcache_acquire_for_va(user_cr3, aligned as u64, inode_id, page_index)
    else {
        return PfResult::Oom;
    };

    // Demand Paging (B2 第三步真语义): 新插入的条目内容仍是零页 ⇒ 同步从 vfs 读
    // 4KB 填 pcache. 与传统 demand paging 一致: 用户访问哪页才读哪页, 不预先读全部.
    if newly_inserted {
        // pwm 取自 Vma 记录的创建者凭证, 保证权限校验正确
        // P3-I-19: 传入 mount_idx (vma.mount_idx, mmap 时记录的挂载点)
        // 让 vfs_pread_inode 能走 FileSystem trait 分发而非硬编码 RamFS.
        let file_off = vma.offset + (aligned - vma.start) as u64;
        let mut page_buf = [0u8; crate::privileged::glue::usize_from_u64(PAGE_SIZE)];
        let n = crate::privileged::fs::current_vfs_ops().pread_inode(
            vma.mount_idx,
            inode_id,
            file_off,
            &mut page_buf,
            vma.file_pwm,
        );
        if n > 0 {
            super::pcache::pcache_fill(
                inode_id,
                page_index,
                &page_buf[..crate::privileged::glue::usize_from_i32(n)],
            );
        }
        // n <= 0 (EOF / 文件短): 保持插入时的零页 (POSIX: mmap 文件尾零填充)
    }

    let pml4 = user_cr3;

    if vma.shared {
        // MAP_SHARED: 保持 VMA 的写权限, 不再像旧实现那样无条件加 WRITABLE
        // (只读共享映射的写故障必须 SIGSEGV, 不能靠缺页把它升成可写).
        if info.access.write && !vma.flags.contains(PageFlags::WRITABLE) {
            return PfResult::SignalSegv;
        }
        let flags = vma.flags | PageFlags::PRESENT;
        crate::privileged::mm::Vmm::map_page_in_table(
            pml4,
            VirtAddr(aligned as u64),
            PhysAddr(cache_phys),
            flags,
        );

        // 共享可写页一旦建立映射, 后续写入不再触发缺页; 当前内核没有硬件脏位
        // 消费面. 因此这里在"建立可写共享映射"时保守标脏: dirty = "该页可能
        // 被写过". 只读共享映射不标脏; msync 消费该标记写回文件, 且写回后不
        // 清标 (清掉后同一映射的后续写入不再缺页, 无法重新置位 ⇒ 漏写).
        if vma.flags.contains(PageFlags::WRITABLE) {
            super::pcache::pcache_mark_dirty(inode_id, page_index);
        }
    } else {
        // MAP_PRIVATE: 只读映射, 写入时触发 COW
        let flags = (vma.flags | PageFlags::PRESENT) & !PageFlags::WRITABLE;
        crate::privileged::mm::Vmm::map_page_in_table(
            pml4,
            VirtAddr(aligned as u64),
            PhysAddr(cache_phys),
            flags,
        );

        // 写入时 COW: 分配新页, 复制数据, 可写映射
        if info.access.write {
            let pmm_inst = pmm::get_pmm();
            let Some(new_phys) = pmm_inst.alloc_page() else {
                return PfResult::Oom;
            };

            // 从缓存页复制数据到新页
            let src_virt = PhysAddr(cache_phys).to_virt();
            let dst_virt = new_phys.to_virt();
            // SAFETY: `cache_phys` 是页缓存持有的 PMM 有效帧, `new_phys` 来自 `pmm.alloc_page()`; 两者均已页对齐并经 `to_virt` 的 HHDM 恒等映射可读写; 复制 PAGE_SIZE 字节, 新帧尚未映射, 两区不重叠.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    src_virt.0 as *const u8,
                    dst_virt.0 as *mut u8,
                    crate::privileged::glue::usize_from_u64(PAGE_SIZE),
                );
            }

            // 注销本 VA 对 Page Cache 的持有: 上面已确认该 VA 正持有此缓存页
            // (acquire 的登记/幂等判据), 故此处直接 pcache_put, 无需再判 PTE.
            super::pcache::pcache_put(inode_id, page_index);

            // 用新页替换映射 (可写)
            let cow_flags = vma.flags | PageFlags::PRESENT | PageFlags::WRITABLE;
            crate::privileged::mm::Vmm::map_page_in_table(
                pml4,
                VirtAddr(aligned as u64),
                new_phys,
                cow_flags,
            );

            // §8.1 规则 3: 该 VA 的旧映射被替换 ⇒ 注销它持有的那份缓存帧引用.
            // (pcache 条目自身那份持有在 ref_count 归零时由 deref 释放, 已含在上面
            // 的 pcache_put 内). 归零才归还, 归还时机与锁序见 `mm::release_frame`.
            if pmm_inst.frame_dec(PhysAddr(cache_phys)) {
                super::release_frame(PhysAddr(cache_phys));
            }
        }
    }

    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

fn is_stack_expansion_candidate(addr: usize) -> bool {
    let p = current_page_fault_policy();
    let a = addr as u64;
    (p.stack_top() - p.stack_default_size()..p.stack_top()).contains(&a)
}

fn handle_stack_expansion(mm: &MmStruct, addr: usize, user_cr3: u64) -> PfResult {
    let page_aligned = addr & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

    if (page_aligned as u64) < stack_guard_end() {
        return PfResult::SignalSegv;
    }

    if mm.find_vma(page_aligned).is_some() {
        return PfResult::SignalSegv;
    }

    let pmm_inst = pmm::get_pmm();
    let Some(phys) = pmm_inst.alloc_page() else {
        return PfResult::Oom;
    };

    let phys_virt = phys.to_virt();
    // SAFETY: PMM 分配的有效页, 清零防信息泄漏
    unsafe {
        core::ptr::write_bytes(
            phys_virt.0 as *mut u8,
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    crate::privileged::mm::Vmm::map_page_in_table(
        user_cr3,
        VirtAddr(page_aligned as u64),
        phys,
        flags,
    );

    let stack_vma = Vma::new(
        page_aligned,
        page_aligned + crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        flags,
        VmaType::Stack,
    );
    if mm.insert_vma(stack_vma).is_err() {
        // insert_vma 失败: unmap 刚映射的页面, 防止无 VMA 跟踪的孤儿映射
        // (后续 munmap/mprotect 无法覆盖此区域).
        // 帧的归还由 unmap 统一承担 (§8.1 规则 3: 每 USER leaf 拆除即 frame_dec,
        // 归零才延迟释放) —— 此处不得再显式 free_page, 否则同一帧被注销两次.
        #[cfg(target_arch = "x86_64")]
        vmm::get_vmm().unmap_page_in_table(user_cr3, VirtAddr(page_aligned as u64));
        #[cfg(target_arch = "aarch64")]
        vmm::Aarch64Vmm::unmap_page_in_table(user_cr3, VirtAddr(page_aligned as u64));
        return PfResult::Oom;
    }

    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

// ── COW (Copy-on-Write) ──

fn do_cow_copy_with_mm(_mm: &MmStruct, _vma: &Vma, addr: usize, user_cr3: u64) -> PfResult {
    let pml4 = user_cr3;

    let Some(old_phys) = super::Vmm::get_physical_in_pml4(pml4, VirtAddr(addr as u64)) else {
        return PfResult::SignalSegv;
    };

    let pmm_inst = pmm::get_pmm();
    let Some(new_phys) = pmm_inst.alloc_page() else {
        return PfResult::Oom;
    };

    let old_virt = old_phys.to_virt();
    let new_virt = new_phys.to_virt();
    // SAFETY: old_phys/new_phys 均为有效物理页, KERNEL_BASE 映射可用;
    // 两个 4KB 区域不重叠 (PMM 保证)
    unsafe {
        core::ptr::copy_nonoverlapping(
            old_virt.0 as *const u8,
            new_virt.0 as *mut u8,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    crate::privileged::mm::Vmm::map_page_in_table(pml4, VirtAddr(addr as u64), new_phys, flags);

    PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    PfResult::Fixed
}

// ── 核态 uaccess 写命中 COW 只读 ──

/// 同一 `(CR3/TTBR0, RIP, fault_addr)` 允许连续恢复的次数上限.
///
/// 正常 COW 只需一次: 破页后 PTE 已可写, 重试 store 即成功. 允许 3 次是给
/// "破页与 store 之间又被 fork/mprotect 重新置只读"留下窄窗口; 超过即说明
/// 不是 COW 可解释的故障, 必须回落到内核 fail-stop, 不能让 #PF 风暴无限重试.
const UACCESS_RECOVERY_LIMIT: u8 = 3;

/// 单核的核态 uaccess 恢复预算.
///
/// 只在当前 CPU 上读写; `cr3` 区分地址空间, `rip/fault_addr` 区分具体故障指令
/// 与地址. 任一变化即视为新故障序列并重置计数. 不取锁, 因为 #PF 上下文禁止
/// 阻塞, 且每个 CPU 只访问自己的槽位.
struct UaccessRecoveryBudget {
    cr3: AtomicU64,
    rip: AtomicU64,
    fault_addr: AtomicU64,
    count: AtomicU8,
}

impl UaccessRecoveryBudget {
    const fn new() -> Self {
        Self {
            cr3: AtomicU64::new(0),
            rip: AtomicU64::new(0),
            fault_addr: AtomicU64::new(0),
            count: AtomicU8::new(0),
        }
    }

    /// 记录一次恢复尝试; 返回 `false` 表示同一故障序列已超过上限.
    fn allow(&self, cr3: u64, rip: u64, fault_addr: u64) -> bool {
        let same = self.cr3.load(Ordering::Relaxed) == cr3
            && self.rip.load(Ordering::Relaxed) == rip
            && self.fault_addr.load(Ordering::Relaxed) == fault_addr;
        if !same {
            self.cr3.store(cr3, Ordering::Relaxed);
            self.rip.store(rip, Ordering::Relaxed);
            self.fault_addr.store(fault_addr, Ordering::Relaxed);
            self.count.store(1, Ordering::Relaxed);
            return true;
        }
        let next = self.count.load(Ordering::Relaxed).saturating_add(1);
        self.count.store(next, Ordering::Relaxed);
        next <= UACCESS_RECOVERY_LIMIT
    }
}

/// 每 CPU 一份恢复预算; `MAX_CPUS` 是 per-CPU 数组的既有编译期上限.
static UACCESS_RECOVERY_BUDGET: [UaccessRecoveryBudget; MAX_CPUS] =
    [const { UaccessRecoveryBudget::new() }; MAX_CPUS];

/// 检查当前 CPU 的核态 uaccess 恢复预算.
///
/// 入口在页表遍历之前: 超限时不再刷 TLB/改页表, 直接让调用方回到原 fail-stop.
fn uaccess_recovery_allowed(cr3: u64, rip: u64, fault_addr: u64) -> bool {
    let cpu = crate::privileged::smp::get_current_cpu() as usize;
    if cpu >= MAX_CPUS {
        return false;
    }
    UACCESS_RECOVERY_BUDGET[cpu].allow(cr3, rip, fault_addr)
}

/// 纯解码判据: 本次故障能否被解释成"内核写用户态的 COW 只读页". 不碰页表, 便于逐项证伪.
///
/// 四条全中才成立, 其余情形一律属内核缺陷, 必须保持原有停机语义:
/// - 故障类必须是 [`A64FaultClass::Permission`] —— 页在表里, 只是权限不符。翻译故障意味着
///   内核访问了根本没映射的地址, 与 COW 无关。
/// - 必须是**写** (`WnR=1`)。COW 只读形态 (AP[2] 置位) 不挡 EL1 读, 读故障没有 COW 解释。
/// - FAR 必须落**用户半区** (`< USER_ADDR_MAX`)。内核高半区故障即内核映射坏了。
/// - `EC` 还须是**同异常级**数据异常: [`PageFaultInfo::from_esr`] 的 `user` 位即由 EC 给出,
///   故 `!user` 等价于"不是 EL0 来源" —— EL0 故障走 [`handle_user_page_fault`], 不得由本
///   支路代答 (它按核态此刻实际翻译的根改表, 与 EL0 侧的"真用户根"口径不同)。
#[must_use]
fn kernel_uaccess_cow_candidate(esr: u64, fault_addr: u64) -> bool {
    let info = PageFaultInfo::from_esr(esr, fault_addr);
    matches!(A64FaultClass::from_esr(esr), A64FaultClass::Permission)
        && info.access.write
        && !info.access.user
        && fault_addr < crate::privileged::constants::limits::USER_ADDR_MAX
}

/// 内核态写用户页被 COW 写保护挡住时的窄恢复支路: 破 COW 后返回 `true`, 调用方直接返回
/// 重试那条 store; 返回 `false` 表示不属本支路射程, 调用方按原有语义处置 (核态故障停机).
///
/// **本支路存在的全部理由**: ARM stage-1 的 `AP[2]` 同时决定 EL1 与 EL0 的写权限 ——
/// `AP[2:1] = 0b01` 是双方皆可写, `0b11` 是双方皆只读, 编码里**没有**"EL0 只读 / EL1 可写"
/// 这一组合。故 fork 的 COW 写保护 (置 `AP[2]`, 见 `mm::cow::mark_cow_readonly`) 会把
/// **内核**写用户页的那条 store 一起挡下来。`x86_64` 同形写保护没有这个问题 (ring0 写忽略
/// PTE 的 WRITABLE 位), 所以这条支路只在 aarch64 被调用; 实机签名即
/// `ESR=0x9600004F FAR=<用户地址> ELR=<kernel .text>` 的 `write_struct_to_user` 那条
/// `str` (2026-11-07 归因, 由本轮启用置只读暴露, 此前被"不置只读"的临时口径掩盖)。
///
/// 恢复动作 = [`super::cow::cow_handle_fault`]: 帧持有计数 1 则就地恢复可写, >1 则复制新页
/// 并注销旧引用 —— 与 EL0 侧 COW 同一入口, 故记账口径 (§8.1 规则 3) 不分叉。
///
/// **COW 的证据取自「用户 leaf + 描述符只读 + 本帧带 COW 待破标」三条, 不取自帧计数,
/// 也不取自 VMA**:
/// - **用户 leaf**: 本支路只管用户半区的 4KB leaf 描述符; supervisor 页与大页/表项描述符
///   落在射程外 (内核写坏它们是内核缺陷, 必须保持停机)。
/// - **描述符只读或已可写**: 只读时与「权限故障 + 写」互相印证; 已可写则是他核
///   破 COW 后本核 TLB 仍缓存旧只读条目的陈旧失效, 刷本页重试即可。
/// - **本帧带 COW 待破标** (`pmm::frame_cow_test`, 由 fork 在真正置只读的那一刻登记,
///   见 `mm::cow::clone_user_page_table_cow_inner`): 这是唯一能把 **COW 只读** 与
///   **真·只读映射** 分开的证据 —— 描述符分不开 (`AP_BOTH_RO` 与 fork 的置位形态逐位同形),
///   帧计数也分不开 (子进程退出后计数回到 1, 父侧 leaf 仍是 COW 待破; 2026-11-07 真机
///   读数 `count=1 far=0x409000` 后紧跟 `SYNC! ESR=0x9600004F`, 6 次启动命中 5 次)。
///   计数 1 的真·只读页 (如 `PROT_READ` 的 `.text`) 内核写不得把它升成可写 (I2/I4),
///   故无标记即拒绝。
///
/// 不用 VMA 作判据的理由: 本支路在**内核态**触发 (EL1 写用户页), 此刻可能正持任意内核锁
/// ——包括 `PROCESS_TABLE` 本身 (`clone` 在 `with_process` 闭包内写 TID 即会命中)。A-16 甲
/// (2026-11-08) 后 VMA 查询的单一真源是「当前任务」的 `Process.mm` (经 `PROCESS_TABLE`
/// 读, 层级 7 且非可重入), 在本支路取 VMA 会自死锁; 且本支路的 COW 证据 (判据 3 的帧标记)
/// 比 VMA 更精确 —— 帧标记由 fork 置只读的同一时刻登记, 与「当前地址空间是否登记了该
/// 区间」无关。[`handle_user_page_fault`] 的 VMA 优先路仅面向 EL0 故障 (入口不持内核
/// 锁), 已改为按当前任务取 `MmStruct`, 原全局 `CURRENT_MM` 口径缺陷随 A-16 甲闭合。
///
/// 页表根取 `vmm::get_current_pml4()` 而非 [`super::read_user_cr3_asm`]: 触发本次翻译的
/// 就是内核此刻 TTBR0 里那张表 (KPTI 开时是本进程 EL1 视图根, 其下级表与用户表共享 ⇒
/// 改同一 L3 描述符, 两视图不分叉; KPTI 关时即用户表)。
#[must_use]
pub fn break_cow_for_kernel_uaccess(esr: u64, fault_addr: u64, fault_rip: u64) -> bool {
    if !kernel_uaccess_cow_candidate(esr, fault_addr) {
        return false;
    }
    break_cow_for_kernel_page(fault_addr, fault_rip)
}

/// 与架构无关的「核态 uaccess 写 COW 只读用户页」破页动作.
///
/// 调用方负责先按本架构的异常编码做窄准入 (aarch64: `ESR` 同 EL + 写 + 权限故障;
/// x86_64: `#PF` 错误码 present + write + supervisor 且恢复点活跃), 本函数只验证
/// 用户 leaf / 「已可写 ⇒ 陈旧 TLB」或「只读 + COW 待破标记」, 命中后返回 `true`
/// 让调用方重试原 store.
///
/// 判据与 aarch64 原支路逐项一致: 页表根取 `get_current_pml4()` (KPTI 下解析回用户根),
/// 帧标记由 fork 置只读的同一时刻登记, 是区分「COW 只读」与「真·只读映射」的唯一证据。
#[must_use]
pub fn break_cow_for_kernel_page(fault_addr: u64, fault_rip: u64) -> bool {
    let user_cr3 = vmm::get_current_pml4();
    // 先扣恢复预算再碰页表: 同一 RIP/地址连续 fault 超过上限, 不再刷 TLB 重试,
    // 让调用方按原内核故障语义停机 (防 SMAP/PAN 一类非 COW 持续故障死循环).
    if !uaccess_recovery_allowed(user_cr3, fault_rip, fault_addr) {
        return false;
    }
    let aligned = fault_addr & !(PAGE_SIZE - 1);
    // 判据 1: 用户 leaf (裸 u64 判据按架构分派位布局, 与 fork/拆除两侧同一函数).
    let Some(pte) = super::Vmm::get_pte_value(user_cr3, VirtAddr(aligned)) else {
        return false;
    };
    if !super::is_user_leaf(pte) {
        return false;
    }
    // 判据 2: 取 leaf 并看描述符权限. 越界/未映射 (MMIO 一类) 在此落回失败语义;
    // 已可写按"他核破 COW 后本核 TLB 陈旧"处理, 仍只读才继续下面的 COW 标记判据.
    let Some(leaf) = super::Vmm::translate_in_pml4(user_cr3, VirtAddr(aligned)) else {
        return false;
    };
    if leaf.writable {
        // 页表已可写、本核仍收到写权限故障 ⇒ 只可能是他核破 COW 后本核 TLB 条目
        // 陈旧. 刷本页后重试即可; 这不是 COW 破页, 也不得继续走下面的标记判据.
        crate::privileged::mm::arch::tlb_flush_page(crate::privileged::glue::usize_from_u64(
            aligned,
        ));
        PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
        return true;
    }
    // 判据 3: 本帧带 COW 待破标. 非 PMM 分配的物理地址 (MMIO) 由 `frame_cow_test`
    // fail-closed 报 false ⇒ 同样落在射程外.
    if !pmm::get_pmm().frame_cow_test(PhysAddr(leaf.phys.as_u64() & 0x000F_FFFF_FFFF_F000)) {
        return false;
    }

    let broken = super::cow::cow_handle_fault(user_cr3, fault_addr).is_some();
    if broken {
        PAGE_FAULT_COUNT.fetch_add(1, Ordering::Relaxed);
    }
    broken
}

/// 验证 `[ptr, ptr+len)` 不仅能被用户态读, 而且内核此刻写入不会触发保护故障.
///
/// 与 [`validate_user_buf`](crate::privileged::userptr::validate_user_buf) 的分工:
/// 后者只证明区间已映射 (读安全), 本函数额外逐页确认描述符可写; 若页只读但带
/// fork COW 标记, 先在这里主动破 COW (与 EL0 缺页同一 `cow_handle_fault` 入口),
/// 破后仍不可写即判失败。
///
/// 这是内核 uaccess 的“写前预检”: 通过后普通 store 不再触发 #PF, 用户传只读/未映射
/// 指针在进入 store 前就返回 `false`, 不会把核态缺页升级成 panic。预检与 store 之间
/// 仍可能有并发 `mprotect` 竞态, 由 #PF 的 COW 窄支路兜底; 非 COW 的竞态属内核缺陷,
/// 保持原 panic 语义。
#[must_use]
pub fn validate_user_writable(ptr: u64, len: u64) -> bool {
    if ptr == 0 || len == 0 {
        return len == 0 && ptr != 0;
    }
    let Ok(len_usize) = usize::try_from(len) else {
        return false;
    };
    prepare_user_write_range(ptr, len_usize)
}

/// 为内核写用户内存准备可写驻留页.
///
/// 目标页尚未建立 PTE、但落在可写匿名 VMA 内时, 按需分配并清零一页再映射,
/// 模拟用户态首次写触发的缺页; 文件映射、只读映射与 guard 区一律拒绝, 不在
/// 内核写路径隐式改变映射语义.
///
/// 由 `copy_to_user` / `UserWritePtr` 等所有内核写用户缓冲区路径复用: glibc
/// `malloc` 大块缓冲常走未触碰的 `mmap` 匿名区, `read` 第一次写入时页面尚未
/// 驻留, 必须像 Linux `copy_to_user` 一样按需缺页; `prepare_user_write_range`
/// 原先只接 `write_struct_to_user`, 真实 coreutils 读大块缓冲会直接 EFAULT.
#[must_use]
pub fn prepare_user_write_range(ptr: u64, len: usize) -> bool {
    if ptr == 0 || len == 0 {
        return len == 0 && ptr != 0;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return false;
    };
    if end > crate::privileged::constants::limits::USER_ADDR_MAX {
        return false;
    }
    let mut va = ptr & !(PAGE_SIZE - 1);
    while va < end {
        if !ensure_user_page_present_or_fault(va, true) {
            return false;
        }
        va = va.saturating_add(PAGE_SIZE);
    }
    true
}

/// 为内核读用户内存准备已驻留页.
///
/// 与写方向对称: 匿名 VMA 内尚未触碰的页按读访问缺页映射为零页, 避免内核
/// `copy_from_user` / `UserReadPtr` 在页表预检阶段误把合法但未驻留的输出缓冲
/// 当成空洞. 文件和只读映射保持原 fail-closed 口径.
#[must_use]
pub fn prepare_user_read_range(ptr: u64, len: usize) -> bool {
    if ptr == 0 || len == 0 {
        return len == 0 && ptr != 0;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return false;
    };
    if end > crate::privileged::constants::limits::USER_ADDR_MAX {
        return false;
    }
    let mut va = ptr & !(PAGE_SIZE - 1);
    while va < end {
        if !ensure_user_page_present_or_fault(va, false) {
            return false;
        }
        va = va.saturating_add(PAGE_SIZE);
    }
    true
}

/// 裸页表项是否为硬件 present 叶子 (按架构位布局).
#[inline]
#[must_use]
fn pte_present(pte: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        pte & 1 != 0
    }
    #[cfg(target_arch = "aarch64")]
    {
        pte & 0b11 == 0b11
    }
}

/// 单页: 已驻留则按方向校验可读/可写 (写方向可破 COW); 未驻留且属匿名 VMA
/// 则按访问方向触发一次匿名缺页建页.
fn ensure_user_page_present_or_fault(addr: u64, write: bool) -> bool {
    let user_cr3 = vmm::get_current_pml4();
    let aligned = addr & !(PAGE_SIZE - 1);
    // `get_pte_value` 在中间层存在时即返回叶子原值, 未驻留页返回 `Some(0)`;
    // 必须按架构判 present 位 (x86_64 bit0; aarch64 低两位 0b11), 不能只判
    // `is_some()`, 否则 malloc 匿名页缺失时会被误当作已驻留而直接拒绝.
    let leaf_present =
        super::Vmm::get_pte_value(user_cr3, VirtAddr(aligned)).is_some_and(pte_present);
    if leaf_present {
        if write {
            return ensure_user_page_writable(aligned);
        }
        let Some(pte) = super::Vmm::get_pte_value(user_cr3, VirtAddr(aligned)) else {
            return false;
        };
        return super::is_user_leaf(pte);
    }

    let Some(mm) = super::vma::get_current_mm() else {
        return false;
    };
    let Ok(aligned_usize) = usize::try_from(aligned) else {
        return false;
    };
    let Some(vma) = mm.find_vma(aligned_usize) else {
        return false;
    };
    // 可按需补零页的匿名类 VMA: mmap 匿名区与 brk 堆. Stack 另走栈增长路径,
    // 文件/设备/guard 保持 fail-closed.
    let anonymous =
        matches!(vma.kind, VmaType::Anonymous | VmaType::Heap) || vma.anon_shared.is_some();
    if vma.is_guard() || !anonymous || !vma.flags.contains(PageFlags::PRESENT) {
        return false;
    }
    if write && !vma.flags.contains(PageFlags::WRITABLE) {
        return false;
    }

    let info = PageFaultInfo {
        fault_addr: aligned,
        access: AccessFlags {
            write,
            user: true,
            instruction: false,
        },
        page: FaultPageStatus {
            present: false,
            reserved: false,
        },
    };
    let fault_result = handle_user_page_fault(info);
    if !matches!(fault_result, PfResult::Fixed) {
        return false;
    }
    if write {
        ensure_user_page_writable(aligned)
    } else {
        super::Vmm::get_pte_value(user_cr3, VirtAddr(aligned)).is_some()
    }
}

/// 单页写前预检: 用户 leaf 且可写; 只读但带 COW 帧标记时主动破 COW 后复验.
fn ensure_user_page_writable(addr: u64) -> bool {
    let user_cr3 = vmm::get_current_pml4();
    let aligned = addr & !(PAGE_SIZE - 1);
    let Some(pte) = super::Vmm::get_pte_value(user_cr3, VirtAddr(aligned)) else {
        return false;
    };
    if !super::is_user_leaf(pte) {
        return false;
    }
    let Some(leaf) = super::Vmm::translate_in_pml4(user_cr3, VirtAddr(aligned)) else {
        return false;
    };
    if leaf.writable {
        return true;
    }
    if !pmm::get_pmm().frame_cow_test(PhysAddr(leaf.phys.as_u64() & 0x000F_FFFF_FFFF_F000)) {
        return false;
    }
    if super::cow::cow_handle_fault(user_cr3, addr).is_none() {
        return false;
    }
    super::Vmm::translate_in_pml4(user_cr3, VirtAddr(aligned)).is_some_and(|leaf| leaf.writable)
}

/// x86_64 的破 COW 准入判据: 同 EL 的写 + 页存在 + 故障地址落用户半区.
///
/// 与 aarch64 的 `kernel_uaccess_cow_candidate` 同形, 但 x86 的 `#PF` 错误码没有
/// `EC` 位, 「同 EL」由调用方 (`PageFaultHandler` 的 `!is_user_mode` 分支) 保证。
/// 是否真正破 COW 仍由 [`break_cow_for_kernel_page`] 的页表/帧标记判据决定。
#[cfg(target_arch = "x86_64")]
#[must_use]
pub fn kernel_uaccess_cow_candidate_x86(fault_addr: u64, info: PageFaultInfo) -> bool {
    fault_addr != 0
        && fault_addr < crate::privileged::constants::limits::USER_ADDR_MAX
        && info.access.write
        && !info.access.user
        && info.page.present
}

// ── 统计 ──

/// 累计缺页处理次数。
pub static PAGE_FAULT_COUNT: AtomicU64 = AtomicU64::new(0);

/// 返回累计缺页处理次数.
pub fn page_fault_count() -> u64 {
    PAGE_FAULT_COUNT.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    // stack_top/stack_default_size 是 PageFaultPolicy 的 trait 方法, 需显式引入 trait.
    use crate::privileged::mm::page_fault_policy::PageFaultPolicy;

    #[test]
    fn test_pf_info_from_error_code() {
        let info = PageFaultInfo::from_error_code(0x4000, 0x06);
        assert_eq!(info.fault_addr, 0x4000);
        assert!(info.access.write);
        assert!(info.access.user);
        assert!(!info.page.present);
        assert!(!info.page.reserved);
        assert!(!info.access.instruction);
    }

    #[test]
    fn test_pf_info_not_present() {
        let info = PageFaultInfo::from_error_code(0x1000, 0x00);
        assert!(!info.page.present);
        assert!(!info.access.write);
        assert!(!info.access.user);
    }

    #[test]
    fn test_stack_expansion_candidate() {
        // 回退策略与历史硬编码值一致: 栈顶 = USER_ADDR_MAX, 默认 8MB, guard 1 页
        let p = crate::privileged::mm::page_fault_policy::FallbackPageFaultPolicy;
        let inside = (p.stack_top() - PAGE_SIZE) as usize;
        assert!(is_stack_expansion_candidate(inside));

        let outside = (p.stack_top() - p.stack_default_size() - PAGE_SIZE) as usize;
        assert!(!is_stack_expansion_candidate(outside));

        assert!(!is_stack_expansion_candidate(0x1000));
    }

    #[test]
    fn test_pf_result_values() {
        assert_eq!(PfResult::Fixed as u8, 0);
        assert_eq!(PfResult::SignalSegv as u8, 1);
        assert_eq!(PfResult::Oom as u8, 3);
    }

    /// aarch64 `ESR_EL1` → 故障类归类表: 恢复射程内 (翻译/权限) 与射程外 (AF/其余) 双向覆盖,
    /// 且**仅 EL0 取指翻译故障**进射程; 取指权限与同 EL 取指异常仍射程外.
    ///
    /// 编码: `EC = ESR[31:26]`、`IL = ESR[25]` ⇒ 数据异常高字节 `0x92` = EL0 (`EC=0x24`),
    /// `0x96` = 同 EL (`EC=0x25`); 取指异常高字节 `0x82` = EL0 (`EC=0x20`), `0x86` = 同 EL
    /// (`EC=0x21`). `WnR = ISS[6]`.
    #[test]
    fn test_a64_fault_class() {
        let cases: [(u64, A64FaultClass, bool); 10] = [
            // 读 level-3 翻译故障 / 写 level-3 权限故障 (COW 写保护的真题读数, EL0 与同 EL 各一对)
            (0x9200_0007, A64FaultClass::Translation, true),
            (0x9200_004F, A64FaultClass::Permission, true),
            (0x9600_0007, A64FaultClass::Translation, true),
            (0x9600_004F, A64FaultClass::Permission, true),
            // 层级子码 (ISS[1:0]) 不改归类: 翻译 level-0 / 权限 level-0
            (0x9200_0004, A64FaultClass::Translation, true),
            (0x9200_000C, A64FaultClass::Permission, true),
            // AF 故障与射程外各类 (地址大小 / 对齐 / 外部同步)
            (0x9200_000A, A64FaultClass::AccessFlag, false),
            (0x9200_0001, A64FaultClass::Other, false),
            (0x9200_0061, A64FaultClass::Other, false),
            (0x9200_0014, A64FaultClass::Other, false),
        ];
        for (esr, want, want_pageable) in cases {
            let got = A64FaultClass::from_esr(esr);
            assert_eq!(got, want, "ESR={:#X}", esr);
            assert_eq!(got.is_demand_pageable(), want_pageable, "ESR={:#X}", esr);
        }
        // EL0 取指翻译故障 (IFSC=0b0001LL) 进射程: 文件映射代码页首次取指的合法入口;
        // 是否真的建页由 handle_user_page_fault 的 VMA/NX 判据决定.
        assert_eq!(
            A64FaultClass::from_esr(0x8200_0006),
            A64FaultClass::Translation,
            "EL0 取指翻译故障应可缺页"
        );
        assert!(A64FaultClass::from_esr(0x8200_0006).is_demand_pageable());
        // 取指权限故障 (`0b0111LL`) 与同 EL 取指翻译仍射程外: 前者无权, 后者是内核缺陷.
        let ifetch: [(u64, &str); 3] = [
            (0x8200_001F, "EL0 取指权限故障"),
            (0x8600_0006, "同 EL 取指翻译故障"),
            (0x8600_001F, "同 EL 取指权限故障"),
        ];
        for (esr, label) in ifetch {
            assert_eq!(
                A64FaultClass::from_esr(esr),
                A64FaultClass::Other,
                "{label} 须落在射程外 (ESR={esr:#X})"
            );
        }
    }

    /// aarch64 `ESR_EL1` → `PageFaultInfo`: 与 x86 `from_error_code` 同结构, 且
    /// `present` 只由故障类决定 (`reserved` 恒 false).
    #[test]
    fn test_pf_info_from_esr() {
        // EL0 写权限故障 (COW): present + write + user ⇒ 命中 cow fallback
        let cow = PageFaultInfo::from_esr(0x9200_004F, 0x8000_0000);
        assert_eq!(cow.fault_addr, 0x8000_0000);
        assert!(cow.page.present);
        assert!(cow.access.write);
        assert!(cow.access.user);
        assert!(!cow.access.instruction);

        // EL0 读翻译故障 (匿名页首次访问): 非 present ⇒ 不命中 COW, 走 VMA/栈路径
        let first_touch = PageFaultInfo::from_esr(0x9200_0007, 0x4000);
        assert!(!first_touch.page.present);
        assert!(!first_touch.page.reserved);
        assert!(!first_touch.access.write);
        assert!(first_touch.access.user);

        // 同 EL (内核态) 写权限故障 (EC=0x25): 无 U/S ⇒ user=false ⇒ 走核态 uaccess 支路
        let el1 = PageFaultInfo::from_esr(0x9600_004F, 0x40A0D0);
        assert!(el1.access.write);
        assert!(!el1.access.user);
        assert!(el1.page.present);

        // 取指故障 (EL0: EC=0x20 / 同 EL: EC=0x21): instruction 位置位, user 按 EC 分档
        let ifetch_low = PageFaultInfo::from_esr(0x8200_001F, 0x1000);
        assert!(ifetch_low.access.instruction);
        assert!(ifetch_low.access.user);
        let ifetch_cur = PageFaultInfo::from_esr(0x8600_001F, 0x1000);
        assert!(ifetch_cur.access.instruction);
        assert!(!ifetch_cur.access.user);
    }

    /// 核态 uaccess 破 COW 支路的准入判据: 只有"同 EL + 写 + 权限故障 + FAR 落用户半区"
    /// 四条全中才成立, 每条各有一条形形态必须被挡 (负控).
    ///
    /// 真题读数 (`kernel_uaccess_cow_candidate` 的成立例): `ESR=0x9600004F
    /// FAR=0x40A0D0 ELR=<kernel .text>` —— 即 `write_struct_to_user` 写 fork 后共享页.
    #[test]
    fn test_kernel_uaccess_cow_candidate_scope() {
        // 成立: 内核写用户 COW 只读页
        assert!(kernel_uaccess_cow_candidate(0x9600_004F, 0x40A0_D0));

        // EL0 来源 (EC=0x24) 不属本支路 —— 由 handle_user_page_fault 负责
        assert!(!kernel_uaccess_cow_candidate(0x9200_004F, 0x40A0_D0));
        // 翻译故障 (未映射) 是内核缺陷, 不得借 COW 名义建页
        assert!(!kernel_uaccess_cow_candidate(0x9600_0007, 0x40A0_D0));
        // 读权限故障 (WnR=0) 无 COW 解释: AP[2] 只挡 EL1 写, 不挡 EL1 读
        assert!(!kernel_uaccess_cow_candidate(0x9600_000F, 0x40A0_D0));
        // FAR 在内核高半区 ⇒ 内核映射坏了, 保持停机
        assert!(!kernel_uaccess_cow_candidate(
            0x9600_004F,
            crate::privileged::constants::limits::USER_ADDR_MAX
        ));
        // 取指异常即使子码同形也不进射程 (由 EC 前置判挡下)
        assert!(!kernel_uaccess_cow_candidate(0x8600_000F, 0x40A0_D0));
    }

    /// x86_64 的核态 uaccess 写 COW 准入: present + write + supervisor + 用户半区.
    ///
    /// 错误码 0x03 = P|W|U? 注意 bit2 (U/S)=0 表示 supervisor; 成立例正是
    /// UEFI 实测 `#PF e=0003 CR2=0x40C0D0`.
    #[cfg(target_arch = "x86_64")]
    #[test]
    fn test_x86_kernel_uaccess_cow_candidate_scope() {
        let cow_write = PageFaultInfo::from_error_code(0x40C0_D0, 0x03);
        assert!(kernel_uaccess_cow_candidate_x86(0x40C0_D0, cow_write));

        // 非 present (0x00) 不借 COW 名义建页
        assert!(!kernel_uaccess_cow_candidate_x86(
            0x40C0_D0,
            PageFaultInfo::from_error_code(0x40C0_D0, 0x00)
        ));
        // 读故障 (0x01) 无 COW 解释
        assert!(!kernel_uaccess_cow_candidate_x86(
            0x40C0_D0,
            PageFaultInfo::from_error_code(0x40C0_D0, 0x01)
        ));
        // 用户态故障 (0x07 = P|W|U) 由用户态路径处理, 不进核态兜底
        assert!(!kernel_uaccess_cow_candidate_x86(
            0x40C0_D0,
            PageFaultInfo::from_error_code(0x40C0_D0, 0x07)
        ));
        // 内核半区地址一律不进射程
        assert!(!kernel_uaccess_cow_candidate_x86(
            crate::privileged::constants::limits::USER_ADDR_MAX,
            cow_write
        ));
        // NULL 不进射程
        assert!(!kernel_uaccess_cow_candidate_x86(0, cow_write));
    }

    /// 准入判据不成立时**必须在碰页表之前**返回 `false` (fail-closed, 不得"假装已恢复").
    ///
    /// 判据成立之后的动作依赖真页表 (`vmm::get_current_pml4` 读 CR3/TTBR0), host (std) 下
    /// 不可调用 —— 与 `handle_user_page_fault` 的 host 不可测同因 (见
    /// `host-tests/tests/demand_paging_test.rs` 头注释). 故本用例只证伪"准入面"; 成立后的
    /// 真链 (改表 + 重试成功) 由 aarch64 真启动腿判 (见 `scripts/aarch64_cow_boot_test.sh`).
    #[test]
    fn test_break_cow_for_kernel_uaccess_rejects_before_touching_tables() {
        // EL0 来源: 本支路不代答 (走 handle_user_page_fault)
        assert!(!break_cow_for_kernel_uaccess(
            0x9200_004F,
            0x40A0_D0,
            0x4000
        ));
        // 翻译故障: 真·未映射, 是内核缺陷
        assert!(!break_cow_for_kernel_uaccess(
            0x9600_0007,
            0x40A0_D0,
            0x4000
        ));
        // 读权限故障: 无 COW 解释
        assert!(!break_cow_for_kernel_uaccess(
            0x9600_000F,
            0x40A0_D0,
            0x4000
        ));
        // FAR 落内核高半区
        assert!(!break_cow_for_kernel_uaccess(
            0x9600_004F,
            crate::privileged::constants::limits::USER_ADDR_MAX,
            0x4000
        ));
    }
    /// 同一 `(CR3, RIP, FAR)` 连续恢复 3 次后必须截断；任一键变化重置预算.
    #[test]
    fn test_uaccess_recovery_budget_is_bounded_and_resets_on_key_change() {
        let budget = UaccessRecoveryBudget::new();
        assert!(budget.allow(0x1000, 0x2000, 0x3000));
        assert!(budget.allow(0x1000, 0x2000, 0x3000));
        assert!(budget.allow(0x1000, 0x2000, 0x3000));
        assert!(!budget.allow(0x1000, 0x2000, 0x3000));
        // 同 RIP/地址、不同地址空间是新的故障序列
        assert!(budget.allow(0x2000, 0x2000, 0x3000));
        // 同地址空间、不同地址同样是新的序列
        assert!(budget.allow(0x2000, 0x2000, 0x4000));
    }
}
