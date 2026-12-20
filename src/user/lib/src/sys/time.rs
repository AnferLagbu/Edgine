//! 模块 `time`。

use super::{
    Itimerspec, SYS_CLOCK_GETTIME, SYS_NANOSLEEP, SYS_TIMERFD_CREATE, SYS_TIMERFD_SETTIME,
    Timespec, arg_bits, ret_i32, sys2, sys4,
};

#[must_use]
pub fn nanosleep(req: &Timespec) -> i32 {
    // SAFETY: T 类 — Timespec 是 repr(C) 的两个 i64 (16 字节), 指针由 from_ref
    // 从活借用取得且借用存活至返回; 内核 sys_nanosleep 校验用户地址后
    // read_volatile 只读一个 Timespec, 不写回; 第二参传 0 (rem), 内核忽略它.
    unsafe {
        ret_i32(sys2(
            SYS_NANOSLEEP,
            core::ptr::from_ref::<Timespec>(req) as u64,
            0,
        ))
    }
}

/// `timerfd_create(clockid, flags)` — 创建 timerfd.
#[must_use]
pub fn timerfd_create(clockid: i32, flags: i32) -> i32 {
    // SAFETY: S 类 — clockid/flags 均为数值, 内核只创建自己的 timerfd 对象.
    unsafe {
        ret_i32(sys2(
            SYS_TIMERFD_CREATE,
            arg_bits(i64::from(clockid)),
            arg_bits(i64::from(flags)),
        ))
    }
}

/// `timerfd_settime(fd, flags, new, old)` — 设置 timerfd 到期.
///
/// `old` 为 `None` 时传空指针, 内核不写回旧值.
#[must_use]
pub fn timerfd_settime(fd: i32, flags: i32, new: &Itimerspec, old: Option<&mut Itimerspec>) -> i32 {
    let old_ptr = old.map_or(0, |value| core::ptr::from_mut(value) as u64);
    // SAFETY: T 类 — new/old 指针分别取自活借用与可选活借用; 内核
    // timerfd_settime_syscall 先校验用户区间再读 new、按需写 old, 不越界.
    unsafe {
        ret_i32(sys4(
            SYS_TIMERFD_SETTIME,
            arg_bits(i64::from(fd)),
            arg_bits(i64::from(flags)),
            core::ptr::from_ref(new) as u64,
            old_ptr,
        ))
    }
}

/// `clock_gettime(clk_id, tp)` — 读取指定时钟的时间.
///
/// 失败返回负错误码; 调用方不得把失败当作"时间为 0", 否则时间限界会退化成
/// 永久等待.
#[must_use]
pub fn clock_gettime(clk_id: i32, tp: &mut Timespec) -> i32 {
    // SAFETY: T 类 — tp 是 repr(C) 定长 Timespec, 指针由 from_mut 从活借用取得;
    // 内核 clock_gettime_syscall 经 write_struct_to_user 校验该结构大小的用户
    // 区间后写入, 借用存活至返回; clk_id 是数值不是指针.
    unsafe {
        ret_i32(sys2(
            SYS_CLOCK_GETTIME,
            arg_bits(i64::from(clk_id)),
            core::ptr::from_mut(tp) as u64,
        ))
    }
}
