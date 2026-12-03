//! 匿名共享内存对象 (MM-01)
//!
//! `MAP_SHARED | MAP_ANONYMOUS` 的跨进程可见性不能靠私有 COW 页模拟：父子各写
//! 各的副本会在数据可见性上静默违约。本模块提供最小的匿名共享页对象：
//!
//! - 以页内偏移为键保存物理页，首次缺页时分配并清零；
//! - 对象自身对每页持一份 PMM 引用，每个映射该页的用户页表 leaf 另持一份；
//! - 对象由 VMA 的 `Arc` 持有，VMA 销毁时对象析构并归还自身持有的帧；
//! - 不实现 swap、文件后端与 `mremap` 扩缩；边界在调用侧显式拒绝。
//!
//! 锁序：`pages` 与 PMM 同层（level 1），只允许 `pages → PMM`。`get_or_alloc`
//! 与 `Drop` 都遵守该方向；VMA 合并/拆除路径必须先把 VMA 移出 VMA 锁再析构本
//! 对象，否则会形成 VMA(level 3) → `pages`(level 1) 的降序。

use alloc::collections::BTreeMap;
use core::fmt;

use super::{PAGE_SIZE, PhysAddr, pmm};
use crate::privileged::sync::IrqSpinLock as Mutex;

/// 匿名共享页对象.
pub struct AnonShared {
    /// 对象覆盖的字节数（页对齐）.
    len: usize,
    /// 页内偏移 → 物理页. 对象对每个值持有一份 PMM 帧引用.
    pages: Mutex<BTreeMap<usize, PhysAddr>>,
}

impl AnonShared {
    /// 创建一个空的匿名共享对象；页在首次缺页时才分配.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len,
            pages: Mutex::new(BTreeMap::new()),
        }
    }

    /// 对象覆盖的字节数.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 对象是否为空.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// 取指定页内偏移的物理页；不存在时分配并清零.
    ///
    /// `offset` 必须页对齐且落在对象范围内，否则返回 `None`（调用侧按 OOM /
    /// 越界拒绝，不静默映射错误页）.
    pub fn get_or_alloc(&self, offset: usize) -> Option<PhysAddr> {
        let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        if !offset.is_multiple_of(page) || offset >= self.len {
            return None;
        }

        let mut pages = self.pages.lock();
        if let Some(phys) = pages.get(&offset) {
            return Some(*phys);
        }

        let pmm_inst = pmm::get_pmm();
        let phys = pmm_inst.alloc_page()?;
        let virt = phys.to_virt();
        // SAFETY: `phys` 来自 PMM 的有效单页帧，`to_virt` 给出恒等直射区可写别名；
        // 该帧尚未挂入任何页表，无并发别名读者；清零长度恰为一页，不越界.
        unsafe {
            core::ptr::write_bytes(virt.0 as *mut u8, 0, page);
        }
        pages.insert(offset, phys);
        Some(phys)
    }
}

impl fmt::Debug for AnonShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnonShared")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl Drop for AnonShared {
    fn drop(&mut self) {
        // 对象自身对每页持有一份引用；用户页表 leaf 的引用由 unmap 路径注销。
        // 最后一个 VMA 销毁时页表已先拆（`Process::drop` 先 destroy_page_table，
        // 再 mm_release），故此处只需归还对象自己的那一份.
        let mut pages = self.pages.lock();
        if pages.is_empty() {
            return;
        }
        let pmm_inst = pmm::get_pmm();
        for phys in pages.values() {
            pmm_inst.free_page(*phys);
        }
        pages.clear();
    }
}
