//! 跨进程用户内存安全代理
//!
//! 为 `process_vm_readv` / `process_vm_writev` 等需要访问**其他进程**地址空间的
//! 系统调用提供安全拷贝原语, 是安全不变式 I4 (用户内存只能经 privileged 安全代理
//! 访问) 在跨进程场景的落地实现.
//!
//! ## 机制
//!
//! 与同进程的 [`super::copy_user::copy_from_user`] / `copy_to_user` 不同, 跨进程
//! 访问不能依赖当前 CR3, 故经 [`walk_user_pages`](super::copy_user::walk_user_pages)
//! 逐页「翻译-pin-直射拷贝-unpin」(D-2② 同源核心):
//! 1. `pin::pin_user_page_in(target_cr3, va)` walk 目标进程页表并以帧持有计数
//!    钉住该帧 (pin-then-verify, 闭合 walk→钉帧窗口的 ABA, 拷贝窗口内帧不可归还);
//! 2. 经 HHDM 别名 (`PhysAddr::to_virt()`, 即 `phys + KERNEL_BASE`) 访问该物理页.
//!
//! 之所以**不切换 CR3**: KPTI 下切到目标用户 CR3 执行内核代码不安全 (需同步切换
//! 内核栈与临时映射); 而 HHDM 对用户物理页的映射 `U/S=0` 属内核映射, 不受 SMAP
//! 拦截, 也无需异常表恢复点 —— 页未映射时翻译直接返回 `None`, 根本不会解引用
//! 非法指针.
//!
//! ## 写方向的权限校验
//!
//! 写目标进程内存时, 必须校验叶子表项可写 ([`super::PageTranslation::writable`]);
//! 只读页 (如共享 COW 页) 返回 `Err(KernelError::Fault)`, 避免内核绕过用户态写保护语义去改内容.
//!
//! SIMPLIFIED: 不打断 COW 只读页 (不触发写时复制), 写只读页一律返回 `Err(KernelError::Fault)`;
//! 影响面为「对目标进程只读页的远程写会 EFAULT 而非成功并 COW」; 若后续需对齐
//! Linux 的 `FOLL_WRITE` 语义, 应在此接入页面 COW 分裂后再写入.

use super::copy_user::{PageVisit, walk_user_pages};
use super::is_user_buf;
use crate::privileged::error::KernelError;

/// 从目标进程的用户内存读取 `len` 字节到内核缓冲区.
///
/// # 参数
///
/// - `target_cr3`: 目标进程页表根物理地址 (来自 `proc::process_get_cr3`); `0` 视为非法.
/// - `user_src`: 目标进程内的源虚拟地址.
/// - `kernel_dst`: 内核侧目的缓冲区, 长度必须 `>= len`.
/// - `len`: 期望读取的字节数.
///
/// # 返回
///
/// - `Ok(len)`: 成功读取的字节数.
/// - `Err(KernelError::Fault)`: 目标 CR3 非法 / 地址越界 / 目标页未映射 / 内核缓冲区过小.
///
/// # Errors
/// 目标 CR3 非法、地址越界、目标页未映射或内核缓冲区过小时返回 `Err(KernelError::Fault)`.
pub fn copy_from_user_in_mm(
    target_cr3: u64,
    user_src: u64,
    kernel_dst: &mut [u8],
    len: usize,
) -> Result<usize, KernelError> {
    if len == 0 {
        return Ok(0);
    }
    if kernel_dst.len() < len {
        return Err(KernelError::Fault);
    }
    // SAFETY: `kernel_dst` 长度已校验 >= len, 仅取裸指针供内部按方向分派;
    // 读取方向下内核侧为**目的**缓冲区, 写入不会越界.
    copy_in_mm(target_cr3, user_src, kernel_dst.as_mut_ptr(), len, false)
}

/// 把内核缓冲区内容写入目标进程的用户内存.
///
/// # 参数
///
/// - `target_cr3`: 目标进程页表根物理地址 (来自 `proc::process_get_cr3`); `0` 视为非法.
/// - `user_dst`: 目标进程内的目的虚拟地址.
/// - `kernel_src`: 内核侧源缓冲区, 长度必须 `>= len`.
/// - `len`: 期望写入的字节数.
///
/// # 返回
///
/// - `Ok(len)`: 成功写入的字节数.
/// - `Err(KernelError::Fault)`: 目标 CR3 非法 / 地址越界 / 目标页未映射或只读 / 内核缓冲区过小.
///
/// # Errors
/// 目标 CR3 非法、地址越界、目标页未映射/只读或内核缓冲区过小时返回 `Err(KernelError::Fault)`.
pub fn copy_to_user_in_mm(
    target_cr3: u64,
    user_dst: u64,
    kernel_src: &[u8],
    len: usize,
) -> Result<usize, KernelError> {
    if len == 0 {
        return Ok(0);
    }
    if kernel_src.len() < len {
        return Err(KernelError::Fault);
    }
    // SAFETY: `kernel_src` 长度已校验 >= len, 仅取裸指针以统一方向分派;
    // 写入方向下内核侧为**源**且只读, 内部实现不会修改其内容.
    copy_in_mm(
        target_cr3,
        user_dst,
        kernel_src.as_ptr().cast_mut(),
        len,
        true,
    )
}

/// 跨进程内存拷贝核心: 逐页「翻译-pin-直射拷贝-unpin」(D-2② 核心 walker).
///
/// `write_to_target == true` 表示把 `kernel_buf[0..len]` 写入目标进程用户内存
/// (需校验目标页可写, **不打断 COW** —— 只读页拒绝写入, 见模块头 SIMPLIFIED);
/// `false` 表示从目标进程用户内存读入 `kernel_buf[0..len]`.
///
/// PA 生命周期由 `mm::pin` 的帧持有计数契约保证: 逐页 pin 后帧在拷贝窗口内
/// 不可归还/重分配, 并发 munmap/释放只会让 pin 失败而收敛为 EFAULT.
///
/// # Errors
///
/// - `target_cr3 == 0` 或用户地址 (含 `len`) 越出用户空间 → `Err(KernelError::Fault)`
/// - 目标页未映射 → `Err(KernelError::Fault)`
/// - 写入只读页 → `Err(KernelError::Fault)`
fn copy_in_mm(
    target_cr3: u64,
    user_addr: u64,
    kernel_buf: *mut u8,
    len: usize,
    write_to_target: bool,
) -> Result<usize, KernelError> {
    if len == 0 {
        return Ok(0);
    }
    if !is_user_buf(user_addr, len) {
        return Err(KernelError::Fault);
    }
    if target_cr3 == 0 {
        return Err(KernelError::Fault);
    }

    walk_user_pages(target_cr3, user_addr, len, write_to_target, |off, page| {
        let n = page.len();
        if write_to_target {
            // SAFETY: `kernel_buf` 指向 `copy_to_user_in_mm` 入口处经
            // `kernel_src.len() >= len` 定长校验的内核源缓冲区, `off + n <= len`
            // 故切片落在缓冲区内; 此处只读, 与源对象 (`&[u8]`) 的共享借用兼容;
            // 缓冲区生命周期覆盖整个 walker 调用, 期间无释放路径.
            let kern = unsafe { core::slice::from_raw_parts(kernel_buf.add(off), n) };
            page.copy_in_from(kern);
        } else {
            // SAFETY: `kernel_buf` 指向 `copy_from_user_in_mm` 入口处经
            // `kernel_dst.len() >= len` 定长校验的内核目的缓冲区 (该 `&mut [u8]`
            // 的借用在入口转裸指针后已结束, 无并发别名), `off + n <= len`;
            // 可写切片只落在 [off, off + n) 内, 不越界.
            let kern = unsafe { core::slice::from_raw_parts_mut(kernel_buf.add(off), n) };
            page.copy_out_to(kern);
        }
        PageVisit::Continue
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_in_mm_zero_len() {
        let mut buf = [0u8; 8];
        assert_eq!(copy_from_user_in_mm(0, 0, &mut buf, 0), Ok(0));
        assert_eq!(copy_to_user_in_mm(0, 0, &buf, 0), Ok(0));
    }

    #[test]
    fn test_in_mm_invalid_user_ptr() {
        let mut buf = [0u8; 16];
        // 空指针与内核高半区地址均应被 is_user_buf 拒绝 (在触碰 CR3 之前).
        assert!(copy_from_user_in_mm(0x1000, 0, &mut buf, 16).is_err());
        assert!(copy_from_user_in_mm(0x1000, 0xFFFF_8000_0000_0000, &mut buf, 16).is_err());
    }

    #[test]
    fn test_in_mm_null_cr3() {
        let mut buf = [0u8; 16];
        // 合法用户地址但 CR3 == 0: 不得解引用页表, 直接报错.
        assert!(copy_from_user_in_mm(0, 0x1000, &mut buf, 16).is_err());
        assert!(copy_to_user_in_mm(0, 0x1000, &buf, 16).is_err());
    }

    #[test]
    fn test_in_mm_buffer_too_small() {
        let mut buf = [0u8; 8];
        assert!(copy_from_user_in_mm(0x1000, 0x1000, &mut buf, 16).is_err());
        assert!(copy_to_user_in_mm(0x1000, 0x1000, &buf, 16).is_err());
    }
}
