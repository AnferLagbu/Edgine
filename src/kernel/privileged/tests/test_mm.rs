use super::check;
use crate::privileged::mm::KERNEL_BASE;
use crate::privileged::mm::{
    MemoryInfo, PAGE_SIZE, PageFlags, PageSize, PageTableEntry, PhysAddr, VirtAddr,
};
use crate::privileged::mm::{
    pd_index, pdpt_index, phys_to_virt, pml4_index, pt_index, virt_to_phys,
};
use crate::privileged::tests::{TestResult, runner};
use crate::register_tests_inner;

fn test_phys_addr() -> TestResult {
    let pa = PhysAddr::new(0x1000);
    check!(pa.as_u64() == 0x1000, "PhysAddr as_u64 mismatch");

    let aligned = pa.align_up(0x20_0000);
    check!(aligned.as_u64() == 0x20_0000, "align_up 2M mismatch");

    let down = pa.align_down(0x20_0000);
    check!(down.as_u64() == 0, "align_down 2M mismatch");

    let va = pa.to_virt();
    check!(va.as_u64() == KERNEL_BASE + 0x1000, "phys_to_virt mismatch");
    TestResult::Pass
}

fn test_virt_addr() -> TestResult {
    let va = VirtAddr::new(KERNEL_BASE + 0x2000);
    let pa = va.to_phys();
    check!(pa.as_u64() == 0x2000, "virt_to_phys mismatch");

    let idx = va.pml4_idx();
    check!(idx < 512, "pml4_idx should be < 512");

    let idx2 = va.pdpt_idx();
    check!(idx2 < 512, "pdpt_idx should be < 512");
    TestResult::Pass
}

fn test_page_size() -> TestResult {
    let s4k = PageSize::Size4K;
    check!(s4k.size() == 4096, "4K size mismatch");
    check!(s4k.shift() == 12, "4K shift mismatch");
    check!(s4k.is_aligned(0x1000), "0x1000 should be 4K aligned");
    check!(!s4k.is_aligned(0x100), "0x100 should not be 4K aligned");

    let s2m = PageSize::Size2M;
    check!(s2m.size() == 2 * 1024 * 1024, "2M size mismatch");
    check!(s2m.is_aligned(0x20_0000), "0x200000 should be 2M aligned");
    TestResult::Pass
}

fn test_page_table_entry() -> TestResult {
    let pte = PageTableEntry::new();
    check!(!pte.is_present(), "new PTE should not be present");

    pte.set_present(true);
    check!(pte.is_present(), "should be present after set");

    pte.set_writable(true);
    check!(pte.is_writable(), "should be writable after set");

    pte.set_frame(PhysAddr::new(0x1000));
    check!(pte.frame().as_u64() == 0x1000, "frame mismatch");

    let flags = pte.flags();
    check!(
        flags.contains(PageFlags::PRESENT),
        "flags should have PRESENT"
    );
    check!(
        flags.contains(PageFlags::WRITABLE),
        "flags should have WRITABLE"
    );
    TestResult::Pass
}

fn test_page_flags() -> TestResult {
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    check!(flags.contains(PageFlags::PRESENT), "should have PRESENT");
    check!(flags.contains(PageFlags::WRITABLE), "should have WRITABLE");
    check!(flags.contains(PageFlags::USER), "should have USER");
    check!(!flags.contains(PageFlags::NX), "should not have NX");

    let no_user = flags & !PageFlags::USER;
    check!(
        !no_user.contains(PageFlags::USER),
        "should not have USER after removal"
    );
    TestResult::Pass
}

fn test_memory_info() -> TestResult {
    let info = MemoryInfo::const_default();
    check!(info.total_pages == 0, "default total should be 0");
    check!(info.free_pages == 0, "default free should be 0");
    check!(info.used_pages == 0, "default used should be 0");
    TestResult::Pass
}

fn test_address_translation() -> TestResult {
    let phys: u64 = 0x123_4000;
    let virt = phys_to_virt(phys);
    check!(virt == KERNEL_BASE + phys, "phys_to_virt mismatch");

    let back = virt_to_phys(virt);
    check!(back == phys, "virt_to_phys roundtrip mismatch");
    TestResult::Pass
}

fn test_page_index_helpers() -> TestResult {
    let addr: u64 = KERNEL_BASE | (1u64 << 39) | (2u64 << 30) | (3u64 << 21) | (4u64 << 12);
    let pml4 = pml4_index(addr);
    let pdpt = pdpt_index(addr);
    let pd = pd_index(addr);
    let pt = pt_index(addr);
    check!(pml4 < 512, "pml4 index out of range");
    check!(pdpt < 512, "pdpt index out of range");
    check!(pd < 512, "pd index out of range");
    check!(pt < 512, "pt index out of range");
    TestResult::Pass
}

/// VMA 级 NUMA 策略: mbind 落地路径 (设置 / 查询 / 覆盖校验 / 清除)
fn test_vma_numa_policy() -> TestResult {
    use crate::privileged::mm::numa::{NumaPolicy, NumaRangePolicy};
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};

    let mm = MmStruct::new();
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let vma = Vma::new(0x40_0000, 0x40_2000, flags, VmaType::Anonymous);
    check!(mm.insert_vma(vma).is_ok(), "insert_vma failed");

    // 未设置 → None (回退进程级策略)
    check!(
        mm.numa_policy_at(0x40_0000).is_none(),
        "policy should start empty"
    );

    let policy = NumaRangePolicy {
        mode: NumaPolicy::Bind,
        nodemask: 0b01,
    };
    match mm.set_numa_policy_range(0x40_0000, 0x40_2000, Some(policy)) {
        Ok(bytes) => check!(bytes == 0x2000, "covered bytes mismatch"),
        Err(_) => return TestResult::Fail("set_numa_policy_range failed"),
    }
    check!(
        mm.numa_policy_at(0x40_1000) == Some(policy),
        "policy query mismatch"
    );

    // 空洞范围 (无 VMA 覆盖) → EFAULT
    check!(
        mm.set_numa_policy_range(0x50_0000, 0x50_1000, Some(policy))
            .is_err(),
        "hole range should fail"
    );
    // 部分覆盖 (超出 VMA 边界) → EFAULT (SIMPLIFIED: 无 split_vma)
    check!(
        mm.set_numa_policy_range(0x40_0000, 0x40_3000, Some(policy))
            .is_err(),
        "partial overlap should fail"
    );
    // 失败调用不得改动已生效策略
    check!(
        mm.numa_policy_at(0x40_0000) == Some(policy),
        "failed call must not modify policy"
    );

    // MPOL_DEFAULT 语义: 清除范围策略
    check!(
        mm.set_numa_policy_range(0x40_0000, 0x40_2000, None).is_ok(),
        "clear failed"
    );
    check!(
        mm.numa_policy_at(0x40_0000).is_none(),
        "policy should be cleared"
    );
    TestResult::Pass
}

/// `MPOL_*` ABI 模式值 → `NumaPolicy` 映射 (与枚举判别值不同的编码)
fn test_numa_policy_linux_mode() -> TestResult {
    use crate::privileged::mm::numa::{
        MPOL_BIND, MPOL_DEFAULT, MPOL_INTERLEAVE, MPOL_PREFERRED, NumaPolicy,
    };

    check!(
        NumaPolicy::from_linux_mode(MPOL_DEFAULT) == Some(NumaPolicy::Default),
        "MPOL_DEFAULT mapping mismatch"
    );
    check!(
        NumaPolicy::from_linux_mode(MPOL_PREFERRED) == Some(NumaPolicy::Preferred),
        "MPOL_PREFERRED mapping mismatch"
    );
    check!(
        NumaPolicy::from_linux_mode(MPOL_BIND) == Some(NumaPolicy::Bind),
        "MPOL_BIND mapping mismatch"
    );
    check!(
        NumaPolicy::from_linux_mode(MPOL_INTERLEAVE) == Some(NumaPolicy::Interleave),
        "MPOL_INTERLEAVE mapping mismatch"
    );
    check!(
        NumaPolicy::from_linux_mode(4).is_none(),
        "unknown mode should be rejected"
    );
    TestResult::Pass
}

// ============================================================================
// T1 G4: userfaultfd
// ============================================================================

/// userfaultfd 实例生命周期 + `UFFDIO_API` 握手
fn test_uffd_instance_lifecycle() -> TestResult {
    use crate::privileged::mm::uffd::{
        UFFD_API, UFFDIO_COPY, UFFDIO_REGISTER, UFFDIO_UNREGISTER, UFFDIO_WAKE, UFFDIO_ZEROPAGE,
    };
    use crate::privileged::mm::{
        api_negotiate, uffd_create, uffd_is_active, uffd_is_open, uffd_release,
    };

    let Some(idx) = uffd_create(4242) else {
        return TestResult::Fail("uffd_create failed");
    };
    check!(uffd_is_open(idx), "new instance should be open");
    check!(!uffd_is_active(idx), "should be inactive before UFFDIO_API");

    // 版本校验: 不支持的 api 值 → EINVAL
    check!(
        api_negotiate(idx, UFFD_API + 1, 0).is_err(),
        "unsupported api version should fail"
    );
    match api_negotiate(idx, UFFD_API, 0) {
        Ok(out) => {
            check!(out.api == UFFD_API, "api echo mismatch");
            // SIMPLIFIED: features 恒为 0 (仅支持 MISSING 模式, 见 privileged/mm/uffd.rs)
            check!(out.features == 0, "features should be 0");
            let want =
                UFFDIO_REGISTER | UFFDIO_UNREGISTER | UFFDIO_WAKE | UFFDIO_COPY | UFFDIO_ZEROPAGE;
            check!(out.ioctls == want, "ioctls bitmap mismatch");
        }
        Err(_) => return TestResult::Fail("UFFDIO_API handshake failed"),
    }

    check!(uffd_release(idx), "release should succeed");
    check!(!uffd_is_open(idx), "released instance should be closed");
    check!(!uffd_release(idx), "double release should fail");
    TestResult::Pass
}

/// userfaultfd 参数校验 (不触及当前地址空间的前置校验分支)
fn test_uffd_register_arg_validation() -> TestResult {
    use crate::privileged::mm::uffd::{UFFD_API, UFFDIO_REGISTER_MODE_MISSING};
    use crate::privileged::mm::{
        api_negotiate, provide_page, uffd_create, uffd_register, uffd_release, uffd_unregister,
        uffd_wake,
    };

    let Some(idx) = uffd_create(1) else {
        return TestResult::Fail("uffd_create failed");
    };
    check!(api_negotiate(idx, UFFD_API, 0).is_ok(), "handshake failed");

    let mode = UFFDIO_REGISTER_MODE_MISSING;
    check!(
        uffd_register(idx, 0x40_0000, 0, mode).is_err(),
        "zero length should fail"
    );
    check!(
        uffd_register(idx, 0x40_0001, PAGE_SIZE, mode).is_err(),
        "unaligned start should fail"
    );
    check!(
        uffd_register(idx, 0x40_0000, PAGE_SIZE + 1, mode).is_err(),
        "unaligned len should fail"
    );
    check!(
        uffd_register(idx, 0x40_0000, PAGE_SIZE, 0).is_err(),
        "empty mode should fail"
    );
    check!(
        uffd_register(idx, 0x40_0000, PAGE_SIZE, 2).is_err(),
        "mode without MISSING should fail"
    );
    check!(
        uffd_register(999, 0x40_0000, PAGE_SIZE, mode).is_err(),
        "out-of-range slot should fail"
    );

    // 无匹配注册区间 → EINVAL
    check!(
        uffd_unregister(idx, 0x40_0000, PAGE_SIZE).is_err(),
        "unregister without match should fail"
    );
    // 无挂起缺页 → 唤醒为空操作 (Ok(false))
    match uffd_wake(idx, 0x40_0000, PAGE_SIZE) {
        Ok(woken) => check!(!woken, "wake without pending fault should be no-op"),
        Err(_) => return TestResult::Fail("wake should not fail"),
    }

    let full_page = [0u8; crate::privileged::glue::usize_from_u64(PAGE_SIZE)];
    check!(
        provide_page(idx, 0x40_0001, None).is_err(),
        "unaligned page should fail"
    );
    check!(
        provide_page(idx, 0x40_0000, Some(&[0u8; 8][..])).is_err(),
        "short data should fail"
    );
    check!(
        provide_page(idx, 0x40_0000, Some(&full_page[..])).is_err(),
        "provide without pending fault should fail"
    );

    check!(uffd_release(idx), "release should succeed");
    TestResult::Pass
}

/// A-16 甲: 地址空间查询的单一真源 = 当前任务的 `Process.mm` (非全局槽).
///
/// 判别力 (若恢复全局 `CURRENT_MM` 形态):
/// - 任务 A/B 各挂不同 `MmStruct`, 切换 current 后查询必须随任务切换; 全局槽读
///   "最后一次写入" ⇒ 切回 A 后仍返回 B 的地址 ⇒ 断言红.
/// - 任务 C 未挂载 mm ⇒ 必须 `None`; 全局槽仍返回 B 的地址 ⇒ 断言红.
#[cfg(feature = "host-test")]
fn test_current_mm_follows_current_task() -> TestResult {
    TestResult::Skip("A-16: host 无进程表与调度器当前任务, 跳过")
}

#[cfg(not(feature = "host-test"))]
fn test_current_mm_follows_current_task() -> TestResult {
    use crate::privileged::mm::vma::MmStruct;
    use crate::privileged::mm::{vma_get_current_mm, vma_set_current_mm};
    use crate::privileged::proc::raw;
    use crate::privileged::proc::{PROCESS_TABLE, Scheduler};

    /// 临时进程装卸: 分配 PID + 构造进程 + 插入进程表.
    fn install(name: &str) -> Option<(u32, *mut crate::privileged::proc::Process)> {
        let pid = PROCESS_TABLE.allocate_pid()?;
        let ptr = raw::alloc_process(pid, name, None);
        if PROCESS_TABLE.insert(ptr) {
            Some((pid, ptr))
        } else {
            raw::drop_boxed_process(ptr);
            PROCESS_TABLE.free_pid(pid);
            None
        }
    }

    let prev_current = Scheduler::current();
    let a = install("current-mm-a");
    let b = install("current-mm-b");
    let c = install("current-mm-c");
    let (Some((pid_a, ptr_a)), Some((pid_b, ptr_b)), Some((pid_c, ptr_c))) = (a, b, c) else {
        for (pid, ptr) in [a, b, c].into_iter().flatten() {
            let _ = PROCESS_TABLE.remove(pid);
            raw::drop_boxed_process(ptr);
            PROCESS_TABLE.free_pid(pid);
        }
        return TestResult::Fail("install temporary tasks failed");
    };

    let mm_a = MmStruct::new();
    let mm_b = MmStruct::new();
    let ptr_of = |m: &MmStruct| core::ptr::from_ref(m);
    let current_mm = || vma_get_current_mm().map(core::ptr::from_ref);

    let result = (|| -> TestResult {
        Scheduler::set_current(pid_a);
        vma_set_current_mm(ptr_of(&mm_a));
        check!(
            current_mm() == Some(ptr_of(&mm_a)),
            "任务 A 必须读到 A 的 mm"
        );

        Scheduler::set_current(pid_b);
        vma_set_current_mm(ptr_of(&mm_b));
        check!(
            current_mm() == Some(ptr_of(&mm_b)),
            "任务 B 必须读到 B 的 mm"
        );

        // 切回 A 且不再写入: 必须仍是 A 的 mm (全局槽形态此处返回 B)
        Scheduler::set_current(pid_a);
        check!(
            current_mm() == Some(ptr_of(&mm_a)),
            "切回 A 后必须按任务读回 A 的 mm (不得读最后写入者)"
        );

        // 未挂载的任务 → None (全局槽形态此处返回 B)
        Scheduler::set_current(pid_c);
        check!(current_mm().is_none(), "未挂载 mm 的任务必须读到 None");
        TestResult::Pass
    })();

    // 无条件拆除: 恢复调度器当前进程 → 摘 mm 挂载 → 摘表 → 释放描述符.
    // M5: 本测试的 mm 是栈对象, 必须在 `Process::drop` 前清空槽位; 否则 Drop
    // 会按持有引用注销一个非堆指针.
    Scheduler::set_current(prev_current.unwrap_or(0));
    for (pid, ptr) in [(pid_a, ptr_a), (pid_b, ptr_b), (pid_c, ptr_c)] {
        let _ = PROCESS_TABLE.with_process(pid, |p| {
            p.mm.store(core::ptr::null_mut(), core::sync::atomic::Ordering::Release);
        });
        let _ = PROCESS_TABLE.remove(pid);
        raw::drop_boxed_process(ptr);
        PROCESS_TABLE.free_pid(pid);
    }
    result
}

/// host-test 无 PMM 初始化且无当前地址空间 → 跳过 (依赖裸机 #PF 与物理页)
#[cfg(feature = "host-test")]
fn test_uffd_register_and_fault_flow() -> TestResult {
    TestResult::Skip("E-04: host 无 PMM 初始化, 跳过 (依赖裸机物理内存分配)")
}

/// userfaultfd 注册 → 缺页登记 → 用户态提供页 → 重入映射 全流程
///
/// 包装层负责临时安装测试地址空间与 fd 回收, 断言主体在 [`uffd_flow_body`]
/// (单一出口保证 fd 不泄漏). A-16 甲后地址空间的挂载点是**当前任务**的
/// `Process.mm`, 故须安装一个真实当前任务, 而不是写全局槽.
#[cfg(not(feature = "host-test"))]
fn test_uffd_register_and_fault_flow() -> TestResult {
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};
    use crate::privileged::mm::{uffd_create, uffd_release, vma_set_current_mm};
    use crate::privileged::proc::raw;
    use crate::privileged::proc::{PROCESS_TABLE, Scheduler};

    const BASE: u64 = 0x40_0000;

    let mm = MmStruct::new();
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let vma = Vma::new(
        crate::privileged::glue::usize_from_u64(BASE),
        crate::privileged::glue::usize_from_u64(BASE + 2 * PAGE_SIZE),
        flags,
        VmaType::Anonymous,
    );
    if mm.insert_vma(vma).is_err() {
        return TestResult::Fail("insert_vma failed");
    }

    // 临时安装测试地址空间 (测试运行器全程关中断, 无并发切换风险).
    // 实例按创建者 tgid 归属缺页, 故须先安装当前任务再创建实例.
    let prev_current = Scheduler::current();
    let Some(pid) = PROCESS_TABLE.allocate_pid() else {
        return TestResult::Fail("no free PID for uffd flow");
    };
    let proc_ptr = raw::alloc_process(pid, "uffd-flow", None);
    if !PROCESS_TABLE.insert(proc_ptr) {
        raw::drop_boxed_process(proc_ptr);
        PROCESS_TABLE.free_pid(pid);
        return TestResult::Fail("insert uffd task failed");
    }
    Scheduler::set_current(pid);
    vma_set_current_mm(core::ptr::from_ref(&mm));
    let Some(idx) = uffd_create(crate::privileged::proc::process_get_current_tgid()) else {
        // 无条件拆除现场
        vma_set_current_mm(core::ptr::null());
        Scheduler::set_current(prev_current.unwrap_or(0));
        let _ = PROCESS_TABLE.remove(pid);
        raw::drop_boxed_process(proc_ptr);
        PROCESS_TABLE.free_pid(pid);
        return TestResult::Fail("uffd_create failed");
    };
    let result = uffd_flow_body(idx);
    // 无条件拆除: 先摘挂载, 再恢复调度器当前进程, 最后摘表释放描述符.
    vma_set_current_mm(core::ptr::null());
    Scheduler::set_current(prev_current.unwrap_or(0));
    let _ = PROCESS_TABLE.remove(pid);
    raw::drop_boxed_process(proc_ptr);
    PROCESS_TABLE.free_pid(pid);

    if !uffd_release(idx) {
        return TestResult::Fail("release should succeed");
    }
    result
}

#[cfg(not(feature = "host-test"))]
fn uffd_flow_body(idx: usize) -> TestResult {
    use crate::privileged::mm::uffd::{
        UFFD_API, UFFD_EVENT_PAGEFAULT, UFFD_PAGEFAULT_FLAG_WRITE, UFFDIO_REGISTER_MODE_MISSING,
    };
    use crate::privileged::mm::{
        UffdFaultOutcome, api_negotiate, fault_notify, fill_provided_page, pop_event, provide_page,
        uffd_is_active, uffd_register, uffd_unregister,
    };

    /// `UffdInstance::ranges` 容量 (`privileged/mm/uffd.rs::MAX_RANGES`)
    const MAX_RANGES: usize = 4;
    const BASE: u64 = 0x40_0000;
    const MODE: u64 = UFFDIO_REGISTER_MODE_MISSING;

    check!(api_negotiate(idx, UFFD_API, 0).is_ok(), "handshake failed");
    // 未被 VMA 覆盖的区间 → EFAULT
    check!(
        uffd_register(idx, 0x60_0000, PAGE_SIZE, MODE).is_err(),
        "unmapped range should fail"
    );
    // 同一区间重复注册至容量上限, 再注册 → ENOSPC
    for _ in 0..MAX_RANGES {
        check!(
            uffd_register(idx, BASE, PAGE_SIZE, MODE).is_ok(),
            "register within capacity failed"
        );
    }
    check!(
        uffd_register(idx, BASE, PAGE_SIZE, MODE).is_err(),
        "exceeding MAX_RANGES should fail"
    );
    check!(
        uffd_is_active(idx),
        "instance should be active after register"
    );

    // 未注册页 → 交回内核 demand paging
    check!(
        fault_notify(BASE + PAGE_SIZE, 0) == UffdFaultOutcome::NotRegistered,
        "unregistered page should fall back to demand paging"
    );

    // 注册页缺页 → 事件入队 + Waiting
    check!(
        fault_notify(BASE, UFFD_PAGEFAULT_FLAG_WRITE) == UffdFaultOutcome::Waiting,
        "registered page fault should wait for user data"
    );
    match pop_event(idx) {
        Some(ev) => {
            check!(ev.event == UFFD_EVENT_PAGEFAULT, "event code mismatch");
            check!(ev.address == BASE, "fault address mismatch");
            check!(
                ev.flags == UFFD_PAGEFAULT_FLAG_WRITE,
                "fault flags mismatch"
            );
        }
        None => return TestResult::Fail("page fault event should be queued"),
    }

    // 非挂起页 / 无挂起缺页 → EINVAL
    check!(
        provide_page(idx, BASE + PAGE_SIZE, None).is_err(),
        "providing a non-pending page should fail"
    );
    // SIMPLIFIED: 单挂起页模型 — 服务线程只能填充当前挂起页
    let filled = [0x5Au8; crate::privileged::glue::usize_from_u64(PAGE_SIZE)];
    check!(
        provide_page(idx, BASE, Some(&filled[..])).is_ok(),
        "provide pending page failed"
    );
    check!(
        fault_notify(BASE, 0) == UffdFaultOutcome::Ready,
        "second fault should observe provided data"
    );

    // 重入映射: 物理页填充 staged 数据 + 状态复位
    let pmm_inst = crate::privileged::mm::pmm::get_pmm();
    let Some(phys) = pmm_inst.alloc_page() else {
        return TestResult::Fail("pmm alloc_page failed");
    };
    let ok = fill_provided_page(BASE, phys);
    // SAFETY: phys 由 PMM 分配, `to_virt` 给出有效内核虚拟地址; 该页尚未映射给任何
    // 用户地址空间, 测试独占访问, 仅读取校验 staged 数据是否已写入.
    let content_ok = {
        let base_ptr = phys.to_virt().0 as *const u8;
        let probes = [
            0usize,
            1,
            2048,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1,
        ];
        probes
            .iter()
            // SAFETY: `base_ptr` 是本次 PMM 新分配页的内核直接映射地址 (见上方块级 SAFETY),
            // `probes` 四个偏移 0 / 1 / 2048 / PAGE_SIZE-1 全落在该页内 ⇒ `add(i)` 不越界;
            // `read_volatile` 只读一字节按值返回, 不构造引用, 该页尚未映射给任何用户地址空间。
            .all(|&i| unsafe { core::ptr::read_volatile(base_ptr.add(i)) } == 0x5A)
    };
    pmm_inst.free_page(phys);
    check!(ok, "fill_provided_page should succeed");
    check!(content_ok, "provided page content mismatch");
    check!(
        provide_page(idx, BASE, None).is_err(),
        "provide after mapping should fail (state reset)"
    );

    // 注销全部区间后 → 交回内核 demand paging
    for _ in 0..MAX_RANGES {
        check!(
            uffd_unregister(idx, BASE, PAGE_SIZE).is_ok(),
            "unregister failed"
        );
    }
    check!(
        fault_notify(BASE, 0) == UffdFaultOutcome::NotRegistered,
        "after unregister should fall back to demand paging"
    );
    TestResult::Pass
}

/// host-test 无 PMM 初始化且无页表物理内存 → 跳过 (依赖裸机页表分配)
#[cfg(feature = "host-test")]
fn test_count_present_user_pages() -> TestResult {
    TestResult::Skip("E-04: host 无 PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// OOMD RSS 近似 (页表用户页计数) 的行为验证
///
/// 覆盖 `count_present_user_pages` 的三个关键性质:
/// 1. 空根 (`cr3 == 0`, 内核线程/无地址空间) → `Some(0)`, 不触碰任何内存
/// 2. 新建用户页表已含内核为进入用户态预置的低半区页 (GDT/IDT/TSS), 计数取为基线
/// 3. 低半区新增映射 N 个 4 KiB 页 → 计数恰好增加 N (不多不少)
///
/// 非阻塞语义: 该函数锁被占用时返回 `None`; 单测上下文无并发持锁者, 故期望 `Some`
/// (意外 `None` 即失败, 覆盖"非阻塞路径不误判").
#[cfg(not(feature = "host-test"))]
fn test_count_present_user_pages() -> TestResult {
    use crate::privileged::mm::count_present_user_pages;
    use crate::privileged::mm::mechanism::{
        pmm_alloc_page_phys, vmm_create_user_page_table, vmm_destroy_page_table,
        vmm_map_page_in_table,
    };

    const BASE: u64 = 0x40_0000;

    check!(
        count_present_user_pages(0) == Some(0),
        "null root must count 0"
    );

    let pml4 = vmm_create_user_page_table();
    check!(pml4 != 0, "create_user_page_table failed");

    // 基线非零: 新建用户页表已映射 GDT/IDT/TSS 等低半区页 (ring3 iretq/中断所需).
    // 计数正确性因此由"增量恰好等于新增映射数"判定, 而非绝对值.
    let Some(baseline) = count_present_user_pages(pml4) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("count_present_user_pages: VMM_LOCK 被占用 (单测上下文应可用)");
    };

    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    for i in 0..3u64 {
        let Some(phys) = pmm_alloc_page_phys() else {
            vmm_destroy_page_table(pml4);
            return TestResult::Fail("pmm_alloc_page_phys failed");
        };
        vmm_map_page_in_table(pml4, BASE + i * PAGE_SIZE, phys.as_u64(), flags.bits());
    }

    let Some(counted) = count_present_user_pages(pml4) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("count_present_user_pages: VMM_LOCK 被占用 (单测上下文应可用)");
    };
    vmm_destroy_page_table(pml4);
    check!(
        counted == baseline + 3,
        "3 newly mapped 4K pages must increase count by exactly 3"
    );

    TestResult::Pass
}

/// host-test 无 PMM 初始化 → 跳过 (依赖裸机页表分配)
#[cfg(feature = "host-test")]
fn test_destroy_page_table_batches_leaf_frames() -> TestResult {
    TestResult::Skip("E-04: host 无 PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 整表销毁必须跨多张 PT 批量注销全部用户 leaf 帧, 不遗漏、不误伤.
///
/// 同时记录 520 页拆除的序列化周期读数, 作为 TM-4 的耗时基线观测点.
#[cfg(not(feature = "host-test"))]
fn test_destroy_page_table_batches_leaf_frames() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;

    const PAGES: usize = 520;
    const BASE: u64 = 0xC0_0000;
    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let mut frames = alloc::vec::Vec::with_capacity(PAGES);
    for index in 0..PAGES {
        let Some(phys) = pmm.alloc_page() else {
            return TestResult::Fail("pmm alloc_page failed");
        };
        let va = BASE + index as u64 * PAGE_SIZE;
        vmm_map_page_in_table(pml4, va, phys.as_u64(), flags.bits());
        frames.push(phys);
    }

    let start = crate::arch!(timestamp_serialized());
    vmm_destroy_page_table(pml4);
    let cycles = crate::arch!(timestamp_serialized()).saturating_sub(start);
    crate::klog_info!(
        Kernel,
        "[tm4-perf] destroy_page_table {} pages = {} cycles",
        PAGES,
        cycles
    );
    check!(
        frames.iter().all(|phys| pmm.frame_ref_count(*phys) == 0),
        "整表销毁后所有用户 leaf 帧计数必须归零"
    );
    TestResult::Pass
}

// ============================================================
// 帧持有计数: COW 语义 (docs/plan/archive/cr3-lifetime-ownership.md §8.1)
// ============================================================

/// COW 测试公共前置: 新建用户页表 + 映射一页 (以 `COW_TEST_BYTE` 填充).
///
/// 返回 `(pml4, 帧物理地址)`; 失败返回 `Err(消息)`. 调用方负责拆除页表.
#[cfg(not(feature = "host-test"))]
pub(super) fn cow_setup_mapped_page() -> Result<(u64, PhysAddr), &'static str> {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return Err("create_user_page_table failed");
    }
    let Some(phys) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return Err("pmm alloc_page failed");
    };
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    vmm_map_page_in_table(pml4, COW_TEST_VA, phys.as_u64(), flags.bits());
    // SAFETY: phys 由 PMM 分配, to_virt 得到内核直接映射地址; 写满一页不越界
    unsafe {
        core::ptr::write_bytes(
            phys.to_virt().0 as *mut u8,
            COW_TEST_BYTE,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }
    Ok((pml4, phys))
}

/// 权限位极性判据 (#128): 返回 `(掩码, 置只读值, 恢复可写值)`.
///
/// x86_64 是**清** WRITABLE(bit1) 得只读; aarch64 是**置** AP[2](bit7) 得只读
/// (`AP_BOTH_RW`=0b01 → `AP_BOTH_RO`=0b11, 见 `vmm_aarch64::page_flags_to_descriptor`).
/// 掩码含 bits[1:0] (描述符类型) 以同时钉住"仍是 4KB 页 leaf";
/// aarch64 的 bit6 (AP[1]) 保持置位亦是 `is_user_leaf` 判据位.
#[cfg(not(feature = "host-test"))]
fn cow_pte_permission_bits() -> (u64, u64, u64) {
    #[cfg(target_arch = "x86_64")]
    {
        (0b111u64, 0b101u64, 0b111u64)
    }
    #[cfg(target_arch = "aarch64")]
    {
        (0b1100_0011u64, 0b1100_0011u64, 0b0100_0011u64)
    }
}

/// COW 测试用虚拟地址 (低半区, 页对齐; 与 `count_present_user_pages` 用例同区)
#[cfg(not(feature = "host-test"))]
const COW_TEST_VA: u64 = 0x40_0000;
/// COW 测试用父页填充字节
#[cfg(not(feature = "host-test"))]
const COW_TEST_BYTE: u8 = 0xAA;
/// COW 测试用子页改写字节
#[cfg(not(feature = "host-test"))]
const COW_TEST_BYTE_CHILD: u8 = 0xBB;

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_cow_child_write_isolated_from_parent() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// fork 后子写不污染父页 (§8.1 规则 2/3 的隔离判据).
///
/// **判别力**: 旧 `COW_REFS` 的"额外注册数"判据在单次 fork 后仍为 1 ⇒ 误判"唯一引用"
/// ⇒ 父子写同一物理页 (隔离失效). 新判据以**持有者数** (`>= 2` ⇒ 复制) 纠正之.
#[cfg(not(feature = "host-test"))]
fn test_cow_child_write_isolated_from_parent() -> TestResult {
    use crate::privileged::mm::Vmm;
    use crate::privileged::mm::cow::{clone_user_page_table_cow, cow_handle_fault};
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    let (perm_mask, perm_readonly, perm_writable) = cow_pte_permission_bits();

    let pmm = get_pmm();
    let (parent, phys) = match cow_setup_mapped_page() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    check!(
        pmm.frame_ref_count(phys) == 1,
        "首个映射不得额外 inc (§8.1 规则 1)"
    );

    // fork: 共享 leaf ⇒ 计数 1 -> 2
    let Some(child) = clone_user_page_table_cow(parent) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("clone_user_page_table_cow failed");
    };
    check!(pmm.frame_ref_count(phys) == 2, "fork 共享后持有者数应为 2");
    check!(
        vmm_get_physical_in_table(child, COW_TEST_VA) == phys.as_u64(),
        "fork 后子页表应先共享同一帧"
    );
    let (Some(child_pte), Some(parent_pte)) = (
        Vmm::get_pte_value(child, VirtAddr(COW_TEST_VA)),
        Vmm::get_pte_value(parent, VirtAddr(COW_TEST_VA)),
    ) else {
        vmm_destroy_page_table(child);
        vmm_destroy_page_table(parent);
        return TestResult::Fail("fork 后读不到父子两侧 leaf 描述符");
    };
    check!(
        child_pte & perm_mask == perm_readonly && parent_pte & perm_mask == perm_readonly,
        "fork 必须把父子两侧 leaf 同时置为 EL0 只读 (权限位极性见上)"
    );

    // 子进程写入 ⇒ COW fault (计数 >= 2 ⇒ 必须复制)
    let Some(new_phys) = cow_handle_fault(child, COW_TEST_VA) else {
        vmm_destroy_page_table(child);
        vmm_destroy_page_table(parent);
        return TestResult::Fail("cow_handle_fault 未返回新帧");
    };
    check!(
        new_phys != phys.as_u64(),
        "计数 >= 2 时必须复制 (否则父子写同一页)"
    );
    check!(
        pmm.frame_ref_count(phys) == 1,
        "复制后旧帧应递减为 1 (父仍持有)"
    );
    check!(
        vmm_get_physical_in_table(child, COW_TEST_VA) == new_phys,
        "子页表应改指新帧"
    );
    // 恢复路径必须把新 leaf 写回"EL0 可写", 否则重试的那条写指令会无限再触发缺页.
    check!(
        Vmm::get_pte_value(child, VirtAddr(COW_TEST_VA))
            .is_some_and(|pte| pte & perm_mask == perm_writable),
        "COW 复制后子 leaf 必须恢复 EL0 可写"
    );

    // SAFETY: 两帧均由 PMM 分配, 内核直接映射可读同一字节偏移
    let parent_after = unsafe { *(phys.to_virt().0 as *const u8) };
    // SAFETY: `new_phys` 是 COW 复制出的新帧, 由 PMM 分配且上方已断言子页表改指它;
    // `to_virt()` 给出内核直接映射地址, 本处只读首字节按值取 u8, 不构造引用、不写。
    let child_copied = unsafe { *(PhysAddr(new_phys).to_virt().0 as *const u8) };
    check!(parent_after == COW_TEST_BYTE, "父页内容不得被子的复制扰动");
    check!(child_copied == COW_TEST_BYTE, "复制帧应含旧页内容");

    // SAFETY: 新帧由 PMM 分配, 写满一页不越界
    unsafe {
        core::ptr::write_bytes(
            PhysAddr(new_phys).to_virt().0 as *mut u8,
            COW_TEST_BYTE_CHILD,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }
    // SAFETY: 父帧由 PMM 分配, 内核直接映射可读
    let parent_final = unsafe { *(phys.to_virt().0 as *const u8) };
    check!(parent_final == COW_TEST_BYTE, "子写新帧不得污染父页");

    // 拆除: 子先注销新帧与旧帧各一次, 父再注销旧帧 ⇒ 归零恰好一次
    vmm_destroy_page_table(child);
    check!(
        pmm.frame_ref_count(phys) == 1,
        "仅销毁子不得释放父仍在用的帧"
    );
    vmm_destroy_page_table(parent);
    check!(
        pmm.frame_ref_count(phys) == 0,
        "最后一个持有者拆除后计数归零"
    );
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_cow_shared_mapping_skips_cow() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// `MAP_SHARED` 区间: fork 只增帧计数, 不清写、不打 COW; 父子写同一物理页.
///
/// **判别力**: 若克隆仍走通用 COW 路径, 子侧 leaf 会变只读, 本用例的
/// "子 leaf 可写"变红; 若只跳过清写但漏 `frame_inc`, 子退出会把父仍在用的
/// 帧计数减到 0, 末段变红.
#[cfg(not(feature = "host-test"))]
fn test_cow_shared_mapping_skips_cow() -> TestResult {
    use crate::privileged::mm::Vmm;
    use crate::privileged::mm::cow::clone_user_page_table_cow_with_shared;
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    let pmm = get_pmm();
    let (parent, phys) = match cow_setup_mapped_page() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    let ranges = [crate::privileged::mm::SharedFileRange {
        start: COW_TEST_VA,
        end: COW_TEST_VA + PAGE_SIZE,
        inode_id: 0,
        file_offset: 0,
        writable: false,
        shared: true,
    }];
    let Some(child) = clone_user_page_table_cow_with_shared(parent, &ranges) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("clone_user_page_table_cow_with_shared failed");
    };

    check!(
        pmm.frame_ref_count(phys) == 2,
        "共享映射 fork 后持有者数应为 2"
    );
    let (perm_mask, _, perm_writable) = cow_pte_permission_bits();
    let child_pte = Vmm::get_pte_value(child, VirtAddr(COW_TEST_VA));
    let parent_pte = Vmm::get_pte_value(parent, VirtAddr(COW_TEST_VA));
    check!(
        child_pte.is_some_and(|pte| pte & perm_mask == perm_writable),
        "共享页子 leaf 不得被清写 (清写会把共享写变成 COW 复制)"
    );
    check!(
        parent_pte.is_some_and(|pte| pte & perm_mask == perm_writable),
        "共享页父 leaf 不得被清写"
    );
    check!(
        vmm_get_physical_in_table(child, COW_TEST_VA) == phys.as_u64(),
        "共享映射 fork 后必须仍指向同一物理帧"
    );

    // 通过子页表解析出的同一物理帧写入, 父侧应立即可见 (共享, 非复制).
    let child_phys = vmm_get_physical_in_table(child, COW_TEST_VA);
    // SAFETY: child_phys 是 PMM 分配的有效帧, 经 HHDM 可直接写首字节.
    unsafe {
        *(PhysAddr(child_phys).to_virt().0 as *mut u8) = COW_TEST_BYTE_CHILD;
    }
    // SAFETY: 同上, 父侧映射同一帧, 只读首字节.
    let parent_seen = unsafe { *(phys.to_virt().0 as *const u8) };
    check!(parent_seen == COW_TEST_BYTE_CHILD, "共享页写入必须对父可见");

    vmm_destroy_page_table(child);
    check!(pmm.frame_ref_count(phys) == 1, "子退出只注销自己那份持有");
    // SAFETY: 父仍持有该帧, 内容不得被拆子扰动.
    let parent_after = unsafe { *(phys.to_virt().0 as *const u8) };
    check!(
        parent_after == COW_TEST_BYTE_CHILD,
        "子退出不得释放/改写父仍在用的共享帧"
    );

    vmm_destroy_page_table(parent);
    check!(
        pmm.frame_ref_count(phys) == 0,
        "最后一个持有者拆除后计数归零"
    );
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_cow_shared_file_mapping_retains_pcache() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// `MAP_SHARED` 文件页: fork 必须同时补登 pcache 映射持有, 子退出不得注销父的缓存条目.
///
/// **判别力**: 只做 `frame_inc` 不增 `pcache.ref_count` 时, 子 unmap 的
/// `pcache_release_for_va` 会把父仍在用的条目减到 0 并移除; 本用例的子先退出段变红.
#[cfg(not(feature = "host-test"))]
fn test_cow_shared_file_mapping_retains_pcache() -> TestResult {
    use crate::privileged::mm::SharedFileRange;
    use crate::privileged::mm::Vmm;
    use crate::privileged::mm::cow::clone_user_page_table_cow_with_shared;
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pcache::{
        pcache_acquire_for_va, pcache_ref_count, pcache_release_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pmm = get_pmm();
    let parent = vmm_create_user_page_table();
    if parent == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let inode = 0x5A17_0001;
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let Some((cache_phys, _)) = pcache_acquire_for_va(parent, COW_TEST_VA, inode, 0) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("pcache_acquire_for_va failed");
    };
    vmm_map_page_in_table(parent, COW_TEST_VA, cache_phys, flags.bits());
    check!(pcache_ref_count(inode, 0) == Some(1), "父映射应登记 1 份");
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 2,
        "父映射后帧计数应为 ref_count + 1"
    );

    let ranges = [SharedFileRange {
        start: COW_TEST_VA,
        end: COW_TEST_VA + PAGE_SIZE,
        inode_id: inode,
        file_offset: 0,
        writable: true,
        shared: true,
    }];
    let Some(child) = clone_user_page_table_cow_with_shared(parent, &ranges) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("clone_user_page_table_cow_with_shared failed");
    };
    check!(
        pcache_ref_count(inode, 0) == Some(2),
        "fork 共享文件页必须补登一份 pcache 映射持有"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 3,
        "fork 后帧计数应为 ref_count + 1"
    );
    let (perm_mask, _, perm_writable) = cow_pte_permission_bits();
    check!(
        Vmm::get_pte_value(child, VirtAddr(COW_TEST_VA))
            .is_some_and(|pte| pte & perm_mask == perm_writable),
        "共享文件页子 leaf 必须保持可写"
    );

    // 子先退出: 先注销 pcache 持有, 再拆 leaf/页表.
    check!(
        pcache_release_for_va(child, COW_TEST_VA, inode, 0) == Some(cache_phys),
        "子注销应命中同一缓存帧"
    );
    check!(
        pcache_ref_count(inode, 0) == Some(1),
        "子退出后父仍持有, 条目不得消失"
    );
    let vmm = crate::privileged::mm::get_vmm();
    vmm.unmap_page_in_table(child, VirtAddr(COW_TEST_VA));
    vmm_destroy_page_table(child);
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 2,
        "子退出只注销自己那份帧持有"
    );

    // 父退出: 末个持有者释放条目与缓存帧.
    check!(
        pcache_release_for_va(parent, COW_TEST_VA, inode, 0) == Some(cache_phys),
        "父注销应命中缓存帧"
    );
    check!(
        pcache_ref_count(inode, 0).is_none(),
        "末个映射注销后条目应释放"
    );
    vmm.unmap_page_in_table(parent, VirtAddr(COW_TEST_VA));
    vmm_destroy_page_table(parent);
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 0,
        "缓存帧应归还"
    );
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_cow_private_file_mapping_keeps_pcache_on_cow() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// `MAP_PRIVATE` 文件页: fork 同样补登 pcache 持有; 子 COW 时恰好注销子那份.
///
/// **判别力**: fork 只对共享页补登、私有页漏登时, 子 COW 的 `pcache_put`
/// 会把父仍在用的条目减到 0; 本用例 COW 后 `ref_count == 1` 变红.
#[cfg(not(feature = "host-test"))]
fn test_cow_private_file_mapping_keeps_pcache_on_cow() -> TestResult {
    use crate::privileged::mm::SharedFileRange;
    use crate::privileged::mm::Vmm;
    use crate::privileged::mm::cow::{clone_user_page_table_cow_with_shared, cow_handle_fault};
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pcache::{
        pcache_acquire_for_va, pcache_put, pcache_ref_count, pcache_release_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pmm = get_pmm();
    let parent = vmm_create_user_page_table();
    if parent == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let inode = 0x5A17_0002;
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let Some((cache_phys, _)) = pcache_acquire_for_va(parent, COW_TEST_VA, inode, 0) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("pcache_acquire_for_va failed");
    };
    vmm_map_page_in_table(parent, COW_TEST_VA, cache_phys, flags.bits());

    let ranges = [SharedFileRange {
        start: COW_TEST_VA,
        end: COW_TEST_VA + PAGE_SIZE,
        inode_id: inode,
        file_offset: 0,
        writable: true,
        shared: false,
    }];
    let Some(child) = clone_user_page_table_cow_with_shared(parent, &ranges) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("clone_user_page_table_cow_with_shared failed");
    };
    check!(
        pcache_ref_count(inode, 0) == Some(2),
        "fork 私有文件页也必须补登 pcache 持有"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 3,
        "fork 后帧计数应为 ref_count + 1"
    );
    let (perm_mask, perm_readonly, perm_writable) = cow_pte_permission_bits();
    check!(
        Vmm::get_pte_value(child, VirtAddr(COW_TEST_VA))
            .is_some_and(|pte| pte & perm_mask == perm_readonly),
        "私有文件页 fork 后子 leaf 必须只读"
    );

    let Some(new_phys) = cow_handle_fault(child, COW_TEST_VA) else {
        vmm_destroy_page_table(child);
        vmm_destroy_page_table(parent);
        return TestResult::Fail("cow_handle_fault 未返回新帧");
    };
    // 文件缺页 COW 在复制前注销本 VA 对缓存帧的持有 (`handle_file_fault` 的
    // `pcache_put`); 本用例直接调用通用 COW, 故在此补同一步.
    pcache_put(inode, 0);
    check!(
        pcache_ref_count(inode, 0) == Some(1),
        "子 COW 只注销子那份 pcache 持有, 父那份必须保留"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 2,
        "子 COW 后旧缓存帧应只剩条目 + 父映射"
    );
    check!(
        Vmm::get_pte_value(child, VirtAddr(COW_TEST_VA))
            .is_some_and(|pte| pte & perm_mask == perm_writable),
        "COW 后子 leaf 必须恢复可写"
    );

    let vmm = crate::privileged::mm::get_vmm();
    vmm.unmap_page_in_table(child, VirtAddr(COW_TEST_VA));
    vmm_destroy_page_table(child);
    check!(
        pmm.frame_ref_count(PhysAddr(new_phys)) == 0,
        "子新帧应随子页表销毁归还"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 2,
        "子退出不得动父仍在用的缓存帧"
    );

    check!(
        pcache_release_for_va(parent, COW_TEST_VA, inode, 0) == Some(cache_phys),
        "父注销应命中缓存帧"
    );
    check!(
        pcache_ref_count(inode, 0).is_none(),
        "末个映射注销后条目应释放"
    );
    vmm.unmap_page_in_table(parent, VirtAddr(COW_TEST_VA));
    vmm_destroy_page_table(parent);
    check!(
        pmm.frame_ref_count(PhysAddr(cache_phys)) == 0,
        "缓存帧应归还"
    );
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_cow_shared_frame_survives_owner_exit() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// "共享者仍在运行时所有者退出": 共享帧不得被归还 (§8.1 规则 3).
#[cfg(not(feature = "host-test"))]
fn test_cow_shared_frame_survives_owner_exit() -> TestResult {
    use crate::privileged::mm::cow::clone_user_page_table_cow;
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    let pmm = get_pmm();
    let (parent, phys) = match cow_setup_mapped_page() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    let Some(child) = clone_user_page_table_cow(parent) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("clone_user_page_table_cow failed");
    };
    check!(pmm.frame_ref_count(phys) == 2, "fork 共享后持有者数应为 2");

    // 所有者 (父) 退出, 共享者 (子) 仍在运行
    vmm_destroy_page_table(parent);
    check!(
        pmm.frame_ref_count(phys) == 1,
        "所有者退出不得释放仍被共享的帧"
    );
    check!(
        vmm_get_physical_in_table(child, COW_TEST_VA) == phys.as_u64(),
        "共享者页表仍应指向该帧"
    );
    // SAFETY: 帧由 PMM 分配, 内核直接映射可读
    let content = unsafe { *(phys.to_virt().0 as *const u8) };
    check!(content == COW_TEST_BYTE, "共享帧内容在所有者退出后应保持");

    // 帧不得被归还 PMM: 连续分配不得再取到该帧
    let mut reissued = false;
    for _ in 0..64 {
        if let Some(p) = pmm.alloc_page() {
            if p.0 == phys.0 {
                reissued = true;
            }
            pmm.free_page(p);
        }
    }
    check!(!reissued, "仍被共享的帧不得被重新分配");

    // 共享者退出 (最后持有者) ⇒ 归零
    vmm_destroy_page_table(child);
    check!(
        pmm.frame_ref_count(phys) == 0,
        "最后一个持有者退出后计数归零"
    );
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_cow_unique_mapping_fault_reuses_frame() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 唯一引用 ⇒ 就地恢复可写 (§8.1 `should_reuse` 判据的 `<= 1` 分支).
#[cfg(not(feature = "host-test"))]
fn test_cow_unique_mapping_fault_reuses_frame() -> TestResult {
    use crate::privileged::mm::cow::cow_handle_fault;
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    use crate::privileged::mm::mechanism::vmm_map_page_in_table;

    let pmm = get_pmm();
    let (pml4, phys) = match cow_setup_mapped_page() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };

    // 造出 fork 后的真实形态: PTE 只读 + 帧带 COW 待破标. 只有这种形态才会走
    // "就地复用 + 延迟清标" 支路; 若 PTE 仍可写, `frame_cow_defer_clear` 看不到标记.
    let ro = PageFlags::PRESENT | PageFlags::USER;
    vmm_map_page_in_table(pml4, COW_TEST_VA, phys.as_u64(), ro.bits());
    check!(pmm.frame_cow_mark(phys), "COW 待破标记登记失败");

    // 唯一映射 (计数 1): 判据判为"本映射即唯一引用" ⇒ 就地恢复可写, 不复制
    let reused = cow_handle_fault(pml4, COW_TEST_VA);
    check!(
        reused == Some(phys.as_u64()),
        "唯一引用必须就地恢复可写 (不得复制)"
    );
    check!(pmm.frame_ref_count(phys) == 1, "就地恢复不得改变持有者数");
    check!(
        vmm_get_physical_in_table(pml4, COW_TEST_VA) == phys.as_u64(),
        "就地恢复后映射仍指向同一帧"
    );
    check!(
        pmm.frame_cow_test(phys),
        "就地复用后标记必须保留到远程 TLB 代追平, 不得立即清"
    );
    // 目标核未追平该代时必须保持 armed, 不能提前清标.
    // 用逻辑 CPU1 + 远超当前代的代际构造"目标明确未追平" (若 CPU1 离线,
    // min_for_mask fail-closed 返回 0 同样不满足; 若在线, 代际远未达到).
    let now = crate::privileged::smp::tlb_gen_now();
    check!(
        pmm.retarget_cow_pending_for_test(phys, now.saturating_add(1_000_000), 1),
        "COW 延迟清标环内应存在该帧条目"
    );
    pmm.frame_cow_drain_pending();
    check!(
        pmm.frame_cow_test(phys),
        "目标核未追平该代时不得清除延迟标记"
    );
    check!(
        pmm.retarget_cow_pending_for_test(phys, 0, u32::MAX),
        "应能把目标集合改为空集合以模拟已追平"
    );
    pmm.frame_cow_drain_pending();
    check!(
        !pmm.frame_cow_test(phys),
        "空目标集合/已追平后必须清除延迟标记"
    );
    // 立即清标接口 (帧归还/再分配侧) 必须是幂等且可观测的.
    pmm.frame_cow_clear(phys);
    check!(
        !pmm.frame_cow_test(phys),
        "frame_cow_clear 必须立即清除标记"
    );

    // 仍计入一次拆除
    vmm_destroy_page_table(pml4);
    check!(pmm.frame_ref_count(phys) == 0, "拆除后计数归零");
    TestResult::Pass
}

// ============================================================
// 拆除 / 改权限的目标页表正确性 (docs/plan/archive/munmap-protect-pml4.md)
// ============================================================

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_remove_range_targets_user_table() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// `remove_range` 必须作用在**进程用户页表**上: 拆除 PTE 并注销该映射的帧引用.
///
/// **判别力**:
/// - 负向控制 `cr3 == 0`: 显式变体 fail-closed ⇒ 用户 PTE 悬留、帧计数不变
///   (与修复前"拆除落在内核表上"的失效形态同构: 用户 PTE 悬留 + 帧不归还);
/// - 正向: 传入正确 cr3 ⇒ PTE 消失 且 帧持有者归零 (§8.1 规则 3).
#[cfg(not(feature = "host-test"))]
fn test_remove_range_targets_user_table() -> TestResult {
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};

    let pmm = get_pmm();
    let (pml4, phys) = match cow_setup_mapped_page() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let va = crate::privileged::glue::usize_from_u64(COW_TEST_VA);
    // 负向与正向各用独立的 MmStruct: `remove_range` 无条件删除 VMA 描述符,
    // 复用同一实例会让正向找不到 VMA 而失去判别力.
    let mm_neg = MmStruct::new();
    if let Err(e) = mm_neg.insert_vma(Vma::new(
        va,
        va + crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        flags,
        VmaType::Anonymous,
    )) {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail(e);
    }

    // 负向控制: cr3 == 0 ⇒ 显式变体不做任何事 (不退化到内核表)
    mm_neg.remove_range(
        va,
        va + crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        0,
    );
    check!(
        vmm_get_physical_in_table(pml4, COW_TEST_VA) == phys.as_u64(),
        "cr3 == 0 不得拆除用户 PTE (fail-closed)"
    );
    check!(pmm.frame_ref_count(phys) == 1, "cr3 == 0 不得注销帧引用");

    // 正向: 正确 cr3 ⇒ 用户 PTE 拆除 + 帧归零
    let mm_pos = MmStruct::new();
    if let Err(e) = mm_pos.insert_vma(Vma::new(
        va,
        va + crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        flags,
        VmaType::Anonymous,
    )) {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail(e);
    }
    mm_pos.remove_range(
        va,
        va + crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        pml4,
    );
    check!(
        vmm_get_physical_in_table(pml4, COW_TEST_VA) == 0,
        "用户 PTE 必须被拆除"
    );
    check!(pmm.frame_ref_count(phys) == 0, "拆除后帧持有者应归零");

    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_mprotect_targets_user_table() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// `mprotect` 必须**就地**改写进程用户页表的权限位.
///
/// **判别力**:
/// - 权限位确实被改写 (PTE 值变化), x86_64 上 Writable 位清零;
/// - 物理帧与帧持有者不变 —— 修复前 `VmSpace::protect` 的 unmap→remap 形态在
///   unmap 侧 `frame_dec` (唯一持有者归零 ⇒ 延迟释放) 后把待释放帧挂回 = UAF;
/// - 逆向改回可精确还原原 PTE (往返一致性).
#[cfg(not(feature = "host-test"))]
fn test_mprotect_targets_user_table() -> TestResult {
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};

    let pmm = get_pmm();
    let (pml4, phys) = match cow_setup_mapped_page() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    let va = COW_TEST_VA;
    let Some(pte_before) = crate::privileged::mm::Vmm::get_pte_value(pml4, VirtAddr(va)) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("get_pte_value 应读到已映射 PTE");
    };

    let mm = MmStruct::new();
    let rw = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    if let Err(e) = mm.insert_vma(Vma::new(
        crate::privileged::glue::usize_from_u64(va),
        crate::privileged::glue::usize_from_u64(va)
            + crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        rw,
        VmaType::Anonymous,
    )) {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail(e);
    }

    // 改为只读
    let ro = PageFlags::PRESENT | PageFlags::USER;
    if mm
        .mprotect(
            crate::privileged::glue::usize_from_u64(va),
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            ro,
            pml4,
        )
        .is_err()
    {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("mprotect 至只读失败");
    }
    let Some(pte_ro) = crate::privileged::mm::Vmm::get_pte_value(pml4, VirtAddr(va)) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("改权限后 PTE 不得消失 (禁止 unmap→remap 形态)");
    };
    check!(pte_ro != pte_before, "权限位应被改写");
    check!(pte_ro & 0b1 != 0, "改权限后仍应 present");
    #[cfg(target_arch = "x86_64")]
    check!(pte_ro & 0b10 == 0, "x86_64: Writable 位应被清除");
    check!(
        vmm_get_physical_in_table(pml4, va) == phys.as_u64(),
        "改权限不得更换物理帧"
    );
    check!(
        pmm.frame_ref_count(phys) == 1,
        "改权限不得触碰帧持有计数 (唯一持有者不得归零)"
    );

    // 改回可写 ⇒ 精确还原
    if mm
        .mprotect(
            crate::privileged::glue::usize_from_u64(va),
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
            rw,
            pml4,
        )
        .is_err()
    {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("mprotect 改回可写失败");
    }
    check!(
        crate::privileged::mm::Vmm::get_pte_value(pml4, VirtAddr(va)) == Some(pte_before),
        "往返改权限应精确还原 PTE"
    );
    check!(pmm.frame_ref_count(phys) == 1, "往返后持有者仍为 1");

    vmm_destroy_page_table(pml4);
    check!(pmm.frame_ref_count(phys) == 0, "拆除后计数归零");
    TestResult::Pass
}

// ============================================================
// 范围拆除 / 范围改权限: 跨 2 MiB 页表边界单批处理
// ============================================================

/// 跨 2 MiB 边界的 8 页范围测试基址 (`0x5f_f000..0x60_7000`).
#[cfg(not(feature = "host-test"))]
const RANGE_TEST_BASE: u64 = 0x5f_f000;
/// 范围测试页数: 前 1 页在 `0x60_0000` 前, 后 7 页跨入下一张 L3/PT 表.
#[cfg(not(feature = "host-test"))]
const RANGE_TEST_PAGES: usize = 8;

/// 建立跨 2 MiB 边界的用户映射与对应 VMA; 失败时清理已建映射.
#[cfg(not(feature = "host-test"))]
fn setup_range_test_mapping() -> Result<
    (
        u64,
        [u64; RANGE_TEST_PAGES],
        crate::privileged::mm::vma::MmStruct,
    ),
    &'static str,
> {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};

    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return Err("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let start = crate::privileged::glue::usize_from_u64(RANGE_TEST_BASE);
    let end = crate::privileged::glue::usize_from_u64(
        RANGE_TEST_BASE + (RANGE_TEST_PAGES as u64) * PAGE_SIZE,
    );
    let mm = MmStruct::new();
    if let Err(e) = mm.insert_vma(Vma::new(start, end, flags, VmaType::Anonymous)) {
        vmm_destroy_page_table(pml4);
        return Err(e);
    }

    let mut frames = [0u64; RANGE_TEST_PAGES];
    let pmm = get_pmm();
    for (i, slot) in frames.iter_mut().enumerate() {
        let Some(frame) = pmm.alloc_page() else {
            // VMA 覆盖尚未映射的尾页也可安全整段拆除 (范围接口对空洞幂等).
            mm.remove_range(start, end, pml4);
            vmm_destroy_page_table(pml4);
            return Err("pmm alloc_page failed");
        };
        *slot = frame.as_u64();
        vmm_map_page_in_table(
            pml4,
            RANGE_TEST_BASE + (i as u64) * PAGE_SIZE,
            frame.as_u64(),
            flags.bits(),
        );
    }
    Ok((pml4, frames, mm))
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_range_unmap_spans_2mb_boundary() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 整段 `remove_range` 跨 2 MiB 边界时全部页表项被拆、帧引用归零.
///
/// **判别力**: 范围批量拆表按 2 MiB 分片; 若分片边界漏页/重复拆或延迟释放
/// 在 TLB 失效前写帧链节点, 8 页中跨界的页会出现 PTE 残留或帧计数错误.
#[cfg(not(feature = "host-test"))]
fn test_range_unmap_spans_2mb_boundary() -> TestResult {
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    let (pml4, frames, mm) = match setup_range_test_mapping() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    let start = crate::privileged::glue::usize_from_u64(RANGE_TEST_BASE);
    let end = crate::privileged::glue::usize_from_u64(
        RANGE_TEST_BASE + (RANGE_TEST_PAGES as u64) * PAGE_SIZE,
    );
    mm.remove_range(start, end, pml4);

    let mut all_unmapped = true;
    let mut all_released = true;
    let pmm = get_pmm();
    for (i, frame) in frames.iter().enumerate() {
        let va = RANGE_TEST_BASE + (i as u64) * PAGE_SIZE;
        if vmm_get_physical_in_table(pml4, va) != 0 {
            all_unmapped = false;
        }
        if pmm.frame_ref_count(PhysAddr(*frame)) != 0 {
            all_released = false;
        }
    }
    vmm_destroy_page_table(pml4);
    check!(all_unmapped, "跨 2 MiB 边界的 8 页 PTE 必须全部拆除");
    check!(all_released, "范围拆除必须注销全部 8 页帧引用");
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_range_protect_spans_2mb_boundary() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 整段 `mprotect` 跨 2 MiB 边界时全部页权限被改写且物理帧/计数不变.
#[cfg(not(feature = "host-test"))]
fn test_range_protect_spans_2mb_boundary() -> TestResult {
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    let (pml4, frames, mm) = match setup_range_test_mapping() {
        Ok(v) => v,
        Err(msg) => return TestResult::Fail(msg),
    };
    let start = crate::privileged::glue::usize_from_u64(RANGE_TEST_BASE);
    let len = crate::privileged::glue::usize_from_u64((RANGE_TEST_PAGES as u64) * PAGE_SIZE);
    let end = start + len;
    let rw = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let ro = PageFlags::PRESENT | PageFlags::USER;

    let mut before = [0u64; RANGE_TEST_PAGES];
    let mut has_pte = true;
    for (i, slot) in before.iter_mut().enumerate() {
        if let Some(pte) = crate::privileged::mm::Vmm::get_pte_value(
            pml4,
            VirtAddr(RANGE_TEST_BASE + (i as u64) * PAGE_SIZE),
        ) {
            *slot = pte;
        } else {
            has_pte = false;
        }
    }
    if !has_pte {
        mm.remove_range(start, end, pml4);
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("初始映射应全部存在 PTE");
    }

    if mm.mprotect(start, len, ro, pml4).is_err() {
        mm.remove_range(start, end, pml4);
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("范围 mprotect 至只读失败");
    }
    let pmm = get_pmm();
    let mut all_ro = true;
    let mut phys_same = true;
    let mut refs_ok = true;
    for (i, old_pte) in before.iter().enumerate() {
        let va = RANGE_TEST_BASE + (i as u64) * PAGE_SIZE;
        let Some(pte) = crate::privileged::mm::Vmm::get_pte_value(pml4, VirtAddr(va)) else {
            all_ro = false;
            continue;
        };
        if pte == *old_pte || pte & 0b1 == 0 {
            all_ro = false;
        }
        if vmm_get_physical_in_table(pml4, va) != frames[i] {
            phys_same = false;
        }
        if pmm.frame_ref_count(PhysAddr(frames[i])) != 1 {
            refs_ok = false;
        }
    }

    let restored = mm.mprotect(start, len, rw, pml4).is_ok();
    let mut roundtrip_ok = restored;
    if restored {
        for (i, old_pte) in before.iter().enumerate() {
            let va = RANGE_TEST_BASE + (i as u64) * PAGE_SIZE;
            if crate::privileged::mm::Vmm::get_pte_value(pml4, VirtAddr(va)) != Some(*old_pte) {
                roundtrip_ok = false;
            }
        }
    }
    mm.remove_range(start, end, pml4);
    vmm_destroy_page_table(pml4);
    check!(all_ro, "跨 2 MiB 边界 8 页权限必须全部改为只读");
    check!(phys_same, "改权限不得更换任何一页物理帧");
    check!(refs_ok, "改权限不得触碰帧持有计数");
    check!(roundtrip_ok, "范围 mprotect 往返应精确还原全部 PTE");
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表分配)
#[cfg(feature = "host-test")]
fn test_fork_mm_independent_descriptor() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// TM-5/MM-02: fork 后父子 VMA 描述符独立, 父/子 munmap/mprotect 互不影响,
/// 共享映射仍指向同一物理帧, 私有 COW 仍隔离, 退出后帧计数归零.
#[cfg(not(feature = "host-test"))]
struct ForkMmFixture {
    pml4: u64,
    child_cr3: u64,
    a_phys: PhysAddr,
    b_phys: PhysAddr,
    parent: crate::privileged::mm::vma::MmStruct,
    child: crate::privileged::mm::vma::MmStruct,
    page: usize,
    va_a: usize,
    va_b: usize,
}

/// 构造 fork 独立描述符夹具: 父侧一个私有匿名 VMA + 一个 `AnonShared` VMA,
/// COW clone 出子页表后由 `dup_for_fork` 复制子 VMA 描述符.
#[cfg(not(feature = "host-test"))]
fn setup_fork_mm_fixture() -> Result<ForkMmFixture, &'static str> {
    use crate::privileged::mm::cow::clone_user_page_table_cow_with_ranges;
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};
    use crate::privileged::mm::{AnonShared, SharedAnonRange};

    const VA_A: u64 = 0x70_0000;
    const VA_B: u64 = 0x72_0000;
    let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
    let va_a = crate::privileged::glue::usize_from_u64(VA_A);
    let va_b = crate::privileged::glue::usize_from_u64(VA_B);
    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return Err("create_user_page_table failed");
    }
    let pmm = get_pmm();
    let Some(a_phys) = pmm.alloc_page() else {
        vmm_destroy_page_table(pml4);
        return Err("alloc a frame failed");
    };
    let Some(b_phys) = pmm.alloc_page() else {
        pmm.free_page(a_phys);
        vmm_destroy_page_table(pml4);
        return Err("alloc b frame failed");
    };
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let parent = MmStruct::new();
    if parent
        .insert_vma(Vma::new(va_a, va_a + page, flags, VmaType::Anonymous))
        .is_err()
        || parent
            .insert_vma(Vma::anon_shared(
                va_b,
                va_b + page,
                flags,
                alloc::sync::Arc::new(AnonShared::new(page)),
            ))
            .is_err()
    {
        pmm.free_page(a_phys);
        pmm.free_page(b_phys);
        vmm_destroy_page_table(pml4);
        return Err("insert parent VMA failed");
    }
    vmm_map_page_in_table(pml4, VA_A, a_phys.as_u64(), flags.bits());
    vmm_map_page_in_table(pml4, VA_B, b_phys.as_u64(), flags.bits());
    let ranges = [SharedAnonRange {
        start: VA_B,
        end: VA_B + PAGE_SIZE,
    }];
    let Some(child_cr3) = clone_user_page_table_cow_with_ranges(pml4, &[], &ranges) else {
        vmm_destroy_page_table(pml4);
        return Err("COW clone failed");
    };
    let child = parent.dup_for_fork();
    Ok(ForkMmFixture {
        pml4,
        child_cr3,
        a_phys,
        b_phys,
        parent,
        child,
        page,
        va_a,
        va_b,
    })
}

#[cfg(not(feature = "host-test"))]
fn test_fork_mm_independent_descriptor() -> TestResult {
    use crate::privileged::mm::Vmm;
    use crate::privileged::mm::mechanism::{vmm_destroy_page_table, vmm_get_physical_in_table};
    use crate::privileged::mm::pmm::get_pmm;

    let Ok(ForkMmFixture {
        pml4,
        child_cr3,
        a_phys,
        b_phys,
        parent,
        child,
        page,
        va_a,
        va_b,
    }) = setup_fork_mm_fixture()
    else {
        return TestResult::Fail("fork mm fixture setup failed");
    };
    let pmm = get_pmm();

    let parent_arc = {
        let vmas = parent.vmas.lock();
        vmas.iter()
            .find(|v| v.start == va_b)
            .and_then(|v| v.anon_shared.clone())
    };
    let child_arc = {
        let vmas = child.vmas.lock();
        vmas.iter()
            .find(|v| v.start == va_b)
            .and_then(|v| v.anon_shared.clone())
    };
    let arcs_shared = parent_arc
        .as_ref()
        .zip(child_arc.as_ref())
        .is_some_and(|(a, b)| alloc::sync::Arc::ptr_eq(a, b));

    // 子侧 munmap 私有页: 只拆子 VMA 与子 PTE, 父侧描述符/映射/帧引用不受影响.
    child.remove_range(va_a, va_a + page, child_cr3);
    let child_a_gone = child.find_vma(va_a).is_none();
    let parent_a_kept = parent.find_vma(va_a).is_some();
    let child_pte_a_zero = vmm_get_physical_in_table(child_cr3, va_a as u64) == 0;
    let parent_pte_a_kept = vmm_get_physical_in_table(pml4, va_a as u64) == a_phys.as_u64();
    let a_refs_after_child_unmap = pmm.frame_ref_count(a_phys);

    // 子侧 mprotect 共享页只读: 只改子 VMA 与子 PTE, 父侧仍可写, 物理帧共享不变.
    let parent_pte_b_before = Vmm::get_pte_value(pml4, VirtAddr(va_b as u64));
    let child_pte_b_before = Vmm::get_pte_value(child_cr3, VirtAddr(va_b as u64));
    let ro = PageFlags::PRESENT | PageFlags::USER;
    let child_protect_ok = child.mprotect(va_b, page, ro, child_cr3).is_ok();
    let child_vma_ro = child.find_vma(va_b).is_some_and(|v| {
        v.flags.contains(PageFlags::PRESENT | PageFlags::USER)
            && !v.flags.contains(PageFlags::WRITABLE)
    });
    let parent_vma_rw = parent
        .find_vma(va_b)
        .is_some_and(|v| v.flags.contains(PageFlags::WRITABLE));
    let child_pte_b_changed =
        Vmm::get_pte_value(child_cr3, VirtAddr(va_b as u64)) != child_pte_b_before;
    let shared_parent_pte_unchanged =
        Vmm::get_pte_value(pml4, VirtAddr(va_b as u64)) == parent_pte_b_before;
    let shared_maps_same = vmm_get_physical_in_table(child_cr3, va_b as u64) == b_phys.as_u64()
        && vmm_get_physical_in_table(pml4, va_b as u64) == b_phys.as_u64();
    let b_refs_before_exit = pmm.frame_ref_count(b_phys);

    // 进程退出/页表销毁: 子根归 1 (父仍持 leaf), 父根归 0; 私有帧同样先 1 后 0.
    vmm_destroy_page_table(child_cr3);
    let a_refs_after_child_exit = pmm.frame_ref_count(a_phys);
    let b_refs_after_child_exit = pmm.frame_ref_count(b_phys);
    vmm_destroy_page_table(pml4);
    let a_refs_zero = pmm.frame_ref_count(a_phys) == 0;
    let b_refs_zero = pmm.frame_ref_count(b_phys) == 0;
    drop(child);
    drop(parent);

    check!(arcs_shared, "共享 VMA 的 AnonShared 应只加 Arc 引用");
    check!(child_a_gone && parent_a_kept, "子侧 munmap 只能删除子 VMA");
    check!(
        child_pte_a_zero && parent_pte_a_kept && a_refs_after_child_unmap == 1,
        "子侧 munmap 只拆子 PTE, 父侧映射与帧保留"
    );
    check!(
        child_protect_ok && child_vma_ro && parent_vma_rw,
        "子侧 mprotect 不得改动父 VMA 权限"
    );
    check!(
        child_pte_b_changed && shared_parent_pte_unchanged,
        "子侧 mprotect 只改子页表权限"
    );
    check!(
        shared_maps_same && b_refs_before_exit == 2,
        "共享映射在父子页表中应指向同一物理帧 (各持一份 leaf 引用)"
    );
    check!(
        a_refs_after_child_exit == 1 && b_refs_after_child_exit == 1 && a_refs_zero && b_refs_zero,
        "子退出后父仍持有帧, 父退出后帧计数归零"
    );
    TestResult::Pass
}

/// 非 aarch64 / host-test: ASID 注册表只存在于 aarch64 裸机页表路径.
#[cfg(any(not(target_arch = "aarch64"), feature = "host-test"))]
fn test_asid_allocation_isolation() -> TestResult {
    TestResult::Skip("TM-2 ASID 用例仅 aarch64 裸机内核测试运行")
}

/// 两用户根各自获得不同非零 ASID；TTBR0/视图根共享同一 ASID；销毁释放槽位.
///
/// **判别力**: 若 create/clone 漏登记 ASID 或 destroy 漏注销，则两根本身
/// 出现 ASID 0/重复，或销毁一根误伤另一根的 ASID/视图，或释放槽位失败.
#[cfg(all(target_arch = "aarch64", not(feature = "host-test")))]
fn test_asid_allocation_isolation() -> TestResult {
    use crate::privileged::mm::asid_aarch64::{asid_for_root, strip_ttbr_address};
    use crate::privileged::mm::mechanism::{vmm_create_user_page_table, vmm_destroy_page_table};
    use crate::privileged::mm::{user_ttbr0_for_root, view_ttbr0_for_root};

    let r1 = vmm_create_user_page_table();
    if r1 == 0 {
        return TestResult::Fail("create r1 failed");
    }
    let r2 = vmm_create_user_page_table();
    if r2 == 0 {
        vmm_destroy_page_table(r1);
        return TestResult::Fail("create r2 failed");
    }
    let Some(a1) = asid_for_root(r1) else {
        vmm_destroy_page_table(r2);
        vmm_destroy_page_table(r1);
        return TestResult::Fail("r1 未登记 ASID");
    };
    let Some(a2) = asid_for_root(r2) else {
        vmm_destroy_page_table(r2);
        vmm_destroy_page_table(r1);
        return TestResult::Fail("r2 未登记 ASID");
    };
    let ttbr1 = user_ttbr0_for_root(r1);
    let view1 = view_ttbr0_for_root(r1);

    vmm_destroy_page_table(r2);
    let r2_gone = asid_for_root(r2).is_none();
    let r1_kept = asid_for_root(r1) == Some(a1);
    let ttbr1_kept = user_ttbr0_for_root(r1) == ttbr1;
    let view1_kept = view_ttbr0_for_root(r1) == view1;
    vmm_destroy_page_table(r1);
    let r1_gone = asid_for_root(r1).is_none();

    check!(a1 != 0 && a1 != 255, "r1 ASID 必须在 1..=254 池内");
    check!(a2 != 0 && a2 != 255, "r2 ASID 必须在 1..=254 池内");
    check!(a1 != a2, "两个独立用户根必须获得不同 ASID");
    check!(
        strip_ttbr_address(ttbr1) == r1 && (ttbr1 >> 48) == u64::from(a1),
        "用户 TTBR0 必须为 根 PA | r1 ASID"
    );
    match view1 {
        Some(v) => {
            check!(
                strip_ttbr_address(v) != 0 && (v >> 48) == u64::from(a1),
                "EL1 视图根必须携带与用户根同一 ASID"
            );
        }
        None => return TestResult::Fail("r1 缺少 EL1 视图根保留槽"),
    }
    check!(r2_gone, "销毁 r2 必须注销其 ASID 槽");
    check!(
        r1_kept && ttbr1_kept && view1_kept,
        "销毁 r2 不得影响 r1 的 ASID/视图"
    );
    check!(r1_gone, "销毁 r1 必须注销其 ASID 槽");
    TestResult::Pass
}

/// 非 aarch64 / host-test: ASID 注册表只存在于 aarch64 裸机页表路径.
#[cfg(any(not(target_arch = "aarch64"), feature = "host-test"))]
fn test_asid_cow_child_independent() -> TestResult {
    TestResult::Skip("TM-2 ASID fork 用例仅 aarch64 裸机内核测试运行")
}

/// fork COW 子根必须独立登记 ASID（不与父根共享），销毁父根不误伤子根.
///
/// **判别力**: 若 COW 克隆漏登记子根，子进程无 ASID 会与父/内核共享 tag；
/// 若注销/销毁按父根错删，子根在父退出后 ASID/视图会丢失.
#[cfg(all(target_arch = "aarch64", not(feature = "host-test")))]
fn test_asid_cow_child_independent() -> TestResult {
    use crate::privileged::mm::asid_aarch64::{asid_for_root, strip_ttbr_address};
    use crate::privileged::mm::cow::clone_user_page_table_cow_with_shared;
    use crate::privileged::mm::mechanism::{vmm_create_user_page_table, vmm_destroy_page_table};
    use crate::privileged::mm::{user_ttbr0_for_root, view_ttbr0_for_root};

    let parent = vmm_create_user_page_table();
    if parent == 0 {
        return TestResult::Fail("create parent failed");
    }
    let Some(child) = clone_user_page_table_cow_with_shared(parent, &[]) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("COW clone child failed");
    };
    // 生产 fork 在 COW 克隆后单独建立子进程 EL1 视图（proc_ops 的 fork 路径）;
    // 测试按同一顺序接线，验证视图根保留槽与子根 ASID 一致性.
    let Some(child_el1_root) = crate::privileged::mm::vmm_build_el1_view(child) else {
        vmm_destroy_page_table(child);
        vmm_destroy_page_table(parent);
        return TestResult::Fail("子根 EL1 视图建立失败");
    };
    let pa = asid_for_root(parent);
    let ca = asid_for_root(child);
    let child_ttbr = user_ttbr0_for_root(child);
    let child_view = view_ttbr0_for_root(child);

    vmm_destroy_page_table(parent);
    let parent_gone = asid_for_root(parent).is_none();
    let child_kept = asid_for_root(child) == ca;
    let child_ttbr_kept = user_ttbr0_for_root(child) == child_ttbr;
    let child_view_kept = view_ttbr0_for_root(child) == child_view;
    vmm_destroy_page_table(child);
    let child_gone = asid_for_root(child).is_none();

    let (Some(pa), Some(ca)) = (pa, ca) else {
        return TestResult::Fail("父/子根必须均登记 ASID");
    };
    check!(pa != ca, "COW 子根必须拥有独立 ASID");
    check!(
        strip_ttbr_address(child_ttbr) == child && (child_ttbr >> 48) == u64::from(ca),
        "子根用户 TTBR0 必须为 子根 PA | 子根 ASID"
    );
    match child_view {
        Some(v) => check!(
            strip_ttbr_address(v) == child_el1_root && (v >> 48) == u64::from(ca),
            "子根 EL1 视图根必须携带子根 PA 与同一 ASID"
        ),
        None => return TestResult::Fail("子根缺少 EL1 视图根保留槽"),
    }
    check!(parent_gone, "销毁父根必须注销父 ASID");
    check!(
        child_kept && child_ttbr_kept && child_view_kept,
        "父销毁后子根 ASID/视图必须保持不变"
    );
    check!(child_gone, "销毁子根必须注销子 ASID");
    TestResult::Pass
}

/// 非 aarch64 / host-test: ASID 注册表只存在于 aarch64 裸机页表路径.
#[cfg(any(not(target_arch = "aarch64"), feature = "host-test"))]
fn test_asid_rollover_preserves_active() -> TestResult {
    TestResult::Skip("TM-2 ASID rollover 用例仅 aarch64 裸机内核测试运行")
}

/// 代际 rollover: 活跃根保留原 ASID，非活跃根被丢弃后可经激活惰性重分配.
///
/// **判别力**: 若 rollover 未保留 ACTIVE_ROOTS，正在运行的根会在下一次 TLB
/// 命中时落到已分配给他人的 ASID; 若未清空旧根，非活跃根会残留映射.
#[cfg(all(target_arch = "aarch64", not(feature = "host-test")))]
fn test_asid_rollover_preserves_active() -> TestResult {
    use crate::privileged::mm::asid_aarch64::{
        activate_root_for_cpu, asid_for_root, clear_cpu_active, strip_ttbr_address,
        test_force_rollover, test_generation, test_last_cpu_slot,
    };
    use crate::privileged::mm::mechanism::{vmm_create_user_page_table, vmm_destroy_page_table};

    let slot = test_last_cpu_slot();
    let r1 = vmm_create_user_page_table();
    if r1 == 0 {
        return TestResult::Fail("create r1 failed");
    }
    let r2 = vmm_create_user_page_table();
    if r2 == 0 {
        vmm_destroy_page_table(r1);
        return TestResult::Fail("create r2 failed");
    }
    let Some(a1) = asid_for_root(r1) else {
        vmm_destroy_page_table(r2);
        vmm_destroy_page_table(r1);
        return TestResult::Fail("r1 未登记 ASID");
    };
    let Some(act1) = activate_root_for_cpu(slot, r1) else {
        vmm_destroy_page_table(r2);
        vmm_destroy_page_table(r1);
        return TestResult::Fail("激活 r1 失败");
    };
    let active_pack_ok = strip_ttbr_address(act1) == r1 && (act1 >> 48) == u64::from(a1);

    let gen0 = test_generation();
    let gen1 = test_force_rollover();
    let kept_active = asid_for_root(r1) == Some(a1);
    let dropped_inactive = asid_for_root(r2).is_none();

    let reactivated = activate_root_for_cpu(slot, r2);
    let react_ok = match reactivated {
        Some(ttbr) => match asid_for_root(r2) {
            Some(actual) => strip_ttbr_address(ttbr) == r2 && (ttbr >> 48) == u64::from(actual),
            None => false,
        },
        None => false,
    };

    clear_cpu_active(slot);
    vmm_destroy_page_table(r2);
    vmm_destroy_page_table(r1);
    let cleaned = asid_for_root(r1).is_none() && asid_for_root(r2).is_none();

    check!(active_pack_ok, "激活返回值必须为 r1 PA | ASID");
    check!(gen1 > gen0, "rollover 必须递增代际号");
    check!(kept_active, "rollover 必须保留活跃根的 ASID");
    check!(dropped_inactive, "rollover 必须丢弃非活跃根的 ASID 映射");
    check!(react_ok, "非活跃根激活时必须惰性重分配 ASID 并打包 TTBR0");
    check!(cleaned, "测试清理必须释放两根 ASID 槽");
    TestResult::Pass
}

// ============================================================
// 帧句柄语义: Clone/Drop 与 PMM 持有计数配对 (docs/plan/archive/cr3-lifetime-ownership.md §8.3)
// ============================================================

/// host-test 无 PMM 初始化 → 跳过 (帧归还面在 PMM 侧)
#[cfg(feature = "host-test")]
fn test_frame_handle_clone_drop_pairing() -> TestResult {
    TestResult::Skip("E-04: host 无 PMM 初始化, 跳过 (帧持有计数面在 PMM 侧)")
}

/// `Frame` 句柄语义: `Clone` ⇒ 持有者 +1, `Drop` ⇒ 持有者 −1, **仅归零才归还**.
///
/// **判别力**: 把 `Frame` 退回"本地计数器"形态后, 句柄析构不再经 PMM 计数面
/// ⇒ "未归零不得归还"与"归零即归还"两侧均失去观测面 (本用例同时判两侧).
#[cfg(not(feature = "host-test"))]
fn test_frame_handle_clone_drop_pairing() -> TestResult {
    use crate::privileged::mem_alloc::frame_alloc::{BuddyFrameAlloc, FrameAlloc};
    use crate::privileged::mm::pmm::get_pmm;

    let pmm = get_pmm();
    let alloc = BuddyFrameAlloc;
    let free_before = alloc.free_pages();

    let Some(frame) = alloc.alloc(0) else {
        return TestResult::Fail("FrameAlloc::alloc(0) 失败");
    };
    let phys = frame.phys();
    check!(pmm.frame_ref_count(phys) == 1, "分配后持有者数应为 1");
    check!(
        alloc.free_pages() == free_before - 1,
        "分配应从 PMM 取走一页"
    );
    check!(frame.ref_count() == 1, "Frame::ref_count 应读同一计数面");

    let shared = frame.clone();
    check!(pmm.frame_ref_count(phys) == 2, "Clone 后持有者数应为 2");
    check!(shared.phys() == phys, "克隆句柄应指向同一物理帧");

    drop(shared);
    check!(
        pmm.frame_ref_count(phys) == 1,
        "克隆句柄析构后持有者数应回到 1"
    );
    check!(
        alloc.free_pages() == free_before - 1,
        "仍有持有者时不得归还物理帧"
    );

    // 未归零的帧不得被重新发放
    let mut reissued = false;
    for _ in 0..64 {
        if let Some(p) = pmm.alloc_page() {
            if p.0 == phys.0 {
                reissued = true;
            }
            pmm.free_page(p);
        }
    }
    check!(!reissued, "仍有持有者的帧不得被重新分配");

    drop(frame);
    check!(pmm.frame_ref_count(phys) == 0, "最后一个句柄析构后计数归零");
    check!(alloc.free_pages() == free_before, "计数归零即归还物理帧");
    TestResult::Pass
}

/// host-test 无 PMM 初始化 → 跳过 (帧归还面在 PMM 侧)
#[cfg(feature = "host-test")]
fn test_frame_dma_buffer_raii_release() -> TestResult {
    TestResult::Skip("E-04: host 无 PMM 初始化, 跳过 (帧持有计数面在 PMM 侧)")
}

/// driver DMA 缓冲接线面: 句柄 RAII 归还, 且**按帧自身阶数**整块归还 (§8.3 D-12).
///
/// **判别力**: 请求 2 页时若 `Frame.order` 与 buddy 实际块阶不一致 (旧 `alloc_pages`
/// 硬编码 order 9), 析构会按错阶释放 ⇒ 归还页数与分配页数不等 (本用例按页数判据捕捉).
#[cfg(not(feature = "host-test"))]
fn test_frame_dma_buffer_raii_release() -> TestResult {
    use crate::privileged::driver::storage::nvme_alloc_dma_buffer;
    use crate::privileged::mem_alloc::frame_alloc::{BuddyFrameAlloc, FrameAlloc};
    use crate::privileged::mm::pmm::get_pmm;

    let pmm = get_pmm();
    let alloc = BuddyFrameAlloc;
    let free_before = alloc.free_pages();

    // 请求 2 页 (8 KiB) ⇒ 帧阶数应为 1, 缓冲大小按页取整
    let Some(buf) = nvme_alloc_dma_buffer(2 * crate::privileged::glue::usize_from_u64(PAGE_SIZE))
    else {
        return TestResult::Fail("nvme_alloc_dma_buffer 失败");
    };
    let phys = buf.dma_addr();
    check!(
        buf.size() == 2 * crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        "2 页请求应得到 2 页缓冲 (页取整且阶数同值)"
    );
    check!(alloc.free_pages() == free_before - 2, "分配应取走 2 页");
    check!(
        buf.cpu_addr().as_ptr() as u64 == phys.to_virt().0,
        "CPU 虚拟地址应为物理地址的内核直接映射"
    );
    // SAFETY: 缓冲由 PMM 分配 2 页, 内核直接映射可读整块
    let zeroed = unsafe { core::ptr::read_volatile(phys.to_virt().0 as *const u8) };
    check!(zeroed == 0, "DMA 缓冲初值应为零 (清零对设备可见)");

    drop(buf);
    check!(
        alloc.free_pages() == free_before,
        "句柄析构应按帧阶数整块归还 (页数守恒)"
    );
    check!(pmm.frame_ref_count(phys) == 0, "归还后计数面应无残留持有者");
    TestResult::Pass
}

// ============================================================
// pcache 文件页缓存: 引用登记与映射生命周期对齐
// 立项与裁定见计划文档 docs/plan/archive/pcache-frame-ownership.md
// ============================================================

/// pcache 测试用虚拟地址 (低半区, 页对齐)
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_VA1: u64 = 0x80_0000;
/// pcache 测试用第二个虚拟地址 (同一文件页的第二个映射)
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_VA2: u64 = 0x81_0000;
// pcache 为全局结构, 各用例使用互不相同的 inode 编号, 避免用例间串扰
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_INODE_MATRIX: u32 = 0x5101;
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_INODE_RELEASE: u32 = 0x5102;
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_INODE_STALE: u32 = 0x5103;
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_INODE_CLOSE: u32 = 0x5104;
#[cfg(not(feature = "host-test"))]
const PCACHE_TEST_INODE_RANGE: u32 = 0x5105;

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_pcache_ref_count_matches_mapping_matrix() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 同一文件页被两个 VMA 依次映射时, `ref_count` 必须与映射持有者数一一对应.
///
/// **判别力**: 修复前命中路径走 `pcache_lookup`(不 +1) ⇒ 第二个映射建立后
/// `ref_count` 仍为 1 而帧计数为 3 ⇒ 第二个映射拆除即把条目误减到 0 而提前驱逐.
/// 本用例断言 `(ref_count, frame_ref_count)` 逐级为 `(1,2) → (2,3) → (1,2) → 释放`.
#[cfg(not(feature = "host-test"))]
fn test_pcache_ref_count_matches_mapping_matrix() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pcache::{
        pcache_acquire_for_va, pcache_ref_count, pcache_release_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let inode = PCACHE_TEST_INODE_MATRIX;

    // 第一个映射: 登记 + 建映射 ⇒ (ref_count, frame) = (1, 2)
    let Some((phys, inserted)) = pcache_acquire_for_va(pml4, PCACHE_TEST_VA1, inode, 0) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("首次 acquire 失败");
    };
    check!(inserted, "首次访问应为新插入条目");
    vmm_map_page_in_table(pml4, PCACHE_TEST_VA1, phys, flags.bits());
    check!(
        pcache_ref_count(inode, 0) == Some(1),
        "首个映射持有者应为 1"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(phys)) == 2,
        "帧持有 = 条目自身 1 + 映射 1"
    );

    // 第二个映射命中同一页 ⇒ (2, 3)
    let Some((phys2, inserted2)) = pcache_acquire_for_va(pml4, PCACHE_TEST_VA2, inode, 0) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("第二次 acquire 失败");
    };
    check!(phys2 == phys, "同一文件页应复用同一缓存帧");
    check!(!inserted2, "命中不应重复插入条目");
    vmm_map_page_in_table(pml4, PCACHE_TEST_VA2, phys, flags.bits());
    check!(
        pcache_ref_count(inode, 0) == Some(2),
        "第二个映射持有者应 +1"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(phys)) == 3,
        "不变式: frame_ref_count == ref_count + 1"
    );

    // 注销第二个映射 ⇒ 条目保留
    let vmm = crate::privileged::mm::get_vmm();
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA2, inode, 0) == Some(phys),
        "持有者应可注销"
    );
    vmm.unmap_page_in_table(pml4, VirtAddr(PCACHE_TEST_VA2));
    check!(pcache_ref_count(inode, 0) == Some(1), "仍有一个映射持有者");
    check!(
        pmm.frame_ref_count(PhysAddr(phys)) == 2,
        "不变式: frame_ref_count == ref_count + 1"
    );

    // 注销第一个映射 ⇒ 条目消失且帧归零
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA1, inode, 0) == Some(phys),
        "末个持有者应可注销"
    );
    vmm.unmap_page_in_table(pml4, VirtAddr(PCACHE_TEST_VA1));
    check!(
        pcache_ref_count(inode, 0).is_none(),
        "末个映射注销后条目应释放"
    );
    check!(pmm.frame_ref_count(PhysAddr(phys)) == 0, "缓存帧应归还");

    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_pcache_release_requires_actual_holding() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 未映射该缓存帧的 VA 不得注销该页的引用.
///
/// **判别力**: 修复前 `release_file_pages` 按地址区间逐页无条件 `pcache_put`
/// ⇒ 从未缺页的 VMA 拆除时会注销他处条目 (此处表达为对未映射 VA 的注销调用).
#[cfg(not(feature = "host-test"))]
fn test_pcache_release_requires_actual_holding() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pcache::{
        pcache_acquire_for_va, pcache_ref_count, pcache_release_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let inode = PCACHE_TEST_INODE_RELEASE;

    let Some((phys, _)) = pcache_acquire_for_va(pml4, PCACHE_TEST_VA1, inode, 0) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("acquire 失败");
    };
    vmm_map_page_in_table(pml4, PCACHE_TEST_VA1, phys, flags.bits());
    check!(pcache_ref_count(inode, 0) == Some(1), "登记后应为 1");

    // 负向: VA2 未映射该帧 ⇒ 不得注销
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA2, inode, 0).is_none(),
        "未持有该缓存帧的 VA 不得注销"
    );
    check!(pcache_ref_count(inode, 0) == Some(1), "条目不得被他处注销");
    check!(
        pmm.frame_ref_count(PhysAddr(phys)) == 2,
        "帧计数不得被他处触碰"
    );

    // 收尾: 正常注销并归还
    let vmm = crate::privileged::mm::get_vmm();
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA1, inode, 0) == Some(phys),
        "持有者应可注销"
    );
    vmm.unmap_page_in_table(pml4, VirtAddr(PCACHE_TEST_VA1));
    check!(pcache_ref_count(inode, 0).is_none(), "条目应释放");
    check!(pmm.frame_ref_count(PhysAddr(phys)) == 0, "缓存帧应归还");

    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表分配)
#[cfg(feature = "host-test")]
fn test_pcache_release_range_for_va() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 分配并映射一段页缓存页, 供单页/范围注销测试复用.
#[cfg(not(feature = "host-test"))]
fn acquire_mapped_pcache_range(
    pml4: u64,
    base: u64,
    inode: u32,
    index_base: u64,
    pages: usize,
    flags_bits: u64,
) -> Option<alloc::vec::Vec<u64>> {
    use crate::privileged::mm::mechanism::vmm_map_page_in_table;
    use crate::privileged::mm::pcache::pcache_acquire_for_va;

    let mut frames = alloc::vec::Vec::with_capacity(pages);
    for index in 0..pages {
        let va = base + index as u64 * PAGE_SIZE;
        let page_index = index_base + index as u64;
        let (phys, inserted) = pcache_acquire_for_va(pml4, va, inode, page_index)?;
        if !inserted {
            return None;
        }
        vmm_map_page_in_table(pml4, va, phys, flags_bits);
        frames.push(phys);
    }
    Some(frames)
}

/// 连续文件页范围注销必须与单页判据等价, 并在同一台机上记录单页/范围耗时对照.
#[cfg(not(feature = "host-test"))]
fn test_pcache_release_range_for_va() -> TestResult {
    use crate::privileged::mm::mechanism::{vmm_create_user_page_table, vmm_destroy_page_table};
    use crate::privileged::mm::pcache::{
        pcache_ref_count, pcache_release_for_va, pcache_release_range_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    const PAGES: usize = 256;
    const SINGLE_BASE: u64 = 0x82_0000;
    const RANGE_BASE: u64 = 0xA8_0000;
    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let inode = PCACHE_TEST_INODE_RANGE;
    let vmm = crate::privileged::mm::get_vmm();

    // 两组各多建一页用于预热入口, 计时区间各含 PAGES 页.
    let total = PAGES + 1;
    let range_index_base = total as u64;
    let Some(single_frames) =
        acquire_mapped_pcache_range(pml4, SINGLE_BASE, inode, 0, total, flags.bits())
    else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("single acquire failed");
    };
    let Some(range_frames) = acquire_mapped_pcache_range(
        pml4,
        RANGE_BASE,
        inode,
        range_index_base,
        total,
        flags.bits(),
    ) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("range acquire failed");
    };

    // 预热单页入口与范围入口 (含只读页表批量翻译路径), 计时只统计稳态.
    if pcache_release_for_va(pml4, SINGLE_BASE, inode, 0).is_none() {
        return TestResult::Fail("single warmup failed");
    }
    if pcache_release_range_for_va(pml4, RANGE_BASE, 1, inode, range_index_base) != 1 {
        return TestResult::Fail("range warmup failed");
    }

    let start = crate::arch!(timestamp_serialized());
    for index in 1..total {
        let va = SINGLE_BASE + index as u64 * PAGE_SIZE;
        if pcache_release_for_va(pml4, va, inode, index as u64).is_none() {
            return TestResult::Fail("single release failed");
        }
    }
    let single_cycles = crate::arch!(timestamp_serialized()).saturating_sub(start);

    let start = crate::arch!(timestamp_serialized());
    let released = pcache_release_range_for_va(
        pml4,
        RANGE_BASE + PAGE_SIZE,
        PAGES,
        inode,
        range_index_base + 1,
    );
    let range_cycles = crate::arch!(timestamp_serialized()).saturating_sub(start);
    crate::klog_info!(
        Kernel,
        "[tm4-perf] pcache release {} pages single={} range={} cycles",
        PAGES,
        single_cycles,
        range_cycles
    );
    check!(released == PAGES, "范围注销页数应覆盖全部登记页");

    for index in 0..total {
        check!(
            pcache_ref_count(inode, index as u64).is_none(),
            "单页注销后条目应消失"
        );
        check!(
            pcache_ref_count(inode, range_index_base + index as u64).is_none(),
            "范围注销后条目应消失"
        );
        check!(
            pmm.frame_ref_count(PhysAddr(single_frames[index])) == 1,
            "单页注销后缓存帧只剩 leaf 一份持有"
        );
        check!(
            pmm.frame_ref_count(PhysAddr(range_frames[index])) == 1,
            "范围注销后缓存帧只剩 leaf 一份持有"
        );
        let va = SINGLE_BASE + index as u64 * PAGE_SIZE;
        vmm.unmap_page_in_table(pml4, VirtAddr(va));
        let va = RANGE_BASE + index as u64 * PAGE_SIZE;
        vmm.unmap_page_in_table(pml4, VirtAddr(va));
        check!(
            pmm.frame_ref_count(PhysAddr(single_frames[index])) == 0,
            "单页帧 leaf 拆除后应归零"
        );
        check!(
            pmm.frame_ref_count(PhysAddr(range_frames[index])) == 0,
            "范围帧 leaf 拆除后应归零"
        );
    }
    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_pcache_stale_leaf_replacement_releases_old_frame() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// VA 的旧映射帧被本页缓存帧替换时, 旧帧的映射持有者必须注销.
///
/// **判别力**: 修复前该路径只 `frame_inc` 新帧并覆盖 PTE, 不注销旧帧
/// ⇒ 旧帧计数永不为 0 (帧泄漏).
#[cfg(not(feature = "host-test"))]
fn test_pcache_stale_leaf_replacement_releases_old_frame() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pcache::{
        pcache_acquire_for_va, pcache_ref_count, pcache_release_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let inode = PCACHE_TEST_INODE_STALE;

    // 建立首个条目并映射 ⇒ 帧计数 2
    let Some((old_phys, _)) = pcache_acquire_for_va(pml4, PCACHE_TEST_VA1, inode, 0) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("首次 acquire 失败");
    };
    vmm_map_page_in_table(pml4, PCACHE_TEST_VA1, old_phys, flags.bits());

    // 注销引用但保留 PTE (构造"条目已驱逐但映射悬留"的失效前置) ⇒ 旧帧计数降为 1
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA1, inode, 0) == Some(old_phys),
        "注销失败"
    );
    check!(pcache_ref_count(inode, 0).is_none(), "条目应已释放");
    check!(
        pmm.frame_ref_count(PhysAddr(old_phys)) == 1,
        "旧帧仍由悬留映射持有"
    );

    // 重新登记同一页 ⇒ 插入新帧并注销被替换的旧帧
    let Some((new_phys, inserted)) = pcache_acquire_for_va(pml4, PCACHE_TEST_VA1, inode, 0) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("再次 acquire 失败");
    };
    check!(inserted, "应为新插入条目");
    check!(new_phys != old_phys, "应分配新的缓存帧");
    vmm_map_page_in_table(pml4, PCACHE_TEST_VA1, new_phys, flags.bits());
    check!(
        pmm.frame_ref_count(PhysAddr(old_phys)) == 0,
        "被替换的旧帧持有者必须注销 (归零)"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(new_phys)) == 2,
        "不变式: frame_ref_count == ref_count + 1"
    );

    // 收尾
    let vmm = crate::privileged::mm::get_vmm();
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA1, inode, 0) == Some(new_phys),
        "持有者应可注销"
    );
    vmm.unmap_page_in_table(pml4, VirtAddr(PCACHE_TEST_VA1));
    check!(pcache_ref_count(inode, 0).is_none(), "条目应释放");
    check!(pmm.frame_ref_count(PhysAddr(new_phys)) == 0, "缓存帧应归还");

    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

/// host-test 无 PMM/VMM 初始化 → 跳过 (依赖裸机页表与物理页)
#[cfg(feature = "host-test")]
fn test_pcache_close_fd_keeps_mapped_entry() -> TestResult {
    TestResult::Skip("E-04: host 无 VMM/PMM 初始化, 跳过 (依赖裸机页表分配)")
}

/// 文件关闭不得驱逐仍被映射持有的缓存页 (`munmap` 允许晚于 `close`).
///
/// **判别力**: 修复前 `invalidate_inode` 无条件释放条目 ⇒ 关闭 fd 即摧毁
/// 仍活跃的映射缓存.
#[cfg(not(feature = "host-test"))]
fn test_pcache_close_fd_keeps_mapped_entry() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pcache::{
        pcache_acquire_for_va, pcache_invalidate_inode, pcache_ref_count, pcache_release_for_va,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let pml4 = vmm_create_user_page_table();
    if pml4 == 0 {
        return TestResult::Fail("create_user_page_table failed");
    }
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let inode = PCACHE_TEST_INODE_CLOSE;

    let Some((phys, _)) = pcache_acquire_for_va(pml4, PCACHE_TEST_VA1, inode, 0) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("acquire 失败");
    };
    vmm_map_page_in_table(pml4, PCACHE_TEST_VA1, phys, flags.bits());

    // 关闭 fd: 条目仍被映射持有 ⇒ 不得驱逐
    pcache_invalidate_inode(inode);
    check!(
        pcache_ref_count(inode, 0) == Some(1),
        "关闭 fd 不得驱逐仍被映射持有的条目"
    );
    check!(
        pmm.frame_ref_count(PhysAddr(phys)) == 2,
        "关闭 fd 不得触碰帧计数"
    );

    // 最后一个映射注销后才释放
    let vmm = crate::privileged::mm::get_vmm();
    check!(
        pcache_release_for_va(pml4, PCACHE_TEST_VA1, inode, 0) == Some(phys),
        "持有者应可注销"
    );
    vmm.unmap_page_in_table(pml4, VirtAddr(PCACHE_TEST_VA1));
    check!(pcache_ref_count(inode, 0).is_none(), "条目应释放");
    check!(pmm.frame_ref_count(PhysAddr(phys)) == 0, "缓存帧应归还");

    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

// ============================================================
// TM-3: 按活跃 CPU 集合定向 shootdown 与延迟释放代际
// ============================================================

/// host-test 无裸机页表与 SMP 运行态, 跳过.
#[cfg(feature = "host-test")]
fn test_tlb_active_root_registry() -> TestResult {
    TestResult::Skip("TM-3: host 无 VMM/SMP 运行态, 跳过")
}

/// 验证根注册初始空活跃集合、当前核切换置位、空集合/离线核 fail-closed 最小代与销毁注销.
#[cfg(not(feature = "host-test"))]
fn test_tlb_active_root_registry() -> TestResult {
    use crate::privileged::mm::mechanism::{vmm_create_user_page_table, vmm_destroy_page_table};
    use crate::privileged::smp::tlb_active::{lookup_root_mask, mark_current_cpu_active};
    use crate::privileged::smp::{CPU_MASK_WORDS, CpuMask, is_cpu_online, tlb_gen_min_for_mask};

    let root = vmm_create_user_page_table();
    check!(root != 0, "create_user_page_table 应成功");
    let mut mask: CpuMask = [0; CPU_MASK_WORDS];
    check!(
        lookup_root_mask(root, &mut mask),
        "新建用户根必须登记活跃表"
    );
    check!(
        mask.iter().all(|&word| word == 0),
        "新根初始活跃集合必须为空"
    );

    mark_current_cpu_active(root);
    let me = usize::try_from(crate::privileged::smp::get_current_cpu()).unwrap_or(usize::MAX);
    check!(me < CPU_MASK_WORDS * 64, "当前 CPU 编号应在位图范围内");
    check!(lookup_root_mask(root, &mut mask), "当前根查找应成功");
    check!(
        (mask[me / 64] & (1u64 << (me % 64))) != 0,
        "enter_user/切换置位后活跃集合必须包含当前 CPU"
    );
    let active_bits: u32 = mask.iter().map(|word| word.count_ones()).sum();
    check!(active_bits == 1, "仅标记当前 CPU 时集合应恰有 1 位");

    let empty: CpuMask = [0; CPU_MASK_WORDS];
    check!(
        tlb_gen_min_for_mask(&empty) == u64::MAX,
        "空目标集合的最小代必须为 MAX (立即满足释放)"
    );
    if !is_cpu_online(63) {
        let mut offline: CpuMask = [0; CPU_MASK_WORDS];
        offline[0] |= 1u64 << 63;
        check!(
            tlb_gen_min_for_mask(&offline) == 0,
            "目标含离线/越界 CPU 时最小代必须 fail-closed 为 0"
        );
    }

    vmm_destroy_page_table(root);
    check!(
        !lookup_root_mask(root, &mut mask),
        "销毁根后必须注销活跃表条目"
    );
    TestResult::Pass
}

/// host-test 无裸机页表与 SMP 运行态, 跳过.
#[cfg(feature = "host-test")]
fn test_tlb_targeted_shootdown_smp() -> TestResult {
    TestResult::Skip("TM-3: host 无 VMM/SMP 运行态, 跳过")
}

/// 等待目标核集合的最小追平代达到 `target` (有限自旋窗口, 失败返回 false).
#[cfg(not(feature = "host-test"))]
fn wait_tlb_mask_reaches(mask: &crate::privileged::smp::CpuMask, target: u64) -> bool {
    for _ in 0..50_000_000u32 {
        if crate::privileged::smp::tlb_gen_min_for_mask(mask) >= target {
            return true;
        }
        core::hint::spin_loop();
    }
    false
}

/// 触发一次空的 VMM 临界区释放, 机会式排空已追平的延迟释放链/COW 环.
#[cfg(not(feature = "host-test"))]
fn release_vmm_once() {
    let guard = crate::privileged::mm::Vmm::acquire_lock();
    crate::privileged::mm::Vmm::release_lock(guard);
}

/// 负控制阶段: 仅本核活跃时 unmap 不得发 IPI/发布新代/滞留 pending.
#[cfg(not(feature = "host-test"))]
fn tlb_local_only_unmap_negative(root: u64, va: u64) -> Result<(), &'static str> {
    use crate::privileged::mm::VirtAddr;
    use crate::privileged::mm::deferred_free;
    use crate::privileged::smp::{tlb_gen_now, tlb_shootdown_count_test};
    let count0 = tlb_shootdown_count_test();
    let gen0 = tlb_gen_now();
    let (adm0, rel0, _) = deferred_free::test_stats();
    crate::privileged::mm::get_vmm().unmap_page_in_table(root, VirtAddr(va));
    let (adm1, rel1, pending1) = deferred_free::test_stats();
    if tlb_shootdown_count_test() != count0 {
        return Err("仅本核活跃时 unmap 不得向空闲核发 IPI");
    }
    if tlb_gen_now() != gen0 {
        return Err("空目标集合不得发布新 TLB 代");
    }
    if adm1 <= adm0 {
        return Err("unmap 释放的页表帧应进入延迟释放记账");
    }
    if rel1 <= rel0 {
        return Err("空目标集合的批次应立即归还");
    }
    if pending1 {
        return Err("空目标集合的批次不得滞留 pending");
    }
    Ok(())
}

/// 清理阶段: 销毁根、等待对端吸收销毁代并注销模拟 CPU.
#[cfg(not(feature = "host-test"))]
fn tlb_targeted_cleanup(
    root: u64,
    other: u32,
    simulated: bool,
    mask: &mut crate::privileged::smp::CpuMask,
    other_mask: &crate::privileged::smp::CpuMask,
) -> Result<(), &'static str> {
    use crate::privileged::mm::mechanism::vmm_destroy_page_table;
    use crate::privileged::smp::tlb_active::lookup_root_mask;
    use crate::privileged::smp::{tlb_gen_now, tlb_gen_set_cpu_for_test, unregister_cpu_for_test};
    let destroy_gen_before = tlb_gen_now();
    vmm_destroy_page_table(root);
    if lookup_root_mask(root, mask) {
        return Err("销毁后必须注销活跃表");
    }
    let destroy_gen = tlb_gen_now();
    if destroy_gen > destroy_gen_before {
        if simulated && !tlb_gen_set_cpu_for_test(other, destroy_gen) {
            return Err("模拟对端追平销毁代应成功写入");
        }
        if !wait_tlb_mask_reaches(other_mask, destroy_gen) {
            return Err("清理阶段对端未追上销毁发布的代");
        }
        release_vmm_once();
    }
    if simulated && !unregister_cpu_for_test(other) {
        return Err("测试结束必须注销模拟 CPU 并恢复 SMP 状态");
    }
    Ok(())
}

/// SMP=2 定向 shootdown 与延迟释放负控制.
///
/// 1. 根仅当前 CPU 活跃: unmap 不发布代、不发 IPI、不产生待决释放;
/// 2. 另一在线 CPU 曾运行该根 (模拟迁移/曾进入): unmap 发布新代且只向该核发 1 次 IPI,
///    其追平前被释放页驻留 pending, 追平后下次释放机会式排空归还.
#[cfg(not(feature = "host-test"))]
fn test_tlb_targeted_shootdown_smp() -> TestResult {
    use crate::privileged::mm::PAGE_SIZE;
    use crate::privileged::mm::deferred_free;
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::smp::tlb_active::{lookup_root_mask, mark_cpu_active_for_test};
    use crate::privileged::smp::{
        CPU_MASK_WORDS, CpuMask, get_cpu_count, get_current_cpu, is_cpu_online, register_cpu,
        tlb_gen_now, tlb_gen_set_cpu_for_test, tlb_shootdown_count_test,
    };

    let me = get_current_cpu();
    // kernel_test 启动路径不拉起 AP: 登记一个无硬件票据 (hw_id=0xFFFF, IPI 发送
    // 静默退化) 的模拟在线 CPU 来覆盖 SMP=2 的定向目标/迁移判定; 若运行环境已有
    // 真实第二核, 则使用真实 AP 并等待其 IPI 追平.
    let (other, simulated) = if get_cpu_count() < 2 {
        check!(register_cpu(0xFFFF), "测试期模拟 CPU 登记应成功");
        (1u32, true)
    } else {
        let candidate = u32::from(me != 0);
        if !is_cpu_online(candidate) {
            return TestResult::Skip("TM-3: 对端 CPU 未在线");
        }
        (candidate, false)
    };
    let mut other_mask: CpuMask = [0; CPU_MASK_WORDS];
    let other_idx = usize::try_from(other).unwrap_or(usize::MAX);
    check!(other_idx < CPU_MASK_WORDS * 64, "对端 CPU 编号应在位图内");
    other_mask[other_idx / 64] |= 1u64 << (other_idx % 64);

    // 先等待对端追上当前代并排空历史 pending, 获得干净计数基线.
    if !wait_tlb_mask_reaches(&other_mask, tlb_gen_now()) {
        return TestResult::Skip("TM-3: 对端未在预期窗口追上当前代");
    }
    release_vmm_once();

    let root = vmm_create_user_page_table();
    check!(root != 0, "create_user_page_table 应成功");
    let va1 = 0x40_0000u64;
    let va2 = va1 + PAGE_SIZE;
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    let pmm = get_pmm();
    let Some(phys1) = pmm.alloc_page() else {
        vmm_destroy_page_table(root);
        return TestResult::Fail("pmm alloc_page 失败");
    };
    vmm_map_page_in_table(root, va1, phys1.as_u64(), flags.bits());
    crate::privileged::smp::tlb_active::mark_current_cpu_active(root);

    // 负控制: 活跃集合仅当前 CPU, unmap 的目标集合剔除本核后为空.
    if let Err(msg) = tlb_local_only_unmap_negative(root, va1) {
        vmm_destroy_page_table(root);
        return TestResult::Fail(msg);
    }

    // 第二个映射: 对端曾运行过该根 (迁移/保守活跃集合), 修改需定向通知对端.
    let Some(phys2) = pmm.alloc_page() else {
        vmm_destroy_page_table(root);
        return TestResult::Fail("pmm alloc_page(2) 失败");
    };
    vmm_map_page_in_table(root, va2, phys2.as_u64(), flags.bits());
    check!(
        mark_cpu_active_for_test(root, other),
        "对端 CPU 必须能加入已登记根的活跃集合"
    );
    let mut mask: CpuMask = [0; CPU_MASK_WORDS];
    check!(lookup_root_mask(root, &mut mask), "活跃集合查找应成功");
    check!(
        (mask[me as usize / 64] & (1u64 << (me % 64))) != 0
            && (mask[other_idx / 64] & (1u64 << (other_idx % 64))) != 0,
        "活跃集合应同时包含本核与对端核"
    );
    let count1 = tlb_shootdown_count_test();
    let gen1 = tlb_gen_now();
    let (_, rel2, _) = deferred_free::test_stats();
    crate::privileged::mm::get_vmm().unmap_page_in_table(root, VirtAddr(va2));
    let g = tlb_gen_now();
    let (_, rel3, pending3) = deferred_free::test_stats();
    check!(
        tlb_shootdown_count_test() == count1 + 1,
        "定向 shootdown 应恰发 1 次 IPI (仅对端活跃核)"
    );
    check!(g == gen1 + 1, "非空目标集合应恰好发布一代");
    check!(rel3 == rel2, "对端未追平前被释放帧必须滞留, 不得提前归还");
    check!(pending3, "对端未追平前 pending 状态必须为真");

    if simulated && !tlb_gen_set_cpu_for_test(other, g) {
        vmm_destroy_page_table(root);
        return TestResult::Fail("模拟对端追平代应成功写入");
    }
    if !wait_tlb_mask_reaches(&other_mask, g) {
        vmm_destroy_page_table(root);
        return TestResult::Fail("对端未在预期窗口处理定向 IPI 并追平新代");
    }
    release_vmm_once();
    let (_, rel4, _) = deferred_free::test_stats();
    check!(rel4 > rel3, "对端追平后下次释放应排空 pending 归还帧");

    // 清理并等待销毁产生的定向失效被对端吸收, 避免影响后续用例.
    if let Err(msg) = tlb_targeted_cleanup(root, other, simulated, &mut mask, &other_mask) {
        return TestResult::Fail(msg);
    }
    TestResult::Pass
}

// ============================================================
// 全局内核根 (K-1c): 用户根链接 / 低恒等 / COW 回归锁
// ============================================================

/// 用户测试地址: 用户 ELF 装载基址 (`USER_CODE_BASE`, PDPT 槽 0 内).
///
/// 取规范常量即可: K-1c 后全局根低半区保留恒等, 但用户映射只出现在用户根表;
/// 测试地址不需要随内核体积动态避让.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn user_test_va() -> u64 {
    crate::privileged::config::memory::USER_CODE_BASE
}

/// host / aarch64 无 x86_64 全局内核根 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_user_root_slot_511_retired() -> TestResult {
    TestResult::Skip("全局内核根为 x86_64 专属 (K-1d), host/aarch64 跳过")
}

/// K-1d: 用户根表槽 511 已退役, 不得再写全局根链接.
///
/// **判别力**: 若任一创建路径恢复写槽 511, 原值非 0 即变红；KPTI 入口/出口
/// 已完全依赖 `SyscallPerCpu.kernel_pml4`，槽 511 不再承载任何语义.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_user_root_slot_511_retired() -> TestResult {
    use crate::privileged::mm::PhysAddr;
    use crate::privileged::mm::mechanism::{vmm_create_user_page_table, vmm_destroy_page_table};

    let pml4 = vmm_create_user_page_table();
    check!(pml4 != 0, "create_user_page_table 应成功");
    // SAFETY: pml4 是本测试刚创建的用户页表根物理地址; 槽 511 位于该 4KiB 根页内,
    // volatile 读取不修改页表状态.
    let slot = unsafe {
        (PhysAddr(pml4).to_virt().0 as *const u64)
            .add(511)
            .read_volatile()
    };
    check!(
        slot == 0,
        "K-1d 后用户根表槽 511 必须退役 (实测非 0)，KPTI 入口只读 SyscallPerCpu"
    );
    vmm_destroy_page_table(pml4);
    TestResult::Pass
}

/// host / aarch64 无 x86_64 全局内核根 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_global_root_no_user_mirror() -> TestResult {
    TestResult::Skip("全局内核根为 x86_64 专属 (K-1c), host/aarch64 跳过")
}

/// K-1c: 全局内核根不得镜像用户映射.
///
/// 全局根低半区保留 0..4GiB 恒等（K-1e 才归零），故映射后全局根对同一 VA 可能
/// 仍命中恒等页；判据是**不得命中用户页帧**，而不是必须为 0.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_global_root_no_user_mirror() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_get_physical_in_table,
        vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vmm::get_kernel_pml4;

    let va = user_test_va();
    check!(
        va != 0 && va < crate::privileged::mm::HUGE_PAGE_1G_SIZE,
        "测试地址必须落在首个 1GiB 用户段 (PDPT 槽 0)"
    );
    let global = get_kernel_pml4();
    check!(global != 0, "KERNEL_PML4 未初始化");

    let pml4 = vmm_create_user_page_table();
    check!(pml4 != 0, "create_user_page_table failed");
    let Some(phys) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    vmm_map_page_in_table(pml4, va, phys.as_u64(), flags.bits());

    let user_sees = vmm_get_physical_in_table(pml4, va) == phys.as_u64();
    let global_sees_user = vmm_get_physical_in_table(global, va) == phys.as_u64();
    get_pmm().free_page(phys);
    vmm_destroy_page_table(pml4);

    check!(user_sees, "用户根表应看到用户映射");
    check!(!global_sees_user, "全局内核根不得镜像用户页帧 (K-1c)");
    TestResult::Pass
}

/// 页框映射助手 (当前根表, 用户可写叶): 帧归属随映射转移, 清理由 unmap 注销.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn map_user_pages(pml4: u64, base: u64, pages: u64) {
    use crate::privileged::mm::mechanism::vmm_map_page_in_table;
    use crate::privileged::mm::pmm::get_pmm;
    for i in 0..pages {
        let f = get_pmm().alloc_page().expect("map_user_pages alloc_page");
        vmm_map_page_in_table(
            pml4,
            base + i * PAGE_SIZE,
            f.as_u64(),
            (PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE).bits(),
        );
    }
}

/// 逐页拆除 (USER leaf: unmap 即注销映射份并归零延迟释放, 不得再 `free_page`).
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn unmap_user_pages(pml4: u64, base: u64, pages: u64) {
    for i in 0..pages {
        crate::privileged::mm::get_vmm().unmap_page_in_table(pml4, VirtAddr(base + i * PAGE_SIZE));
    }
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_copy_cross_boundary() -> TestResult {
    TestResult::Skip("copy 直射区边界腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #70 (D-2②): `copy_*_user` 逐页翻译+直射区 —— 跨 2MiB / 1GiB 边界整段往返.
///
/// 判别力: 逐页 walker 若页内偏移/剩余长度算错 (跨页截断、整页边界 off-by-one),
/// 3 页连续图案在边界两侧必出现字节丢失/错位; 单页实现退化 (只拷首页) 同样变红.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_copy_cross_boundary() -> TestResult {
    use crate::privileged::mm::copy_user::{clear_user, copy_from_user, copy_to_user};
    use crate::privileged::mm::vmm::get_current_pml4;

    let root = get_current_pml4();
    check!(root != 0, "current pml4 解析失败");
    // 2MiB 边界 (0x5_0020_0000) 与 1GiB 边界 (0x5_4000_0000) 各 3 页, 边界居中.
    let b2 = 0x5_0020_0000u64;
    let b1 = 0x5_4000_0000u64;
    map_user_pages(root, b2 - PAGE_SIZE, 3);
    map_user_pages(root, b1 - PAGE_SIZE, 3);

    let mut src = alloc::vec![0u8; 3 * 4096];
    for (i, b) in src.iter_mut().enumerate() {
        *b = u8::try_from(i % 251).expect("i % 251 < 256");
    }
    let mut back = alloc::vec![0u8; 3 * 4096];

    let slen = src.len();
    let blen = back.len();
    let w2 = copy_to_user(b2 - PAGE_SIZE, &src, slen) == Ok(3 * 4096);
    let r2 = copy_from_user(&mut back, b2 - PAGE_SIZE, blen) == Ok(3 * 4096) && back == src;
    let w1 = copy_to_user(b1 - PAGE_SIZE, &src, slen) == Ok(3 * 4096);
    let r1 = copy_from_user(&mut back, b1 - PAGE_SIZE, blen) == Ok(3 * 4096) && back == src;
    let cleared = clear_user(b2 - PAGE_SIZE, 3 * 4096) == Ok(3 * 4096)
        && copy_from_user(&mut back, b2 - PAGE_SIZE, blen) == Ok(3 * 4096)
        && back.iter().all(|&b| b == 0);

    unmap_user_pages(root, b2 - PAGE_SIZE, 3);
    unmap_user_pages(root, b1 - PAGE_SIZE, 3);
    check!(w2, "跨 2MiB 边界 copy_to_user 应整段写入");
    check!(r2, "跨 2MiB 边界 copy_from_user 往返应逐字节一致");
    check!(w1, "跨 1GiB 边界 copy_to_user 应整段写入");
    check!(r1, "跨 1GiB 边界 copy_from_user 往返应逐字节一致");
    check!(cleared, "跨 2MiB 边界 clear_user 应整段清零");
    TestResult::Pass
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_copy_fail_closed() -> TestResult {
    TestResult::Skip("copy 直射区边界腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #70 (D-2②): fail-closed 面 —— 空洞指针 / 只读页写入 / 跨边界字符串扫描.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_copy_fail_closed() -> TestResult {
    use crate::privileged::mm::copy_user::{
        clear_user, copy_from_user, copy_string_from_user, copy_to_user, strlen_user,
    };
    use crate::privileged::mm::mechanism::vmm_map_page_in_table;
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vmm::get_current_pml4;

    let root = get_current_pml4();
    let b2 = 0x5_0020_0000u64;
    let b1 = 0x5_4000_0000u64;
    let hole = 0x5_0000_0000u64;
    let mut buf = [0u8; 16];
    // 空洞 VA: 五个入口一律 Fault (逐页 pin 未映射 fail-closed).
    let hole_all = copy_from_user(&mut buf, hole, 16).is_err()
        && copy_to_user(hole, &buf, 16).is_err()
        && clear_user(hole, 16).is_err()
        && strlen_user(hole, 16).is_err()
        && copy_string_from_user(hole, 16).is_err();

    // 只读用户页 (无 WRITABLE): 读放行, 写/清零拒绝 (预检即拒, 不写穿).
    let Some(ro) = get_pmm().alloc_page() else {
        return TestResult::Fail("pmm alloc_page failed");
    };
    vmm_map_page_in_table(
        root,
        b2 + PAGE_SIZE,
        ro.as_u64(),
        (PageFlags::PRESENT | PageFlags::USER).bits(),
    );
    let read_ok = copy_from_user(&mut buf, b2 + PAGE_SIZE, 16) == Ok(16);
    let write_rejected =
        copy_to_user(b2 + PAGE_SIZE, &buf, 16).is_err() && clear_user(b2 + PAGE_SIZE, 16).is_err();

    // 跨 2MiB / 1GiB 边界的 NUL 字符串 (末 2 字节压线): strlen 与整串提取.
    // 各 2 页: 压线字符串 (b*2 - 2) 的 3 字节跨过边界落入第二页.
    map_user_pages(root, b2 - PAGE_SIZE, 2);
    map_user_pages(root, b1 - PAGE_SIZE, 2);
    let s2 = b2 - 2;
    let s1 = b1 - 2;
    let placed = copy_to_user(s2, b"ab\0", 3) == Ok(3) && copy_to_user(s1, b"cd\0", 3) == Ok(3);
    let lens = strlen_user(s2, 16) == Ok(2) && strlen_user(s1, 16) == Ok(2);
    let strings = matches!(copy_string_from_user(s2, 16), Ok(ref v) if v == "ab")
        && matches!(copy_string_from_user(s1, 16), Ok(ref v) if v == "cd");

    unmap_user_pages(root, b2 - PAGE_SIZE, 2);
    unmap_user_pages(root, b2 + PAGE_SIZE, 1);
    unmap_user_pages(root, b1 - PAGE_SIZE, 2);
    check!(hole_all, "空洞 VA 必须全入口 EFAULT");
    check!(read_ok, "只读页读取应成功");
    check!(write_rejected, "只读页写入/清零必须拒绝");
    check!(placed, "边界压线字符串写入");
    check!(lens, "跨边界 strlen_user 应命中 NUL");
    check!(strings, "跨边界 copy_string_from_user 应整串提取");
    TestResult::Pass
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_userptr_window() -> TestResult {
    TestResult::Skip("userptr 窗口腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #71 (D-2③): `UserReadPtr` / `UserWritePtr` / `UserRefMut` 窗口总装 ——
/// 本函数负责测试床 (根表 + 映射 + 清理), 分腿见 `userptr_*_leg`.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_userptr_window() -> TestResult {
    use crate::privileged::mm::vmm::get_current_pml4;

    let root = get_current_pml4();
    check!(root != 0, "current pml4 解析失败");
    // 20–21GiB 用户空窗之外再开一窗 (21.5GiB), 8 页覆盖直射/跨页/丢弃三条腿.
    let base = 0x5_6000_0000u64;
    map_user_pages(root, base, 8);

    let direct_ok = userptr_direct_leg(root, base);
    let (staged_ok, read_direct, read_bounce) = userptr_staging_legs(base);
    let (typed_ok, discard_ok) = userptr_typed_and_discard_legs(base);
    let (ro_rejected, hole_rejected) = userptr_fail_closed_leg(root, base);

    unmap_user_pages(root, base, 8);
    check!(direct_ok, "单页直射写: pin 计数 2→1 且 64B 落页");
    check!(staged_ok, "跨页暂存写: commit(8) 只写回前缀, 余下保持原值");
    check!(read_direct, "单页直射读应返回页内图案");
    check!(read_bounce, "跨页快照读应整段一致");
    check!(typed_ok, "UserRefMut<u64> 提交后可整字读回");
    check!(discard_ok, "未提交的写窗口不得改动用户内存");
    check!(ro_rejected, "只读页写窗口必须 fail-closed");
    check!(hole_rejected, "空洞 VA 读窗口必须 fail-closed");
    TestResult::Pass
}

/// 单页直射写腿: pin 期间帧计数 2, commit 退钉回 1, 64B 图案落页.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn userptr_direct_leg(root: u64, base: u64) -> bool {
    use crate::privileged::mm::PhysAddr;
    use crate::privileged::mm::copy_user::copy_from_user;
    use crate::privileged::mm::mechanism::vmm_get_physical_in_table;
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::userptr::UserWritePtr;

    let va = base + 0x100;
    let phys = vmm_get_physical_in_table(root, va);
    let mut pinned = 0u8;
    let mut unpinned = 0u8;
    let mut committed = false;
    if let Some(mut w) = UserWritePtr::checked_new(va as *mut u8, 64) {
        pinned = get_pmm().frame_ref_count(PhysAddr(phys));
        w.as_mut_slice().fill(0xA5);
        committed = w.commit(64);
        unpinned = get_pmm().frame_ref_count(PhysAddr(phys));
    }
    let mut back = [0u8; 64];
    committed
        && pinned == 2
        && unpinned == 1
        && copy_from_user(&mut back, va, 64) == Ok(64)
        && back.iter().all(|&b| b == 0xA5)
}

/// 跨页暂存腿: 3 页窗口 `commit(8)` 只写前缀; 读窗口单页直射/跨页快照各一.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn userptr_staging_legs(base: u64) -> (bool, bool, bool) {
    use crate::privileged::mm::copy_user::{copy_from_user, copy_to_user};
    use crate::privileged::userptr::{UserReadPtr, UserWritePtr};

    let span = 3 * 4096;
    let fill = alloc::vec![0x11u8; span];
    let prepared = copy_to_user(base, &fill, span) == Ok(span);
    let mut staged_len = 0usize;
    let mut staged_committed = false;
    if let Some(mut w) = UserWritePtr::checked_new(base as *mut u8, span) {
        let staged = w.as_mut_slice();
        staged_len = staged.len();
        staged[..8].copy_from_slice(b"KERNEL!!");
        staged_committed = w.commit(8);
    }
    let mut back = alloc::vec![0u8; span];
    let read_back = copy_from_user(&mut back, base, span) == Ok(span);
    let staged_ok = prepared
        && staged_len == span
        && staged_committed
        && read_back
        && &back[..8] == b"KERNEL!!"
        && back[8..].iter().all(|&b| b == 0x11);

    let mut pat = [0u8; 16];
    for (i, b) in pat.iter_mut().enumerate() {
        *b = u8::try_from(i % 241).expect("i % 241 < 256");
    }
    let placed = copy_to_user(base + 0x200, &pat, pat.len()) == Ok(16);
    let read_direct = placed
        && UserReadPtr::checked_new((base + 0x200) as *const u8, 16)
            .is_some_and(|r| r.as_slice() == &pat[..]);

    let mut pat3 = alloc::vec![0u8; span];
    for (i, b) in pat3.iter_mut().enumerate() {
        *b = u8::try_from(i % 241).expect("i % 241 < 256");
    }
    let placed3 = copy_to_user(base, &pat3, span) == Ok(span);
    let read_bounce = placed3
        && UserReadPtr::checked_new(base as *const u8, span)
            .is_some_and(|r| r.as_slice() == &pat3[..]);
    (staged_ok, read_direct, read_bounce)
}

/// typed 写窗口与未提交丢弃腿: `UserRefMut<u64>` 整字提交; 跨页写窗口
/// 改暂存后不 commit, 用户内存保持原值 (不泄漏堆残余).
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn userptr_typed_and_discard_legs(base: u64) -> (bool, bool) {
    use crate::privileged::mm::copy_user::{copy_from_user, copy_to_user};
    use crate::privileged::userptr::{UserRefMut, UserWritePtr};

    let slot = base + 0x3300;
    let mut committed = false;
    if let Some(mut out) = UserRefMut::<u64>::checked_new(slot as *mut u64) {
        *out.window_mut() = 0x1122_3344_5566_7788;
        committed = out.commit();
    }
    let mut raw = [0u8; 8];
    let typed_ok = committed
        && copy_from_user(&mut raw, slot, 8) == Ok(8)
        && u64::from_ne_bytes(raw) == 0x1122_3344_5566_7788;

    let keep = alloc::vec![0x33u8; 2 * 4096];
    let placed = copy_to_user(base + 0x6000, &keep, keep.len()) == Ok(2 * 4096);
    {
        if let Some(mut w) = UserWritePtr::checked_new((base + 0x6000) as *mut u8, 2 * 4096) {
            w.as_mut_slice().fill(0xFF);
            // 作用域结束即析构: 暂存丢弃, 只退钉/释放.
        }
    }
    let mut back = alloc::vec![0u8; 2 * 4096];
    let len = back.len();
    let discard_ok = placed
        && copy_from_user(&mut back, base + 0x6000, len) == Ok(2 * 4096)
        && back.iter().all(|&b| b == 0x33);
    (typed_ok, discard_ok)
}

/// fail-closed 腿: 只读页写窗口与空洞读窗口一律 `None`.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn userptr_fail_closed_leg(root: u64, base: u64) -> (bool, bool) {
    use crate::privileged::mm::mechanism::vmm_map_page_in_table;
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::userptr::{UserReadPtr, UserWritePtr};

    let ro_va = base + 0x8000;
    let Some(ro) = get_pmm().alloc_page() else {
        return (false, false);
    };
    vmm_map_page_in_table(
        root,
        ro_va,
        ro.as_u64(),
        (PageFlags::PRESENT | PageFlags::USER).bits(),
    );
    let ro_rejected = UserWritePtr::checked_new(ro_va as *mut u8, 16).is_none();
    let hole_rejected = UserReadPtr::checked_new(0x5_0000_0000 as *const u8, 16).is_none();
    unmap_user_pages(root, ro_va, 1);
    (ro_rejected, hole_rejected)
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_cow_isolation() -> TestResult {
    TestResult::Skip("COW 破页腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #72 (D-2 收口): COW 写前破页隔离 —— 手工造 fork 形态 (同帧双 leaf + 计数 2 +
/// COW 待破标), `copy_to_user` 必须在预检阶段破 COW: 写落新帧, 原 leaf 内容不变.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_cow_isolation() -> TestResult {
    use crate::privileged::mm::copy_user::{copy_from_user, copy_to_user};
    use crate::privileged::mm::mechanism::{vmm_get_physical_in_table, vmm_map_page_in_table};
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vmm::get_current_pml4;

    let root = get_current_pml4();
    check!(root != 0, "current pml4 解析失败");
    let base = 0x5_7000_0000u64;
    map_user_pages(root, base, 1);
    let old = vmm_get_physical_in_table(root, base);
    let parent_pat = [0x5Au8; 64];
    check!(
        copy_to_user(base, &parent_pat, 64) == Ok(64),
        "父侧预置图案写入失败"
    );

    // fork 语义: 父 leaf 置只读 (不改计数), 子 leaf 共享同帧后补一份持有者计数,
    // 再置 COW 待破标.
    let ro = (PageFlags::PRESENT | PageFlags::USER).bits();
    vmm_map_page_in_table(root, base, old, ro);
    vmm_map_page_in_table(root, base + PAGE_SIZE, old, ro);
    let shared = get_pmm().frame_inc(PhysAddr(old));
    let marked = get_pmm().frame_cow_mark(PhysAddr(old));
    check!(
        shared && marked,
        "COW 共享准备失败 (frame_inc / frame_cow_mark)"
    );
    check!(
        get_pmm().frame_ref_count(PhysAddr(old)) == 2,
        "共享后帧计数应为 2"
    );

    let payload = [0xC7u8; 64];
    let wrote = copy_to_user(base + PAGE_SIZE, &payload, 64) == Ok(64);
    let new = vmm_get_physical_in_table(root, base + PAGE_SIZE);
    let mut back_child = [0u8; 64];
    let mut back_parent = [0u8; 64];
    let read_child = copy_from_user(&mut back_child, base + PAGE_SIZE, 64) == Ok(64);
    let read_parent = copy_from_user(&mut back_parent, base, 64) == Ok(64);
    let counts = (
        get_pmm().frame_ref_count(PhysAddr(old)),
        get_pmm().frame_ref_count(PhysAddr(new)),
    );

    unmap_user_pages(root, base + PAGE_SIZE, 1);
    unmap_user_pages(root, base, 1);
    let after = (
        get_pmm().frame_ref_count(PhysAddr(old)),
        get_pmm().frame_ref_count(PhysAddr(new)),
    );
    check!(
        wrote && read_child && back_child == payload,
        "子侧写入应落新帧并可读回"
    );
    check!(new != old, "COW 必须复制到新帧");
    check!(
        read_parent && back_parent == parent_pat,
        "父侧不得被子写污染"
    );
    check!(counts == (1, 1), "破 COW 后旧帧归父、新帧归子各一份");
    check!(after == (0, 0), "拆除双 leaf 后两帧计数均应归零");
    TestResult::Pass
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_pinned_survives_unmap() -> TestResult {
    TestResult::Skip("pin 跨 unmap 腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #72 (D-2 收口): 并发 unmap 腿 —— 写窗口存活期间 unmap 该页, pin 必须兜住帧
/// (不被释放/复用), commit 退钉后计数归零. 这是 PA 生命周期契约的窗口侧实证.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_pinned_survives_unmap() -> TestResult {
    use crate::privileged::mm::mechanism::vmm_get_physical_in_table;
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vmm::get_current_pml4;
    use crate::privileged::userptr::UserWritePtr;

    let root = get_current_pml4();
    check!(root != 0, "current pml4 解析失败");
    let base = 0x5_7000_2000u64;
    map_user_pages(root, base, 1);
    let phys = PhysAddr(vmm_get_physical_in_table(root, base));

    let mut window = UserWritePtr::checked_new(base as *mut u8, 64);
    check!(window.is_some(), "写窗口构造失败");
    let pinned = get_pmm().frame_ref_count(phys);
    // 窗口仍存活时并发 unmap: 只注销映射份, pin 份保留 ⇒ 帧不得归还.
    unmap_user_pages(root, base, 1);
    let after_unmap = get_pmm().frame_ref_count(phys);

    // pin 期连续分配不得拿到该帧 (否则就是已释放帧被复用).
    let mut leaked = false;
    let mut held = alloc::vec::Vec::new();
    for _ in 0..8 {
        match get_pmm().alloc_page() {
            Some(frame) => {
                leaked |= frame == phys;
                held.push(frame);
            }
            None => break,
        }
    }
    for frame in held {
        if frame != phys {
            get_pmm().free_page(frame);
        }
    }

    let Some(mut w) = window.take() else {
        return TestResult::Fail("写窗口被意外回收");
    };
    w.as_mut_slice().fill(0xA5);
    let committed = w.commit(64);
    let final_count = get_pmm().frame_ref_count(phys);
    check!(pinned == 2, "窗口存活期帧计数应为 2 (映射份 + pin 份)");
    check!(after_unmap == 1, "unmap 后应只剩 pin 份");
    check!(!leaked, "pin 期帧不得被分配器复用");
    check!(committed && final_count == 0, "commit 退钉后计数归零");
    TestResult::Pass
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_frame_reuse_stress() -> TestResult {
    TestResult::Skip("帧复用压力腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #72 (D-2 收口): 页释放复用压力腿 —— 24 轮 map→窗口写→读回→unmap, 覆盖帧
/// 归还/重分配循环: 任一轮复用带来内容串扰或计数泄漏即红.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_frame_reuse_stress() -> TestResult {
    use crate::privileged::mm::copy_user::copy_from_user;
    use crate::privileged::mm::vmm::get_current_pml4;
    use crate::privileged::userptr::UserWritePtr;

    let root = get_current_pml4();
    check!(root != 0, "current pml4 解析失败");
    let base = 0x5_7000_4000u64;
    let mut ok = true;
    for round in 1u8..=24 {
        map_user_pages(root, base, 1);
        let mut pattern = [0u8; 64];
        pattern.fill(round.wrapping_mul(37) | 1);
        let mut committed = false;
        if let Some(mut w) = UserWritePtr::checked_new(base as *mut u8, 64) {
            w.as_mut_slice().copy_from_slice(&pattern);
            committed = w.commit(64);
        }
        let mut back = [0u8; 64];
        let read_ok = copy_from_user(&mut back, base, 64) == Ok(64) && back == pattern;
        unmap_user_pages(root, base, 1);
        ok &= committed && read_ok;
    }
    check!(ok, "帧复用循环出现内容串扰或写回失败");
    TestResult::Pass
}

/// host / aarch64 无本测试床 (fail-closed) -> 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_uaccess_perf_baseline() -> TestResult {
    TestResult::Skip("uaccess 性能基线腿为 x86_64 QEMU 专属, host/aarch64 跳过")
}

/// #72 (D-2 收口): uaccess 性能基线 —— 单页直射 vs 跨页逐页 pin 的**数量级**判据.
///
/// QEMU TCG 的绝对读数依赖宿主频率与负载, 故与 `perf_metric` 同口径只钉 ×10
/// 数量级 (只拦真劣化, 不把宿主抖动读成回归); 原始读数经 `[uaccess-perf]` 日志
/// 落档, 供跨轮次 eyeball 对比.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_uaccess_perf_baseline() -> TestResult {
    use crate::privileged::mm::copy_user::copy_to_user;
    use crate::privileged::mm::vmm::get_current_pml4;
    use crate::privileged::userptr::UserWritePtr;

    /// 采样窗口: 每形态 128 次, 单轮总测量窗约数十 ms.
    const N: u32 = 128;

    fn time_loop<F: FnMut() -> bool>(mut op: F, iters: u32) -> (u64, bool) {
        let start = crate::arch!(timestamp_serialized());
        let mut ok = true;
        for _ in 0..iters {
            ok &= op();
        }
        let end = crate::arch!(timestamp_serialized());
        ((end - start) / u64::from(iters), ok)
    }

    fn per_byte(cycles: u64, bytes: u64) -> u64 {
        core::cmp::max(cycles / bytes, 1)
    }

    let root = get_current_pml4();
    check!(root != 0, "current pml4 解析失败");
    let base = 0x5_8000_0000u64;
    map_user_pages(root, base, 3);
    let small = [0xA5u8; 64];
    let big = alloc::vec![0x5Au8; 3 * 4096];
    let blen = big.len();
    // 预热: 首次 pin 会拉起 walk 路径与 TLB 项.
    for _ in 0..16 {
        let _ = copy_to_user(base, &small, small.len());
        let _ = copy_to_user(base, &big, blen);
    }

    let (copy_direct, ok1) = time_loop(|| copy_to_user(base, &small, small.len()) == Ok(64), N);
    let (copy_paged, ok2) = time_loop(|| copy_to_user(base, &big, blen) == Ok(blen), N);
    let (win_direct, ok3) = time_loop(
        || {
            let Some(mut w) = UserWritePtr::checked_new(base as *mut u8, 64) else {
                return false;
            };
            w.as_mut_slice().fill(0xA5);
            w.commit(64)
        },
        N,
    );
    let (win_paged, ok4) = time_loop(
        || {
            let Some(mut w) = UserWritePtr::checked_new(base as *mut u8, blen) else {
                return false;
            };
            w.as_mut_slice().fill(0x5A);
            w.commit(blen)
        },
        N,
    );
    unmap_user_pages(root, base, 3);

    let pb = u64::try_from(blen).expect("blen 不超 u64");
    let pb_copy_d = per_byte(copy_direct, 64);
    let pb_copy_p = per_byte(copy_paged, pb);
    let pb_win_d = per_byte(win_direct, 64);
    let pb_win_p = per_byte(win_paged, pb);
    crate::klog_info!(
        Kernel,
        "[uaccess-perf] copy 64B={}cyc 12KiB={}cyc | window 64B={}cyc 12KiB={}cyc",
        copy_direct,
        copy_paged,
        win_direct,
        win_paged
    );
    check!(ok1 && ok2 && ok3 && ok4, "性能采样期间操作必须全部成功");
    check!(
        pb_copy_p <= pb_copy_d.saturating_mul(10),
        "copy 跨页每字节成本超过单页 10 倍 (数量级回归)"
    );
    check!(
        pb_win_p <= pb_win_d.saturating_mul(10),
        "窗口跨页每字节成本超过单页 10 倍 (数量级回归)"
    );
    TestResult::Pass
}

/// host 构建无 QEMU 测试床 (fail-closed) -> 跳过.
#[cfg(feature = "host-test")]
fn test_uaccess_pin_lifecycle() -> TestResult {
    TestResult::Skip("host-test 不运行 QEMU 单测")
}

/// #69 (D-2①): 页 pin 的 PA 生命周期契约 (`mm::pin`) ——
/// pin 后帧多一临时持有者且**拆除映射不归还** (unmap 只注销映射份), unpin
/// 归零后走统一延迟释放; 未映射 / 非用户叶子 / 只读页写 pin 一律 fail-closed.
#[cfg(not(feature = "host-test"))]
fn test_uaccess_pin_lifecycle() -> TestResult {
    use crate::privileged::mm::PhysAddr;
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;

    let base = crate::privileged::config::memory::USER_CODE_BASE;
    let pml4 = vmm_create_user_page_table();
    check!(pml4 != 0, "create_user_page_table failed");
    let Some(phys) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let raw = phys.as_u64();
    vmm_map_page_in_table(
        pml4,
        base,
        raw,
        (PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE).bits(),
    );
    // fail-closed 对照: 只读用户页拒绝写 pin; supervisor 页 (无 USER) 拒绝一切 pin;
    // 未映射位置拒绝 pin.
    let Some(ro) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    vmm_map_page_in_table(
        pml4,
        base + PAGE_SIZE,
        ro.as_u64(),
        (PageFlags::PRESENT | PageFlags::USER).bits(),
    );
    let Some(sup) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    vmm_map_page_in_table(
        pml4,
        base + 2 * PAGE_SIZE,
        sup.as_u64(),
        (PageFlags::PRESENT | PageFlags::WRITABLE).bits(),
    );
    check!(
        crate::privileged::mm::pin::pin_user_page_in(pml4, base + 2 * PAGE_SIZE, true).is_none(),
        "supervisor 页 (无 USER 位) 必须拒绝 pin"
    );
    check!(
        crate::privileged::mm::pin::pin_user_page_in(pml4, base + PAGE_SIZE, true).is_none(),
        "只读页必须拒绝写 pin"
    );
    let Some(ro_pin) = crate::privileged::mm::pin::pin_user_page_in(pml4, base + PAGE_SIZE, false)
    else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("只读页读 pin 应成功");
    };
    ro_pin.unpin();
    check!(
        crate::privileged::mm::pin::pin_user_page_in(pml4, base + 3 * PAGE_SIZE, true).is_none(),
        "未映射位置必须拒绝 pin"
    );
    // pin: 映射份 (alloc 归属) + pin 份 = 2
    let Some(pin) = crate::privileged::mm::pin::pin_user_page_in(pml4, base, true) else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("写 pin 应成功");
    };
    let pinned_ok = pin.phys().as_u64() == raw && pin.writable();
    let held_two = get_pmm().frame_ref_count(PhysAddr(raw)) == 2;
    // 拆除映射: unmap 注销映射份 -> 只剩 pin 份
    crate::privileged::mm::get_vmm().unmap_page_in_table(pml4, VirtAddr(base));
    let held_by_pin = get_pmm().frame_ref_count(PhysAddr(raw)) == 1;
    // pin 期内帧不归还: 重新分配不得拿到该帧
    let mut not_recycled = true;
    for _ in 0..8 {
        let Some(other) = get_pmm().alloc_page() else {
            not_recycled = false;
            break;
        };
        if other.as_u64() == raw {
            not_recycled = false;
        }
        get_pmm().free_page(other);
    }
    // unpin 归零 -> 统一延迟释放归还
    pin.unpin();
    let released = get_pmm().frame_ref_count(PhysAddr(raw)) == 0;
    crate::privileged::mm::get_vmm().unmap_page_in_table(pml4, VirtAddr(base + PAGE_SIZE));
    crate::privileged::mm::get_vmm().unmap_page_in_table(pml4, VirtAddr(base + 2 * PAGE_SIZE));
    // ro 是 USER leaf: unmap 即注销映射份并归零延迟释放, 不得再 free_page (双释放);
    // sup 无 USER 位, unmap 不动计数 (§8.1 规则 3 过滤), 其 alloc 份须自行归还.
    get_pmm().free_page(sup);
    vmm_destroy_page_table(pml4);
    check!(pinned_ok, "pin 应指向映射帧且可写");
    check!(held_two, "pin 后帧计数应为 2 (映射份 + pin 份)");
    check!(held_by_pin, "unmap 后帧计数应为 1 (仅剩 pin 份)");
    check!(not_recycled, "pin 期内帧不得被重新分配");
    check!(released, "unpin 归零后帧应进入统一延迟释放");
    TestResult::Pass
}

/// host-test 不运行 QEMU 单测.
#[cfg(feature = "host-test")]
fn test_uaccess_batch_write() -> TestResult {
    TestResult::Skip("host-test 不运行 QEMU 单测")
}

/// K-2: 批量 pin 写入 —— 目标页全部 pin 后才写, 跨页/跨 2 MiB 边界可写,
/// 任一页只读则返回 false 且已 pin 页零写入.
#[cfg(not(feature = "host-test"))]
fn test_uaccess_batch_write() -> TestResult {
    use crate::privileged::mm::PhysAddr;
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::proc::user_proc::raw;

    let base = crate::privileged::config::memory::USER_CODE_BASE;
    let pml4 = vmm_create_user_page_table();
    check!(pml4 != 0, "create_user_page_table failed");
    let Some(p0) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let Some(p1) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let Some(ro) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let cross_lo = base + 2 * 1024 * 1024 - PAGE_SIZE;
    let cross_hi = base + 2 * 1024 * 1024;
    let Some(c0) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let Some(c1) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(pml4);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let map = |va: u64, page: PhysAddr, flags: u64| {
        vmm_map_page_in_table(pml4, va, page.as_u64(), flags);
    };
    let rw = (PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE).bits();
    let ro_flags = (PageFlags::PRESENT | PageFlags::USER).bits();
    map(base, p0, rw);
    map(base + PAGE_SIZE, p1, rw);
    map(base + 2 * PAGE_SIZE, ro, ro_flags);
    map(cross_lo, c0, rw);
    map(cross_hi, c1, rw);
    let read_at = |page: PhysAddr, off: usize| -> u8 {
        // SAFETY: 页来自 pmm alloc_page, 直射区别名覆盖整页; off < PAGE_SIZE.
        unsafe { core::ptr::read(page.to_virt().0.wrapping_add(off as u64) as *const u8) }
    };
    // SAFETY: p1 来自 pmm alloc_page, 直射区别名覆盖整页; 只清零 p1 供失败零写断言.
    unsafe {
        core::ptr::write_bytes(
            p1.to_virt().0 as *mut u8,
            0,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE),
        );
    }

    let cross_page = [0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
    let ok_cross = raw::write_user_bytes_in_table(
        pml4,
        crate::privileged::glue::usize_from_u64(base + PAGE_SIZE - 4),
        &cross_page,
    );
    let p0_last = read_at(p0, 4092);
    let p1_first = read_at(p1, 0);

    let cross_2m = [0xAAu8; 8];
    let ok_2m = raw::write_user_bytes_in_table(
        pml4,
        crate::privileged::glue::usize_from_u64(cross_lo + PAGE_SIZE - 4),
        &cross_2m,
    );
    let c0_last = read_at(c0, 4092);
    let c1_first = read_at(c1, 0);

    // 失败零写入: 起点跨 p1 与只读 p2; p1 已 pin 成功, p2 只读 pin 失败.
    let before = read_at(p1, 4092);
    let fail_data = [0xEEu8; 8];
    let fail = raw::write_user_bytes_in_table(
        pml4,
        crate::privileged::glue::usize_from_u64(base + 2 * PAGE_SIZE - 4),
        &fail_data,
    );
    let after = read_at(p1, 4092);

    // unmap -> pin 失败侧: 映射已拆除时批量写必须 EFAULT, 不得直写残留 PA.
    crate::privileged::mm::get_vmm().unmap_page_in_table(pml4, VirtAddr(base + PAGE_SIZE));
    let unmapped = raw::write_user_bytes_in_table(
        pml4,
        crate::privileged::glue::usize_from_u64(base + PAGE_SIZE),
        &fail_data,
    );

    vmm_destroy_page_table(pml4);
    check!(ok_cross, "跨页批量写应成功");
    check!(
        p0_last == 0x11 && p1_first == 0x55,
        "跨页字节应落在两页正确偏移"
    );
    check!(ok_2m, "跨 2 MiB 边界批量写应成功");
    check!(
        c0_last == 0xAA && c1_first == 0xAA,
        "跨 2 MiB 字节应落在两页正确偏移"
    );
    check!(!fail, "只读目标页必须让批量写失败");
    check!(
        before == 0 && after == 0,
        "失败路径不得留下半写 (已 pin 的 p1 也必须原样)"
    );
    check!(!unmapped, "已 unmap 的目标页必须让批量写失败");
    TestResult::Pass
}

/// host / aarch64 无 x86_64 全局内核根 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_global_root_low_identity_retired() -> TestResult {
    TestResult::Skip("全局内核根为 x86_64 专属 (K-1e), host/aarch64 跳过")
}

/// host / aarch64 无 x86_64 用户根页表 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_user_root_low_half_empty() -> TestResult {
    TestResult::Skip("x86_64 用户根页表为专属 (K-1e), host/aarch64 跳过")
}

/// K-1e: 新建用户根的低半区必须为空 (只允许后续按需装入用户页).
///
/// **判别力**: 若 `create_user_page_table` 重新引入内核镜像恒等 / 旧链接别名 /
/// AP trampoline 低半区副本, 对应 VA 翻译非 0 即变红. 入口面只允许高半区固定
/// VA (`ENTRY_AREA_BASE`), 不得回流到低半区.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_user_root_low_half_empty() -> TestResult {
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_get_physical_in_table,
    };

    let user = vmm_create_user_page_table();
    check!(user != 0, "create_user_page_table 应成功");
    for va in [0x1000u64, 0x8000, 0x0010_0000, 0x0040_0000, 0x3FFF_0000] {
        check!(
            vmm_get_physical_in_table(user, va) == 0,
            "K-1e 后新建用户根低半区必须为空 (va={va:#X})"
        );
    }
    vmm_destroy_page_table(user);
    TestResult::Pass
}

/// K-1e: runtime 全局根低半区内核镜像恒等必须退役，只保留 AP trampoline 页.
///
/// **判别力**: 若 0x8000（SIPI trampoline 实模式取指页）丢失，AP 上线即红；
/// 若 0x1000 / 内核 LMA / 用户代码窗 / 4GiB 顶端仍有恒等，说明低半区清零
/// 漏项。高半区 `KERNEL_BASE + 0x100000` 必须仍可翻译，证明只清了低半区。
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_global_root_low_identity_retired() -> TestResult {
    use crate::privileged::mm::KERNEL_BASE;
    use crate::privileged::mm::mechanism::vmm_get_physical_in_table;
    use crate::privileged::mm::vmm::get_kernel_pml4;

    let global = get_kernel_pml4();
    check!(global != 0, "KERNEL_PML4 未初始化");
    check!(
        vmm_get_physical_in_table(global, crate::privileged::mm::BOOT_TRAMPOLINE_BASE)
            == crate::privileged::mm::BOOT_TRAMPOLINE_BASE,
        "AP SIPI trampoline 0x8000 必须保留恒等映射"
    );
    for va in [
        0x1000u64,
        0x0010_0000,
        0x0040_0000,
        0x3FFF_0000,
        0x4000_0000,
        0x8000_0000,
        0xC000_0000,
    ] {
        check!(
            vmm_get_physical_in_table(global, va) == 0,
            "K-1e 后全局根低半区不得再映射内核恒等 (va={va:#X})"
        );
    }
    check!(
        vmm_get_physical_in_table(global, KERNEL_BASE + 0x0010_0000) == 0x0010_0000,
        "K-1e 只清低半区，高半区内核映像直射别名必须仍在"
    );
    TestResult::Pass
}

/// host / aarch64 无 x86_64 `.bootbss` 静态页表 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_boot_low_identity_pd_tables_zeroed() -> TestResult {
    TestResult::Skip("静态 boot 低半区 PD 为 x86_64 专属 (K-1f 补), host/aarch64 跳过")
}

/// K-1f 补: K-1e 解除引用的 `pd_low2..pd_low4` 三页必须物理清零.
///
/// **判别力**: 若清零未调用/写错地址/漏页，直射区读回非零字节即变红；
/// 活跃根页 (`pml4`/`pdpt_low`/`pd_low`/`pd_high*`) 不在清零范围内，误清会
/// 在清零当刻自毁地址空间，QEMU 无法进入测试.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_boot_low_identity_pd_tables_zeroed() -> TestResult {
    check!(
        crate::privileged::mm::boot_low_identity_pd_tables_zeroed(),
        "K-1f 补后 pd_low2..pd_low4 三页孤儿 PD 必须全零"
    );
    TestResult::Pass
}

/// host / aarch64 无 x86_64 全局内核根 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_global_root_ap_gdt_head_visible() -> TestResult {
    TestResult::Skip("全局内核根/入口区为 x86_64 专属 (K-1d), host/aarch64 跳过")
}

/// K-1d: AP 入口区必须在全局根与每个用户根按同一固定 VA 可见.
///
/// **判别力**: 若 AP 入口区仍走低半区物理布局, 固定 VA 翻译为 0 即变红；
/// 若用户根只映射 BSP 入口区, AP 槽位断言变红.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_global_root_ap_gdt_head_visible() -> TestResult {
    use crate::privileged::arch::x86_64::gdt::{
        alloc_ap_gdt, entry_area_phys, entry_area_ready, entry_area_va,
    };
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_get_physical_in_table,
    };
    use crate::privileged::mm::vmm::get_kernel_pml4;

    let global = get_kernel_pml4();
    check!(global != 0, "KERNEL_PML4 未初始化");
    let new_cpu = crate::privileged::smp::get_cpu_count().max(1);
    if new_cpu as usize >= crate::privileged::config::MAX_CPUS {
        return TestResult::Skip("CPU 槽位耗尽, 无法构造 AP 入口区");
    }

    // 先建用户根, 再分配 AP 入口区: 覆盖热插拔路径对**现存**用户根的补映射.
    let existing_user = vmm_create_user_page_table();
    check!(existing_user != 0, "create_user_page_table 应成功");
    if !alloc_ap_gdt(new_cpu) {
        vmm_destroy_page_table(existing_user);
        return TestResult::Fail("alloc_ap_gdt failed");
    }
    check!(entry_area_ready(new_cpu), "AP entry area 必须就绪");
    let va = entry_area_va(new_cpu);
    let pa = entry_area_phys(new_cpu);
    check!(
        vmm_get_physical_in_table(global, va) == pa,
        "AP entry area 必须在全局内核根按固定 VA 可见 (K-1d)"
    );
    check!(
        vmm_get_physical_in_table(existing_user, va) == pa,
        "AP 热插拔必须补映射进现存用户根 (K-1d)"
    );

    // 入口栈是 `AlignedStack`，栈顶页对齐；用户根映射 `top - PAGE_SIZE` 一页，
    // 供 TSS.RSP0 在切内核页表前接收用户态硬件帧。
    let entry_top = crate::privileged::arch::x86_64::gdt::entry_stack_top_virt(new_cpu);
    let entry_page = entry_top - crate::privileged::mm::PAGE_SIZE;
    check!(
        vmm_get_physical_in_table(existing_user, entry_page) == pa + (entry_page - va),
        "entry stack 栈顶页必须按 top-PAGE_SIZE 映射 (K-1d/B)"
    );

    let new_user = vmm_create_user_page_table();
    check!(new_user != 0, "create_user_page_table 应成功");
    check!(
        vmm_get_physical_in_table(new_user, va) == pa,
        "AP entry area 必须映射进新建用户根 (K-1d)"
    );
    vmm_destroy_page_table(new_user);
    vmm_destroy_page_table(existing_user);
    TestResult::Pass
}

/// host / aarch64 无 x86_64 入口区 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_entry_area_owns_gdt_and_stacks() -> TestResult {
    TestResult::Skip("per-CPU entry area 为 x86_64 专属 (K-1d), host/aarch64 跳过")
}

/// K-1d: BSP 的 GDT/TSS/entry stack/IST/trampoline 必须全部落在入口区槽位内.
///
/// **判别力**: 若任一结构仍指向内核静态区或低半区, 地址区间断言即变红.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_entry_area_owns_gdt_and_stacks() -> TestResult {
    use crate::privileged::arch::x86_64::gdt::{
        ENTRY_AREA_STRIDE, entry_area_va, entry_stack_top_virt, get_gdt_ptr, get_tss_mut,
        ist_tops_virt, trampoline_top_virt,
    };

    let start = entry_area_va(0);
    let end = start + ENTRY_AREA_STRIDE;
    let in_area = |addr: u64| addr > start && addr <= end;

    let gdt_base = get_gdt_ptr().base;
    check!(
        gdt_base >= start && gdt_base < end,
        "BSP GDTR.BASE 必须在入口区槽位内 (K-1d)"
    );
    // SAFETY: 测试运行在 boot 后单核上下文, 仅读取本核 TSS 地址, 不修改.
    let tss_ref = unsafe { get_tss_mut() };
    let tss = core::ptr::from_ref(tss_ref) as u64;
    check!(in_area(tss), "BSP TSS 必须位于入口区槽位内 (K-1d)");
    check!(
        in_area(entry_stack_top_virt(0)),
        "BSP entry stack 栈顶必须在入口区槽位内 (K-1d/B)"
    );
    check!(
        tss_ref.get_kernel_stack() == entry_stack_top_virt(0),
        "BSP TSS.RSP0 必须固定指向 entry stack 栈顶 (B)"
    );
    check!(
        tss_ref.get_kernel_stack() & (crate::privileged::mm::PAGE_SIZE - 1) == 0,
        "BSP TSS.RSP0 必须页对齐 (B)"
    );
    for top in &ist_tops_virt(0) {
        check!(
            *top > start && *top <= end,
            "BSP IST 栈顶必须在入口区槽位内 (K-1d)"
        );
    }
    check!(
        in_area(trampoline_top_virt(0)),
        "BSP KPTI trampoline 栈顶必须在入口区槽位内 (K-1d)"
    );
    TestResult::Pass
}

/// host / aarch64 无 x86_64 全局内核根 → 跳过.
#[cfg(not(all(target_arch = "x86_64", not(feature = "host-test"))))]
fn test_cow_child_shares_user_root_only() -> TestResult {
    TestResult::Skip("全局内核根为 x86_64 专属 (K-1c), host/aarch64 跳过")
}

/// K-1c: COW 子进程只建独立用户根并共享 COW 帧; 全局内核根不镜像该帧.
///
/// **判别力**: 若子进程误共享父用户根, `child != parent` 变红; 若全局根镜像
/// 用户帧, `global_sees_user` 变红.
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
fn test_cow_child_shares_user_root_only() -> TestResult {
    use crate::privileged::mm::cow::clone_user_page_table_cow;
    use crate::privileged::mm::mechanism::{
        vmm_create_user_page_table, vmm_destroy_page_table, vmm_get_physical_in_table,
        vmm_map_page_in_table,
    };
    use crate::privileged::mm::pmm::get_pmm;
    use crate::privileged::mm::vmm::get_kernel_pml4;

    let va = user_test_va();
    check!(
        va != 0 && va < crate::privileged::mm::HUGE_PAGE_1G_SIZE,
        "测试地址必须落在首个 1GiB 用户段 (PDPT 槽 0)"
    );
    let global = get_kernel_pml4();
    check!(global != 0, "KERNEL_PML4 未初始化");

    let parent = vmm_create_user_page_table();
    check!(parent != 0, "create_user_page_table failed");
    let Some(phys) = get_pmm().alloc_page() else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("pmm alloc_page failed");
    };
    let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
    vmm_map_page_in_table(parent, va, phys.as_u64(), flags.bits());

    let Some(child) = clone_user_page_table_cow(parent) else {
        vmm_destroy_page_table(parent);
        return TestResult::Fail("clone_user_page_table_cow failed");
    };

    let distinct = child != parent;
    let parent_maps = vmm_get_physical_in_table(parent, va) == phys.as_u64();
    let child_maps = vmm_get_physical_in_table(child, va) == phys.as_u64();
    let global_maps = vmm_get_physical_in_table(global, va) == phys.as_u64();

    vmm_destroy_page_table(child);
    vmm_destroy_page_table(parent);

    check!(distinct, "COW 子进程必须拥有独立用户根表帧");
    check!(parent_maps, "父用户根表应看到 COW 共享帧");
    check!(child_maps, "子用户根表应看到 COW 共享帧");
    check!(!global_maps, "全局内核根不得镜像 COW 共享帧 (K-1c)");
    TestResult::Pass
}

/// 用户 VA 下界必须恒等于用户 ELF 装载基址 (双架构同口径).
///
/// **判别力**: D-1 (缩窗+护栏) 起用户 VA 布局不再与内核体积联动 —— kview 低半区
/// 恒等窗收敛为内核映像窗并配越界 fail-closed 护栏; 若下界回退成随 `kernel_end`
/// 漂移的旧口径, 本用例立即变红. 纯函数契约, host/QEMU/双架构皆可跑.
fn test_user_va_lower_bound_is_user_code_base() -> TestResult {
    let floor = crate::privileged::mm::user_va_lower_bound();
    check!(
        floor == crate::privileged::config::memory::USER_CODE_BASE,
        "user_va_lower_bound 必须恒等于 USER_CODE_BASE (D-1 收敛)"
    );
    TestResult::Pass
}

/// 用户 1GiB 大页安装面必须 fail-closed 拒绝 (D-1 裁定 C: 拒绝, 不引入大页池).
///
/// **判别力**: 零用户镜像不等于放开大页安装面; 4K 粒度安装路径若静默接受
/// PDPT[0] 级 1GiB 叶, 会绕过既定的独立大页池路线. 判据为纯关联函数, host 可测.
#[cfg(target_arch = "x86_64")]
fn test_reject_user_1g_huge() -> TestResult {
    use crate::privileged::mm::{PageSize, VirtAddr, Vmm};

    check!(
        Vmm::reject_user_1g_huge(VirtAddr(0x400_0000), PageSize::Size1G).is_err(),
        "用户半区 1GiB 大页必须 fail-closed 拒绝"
    );
    check!(
        Vmm::reject_user_1g_huge(VirtAddr(0xFFFF_8000_0000_0000), PageSize::Size1G).is_ok(),
        "内核半区 1GiB 大页不得误杀 (直射区大页是合法内核映射)"
    );
    check!(
        Vmm::reject_user_1g_huge(VirtAddr(0x400_0000), PageSize::Size2M).is_ok(),
        "用户 2MiB 大页不受此限"
    );
    check!(
        Vmm::reject_user_1g_huge(VirtAddr(0x1000), PageSize::Size4K).is_ok(),
        "用户 4KiB 页不受此限"
    );
    TestResult::Pass
}

/// aarch64 无 x86_64 全局根 (EL1 视图直接镜像块描述符, 1GiB 块合法) → 跳过.
#[cfg(not(target_arch = "x86_64"))]
fn test_reject_user_1g_huge() -> TestResult {
    TestResult::Skip("1GiB 拒绝为 x86_64 全局根语义 (D-1), aarch64 跳过")
}

/// 注册 pcache 注销与范围批量测试 (独立函数避免 `register_mm_tests` 超过行数门禁).
fn register_mm_pcache_tests(r: &crate::privileged::tests::TestRunner) {
    r.register(
        "mm::pcache",
        "ref_count_matches_mapping_matrix",
        test_pcache_ref_count_matches_mapping_matrix,
    );
    r.register(
        "mm::pcache",
        "release_requires_actual_holding",
        test_pcache_release_requires_actual_holding,
    );
    r.register(
        "mm::pcache",
        "release_range_for_va",
        test_pcache_release_range_for_va,
    );
    r.register(
        "mm::pcache",
        "stale_leaf_replacement_releases_old_frame",
        test_pcache_stale_leaf_replacement_releases_old_frame,
    );
    r.register(
        "mm::pcache",
        "close_fd_keeps_mapped_entry",
        test_pcache_close_fd_keeps_mapped_entry,
    );
}

/// 注册 TM-3 TLB 活跃核集合测试 (独立函数避免 `register_mm_tests` 超过行数门禁).
fn register_tlb_active_mm_tests(r: &crate::privileged::tests::TestRunner) {
    r.register(
        "mm::tlb_active",
        "root_registry",
        test_tlb_active_root_registry,
    );
    r.register(
        "mm::tlb_active",
        "targeted_smp",
        test_tlb_targeted_shootdown_smp,
    );
    r.register(
        "mm::vma_current",
        "follows_task",
        test_current_mm_follows_current_task,
    );
}

pub fn register_mm_tests() {
    let r = runner();
    register_tlb_active_mm_tests(r);
    register_mm_pcache_tests(r);
    register_tests_inner! { r:
        "mm::phys_addr": {
            "basic": test_phys_addr,
        },
        "mm::virt_addr": {
            "basic": test_virt_addr,
        },
        "mm::page_size": {
            "basic": test_page_size,
        },
        "mm::pte": {
            "basic": test_page_table_entry,
        },
        "mm::page_flags": {
            "basic": test_page_flags,
        },
        "mm::memory_info": {
            "default": test_memory_info,
        },
        "mm::addr": {
            "translation": test_address_translation,
            "page_index": test_page_index_helpers,
        },
        "mm::numa": {
            "vma_policy": test_vma_numa_policy,
            "linux_mode": test_numa_policy_linux_mode,
        },
        "mm::vmm": {
            "count_present_user_pages": test_count_present_user_pages,
            "destroy_batches_leaf_frames": test_destroy_page_table_batches_leaf_frames,
        },
        "mm::global_root": {
            "user_root_slot_511_retired": test_user_root_slot_511_retired,
            "global_root_no_user_mirror": test_global_root_no_user_mirror,
            "global_root_low_identity_retired": test_global_root_low_identity_retired,
            "boot_low_identity_pd_tables_zeroed": test_boot_low_identity_pd_tables_zeroed,
            "user_root_low_half_empty": test_user_root_low_half_empty,
            "global_root_ap_gdt_head_visible": test_global_root_ap_gdt_head_visible,
            "entry_area_owns_gdt_and_stacks": test_entry_area_owns_gdt_and_stacks,
            "cow_child_shares_user_root_only": test_cow_child_shares_user_root_only,
            "user_va_lower_bound_is_user_code_base": test_user_va_lower_bound_is_user_code_base,
            "reject_user_1g_huge": test_reject_user_1g_huge,
        },
        "mm::uaccess_pin": {
            "lifecycle": test_uaccess_pin_lifecycle,
            "batch_write": test_uaccess_batch_write,
        },
        "mm::uaccess_userptr": {
            "window": test_uaccess_userptr_window,
        },
        "mm::uaccess_copy": {
            "cross_boundary": test_uaccess_copy_cross_boundary,
            "fail_closed": test_uaccess_copy_fail_closed,
        },
        "mm::uaccess_matrix": {
            "cow_isolation": test_uaccess_cow_isolation,
            "pinned_survives_unmap": test_uaccess_pinned_survives_unmap,
            "frame_reuse_stress": test_uaccess_frame_reuse_stress,
            "perf_baseline": test_uaccess_perf_baseline,
        },
        "mm::cow": {
            "child_write_isolated_from_parent": test_cow_child_write_isolated_from_parent,
            "shared_mapping_skips_cow": test_cow_shared_mapping_skips_cow,
            "shared_file_mapping_retains_pcache": test_cow_shared_file_mapping_retains_pcache,
            "private_file_mapping_keeps_pcache_on_cow":
                test_cow_private_file_mapping_keeps_pcache_on_cow,
            "shared_frame_survives_owner_exit": test_cow_shared_frame_survives_owner_exit,
            "unique_mapping_fault_reuses_frame": test_cow_unique_mapping_fault_reuses_frame,
        },
        "mm::vma_teardown": {
            "remove_range_targets_user_table": test_remove_range_targets_user_table,
            "mprotect_targets_user_table": test_mprotect_targets_user_table,
            "range_unmap_spans_2mb_boundary": test_range_unmap_spans_2mb_boundary,
            "range_protect_spans_2mb_boundary": test_range_protect_spans_2mb_boundary,
            "fork_mm_independent_descriptor": test_fork_mm_independent_descriptor,
        },
        "mm::asid_aarch64": {
            "allocation_isolation": test_asid_allocation_isolation,
            "cow_child_independent": test_asid_cow_child_independent,
            "rollover_preserves_active": test_asid_rollover_preserves_active,
        },
        "mm::frame": {
            "handle_clone_drop_pairing": test_frame_handle_clone_drop_pairing,
            "dma_buffer_raii_release": test_frame_dma_buffer_raii_release,
        },
        "mm::uffd": {
            "lifecycle": test_uffd_instance_lifecycle,
            "arg_validation": test_uffd_register_arg_validation,
            "fault_flow": test_uffd_register_and_fault_flow,
        },
    }
}
