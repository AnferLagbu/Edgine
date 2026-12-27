//! 匿名共享内存对象 (MM-01)
//!
//! `MAP_SHARED | MAP_ANONYMOUS` 的跨进程可见性不能靠私有 COW 页模拟：父子各写
//! 各的副本会在数据可见性上静默违约。本模块提供最小的匿名共享页对象：
//!
//! - 以页内偏移为键保存物理页，首次缺页时分配并清零；
//! - 对象自身对每页持一份 PMM 引用，每个映射该页的用户页表 leaf 另持一份；
//! - 对象由 VMA 的 `Arc` 持有，VMA 销毁时对象析构并归还自身持有的帧；
//! - 不实现 swap、`mremap`；页对象同时承载 memfd 匿名文件的按字节文件语义
//!   （`read_into`/`write_from`/`truncate_file`），文件大小与页表共享同一对象.
//!
//! 锁序：`pages` 与 PMM 同层（level 1），只允许 `pages → PMM`。`get_or_alloc`
//! 与 `Drop` 都遵守该方向；VMA 合并/拆除路径必须先把 VMA 移出 VMA 锁再析构本
//! 对象，否则会形成 VMA(level 3) → `pages`(level 1) 的降序。

use alloc::collections::BTreeMap;
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{PAGE_SIZE, PhysAddr, pmm};
use crate::privileged::sync::IrqSpinLock as Mutex;

/// 匿名共享页对象.
pub struct AnonShared {
    /// 对象覆盖的精确字节数（memfd 文件大小；匿名映射取页对齐值）.
    len: AtomicUsize,
    /// 页内偏移 → 物理页. 对象对每个值持有一份 PMM 帧引用.
    pages: Mutex<BTreeMap<usize, PhysAddr>>,
}

impl AnonShared {
    /// 创建一个空的匿名共享对象；页在首次缺页时才分配.
    #[must_use]
    pub fn new(len: usize) -> Self {
        Self {
            len: AtomicUsize::new(len),
            pages: Mutex::new(BTreeMap::new()),
        }
    }

    /// 对象覆盖的字节数.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    /// 对象是否为空.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 页内偏移是否仍落在对象字节范围内（共享映射缺页判据）.
    #[must_use]
    pub fn contains_offset(&self, offset: usize) -> bool {
        offset < self.len()
    }

    /// 顺序快照对象覆盖的全部页的物理地址（不存在则分配清零）.
    ///
    /// 调用方必须持有本对象的 `Arc`（保证快照的有效期内页不会被 `Drop`
    /// 归还），且**不得**在驱动锁/内核堆锁内调用：本方法返回堆分配的
    /// `Vec`，其析构同样要求在锁外完成。对象页只增不删，逐页取用
    /// [`Self::get_or_alloc`] 不会与并发缺页产生生命周期竞争.
    #[must_use]
    pub fn snapshot_pages(&self) -> Option<alloc::vec::Vec<PhysAddr>> {
        let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        if page == 0 {
            return None;
        }
        let count = self.len().div_ceil(page);
        let mut out = alloc::vec::Vec::with_capacity(count);
        for idx in 0..count {
            let offset = idx.checked_mul(page)?;
            out.push(self.get_or_alloc(offset)?);
        }
        Some(out)
    }

    /// 取指定页内偏移的物理页；不存在时分配并清零.
    ///
    /// `offset` 必须页对齐且落在对象范围内，否则返回 `None`（调用侧按 OOM /
    /// 越界拒绝，不静默映射错误页）.
    pub fn get_or_alloc(&self, offset: usize) -> Option<PhysAddr> {
        let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        if !offset.is_multiple_of(page) {
            return None;
        }

        let mut pages = self.pages.lock();
        if offset >= self.len.load(Ordering::Acquire) {
            return None;
        }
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

    /// 按字节读取文件内容：到 EOF 截断；未分配的页视为零页.
    ///
    /// `offset` 以对象为 0 起点，返回实际复制的字节数.
    #[must_use]
    pub fn read_into(&self, offset: usize, dst: &mut [u8]) -> usize {
        let file_len = self.len();
        if offset >= file_len || dst.is_empty() {
            return 0;
        }
        let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        if page == 0 {
            return 0;
        }
        let total = dst.len().min(file_len - offset);
        let pages = self.pages.lock();
        let mut done = 0usize;
        while done < total {
            let cur = offset + done;
            let page_off = cur % page;
            let seg = (total - done).min(page - page_off);
            let dst_seg = &mut dst[done..done + seg];
            if let Some(phys) = pages.get(&(cur - page_off)) {
                let src = crate::privileged::mm::phys_to_virt(phys.as_u64()) + page_off as u64;
                // SAFETY: `phys` 来自 PMM 有效单页帧；`page_off + seg <= page`，
                // 目标切片取自调用方且不重叠；对象 `pages` 锁保证本帧未被回收.
                unsafe {
                    core::ptr::copy_nonoverlapping(src as *const u8, dst_seg.as_mut_ptr(), seg);
                }
            } else {
                dst_seg.fill(0);
            }
            done += seg;
        }
        done
    }

    /// 按字节写入文件内容：空洞页按需分配并清零，写入越过当前 EOF 时扩展文件大小.
    ///
    /// 返回实际写入字节数；偏移/长度溢出可表示范围时返回 `None`.
    pub fn write_from(&self, offset: usize, src: &[u8]) -> Option<usize> {
        if src.is_empty() {
            return Some(0);
        }
        let end = offset.checked_add(src.len())?;
        let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        if page == 0 {
            return None;
        }
        let mut pages = self.pages.lock();
        let pmm_inst = pmm::get_pmm();
        let mut done = 0usize;
        while done < src.len() {
            let cur = offset + done;
            let page_off = cur % page;
            let seg = (src.len() - done).min(page - page_off);
            let page_base = cur - page_off;
            let phys = if let Some(existing) = pages.get(&page_base) {
                *existing
            } else {
                let fresh = pmm_inst.alloc_page()?;
                let virt = fresh.to_virt();
                // SAFETY: `fresh` 是 PMM 归还的独占单页帧；尚未发布到页表/页表映射，
                // 无并发可见别名；清零恰为一页.
                unsafe {
                    core::ptr::write_bytes(virt.0 as *mut u8, 0, page);
                }
                pages.insert(page_base, fresh);
                fresh
            };
            let dst = crate::privileged::mm::phys_to_virt(phys.as_u64()) + page_off as u64;
            // SAFETY: `dst` 指向有效单页帧内区间；`seg <= page - page_off`；
            // 源切片独立且不重叠；`pages` 锁保证帧存活.
            unsafe {
                core::ptr::copy_nonoverlapping(src[done..].as_ptr(), dst as *mut u8, seg);
            }
            done += seg;
        }
        if end > self.len.load(Ordering::Acquire) {
            self.len.store(end, Ordering::Release);
        }
        Some(done)
    }

    /// 把文件截断/扩展到 `new_len` 字节.
    ///
    /// 缩容会移除完全落在新 EOF 之后的页并归还对象持有的帧引用；部分页尾清零.
    /// 仍在用户页表中的旧页由 leaf 自身引用保活，访问越界由缺页侧按
    /// `contains_offset` 拒绝. 失败仅发生于长度超出 `usize`.
    pub fn truncate_file(&self, new_len: u64) -> bool {
        let Ok(new_len) = usize::try_from(new_len) else {
            return false;
        };
        let page = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        if page == 0 {
            return false;
        }
        let mut removed: alloc::vec::Vec<PhysAddr> = alloc::vec::Vec::new();
        {
            let mut pages = self.pages.lock();
            let keep_pages = new_len.div_ceil(page);
            let cutoff = keep_pages.saturating_mul(page);
            let tail: alloc::vec::Vec<usize> = pages
                .keys()
                .copied()
                .filter(|base| *base >= cutoff)
                .collect();
            for base in tail {
                if let Some(phys) = pages.remove(&base) {
                    removed.push(phys);
                }
            }
            let tail_bytes = new_len % page;
            if tail_bytes != 0 {
                let base = new_len - tail_bytes;
                if let Some(phys) = pages.get(&base) {
                    let dst =
                        crate::privileged::mm::phys_to_virt(phys.as_u64()) + tail_bytes as u64;
                    // SAFETY: `base + tail_bytes == new_len` 位于该页内；写入长度
                    // `page - tail_bytes` 不越出单页帧；`pages` 锁保证帧存活.
                    unsafe {
                        core::ptr::write_bytes(dst as *mut u8, 0, page - tail_bytes);
                    }
                }
            }
            self.len.store(new_len, Ordering::Release);
        }
        for phys in removed {
            if pmm::get_pmm().frame_dec(phys) {
                super::release_frame(phys);
            }
        }
        true
    }
}

/// 从页物理地址快照按字节偏移拷贝一段数据到调用方切片.
///
/// `pages` 必须是 [`AnonShared::snapshot_pages`] 返回的快照且调用方仍持有对象
/// `Arc`; `offset` 以对象起始为 0, 允许跨页; 越界、页缺失或偏移溢出返回
/// `false` 且不保证 `dst` 内容. 成功返回 `true`.
#[must_use]
pub fn copy_pages_to_slice(pages: &[PhysAddr], offset: usize, dst: &mut [u8]) -> bool {
    let page_bytes = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
    if page_bytes == 0 {
        return dst.is_empty();
    }
    let Some(end) = offset.checked_add(dst.len()) else {
        return false;
    };
    let Some(total) = pages.len().checked_mul(page_bytes) else {
        return false;
    };
    if end > total {
        return false;
    }
    let mut src_off = offset;
    let mut done = 0usize;
    while done < dst.len() {
        let page_idx = src_off / page_bytes;
        let page_off = src_off % page_bytes;
        let seg_len = (dst.len() - done).min(page_bytes - page_off);
        let Some(page) = pages.get(page_idx) else {
            return false;
        };
        let src = crate::privileged::mm::phys_to_virt(page.as_u64()) + page_off as u64;
        // SAFETY: `src` 指向 `pages[page_idx]` 拥有的有效单页帧内的可读直射区
        // 字节区间 (`page_off + seg_len <= page_bytes`); `dst[done..]` 是本函数
        // 调用方的独立切片, 两区间不重叠; 调用方持有快照对应对象的 Arc 保证页
        // 未归还.
        unsafe {
            core::ptr::copy_nonoverlapping(
                src as *const u8,
                dst[done..done + seg_len].as_mut_ptr(),
                seg_len,
            );
        }
        done += seg_len;
        src_off += seg_len;
    }
    true
}

impl fmt::Debug for AnonShared {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AnonShared")
            .field("len", &self.len())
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
