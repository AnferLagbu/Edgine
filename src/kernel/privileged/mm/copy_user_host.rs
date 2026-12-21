//! host-test 专用的用户内存整段拷贝适配.
//!
//! 真实内核路径在 `copy_user.rs` 内经 `walk_user_pages` 逐页 pin + 直射别名；
//! host-test 无页表硬件模型，`validate_user_*` 已完成用户区间判据，这里仅做
//! 宿主内存 memcpy，保持 `copy_user.rs` 自身不出现直接用户 VA 解引用.

use crate::privileged::error::KernelError;

/// host-test：把已通过用户区间判据的源内存拷入内核切片.
pub(super) fn host_copy_from_user(
    kernel_dst: &mut [u8],
    user_src: u64,
    len: usize,
) -> Result<usize, KernelError> {
    if kernel_dst.len() < len {
        return Err(KernelError::Fault);
    }
    // SAFETY: host-test 无页表硬件模型；调用方已校验用户区间与目标切片长度.
    unsafe {
        core::ptr::copy_nonoverlapping(user_src as *const u8, kernel_dst.as_mut_ptr(), len);
    }
    Ok(len)
}

/// host-test：把内核切片内容拷入已通过用户区间判据的目标内存.
pub(super) fn host_copy_to_user(
    user_dst: u64,
    kernel_src: &[u8],
    len: usize,
) -> Result<usize, KernelError> {
    if kernel_src.len() < len {
        return Err(KernelError::Fault);
    }
    // SAFETY: host-test 无页表硬件模型；调用方已校验用户区间与源切片长度.
    unsafe {
        core::ptr::copy_nonoverlapping(kernel_src.as_ptr(), user_dst as *mut u8, len);
    }
    Ok(len)
}
