//! 内存管理子系统
//!
//! kernel/mm 的 Rust 重写 (PMM, VMM, Kmalloc)
//! 提供物理内存管理、虚拟内存映射以及内核堆分配, 附带内存安全保证.
//!
//! ## 依赖声明
//!
//! privileged 内部依赖: sync, syscall, proc, tests
//! functions 依赖: `functions::mm` (安全代理)

use core::ptr::NonNull;
use core::sync::atomic::{AtomicU64, Ordering};

// 汇编入口在切换内核页表前把本核用户 CR3 写入 `SyscallPerCpu.user_cr3`
// (`[gs:USER_CR3_OFF]`); 页 fault handler 仅在调度器尚未建立当前进程时回落读取.
// host-test 下 isr.asm 无产物且 read_user_cr3_asm 桩化, 汇编符号声明一并排除.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
// SAFETY: C ABI 互操作，函数签名与外部代码约定一致
unsafe extern "C" {
    // F-A: 全局内核根表副本, 与注入槽同页 (该页映射进每份用户页表).
    // 入口在 GS/CR3 都还是用户态时用它无条件换表, 不依赖 GS.
    #[link_name = "KERNEL_ROOT_SAVE"]
    static KERNEL_ROOT_SAVE_ASM: AtomicU64;

    // V9 定向注入器槽位 (isr.asm .bss, 与上面两个槽同页)
    #[link_name = "INJ_ARMED"]
    static INJ_ARMED_ASM: AtomicU64;
    #[link_name = "INJ_LEFT"]
    static INJ_LEFT_ASM: AtomicU64;
    #[link_name = "INJ_C1"]
    static INJ_C1_ASM: AtomicU64;
    #[link_name = "INJ_C2"]
    static INJ_C2_ASM: AtomicU64;
    #[link_name = "INJ_C3"]
    static INJ_C3_ASM: AtomicU64;
    #[link_name = "INJ_C4"]
    static INJ_C4_ASM: AtomicU64;
    // V9-b: syscall 入口窗口注入点 (「GS=内核 / CR3=用户」态) 的命中计数.
    #[link_name = "INJ_C6"]
    static INJ_C6_ASM: AtomicU64;
    #[link_name = "INJ_MASK"]
    static INJ_MASK_ASM: AtomicU64;
}

/// V9: 武装入口定向注入器, `budget` 为总注入次数上限.
///
/// 只用于验收: 在入口/出口的 4 个状态边界用 `int 2` 精确注入 NMI 向量,
/// 复刻 (CS=0x08, GS, CR3) 的各种组合. 不调用本函数则注入器完全不生效.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
pub fn arm_entry_injection(budget: u64) {
    arm_entry_injection_masked(budget, 0xF);
}

/// V9: 带逐点掩码的武装. `mask` bit0..bit3 分别使能 P1..P4, 用于单点 A/B 定位.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
pub fn arm_entry_injection_masked(budget: u64, mask: u64) {
    // SAFETY: 均为 isr.asm .bss 中 8 字节对齐槽, 此刻在内核页表下, 初始化期单线程写.
    unsafe {
        INJ_MASK_ASM.store(mask, Ordering::Relaxed);
        INJ_LEFT_ASM.store(budget, Ordering::Relaxed);
        INJ_ARMED_ASM.store(1, Ordering::Release);
    }
}

/// V9: 读四个注入点各自命中次数.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
pub fn entry_injection_counts() -> (u64, u64, u64, u64) {
    // SAFETY: 只读 isr.asm .bss 中的对齐槽.
    unsafe {
        (
            INJ_C1_ASM.load(Ordering::Relaxed),
            INJ_C2_ASM.load(Ordering::Relaxed),
            INJ_C3_ASM.load(Ordering::Relaxed),
            INJ_C4_ASM.load(Ordering::Relaxed),
        )
    }
}

/// V9: 读四个注入点各自命中次数 (host-test 桩, 与 `read_user_cr3_asm` 同模式).
#[cfg(any(not(target_arch = "x86_64"), feature = "host-test"))]
#[must_use]
pub fn entry_injection_counts() -> (u64, u64, u64, u64) {
    (0, 0, 0, 0)
}

/// V9-b: 武装 syscall 入口窗口注入器 (「GS=内核 / CR3=用户」态).
///
/// 只用于验收: 在 `syscall_entry` 的 `swapgs` 与 `mov cr3` 之间用 `int 2`
/// 精确复刻 2026-11-29 静默停摆的注入源 —— 该窗口只有 NMI/#DB/#MC 能落入
/// (syscall 指令已清 IF), 是 F-A2 (`isr_common` 入口 CR3 穷尽性检查) 的定向
/// 验收判据。与 P1..P4 共用 `INJ_LEFT` 预算, 掩码位为 bit5 (0x20)。
/// 不调用本函数则注入器完全不生效。
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
pub fn arm_syscall_window_injection(budget: u64) {
    // SAFETY: 均为 isr.asm .bss 中 8 字节对齐槽, 此刻在内核页表下;
    // 与 arm_entry_injection_masked 同一并发口径 (初始化期单线程写).
    unsafe {
        INJ_MASK_ASM.fetch_or(1 << 5, Ordering::Relaxed);
        INJ_LEFT_ASM.store(budget, Ordering::Relaxed);
        INJ_ARMED_ASM.store(1, Ordering::Release);
    }
}

/// V9-b: 读 syscall 入口窗口注入点的命中次数.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
#[must_use]
pub fn syscall_window_injection_count() -> u64 {
    // SAFETY: 只读 isr.asm .bss 中的对齐槽.
    unsafe { INJ_C6_ASM.load(Ordering::Relaxed) }
}

/// V9-b: 读 syscall 入口窗口注入点的命中次数 (host-test 桩, 与 E-04 同模式).
#[cfg(any(not(target_arch = "x86_64"), feature = "host-test"))]
#[must_use]
pub fn syscall_window_injection_count() -> u64 {
    0
}

/// F-A: 把全局内核根表物理地址写入常映射页, 供汇编入口无依赖读取.
///
/// 必须在 KPTI 把 `KERNEL_ROOT_SAVE` 所在页映射进用户页表之后、且全局内核根表
/// 已确定之后调用一次. 该值此后不再变化 (内核线程与 `proc_ops` 用的就是它).
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
pub fn publish_kernel_root_for_entry() {
    let root = crate::privileged::mm::get_kernel_pml4();
    // SAFETY: 该符号是 isr.asm .bss 中的 8 字节对齐槽, 与注入槽同页;
    // 此刻已在内核页表下, 写入合法. 只在初始化期调用一次, 之后只读.
    unsafe { KERNEL_ROOT_SAVE_ASM.store(root, Ordering::Release) };
}

// 读取中断入口保存的用户 CR3 (page fault handler 使用)
// x86_64: 从本核 `SyscallPerCpu.user_cr3` (`gs:USER_CR3_OFF`) 读取, 入口汇编
// 在 KPTI 切换前写入; E 批起为 per-CPU, 不再使用 .bss 全局单槽.
// aarch64: 读本核 KPTI 槽的 user_ttbr0 —— 异常上下文里硬件 TTBR0 已被精化为本进程
// EL1 视图根 (L0 副本 + 下级表共享), 按视图根建新映射不会回写用户表, 故不能用
// get_current_pml4() (x86_64 侧已改为 per-CPU 显式用户根, 不再按 CR3 反查).
/// 读取 F-A 入口装表所用的全局内核根表副本 (只读诊断口).
///
/// 只在 panic 快照里用: 把「panic 时刻的 CR3」与「入口本该装上的根」直接比对,
/// 判定内核是否正跑在用户页表上 —— 这是 §九 那条窗口缺陷的判定性证据,
/// 不依赖任何推断. 返回 0 表示尚未发布 (用户态首次进入前).
#[must_use]
pub fn read_kernel_root_asm() -> u64 {
    #[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
    {
        // SAFETY: KERNEL_ROOT_SAVE 是 isr.asm .bss 中 8 字节对齐的原子槽;
        // 只读一次, 不取锁, 可在 panic 上下文安全调用.
        unsafe { KERNEL_ROOT_SAVE_ASM.load(Ordering::Acquire) }
    }
    #[cfg(all(target_arch = "x86_64", feature = "host-test"))]
    {
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        0
    }
}

/// 读取中断入口保存的用户态页表根物理地址 (x86_64 CR3 / aarch64 真用户根).
///
/// aarch64 的 KPTI 槽保存完整 `TTBR0_EL1`（含 ASID tag），本函数返回前剥离
/// tag，保持调用方"返回值是 L0 页表物理地址"的既有契约（[`Vmm`] 遍历与
/// `destroy_page_table` 均按裸物理地址消费）。
#[must_use]
pub fn read_user_cr3_asm() -> u64 {
    // 符号桩化 (host-test): host 无 isr.asm 产物且不执行中断上下文读取,
    // 常量中性返回 0 (与 E-04 cpu_id 桩同模式).
    #[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
    {
        // E 批: 入口把本核用户 CR3 写入 `SyscallPerCpu.user_cr3`
        // (`gs:[USER_CR3_OFF]`), 不再读写 .bss 全局单槽.
        crate::privileged::arch::gdt::gdt_peek_saved_user_cr3()
    }
    #[cfg(all(target_arch = "x86_64", feature = "host-test"))]
    {
        0
    }
    #[cfg(target_arch = "aarch64")]
    {
        // 槽位为 0 (尚未进入过用户态, 或上电路径未登记) 时回退硬件 TTBR0,
        // 与改造前的取值一致, 不新增失效模式。
        let user_ttbr0 = kpti::kpti_get_user_ttbr0();
        if user_ttbr0 != 0 {
            asid_aarch64::strip_ttbr_address(user_ttbr0)
        } else {
            vmm::get_current_pml4()
        }
    }
}

/// 将 `Copy` POD 值视为只读字节视图.
///
/// 供 functions 层零 unsafe 序列化 POD 结构 (如写入 fd) 使用. `T: Copy`
/// 保证无 `Drop` / 无内部可变别名, 按位读取安全.
pub fn pod_as_bytes<T: Copy>(val: &T) -> &[u8] {
    // SAFETY: val 是有效 `&T`; `size_of::<T>()` 字节完全落在 val 内存范围内;
    // `from_raw_parts` 仅构造只读 u8 视图 (对齐要求 u8=1 恒满足), 不越界.
    unsafe {
        core::slice::from_raw_parts(
            core::ptr::from_ref(val).cast::<u8>(),
            core::mem::size_of::<T>(),
        )
    }
}

pub mod pmm;

#[cfg(target_arch = "x86_64")]
#[path = "vmm_x86_64.rs"]
pub mod vmm;

#[cfg(target_arch = "aarch64")]
#[path = "vmm_aarch64.rs"]
pub mod vmm;

/// aarch64 用户地址空间 ASID 注册表与作用域 TLB 失效（TM-2）.
#[cfg(target_arch = "aarch64")]
#[path = "asid_aarch64.rs"]
pub(crate) mod asid_aarch64;

/// 架构无关的 VMM 类型别名 (x86_64 为 `VirtualMemoryManager`, aarch64 为 `Aarch64Vmm`).
///
/// 跨架构共用代码在调用两架构同形的关联函数 (如 `acquire_lock` / `get_pte_value`)
/// 时使用本别名, 避免把架构专有类型名写进 `cow` / `swap` 等共享模块.
#[cfg(target_arch = "x86_64")]
pub use vmm::VirtualMemoryManager as Vmm;

/// 架构无关的 VMM 类型别名 (x86_64 为 `VirtualMemoryManager`, aarch64 为 `Aarch64Vmm`).
#[cfg(target_arch = "aarch64")]
pub use vmm::Aarch64Vmm as Vmm;

/// 全局分配器尾随元数据布局算式 (对齐偏移 / 页数, host 可单测)
pub mod alloc_meta;
/// T-02: 物理页帧分配决策 trait
pub mod alloc_trait;
/// MM-01: 匿名 `MAP_SHARED` 共享页对象.
pub mod anon_shared;
pub mod api;
pub mod arch;
pub mod copy_user;
#[cfg(feature = "host-test")]
mod copy_user_host;
pub mod cow;

pub use anon_shared::AnonShared;
pub use cow::{SharedAnonRange, SharedFileRange};
pub mod cross_process;
/// 跨架构共用的 TLB shootdown 延迟释放机制 (x86_64 与 aarch64 共用, 禁平行实现)
pub(crate) mod deferred_free;
/// 引导交付区早期预留与搬移 (memblock 式, 见该模块顶部口径)
pub mod early_reserve;
pub mod frame;
pub mod kmalloc;
/// 惰性页池 — 按需分配 4KB 物理页的后备存储 (替代子系统级静态容量数组)
pub mod lazy_arena;
/// L-03: 机制 API 集中导出 — 供 functions 层策略实现调用
pub mod mechanism;
/// D3: NUMA 拓扑感知与内存策略
pub mod numa;
pub mod page_fault;
pub mod page_fault_policy;
pub mod pcache;
/// D-2①: uaccess 的 PA 生命周期契约 (页 pin/refcount, pin-then-verify)
pub mod pin;
/// T2-2: PMM 策略决策 trait (阶数选择/碎片化/水位线)
pub mod pmm_trait;
/// DECISION-O ②: 内存压力机制 (类型/状态/update_pressure 包装 + 分级策略注册口)
pub mod pressure;
pub mod slab;
/// T2-3: Slab 策略决策 trait (缓存大小选择/对象数计算/分配优先级)
pub mod slab_trait;
pub mod swap;
/// T2-4: Swap 策略决策 trait (LRU 管理/回收决策/kswapd 触发)
pub mod swap_trait;
/// T1 G4: userfaultfd 机制 (#PF 拦截 + 事件队列 + 用户态提供页)
pub mod uffd;
pub mod vdso;
pub mod vma;

#[cfg(target_arch = "x86_64")]
pub mod kpti;
#[cfg(target_arch = "aarch64")]
#[path = "kpti_aarch64.rs"]
pub mod kpti;

// 重新导出常用类型
pub use kmalloc::*;
pub use lazy_arena::LazyPageArena;
pub(crate) use lazy_arena::alloc_zeroed_page_as;
pub use pmm::*;
pub use vmm::*;

// api 公共接口 re-export — 避免跨子系统直接访问 mm::api 内部
// 注意: 不使用 glob re-export 因与 vmm::* 有名称冲突 (vmm_init 等)
pub use api::{
    KmallocStats, PageFaultInfo, PfResult, VmaInfo, copy_from_user, copy_from_user_in_mm,
    copy_to_user, copy_to_user_in_mm, handle_page_fault, handle_user_page_fault, is_user_buf,
    k_free, k_malloc, kfree, kmalloc_stats, pmm_alloc_huge_page, pmm_alloc_huge_page_phys,
    pmm_alloc_page, pmm_alloc_page_phys, pmm_alloc_pages, pmm_alloc_pages_phys, pmm_dump_stats,
    pmm_free_huge_page, pmm_free_page, pmm_free_page_phys, pmm_free_pages, pmm_free_pages_phys,
    pmm_get_free_pages, pmm_get_total_pages, pmm_get_used_pages, pmm_init, pmm_init_bitmap,
    pmm_is_aligned_for_huge, user_addr_max, vma_get_current_mm, vma_set_current_mm,
    vma_snapshot_current, vmm_clone_user_page_table_cow, vmm_destroy_page_table,
    vmm_switch_page_table,
};

// vma 公共类型 re-export — 避免跨子系统直接访问 mm::vma 内部
pub use vma::{FileBackedVma, MmStruct, Vma, VmaType, mm_release, mm_retain};

// swap 公共接口 re-export — 避免跨子系统直接访问 mm::swap 内部
pub use swap::{kswapd_wakeup, set_page_locked};

// kpti 公共接口 re-export — 避免跨子系统直接访问 mm::kpti 内部
#[cfg(target_arch = "aarch64")]
pub use kpti::kpti_trampoline_ttbr1_or_kernel;
// x86_64 侧: B 批起用户页表不再映射任务内核栈顶页; TSS.RSP0 固定指向
// per-CPU entry stack, 用户出口统一走 trampoline 栈.

// KPTI 方案 S3 公共接口 re-export (aarch64 专属) — fork 路径补建子进程 EL1 视图
#[cfg(target_arch = "aarch64")]
pub use api::vmm_build_el1_view;

// alloc_trait 公共接口 re-export — T-02 策略-机制分离
pub use alloc_trait::{
    AllocContext, AllocDecision, FallbackAllocPolicy, FrameAllocDecision, current_alloc_decision,
    register_alloc_decision,
};

/// 注销一个地址空间中所有文件映射页对 Page Cache 的映射持有.
///
/// `Process::drop` 与 exec 换表在销毁用户页表前调用: 这两条路径不经过
/// `munmap` 的 `release_file_pages`, 若只 `destroy_page_table` 逐 leaf
/// `frame_dec`, 页缓存条目的 `ref_count` 不会同步下降, 会留下永久映射持有.
/// 本函数按 VMA 区间走与 `munmap` 相同的 `pcache_release_range_for_va` 判据
/// (PTE 帧恰为缓存帧才注销), 故 COW 已换出的私有页、从未缺页的页均不会误减.
///
/// # Safety
///
/// `mm` 必须为空, 或指向调用方仍持有一份引用的有效 `MmStruct`; `cr3` 必须是
/// 该地址空间当前用户页表根, 且本调用是销毁该页表前的最后持有者.
pub unsafe fn release_file_mappings(mm: *mut MmStruct, cr3: u64) {
    if mm.is_null() || cr3 == 0 {
        return;
    }
    // SAFETY: mm 由 Process::drop / replace_user_space 在本进程 mm 引用注销前传入,
    // 此时指针非空且 VMA 容器未释放; VMA 锁序与 release_file_pages 拆除路径相同.
    let vmas = unsafe { (*mm).vmas.lock() };
    let page_size = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
    for vma in vmas.iter() {
        if vma.kind != VmaType::FileBacked {
            continue;
        }
        let Some(inode_id) = vma.inode_id else {
            continue;
        };
        let page_count = (vma.end - vma.start) / page_size;
        let first_page_index = vma.offset / PAGE_SIZE;
        // 忽略理由：批量注销按 VMA 尽力释放缓存持有, 返回值仅用于统计.
        let _ = pcache::pcache_release_range_for_va(
            cr3,
            vma.start as u64,
            page_count,
            inode_id,
            first_page_index,
        );
    }
}

// pmm_trait 公共接口 re-export — T2-2 PMM 策略-机制分离
pub use pmm_trait::{
    FallbackPmmPolicy, PmmPolicy, PmmPolicyContext, Watermarks, current_pmm_policy,
    register_pmm_policy,
};

// slab_trait 公共接口 re-export — T2-3 Slab 策略-机制分离
pub use slab_trait::{
    FallbackSlabPolicy, SlabAllocSource, SlabPolicy, SlabPolicyContext, current_slab_policy,
    register_slab_policy,
};

// swap_trait 公共接口 re-export — T2-4 Swap 策略-机制分离
pub use swap_trait::{
    FallbackSwapPolicy, LruPageInfo, SwapPolicy, SwapPolicyContext, current_swap_policy,
    register_swap_policy,
};

// page_fault_policy 公共接口 re-export — 缺页策略-机制分离
pub use page_fault_policy::{
    FallbackPageFaultPolicy, PageFaultPolicy, current_page_fault_policy, register_page_fault_policy,
};

// cow 模块的计数入口已收敛到 PMM 帧持有计数面 (`pmm::frame_inc` / `frame_dec` /
// `frame_ref_count`), 原 `cow_inc_ref` / `cow_dec_ref` / `cow_init` / `cow_ref_count`
// re-export 随 `COW_REFS` 一并删除 (见 docs/plan/archive/cr3-lifetime-ownership.md §8.1)

// uffd 公共接口 re-export — userfaultfd 槽位机制 (functions 侧 fd 对象消费).
// fd 对象模型阶段 3 起机制面以槽位下标为键, fd 编号归 per-process FdTable.
pub use uffd::{
    UffdFaultOutcome, UffdIoApi, UffdIoCopy, UffdIoRange, UffdIoRegister, UffdIoZeropage,
    UffdMsgPagefault, api_negotiate, clear_reader, create as uffd_create, fault_notify,
    fill_provided_page, is_active as uffd_is_active, is_open as uffd_is_open, poll_ready,
    pop_event, provide_page, register as uffd_register, release as uffd_release, set_reader,
    unregister as uffd_unregister, wake as uffd_wake,
};

// DECOUPL-4: 顶层 re-export NUMA 初始化入口, 避免 privileged 内部 3+ 层深度访问
pub use numa::numa_init;

// mechanism 模块供 functions 层通过 privileged::mm::mechanism::* 访问机制 API
// 不使用 glob re-export 因与现有 api re-export 产生歧义

/// Page size and huge-page constants (统一从 config.rs 引用)
pub use crate::privileged::config::{
    HUGE_PAGE_1G_SHIFT, HUGE_PAGE_1G_SIZE, HUGE_PAGE_2M_SHIFT, HUGE_PAGE_2M_SIZE, PAGE_SHIFT,
    PAGE_SIZE,
};

/// 内存布局常量
/// `x86_64`: 高半核映射 (`0xFFFF_8000_0000_0000`)
/// aarch64: 高半区内核区 (`0xFFFF_0000_0000_0000`, 内核区 VMA = LMA + 本常量)
#[cfg(target_arch = "x86_64")]
pub const KERNEL_BASE: u64 = 0xFFFF_8000_0000_0000_u64;
#[cfg(target_arch = "aarch64")]
pub const KERNEL_BASE: u64 = 0xFFFF_0000_0000_0000_u64;
/// 物理地址空间基址 (`0`, 恒等映射起点)
pub const PHYSICAL_BASE: u64 = 0x0000_0000_0000_0000_u64;

/// 内核直射区 (`phys_to_virt(PA) = PA + KERNEL_BASE`) 的**引导页表基线**上界 (不含).
///
/// 本常量只描述 boot 页表在进入 Rust 前已建好的固定窗口, 不是运行期可访问上界:
/// 引导阶段会按固件内存图调用 [`set_direct_map_limit`] 扩展页表, 之后所有
/// "该物理地址能否直射" 的判断必须走 [`direct_map_limit`].
///
/// `x86_64`: boot 页表在 `PML4[0]` (`pd_low{,2,3,4}`) 与 `PML4[256]` (`pd_high{,2,3,4}`)
/// 各建 4 GiB 恒等映射.
/// aarch64: TTBR1 的 `L0_TABLE` 经 `L1_IDMAP` 提供 `KERNEL_BASE + PA` 高别名，低 1 GiB
/// 为 Device、次 1 GiB 为 DRAM (Normal).
#[cfg(target_arch = "x86_64")]
pub const DIRECT_MAP_LIMIT: u64 = 4 * 1024 * 1024 * 1024;
#[cfg(target_arch = "aarch64")]
pub const DIRECT_MAP_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

/// x86_64 高段直射窗的虚拟基址 (`KERNEL_BASE + 64 GiB`).
///
/// 4 GiB 以上物理内存不能继续放在 `KERNEL_BASE + PA`: `KERNEL_BASE + 4 GiB`
/// 起是 per-CPU entry area / KPTI 入口依赖面的固定槽位. 高段直射窗从 64 GiB
/// 偏移开始, 与固定对象区 (4 GiB..64 GiB) 完全隔离:
/// `phys_to_virt(PA) = DIRECT_MAP_HIGH_BASE + (PA - 4 GiB)` (PA ≥ 4 GiB).
#[cfg(target_arch = "x86_64")]
pub const DIRECT_MAP_HIGH_BASE: u64 = KERNEL_BASE + 64 * 1024 * 1024 * 1024;

/// 直射区可扩展的绝对上界 (64 GiB).
///
/// 该值只受页表元数据体量约束, 与具体机器无关: 2 MiB 页每个 1 GiB 需一张 PD 页,
/// 64 GiB 共 64 张 PD 页 (aarch64 为 64 个 1 GiB block 项). 超过本上界的 RAM 不纳入
/// PMM 管理, 由启动日志显式告警, 不静默截断成"可用内存变少".
pub const DIRECT_MAP_MAX: u64 = 64 * 1024 * 1024 * 1024;

/// 运行期直射区上界; 0 表示尚未扩展, 取 [`DIRECT_MAP_LIMIT`] 基线.
static MAPPED_DIRECT_LIMIT: AtomicU64 = AtomicU64::new(0);

/// 把请求上界规范化为 1 GiB 对齐、`[DIRECT_MAP_LIMIT, DIRECT_MAP_MAX]` 内的值.
fn normalize_direct_limit(limit: u64) -> u64 {
    // 引导页表至少覆盖 `DIRECT_MAP_LIMIT`, 故运行期上界不得低于该基线;
    // 否则 PMM 会按更小的 `direct_map_limit()` 钳制, 白丢已映射的可用内存.
    limit
        .clamp(DIRECT_MAP_LIMIT, DIRECT_MAP_MAX)
        .div_ceil(1024 * 1024 * 1024)
        .saturating_mul(1024 * 1024 * 1024)
}

/// 设置运行期直射区上界, 返回实际生效值.
///
/// 入参按 1 GiB 向上取整并钳制到 [`DIRECT_MAP_MAX`]; 只允许单调扩大, 重复调用
/// 不会缩小既有窗口 (缩小需要拆页表, 本工程不提供该路径).
pub fn set_direct_map_limit(limit: u64) -> u64 {
    let aligned = normalize_direct_limit(limit);
    let mut current = MAPPED_DIRECT_LIMIT.load(Ordering::Acquire);
    loop {
        let next = current.max(aligned);
        match MAPPED_DIRECT_LIMIT.compare_exchange(
            current,
            next,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return next,
            Err(observed) => current = observed,
        }
    }
}

/// 运行期直射区上界 (字节, 不含).
#[must_use]
pub fn direct_map_limit() -> u64 {
    let mapped = MAPPED_DIRECT_LIMIT.load(Ordering::Acquire);
    if mapped == 0 {
        DIRECT_MAP_LIMIT
    } else {
        mapped
    }
}

/// x86_64 AP SIPI trampoline 的低半区物理/虚拟页 (`0x08 << 12`).
///
/// K-1e runtime 低半区归零后，这是全局内核根低半区**唯一**保留的恒等页：
/// AP 在实模式/MMU 关闭阶段必须按物理地址 `0x8000` 取指，SIPI 向量固定为
/// 0x08，无法改成高半区别名。其余低半区内核镜像恒等全部退役。
#[cfg(target_arch = "x86_64")]
pub const BOOT_TRAMPOLINE_BASE: u64 = 0x8000;

/// 用户空间低地址保护阈值.
/// 低于此地址的指针视为空指针/不可解引用区域, 用于 canary 校验、
/// 地址合法性检查等场景.
/// `x86_64`: Linux 习惯 0x1000 (4 KiB), 覆盖 NULL 页 + 少量保留区.
/// aarch64: 同 0x1000.
pub const USER_ADDR_FLOOR: u64 = 0x1000;

/// 用户态 VA 下界 — 所有用户映射 (mmap / ELF `PT_LOAD`) 的统一起算底线.
///
/// 双架构同口径: 恒等于用户 ELF 装载基址 [`crate::privileged::config::memory::USER_CODE_BASE`].
/// D-1 起 x86_64 用户 VA 布局不再与内核映像大小联动; D-2 前置③ (真退役) 起
/// 全局根低半区恒等窗已**整体归零**, K-1c 起 per-process kview 已整体退役
/// (全局根不镜像用户页), 用户映射与恒等映射不再可能重叠
/// (I4 代理面失真的根因消失), 历史上 `max(恒等窗口上界, USER_CODE_BASE)`
/// 的联动取值 (K-08 时期) 随之收敛. 本下界保留为纯布局策略.
///
/// 注意与 [`USER_ADDR_FLOOR`] 区分: 后者是空指针/canary 判定阈值, 本函数是
/// 可映射地址的下界.
#[must_use]
pub fn user_va_lower_bound() -> u64 {
    crate::privileged::config::memory::USER_CODE_BASE
}

/// 用户空间低地址上限 (`x86_64` 兼容阈值).
/// 低于此地址的 RIP/故障地址视为空指针区域, 用于异常处理中的
/// 地址分类 (空指针解引用 vs 用户有效地址).
/// `x86_64`: 0xFFFF (覆盖 null descriptor + 低 64 KiB 保留区).
/// aarch64: 0xFFFF (与 `x86_64` 一致).
#[cfg(target_arch = "x86_64")]
pub const USER_ADDR_MIN: u64 = 0xFFFF;
#[cfg(target_arch = "aarch64")]
pub const USER_ADDR_MIN: u64 = 0xFFFF;

/// 缓存行大小 (字节). `x86_64` 与 aarch64 通用值为 64.
/// 用于 DMA 缓存刷写对齐、false sharing 避免等场景.
pub const CACHE_LINE_SIZE: u64 = 64;

/// 运行期跨核 TLB 失效探针的专用虚拟地址 (用户半区 `PML4[255]` 空闲槽).
///
/// 选址依据: 用户半区 (`PML4[0..255]`) 不参与 KPTI 共享 (KPTI 仅复制高半区
/// `PML4[256..512]`), 且引导期只有 `PML4[0]` 与 `PML4[256]` 被 boot 建立
/// (低 4 GiB 恒等映射), 故 `PML4[255]` 可整槽新建 / 整槽拆除而不扰动既有映射.
/// 该页在探针未装备时无映射, 装备前不得访问 (见 `privileged::smp::tlb_probe_report`).
pub const TLB_PROBE_VA: u64 = 0x0000_7F80_0000_0000;

/// 内核文本段基址 (符号地址).
/// `x86_64`: 高半核最高 2GB 区域 (-2GB 符号地址), 用于内核代码绝对寻址
///   和 RIP/地址分类 (内核文本段 vs 直接映射区).
/// aarch64: 内核镜像装载基址 (LMA 0x40080000) 的高半区地址.
#[cfg(target_arch = "x86_64")]
pub const KERNEL_TEXT_BASE: u64 = 0xFFFF_FFFF_8000_0000;
#[cfg(target_arch = "aarch64")]
pub const KERNEL_TEXT_BASE: u64 = KERNEL_BASE + 0x4008_0000;

/// 页表项标志 (与 C 定义一致)
pub const PAGE_PRESENT: u64 = 1 << 0;
/// 可写位 (bit1)
pub const PAGE_WRITABLE: u64 = 1 << 1;
/// 用户态可访问位 (bit2)
pub const PAGE_USER: u64 = 1 << 2;
/// 大页标志 (bit7)
pub const PAGE_HUGE: u64 = 1 << 7; // 大页标志 (huge page)
/// 禁止执行位 (bit63)
pub const PAGE_NX: u64 = 1u64 << 63;

/// 裸 `u64` 页表项是否为**用户 leaf** —— 帧持有计数面的唯一判据.
///
/// fork 的 +1 侧 (`cow::clone_user_page_table_cow_inner`) 与拆除的 −1 侧
/// (`vmm::unmap_page_in_table` / `vmm::destroy_page_table`) 必须**同集**, 否则会把
/// 仍在映射的帧计入零而误释放 (UAF). 置于父模块是为了让两处共用同一实现 ——
/// `vmm` 反向依赖 `cow` 会构成模块环依赖 (违反 F3).
///
/// 类型化封装 `PageTableEntry::is_user` 只适用于 `x86_64` 的 PTE 结构, 裸 `u64`
/// 判据必须按架构分派位布局:
/// - `x86_64`: bit2 为用户位 (USER).
/// - aarch64: bits[1:0] = 0b11 页描述符, bit6 = AP[1] (EL0 可访问).
///   aarch64 的 bit2 是 MAIR 属性索引位, 裸用 `PAGE_USER` 会误判.
#[inline]
pub(crate) fn is_user_leaf(entry: u64) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        entry & PAGE_USER != 0
    }
    #[cfg(target_arch = "aarch64")]
    {
        entry & 0b11 == 0b11 && entry & (1 << 6) != 0
    }
}

/// 单级页表翻译结果: 目标虚拟地址对应的物理地址 + 叶子项是否可写.
///
/// 供跨进程用户内存代理 (`mm::cross_process`) 判定目标页的写权限:
/// 读方向只需 `phys`, 写方向必须额外校验 `writable` (只读页拒绝写入).
/// `writable` 取自叶子表项 (4KB PTE / 2MB 或 1GB 大页) 的写位, 各架构布局不同,
/// 由 `vmm::translate_in_pml4` 按架构填值.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageTranslation {
    /// 翻译得到的物理地址 (含页内偏移)
    pub phys: PhysAddr,
    /// 叶子表项是否允许写 (x86_64: PTE.W; aarch64: `AP[2] == 0`)
    pub writable: bool,
}

/// 归还一个物理帧 —— **要求调用方已持 `VMM_LOCK`**
///
/// 「帧计数归零后何时真正归还物理页」的**唯一语义点** (mm 子系统共用此入口,
/// 不再在调用点重复架构分派): 统一走延迟释放 [`deferred_free::defer_free`] ——
/// 把帧挂入批次链, 等全部在线核的 TLB 代追平后才真正归还 PMM.
///
/// 原因: 归零不等于「远端核 TLB 已失效」—— 他核若曾运行该地址空间, 其 TLB 仍
/// 缓存旧映射, 立即归还的帧被重分配后会经陈旧映射访问他人物理页 (UAF).
/// x86_64 需靠定向 IPI 让对端重载 CR3; aarch64 的广播失效 (`tlbi vaae1is`) 虽已
/// 覆盖跨核, 但仍需对端执行上下文同步 (`dsb`) 并声明追平代, 页表页方可安全回收.
/// 故两架构共用同一延迟释放实现 (禁平行实现); `defer_free` 内部以本帧前 16 字节
/// 为链节点, 故**同一帧只能入链一次**.
///
/// 锁序约束: 调用方另持的锁必须在 `VMM_LOCK` **之前**取得 (如 `VMA_LOCK`);
/// **不得在持有 pcache 桶锁时调用** —— 既定锁序为 `VMA_LOCK → VMM_LOCK → 桶锁`,
/// 桶锁内调用构成反向嵌套.
#[track_caller]
pub(crate) fn release_frame_locked(phys: PhysAddr) {
    deferred_free::defer_free(phys.0);
}

/// 归还一个**页表结构帧** —— **要求调用方已持 `VMM_LOCK`**
///
/// 页表结构帧 (PML4/PDPT/PD/PT, aarch64 L0-L3) 与用户数据帧同属「需计数的帧」:
/// 帧经 `alloc_page` 分配即被 `alloc_page` 置计数 1 (§3.2 计数契约), 故**必须**先经
/// [`frame_dec`] 的单一归零门 —— 只有恰好把计数减到 0 的那一次才允许送入延迟释放链.
///
/// 与 [`release_frame_locked`] 的区别: 后者把帧**无条件**挂入批次链, 适用于数据页
/// (unmap 路径已先经 `frame_dec` 门控). 页表帧若绕过 `frame_dec` 直接入链, 一旦同一
/// 表帧被两处释放 (如双路径/重入), 就会二次入链 —— 帧内链节点 (前 16 字节, 见
/// [`deferred_free`] 模块契约) 被覆盖后形成自环/交叉环, 令链遍历永不终止. 本入口以
/// `frame_dec` 归零判据作为「同一表帧只入链一次」的**单一门**, fail-closed 地拒绝
/// 未计数帧 (计数 0) 与仍有持有者的帧.
///
/// 锁序约束同 [`release_frame_locked`].
#[track_caller]
pub(crate) fn release_table_frame_locked(phys: PhysAddr) {
    if get_pmm().frame_dec(phys) {
        deferred_free::defer_free(phys.0);
    }
}

/// 批量归还用户数据帧 —— **要求调用方已持 `VMM_LOCK`**
///
/// `frames` 内每帧是一次独立持有注销; 内部以单次 PMM 锁批量 `frame_dec`,
/// 仅对真正归零的帧送入延迟释放链. 锁序与单帧路径一致 (`VMM_LOCK → PMM`).
#[track_caller]
pub(crate) fn release_data_frames_locked(frames: &mut [PhysAddr]) {
    let zeroed = get_pmm().frame_dec_batch(frames);
    for phys in &frames[..zeroed] {
        release_frame_locked(*phys);
    }
}

/// 范围拆表单个分批最多覆盖的页数 (与一级页表的 512 项对齐).
pub(crate) const RANGE_UNMAP_PAGE_CAP: usize = 512;

/// 范围拆表的待释放帧批次: 先清页表项, 待本批 TLB 失效完成后再注销帧引用并入延迟链.
///
/// 为什么不能边清边调 `release_frame_locked` / `release_table_frame_locked`:
/// 延迟链节点复用帧的前 16 字节 (`deferred_free` 契约), 而批量拆表在 TLB 失效
/// 之前仍可能有其它核经陈旧翻译访问该帧. 故先把待释放帧暂存本批次的栈内定长
/// 容器, 范围 TLB 失效完成后再统一 `frame_dec` 并送入延迟链.
///
/// 容量上界: 每个分批至多跨越一张 2 MiB 页表 (512 个 4 KiB 叶子), 页表帧至多
/// 连带释放 3 张 (PT/L3 + PD/L2 + PDPT/L1), 故 512 + 4 的容量对单批恒不溢出.
pub(crate) struct RangeReleaseBatch {
    data_frames: [u64; RANGE_UNMAP_PAGE_CAP],
    data_len: usize,
    table_frames: [u64; 4],
    table_len: usize,
}

impl RangeReleaseBatch {
    /// 创建空批次.
    pub(crate) const fn new() -> Self {
        Self {
            data_frames: [0; RANGE_UNMAP_PAGE_CAP],
            data_len: 0,
            table_frames: [0; 4],
            table_len: 0,
        }
    }

    /// 暂存一个待 `frame_dec` 的用户数据帧.
    pub(crate) fn push_data(&mut self, frame: u64) {
        assert!(
            self.data_len < RANGE_UNMAP_PAGE_CAP,
            "RangeReleaseBatch: data_frames 溢出 (单批不得超过 512 页)"
        );
        self.data_frames[self.data_len] = frame;
        self.data_len += 1;
    }

    /// 暂存一个待释放的页表结构帧.
    pub(crate) fn push_table(&mut self, frame: u64) {
        assert!(
            self.table_len < self.table_frames.len(),
            "RangeReleaseBatch: table_frames 溢出 (单批至多连带释放 3 张页表)"
        );
        self.table_frames[self.table_len] = frame;
        self.table_len += 1;
    }

    /// 本批 TLB 失效完成后结算: 注销数据帧引用并归还页表结构帧.
    ///
    /// 调用方必须已持 `VMM_LOCK`, 且已完成覆盖本批虚拟地址的范围 TLB 失效.
    pub(crate) fn release_after_flush(&mut self) {
        for frame in self.data_frames.iter().take(self.data_len) {
            let phys = PhysAddr(*frame);
            if get_pmm().frame_dec(phys) {
                release_frame_locked(phys);
            }
        }
        for frame in self.table_frames.iter().take(self.table_len) {
            release_table_frame_locked(PhysAddr(*frame));
        }
        self.data_len = 0;
        self.table_len = 0;
    }
}

/// 归还一个物理帧 —— **自持 `VMM_LOCK` 变体**
///
/// 语义与锁序约束见 [`release_frame_locked`]; 本入口只负责加/解锁, 供不持
/// `VMM_LOCK` 的路径 (缺页换叶 / COW / 页缓存条目释放) 使用. 已持锁的路径必须
/// 直接用 `release_frame_locked`, 否则构成递归加锁.
#[track_caller]
pub(crate) fn release_frame(phys: PhysAddr) {
    let lock_flags = Vmm::acquire_lock();
    release_frame_locked(phys);
    Vmm::release_lock(lock_flags);
}

/// 页表索引辅助宏
#[inline]
#[must_use]
pub const fn pml4_index(addr: u64) -> usize {
    ((addr >> 39) & 0x1FF) as usize
}

#[inline]
/// 提取地址的 PDPT (页目录指针表) 索引 (`bits[38:30]`).
#[must_use]
pub const fn pdpt_index(addr: u64) -> usize {
    ((addr >> 30) & 0x1FF) as usize
}

#[inline]
/// 提取地址的 PD (页目录) 索引 (`bits[29:21]`).
#[must_use]
pub const fn pd_index(addr: u64) -> usize {
    ((addr >> 21) & 0x1FF) as usize
}

#[inline]
/// 提取地址的 PT (页表) 索引 (`bits[20:12]`).
#[must_use]
pub const fn pt_index(addr: u64) -> usize {
    ((addr >> 12) & 0x1FF) as usize
}

/// 物理地址转虚拟地址 (内核空间)
///
/// x86_64 分两段: `[0, 4 GiB)` 走 `KERNEL_BASE + PA` (内核映像与低端 MMIO 的既有
/// 别名), `[4 GiB, DIRECT_MAP_MAX)` 走 `DIRECT_MAP_HIGH_BASE + (PA - 4 GiB)`,
/// 避开 `KERNEL_BASE + 4 GiB` 起的 per-CPU entry area 固定槽位.
#[inline]
#[must_use]
pub fn phys_to_virt(phys: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if phys >= DIRECT_MAP_LIMIT {
        return DIRECT_MAP_HIGH_BASE + (phys - DIRECT_MAP_LIMIT);
    }
    phys + KERNEL_BASE
}

/// 虚拟地址转物理地址 (内核空间)
///
/// [`phys_to_virt`] 的逆映射; 非直射区别名 (内核 text/rodata、entry area 等)
/// 仍按 `VA - KERNEL_BASE` 归一为链接期物理偏移口径.
#[inline]
#[must_use]
pub fn virt_to_phys(virt: u64) -> u64 {
    #[cfg(target_arch = "x86_64")]
    if virt >= DIRECT_MAP_HIGH_BASE {
        return (virt - DIRECT_MAP_HIGH_BASE) + DIRECT_MAP_LIMIT;
    }
    virt - KERNEL_BASE
}

/// 页大小类型枚举 (4KB / 2MB / 1GB).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PageSize {
    /// 标准 4KB 页
    Size4K = 0, // Standard 4KB page
    /// 2MB 大页
    Size2M = 1, // 2MB huge page
    /// 1GB 巨型页
    Size1G = 2, // 1GB giant page
}

impl PageSize {
    /// 返回当前页大小 (字节)
    #[must_use]
    pub fn size(self) -> u64 {
        match self {
            Self::Size4K => PAGE_SIZE,
            Self::Size2M => HUGE_PAGE_2M_SIZE,
            Self::Size1G => HUGE_PAGE_1G_SIZE,
        }
    }

    /// 返回当前页大小对应的位移量 (log2 字节数)
    #[must_use]
    pub fn shift(self) -> u64 {
        match self {
            Self::Size4K => PAGE_SHIFT,
            Self::Size2M => HUGE_PAGE_2M_SHIFT,
            Self::Size1G => HUGE_PAGE_1G_SHIFT,
        }
    }

    /// 检查地址是否按当前页大小正确对齐
    #[must_use]
    pub fn is_aligned(self, addr: u64) -> bool {
        let mask = self.size() - 1;
        (addr & mask) == 0
    }
}

/// 内存信息结构 (与 C 结构体一致)
#[derive(Debug, Clone, Copy)]
#[repr(C)]
#[derive(Default)]
pub struct MemoryInfo {
    /// 物理页总数
    pub total_pages: u64,
    /// 空闲物理页数
    pub free_pages: u64,
    /// 已用物理页数
    pub used_pages: u64,
    /// 内核映像结束地址 (可用内存起点)
    pub kernel_end: u64,
}

impl MemoryInfo {
    /// 全零构造 (const, 供静态初始化)
    #[must_use]
    pub const fn const_default() -> Self {
        Self {
            total_pages: 0,
            free_pages: 0,
            used_pages: 0,
            kernel_end: 0,
        }
    }
}

/// 物理地址的类型安全包装.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PhysAddr(pub u64);

impl PhysAddr {
    /// 由裸物理地址构造
    #[must_use]
    pub fn new(addr: u64) -> Self {
        Self(addr)
    }

    /// 返回裸地址值
    #[must_use]
    pub fn as_u64(self) -> u64 {
        self.0
    }

    /// 向上对齐到页边界
    #[inline]
    #[must_use]
    pub fn align_up(self, align: u64) -> Self {
        Self((self.0 + align - 1) & !(align - 1))
    }

    /// 向下对齐到页边界
    #[inline]
    #[must_use]
    pub fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }

    /// 转为内核空间虚拟地址
    #[must_use]
    pub fn to_virt(self) -> VirtAddr {
        VirtAddr(phys_to_virt(self.0))
    }
}

/// 虚拟地址 (类型安全包装)
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct VirtAddr(pub u64);

impl VirtAddr {
    /// 由裸虚拟地址构造
    #[must_use]
    pub fn new(addr: u64) -> Self {
        Self(addr)
    }

    /// 返回裸地址值
    #[must_use]
    pub fn as_u64(self) -> u64 {
        self.0
    }

    /// 向上对齐到页边界
    #[inline]
    #[must_use]
    pub fn align_up(self, align: u64) -> Self {
        Self((self.0 + align - 1) & !(align - 1))
    }

    /// 向下对齐到页边界
    #[inline]
    #[must_use]
    pub fn align_down(self, align: u64) -> Self {
        Self(self.0 & !(align - 1))
    }

    /// 转为物理地址 (假定为内核空间)
    #[must_use]
    pub fn to_phys(self) -> PhysAddr {
        PhysAddr(virt_to_phys(self.0))
    }

    /// 获取该地址的 PML4 索引
    #[must_use]
    pub fn pml4_idx(self) -> usize {
        pml4_index(self.0)
    }

    /// 获取该地址的 PDPT 索引
    #[must_use]
    pub fn pdpt_idx(self) -> usize {
        pdpt_index(self.0)
    }

    /// 获取该地址的 PD 索引
    #[must_use]
    pub fn pd_idx(self) -> usize {
        pd_index(self.0)
    }

    /// 获取该地址的 PT 索引
    #[must_use]
    pub fn pt_idx(self) -> usize {
        pt_index(self.0)
    }
}

// 页表项标志 (bitflags 风格)
bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct PageFlags: u64 {
        const PRESENT     = 1 << 0;
        const WRITABLE    = 1 << 1;
        const USER        = 1 << 2;
        const WRITE_THROUGH = 1 << 3;
        const CACHE_DISABLE = 1 << 4;
        const ACCESSED    = 1 << 5;
        const DIRTY       = 1 << 6;
        const HUGE_PAGE   = 1 << 7;
        const GLOBAL      = 1 << 8;
        const NX          = 1u64 << 63;
    }
}

impl Default for PageFlags {
    fn default() -> Self {
        Self::PRESENT | Self::WRITABLE
    }
}

/// 页表项结构 (与 C 位域布局一致)
#[repr(C)]
pub struct PageTableEntry {
    bits: AtomicU64,
}

impl PageTableEntry {
    /// 构造全零页表项
    #[must_use]
    pub fn new() -> Self {
        Self {
            bits: AtomicU64::new(0),
        }
    }

    /// 从裸值创建
    #[must_use]
    pub fn from_value(value: u64) -> Self {
        Self {
            bits: AtomicU64::new(value),
        }
    }

    /// 返回页表项原始值.
    pub fn value(&self) -> u64 {
        self.bits.load(Ordering::Acquire)
    }

    /// 设置页表项原始值.
    pub fn set_value(&self, value: u64) {
        self.bits.store(value, Ordering::Release);
    }

    /// 判断页表项是否置 Present (存在) 位.
    pub fn is_present(&self) -> bool {
        self.bits.load(Ordering::Acquire) & PAGE_PRESENT != 0
    }

    /// 设置 Present 标志位.
    pub fn set_present(&self, present: bool) {
        let mut val = self.bits.load(Ordering::Acquire);
        if present {
            val |= PAGE_PRESENT;
        } else {
            val &= !PAGE_PRESENT;
        }
        self.bits.store(val, Ordering::Release);
    }

    /// 判断页表项是否置 Writable (可写) 位.
    pub fn is_writable(&self) -> bool {
        self.bits.load(Ordering::Acquire) & PAGE_WRITABLE != 0
    }

    /// 设置 Writable 标志位.
    pub fn set_writable(&self, writable: bool) {
        let mut val = self.bits.load(Ordering::Acquire);
        if writable {
            val |= PAGE_WRITABLE;
        } else {
            val &= !PAGE_WRITABLE;
        }
        self.bits.store(val, Ordering::Release);
    }

    /// 判断页表项是否置 User (用户可访问) 位.
    pub fn is_user(&self) -> bool {
        self.bits.load(Ordering::Acquire) & PAGE_USER != 0
    }

    /// 设置 User 标志位.
    pub fn set_user(&self, user: bool) {
        let mut val = self.bits.load(Ordering::Acquire);
        if user {
            val |= PAGE_USER;
        } else {
            val &= !PAGE_USER;
        }
        self.bits.store(val, Ordering::Release);
    }

    /// 判断页表项是否置 Huge (大页) 位.
    pub fn is_huge(&self) -> bool {
        self.bits.load(Ordering::Acquire) & PAGE_HUGE != 0
    }

    /// 返回帧地址 (页的物理地址).
    pub fn frame(&self) -> PhysAddr {
        PhysAddr(self.bits.load(Ordering::Acquire) & 0x000F_FFFF_FFFF_F000)
    }

    /// 设置帧地址.
    pub fn set_frame(&self, frame: PhysAddr) {
        let mut val = self.bits.load(Ordering::Acquire);
        val = (val & !0x000F_FFFF_FFFF_F000) | (frame.0 & 0x000F_FFFF_FFFF_F000);
        self.bits.store(val, Ordering::Release);
    }

    /// 返回所有标志位的 `PageFlags` 位掩码.
    pub fn flags(&self) -> PageFlags {
        PageFlags::from_bits_truncate(self.bits.load(Ordering::Acquire))
    }

    /// 从 `PageFlags` 位掩码设置所有标志位.
    pub fn set_flags(&self, flags: PageFlags) {
        let mut val = self.bits.load(Ordering::Acquire);
        val = (val & !(PageFlags::all().bits())) | flags.bits();
        self.bits.store(val, Ordering::Release);
    }
}

impl Default for PageTableEntry {
    fn default() -> Self {
        Self::new()
    }
}

/// 将帧缓冲物理地址映射到内核虚拟地址空间
///
/// 帧缓冲位于 PCI MMIO 区域（高位物理地址）。K-1e 起 runtime 低半区恒等已
/// 退役，本函数经 `phys_to_virt` 在**高半区直射区别名**上动态建立 2MB 大页
/// 映射，确保帧缓冲与 DISPI 寄存器可被内核访问；低半区不再保留任何副本。
///
/// G1 阶段暂不配置 Write-Combining 缓存模式 (通过 PAT)，
/// 这不会阻止像素正常显示；WC 优化将在 G3 阶段添加。
#[must_use]
pub fn map_framebuffer(phys_addr: u64, size: u64) -> *mut u8 {
    // aarch64 的 TTBR1 直射区由 `mmu::init` 建立的 1GiB Normal block 覆盖
    // `[0x4000_0000, 0x8000_0000)` (以及低 1GiB Device 区). 帧缓冲已在其中,
    // 不能再调用 `map_huge_page` 拆分 1GiB block: `ensure_next_level` 会把
    // block 描述符当"非表"处理并覆盖成空 L2 表, 导致整段直射区瞬时失效.
    // 因此这里只返回既有别名, 不做二次映射.
    #[cfg(target_arch = "aarch64")]
    {
        let _ = size;
        phys_to_virt(phys_addr) as *mut u8
    }

    #[cfg(target_arch = "x86_64")]
    {
        use crate::privileged::mm::get_vmm;

        let vmm = get_vmm();

        let page_2m: u64 = 0x20_0000;
        let start_page = phys_addr & !(page_2m - 1);
        let end = phys_addr + size;
        let end_page = (end + page_2m - 1) & !(page_2m - 1);

        let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::GLOBAL;

        let mut pa = start_page;
        while pa < end_page {
            let va = phys_to_virt(pa);
            match vmm.map_huge_page(VirtAddr(va), PhysAddr(pa), flags, PageSize::Size2M) {
                Ok(()) => {}
                Err(e) => {
                    crate::klog_boot_info!(
                        "[MM] map_framebuffer: FAILED pa={:#X} va={:#X} err={}",
                        pa,
                        va,
                        e
                    );
                }
            }
            pa += page_2m;
        }

        phys_to_virt(phys_addr) as *mut u8
    }
}

#[cfg(test)]
mod direct_limit_tests {
    use super::{DIRECT_MAP_LIMIT, DIRECT_MAP_MAX, normalize_direct_limit};

    #[test]
    fn request_below_boot_baseline_clamps_up() {
        assert_eq!(normalize_direct_limit(512 * 1024 * 1024), DIRECT_MAP_LIMIT);
        assert_eq!(normalize_direct_limit(0), DIRECT_MAP_LIMIT);
    }

    #[test]
    fn request_rounds_up_to_gib_and_caps_at_max() {
        let five_gib = 5 * 1024 * 1024 * 1024;
        assert_eq!(normalize_direct_limit(five_gib + 1), 6 * 1024 * 1024 * 1024);
        assert_eq!(normalize_direct_limit(DIRECT_MAP_MAX + 1), DIRECT_MAP_MAX);
    }
}
