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

/// 一个**已钉住**的目标地址空间 (PF-12c)。
///
/// `open("/proc/<pid>/maps")` 时建立, 由 `ProcfsInode` 持有到该 inode 被释放;
/// 期间 `ref_count >= 1`, 因此目标进程 exec 换表或退出都**不会**回收这个
/// `MmStruct` —— 同一个 fd 的每次 `read` 面对同一份地址空间, 与 Linux 在
/// `proc_maps_open` 里经 `proc_mem_open` 钉住 mm 的口径一致。
///
/// 与 [`PidSnapshot`] 的分工: 快照是「这一刻的读数」, 钉住是「一段时间的身份」;
/// 前者的生命周期只有一次 `read`, 后者活到 inode 释放。
pub struct PinnedMm {
    /// 持有引用的 `MmStruct`; `Drop` 时注销这一份引用.
    mm: *mut MmStruct,
    /// 钉住时目标进程的主体 pwm (PF-15).
    ///
    /// 进程被回收后, 进程表里已查不到这个主体; 但已打开的 `maps` fd 仍要按
    /// 「本次读者是不是打开时的同主体」重判权限, 因此与 mm 引用在同一把进程表
    /// 锁内一并捕获 (不会与回收交错成两份读数).
    owner_pwm: u64,
}

impl PinnedMm {
    /// 采集钉住地址空间的 VMA 快照 (可多次调用, 每次都读当时的 `vmas`)。
    #[must_use]
    pub fn snapshot(&self) -> Vec<VmaInfo> {
        // SAFETY: 本对象存活期间 `ref_count >= 1` (由 `pin_mm` 的 `mm_retain`
        // 建立, 只在 `Drop` 里注销), 故 `self.mm` 指向的 `MmStruct` 有效;
        // `vma_snapshot_of` 只读 `vmas` (受其自身锁保护) 且不保留指针.
        unsafe { vma_snapshot_of(self.mm) }
    }

    /// 钉住时目标进程的主体 pwm; 目标未登记主体时为 0。
    #[must_use]
    pub fn owner_pwm(&self) -> u64 {
        self.owner_pwm
    }
}

impl Drop for PinnedMm {
    fn drop(&mut self) {
        // SAFETY: 与 `pin_mm` 里那次 `mm_retain` 配对; `PinnedMm` 不实现
        // `Clone`, 构造器只有 `pin_mm` 一处, 故这是唯一的注销点.
        unsafe { mm_release(self.mm) };
    }
}

// SAFETY: `PinnedMm` 只持有一份引用计数, 不暴露裸指针、不可复制 (未实现
// `Clone`); `MmStruct` 的可变状态由原子计数与内部互斥锁保护, 跨核移动或
// 共享都只产生一次配对良好的 `mm_release`.
unsafe impl Send for PinnedMm {}

// SAFETY: 同上; `snapshot(&self)` 只读且每次调用各自取 `vmas` 锁, 不存在
// 通过 `&PinnedMm` 改写 `MmStruct` 的路径.
unsafe impl Sync for PinnedMm {}

/// `open` 时钉住目标地址空间的三种结局。
///
/// 与 [`PidSnapshot`] 同样必须区分「进程没了」与「进程在但没有用户地址空间」:
/// 前者是打开失败的原因, 后者是「这个进程本来就没有 mm」。
pub enum MmPin {
    /// 进程表中没有该 pid (已退出或从未存在).
    Gone,
    /// 进程存在, 但没有挂用户地址空间 (内核线程 / 未挂载 mm 的过渡态).
    NoAddressSpace,
    /// 已持有目标地址空间的一份引用; 释放本值即注销.
    Pinned(PinnedMm),
}

/// 在进程表锁内取指针并 `mm_retain`, 返回可长期持有的 [`PinnedMm`]。
///
/// ## 与 exec 换表的互斥
///
/// exec 的 `mm.store(new_mm)` 写在 `PROCESS_TABLE` 同一把锁内 (PF-12b), 所以
/// 本函数在锁内 load 到的指针, 其 mm 此刻必然仍被该进程持有 (`ref_count >= 1`),
/// `mm_retain` 自增作用在有效对象上。此后 exec 的 `mm_release` 至多把计数减到
/// 钉住者这一份, 不会提前回收。
///
/// ## 锁
///
/// 只取 `PROCESS_TABLE`(7) 一次, 闭包内除原子操作外不做任何事 (不分配、不取
/// 内层锁), 因此**不新增锁边**。
#[must_use]
pub fn pin_mm(pid: u32) -> MmPin {
    let mut retained: *mut MmStruct = core::ptr::null_mut();
    let mut owner_pwm: u64 = 0;
    let found = PROCESS_TABLE.with_process(pid, |p| {
        let ptr = p.mm.load(Ordering::Acquire);
        if !ptr.is_null() {
            // SAFETY: 本闭包持有进程表锁, 且 exec 换表的写在同一把锁内, 故此刻
            // `ptr` 仍被该进程持有 (`ref_count >= 1`); `mm_retain` 只做原子自增,
            // 不构造引用.
            unsafe { mm_retain(ptr) };
            retained = ptr;
            owner_pwm = p.get_pwm();
        }
    });
    if found.is_none() {
        return MmPin::Gone;
    }
    if retained.is_null() {
        return MmPin::NoAddressSpace;
    }
    MmPin::Pinned(PinnedMm {
        mm: retained,
        owner_pwm,
    })
}

/// 采集**指定 pid** 全部 VMA 的 POD 快照 (跨进程读面).
///
/// ## 生命周期
///
/// 复用 [`pin_mm`] 的「锁内 load + `mm_retain` / 出锁后读 / 末尾 release」两段式,
/// 两段临界区不嵌套, 因此**不新增锁边**。与 fd 级钉住的差别只在引用持有时间:
/// 本函数在返回前就注销, 钉住版活到 inode 释放。
///
/// ## 观测语义
///
/// 只保证内存安全, 不保证与目标进程的 exec / mmap 原子: 读者可能读到换表
/// **之前**的映射快照。Linux 的 `get_task_mm` 是同一口径; 需要「跨多次 read
/// 锁死同一份地址空间」时改用 [`pin_mm`] (PF-12c)。
#[must_use]
pub fn vma_snapshot_pid(pid: u32) -> PidSnapshot {
    match pin_mm(pid) {
        MmPin::Gone => PidSnapshot::Gone,
        MmPin::NoAddressSpace => PidSnapshot::NoAddressSpace,
        MmPin::Pinned(pin) => PidSnapshot::Vmas(pin.snapshot()),
    }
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

    /// 钉住必须真的多持一份引用, 且释放后回到原值 —— 判据取 `ref_count`,
    /// 因为「钉住没生效」在功能测试上完全不可见 (读出来的快照一模一样).
    #[test]
    fn test_pin_mm_holds_and_releases_one_reference() {
        let pid = PROCESS_TABLE.allocate_pid().expect("mock pid 分配失败");
        let mm = alloc::boxed::Box::new(MmStruct::new());
        {
            let mut vmas = mm.vmas.lock();
            vmas.push(Vma::new(
                0x3000,
                0x4000,
                PageFlags::PRESENT,
                VmaType::Anonymous,
            ));
        }
        // SAFETY: `raw` 由 `Box::into_raw` 建立, 唯一创建引用归下面的 mock 进程,
        // `remove_and_free` 时经 `mm_release` 回收.
        let raw = alloc::boxed::Box::into_raw(mm);
        let proc = alloc::boxed::Box::new(Process::new(pid, "pf12c-mm", None));
        proc.mm.store(raw, Ordering::Release);
        assert!(
            PROCESS_TABLE.insert(alloc::boxed::Box::into_raw(proc)),
            "mock 进程插入失败"
        );

        // SAFETY: 进程表持有 `raw` 的那一份引用, 本段在 `remove_and_free` 之前.
        let before = unsafe { (*raw).ref_count.load(Ordering::Acquire) };
        let pin = match pin_mm(pid) {
            MmPin::Pinned(pin) => pin,
            MmPin::Gone => panic!("进程在表中, 不应是 Gone"),
            MmPin::NoAddressSpace => panic!("进程挂了 mm, 不应是 NoAddressSpace"),
        };
        // SAFETY: 同上; 钉住期间进程表引用与新钉住引用同时存在.
        let pinned = unsafe { (*raw).ref_count.load(Ordering::Acquire) };
        assert_eq!(pinned, before + 1, "钉住必须多持一份引用");
        let vmas = pin.snapshot();
        assert_eq!(vmas.len(), 1, "钉住的快照应带上目标进程的 VMA");
        assert_eq!(vmas[0].start, 0x3000);
        drop(pin);
        // SAFETY: 钉住已注销, 只剩进程表那一份.
        let after = unsafe { (*raw).ref_count.load(Ordering::Acquire) };
        assert_eq!(after, before, "钉住释放后计数必须回到原值");

        PROCESS_TABLE.remove_and_free(pid);
    }

    /// 钉住面与快照面必须给同一套三态结论, 不能一个报 `Gone` 另一个报空表.
    #[test]
    fn test_pin_mm_matches_snapshot_verdicts() {
        assert!(matches!(pin_mm(u32::MAX), MmPin::Gone));

        let pid = PROCESS_TABLE.allocate_pid().expect("mock pid 分配失败");
        let proc = alloc::boxed::Box::new(Process::new(pid, "pf12c-nomm", None));
        assert!(
            PROCESS_TABLE.insert(alloc::boxed::Box::into_raw(proc)),
            "mock 进程插入失败"
        );
        assert!(matches!(pin_mm(pid), MmPin::NoAddressSpace));
        PROCESS_TABLE.remove_and_free(pid);
    }
}
