//! Copy-on-Write (COW) — fork 内存共享与写时复制
//!
//! ## 核心思想
//!
//! `fork()` 时父子进程**共享**物理页，均标记为只读。
//! 任意一方写入时触发 #PF → COW handler → 复制物理页。
//!
//! **架构边界**：置只读依赖缺页恢复路径。两架构现均在位 —— `x86_64` 走
//! `idt::handlers::PageFaultHandler`，aarch64 走
//! `arch::aarch64::exception::sync_exception_handler`（EL0 权限故障 → 本模块
//! `cow_handle_fault` → 返回原 `ELR` 重试那条写指令），故 fork **父子两侧都置只读**。
//! 这推翻 docs/plan/archive/cr3-lifetime-ownership.md 裁定 7 的临时口径（"aarch64 只
//! 登记帧持有计数、不置只读"，其唯一依据是本架构当时没有缺页处理器）。
//!
//! aarch64 侧另需一条**核态**恢复支路：ARM 的 `AP[2]` 对 EL1 同样生效（无"EL0 只读 / EL1
//! 可写"组合），故写保护会把内核写用户页的 store 一起挡住，由
//! `mm::page_fault::break_cow_for_kernel_uaccess` 破 COW 后重试闭合。缺它则 fork 之后任何
//! 核态 uaccess 写都成了内核故障。
//!
//! ## 引用计数
//!
//! 计数面已下沉到 PMM（`frame_inc` / `frame_dec` / `frame_ref_count`，按 pfn 索引）：
//! - `alloc_page` 置 1（创建者即首个映射的持有者）；
//! - fork 共享页每 leaf 各 +1 ⇒ 计数 2；
//! - COW fault: 复制新页，旧帧 -1，归零才释放；
//! - munmap / exit: 每 USER leaf -1，归零才释放。
//!
//! 本模块不再持有独立计数表（原 `COW_REFS` 已删除）——两份重复计数收敛为 PMM 单一
//! 帧持有计数面，契约见 `docs/plan/archive/cr3-lifetime-ownership.md` §8.1。
//!
//! ## SAFETY
//!
//! - 所有 `unsafe` 页表访问基于 PMM 分配的有效物理帧，通过 `KERNEL_BASE`
//!   转换为内核虚拟地址，不会产生悬垂指针。
//! - volatile 读写确保编译器不重排 MMIO 相关的页表操作。

use super::vmm;
use super::{PAGE_SIZE, PageFlags, PhysAddr, VirtAddr, is_user_leaf};

// === unsafe 依据单源 (本模块页表访问的三类共用判据) ===
//
// 类别 P「新建子页表帧清零」: `pmm.alloc_page()` 刚返回的帧尚未挂入任何页表, 硬件
// walker 与软件遍历者都到不了它; `PhysAddr::to_virt` 是 KERNEL_BASE 直射映射 (覆盖
// 全部物理内存), 故整页可写. 清零一律先 `cast::<u8>()` 再 `write_bytes(..., PAGE_SIZE)`
// —— 按 *mut u64 计数会清 8 页 (B05-55C).
//
// 类别 R「按索引读页表项」: 基址是上一级已判 present 的描述符帧地址 (或调用方传入的
// 已注册根表), 同样经 KERNEL_BASE 转内核 VA; 索引来自 `0..512` / `0..256` 循环界,
// 恒落在一页 512 项内. read_volatile 防编译器把页表内容缓存进寄存器.
//
// 类别 W「写回页表项」: 槽位地址由类别 R 的同一次读取得到, 互斥由 VMM_LOCK 保证 ——
// `clone_user_page_table_cow` 取锁后调 `_inner`, 本模块的 `clone_child_pdpt/pd/pt`
// 与 `for_each_cow_leaf(_in_pd)` 都只在该调用链内被调用, 故整棵子树在发布前只有本核
// 可见; 父侧槽位的写回同样在这把锁内, 与拆除侧 (unmap / destroy) 串行化.
//
// 逐处注释只引类别并补该处特有的层级 / 索引 / 前置判定, 不重复上述判据.

/// COW 标记: **用户可写** leaf → 只读; 其余情形**原值返回** (用户位未置、已只读、
/// 非 leaf 描述符).
///
/// 置只读的前提是"首次写入能被缺页处理器复制恢复" —— 两架构的缺页恢复路径都在位
/// (x86_64 `idt::handlers::PageFaultHandler`, aarch64 `arch::aarch64::exception::sync_exception_handler`).
///
/// 权限编码两架构不同形, 但都是"可写 → 只读"这一个方向:
/// - `x86_64`: WRITABLE(bit1) 清零, USER(bit2) 保持. ring0 的写忽略 PTE 的 WRITABLE 位,
///   故置只读**只**影响用户态写 —— 内核 `copy_to_user` 一类照常成功.
/// - `aarch64`: AP[2](bit7) **置位** —— 用户可写 leaf 是 `AP_BOTH_RW`(`AP[2:1]=0b01`,
///   即 bit6 置 / bit7 清), 只读是 `AP_BOTH_RO`(`0b11`, bit6 与 bit7 都置). 见
///   `mm/vmm_aarch64.rs` 的 `AP_*` 常量与 `page_flags_to_descriptor`.
///   bit6 必须保持置位: 它既是 EL0 可读性的条件, 也是 `is_user_leaf` 的判据位 ——
///   清掉 bit6 会把该 leaf 读成"非用户页", 拆除侧的 `frame_dec` 集合随之失配.
///
/// **aarch64 的连带后果** (选 AP[2] 这条极性的代价, 必须与缺页侧配套才成立): ARM 没有
/// "EL0 只读 / EL1 可写"的 AP 组合, `AP[2:1]=0b11` 对 **EL1** 同样是只读 ⇒ 内核写用户页
/// 的那条 store 也会权限故障 (`ESR=0x9600004F`, ELR 落在 `write_struct_to_user` 一类).
/// 该形态由 `mm::page_fault::break_cow_for_kernel_uaccess` 破 COW 后重试闭合; 缺了它,
/// fork 之后的任何核态写用户页都是内核故障.
#[inline]
fn mark_cow_readonly(entry: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    {
        // bit1 为可写位 (WRITABLE), bit2 为用户位 (USER)
        if entry & 0b10 != 0 && entry & 0b100 != 0 {
            entry & !0b10
        } else {
            entry
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        // bits[1:0] = 0b11 为 4KB page leaf 描述符; bit6 = AP[1], bit7 = AP[2].
        // 仅"用户可写"(bit6 置且 bit7 清) 需要置只读; 其余形态 (内核独占 0b00、
        // 已只读 0b11、无效/表描述符) 原值返回.
        let is_page_leaf = entry & 0b11 == 0b11;
        let ap1_set = entry & (1 << 6) != 0;
        let ap2_clear = entry & (1 << 7) == 0;
        if is_page_leaf && ap1_set && ap2_clear {
            entry | (1 << 7)
        } else {
            entry
        }
    }
}

/// fork 时从父进程 VMA 快照出的文件映射区间.
///
/// `file_offset` 是该 VMA 在文件内的起始偏移; 与 `start` 一起可把 leaf VA 换算成
/// page cache 的页索引. `shared` 决定是否跳过 COW; `writable` 决定共享映射建立
/// 时是否保守标脏.
#[derive(Clone, Copy)]
pub struct SharedFileRange {
    /// 区间起始虚拟地址 (含).
    pub start: u64,
    /// 区间结束虚拟地址 (不含).
    pub end: u64,
    /// 文件 inode 编号.
    pub inode_id: u32,
    /// 该 VMA 在文件内的起始偏移.
    pub file_offset: u64,
    /// VMA 是否可写 (决定建立共享映射时是否保守标脏).
    pub writable: bool,
    /// 是否为 `MAP_SHARED`; false = `MAP_PRIVATE` 文件映射, 仍走 COW.
    pub shared: bool,
}

/// fork 时从父进程 VMA 快照出的匿名共享区间.
///
/// 落在区间内的用户 leaf 已经映射到 `AnonShared` 对象持有的物理页；fork 只
/// 补一份帧引用并保持原权限，不清写、不打 COW 标记。页表结构仍由
/// `clone_child_user_half` 复制.
#[derive(Clone, Copy)]
pub struct SharedAnonRange {
    /// 区间起始虚拟地址 (含).
    pub start: u64,
    /// 区间结束虚拟地址 (不含).
    pub end: u64,
}

/// COW 感知的页表克隆: 共享用户空间物理页, 双方标记只读
/// 相比 deep copy 版本, 该版本不分配新物理页, 也不复制数据
///
/// # SMP Safety
/// 本函数持有 `VMM_LOCK` 保护所有页表修改, 确保多核并发安全。
/// 函数返回前刷新全部 TLB 条目使被清除 WRITABLE 位的 PTE 失效。
#[must_use]
pub fn clone_user_page_table_cow(parent_pml4: u64) -> Option<u64> {
    clone_user_page_table_cow_with_ranges(parent_pml4, &[], &[])
}

/// 带文件映射区间快照的 COW 感知克隆.
///
/// `shared_ranges` 是 fork 前从父进程 VMA 列表取出的文件映射半开区间;
/// 落在其中的用户 leaf 先补登页缓存映射持有. `shared = true` 的 leaf **只增加
/// 帧持有者计数, 不清写、不打 COW 标记**, 父子两侧保持原权限, 写入直接落到同一个
/// page cache 帧; `shared = false` 的私有文件页继续走 COW.
///
/// **为什么由调用方传快照而不是在克隆里查 VMA**: `VMM_LOCK` 的锁序规定它不能
/// 反过来获取 `VMA_LOCK` (`MmStruct::vmas`), 见 `vmm_x86_64.rs` 锁序注释. fork
/// 在调用本函数之前先取快照, 克隆路径只做无锁区间比较.
#[must_use]
pub fn clone_user_page_table_cow_with_shared(
    parent_pml4: u64,
    shared_ranges: &[SharedFileRange],
) -> Option<u64> {
    clone_user_page_table_cow_with_ranges(parent_pml4, shared_ranges, &[])
}

/// 文件映射 + 匿名共享区间的 COW 感知克隆.
#[must_use]
pub fn clone_user_page_table_cow_with_ranges(
    parent_pml4: u64,
    shared_ranges: &[SharedFileRange],
    anon_ranges: &[SharedAnonRange],
) -> Option<u64> {
    let guard = super::Vmm::acquire_lock();
    let result = clone_user_page_table_cow_inner(parent_pml4, shared_ranges, anon_ranges);
    super::Vmm::release_lock(guard);
    result
}

/// 克隆子树页表帧分配失败注入剩余次数; `u32::MAX` 表示未武装.
///
/// 只作用于 `alloc_clone_frame` 的四个结构帧分配点 (child PML4 / PDPT / PD / PT),
/// 不会拦截 `Process` 描述符、Vec/Box 等全局分配器的页请求.
#[cfg(all(feature = "kernel_test", not(feature = "host-test")))]
static CLONE_ALLOC_FAIL_COUNTDOWN: core::sync::atomic::AtomicU32 =
    core::sync::atomic::AtomicU32::new(u32::MAX);

/// 武装/解除克隆子树页表帧分配失败注入 (仅供 `fork_cow_failure_rolls_back` 测试使用).
#[cfg(all(feature = "kernel_test", not(feature = "host-test")))]
pub(crate) fn set_clone_alloc_failure_for_test(skip: Option<u32>) {
    CLONE_ALLOC_FAIL_COUNTDOWN.store(
        skip.unwrap_or(u32::MAX),
        core::sync::atomic::Ordering::SeqCst,
    );
}

/// 分配一个克隆子树结构帧；测试配置下按次数注入失败，其余分配器不受影响.
fn alloc_clone_frame(pmm: &super::pmm::PhysicalMemoryManager) -> Option<PhysAddr> {
    #[cfg(all(feature = "kernel_test", not(feature = "host-test")))]
    {
        let remaining = CLONE_ALLOC_FAIL_COUNTDOWN.load(core::sync::atomic::Ordering::SeqCst);
        if remaining != u32::MAX {
            if remaining == 0 {
                return None;
            }
            CLONE_ALLOC_FAIL_COUNTDOWN.store(remaining - 1, core::sync::atomic::Ordering::SeqCst);
        }
    }
    pmm.alloc_page()
}

fn clone_user_page_table_cow_inner(
    parent_pml4: u64,
    shared_ranges: &[SharedFileRange],
    anon_ranges: &[SharedAnonRange],
) -> Option<u64> {
    if parent_pml4 == 0 {
        return None;
    }

    let pmm = super::pmm::get_pmm();
    // 阶段 1 的首个分页帧: 此刻尚无任何已建子树, 失败无需回滚
    let child_pml4_phys = alloc_clone_frame(pmm)?;
    let kernel_pml4 = vmm::get_kernel_pml4();

    let child_pml4_virt = child_pml4_phys.to_virt().0 as *mut u64;
    // SAFETY: 类别 P (见模块单源); 本帧是子根表 PML4, 清零后才装配内核高半区.
    unsafe {
        // B05-55C 根治: 必须 cast *mut u8, 否则 *mut u64 的 write_bytes 按
        // count × size_of::<u64>() 清零 32768 字节 (8 页), 覆盖后续物理页
        // (可能含 parent 页表结构页) → parent 页表被清 → fork 崩溃.
        core::ptr::write_bytes(
            child_pml4_virt.cast::<u8>(),
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    // 装配内核高半区 (KPTI-08 统一入口):
    // - x86_64 且 KPTI 激活: 逐页装配"入口依赖面"必需内核页 (不再整段复制);
    // - x86_64 且 KPTI 未激活 / aarch64: 整段复制内核高半区条目 (行为同此前).
    #[cfg(target_arch = "x86_64")]
    // SAFETY: kernel_pml4 由 vmm_init 写入, child_pml4_phys 刚由 PMM 分配并已清零;
    // 本函数外层持 VMM_LOCK, 无并发修改子页表.
    unsafe {
        super::kpti::assemble_kernel_half(child_pml4_phys.as_u64(), kernel_pml4);
    }

    #[cfg(not(target_arch = "x86_64"))]
    // SAFETY: kernel_pml4 由 vmm_init 写入, 指向有效页表;
    // 复制高半区 (索引 256-511) 使子进程页表共享内核映射
    unsafe {
        let kernel_pml4_virt = PhysAddr(kernel_pml4).to_virt().0 as *const u64;
        core::ptr::copy_nonoverlapping(kernel_pml4_virt.add(256), child_pml4_virt.add(256), 256);
    }

    // 阶段 1: 只建结构 —— 逐级复制 PML4→PDPT→PD→PT 的结构页, leaf PTE 逐项原值复制.
    // 不改父页表、不改子 PTE、不登记任何持有者. 使本阶段任一分配失败只需释放已建的
    // 子树页表帧, 无需回滚页表内容与帧计数 (父 PTE 清 WRITABLE 与 frame_inc 都在
    // 阶段 2, 而阶段 2 无分配 ⇒ 不会失败).
    if clone_child_user_half(parent_pml4, child_pml4_virt).is_none() {
        free_child_page_table_tree(child_pml4_phys.as_u64());
        return None;
    }

    // TM-2: 子进程在首次调度前必须拥有独立 ASID（不能继承父进程 ASID，否则
    // 父子 mm 共用同一 ASID 会互相误命中 TLB）；阶段 1 尚无任何帧引用/父表
    // 改写，登记失败时可直接回收已建子树.
    #[cfg(target_arch = "aarch64")]
    if super::asid_aarch64::register_root(child_pml4_phys.as_u64()).is_none() {
        free_child_page_table_tree(child_pml4_phys.as_u64());
        return None;
    }
    // 子根登记到活跃 CPU 表: 首次调度切到子根时置位; 若登记表满则后续修改回退全在线核.
    // 忽略理由：注册表满时根保持未登记, 后续修改按全在线核 shootdown fail-closed 回退.
    let _ = crate::privileged::smp::tlb_active::register_root(child_pml4_phys.as_u64());

    // 阶段 2: 无分配的"登记持有者 + 清 WRITABLE". 阶段 1 已保证所有页表帧分配成功,
    // 故阶段 2 不可能失败, 无需回滚路径.
    //
    // 计数面 (§8.1 规则 3 的 fork 侧): **每个用户 leaf** 在父子两侧各持一份引用,
    // 与拆除侧 (unmap / destroy_page_table 的逐用户 leaf frame_dec) 严格同集 ——
    // 判据统一走 `is_user_leaf` 分派, 不用裸位掩码.
    //
    // COW 标记只对"用户可写页"且只在具备缺页恢复路径的架构上做. 用户页表高半区还含
    // KPTI 入口依赖面映射的 supervisor 页 (SyscallPerCpu 的 user_cr3 槽, GDT/IDT/TSS,
    // IST 栈, trampoline 栈, RSP0 栈), 这些页无 USER 位; 若对其清 WRITABLE, 用户态
    // 异常入口写 user_cr3 → 写保护 #PF → 死循环/Triple Fault.
    let mut cow_protected = false;
    for_each_cow_leaf(
        parent_pml4,
        child_pml4_phys.as_u64(),
        |parent_slot, child_slot, parent_pte, va| {
            if !is_user_leaf(parent_pte) {
                return;
            }
            // fork: 父子各持引用 (每 leaf 一次), PMM 帧持有计数 +1
            let leaf_phys = PhysAddr(parent_pte & 0x000F_FFFF_FFFF_F000);
            pmm.frame_inc(leaf_phys);
            // 匿名共享: 父子 leaf 已指向同一 `AnonShared` 物理页; 只补帧引用,
            // 保持原权限, 不进入 COW.
            if anon_range_for_va(va, anon_ranges).is_some() {
                return;
            }
            // 文件映射: 除帧计数 +1 外, 还要补登页缓存映射持有 (与子进程
            // unmap 侧的 pcache_release_for_va 配对). 私有映射继续走 COW;
            // MAP_SHARED 页不进入 COW, 子页表在阶段 1 已原值复制, 父子两侧
            // 都保持原权限. 可写共享页在 fork 时也保守标脏.
            if let Some(range) = file_range_for_va(va, shared_ranges) {
                let page_index = (va - range.start + range.file_offset) / PAGE_SIZE;
                if super::pcache::pcache_retain_if_cached(
                    range.inode_id,
                    page_index,
                    leaf_phys.as_u64(),
                ) && range.shared
                    && range.writable
                {
                    super::pcache::pcache_mark_dirty(range.inode_id, page_index);
                }
                if range.shared {
                    return;
                }
            }
            // 仅当 COW 标记确有变化时才写回 (已只读页与非可写 leaf 不写)
            let ro_entry = mark_cow_readonly(parent_pte);
            if ro_entry != parent_pte {
                // 与写保护同步登记"本帧待破": aarch64 的 AP[2] 对 EL1 同样生效, 核态
                // 缺页支路只能靠这份标记把 COW 只读与真·只读映射分开 (判据见
                // `mm::page_fault::break_cow_for_kernel_uaccess`).
                pmm.frame_cow_mark(leaf_phys);
                cow_protected = true;
                // SAFETY: 两槽位均为有效页表页内的 4KB leaf 槽位; 本函数外层持
                // VMM_LOCK, 这两个槽位由本函数独占访问
                unsafe {
                    parent_slot.write_volatile(ro_entry);
                    child_slot.write_volatile(ro_entry);
                }
            }
        },
    );

    // SMP: 刷新 TLB 使所有被清除 WRITABLE 位的 PTE 失效. 父进程可能在其他 CPU 上
    // 运行并仍缓存可写条目, 只刷本地不够; 持锁期间登记远程失效, 由
    // `Vmm::release_lock` 出临界区后统一发布新代 + 定向 IPI.
    //
    // TM-2: aarch64 上只刷新父进程 ASID（COW 只改父表叶子；子表尚未运行且其
    // 新 ASID 在分配前已失效），不再每次 fork 都 `tlbi vmalle1is` 全刷.
    #[cfg(target_arch = "aarch64")]
    if let Some(asid) = super::asid_aarch64::asid_for_root(parent_pml4) {
        super::asid_aarch64::flush_asid(asid);
    } else {
        crate::arch!(tlb_flush_all());
    }
    #[cfg(not(target_arch = "aarch64"))]
    crate::arch!(tlb_flush_all());
    if cow_protected
        && crate::privileged::smp::is_enabled()
        && crate::privileged::smp::get_cpu_count() > 1
    {
        super::deferred_free::mark_remote_shootdown_for_root(parent_pml4);
    }

    Some(child_pml4_phys.as_u64())
}

/// 阶段 1: 在子 PML4 上为父用户半区 (索引 0-255) 的每个 present 项建立子树结构.
///
/// 只建结构, 不复制 COW 语义, 也不改动父页表; 分配失败返回 `None`
/// (已建的子树页表帧由调用方经 `free_child_page_table_tree` 释放).
fn clone_child_user_half(parent_pml4: u64, child_pml4_virt: *mut u64) -> Option<()> {
    // SAFETY: parent_pml4 是已注册用户页表的物理地址
    let parent_pml4_virt = PhysAddr(parent_pml4).to_virt().0 as *const u64;

    for i in 0..256usize {
        // SAFETY: 索引 0-255 在 PML4 页范围内; volatile 确保读取真实的页表内容
        let parent_pml4e = unsafe { parent_pml4_virt.add(i).read_volatile() };
        if (parent_pml4e & 1) == 0 {
            continue;
        }
        clone_child_pdpt(parent_pml4e, child_pml4_virt, i)?;
    }
    Some(())
}

/// 阶段 1 的 PDPT 层: 分配子 PDPT 并挂到子 PML4 的第 `i` 项, 逐项下探 (跳过 1GB 页).
fn clone_child_pdpt(parent_pml4e: u64, child_pml4_virt: *mut u64, i: usize) -> Option<()> {
    let pmm = super::pmm::get_pmm();
    // 分配失败即回滚: 释放已建的子树页表帧 (此刻父页表未被改动、未登记任何持有者)
    let child_pdpt_phys = alloc_clone_frame(pmm)?;
    if child_pdpt_phys.as_u64() == (parent_pml4e & 0x000F_FFFF_FFFF_F000) {
        crate::klog_error!(
            "[K4PT] child PDPT == parent PDPT frame={:#X}",
            child_pdpt_phys.as_u64()
        );
    }
    let child_pdpt_virt = child_pdpt_phys.to_virt().0 as *mut u64;
    // SAFETY: 类别 P; 本帧是子 PDPT (子 PML4 第 i 项的下级), 清零后逐项下探.
    unsafe {
        // B05-55C 根治: cast *mut u8, 否则清零 8 页覆盖后续物理页
        core::ptr::write_bytes(
            child_pdpt_virt.cast::<u8>(),
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let child_pml4e = (parent_pml4e & 0xFFF) | (child_pdpt_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
    // SAFETY: child_pml4_virt 指向有效 PML4 页
    unsafe {
        child_pml4_virt.add(i).write_volatile(child_pml4e);
    }

    // SAFETY: parent_pml4e 已检验 present, phys_to_virt 映射有效
    let parent_pdpt_virt = PhysAddr(parent_pml4e & 0x000F_FFFF_FFFF_F000).to_virt().0 as *const u64;

    for j in 0..512usize {
        // SAFETY: pdpt 索引在页范围内
        let parent_pdpte = unsafe { parent_pdpt_virt.add(j).read_volatile() };
        if (parent_pdpte & 1) == 0 || (parent_pdpte & 0x80) != 0 {
            continue;
        }
        clone_child_pd(parent_pdpte, child_pdpt_virt, j)?;
    }
    Some(())
}

/// 阶段 1 的 PD 层: 分配子 PD 并挂到子 PDPT 的第 `j` 项;
/// 2MB 大页原样复制 (不参与 COW), 其余项建立子 PT.
fn clone_child_pd(parent_pdpte: u64, child_pdpt_virt: *mut u64, j: usize) -> Option<()> {
    let pmm = super::pmm::get_pmm();
    let child_pd_phys = alloc_clone_frame(pmm)?;
    if child_pd_phys.as_u64() == (parent_pdpte & 0x000F_FFFF_FFFF_F000) {
        crate::klog_error!(
            "[K4PT] child PD == parent PD frame={:#X}",
            child_pd_phys.as_u64()
        );
    }
    let child_pd_virt = child_pd_phys.to_virt().0 as *mut u64;
    // SAFETY: 类别 P; 本帧是子 PD (子 PDPT 第 j 项的下级).
    unsafe {
        // B05-55C 根治: cast *mut u8, 否则清零 8 页覆盖后续物理页
        core::ptr::write_bytes(
            child_pd_virt.cast::<u8>(),
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let child_pdpte = (parent_pdpte & 0xFFF) | (child_pd_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
    // SAFETY: child_pdpt_virt 指向有效 PDPT 页
    unsafe {
        child_pdpt_virt.add(j).write_volatile(child_pdpte);
    }

    // SAFETY: parent_pdpte 已检验 present 且非 1GB 页, phys_to_virt 映射有效
    let parent_pd_virt = PhysAddr(parent_pdpte & 0x000F_FFFF_FFFF_F000).to_virt().0 as *const u64;

    for k in 0..512usize {
        // SAFETY: pd 索引在页范围内
        let parent_pde = unsafe { parent_pd_virt.add(k).read_volatile() };
        if (parent_pde & 1) == 0 {
            continue;
        }

        if (parent_pde & 0x80) != 0 {
            // 2MB huge page: 保持原样, 不参与 COW
            // SAFETY: child_pd_virt 指向有效 PD 页
            unsafe {
                child_pd_virt.add(k).write_volatile(parent_pde);
            }
            continue;
        }

        clone_child_pt(parent_pde, child_pd_virt, k)?;
    }
    Some(())
}

/// 阶段 1 的 PT 层: 分配子 PT 并挂到子 PD 的第 `k` 项, leaf PTE 逐项原值复制.
fn clone_child_pt(parent_pde: u64, child_pd_virt: *mut u64, k: usize) -> Option<()> {
    let pmm = super::pmm::get_pmm();
    let child_table_phys = alloc_clone_frame(pmm)?;
    if child_table_phys.as_u64() == (parent_pde & 0x000F_FFFF_FFFF_F000) {
        crate::klog_error!(
            "[K4PT] child PT == parent PT frame={:#X}",
            child_table_phys.as_u64()
        );
    }
    let child_table_virt = child_table_phys.to_virt().0 as *mut u64;
    // SAFETY: 类别 P; 本帧是子 PT (子 PD 第 k 项的下级), leaf 槽位随后原值复制.
    unsafe {
        // B05-55C 根治: cast *mut u8, 否则清零 8 页覆盖后续物理页
        core::ptr::write_bytes(
            child_table_virt.cast::<u8>(),
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let child_pde = (parent_pde & 0xFFF) | (child_table_phys.as_u64() & 0x000F_FFFF_FFFF_F000);
    // SAFETY: child_pd_virt 指向有效 PD 页
    unsafe {
        child_pd_virt.add(k).write_volatile(child_pde);
    }

    // SAFETY: parent_table 物理地址来自有效 PDE (阶段 1 只读该页)
    let parent_table_virt = PhysAddr(parent_pde & 0x000F_FFFF_FFFF_F000).to_virt().0 as *const u64;

    for l in 0..512usize {
        // SAFETY: pt 索引在页范围内
        let parent_leaf = unsafe { parent_table_virt.add(l).read_volatile() };
        if (parent_leaf & 1) == 0 {
            continue;
        }
        // SAFETY: child_table_virt 指向有效 PT 页, l 在页范围内
        unsafe {
            child_table_virt.add(l).write_volatile(parent_leaf);
        }
    }
    Some(())
}

/// 返回包含 `va` 的文件映射快照区间.
fn file_range_for_va(va: u64, ranges: &[SharedFileRange]) -> Option<&SharedFileRange> {
    ranges.iter().find(|r| va >= r.start && va < r.end)
}

/// 返回包含 `va` 的匿名共享快照区间.
fn anon_range_for_va(va: u64, ranges: &[SharedAnonRange]) -> Option<&SharedAnonRange> {
    ranges.iter().find(|r| va >= r.start && va < r.end)
}

/// 锁步遍历父子页表在 PD 级以下的 4KB leaf 槽位, 对每个 present leaf 回调
/// `(父槽位, 子槽位, 父 PTE 原值, 虚拟地址)`.
///
/// 跳过 PD 级大页 (`PS` 位) —— 大页不参与 COW.
fn for_each_cow_leaf_in_pd(
    parent_pd: *mut u64,
    child_pd: *mut u64,
    pd_base_va: u64,
    f: &mut impl FnMut(*mut u64, *mut u64, u64, u64),
) {
    for k in 0..512usize {
        // SAFETY: `k` 在 `0..512` 的 PD 项内; `parent_pd`/`child_pd` 是 `for_each_cow_leaf` 的调用点从已判 present 的页表项取出的 PMM 页表页 (经 `to_virt` 的 HHDM 恒等映射), 此处只做 `read_volatile`.
        let pde = unsafe { parent_pd.add(k).read_volatile() };
        // PS 位 (0x80) 置位 = 2MB 大页, 无下级 PT
        if (pde & 1) == 0 || (pde & 0x80) != 0 {
            continue;
        }
        // SAFETY: 类别 R; child_pd 由 for_each_cow_leaf 从已判 present 的 child_pdpte
        // 帧地址转来, k < 512 落在 PD 页内, 与上一行父侧读同锁步.
        let child_pde = unsafe { child_pd.add(k).read_volatile() };
        if (child_pde & 1) == 0 {
            continue;
        }

        let parent_table = PhysAddr(pde & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;
        let child_table = PhysAddr(child_pde & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;

        for l in 0..512usize {
            // SAFETY: l 在 PT 页范围内
            let pte = unsafe { parent_table.add(l).read_volatile() };
            if (pte & 1) == 0 {
                continue;
            }
            // SAFETY: `l` 在 `0..512` 的 PT 项内; 两端槽位均在有效 PT 页内; 写权限由临界区外持有的 `VMM_LOCK` 保证 (调用链见 `clone_user_page_table_cow`).
            let va = pd_base_va + ((k * 512 + l) as u64) * PAGE_SIZE;
            // SAFETY: 同上一行 SAFETY; 四个参数均由本层已判 present 的页表页
            // 与 0..512 界内索引推出, 回调不跨线程共享.
            unsafe {
                f(parent_table.add(l), child_table.add(l), pte, va);
            }
        }
    }
}

/// 锁步遍历父子页表低半区的 4KB leaf 槽位, 对每个 present 且非大页的 leaf 回调
/// `(父槽位, 子槽位, 父 PTE 原值)`.
///
/// 高半区 (索引 256-511, 内核映射) 不属于用户地址空间、不参与 COW, 故不在遍历范围.
fn for_each_cow_leaf(
    parent_root: u64,
    child_root: u64,
    mut f: impl FnMut(*mut u64, *mut u64, u64, u64),
) {
    let parent_pml4 = PhysAddr(parent_root).to_virt().0 as *mut u64;
    let child_pml4 = PhysAddr(child_root).to_virt().0 as *mut u64;

    for i in 0..256usize {
        // SAFETY: `i` 在 `0..256` 的 PML4 低半区内; `parent_pml4`/`child_pml4` 由 `PhysAddr::to_virt` 转出的 PMM 页表帧 (HHDM 恒等映射), 此处只做 `read_volatile`.
        let pml4e = unsafe { parent_pml4.add(i).read_volatile() };
        if (pml4e & 1) == 0 {
            continue;
        }
        // SAFETY: 类别 R; child_pml4 是本次克隆新建的子根表 (child_root 经 to_virt),
        // i 在 0..256 用户半区内, 与上一行父侧读同索引.
        let child_pml4e = unsafe { child_pml4.add(i).read_volatile() };
        if (child_pml4e & 1) == 0 {
            continue;
        }

        let parent_pdpt = PhysAddr(pml4e & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;
        let child_pdpt = PhysAddr(child_pml4e & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;

        for j in 0..512usize {
            // SAFETY: j 在 PDPT 页范围内
            let pdpte = unsafe { parent_pdpt.add(j).read_volatile() };
            // PS 位 (0x80) 置位 = 1GB 大页, 无下级 PD
            if (pdpte & 1) == 0 || (pdpte & 0x80) != 0 {
                continue;
            }
            // SAFETY: 类别 R; child_pdpt 来自上一行已判 present 的 child_pml4e 帧地址,
            // j < 512 落在 PDPT 页内.
            let child_pdpte = unsafe { child_pdpt.add(j).read_volatile() };
            if (child_pdpte & 1) == 0 {
                continue;
            }

            let parent_pd = PhysAddr(pdpte & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;
            let child_pd = PhysAddr(child_pdpte & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;

            let pd_base_va = ((i as u64) << 39) | ((j as u64) << 30);
            for_each_cow_leaf_in_pd(parent_pd, child_pd, pd_base_va, &mut f);
        }
    }
}

/// 释放克隆中途失败时已建成的子页表子树 (仅页表帧; 数据帧与内核映射不触碰).
///
/// 后序遍历: 先释放最底层页表帧, 最后释放 `root` 自身. 子页表页在分配时已被清零,
/// 故其低半区任何 present 槽位必为本次克隆所建; 高半区是内核页表的副本, 不在范围内.
///
/// 调用方须持有 `VMM_LOCK` (`defer_free` 的 `BATCH_HEAD` 单写者前提).
fn free_child_page_table_tree(root: u64) {
    if root == 0 {
        return;
    }
    let pml4 = PhysAddr(root).to_virt().0 as *mut u64;

    for i in 0..256usize {
        // SAFETY: i 在 PML4 低半区范围内; root 为 PMM 分配的有效页表帧
        let pml4e = unsafe { pml4.add(i).read_volatile() };
        if (pml4e & 1) == 0 {
            continue;
        }
        let pdpt = PhysAddr(pml4e & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;

        for j in 0..512usize {
            // SAFETY: j 在 PDPT 页范围内
            let pdpte = unsafe { pdpt.add(j).read_volatile() };
            // 大页 (PS) 无下级页表帧
            if (pdpte & 1) == 0 || (pdpte & 0x80) != 0 {
                continue;
            }
            let pd = PhysAddr(pdpte & 0x000F_FFFF_FFFF_F000).to_virt().0 as *mut u64;

            for k in 0..512usize {
                // SAFETY: k 在 PD 页范围内
                let pde = unsafe { pd.add(k).read_volatile() };
                if (pde & 1) == 0 || (pde & 0x80) != 0 {
                    continue;
                }
                release_child_table_frame(pde & 0x000F_FFFF_FFFF_F000);
            }
            release_child_table_frame(pdpte & 0x000F_FFFF_FFFF_F000);
        }
        release_child_table_frame(pml4e & 0x000F_FFFF_FFFF_F000);
    }
    release_child_table_frame(root);
}

/// 归还单个子页表帧.
///
/// 调用方须持 `VMM_LOCK`. 表帧与数据帧同属需计数帧 (经 `alloc_page` 计数 1), 故走
/// `mm::release_table_frame_locked` 的 `frame_dec` 单一归零门, 保证「同一表帧只入链
/// 一次」(归还时机与锁序见 `mm::release_table_frame_locked`).
fn release_child_table_frame(frame: u64) {
    super::release_table_frame_locked(PhysAddr(frame));
}

/// COW fault 处理: 为写入分配新页
///
/// # SMP Safety
/// 帧持有计数判定 (`frame_ref_count`) 与其后的映射/帧归还**在同一临界区内**完成
/// (`VMM_LOCK`), 消除"判定与映射之间被他核并发建映射改变帧计数"的 TOCTOU 窗口。
/// 已持锁的路径必须直接用 `cow_handle_fault_locked`, 否则构成递归加锁
/// (`VMM_LOCK` 非重入)。
#[must_use]
pub fn cow_handle_fault(pml4: u64, fault_addr: u64) -> Option<u64> {
    let lock_flags = super::Vmm::acquire_lock();
    let result = cow_handle_fault_locked(pml4, fault_addr);
    let epoch = super::Vmm::release_lock_with_epoch(lock_flags);
    // 就地复用支路: 释放锁的动作已发布破页代/目标核集合并发出 shootdown, 此时才能把帧
    // 从 2 (待发布) 转 3 (armed). 排空只认 3, 故这一步之前他核无法提前清标.
    if let Some((phys, token)) = result
        && token != 0
    {
        super::pmm::get_pmm().frame_cow_arm_clear(PhysAddr(phys), token, &epoch);
    }
    result.map(|(phys, _)| phys)
}

/// COW fault 处理 —— **要求调用方已持 `VMM_LOCK`**
///
/// 判定与映射同处一个临界区, 故须用 `map_page_in_table_locked` (不自取锁) 与
/// `release_frame_locked` (不自取锁)。读路径 `get_physical_in_pml4` 只做只读遍历,
/// 不取 `VMM_LOCK`, 可在持锁下安全调用。
///
/// 返回值 `(phys, token)`: `token != 0` 表示就地复用支路已把帧标记置 2 并登记了
/// 本次破页的唯一 token, 调用方须在释放 `VMM_LOCK` 后调用 `frame_cow_arm_clear`
/// 转 3；复制支路返回 token 0 (旧帧留给其他持有者, 标记不能清).
fn cow_handle_fault_locked(pml4: u64, fault_addr: u64) -> Option<(u64, u64)> {
    let page_aligned = fault_addr & !(PAGE_SIZE - 1);

    let old_phys = super::Vmm::get_physical_in_pml4(pml4, VirtAddr(page_aligned))?;
    let old_frame = old_phys.as_u64() & 0x000F_FFFF_FFFF_F000;

    let pmm_inst = super::pmm::get_pmm();

    // §8.1 判据: 计数 = 持有者数. <= 1 表示本映射即该帧唯一引用 (或该帧未计数,
    // 如设备/MMIO 映射) ⇒ 就地恢复可写, 无需复制.
    let should_reuse = pmm_inst.frame_ref_count(PhysAddr(old_frame)) <= 1;
    if should_reuse {
        // 唯一引用: 直接恢复 WRITABLE 位, 无需分配新页
        let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
        super::Vmm::map_page_in_table_locked(pml4, VirtAddr(page_aligned), old_phys, flags);
        // 计数 <= 1 ⇒ 不存在"另一个仍被写保护的持有者". 但此刻仍在 VMM 临界区内,
        // 破页代尚未发布; 先把标从 1 置 2, 出锁后再 arm 成 3, 由 TLB 代追平后的
        // 排空路径清 0. 复制支路 (下面) **不**清标: 旧帧还有别的持有者.
        let token = pmm_inst
            .frame_cow_defer_clear(PhysAddr(old_frame))
            .unwrap_or(0);
        return Some((old_phys.as_u64(), token));
    }

    let new_phys = pmm_inst.alloc_page()?;
    let new_virt = new_phys.to_virt();

    let old_virt = PhysAddr(old_frame).to_virt();
    // SAFETY: `old_frame` 取自 `get_physical_in_pml4` 返回的已映射 PTE 帧地址, `new_phys` 来自 `pmm_inst.alloc_page()`; 两者均为页对齐的 PMM 有效帧, 经 `PhysAddr::to_virt` 的 HHDM 恒等映射可读/写; 复制 PAGE_SIZE 字节, 新帧尚未映射故两区不重叠; 本函数要求已持 `VMM_LOCK`.
    unsafe {
        core::ptr::copy_nonoverlapping(
            old_virt.0 as *const u8,
            new_virt.0 as *mut u8,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    // 计数归零 = 无其他映射持有旧帧, 可以归还
    if pmm_inst.frame_dec(PhysAddr(old_frame)) {
        // 归零不等于"远端核 TLB 已失效": 若他核曾运行本进程, 其 TLB 仍缓存旧映射,
        // 立即归还后该帧可被重分配 ⇒ 他核经陈旧映射访问他人物理页 (UAF).
        // 归还时机 (两架构统一走延迟释放) 与锁序见 `mm::release_frame_locked`.
        super::release_frame_locked(PhysAddr(old_frame));
    }

    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    super::Vmm::map_page_in_table_locked(pml4, VirtAddr(page_aligned), new_phys, flags);
    Some((new_phys.as_u64(), 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_virt_index_functions() {
        // 低半区低地址: PML4 索引 0, PT 索引 1
        let low = VirtAddr(0x0000_0000_0000_1000u64);
        assert_eq!(low.pml4_idx(), 0);
        assert_eq!(low.pt_idx(), 1);

        // 低半区顶端: 0x7FFF_0000_0000 >> 39 = 0xFF ⇒ PML4 索引 255
        // (原用例对该地址断言 0, 与实现不符; UT-06 实测修正)
        let high = VirtAddr(0x0000_7FFF_0000_0000u64);
        assert_eq!(high.pml4_idx(), 255);
        assert_eq!(high.pt_idx(), 0);
    }
}
