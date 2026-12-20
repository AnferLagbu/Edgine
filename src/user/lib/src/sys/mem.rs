//! 模块 `mem`。

use super::{SYS_MMAP, SYS_MSYNC, SYS_MUNMAP, arg_bits, sys2, sys3, sys6};

/// `mmap(addr, len, prot, flags, fd, offset)` — 成功返映射地址 (>0), 失败返 `-Errno`.
///
/// 匿名堆映射取 `addr=0` (内核自动选空闲区间) / `fd=-1` / `offset=0` /
/// `MAP_PRIVATE | MAP_ANONYMOUS`. 返回地址页对齐.
#[must_use]
pub fn mmap(addr: u64, len: u64, prot: i32, flags: i32, fd: i32, offset: i64) -> i64 {
    // SAFETY: S 类 — 六参全是数值: addr 是请求的虚拟地址值 (0 = 由内核选区间),
    // len / prot / flags / fd / offset 同为数值, 本层不解引用任何指针; 映射由
    // 内核页表机制建立, 返回的地址值才是后续访问的依据.
    unsafe {
        sys6(
            SYS_MMAP,
            addr,
            len,
            arg_bits(i64::from(prot)),
            arg_bits(i64::from(flags)),
            arg_bits(i64::from(fd)),
            arg_bits(offset),
        )
    }
}

/// `munmap(addr, len)` — 解除映射, 成功返 0, 失败返 `-Errno`.
#[must_use]
pub fn munmap(addr: u64, len: u64) -> i64 {
    // SAFETY: S 类 — addr / len 是先前 mmap 返回的区间数值, 本层不解引用;
    // 内核按该数值区间解除页表映射.
    unsafe { sys2(SYS_MUNMAP, addr, len) }
}

/// `msync(addr, len, flags)` — 把共享文件映射的脏页写回文件, 成功返 0.
#[must_use]
pub fn msync(addr: u64, len: u64, flags: i32) -> i64 {
    // SAFETY: S 类 — addr / len / flags 全是数值; 本层不解引用用户内存,
    // 内核只遍历该进程 VMA 并把 Page Cache 页写回文件.
    unsafe { sys3(SYS_MSYNC, addr, len, arg_bits(i64::from(flags))) }
}
