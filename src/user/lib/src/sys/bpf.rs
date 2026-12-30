//! Linux `bpf(2)` 薄封装 — 常量/结构单一权威源 `edgine-abi::bpf`.
//!
//! 用户态探针与内核 `functions::debug::ebpf` 共用同一份 `union bpf_attr`
//! 偏移与命令号定义，避免两侧各写裸数字漂移.

pub use edgine_abi::bpf::*;

use super::{SYS_BPF, ret_i32, sys3};

/// 发起 `bpf(cmd, attr, size)` 系统调用.
///
/// `attr` 必须是已按 [`BPF_ATTR_SIZE`] 布局填充的活缓冲；返回值按 Linux
/// `bpf(2)` 语义为 fd / 0 / `-errno`.
#[must_use]
pub fn bpf_syscall(cmd: u32, attr: &mut [u8]) -> i32 {
    // SAFETY: B 类 — attr 指针与长度同取自调用方活借用，借用到 syscall 返回前
    // 一直存活；本层只把指针/长度搬进寄存器，内核 bpf_syscall 经
    // copy_from_user/copy_to_user 校验用户区间后读写，越界返 -EFAULT.
    unsafe {
        ret_i32(sys3(
            SYS_BPF,
            u64::from(cmd),
            attr.as_mut_ptr() as u64,
            attr.len() as u64,
        ))
    }
}
