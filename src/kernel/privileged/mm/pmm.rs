//! 物理内存管理器 (PMM) — Buddy 分配器
//!
//! 使用 buddy 分配器管理物理内存页, 提供 O(1) 空闲链表操作
//! 以及 O(log n) 释放合并.
//!
//! # 设计
//! - 阶数 0–9 (4 KB – 2 MB 连续块).
//! - Buddy 元数据建立前使用早期 (线性) 分配器.
//! - 保留位图用于 reserved 页跟踪和统计.
//! - 双向链表的索引式空闲链表 (prev/next 存独立 `FREE_LINKS` 数组,
//!   16 字节/页, 哨兵 = `u64::MAX`; 链表关系与物理页内容解耦, host 可测).
//! - 帧所有权槽存独立 `FRAME_OWNER` 数组 (16 字节/页: 分配点 + 最近归还点),
//!   使“二次释放 / 释放未分配帧”从静默腐败变为可点名归因的告警
//!   (语义与契约见 `PhysicalMemoryManager::note_frame_retired_site`).
//! - Buddy 合并使用按页的阶数元数据, 实现 O(1) 伙伴检查.
//!
//! # 安全
//! 所有修改都在内部 `AtomicBool` 自旋锁下进行.
#![deny(missing_docs)]

macro_rules! klog_pmm {
    ($($arg:tt)*) => {
        $crate::klog_info!(Memory, $($arg)*)
    };
}

use super::early_reserve::{
    EarlyRegion, MAX_EARLY_REGIONS, align_down_region, align_up_region, ranges_overlap,
};
use super::{MemoryInfo, NonNull, PAGE_SIZE, PageSize, PhysAddr, phys_to_virt};
use crate::privileged::sync::{IrqSaveFlags, disable_interrupts, restore_interrupts};
use core::cell::{Cell, UnsafeCell};
use core::panic::Location;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use crate::privileged::sync::IrqSpinLock;

use crate::privileged::sync::OnceLock;
const MAX_EARLY_ALLOCS: usize = 256;

/// 最大 buddy 阶数: 2^9 × 4 KB = 2 MB
///
/// `pub(crate)`: `Frame` 句柄析构需按同一界判定整块归还 (见 `frame.rs`),
/// 避免该界在 privileged 内出现第二份硬编码.
pub(crate) const MAX_BUDDY_ORDER: u8 = 9;
/// `buddy_meta` 中的哨兵值: 页面已分配 / 不是空闲链表头
const BUDDY_ALLOCATED: u8 = 0xFF;
/// 索引式空闲链表哨兵值: 表示链表头/尾 (无前驱或后继).
/// 不能用 0 — pfn 0 是合法物理页号.
const SENTINEL: u64 = u64::MAX;

/// 延迟清 COW 标记的待处理环容量.
///
/// 每项携带 pfn、破页发布代与目标 CPU 位图: 清标判据为"该项目标集合已追平代 >=
/// 该项代际", 不再要求无关在线核追平; 空目标集合立即满足.
const COW_PENDING_CAP: usize = 1024;

/// 延迟清 COW 标记的环条目.
#[derive(Clone, Copy)]
struct CowPendingEntry {
    pfn: usize,
    generation: u64,
    targets: crate::privileged::smp::CpuMask,
}

impl CowPendingEntry {
    const fn empty() -> Self {
        Self {
            pfn: 0,
            generation: 0,
            targets: [0; crate::privileged::smp::CPU_MASK_WORDS],
        }
    }
}

/// `CowPendingRing::push` 的结果.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CowPushOutcome {
    /// 新入环 (计数加一).
    Added,
    /// 同 pfn 已存在, 已合并代际与目标集合 (计数不变).
    Merged,
    /// 环满; 本次未入环, 溢出标置位.
    Overflow,
}

/// 每帧 COW 元数据槽的字节数: `state: u8` @0 + 对齐填充 + `token: u64` @8.
/// 16 字节对齐使 token 可直接按 u64 访问; 原来 1 字节的 `FRAME_COW` 区随之扩大 16 倍.
const COW_META_STRIDE: usize = 16;

/// 延迟清 COW 标记的待处理环 (仅持 PMM 锁时访问).
struct CowPendingRing {
    entries: [CowPendingEntry; COW_PENDING_CAP],
    head: usize,
    tail: usize,
    len: usize,
    overflow: bool,
}

impl CowPendingRing {
    /// 入环. 同 pfn 条目合并为更大代际与目标集合的并集 (等待更严格, 不提前清标);
    /// 环满置 overflow 并返回 Overflow.
    fn push(&mut self, entry: CowPendingEntry) -> CowPushOutcome {
        for i in 0..self.len {
            let idx = (self.head + i) % COW_PENDING_CAP;
            if self.entries[idx].pfn == entry.pfn {
                let old = self.entries[idx];
                let mut targets = [0; crate::privileged::smp::CPU_MASK_WORDS];
                for (w, slot) in targets.iter_mut().enumerate() {
                    *slot = old.targets[w] | entry.targets[w];
                }
                self.entries[idx] = CowPendingEntry {
                    pfn: entry.pfn,
                    generation: old.generation.max(entry.generation),
                    targets,
                };
                return CowPushOutcome::Merged;
            }
        }
        if self.len == COW_PENDING_CAP {
            self.overflow = true;
            return CowPushOutcome::Overflow;
        }
        self.entries[self.tail] = entry;
        self.tail = (self.tail + 1) % COW_PENDING_CAP;
        self.len += 1;
        CowPushOutcome::Added
    }

    /// 出环 (FIFO).
    fn pop(&mut self) -> Option<CowPendingEntry> {
        if self.len == 0 {
            return None;
        }
        let entry = self.entries[self.head];
        self.head = (self.head + 1) % COW_PENDING_CAP;
        self.len -= 1;
        Some(entry)
    }

    /// 把刚弹出的条目放回队尾 (调用方须先 `pop`, 当前必有空位).
    fn push_back(&mut self, entry: CowPendingEntry) {
        debug_assert!(self.len < COW_PENDING_CAP, "push_back requires a free slot");
        self.entries[self.tail] = entry;
        self.tail = (self.tail + 1) % COW_PENDING_CAP;
        self.len += 1;
    }
}

/// 进行中的"已破 COW、待发布代" (COW 字节值 2) 个数上限.
///
/// 2 状态只存在于 `cow_handle_fault` 释放 `VMM_LOCK` 到 `frame_cow_arm_clear` 之间,
/// 窗口极短; 256 足以覆盖任何在线核并发破页数. 待处理环满时 fail-closed 放弃
/// 延迟清标 (保留 3, 不猜测目标集合、不做全量清标), 由后续帧归还/再 fork 覆盖.
/// 延迟清标 token 发生器; 0 保留为"无 token".
static COW_DEFER_TOKEN: AtomicU64 = AtomicU64::new(0);

/// 延迟清标待处理环的 `Sync` 包装.
///
/// 裸 `UnsafeCell` 不是 `Sync`; 本包装把"仅持 PMM 锁访问"的约束写在类型层注释里,
/// 供全局静态放置.
struct CowPendingCell(UnsafeCell<CowPendingRing>);

// SAFETY: `COW_PENDING_RING` 只允许在持有 PMM 自旋锁时访问 (见
// `PhysicalMemoryManager::cow_pending_ring`), 锁保证单写者; 与 PMM 其余元数据
// 同锁序. `Sync` 仅用于全局静态放置, 不表示可无锁并发访问.
unsafe impl Sync for CowPendingCell {}

/// 待处理环内条目数, 供 `release_tail` 廉价门控.
///
/// 计的是**环条目**, 不是 COW 字节为 3 的帧数: 一个已 armed 的 pfn 被重新 fork/
/// 归还后, 旧条目仍留在环里, 由下一次代追平的排空消费; 这样计数不会与环长度脱节.
static COW_PENDING_COUNT: AtomicUsize = AtomicUsize::new(0);

/// 延迟清标待处理环; 仅持 PMM 锁时访问.
static COW_PENDING_RING: CowPendingCell = CowPendingCell(UnsafeCell::new(CowPendingRing {
    entries: [const { CowPendingEntry::empty() }; COW_PENDING_CAP],
    head: 0,
    tail: 0,
    len: 0,
    overflow: false,
}));

/// 待处理环进入溢出态的次数.
///
/// 溢出时未入环的帧保留 COW=3 (fail-closed 不猜测其目标集合, 不提前清标; 由后续
/// 帧归还/再 fork 覆盖). 本计数让溢出从不可见变为可观测.
static COW_PENDING_OVERFLOW_EVENTS: AtomicU64 = AtomicU64::new(0);

/// 分配失败注入的"未武装"标记 (见 `PhysicalMemoryManager::alloc_fail_countdown`).
#[cfg(any(test, feature = "kernel_test"))]
const ALLOC_FAIL_DISARMED: u32 = u32::MAX;

/// 物理 RAM 基地址
/// `x86_64`: 0 (multiboot 给出的物理内存从 0 开始)
/// aarch64: 0x40000000 (QEMU virt 机器 RAM 基址)
#[cfg(target_arch = "x86_64")]
pub(crate) const RAM_BASE: u64 = 0;
#[cfg(target_arch = "aarch64")]
pub(crate) const RAM_BASE: u64 = 0x4000_0000;

#[inline]
fn phys_to_page(phys: u64) -> u64 {
    (phys - RAM_BASE) / PAGE_SIZE
}

#[inline]
fn page_to_phys(page: u64) -> u64 {
    RAM_BASE + page * PAGE_SIZE
}

/// 将页数向上取整到 2 的幂 → 对应 buddy 阶数
///
/// T2-2: 策略已提取到 `pmm_trait::PmmPolicy`, 本函数保留为内部快捷路径
/// (直接调用 `current_pmm_policy().count_to_order()`).
#[inline]
fn count_to_order(count: usize) -> u8 {
    super::pmm_trait::current_pmm_policy().count_to_order(count, MAX_BUDDY_ORDER)
}

#[derive(Clone, Copy)]
struct EarlyAlloc {
    addr: u64,
    size: u64,
}

impl EarlyAlloc {
    /// 构造全零 (地址 0 / 大小 0) 的早期分配记录, 供 `const` 数组初始化使用.
    pub const fn const_default() -> Self {
        Self { addr: 0, size: 0 }
    }
}

// ---- 索引式双向空闲链表节点, 存于独立 FREE_LINKS 数组 (16 字节/项) ----
// H-01 (2026-09-06): 由侵入式 (FreeNode 存物理页内) 改为索引式,
// prev/next 存相邻空闲块头 pfn, 链表关系与物理页内容解耦, host 可测.
#[repr(C)]
pub(crate) struct FreeIndex {
    prev: u64,
    next: u64,
}

/// 帧所有权槽 (与 [`FreeIndex`] 同法: 独立数组按 pfn 索引, 16 字节/帧).
///
/// 两槽都是 `Location::caller()` 返回的 `&'static Location` 指针 (指向 .rodata
/// 静态对象), `0` = 无记录. 写入点唯一 ([`PhysicalMemoryManager::note_frame_alloc`]
/// / [`PhysicalMemoryManager::note_frame_retired_site`]), 读取点唯一
/// ([`PhysicalMemoryManager::do_free`] 的异常归还告警).
///
/// `#[repr(C)]`: 本结构经 `*mut u8` 区段指针转接, 字段顺序必须与内存布局一致
/// (两槽在告警中各自对应“分配点 / 归还点”, 颠转会直接送错归因).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct OwnerIndex {
    /// 分配点 (帧当前归属的建立者).
    alloc_site: u64,
    /// 最近一次归还 / 退役点.
    release_site: u64,
}

/// 无记录站点在告警中的占位文本.
const OWNER_SITE_NONE: &str = "<无记录>";

// === E3: unsafe 集中化 — 裸指针子模块 ===
//
// buddy 分配器内部涉及的所有裸指针解引用都
// 封装在这里.  外层 `PhysicalMemoryManager` 方法只调用
// safe 包装器, 使 buddy 分配算法本身保持 safe Rust.
pub(crate) mod raw {
    /// 清零一段内存.
    ///
    /// # Safety
    /// - `ptr` 必须指向 `len` 字节的合法可写区
    #[inline]
    pub unsafe fn zero_memory(ptr: *mut u8, len: usize) {
        // SAFETY: 可写区契约按上方 `# Safety` 履行 —— 本函数的内核调用面是
        // RawMetaStore::setup_bitmap/counts/owner/cow, 传入的都是 phys_to_virt(区段物理
        // 基址) 的内核直射 VA, 区段页对齐且尚未交给分配器使用. ptr 已是 *mut u8,
        // write_bytes 按字节计数写满 len, 不越界.
        unsafe {
            core::ptr::write_bytes(ptr, 0, len);
        }
    }

    /// 用指定字节值填充一段内存.
    ///
    /// # Safety
    /// - `ptr` 必须指向 `len` 字节的合法可写区
    #[inline]
    pub unsafe fn fill_memory(ptr: *mut u8, val: u8, len: usize) {
        // SAFETY: 可写区判据同 zero_memory (调用方履行 `# Safety`); 区别在填充值由
        // 调用方给定并负责其语义 —— setup_meta 填 BUDDY_ALLOCATED 标记, setup_links
        // 填 0xFF 使每个 u64 拼成 u64::MAX 哨兵. 本函数只按字节写满 len, 不解释 val.
        unsafe {
            core::ptr::write_bytes(ptr, val, len);
        }
    }

    /// 整段复制内存 (两区不得重叠).
    ///
    /// # Safety
    /// - `dst` 必须指向 `len` 字节的合法可写区, `src` 指向 `len` 字节的合法可读区
    /// - 两区互不重叠
    #[inline]
    pub unsafe fn copy_memory(dst: *mut u8, src: *const u8, len: usize) {
        // SAFETY: 唯一调用面是 RawMetaStore::copy_payload (relocate_early_regions):
        // 源区在引导窗内、目的区在窗外新拨地址, 两区互斥 ⇒ 满足 copy_nonoverlapping
        // 的不重叠前提; 两侧都是 phys_to_virt 的内核直射 VA, 各 len 字节可读/可写,
        // 且搬移发生在启动期单核、PMM 尚未对外分配时, 无并发写者.
        unsafe {
            core::ptr::copy_nonoverlapping(src, dst, len);
        }
    }
}

// ============================================================================
// H-04 (2026-09-09): MetaStore — 内存元数据载体统一访问接口
//
// buddy 分配器对 3 类外部内存载体 (bitmap / buddy_meta / FREE_LINKS) 与
// 链表头 (buddy_heads) 的统一抽象访问. 生产实现 `RawMetaStore` 基于
// `phys + KERNEL_BASE` 裸指针 (行为与 H-04 改造前一致); host 测试实现
// `VecMetaStore` 基于 `Vec<u8>`/`Vec<u64>` 堆载体 (构造注入), 使
// init_bitmap 与全部 buddy 算法仅一份代码, 无测试/生产分叉
// (B08-12 路线 C 核心).
//
// `buddy_heads` 是 `PhysicalMemoryManager` 结构体内部字段: 生产 `RawMetaStore`
// 构造时接收该字段指针 (init_bitmap 单线程启动期创建, self 不移动,
// buddy 就绪后仅在 PMM 锁下访问, 故指针稳定); host 测试 `VecMetaStore`
// 以 `Vec<u64>` 惰性模拟 (初始 SENTINEL, 与生产初始态一致).
// ============================================================================

/// 内存元数据载体接口 — buddy 分配器对 bitmap / `buddy_meta` / `FREE_LINKS` 的统一访问
///
/// # 实现
/// - [`RawMetaStore`]: 生产实现, 基于 `phys + KERNEL_BASE` 裸指针 (行为不变)
/// - `VecMetaStore`: host 测试实现, 基于 `Vec<u8>` 堆载体 (构造注入)
///
/// # 安全
/// 所有读写方法都要求调用方持有 PMM 锁 (buddy 算法持锁执行);
/// `setup_*` 仅在 `init_bitmap` 单线程启动期调用.
///
/// # Send/Sync
/// 本 trait 不声明 `Send + Sync` 上界: 载体实现 (含 `RefCell` 的
/// `VecMetaStore`) 的并发安全性由 `PhysicalMemoryManager` 的
/// `unsafe impl Sync` (PMM 锁互斥保证) 承担.
pub trait MetaStore {
    /// 预置 bitmap 载体: 清零 `bytes` 字节并记录区段 (`init_bitmap` 调用)
    fn setup_bitmap(&mut self, phys: u64, bytes: usize);
    /// 预置 `buddy_meta` 载体: 填充 `BUDDY_ALLOCATED` (0xFF) 并记录区段
    fn setup_meta(&mut self, phys: u64, bytes: usize);
    /// 预置 `FREE_LINKS` 载体: 填充 0xFF (=SENTINEL) 并记录区段
    fn setup_links(&mut self, phys: u64, bytes: usize);
    /// 预置帧持有计数载体: 清零 `bytes` 字节并记录区段 (`init_bitmap` 调用)
    fn setup_counts(&mut self, phys: u64, bytes: usize);
    /// 预置帧所有权载体: 清零 `bytes` 字节并记录区段 (`init_bitmap` 调用)
    fn setup_owner(&mut self, phys: u64, bytes: usize);
    /// 预置 COW 待破标记载体: 清零 `bytes` 字节并记录区段 (`init_bitmap` 调用)
    fn setup_cow(&mut self, phys: u64, bytes: usize);

    /// 置位 bitmap 第 `bit` 位 (载体未就绪/越界时静默跳过)
    fn bitmap_set(&self, bit: usize);
    /// 清位 bitmap 第 `bit` 位 (载体未就绪/越界时静默跳过)
    fn bitmap_clear(&self, bit: usize);
    /// 测试 bitmap 第 `bit` 位 (越界返回 false)
    fn bitmap_test(&self, bit: usize) -> bool;
    /// 统计 bitmap 空闲位数 (清零位个数)
    fn bitmap_count_free(&self) -> u64;
    /// bitmap 长度 (u32 word 数; 载体未就绪返回 0)
    fn bitmap_words(&self) -> usize;

    /// 读 `buddy_meta[idx]` (0xFF=已分配, `0..=MAX_BUDDY_ORDER=空闲块头阶数`)
    fn meta_read(&self, idx: usize) -> u8;
    /// 写 `buddy_meta[idx]`
    fn meta_write(&self, idx: usize, val: u8);

    /// 读帧持有计数 (按 pfn 索引; 0 = 未计数帧, 见 `frame_inc`/`frame_dec` 契约)
    fn counts_read(&self, idx: usize) -> u8;
    /// 写帧持有计数 (载体未就绪/越界时静默跳过)
    fn counts_write(&self, idx: usize, val: u8);

    /// 读帧所有权槽 (返回 (分配点, 最近归还点) 两个 Location 指针; 0 = 无记录)
    fn owner_read(&self, idx: usize) -> (u64, u64);
    /// 写帧分配点 (同时清归还点 —— 新所有者开始持有)
    fn owner_mark_alloc(&self, idx: usize, site: u64);
    /// 写帧归还点 (保留分配点归因)
    fn owner_mark_release(&self, idx: usize, site: u64);

    /// 读 COW 待破标记 (按 pfn 索引; 0 = 该帧未被写保护待破, 见 `frame_cow_mark` 契约)
    fn cow_read(&self, idx: usize) -> u8;
    /// 写 COW 待破标记 (载体未就绪/越界时静默跳过)
    fn cow_write(&self, idx: usize, val: u8);

    /// 读 COW 延迟清标 token (与状态 2 配对; 0 = 无 token)
    fn cow_token_read(&self, idx: usize) -> u64;
    /// 写 COW 延迟清标 token
    fn cow_token_write(&self, idx: usize, val: u64);

    /// 读 `FREE_LINKS[idx].prev` (存前驱块头 pfn, SENTINEL=无前驱)
    fn links_read_prev(&self, idx: usize) -> u64;
    /// 读 `FREE_LINKS[idx].next` (存后继块头 pfn, SENTINEL=无后继)
    fn links_read_next(&self, idx: usize) -> u64;
    /// 写 `FREE_LINKS[idx].prev`
    fn links_set_prev(&self, idx: usize, val: u64);
    /// 写 `FREE_LINKS[idx].next`
    fn links_set_next(&self, idx: usize, val: u64);

    /// 读第 `order` 阶空闲链表头 (存块头 pfn, SENTINEL=空链表)
    fn heads_get(&self, order: u8) -> u64;
    /// 写第 `order` 阶空闲链表头 (存块头 pfn)
    fn heads_set(&self, order: u8, pfn: u64);

    /// 整段复制引导交付区载荷 (`src_phys` → `dst_phys`, `bytes` 字节).
    ///
    /// 供早期搬移使用 (见 `PhysicalMemoryManager::relocate_early_regions`):
    /// 与元数据六区一样, 载荷所在的物理内存也经载体访问, 使搬移路径在 host 侧
    /// 以同一份算法运行. 调用方保证两区均已映射且互不重叠.
    fn copy_payload(&self, dst_phys: u64, src_phys: u64, bytes: usize);
}

/// 生产 `MetaStore` 实现 — 基于 `phys + KERNEL_BASE` 裸指针
///
/// 与 H-04 改造前的行为完全一致: bitmap 走 `AtomicU32` 位操作,
/// `buddy_meta` / `FREE_LINKS` 走裸指针读写. 仅在 `init_bitmap` 中构造
/// (buddy 就绪后指针固定, 之后仅在 PMM 锁下访问).
#[repr(C)]
pub struct RawMetaStore {
    /// bitmap 段虚拟地址 (u32 word 数组, 原子位操作)
    bitmap: Option<NonNull<u32>>,
    /// bitmap 长度 (u32 word 数), 越界位操作静默跳过
    bitmap_words: usize,
    /// `buddy_meta` 段虚拟地址 (按页 1 字节)
    meta: Option<NonNull<u8>>,
    /// 帧持有计数段虚拟地址 (按 pfn 1 字节)
    counts: Option<NonNull<u8>>,
    /// 帧所有权槽段虚拟地址 (按 pfn 1 个 [`OwnerIndex`])
    owner: Option<NonNull<OwnerIndex>>,
    /// COW 元数据段虚拟地址 (按 pfn 16 字节: state @0 + token @8)
    cow: Option<NonNull<u8>>,
    /// `FREE_LINKS` 段虚拟地址 (`FreeIndex` = prev/next 各 u64)
    links: Option<NonNull<FreeIndex>>,
    /// 宿主 `PhysicalMemoryManager.buddy_heads` 字段地址
    /// (`init_bitmap` 单线程创建时传入, self 不移动, 锁保护下访问)
    heads: *mut [u64; MAX_BUDDY_ORDER as usize + 1],
}

impl RawMetaStore {
    /// 构造生产 `MetaStore` 实现, 绑定宿主 `buddy_heads` 字段指针.
    ///
    /// 各元数据载体区段先留空, 由后续 `setup_*` 调用记录虚拟地址.
    pub const fn new(heads: *mut [u64; MAX_BUDDY_ORDER as usize + 1]) -> Self {
        Self {
            bitmap: None,
            bitmap_words: 0,
            meta: None,
            counts: None,
            owner: None,
            cow: None,
            links: None,
            heads,
        }
    }
}

impl MetaStore for RawMetaStore {
    fn setup_bitmap(&mut self, phys: u64, bytes: usize) {
        let virt = phys_to_virt(phys) as *mut u8;
        // SAFETY: virt 由 init_bitmap 计算 (phys + KERNEL_BASE 内核映射区),
        // bytes 为该区段长度, 区段已按页对齐且未他用.
        unsafe { raw::zero_memory(virt, bytes) };
        self.bitmap = NonNull::new(virt as usize as *mut u32);
        self.bitmap_words = bytes / 4;
    }

    fn setup_meta(&mut self, phys: u64, bytes: usize) {
        let virt = phys_to_virt(phys) as *mut u8;
        // SAFETY: 同上; 0xFF 预置 = BUDDY_ALLOCATED (与 H-04 之前行为一致)
        unsafe { raw::fill_memory(virt, BUDDY_ALLOCATED, bytes) };
        self.meta = NonNull::new(virt);
    }

    fn setup_links(&mut self, phys: u64, bytes: usize) {
        let virt = phys_to_virt(phys) as *mut u8;
        // SAFETY: 同上; 0xFF 字节填充 → 每个 u64 字段 = u64::MAX = SENTINEL (链表空态)
        unsafe { raw::fill_memory(virt, 0xFF, bytes) };
        self.links = NonNull::new(virt as usize as *mut FreeIndex);
    }

    fn setup_counts(&mut self, phys: u64, bytes: usize) {
        let virt = phys_to_virt(phys) as *mut u8;
        // SAFETY: virt 由 init_bitmap 计算 (phys + KERNEL_BASE 内核映射区),
        // bytes 为该区段长度, 区段已按页对齐且未他用; 清零 = 全部帧"未计数"
        unsafe { raw::zero_memory(virt, bytes) };
        self.counts = NonNull::new(virt);
    }

    fn setup_owner(&mut self, phys: u64, bytes: usize) {
        let virt = phys_to_virt(phys) as *mut u8;
        // SAFETY: 同上; 清零 = 两槽均为"无记录"(0), 与帧尚未被 PMM 分配一致
        unsafe { raw::zero_memory(virt, bytes) };
        self.owner = NonNull::new(virt as usize as *mut OwnerIndex);
    }

    fn setup_cow(&mut self, phys: u64, bytes: usize) {
        let virt = phys_to_virt(phys) as *mut u8;
        // SAFETY: 同上; 清零 = 全部帧"未标记", 与帧尚未被 fork 写保护一致
        unsafe { raw::zero_memory(virt, bytes) };
        self.cow = NonNull::new(virt);
    }

    fn bitmap_set(&self, bit: usize) {
        let Some(bmp) = self.bitmap else { return };
        let word = bit / 32;
        if word < self.bitmap_words {
            // SAFETY: word < bitmap_words 保证访问有效; bmp 在 setup_bitmap 中建立
            unsafe {
                let p = bmp.as_ptr().add(word) as *const AtomicU32;
                (*p).fetch_or(1u32 << (bit % 32), Ordering::Relaxed);
            }
        }
    }

    fn bitmap_clear(&self, bit: usize) {
        let Some(bmp) = self.bitmap else { return };
        let word = bit / 32;
        if word < self.bitmap_words {
            // SAFETY: word < bitmap_words 保证访问有效; bmp 在 setup_bitmap 中建立
            unsafe {
                let p = bmp.as_ptr().add(word) as *const AtomicU32;
                (*p).fetch_and(!(1u32 << (bit % 32)), Ordering::Relaxed);
            }
        }
    }

    fn bitmap_test(&self, bit: usize) -> bool {
        let Some(bmp) = self.bitmap else { return false };
        let word = bit / 32;
        if word < self.bitmap_words {
            // SAFETY: word < bitmap_words 保证访问有效; bmp 在 setup_bitmap 中建立
            unsafe {
                let p = bmp.as_ptr().add(word) as *const AtomicU32;
                (*p).load(Ordering::Relaxed) & (1u32 << (bit % 32)) != 0
            }
        } else {
            false
        }
    }

    fn bitmap_count_free(&self) -> u64 {
        let Some(bmp) = self.bitmap else { return 0 };
        let mut free: u64 = 0;
        for w in 0..self.bitmap_words {
            // SAFETY: w < bitmap_words 保证访问有效; bmp 在 setup_bitmap 中建立
            unsafe {
                let p = bmp.as_ptr().add(w) as *const AtomicU32;
                free += u64::from((!(*p).load(Ordering::Relaxed)).count_ones());
            }
        }
        free
    }

    fn bitmap_words(&self) -> usize {
        self.bitmap_words
    }

    fn meta_read(&self, idx: usize) -> u8 {
        let Some(meta) = self.meta else {
            // 载体未就绪: 返回已分配态 (保守, 阻止误合并)
            return BUDDY_ALLOCATED;
        };
        // SAFETY: 调用方须保证 idx < total_pages; meta 在 setup_meta 中建立 (buddy 就绪后)
        unsafe { *meta.as_ptr().add(idx) }
    }

    fn meta_write(&self, idx: usize, val: u8) {
        let Some(meta) = self.meta else { return };
        // SAFETY: 调用方须保证 idx < total_pages; meta 在 setup_meta 中建立 (buddy 就绪后)
        unsafe {
            *meta.as_ptr().add(idx) = val;
        }
    }

    fn counts_read(&self, idx: usize) -> u8 {
        let Some(counts) = self.counts else {
            // 载体未就绪 (bitmap 就绪前): 视为未计数 (0), 归还走传统路径
            return 0;
        };
        // SAFETY: 调用方须保证 idx < total_pages; counts 在 setup_counts 中建立
        unsafe { *counts.as_ptr().add(idx) }
    }

    fn counts_write(&self, idx: usize, val: u8) {
        let Some(counts) = self.counts else { return };
        // SAFETY: 调用方须保证 idx < total_pages; counts 在 setup_counts 中建立
        unsafe {
            *counts.as_ptr().add(idx) = val;
        }
    }

    fn owner_read(&self, idx: usize) -> (u64, u64) {
        let Some(owner) = self.owner else {
            // 载体未就绪 (bitmap 就绪前): 两槽均为无记录
            return (0, 0);
        };
        // SAFETY: 调用方须保证 idx < total_pages; owner 在 setup_owner 中建立
        // (`#[repr(C)]` 保证转接后字段顺序与区段布局一致).
        unsafe {
            let slot = &*owner.as_ptr().add(idx);
            (slot.alloc_site, slot.release_site)
        }
    }

    fn owner_mark_alloc(&self, idx: usize, site: u64) {
        let Some(owner) = self.owner else { return };
        // SAFETY: 同上; 新所有者开始持有 —— 同时抹去上一手的归还点
        unsafe {
            let slot = &mut *owner.as_ptr().add(idx);
            slot.alloc_site = site;
            slot.release_site = 0;
        }
    }

    fn owner_mark_release(&self, idx: usize, site: u64) {
        let Some(owner) = self.owner else { return };
        // SAFETY: 同上; 仅改写归还点, 保留分配点供二次释放告警归因
        unsafe {
            (*owner.as_ptr().add(idx)).release_site = site;
        }
    }

    fn cow_read(&self, idx: usize) -> u8 {
        let Some(cow) = self.cow else {
            // 载体未就绪 (bitmap 就绪前): 视为未标记
            return 0;
        };
        // SAFETY: 调用方须保证 idx < total_pages; cow 在 setup_cow 中建立, 槽距 16B.
        unsafe { *cow.as_ptr().add(idx * COW_META_STRIDE) }
    }

    fn cow_write(&self, idx: usize, val: u8) {
        let Some(cow) = self.cow else { return };
        // SAFETY: 调用方须保证 idx < total_pages; cow 在 setup_cow 中建立, 槽距 16B.
        unsafe {
            *cow.as_ptr().add(idx * COW_META_STRIDE) = val;
        }
    }

    fn cow_token_read(&self, idx: usize) -> u64 {
        let Some(cow) = self.cow else { return 0 };
        let mut bytes = [0u8; 8];
        // SAFETY: pfn 经 `frame_counts_pfn`/`counts_in_range` 判定 idx < total_pages; 槽基址 16B 对齐, +8 起 8 字节落在 cow 区内.
        // 用字节复制避免 *mut u8 → *mut u64 的对齐断言 (槽本身 16B 对齐).
        unsafe {
            core::ptr::copy_nonoverlapping(
                cow.as_ptr().add(idx * COW_META_STRIDE + 8),
                bytes.as_mut_ptr(),
                8,
            );
        }
        u64::from_le_bytes(bytes)
    }

    fn cow_token_write(&self, idx: usize, val: u64) {
        let Some(cow) = self.cow else { return };
        let bytes = val.to_le_bytes();
        // SAFETY: 同上, 目标 8 字节在 cow 区内.
        unsafe {
            core::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                cow.as_ptr().add(idx * COW_META_STRIDE + 8),
                8,
            );
        }
    }

    fn links_read_prev(&self, idx: usize) -> u64 {
        let Some(links) = self.links else {
            return SENTINEL;
        };
        // SAFETY: 调用方须保证 idx < total_pages; links 在 setup_links 中建立 (buddy 就绪后)
        unsafe { (*links.as_ptr().add(idx)).prev }
    }

    fn links_read_next(&self, idx: usize) -> u64 {
        let Some(links) = self.links else {
            return SENTINEL;
        };
        // SAFETY: 调用方须保证 idx < total_pages; links 在 setup_links 中建立 (buddy 就绪后)
        unsafe { (*links.as_ptr().add(idx)).next }
    }

    fn links_set_prev(&self, idx: usize, val: u64) {
        let Some(links) = self.links else { return };
        // SAFETY: 调用方须保证 idx < total_pages; links 在 setup_links 中建立 (buddy 就绪后)
        unsafe {
            (*links.as_ptr().add(idx)).prev = val;
        }
    }

    fn links_set_next(&self, idx: usize, val: u64) {
        let Some(links) = self.links else { return };
        // SAFETY: 调用方须保证 idx < total_pages; links 在 setup_links 中建立 (buddy 就绪后)
        unsafe {
            (*links.as_ptr().add(idx)).next = val;
        }
    }

    fn heads_get(&self, order: u8) -> u64 {
        // SAFETY: heads 指针在构造时指向宿主 buddy_heads 字段 (init_bitmap
        // 单线程创建, self 不移动); order <= MAX_BUDDY_ORDER; 调用方持锁.
        unsafe { (*self.heads)[order as usize] }
    }

    fn heads_set(&self, order: u8, pfn: u64) {
        // SAFETY: 同上, 锁保护下写宿主 buddy_heads 字段.
        unsafe {
            (*self.heads)[order as usize] = pfn;
        }
    }

    fn copy_payload(&self, dst_phys: u64, src_phys: u64, bytes: usize) {
        // SAFETY: 调用方 (relocate_early_regions) 保证源区由引导器装入且经引导
        // 页表映射、目的区刚从 early_current 拨出仍在直射区窗口内, 两区互斥
        // (源在引导窗内, 目的在窗外); 启动期单核无并发写者.
        unsafe {
            raw::copy_memory(
                phys_to_virt(dst_phys) as *mut u8,
                phys_to_virt(src_phys) as *const u8,
                bytes,
            );
        }
    }
}

/// host 测试 `MetaStore` 实现 — 基于 `Vec<u8>` 堆载体 (构造注入)
///
/// bitmap / `buddy_meta` / `FREE_LINKS` 分别用独立 Vec 模拟, `setup_*` 时创建
/// (与生产载体等长), 读写为纯内存操作, 单线程测试语义.
/// 仅 `host-test` / `test` 配置下编译, 生产二进制不含 (避免死代码).
#[cfg(any(test, feature = "host-test"))]
use core::cell::RefCell;

#[cfg(any(test, feature = "host-test"))]
/// host 测试用 `MetaStore`: 以堆 `Vec<u8>` 模拟 bitmap / buddy 元数据 / 空闲链等载体.
pub struct VecMetaStore {
    /// bitmap 载体 (字节数组模拟 u32 word, 小端)
    bitmap: RefCell<Option<Vec<u8>>>,
    /// bitmap 长度 (u32 word 数), 越界位操作静默跳过
    bitmap_words: usize,
    /// `buddy_meta` 载体 (按页 1 字节)
    meta: RefCell<Option<Vec<u8>>>,
    /// 帧持有计数载体 (按 pfn 1 字节)
    counts: RefCell<Option<Vec<u8>>>,
    /// 帧所有权槽载体 (每项 16 字节 = 分配点/归还点 各 u64)
    owner: RefCell<Option<Vec<u8>>>,
    /// COW 待破标记载体 (按 pfn 1 字节)
    cow: RefCell<Option<Vec<u8>>>,
    /// `FREE_LINKS` 载体 (每项 16 字节 = prev/next 各 u64)
    links: RefCell<Option<Vec<u8>>>,
    /// `buddy_heads` 载体 (每阶一个 u64 pfn; 惰性扩容, 未写阶 = SENTINEL)
    heads: RefCell<Vec<u64>>,
    /// 物理内存影子 (按物理地址线性索引; 惰性扩容), 供引导交付区搬移的载荷复制
    ram: RefCell<Vec<u8>>,
}

#[cfg(any(test, feature = "host-test"))]
impl VecMetaStore {
    /// 构造空载体的 host 测试 `MetaStore` 实现 (各载体待 `setup_*` 惰性分配).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            bitmap: RefCell::new(None),
            bitmap_words: 0,
            meta: RefCell::new(None),
            counts: RefCell::new(None),
            owner: RefCell::new(None),
            cow: RefCell::new(None),
            links: RefCell::new(None),
            heads: RefCell::new(Vec::new()),
            ram: RefCell::new(Vec::new()),
        }
    }

    /// 向物理内存影子预置一段载荷 (模拟引导器把归档装入它自选的地址).
    ///
    /// 须在 `inject_meta_store` 之前调用 —— 注入后载体归 PMM 所有.
    pub fn seed_ram(&self, phys: u64, bytes: &[u8]) {
        let start = crate::privileged::glue::usize_from_u64(phys);
        let mut ram = self.ram.borrow_mut();
        if ram.len() < start + bytes.len() {
            ram.resize(start + bytes.len(), 0);
        }
        ram[start..start + bytes.len()].copy_from_slice(bytes);
    }

    /// 读回物理内存影子的一段 (越界部分补 0, 与惰性扩容语义一致).
    #[must_use]
    pub fn ram_read(&self, phys: u64, len: usize) -> Vec<u8> {
        let start = crate::privileged::glue::usize_from_u64(phys);
        let ram = self.ram.borrow();
        let mut out = vec![0u8; len];
        let avail = ram.len().saturating_sub(start).min(len);
        out[..avail].copy_from_slice(&ram[start..start + avail]);
        out
    }
}

#[cfg(any(test, feature = "host-test"))]
impl Default for VecMetaStore {
    /// 等价于 [`VecMetaStore::new`] 的空载体构造.
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, feature = "host-test"))]
impl MetaStore for VecMetaStore {
    fn setup_bitmap(&mut self, _phys: u64, bytes: usize) {
        *self.bitmap.borrow_mut() = Some(vec![0u8; bytes]);
        self.bitmap_words = bytes / 4;
    }

    fn setup_meta(&mut self, _phys: u64, bytes: usize) {
        *self.meta.borrow_mut() = Some(vec![BUDDY_ALLOCATED; bytes]);
    }

    fn setup_links(&mut self, _phys: u64, bytes: usize) {
        // 0xFF 字节填充 → 每 u64 = u64::MAX = SENTINEL (链表空态, 与生产一致)
        *self.links.borrow_mut() = Some(vec![0xFFu8; bytes]);
    }

    fn bitmap_set(&self, bit: usize) {
        let mut bmp = self.bitmap.borrow_mut();
        let Some(b) = bmp.as_mut() else { return };
        let word = bit / 32;
        if word < self.bitmap_words {
            let byte = word * 4 + (bit % 32) / 8;
            b[byte] |= 1u8 << ((bit % 32) % 8);
        }
    }

    fn bitmap_clear(&self, bit: usize) {
        let mut bmp = self.bitmap.borrow_mut();
        let Some(b) = bmp.as_mut() else { return };
        let word = bit / 32;
        if word < self.bitmap_words {
            let byte = word * 4 + (bit % 32) / 8;
            b[byte] &= !(1u8 << ((bit % 32) % 8));
        }
    }

    fn bitmap_test(&self, bit: usize) -> bool {
        let bmp = self.bitmap.borrow();
        let Some(b) = bmp.as_ref() else { return false };
        let word = bit / 32;
        if word < self.bitmap_words {
            let byte = word * 4 + (bit % 32) / 8;
            b[byte] & (1u8 << ((bit % 32) % 8)) != 0
        } else {
            false
        }
    }

    fn bitmap_count_free(&self) -> u64 {
        let bmp = self.bitmap.borrow();
        let Some(b) = bmp.as_ref() else { return 0 };
        b.iter().map(|&x| u64::from((!x).count_ones())).sum()
    }

    fn bitmap_words(&self) -> usize {
        self.bitmap_words
    }

    fn meta_read(&self, idx: usize) -> u8 {
        let meta = self.meta.borrow();
        meta.as_ref()
            .and_then(|m| m.get(idx))
            .copied()
            .unwrap_or(BUDDY_ALLOCATED)
    }

    fn meta_write(&self, idx: usize, val: u8) {
        let mut meta = self.meta.borrow_mut();
        if let Some(m) = meta.as_mut()
            && let Some(slot) = m.get_mut(idx)
        {
            *slot = val;
        }
    }

    fn setup_counts(&mut self, _phys: u64, bytes: usize) {
        *self.counts.borrow_mut() = Some(vec![0u8; bytes]);
    }

    fn setup_owner(&mut self, _phys: u64, bytes: usize) {
        // 清零 = 两槽均为无记录 (与生产载体一致)
        *self.owner.borrow_mut() = Some(vec![0u8; bytes]);
    }

    fn setup_cow(&mut self, _phys: u64, bytes: usize) {
        // 清零 = 全部帧未标记 (与生产载体一致)
        *self.cow.borrow_mut() = Some(vec![0u8; bytes]);
    }

    fn counts_read(&self, idx: usize) -> u8 {
        let counts = self.counts.borrow();
        counts
            .as_ref()
            .and_then(|c| c.get(idx))
            .copied()
            .unwrap_or(0)
    }

    fn counts_write(&self, idx: usize, val: u8) {
        let mut counts = self.counts.borrow_mut();
        if let Some(c) = counts.as_mut()
            && let Some(slot) = c.get_mut(idx)
        {
            *slot = val;
        }
    }

    fn owner_read(&self, idx: usize) -> (u64, u64) {
        let owner = self.owner.borrow();
        let Some(o) = owner.as_ref() else {
            return (0, 0);
        };
        let off = idx * 16;
        if off + 16 > o.len() {
            return (0, 0);
        }
        (
            u64::from_le_bytes(o[off..off + 8].try_into().expect("owner alloc site")),
            u64::from_le_bytes(o[off + 8..off + 16].try_into().expect("owner release site")),
        )
    }

    fn owner_mark_alloc(&self, idx: usize, site: u64) {
        let mut owner = self.owner.borrow_mut();
        let Some(o) = owner.as_mut() else { return };
        let off = idx * 16;
        if off + 16 > o.len() {
            return;
        }
        o[off..off + 8].copy_from_slice(&site.to_le_bytes());
        // 新所有者开始持有 —— 抹去上一手的归还点
        o[off + 8..off + 16].copy_from_slice(&0u64.to_le_bytes());
    }

    fn owner_mark_release(&self, idx: usize, site: u64) {
        let mut owner = self.owner.borrow_mut();
        let Some(o) = owner.as_mut() else { return };
        let off = idx * 16 + 8;
        if off + 8 > o.len() {
            return;
        }
        o[off..off + 8].copy_from_slice(&site.to_le_bytes());
    }

    fn cow_read(&self, idx: usize) -> u8 {
        let cow = self.cow.borrow();
        cow.as_ref()
            .and_then(|c| c.get(idx * COW_META_STRIDE))
            .copied()
            .unwrap_or(0)
    }

    fn cow_write(&self, idx: usize, val: u8) {
        let mut cow = self.cow.borrow_mut();
        if let Some(c) = cow.as_mut()
            && let Some(slot) = c.get_mut(idx * COW_META_STRIDE)
        {
            *slot = val;
        }
    }

    fn cow_token_read(&self, idx: usize) -> u64 {
        let cow = self.cow.borrow();
        let Some(c) = cow.as_ref() else { return 0 };
        let off = idx * COW_META_STRIDE + 8;
        if off + 8 <= c.len() {
            u64::from_le_bytes(c[off..off + 8].try_into().expect("cow token"))
        } else {
            0
        }
    }

    fn cow_token_write(&self, idx: usize, val: u64) {
        let mut cow = self.cow.borrow_mut();
        if let Some(c) = cow.as_mut() {
            let off = idx * COW_META_STRIDE + 8;
            if off + 8 <= c.len() {
                c[off..off + 8].copy_from_slice(&val.to_le_bytes());
            }
        }
    }

    fn links_read_prev(&self, idx: usize) -> u64 {
        let links = self.links.borrow();
        let Some(l) = links.as_ref() else {
            return SENTINEL;
        };
        let off = idx * 16;
        if off + 8 <= l.len() {
            u64::from_le_bytes(l[off..off + 8].try_into().expect("links prev"))
        } else {
            SENTINEL
        }
    }

    fn links_read_next(&self, idx: usize) -> u64 {
        let links = self.links.borrow();
        let Some(l) = links.as_ref() else {
            return SENTINEL;
        };
        let off = idx * 16 + 8;
        if off + 8 <= l.len() {
            u64::from_le_bytes(l[off..off + 8].try_into().expect("links next"))
        } else {
            SENTINEL
        }
    }

    fn links_set_prev(&self, idx: usize, val: u64) {
        let mut links = self.links.borrow_mut();
        let Some(l) = links.as_mut() else { return };
        let off = idx * 16;
        if off + 8 <= l.len() {
            l[off..off + 8].copy_from_slice(&val.to_le_bytes());
        }
    }

    fn links_set_next(&self, idx: usize, val: u64) {
        let mut links = self.links.borrow_mut();
        let Some(l) = links.as_mut() else { return };
        let off = idx * 16 + 8;
        if off + 8 <= l.len() {
            l[off..off + 8].copy_from_slice(&val.to_le_bytes());
        }
    }

    fn heads_get(&self, order: u8) -> u64 {
        self.heads
            .borrow()
            .get(order as usize)
            .copied()
            .unwrap_or(SENTINEL)
    }

    fn heads_set(&self, order: u8, pfn: u64) {
        let mut h = self.heads.borrow_mut();
        let idx = order as usize;
        if h.len() <= idx {
            // 惰性扩容: 未写过的阶保持 SENTINEL (与生产构造初始态一致)
            h.resize(idx + 1, SENTINEL);
        }
        h[idx] = pfn;
    }

    fn copy_payload(&self, dst_phys: u64, src_phys: u64, bytes: usize) {
        let dst = crate::privileged::glue::usize_from_u64(dst_phys);
        let src = crate::privileged::glue::usize_from_u64(src_phys);
        let mut ram = self.ram.borrow_mut();
        if ram.len() < dst + bytes {
            ram.resize(dst + bytes, 0);
        }
        ram.copy_within(src..src + bytes, dst);
    }
}

// H-04 优化项方案 B (2026-09-09): 编译期选择载体, 消除 `Box<dyn MetaStore>` 的
// vtable 间接调用 (buddy 热路径 alloc/free 每次 ~10-20 次 MetaStore 调用) 与
// 载体堆分配. 物理内存模型在镜像编译时定死, 从不运行时切换 (与 Linux
// CONFIG_FLATMEM/SPARSEMEM 编译期选择一致); PMM 为全局单例, "运行时替换载体"
// 语义无意义, 故 type alias 无损. 未来失效场景 (内存故障注入/热插拔模拟感知)
// 当前与可预见未来均不存在, 按 AGENTS.md §12.3 不预留扩展点.
/// 实际载体类型 — 生产 `RawMetaStore` (裸指针), host 测试 `VecMetaStore` (Vec 注入).
/// cfg 仅此一处, `PhysicalMemoryManager.store` 字段经此编译期定死.
#[cfg(not(any(test, feature = "host-test")))]
pub(crate) type MetaStoreImpl = RawMetaStore;
#[cfg(any(test, feature = "host-test"))]
pub(crate) type MetaStoreImpl = VecMetaStore;

/// 物理内存管理器 — Buddy 分配器
///
/// 2026-07-02: 加 `#[repr(C)]` 防止 LTO 字段重排. 本次会话诊断发现
/// LTO 在 release 模式错位多个字段 (`bitmap_size`, `buddy_meta`, `buddy_heads`),
/// 虽有 `addr_of`! 修复, repr(C) 提供额外防御层.
#[repr(C)]
pub struct PhysicalMemoryManager {
    // ---- 内存规模 (u64 单元, 访问走 volatile: LTO 字段错位防线) ----
    mem_size: Cell<u64>,
    // ---- 统计快照 ----
    info: Cell<MemoryInfo>,
    // ---- 锁与生命周期 ----
    lock: AtomicBool,
    initialized: AtomicBool,
    buddy_ready: AtomicBool,
    // ---- 早期 (线性) 分配器 ----
    early_allocs: UnsafeCell<[EarlyAlloc; MAX_EARLY_ALLOCS]>,
    early_count: AtomicUsize,
    early_current: AtomicU64,
    // ---- 统计 ----
    total_allocs: AtomicU64,
    total_frees: AtomicU64,
    failed_allocs: AtomicU64,
    /// 分配失败注入剩余次数: `ALLOC_FAIL_DISARMED` 表示未武装, 否则为"还需成功分配
    /// 的次数", 归零后下一次 `alloc_page` 及之后一律返回 `None`.
    ///
    /// 仅 `test` / `kernel_test` 配置编译, 生产二进制不含 (避免死代码, F9).
    /// 用途: 构造"COW 克隆中途分配失败"的确定性状态, 供回滚用例判别
    /// (见 docs/plan/archive/cr3-lifetime-ownership.md §5.2 注入 2).
    #[cfg(any(test, feature = "kernel_test"))]
    alloc_fail_countdown: AtomicU32,
    // ---- Buddy 分配器 ----
    /// H-04 (2026-09-09): 内存元数据载体 — 生产为 `RawMetaStore` (裸指针),
    /// host 测试经 `inject_meta_store` 注入 `VecMetaStore` (`Vec<u8>` 堆载体).
    /// 载体类型经 type alias `MetaStoreImpl` 编译期定死 (无 dyn/vtable).
    /// `init_bitmap` 单线程启动期设置; buddy 就绪后仅在 PMM 锁下访问.
    store: UnsafeCell<Option<MetaStoreImpl>>,
    /// 索引式双向链表空闲块头 (存块头 pfn), 每个阶数一个; 空链表头 = SENTINEL
    buddy_heads: UnsafeCell<[u64; MAX_BUDDY_ORDER as usize + 1]>,
    /// B05-55: reserve 摘除块的暂存 (待位图置位后压回, 防止合并吞掉 reserve 区)
    buddy_reserve_deferred: UnsafeCell<alloc::vec::Vec<(u64, u64, u64, u64)>>,
    // ---- 引导交付区早期预留表 (memblock 式, 见 `early_reserve` 模块) ----
    /// 位图建立前登记的引导交付区; `init_bitmap` 消费本表统一置位.
    /// 与 `early_allocs` 同法: 定长数组 + 原子计数, 启动期单写者.
    early_regions: UnsafeCell<[EarlyRegion; MAX_EARLY_REGIONS]>,
    early_region_count: AtomicUsize,
}

// SAFETY: PhysicalMemoryManager 使用 Cell/UnsafeCell 实现内部可变性.
// 所有公开修改都通过 pmm_alloc_pages/pmm_free_pages 进行, 它们
// 获取内部锁 (AtomicBool 自旋锁). 锁保证互斥, 多线程并发访问安全.
// buddy_heads/store 仅在持锁时访问, 初始化后只读.
// SAFETY: PhysicalMemoryManager 含 UnsafeCell, 但初始化完成后只读.
unsafe impl Sync for PhysicalMemoryManager {}
// SAFETY: 同上, 初始化后只读, 无并发写风险.
unsafe impl Send for PhysicalMemoryManager {}

/// `init_bitmap` 计算出的元数据区布局 (物理地址 / 字节数 / 页数).
struct MetaLayout {
    /// 六区 (含其前置预留窗) 的起点; 与 [`MetaLayout::span_end`] 共同界定本次
    /// 布局真正占用的物理区间, 供落位后硬校验使用.
    floor: u64,
    total_pages: usize,
    bitmap_bytes: usize,
    bitmap_aligned: u64,
    buddy_meta_phys: u64,
    buddy_meta_bytes: usize,
    buddy_meta_pages: u64,
    free_links_phys: u64,
    free_links_bytes: usize,
    free_links_pages: u64,
    counts_phys: u64,
    counts_bytes: usize,
    counts_pages: u64,
    owner_phys: u64,
    owner_bytes: usize,
    owner_pages: u64,
    cow_phys: u64,
    cow_bytes: usize,
    cow_pages: u64,
    reserved_aligned: u64,
}

impl MetaLayout {
    /// 六区布局的末尾 (不含尾部预留) — 即本次布局吃掉区间的上界.
    fn span_end(&self) -> u64 {
        self.cow_phys + self.cow_pages * PAGE_SIZE
    }
}

/// 把六区按固定顺序铺在 `base` 起的位置, 返回各区的物理地址与字节数 (纯函数).
///
/// 同一份算术既用于"量跨度"(`base = 0`) 又用于"最终落位", 故跨度与落位由构造
/// 一致: 不存在需要跟着实现维护的"每页开销"常数, 也就不存在估低后静默覆写载荷
/// 这一整类失效 (旧实现按 64 B/页估窗, 实际已是 50.1 B/页且随时可能再涨).
///
/// 六区顺序与语义:
/// 1. bitmap (每页 1 bit, 以 u32 字为单位);
/// 2. `buddy_meta` (每页 1 字节, buddy 阶数);
/// 3. `FREE_LINKS` (每页 16 字节, prev/next 各 8 字节存 pfn);
/// 4. 帧持有计数 (每页 1 字节);
/// 5. 帧所有权槽 (每帧 16 字节: 分配点 / 最近归还点);
/// 6. COW 待破标记 (每帧 16 字节: state + token).
fn layout_meta_at(base: u64, total_pages: usize, reserved_after_kernel: u64) -> MetaLayout {
    let page_align = |value: u64| (value + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);

    // 内核映像之后固定预留的堆窗 (kmalloc 堆 + 两侧间隙) 落在六区之前.
    let reserved_aligned = page_align(reserved_after_kernel);
    let mut cursor = base.saturating_add(reserved_aligned);

    let bitmap_words = total_pages.div_ceil(32);
    let bitmap_bytes = bitmap_words * 4;
    let bitmap_aligned = page_align(cursor);
    cursor = bitmap_aligned.saturating_add(bitmap_bytes as u64);

    let buddy_meta_bytes = total_pages;
    let buddy_meta_phys = page_align(cursor);
    let buddy_meta_pages = (buddy_meta_bytes as u64).div_ceil(PAGE_SIZE);
    cursor = buddy_meta_phys.saturating_add(buddy_meta_pages * PAGE_SIZE);

    let free_links_bytes = total_pages * 16;
    let free_links_phys = page_align(cursor);
    let free_links_pages = (free_links_bytes as u64).div_ceil(PAGE_SIZE);
    cursor = free_links_phys.saturating_add(free_links_pages * PAGE_SIZE);

    let counts_bytes = total_pages;
    let counts_phys = page_align(cursor);
    let counts_pages = (counts_bytes as u64).div_ceil(PAGE_SIZE);
    cursor = counts_phys.saturating_add(counts_pages * PAGE_SIZE);

    let owner_bytes = total_pages * core::mem::size_of::<OwnerIndex>();
    let owner_phys = page_align(cursor);
    let owner_pages =
        owner_bytes.div_ceil(crate::privileged::glue::usize_from_u64(PAGE_SIZE)) as u64;
    cursor = owner_phys.saturating_add(owner_pages * PAGE_SIZE);

    let cow_bytes = total_pages * COW_META_STRIDE;
    let cow_phys = page_align(cursor);
    let cow_pages = (cow_bytes as u64).div_ceil(PAGE_SIZE);

    MetaLayout {
        floor: base,
        total_pages,
        bitmap_bytes,
        bitmap_aligned,
        buddy_meta_phys,
        buddy_meta_bytes,
        buddy_meta_pages,
        free_links_phys,
        free_links_bytes,
        free_links_pages,
        counts_phys,
        counts_bytes,
        counts_pages,
        owner_phys,
        owner_bytes,
        owner_pages,
        cow_phys,
        cow_bytes,
        cow_pages,
        reserved_aligned,
    }
}

impl Default for PhysicalMemoryManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PhysicalMemoryManager {
    /// 构造未初始化的 PMM 实例 (零规模 / 空空闲链表 / 元数据载体待装配).
    ///
    /// 用于全局静态初始化; 实际内存规模与位图交由 `init` 建立.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            mem_size: Cell::new(0),
            info: Cell::new(MemoryInfo::const_default()),
            lock: AtomicBool::new(false),
            initialized: AtomicBool::new(false),
            buddy_ready: AtomicBool::new(false),
            early_allocs: UnsafeCell::new([EarlyAlloc::const_default(); MAX_EARLY_ALLOCS]),
            early_count: AtomicUsize::new(0),
            early_current: AtomicU64::new(0),
            total_allocs: AtomicU64::new(0),
            total_frees: AtomicU64::new(0),
            failed_allocs: AtomicU64::new(0),
            #[cfg(any(test, feature = "kernel_test"))]
            alloc_fail_countdown: AtomicU32::new(ALLOC_FAIL_DISARMED),
            store: UnsafeCell::new(None),
            buddy_heads: UnsafeCell::new([SENTINEL; MAX_BUDDY_ORDER as usize + 1]),
            buddy_reserve_deferred: UnsafeCell::new(alloc::vec::Vec::new()),
            early_regions: UnsafeCell::new([EarlyRegion::const_default(); MAX_EARLY_REGIONS]),
            early_region_count: AtomicUsize::new(0),
        }
    }

    /// 读物理内存总字节数.
    ///
    /// `mem_size` 为 `Cell<u64>`, `as_ptr` 指向对齐有效的 u64; `init` 单线程
    /// 写入后只读. 访问走 volatile: LTO 字段错位防线 (`audit_volatile_access`).
    #[inline]
    fn read_mem_size(&self) -> u64 {
        // SAFETY: 见函数级说明; 指针来自 Cell::as_ptr, 对齐且未越界.
        unsafe { core::ptr::read_volatile(self.mem_size.as_ptr()) }
    }

    /// 写物理内存总字节数 (仅 `init` 单线程调用).
    #[inline]
    fn write_mem_size(&self, value: u64) {
        // SAFETY: 见 `read_mem_size`; 写 volatile 到对齐有效的 u64.
        unsafe { core::ptr::write_volatile(self.mem_size.as_ptr(), value) }
    }

    // ==================== 公开 API (不变) ====================

    /// 注入 host 测试内存元数据载体 (`VecMetaStore`)
    ///
    /// 仅 `host-test` / `test` 配置编译, 生产二进制不含 (避免死代码, F9).
    /// 必须在 `init_bitmap` 之前调用 — 之后 `init_bitmap` 将经该载体建立
    /// bitmap / `buddy_meta` / `FREE_LINKS` 三区, 使 buddy 完整生命周期
    /// (`init_bitmap` → alloc/free → 合并) 在 host 侧以同一份算法代码运行,
    /// 无测试/生产分叉 (B08-12 路线 C 核心).
    ///
    /// # 安全
    /// `store` 为单写者字段: 生产路径由 `init_bitmap` 创建 `RawMetaStore`,
    /// host 测试经本方法注入 `VecMetaStore`; 二者只能取其一且只写入一次.
    #[cfg(any(test, feature = "host-test"))]
    pub fn inject_meta_store(&self, store: VecMetaStore) {
        // SAFETY: 调用方须在 init_bitmap 之前注入且仅注入一次;
        // buddy 就绪后 store 为只读路径且均在 PMM 锁下访问 (见 meta_store).
        // cfg(any(test, host-test)) 下 MetaStoreImpl = VecMetaStore, 直接赋值.
        unsafe { *self.store.get() = Some(store) };
    }

    /// 读回物理内存影子的一段 (host 测试验证搬移后的载荷字节).
    ///
    /// 仅 `host-test` / `test` 配置编译. 须在 `inject_meta_store` 之后调用.
    ///
    /// # Panics
    /// 载体未注入时 panic (属错误用法).
    #[cfg(any(test, feature = "host-test"))]
    #[must_use]
    pub fn host_read_ram(&self, phys: u64, len: usize) -> Vec<u8> {
        self.meta_store()
            .expect("[PMM] host_read_ram before inject_meta_store")
            .ram_read(phys, len)
    }

    /// 初始化 PMM: 记录内存规模与内核结束地址, 建立位图/元数据载体并置 buddy 就绪.
    ///
    /// 启动期单线程调用; 已初始化时直接返回.
    pub fn init(&self, mem_size: u64, kernel_end: u64) {
        // 超出直射区的 RAM 不归 PMM 管: 分配出去也无法经 `phys_to_virt` 访问.
        // 调用方 (boot/glue) 应已按固件内存图设置运行期上限; 此处再钳制一次,
        // 保证任何调用顺序下都不会把不可映射页交给 buddy.
        let direct_limit = super::direct_map_limit();
        let mem_size = mem_size.min(direct_limit);
        self.write_mem_size(mem_size);

        let total_pages = mem_size / PAGE_SIZE;

        let start = (kernel_end + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        self.early_current.store(start, Ordering::Relaxed);

        let mut info = self.info.get();
        info.total_pages = total_pages;
        info.kernel_end = kernel_end;
        self.info.set(info);

        klog_pmm!(
            "[PMM] Init: {} MB, {} pages, kernel ends at 0x{:X}",
            mem_size / (1024 * 1024),
            total_pages,
            kernel_end
        );
    }

    /// 登记一条引导交付区, 原地预留 (不搬移).
    ///
    /// 适用于**启动后不再被读**的交付物 (如 DTB: 在 PMM 存在之前就已解析完并
    /// 持久化了拓扑/PSCI/initrd). 返回表内索引, 供 [`Self::early_region`] 读回.
    ///
    /// # Panics
    /// 表满 (`MAX_EARLY_REGIONS`) 或 `size == 0` 时停机 — 丢一条登记等于把该区
    /// 当空闲页分配出去, 属静默腐败, 故 fail-closed.
    pub fn early_reserve(&self, base: u64, size: u64, label: &'static str) -> usize {
        self.push_early_region(base, size, label, false)
    }

    /// 登记一条引导交付区, 并授权在与引导窗相交时搬移到互斥区.
    ///
    /// 适用于**启动后仍要被读**的载荷 (initrd 归档). 搬移发生在 `init_bitmap`
    /// 内、位图置位之前, 新址从 `early_current` 线性拨出, 故与内核映像 / 固定堆窗 /
    /// 元数据六区全部互斥. 返回表内索引, 搬移后的 base 经 [`Self::early_region`] 读回.
    ///
    /// # Panics
    /// 同 [`Self::early_reserve`].
    pub fn early_reserve_relocatable(&self, base: u64, size: u64, label: &'static str) -> usize {
        self.push_early_region(base, size, label, true)
    }

    /// 读回一条早期预留区记录 (拷贝出, 不借用内部可变单元).
    ///
    /// # Panics
    /// `idx` 越界时停机.
    #[must_use]
    pub fn early_region(&self, idx: usize) -> EarlyRegion {
        assert!(
            idx < self.early_region_count.load(Ordering::Acquire),
            "[PMM] early_region index {idx} out of range"
        );
        // SAFETY: idx 已对 early_region_count 做上界检查, 且该计数只在启动期
        // 单写者递增; 定长数组由构造时初始化, 读取为拷贝出, 无别名写.
        unsafe { (*self.early_regions.get())[idx] }
    }

    /// 早期预留区表已登记条数.
    #[must_use]
    pub fn early_region_count(&self) -> usize {
        self.early_region_count.load(Ordering::Acquire)
    }

    /// 早期预留区表的唯一写入点.
    fn push_early_region(
        &self,
        base: u64,
        size: u64,
        label: &'static str,
        relocate: bool,
    ) -> usize {
        assert!(size > 0, "[PMM] early_reserve '{label}' with zero size");
        let idx = self.early_region_count.fetch_add(1, Ordering::AcqRel);
        assert!(
            idx < MAX_EARLY_REGIONS,
            "[PMM] early region table full ({MAX_EARLY_REGIONS}), cannot reserve '{label}'"
        );
        // SAFETY: idx < MAX_EARLY_REGIONS 上界检查保证不越界; 启动期单写者,
        // 位图尚未建立, 无并发读者.
        unsafe {
            (*self.early_regions.get())[idx] = EarlyRegion {
                base,
                size,
                label,
                relocate,
            };
        }
        klog_pmm!(
            "[PMM] Early reserve '{}': base=0x{:X} size={} relocate={}",
            label,
            base,
            size,
            relocate
        );
        idx
    }

    /// 把与引导窗相交的可搬移交付区整段复制到互斥新址.
    ///
    /// 引导窗 = `[RAM_BASE, early_current)`, 即内核映像 + 固定堆窗 + 元数据六区
    /// 的全部所有地 (`plan_meta_layout` 跑完后 `early_current` 恰为其上界).
    /// 新址由 [`Self::early_alloc_run`] 在预留表上扫出 (与元数据同一分配器),
    /// 随后由 `mark_reserved_pages` 按表内置位, 故 buddy 空闲链表不会包含它.
    ///
    /// 原址**不**解除预留: 它落在引导窗内, 本就被 blanket 置位覆盖.
    ///
    /// 须在 `install_meta_store` **之后**调用 (载荷复制经载体), 且在
    /// `mark_reserved_pages` **之前** (新址要按表置位).
    fn relocate_early_regions(&self) {
        let window_size = self
            .early_current
            .load(Ordering::Relaxed)
            .saturating_sub(RAM_BASE);
        let count = self.early_region_count.load(Ordering::Acquire);
        for idx in 0..count {
            // SAFETY: idx < count ≤ MAX_EARLY_REGIONS (push 侧上界检查), 启动期单写者.
            let region = unsafe { (*self.early_regions.get())[idx] };
            if !region.relocate {
                continue;
            }
            if !ranges_overlap(region.base, region.size, RAM_BASE, window_size) {
                // 不重叠时搬移是 no-op：显式记一条，供 UEFI/BIOS 启动腿区分
                // "按语义无需搬移" 与 "应当搬移却漏了"（后者 relocate 行缺席且本行也缺席）.
                klog_pmm!(
                    "[PMM] Early reserve '{}' clear of boot window: base=0x{:X} end=0x{:X} window_end=0x{:X}",
                    region.label,
                    region.base,
                    region.base.saturating_add(region.size),
                    RAM_BASE.saturating_add(window_size)
                );
                continue;
            }
            let bytes = region.size.div_ceil(PAGE_SIZE) * PAGE_SIZE;
            let src = region.base;
            // 大对象从可用内存顶部向下放: initrd 目标地址不再由 kernel_end /
            // 元数据六区的低地址游标决定. 搬移后不推进 early_current —— 顶部区
            // 由早期预留表保护, 低地址的小对象分配会按表避开它.
            let dst = self.early_alloc_run_top(bytes, region.label);
            assert!(
                dst.is_multiple_of(PAGE_SIZE),
                "[PMM] early top-down target not page-aligned: 0x{dst:X}"
            );
            // 载荷复制经 MetaStore 载体 (与元数据六区同法): 生产走 phys_to_virt
            // 裸指针, host 测试走 Vec 影子, 搬移算法本身仅一份代码.
            self.meta_store()
                .expect("[PMM] early relocate before meta store install")
                .copy_payload(
                    dst,
                    src,
                    crate::privileged::glue::usize_from_u64(region.size),
                );
            // SAFETY: 同 region 读取; 本处是该条目的唯一搬移写入点.
            unsafe { (*self.early_regions.get())[idx].base = dst };
            klog_pmm!(
                "[PMM] Early relocate '{}': 0x{:X} -> 0x{:X} ({} B, 与引导窗互斥)",
                region.label,
                src,
                dst,
                region.size
            );
        }
    }

    /// 初始化 buddy 元数据 (bitmap / `buddy_meta` / `FREE_LINKS`) 并建立空闲链表
    ///
    /// `reserved_after_kernel`: 内核镜像末尾之后额外预留的字节数 (向上取整到页),
    /// 与内核镜像页一起标记为已用, 不可被分配.
    ///
    /// # Panics
    /// 元数据载体 (`MetaStore`) 缺失时 panic — 生产路径在载体自动创建失败时可达
    /// (理论上不可达, 见 init 前置); host 测试必须先 `inject_meta_store`.
    pub fn init_bitmap(&self, reserved_after_kernel: u64) {
        if self.initialized.load(Ordering::Acquire) {
            return;
        }

        let layout = self.plan_meta_layout(reserved_after_kernel);
        self.install_meta_store(&layout);
        // 搬移须在置位之前: 新址要经 mark_reserved_pages 按表置位, 否则会被
        // buddy_init_free_lists 当空闲页收进链表. 载体先就位, 搬移才能经它复制载荷;
        // 六区地址均在 early_current 之下, 与搬移目的区 (其上) 天然互斥.
        self.relocate_early_regions();
        let total_reserved = self.mark_reserved_pages(&layout);

        // ---- 从空闲 bitmap 页构建 buddy 空闲链表 ----
        self.buddy_init_free_lists(layout.total_pages);

        self.buddy_ready.store(true, Ordering::Release);
        self.initialized.store(true, Ordering::Release);

        let free = self.count_free_pages();
        klog_pmm!(
            "[PMM] Buddy ready: {} total, {} free ({} MB), reserved {} pages",
            layout.total_pages,
            free,
            free * 4 / 1024,
            total_reserved
        );

        self.update_stats();
    }

    /// 在引导窗内为一整段连续区间找落点: 从当前游标起, 返回第一个与**任何**
    /// 已登记早期预留区零交集的起点.
    ///
    /// 这是"布局不撞已登记区"的唯一保证点 — 落点由分配器在预留表上扫描得出,
    /// 而不是先按估算落位、再指望事后避让。扫描面含 `relocate == false` 的固件区
    /// (mb2-info / ACPI / DTB / framebuffer): 那些区不搬移, 更禁不起覆写。
    ///
    /// 候选区间只从固件 `usable` 表取: `mem_size` 是上界, 不代表整段 `[RAM_BASE,
    /// RAM_BASE + mem_size)` 都是 RAM。没有 `BootInfo` 的 host 单测退化为旧的平坦
    /// 窗口，仅供测试构造使用。
    ///
    /// # Panics
    /// 装不下时停机 — 元数据放到 RAM 之外或压到载荷上都是静默腐败, 早停更诚实。
    fn early_alloc_run(&self, bytes: u64, what: &str) -> u64 {
        assert!(bytes > 0, "[PMM] early_alloc_run '{what}' with zero size");
        if let Some(info) = crate::privileged::boot::try_boot_info() {
            let ranges = info.usable_ranges();
            if !ranges.is_empty() {
                return self.early_alloc_bottom_up_in(ranges, bytes, what);
            }
        }
        // host-test / 无 BootInfo: 保持调用方构造的平坦窗口语义.
        let fallback = [crate::privileged::boot::MemRange {
            base: RAM_BASE,
            size: self.read_mem_size(),
        }];
        self.early_alloc_bottom_up_in(&fallback, bytes, what)
    }

    /// 从可用内存顶部向下为一整段连续区间找落点.
    ///
    /// 与 [`Self::early_alloc_run`] 方向相反: 用于 initrd 这类大对象, 使其地址
    /// 不再随内核映像/元数据增长而移动. 候选同样只取固件 `usable` 区间, 并避开
    /// 早期预留表中的所有区 (含固件保留区与已搬移的 initrd).
    ///
    /// # Panics
    /// 装不下时停机; 不静默压到内核或堆上。
    fn early_alloc_run_top(&self, bytes: u64, what: &str) -> u64 {
        assert!(
            bytes > 0,
            "[PMM] early_alloc_run_top '{what}' with zero size"
        );
        if let Some(info) = crate::privileged::boot::try_boot_info() {
            let ranges = info.usable_ranges();
            if !ranges.is_empty() {
                return self.early_alloc_top_down_in(ranges, bytes, what);
            }
        }
        let fallback = [crate::privileged::boot::MemRange {
            base: RAM_BASE,
            size: self.read_mem_size(),
        }];
        self.early_alloc_top_down_in(&fallback, bytes, what)
    }

    /// [`Self::early_alloc_run`] 的可用区间版: 低地址向上首次适配.
    fn early_alloc_bottom_up_in(
        &self,
        ranges: &[crate::privileged::boot::MemRange],
        bytes: u64,
        what: &str,
    ) -> u64 {
        let limit = RAM_BASE.saturating_add(self.read_mem_size());
        let floor = self.early_current.load(Ordering::Relaxed);
        let count = self.early_region_count.load(Ordering::Acquire);
        for range in ranges {
            let start = range.base.max(floor);
            let end = range.end().min(limit);
            if start >= end {
                continue;
            }
            let mut cand = align_up_region(start, 0, PAGE_SIZE);
            while cand.saturating_add(bytes) <= end {
                let mut blocked_end = 0u64;
                for idx in 0..count {
                    // SAFETY: idx < count ≤ MAX_EARLY_REGIONS (push 侧上界检查),
                    // 启动期单写者; 读取为拷贝出, 无别名写.
                    let region = unsafe { (*self.early_regions.get())[idx] };
                    if ranges_overlap(cand, bytes, region.base, region.size) {
                        blocked_end = blocked_end.max(region.base.saturating_add(region.size));
                    }
                }
                if blocked_end == 0 {
                    return cand;
                }
                // 冲突区必有 base + size > cand (size > 0 且相交), 故游标严格前进.
                let next = align_up_region(blocked_end, 0, PAGE_SIZE);
                if next <= cand {
                    break;
                }
                cand = next;
            }
        }
        panic!("[PMM] {what} 放不下 (bottom-up): 需 {bytes} B, 低地址窗 0x{floor:X}..0x{limit:X}");
    }

    /// [`Self::early_alloc_run_top`] 的可用区间版: 高地址向下首次适配.
    fn early_alloc_top_down_in(
        &self,
        ranges: &[crate::privileged::boot::MemRange],
        bytes: u64,
        what: &str,
    ) -> u64 {
        let limit = RAM_BASE.saturating_add(self.read_mem_size());
        let floor = self.early_current.load(Ordering::Relaxed);
        let count = self.early_region_count.load(Ordering::Acquire);
        for range in ranges.iter().rev() {
            let start = range.base.max(floor);
            let end = range.end().min(limit);
            if start >= end {
                continue;
            }
            let mut cand = align_down_region(end.saturating_sub(bytes), PAGE_SIZE);
            while cand >= start && cand.saturating_add(bytes) <= end {
                let mut blocked_base = u64::MAX;
                for idx in 0..count {
                    // SAFETY: 同 `early_alloc_bottom_up_in`; 只读拷贝.
                    let region = unsafe { (*self.early_regions.get())[idx] };
                    if ranges_overlap(cand, bytes, region.base, region.size) {
                        blocked_base = blocked_base.min(region.base);
                    }
                }
                if blocked_base == u64::MAX {
                    return cand;
                }
                // 要避开 [blocked_base, blocked_base + size), 新候选必须整体落在
                // blocked_base 之前. 若 blocked_base 已到/低于区间起点, 本区间无解.
                if blocked_base <= start {
                    break;
                }
                let next = align_down_region(blocked_base.saturating_sub(bytes), PAGE_SIZE);
                if next < start || next >= cand {
                    break;
                }
                cand = next;
            }
        }
        panic!("[PMM] {what} 放不下 (top-down): 需 {bytes} B, 可用窗 0x{floor:X}..0x{limit:X}");
    }

    /// 布局落位后的硬校验: 六区整段落在 RAM 内, 且与任何已登记预留区零交集.
    ///
    /// 这条断言是"估算"与"结构保证"的分水岭: 尺寸算错、预留表漏登、或将来有人
    /// 新增按页计费的元数据区时, 这里必红, 而不是先写再指望搬移能救回来。
    ///
    /// # Panics
    /// 任一条件不成立即停机 (fail-closed).
    fn verify_meta_layout(&self, layout: &MetaLayout) {
        let limit = RAM_BASE.saturating_add(self.read_mem_size());
        let start = layout.floor;
        let end = layout.span_end();
        assert!(
            end <= limit,
            "[PMM] 元数据六区越出 RAM: 0x{start:X}..0x{end:X} > 上界 0x{limit:X}"
        );
        let count = self.early_region_count.load(Ordering::Acquire);
        for idx in 0..count {
            // SAFETY: idx < count ≤ MAX_EARLY_REGIONS (push 侧上界检查), 启动期单写者.
            let region = unsafe { (*self.early_regions.get())[idx] };
            assert!(
                !ranges_overlap(region.base, region.size, start, end - start),
                "[PMM] 元数据六区 0x{start:X}..0x{end:X} 与早期预留区 '{}' 0x{:X}..0x{:X} 重叠",
                region.label,
                region.base,
                region.base.saturating_add(region.size)
            );
        }
    }

    /// 计算 bitmap / buddy 元数据 / `FREE_LINKS` / 帧持有计数 / 帧所有权槽 / COW 待破
    /// 标记六区布局, 并推进 `early_current`. 返回各区的物理地址与字节数.
    ///
    /// 三步都是结构性的, 没有"估窗口有多宽"这一步:
    /// 1. [`layout_meta_at`] 在 0 基址上量出六区跨度 — 与最终落位同一份算术, 故不存在
    ///    需要跟着实现维护的每页开销常数;
    /// 2. [`Self::early_alloc_run`] 在早期预留表上扫出第一个零交集的整块落点;
    /// 3. [`Self::verify_meta_layout`] 对落位结果做硬校验, 违反即停机.
    fn plan_meta_layout(&self, reserved_after_kernel: u64) -> MetaLayout {
        let info = self.info.get();
        let total_pages = crate::privileged::glue::usize_from_u64(info.total_pages);

        // 跨度与基址无关: 基址、预留窗、各区起点全部页对齐.
        let probe = layout_meta_at(0, total_pages, reserved_after_kernel);
        let span = probe.span_end();
        let floor = self.early_alloc_run(span, "元数据六区");
        assert!(
            floor.is_multiple_of(PAGE_SIZE),
            "[PMM] 元数据落点未页对齐: 0x{floor:X}"
        );
        let layout = layout_meta_at(floor, total_pages, reserved_after_kernel);
        self.verify_meta_layout(&layout);
        self.early_current
            .store(layout.span_end(), Ordering::Relaxed);
        layout
    }

    /// 建立元数据载体并把六区指针交给 `MetaStoreImpl`, 随后打印各区日志.
    fn install_meta_store(&self, layout: &MetaLayout) {
        // H-04 (2026-09-09): 三区内存预置统一经 MetaStore 载体 —
        // 生产自动创建 RawMetaStore (基于 phys + KERNEL_BASE 裸指针, 行为不变),
        // host 测试已在 init_bitmap 前经 inject_meta_store 注入 VecMetaStore.
        // SAFETY: store 为单写者字段 (UnsafeCell), 本处是唯一生产写入点
        // (init_bitmap 单线程启动期; host 测试经 inject_meta_store 注入).
        // 方案 B (2026-09-09): MetaStoreImpl 为具体类型, 静态分发可内联 —
        // 不用 `dyn` 强转 trait object, init 路径同样零 vtable (观察项修复).
        let store: &mut MetaStoreImpl = unsafe {
            let slot = &mut *self.store.get();
            #[cfg(not(any(test, feature = "host-test")))]
            if slot.is_none() {
                // SAFETY: 生产路径单线程启动期创建 RawMetaStore; heads 指针经
                // addr_of! 指向宿主 buddy_heads 字段 (self 不移动, init_bitmap
                // 后稳定, buddy 就绪后仅在 PMM 锁下访问).
                // 方案 B: 载体直接存储于 store 字段, 无 Box 堆分配.
                let heads = core::ptr::addr_of!(self.buddy_heads)
                    .cast_mut()
                    .cast::<[u64; MAX_BUDDY_ORDER as usize + 1]>();
                *slot = Some(RawMetaStore::new(heads));
            }
            // 注入或新建必然成功 (slot 刚保证非 None); 原实现 bitmap_virt=0 的
            // FATAL 分支在真实内核不可达 (KERNEL_BASE 映射地址恒非零).
            // host-test 下 slot 由 inject_meta_store 预置 (若未注入则 panic, 属错误用法).
            slot.as_mut().expect("[PMM] meta store missing")
        };
        store.setup_bitmap(layout.bitmap_aligned, layout.bitmap_bytes);
        store.setup_meta(layout.buddy_meta_phys, layout.buddy_meta_bytes);
        store.setup_links(layout.free_links_phys, layout.free_links_bytes);
        store.setup_counts(layout.counts_phys, layout.counts_bytes);
        store.setup_owner(layout.owner_phys, layout.owner_bytes);
        store.setup_cow(layout.cow_phys, layout.cow_bytes);
        klog_pmm!(
            "[PMM] Buddy meta: {} B at 0x{:X}",
            layout.buddy_meta_bytes,
            phys_to_virt(layout.buddy_meta_phys)
        );
        klog_pmm!(
            "[PMM] FREE_LINKS: {} B at 0x{:X} ({} pages)",
            layout.free_links_bytes,
            phys_to_virt(layout.free_links_phys),
            layout.free_links_pages
        );
        klog_pmm!(
            "[PMM] FRAME_COUNTS: {} B at 0x{:X} ({} pages)",
            layout.counts_bytes,
            phys_to_virt(layout.counts_phys),
            layout.counts_pages
        );
        klog_pmm!(
            "[PMM] FRAME_OWNER: {} B at 0x{:X} ({} pages)",
            layout.owner_bytes,
            phys_to_virt(layout.owner_phys),
            layout.owner_pages
        );
        klog_pmm!(
            "[PMM] FRAME_COW: {} B at 0x{:X} ({} pages)",
            layout.cow_bytes,
            phys_to_virt(layout.cow_phys),
            layout.cow_pages
        );
    }

    /// 在 bitmap 中标记内核镜像 / 预留区 / 元数据六区为已用, 返回预留总页数.
    fn mark_reserved_pages(&self, layout: &MetaLayout) -> usize {
        // ---- 在 bitmap 中标记 reserved 区 ----
        let kernel_end_val = self.info.get().kernel_end;
        let kernel_pages =
            crate::privileged::glue::usize_from_u64(phys_to_page(kernel_end_val + PAGE_SIZE - 1));
        let reserved_pages = (layout.reserved_aligned / PAGE_SIZE) as usize;
        let total_reserved = kernel_pages + reserved_pages;
        for i in 0..total_reserved.min(layout.total_pages) {
            self.set_bit(i);
        }
        if layout.total_pages > 0 {
            self.set_bit(0); // page 0 永远不能被分配出去
        }

        // 标记 bitmap 页已用
        let bmp_start_page =
            crate::privileged::glue::usize_from_u64(phys_to_page(layout.bitmap_aligned));
        let bmp_pages = crate::privileged::glue::usize_from_u64(
            (layout.bitmap_bytes as u64).div_ceil(PAGE_SIZE),
        );
        for i in bmp_start_page..(bmp_start_page + bmp_pages).min(layout.total_pages) {
            self.set_bit(i);
        }

        // 标记 buddy-meta 页已用
        let buddy_start_page =
            crate::privileged::glue::usize_from_u64(phys_to_page(layout.buddy_meta_phys));
        for i in buddy_start_page
            ..(buddy_start_page + crate::privileged::glue::usize_from_u64(layout.buddy_meta_pages))
                .min(layout.total_pages)
        {
            self.set_bit(i);
        }

        // 标记 FREE_LINKS 页已用 (H-02)
        let fl_start_page =
            crate::privileged::glue::usize_from_u64(phys_to_page(layout.free_links_phys));
        for i in fl_start_page
            ..(fl_start_page + crate::privileged::glue::usize_from_u64(layout.free_links_pages))
                .min(layout.total_pages)
        {
            self.set_bit(i);
        }

        // 标记帧持有计数页已用
        let counts_start_page =
            crate::privileged::glue::usize_from_u64(phys_to_page(layout.counts_phys));
        for i in counts_start_page
            ..(counts_start_page + crate::privileged::glue::usize_from_u64(layout.counts_pages))
                .min(layout.total_pages)
        {
            self.set_bit(i);
        }

        // 标记帧所有权槽页已用
        let owner_start_page =
            crate::privileged::glue::usize_from_u64(phys_to_page(layout.owner_phys));
        for i in owner_start_page
            ..(owner_start_page + crate::privileged::glue::usize_from_u64(layout.owner_pages))
                .min(layout.total_pages)
        {
            self.set_bit(i);
        }

        // 标记 COW 待破标记页已用
        let cow_start_page = crate::privileged::glue::usize_from_u64(phys_to_page(layout.cow_phys));
        for i in cow_start_page
            ..(cow_start_page + crate::privileged::glue::usize_from_u64(layout.cow_pages))
                .min(layout.total_pages)
        {
            self.set_bit(i);
        }

        // 标记引导交付区已用 (早期预留表; 可搬移条目此时已指向互斥新址).
        // 这是交付区预留的**唯一**置位点 —— 不再有事后 reserve_range 补预留,
        // 那条路径只能发现冲突 (返回 Err(overlap)) 而消解不了冲突.
        let region_count = self.early_region_count.load(Ordering::Acquire);
        for idx in 0..region_count {
            // SAFETY: idx < region_count ≤ MAX_EARLY_REGIONS (push 侧上界检查);
            // 启动期单写者, 拷贝出读取, 无别名写.
            let region = unsafe { (*self.early_regions.get())[idx] };
            let start = align_down_region(region.base, PAGE_SIZE);
            let end = align_up_region(region.base, region.size, PAGE_SIZE);
            let start_page =
                crate::privileged::glue::usize_from_u64(start.saturating_sub(RAM_BASE) / PAGE_SIZE);
            let end_page =
                crate::privileged::glue::usize_from_u64(end.saturating_sub(RAM_BASE) / PAGE_SIZE);
            for i in start_page..end_page.min(layout.total_pages) {
                self.set_bit(i);
            }
        }

        // 非 RAM 空洞: 固件内存图的补集一律 reserved. 不做这一步, PCI MMIO 洞、
        // ACPI/EFI 保留区会被 buddy 当空闲页分配出去 (改造前 PMM 把 [0, mem_size)
        // 当平坦 RAM 的历史缺陷).
        let gap_pages = self.reserve_non_ram_gaps(layout.total_pages);

        total_reserved + gap_pages
    }

    /// 把 `[0, total_pages)` 中不被任何固件可用区间覆盖的页标记为 reserved.
    ///
    /// 无 `BootInfo` (host 单测直接构造 PMM) 或可用区间表为空时返回 0, 保持旧行为.
    fn reserve_non_ram_gaps(&self, total_pages: usize) -> usize {
        let Some(info) = crate::privileged::boot::try_boot_info() else {
            return 0;
        };
        let ranges = info.usable_ranges();
        if ranges.is_empty() || total_pages == 0 {
            return 0;
        }

        let ram_start = RAM_BASE;
        let ram_end = RAM_BASE.saturating_add((total_pages as u64).saturating_mul(PAGE_SIZE));
        let mut cursor = ram_start;
        let mut marked = 0usize;

        for range in ranges {
            let start = range.base.max(ram_start);
            let end = range.end().min(ram_end);
            if end <= start {
                continue;
            }
            if start > cursor {
                marked += self.reserve_phys_gap(cursor, start, total_pages);
            }
            cursor = cursor.max(end);
        }
        if cursor < ram_end {
            marked += self.reserve_phys_gap(cursor, ram_end, total_pages);
        }
        marked
    }

    /// 将物理区间 `[start, end)` 覆盖的页全部置 reserved; 返回置位页数.
    fn reserve_phys_gap(&self, start: u64, end: u64, total_pages: usize) -> usize {
        let first =
            crate::privileged::glue::usize_from_u64(start.saturating_sub(RAM_BASE) / PAGE_SIZE);
        let last = crate::privileged::glue::usize_from_u64(
            end.saturating_sub(RAM_BASE).div_ceil(PAGE_SIZE),
        )
        .min(total_pages);
        let mut marked = 0usize;
        for i in first..last {
            self.set_bit(i);
            marked += 1;
        }
        marked
    }

    /// 武装"分配失败注入": 接下来的 `skip` 次 `alloc_page` 照常成功, 其后一律返回 `None`.
    ///
    /// 仅 `test` / `kernel_test` 配置编译 (调用方为回滚用例). 生产二进制不含本入口,
    /// 故不可作为运行期降级开关使用.
    #[cfg(any(test, feature = "kernel_test"))]
    pub fn arm_alloc_failure(&self, skip: u32) {
        self.alloc_fail_countdown.store(skip, Ordering::SeqCst);
    }

    /// 解除"分配失败注入", 恢复常态分配.
    ///
    /// 用例必须在断言前调用 (含失败分支), 否则注入会泄漏到后续用例.
    #[cfg(any(test, feature = "kernel_test"))]
    pub fn disarm_alloc_failure(&self) {
        self.alloc_fail_countdown
            .store(ALLOC_FAIL_DISARMED, Ordering::SeqCst);
    }

    /// 消费一次注入计数: 返回 `true` 表示本次分配应失败 (计数已归零).
    ///
    /// 未武装时恒 `false` 且不触碰计数; 武装后每次调用递减一次, 归零即失败.
    #[cfg(any(test, feature = "kernel_test"))]
    fn alloc_fail_should_fail(&self) -> bool {
        let remaining = self.alloc_fail_countdown.load(Ordering::SeqCst);
        if remaining == ALLOC_FAIL_DISARMED {
            return false;
        }
        if remaining == 0 {
            return true;
        }
        self.alloc_fail_countdown
            .store(remaining - 1, Ordering::SeqCst);
        false
    }

    /// 分配单页.
    ///
    /// 标 `#[track_caller]` 以使帧所有权元数据记到真正的分配者 (见
    /// `Self::note_frame_alloc`).
    #[track_caller]
    pub fn alloc_page(&self) -> Option<PhysAddr> {
        #[cfg(any(test, feature = "kernel_test"))]
        if self.alloc_fail_should_fail() {
            self.failed_allocs.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let flags = self.acquire_lock();
        let result = self.do_alloc(0);
        match result {
            Some(addr) => {
                // 单页帧: 分配者即初始持有者, 持有计数置 1 (见 frame_inc/frame_dec)
                self.frame_counts_write(
                    crate::privileged::glue::usize_from_u64(phys_to_page(addr.0)),
                    1,
                );
                self.note_frame_alloc(addr);
                self.total_allocs.fetch_add(1, Ordering::Relaxed);
            }
            None => {
                self.failed_allocs.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.release_lock(flags);
        result
    }

    #[track_caller]
    /// 释放单页: 仅当帧持有计数归零时才真正归还 PMM; `addr == 0` 为空操作.
    pub fn free_page(&self, addr: PhysAddr) {
        if addr.0 == 0 {
            return;
        }
        let flags = self.acquire_lock();
        // 丢弃一个持有者; 仅当无人持有时才真正归还 PMM (未计数帧保持既有归还语义)
        if self.frame_counts_release(crate::privileged::glue::usize_from_u64(phys_to_page(
            addr.0,
        ))) {
            self.do_free(addr, 0);
            self.total_frees.fetch_add(1, Ordering::Relaxed);
        }
        self.release_lock(flags);
    }

    // ====================================================================
    // 帧所有权元数据 —— 异常归还的可点名归因
    // ====================================================================

    /// 记录帧的**分配点** (由 `alloc_page` / `alloc_pages` 在持 PMM 锁下调用).
    ///
    /// 写入的是本函数的调用点 —— 入口标了 `#[track_caller]`,
    /// 故 `Location::caller()` 就是真正拿到这帧的那个分配者, 无需任何子系统传参
    /// 即可给全内核 70+ 个分配点自动归因.
    #[track_caller]
    fn note_frame_alloc(&self, addr: PhysAddr) {
        let pfn = crate::privileged::glue::usize_from_u64(phys_to_page(addr.0));
        if let Some(store) = self.meta_store() {
            store.owner_mark_alloc(
                pfn,
                core::ptr::from_ref(Location::caller()).cast::<u8>() as u64,
            );
        }
    }

    /// 记录帧的**退役点** —— 帧被逻辑丢弃 (进入延迟释放链 / 直接归还) 时调用.
    ///
    /// 为何不能只在 `free_page` 记: 经延迟释放链归还的帧, 其 `free_page` 调用点恒为
    /// `deferred_free::free_chain`, 归因价值为零; "谁让这帧退役" 只有入链时刻知道.
    ///
    /// `site` 由调用方在自己的 `#[track_caller]` 上下文里取 `Location::caller()`
    /// 后传入 —— 归因链跨越模块边界 (VMM 退役点 → `defer_free` → 本函数), 在此再取
    /// 一次 `caller()` 只会落到 `deferred_free.rs` 自身, 失去归因价值.
    ///
    /// 本入口是**纯观测元数据**, 不参与任何控制逻辑: PMM 锁是本函数内部自持的
    /// (与 `frame_dec` 同法), 载体未就绪 / pfn 越界 / 单例未建立时一律静默跳过.
    ///
    /// 锁序: 调用方 (`defer_free`) 持 `VMM_LOCK`, 本函数取 PMM 锁 —— 与同临界区内
    /// 已有的 `frame_dec` 同向 (VMM → PMM), 未引入新反向边.
    pub(crate) fn note_frame_retired_site(&self, addr: PhysAddr, site: u64) {
        let Some(pfn) = self.frame_counts_pfn(addr) else {
            return;
        };
        let flags = self.acquire_lock();
        self.owner_mark_first_release_locked(pfn, site);
        self.release_lock(flags);
    }

    /// 记**首次**退役点 (调用方已持有 PMM 锁).
    ///
    /// 为何不能后写者覆盖前写者: 同一帧可见多次归还 (正常一次 + 异常重复),
    /// 而带外重复归还的站点 (如链排空的 `deferred_free.rs`) 比首次退役的真实退役点
    /// (VMM 拆表站点) 归因价值低得多 —— 覆盖恰好擦掉本机制要保护的信息.
    /// 新所有者拿到帧时 `owner_mark_alloc` 已清空归还槽, 故不会跨主人漏用旧值.
    fn owner_mark_first_release_locked(&self, pfn: usize, site: u64) {
        let Some(store) = self.meta_store() else {
            return;
        };
        if store.owner_read(pfn).1 == 0 {
            store.owner_mark_release(pfn, site);
        }
    }

    /// 读帧所有权槽 (分配点, 最近归还点) —— 仅 [`Self::do_free`] 的异常告警使用.
    fn frame_owner(&self, pfn: usize) -> (u64, u64) {
        self.meta_store()
            .map_or((0, 0), |store| store.owner_read(pfn))
    }

    /// 把所有权槽里的 `Location` 指针还原为 `(file, line)` 供告警打印.
    ///
    /// `0` → `(<无记录>, 0)`: 帧未经 PMM 分配 API 得到 (启动预留区 / 内核镜像).
    fn owner_site_loc(site: u64) -> (&'static str, u32) {
        if site == 0 {
            return (OWNER_SITE_NONE, 0);
        }
        // SAFETY: 该字段只由 `note_frame_alloc` / `note_frame_retired_site` 写入, 值取自
        // `Location::caller()` 的 `&'static Location` 指针 —— 指向 .rodata 里的静态
        // Location 对象, 随内核镜像常驻映射, 故解引用有效且生命周期为 'static.
        let loc = unsafe { &*(site as *const Location<'static>) };
        (loc.file(), loc.line())
    }

    /// 登记一个帧持有者 (共享方使用).
    ///
    /// # 契约 (§3.2 甲口径: 单页帧与连续多帧块的页同法计数)
    /// - 接受任何**处于计数态**的页: `alloc_page` 与 `alloc_pages` 发放的页计数均 >= 1
    ///   (后者块内逐页登记, 见 `frame_counts_mark_block`).
    /// - **pfn 越界 fail-closed**: 非 PMM 分配的物理地址 (设备/MMIO 映射) 不在计数区
    ///   范围内, 拒绝登记 (否则会越界读写计数区).
    /// - 返回 `true` 表示计数已 +1; `false` 表示帧未处于计数态 (契约违反, 计数不变).
    #[track_caller]
    pub fn frame_inc(&self, addr: PhysAddr) -> bool {
        if addr.0 == 0 {
            return false;
        }
        let flags = self.acquire_lock();
        let ok = match self.frame_counts_pfn(addr) {
            Some(pfn) => {
                let cur = self.frame_counts_read(pfn);
                if cur == 0 || cur == u8::MAX {
                    false
                } else {
                    self.frame_counts_write(pfn, cur + 1);
                    true
                }
            }
            None => false,
        };
        self.release_lock(flags);
        ok
    }

    /// 注销一个帧持有者.
    ///
    /// # 契约
    /// - 返回 `true` = 该帧已无持有者 (计数归零), 调用方据此销毁/归还.
    /// - 返回 `false` = 仍有持有者, **或**该帧不处于计数态 (未计数帧无计数可减,
    ///   fail-closed: 调用方不得据此销毁). 归零恰好发生一次.
    /// - **pfn 越界 fail-closed**: 同 `frame_inc`, 未计数区地址一律返回 `false`.
    #[track_caller]
    pub fn frame_dec(&self, addr: PhysAddr) -> bool {
        if addr.0 == 0 {
            return false;
        }
        let flags = self.acquire_lock();
        let zero = match self.frame_counts_pfn(addr) {
            Some(pfn) => {
                let cur = self.frame_counts_read(pfn);
                if cur == 0 {
                    false
                } else if cur == 1 {
                    self.frame_counts_write(pfn, 0);
                    true
                } else {
                    self.frame_counts_write(pfn, cur - 1);
                    false
                }
            }
            None => false,
        };
        self.release_lock(flags);
        zero
    }

    /// 观测单页帧的分配点与最近归还点 (file, line, file, line).
    ///
    /// 仅供 P8 取证：帧被提前归还后重用是 RIP=0 的主要嫌疑，必须能点名
    /// “谁分配、谁归还”，而不是只看当前 refcount。
    #[must_use]
    pub fn frame_owner_report(&self, addr: PhysAddr) -> (&'static str, u32, &'static str, u32) {
        let Some(pfn) = self.frame_counts_pfn(addr) else {
            return (OWNER_SITE_NONE, 0, OWNER_SITE_NONE, 0);
        };
        let (alloc, retired) = self.frame_owner(pfn);
        let (af, al) = Self::owner_site_loc(alloc);
        let (rf, rl) = Self::owner_site_loc(retired);
        (af, al, rf, rl)
    }

    /// 观测单页帧当前持有者数 (0 = 未计数帧; 仅用于断言/审计)
    pub fn frame_ref_count(&self, addr: PhysAddr) -> u8 {
        if addr.0 == 0 {
            return 0;
        }
        let flags = self.acquire_lock();
        let count = self
            .frame_counts_pfn(addr)
            .map_or(0, |pfn| self.frame_counts_read(pfn));
        self.release_lock(flags);
        count
    }

    /// 给单页帧打 **COW 待破标记** —— 语义 = "fork 已把引用该帧的用户 leaf 置只读,
    /// 尚未破 COW".
    ///
    /// 值域: 0 = 无标; 1 = 等破 COW; 2 = 已破 COW、待发布代后转入延迟清标;
    /// 3 = 延迟清标已 armed, 待 `tlb_gen_min_online` 追平后清 0。2/3 都仍算"带标"
    /// (见 [`Self::frame_cow_test`])。
    ///
    /// # 契约
    /// - 值域与 [`Self::frame_inc`] 同一区 (`frame_counts_pfn` 同一边界): 越界地址
    ///   (MMIO 等非 PMM 映射) **fail-closed** 返回 `false`, 不写元数据.
    /// - 幂等: 重复置位仍为 1; 若旧值是 3, 本次置 1 会撤销已 armed 的延迟清标
    ///   (新一次 fork 已重新置只读, 旧清标不得再作用于新一代).
    pub fn frame_cow_mark(&self, addr: PhysAddr) -> bool {
        if addr.0 == 0 {
            return false;
        }
        let flags = self.acquire_lock();
        let ok = match self.frame_counts_pfn(addr) {
            Some(pfn) => {
                self.frame_cow_write(pfn, 1);
                self.frame_cow_token_write(pfn, 0);
                true
            }
            None => false,
        };
        self.release_lock(flags);
        ok
    }

    /// 立即清除单页帧的 COW 待破标记 (帧归还 / 分配侧不继承前手标记).
    ///
    /// 这是**必须立即清**的路径; 破 COW 的就地复用支路不走本函数, 而走
    /// [`Self::frame_cow_defer_clear`] → `Self::frame_cow_arm_clear` 的延迟清标.
    pub fn frame_cow_clear(&self, addr: PhysAddr) {
        if addr.0 == 0 {
            return;
        }
        let flags = self.acquire_lock();
        if let Some(pfn) = self.frame_counts_pfn(addr) {
            self.frame_cow_reset_locked(pfn);
        }
        self.release_lock(flags);
    }

    /// 就地复用支路的清标第一步: 1 → 2 (已破 COW, 但释放 `VMM_LOCK` 后尚未发布代).
    ///
    /// 必须在持 `VMM_LOCK` 期间调用: 此时本帧还不能被 unmap/free 掉, 2 状态也不会
    /// 被排空路径清掉 (排空只认 3).
    /// 返回本次破页的唯一 token (0 = 无需/无法延迟清标).
    pub fn frame_cow_defer_clear(&self, addr: PhysAddr) -> Option<u64> {
        if addr.0 == 0 {
            return None;
        }
        let flags = self.acquire_lock();
        let token = if let Some(pfn) = self.frame_counts_pfn(addr) {
            let old = self.frame_cow_read(pfn);
            if old == 0 {
                None
            } else {
                let token = Self::cow_defer_token_next();
                // token 直接落帧元数据: 不再有 256 槽固定表, 也不会因表满返回 None.
                self.frame_cow_token_write(pfn, token);
                self.frame_cow_write(pfn, 2);
                Some(token)
            }
        } else {
            None
        };
        self.release_lock(flags);
        token
    }

    /// 清标第二步: 2 → 3 并挂入待处理环 (带本次释放的代际与目标核集合).
    ///
    /// 必须在 `cow_handle_fault` **释放 `VMM_LOCK` 之后**调用: `epoch` 就是释放动作
    /// 生成的代/目标集合, 此后入环的项只等待这些目标核追平.
    /// 若帧在释放与 arming 之间已被重新 fork 标记 (1) 或归还 (0), 此处不动它。
    pub(crate) fn frame_cow_arm_clear(
        &self,
        addr: PhysAddr,
        token: u64,
        epoch: &super::deferred_free::ReleaseEpoch,
    ) {
        if addr.0 == 0 || token == 0 {
            return;
        }
        let flags = self.acquire_lock();
        let mut overflowed = false;
        if let Some(pfn) = self.frame_counts_pfn(addr)
            && self.frame_cow_read(pfn) == 2
            && self.frame_cow_token_read(pfn) == token
        {
            self.frame_cow_write(pfn, 3);
            let ring = Self::cow_pending_ring();
            let was_overflow = ring.overflow;
            let entry = CowPendingEntry {
                pfn,
                generation: epoch.generation,
                targets: epoch.targets,
            };
            match ring.push(entry) {
                CowPushOutcome::Added => {
                    COW_PENDING_COUNT.fetch_add(1, Ordering::Relaxed);
                }
                CowPushOutcome::Merged => {}
                CowPushOutcome::Overflow => {
                    if !was_overflow {
                        overflowed = true;
                    }
                }
            }
        }
        self.release_lock(flags);
        if overflowed {
            let events = COW_PENDING_OVERFLOW_EVENTS
                .fetch_add(1, Ordering::Relaxed)
                .saturating_add(1);
            crate::klog_warn!(
                Memory,
                "[MM] COW pending ring overflow (cap={}), event {}: frame keeps COW=3 (fail-closed, no full-scan clear)",
                COW_PENDING_CAP,
                events
            );
        }
    }

    /// 观测单页帧是否带 COW 待破标记 (缺页恢复支路的准入判据, 见
    /// `mm::page_fault::break_cow_for_kernel_uaccess`). 2/3 都算带标.
    #[must_use]
    pub fn frame_cow_test(&self, addr: PhysAddr) -> bool {
        if addr.0 == 0 {
            return false;
        }
        let flags = self.acquire_lock();
        let marked = self
            .frame_counts_pfn(addr)
            .is_some_and(|pfn| self.frame_cow_read(pfn) != 0);
        self.release_lock(flags);
        marked
    }

    /// 机会式排空已 armed (值 3) 的延迟清标项.
    ///
    /// **判据**: 每个环项独立检查 `tlb_gen_min_for_mask(entry.targets) >= entry.generation`;
    /// 满足即清标, 否则留在环中等待后续释放锁时再判. 只清除值仍为 3 的帧 (值 1/2
    /// 承载新一代语义, 绝不被旧排空路径清掉).
    ///
    /// 环溢出时未入环项保留 COW=3 (fail-closed 不猜测目标集合, 不做全量清标).
    pub(crate) fn frame_cow_drain_pending(&self) {
        if COW_PENDING_COUNT.load(Ordering::Relaxed) == 0 {
            return;
        }
        let flags = self.acquire_lock();
        if COW_PENDING_COUNT.load(Ordering::Relaxed) == 0 {
            self.release_lock(flags);
            return;
        }
        let ring = Self::cow_pending_ring();
        let entries = ring.len;
        if entries == 0 {
            COW_PENDING_COUNT.store(0, Ordering::Relaxed);
        } else {
            for _ in 0..entries {
                let Some(entry) = ring.pop() else {
                    break;
                };
                if self.frame_cow_read(entry.pfn) != 3 {
                    Self::cow_pending_count_dec();
                } else if crate::privileged::smp::tlb_gen_min_for_mask(&entry.targets)
                    >= entry.generation
                {
                    self.frame_cow_write(entry.pfn, 0);
                    self.frame_cow_token_write(entry.pfn, 0);
                    Self::cow_pending_count_dec();
                } else {
                    ring.push_back(entry);
                }
            }
        }
        self.release_lock(flags);
    }

    /// 内核测试钩子: 改写环内指定 pfn 项的代际与目标集合 (`cpu == u32::MAX` 表空集合).
    #[cfg(feature = "kernel_test")]
    pub(crate) fn retarget_cow_pending_for_test(
        &self,
        addr: PhysAddr,
        generation: u64,
        cpu: u32,
    ) -> bool {
        if addr.0 == 0 {
            return false;
        }
        let flags = self.acquire_lock();
        let mut found = false;
        if let Some(pfn) = self.frame_counts_pfn(addr) {
            let ring = Self::cow_pending_ring();
            for i in 0..ring.len {
                let idx = (ring.head + i) % COW_PENDING_CAP;
                if ring.entries[idx].pfn == pfn {
                    let mut targets = [0; crate::privileged::smp::CPU_MASK_WORDS];
                    if cpu != u32::MAX && (cpu as usize) < crate::privileged::config::MAX_CPUS {
                        targets[cpu as usize / 64] |= 1u64 << (cpu as usize % 64);
                    }
                    ring.entries[idx].generation = generation;
                    ring.entries[idx].targets = targets;
                    found = true;
                    break;
                }
            }
        }
        self.release_lock(flags);
        found
    }

    /// 立即清标并维护 armed 计数 (调用方须持 PMM 锁).
    fn frame_cow_reset_locked(&self, pfn: usize) {
        self.frame_cow_write(pfn, 0);
        self.frame_cow_token_write(pfn, 0);
    }

    /// 递减待处理环条目计数 (调用方须持 PMM 锁; 下溢按 0 处理).
    fn cow_pending_count_dec() {
        let _ = COW_PENDING_COUNT
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    }

    /// 取待处理环 (调用方须持 PMM 锁).
    fn cow_pending_ring() -> &'static mut CowPendingRing {
        // SAFETY: 模块级契约规定 COW_PENDING_RING 只在持 PMM 自旋锁时访问; 本函数的
        // 调用点都已在 PMM 临界区内, 且返回引用不在锁外保存/跨调用复用.
        unsafe { &mut *COW_PENDING_RING.0.get() }
    }

    /// 生成非零破页 token (调用方须持 PMM 锁).
    fn cow_defer_token_next() -> u64 {
        loop {
            let token = COW_DEFER_TOKEN
                .fetch_add(1, Ordering::Relaxed)
                .wrapping_add(1);
            if token != 0 {
                return token;
            }
        }
    }

    /// 读 COW 待破标记 (载体未就绪时返回 0 = 未标记). 调用方须持 PMM 锁.
    #[inline]
    fn frame_cow_read(&self, pfn: usize) -> u8 {
        self.meta_store().map_or(0, |store| store.cow_read(pfn))
    }

    /// 写 COW 待破标记 (载体未就绪时静默跳过). 调用方须持 PMM 锁.
    #[inline]
    fn frame_cow_write(&self, pfn: usize, val: u8) {
        if let Some(store) = self.meta_store() {
            store.cow_write(pfn, val);
        }
    }

    /// 读帧内延迟清标 token. 调用方须持 PMM 锁.
    #[inline]
    fn frame_cow_token_read(&self, pfn: usize) -> u64 {
        self.meta_store()
            .map_or(0, |store| store.cow_token_read(pfn))
    }

    /// 写帧内延迟清标 token. 调用方须持 PMM 锁.
    #[inline]
    fn frame_cow_token_write(&self, pfn: usize, val: u64) {
        if let Some(store) = self.meta_store() {
            store.cow_token_write(pfn, val);
        }
    }

    /// 帧计数索引前置校验: 返回 pfn; 越界 (非 PMM 分配的物理地址, 如 MMIO 设备
    /// 映射) 返回 `None` ⇒ 调用方 fail-closed (不计数, 也不报告归零).
    #[inline]
    fn frame_counts_pfn(&self, addr: PhysAddr) -> Option<usize> {
        let pfn = crate::privileged::glue::usize_from_u64(phys_to_page(addr.0));
        self.counts_in_range(pfn).then_some(pfn)
    }

    /// pfn 是否落在计数区内 (与 [`Self::frame_counts_pfn`] 同一边界口径: 计数区按
    /// `total_pages` 逐页一槽, 越界即非 PMM 管理的物理地址).
    #[inline]
    fn counts_in_range(&self, pfn: usize) -> bool {
        pfn < crate::privileged::glue::usize_from_u64(self.get_total_pages())
    }

    /// 读帧持有计数 (载体未就绪时返回 0 = 未计数)
    #[inline]
    fn frame_counts_read(&self, pfn: usize) -> u8 {
        self.meta_store().map_or(0, |store| store.counts_read(pfn))
    }

    /// 写帧持有计数 (载体未就绪时静默跳过)
    #[inline]
    fn frame_counts_write(&self, pfn: usize, val: u8) {
        if let Some(store) = self.meta_store() {
            store.counts_write(pfn, val);
        }
    }

    /// 归还前的计数处理: 丢弃一个持有者.
    ///
    /// 返回 `true` = 可归还 PMM:
    /// - 计数 >= 2: 递减后返回 `false` (仍有持有者, 不归还);
    /// - 计数 == 1: 递减到 0 并返回 `true`;
    /// - 计数 == 0: 不处于计数态的帧 (启动预留页 / 计数载体就绪前的早期分配),
    ///   保持既有"直接归还"语义.
    #[inline]
    fn frame_counts_release(&self, pfn: usize) -> bool {
        let cur = self.frame_counts_read(pfn);
        if cur <= 1 {
            self.frame_counts_write(pfn, 0);
            true
        } else {
            self.frame_counts_write(pfn, cur - 1);
            false
        }
    }

    /// 块内**逐页**登记「分配者持有一份」(计数 1) —— §3.2 甲口径 (2026-11-07 裁定).
    ///
    /// 连续多帧块的每一页与单页帧同法参与计数面, 故 `frame_inc` 能登记块内页:
    /// 用户栈即由 `alloc_pages` 发放, 其页此前恒为计数 0 ⇒ fork 的共享登记被
    /// fail-closed 拒绝 ⇒ COW 破页判据 (`frame_ref_count <= 1`) 误判"唯一持有者"
    /// ⇒ 就地恢复可写、父子继续共用同一帧 (跨进程覆写).
    ///
    /// 调用方须持 PMM 锁. 越界页 (不在计数区) 静默跳过, 与 `frame_counts_write` 同口径.
    #[inline]
    fn frame_counts_mark_block(&self, base_pfn: usize, npages: usize) {
        for i in 0..npages {
            let pfn = base_pfn + i;
            if self.counts_in_range(pfn) {
                self.frame_counts_write(pfn, 1);
            }
        }
    }

    /// 块内**逐页**丢弃一个持有者, 返回是否可整块归还 —— §3.2 甲口径的 fail-closed 判据:
    /// **块内任一页计数 > 1 ⇒ 整块不归还** (宁可让块滞留在分配态, 也不把仍有持有者的
    /// 块交回 buddy 被二次发放).
    ///
    /// 计数 0 的页 (启动预留 / 早期分配) 递减为空操作且不计为持有者, 故此类块维持既有
    /// "整块直接归还"语义, 不因收紧判据而泄漏.
    ///
    /// 调用方须持 PMM 锁.
    #[inline]
    fn frame_counts_release_block(&self, base_pfn: usize, npages: usize) -> bool {
        let mut still_shared = false;
        for i in 0..npages {
            let pfn = base_pfn + i;
            if !self.counts_in_range(pfn) {
                continue;
            }
            let cur = self.frame_counts_read(pfn);
            self.frame_counts_write(pfn, cur.saturating_sub(1));
            still_shared |= cur > 1;
        }
        !still_shared
    }

    /// 分配连续 `count` 页 (块内逐页计入持有计数, 归还判据见 `frame_counts_release_block`).
    #[track_caller]
    pub fn alloc_pages(&self, count: usize) -> Option<PhysAddr> {
        if count == 0 {
            return None;
        }
        let order = count_to_order(count);
        let npages = 1usize << order as usize;
        // fail-closed: buddy 最大阶受 `MAX_BUDDY_ORDER` 限制, 策略 `count_to_order`
        // 对超界请求会截断到该阶. 若截断后的块小于请求页数, 绝不能按请求大小把
        // 它交给调用方 —— 否则调用方按 `count` 写会覆盖相邻物理页 (LC-2-c python
        // 6.8MB 全文件写触发: GlobalAlloc 拿到 2MB 块却按 6.8MB 清零, 覆写
        // SOCKET_STORAGE → socket 判别值损坏 → socket_egress #GP).
        if npages < count {
            klog_pmm!(
                "[PMM] alloc_pages denied: count={} exceeds buddy max block {} pages",
                count,
                npages
            );
            self.failed_allocs.fetch_add(1, Ordering::Relaxed);
            return None;
        }

        // T-02: 分配前策略决策
        // buddy 就绪后使用缓存的 free_pages 统计值, 避免每次分配都遍历 bitmap;
        // 这既提升性能, 又避免 count_free_pages 遍历 + klog 格式化导致的栈溢出风险.
        // 统计值在 do_alloc/do_free 的持锁路径中通过 update_stats 更新.
        let free = if self.buddy_ready.load(Ordering::Relaxed) {
            self.info.get().free_pages
        } else {
            self.count_free_pages()
        };
        let base_ctx = super::alloc_trait::AllocContext {
            requested_pages: npages,
            free_pages: free,
            total_pages: self.info.get().total_pages,
            pressure_level: 0,
            preferred_node: None,
        };
        let decision_policy = super::alloc_trait::current_alloc_decision();
        // P-09.4: NUMA 节点选择进入分配决策 —— 策略结果回填 `preferred_node` 后再做
        // 压力决策. 单节点/未初始化拓扑时 `select_numa_node` 返回 `None`, 分配行为与
        // 接线前一致; per-node PMM 分区是后续前置, 当前 `Some(node)` 仅作为决策上下文透传.
        let preferred_node = decision_policy.select_numa_node(base_ctx);
        let ctx = super::alloc_trait::AllocContext {
            preferred_node,
            ..base_ctx
        };
        match decision_policy.decide_alloc(ctx) {
            super::alloc_trait::AllocDecision::Allow => {}
            super::alloc_trait::AllocDecision::Deny => {
                klog_pmm!("[PMM] alloc denied (policy)");
                self.failed_allocs.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            super::alloc_trait::AllocDecision::RetryAfterReclaim => {
                // 策略建议回收后重试, 但 PMM 不执行回收, 直接失败
                // functions 层的 OOMD 会在上层处理回收逻辑
                klog_pmm!("[PMM] alloc retry-after-reclaim");
                self.failed_allocs.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        }
        let flags = self.acquire_lock();
        let result = self.do_alloc(order);
        match result {
            Some(addr) => {
                // §3.2 甲口径: 块内每一页都登记持有计数 1 (order == 0 时即单页帧,
                // 与 `alloc_page` 同语义).
                let base_pfn = crate::privileged::glue::usize_from_u64(phys_to_page(addr.0));
                self.frame_counts_mark_block(base_pfn, npages);
                // 归属面按块头页记录 (分配点归因按块; 归还侧的持有判据已逐页, 见
                // `frame_counts_release_block`).
                self.note_frame_alloc(addr);
                self.total_allocs
                    .fetch_add(npages as u64, Ordering::Relaxed);
            }
            None => {
                self.failed_allocs.fetch_add(1, Ordering::Relaxed);
            }
        }
        self.release_lock(flags);
        result
    }

    #[track_caller]
    /// 释放连续物理页: 按 `count` 取整到 buddy 阶数后整块归还; `addr == 0` 或 `count == 0` 为空操作.
    pub fn free_pages(&self, addr: PhysAddr, count: usize) {
        if addr.0 == 0 || count == 0 {
            return;
        }
        let order = count_to_order(count);
        let npages = 1usize << order as usize;
        // 与 `alloc_pages` 同契约: 超过 buddy 最大块的请求/归还都不做部分处理,
        // 否则只归还 2MB 会把剩余页永久漏在已分配态, 或把未经本路径分配的块交回.
        if npages < count {
            klog_pmm!(
                "[PMM] free_pages rejected: count={} exceeds buddy max block {} pages",
                count,
                npages
            );
            return;
        }
        let flags = self.acquire_lock();
        if order == 0 {
            // 单页路径与 free_page 同语义: 计数归零才归还
            if self.frame_counts_release(crate::privileged::glue::usize_from_u64(phys_to_page(
                addr.0,
            ))) {
                self.do_free(addr, 0);
                self.total_frees.fetch_add(1, Ordering::Relaxed);
            }
        } else {
            // 连续多帧块: 块内逐页丢弃一个持有者, 全部归零才整块归还 (fail-closed 判据
            // 与口径见 `frame_counts_release_block`).
            let base_pfn = crate::privileged::glue::usize_from_u64(phys_to_page(addr.0));
            if self.frame_counts_release_block(base_pfn, npages) {
                self.do_free(addr, order);
                self.total_frees.fetch_add(npages as u64, Ordering::Relaxed);
            }
        }
        self.release_lock(flags);
    }

    /// B03-04: 标记物理地址范围为已用 (反向声明) — 用于 swap/persistent buffer 等
    /// 子系统在初始化后声明其占有的物理内存, 防止被 PMM 二次分配。
    ///
    /// 与 buddy 空闲链表严格同步: 会从空闲链表摘除所有与范围重叠的块,
    /// 将不重叠部分重新压回, 避免含已预留页的块滞留在链表中被二次分配。
    ///
    /// # 调用契约
    /// - `base` 必须对齐到 `PAGE_SIZE` 边界
    /// - `size` 必须 > 0 且为 `PAGE_SIZE` 整数倍
    /// - 范围 `[base, base+size)` 必须全部在 PMM 管理的物理 RAM 内
    /// - 调用方负责不与 kernel reserved / bitmap / buddy-meta 区重叠
    ///   (启动期 `init_bitmap` 已预留; 运行时新增子系统的预留需自行避让)
    /// - 不可对已分配/已预留的页调本函数 (会破坏 PMM 簿记; 若需共享,
    ///   由调用方加互斥而非依赖本函数)
    ///
    /// # Errors
    /// `base` 未对齐 / `size` 为 0 或非页对齐 / 范围越界 / 页已分配时返回 Err。
    pub fn reserve_range(&self, base: PhysAddr, size: usize) -> Result<(), &'static str> {
        if size == 0 {
            return Err("PMM reserve_range: zero size");
        }
        if !base.as_u64().is_multiple_of(PAGE_SIZE) {
            return Err("PMM reserve_range: base not page-aligned");
        }
        if !size.is_multiple_of(crate::privileged::glue::usize_from_u64(PAGE_SIZE)) {
            return Err("PMM reserve_range: size not page-aligned");
        }

        let start_pfn = crate::privileged::glue::usize_from_u64(phys_to_page(base.as_u64()));
        let npages = size / crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let end_pfn = start_pfn
            .checked_add(npages)
            .ok_or("PMM reserve_range: overflow")?;
        let total_pages = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
        if end_pfn > total_pages {
            return Err("PMM reserve_range: range exceeds PMM size");
        }

        let flags = self.acquire_lock();
        // 拒绝范围与已分配页重叠 (避免 PMM 簿记破坏)
        for i in start_pfn..end_pfn {
            if self.test_bit(i) {
                self.release_lock(flags);
                return Err("PMM reserve_range: range overlaps allocated/reserved page");
            }
        }
        // 摘除空闲链表中重叠的块 + 置位位图 + 更新统计
        self.buddy_reserve_pfn_range(start_pfn as u64, npages as u64);
        self.release_lock(flags);

        klog_pmm!(
            "[PMM] Reserved range: base=0x{:X} size={} ({} pages, {} KB)",
            base.as_u64(),
            size,
            npages,
            (npages * crate::privileged::glue::usize_from_u64(PAGE_SIZE)) / 1024
        );
        Ok(())
    }

    /// B03-03 + DECISION-050: 撤销 `reserve_range` 的簿记, 释放预留范围回 PMM 池。
    ///
    /// # 调用契约
    /// - `base`/`size` 必须与之前的 `reserve_range` 调用严格对应
    /// - 仅对 **reserved** 簿记的页可调 (即 `reserve_range` 而非 `alloc_page` 拿的页)
    /// - 调用方负责确保该范围不再被任何子系统使用 (语义同步)
    /// - 不可撤销 `alloc_page` 拿的页 (会破坏 PMM 簿记, 那是 `free_page` 的范畴)
    ///
    /// # Errors
    /// `base` 未对齐 / `size` 非页对齐 / 范围越界 / 页未处于 reserved 状态时返回 Err。
    pub fn unreserve_range(&self, base: PhysAddr, size: usize) -> Result<(), &'static str> {
        if size == 0 {
            return Err("PMM unreserve_range: zero size");
        }
        if !base.as_u64().is_multiple_of(PAGE_SIZE) {
            return Err("PMM unreserve_range: base not page-aligned");
        }
        if !size.is_multiple_of(crate::privileged::glue::usize_from_u64(PAGE_SIZE)) {
            return Err("PMM unreserve_range: size not page-aligned");
        }

        let start_pfn = crate::privileged::glue::usize_from_u64(phys_to_page(base.as_u64()));
        let npages = size / crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let end_pfn = start_pfn
            .checked_add(npages)
            .ok_or("PMM unreserve_range: overflow")?;
        let total_pages = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
        if end_pfn > total_pages {
            return Err("PMM unreserve_range: range exceeds PMM size");
        }

        let flags = self.acquire_lock();
        // 校验范围全部处于 reserved 簿记 (set_bit == 1); 若有 free 页, 拒绝
        for i in start_pfn..end_pfn {
            if !self.test_bit(i) {
                self.release_lock(flags);
                return Err("PMM unreserve_range: range contains non-reserved page");
            }
        }
        // 撤销簿记
        for i in start_pfn..end_pfn {
            self.clear_bit(i);
        }
        // 压回 buddy 空闲链表 (并尝试合并), 保持链表与位图同步
        self.buddy_free_insert_range(start_pfn as u64, npages as u64);
        self.stats_free(npages as u64);
        self.release_lock(flags);

        klog_pmm!(
            "[PMM] Unreserved range: base=0x{:X} size={} ({} pages, {} KB)",
            base.as_u64(),
            size,
            npages,
            (npages * crate::privileged::glue::usize_from_u64(PAGE_SIZE)) / 1024
        );
        Ok(())
    }

    /// B03-03: 扫描 bitmap 找连续 `size` 字节的物理范围, 返回对齐基址。
    ///
    /// 用于 swap / 持久化 buffer 等需要**大块连续物理内存**的子系统.
    /// 不调 buddy allocator (buddy 上限 2MB 不满足 16MB+ 需求), 直接扫描 bitmap.
    ///
    /// # 调用契约
    /// - `size` 必须 > 0 且为 `PAGE_SIZE` 整数倍
    /// - 调用方拿到基址后应立即 `reserve_range(base, size)` 声明 reserved,
    ///   否则后续 alloc 可能踩用
    /// - 返回的基址**未**标记为 allocated/reserved (仅查找), 由调用方负责簿记
    ///
    /// # Returns
    /// `Some(PhysAddr)` 找到连续范围, 基址对齐 `PAGE_SIZE`;
    /// `None` 无足够连续内存.
    pub fn find_contig_range(&self, size: usize) -> Option<PhysAddr> {
        if size == 0 || !size.is_multiple_of(crate::privileged::glue::usize_from_u64(PAGE_SIZE)) {
            return None;
        }

        let flags = self.acquire_lock();
        let result = (|| -> Option<PhysAddr> {
            let total_pages = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
            let npages = size / crate::privileged::glue::usize_from_u64(PAGE_SIZE);

            let mut pfn = 0usize;
            while pfn + npages <= total_pages {
                // 跳过已分配页
                if self.test_bit(pfn) {
                    pfn += 1;
                    continue;
                }

                // 寻找连续 npages 空闲段起点
                let run_start = pfn;
                let mut run_len = 0usize;
                while pfn < total_pages && !self.test_bit(pfn) && run_len < npages {
                    pfn += 1;
                    run_len += 1;
                }

                if run_len >= npages {
                    return Some(PhysAddr(page_to_phys(run_start as u64)));
                }
            }
            None
        })();
        self.release_lock(flags);
        result
    }

    /// 从物理内存顶部向下扫描连续 `size` 字节的空闲范围.
    ///
    /// 与 [`Self::find_contig_range`] 的契约相同 (size 页对齐、返回未簿记、调用方
    /// 须立即 `reserve_range`), 唯一区别是扫描方向: 用于 swap 这类大对象, 使其
    /// 基址不再由低地址首次适配决定, 从而不随内核映像/initrd 的落位移动.
    ///
    /// # Returns
    /// `Some(PhysAddr)` 找到连续范围, 基址页对齐; `None` 无足够连续内存.
    #[must_use]
    pub fn find_contig_range_top(&self, size: usize) -> Option<PhysAddr> {
        if size == 0 || !size.is_multiple_of(crate::privileged::glue::usize_from_u64(PAGE_SIZE)) {
            return None;
        }

        let flags = self.acquire_lock();
        let result = (|| -> Option<PhysAddr> {
            let total_pages = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
            let npages = size / crate::privileged::glue::usize_from_u64(PAGE_SIZE);
            if npages == 0 || npages > total_pages {
                return None;
            }

            let mut pfn = total_pages;
            while pfn >= npages {
                // 从顶部找第一个空闲页.
                if self.test_bit(pfn - 1) {
                    pfn -= 1;
                    continue;
                }
                // 以 pfn 为开区间上界向下扩展空闲 run.
                let mut run_start = pfn;
                let mut run_len = 0usize;
                while run_start > 0 && run_len < npages && !self.test_bit(run_start - 1) {
                    run_start -= 1;
                    run_len += 1;
                }
                if run_len >= npages {
                    return Some(PhysAddr(page_to_phys(run_start as u64)));
                }
                // run 不够长: 跳过这段空闲区, 继续向下扫.
                pfn = run_start;
            }
            None
        })();
        self.release_lock(flags);
        result
    }

    /// 分配大页 (按 `size_type` 分派到 `alloc_page` / `alloc_pages`).
    ///
    /// 标 `track_caller` 使 `Size4K` / `Size2M` 分支的所有权归因落到真正的分配者;
    /// `Size1G` 走 `buddy_direct_alloc_aligned` 直分, 不逐页计数亦不记归属 (计数面按
    /// 块逐页登记是 `alloc_pages` 的语义, 1GB = 262144 页的登记成本无真实使用者 ⇒
    /// 该形态帧整体保持"未计数", 归还侧 fail-closed 见 `frame.rs` 的 `MAX_BUDDY_ORDER` 界).
    #[track_caller]
    pub fn alloc_huge_page(&self, size_type: PageSize) -> Option<PhysAddr> {
        match size_type {
            PageSize::Size4K => self.alloc_page(),
            PageSize::Size2M => self.alloc_pages(512),
            PageSize::Size1G => {
                let np = (size_type.size() / PAGE_SIZE) as usize;
                let flags = self.acquire_lock();
                let result = self.buddy_direct_alloc_aligned(np, size_type.size());
                if result.is_some() {
                    self.total_allocs.fetch_add(np as u64, Ordering::Relaxed);
                } else {
                    self.failed_allocs.fetch_add(1, Ordering::Relaxed);
                }
                self.release_lock(flags);
                result
            }
        }
    }

    #[track_caller]
    /// 按页规格释放大页 (4KB / 2MB / 1GB).
    ///
    /// 1GB 路径逐页清位并压回 buddy 空闲链表 (同时尝试伙伴合并).
    pub fn free_huge_page(&self, addr: PhysAddr, size_type: PageSize) {
        match size_type {
            PageSize::Size4K => self.free_page(addr),
            PageSize::Size2M => self.free_pages(addr, 512),
            PageSize::Size1G => {
                let np = (size_type.size() / PAGE_SIZE) as usize;
                let flags = self.acquire_lock();
                let start = crate::privileged::glue::usize_from_u64(phys_to_page(addr.0));
                for i in 0..np {
                    self.clear_bit(start + i);
                }
                // 压回 buddy 空闲链表 (并尝试合并), 保持链表与位图同步
                self.buddy_free_insert_range(start as u64, np as u64);
                self.total_frees.fetch_add(np as u64, Ordering::Relaxed);
                self.release_lock(flags);
            }
        }
    }

    /// 判断 `addr` 是否按 `size_type` 的页规格对齐 (大页映射前置校验).
    #[must_use]
    pub fn is_aligned_for_huge(addr: PhysAddr, size_type: PageSize) -> bool {
        size_type.is_aligned(addr.0)
    }

    /// 返回当前空闲物理页数.
    pub fn get_free_pages(&self) -> u64 {
        self.info.get().free_pages
    }
    /// 返回物理内存总页数.
    pub fn get_total_pages(&self) -> u64 {
        self.info.get().total_pages
    }
    /// 返回已用物理页数.
    pub fn get_used_pages(&self) -> u64 {
        self.info.get().used_pages
    }
    /// 返回 PMM 内存信息快照.
    pub fn get_info(&self) -> MemoryInfo {
        self.info.get()
    }

    /// 打印 PMM 统计 (总量 / 空闲 / 已用, 以及分配 / 释放 / 失败计数).
    pub fn dump_stats(&self) {
        let info = self.info.get();
        klog_pmm!("=== PMM (Buddy) ===");
        klog_pmm!(
            "Total: {} MB  Pages: {} total / {} free / {} used",
            self.read_mem_size() / (1024 * 1024),
            info.total_pages,
            info.free_pages,
            info.used_pages
        );
        klog_pmm!("Kernel End: 0x{:X}", info.kernel_end);
        klog_pmm!(
            "Allocs: {}  Frees: {}  Failed: {}",
            self.total_allocs.load(Ordering::Relaxed),
            self.total_frees.load(Ordering::Relaxed),
            self.failed_allocs.load(Ordering::Relaxed)
        );
        klog_pmm!("===================");
    }

    // ==================== 锁辅助函数 ====================

    /// 获取 PMM 锁, 同时禁用中断 (SMP 安全).
    ///
    /// 禁用中断是为了避免当运行在同一 CPU 的中断处理程序
    /// 尝试分配内存时形成死锁.
    #[inline]
    fn acquire_lock(&self) -> IrqSaveFlags {
        let flags = disable_interrupts();
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
        flags
    }

    #[inline]
    fn release_lock(&self, flags: IrqSaveFlags) {
        self.lock.store(false, Ordering::Release);
        restore_interrupts(flags);
    }

    // ==================== Bitmap 辅助函数 (统计 + reserved) ====================

    /// 访问内存元数据载体 (buddy 就绪后必有; 未 init 时为 None)
    ///
    /// # 安全
    /// store 仅在 `init_bitmap` (或 host 测试 `inject_meta_store`) 中写入一次,
    /// 之后为只读路径, 且全部在 PMM 锁保护下访问.
    #[inline]
    fn meta_store(&self) -> Option<&MetaStoreImpl> {
        // SAFETY: store 单写者 (init_bitmap/inject), 读路径持有 PMM 锁.
        // 方案 B: 载体直接存于字段 (非 Box), 具体类型引用, 方法调用静态解析.
        unsafe { (*self.store.get()).as_ref() }
    }

    // B03-05 背景: 2026-07-01 test 110 hang 修复 (LTO 字段错位) —
    // 原实现从 self.bitmap_size 读取 word 数, LTO 在 inline 时错位到
    // failed_allocs 字段导致越界写. H-04 后 bitmap word 数由载体内部
    // 持有 (setup_bitmap 记录), 该 LTO 错位面整体消除.
    fn set_bit(&self, bit: usize) {
        if let Some(store) = self.meta_store() {
            store.bitmap_set(bit);
        }
    }

    fn clear_bit(&self, bit: usize) {
        if let Some(store) = self.meta_store() {
            store.bitmap_clear(bit);
        }
    }

    fn test_bit(&self, bit: usize) -> bool {
        self.meta_store()
            .is_some_and(|store| store.bitmap_test(bit))
    }

    fn count_free_pages(&self) -> u64 {
        let total = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
        let free = self.meta_store().map_or(0, MetaStore::bitmap_count_free);
        // 截断到 total (bitmap 在 total_pages 之外可能还有剩余位)
        let extra = crate::privileged::glue::low_u32_from_usize(
            (self.meta_store().map_or(0, MetaStore::bitmap_words) * 32).saturating_sub(total),
        );
        if extra > 0 {
            free.saturating_sub(u64::from(extra))
        } else {
            free
        }
    }

    fn update_stats(&self) {
        let free = self.count_free_pages();
        let mut info = self.info.get();
        info.free_pages = free;
        info.used_pages = info.total_pages - free;
        self.info.set(info);
    }

    /// 轻量统计增量: 分配 npages 页后更新 free/used 计数.
    /// 调用方必须持有 PMM 锁.
    #[inline]
    fn stats_alloc(&self, npages: u64) {
        let mut info = self.info.get();
        info.free_pages = info.free_pages.saturating_sub(npages);
        info.used_pages = info.used_pages.saturating_add(npages);
        self.info.set(info);
    }

    /// 轻量统计增量: 释放 npages 页后更新 free/used 计数.
    /// 调用方必须持有 PMM 锁.
    #[inline]
    fn stats_free(&self, npages: u64) {
        let mut info = self.info.get();
        info.free_pages = info.free_pages.saturating_add(npages);
        info.used_pages = info.used_pages.saturating_sub(npages);
        self.info.set(info);
    }

    // ==================== Buddy 分配器核心 ====================

    /// 尝试将 `order` 处释放的 `pfn` 与其上方的 buddy 合并.
    /// 返回 (`merged_pfn`, `final_order`).
    ///
    /// `limit_pfn`: 合并块的上界 (不越过该页号). 用于 reserve 压回时防止
    /// 合并吞掉已置位的 reserve 区 (B05-55); `do_free` 等路径传 `total_pages`.
    fn buddy_try_merge(&self, mut pfn: u64, mut order: u8, limit_pfn: u64) -> (u64, u8) {
        let Some(store) = self.meta_store() else {
            return (pfn, order);
        };
        let total = core::cmp::min(self.info.get().total_pages, limit_pfn);

        while order < MAX_BUDDY_ORDER {
            let buddy_pfn = pfn ^ (1u64 << order);
            if buddy_pfn >= total {
                break;
            }
            // 合并块不得越过 limit_pfn: 若 buddy 越界, 停止合并
            // (buddy_pfn 是更高阶块的起始, 若合并则覆盖 [pfn, pfn+2^(order+1)))
            if pfn + (1u64 << (order + 1)) > limit_pfn {
                break;
            }

            // M2: 显式验证伙伴块的 order
            let buddy_state = store.meta_read(crate::privileged::glue::usize_from_u64(buddy_pfn));

            // 检查 buddy_state 是否为有效的 order 值 (0..=MAX_BUDDY_ORDER)
            // 如果 buddy_state == BUDDY_ALLOCATED (0xFF)，说明已分配，不能合并
            // 如果 buddy_state > MAX_BUDDY_ORDER 且 != BUDDY_ALLOCATED，说明元数据损坏
            if buddy_state > MAX_BUDDY_ORDER {
                // 已分配或元数据损坏，停止合并
                break;
            }

            // M2: 验证伙伴块的 order 必须等于当前 order 才能合并
            // 这防止跨阶合并 (例如 order=3 的块与 order=5 的块合并)
            if buddy_state != order {
                break;
            }

            // 从空闲链表中移除 buddy
            self.buddy_list_remove(buddy_pfn, order);
            store.meta_write(
                crate::privileged::glue::usize_from_u64(buddy_pfn),
                BUDDY_ALLOCATED,
            );

            pfn = core::cmp::min(pfn, buddy_pfn);
            order += 1;
        }

        store.meta_write(crate::privileged::glue::usize_from_u64(pfn), order);
        (pfn, order)
    }

    /// 从双向链表中移除一个空闲块.
    ///
    /// H-01 (2026-09-06): 索引式 — `FREE_LINKS`[pfn] 读写 prev/next (存 pfn),
    /// 不再解引用物理页内节点, 不依赖 `KERNEL_BASE/物理地址换算`.
    fn buddy_list_remove(&self, pfn: u64, order: u8) {
        let Some(store) = self.meta_store() else {
            return;
        };
        // 前置断言: pfn 越界 = FREE_LINKS 越界访问
        debug_assert!(pfn < self.info.get().total_pages);
        let prev = store.links_read_prev(crate::privileged::glue::usize_from_u64(pfn));
        let next = store.links_read_next(crate::privileged::glue::usize_from_u64(pfn));
        if prev == SENTINEL {
            store.heads_set(order, next);
        } else {
            store.links_set_next(crate::privileged::glue::usize_from_u64(prev), next);
        }
        if next != SENTINEL {
            store.links_set_prev(crate::privileged::glue::usize_from_u64(next), prev);
        }
    }

    /// 将一个块压入空闲链表头.
    ///
    /// # 链表/位图同步 (B05-55)
    /// 压入前强制将块内所有页的位图清为 0 (空闲).
    /// 原因: `do_free`/`buddy_free_insert_range` 的 `buddy_try_merge` 向上合并
    /// 伙伴时只清除原块位图, 伙伴页位图可能残留 =1 (历史分配未同步),
    /// 若不清除则链表含"在位页" → 二次分配 → 页表/内核数据被覆盖.
    /// 伙伴必须满足 meta=order (空闲) 才会被合并, 故 push 块不含 reserve 区.
    ///
    /// H-01 (2026-09-06): 索引式 — 写 `FREE_LINKS`[pfn].prev/next (存 pfn).
    fn buddy_list_push(&self, pfn: u64, order: u8) {
        // 强制位图同步: 链表是空闲权威, push 即声明这些页 free
        let npages = 1u64 << u64::from(order);
        for i in 0..crate::privileged::glue::usize_from_u64(npages) {
            self.clear_bit(crate::privileged::glue::usize_from_u64(pfn) + i);
        }
        let Some(store) = self.meta_store() else {
            return;
        };
        // 前置断言: pfn 越界 = FREE_LINKS 越界访问
        debug_assert!(pfn < self.info.get().total_pages);
        let old_head = store.heads_get(order);
        store.links_set_prev(crate::privileged::glue::usize_from_u64(pfn), SENTINEL);
        store.links_set_next(crate::privileged::glue::usize_from_u64(pfn), old_head);
        if old_head != SENTINEL {
            store.links_set_prev(crate::privileged::glue::usize_from_u64(old_head), pfn);
        }
        store.heads_set(order, pfn);
    }

    /// 从空闲链表头弹出一个块, 返回 pfn.
    ///
    /// H-01 (2026-09-06): 索引式 — 读 `FREE_LINKS`[head].next (存 pfn).
    fn buddy_list_pop(&self, order: u8) -> Option<u64> {
        let store = self.meta_store()?;
        let pfn = store.heads_get(order);
        if pfn == SENTINEL {
            return None;
        }
        // 前置断言: 索引式链表要求 pfn < total_pages (越界 = OOB 访问)
        debug_assert!(pfn < self.info.get().total_pages);
        let next = store.links_read_next(crate::privileged::glue::usize_from_u64(pfn));
        store.heads_set(order, next);
        if next != SENTINEL {
            store.links_set_prev(crate::privileged::glue::usize_from_u64(next), SENTINEL);
        }
        Some(pfn)
    }

    /// 将 [`start_pfn`, `start_pfn+npages`) 范围内已清位图 (free) 的页压回 buddy 空闲链表,
    /// 并尝试与相邻空闲块合并.
    ///
    /// 用于 `unreserve_range` / `free_huge_page` 等把先前摘出 buddy 的页归还回池,
    /// 保证空闲链表与位图严格同步.
    /// 调用方必须持有 PMM 锁; 保证范围内各页位图均为 0 (free) 且当前不在空闲链表中.
    fn buddy_free_insert_range(&self, start_pfn: u64, npages: u64) {
        // buddy 元数据未就绪 (早期/未初始化阶段) 时, 不操作空闲链表
        if self.meta_store().is_none() {
            return;
        }
        let end_pfn = start_pfn + npages;
        let mut cur = start_pfn;
        while cur < end_pfn {
            let remaining = end_pfn - cur;
            // 找 cur 自然对齐且 ≤ remaining 的最大 2 的幂块
            let mut order =
                (u64::BITS - 1 - remaining.leading_zeros()).min(u32::from(MAX_BUDDY_ORDER));
            while order > 0 {
                let size = 1u64 << order;
                if cur.is_multiple_of(size) && size <= remaining {
                    break;
                }
                order -= 1;
            }

            // 与相邻空闲伙伴合并 (伙伴不满足同阶空闲则停), 然后压入空闲链表
            // limit_pfn = end_pfn: 合并不得越过本范围, 防止吞掉相邻 reserve 区
            let (merged_pfn, merged_order) = self.buddy_try_merge(
                cur,
                crate::privileged::glue::low_u8_from_u32(order),
                end_pfn,
            );
            self.buddy_list_push(merged_pfn, merged_order);

            // 关键修复 (B05-55): 压回的合并块可能比原块大 (向上合并了伙伴).
            // 必须推进到合并块的末尾, 否则合并块内的页面会被后续迭代再次压入
            // → 同一物理页在空闲链表中出现两次 → 二次分配 → 页表/内核数据被覆盖.
            // 原实现 cur += block_size (原阶大小), 在非对齐范围 (如 swap 16MB
            // reserve 于非 2 的幂对齐基址) 时触发重复压入.
            cur = merged_pfn + (1u64 << merged_order);
        }
    }

    /// 从 buddy 空闲链表摘除与 [`start_pfn`, `start_pfn+npages`) 重叠的所有块,
    /// 将块中不重叠的部分重新压回空闲链表, 然后置位该范围的位图并更新统计.
    ///
    /// 用于 `reserve_range` / `buddy_direct_alloc_aligned` 等"位图式"预留:
    /// 保证空闲链表与位图严格同步, 避免含已分配/预留页的块滞留在空闲链表中,
    /// 否则 `buddy_alloc` 分裂时会把已占用页 push 回空闲链表, 写坏其内容.
    /// 调用方必须持有 PMM 锁; 保证 [`start_pfn`, ...) 各页位图当前均为 0 (free).
    fn buddy_reserve_pfn_range(&self, start_pfn: u64, npages: u64) {
        let end_pfn = start_pfn + npages;
        // H-03 (2026-09-06): 索引式遍历 — FREE_LINKS 已由 init_bitmap 分配,
        // 直接以 pfn 读写链表关系, 不再做物理地址校验 / 解引用物理页.
        let Some(store) = self.meta_store() else {
            return;
        };

        // SAFETY: buddy_reserve_deferred 仅在持有 PMM 锁时访问 (本函数内独占)
        let deferred: &mut alloc::vec::Vec<(u64, u64, u64, u64)> =
            unsafe { &mut *self.buddy_reserve_deferred.get() };
        deferred.clear();

        // 逐阶遍历空闲链表, 摘除与预留范围重叠的块
        for order in 0..=MAX_BUDDY_ORDER {
            let mut cur = store.heads_get(order);
            while cur != SENTINEL {
                // H-03: 先存 next 再可能 remove (remove 会改写链表关系)
                let next = store.links_read_next(crate::privileged::glue::usize_from_u64(cur));
                let block_size = 1u64 << order;
                if cur < end_pfn && cur + block_size > start_pfn {
                    // 重叠: 整块摘除, 元数据整块标记为已分配 (防止后续错误合并)
                    self.buddy_list_remove(cur, order);
                    for i in 0..block_size {
                        store.meta_write(
                            crate::privileged::glue::usize_from_u64(cur + i),
                            BUDDY_ALLOCATED,
                        );
                    }
                    // 不重叠部分暂不压回: 待位图置位后再压回,
                    // 使 buddy_free_insert_range 的合并不会吞掉 reserve 区
                    // (否则合并块覆盖 [start,end) → 压回后置位图 → 链表含在位页 → 二次分配)
                    deferred.push((cur, start_pfn, end_pfn, block_size));
                }
                cur = next;
            }
        }

        // 置位位图并更新统计
        for i in crate::privileged::glue::usize_from_u64(start_pfn)
            ..crate::privileged::glue::usize_from_u64(end_pfn)
        {
            self.set_bit(i);
        }
        self.stats_alloc(npages);

        // 位图置位后, 压回不重叠部分 (buddy_try_merge 遇位图=1 的伙伴会停止合并)
        while let Some((block_pfn, s, e, size)) = deferred.pop() {
            if block_pfn < s {
                self.buddy_free_insert_range(block_pfn, s - block_pfn);
            }
            let block_end = block_pfn + size;
            if block_end > e {
                let right_start = core::cmp::max(block_pfn, e);
                self.buddy_free_insert_range(right_start, block_end - right_start);
            }
        }
    }

    /// 指定阶数执行核心分配.
    fn buddy_alloc(&self, order: u8) -> Option<(u64, u8)> {
        if order > MAX_BUDDY_ORDER {
            return None;
        }
        let store = self.meta_store()?;

        // 寻找 >= 请求阶数的最小可用阶
        let mut avail_order: Option<u8> = None;
        for o in order..=MAX_BUDDY_ORDER {
            let h = store.heads_get(o);
            if h != SENTINEL {
                avail_order = Some(o);
                break;
            }
        }
        let alloc_order = avail_order?;

        let pfn = self.buddy_list_pop(alloc_order)?;

        store.meta_write(
            crate::privileged::glue::usize_from_u64(pfn),
            BUDDY_ALLOCATED,
        );

        // 向下分裂, 直至达到请求阶数
        let cur_pfn = pfn;
        let mut cur_order = alloc_order;
        while cur_order > order {
            cur_order -= 1;
            let buddy_pfn = cur_pfn + (1u64 << cur_order);
            self.buddy_list_push(buddy_pfn, cur_order);
            store.meta_write(
                crate::privileged::glue::usize_from_u64(buddy_pfn),
                cur_order,
            );
        }
        store.meta_write(
            crate::privileged::glue::usize_from_u64(cur_pfn),
            BUDDY_ALLOCATED,
        );

        Some((cur_pfn, order))
    }

    /// 主 `do_alloc`: 处理早期分配与 buddy 分配.
    fn do_alloc(&self, order: u8) -> Option<PhysAddr> {
        if !self.initialized.load(Ordering::Acquire) {
            return if order == 0 {
                self.early_alloc_single()
            } else {
                self.early_alloc_multiple(1u64 << u64::from(order))
            };
        }

        if !self.buddy_ready.load(Ordering::Acquire) {
            // init 完成但 buddy 还未就绪: 回退到 bitmap 扫描
            let count = 1usize << order as usize;
            return self.alloc_from_bitmap_fallback(count);
        }

        let (pfn, _) = self.buddy_alloc(order)?;
        let addr = page_to_phys(pfn);
        let npages = 1u64 << u64::from(order);
        for i in 0..crate::privileged::glue::usize_from_u64(npages) {
            let bit = crate::privileged::glue::usize_from_u64(pfn) + i;
            self.set_bit(bit);
            // 分配即无 COW 待破标: 标记只在 fork 置只读时产生, 归还侧 (`do_free`) 已
            // 清一次, 此处再清一次把"新持有者不继承上一手的标记"钉成分配侧不变式.
            self.frame_cow_reset_locked(bit);
        }
        self.stats_alloc(npages);
        Some(PhysAddr(addr))
    }

    /// 主 `do_free`: 处理 buddy 或 bitmap 释放.
    ///
    /// 异常归还在此处点名归因: 二次释放 / 释放未经分配帧均打印“分配点 + 首次归还点
    /// + 本次归还点”三元组 (见 [`Self::frame_owner`]).
    #[track_caller]
    fn do_free(&self, addr: PhysAddr, order: u8) {
        if !self.initialized.load(Ordering::Acquire) {
            klog_pmm!("[PMM] Warn: free before bitmap init at 0x{:X}", addr.0);
            return;
        }

        let info = self.info.get();
        let pfn = phys_to_page(addr.0);
        if pfn >= info.total_pages {
            klog_pmm!("[PMM] Error: invalid page 0x{:X}", addr.0);
            return;
        }

        // M1 修复: 在 buddy_ready 前后都检测 double-free
        // 位图约定: 1 = 已分配, 0 = 空闲
        if !self.test_bit(crate::privileged::glue::usize_from_u64(pfn)) {
            // 所有权归因: 帧位已为 0 而再次被归还 —— 两条路径在争同一帧.
            // 不点名则仅表现为“某页提前进了空闲链”的静默腐败 (他方仍在用该帧,
            // 下次分配即可能拿到同一帧 → 映射被当数据页覆写).
            let (alloc_site, release_site) =
                self.frame_owner(crate::privileged::glue::usize_from_u64(pfn));
            let alloc = Self::owner_site_loc(alloc_site);
            let retired = Self::owner_site_loc(release_site);
            let here = Location::caller();
            klog_pmm!(
                "[PMM] Warn: double free at pfn {} (addr=0x{:X}) alloc={}:{} first_retire={}:{} this_free={}:{}",
                pfn,
                addr.0,
                alloc.0,
                alloc.1,
                retired.0,
                retired.1,
                here.file(),
                here.line()
            );
            return;
        }

        // 首次归还点入元数据 (保留分配点): 若后续又出现二次归还, 本行就是
        // 告警里的 “first_retire” 字段.
        self.owner_mark_first_release_locked(
            crate::privileged::glue::usize_from_u64(pfn),
            core::ptr::from_ref(Location::caller()).cast::<u8>() as u64,
        );

        // COW 待破标记随帧归还一并清除: 标记的含义是"仍有一张被写保护的用户 leaf 指向
        // 该帧", 帧回到 buddy 后该前提不再成立 —— 不清则下一手分配者可能把"只读 + 带标"
        // 的映射误判成 COW 页, 复制一份无主数据.
        let cow_npages = 1u64 << u64::from(order);
        for i in 0..crate::privileged::glue::usize_from_u64(cow_npages) {
            self.frame_cow_reset_locked(crate::privileged::glue::usize_from_u64(pfn) + i);
        }

        if !self.buddy_ready.load(Ordering::Acquire) {
            let npages = 1u64 << u64::from(order);
            for i in 0..crate::privileged::glue::usize_from_u64(npages) {
                self.clear_bit(crate::privileged::glue::usize_from_u64(pfn) + i);
            }
            self.stats_free(npages);
            return;
        }

        // Clear bitmap
        let npages = 1u64 << u64::from(order);
        for i in 0..crate::privileged::glue::usize_from_u64(npages) {
            self.clear_bit(crate::privileged::glue::usize_from_u64(pfn) + i);
        }

        // 合并并压入空闲链表 (do_free 无范围限制, limit = total_pages)
        let (merged_pfn, merged_order) =
            self.buddy_try_merge(pfn, order, self.info.get().total_pages);
        self.buddy_list_push(merged_pfn, merged_order);
        self.stats_free(npages);
    }

    /// 扫描所有空闲页 (位未置位), 合并为最大阶的 buddy 块.
    fn buddy_init_free_lists(&self, total_pages: usize) {
        let Some(store) = self.meta_store() else {
            return;
        };

        let mut pfn = 0usize;
        while pfn < total_pages {
            if self.test_bit(pfn) {
                pfn += 1;
                continue;
            }

            // 寻找连续空闲段
            let run_start = pfn;
            while pfn < total_pages && !self.test_bit(pfn) {
                pfn += 1;
            }
            let run_len = pfn - run_start;

            // 合并为最大阶 buddy 块
            let mut cur = run_start as u64;
            let mut remaining = run_len;
            while remaining > 0 {
                // ≤ remaining 的最大 2 的幂, 对齐到自身大小
                // H-04 (2026-09-09): 原 `(remaining - 1).leading_zeros()` 在
                // remaining == 1 时 `0.leading_zeros()` = 64 → `64-1-64` 下溢
                // (host debug 暴露; release 下 wrap-around 为 UB 碰巧工作).
                // checked_ilog2: remaining==1 → None → 0 (order-0 单页, 正确语义);
                // 其余与 `BITS-1-leading_zeros` 恒等.
                let max_order = crate::privileged::glue::low_u8_from_u32(
                    (remaining - 1)
                        .checked_ilog2()
                        .unwrap_or(0)
                        .min(u32::from(MAX_BUDDY_ORDER)),
                );
                // 寻找 cur 自然对齐 且 2^order ≤ remaining 的最大阶
                let mut order = max_order;
                while order > 0 {
                    let size = 1usize << order as usize;
                    if crate::privileged::glue::usize_from_u64(cur).is_multiple_of(size)
                        && size <= remaining
                    {
                        break;
                    }
                    order -= 1;
                }
                let block_size = 1usize << order as usize;

                store.meta_write(crate::privileged::glue::usize_from_u64(cur), order);
                self.buddy_list_push(cur, order);

                cur += block_size as u64;
                remaining -= block_size;
            }
        }
    }

    /// 1GB 页直接对齐分配 (超出 buddy 范围).
    fn buddy_direct_alloc_aligned(&self, count: usize, alignment: u64) -> Option<PhysAddr> {
        let total = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
        let align_pages = (alignment / PAGE_SIZE) as usize;
        let mut i = align_pages; // 跳过 page 0
        while i + count <= total {
            if i.is_multiple_of(align_pages) {
                let mut ok = true;
                for j in 0..count {
                    if self.test_bit(i + j) {
                        ok = false;
                        break;
                    }
                }
                if ok {
                    // 摘除空闲链表中重叠的块 + 置位位图 + 更新统计
                    self.buddy_reserve_pfn_range(i as u64, count as u64);
                    return Some(PhysAddr(page_to_phys(i as u64)));
                }
            }
            i += align_pages;
        }
        None
    }

    /// 回退 bitmap 扫描 (在 init 完成但 buddy 还未就绪, 或 buddy 关闭时使用).
    fn alloc_from_bitmap_fallback(&self, count: usize) -> Option<PhysAddr> {
        let total = crate::privileged::glue::usize_from_u64(self.info.get().total_pages);
        for i in 0..total {
            if self.test_bit(i) {
                continue;
            }
            if i + count > total {
                return None;
            }
            let mut ok = true;
            for j in 1..count {
                if self.test_bit(i + j) {
                    ok = false;
                    break;
                }
            }
            if ok {
                for j in 0..count {
                    self.set_bit(i + j);
                }
                self.stats_alloc(count as u64);
                return Some(PhysAddr(page_to_phys(i as u64)));
            }
        }
        None
    }

    // ==================== 早期分配器 (bitmap 之前) ====================

    fn early_alloc_single(&self) -> Option<PhysAddr> {
        let current = self.early_current.fetch_add(PAGE_SIZE, Ordering::Relaxed);
        let aligned = (current + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        self.early_current
            .store(aligned + PAGE_SIZE, Ordering::Relaxed);

        let idx = self.early_count.fetch_add(1, Ordering::Relaxed);
        if idx < MAX_EARLY_ALLOCS {
            // SAFETY: idx < MAX_EARLY_ALLOCS 上界检查保证 early_allocs.add(idx) 不越界;
            // early_allocs 由构造时 OnceCell 初始化为定长数组, 类型为 EarlyAlloc.
            unsafe {
                let a = (*self.early_allocs.get()).as_mut_ptr().add(idx);
                (*a).addr = aligned;
                (*a).size = PAGE_SIZE;
            }
        }
        if aligned >= RAM_BASE + self.read_mem_size() {
            klog_pmm!("[PMM] Error: early alloc OOM");
            return None;
        }
        Some(PhysAddr(aligned))
    }

    fn early_alloc_multiple(&self, count: u64) -> Option<PhysAddr> {
        let size = count * PAGE_SIZE;
        let current = self.early_current.fetch_add(size, Ordering::Relaxed);
        let aligned = (current + PAGE_SIZE - 1) & !(PAGE_SIZE - 1);
        self.early_current.store(aligned + size, Ordering::Relaxed);

        let idx = self.early_count.fetch_add(1, Ordering::Relaxed);
        if idx < MAX_EARLY_ALLOCS {
            // SAFETY: idx < MAX_EARLY_ALLOCS 守护, size = count*PAGE_SIZE, 记录多页范围.
            unsafe {
                let a = (*self.early_allocs.get()).as_mut_ptr().add(idx);
                (*a).addr = aligned;
                (*a).size = size;
            }
        }
        if aligned + size > RAM_BASE + self.read_mem_size() {
            klog_pmm!("[PMM] Error: early multi alloc OOM");
            return None;
        }
        Some(PhysAddr(aligned))
    }
}

// ==================== 全局单例与初始化 ====================

static GLOBAL_PMM: OnceLock<PhysicalMemoryManager> = OnceLock::new();

/// 初始化全局 PMM 单例 (幂等: 已初始化则复用既有实例).
pub fn pmm_init(mem_size: u64, kernel_end: u64) -> &'static PhysicalMemoryManager {
    GLOBAL_PMM.get_or_init(|slot| {
        let pmm = PhysicalMemoryManager::new();
        pmm.init(mem_size, kernel_end);
        slot.write(pmm);
    })
}

/// 初始化物理内存位图。
/// # Panics
/// 在 `pmm_init` 之前调用时 panic。
pub fn pmm_init_bitmap(reserved_after_kernel: u64) {
    let pmm = GLOBAL_PMM
        .get()
        .expect("[PMM] pmm_init_bitmap before pmm_init");
    pmm.init_bitmap(reserved_after_kernel);
}

/// 获取全局 PMM 单例 (未初始化则 panic).
pub fn get_pmm() -> &'static PhysicalMemoryManager {
    GLOBAL_PMM.get_or_panic("PMM")
}

/// 机会式排空延迟 COW 清标项; PMM 尚未初始化时静默跳过.
///
/// 由 [`super::deferred_free::release_tail`] 在释放 `VMM_LOCK` 且发布/追平判据
/// 计算完成后调用; 每个环项按自己的目标集合与代际判定.
pub(crate) fn drain_cow_pending() {
    if let Some(pmm) = GLOBAL_PMM.get() {
        pmm.frame_cow_drain_pending();
    }
}

/// 登记引导交付区并原地预留 (不搬移), 返回表内索引.
///
/// 须在 `pmm_init_bitmap` **之前**调用 (位图建立时统一置位).
///
/// # Panics
///
/// PMM 单例未建立时 panic; 表满或零长度时停机 (见 `PhysicalMemoryManager::early_reserve`).
#[must_use]
pub fn pmm_early_reserve(base: u64, size: u64, label: &'static str) -> usize {
    get_pmm().early_reserve(base, size, label)
}

/// 登记引导交付区并授权搬移, 返回表内索引.
///
/// 须在 `pmm_init_bitmap` **之前**调用; 搬移后的 base 经 [`pmm_early_region`] 读回.
///
/// # Panics
///
/// 同 [`pmm_early_reserve`].
#[must_use]
pub fn pmm_early_reserve_relocatable(base: u64, size: u64, label: &'static str) -> usize {
    get_pmm().early_reserve_relocatable(base, size, label)
}

/// 读回一条早期预留区记录 (搬移后为新址).
///
/// # Panics
///
/// PMM 单例未建立或索引越界时 panic.
#[must_use]
pub fn pmm_early_region(idx: usize) -> EarlyRegion {
    get_pmm().early_region(idx)
}

/// 帧退役归因的模块级入口 (供 `deferred_free::defer_free` 调用).
///
/// 与 [`get_pmm`] 的关键区别: 本入口**绝不 panic**. 所有权元数据是纯观测面,
/// PMM 单例尚未建立 (启动早期 / host 测试仅测链逻辑) 时静默跳过 —— 观测面不得
/// 把控制流打挂 (`free_chain` 的"空链不取 PMM"同一条约束).
pub(crate) fn note_frame_retired(frame: u64, site: u64) {
    if let Some(pmm) = GLOBAL_PMM.get() {
        pmm.note_frame_retired_site(PhysAddr(frame), site);
    }
}

// ==================== 屏障与回滚 ====================

#[derive(Clone, Copy)]
struct PmmSnapshot {
    total_allocs: u64,
    total_frees: u64,
    failed_allocs: u64,
    info: super::MemoryInfo,
}

static PMM_SNAPSHOT: IrqSpinLock<Option<PmmSnapshot>> = IrqSpinLock::new(None);

/// 捕获 PMM 统计快照 (供 FREG 故障恢复回滚).
pub fn pmm_freg_capture() {
    let pmm = get_pmm();
    let mut snap = PMM_SNAPSHOT.lock();
    *snap = Some(PmmSnapshot {
        total_allocs: pmm.total_allocs.load(Ordering::Relaxed),
        total_frees: pmm.total_frees.load(Ordering::Relaxed),
        failed_allocs: pmm.failed_allocs.load(Ordering::Relaxed),
        info: pmm.info.get(),
    });
}

/// 将 PMM 统计回滚到最近一次 `pmm_freg_capture` 捕获的快照.
pub fn pmm_freg_rollback() -> bool {
    let pmm = get_pmm();
    let snap = PMM_SNAPSHOT.lock();
    if let Some(ref s) = *snap {
        pmm.total_allocs.store(s.total_allocs, Ordering::Relaxed);
        pmm.total_frees.store(s.total_frees, Ordering::Relaxed);
        pmm.failed_allocs.store(s.failed_allocs, Ordering::Relaxed);
        pmm.info.set(s.info);
    }
    true
}

fn pmm_freg_capture_cb() {
    pmm_freg_capture();
}
fn pmm_freg_rollback_cb() -> bool {
    pmm_freg_rollback()
}

/// 将 PMM 注册为 FREG 恢复域 (域号 3), 并绑定捕获 / 回滚回调.
pub fn pmm_register_freg_domain() {
    crate::privileged::freg::recovery_domain_register(3);
    if let Some(dom) = crate::privileged::freg::RECOVERY_MANAGER.lock().find(3) {
        *dom.capture_cb.lock() = Some(pmm_freg_capture_cb);
        *dom.rollback_cb.lock() = Some(pmm_freg_rollback_cb);
    }
}

#[cfg(test)]
mod cow_pending_ring_tests {
    use super::{COW_PENDING_CAP, CowPendingEntry, CowPendingRing, CowPushOutcome};

    /// 单测独立空环构造 (生产静态环走文件末尾 `COW_PENDING_RING` 初值).
    impl CowPendingRing {
        fn new() -> Self {
            Self {
                entries: [const { CowPendingEntry::empty() }; COW_PENDING_CAP],
                head: 0,
                tail: 0,
                len: 0,
                overflow: false,
            }
        }
    }

    fn entry(pfn: usize, generation: u64, cpu: usize) -> CowPendingEntry {
        let mut targets = [0; crate::privileged::smp::CPU_MASK_WORDS];
        if cpu < crate::privileged::config::MAX_CPUS {
            targets[cpu / 64] |= 1u64 << (cpu % 64);
        }
        CowPendingEntry {
            pfn,
            generation,
            targets,
        }
    }

    /// 环满后溢出标必须置位; 重复 pfn 合并不得掩盖溢出.
    ///
    /// 判别力: 若把 `self.overflow = true` 删掉, 超容后的断言变红,
    /// 溢出状态将不可观测.
    #[test]
    fn overflow_is_reported() {
        let mut ring = CowPendingRing::new();
        for pfn in 1..=COW_PENDING_CAP {
            assert_eq!(
                ring.push(entry(pfn, 1, 0)),
                CowPushOutcome::Added,
                "容量内唯一 pfn 应入环: {pfn}"
            );
        }
        assert!(!ring.overflow, "恰好装满不应置溢出");

        assert_eq!(
            ring.push(entry(COW_PENDING_CAP + 1, 1, 0)),
            CowPushOutcome::Overflow,
            "超容 pfn 不得入环"
        );
        assert!(ring.overflow, "首个超容唯一 pfn 必须置溢出");
        assert_eq!(
            ring.push(entry(1, 2, 1)),
            CowPushOutcome::Merged,
            "重复 pfn 应合并"
        );
        assert!(ring.overflow, "重复 pfn 不得清除溢出标");
    }

    /// 重复 pfn 合并必须取更大代际与目标集合并集 (不能缩小等待条件).
    #[test]
    fn duplicate_merges_with_union_and_max_generation() {
        let mut ring = CowPendingRing::new();
        assert_eq!(ring.push(entry(7, 3, 0)), CowPushOutcome::Added);
        assert_eq!(ring.push(entry(7, 5, 1)), CowPushOutcome::Merged);
        let merged = ring.pop().expect("应有一项");
        assert_eq!(merged.pfn, 7);
        assert_eq!(merged.generation, 5);
        assert_eq!(merged.targets[0] & 0b11, 0b11, "两个目标核都必须保留");
    }
}

#[cfg(test)]
mod meta_layout_guard_tests {
    use super::{PhysicalMemoryManager, VecMetaStore, layout_meta_at};

    const MEM: u64 = 64 * 1024 * 1024;
    const KERNEL_END: u64 = 4 * 1024 * 1024;
    const RESERVED: u64 = 10 * 1024 * 1024;

    /// 负控制: 布局落位与已登记预留区重叠 (等同"尺寸估低 / 避让漏判") 时, 硬校验
    /// 必须停机.
    ///
    /// 判别力: 删掉 `verify_meta_layout` 里的重叠断言, 本测试不再 panic 而变红;
    /// 只保留"落点会避让"的分配器、不做落位后复核时, 同类回归无人报警.
    #[test]
    #[should_panic(expected = "重叠")]
    fn verify_rejects_layout_overlapping_early_region() {
        let pmm = PhysicalMemoryManager::new();
        pmm.inject_meta_store(VecMetaStore::new());
        pmm.init(MEM, KERNEL_END);
        // 固件区正落在"从 kernel_end 直接起排"的元数据窗内 (偏移 32 KiB = FREE_LINKS).
        let firmware = KERNEL_END + RESERVED + 0x8000;
        let idx = pmm.early_reserve(firmware, super::PAGE_SIZE, "firmware");
        assert_eq!(idx, 0);

        let total_pages = crate::privileged::glue::usize_from_u64(MEM / super::PAGE_SIZE);
        let bad = layout_meta_at(KERNEL_END, total_pages, RESERVED);
        assert!(
            bad.floor < firmware && firmware < bad.span_end(),
            "前置条件: 该布局确实压过固件区"
        );
        pmm.verify_meta_layout(&bad);
    }
}
