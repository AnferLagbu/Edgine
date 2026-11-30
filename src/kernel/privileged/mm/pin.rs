//! D-2①: uaccess 的 **PA 生命周期契约** (页 pin/refcount).
//!
//! # 契约 (为什么需要 pin)
//!
//! D-2 把内核访问用户内存的方式改为「walk 用户页表得 PA → `phys_to_virt(PA)` 直射
//! 访问」。核心风险不是 walk 本身, 而是 **PA 生命周期**: 翻译得到 PA 后、直射访问
//! 完成前, 并发 `munmap`/COW/exec 可能拆除映射并把帧归还 PMM 重分配 —— 直射访问
//! 就会读写他人的物理页 (UAF/串帧)。故「翻译—访问」窗口必须以帧持有计数
//! (`pmm::frame_inc` / `frame_dec`, §3.2 计数契约) 钉住目标帧:
//!
//! 1. **pin** = walk 用户页表得叶子 → `frame_inc` 登记临时持有者;
//! 2. **访问** = `phys_to_virt` 直射读写 (帧已钉, unmap 的 `frame_dec` 减不到 0,
//!    归还路径 (`release_frame` → 延迟释放链) 不会触碰该帧);
//! 3. **unpin** = `frame_dec` 注销持有者; 恰好归零 (pin 期间映射已被拆除) 时由
//!    本方走 [`release_frame`](super::release_frame) 的统一延迟释放语义归还.
//!
//! # 翻译-访问原子化: pin-then-verify (无锁重试)
//!
//! walk 与 `frame_inc` 之间存在窗口: 对端可在此拆除并重分配该帧 (ABA), 此时
//! `frame_inc` 钉住的是**新主人的帧**。协议以「先钉后验」闭合:
//!
//! ```text
//! loop {                                              // 有限次重试
//!     leaf = walk(va)?;                               // 未映射 → None (EFAULT 语义)
//!     if write && !leaf.writable { return None; }      // 写路径须先过 validate_user_writable 破 COW
//!     if !frame_inc(leaf.phys) { continue; }           // 帧已退役/未计数 → 重走 walk
//!     if walk(va) 复验仍是 leaf.phys { return pin; }   // 稳定: 钉即所指
//!     unpin(leaf.phys);                                // ABA 检出: 退钉重试
//! }
//! ```
//!
//! 成功返回后帧在 `unpin` 前恒不可归还/重分配 (计数 ≥ 2, 或归零门被本方独占),
//! 直射访问不再需要任何锁 —— **uaccess 调用方可能持有 fs/IPC 等任意锁, 本协议
//! 故意不取 `VMM_LOCK`**, 不给既定锁序 (VMA → VMM → PMM) 引入新边.
//!
//! # fail-closed 边界
//!
//! - **非用户叶子拒绝**: walk 结果必须经 [`is_user_leaf`](super::is_user_leaf)
//!   判据 (PTE/描述符 USER 位)。低半区存在 supervisor 显式映射 (boot 栈窗口页 /
//!   GDT 头区, 见 `kpti::map_kpti_data_pages`) —— 用户指针若命中这些页, 直射访问
//!   将打穿用户/内核边界 (KPTI-09 隔离破坏), 故一律拒绝;
//! - **直射区上限**: `PA >= DIRECT_MAP_LIMIT` 的帧不可 `phys_to_virt` 直射, 拒绝;
//! - **未计数帧拒绝**: `frame_inc` 对 pfn 越界 (MMIO) / 计数为 0 (已退役) /
//!   计数饱和 (u8::MAX) 一律 `false` → 重试后按未映射语义失败, 不静默放行.

use super::PhysAddr;

/// 一枚**已钉住**的用户帧 (4 KiB 粒度), 由 [`pin_user_page`] 产出.
///
/// 持有期间帧不可被归还/重分配; 访问结束后必须调用 [`Self::unpin`] 注销.
/// 刻意不实现 `Drop` 自动退钉: `unpin` 归零时要走 `release_frame` (自持
/// `VMM_LOCK`), 而析构点可能落在持 `VMM_LOCK` 的上下文 (递归加锁) —— 显式
/// `unpin` 让调用点把归还时机写在脸上 (与 `frame_dec` 的"调用方据此销毁"
/// 同一风格)。
pub struct PinnedUserFrame {
    phys: PhysAddr,
    writable: bool,
}

impl PinnedUserFrame {
    /// 帧基址 (页对齐, 不含页内偏移) —— `phys_to_virt` 直射访问的基址.
    #[must_use]
    pub fn phys(&self) -> PhysAddr {
        self.phys
    }

    /// 翻译时刻叶子的写位 —— 写路径必须为 `true` (读路径不关心).
    #[must_use]
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// 退钉: 注销本方持有者; 恰好归零 (pin 期间映射已被拆除) 时按统一延迟
    /// 释放语义归还帧.
    ///
    /// # 契约
    ///
    /// 不得在持有 `VMM_LOCK` 的上下文调用 (内部 `release_frame` 自持该锁,
    /// 递归加锁即死锁)。uaccess 拷贝路径 (D-2② `copy_*_user`) 恒不持 `VMM_LOCK`.
    pub fn unpin(self) {
        unpin_frame(self.phys);
    }
}

/// 退钉一个帧: `frame_dec` 归零门 + 统一延迟释放.
///
/// 与 `release_table_frame_locked` 的归零门同构: 只有恰好把计数减到 0 的那一次
/// 才允许送入延迟释放链 (同一帧只入链一次), 未计数帧 fail-closed 不归还.
fn unpin_frame(phys: PhysAddr) {
    if super::pmm::get_pmm().frame_dec(phys) {
        super::release_frame(phys);
    }
}

/// 在指定用户根表内 pin 一个用户页 (D-2① PA 生命周期契约入口).
///
/// `write = true` 时要求叶子可写; COW 破除不在本函数内 (调用方先过
/// [`validate_user_writable`](super::page_fault::validate_user_writable) 预检,
/// 与 D-2 设计草案的"写路径先预检再翻译"一致)。
///
/// 返回 `None` = 未映射 / 非用户叶子 / 直射区外 / 写不可写 / 重试耗尽,
/// 语义统一为 EFAULT, 不区分泄漏内部细节.
#[cfg(feature = "host-test")]
#[must_use]
pub fn pin_user_page_in(root_paddr: u64, va: u64, write: bool) -> Option<PinnedUserFrame> {
    let _ = (root_paddr, va, write);
    None
}

/// 在指定用户根表内 pin 一个用户页 (D-2① PA 生命周期契约入口).
///
/// 语义与契约见 host-test 桩的同名文档.
#[cfg(not(feature = "host-test"))]
#[must_use]
pub fn pin_user_page_in(root_paddr: u64, va: u64, write: bool) -> Option<PinnedUserFrame> {
    // pin-then-verify 的重试上限: 重试只发生在「walk 与钉帧之间的 ABA 窗口」
    // (对端恰好 unmap+remap 换帧), 正常路径一次命中; 耗尽按未映射语义返回
    // None (EFAULT 收敛, 与并发 munmap 后的正确语义一致).
    const PIN_VERIFY_RETRIES: u32 = 3;
    if root_paddr == 0 || va == 0 {
        return None;
    }
    let aligned = va & !(super::PAGE_SIZE - 1);
    for _ in 0..PIN_VERIFY_RETRIES {
        let pte = super::Vmm::get_pte_value(root_paddr, super::VirtAddr(aligned))?;
        if !super::is_user_leaf(pte) {
            return None;
        }
        let leaf = super::Vmm::translate_in_pml4(root_paddr, super::VirtAddr(aligned))?;
        if write && !leaf.writable {
            return None;
        }
        let frame = leaf.phys.as_u64() & !(super::PAGE_SIZE - 1);
        if frame >= super::DIRECT_MAP_LIMIT {
            return None;
        }
        if !super::pmm::get_pmm().frame_inc(PhysAddr(frame)) {
            // 帧已退役 / 未计数 / 计数饱和: 重走 walk (对端刚 unmap 时下一跳
            // 即得 None, 语义收敛为 EFAULT).
            continue;
        }
        // 稳定性复验: walk→inc 窗口内的 ABA (unmap+remap 换帧) 在此退钉重试;
        // 复验一致 ⇒ 钉即所指, 帧在 unpin 前不可归还.
        let stable = super::Vmm::translate_in_pml4(root_paddr, super::VirtAddr(aligned))
            .is_some_and(|l| l.phys.as_u64() & !(super::PAGE_SIZE - 1) == frame);
        if stable {
            return Some(PinnedUserFrame {
                phys: PhysAddr(frame),
                writable: leaf.writable,
            });
        }
        unpin_frame(PhysAddr(frame));
    }
    None
}

/// 在**当前**用户根表内 pin 一个用户页 (常用入口).
#[must_use]
pub fn pin_user_page(va: u64, write: bool) -> Option<PinnedUserFrame> {
    pin_user_page_in(super::vmm::get_current_pml4(), va, write)
}
