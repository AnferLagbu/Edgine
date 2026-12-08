//! `select` / `pselect6` — `fd_set` 位图与 poll 等待核心之间的桥
//!
//! LC-0-c 之前 `SYS_SELECT` 与 `SYS_POLL` 共用 poll 的参数布局 (nfds 被当成
//! `pollfd` 数组长度, 三个 `fd_set*` 被当成 fd 数组指针), 参数被错读; `SYS_PSELECT6`
//! 连 dispatch 臂都没有. 本模块按 Linux ABI 解析:
//!
//! - `select(nfds, readfds, writefds, exceptfds, timeval*)`
//! - `pselect6(nfds, readfds, writefds, exceptfds, timespec*, {sigset_t*, size_t}*)`
//!
//! 三组 `fd_set` 先把位图按 fd 聚合成一条 `pollfd` 列表 (同一 fd 在多个集合中
//! 只登记一项, 事件位取并集), 再交给 `poll_wait::wait_for_events` 的同一等待核心;
//! 返回前把 `revents` 映回三个集合的位图并就地清零未就绪位.

use alloc::vec::Vec;

use crate::functions::fs::poll_wait::{self, PollFd};
use crate::functions::fs::{OPEN_FILE_TABLE, PollEvents, vfs_get_fd_handle};
use crate::functions::intcast::{
    low_i32_from_usize, low_u32_from_usize, u64_from_usize, usize_from_i32,
};
use crate::privileged::syscall::Errno;

/// 单次 `select`/`pselect6` 的 `nfds` 上限 (`FD_SETSIZE`, 超出 `EINVAL`).
pub const MAX_SELECT_FDS: i32 = 1024;

/// `fd_set` 的位数 (128 字节) — 与 `FD_SETSIZE` 同源.
const FD_SET_BITS: usize = 1024;

/// `struct timeval` (select 超时, LP64 两个 64 位字段).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeVal {
    /// 秒
    sec: i64,
    /// 微秒 (`< 1_000_000`)
    usec: i64,
}

/// `struct timespec` (pselect6 超时, LP64 两个 64 位字段).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct TimeSpec {
    /// 秒
    sec: i64,
    /// 纳秒 (`< 1_000_000_000`)
    nsec: i64,
}

/// `pselect6` 第 6 参指向的二元组 `{ sigset_t *ss; size_t ss_len; }`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SigMaskArg {
    /// 信号掩码指针 (0 = 不替换)
    ptr: u64,
    /// 掩码字节数 (必须为 8)
    len: u64,
}

/// 一个 `fd_set` 的用户地址 + 已读入的字 (按 `nfds` 截断).
struct FdSet {
    /// 用户地址 (`0` = 空集合, 不读不写)
    ptr: u64,
    /// 位图字 (小端, 第 i 位 = fd i)
    words: Vec<u64>,
}

impl FdSet {
    /// 读入用户 `fd_set`; `ptr == 0` 视为空集合.
    fn read(ptr: u64, nfds: usize) -> Result<Self, Errno> {
        let len = nfds.div_ceil(64);
        let mut words = alloc::vec![0u64; len];
        if ptr != 0 {
            for (index, word) in words.iter_mut().enumerate() {
                let addr = ptr + u64_from_usize(index) * 8;
                if !crate::privileged::syscall::api::read_struct_from_user(addr, word) {
                    return Err(Errno::Efault);
                }
            }
            // 尾字 `nfds` 之后的位不参与判定 (Linux 同样忽略), 清零避免误判.
            let tail = nfds % 64;
            if tail != 0
                && let Some(last) = words.last_mut()
            {
                *last &= (1u64 << low_u32_from_usize(tail)) - 1;
            }
        }
        Ok(Self { ptr, words })
    }

    /// 第 `fd` 位是否置位.
    fn get(&self, fd: usize) -> bool {
        self.words
            .get(fd / 64)
            .is_some_and(|word| (word >> low_u32_from_usize(fd % 64)) & 1 == 1)
    }

    /// 第 `fd` 位置 1 / 清 0 (越界忽略).
    fn set(&mut self, fd: usize, value: bool) {
        let Some(word) = self.words.get_mut(fd / 64) else {
            return;
        };
        let mask = 1u64 << low_u32_from_usize(fd % 64);
        if value {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    /// 把位图写回用户 (`ptr == 0` 时无操作).
    fn write_back(&self) -> Result<(), Errno> {
        if self.ptr == 0 {
            return Ok(());
        }
        for (index, word) in self.words.iter().enumerate() {
            let addr = self.ptr + u64_from_usize(index) * 8;
            if !crate::privileged::syscall::api::write_struct_to_user(addr, word) {
                return Err(Errno::Efault);
            }
        }
        Ok(())
    }
}

/// 就绪位在三个集合中的归类: `readfds` 只看可读类, 依次类推.
///
/// `POLLERR`/`POLLHUP`/`POLLNVAL` 是"总是报告"类, 出现在所有已请求集合中
/// (POSIX: 错误与挂断条件对三组集合都算就绪).
const READY_FOR_READ: i16 = PollEvents::IN.bits()
    | PollEvents::ERR.bits()
    | PollEvents::HUP.bits()
    | PollEvents::NVAL.bits();
/// `writefds` 的就绪判据.
const READY_FOR_WRITE: i16 =
    PollEvents::OUT.bits() | PollEvents::ERR.bits() | PollEvents::HUP.bits();
/// `exceptfds` 的就绪判据 (`POLLPRI` 是异常条件的正式位).
const READY_FOR_EXCEPT: i16 =
    PollEvents::PRI.bits() | PollEvents::ERR.bits() | PollEvents::HUP.bits();

/// `select` — 等待三组 fd 集合就绪.
///
/// `timeout_ptr` 为空表示无限等待; `{0,0}` 表示只扫一遍.
///
/// # Errors
///
/// - `nfds` 不在 `0..=1024` → `EINVAL`
/// - `timeval` 负值或 `usec >= 1_000_000` → `EINVAL`
/// - 集合中出现无效 fd → `EBADF` (POSIX, 与 `poll` 的 `POLLNVAL` 不同)
/// - 用户内存不可读/不可写 → `EFAULT`; 等待被未屏蔽信号打断 → `EINTR`
#[must_use]
pub fn select_syscall(
    nfds: i32,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout_ptr: u64,
) -> i64 {
    let timeout_ms = match read_timeval(timeout_ptr) {
        Ok(value) => value,
        Err(errno) => return errno.as_ret(),
    };
    match select_common(nfds, readfds, writefds, exceptfds, timeout_ms) {
        Ok(count) => i64::from(count),
        Err(errno) => errno.as_ret(),
    }
}

/// `pselect6` — `select` + `timespec` 超时 + 等待期临时信号掩码.
///
/// 第 6 参不是掩码本体, 而是 `{sigset_t *ss; size_t ss_len;} *` 二元组
/// (与 `ppoll` 直接传掩码指针不同). `ss == NULL` 时不替换屏蔽字.
///
/// # Errors
///
/// 继承 [`select_syscall`] 的校验, 另加:
/// - `timespec` 负值或 `nsec >= 1_000_000_000` → `EINVAL`
/// - 二元组不可读 → `EFAULT`; `ss != NULL && ss_len != 8` → `EINVAL`
#[must_use]
pub fn pselect6_syscall(
    nfds: i32,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout_ptr: u64,
    sigmask_arg_ptr: u64,
) -> i64 {
    let timeout_ms = match read_timespec(timeout_ptr) {
        Ok(value) => value,
        Err(errno) => return errno.as_ret(),
    };

    let mut arg = SigMaskArg::default();
    if sigmask_arg_ptr != 0
        && !crate::privileged::syscall::api::read_struct_from_user(sigmask_arg_ptr, &mut arg)
    {
        return Errno::Efault.as_ret();
    }
    if arg.ptr != 0 && arg.len != u64_from_usize(core::mem::size_of::<u64>()) {
        return Errno::Einval.as_ret();
    }

    match crate::functions::proc::signal::with_temporary_sigmask(arg.ptr, arg.len, || {
        select_common(nfds, readfds, writefds, exceptfds, timeout_ms)
    }) {
        Ok(count) => i64::from(count),
        Err(errno) => errno.as_ret(),
    }
}

/// 三组集合的公共等待路径: 聚合 → 等待核心 → 位图写回.
fn select_common(
    nfds: i32,
    readfds: u64,
    writefds: u64,
    exceptfds: u64,
    timeout_ms: i32,
) -> Result<i32, Errno> {
    if !(0..=MAX_SELECT_FDS).contains(&nfds) {
        return Err(Errno::Einval);
    }
    let count_fds = usize_from_i32(nfds);
    debug_assert!(count_fds <= FD_SET_BITS);

    let mut read_set = FdSet::read(readfds, count_fds)?;
    let mut write_set = FdSet::read(writefds, count_fds)?;
    let mut except_set = FdSet::read(exceptfds, count_fds)?;

    if count_fds == 0 {
        return poll_wait::sleep_for_timeout(timeout_ms);
    }

    // 同一 fd 在多个集合中只聚合一项: 事件位取并集, 返回时再按位拆回各集合.
    let mut entries: Vec<PollFd> = Vec::new();
    for fd in 0..count_fds {
        let mut events = 0i16;
        if read_set.get(fd) {
            events |= PollEvents::IN.bits();
        }
        if write_set.get(fd) {
            events |= PollEvents::OUT.bits();
        }
        if except_set.get(fd) {
            events |= PollEvents::PRI.bits();
        }
        if events == 0 {
            continue;
        }
        // POSIX select: 集合中出现无效 fd 整调用失败 EBADF (不报 NVAL).
        if vfs_get_fd_handle(fd).is_none() {
            return Err(Errno::Ebadf);
        }
        entries.push(PollFd {
            fd: low_i32_from_usize(fd),
            events,
            revents: 0,
        });
    }

    if entries.is_empty() {
        return poll_wait::sleep_for_timeout(timeout_ms);
    }

    let register_fds: Vec<i32> = entries.iter().map(|entry| entry.fd).collect();

    let mut scan = || -> Result<i32, Errno> {
        let mut ready = 0i32;
        for entry in &mut entries {
            entry.revents = eval_fd(entry.fd, entry.events);
            if entry.revents != 0 {
                ready += 1;
            }
        }
        Ok(ready)
    };
    let mut register = |pid: u32| poll_wait::register_poll_fds(&register_fds, pid);

    match poll_wait::wait_for_events(timeout_ms, true, &mut scan, &mut register) {
        Ok(_) => {}
        Err(errno) => return Err(errno),
    }

    // 位图写回: 就绪位保留, 未就绪位就地清零; 返回值按"每个集合每个就绪 fd"计数
    // (同一 fd 同时读/写就绪时计 2, 与 Linux 口径一致).
    let mut ready_count = 0i32;
    for entry in &entries {
        let revents = entry.revents;
        if entry.events & PollEvents::IN.bits() != 0 {
            let keep = revents & READY_FOR_READ != 0;
            read_set.set(usize_from_i32(entry.fd), keep);
            if keep {
                ready_count += 1;
            }
        }
        if entry.events & PollEvents::OUT.bits() != 0 {
            let keep = revents & READY_FOR_WRITE != 0;
            write_set.set(usize_from_i32(entry.fd), keep);
            if keep {
                ready_count += 1;
            }
        }
        if entry.events & PollEvents::PRI.bits() != 0 {
            let keep = revents & READY_FOR_EXCEPT != 0;
            except_set.set(usize_from_i32(entry.fd), keep);
            if keep {
                ready_count += 1;
            }
        }
    }

    read_set.write_back()?;
    write_set.write_back()?;
    except_set.write_back()?;
    Ok(ready_count)
}

/// 求值单个 fd 的 `revents` (调用方已校验过 fd 有效).
fn eval_fd(fd: i32, events: i16) -> i16 {
    let Some(handle_id) = vfs_get_fd_handle(usize_from_i32(fd)) else {
        return PollEvents::NVAL.bits();
    };
    let requested = PollEvents::from_bits_truncate(events);
    OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| open_file.file().poll(requested))
        .map_or(0, |events| events.bits())
}

/// 读 `timeval` 并折成毫秒; `NULL` → `-1` (无限等待).
fn read_timeval(ptr: u64) -> Result<i32, Errno> {
    if ptr == 0 {
        return Ok(-1);
    }
    let mut value = TimeVal::default();
    if !crate::privileged::syscall::api::read_struct_from_user(ptr, &mut value) {
        return Err(Errno::Efault);
    }
    timeout_ms_from_parts(value.sec, value.usec, 1_000_000)
}

/// 读 `timespec` 并折成毫秒; `NULL` → `-1` (无限等待).
fn read_timespec(ptr: u64) -> Result<i32, Errno> {
    if ptr == 0 {
        return Ok(-1);
    }
    let mut value = TimeSpec::default();
    if !crate::privileged::syscall::api::read_struct_from_user(ptr, &mut value) {
        return Err(Errno::Efault);
    }
    timeout_ms_from_parts(value.sec, value.nsec, 1_000_000_000)
}

/// `{sec, frac}` 折毫秒: 分值向上取整, 负值非法, 溢出饱和到 `i32::MAX`.
fn timeout_ms_from_parts(sec: i64, frac: i64, unit_per_sec: i64) -> Result<i32, Errno> {
    if sec < 0 || frac < 0 || frac >= unit_per_sec {
        return Err(Errno::Einval);
    }
    if sec == 0 && frac == 0 {
        return Ok(0);
    }
    let per_ms = unit_per_sec / 1000;
    let ms = sec
        .saturating_mul(1000)
        .saturating_add((frac + per_ms - 1) / per_ms);
    Ok(i32::try_from(ms).unwrap_or(i32::MAX))
}

// ============================================================================
// 单元测试 (纯逻辑: 超时折算 / 位图读写)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::{FdSet, READY_FOR_EXCEPT, READY_FOR_READ, READY_FOR_WRITE, timeout_ms_from_parts};
    use crate::functions::fs::PollEvents;
    use crate::privileged::syscall::Errno;

    /// `{sec, frac}` → 毫秒: 分值向上取整, 负值/越界 `EINVAL`, 溢出饱和.
    #[test]
    fn timeout_conversion_rounds_up_and_rejects_invalid() {
        assert_eq!(
            timeout_ms_from_parts(0, 0, 1_000_000),
            Ok(0),
            "零超时=非阻塞"
        );
        assert_eq!(
            timeout_ms_from_parts(0, 1, 1_000_000),
            Ok(1),
            "1us 向上取整"
        );
        assert_eq!(timeout_ms_from_parts(0, 999, 1_000_000), Ok(1));
        assert_eq!(timeout_ms_from_parts(0, 1000, 1_000_000), Ok(1));
        assert_eq!(timeout_ms_from_parts(2, 0, 1_000_000), Ok(2000));
        assert_eq!(
            timeout_ms_from_parts(0, 999_999_999, 1_000_000_000),
            Ok(1000),
            "pselect 纳秒向上取整"
        );
        assert_eq!(
            timeout_ms_from_parts(-1, 0, 1_000_000),
            Err(Errno::Einval),
            "负秒必须拒"
        );
        assert_eq!(
            timeout_ms_from_parts(0, 1_000_000, 1_000_000),
            Err(Errno::Einval),
            "usec 越界必须拒"
        );
        assert_eq!(
            timeout_ms_from_parts(i64::MAX, 0, 1_000_000),
            Ok(i32::MAX),
            "溢出饱和而非回绕"
        );
    }

    /// 位图读写: 跨字边界正确, 越界写忽略.
    #[test]
    fn fd_set_bit_round_trip() {
        let mut set = FdSet {
            ptr: 0,
            words: alloc::vec![0u64; 2],
        };
        assert!(!set.get(65));
        set.set(65, true);
        assert!(set.get(65));
        assert!(!set.get(64), "邻位不得被牵连");
        set.set(65, false);
        assert!(!set.get(65));
        set.set(200, true); // 越界: 忽略, 不 panic
        assert!(!set.get(200));
    }

    /// `POLLERR`/`POLLHUP` 必须同时算三个集合就绪; `POLLPRI` 只算 exceptfds.
    #[test]
    fn ready_masks_classify_stream_conditions() {
        let err = PollEvents::ERR.bits();
        let hup = PollEvents::HUP.bits();
        assert!(err & READY_FOR_READ != 0);
        assert!(err & READY_FOR_WRITE != 0);
        assert!(err & READY_FOR_EXCEPT != 0);
        assert!(hup & READY_FOR_READ != 0);
        assert!(hup & READY_FOR_WRITE != 0);
        assert!(hup & READY_FOR_EXCEPT != 0);

        let pri = PollEvents::PRI.bits();
        assert!(pri & READY_FOR_EXCEPT != 0);
        assert!(pri & READY_FOR_READ == 0);
        assert!(pri & READY_FOR_WRITE == 0);

        let input = PollEvents::IN.bits();
        assert!(input & READY_FOR_READ != 0);
        assert!(input & READY_FOR_WRITE == 0);
    }
}
