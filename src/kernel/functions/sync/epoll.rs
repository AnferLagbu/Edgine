#![deny(unsafe_code)]
//! epoll — functions 层安全代理
//!
//! 为 epoll 系统调用提供参数验证和类型安全封装:
//! - `epoll_create_syscall`: 验证 size > 0
//! - `epoll_ctl_syscall`: 验证 op 有效, fd 非负
//! - `epoll_wait_syscall`: 验证 maxevents > 0
//!
//! ## 安全边界
//!
//! - functions 层验证标量参数 (size/op/fd/maxevents)
//! - 用户态地址 (`u64`) 委托给 privileged 层, 由 `userptr` 安全代理读写
//!   (地址合法性由 syscall 入口 `check_user_ptr` 保证)

use crate::privileged::syscall::Errno;

/// `epoll_create` 安全代理
///
/// 验证: size > 0
///
/// # Errors
///
/// - `size <= 0` → `EINVAL`
/// - 底层 `sys_epoll_create` 返回负值时转换为对应的 `Errno`
pub fn epoll_create_syscall(size: i32) -> Result<usize, Errno> {
    if size <= 0 {
        return Err(Errno::Einval);
    }
    let ret = crate::privileged::syscall::epoll::sys_epoll_create(size);
    if ret < 0 {
        Err(Errno::from_ret(ret))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(ret))
    }
}

/// `epoll_ctl` 安全代理
///
/// 验证: op 有效 (ADD/DEL/MOD), fd >= 0
///
/// # Errors
///
/// - `op` 不是 ADD/DEL/MOD 之一 → `EINVAL`
/// - `fd < 0` → `EBADF`
/// - ADD/MOD 操作 `event` 为空指针 → `EFAULT`
/// - 底层 `sys_epoll_ctl` 返回负值时转换为对应的 `Errno`
pub fn epoll_ctl_syscall(
    epfd: i64,
    op: i32,
    fd: i32,
    event: u64, // 原始指针, 委托 privileged 处理
) -> Result<usize, Errno> {
    // 验证 op
    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLL_CTL_DEL: i32 = 2;
    const EPOLL_CTL_MOD: i32 = 3;
    if op != EPOLL_CTL_ADD && op != EPOLL_CTL_DEL && op != EPOLL_CTL_MOD {
        return Err(Errno::Einval);
    }
    // 验证 fd
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    // DEL 操作允许 event 为 null
    if op == EPOLL_CTL_DEL && event == 0 {
        let ret = crate::privileged::syscall::epoll::sys_epoll_ctl(epfd, op, fd, 0);
        return if ret < 0 {
            Err(Errno::from_ret(ret))
        } else {
            Ok(0)
        };
    }
    // ADD/MOD: event 必须非 null
    if event == 0 {
        return Err(Errno::Efault);
    }
    let ret = crate::privileged::syscall::epoll::sys_epoll_ctl(epfd, op, fd, event);
    if ret < 0 {
        Err(Errno::from_ret(ret))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(ret))
    }
}

/// `epoll_wait` 安全代理
///
/// 验证: maxevents > 0
///
/// # Errors
///
/// - `maxevents <= 0` → `EINVAL`
/// - `events` 为空指针 → `EFAULT`
/// - 底层 `sys_epoll_wait` 返回负值时转换为对应的 `Errno`
pub fn epoll_wait_syscall(
    epfd: i64,
    events: u64, // 原始指针, 委托 privileged 处理
    maxevents: i32,
    timeout: i32,
) -> Result<usize, Errno> {
    if maxevents <= 0 {
        return Err(Errno::Einval);
    }
    if events == 0 {
        return Err(Errno::Efault);
    }
    let ret = crate::privileged::syscall::epoll::sys_epoll_wait(epfd, events, maxevents, timeout);
    if ret < 0 {
        Err(Errno::from_ret(ret))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(ret))
    }
}

/// `epoll_pwait` 安全代理 (T1 G5 实装)
///
/// `epoll_wait` + 临时信号屏蔽字 (Linux ABI 第 5/6 参数 `sigmask`/`sigsetsize`):
/// 等待期间替换屏蔽字, 返回前恢复原值 (见
/// `functions::proc::signal::with_temporary_sigmask`).
///
/// # Errors
///
/// - 继承 [`epoll_wait_syscall`] 的校验结果 (`maxevents <= 0` → `EINVAL`,
///   `events` 为空指针 → `EFAULT`)
/// - `sigsetsize != 8` → `EINVAL`; `sigmask` 用户内存不可读 → `EFAULT`
pub fn epoll_pwait_syscall(
    epfd: i64,
    events: u64, // 原始指针, 委托 privileged 处理
    maxevents: i32,
    timeout: i32,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> Result<usize, Errno> {
    crate::functions::proc::signal::with_temporary_sigmask(sigmask_ptr, sigsetsize, || {
        epoll_wait_syscall(epfd, events, maxevents, timeout)
    })
}

/// `epoll_pwait2` 安全代理 — 纳秒超时的 `epoll_pwait`.
///
/// SIMPLIFIED: 底层等待仍以毫秒为粒度, 纳秒 timeout 向上取整到 1 ms;
/// 亚毫秒精度不宣称; 需要真实亚毫秒精度时扩展底层等待入口.
/// `timeout_ptr == 0` 表示无限等待, `tv_sec == -1 && tv_nsec == 0` 也按无限等待处理.
///
/// # Errors
///
/// - `tv_nsec` 不在 `0..1_000_000_000` → `EINVAL`
/// - 负 `tv_sec`（除 -1 无限等待）→ `EINVAL`
/// - `timeout_ptr` / `sigmask_ptr` 用户内存不可读 → `EFAULT`
/// - 其余错误继承 [`epoll_pwait_syscall`].
pub fn epoll_pwait2_syscall(
    epfd: i64,
    events: u64,
    maxevents: i32,
    timeout_ptr: u64,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> Result<usize, Errno> {
    let timeout_ms = if timeout_ptr == 0 {
        -1
    } else {
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Timespec {
            tv_sec: i64,
            tv_nsec: i64,
        }
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        if !crate::privileged::syscall::api::read_struct_from_user(timeout_ptr, &mut ts) {
            return Err(Errno::Efault);
        }
        if ts.tv_sec == -1 && ts.tv_nsec == 0 {
            -1
        } else {
            if ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
                return Err(Errno::Einval);
            }
            let ms = ts
                .tv_sec
                .saturating_mul(1000)
                .saturating_add((ts.tv_nsec + 999_999) / 1_000_000);
            i32::try_from(ms).unwrap_or(i32::MAX)
        }
    };
    epoll_pwait_syscall(epfd, events, maxevents, timeout_ms, sigmask_ptr, sigsetsize)
}

// ============================================================================
// 单元测试 (DECISION-080 双轨: 纯逻辑测试归源侧 #[cfg(test)])
// ============================================================================

#[cfg(test)]
mod tests {
    use super::{epoll_pwait_syscall, epoll_pwait2_syscall};
    use crate::privileged::syscall::Errno;

    /// 越界用户指针 (`>= USER_ADDR_MAX`): 被 `check_user_buf` 拒绝而非解引用
    const BAD_USER_PTR: u64 = 0x8000_0000_0000_0000;

    /// `epoll_pwait` 参数校验与 `epoll_wait` 委托 (sigmask == NULL)
    #[test]
    fn test_epoll_pwait_validation() {
        // maxevents <= 0 → EINVAL (委托 epoll_wait 校验)
        match epoll_pwait_syscall(-1, 0x1000, 0, 0, 0, 0) {
            Err(Errno::Einval) => {}
            _ => panic!("maxevents=0 应返回 EINVAL"),
        }
        // maxevents 合法 + epfd 非法 → EINVAL (privileged 层 epfd <= 0)
        match epoll_pwait_syscall(-1, 0x1000, 1, 0, 0, 0) {
            Err(Errno::Einval) => {}
            _ => panic!("epfd<0 应返回 EINVAL"),
        }
        // sigmask 越界指针 → 错误先于等待返回
        assert!(
            epoll_pwait_syscall(-1, 0x1000, 1, 0, BAD_USER_PTR, 8).is_err(),
            "非法 sigmask 指针应返回错误"
        );
    }

    /// `epoll_pwait2`: NULL timeout 走无限等待委托; 不可读 timeout 必须 EFAULT.
    #[test]
    fn test_epoll_pwait2_validation() {
        // maxevents=0 由 epoll_wait 先判 EINVAL.
        match epoll_pwait2_syscall(-1, 0x1000, 0, 0, 0, 0) {
            Err(Errno::Einval) => {}
            _ => panic!("maxevents=0 应返回 EINVAL"),
        }
        // timeout 指针越界, 必须在读 timespec 前失败.
        assert!(
            epoll_pwait2_syscall(-1, 0x1000, 1, BAD_USER_PTR, 0, 0).is_err(),
            "非法 timeout 指针应返回错误"
        );
    }
}
