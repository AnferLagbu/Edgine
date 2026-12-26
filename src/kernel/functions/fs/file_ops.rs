#![deny(unsafe_code)]
//! 文件操作策略 — ioctl / clock_gettime / poll / chown / truncate / ftruncate / flock
//!
//! 从 privileged/syscall/mod.rs 迁移的策略代码:
//! - ioctl_syscall: 设备 I/O 控制
//! - poll_syscall: 轮询
//! - chown_syscall: 文件属主修改
//! - truncate_syscall / ftruncate_syscall: 文件截断
//! - flock_syscall: BSD 风格文件锁
//!
//! 注: clock_gettime 已迁往 functions::timer::clock (B05-26 时间归位).
//!
//! ## 框内核边界
//! - 100% safe Rust
//! - 通过 privileged 公开 API 访问
//! - 无 unsafe, 无裸指针

use crate::functions::fs::inode::Inode;
use crate::privileged::syscall::Errno;

use super::subject;
const TIOCGWINSZ: u64 = 0x5413;
const TCGETS: u64 = 0x5401;
/// Linux `TIOCGPGRP`: 取前台进程组, 参数是 `pid_t` 用户指针 (写方向).
const TIOCGPGRP: u64 = 0x540F;
/// Linux `TIOCSPGRP`: 设前台进程组, 参数是 `pid_t` 用户指针 (读方向).
const TIOCSPGRP: u64 = 0x5410;
/// Linux `TIOCSCTTY`: 把该终端设为调用者会话的控制终端.
///
/// 参数是整数标志 (0 = 常规, 1 = Linux 的"抢占已有控制终端"), **不是用户指针**
/// —— 因此它必须绕过 `arg == 0 → EINVAL` 的通用前置.
const TIOCSCTTY: u64 = 0x540E;
/// Linux `VT_ACTIVATE`: 参数是目标 VT 编号 (不是用户指针).
const VT_ACTIVATE: u64 = 0x5606;

/// 该 fd 表项指向的终端此刻的 VT; 非终端返回 `None`.
fn terminal_vt(handle: u32) -> Option<u8> {
    crate::functions::fs::OPEN_FILE_TABLE
        .with_file(handle, |of| {
            of.file()
                .as_inode()
                .and_then(crate::functions::fs::inode::Inode::tty_current_vt)
        })
        .flatten()
}

/// 目标进程组是否存在**且与调用者在同一会话**.
///
/// Linux `tiocspgrp` 要求目标组属于调用者的会话; C2a 只钉了"组存在", C2b2 补上
/// 会话维度. `sid == 0` 是引导期 (尚未有任何 `setsid`) 的组, 之间按同会话处理
/// —— 否则 init 与其子组之间的合法前台移交会被判死.
pub(crate) fn process_group_in_session(pgid: u32, sid: u64) -> bool {
    use crate::privileged::proc::process_for_each;
    let mut found = false;
    process_for_each(|proc| {
        if proc.group().pgid() == pgid && proc.group().session_id() == sid {
            found = true;
        }
        !found
    });
    found
}

/// `TIOCSCTTY` — 会话 leader 把该 fd 的终端认作控制终端.
///
/// 参数只接受 0/1 (Linux 只判 `== 1`); 其余值 `EINVAL`, 不猜调用者意图.
/// 抢占语义不实现, 见 `privileged::proc::bind_controlling_terminal`.
#[must_use]
fn tty_ctty_ioctl(handle_id: Option<u32>, arg: u64) -> i64 {
    let Some(vt) = handle_id.and_then(terminal_vt) else {
        return Errno::Enotty.as_ret();
    };
    if arg > 1 {
        return Errno::Einval.as_ret();
    }
    crate::privileged::proc::bind_controlling_terminal(vt, arg == 1)
}

/// `TIOCGPGRP` / `TIOCSPGRP` — 终端前台进程组读写.
///
/// 两路共用的准入顺序是"先判终端, 再判用户指针": 非终端 fd 一律 `ENOTTY`
/// (Linux 的 `tty_ioctl` 前置检查), 指针不可写/不可读再报 `EFAULT`.
#[must_use]
fn tty_pgrp_ioctl(request: u64, handle_id: Option<u32>, arg: u64) -> i64 {
    let Some(vt) = handle_id.and_then(terminal_vt) else {
        return Errno::Enotty.as_ret();
    };
    if !crate::privileged::syscall::api::validate_user_buf(arg, 4) {
        return Errno::Efault.as_ret();
    }
    if request == TIOCGPGRP {
        let Some(fg) = super::io::tty_fg_pgrp(vt) else {
            return Errno::Enotty.as_ret();
        };
        // 未认领 (0) 与 Linux 对齐: 没有前台组就是 EIO, 不返回一个假 pgid.
        if fg == 0 {
            return Errno::Eio.as_ret();
        }
        if !crate::privileged::syscall::api::write_struct_to_user(arg, &fg) {
            return Errno::Efault.as_ret();
        }
        return 0;
    }
    // 后台组改前台 → SIGTTOU + EINTR (Linux `tiocspgrp` 的 tty_check_change).
    if super::io::tty_tostop_gate(vt) {
        return Errno::Eintr.as_ret();
    }
    let mut pgid: u32 = 0;
    if !crate::privileged::syscall::api::read_struct_from_user(arg, &mut pgid) {
        return Errno::Efault.as_ret();
    }
    if pgid == 0 {
        return Errno::Einval.as_ret();
    }
    // 准入: 目标必须是**存在**的进程组, 且属于调用者的会话 (Linux `tiocspgrp`).
    // C2b2 起会话维度不再是"假装不了就不校验": 会话↔终端绑定已落地.
    if !process_group_in_session(pgid, crate::privileged::proc::current_session_id()) {
        return Errno::Esrch.as_ret();
    }
    if crate::privileged::console::vt_set_fg_pgrp(vt, pgid) {
        0
    } else {
        Errno::Einval.as_ret()
    }
}

/// ioctl(fd, request, arg) 策略
///
/// fd 路由: userfaultfd **对象** → `functions::fs::uffd` 的 `UFFDIO_*` 处理;
/// 其余走终端/设备策略.
#[must_use]
pub fn ioctl_syscall(fd: i32, request: u64, arg: u64) -> i64 {
    let handle_id =
        crate::functions::fs::vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd));
    // TIOCSCTTY 的参数是整数标志, 合法值含 0 —— 必须绕过下面 "arg == 0 即非法"
    // 的通用前置, 否则 TIOCSCTTY(fd, 0) 永远 EINVAL.
    if request == TIOCSCTTY {
        return tty_ctty_ioctl(handle_id, arg);
    }
    // DRM ioctl 的 type 字节固定为 'd': SET_MASTER/DROP_MASTER 参数就是 0,
    // 结构指针命令的 0 参数则应交对象层按 EFAULT 判, 不能套用下面的
    // "arg == 0 即非法" 通用前置.
    let request_low = crate::functions::intcast::low_u32_from_u64(request);
    let is_drm_request = ((request_low >> 8) & 0xff) == u32::from(b'd');
    if arg == 0 && !is_drm_request {
        return Errno::Einval.as_ret();
    }
    // VT_ACTIVATE 是 tty 专属 ioctl: 先验证 fd 确实是打开的终端, 再执行.
    // 目标未分配按 Linux 语义返回 ENXIO; 参数是整数编号, 不读用户内存.
    if request == VT_ACTIVATE {
        let Some(handle_id) = handle_id else {
            return Errno::Ebadf.as_ret();
        };
        let is_terminal = crate::functions::fs::OPEN_FILE_TABLE
            .with_file(handle_id, |of| of.file().is_terminal())
            .unwrap_or(false);
        if !is_terminal {
            return Errno::Enotty.as_ret();
        }
        let Ok(target) = u8::try_from(arg) else {
            return Errno::Einval.as_ret();
        };
        if target == 0 || target > crate::privileged::console::vt_capacity() {
            return Errno::Einval.as_ret();
        }
        return if crate::privileged::console::vt_activate(target) {
            0
        } else {
            Errno::Enxio.as_ret()
        };
    }
    // userfaultfd ioctl: 对象类型路由 (Linux 语义: uffd 的 ioctl 只认 UFFDIO_*).
    // 在 OFT 锁外执行, 避免 UFFDIO_COPY / ZEROPAGE 的用户拷贝与页供给落入临界区.
    if let Some((idx, _nonblock)) = super::uffd::resolve_uffd(fd) {
        return super::uffd::ioctl_uffd(idx, request, arg);
    }
    // VFS fd: 交给对象 io_control; 对象未实现 (NotSupported / 无对象) 时
    // 回落终端/默认策略, 保持 stdio 与常规文件既有 ENOTTY 语义.
    if let Some(handle_id) = handle_id {
        let cmd = crate::functions::intcast::low_u32_from_u64(request);
        let arg_usize = crate::functions::intcast::usize_from_u64(arg);
        let outcome = crate::functions::fs::OPEN_FILE_TABLE
            .with_file(handle_id, |of| of.file().io_control(cmd, arg_usize));
        match outcome {
            Some(Ok(ret)) => return crate::functions::intcast::i64_from_usize(ret),
            Some(Err(crate::functions::fs::KernelError::NotSupported)) | None => {}
            Some(Err(e)) => return i64::from(e.as_vfs_ret()),
        }
    }
    match request {
        TIOCGWINSZ => {
            #[repr(C)]
            #[derive(Copy, Clone)]
            struct Winsize {
                row: u16,
                col: u16,
                xpixel: u16,
                ypixel: u16,
            }
            // 用户指针边界先判 (I4): 内核空间地址一律 EFAULT, 不因"这台机器
            // 没有 VT"退化成 ENOTTY, 否则 I4 的契约会随终端有无而漂移.
            let ws_size = u64::try_from(core::mem::size_of::<Winsize>()).unwrap_or(0);
            if !crate::privileged::syscall::api::validate_user_buf(arg, ws_size) {
                return Errno::Efault.as_ret();
            }
            // 几何取自**该终端绑定的 VT**; stdio 旁路 (fd 0/1/2 无表项) 视为
            // 系统控制台, 用 active VT. 都没有就是没有终端 —— 返回 ENOTTY,
            // 不再用 80x25 这种假值让程序按错误宽度排版.
            let bound_vt = handle_id.and_then(|handle| {
                crate::functions::fs::OPEN_FILE_TABLE
                    .with_file(handle, |of| of.file().as_inode().and_then(Inode::tty_vt))
                    .flatten()
            });
            let vt = bound_vt.or_else(crate::privileged::console::active_vt);
            let Some((cols, rows)) = vt.and_then(crate::privileged::console::vt_geometry) else {
                return Errno::Enotty.as_ret();
            };
            let ws = Winsize {
                row: rows,
                col: cols,
                xpixel: 0,
                ypixel: 0,
            };
            if !crate::privileged::syscall::api::write_struct_to_user(arg, &ws) {
                return Errno::Efault.as_ret();
            }
            0
        }
        TIOCGPGRP | TIOCSPGRP => tty_pgrp_ioctl(request, handle_id, arg),
        TCGETS => Errno::Enosys.as_ret(),
        _ => Errno::Enotty.as_ret(),
    }
}

/// poll(fds, nfds, timeout) 策略
///
/// LC-0-a 真实等待语义:
/// - 先单次扫描, 有事件立即返回 (与旧行为一致);
/// - 无事件时把 `(pid, 每个 fd)` 登记进对应唤醒源, 按 `timeout` 入睡
///   (`< 0` 无限, `0` 只扫一遍);
/// - fd 无效报 `POLLNVAL` (POSIX), 不再静默当"未就绪";
/// - 被未屏蔽信号打断返回 `EINTR` (ppoll 的临时掩码由调用方负责恢复).
#[must_use]
pub fn poll_syscall(fds_ptr: u64, nfds: u32, timeout: i32) -> i64 {
    use crate::functions::fs::poll_wait;

    if nfds > poll_wait::MAX_POLL_FDS {
        return Errno::Einval.as_ret();
    }
    if fds_ptr == 0 && nfds != 0 {
        return Errno::Efault.as_ret();
    }
    if nfds == 0 {
        // `poll(NULL, 0, t)` = 纯超时睡眠; 无 fd 可登记, 由等待核心降级轮询.
        return match poll_wait::sleep_for_timeout(timeout) {
            Ok(count) => i64::from(count),
            Err(e) => e.as_ret(),
        };
    }

    let mut scan = move || -> Result<i32, Errno> {
        let mut ready = 0i32;
        for index in 0..nfds {
            let Some(mut pfd) = poll_wait::read_pollfd(fds_ptr, index) else {
                return Err(Errno::Efault);
            };
            pfd.revents = 0;
            if pfd.fd >= 0 {
                // fd 有效性由 per-process fd 表判定 (映射存在即有效, 不存在报 NVAL)
                if let Some(handle_id) = crate::functions::fs::vfs_get_fd_handle(
                    crate::functions::intcast::usize_from_i32(pfd.fd),
                ) {
                    let requested =
                        crate::functions::fs::PollEvents::from_bits_truncate(pfd.events);
                    pfd.revents = crate::functions::fs::OPEN_FILE_TABLE
                        .with_file(handle_id, |of| of.file().poll(requested))
                        .map_or(0, |events| events.bits());
                    if pfd.revents != 0 {
                        ready += 1;
                    }
                } else {
                    pfd.revents = crate::functions::fs::PollEvents::NVAL.bits();
                    ready += 1;
                }
            }
            if !poll_wait::write_pollfd(fds_ptr, index, pfd) {
                return Err(Errno::Efault);
            }
        }
        Ok(ready)
    };

    let has_source = poll_wait::count_wake_sources(fds_ptr, nfds) > 0;
    let mut register = move |pid: u32| poll_wait::register_poll_sources(fds_ptr, nfds, pid);
    match poll_wait::wait_for_events(timeout, has_source, &mut scan, &mut register) {
        Ok(count) => i64::from(count),
        Err(e) => e.as_ret(),
    }
}

/// ppoll(fds, nfds, `tmo_p`, sigmask, sigsetsize) 策略 (T1 G5 实装)
///
/// `poll` + `timespec` 超时 + 临时信号屏蔽字 (Linux ABI):
/// - `tmo_p == NULL` → 无限等待; 非 NULL 时解析 `struct timespec` 并校验
/// - `sigmask != NULL` → 等待期间临时替换屏蔽字, 结束后恢复
///   (`functions::proc::signal::with_temporary_sigmask`)
///
/// 超时值真正生效 (LC-0-a): 折算为毫秒后交给 [`poll_syscall`] 的等待核心,
/// 到点返回 0; 等待期间被未屏蔽信号打断返回 `EINTR`, 掩码由
/// `with_temporary_sigmask` 在闭包退出时无条件恢复.
#[must_use]
pub fn ppoll_syscall(
    fds_ptr: u64,
    nfds: u32,
    tmo_p: u64,
    sigmask_ptr: u64,
    sigsetsize: u64,
) -> i64 {
    /// `struct timespec` 中 `tv_nsec` 合法上界 (半开区间)
    const NSEC_PER_SEC: i64 = 1_000_000_000;

    let mut timeout_ms: i32 = -1;
    if tmo_p != 0 {
        let Some(sec_raw) = crate::privileged::syscall::api::read_u64_from_user(tmo_p) else {
            return Errno::Efault.as_ret();
        };
        let Some(nsec_raw) = crate::privileged::syscall::api::read_u64_from_user(tmo_p + 8) else {
            return Errno::Efault.as_ret();
        };
        if sec_raw > i64::MAX as u64 || nsec_raw > i64::MAX as u64 {
            return Errno::Einval.as_ret();
        }
        let (sec, nsec) = (sec_raw.cast_signed(), nsec_raw.cast_signed());
        if sec < 0 || !(0..NSEC_PER_SEC).contains(&nsec) {
            return Errno::Einval.as_ret();
        }
        // 毫秒向上取整; 超 i32 上限饱和 (Linux 由调用方保证取值范围)
        let ms = sec
            .saturating_mul(1000)
            .saturating_add((nsec + 999_999) / 1_000_000);
        timeout_ms = crate::functions::intcast::low_i32_from_i64(ms.min(i64::from(i32::MAX)));
    }

    match crate::functions::proc::signal::with_temporary_sigmask(sigmask_ptr, sigsetsize, || {
        Ok(poll_syscall(fds_ptr, nfds, timeout_ms))
    }) {
        Ok(ret) => ret,
        Err(e) => e.as_ret(),
    }
}

/// chown(path, uid, gid) 策略
#[must_use]
pub fn chown_syscall(path_ptr: u64, uid: u32, gid: u32) -> i64 {
    if path_ptr == 0 || !crate::privileged::syscall::api::validate_user_ptr(path_ptr) {
        return Errno::Efault.as_ret();
    }
    let Ok(path) = crate::functions::fs::api::copy_user_cstr(path_ptr) else {
        return Errno::Efault.as_ret();
    };
    // B06-02: UID/GID 未注册时返回 EINVAL, 不得默认 root (原 map_or(0, ...) 存在提权漏洞)
    let owner_pwm = match subject::subject_of_uid(uid) {
        Some(s) => s.raw(),
        None => return Errno::Einval.as_ret(),
    };
    let group_pwm = match subject::subject_of_gid(gid) {
        Some(s) => s.raw(),
        None => return Errno::Einval.as_ret(),
    };
    let pwm = subject::current_raw();
    i64::from(crate::functions::fs::vfs_chown_ext(
        path.as_ptr(),
        owner_pwm,
        group_pwm,
        pwm,
    ))
}

/// truncate(path, length) 策略
#[must_use]
pub fn truncate_syscall(path_ptr: u64, length: i64) -> i64 {
    if path_ptr == 0 || !crate::privileged::syscall::api::validate_user_ptr(path_ptr) || length < 0
    {
        return Errno::Einval.as_ret();
    }
    let Ok(path) = crate::functions::fs::api::copy_user_cstr(path_ptr) else {
        return Errno::Efault.as_ret();
    };
    let fd = crate::functions::fs::vfs_open(path.as_ptr(), 0o2, subject::current_raw());
    if fd < 0 {
        return Errno::Enoent.as_ret();
    }
    let result =
        crate::functions::fs::vfs_truncate_internal(fd.cast_unsigned(), length.cast_unsigned());
    let _ = crate::functions::fs::vfs_close(fd.cast_unsigned());
    if result < 0 { Errno::Eio.as_ret() } else { 0 }
}

/// ftruncate(fd, length) 策略
#[must_use]
pub fn ftruncate_syscall(fd: i32, length: i64) -> i64 {
    if fd < 0 || length < 0 {
        return Errno::Einval.as_ret();
    }
    let result =
        crate::functions::fs::vfs_truncate_internal(fd.cast_unsigned(), length.cast_unsigned());
    if result < 0 { Errno::Eio.as_ret() } else { 0 }
}

/// `AT_FDCWD` — 相对路径基于当前工作目录 (Linux ABI)
const AT_FDCWD: i32 = -100;

/// fchownat(dirfd, path, uid, gid, flags) 策略 (T1 G1 实装)
///
/// SIMPLIFIED: 仅支持 `dirfd == AT_FDCWD` (绝对路径语义, 复用 `chown_syscall`
/// 的 UID/GID→PWM 查表 + `vfs_chown_ext`); 非 `AT_FDCWD` 的目录 fd 相对路径
/// 需 VFS 目录 fd 解析机制, 暂不支持. `flags` (`AT_SYMLINK_NOFOLLOW`) 忽略
/// (`vfs_chown_ext` 不跟随 symlink).
/// 触发条件 = 出现非 `AT_FDCWD` 目录 fd 相对路径需求时.
#[must_use]
pub fn fchownat_syscall(dirfd: i32, path_ptr: u64, uid: u32, gid: u32, _flags: i32) -> i64 {
    if dirfd != AT_FDCWD {
        return Errno::Enotsup.as_ret();
    }
    chown_syscall(path_ptr, uid, gid)
}

/// fallocate(fd, mode, offset, len) 策略 (T1 G1 实装)
///
/// SIMPLIFIED: 仅支持 `mode == 0` (分配并扩展文件大小到 `offset+len`,
/// Linux fallocate 默认语义); 其他 mode 标志 (`KEEP_SIZE` 等) 暂不实现.
/// 基于 `vfs_fstat_safe` + `vfs_truncate_internal` (仅扩展不缩小) 近似.
/// 触发条件 = 用户态 fallocate 使用 `KEEP_SIZE` 等非零 mode 时.
#[must_use]
pub fn fallocate_syscall(fd: i32, mode: i32, offset: u64, len: u64) -> i64 {
    if mode != 0 {
        return Errno::Enosys.as_ret();
    }
    if fd < 0 {
        return Errno::Ebadf.as_ret();
    }
    let Some(end) = offset.checked_add(len) else {
        return Errno::Efbig.as_ret();
    };
    // 仅扩展不缩小: 目标大小超过当前 size 时才截断扩展
    let cur_size =
        crate::functions::fs::api::vfs_fstat_safe(fd.cast_unsigned(), subject::current_raw())
            .map_or(0, |st| u64::from(st.size));
    if end > cur_size {
        let r = crate::functions::fs::vfs_truncate_internal(fd.cast_unsigned(), end);
        if r < 0 {
            return Errno::Eio.as_ret();
        }
    }
    0
}

/// flock(fd, operation) 策略
pub fn flock_syscall(fd: i32, operation: i32) -> i64 {
    use crate::functions::fs::{FlockResult, sys_flock as do_flock};

    if fd < 0 {
        return Errno::Ebadf.as_ret();
    }

    // inode 号改由 OpenFile 元数据源提供 (fd → handle → OpenFile.inode_id)
    let ino = {
        let Some(handle_id) =
            crate::functions::fs::vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd))
        else {
            return Errno::Ebadf.as_ret();
        };
        match crate::functions::fs::OPEN_FILE_TABLE
            .with_file(handle_id, crate::functions::fs::OpenFile::inode_id)
            .flatten()
        {
            Some(node_id) => node_id,
            None => return Errno::Ebadf.as_ret(),
        }
    };

    let pid = crate::privileged::proc::process_get_current_pid();

    match do_flock(fd, operation, pid, ino) {
        FlockResult::Ok => 0,
        FlockResult::WouldBlock => Errno::Eagain.as_ret(),
        FlockResult::NoSpace => Errno::Enolck.as_ret(),
        FlockResult::Invalid | FlockResult::NotHeld => Errno::Einval.as_ret(),
    }
}

// ============================================================================
// 单元测试 (DECISION-080 双轨: 纯逻辑测试归源侧 #[cfg(test)])
// ============================================================================

#[cfg(test)]
mod tests {
    use super::ppoll_syscall;

    /// 越界用户指针 (`>= USER_ADDR_MAX`): 被 `check_user_buf` 拒绝而非解引用
    const BAD_USER_PTR: u64 = 0x8000_0000_0000_0000;

    /// `ppoll` 参数校验 (nfds == 0 短路 / sigsetsize 校验)
    #[test]
    fn test_ppoll_arg_validation() {
        // nfds == 0 → 0 (无 fd 可扫)
        assert_eq!(ppoll_syscall(0, 0, 0, 0, 0), 0, "nfds=0 应返回 0");
        // 非法 sigsetsize → EINVAL
        assert_eq!(
            ppoll_syscall(0, 0, 0, BAD_USER_PTR, 4),
            -22,
            "sigsetsize != 8 应返回 EINVAL"
        );
        // 越界 timespec 指针 → EFAULT
        assert_eq!(
            ppoll_syscall(0, 0, BAD_USER_PTR, 0, 0),
            -14,
            "非法 timespec 指针应返回 EFAULT"
        );
    }
}
