//! Virtual Memory Area (VMA) — 用户地址空间管理
//!
//! 为每个进程的地址空间维护一组 VMA 描述符，提供：
//! - `mmap`/`munmap`/`mprotect`/`mremap` 语义
//! - 页错误 (page fault) 时的 demand paging 查找
//! - 地址空间布局 (stack/heap/mmap 方向)
//!
//! ## 数据结构
//!
//! 每个地址空间 (`MmStruct`) 维护一个按起始地址排序的 VMA 列表。
//! 当前使用 `Vec<Vma>` 实现，后续可升级为红黑树优化 O(log n) 查找。
//!
//! ## 安全
//!
//! `MmStruct` 内部保护由 `spin::Mutex` 提供。
//! `Vma` 中的物理页映射感知与 PMM 协作。

#![deny(missing_docs)]

use super::numa::NumaRangePolicy;
use super::{PAGE_SIZE, PageFlags, VirtAddr};
use crate::privileged::sync::IrqSpinLock as Mutex;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// VMA 行为属性标志 (与 `PageFlags` 区分: `PageFlags` 是硬件页表属性, `VmFlags` 是内核策略)
///
/// ## 设计
///
/// - 32 位位掩码, atomic 友好
/// - 与 Linux `vm_flags` 同源, 但仅实现 `Edgine` 用到的子集
/// - mlock 路径 (MADV_*) 与 fork 行为 (`MADV_DONTFORK`) 由 `VmFlags` 驱动
/// - 与 `PageFlags` 解耦: mlock 不修改页表权限, 仅在内核策略路径被检查
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(transparent)]
pub struct VmFlags(pub u32);

impl VmFlags {
    /// 空标志集 (无任何策略位)
    pub const EMPTY: Self = Self(0);

    // ─── mlock 族 ────────────────────────────────────────────
    /// `mlock`/`mlockall(MCL_CURRENT)` 锁定的页: 不参与 swap/reclaim
    pub const MLOCKED: Self = Self(1 << 0);
    /// `mlockall(MCL_FUTURE)` 设置: 此后 mmap/匿名页自动锁定
    pub const LOCKED_FUTURE: Self = Self(1 << 1);
    /// `mlockall(MCL_ONFAULT)` 设置: 触达时才锁定 (Linux 4.4+)
    pub const LOCKED_ONFAULT: Self = Self(1 << 2);

    // ─── madvise 族 ──────────────────────────────────────────
    /// `MADV_DONTNEED`: 释放页 (下次 #PF 触发 zero-page 重新 alloc)
    pub const MADV_DONTNEED: Self = Self(1 << 4);
    /// `MADV_PAGEOUT`: 把不活跃页换出到 swap / 释放到 page cache
    pub const MADV_PAGEOUT: Self = Self(1 << 5);
    /// `MADV_FREE`: 仅清 PTE present 位 + 标记可释放, 不实际回收 (POSIX 2008)
    pub const MADV_FREE: Self = Self(1 << 6);
    /// `MADV_RANDOM`: 访问模式提示
    pub const MADV_RANDOM: Self = Self(1 << 7);
    /// `MADV_SEQUENTIAL`: 顺序读, 提前丢页
    pub const MADV_SEQUENTIAL: Self = Self(1 << 8);
    /// `MADV_WILLNEED`: 预读 (触发 readahead)
    pub const MADV_WILLNEED: Self = Self(1 << 9);

    /// 返回原始位掩码
    #[inline]
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }
    /// 由原始位掩码构造 (不校验未定义位)
    #[inline]
    #[must_use]
    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }
    /// 是否包含 `other` 的全部标志位
    #[inline]
    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    /// 置位并返回新标志集
    #[inline]
    #[must_use]
    pub const fn insert(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
    /// 清位并返回新标志集
    #[inline]
    #[must_use]
    pub const fn remove(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
    /// 是否不含任何标志位
    #[inline]
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }
}

impl core::ops::BitOr for VmFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        self.insert(rhs)
    }
}
impl core::ops::BitOrAssign for VmFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}
impl core::ops::BitAnd for VmFlags {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}
impl core::ops::BitAndAssign for VmFlags {
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

/// 虚拟内存区域 (VMA) 类型.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VmaType {
    /// 匿名映射 (malloc / `mmap(MAP_ANONYMOUS)`)
    Anonymous = 0,
    /// 文件映射 (mmap file)
    FileBacked = 1,
    /// 用户栈 (向下增长)
    Stack = 2,
    /// 堆 (brk/sbrk)
    Heap = 3,
    /// vDSO
    Vdso = 4,
    /// vsyscall / vvar
    Vsvar = 5,
    /// 保护页 (不可访问)
    Guard = 6,
    /// 设备 MMIO 映射
    Device = 7,
}

impl VmaType {
    /// 由 `u8` 编码还原 VMA 类型 (未知编码退化为 `Guard`)
    #[must_use]
    pub fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Anonymous,
            1 => Self::FileBacked,
            2 => Self::Stack,
            3 => Self::Heap,
            4 => Self::Vdso,
            5 => Self::Vsvar,
            7 => Self::Device,
            _ => Self::Guard,
        }
    }
}

/// 虚拟内存区域 (VMA): 描述一段地址区间的映射属性与后端信息.
#[derive(Debug, Clone)]
pub struct Vma {
    /// 区间起始地址 (含, 页对齐)
    pub start: usize,
    /// 区间结束地址 (不含)
    pub end: usize,
    /// 页表硬件标志
    pub flags: PageFlags,
    /// VMA 类型
    pub kind: VmaType,
    /// 文件映射在文件内的起始偏移
    pub offset: u64,
    /// 文件映射: inode 编号 (`None` = 无文件后端)
    pub inode_id: Option<u32>,
    /// 文件映射: 是否为 `MAP_SHARED` (true) 或 `MAP_PRIVATE` (false)
    pub shared: bool,
    /// 匿名 `MAP_SHARED`: 共享页对象. `Some` 时 `shared` 恒为 true，缺页走对象
    /// 取页而非私有 COW; `None` 为普通匿名/文件 VMA.
    pub anon_shared: Option<alloc::sync::Arc<super::AnonShared>>,
    /// 文件映射: 创建该 VMA 的 pwm (用于 #PF 时 `vfs_pread_inode` 权限校验).
    /// 匿名/堆/栈/设备/保护 VMA 始终为 0.
    pub file_pwm: u64,
    /// 文件映射: 挂载点在当前进程挂载命名空间挂载表中的索引. None = 匿名 VMA
    /// 或未注册挂载 (退到根). #PF miss 时由 `page_fault` 读此字段
    /// 经挂载表解析对应 `FileSystem` 的 `fs_pread_inode` 完成 mmap prewarm.
    /// 用 usize 而非 &str 避免
    /// 'static 借用 / 静态 buffer 泄漏的复杂度.
    pub mount_idx: Option<usize>,
    /// 内核策略标志 (madvice/mlock/fork 行为). 与 `PageFlags` 解耦.
    pub vm_flags: VmFlags,
    /// VMA 级 NUMA 内存策略 (`mbind` 设置). `None` = 未设置, 回退进程级策略
    /// (`NumaMempolicy`), 两级查询见 `privileged::mm::numa::effective_policy_for`.
    pub numa: Option<NumaRangePolicy>,
}

/// 文件映射 VMA 创建参数 (供 [`Vma::file_backed`] 使用)
pub struct FileBackedVma {
    /// 区间起始地址 (含, 页对齐)
    pub start: usize,
    /// 区间结束地址 (不含)
    pub end: usize,
    /// 页表硬件标志
    pub flags: PageFlags,
    /// 文件映射在文件内的起始偏移
    pub offset: u64,
    /// 文件映射: inode 编号
    pub inode_id: u32,
    /// 创建该 VMA 的 pwm (用于 #PF 时 `vfs_pread_inode` 权限校验)
    pub pwm: u64,
    /// 是否为 `MAP_SHARED` (true) 或 `MAP_PRIVATE` (false)
    pub shared: bool,
    /// 挂载点在当前进程挂载命名空间挂载表中的索引
    pub mount_idx: Option<usize>,
}

/// 两个 VMA 是否指向同一个匿名共享对象.
///
/// `MAP_SHARED|MAP_ANONYMOUS` 的 VMA 必须绑定具体 `AnonShared` 对象; 两个不同
/// 对象即使 kind/flags 相同也不能合并, 否则会丢掉其中一份映射的页后端.
fn same_anon_backing(left: &Vma, right: &Vma) -> bool {
    match (&left.anon_shared, &right.anon_shared) {
        (None, None) => true,
        (Some(a), Some(b)) => alloc::sync::Arc::ptr_eq(a, b),
        _ => false,
    }
}

impl Vma {
    /// 创建匿名 VMA (无文件后端、无特殊策略)
    #[must_use]
    pub fn new(start: usize, end: usize, flags: PageFlags, kind: VmaType) -> Self {
        Self {
            start,
            end,
            flags,
            kind,
            offset: 0,
            inode_id: None,
            shared: false,
            anon_shared: None,
            file_pwm: 0,
            mount_idx: None,
            vm_flags: VmFlags::EMPTY,
            numa: None,
        }
    }

    /// 创建匿名共享 VMA：`shared = true`，缺页由 `object` 提供同一物理页.
    #[must_use]
    pub fn anon_shared(
        start: usize,
        end: usize,
        flags: PageFlags,
        object: alloc::sync::Arc<super::AnonShared>,
    ) -> Self {
        Self::anon_shared_with_offset(start, end, flags, object, 0)
    }

    /// 创建带对象内起始偏移的共享 VMA（memfd 非零 `mmap` offset 使用）.
    #[must_use]
    pub fn anon_shared_with_offset(
        start: usize,
        end: usize,
        flags: PageFlags,
        object: alloc::sync::Arc<super::AnonShared>,
        offset: u64,
    ) -> Self {
        Self {
            start,
            end,
            flags,
            kind: VmaType::Anonymous,
            offset,
            inode_id: None,
            shared: true,
            anon_shared: Some(object),
            file_pwm: 0,
            mount_idx: None,
            vm_flags: VmFlags::EMPTY,
            numa: None,
        }
    }

    /// 创建文件映射 VMA
    ///
    /// `pwm` 为创建该映射的进程凭证, #PF 同步填 pcache 时通过
    /// `vfs_pread_inode(mount_idx, inode, off, dst, pwm)` 校验文件访问权限,
    /// 避免越权读取其它用户文件. `mount_idx` 决定 #PF miss 时调哪个
    /// `FileSystem` trait (例如 0 → `RamFS`, 1 → `DevFS`).
    #[must_use]
    pub fn file_backed(args: &FileBackedVma) -> Self {
        let FileBackedVma {
            start,
            end,
            flags,
            offset,
            inode_id,
            pwm,
            shared,
            mount_idx,
        } = *args;
        Self {
            start,
            end,
            flags,
            kind: VmaType::FileBacked,
            offset,
            inode_id: Some(inode_id),
            shared,
            anon_shared: None,
            file_pwm: pwm,
            mount_idx,
            vm_flags: VmFlags::EMPTY,
            numa: None,
        }
    }

    /// 以当前 VMA 为模板生成子区间片段（保留后端/共享对象/策略字段）.
    fn fragment(&self, start: usize, end: usize, flags: PageFlags, offset: u64) -> Self {
        Self {
            start,
            end,
            flags,
            kind: self.kind,
            offset,
            inode_id: self.inode_id,
            shared: self.shared,
            anon_shared: self.anon_shared.clone(),
            file_pwm: self.file_pwm,
            mount_idx: self.mount_idx,
            vm_flags: self.vm_flags,
            numa: self.numa,
        }
    }

    /// 区间字节数 (`end - start`)
    #[inline]
    #[must_use]
    pub fn size(&self) -> usize {
        self.end - self.start
    }

    /// 地址是否落在区间内 (`[start, end)`)
    #[inline]
    #[must_use]
    pub fn contains(&self, addr: usize) -> bool {
        addr >= self.start && addr < self.end
    }

    /// 是否为保护页 VMA
    #[inline]
    #[must_use]
    pub fn is_guard(&self) -> bool {
        self.kind == VmaType::Guard
    }

    /// 是否为用户栈 VMA
    #[inline]
    #[must_use]
    pub fn is_stack(&self) -> bool {
        self.kind == VmaType::Stack
    }

    /// VMA 是否被 mlock 锁定 (参与 swap/reclaim 跳过判断)
    #[inline]
    #[must_use]
    pub fn is_mlocked(&self) -> bool {
        self.vm_flags.contains(VmFlags::MLOCKED)
    }
}

/// 每个地址空间可分配的 `mm_cid` 槽位数（与 `MAX_PROCESSES` 对齐）.
pub const MM_CID_SLOTS: usize = 256;
const MM_CID_WORDS: usize = MM_CID_SLOTS / 64;

/// 进程地址空间描述符 (mm): 持有 VMA 列表、brk 边界与 mlock 状态.
///
/// ## 生命周期（M5 起计数化）
///
/// `MmStruct` 由装载路径以 `Box` 创建（`ref_count = 1`），`CLONE_VM` 子任务
/// 按指针共享时 `mm_retain`，`fork` 时经 [`MmStruct::dup_for_fork`] 复制出独立
/// 描述符（新对象 `ref_count = 1`，VMA 列表深拷贝、`AnonShared` 仅加 `Arc` 引用）；
/// 进程退出（`Process::drop`）与 exec 换表（旧 mm）`mm_release`；最后一个持有者
/// 归零时回收本对象与 VMA 容器。
/// 页表（cr3）另有帧持有计数，二者分层：fork 的 COW 克隆会得到新 cr3，且 VMA
/// 描述符也独立；`CLONE_VM` 仍共享同一 `MmStruct` 与页表根。
pub struct MmStruct {
    /// 持有者引用计数（1 = 创建者；`CLONE_VM` 共享继承 +1；退出/换表 -1；fork 独立副本为新 1）
    pub ref_count: AtomicU32,
    /// 按起始地址排序的 VMA 列表 (受锁保护)
    pub vmas: Mutex<Vec<Vma>>,
    /// 堆起始地址
    pub start_brk: AtomicUsize,
    /// 当前程序间断点 (堆顶)
    pub brk: AtomicUsize,
    /// 用户栈初始栈顶地址
    pub start_stack: usize,
    /// mmap 区域分配起始地址
    pub mmap_base: usize,
    /// 已锁定物理字节数 (mlock 累计). 用于 `RLIMIT_MEMLOCK` 校验.
    /// fork 时按父进程当前值复制到子进程独立描述符; `CLONE_VM` 线程共享.
    pub locked_vm: AtomicUsize,
    /// 进程级 mlockall 标志 (`MCL_CURRENT` | `MCL_FUTURE` | `MCL_ONFAULT`).
    pub mlock_all_flags: AtomicU32,
    /// per-mm `mm_cid` 占用位图：第 n 位为 1 表示编号 n+1 已分配给
    /// 共享本地址空间的某个任务.
    mm_cid_bits: [AtomicU64; MM_CID_WORDS],
}

/// madvise: 对完全落入 [start, `end_addr`) 的 VMA 原地打 `flag`, 并收集覆盖区间.
///
/// 返回锁定字节数; 每个覆盖区间同时压入 `touched`.
fn madvise_flag_covered(
    vmas: &mut [Vma],
    start: usize,
    end_addr: usize,
    flag: VmFlags,
    touched: &mut alloc::vec::Vec<(usize, usize)>,
) -> usize {
    let mut locked = 0usize;
    for vma in vmas.iter_mut() {
        if vma.end <= start || vma.start >= end_addr {
            continue;
        }
        // 只取重叠部分
        let ovl_start = vma.start.max(start);
        let ovl_end = vma.end.min(end_addr);

        // 需要拆分时延后, 简化路径: 整 VMA 覆盖
        if vma.start >= start && vma.end <= end_addr {
            vma.vm_flags = vma.vm_flags.insert(flag);
            locked += ovl_end - ovl_start;
            touched.push((ovl_start, ovl_end));
        }
    }
    locked
}

/// madvise: 拆分前缀 [`vma_start`, start), 覆盖段 [start, `vma_end`) 打 `flag`.
///
/// 返回新增锁定字节数; 覆盖区间同时压入 `touched`.
fn madvise_split_prefix(
    vmas: &mut alloc::vec::Vec<Vma>,
    i: usize,
    start: usize,
    flag: VmFlags,
    touched: &mut alloc::vec::Vec<(usize, usize)>,
) -> usize {
    let vma_start = vmas[i].start;
    let vma_end = vmas[i].end;
    let prefix = Vma {
        start: vma_start,
        end: start,
        flags: vmas[i].flags,
        kind: vmas[i].kind,
        offset: vmas[i].offset,
        inode_id: vmas[i].inode_id,
        shared: vmas[i].shared,
        anon_shared: vmas[i].anon_shared.clone(),
        file_pwm: vmas[i].file_pwm,
        mount_idx: vmas[i].mount_idx,
        vm_flags: vmas[i].vm_flags,
        numa: vmas[i].numa,
    };
    let new = Vma {
        start,
        end: vma_end,
        flags: vmas[i].flags,
        kind: vmas[i].kind,
        offset: vmas[i].offset + (start - vma_start) as u64,
        inode_id: vmas[i].inode_id,
        shared: vmas[i].shared,
        anon_shared: vmas[i].anon_shared.clone(),
        file_pwm: vmas[i].file_pwm,
        mount_idx: vmas[i].mount_idx,
        vm_flags: vmas[i].vm_flags.insert(flag),
        numa: vmas[i].numa,
    };
    vmas[i] = prefix;
    vmas.insert(i + 1, new);
    let ins_start = vmas[i + 1].start;
    let ins_end = vmas[i + 1].end;
    touched.push((ins_start, ins_end));
    ins_end - ins_start
}

/// madvise: 拆分后缀 [`end_addr`, `vma_end`), 覆盖段 [`vma_start`, `end_addr`) 打 `flag`.
///
/// 返回新增锁定字节数; 覆盖区间同时压入 `touched`.
fn madvise_split_suffix(
    vmas: &mut alloc::vec::Vec<Vma>,
    i: usize,
    end_addr: usize,
    flag: VmFlags,
    touched: &mut alloc::vec::Vec<(usize, usize)>,
) -> usize {
    let vma_start = vmas[i].start;
    let vma_end = vmas[i].end;
    let new = Vma {
        start: vma_start,
        end: end_addr,
        flags: vmas[i].flags,
        kind: vmas[i].kind,
        offset: vmas[i].offset,
        inode_id: vmas[i].inode_id,
        shared: vmas[i].shared,
        anon_shared: vmas[i].anon_shared.clone(),
        file_pwm: vmas[i].file_pwm,
        mount_idx: vmas[i].mount_idx,
        vm_flags: vmas[i].vm_flags.insert(flag),
        numa: vmas[i].numa,
    };
    let suffix = Vma {
        start: end_addr,
        end: vma_end,
        flags: vmas[i].flags,
        kind: vmas[i].kind,
        offset: vmas[i].offset + (end_addr - vma_start) as u64,
        inode_id: vmas[i].inode_id,
        shared: vmas[i].shared,
        anon_shared: vmas[i].anon_shared.clone(),
        file_pwm: vmas[i].file_pwm,
        mount_idx: vmas[i].mount_idx,
        vm_flags: vmas[i].vm_flags,
        numa: vmas[i].numa,
    };
    vmas[i] = new;
    vmas.insert(i + 1, suffix);
    let ins_start = vmas[i].start;
    let ins_end = vmas[i].end;
    touched.push((ins_start, ins_end));
    ins_end - ins_start
}

/// madvise: 对 [start, `end_addr`) 打 `flag`, 跨界 VMA 先拆分为三段再打标.
///
/// 返回锁定字节数与需回收区间列表. 简化路径: 完全覆盖者原地打标, 不再拆分.
fn apply_madvise_split(
    vmas: &mut alloc::vec::Vec<Vma>,
    start: usize,
    end_addr: usize,
    flag: VmFlags,
) -> (usize, alloc::vec::Vec<(usize, usize)>) {
    let mut touched: alloc::vec::Vec<(usize, usize)> = alloc::vec::Vec::new();
    let mut locked = madvise_flag_covered(vmas, start, end_addr, flag, &mut touched);

    // 跨 VMA 边界的部分: 单独拆分处理
    let mut i = 0;
    while i < vmas.len() {
        let vma_start = vmas[i].start;
        let vma_end = vmas[i].end;
        if vma_end <= start || vma_start >= end_addr {
            i += 1;
            continue;
        }
        // 部分覆盖 [start, end) 范围, 拆分
        if vma_start < start {
            locked += madvise_split_prefix(vmas, i, start, flag, &mut touched);
            i += 2;
        } else if vma_end > end_addr {
            locked += madvise_split_suffix(vmas, i, end_addr, flag, &mut touched);
            i += 2;
        } else {
            i += 1;
        }
    }
    (locked, touched)
}

impl Default for MmStruct {
    fn default() -> Self {
        Self::new()
    }
}

/// 增加一次 `MmStruct` 持有引用（`CLONE_VM` 按指针共享继承时调用）。
///
/// 继承方把父 `Process::mm` 写入子进程槽位后调用本函数，使「同一 mm 指针被
/// N 个进程持有」在计数上可见；这样任一方退出只注销自己那一份。
///
/// # Safety
///
/// `mm` 必须为 null，或指向一个仍有效的 `MmStruct`（由 `Box::into_raw` 建立且
/// `ref_count >= 1`）；同一对象的 retain/release 次数必须配对。
pub unsafe fn mm_retain(mm: *mut MmStruct) {
    if mm.is_null() {
        return;
    }
    // SAFETY: 非空即有效 (见 # Safety); 只做原子自增, 不构造引用.
    unsafe {
        (*mm).ref_count.fetch_add(1, Ordering::AcqRel);
    }
}

/// 注销一次 `MmStruct` 持有引用；最后一个持有者归零时回收本体与 VMA 容器。
///
/// 进程退出（`Process::drop`）与 exec 换表（旧 mm）调用；`CLONE_VM` 共享者各持一份，
/// 因此先退出的一方只减计数，不会拆掉仍在用的 VMA 描述符。
///
/// # Safety
///
/// `mm` 必须为 null，或指向仍有效的 `MmStruct`；release 次数不得超过
/// 创建计数 + retain 次数。若本调用使计数归零，之后不得再解引用该指针。
pub unsafe fn mm_release(mm: *mut MmStruct) {
    if mm.is_null() {
        return;
    }
    // SAFETY: 非空即有效 (见 # Safety); 原子减计数, 归零者才拥有释放权.
    let prev = unsafe { (*mm).ref_count.fetch_sub(1, Ordering::AcqRel) };
    if prev == 1 {
        // SAFETY: prev == 1 表示本调用是最后一个持有者, 且对象由 `Box::into_raw`
        // 建立、无其他解引用者; 此处归还 Box 是唯一销毁点.
        drop(unsafe { alloc::boxed::Box::from_raw(mm) });
    }
}

impl MmStruct {
    /// 创建空的地址空间描述符（`ref_count = 1`，创建者即首个持有者）
    #[must_use]
    pub fn new() -> Self {
        Self {
            ref_count: AtomicU32::new(1),
            vmas: Mutex::new(Vec::new()),
            start_brk: AtomicUsize::new(0),
            brk: AtomicUsize::new(0),
            start_stack: 0,
            mmap_base: 0,
            locked_vm: AtomicUsize::new(0),
            mlock_all_flags: AtomicU32::new(0),
            mm_cid_bits: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// fork 时复制出子进程独立的地址空间描述符.
    ///
    /// VMA 列表逐项克隆: 标量字段与 `Vma` 布局独立可变, `Arc<AnonShared>` 仅
    /// 增加引用计数以延续共享对象; 页表由调用方另走 COW 克隆. 新描述符
    /// `ref_count = 1` 归子进程独占, `mm_cid` 位图为空 (per-mm 编号不继承,
    /// 由子进程随后自行分配).
    #[must_use]
    pub fn dup_for_fork(&self) -> Self {
        let vmas = self.vmas.lock().clone();
        Self {
            ref_count: AtomicU32::new(1),
            vmas: Mutex::new(vmas),
            start_brk: AtomicUsize::new(self.start_brk.load(Ordering::Acquire)),
            brk: AtomicUsize::new(self.brk.load(Ordering::Acquire)),
            start_stack: self.start_stack,
            mmap_base: self.mmap_base,
            locked_vm: AtomicUsize::new(self.locked_vm.load(Ordering::Acquire)),
            mlock_all_flags: AtomicU32::new(self.mlock_all_flags.load(Ordering::Acquire)),
            mm_cid_bits: core::array::from_fn(|_| AtomicU64::new(0)),
        }
    }

    /// 在本地址空间内分配一个未占用的 `mm_cid`（1..=256）.
    ///
    /// 分配无锁（逐字 CAS），溢出返回 `None`；时间顺序上同一任务退出前不会
    /// 归还编号，因此并发共享本 mm 的任务之间编号互异.
    #[must_use]
    pub fn alloc_mm_cid(&self) -> Option<u32> {
        for (word_index, word) in self.mm_cid_bits.iter().enumerate() {
            loop {
                let current = word.load(Ordering::Acquire);
                if current == u64::MAX {
                    break;
                }
                let bit = (!current).trailing_zeros();
                let mask = 1u64 << bit;
                if word
                    .compare_exchange_weak(
                        current,
                        current | mask,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    let slot = word_index
                        .saturating_mul(64)
                        .saturating_add(usize::try_from(bit).unwrap_or(0));
                    return u32::try_from(slot.saturating_add(1)).ok();
                }
            }
        }
        None
    }

    /// 归还本地址空间内先前分配的 `mm_cid`；非法/未占用编号静默忽略.
    pub fn release_mm_cid(&self, cid: u32) {
        if cid == 0 {
            return;
        }
        let Ok(index) = usize::try_from(cid - 1) else {
            return;
        };
        if index >= MM_CID_SLOTS {
            return;
        }
        let word = index >> 6;
        let bit = index & 63;
        self.mm_cid_bits[word].fetch_and(!(1u64 << bit), Ordering::AcqRel);
    }

    /// 查找包含 `addr` 的 VMA
    pub fn find_vma(&self, addr: usize) -> Option<Vma> {
        let vmas = self.vmas.lock();
        vmas.iter().find(|v| v.contains(addr)).cloned()
    }

    /// 判断 `[start, end)` 是否被现有 VMA 完整覆盖 (无空洞)
    ///
    /// `userfaultfd` 注册区间校验使用: 只有完整映射的范围才允许注册缺页拦截.
    ///
    /// 允许区间是某个 VMA 的真子集, 也允许跨多个相邻 VMA (目标区间本身无需对齐到 VMA
    /// 边界) — 与 [`Self::set_numa_policy_range`] 的"整 VMA 对齐"要求不同: uffd 注册
    /// 区间独立于 VMA 策略字段, 不存在"策略越界应用到整个 VMA"的问题.
    pub fn range_is_mapped(&self, start: usize, end: usize) -> bool {
        if end <= start {
            return false;
        }
        let vmas = self.vmas.lock();
        let mut covered = 0usize;
        for vma in vmas.iter() {
            if vma.end <= start || vma.start >= end {
                continue;
            }
            covered += vma.end.min(end) - vma.start.max(start);
        }
        covered == end - start
    }

    /// 当前 VMA 覆盖的虚拟地址空间总字节数.
    ///
    /// P-09.1: `RLIMIT_AS` 检查的当前用量口径。VMA 是用户虚拟地址空间的
    /// 权威描述，页表只反映已触达页；地址空间限制必须按 VMA 总量而非 RSS 计。
    #[must_use]
    pub fn total_vma_bytes(&self) -> u64 {
        let vmas = self.vmas.lock();
        vmas.iter().fold(0u64, |total, vma| {
            total.saturating_add(u64::try_from(vma.size()).unwrap_or(u64::MAX))
        })
    }

    /// `[start, end)` 与现有 VMA 的重叠字节数.
    ///
    /// P-09.1: `MAP_FIXED` / `MAP_FIXED_NOREPLACE` 会先拆除落点范围，计算
    /// `RLIMIT_AS` 增量时必须扣掉这部分旧映射，否则替换大区间会被误拒。
    #[must_use]
    pub fn range_overlap_bytes(&self, start: usize, end: usize) -> u64 {
        if end <= start {
            return 0;
        }
        let vmas = self.vmas.lock();
        vmas.iter().fold(0u64, |total, vma| {
            let overlap_start = vma.start.max(start);
            let overlap_end = vma.end.min(end);
            if overlap_end <= overlap_start {
                total
            } else {
                total.saturating_add(u64::try_from(overlap_end - overlap_start).unwrap_or(u64::MAX))
            }
        })
    }

    /// 查询 `addr` 所在 VMA 的 VMA 级 NUMA 策略 (两级查询的 VMA 层)
    ///
    /// 返回 `None` 表示该 VMA 未设置 `mbind` 策略, 调用方应回退进程级策略
    /// (`NumaMempolicy`). 两级组合见 `privileged::mm::numa::effective_policy_for`.
    pub fn numa_policy_at(&self, addr: usize) -> Option<NumaRangePolicy> {
        let vmas = self.vmas.lock();
        vmas.iter().find(|v| v.contains(addr)).and_then(|v| v.numa)
    }

    /// 设置 `[start, end)` 覆盖 VMA 的 VMA 级 NUMA 策略 (`mbind` 机制辅助)
    ///
    /// `policy` 为 `None` 表示清除 (Linux `MPOL_DEFAULT` 语义, 回退进程级策略).
    /// 返回被设置的字节数.
    ///
    /// SIMPLIFIED: 要求 `[start, end)` 被现有 VMA 完整覆盖且不跨 VMA 边界 (无 `split_vma`);
    /// 空洞或部分重叠一律 `EFAULT`, 不做拆分. 影响面: Linux "按 VMA 边界拆分后部分生效"
    /// 的调用在此被整体拒绝. 何时需扩展: 引入 `split_vma` 后改为逐 VMA 拆分处理.
    ///
    /// # Errors
    /// 当 `end <= start`, 或范围未被现有 VMA 完整覆盖时返回 `EFAULT`.
    pub fn set_numa_policy_range(
        &self,
        start: usize,
        end: usize,
        policy: Option<NumaRangePolicy>,
    ) -> Result<usize, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;

        if end <= start {
            return Err(Errno::Efault);
        }

        let mut vmas = self.vmas.lock();

        // 第一遍: 校验完整覆盖 (避免部分 VMA 已改后再返回错误)
        let mut covered = 0usize;
        for vma in vmas.iter() {
            if vma.end <= start || vma.start >= end {
                continue;
            }
            if vma.start < start || vma.end > end {
                return Err(Errno::Efault);
            }
            covered += vma.end - vma.start;
        }
        if covered != end - start {
            return Err(Errno::Efault);
        }

        // 第二遍: 写入策略
        for vma in vmas.iter_mut() {
            if vma.start >= start && vma.end <= end {
                vma.numa = policy;
            }
        }

        Ok(covered)
    }

    /// 添加 VMA (合并相邻同类 VMA)
    ///
    /// # Errors
    /// 当新 VMA 与已有 VMA 重叠且类型 (`vma_type`) 或标志 (`flags`) 不同 (即不兼容映射) 时,
    /// 返回 `Err("VMA overlap with incompatible mapping")`.
    /// 文件映射另要求不重叠: 每个 VMA 承载自己的 `inode_id/offset`, 合并会把
    /// 不同文件页的页缓存键抹掉, 因此相邻文件映射也不合并.
    pub fn insert_vma(&self, vma: Vma) -> Result<(), &'static str> {
        // 常见合并只涉及左右两个邻居; 预分配在锁外, 避免常见路径在 VMA 锁内分配.
        let mut retired: Vec<Vma> = Vec::with_capacity(2);
        let mut merged = vma;
        let mut vmas = self.vmas.lock();

        let incompatible = vmas.iter().find_map(|existing| {
            if merged.start < existing.end && merged.end > existing.start {
                if existing.kind != merged.kind
                    || existing.flags != merged.flags
                    || existing.shared != merged.shared
                    || !same_anon_backing(existing, &merged)
                {
                    return Some("VMA overlap with incompatible mapping");
                }
                // 文件映射的页缓存身份不是 flags 能表达的: 即使类型/权限相同,
                // 不同 inode/offset 的两段也不能合并成一个 VMA.
                if merged.kind == VmaType::FileBacked || existing.kind == VmaType::FileBacked {
                    return Some("VMA overlap with incompatible file backing");
                }
            }
            None
        });
        if let Some(reason) = incompatible {
            // `merged` 在锁外声明: 先释放 VMA 锁, 返回时再析构它; 避免
            // 带 `Arc<AnonShared>` 的新 VMA 在 VMA 锁内触发 pages→PMM.
            drop(vmas);
            return Err(reason);
        }

        let mut i = 0;
        while i < vmas.len() {
            let existing = &vmas[i];
            // 文件映射永不合并: 合并后 offset/inode 只能保留一个, 缺页会读错文件页.
            // 匿名映射仍按 kind/flags/file_pwm 合并 (file_pwm 对匿名无意义).
            if merged.kind == VmaType::FileBacked
                || existing.kind != merged.kind
                || existing.flags != merged.flags
                || existing.shared != merged.shared
                || !same_anon_backing(existing, &merged)
                || existing.anon_shared.is_some()
                || existing.file_pwm != merged.file_pwm
            {
                i += 1;
                continue;
            }
            let adjacent_or_overlap = merged.start <= existing.end && merged.end >= existing.start;
            if adjacent_or_overlap {
                let new_start = merged.start.min(existing.start);
                let new_end = merged.end.max(existing.end);
                merged.start = new_start;
                merged.end = new_end;
                retired.push(vmas.remove(i));
                continue;
            }
            i += 1;
        }

        let pos = vmas
            .iter()
            .position(|v| v.start > merged.start)
            .unwrap_or(vmas.len());
        vmas.insert(pos, merged);
        drop(vmas);
        drop(retired);

        Ok(())
    }

    /// 删除 [start, end) 范围内的 VMA 映射, 并拆除对应页表项
    ///
    /// `cr3` 为**目标用户页表根** (进程 `Process::cr3`). 拆除必须作用在与
    /// 建立侧相同的表上: 用户数据页由缺页路径建在进程用户页表上, 而
    /// `vmm.unmap_page` 等全局单表变体固定操作内核表
    /// (`KERNEL_PML4`), 两者低半区不同源 ⇒ 必须走显式变体.
    /// `cr3 == 0` 时显式变体内部直接返回 (fail-closed, 不触碰任何表).
    pub fn remove_range(&self, start: usize, end: usize, cr3: u64) {
        loop {
            // `retired` 在 `vmas` 之前声明: 即使 `unmap_vma_pages` 走 panic
            // 路径, 也是 VMA 锁先释放、退休 VMA 后析构.
            let mut retired: Option<Vma> = None;
            let mut vmas = self.vmas.lock();

            let mut i = 0;
            while i < vmas.len() {
                let vma_start = vmas[i].start;
                let vma_end = vmas[i].end;
                let vma_flags = vmas[i].flags;
                let vma_type = vmas[i].kind;

                if vma_end <= start {
                    i += 1;
                    continue;
                }

                if vma_start >= end {
                    break;
                }

                if start <= vma_start && end >= vma_end {
                    let removed = vmas.remove(i);
                    retired = Some(removed);
                    if let Some(vma) = retired.as_ref() {
                        Self::unmap_vma_pages(vma, cr3);
                    }
                    break;
                } else if start <= vma_start {
                    let mut truncated = vmas.remove(i);
                    let delta = end - vma_start;
                    truncated.start = end;
                    if truncated.inode_id.is_some() || truncated.anon_shared.is_some() {
                        // 文件映射舍弃头部片段后, 剩余片段的文件偏移必须前移.
                        truncated.offset += delta as u64;
                    }
                    vmas.insert(i, truncated);
                    Self::unmap_vma_pages(&Vma::new(start, end, vma_flags, vma_type), cr3);
                    i += 1;
                } else if end >= vma_end {
                    let mut truncated = vmas.remove(i);
                    truncated.end = start;
                    vmas.insert(i, truncated);
                    Self::unmap_vma_pages(&Vma::new(start, vma_end, vma_flags, vma_type), cr3);
                    i += 1;
                } else {
                    let original = vmas.remove(i);
                    let mut left = original.clone();
                    let mut right = original;
                    left.end = start;
                    right.start = end;
                    if right.inode_id.is_some() || right.anon_shared.is_some() {
                        // 尾部片段起点后移, 文件偏移同步后移, 保留 inode/pwm/mount.
                        right.offset += (end - vma_start) as u64;
                    }
                    vmas.insert(i, right);
                    vmas.insert(i, left);
                    Self::unmap_vma_pages(&Vma::new(start, end, vma_flags, vma_type), cr3);
                    i += 2;
                }
            }

            drop(vmas);
            if let Some(removed) = retired {
                drop(removed);
            } else {
                break;
            }
        }
    }

    fn unmap_vma_pages(vma: &Vma, cr3: u64) {
        // cr3 == 0 表示没有可操作的用户页表根 (无当前进程/地址空间未建立).
        // 只拆 VMA 描述符, fail-closed 不触碰任何页表, 也不初始化 VMM.
        if cr3 == 0 || vma.end <= vma.start {
            return;
        }

        // 锁序: 调用者持有 VMA_LOCK, 此处获取 VMM_LOCK
        // 这是唯一合法的嵌套方向 (VMA → VMM).
        // 禁止在持有 VMM_LOCK 时获取 VMA_LOCK 以避免 ABBA 死锁.
        //
        // 范围拆除: 整个 VMA 区间只取一次 VMM_LOCK、按页表分片失效并只发布
        // 一轮远程 shootdown; 禁止改回逐页调用单页接口 (会把锁/TLBI/IPI 放大 N 倍).
        let start = VirtAddr(vma.start as u64);
        let end = VirtAddr(vma.end as u64);
        #[cfg(target_arch = "x86_64")]
        super::vmm::get_vmm().unmap_range_in_table(cr3, start, end);
        #[cfg(target_arch = "aarch64")]
        super::vmm::Aarch64Vmm::unmap_range_in_table(cr3, start, end);
    }

    /// 查找空闲地址范围 (用于 mmap 的 hint-less 分配)
    ///
    /// 搜索起点取 `mmap_base` 与 [`crate::privileged::mm::user_va_lower_bound`]
    /// 的较大者: 用户 ELF 装载基址 (`USER_CODE_BASE`) 之下不放用户映射
    /// (统一布局下界; D-1 起恒等窗收敛为内核映像窗并配护栏, 下界不再随内核体积漂移).
    pub fn find_free_range(&self, size: usize) -> Option<usize> {
        let lower =
            crate::privileged::glue::usize_from_u64(crate::privileged::mm::user_va_lower_bound());
        self.find_free_range_from(self.mmap_base.max(lower), size)
    }

    /// 从显式起点搜索空闲 VMA 区间 (供单测复用, 不触碰 boot 初始化的下界).
    fn find_free_range_from(&self, mut cursor: usize, size: usize) -> Option<usize> {
        let vmas = self.vmas.lock();

        for vma in vmas.iter() {
            // VMA 列表按 start 升序; 已完全落在 cursor 之下的 VMA 不能把
            // cursor 回退到它的 end, 否则 hint-less mmap 会从低位重新分配,
            // 抢占 brk 堆区 (glibc loader 在 main_end 处映射 libc 即由此触发).
            if vma.end <= cursor {
                continue;
            }
            if cursor + size <= vma.start {
                return Some(cursor);
            }
            cursor = vma.end;
        }

        // TASK_SIZE: 64 位用户地址空间上限 (集中于 constants::limits::USER_ADDR_MAX, B05-45)
        // SIMPLIFIED: usize 转换在 64 位系统下无损; 32 位系统需额外 assert (无 32 位目标, 当前可省略)
        let task_size: usize = crate::privileged::glue::usize_from_u64(
            crate::privileged::constants::limits::USER_ADDR_MAX,
        );

        if cursor + size <= task_size {
            Some(cursor)
        } else {
            None
        }
    }

    /// 修改 [start, end) 范围的保护属性 (mprotect 实现)
    ///
    /// 1. 查找与 [start, end) 重叠的所有 VMA
    /// 2. 必要时拆分 VMA (前后部分保持原权限)
    /// 3. 修改目标部分的 VMA flags 和页表权限
    /// 4. flush TLB
    ///
    /// `cr3` 为**目标用户页表根** (进程 `Process::cr3`): 权限改写必须作用在
    /// 用户页表上, 否则用户页权限根本未被修改 (内核表低半区与用户表不同源).
    ///
    /// # Errors
    /// 当 `len` 为 0 时返回 `EINVAL`; 当 `start + len` 溢出, 或范围内没有任何已映射的 VMA 时返回 `ENOMEM`.
    pub fn mprotect(
        &self,
        start: usize,
        len: usize,
        new_flags: PageFlags,
        cr3: u64,
    ) -> Result<(), crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;

        if len == 0 {
            return Err(Errno::Einval);
        }

        let end = start.checked_add(len).ok_or(Errno::Enomem)?;
        let end = (end + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1); // 页对齐上界

        let mut vmas = self.vmas.lock();

        // 收集需要修改的 VMA 索引
        let mut to_modify: alloc::vec::Vec<(usize, usize, usize, PageFlags, VmaType)> =
            alloc::vec::Vec::new();

        for vma in vmas.iter() {
            if vma.end <= start {
                continue;
            }
            if vma.start >= end {
                break;
            }
            // 有重叠
            let overlap_start = vma.start.max(start);
            let overlap_end = vma.end.min(end);
            to_modify.push((overlap_start, overlap_end, vma.start, vma.flags, vma.kind));
        }

        if to_modify.is_empty() {
            return Err(Errno::Enomem); // 没有映射的区域
        }

        // 收集要保留的前后片段
        let mut fragments: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();

        for vma in vmas.iter() {
            if vma.end <= start || vma.start >= end {
                // 无重叠, 保留
                fragments.push(vma.clone());
                continue;
            }

            // 前段: [vma.start, start)
            if vma.start < start {
                fragments.push(vma.fragment(vma.start, start, vma.flags, vma.offset));
            }

            // 中段: [overlap, overlap_end) — 新权限
            let overlap_start = vma.start.max(start);
            let overlap_end = vma.end.min(end);
            // 文件映射按 VMA 起点换算文件偏移; 中段/后段起点前移后必须同步
            // 前移 offset, 否则重新缺页会读回文件开头而不是对应片段.
            let mid_offset = if vma.inode_id.is_some() || vma.anon_shared.is_some() {
                vma.offset + (overlap_start - vma.start) as u64
            } else {
                vma.offset
            };
            fragments.push(vma.fragment(overlap_start, overlap_end, new_flags, mid_offset));

            // 后段: [end, vma.end)
            if vma.end > end {
                let back_offset = if vma.inode_id.is_some() || vma.anon_shared.is_some() {
                    vma.offset + (end - vma.start) as u64
                } else {
                    vma.offset
                };
                fragments.push(vma.fragment(end, vma.end, vma.flags, back_offset));
            }
        }

        // 替换 VMA 列表
        *vmas = fragments;

        // 修改页表权限: 整段 mprotect 只走一次范围接口 (单次锁/单轮远程失效),
        // 禁止改回逐页调用单页接口.
        let page_start = start & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);
        if cr3 != 0 && page_start < end {
            crate::privileged::mm::Vmm::protect_range_in_table(
                cr3,
                VirtAddr(page_start as u64),
                VirtAddr(end as u64),
                new_flags,
            );
        }

        Ok(())
    }

    /// POSIX `mremap(old_addr, old_size, new_size, flags)` — VMA 描述符搬迁
    ///
    /// ## 语义
    ///
    /// - `new_size == 0`: 退化为 `munmap`, 返 0
    /// - `new_size <= old_size`: 截断尾部 VMA, 返 `old_addr`
    /// - `new_size > old_size`:
    ///   - `flags & MREMAP_MAYMOVE == 0`: 尝试原地扩展, 失败返 `EFAULT`
    ///   - `flags & MREMAP_MAYMOVE != 0`: 在空闲区分配新 VMA, 删除旧 VMA, 返新地址
    ///
    /// ## 物理页处理 (v1)
    ///
    /// v1 阶段只搬迁 VMA 描述符; 旧 vaddr 范围内的已触达物理页在新区域
    /// 触达时通过 page fault on-demand 重新 alloc (清零).
    /// v2 计划: 引入 page migration, 逐页 copy 旧→新.
    ///
    /// `cr3` 为**目标用户页表根** (进程 `Process::cr3`), 用于拆除被裁掉
    /// 区间的页表项.
    ///
    /// ## 错误
    ///
    /// - `EFAULT`: 旧地址未映射 / 范围不匹配 / 原地扩展失败
    /// - `EINVAL`: 大小参数为 0 或 `flags` 含未实现位
    /// - `ENOMEM`: 无法分配新范围
    ///
    /// # Errors
    /// 当 `old_size` 为 0 或 `flags` 含未实现位 (如 `MREMAP_FIXED`) 时返回 `EINVAL`;
    /// 当旧地址未映射、范围不匹配或原地扩展失败时返回 `EFAULT`;
    /// 当无法找到足够的空闲区 (`find_free_range` 失败) 或插入新 VMA 失败时返回 `ENOMEM`.
    pub fn mremap(
        &self,
        old_addr: usize,
        old_size: usize,
        new_size: usize,
        flags: i32,
        cr3: u64,
    ) -> Result<usize, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;

        // Linux mremap flags (仅 MAYMOVE = 1; MREMAP_FIXED = 2 由 glibc 模拟, 不支持)
        const MREMAP_MAYMOVE: i32 = 1;

        if old_size == 0 {
            return Err(Errno::Einval);
        }
        if flags & !MREMAP_MAYMOVE != 0 {
            // 含 MREMAP_FIXED 等未实现位
            return Err(Errno::Einval);
        }

        let old_size_aligned = (old_size + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

        // 验证旧 vma 存在且精确覆盖 [old_addr, old_addr+old_size_aligned)
        let old_vma = self.find_vma(old_addr).ok_or(Errno::Efault)?;
        if old_vma.start != old_addr || old_vma.end != old_addr + old_size_aligned {
            return Err(Errno::Efault);
        }

        // new_size == 0 退化为 munmap
        if new_size == 0 {
            self.remove_range(old_addr, old_addr + old_size_aligned, cr3);
            return Ok(0);
        }

        let new_size_aligned = (new_size + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

        // P-09.1: 扩容按净增量检查 `RLIMIT_AS`；缩小/等长不增加地址空间.
        let growth = new_size_aligned.saturating_sub(old_size_aligned);
        if growth != 0 {
            let additional = u64::try_from(growth).unwrap_or(u64::MAX);
            if crate::privileged::proc::rlimit::check_as_exceeded(
                self.total_vma_bytes(),
                additional,
            ) {
                return Err(Errno::Enomem);
            }
        }

        // 缩小: 截断尾部
        if new_size_aligned <= old_size_aligned {
            self.remove_range(
                old_addr + new_size_aligned,
                old_addr + old_size_aligned,
                cr3,
            );
            return Ok(old_addr);
        }

        // 扩大: 必须 MAYMOVE
        if new_size_aligned > old_size_aligned && old_vma.anon_shared.is_some() {
            // 共享对象按创建时的页数固定；扩容需对象 grow + 旧页迁移，0.1 不实装.
            return Err(Errno::Enotsup);
        }
        if flags & MREMAP_MAYMOVE == 0 {
            // 原地扩展: 检查 old_addr+old_size 邻接空区
            let mut vmas = self.vmas.lock();
            // 找第一个 start >= old_addr+old_size 的 vma
            let boundary = old_addr + old_size_aligned;
            let mut next_start = usize::MAX;
            for v in vmas.iter() {
                if v.start >= boundary && v.start < next_start {
                    next_start = v.start;
                }
            }
            if next_start >= boundary + (new_size_aligned - old_size_aligned) {
                // 邻接空区足够大: 扩 VMA 尾
                for v in vmas.iter_mut() {
                    if v.start == old_addr {
                        v.end = boundary + (new_size_aligned - old_size_aligned);
                        return Ok(old_addr);
                    }
                }
            }
            return Err(Errno::Efault);
        }

        // MAYMOVE: 找新空区
        let new_start = self
            .find_free_range(new_size_aligned)
            .ok_or(Errno::Enomem)?;

        // 删除旧 vma
        self.remove_range(old_addr, old_addr + old_size_aligned, cr3);

        // 插入新 vma (继承旧 vma 的 flags / type / offset / inode_id / shared / file_pwm)
        let new_vma = Vma {
            start: new_start,
            end: new_start + new_size_aligned,
            flags: old_vma.flags,
            kind: old_vma.kind,
            offset: old_vma.offset,
            inode_id: old_vma.inode_id,
            shared: old_vma.shared,
            anon_shared: old_vma.anon_shared.clone(),
            file_pwm: old_vma.file_pwm,
            mount_idx: old_vma.mount_idx,
            vm_flags: old_vma.vm_flags,
            numa: old_vma.numa,
        };
        self.insert_vma(new_vma).map_err(|_| Errno::Enomem)?;
        Ok(new_start)
    }

    /// 设置 brk 终点.
    ///
    /// `brk/start_brk` 使用 `AtomicUsize` 实现无锁线程安全访问.
    ///
    /// `cr3` 为**目标用户页表根** (进程 `Process::cr3`), 仅在堆收缩
    /// (拆除堆页) 时被使用.
    ///
    /// # Errors
    /// 当扩展堆时插入的新 VMA 与已有 VMA 重叠且不兼容时, 返回 `Err`
    /// (错误信息来自 `insert_vma`).
    pub fn set_brk(&self, new_brk: usize, cr3: u64) -> Result<usize, &'static str> {
        let page_aligned = (new_brk + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

        let start_brk = self.start_brk.load(Ordering::Acquire);
        if new_brk < start_brk {
            return Err("brk below start_brk");
        }
        let current_brk = self.brk.load(Ordering::Acquire);

        // Linux 语义: `mm->brk` 保存请求的精确值, 只有 VMA 覆盖范围按页对齐.
        // glibc malloc 以 `sbrk` 返回的精确旧 break 推导堆布局; 若这里把
        // `mm->brk` 也页对齐后返回, glibc 的 top chunk 记账会错位, 表现为
        // 第二次 malloc/free 时 "malloc(): corrupted top size".
        let page_size = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let current_page_end = (current_brk + page_size - 1) & !(page_size - 1);
        if page_aligned > current_page_end {
            let additional = u64::try_from(page_aligned - current_page_end).unwrap_or(u64::MAX);
            if crate::privileged::proc::rlimit::check_as_exceeded(
                self.total_vma_bytes(),
                additional,
            ) {
                return Err("RLIMIT_AS exceeded");
            }
            let flags = PageFlags::PRESENT | PageFlags::WRITABLE | PageFlags::USER;
            let vma = Vma::new(current_page_end, page_aligned, flags, VmaType::Heap);
            self.insert_vma(vma)?;
        } else if page_aligned < current_page_end {
            // 先更新 brk，防止其他 CPU 在 remove_range 后读到旧值
            // 去访问已被 unmap 的堆区域
            self.brk.store(new_brk, Ordering::Release);
            self.remove_range(page_aligned, current_page_end, cr3);
            return Ok(new_brk);
        }

        self.brk.store(new_brk, Ordering::Release);
        Ok(new_brk)
    }

    // ============================================================================
    // madvise / mlock / mincore 接口 (P1 #15)
    // ============================================================================

    /// madvise: 对 [start, end) 范围设置 `VmFlags` hint
    ///
    /// 返回成功锁定的字节数 (用于 mlock/mlockall 累计)
    /// 与 errno (MADV_* 实现细节见 Linux man).
    ///
    /// # Errors
    /// 当 `len` 为 0 或 `advice` 为未实现的建议值时返回 `EINVAL`;
    /// 当 `start + len` 溢出时返回 `ENOMEM`;
    /// 当 PAGEOUT/DONTNEED 目标区域被 `mlock` 锁定而无法回收时返回 `EAGAIN`.
    pub fn madvise_range(
        &self,
        start: usize,
        len: usize,
        advice: u32,
    ) -> Result<usize, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;

        if len == 0 {
            return Err(Errno::Einval);
        }

        // advice → VmFlags bit
        // 已移除未实现项: KSM (7/8), THP (14/15), DONTFORK (10/11),
        // 预触达 (22/23), 软下线 (19), 冷标记 (20)
        let flag = match advice {
            4 => VmFlags::MADV_DONTNEED,
            5 => VmFlags::MADV_PAGEOUT,
            6 => VmFlags::MADV_FREE,
            1 => VmFlags::MADV_RANDOM,
            2 => VmFlags::MADV_SEQUENTIAL,
            3 => VmFlags::MADV_WILLNEED,
            _ => return Err(Errno::Einval),
        };

        let end_addr = start.checked_add(len).ok_or(Errno::Enomem)?;
        let end_addr = (end_addr + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

        let (locked, touched) = {
            let mut vmas = self.vmas.lock();
            apply_madvise_split(&mut vmas, start, end_addr, flag)
        };

        // PAGEOUT/DONTNEED 触发实际页面回收
        if flag == VmFlags::MADV_PAGEOUT || flag == VmFlags::MADV_DONTNEED {
            for (s, e) in touched {
                self.madvise_evict_range(s, e, flag == VmFlags::MADV_DONTNEED)?;
            }
        }

        Ok(locked)
    }

    /// madvise 触发的页面回收 (PAGEOUT 走 swap, DONTNEED 走 free)
    ///
    /// 仅回收 locked=false 的页 (受 VmFlags.MLOCKED 保护).
    fn madvise_evict_range(
        &self,
        start: usize,
        end: usize,
        _dontneed: bool,
    ) -> Result<(), crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;
        use crate::privileged::mm::swap;

        // 检查 VMA 是否锁定
        {
            let vmas = self.vmas.lock();
            for v in vmas.iter() {
                if v.start <= start && v.end >= end && v.is_mlocked() {
                    return Err(Errno::Eagain);
                }
            }
        }

        // 当前 LRU 没有 per-virt 跨 mm 区分, 简化:
        // 触发 kswapd 周期回收
        swap::kswapd_wakeup();

        Ok(())
    }

    /// mlock: 锁定 [start, len) 范围 VMA
    ///
    /// 返回实际锁定的字节数. 受 `RLIMIT_MEMLOCK` 约束.
    ///
    /// # Errors
    /// 当 `len` 为 0 时返回 `EINVAL`; 当 `start + len` 溢出、范围内没有任何重叠 VMA,
    /// 或累计锁定字节数超过 `RLIMIT_MEMLOCK` 上限时返回 `ENOMEM`.
    pub fn mlock_range(
        &self,
        start: usize,
        len: usize,
    ) -> Result<usize, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;
        use crate::privileged::rlimit_query;

        if len == 0 {
            return Err(Errno::Einval);
        }

        let end_addr = start.checked_add(len).ok_or(Errno::Enomem)?;
        let end_addr = (end_addr + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

        // 验证范围在 VMA 中
        let mut total = 0usize;
        {
            let vmas = self.vmas.lock();
            for v in vmas.iter() {
                if v.end <= start || v.start >= end_addr {
                    continue;
                }
                let ovl_start = v.start.max(start);
                let ovl_end = v.end.min(end_addr);
                total += ovl_end - ovl_start;
            }
        }

        if total == 0 {
            return Err(Errno::Enomem);
        }

        // RLIMIT_MEMLOCK 检查
        let current = self.locked_vm.load(Ordering::Acquire);
        if rlimit_query::check_memlock_exceeded(current as u64, total as u64) {
            return Err(Errno::Enomem);
        }

        // 标记 VMA MLOCKED + 累计 locked_vm
        let mut vmas = self.vmas.lock();
        for v in vmas.iter_mut() {
            if v.end <= start || v.start >= end_addr {
                continue;
            }
            v.vm_flags = v.vm_flags.insert(VmFlags::MLOCKED);
        }
        self.locked_vm.fetch_add(total, Ordering::AcqRel);

        // 对范围内已触达页设置 LRU locked
        drop(vmas);
        let page_size = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let mut addr = start;
        while addr < end_addr {
            crate::privileged::mm::set_page_locked(addr as u64, true);
            addr += page_size;
        }

        Ok(total)
    }

    /// munlock: 解锁 [start, len) 范围 VMA
    ///
    /// # Errors
    /// 当 `len` 为 0 时返回 `EINVAL`; 当 `start + len` 溢出时返回 `ENOMEM`.
    pub fn munlock_range(
        &self,
        start: usize,
        len: usize,
    ) -> Result<usize, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;

        if len == 0 {
            return Err(Errno::Einval);
        }

        let end_addr = start.checked_add(len).ok_or(Errno::Enomem)?;
        let end_addr = (end_addr + crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1)
            & !(crate::privileged::glue::usize_from_u64(PAGE_SIZE) - 1);

        let mut total = 0usize;
        let mut vmas = self.vmas.lock();
        for v in vmas.iter_mut() {
            if v.end <= start || v.start >= end_addr {
                continue;
            }
            v.vm_flags = v.vm_flags.remove(VmFlags::MLOCKED);
            let ovl_start = v.start.max(start);
            let ovl_end = v.end.min(end_addr);
            total += ovl_end - ovl_start;
        }
        let _ = self
            .locked_vm
            .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(total))
            });
        drop(vmas);

        let page_size = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let mut addr = start;
        while addr < end_addr {
            crate::privileged::mm::set_page_locked(addr as u64, false);
            addr += page_size;
        }

        Ok(total)
    }

    /// mlockall: 进程级 mlock
    ///
    /// `flags` 取值: `MCL_CURRENT=1`, `MCL_FUTURE=2`, `MCL_ONFAULT=4`.
    /// 返回成功设置的标志位.
    ///
    /// # Errors
    /// 当 `flags` 包含未实现的位 (除 `MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT` 之外的位) 时返回 `EINVAL`.
    pub fn mlock_all(&self, flags: u32) -> Result<u32, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;

        const MCL_CURRENT: u32 = 1;
        const MCL_FUTURE: u32 = 2;
        const MCL_ONFAULT: u32 = 4;

        if flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0 {
            return Err(Errno::Einval);
        }

        let mut applied = 0u32;
        let mut vmas = self.vmas.lock();

        if flags & MCL_CURRENT != 0 {
            // 锁定所有现有 VMA
            for v in vmas.iter_mut() {
                if v.kind == VmaType::Guard || v.kind == VmaType::Device {
                    continue;
                }
                v.vm_flags = v.vm_flags.insert(VmFlags::MLOCKED);
            }
            self.locked_vm.store(usize::MAX / 2, Ordering::Release); // 简化
            applied |= MCL_CURRENT;
        }

        if flags & MCL_FUTURE != 0 {
            // 后续 mmap 自动锁定: 在 MmStruct 中设置 LOCKED_FUTURE
            self.mlock_all_flags.fetch_or(MCL_FUTURE, Ordering::AcqRel);
            // 同步到所有现有 VMA 的 VmFlags (影响后续 #PF)
            for v in vmas.iter_mut() {
                v.vm_flags = v.vm_flags.insert(VmFlags::LOCKED_FUTURE);
            }
            applied |= MCL_FUTURE;
        }

        if flags & MCL_ONFAULT != 0 {
            self.mlock_all_flags.fetch_or(MCL_ONFAULT, Ordering::AcqRel);
            for v in vmas.iter_mut() {
                v.vm_flags = v.vm_flags.insert(VmFlags::LOCKED_ONFAULT);
            }
            applied |= MCL_ONFAULT;
        }

        Ok(applied)
    }

    /// munlockall: 解除所有 mlock
    pub fn munlock_all(&self) {
        let mut vmas = self.vmas.lock();
        for v in vmas.iter_mut() {
            v.vm_flags = v
                .vm_flags
                .remove(VmFlags::MLOCKED)
                .remove(VmFlags::LOCKED_FUTURE)
                .remove(VmFlags::LOCKED_ONFAULT);
        }
        self.locked_vm.store(0, Ordering::Release);
        self.mlock_all_flags.store(0, Ordering::Release);
    }

    /// mincore: 查询 [start, len) 范围每页是否驻留
    ///
    /// `out_vec`: 输出缓冲区, 每页 1 字节 (1=驻留, 0=未驻留)
    /// 返回 0 成功, 否则 errno.
    ///
    /// # Errors
    /// 当 `len` 为 0 时返回 `EINVAL`; 当 `out_vec` 容量不足以容纳全部页的驻留状态
    /// (`out_vec.len() < n_pages`) 时返回 `ENOMEM`.
    pub fn mincore_range(
        start: usize,
        len: usize,
        out_vec: &mut [u8],
    ) -> Result<usize, crate::privileged::syscall::Errno> {
        use crate::privileged::errno::Errno;
        use crate::privileged::mm::VirtAddr;
        use crate::privileged::mm::vmm;

        if len == 0 {
            return Err(Errno::Einval);
        }

        let page_size = crate::privileged::glue::usize_from_u64(PAGE_SIZE);
        let n_pages = len.div_ceil(page_size);
        if out_vec.len() < n_pages {
            return Err(Errno::Enomem);
        }

        let pml4 = vmm::get_current_pml4();
        let mut resident = 0usize;

        for (i, slot) in out_vec.iter_mut().enumerate().take(n_pages) {
            let addr = start + i * page_size;
            let pte = crate::privileged::mm::Vmm::get_pte_value(pml4, VirtAddr(addr as u64));
            let present = pte.is_some_and(|p| (p & 1) != 0);
            *slot = u8::from(present);
            if present {
                resident += 1;
            }
        }

        Ok(resident)
    }
}

// SAFETY: MmStruct 对 Vec<Vma> 使用 Mutex, brk/start_brk 使用 AtomicUsize.
// 所有可变字段都经过适当的同步原语.
// start_stack/mmap_base 在 init 后只读.
// SAFETY: MmStruct 含裸指针, 但跨线程共享访问是安全的, 因为所有变更都通过原子操作与锁在内部同步.
unsafe impl Send for MmStruct {}
// SAFETY: 同上, 原子操作与锁保证并发安全.
unsafe impl Sync for MmStruct {}

/// 设置当前任务的地址空间指针 (ELF 装载完成后由调用方写入; null 表示摘除).
///
/// 写入落在**当前任务**的 `Process::mm` 槽 (经 `PROCESS_TABLE` 的一次短临界区),
/// 不再有跨进程共用的全局槽: 进程切换后读到的天然是新任务的 mm, 无须在
/// `switch_to` / fork / exec 三处同步一个 per-CPU 镜像.
///
/// 无当前任务 (pid 0 idle, 或测试未安装任务) 时静默丢弃写入 —— 与"未挂载"同态.
/// 本函数只服务已处于任务上下文的装载路径, 调用方无须也不应据写入结果判成败.
pub fn set_current_mm(mm: *const MmStruct) {
    let pid = crate::privileged::proc::process_get_current_pid();
    if pid == 0 {
        return;
    }
    let ptr = mm.cast_mut();
    let _ = crate::privileged::proc::PROCESS_TABLE.with_process(pid, |p| {
        p.mm.store(ptr, Ordering::Release);
    });
}

/// 获取当前任务的地址空间引用 (当前任务未挂载 mm 时为 `None`).
///
/// 锁序: `PROCESS_TABLE` (层级 7) 在闭包内只做一次原子读, 返回前即释放; 调用方
/// 随后取 `MmStruct::vmas` (层级 3) 时二者不嵌套. 缺页入口只面向 EL0 故障,
/// 进入本函数时不持任何内核锁, 故不会与进程表锁重入自锁.
pub fn get_current_mm() -> Option<&'static MmStruct> {
    let pid = crate::privileged::proc::process_get_current_pid();
    if pid == 0 {
        return None;
    }
    let ptr = crate::privileged::proc::PROCESS_TABLE
        .with_process(pid, |p| p.mm.load(Ordering::Acquire))
        .unwrap_or_default();
    if ptr.is_null() {
        return None;
    }
    // SAFETY: ptr 由 `set_current_mm` 写入当前任务槽位, 非空即指向调用方持有的
    // 有效 `MmStruct`. M5 起 mm 按持有计数释放: 当前任务自身持有一份引用,
    // 归零前不会被回收, 故本引用在当前任务存活期内有效; 只在该任务上下文的
    // 调用作用域内使用.
    Some(unsafe { &*ptr })
}

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// FFI: 查询 `addr` 所在 VMA, 返回 `(start << 32) | flags` (未命中返回 0)
///
/// # Safety
/// `mm_ptr` 必须为有效 `MmStruct` 指针 (或 NULL), 且在调用期间不释放。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vma_find(mm_ptr: *const MmStruct, addr: u64) -> u64 {
    if mm_ptr.is_null() {
        return 0;
    }
    // SAFETY: `mm_ptr` 是 `vma_find` 的 FFI 入参, 上方已判 `is_null()`; 指向合法 `MmStruct` 是调用的前置契约, 此处只做只读 `find_vma` 查询.
    let mm = unsafe { &*mm_ptr };
    mm.find_vma(crate::privileged::glue::usize_from_u64(addr))
        .map_or(0, |vma| {
            let flags = vma.flags.bits();
            ((vma.start as u64) << 32) | flags
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mm::AnonShared;

    fn page_size() -> usize {
        crate::privileged::glue::usize_from_u64(PAGE_SIZE)
    }

    #[test]
    fn mm_starts_with_single_owner_reference() {
        let mm = MmStruct::new();
        assert_eq!(
            mm.ref_count.load(Ordering::SeqCst),
            1,
            "新建 mm 必须自带创建者的一份持有引用"
        );
    }

    #[test]
    fn mm_retain_and_release_round_trip_keeps_one_owner() {
        let raw = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(MmStruct::new()));
        // SAFETY: raw 由 Box::into_raw 建立, 本测试独占; 下方成对 retain/release
        // 后仍保留创建者的 1 份引用, 最后以 Box::from_raw 收回, 不触发释放路径.
        unsafe {
            assert_eq!((*raw).ref_count.load(Ordering::SeqCst), 1);
            // 模拟一方 CLONE_VM 共享继承: +1 → 2
            mm_retain(raw);
            assert_eq!((*raw).ref_count.load(Ordering::SeqCst), 2);
            // 模拟继承方退出: -1 → 1
            mm_release(raw);
            assert_eq!(
                (*raw).ref_count.load(Ordering::SeqCst),
                1,
                "非最后持有者 release 只能减计数, 不得回收本体"
            );
            // 收回创建者引用 (直接归还 Box, 不再走 release)
            drop(alloc::boxed::Box::from_raw(raw));
        }
    }

    #[test]
    fn mm_retain_and_release_ignore_null() {
        // SAFETY: null 是 mm_retain / mm_release 的合法输入 (未挂载同态).
        unsafe {
            mm_retain(core::ptr::null_mut());
            mm_release(core::ptr::null_mut());
        }
    }

    #[test]
    fn find_free_range_does_not_regress_below_mmap_base() {
        let mut mm = MmStruct::new();
        mm.mmap_base = 0x7fff_0000_0000;
        // 低位 VMA 模拟已装载的 PIE/库; 旧实现会把 cursor 回退到它的 end,
        // 让 hint-less mmap 落回 main_end 并抢占 brk 堆区.
        let low_start = 0x5555_0000_0000usize;
        let low_end = low_start + page_size();
        mm.insert_vma(Vma::new(
            low_start,
            low_end,
            PageFlags::PRESENT | PageFlags::USER | PageFlags::NX,
            VmaType::Anonymous,
        ))
        .unwrap();

        let got = mm.find_free_range_from(mm.mmap_base, page_size()).unwrap();
        assert!(
            got >= mm.mmap_base,
            "hint-less mmap 必须从 mmap_base 之上分配, 实际 {got:#x}"
        );
    }

    #[test]
    fn adjacent_anon_shared_and_private_vmas_do_not_merge() {
        let mm = MmStruct::new();
        let page = page_size();
        let base = 0x40_0000usize;
        let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
        let shared = Vma::anon_shared(
            base,
            base + page,
            flags,
            alloc::sync::Arc::new(AnonShared::new(page)),
        );
        mm.insert_vma(shared).expect("shared VMA insert");

        // 同 flags 的相邻私有匿名 VMA 不得吞掉共享对象; 合并会让后一段缺页
        // 走 COW, 父子写读立刻失去共享语义.
        let private = Vma::new(base + page, base + (2 * page), flags, VmaType::Anonymous);
        mm.insert_vma(private).expect("private VMA insert");

        let vmas = mm.vmas.lock();
        assert_eq!(vmas.len(), 2, "shared/private 相邻不得合并");
        assert!(vmas[0].anon_shared.is_some(), "共享段必须保留对象");
        assert!(vmas[1].anon_shared.is_none(), "私有段不得继承共享对象");
    }

    #[test]
    fn adjacent_distinct_anon_shared_objects_do_not_merge() {
        let mm = MmStruct::new();
        let page = page_size();
        let base = 0x80_0000usize;
        let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
        for start in [base, base + page] {
            mm.insert_vma(Vma::anon_shared(
                start,
                start + page,
                flags,
                alloc::sync::Arc::new(AnonShared::new(page)),
            ))
            .expect("shared VMA insert");
        }
        let vmas = mm.vmas.lock();
        assert_eq!(vmas.len(), 2, "不同共享对象相邻不得合并");
    }

    /// P-09.1: `RLIMIT_AS` 用量按 VMA 总量计，`MAP_FIXED` 增量要扣重叠区.
    #[test]
    fn total_vma_bytes_and_overlap_count_vma_ranges() {
        let mm = MmStruct::new();
        let page = page_size();
        let first_start = 0x40_0000usize;
        let second_start = first_start + (2 * page);
        mm.insert_vma(Vma::new(
            first_start,
            first_start + (2 * page),
            PageFlags::PRESENT | PageFlags::USER,
            VmaType::Anonymous,
        ))
        .unwrap();
        mm.insert_vma(Vma::new(
            second_start,
            second_start + (2 * page),
            PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE,
            VmaType::Heap,
        ))
        .unwrap();

        assert_eq!(
            mm.total_vma_bytes(),
            u64::try_from(4 * page).unwrap(),
            "两个 VMA 共 4 页，总量必须按 VMA 长度计"
        );
        assert_eq!(
            mm.range_overlap_bytes(first_start + page, second_start + page),
            u64::try_from(2 * page).unwrap(),
            "跨两个 VMA 的查询只计实际重叠部分"
        );
        assert_eq!(
            mm.range_overlap_bytes(0, 1),
            0,
            "未覆盖区间重叠字节必须为 0"
        );
    }

    #[test]
    fn set_brk_keeps_exact_break_value() {
        let mm = MmStruct::new();
        let base = 0x40_0000usize;
        mm.start_brk.store(base, Ordering::SeqCst);
        mm.brk.store(base, Ordering::SeqCst);

        let requested = base + 0x123;
        assert_eq!(mm.set_brk(requested, 0).unwrap(), requested);
        assert_eq!(mm.brk.load(Ordering::SeqCst), requested);
    }

    #[test]
    fn mm_cid_allocation_is_unique_bounded_and_recycled() {
        let mm = MmStruct::new();
        let first = mm.alloc_mm_cid().expect("首个 mm_cid");
        let second = mm.alloc_mm_cid().expect("第二个 mm_cid");
        assert_ne!(first, second);
        assert!((1..=256).contains(&first));
        assert!((1..=256).contains(&second));

        let mut allocated = alloc::vec![first, second];
        for _ in 2..MM_CID_SLOTS {
            allocated.push(mm.alloc_mm_cid().expect("槽位未耗尽"));
        }
        assert_eq!(mm.alloc_mm_cid(), None, "槽位耗尽后必须失败关闭");
        mm.release_mm_cid(first);
        assert_eq!(mm.alloc_mm_cid(), Some(first), "归还后的编号应可复用");
        for cid in allocated.into_iter().skip(1) {
            mm.release_mm_cid(cid);
        }
        mm.release_mm_cid(0);
        mm.release_mm_cid(9999);
    }

    #[test]
    fn dup_for_fork_copies_metadata_and_vma_list_independently() {
        let page = page_size();
        let base = 0x90_0000usize;
        let mut mm = MmStruct::new();
        mm.start_brk.store(base, Ordering::SeqCst);
        mm.brk.store(base + 0x4000, Ordering::SeqCst);
        mm.start_stack = base + page * 16;
        mm.mmap_base = base + page * 32;
        mm.locked_vm.store(page, Ordering::SeqCst);
        mm.mlock_all_flags.store(1, Ordering::SeqCst);
        let flags = PageFlags::PRESENT | PageFlags::USER | PageFlags::WRITABLE;
        let shared = alloc::sync::Arc::new(AnonShared::new(page));
        mm.insert_vma(Vma::anon_shared(
            base,
            base + page,
            flags,
            alloc::sync::Arc::clone(&shared),
        ))
        .expect("shared VMA insert");
        mm.insert_vma(Vma::new(
            base + page,
            base + (2 * page),
            flags,
            VmaType::Anonymous,
        ))
        .expect("private VMA insert");
        let parent_cid = mm.alloc_mm_cid().expect("parent mm_cid");

        let child = mm.dup_for_fork();
        assert_eq!(child.ref_count.load(Ordering::SeqCst), 1);
        assert_eq!(child.start_brk.load(Ordering::SeqCst), base);
        assert_eq!(child.brk.load(Ordering::SeqCst), base + 0x4000);
        assert_eq!(child.start_stack, base + page * 16);
        assert_eq!(child.mmap_base, base + page * 32);
        assert_eq!(child.locked_vm.load(Ordering::SeqCst), page);
        assert_eq!(child.mlock_all_flags.load(Ordering::SeqCst), 1);
        {
            let child_vmas = child.vmas.lock();
            assert_eq!(child_vmas.len(), 2, "dup_for_fork 必须复制全部 VMA");
            assert_eq!(child_vmas[0].start, base);
            let child_shared = child_vmas[0]
                .anon_shared
                .as_ref()
                .expect("共享 VMA 必须保留 AnonShared");
            assert!(
                alloc::sync::Arc::ptr_eq(child_shared, &shared),
                "AnonShared 只增加 Arc 引用, 不得复制对象"
            );
        }
        let child_cid = child.alloc_mm_cid().expect("child mm_cid");
        assert_eq!(
            child_cid, parent_cid,
            "子 mm 的 per-mm 位图独立, 从空位图重新分配首号"
        );
        assert_eq!(child.alloc_mm_cid(), Some(parent_cid + 1));
        child.release_mm_cid(child_cid);

        // 子侧删除共享 VMA 不得影响父侧描述符.
        child.remove_range(base, base + page, 0);
        assert!(child.find_vma(base).is_none(), "子侧 VMA 应已删除");
        assert_eq!(mm.find_vma(base).map(|v| v.end), Some(base + page));
        assert_eq!(mm.vmas.lock().len(), 2, "父侧 VMA 列表不得被改动");
    }
}
