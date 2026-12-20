#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 内存管理子系统 syscall 分发。

use super::as_ret;
use crate::privileged::syscall::Errno;

/// 内存管理相关系统调用
pub(super) fn dispatch_mm(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_BRK, SYS_GET_MEMPOLICY, SYS_GETCPU, SYS_MADVISE, SYS_MBIND, SYS_MIGRATE_PAGES,
        SYS_MINCORE, SYS_MLOCK, SYS_MLOCKALL, SYS_MMAP, SYS_MPROTECT, SYS_MREMAP, SYS_MSYNC,
        SYS_MUNLOCK, SYS_MUNLOCKALL, SYS_MUNMAP, SYS_SET_MEMPOLICY, SYS_USERFAULTFD,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        // 基础内存管理
        SYS_MPROTECT => as_ret(crate::functions::mm::mprotect::mprotect_syscall(
            a0,
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_BRK => as_ret(crate::functions::mm::brk::brk_syscall(a0)),

        // mmap 系列
        SYS_MMAP => crate::functions::mm::mmap::mmap_syscall_entry(
            a0,
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            crate::functions::intcast::low_i32_from_u64(a4),
            a5,
        ),
        SYS_MUNMAP => crate::functions::mm::mmap::munmap_syscall_entry(a0, a1),
        SYS_MSYNC => crate::functions::mm::mmap::msync_syscall_entry(a0, a1, a2),
        SYS_MREMAP => {
            // mremap (DECISION-J 第十八批: 自 privileged dispatch 迁入, 策略主体本就在 functions)
            use crate::privileged::mm::vma_get_current_mm;
            match vma_get_current_mm() {
                Some(mm) => match i32::try_from(a3) {
                    Ok(flags) => {
                        match crate::functions::mm::mremap::mremap_syscall(mm, a0, a1, a2, flags) {
                            Ok(addr) => crate::functions::intcast::i64_from_usize(addr),
                            Err(e) => e.as_ret(),
                        }
                    }
                    Err(_) => Errno::Einval.as_ret(),
                },
                None => -1,
            }
        }

        // 内存建议与锁定
        SYS_MADVISE => crate::functions::mm::madvise_mlock::sys_madvise(a0, a1, a2),
        SYS_MLOCK => crate::functions::mm::madvise_mlock::sys_mlock(a0, a1),
        SYS_MUNLOCK => crate::functions::mm::madvise_mlock::sys_munlock(a0, a1),
        SYS_MLOCKALL => crate::functions::mm::madvise_mlock::sys_mlockall(a0),
        SYS_MUNLOCKALL => crate::functions::mm::madvise_mlock::sys_munlockall(),
        SYS_MINCORE => crate::functions::mm::madvise_mlock::sys_mincore(a0, a1, a2),

        // NUMA
        // mbind (T1 G4 实装): 地址范围级 NUMA 策略 (VMA 级落地)
        SYS_MBIND => crate::functions::mm::numa::mbind_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            a3,
            a4,
            crate::functions::intcast::low_u32_from_u64(a5),
        ),
        SYS_GET_MEMPOLICY => crate::functions::mm::numa::sys_get_mempolicy(a0, a1, a2, a3, a4),
        SYS_SET_MEMPOLICY => crate::functions::mm::numa::sys_set_mempolicy(a0, a1, a2),
        SYS_MIGRATE_PAGES => crate::functions::mm::numa::sys_migrate_pages(a0, a1, a2, a3),
        SYS_GETCPU => crate::functions::mm::numa::sys_getcpu(a0, a1, a2),

        // userfaultfd (T1 G4 实装): 用户态缺页处理 fd (ioctl/read 由 fd 路由分发)
        SYS_USERFAULTFD => crate::functions::fs::uffd::userfaultfd_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        ),

        _ => return None,
    })
}
