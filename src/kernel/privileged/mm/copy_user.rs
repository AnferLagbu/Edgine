//! 用户空间安全访问函数
//!
//! 提供在用户态与内核态之间安全复制数据的函数.
//! 这些函数会校验用户指针, 并在进入用户内存访问前完成权限预检.
//!
//! # 安全
//!
//! - 访问前校验所有用户指针
//! - 读路径逐页确认已映射; 写路径逐页确认可写 (COW 只读页主动破 COW)
//! - 预检通过后才执行 store/load, 用户传非法指针返回 `KernelError::Fault`
//! - 防止内核访问无效的用户内存
//! - 防止用户读取任意的内核内存
//!
//! # 访问机制 (D-2②: 逐页翻译 + 直射区)
//!
//! 拷贝**不再直接解引用用户虚拟地址**, 而是逐页走「翻译-pin-直射拷贝-unpin」
//! ([`walk_user_pages`] + [`mm::pin`](super::pin)):
//!
//! 1. [`pin::pin_user_page_in`](super::pin::pin_user_page_in) 在目标用户根表内
//!    walk + `frame_inc` 钉住该帧 (pin-then-verify, 闭合 walk→钉帧窗口的 ABA);
//! 2. 经 HHDM 别名 (`phys + KERNEL_BASE`) 访问帧内容 —— HHDM 项 `U/S=0` 属内核
//!    映射, **不受 SMAP 拦截**, 也不需要异常表恢复点;
//! 3. unpin (`frame_dec` 归零门 + 统一延迟释放).
//!
//! 由此拷贝完全不触碰用户映射本身: 并发 munmap/COW/释放只会在 pin 失败时把本次
//! 调用收敛为 `EFAULT`, 不可能读写到悬垂/被重分配的物理帧 (PA 生命周期契约,
//! 见 `decision-d-kview-retirement.md` 批次 4)。
//!
//! # 缺页语义
//!
//! 本模块不再依赖“访问中捕获异常再跳恢复点”: 那类恢复点无法安全跨函数返回.
//! 改为**写前/读前预检** (`userptr::validate_user_writable` / `validate_user_buf`),
//! 把用户可控的缺页在进入 store 前消掉. x86_64 `CR0.WP=1` 下核态写 COW 只读页
//! 曾经直接 `#PF` 停机 (UEFI U-1), 预检是根因修复; #PF 处理器只保留 COW 竞态窄兜底.
//! 预检与逐页 pin 之间的窄竞态 (对端 fork 重新共享该页) 以 `EFAULT` fail-closed
//! 收敛 (不再写穿), 语义等同并发 munmap.
//!
//! # 性能
//!
//! 使用 `ptr::copy_nonoverlapping` 以获得最佳性能:
//! - 利用 CPU 向量化指令 (SSE/AVX)
//! - 借助批量内存操作高效利用缓存
//! - 相比逐字节复制, 大块缓冲区复制显著更快
//!
//! # 安全性
//!
//! 使用 `copy_nonoverlapping` 是安全的, 因为:
//! - 源与目的缓冲区保证不重叠 (用户帧 vs 内核 slice)
//! - 复制前已校验缓冲区边界
//! - 逐页 pin 保证拷贝窗口内帧不可归还/重分配

use super::PAGE_SIZE;

// P4.B.4: SMAP 启用 (CR4.SMAP=1) 后, Ring 0 访问 USER 页触发 #PF.
// stac (Set AC Flag) 临时取消 SMAP 保护, clac (Clear AC Flag) 恢复.
// 仅 x86_64 指令, aarch64 无对应. cfg 门控避免跨架构编译失败.
//
// stac/clac 在**不具备 SMAP 能力的 CPU 上是 #UD**: CR4.SMAP 仅在 CPUID
// 报告 SMAP 时置位 (见 `cpu::init_msr`), 故此处按 CR4.SMAP 现况门控 ——
// 该位为 0 时 AC 标志对访问控制毫无作用, 两条指令退化为 no-op 语义等价.
// CR4 是 per-CPU 寄存器, 逐核即时读取天然正确, 不引入额外全局状态.
/// CR4.SMAP 位号 (与 `cpu::init_msr` 置位处同源).
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
const CR4_SMAP_BIT: u64 = 1 << 21;

/// 查询当前 CPU 是否已启用 SMAP (CR4.SMAP=1).
#[cfg(all(target_arch = "x86_64", not(feature = "host-test")))]
#[inline]
fn smap_is_enabled() -> bool {
    let cr4: u64;
    // SAFETY: 读取 CR4 是特权操作, 但无副作用且不改变任何体系结构状态.
    unsafe {
        core::arch::asm!("mov {0}, cr4", out(reg) cr4, options(nomem, nostack, preserves_flags));
    }
    cr4 & CR4_SMAP_BIT != 0
}

/// host-test 构建运行在宿主用户态: 读 CR4 是特权指令 (SIGSEGV),
/// 且宿主进程没有内核 SMAP 语义, 故恒报未启用 (`smap_begin` / `smap_end` 退化为 no-op).
#[cfg(all(target_arch = "x86_64", feature = "host-test"))]
#[inline]
fn smap_is_enabled() -> bool {
    false
}

/// SAFETY: 调用方保证在 user 内存访问区间内调用, 配对 `smap_end`.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) unsafe fn smap_begin() {
    if smap_is_enabled() {
        // SAFETY: CR4.SMAP=1 意味着 CPU 必然支持 SMAP, stac 不会触发 #UD.
        unsafe {
            core::arch::asm!("stac", options(nomem, nostack, preserves_flags));
        }
    }
}

/// SAFETY: 与 `smap_begin` 配对, 恢复 SMAP 保护.
#[cfg(target_arch = "x86_64")]
#[inline]
pub(crate) unsafe fn smap_end() {
    if smap_is_enabled() {
        // SAFETY: 同上, CR4.SMAP=1 保证 clac 合法.
        unsafe {
            core::arch::asm!("clac", options(nomem, nostack, preserves_flags));
        }
    }
}

// aarch64 上 SMAP 不存在, 提供 no-op stub 以满足统一调用点.
// SAFETY: no-op, 不会执行任何特权操作, 调用方配对语义不变.
#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(crate) unsafe fn smap_begin() {}

// SAFETY: no-op, 不会执行任何特权操作, 调用方配对语义不变.
#[cfg(not(target_arch = "x86_64"))]
#[inline]
pub(crate) unsafe fn smap_end() {}

use crate::privileged::constants::limits::USER_ADDR_MAX;
use crate::privileged::error::KernelError;

/// 与 I5/I6 (外设 DMA/MMIO) 不变式的唯一交叉检查点.
#[inline]
#[must_use]
pub fn is_user_ptr(ptr: u64) -> bool {
    ptr > 0 && ptr < USER_ADDR_MAX
}

/// 检查缓冲区 (ptr + len) 是否完全位于用户空间
#[inline]
#[must_use]
pub fn is_user_buf(ptr: u64, len: usize) -> bool {
    if len == 0 {
        return true;
    }
    let Some(end) = ptr.checked_add(len as u64) else {
        return false;
    };
    is_user_ptr(ptr) && end <= USER_ADDR_MAX
}

// ---------------------------------------------------------------------------
// D-2② 核心: 逐页「翻译-pin-直射拷贝-unpin」
// ---------------------------------------------------------------------------

/// [`walk_user_pages`] 单页访问的裁决: 继续 / 提前终止 (如扫到 NUL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageVisit {
    /// 继续访问后续页.
    Continue,
    /// 提前终止 (walker 返回已完成字节数, 含本页已处理部分由回调自行记账).
    Stop,
}

/// 一枚用户页切片: 「pin 在位窗口」内指向帧内容的**直射别名** (HHDM).
///
/// 只能在 [`walk_user_pages`] 的回调内、对应 pin 未退钉期间使用;
/// 回调返回后即失效, 不得逃逸 (所有访问方法以 `&self` 借用限定生命周期).
pub(crate) struct UserPageSlice {
    ptr: *mut u8,
    len: usize,
}

impl UserPageSlice {
    /// 本切片字节数.
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// 把用户帧内容拷出到内核切片 (用户→内核方向).
    pub(crate) fn copy_out_to(&self, dst: &mut [u8]) {
        debug_assert!(dst.len() >= self.len);
        // SAFETY: `self.ptr` 指向 pin 在位的用户帧内 `self.len` 个已初始化字节
        // (帧由 PMM 分配并映射给用户, 内容有效); `dst` 长度已断言 >= self.len,
        // 故写入不越界; 两区不相交 (用户帧 vs 内核缓冲区), `copy_nonoverlapping` 成立.
        unsafe {
            core::ptr::copy_nonoverlapping(self.ptr, dst.as_mut_ptr(), self.len);
        }
    }

    /// 把内核切片内容拷入用户帧 (内核→用户方向).
    pub(crate) fn copy_in_from(&self, src: &[u8]) {
        debug_assert!(src.len() >= self.len);
        // SAFETY: `self.ptr` 指向 pin 在位且 (写路径) 可写的用户帧直射别名;
        // `src` 长度已断言 >= self.len, 读不越界; 两区不相交, 同上.
        unsafe {
            core::ptr::copy_nonoverlapping(src.as_ptr(), self.ptr, self.len);
        }
    }

    /// 以常量字节填充本切片 (`clear_user`).
    pub(crate) fn fill(&self, byte: u8) {
        // SAFETY: 同 `copy_in_from` —— pin 在位、写路径已校验可写, `self.len`
        // 字节写入落在帧内.
        unsafe {
            core::ptr::write_bytes(self.ptr, byte, self.len);
        }
    }

    /// 只读扫描视图 (字符串扫描).
    #[must_use]
    pub(crate) fn scan(&self) -> &[u8] {
        // SAFETY: `self.ptr` 指向 pin 在位的用户帧内 `self.len` 个已初始化字节;
        // 返回切片借用 `&self`, 不会逃逸出回调的 pin 窗口; 读路径不写入.
        unsafe { core::slice::from_raw_parts(self.ptr, self.len) }
    }
}

/// 逐页「翻译-pin-直射访问-unpin」walker (D-2② 核心, `cross_process` 同源).
///
/// 对 `[user_addr, user_addr + len)` 内触及的每个用户页: 经
/// [`pin::pin_user_page_in`](super::pin::pin_user_page_in) 在 `root` 用户根表内
/// 钉住帧, 以 [`UserPageSlice`] 把本页在区间内的切片交给 `visit`, 随后退钉.
///
/// `write = true` 要求叶子可写 (调用方须先 `validate_user_writable` 破 COW);
/// 任一页 pin 失败即 `Err(KernelError::Fault)` —— 未映射 / 非用户叶子 / 只读 /
/// 直射区外 / 并发 unmap 一律收敛为 EFAULT.
///
/// 返回实际交给 `visit` 的字节数 (含 `PageVisit::Stop` 时最后一片).
pub(crate) fn walk_user_pages<F>(
    root: u64,
    user_addr: u64,
    len: usize,
    write: bool,
    mut visit: F,
) -> Result<usize, KernelError>
where
    F: FnMut(usize, &UserPageSlice) -> PageVisit,
{
    let mut done = 0usize;
    while done < len {
        let cur = user_addr + done as u64;
        let page_off = (cur & (PAGE_SIZE - 1)) as usize;
        let chunk = core::cmp::min(
            len - done,
            crate::privileged::glue::usize_from_u64(PAGE_SIZE) - page_off,
        );

        let pin = super::pin::pin_user_page_in(root, cur, write).ok_or(KernelError::Fault)?;
        let slice = UserPageSlice {
            // 直射别名 = 帧基址 HHDM + 页内偏移; 帧已被 pin 钉住, unpin 前
            // 不可归还/重分配 (PA 生命周期契约).
            ptr: (pin.phys().to_virt().0 + page_off as u64) as *mut u8,
            len: chunk,
        };
        let action = visit(done, &slice);
        pin.unpin();
        done += chunk;
        if matches!(action, PageVisit::Stop) {
            break;
        }
    }
    Ok(done)
}

/// 从用户空间复制数据到内核缓冲区
///
/// # Safety
///
/// 此函数是安全的, 因为它:
/// 1. 校验用户指针范围
/// 2. 逐页确认用户区间已映射后才访问
/// 3. 非法指针返回 `KernelError::Fault`, 不触发核态缺页
///
/// # 返回
///
/// - `Ok(copied_len)`: 成功复制的字节数
/// - `Err(KernelError::Fault)`: 用户指针非法
/// # Errors
/// 用户指针非法、目标缓冲区过小或访问用户内存时发生缺页时返回 Err。
#[inline(never)]
pub fn copy_from_user(
    kernel_dst: &mut [u8],
    user_src: u64,
    len: usize,
) -> Result<usize, KernelError> {
    if len == 0 {
        return Ok(0);
    }

    if !is_user_buf(user_src, len)
        || !crate::privileged::userptr::validate_user_buf(user_src, len as u64)
    {
        return Err(KernelError::Fault);
    }

    if kernel_dst.len() < len {
        return Err(KernelError::Fault);
    }

    // 逐页 pin + 直射拷贝 (用户→内核). 预检已确认全区间已映射, 正常路径恒成功;
    // 预检→pin 窗口内的并发 unmap 收敛为 EFAULT.
    walk_user_pages(
        super::vmm::get_current_pml4(),
        user_src,
        len,
        false,
        |off, page| {
            page.copy_out_to(&mut kernel_dst[off..off + page.len()]);
            PageVisit::Continue
        },
    )
}

/// 从内核复制数据到用户空间
///
/// # Safety
///
/// 此函数是安全的, 因为它:
/// 1. 校验用户指针范围
/// 2. 逐页确认用户区间已映射且可写 (COW 只读页先破 COW)
/// 3. 非法/只读指针返回 `KernelError::Fault`, 不触发核态缺页
///
/// # 返回
///
/// - `Ok(copied_len)`: 成功复制的字节数
/// - `Err(KernelError::Fault)`: 用户指针非法
/// # Errors
/// 用户指针非法、源缓冲区过小或访问用户内存时发生缺页时返回 Err。
#[inline(never)]
pub fn copy_to_user(user_dst: u64, kernel_src: &[u8], len: usize) -> Result<usize, KernelError> {
    if len == 0 {
        return Ok(0);
    }

    if !is_user_buf(user_dst, len)
        || !crate::privileged::userptr::validate_user_writable(user_dst, len as u64)
    {
        return Err(KernelError::Fault);
    }

    if kernel_src.len() < len {
        return Err(KernelError::Fault);
    }

    // 逐页 pin (写方向: 要求叶子可写) + 直射拷贝 (内核→用户). COW 已在预检中破;
    // 预检→pin 窗口内的并发 fork 重新共享 (回到只读) 以 EFAULT fail-closed 收敛.
    walk_user_pages(
        super::vmm::get_current_pml4(),
        user_dst,
        len,
        true,
        |off, page| {
            page.copy_in_from(&kernel_src[off..off + page.len()]);
            PageVisit::Continue
        },
    )
}

/// 从用户空间复制以 NUL 结尾的字符串
///
/// # 返回
///
/// - `Ok(string)`: 复制出的字符串 (不含 NUL 终止符)
/// - `Err(KernelError::Fault)`: 指针非法、未以 NUL 结尾或过长
/// # Errors
/// 指针非法、超过最大长度或字符串非 UTF-8 时返回 Err。
#[inline(never)]
pub fn copy_string_from_user(
    user_str: u64,
    max_len: usize,
) -> Result<alloc::string::String, KernelError> {
    if !is_user_ptr(user_str) {
        return Err(KernelError::Fault);
    }

    let mut bytes = alloc::vec::Vec::with_capacity(max_len);
    // 逐页 pin + 扫描; 扫到 NUL 即停. 任一页 pin 失败 (未映射) 与原预检式
    // fault 语义一致, 返回 Fault.
    walk_user_pages(
        super::vmm::get_current_pml4(),
        user_str,
        max_len,
        false,
        |_, page| {
            let seg = page.scan();
            if let Some(pos) = seg.iter().position(|&b| b == 0) {
                bytes.extend_from_slice(&seg[..pos]);
                PageVisit::Stop
            } else {
                bytes.extend_from_slice(seg);
                PageVisit::Continue
            }
        },
    )?;

    if bytes.len() == max_len {
        // max_len 内未见 NUL (过长/未终止) —— 与原实现同判据.
        Err(KernelError::Fault)
    } else {
        alloc::string::String::from_utf8(bytes).map_err(|_| KernelError::Fault)
    }
}

/// 清除用户空间中某段区域 (填充 0)
///
/// # 返回
///
/// - `Ok(cleared_len)`: 已清零的字节数
/// - `Err(KernelError::Fault)`: 用户指针非法
/// # Errors
/// 用户指针非法或访问用户内存时发生缺页时返回 Err。
#[inline(never)]
pub fn clear_user(user_ptr: u64, len: usize) -> Result<usize, KernelError> {
    if len == 0 {
        return Ok(0);
    }

    if !is_user_buf(user_ptr, len)
        || !crate::privileged::userptr::validate_user_writable(user_ptr, len as u64)
    {
        return Err(KernelError::Fault);
    }

    // 逐页 pin (写方向) + 直射清零.
    walk_user_pages(
        super::vmm::get_current_pml4(),
        user_ptr,
        len,
        true,
        |_, page| {
            page.fill(0);
            PageVisit::Continue
        },
    )
}

/// 获取用户空间字符串长度 (不复制内容)
///
/// # 返回
///
/// - `Ok(len)`: 字符串长度 (不含 NUL 终止符)
/// - `Err(KernelError::Fault)`: 指针非法或在 `max_len` 内未找到 NUL 终止符
/// # Errors
/// 指针非法或在最大长度内未找到 NUL 终止符时返回 Err。
#[inline(never)]
pub fn strlen_user(user_str: u64, max_len: usize) -> Result<usize, KernelError> {
    if !is_user_ptr(user_str) {
        return Err(KernelError::Fault);
    }

    let mut found: Option<usize> = None;
    let mut scanned = 0usize;
    // 逐页 pin + 扫描 NUL; 未映射页按 fault 语义返回 Fault.
    walk_user_pages(
        super::vmm::get_current_pml4(),
        user_str,
        max_len,
        false,
        |_, page| {
            let seg = page.scan();
            if let Some(pos) = seg.iter().position(|&b| b == 0) {
                found = Some(scanned + pos);
                PageVisit::Stop
            } else {
                scanned += seg.len();
                PageVisit::Continue
            }
        },
    )?;

    found.ok_or(KernelError::Fault)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_user_ptr_validation() {
        assert!(is_user_ptr(0x1000));
        assert!(is_user_ptr(0x7FFF_FFFF_F000 - 1));
        assert!(!is_user_ptr(0));
        assert!(!is_user_ptr(0x7FFF_FFFF_F000));
        assert!(!is_user_ptr(0xFFFF_8000_0000_0000));
    }

    #[test]
    fn test_user_buf_validation() {
        assert!(is_user_buf(0x1000, PAGE_SIZE as usize));
        assert!(is_user_buf(0x1000, 0));
        assert!(!is_user_buf(0, PAGE_SIZE as usize));
        assert!(!is_user_buf(0x7FFF_FFFF_F000 - 100, 200));
    }

    #[test]
    fn test_user_buf_overflow_check() {
        assert!(!is_user_buf(u64::MAX, 1));
        assert!(!is_user_buf(u64::MAX - 100, 200));
    }

    #[test]
    fn test_copy_from_user_zero_len() {
        let mut kernel_buf = [0u8; 16];
        let result = copy_from_user(&mut kernel_buf, 0x1000, 0);
        assert_eq!(result, Ok(0));
    }

    #[test]
    fn test_copy_from_user_invalid_ptr() {
        let mut kernel_buf = [0u8; 16];
        let result = copy_from_user(&mut kernel_buf, 0, 16);
        assert!(result.is_err());

        let result = copy_from_user(&mut kernel_buf, 0xFFFF_8000_0000_0000, 16);
        assert!(result.is_err());
    }

    #[test]
    fn test_copy_from_user_buffer_too_small() {
        let mut kernel_buf = [0u8; 8];
        let result = copy_from_user(&mut kernel_buf, 0x1000, 16);
        assert!(result.is_err());
    }

    #[test]
    fn test_copy_to_user_zero_len() {
        let kernel_buf = [0u8; 16];
        let result = copy_to_user(0x1000, &kernel_buf, 0);
        assert_eq!(result, Ok(0));
    }

    #[test]
    fn test_copy_to_user_invalid_ptr() {
        let kernel_buf = [0u8; 16];
        let result = copy_to_user(0, &kernel_buf, 16);
        assert!(result.is_err());

        let result = copy_to_user(0xFFFF_8000_0000_0000, &kernel_buf, 16);
        assert!(result.is_err());
    }

    #[test]
    fn test_clear_user_zero_len() {
        let result = clear_user(0x1000, 0);
        assert_eq!(result, Ok(0));
    }

    #[test]
    fn test_clear_user_invalid_ptr() {
        let result = clear_user(0, 16);
        assert!(result.is_err());

        let result = clear_user(0xFFFF_8000_0000_0000, 16);
        assert!(result.is_err());
    }

    #[test]
    fn test_strlen_user_invalid_ptr() {
        let result = strlen_user(0, 256);
        assert!(result.is_err());

        let result = strlen_user(0xFFFF_8000_0000_0000, 256);
        assert!(result.is_err());
    }

    #[test]
    fn test_copy_string_from_user_invalid_ptr() {
        let result = copy_string_from_user(0, 256);
        assert!(result.is_err());

        let result = copy_string_from_user(0xFFFF_8000_0000_0000, 256);
        assert!(result.is_err());
    }

    #[test]
    fn test_boundary_conditions() {
        assert!(is_user_ptr(USER_ADDR_MAX - 1));
        assert!(!is_user_ptr(USER_ADDR_MAX));
        assert!(!is_user_ptr(USER_ADDR_MAX + 1));

        // USER_ADDR_MAX 为 u64 地址, 与 usize 型常量同转 u64 后相减.
        assert!(is_user_buf(
            USER_ADDR_MAX - PAGE_SIZE as u64,
            PAGE_SIZE as usize
        ));
        assert!(!is_user_buf(USER_ADDR_MAX - 100, 200));
    }
}
