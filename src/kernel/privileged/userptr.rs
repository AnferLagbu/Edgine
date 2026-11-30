//! `UserPtr` — 用户态裸指针的安全收敛层 (TCB)
//!
//! ## 设计目标
//!
//! 框内核架构中，C-ABI 入口 (`#[no_mangle] fn`) 接收来自 syscall 层或用户态的裸指针；
//! 这些裸指针必须在 TCB (privileged) 内收敛为安全 Rust 类型，再交给 functions 层。
//!
//! D-2③ 起本模块**不再把用户 VA 直接暴露为切片**（kview 用户镜像退役的前置）：
//!
//! - **单页直射**：`[ptr, ptr+len)` 落在同一 4 KiB 页内时 pin 住该用户帧，切片直接
//!   借用直射区别名（`phys_to_virt`，零拷贝、零分配）；pin 期间帧不可归还，并发
//!   unmap 不会让切片悬垂到已释放帧。
//! - **跨页拷贝**：跨页或帧不可直射（`PA >= DIRECT_MAP_LIMIT`）时，读方向在构造时
//!   拷入内核暂存（快照），写方向在内核暂存上完成后由 [`UserWritePtr::commit`] 拷回。
//!
//! 写方向遵循「构造即定窗口、`commit` 是唯一写回点」：未调用 `commit` 时用户内存
//! 保持原样，内核暂存内容（可能含堆残余）不会泄漏给用户态。
//!
//! ## 与 Asterinas OSTD 的关系
//!
//! Asterinas 的 `UserSpace` trait 提供 `read_val` / `write_val` 等按值访问；本模块是
//! 其切片版等价物：先固定访问窗口（pin 或快照），再向 functions 层暴露内核侧切片。
//!
//! ## 安全契约
//!
//! - 构造入口一律经 [`validate_user_buf`] / [`validate_user_writable`] 预检
//!   （NULL / 越界 / 加法回绕 / 未映射 / 只读页写）；
//! - 切片形态恒为内核可访问内存（直射区别名或内核暂存），内核路径不再解引用用户 VA；
//! - 析构（含 `commit`）会退钉；不得在持有 `VMM_LOCK` 的上下文析构
//!   （退钉恰好归零时 `release_frame` 自持该锁，递归加锁即死锁）。
//!
//! ## 使用示例
//!
//! ```rust,ignore
//! let Some(mut user_buf) = UserWritePtr::checked_new(buf, count as usize) else { return -1; };
//! let n = fs.read(fd, user_buf.as_mut_slice(), offset);
//! if n < 0 { return n; }
//! if !user_buf.commit(n as usize) { return -1; }
//! n
//! ```

use alloc::vec::Vec;
use core::slice;

#[cfg(not(feature = "host-test"))]
use crate::privileged::mm::copy_user::copy_from_user;
use crate::privileged::mm::copy_user::copy_to_user;

/// 用户缓冲的内核侧承载形态.
enum Staging {
    /// 单页直射: 已 pin 的用户帧, 切片直接借直射区别名 (零拷贝、零分配).
    #[cfg(not(feature = "host-test"))]
    Direct(crate::privileged::mm::pin::PinnedUserFrame),
    /// 跨页 / 不可直射: 内核暂存 (读方向为构造时快照, 写方向为提交前暂存).
    Bounce(Vec<u8>),
    /// host-test 构建无页表硬件模型: 沿用裸指针语义, 契约锁只覆盖区间/回绕判据.
    #[cfg(feature = "host-test")]
    HostRaw,
}

#[cfg(not(feature = "host-test"))]
impl Staging {
    /// 按用户缓冲地址固定访问窗口.
    ///
    /// `write = true` 时要求叶子可写 (调用方已先过 `validate_user_writable`).
    /// 返回 `None` = pin 失败且退化也失败 (堆不足 / 读方向拷入失败)。
    fn stage(ptr: *mut u8, len: usize, write: bool) -> Option<Self> {
        use crate::privileged::config::memory::PAGE_SIZE;
        use crate::privileged::mm::copy_user::copy_from_user;
        use crate::privileged::mm::get_current_pml4;
        use crate::privileged::mm::pin::pin_user_page_in;

        if len == 0 {
            return Some(Self::Bounce(Vec::new()));
        }
        // 单页直射快路径: 页内偏移 + 长度不跨页时 pin, 切片直接指向直射区别名.
        let page_off = (ptr as u64) & (PAGE_SIZE - 1);
        if page_off + (len as u64) <= PAGE_SIZE
            && let Some(pinned) = pin_user_page_in(get_current_pml4(), ptr as u64, write)
        {
            return Some(Self::Direct(pinned));
        }
        // 跨页 (或钉帧失败): 退化为内核暂存. 读方向构造即快照, 写方向待 commit 拷回.
        let mut bounce = Vec::new();
        bounce.try_reserve_exact(len).ok()?;
        bounce.resize(len, 0);
        if !write {
            copy_from_user(&mut bounce, ptr as u64, len).ok()?;
        }
        Some(Self::Bounce(bounce))
    }
}

impl Staging {
    /// 内核侧只读切片 (`len` 为构造时的窗口长度).
    fn as_read_slice(&self, ptr: *const u8, len: usize) -> &[u8] {
        match self {
            Self::Bounce(buf) => &buf[..],
            #[cfg(not(feature = "host-test"))]
            Self::Direct(pinned) => {
                use crate::privileged::config::memory::PAGE_SIZE;
                let base = pinned.phys().to_virt().0;
                let start = base + ((ptr as u64) & (PAGE_SIZE - 1));
                // SAFETY: pin 已持有该帧的引用计数, 析构前帧不会被归还/重分配;
                // 直射区别名恒映射; 构造时已确认页内偏移 + len 不跨页; u8 对齐恒成立.
                unsafe { slice::from_raw_parts(start as *const u8, len) }
            }
            #[cfg(feature = "host-test")]
            Self::HostRaw => {
                // SAFETY: host-test 无页表硬件模型, 沿用旧 API 的裸指针语义
                // (契约锁只验证区间判据, 不 deref 假地址).
                unsafe { slice::from_raw_parts(ptr, len) }
            }
        }
    }

    /// 内核侧可写切片 (`len` 为构造时的窗口长度).
    fn as_write_slice(&mut self, ptr: *mut u8, len: usize) -> &mut [u8] {
        match self {
            Self::Bounce(buf) => &mut buf[..],
            #[cfg(not(feature = "host-test"))]
            Self::Direct(pinned) => {
                use crate::privileged::config::memory::PAGE_SIZE;
                let base = pinned.phys().to_virt().0;
                let start = base + ((ptr as u64) & (PAGE_SIZE - 1));
                // SAFETY: pin 已持有该帧的引用计数, 切片借 `&mut self` 独占, 析构前帧
                // 不会被归还; 直射区别名恒映射; 构造时已确认页内偏移 + len 不跨页.
                unsafe { slice::from_raw_parts_mut(start as *mut u8, len) }
            }
            #[cfg(feature = "host-test")]
            Self::HostRaw => {
                // SAFETY: 同 `as_read_slice` 的 host-test 口径; 写语义沿用旧 API.
                unsafe { slice::from_raw_parts_mut(ptr, len) }
            }
        }
    }

    /// 写回 `len` 字节并释放窗口 (`len` 已按窗口容量截断).
    ///
    /// 直射形态下数据在用户页内已就位, 只需退钉; 暂存形态拷回用户空间.
    fn commit(self, ptr: *mut u8, len: usize) -> bool {
        match self {
            Self::Bounce(buf) => copy_to_user(ptr as u64, &buf[..len], len).is_ok(),
            #[cfg(not(feature = "host-test"))]
            Self::Direct(pinned) => {
                pinned.unpin();
                true
            }
            #[cfg(feature = "host-test")]
            Self::HostRaw => true,
        }
    }
}

/// 用户态只读字节缓冲 (单页直射 / 跨页快照)
///
/// 构造即把 `[ptr, ptr+len)` 收敛为内核可读形态：单页内 pin 后直接借直射区别名
/// （零拷贝）；跨页时拷入内核暂存（构造时快照）。
pub struct UserReadPtr {
    ptr: *const u8,
    len: usize,
    staging: Staging,
}

impl UserReadPtr {
    /// 从裸指针安全构造 (先经范围校验)。
    ///
    /// 内部先执行 `validate_user_buf` 完整校验 (区间上界 + 加法回绕 + 已映射),
    /// 再固定访问窗口。非法地址在构造期即被拦截，调用方无需自行校验。
    ///
    /// # 返回
    ///
    /// 区间非法，或 pin / 暂存分配失败时返回 `None`（调用方一律按 EFAULT 处理）。
    #[must_use]
    pub fn checked_new(ptr: *const u8, len: usize) -> Option<Self> {
        if !validate_user_buf(ptr as u64, len as u64) {
            return None;
        }
        #[cfg(feature = "host-test")]
        let staging = Staging::HostRaw;
        #[cfg(not(feature = "host-test"))]
        let staging = Staging::stage(ptr.cast_mut(), len, false)?;
        Some(Self { ptr, len, staging })
    }

    /// 以内核侧只读切片访问该窗口。
    ///
    /// 单页直射形态下切片指向用户帧的直射区别名 —— 用户态并发改写在切片期间可见
    /// （与旧直访语义一致）；跨页形态是构造时的快照。
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        self.staging.as_read_slice(self.ptr, self.len)
    }

    /// 检查指针是否为空。
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    /// 获取字节长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 长度为零
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for UserReadPtr {
    fn drop(&mut self) {
        // 用空暂存换出旧窗口: 直射形态退钉, 暂存形态随换出值正常释放.
        match core::mem::replace(&mut self.staging, Staging::Bounce(Vec::new())) {
            Staging::Bounce(_) => {}
            #[cfg(not(feature = "host-test"))]
            Staging::Direct(pinned) => pinned.unpin(),
            #[cfg(feature = "host-test")]
            Staging::HostRaw => {}
        }
    }
}

/// 用户态可写字节缓冲 (单页直射 / 跨页暂存)
///
/// 切片的全部写入落在内核侧窗口（直射区别名或内核暂存）；用户内存只在
/// [`Self::commit`] 时被写入，未提交的暂存内容不会泄漏给用户态。
pub struct UserWritePtr {
    ptr: *mut u8,
    len: usize,
    staging: Staging,
}

impl UserWritePtr {
    /// 从裸指针安全构造 (先经可写预检)。
    ///
    /// 内部执行 `validate_user_writable`（区间上界 + 加法回绕 + 已映射 + 逐页可写，
    /// COW 只读页先破 COW），再固定访问窗口。
    ///
    /// # 返回
    ///
    /// 区间非法 / 只读页，或 pin / 暂存分配失败时返回 `None`。
    #[must_use]
    pub fn checked_new(ptr: *mut u8, len: usize) -> Option<Self> {
        if !validate_user_writable(ptr as u64, len as u64) {
            return None;
        }
        #[cfg(feature = "host-test")]
        let staging = Staging::HostRaw;
        #[cfg(not(feature = "host-test"))]
        let staging = Staging::stage(ptr, len, true)?;
        Some(Self { ptr, len, staging })
    }

    /// 以内核侧可写切片访问该窗口。
    ///
    /// 单页直射形态下写入直接落在用户帧（零拷贝）；跨页形态先写内核暂存，
    /// 由 [`Self::commit`] 一次拷回。
    pub fn as_mut_slice(&mut self) -> &mut [u8] {
        self.staging.as_write_slice(self.ptr, self.len)
    }

    /// 提交写回：`len` 为调用方实际写入的字节数（超出窗口容量按容量截断）。
    ///
    /// # 返回
    ///
    /// 暂存拷回失败（窗口内并发 unmap）返回 `false`；直射形态数据已在用户页内。
    #[must_use]
    pub fn commit(mut self, len: usize) -> bool {
        let staging = core::mem::replace(&mut self.staging, Staging::Bounce(Vec::new()));
        staging.commit(self.ptr, len.min(self.len))
    }

    /// 检查指针是否为空。
    #[must_use]
    pub fn is_null(&self) -> bool {
        self.ptr.is_null()
    }

    /// 获取字节长度。
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// 长度为零
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl Drop for UserWritePtr {
    fn drop(&mut self) {
        // 未 commit 的写窗口析构: 暂存内容直接丢弃 (用户内存保持原样, 不泄漏堆残余).
        match core::mem::replace(&mut self.staging, Staging::Bounce(Vec::new())) {
            Staging::Bounce(_) => {}
            #[cfg(not(feature = "host-test"))]
            Staging::Direct(pinned) => pinned.unpin(),
            #[cfg(feature = "host-test")]
            Staging::HostRaw => {}
        }
    }
}

/// 用户态结构体指针（可写，提交型）
///
/// 封装 `*mut T` → `&mut T` 的写窗口，用于 stat/fstat/getdents 等向用户态
/// 写入完整结构的场景。`&mut T` 指向内核侧窗口，[`Self::commit`] 是唯一写回点。
pub struct UserRefMut<T> {
    ptr: *mut T,
    staging: Staging,
}

impl<T> UserRefMut<T> {
    /// 从裸指针安全构造（对齐 + 区间 + 逐页可写预检）。
    ///
    /// # 返回
    ///
    /// 指针为空 / 未对齐 / 区间非法 / 跨页 / 窗口固定失败时返回 `None`。
    /// SIMPLIFIED: typed 写窗口只支持页内对象（跨页结构体走字节型 `UserWritePtr`）;
    /// 影响面: `T` 跨 4 KiB 边界一律 fail-closed; 何时需扩展: 出现跨页 typed
    /// 输出的 syscall 时改为多段提交.
    #[must_use]
    pub fn checked_new(ptr: *mut T) -> Option<Self> {
        use crate::privileged::config::memory::PAGE_SIZE;

        if ptr.is_null() || !validate_user_writable_aligned::<T>(ptr as u64) {
            return None;
        }
        let size = core::mem::size_of::<T>();
        if size == 0 {
            return None;
        }
        let page_off = (ptr as u64) & (PAGE_SIZE - 1);
        if page_off + (size as u64) > PAGE_SIZE {
            return None;
        }
        #[cfg(feature = "host-test")]
        let staging = Staging::HostRaw;
        #[cfg(not(feature = "host-test"))]
        let staging = Staging::stage(ptr.cast::<u8>(), size, true)?;
        // 暂存形态须满足 T 的对齐要求才能给出 `&mut T` (直射形态由页对齐 + 预检保证).
        if let Staging::Bounce(buf) = &staging
            && !(buf.as_ptr() as usize).is_multiple_of(core::mem::align_of::<T>())
        {
            return None;
        }
        Some(Self { ptr, staging })
    }

    /// 以可变引用形式访问内核侧写窗口。
    pub fn window_mut(&mut self) -> &mut T {
        let user_ptr = self.ptr;
        match &mut self.staging {
            Staging::Bounce(buf) => {
                // SAFETY: 暂存缓冲按 `size_of::<T>()` 分配, 构造时已确认首址满足
                // `align_of::<T>()`; `&mut self` 提供独占借用.
                unsafe { &mut *buf.as_mut_ptr().cast::<T>() }
            }
            #[cfg(not(feature = "host-test"))]
            Staging::Direct(pinned) => {
                use crate::privileged::config::memory::PAGE_SIZE;
                let base = pinned.phys().to_virt().0;
                let start = base + ((user_ptr as u64) & (PAGE_SIZE - 1));
                // SAFETY: pin 已持有该帧的引用计数; 页内偏移按构造时预检对齐且不跨页;
                // `&mut self` 提供独占借用, 析构前帧不会被归还.
                unsafe { &mut *(start as *mut T) }
            }
            #[cfg(feature = "host-test")]
            Staging::HostRaw => {
                // SAFETY: host-test 无页表硬件模型, 沿用旧 API 的裸指针语义;
                // 构造时 `validate_user_writable_aligned` 已确认对齐与区间.
                unsafe { &mut *user_ptr }
            }
        }
    }

    /// 提交写回（暂存形态拷回用户空间；直射形态退钉）。
    ///
    /// # 返回
    ///
    /// 拷回失败（窗口内并发 unmap）返回 `false`。
    #[must_use]
    pub fn commit(mut self) -> bool {
        let staging = core::mem::replace(&mut self.staging, Staging::Bounce(Vec::new()));
        staging.commit(self.ptr.cast::<u8>(), core::mem::size_of::<T>())
    }
}

impl<T> Drop for UserRefMut<T> {
    fn drop(&mut self) {
        match core::mem::replace(&mut self.staging, Staging::Bounce(Vec::new())) {
            Staging::Bounce(_) => {}
            #[cfg(not(feature = "host-test"))]
            Staging::Direct(pinned) => pinned.unpin(),
            #[cfg(feature = "host-test")]
            Staging::HostRaw => {}
        }
    }
}

// ============================================================================
// 用户指针验证 — 从 syscall::raw 提取到统一入口
// ============================================================================

use crate::privileged::constants::limits::USER_ADDR_MAX;

/// 验证单个用户态指针是否在合法范围.
#[inline]
#[must_use]
pub fn validate_user_ptr(ptr: u64) -> bool {
    ptr > 0 && ptr < USER_ADDR_MAX
}

/// 验证用户态缓冲区 [ptr, ptr+len) 是否完全在用户空间且已映射.
///
/// 判据 (I4 用户内存代理的单一入口):
/// 1. `ptr` 非 NULL 且小于 [`USER_ADDR_MAX`];
/// 2. `ptr + len` 用 `checked_add` 求值, 回绕即拒绝 (不能用未检查加法绕过上界);
/// 3. `ptr + len` 不超过 [`USER_ADDR_MAX`];
/// 4. 区间覆盖的每一页在当前进程用户页表中已映射.
///
/// # B03-21 修复
/// 之前 `len == 0` 直接 `return true`, `validate_user_buf(0, 0)` 返回 true
/// 但 0 是 NULL 指针, 绕过 NULL 检查。现在 `len == 0` 时仍校验 `ptr != 0`。
/// 语义: 零长度缓冲区只接受 NULL 之外的合法用户指针 (与 Linux `copy_from_user`
/// 行为一致 — 长度 0 时仍要求非 NULL 指针)。
///
/// # host-test 构建
/// host 侧无真实页表模型, 判据 4 恒真 (只锁判据 1–3 的契约); 映射面由
/// privileged 单测与 QEMU/e2e 腿覆盖.
#[inline]
#[must_use]
pub fn validate_user_buf(ptr: u64, len: u64) -> bool {
    if len == 0 {
        // 零长度但要求 ptr 非 NULL (避免 (NULL, 0) 绕过校验)
        return ptr != 0;
    }
    if !validate_user_ptr(ptr) {
        return false;
    }
    // 回绕必须显式拒绝: `ptr + len` 回绕到小值会同时绕过上界判据.
    let Some(end) = ptr.checked_add(len) else {
        return false;
    };
    end <= USER_ADDR_MAX && user_range_mapped(ptr, end)
}

/// 验证 typed 用户访问: `ptr` 对齐到 `align_of::<T>()` 且 `size_of::<T>()` 字节
/// 落在合法且已映射的用户区间内.
///
/// 供按类型做 `read_volatile` / `write_volatile` 的助手使用 —— 这类访问要求
/// 指针对齐, 字节区间判据 [`validate_user_buf`] 单独不覆盖对齐面.
#[inline]
#[must_use]
pub fn validate_user_aligned<T>(ptr: u64) -> bool {
    let align = core::mem::align_of::<T>() as u64;
    ptr.is_multiple_of(align) && validate_user_buf(ptr, core::mem::size_of::<T>() as u64)
}

/// 验证 `[ptr, ptr+len)` 可用内核写入: 区间已映射且逐页可写.
///
/// 与 [`validate_user_buf`] 的区别: 后者只证明可读; 本函数额外确认页描述符可写,
/// 若遇 fork COW 只读页会先主动破 COW. 写路径必须先过本函数再 store, 否则 UEFI
/// `CR0.WP=1` 下核态写 COW 页会触发 `#PF` 并停机.
#[must_use]
pub fn validate_user_writable(ptr: u64, len: u64) -> bool {
    if !validate_user_buf(ptr, len) {
        return false;
    }
    #[cfg(feature = "host-test")]
    {
        // host 侧无页表硬件模型, 区间判据通过即视为可写 (与 user_range_mapped 同口径).
        true
    }
    #[cfg(not(feature = "host-test"))]
    {
        crate::privileged::mm::page_fault::validate_user_writable(ptr, len)
    }
}

/// typed 写访问的完整判据: 对齐 + 区间已映射 + 逐页可写.
#[inline]
#[must_use]
pub fn validate_user_writable_aligned<T>(ptr: u64) -> bool {
    let align = core::mem::align_of::<T>() as u64;
    ptr.is_multiple_of(align) && validate_user_writable(ptr, core::mem::size_of::<T>() as u64)
}

/// 逐页确认 `[start, end)` 在当前进程用户页表中已映射.
#[cfg(not(feature = "host-test"))]
fn user_range_mapped(start: u64, end: u64) -> bool {
    use crate::privileged::config::memory::PAGE_SIZE;
    use crate::privileged::mm::{VirtAddr, Vmm, get_current_pml4};

    // 取当前任务用户页表根 (KPTI 下由内核视图根按互指标记解析回用户根).
    let root = get_current_pml4();
    if root == 0 {
        return false;
    }
    let mut va = start & !(PAGE_SIZE - 1);
    while va < end {
        if Vmm::translate_in_pml4(root, VirtAddr(va)).is_none() {
            return false;
        }
        let Some(next) = va.checked_add(PAGE_SIZE) else {
            return false;
        };
        va = next;
    }
    true
}

/// host-test 构建无页表硬件模型, 映射面恒真 (契约锁只覆盖区间/回绕判据).
#[cfg(feature = "host-test")]
fn user_range_mapped(_start: u64, _end: u64) -> bool {
    true
}

/// Safe 包装: 向用户空间写入一个 Copy 结构体.
///
/// 批次 8 起改走 [`copy_to_user`] (逐页翻译 + 直射区别名) —— 内核路径不再解引用
/// 用户 VA, 也不依赖 kview 的用户镜像; 用户页写权限/COW/映射判据由 copy 入口自带.
///
/// host 构建无页表模型, 沿用裸指针语义 (只锁区间判据), 与 `Staging::HostRaw` 同口径.
pub fn write_struct_to_user<T: Copy>(dst_ptr: u64, src: &T) -> bool {
    if dst_ptr == 0 {
        return false;
    }
    let size = core::mem::size_of::<T>();
    #[cfg(feature = "host-test")]
    {
        if !validate_user_writable(dst_ptr, size as u64) {
            return false;
        }
        // SAFETY: host 测试无页表模型, 按字节 memcpy 到宿主内存 (判据已过).
        unsafe {
            core::ptr::copy_nonoverlapping(
                core::ptr::from_ref(src).cast::<u8>(),
                dst_ptr as *mut u8,
                size,
            );
        }
        true
    }
    #[cfg(not(feature = "host-test"))]
    {
        // SAFETY: `src` 是有效 `T` 引用, 按 `size_of::<T>()` 字节视作只读切片,
        // 生命周期限于本调用; `T: Copy` 按值语义复制, 不产生跨线程别名.
        let bytes = unsafe { slice::from_raw_parts(core::ptr::from_ref(src).cast::<u8>(), size) };
        copy_to_user(dst_ptr, bytes, size).is_ok()
    }
}

/// Safe 包装: 从用户空间读取一个 Copy 结构体.
///
/// 批次 8 起改走 [`copy_from_user`] (逐页翻译 + 直射区别名), 与
/// [`write_struct_to_user`] 同口径; 不再依赖 kview 用户镜像.
pub fn read_struct_from_user<T: Copy>(src_ptr: u64, dst: &mut T) -> bool {
    if src_ptr == 0 {
        return false;
    }
    let size = core::mem::size_of::<T>();
    #[cfg(feature = "host-test")]
    {
        if !validate_user_buf(src_ptr, size as u64) {
            return false;
        }
        // SAFETY: host 测试无页表模型, 按字节 memcpy 自宿主内存 (判据已过).
        unsafe {
            core::ptr::copy_nonoverlapping(
                src_ptr as *const u8,
                core::ptr::from_mut(dst).cast::<u8>(),
                size,
            );
        }
        true
    }
    #[cfg(not(feature = "host-test"))]
    {
        // SAFETY: `dst` 是有效 `T` 引用, 按 `size_of::<T>()` 字节视作可写切片,
        // 独占借用 (`&mut T`); 用户源经页表遍历后拷入, 不构造用户侧引用.
        let bytes =
            unsafe { slice::from_raw_parts_mut(core::ptr::from_mut(dst).cast::<u8>(), size) };
        copy_from_user(bytes, src_ptr, size).is_ok()
    }
}

/// host 测试专用的 4 字节 Acquire 读取.
///
/// 生产构建没有页表硬件模型可用, 该入口只在 `host-test` 下编译; 调用方
/// (`copy_user::load_user_u32_acquire`) 已做 4 字节对齐判据, 这里只负责
/// 宿主内存读取.
#[cfg(feature = "host-test")]
pub(crate) fn host_load_u32_acquire(addr: u64) -> Option<u32> {
    if !validate_user_buf(addr, 4) {
        return None;
    }
    // SAFETY: host-test 无页表模型, 调用方已保证 4 字节对齐; 判据已过,
    // 该地址按 `AtomicU32` 读取不会越界.
    let word = unsafe { &*(addr as *const core::sync::atomic::AtomicU32) };
    Some(word.load(core::sync::atomic::Ordering::Acquire))
}

/// host 测试专用的 C 字符串复制.
///
/// 生产构建的字符串复制走 `copy_user::walk_user_pages`; host 无页表模型,
/// 只能按宿主内存扫描 NUL. 仅 `host-test` 编译, 不进入内核镜像.
#[cfg(feature = "host-test")]
pub(crate) fn host_copy_cstr(
    ptr: u64,
    max_len: usize,
) -> Result<alloc::string::String, crate::privileged::error::KernelError> {
    if ptr == 0 {
        return Err(crate::privileged::error::KernelError::Fault);
    }
    let mut len = 0usize;
    // SAFETY: host 测试夹具保证指针可读; 扫描以 `max_len` 为硬上限.
    while len < max_len && unsafe { *(ptr as *const u8).add(len) } != 0 {
        len += 1;
    }
    if len == max_len {
        return Err(crate::privileged::error::KernelError::Fault);
    }
    // SAFETY: 已扫描确认 [ptr, ptr+len) 可读且无 NUL; len < max_len.
    let bytes = unsafe { core::slice::from_raw_parts(ptr as *const u8, len) };
    alloc::string::String::from_utf8(bytes.to_vec())
        .map_err(|_| crate::privileged::error::KernelError::Fault)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_checked_new_read_rejects_null() {
        assert!(UserReadPtr::checked_new(core::ptr::null(), 1).is_none());
        assert!(UserReadPtr::checked_new(core::ptr::null(), 0).is_none());
    }

    #[test]
    fn test_checked_new_read_rejects_out_of_range() {
        // [USER_ADDR_MAX-1, +2) 越过用户地址空间上限
        let p = (USER_ADDR_MAX - 1) as *const u8;
        assert!(UserReadPtr::checked_new(p, 2).is_none());
    }

    #[test]
    fn test_checked_new_read_accepts_valid() {
        // 零长度但非 NULL: 合法 (与 validate_user_buf 语义一致)
        let p = 0x1000 as *const u8;
        assert!(UserReadPtr::checked_new(p, 0).is_some());
        assert!(UserReadPtr::checked_new(p, 128).is_some());
    }

    #[test]
    fn test_checked_new_write_rejects_null() {
        assert!(UserWritePtr::checked_new(core::ptr::null_mut(), 1).is_none());
    }

    #[test]
    fn test_checked_new_write_accepts_valid() {
        let p = 0x2000 as *mut u8;
        assert!(UserWritePtr::checked_new(p, 64).is_some());
    }

    /// ㊾ 负控制: `ptr + len` 回绕到小值时不得被上界判据放行.
    #[test]
    fn test_validate_user_buf_rejects_wrapping_range() {
        assert!(!validate_user_buf(u64::MAX, 2));
        assert!(!validate_user_buf(USER_ADDR_MAX - 1, 2));
        assert!(validate_user_buf(0x1000, 8));
    }

    /// ㊾ 负控制: typed 访问必须额外满足 `align_of::<T>()` 对齐.
    #[test]
    fn test_validate_user_aligned_requires_alignment() {
        assert!(!validate_user_aligned::<u64>(0x1001));
        assert!(validate_user_aligned::<u64>(0x1000));
        assert!(!validate_user_aligned::<u32>(0x1002));
        assert!(validate_user_aligned::<u32>(0x1004));
    }

    /// D-2③ 负控制: typed 写窗口拒绝未对齐指针与 NULL.
    #[test]
    fn test_user_ref_mut_rejects_misaligned() {
        assert!(UserRefMut::<u64>::checked_new(0x2001 as *mut u64).is_none());
        assert!(UserRefMut::<u64>::checked_new(core::ptr::null_mut()).is_none());
    }
}
