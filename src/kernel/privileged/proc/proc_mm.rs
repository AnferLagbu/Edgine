//! 跨进程地址空间快照 — `/proc/<pid>/maps` 的读侧入口 (PF-12b)
//!
//! ## 为什么放在 proc 而不是 mm
//!
//! 「pid → 进程对象 → `mm`」的解析只能由进程表回答, 而「`mm` → VMA 快照」是
//! mm 的职责。两边各出一步, 引用方向必须是**单向** `proc → mm`:
//!
//! - 本文件 (proc 侧) 负责 `PROCESS_TABLE` 查表、锁内 `mm_retain`;
//! - `mm::api::vma_snapshot_of` 只接收一个**已被持有**的 `mm` 指针并渲染快照。
//!
//! 若反过来把整件事写进 `mm::api` (即 `mm` 直接 `use PROCESS_TABLE`), 就形成
//! `privileged mm ↔ proc` 的模块环 —— F3 耦合审计会以「基线外新增环」判红。
//! 这不是绕门禁: 进程表本来就是 `pid` 的唯一权威, 让 mm 反查进程表才是方向错。

use super::process::PROCESS_TABLE;
use crate::privileged::mm::api::{VmaInfo, vma_snapshot_of};
use crate::privileged::mm::vma::{MmStruct, mm_release, mm_retain};
use alloc::vec::Vec;
use core::sync::atomic::Ordering;

/// 跨进程 VMA 快照的三种结局.
///
/// 三个变体必须分开处理: 「进程没了」与「进程在但没有用户地址空间」都不是
/// 「没有映射」, 折叠成空表就是假读数.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PidSnapshot {
    /// 进程表中没有该 pid (已退出或从未存在).
    Gone,
    /// 进程存在, 但没有挂用户地址空间 (内核线程 / 未挂载 mm 的过渡态).
    NoAddressSpace,
    /// 真实快照; 空表表示进程确实一条 VMA 都没有.
    Vmas(Vec<VmaInfo>),
}

/// 采集**指定 pid** 全部 VMA 的 POD 快照 (跨进程读面).
///
/// ## 生命周期
///
/// 进程表锁内一次 `load` + `mm_retain`, 出锁后才渲染快照 (会在 `vmas` 锁内
/// 分配), 末尾 `mm_release`。两段临界区不嵌套, 因此**不新增锁边**; 而 exec
/// 换表的 `store` 写在同一把表锁内 (PF-12b), 所以 `mm_retain` 自增的必然是
/// 仍被该进程持有的 mm, 读者不可能拿到已释放的 `MmStruct`。
///
/// ## 观测语义
///
/// 只保证内存安全, 不保证与目标进程的 exec / mmap 原子: 读者可能读到换表
/// **之前**的映射快照。Linux 的 `get_task_mm` 是同一口径。
#[must_use]
pub fn vma_snapshot_pid(pid: u32) -> PidSnapshot {
    let mut retained: *mut MmStruct = core::ptr::null_mut();
    let found = PROCESS_TABLE.with_process(pid, |p| {
        let ptr = p.mm.load(Ordering::Acquire);
        if !ptr.is_null() {
            // SAFETY: 本闭包持有进程表锁, 且 exec 换表的写在同一把锁内, 故此刻
            // `ptr` 仍被该进程持有 (`ref_count >= 1`); `mm_retain` 只做原子自增,
            // 不构造引用.
            unsafe { mm_retain(ptr) };
            retained = ptr;
        }
    });
    if found.is_none() {
        return PidSnapshot::Gone;
    }
    if retained.is_null() {
        return PidSnapshot::NoAddressSpace;
    }
    // SAFETY: 上面在锁内 retain 过, 本函数是唯一注销点; 快照只读 `vmas`
    // (受其自身锁保护), 指针不逸出本函数.
    let vmas = unsafe { vma_snapshot_of(retained) };
    // SAFETY: 与上面的 retain 配对, 且此后不再解引用 `retained`.
    unsafe { mm_release(retained) };
    PidSnapshot::Vmas(vmas)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::mm::PageFlags;
    use crate::privileged::mm::vma::{MmStruct, Vma, VmaType};
    use crate::privileged::proc::process::Process;

    /// 表外 pid 必须是 `Gone`, 不能退化成空表 —— 空表会被上层渲染成
    /// 「该进程没有映射」, 那是假读数.
    #[test]
    fn test_vma_snapshot_pid_reports_gone_for_unknown_pid() {
        assert_eq!(vma_snapshot_pid(u32::MAX), PidSnapshot::Gone);
    }

    /// 「进程在但没有 mm」与「进程没了」必须是两个变体.
    #[test]
    fn test_vma_snapshot_pid_distinguishes_no_address_space() {
        let pid = PROCESS_TABLE.allocate_pid().expect("mock pid 分配失败");
        let proc = alloc::boxed::Box::new(Process::new(pid, "pf12b-nomm", None));
        assert!(
            PROCESS_TABLE.insert(alloc::boxed::Box::into_raw(proc)),
            "mock 进程插入失败"
        );
        assert_eq!(vma_snapshot_pid(pid), PidSnapshot::NoAddressSpace);
        PROCESS_TABLE.remove_and_free(pid);
    }

    /// 快照必须真带上目标进程的 VMA, 且 retain / release 配平 ——
    /// 判据取 `ref_count` 调用前后相等 (多 retain 少 release 会漏内存, 反向会 UAF).
    #[test]
    fn test_vma_snapshot_pid_reads_target_and_keeps_refcount() {
        let pid = PROCESS_TABLE.allocate_pid().expect("mock pid 分配失败");
        let mm = alloc::boxed::Box::new(MmStruct::new());
        {
            let mut vmas = mm.vmas.lock();
            vmas.push(Vma::new(
                0x1000,
                0x2000,
                PageFlags::PRESENT,
                VmaType::Anonymous,
            ));
        }
        // SAFETY: `raw` 由 `Box::into_raw` 建立, 引用计数 1 (创建者 = 下面这个
        // mock 进程), 生命周期由进程表持有, `remove_and_free` 时经 `mm_release` 回收.
        let raw = alloc::boxed::Box::into_raw(mm);
        let proc = alloc::boxed::Box::new(Process::new(pid, "pf12b-mm", None));
        proc.mm.store(raw, Ordering::Release);
        assert!(
            PROCESS_TABLE.insert(alloc::boxed::Box::into_raw(proc)),
            "mock 进程插入失败"
        );

        // SAFETY: 进程表持有 `raw` 的那一份引用, 本段在 `remove_and_free` 之前.
        let before = unsafe { (*raw).ref_count.load(Ordering::Acquire) };
        match vma_snapshot_pid(pid) {
            PidSnapshot::Vmas(vmas) => {
                assert_eq!(vmas.len(), 1, "应读到目标进程那一条 VMA");
                assert_eq!(vmas[0].start, 0x1000);
            }
            other => panic!("应得到 Vmas, 实际 {other:?}"),
        }
        // SAFETY: 同上; release 已配对, 计数必须回到调用前.
        let after = unsafe { (*raw).ref_count.load(Ordering::Acquire) };
        assert_eq!(before, after, "retain / release 未配平");

        PROCESS_TABLE.remove_and_free(pid);
    }
}
