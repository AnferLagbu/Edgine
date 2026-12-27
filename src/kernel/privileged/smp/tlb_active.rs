//! 按页表根记录活跃 CPU 集合 (per-mm `active_cpus` 的根身份等价实现).
//!
//! 语义采用 Linux `mm_cpumask` 式保守集合: CPU 切换到某用户根时置位, 切离时不清位,
//! 根销毁时注销并清除. 这是因为 aarch64 的 ASID 在切离后仍可保留 TLB 条目; 若切离
//! 即清位, 远程修改该根会漏发 IPI, 陈旧翻译可能被缓存到帧重分配之后. x86 每根
//! 保守保留也正确, 只是对曾运行过但当前空闲的核多一次失效通知. 从未运行过该根的
//! 核不在集合内, 不接收 IPI, 也不阻塞该根修改批次的延迟释放.
//!
//! 注册/注销与页表生命周期同锁序 (`VMM_LOCK` 下), 但本表自身只提供原子槽位协议:
//! 槽位 0 → `CLAIM_SENTINEL` → `root`; 注销先清活跃位图再写 0, 使并发创建/销毁
//! 不会把新根位图擦掉或把旧根位图漏给新根.

use super::{CPU_MASK_WORDS, CpuMask};
use crate::privileged::config::MAX_CPUS as CONFIG_MAX_CPUS;
use core::sync::atomic::{AtomicU64, Ordering};

/// 可跟踪的用户页表根槽位数 (x86 `MAX_USER_PAGE_TABLES=256`, aarch64 ASID 槽 256).
const MAX_TRACKED_ROOTS: usize = 256;

/// 注册中的临时占位值 (真实物理根地址不可能为全 1).
const CLAIM_SENTINEL: u64 = u64::MAX;

/// 根地址登记槽; 0 为空槽.
static ROOT_SLOTS: [AtomicU64; MAX_TRACKED_ROOTS] =
    [const { AtomicU64::new(0) }; MAX_TRACKED_ROOTS];

/// 每槽每 64 个逻辑 CPU 的活跃位图.
static ACTIVE_BITS: [[AtomicU64; CPU_MASK_WORDS]; MAX_TRACKED_ROOTS] =
    [const { [const { AtomicU64::new(0) }; CPU_MASK_WORDS] }; MAX_TRACKED_ROOTS];

/// 注册一个页表根; 已存在返回 true, 槽位耗尽返回 false (调用方回退全在线核).
pub(crate) fn register_root(root: u64) -> bool {
    if root == 0 || root == CLAIM_SENTINEL {
        return false;
    }
    for slot in &ROOT_SLOTS {
        if slot.load(Ordering::Acquire) == root {
            return true;
        }
    }
    for (idx, slot) in ROOT_SLOTS.iter().enumerate() {
        if slot
            .compare_exchange(0, CLAIM_SENTINEL, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            for word in &ACTIVE_BITS[idx] {
                word.store(0, Ordering::Release);
            }
            slot.store(root, Ordering::Release);
            return true;
        }
    }
    false
}

/// 注销页表根: 先清活跃位图再归还槽位, 保证后续注册不会继承旧位图.
pub(crate) fn unregister_root(root: u64) {
    if root == 0 || root == CLAIM_SENTINEL {
        return;
    }
    for (idx, slot) in ROOT_SLOTS.iter().enumerate() {
        if slot.load(Ordering::Acquire) == root {
            for word in &ACTIVE_BITS[idx] {
                word.store(0, Ordering::Release);
            }
            slot.store(0, Ordering::Release);
            return;
        }
    }
}

/// 在已登记的根上置位指定 CPU; 根未登记或 CPU 越界返回 false.
pub(crate) fn mark_cpu_active(root: u64, cpu: u32) -> bool {
    if root == 0 || cpu as usize >= CONFIG_MAX_CPUS {
        return false;
    }
    for (idx, slot) in ROOT_SLOTS.iter().enumerate() {
        if slot.load(Ordering::Acquire) == root {
            ACTIVE_BITS[idx][cpu as usize / 64]
                .fetch_or(1u64 << (cpu as usize % 64), Ordering::SeqCst);
            return true;
        }
    }
    false
}

/// 在切换进入 `root` 对应的用户页表前, 把本核加入该根的活跃集合.
///
/// 必须在 `CR3`/`TTBR0` 实际装载**之前**调用 (`SeqCst` `fetch_or`), 配合修改侧读表前的
/// `SeqCst` fence: 若修改侧先快照 mask 漏掉本核, 本核加载页表时已能看到修改后的
/// PTE; 若本核先置位, 修改侧快照必包含本核. 根未登记时静默返回 (fail-closed
/// 回退由修改侧按全在线核处理).
pub(crate) fn mark_current_cpu_active(root: u64) {
    if root == 0 {
        return;
    }
    let cpu = super::get_current_cpu();
    if cpu as usize >= CONFIG_MAX_CPUS {
        return;
    }
    let _ = mark_cpu_active(root, cpu);
}

/// 读取根对应的活跃 CPU 位图到 `out`; 根未登记返回 false.
pub(crate) fn lookup_root_mask(root: u64, out: &mut CpuMask) -> bool {
    for (idx, slot) in ROOT_SLOTS.iter().enumerate() {
        if slot.load(Ordering::Acquire) == root {
            for (i, word) in out.iter_mut().enumerate() {
                *word = ACTIVE_BITS[idx][i].load(Ordering::Acquire);
            }
            return true;
        }
    }
    false
}

/// 内核测试钩子: 直接给已登记根置位指定逻辑 CPU.
#[cfg(feature = "kernel_test")]
pub(crate) fn mark_cpu_active_for_test(root: u64, cpu: u32) -> bool {
    mark_cpu_active(root, cpu)
}
