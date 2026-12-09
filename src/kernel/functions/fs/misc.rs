#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。所有 unsafe 操作已委托至 privileged API。
//! rename / sync / fsync / time 系统调用 — functions 层安全代理
//!
//! ## 职责
//!
//! - 0 unsafe, 纯类型安全
//! - 委托 `privileged/fs/vfs::api` 完成
//! - rename 需校验两个路径指针
//! - time 需校验 buf 长度 (8 字节)

use crate::functions::fs::api as fw;
use crate::privileged::proc::api as proc_fw;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

// ============================================================================
// rename
// ============================================================================

use super::authorize;
use super::subject;
use super::vfs_types::SubjectId;
/// rename(oldpath, newpath) — 重命名/移动文件
///
/// # Errors
/// 当任一路径指针为空或不在用户可访问范围内时返回 `EFAULT`;
/// 当 `oldpath` 与 `newpath` 相同时返回 `EINVAL`;
/// 其余错误 (如源不存在、无权限等) 以对应的 `Errno` 返回.
pub fn rename_syscall(oldpath_ptr: u64, newpath_ptr: u64) -> Result<usize, Errno> {
    if oldpath_ptr == 0 || newpath_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(oldpath_ptr) {
        return Err(Errno::Efault);
    }
    if !api::validate_user_ptr(newpath_ptr) {
        return Err(Errno::Efault);
    }
    if oldpath_ptr == newpath_ptr {
        return Err(Errno::Einval);
    }
    let pwm = current_pwm();
    let oldpath = fw::copy_user_cstr(oldpath_ptr)?;
    let newpath = fw::copy_user_cstr(newpath_ptr)?;
    let r = fw::vfs_rename(oldpath.as_ptr(), newpath.as_ptr(), pwm);
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

/// renameat2(olddirfd, oldpath, newdirfd, newpath, flags) — 带 flags 的 rename.
///
/// SIMPLIFIED: 仅支持 `flags == 0`（等价 renameat）; `RENAME_NOREPLACE` /
/// `RENAME_EXCHANGE` / `RENAME_WHITEOUT` 未接线, 非零 flags 返回 `ENOTSUP`;
/// `olddirfd/newdirfd` 暂不参与路径解析（与现有 `renameat` 同一限制）, 需要时扩展 VFS 入口.
///
/// # Errors
/// - `flags != 0` → `ENOTSUP`
/// - 其余错误与 [`rename_syscall`] 相同.
pub fn renameat2_syscall(
    _olddirfd: i32,
    oldpath_ptr: u64,
    _newdirfd: i32,
    newpath_ptr: u64,
    flags: i32,
) -> Result<usize, Errno> {
    if flags != 0 {
        return Err(Errno::Enotsup);
    }
    rename_syscall(oldpath_ptr, newpath_ptr)
}

// ============================================================================
// sync / fsync
// ============================================================================

/// `sync()` — 将所有挂载文件系统的缓存写回
///
/// # Errors
/// 当底层同步失败时以对应的 `Errno` 返回.
pub fn sync_syscall() -> Result<usize, Errno> {
    let r = fw::vfs_sync();
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

/// fsync(fd) — 将指定 fd 的数据写回
///
/// # Errors
/// 当 `fd` 为负数时返回 `EBADF`; 当底层同步失败时以对应的 `Errno` 返回.
pub fn fsync_syscall(fd: i32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    // Framekernel 简化: vfs_sync() 同步所有 FS, fsync 等同 sync.
    let r = fw::vfs_sync();
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

// ============================================================================
// time
// ============================================================================

/// time(tloc) — 返回自 Epoch 起的秒数
///
/// 与 `gettimeofday`/`CLOCK_REALTIME` 共用 `wall_clock_ns()`，不再返回裸
/// `get_ticks()`（后者是毫秒计数，会让 glibc `time()` 比墙钟快 1000 倍）。
///
/// # Errors
/// 当 `tloc_ptr` 非空但越界或写入用户空间失败时返回 `EFAULT`.
pub fn time_syscall(tloc_ptr: u64) -> Result<usize, Errno> {
    let seconds = crate::functions::timer::clock::wall_clock_seconds();
    if tloc_ptr != 0 {
        if !api::validate_user_buf(tloc_ptr, 8) {
            return Err(Errno::Efault);
        }
        if !api::write_u64_to_user(tloc_ptr, seconds) {
            return Err(Errno::Efault);
        }
    }
    Ok(crate::functions::intcast::usize_from_u64(seconds))
}

// ============================================================================
// fchown
// ============================================================================

/// fchown(fd, owner, group) — 按 fd 修改文件所有者
///
/// # Errors
/// 当 `fd` 为负数时返回 `EBADF`; 当进程缺少 FS 域 `FS_CAP_CHOWN` 能力时
/// 返回 `EPERM`; 其余错误 (如无权限等) 以对应的 `Errno` 返回.
pub fn fchown_syscall(fd: i32, owner: u64, group: u64) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let pwm = current_pwm();
    // B06-PRE-002: 前置 FS 域 CHOWN 能力校验 — 属主/属组变更是身份安全关键操作,
    // 由专用能力位门控 (与 access/open 路径的 pwm_has_capability 语义一致).
    if !authorize::has_fs_capability(SubjectId::new(pwm), authorize::FS_CAP_CHOWN) {
        return Err(Errno::Eperm);
    }
    let r = fw::vfs_fchown(fd.cast_unsigned(), owner, group, pwm);
    if r < 0 {
        Err(Errno::from_ret(i64::from(r)))
    } else {
        Ok(0)
    }
}

// ============================================================================
// times / getitimer / setitimer / alarm — 完整 POSIX 实现
// ============================================================================

/// tms 结构体 (POSIX): u64 utime, stime, cutime, cstime
#[repr(C)]
#[derive(Copy, Clone)]
struct Tms {
    utime: u64,
    stime: u64,
    cutime: u64,
    cstime: u64,
}

impl Tms {}

/// itimerval 结构体 (POSIX): {`it_interval`, `it_value`} 各为 {`tv_sec`, `tv_usec`}
#[repr(C)]
#[derive(Copy, Clone)]
struct Timeval {
    tv_sec: u64,
    tv_usec: u64,
}

/// `Timeval` ↔ 纳秒 换算因子 (`tv_usec` 为微秒)
const NS_PER_SEC: u64 = 1_000_000_000;
const NS_PER_USEC: u64 = 1_000;

impl Timeval {
    /// 纳秒 → `timeval` (微秒位向下取整, 与 POSIX `timeval` 精度一致)
    const fn from_ns(ns: u64) -> Self {
        Self {
            tv_sec: ns / NS_PER_SEC,
            tv_usec: (ns % NS_PER_SEC) / NS_PER_USEC,
        }
    }
    /// `timeval` → 纳秒 (`Timeval` 是 `Copy` 的 16 字节标量对, 按值传)
    fn to_ns(self) -> u64 {
        self.tv_sec
            .saturating_mul(NS_PER_SEC)
            .saturating_add(self.tv_usec.saturating_mul(NS_PER_USEC))
    }
    const fn zero() -> Self {
        Self {
            tv_sec: 0,
            tv_usec: 0,
        }
    }
}

#[repr(C)]
#[derive(Copy, Clone)]
struct Itimerval {
    it_interval: Timeval,
    it_value: Timeval,
}

impl Itimerval {
    const fn zero() -> Self {
        Self {
            it_interval: Timeval::zero(),
            it_value: Timeval::zero(),
        }
    }
}

/// times(buf) — 读取当前进程 user/sys 时间与子进程时间.
///
/// 真实实现: 通过 `privileged/proc/api::proc_get_times` 读取已累计的 jiffies,
/// 写入用户态 tms 结构体 (16 字节, cutime/cstime 暂为 0 因 Framekernel 暂未实现
/// 父进程对已退出子进程的 wait 回收统计, 但接口形状完整).
///
/// # Errors
/// 当 `buf_ptr` 非空但越界、底层读取失败或写入用户空间失败时返回 `EFAULT`.
pub fn times_syscall(buf_ptr: u64) -> Result<usize, Errno> {
    if buf_ptr != 0 && !api::validate_user_buf(buf_ptr, 16) {
        return Err(Errno::Efault);
    }
    let pid = current_pid();
    let mut utime: u64 = 0;
    let mut stime: u64 = 0;
    let r = proc_fw::proc_get_times(pid, &mut utime, &mut stime);
    if r < 0 {
        return Err(Errno::Efault);
    }
    let tms = Tms {
        utime,
        stime,
        cutime: 0,
        cstime: 0,
    };
    if buf_ptr != 0 && !api::write_struct_to_user(buf_ptr, &tms) {
        return Err(Errno::Efault);
    }
    // 实时钟返回值: 不允许依赖真实 wall time, 返 clock_ticks 作为单调值
    Ok(crate::functions::intcast::usize_from_u64(api::get_ticks()))
}

/// getitimer(which, value) — 读取间隔定时器.
/// Framekernel 实现 `ITIMER_REAL` (which==0); VIRTUAL/PROF (which==1/2) 返 ENOSYS;
/// 其他 (which>3) 返 EINVAL.
///
/// 到期时刻由 `privileged::proc::itimer` 的 hrtimer 槽表持有, 本函数只做
/// 纳秒 ↔ `timeval` 的 ABI 换算.
///
/// # Errors
/// 当 `which` 超出 0..=3 范围时返回 `EINVAL`; 当 `value_ptr` 为空或越界时返回 `EFAULT`;
/// 当 `which` 为 `ITIMER_VIRTUAL`/`ITIMER_PROF` 时返回 `ENOSYS`.
pub fn getitimer_syscall(which: i32, value_ptr: u64) -> Result<usize, Errno> {
    if !(0..=3).contains(&which) {
        return Err(Errno::Einval);
    }
    if value_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_buf(value_ptr, core::mem::size_of::<Itimerval>() as u64) {
        return Err(Errno::Efault);
    }
    if which == 0 {
        // ITIMER_REAL
        let pid = current_pid();
        let (remaining_ns, interval_ns) =
            crate::privileged::proc::itimer_real_get(pid).unwrap_or((0, 0));
        let iv = Itimerval {
            it_interval: Timeval::from_ns(interval_ns),
            it_value: Timeval::from_ns(remaining_ns),
        };
        if !api::write_struct_to_user(value_ptr, &iv) {
            return Err(Errno::Efault);
        }
        Ok(0)
    } else {
        // VIRTUAL / PROF 暂未实现
        Err(Errno::Enosys)
    }
}

/// setitimer(which, new, old) — 设置间隔定时器.
/// Framekernel 实现 `ITIMER_REAL` (which==0); 其他返 EINVAL/ENOSYS.
///
/// `it_value == 0` = 撤防 (POSIX 语义); `it_interval > 0` = 周期触发.
/// 与 `alarm(2)` 共享同一 per-pid 槽位 (Linux 语义: 二者互相覆盖).
///
/// # Errors
/// 当 `which` 超出 0..=3 范围时返回 `EINVAL`; 当 `which` 非 0 时返回 `ENOSYS`;
/// 当 `new_ptr` 为空/越界、`old_ptr` 越界、读取/写入用户空间失败时返回 `EFAULT`.
pub fn setitimer_syscall(which: i32, new_ptr: u64, old_ptr: u64) -> Result<usize, Errno> {
    if !(0..=3).contains(&which) {
        return Err(Errno::Einval);
    }
    if which != 0 {
        return Err(Errno::Enosys);
    }
    if new_ptr == 0 {
        return Err(Errno::Efault);
    }
    let itimerval_len = core::mem::size_of::<Itimerval>() as u64;
    if !api::validate_user_buf(new_ptr, itimerval_len) {
        return Err(Errno::Efault);
    }
    if old_ptr != 0 && !api::validate_user_buf(old_ptr, itimerval_len) {
        return Err(Errno::Efault);
    }
    let mut new: Itimerval = Itimerval::zero();
    if !api::read_struct_from_user(new_ptr, &mut new) {
        return Err(Errno::Efault);
    }
    let pid = current_pid();
    let (prev_remaining_ns, prev_interval_ns) = crate::privileged::proc::itimer_real_set(
        pid,
        new.it_value.to_ns(),
        new.it_interval.to_ns(),
    )
    .map_err(|_| Errno::Eio)?;
    if old_ptr != 0 {
        let old_iv = Itimerval {
            it_interval: Timeval::from_ns(prev_interval_ns),
            it_value: Timeval::from_ns(prev_remaining_ns),
        };
        if !api::write_struct_to_user(old_ptr, &old_iv) {
            return Err(Errno::Efault);
        }
    }
    Ok(0)
}

/// alarm(seconds) — 设置 SIGALRM 触发间隔 (秒), 返回旧剩余时间 (秒).
///
/// 真实实现: 等价于 `setitimer(ITIMER_REAL, {value=seconds, interval=0})`,
/// 经 `privileged::proc::itimer` 向 hrtimer 登记纳秒级截止期; 到期时由
/// `itimer_real_callback` (hardirq 上下文) 经 `do_signal_send(SIGALRM)` 投递信号.
#[must_use]
pub fn alarm_syscall(seconds: u32) -> usize {
    let pid = current_pid();
    crate::privileged::proc::itimer_alarm(pid, seconds) as usize
}

// ============================================================================
// 内部辅助
// ============================================================================

/// 取当前进程凭证 (历史硬编码 `TEST_PWM` 路径已弃用)。
fn current_pwm() -> u64 {
    subject::current_raw()
}

fn current_pid() -> u32 {
    proc_fw::process_get_current_pid()
}

#[cfg(test)]
mod dp2_misc_tests {
    use super::renameat2_syscall;
    use crate::privileged::syscall::Errno;

    /// renameat2 的非零 flags 不得静默退化为普通 rename.
    #[test]
    fn renameat2_rejects_unknown_flags() {
        assert!(matches!(
            renameat2_syscall(0, 0, 0, 0, 1),
            Err(Errno::Enotsup)
        ));
    }
}
