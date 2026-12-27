//! `AArch64` 用户地址空间 ASID 注册表与作用域 TLB 失效（TM-2）.
//!
//! 设计口径（对齐 `docs/plan/tlb-mm-root-project.md` TM-2）:
//! - 每份**用户页表根**（TTBR0 真用户根）分配一个非零 ASID（1..=254；255 保留给
//!   KPTI trampoline 的 TTBR1，避免用户 `aside1is` 误刷 trampoline 表）.
//! - `TCR_EL1.A1 = 1` 后，TTBR0 翻译取 TTBR0_EL1[55:48] 的 ASID，TTBR1 翻译取
//!   TTBR1_EL1[55:48] 的 ASID；内核高半区使用 ASID 0，trampoline 表使用 255.
//! - 同根重复登记返回既有 ASID；ASID 复用前执行该 ASID 的全量失效
//!   （`tlbi aside1is`），防止旧地址空间残留在共享 TLB 中.
//! - 8-bit 表满时执行代际 rollover：全局 `tlbi vmalle1is` + 清空注册表，但保留
//!   各核 `ACTIVE_ROOTS` 中正在使用的根（升代后仍生效），其余根的 ASID 被丢弃，
//!   待调度器下次切到该根时经 [`activate_root_for_cpu`] 惰性重新分配.
//! - 16-bit ASID 升级路径：位宽、移位、槽位数与掩码集中在本模块常量；届时按
//!   `ID_AA64MMFR0_EL1.ASIDBits` 探测并置 `TCR_EL1.AS=1`，把表改为动态/更大
//!   容量即可，调用方（VMM / KPTI / 调度器）无需改接口.

#![cfg(target_arch = "aarch64")]

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crate::privileged::config::MAX_CPUS;
use crate::privileged::sync::{IrqSaveFlags, disable_interrupts, restore_interrupts};

/// ASID 字段在 TTBR 中的起始位（`TTBRx_EL1[63:48]`）.
pub(crate) const ASID_SHIFT: u32 = 48;

/// 8-bit ASID 在 TTBR 中的有效掩码（bits [55:48]）.
pub(crate) const ASID_TAG_MASK: u64 = 0x00FF_0000_0000_0000;

/// TTBR 输出地址掩码（bits [47:12]）.
pub(crate) const TTBR_BADDR_MASK: u64 = 0x0000_FFFF_FFFF_F000;

/// KPTI trampoline TTBR1 保留 ASID；不与用户 ASID 池重叠.
pub(crate) const TRAMP_ASID: u32 = 255;

/// 注册表槽位数（含 0 与保留 255）.
const ASID_SLOTS: usize = 256;
const USER_ASID_FIRST: usize = 1;
const USER_ASID_LAST: usize = 254;
const USER_ASID_FIRST_U32: u32 = 1;
const USER_ASID_LAST_U32: u32 = 254;

/// ASID -> 用户页表根物理地址（0 表示空闲）. 仅在持 `ASID_LOCK` 时读写.
static ASID_OWNERS: [AtomicU64; ASID_SLOTS] = [const { AtomicU64::new(0) }; ASID_SLOTS];

/// 各核当前正在使用的用户根与 ASID（按 `current_cpu_index() % MAX_CPUS` 索引）.
static ACTIVE_ROOTS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];
static ACTIVE_ASIDS: [AtomicU32; MAX_CPUS] = [const { AtomicU32::new(0) }; MAX_CPUS];

/// 代际计数：每次 rollover 递增；仅作诊断与测试判据.
static GENERATION: AtomicU64 = AtomicU64::new(0);

static ASID_LOCK: AtomicBool = AtomicBool::new(false);

#[cfg(debug_assertions)]
static ASID_LOCK_RECURSIVE: AtomicBool = AtomicBool::new(false);

/// 获取 ASID 注册表锁（关中断 + CAS 自旋）；锁序要求：若同时持 `VMM_LOCK`,
/// 必须先取得 `VMM_LOCK` 再取得本锁，反向路径禁止.
fn lock_asid() -> IrqSaveFlags {
    let flags = disable_interrupts();
    while ASID_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        core::hint::spin_loop();
    }
    #[cfg(debug_assertions)]
    assert!(
        !ASID_LOCK_RECURSIVE.swap(true, Ordering::Relaxed),
        "ASID_LOCK: recursive acquisition detected (deadlock)"
    );
    flags
}

/// 释放 ASID 注册表锁并恢复进入前的中断状态.
fn unlock_asid(flags: IrqSaveFlags) {
    #[cfg(debug_assertions)]
    ASID_LOCK_RECURSIVE.store(false, Ordering::Release);
    ASID_LOCK.store(false, Ordering::Release);
    restore_interrupts(flags);
}

/// 把用户页表根物理地址与 ASID 打包为可写入 `TTBR0_EL1` 的值.
#[inline]
pub(crate) fn pack_ttbr(root: u64, asid: u32) -> u64 {
    (root & TTBR_BADDR_MASK) | ((u64::from(asid) << ASID_SHIFT) & ASID_TAG_MASK)
}

/// 从 `TTBRx_EL1` 原始值中剥离 ASID tag，返回页表根物理地址.
#[inline]
pub(crate) fn strip_ttbr_address(ttbr: u64) -> u64 {
    ttbr & TTBR_BADDR_MASK
}

/// 在已持锁状态下查找 root 的 ASID.
fn find_asid_locked(root: u64) -> Option<u32> {
    if root == 0 {
        return None;
    }
    for (asid, owner) in ASID_OWNERS
        .iter()
        .enumerate()
        .take(USER_ASID_LAST + 1)
        .skip(USER_ASID_FIRST)
    {
        if owner.load(Ordering::Acquire) == root {
            return u32::try_from(asid).ok();
        }
    }
    None
}

/// 在已持锁状态下找空闲 ASID 槽.
fn find_free_locked() -> Option<usize> {
    (USER_ASID_FIRST..=USER_ASID_LAST).find(|&asid| ASID_OWNERS[asid].load(Ordering::Acquire) == 0)
}

/// 对指定 ASID 做全地址范围的 TLB 失效（Inner-Shareable 广播）.
pub(crate) fn flush_asid(asid: u32) {
    let operand = (u64::from(asid) & 0xFF) << ASID_SHIFT;
    // SAFETY: 标准 ASID 作用域 TLBI 序列；`aside1is` 广播到 inner-shareable 域，
    // 操作数高 16 位为 ASID、其余位保留为 0（ARM ARM TLBI ASIDE1IS）.
    unsafe {
        core::arch::asm!(
            "dsb ishst",
            "tlbi aside1is, {}",
            "dsb ish",
            "isb",
            in(reg) operand,
        );
    }
}

/// 对指定 ASID 的单个虚拟页做 TLB 失效（Inner-Shareable 广播）.
pub(crate) fn flush_page_asid(asid: u32, vaddr: u64) {
    let operand = ((u64::from(asid) & 0xFF) << ASID_SHIFT) | ((vaddr >> 12) & 0x0FFF_FFFF_FFFF);
    // SAFETY: 标准 ASID+VA TLBI 序列；`vae1is` 操作数为 ASID[63:48] | VA[43:0]，
    // 48-bit VA 右移 12 后落在低 36 位.
    unsafe {
        core::arch::asm!(
            "dsb ishst",
            "tlbi vae1is, {}",
            "dsb ish",
            "isb",
            in(reg) operand,
        );
    }
}

/// 全局 TLB 失效（Inner-Shareable 广播），用于 8-bit ASID 表满后的代际 rollover.
pub(crate) fn flush_all_tlb() {
    // SAFETY: 标准全量 TLB 失效序列；`vmalle1is` 广播到 inner-shareable 域.
    unsafe {
        core::arch::asm!("dsb ishst", "tlbi vmalle1is", "dsb ish", "isb");
    }
}

/// 代际 rollover：全局失效后清空注册表，并保留各核正在使用的根映射.
fn rollover_locked() {
    // 先在 ASID 锁内收集活跃项；各核切换路径修改活跃项也持本锁，快照一致.
    let mut retained = [(0u64, 0u32); MAX_CPUS];
    for cpu in 0..MAX_CPUS {
        let root = ACTIVE_ROOTS[cpu].load(Ordering::Acquire);
        let asid = ACTIVE_ASIDS[cpu].load(Ordering::Acquire);
        if root != 0 && (USER_ASID_FIRST_U32..=USER_ASID_LAST_U32).contains(&asid) {
            retained[cpu] = (root, asid);
        }
    }

    // 全局失效必须在释放旧 ASID 槽之前完成：否则新根复用旧 ASID 时可能命中
    // 尚在其他核 TLB 中的旧翻译.
    flush_all_tlb();
    for owner in ASID_OWNERS
        .iter()
        .take(USER_ASID_LAST + 1)
        .skip(USER_ASID_FIRST)
    {
        owner.store(0, Ordering::Release);
    }
    for &(root, asid) in retained.iter().take(MAX_CPUS) {
        if root != 0
            && let Ok(idx) = usize::try_from(asid)
            && (USER_ASID_FIRST..=USER_ASID_LAST).contains(&idx)
        {
            ASID_OWNERS[idx].store(root, Ordering::Release);
        }
    }
    GENERATION.fetch_add(1, Ordering::Release);
}

/// 在已持锁状态下为 root 取既有 ASID，或在空闲/rollover 后分配新 ASID.
fn ensure_asid_locked(root: u64) -> Option<u32> {
    if root == 0 {
        return None;
    }
    if let Some(asid) = find_asid_locked(root) {
        return Some(asid);
    }
    if let Some(asid) = find_free_locked() {
        let packed = u32::try_from(asid).ok()?;
        // ASID 复用前先做该 ASID 的全量失效，保证旧地址空间不残留.
        flush_asid(packed);
        ASID_OWNERS[asid].store(root, Ordering::Release);
        return Some(packed);
    }
    rollover_locked();
    let asid = find_free_locked()?;
    let packed = u32::try_from(asid).ok()?;
    // rollover 已做全局失效，但保留项可能保留旧 tag；新槽本身不会再残留，
    // 仍统一做一次目标 ASID 失效，保持"分配前必失效"的不变式.
    flush_asid(packed);
    ASID_OWNERS[asid].store(root, Ordering::Release);
    Some(packed)
}

/// 为用户页表根登记 ASID（已登记则返回既有值；失败返回 `None`）.
pub(crate) fn register_root(root: u64) -> Option<u32> {
    if root == 0 {
        return None;
    }
    let flags = lock_asid();
    let result = ensure_asid_locked(root);
    unlock_asid(flags);
    result
}

/// 查询用户页表根当前登记的 ASID.
pub(crate) fn asid_for_root(root: u64) -> Option<u32> {
    if root == 0 {
        return None;
    }
    let flags = lock_asid();
    let result = find_asid_locked(root);
    unlock_asid(flags);
    result
}

/// 注销用户页表根并释放 ASID 槽.
///
/// 若该根仍被任一核标记为活跃（契约违反：销毁前未切走），则 fail-closed 保留
/// 槽位并告警，避免把仍在 TLB/硬件中使用的 ASID 立即复给新根.
pub(crate) fn unregister_root(root: u64) {
    if root == 0 {
        return;
    }
    let flags = lock_asid();
    let mut refused = false;
    if let Some(asid) = find_asid_locked(root) {
        let active = (0..MAX_CPUS).any(|cpu| ACTIVE_ROOTS[cpu].load(Ordering::Acquire) == root);
        if active {
            refused = true;
        } else if let Ok(idx) = usize::try_from(asid)
            && (USER_ASID_FIRST..=USER_ASID_LAST).contains(&idx)
        {
            ASID_OWNERS[idx].store(0, Ordering::Release);
        }
    }
    unlock_asid(flags);
    if refused {
        crate::klog_warn!(
            Memory,
            "[ASID] unregister refused: root={:#X} still active on a CPU",
            root
        );
    }
}

/// 把指定 CPU 的活跃用户根更新为 `root`，返回应写入该核 `TTBR0_EL1` 的完整值
/// （物理地址 | ASID）.
///
/// `root == 0`（内核线程/idle 无用户地址空间）时清除该核活跃标记并返回 `None`.
/// 调用方须在关中断的调度临界区内调用；ASID 若因 rollover 丢失会在此重新分配.
pub(crate) fn activate_root_for_cpu(cpu: usize, root: u64) -> Option<u64> {
    if cpu >= MAX_CPUS {
        return None;
    }
    if root == 0 {
        clear_cpu_active(cpu);
        return None;
    }
    let flags = lock_asid();
    let result = ensure_asid_locked(root);
    if let Some(asid) = result {
        ACTIVE_ROOTS[cpu].store(root, Ordering::Release);
        ACTIVE_ASIDS[cpu].store(asid, Ordering::Release);
    } else {
        ACTIVE_ROOTS[cpu].store(0, Ordering::Release);
        ACTIVE_ASIDS[cpu].store(0, Ordering::Release);
    }
    unlock_asid(flags);
    result.map(|asid| pack_ttbr(root, asid))
}

/// 返回本核在活跃根数组中的索引（与 `kpti_aarch64` 的每核槽同口径取模）.
pub(crate) fn current_cpu_slot() -> usize {
    (crate::privileged::smp::current_cpu_index() as usize) % MAX_CPUS
}

/// 把本核活跃用户根更新为 `root`，返回完整 `TTBR0_EL1` 值（根物理地址 | ASID）.
pub(crate) fn activate_current_cpu(root: u64) -> Option<u64> {
    activate_root_for_cpu(current_cpu_slot(), root)
}

/// 清除本核活跃用户根标记（切到内核线程/idle 或无用户根时调用）.
pub(crate) fn clear_current_cpu_active() {
    clear_cpu_active(current_cpu_slot());
}

/// 清除指定 CPU 的活跃用户根标记（切到内核线程/idle 或无用户根时调用）.
pub(crate) fn clear_cpu_active(cpu: usize) {
    if cpu >= MAX_CPUS {
        return;
    }
    let flags = lock_asid();
    ACTIVE_ROOTS[cpu].store(0, Ordering::Release);
    ACTIVE_ASIDS[cpu].store(0, Ordering::Release);
    unlock_asid(flags);
}

/// 仅测试：强制触发一次代际 rollover 并返回新代际号.
///
/// 生产 rollover 由表满触发；内核测试通过本入口校验"活跃根保留、非活跃根
/// 被丢弃后可按新 ASID 重新登记"的语义.
#[cfg(feature = "kernel_test")]
pub(crate) fn test_force_rollover() -> u64 {
    let flags = lock_asid();
    rollover_locked();
    let generation = GENERATION.load(Ordering::Acquire);
    unlock_asid(flags);
    generation
}

/// 仅测试：读取当前代际号.
#[cfg(feature = "kernel_test")]
pub(crate) fn test_generation() -> u64 {
    GENERATION.load(Ordering::Acquire)
}

/// 仅测试：返回最大合法 CPU 槽位（用于不触碰当前运行核的活跃表占位）.
///
/// 经 `mm::asid_aarch64` 自身暴露，避免测试模块直接依赖 `config` 形成
/// `tests → config` 声明边与既有 `config → tests` 构成禁止环.
#[cfg(feature = "kernel_test")]
pub(crate) fn test_last_cpu_slot() -> usize {
    MAX_CPUS - 1
}
