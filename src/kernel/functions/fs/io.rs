#![deny(unsafe_code)]
//! IO 系统调用 — functions 层安全代理
//!
//! ## 范围
//!
//! - read/write: 文件 I/O (T2 批 1 自 privileged 回退层迁移)
//! - pipe: 匿名管道创建
//! - dup/dup2: 文件描述符复制
//! - fcntl: 文件控制
//!
//! ## 安全边界
//!
//! - functions 层: 验证参数类型/范围, 用户缓冲区校验, fd 路由策略
//!   (console / userfaultfd / VFS; eventfd / signalfd / inotify / timerfd 已纳入
//!   fd 对象模型, 经 VFS 统一分发到 `functions::fs` 对应模块的对象实现)
//! - privileged 层: 用户内存拷贝机制 (`mm::copy_user`), 特殊 fd 权威实现,
//!   实际访问 VFS / 创建内核对象

use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

/// 将 i64 返回码 (负数 = -errno) 转为 functions 层 Result
#[inline]
fn ret_to_result(r: i64) -> Result<usize, Errno> {
    if r < 0 {
        Err(Errno::from_ret(r))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(r))
    }
}

/// 判断 fd 在当前进程 fd 表中是否有条目.
///
/// 0/1/2 默认不由 [`crate::privileged::proc::FdTable::alloc_fd`] 分配, 但
/// `dup2` 可显式重定向到这些编号; 标准流语义仅在槽位空闲时生效.
fn fd_table_has_entry(fd: i32) -> bool {
    fd >= 0
        && crate::privileged::proc::with_current_fd_table(|t| {
            t.get_handle_id(crate::functions::intcast::usize_from_i32(fd))
        })
        .flatten()
        .is_some()
}

/// 管道端点因阻塞被返回 `EAGAIN` 时, 在 `PIPE_LOCK` 之外睡眠等待.
///
/// 端点 Inode 的 `read`/`write` 持 `PIPE_LOCK`, 锁内 yield 会死锁, 故阻塞
/// 语义只能由 syscall 层承担: 收到 `EAGAIN` 后调用本函数睡眠, 被唤醒返回
/// `true` 时调用方重试 I/O.
///
/// 返回 `false` = 不应阻塞 (非管道 fd / 方向不符 / 已置 `O_NONBLOCK` / 当前
/// 上下文无法阻塞), 调用方维持 `EAGAIN` 语义.
fn wait_pipe_eagain(fd: i32, want_read: bool) -> bool {
    super::pipe_fd::pipe_endpoint_of(fd).is_some_and(|(key, is_read, nonblock)| {
        !nonblock
            && is_read == want_read
            && if want_read {
                super::pipe_fd::wait_readable(key)
            } else {
                super::pipe_fd::wait_writable(key)
            }
    })
}

/// 终端 fd 空环 (`EAGAIN`) 时的阻塞等待.
///
/// 键盘 IRQ 只写输入环, 不在中断上下文调调度器 (`scheduler_unblock` 属进程
/// 上下文), 因此这里用**有界轮询睡眠**: 睡 5 ms 后让调用方重试. 代价是每次
/// 击键最多多等一个睡眠片; 收益是 IRQ 路径保持纯粹 —— 这是 P2 明确取舍,
/// 若日后要真唤醒, 应走 softirq 排空而非在 ISR 里改调度器状态.
///
/// 返回 `false` = 不是终端 fd / 已置 `O_NONBLOCK` / 当前无法睡眠.
fn wait_tty_eagain(fd: i32) -> bool {
    if fd < 0 {
        return false;
    }
    let Some(handle_id) =
        super::handle::vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd))
    else {
        return false;
    };
    let wait = super::open_file_table::OPEN_FILE_TABLE
        .with_file(handle_id, |of| {
            of.is_terminal() && of.flags & O_NONBLOCK_BIT == 0
        })
        .unwrap_or(false);
    if !wait {
        return false;
    }
    crate::privileged::timer::sleep_ns(5_000_000);
    true
}

/// 事件对象 (evdev 等) 因空队列返回 `EAGAIN` 时的阻塞等待.
///
/// 对象提供稳定 `wake_token != 0` 且未置 `O_NONBLOCK` 时, 经 poll 等待核心
/// 登记 token 并睡眠; IRQ 侧 `wake_token` 不触碰调度器, 只在锁外
/// `scheduler_unblock`, 因此可以真正由输入中断唤醒读端.
///
/// 返回 `Ok(true)` = 已等待并应重试; `Ok(false)` = 不适用 (无 token /
/// 非阻塞 / 上下文无法阻塞); `Err(errno)` = 等待被信号打断等错误.
fn wait_token_eagain(fd: i32) -> Result<bool, Errno> {
    if fd < 0 {
        return Ok(false);
    }
    let Some(handle_id) =
        super::handle::vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd))
    else {
        return Ok(false);
    };
    let token = super::open_file_table::OPEN_FILE_TABLE
        .with_file(handle_id, |of| {
            if of.is_nonblock() {
                0
            } else {
                of.file().wake_token()
            }
        })
        .unwrap_or(0);
    if token == 0 {
        return Ok(false);
    }
    let mut scan = move || -> Result<i32, Errno> {
        let ready = super::open_file_table::OPEN_FILE_TABLE
            .with_file(handle_id, |of| {
                of.file()
                    .poll(crate::functions::fs::PollEvents::IN)
                    .contains(crate::functions::fs::PollEvents::IN)
            })
            .unwrap_or(false);
        Ok(i32::from(ready))
    };
    let mut register = move |pid: u32| {
        usize::from(crate::privileged::syscall::poll_wait::register_token(
            pid, token,
        ))
    };
    super::poll_wait::wait_for_events(-1, true, &mut scan, &mut register)?;
    Ok(true)
}

/// SIGTTIN / SIGTTOU 的编号 (Linux x86_64 通用).
const SIGTTIN: u8 = 21;
const SIGTTOU: u8 = 22;

/// 该 fd 指向的终端**此刻**对应的 VT; 非终端返回 `None`.
///
/// `/dev/console` 跟随 active, `/dev/tty` 用 open 时绑定号 — 与各自的读路径
/// 同源 (见 `Inode::tty_current_vt`).
pub(crate) fn tty_vt_of(fd: i32) -> Option<u8> {
    if fd < 0 {
        return None;
    }
    let handle = super::handle::vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd))?;
    super::open_file_table::OPEN_FILE_TABLE
        .with_file(handle, |of| {
            of.file()
                .as_inode()
                .and_then(super::inode::Inode::tty_current_vt)
        })
        .flatten()
}

/// 该终端的前台进程组; 非终端 / 越界返回 `None`, 尚未认领返回 `Some(0)`.
pub(crate) fn tty_fg_pgrp(vt: u8) -> Option<u32> {
    crate::privileged::console::vt_fg_pgrp(vt)
}

/// 当前进程是否处在**后台**相对该终端的位置 (前台组已认领且不是我).
pub(crate) fn tty_is_background(vt: u8) -> bool {
    let Some(fg) = tty_fg_pgrp(vt) else {
        return false;
    };
    if fg == 0 {
        return false;
    }
    let mine = crate::privileged::proc::current_pgid();
    mine != 0 && mine != fg
}

/// 信号是否被当前进程屏蔽 — 被屏蔽时 Linux 不按"后台访问"处置.
fn signal_is_blocked(sig: u8) -> bool {
    let pid = crate::privileged::proc::process_get_current_pid();
    if pid == 0 {
        return false;
    }
    let mask = crate::privileged::proc::get_blocked_mask(pid);
    mask & (1u64 << (u32::from(sig) - 1)) != 0
}

/// 信号是否被当前进程显式忽略 (`SIG_IGN`).
///
/// 忽略与屏蔽在作业控制上的效果相同: 送出去的信号不会有任何作用, 再拦下来
/// 只会让调用方拿一个它无法处理的 `EINTR`. Linux `tty_check_change` 把两者
/// 一并视为"不按后台访问处置".
fn signal_is_ignored(sig: u8) -> bool {
    let pid = crate::privileged::proc::process_get_current_pid();
    if pid == 0 {
        return false;
    }
    crate::privileged::proc::get_sigaction(pid, sig) == Some(crate::privileged::proc::SIG_IGN)
}

/// 把作业控制信号投给当前进程组.
fn send_to_own_group(sig: u8) -> bool {
    let pgid = crate::privileged::proc::current_pgid();
    if pgid == 0 {
        return false;
    }
    crate::privileged::proc::do_signal_send_extended(-pgid.cast_signed(), sig).is_ok()
}

/// 读终端前的作业控制闸门.
///
/// 返回 `Some(errno)` = 立即按该 errno 返回; `None` = 放行.
///
/// 规则与 Linux `n_tty_read` 的 `tty_check_change` 同形:
/// - fd 不是终端 / 前台组尚未认领 → 放行 (没人接管就不拦);
/// - 自己在后台组且 `SIGTTIN` 未被屏蔽、未被忽略 → 投 `SIGTTIN` 到本组并返回
///   `EINTR` (默认动作是停止, 装 handler 的程序会看到 `EINTR`);
/// - `SIGTTIN` 已被屏蔽或设为 `SIG_IGN` → 放行 (Linux 同款: 送出去的信号不会
///   有任何作用, 再拦只会给出调用方无法处理的 `EINTR`).
pub(crate) fn tty_read_gate(fd: i32) -> Option<Errno> {
    let vt = tty_vt_of(fd)?;
    if !tty_is_background(vt) {
        return None;
    }
    if signal_is_blocked(SIGTTIN) || signal_is_ignored(SIGTTIN) {
        return None;
    }
    send_to_own_group(SIGTTIN);
    Some(Errno::Eintr)
}

/// 改前台组前的作业控制闸门 — 后台组调 `TIOCSPGRP` 时投 `SIGTTOU`.
///
/// 返回 `true` = 调用方应立即以 `EINTR` 返回. `SIGTTOU` 被屏蔽或设为 `SIG_IGN`
/// 时放行 (与 [`tty_read_gate`] 同一口径): 否则 `trap '' TTOU` 的 shell 永远改
/// 不了前台组.
pub(crate) fn tty_tostop_gate(vt: u8) -> bool {
    if !tty_is_background(vt) {
        return false;
    }
    if signal_is_blocked(SIGTTOU) || signal_is_ignored(SIGTTOU) {
        return false;
    }
    send_to_own_group(SIGTTOU);
    true
}

/// read 系统调用策略
///
/// fd 路由: **stdin 没有旁路** —— fd 0 必须由 `open`/`dup2` 装成真实终端或
/// 管道, 否则按 Linux 语义 `EBADF`; fd 1/2 无表项时同样 `EBADF` (写方向另有
/// 引导期后备, 见 [`write_syscall`]); 其余 fd 走 VFS 对象分发.
///
/// # Errors
/// - `buf` 为空或 `count` 为 0 → `EINVAL`
/// - 用户缓冲区未通过校验 → `EFAULT`
/// - fd 为 1/2 且无 fd 表条目 → `EBADF`; 其余错误由底层实现以对应 `Errno` 传播.
pub fn read_syscall(fd: i32, buf: u64, count: u64) -> Result<usize, Errno> {
    if buf == 0 || count == 0 {
        return Err(Errno::Einval);
    }
    if !api::validate_user_buf(buf, count) {
        return Err(Errno::Efault);
    }
    let has_entry = fd_table_has_entry(fd);
    if (fd == 1 || fd == 2) && !has_entry {
        return Err(Errno::Ebadf);
    }
    // 作业控制: 后台进程组读终端 → SIGTTIN + EINTR (Linux `n_tty_read`).
    // 放在 VFS 分发之前: 拦的是"能不能读这个终端", 与读的内容无关.
    if let Some(errno) = tty_read_gate(fd) {
        return Err(errno);
    }
    // 档 B: fd 0/1/2 的 syscall 旁路已撤. 标准流必须是真实 fd —— stdin 由 init
    // 用 `open("/dev/console")` + `dup2` 装好后, 读走下面统一的 VFS 路径,
    // 输入归属在 open 时绑定的 VT 上; 没有 fd 表条目时按 Linux 语义返回 EBADF,
    // 不再"猜"键盘.

    // userfaultfd 事件读取: 对象解析在 syscall 层完成 (`File::read_at` 在
    // OpenFileTable 自旋锁内执行, 不可睡眠); 无事件时按 O_NONBLOCK 阻塞/立即返回.
    if let Some((idx, nonblock)) = super::uffd::resolve_uffd(fd) {
        return super::uffd::read_event(idx, buf, count, !nonblock);
    }
    // 常规 VFS 读 (vfs_read 将数据写入调用方地址空间的 buf).
    //
    // 管道读端在阻塞模式 (未置 `O_NONBLOCK`) 下空缓冲返回 `EAGAIN` ⇒ 在此处
    // 睡眠等待后重试 (见 [`wait_pipe_eagain`]).
    loop {
        let ret = i64::from(crate::functions::fs::api::vfs_read(
            fd.cast_unsigned(),
            buf as *mut u8,
            crate::functions::intcast::low_u32_from_u64(count),
        ));
        if ret >= 0 {
            return Ok(crate::functions::intcast::usize_from_i64(ret));
        }
        let errno = Errno::from_ret(ret);
        if errno == Errno::Eagain {
            if wait_pipe_eagain(fd, true)
                || super::timerfd::TimerFdFile::wait_readable(fd)
                || wait_tty_eagain(fd)
            {
                continue;
            }
            match wait_token_eagain(fd) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => return Err(e),
            }
        }
        return Err(errno);
    }
}

/// write 系统调用策略
///
/// fd 路由: 1/2 在**没有 fd 表条目**时按控制台 (串口 + active VT) 处理.
/// 这是引导期 printk 的等价物 —— `init` 的第一行输出发生在 `/dev` 挂载之前,
/// 那时还没有 `/dev/console` 可 `open`; 装上 stdio 之后 fd 1/2 有真实表项,
/// 走的就是 VFS 的 devfs Console, 与设备写同一条路径. 其余 fd 一律走 VFS
/// (支持管道端点、eventfd 对象与 `dup2` 重定向).
/// 用户数据经 `mm::copy_user::copy_from_user` (异常表兜底) 分块拷入内核.
///
/// # Errors
/// - `buf` 为空或 `count` 为 0 → `EINVAL`
/// - 用户缓冲区未通过校验 → `EFAULT`
/// - 其余错误 (含 eventfd 写入不足 8 字节的 `EINVAL`) 由底层对象以对应
///   `Errno` 传播.
pub fn write_syscall(fd: i32, buf: u64, count: u64) -> Result<usize, Errno> {
    if buf == 0 || count == 0 {
        return Err(Errno::Einval);
    }
    if !api::validate_user_buf(buf, count) {
        return Err(Errno::Efault);
    }
    if (fd == 1 || fd == 2) && !fd_table_has_entry(fd) {
        // 控制台: 分块拷贝用户数据 → 串口输出 (单次处理上限 4KB)
        let total = crate::functions::intcast::usize_from_u64(count).min(4096);
        let mut kernel_buf = [0u8; 256];
        let mut off: usize = 0;
        while off < total {
            let chunk = (total - off).min(kernel_buf.len());
            match crate::privileged::mm::copy_user::copy_from_user(
                &mut kernel_buf[..chunk],
                buf + off as u64,
                chunk,
            ) {
                Ok(n) if n > 0 => {
                    crate::privileged::klog::console_write_bytes(&kernel_buf[..n]);
                    off += n;
                }
                _ => return Err(Errno::Efault),
            }
        }
        return Ok(crate::functions::intcast::usize_from_u64(count));
    }
    // 文件写入: 分块拷贝用户数据到内核缓冲区, 再走 VFS.
    //
    // 管道写端在阻塞模式 (未置 `O_NONBLOCK`) 下满缓冲返回 `EAGAIN` ⇒ 在此处
    // 睡眠等待后重试 (见 [`wait_pipe_eagain`]).
    let total = crate::functions::intcast::usize_from_u64(count).min(4096);
    let mut kernel_buf = alloc::vec![0u8; 4096];
    let mut written: usize = 0;
    while written < total {
        let chunk = (total - written).min(kernel_buf.len());
        let copied = match crate::privileged::mm::copy_user::copy_from_user(
            &mut kernel_buf[..chunk],
            buf + written as u64,
            chunk,
        ) {
            Ok(n) if n > 0 => n,
            _ => break,
        };
        let n =
            crate::functions::fs::api::vfs_write_kernel(fd.cast_unsigned(), &kernel_buf[..copied]);
        if n < 0 {
            let errno = Errno::from_ret(i64::from(n));
            if errno == Errno::Eagain && wait_pipe_eagain(fd, false) {
                continue;
            }
            if written > 0 {
                break;
            }
            return Err(errno);
        }
        if n == 0 {
            break;
        }
        written += crate::functions::intcast::usize_from_i32(n);
        // 非 inode 承载的特殊对象 (eventfd 等) 只消费前 8 字节: 短写即完成,
        // 不得像管道那样续写剩余分块 (否则同一 8 字节值会被重复累加).
        if n < crate::functions::intcast::low_i32_from_usize(copied)
            && crate::functions::fs::api::vfs_is_special_fd(fd.cast_unsigned())
        {
            break;
        }
    }
    Ok(written)
}

/// pipe 系统调用
///
/// `fds` 指向用户空间 i32`[2]` 数组 (8 字节), 返回读端和写端文件描述符.
///
/// 管道端点已纳入 VFS fd 对象模型 (`functions::fs::pipe_fd`): 两个 fd 由
/// per-process fd 表分配 (与 VFS fd 同源), fork/dup/CLOEXEC/close 语义天然复用.
///
/// # Errors
/// - `fds` 为空指针或缓冲区未通过校验 → `EFAULT`
/// - 管道槽位 / `OpenFile` 表 / 进程 fd 表耗尽 → `EMFILE`
pub fn pipe_syscall(fds: u64) -> Result<usize, Errno> {
    pipe2_syscall(fds, 0)
}

/// pipe2 系统调用 (支持 `flags`)
///
/// `fds` 指向用户空间 i32`[2]` 数组 (8 字节)
///
/// # Errors
/// - 参数 / 用户缓冲区错误 → `EFAULT`
/// - `flags` 含未知位 → `EINVAL`
/// - 资源耗尽 → `EMFILE`
///
/// `O_CLOEXEC` 落到 per-process fd 表, `O_NONBLOCK` 落到两端点 `OpenFile`
/// (读/写空满时分别返回 `EAGAIN` 或睡眠等待).
pub fn pipe2_syscall(fds: u64, flags: i32) -> Result<usize, Errno> {
    if fds == 0 || !api::validate_user_buf(fds, 8) {
        return Err(Errno::Efault);
    }
    let allowed = super::open::O_CLOEXEC | O_NONBLOCK;
    if flags & !allowed != 0 {
        return Err(Errno::Einval);
    }
    let (rfd, wfd) =
        super::pipe_fd::create_pair(flags & super::open::O_CLOEXEC != 0, flags & O_NONBLOCK != 0)
            .map_err(super::vfs_types::KernelError::as_errno)?;
    let pipefd: [i32; 2] = [rfd, wfd];
    if !crate::privileged::syscall::api::write_struct_to_user(fds, &pipefd) {
        // 用户数组写回失败: 回收刚分配的两个 fd (避免泄漏)
        let _ = crate::functions::fs::api::vfs_close(rfd.cast_unsigned());
        let _ = crate::functions::fs::api::vfs_close(wfd.cast_unsigned());
        return Err(Errno::Efault);
    }
    Ok(0)
}

/// dup 系统调用 — 复制文件描述符 (返回新 fd, 取最小可用值)
///
/// # Errors
/// 当 `oldfd` 为负数或底层 `vfs_dup` 失败时返回对应 `Errno`.
pub fn dup_syscall(oldfd: i32) -> Result<usize, Errno> {
    if oldfd < 0 {
        return Err(Errno::Ebadf);
    }
    ret_to_result(i64::from(crate::functions::fs::vfs_dup(
        oldfd.cast_unsigned(),
    )))
}

/// dup2 系统调用 — 复制文件描述符到 `newfd`
///
/// 若 `newfd` 已打开则先关闭. 若 `oldfd == newfd` 则不关闭直接返回.
///
/// # Errors
/// 当 `oldfd` 或 `newfd` 为负数, 或底层 `vfs_dup2` 失败时返回 `EBADF`.
pub fn dup2_syscall(oldfd: i32, newfd: i32) -> Result<usize, Errno> {
    if oldfd < 0 || newfd < 0 {
        return Err(Errno::Ebadf);
    }
    if oldfd == newfd {
        return Ok(crate::functions::intcast::usize_from_i32(newfd));
    }
    let result = crate::functions::fs::vfs_dup2(oldfd.cast_unsigned(), newfd.cast_unsigned());
    if result < 0 {
        return Err(Errno::Ebadf);
    }
    Ok(crate::functions::intcast::usize_from_i32(result))
}

/// dup3 系统调用 (支持 `flags`)
///
/// # Errors
/// 当 `oldfd` 或 `newfd` 为负数时返回 `EBADF`; `oldfd == newfd` 时返回 `EINVAL`
/// (dup3 语义要求两 fd 不同); 底层 `vfs_dup2` 失败返回 `EBADF`.
pub fn dup3_syscall(oldfd: i32, newfd: i32, flags: i32) -> Result<usize, Errno> {
    if oldfd < 0 || newfd < 0 {
        return Err(Errno::Ebadf);
    }
    if oldfd == newfd {
        return Err(Errno::Einval); // dup3 要求 oldfd != newfd
    }
    // flags 当前被忽略 (未实现 O_CLOEXEC 处理)
    let _ = flags;
    let result = crate::functions::fs::vfs_dup2(oldfd.cast_unsigned(), newfd.cast_unsigned());
    if result < 0 {
        return Err(Errno::Ebadf);
    }
    Ok(crate::functions::intcast::usize_from_i32(result))
}

/// `fcntl` 命令: `F_DUPFD`
const F_DUPFD: i32 = 0;
/// `fcntl` 命令: `F_GETFD`
const F_GETFD: i32 = 1;
/// `fcntl` 命令: `F_SETFD`
const F_SETFD: i32 = 2;
/// `fcntl` 命令: `F_GETFL`
const F_GETFL: i32 = 3;
/// `fcntl` 命令: `F_SETFL`
const F_SETFL: i32 = 4;
/// `O_NONBLOCK` (Linux/x86 `0o4000`): `fcntl(F_GETFL/F_SETFL)` 的 status flag (D10).
/// 非 inode 对象 (socket / eventfd / signalfd) 的该位由 `OpenFile::nonblock` 承载.
const O_NONBLOCK: i32 = 0o4000;
/// 同一位宽, `OpenFile::flags` 是 `u32` — 用它避免在热路径上做有符号转换.
const O_NONBLOCK_BIT: u32 = 0o4000;

/// fd 级 close-on-exec 标志位 (`F_GETFD/F_SETFD` 的掩码, 与 POSIX `FD_CLOEXEC` 一致)
const FD_CLOEXEC: u64 = 1;

/// fcntl 系统调用
///
/// # Errors
/// 当 `fd` 为负数时返回 `EBADF`; 各命令的具体错误由对应分支返回.
pub fn fcntl_syscall(fd: i32, cmd: i32, arg: u64) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    match cmd {
        F_GETFD => {
            // B-9.5/B-8.3: fd 级标志改源 per-process FdTable.cloexec (权威表);
            // FD_CLOEXEC 为唯一 fd 级标志, 仅当 fd 已分配时返回, 否则 EBADF.
            let result = crate::privileged::proc::with_current_fd_table(|t| {
                t.get_handle_id(crate::functions::intcast::usize_from_i32(fd))?;
                Some(
                    if t.is_cloexec(crate::functions::intcast::usize_from_i32(fd)) {
                        FD_CLOEXEC
                    } else {
                        0
                    },
                )
            })
            .flatten();
            match result {
                Some(bits) => Ok(crate::functions::intcast::usize_from_u64(bits)),
                None => Err(Errno::Ebadf),
            }
        }
        F_SETFD => {
            // B-9.5/B-8.3: 写入 per-process FdTable.cloexec; fd 未分配返回 EBADF.
            let result = crate::privileged::proc::with_current_fd_table(|t| {
                t.get_handle_id(crate::functions::intcast::usize_from_i32(fd))?;
                t.set_cloexec(
                    crate::functions::intcast::usize_from_i32(fd),
                    (arg & FD_CLOEXEC) != 0,
                );
                Some(0)
            })
            .flatten();
            match result {
                Some(_) => Ok(0),
                None => Err(Errno::Ebadf),
            }
        }
        F_GETFL => {
            // B-9.5: fd 元数据改源 OpenFile (per-process fd 表取 handle_id)
            let Some(handle_id) = crate::functions::fs::vfs_get_fd_handle(
                crate::functions::intcast::usize_from_i32(fd),
            ) else {
                return Err(Errno::Ebadf);
            };
            // 管道端点的 O_NONBLOCK 由 `OpenFile::nonblock` 承载 (独立于文件
            // 状态标志), 需回填到 F_GETFL 结果.
            match crate::functions::fs::OPEN_FILE_TABLE.with_file(handle_id, |of| {
                let mut flags = of.get_flags();
                if of.is_nonblock() {
                    flags |= O_NONBLOCK as u32;
                }
                flags
            }) {
                Some(flags) => ret_to_result(i64::from(flags)),
                None => Err(Errno::Ebadf),
            }
        }
        F_SETFL => {
            let nonblock = crate::functions::intcast::low_i32_from_u64(arg) & O_NONBLOCK != 0;
            // 非 inode 对象 (socket / eventfd / signalfd) 与管道端点: 非阻塞位记录到
            // `OpenFile::nonblock`, 供 read/write/fcntl 消费面切换阻塞路径.
            if let Some(handle_id) = crate::functions::fs::vfs_get_fd_handle(
                crate::functions::intcast::usize_from_i32(fd),
            ) {
                let _ = crate::functions::fs::OPEN_FILE_TABLE.with_file(handle_id, |of| {
                    if of.is_pipe_endpoint() || of.as_inode().is_none() {
                        of.set_nonblock(nonblock);
                    }
                });
            }
            Ok(0)
        }
        F_DUPFD => dup2_syscall(fd, crate::functions::intcast::low_i32_from_u64(arg)),
        // POSIX record locks (F_SETLK / F_GETLK / F_SETLKW)  // fcntl 文件锁命令
        5..=7 => sys_fcntl_posix_lock(fd, cmd, arg),
        _ => Err(Errno::Einval),
    }
}

/// fcntl POSIX record lock 处理
///
/// `arg` 指向用户空间的 `flock` 结构体 (24 字节):
///   `l_type`:  i16  (`F_RDLCK=0`, `F_WRLCK=1`, `F_UNLCK=2`)  // 锁类型
///   `l_whence`: i16 (`0=SEEK_SET`, `1=SEEK_CUR`, `2=SEEK_END`)  // 偏移基准
///   `l_start`: i64
///   `l_len`:   i64  (0=到文件末尾)
///   `l_pid`:   i32  (`F_GETLK` 返回冲突锁的 PID)
///
/// # Errors
/// 用户缓冲区未通过校验 → `EFAULT`; 参数非法 → `EINVAL`;
/// 锁冲突 (`F_SETLK`) → `EAGAIN`; 锁表耗尽 → `ENOLCK`.
fn sys_fcntl_posix_lock(fd: i32, cmd: i32, arg: u64) -> Result<usize, Errno> {
    use crate::functions::fs::{F_GETLK, PosixLockResult, sys_posix_lock};

    // flock 结构体布局 (与 Linux 兼容):
    // offset 0:  l_type   i16
    // offset 2:  l_whence i16
    // offset 4:  l_start  i64
    // offset 12: l_len    i64
    // offset 20: l_pid    i32
    const FLOCK_STRUCT_SIZE: usize = 24;

    // 读用户空间 flock 原始字节 (safe API, 内部含 check_user_buf 校验);
    // 直接按偏移手工解码, 保留原始字节以支持 F_GETLK 原地回写未改字段.
    let mut raw = [0u8; FLOCK_STRUCT_SIZE];
    if !crate::privileged::syscall::api::read_struct_from_user(arg, &mut raw) {
        return Err(Errno::Efault);
    }
    let l_type = i16::from_ne_bytes([raw[0], raw[1]]);
    let l_whence = i16::from_ne_bytes([raw[2], raw[3]]);
    let l_start = i64::from_ne_bytes([
        raw[4], raw[5], raw[6], raw[7], raw[8], raw[9], raw[10], raw[11],
    ]);
    let l_len = i64::from_ne_bytes([
        raw[12], raw[13], raw[14], raw[15], raw[16], raw[17], raw[18], raw[19],
    ]);

    // 验证 l_type
    if !(0..=2).contains(&l_type) {
        return Err(Errno::Einval);
    }

    // 获取 fd 对应的 inode 号 (B-9.5: per-process fd 表 → OpenFile)
    let ino = {
        let Some(handle_id) =
            crate::functions::fs::vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd))
        else {
            return Err(Errno::Ebadf);
        };
        match crate::functions::fs::OPEN_FILE_TABLE
            .with_file(handle_id, crate::functions::fs::OpenFile::inode_id)
            .flatten()
        {
            Some(ino) => ino,
            None => return Err(Errno::Ebadf),
        }
    };

    // 计算 l_start (基于 l_whence)
    let start = match l_whence {
        0 => l_start.cast_unsigned(), // SEEK_SET
        1 => {
            // SEEK_CUR: 当前 offset + l_start (B-9.5: offset 源自共享 OpenFile)
            let Some(handle_id) = crate::functions::fs::vfs_get_fd_handle(
                crate::functions::intcast::usize_from_i32(fd),
            ) else {
                return Err(Errno::Ebadf);
            };
            match crate::functions::fs::OPEN_FILE_TABLE
                .with_file(handle_id, crate::functions::fs::OpenFile::get_offset)
            {
                Some(offset) => (offset.cast_signed() + l_start).cast_unsigned(),
                None => return Err(Errno::Ebadf),
            }
        }
        2 => {
            // SEEK_END: v1 简化, 不支持 (需要文件大小)
            return Err(Errno::Einval);
        }
        _ => return Err(Errno::Einval),
    };

    let len = match l_len {
        // 负长度: 从 start 向前锁; v1 简化, 不支持负长度
        l if l < 0 => return Err(Errno::Einval),
        0 => 0, // 到文件末尾
        l => l.cast_unsigned(),
    };

    let pid = crate::privileged::proc::process_get_current_pid();

    match sys_posix_lock(pid, ino, cmd, i32::from(l_type), start, len) {
        Ok(None) => Ok(0),
        Ok(Some(conflict)) => {
            if cmd == F_GETLK {
                // F_GETLK: 写回冲突锁类型 (offset 0-1) 与 pid (offset 20-23),
                // 保留结构体其余字段原值.
                let ct = crate::functions::intcast::low_i16_from_i32(conflict.lock_type);
                raw[0..2].copy_from_slice(&ct.to_ne_bytes());
                let cpid = conflict.pid.cast_signed();
                raw[20..24].copy_from_slice(&cpid.to_ne_bytes());
                if !crate::privileged::syscall::api::write_struct_to_user(arg, &raw) {
                    return Err(Errno::Efault);
                }
                Ok(0)
            } else {
                // F_SETLK / F_SETLKW: 锁被占用
                Err(Errno::Eagain)
            }
        }
        Err(PosixLockResult::Invalid) => Err(Errno::Einval),
        Err(PosixLockResult::NoSpace) => Err(Errno::Enolck),
        Err(PosixLockResult::WouldBlock) => Err(Errno::Eagain),
    }
}

/// `copy_file_range` — 在两个文件描述符之间复制数据
///
/// 简化实现: 使用 read/write 循环 (非零拷贝)
///
/// # Arguments
/// * `fd_in` - 源文件描述符
/// * `off_in` - 源偏移量指针
/// * `fd_out` - 目标文件描述符
/// * `off_out` - 目标偏移量指针
/// * `len` - 复制长度
///
/// # Returns
/// 成功返回复制的字节数，失败返回 Errno
///
/// # Errors
/// 当 `fd_in` 或 `fd_out` 为负数时返回 `EBADF`;
/// 当底层 read/write 失败且尚未复制任何字节时返回对应的 `Errno`.
pub fn copy_file_range_syscall(
    fd_in: i32,
    _off_in: u64,
    fd_out: i32,
    _off_out: u64,
    len: usize,
) -> Result<usize, Errno> {
    // 参数验证
    if fd_in < 0 || fd_out < 0 {
        return Err(Errno::Ebadf);
    }
    if len == 0 {
        return Ok(0);
    }

    // 限制单次复制大小 (避免栈溢出)
    let chunk_size = len.min(4096);
    let mut buf = alloc::vec![0u8; chunk_size];
    let mut total_copied = 0usize;

    loop {
        let remaining = len - total_copied;
        if remaining == 0 {
            break;
        }

        let to_read = remaining.min(chunk_size);

        // 从源 fd 读取 (内核 bounce 缓冲: 不能走用户指针校验路径)
        let read_ret =
            crate::functions::fs::api::vfs_read_kernel(fd_in.cast_unsigned(), &mut buf[..to_read]);
        if read_ret < 0 {
            if total_copied > 0 {
                return Ok(total_copied);
            }
            return Err(Errno::from_ret(i64::from(read_ret)));
        }
        let bytes_read = crate::functions::intcast::usize_from_i32(read_ret);
        if bytes_read == 0 {
            break; // EOF
        }

        // 写入目标 fd (内核 bounce 缓冲)
        let write_ret =
            crate::functions::fs::api::vfs_write_kernel(fd_out.cast_unsigned(), &buf[..bytes_read]);
        if write_ret < 0 {
            if total_copied > 0 {
                return Ok(total_copied);
            }
            return Err(Errno::from_ret(i64::from(write_ret)));
        }

        total_copied += bytes_read as usize;

        // 如果写入的字节数少于读取的, 停止
        if crate::functions::intcast::usize_from_i32(write_ret) < bytes_read {
            break;
        }
    }

    Ok(total_copied)
}

// ============================================================================
// readv / writev / close_range (T1 G1, syscall-followup 功能实装)
// ============================================================================

/// Linux `IOV_MAX` — 单次向量 I/O 的最大 iovec 数
pub(crate) const IOV_MAX: u64 = 1024;

/// 从用户空间读取 iovec 数组 (每项 `{iov_base: u64, iov_len: u64}` 共 16 字节)
///
/// 经 `privileged::syscall::api::read_struct_from_user` (异常表兜底的 safe 读)
/// 逐条读取, functions 0 unsafe.
///
/// # Errors
/// - `iovcnt` 超 `IOV_MAX` → `EINVAL` (Linux 语义)
/// - `iov_ptr` 无效或读取失败 → `EFAULT`
pub(crate) fn read_iovecs(iov_ptr: u64, iovcnt: u64) -> Result<alloc::vec::Vec<(u64, u64)>, Errno> {
    if iovcnt > IOV_MAX {
        return Err(Errno::Einval);
    }
    if iovcnt == 0 {
        return Ok(alloc::vec::Vec::new());
    }
    if iov_ptr == 0 {
        return Err(Errno::Efault);
    }
    let mut iovs =
        alloc::vec::Vec::with_capacity(crate::functions::intcast::usize_from_u64(iovcnt));
    for i in 0..iovcnt {
        let mut entry = [0u64; 2];
        if !crate::privileged::syscall::api::read_struct_from_user(iov_ptr + i * 16, &mut entry) {
            return Err(Errno::Efault);
        }
        iovs.push((entry[0], entry[1]));
    }
    Ok(iovs)
}

/// readv(fd, iov, iovcnt) — 向量读 (T1 G1 实装)
///
/// 逐 iovec 段委托 `read_syscall` (复用 fd 路由: stdin/eventfd/signalfd/
/// timerfd/inotify/VFS 与用户缓冲区校验). 段读得少于请求字节视为 EOF 提前返回.
///
/// # Errors
/// - `iovcnt` 超 `IOV_MAX` → `EINVAL`
/// - iovec 数组读取失败 → `EFAULT`
/// - 单段错误由 `read_syscall` 以对应 `Errno` 传播 (fd 1/2 → `EBADF` 等).
pub fn readv_syscall(fd: i32, iov_ptr: u64, iovcnt: u64) -> Result<usize, Errno> {
    let iovs = read_iovecs(iov_ptr, iovcnt)?;
    let mut total = 0usize;
    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        let n = read_syscall(fd, base, len)?;
        total += n;
        if n < crate::functions::intcast::usize_from_u64(len) {
            break; // EOF 或部分读
        }
    }
    Ok(total)
}

/// writev(fd, iov, iovcnt) — 向量写 (T1 G1 实装)
///
/// 逐 iovec 段委托 `write_syscall` (复用 fd 路由: 控制台/eventfd/VFS).
/// 段写得少于请求字节视为部分写提前返回 (pipe/控制台语义).
///
/// # Errors
/// - `iovcnt` 超 `IOV_MAX` → `EINVAL`
/// - iovec 数组读取失败 → `EFAULT`
/// - 单段错误由 `write_syscall` 以对应 `Errno` 传播.
pub fn writev_syscall(fd: i32, iov_ptr: u64, iovcnt: u64) -> Result<usize, Errno> {
    let iovs = read_iovecs(iov_ptr, iovcnt)?;
    let mut total = 0usize;
    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        let n = write_syscall(fd, base, len)?;
        total += n;
        if n < crate::functions::intcast::usize_from_u64(len) {
            break; // 部分写
        }
    }
    Ok(total)
}

/// `close_range(first`, last, flags) — 批量关闭 fd (T1 G1 实装)
///
/// 遍历当前进程 fd 表 `[first, last]` 中占用条目, 逐个 `vfs_close`
/// (原子 claim-and-clear + inotify/epoll 通知, 机制在 privileged).
///
/// # Errors
/// - `first > last` → `EINVAL`
/// - `flags` 含未知位 → `EINVAL`
/// - `flags` 为 `CLOSE_RANGE_UNSHARE`/`CLOSE_RANGE_CLOEXEC` → `ENOSYS`
///   (SIMPLIFIED: 仅支持直接关闭; UNSHARE (复制 fd 表后关) 与 CLOEXEC
///   (置 close-on-exec) 超出本工程范围, 后续扩展; 触发条件 = 用户态 `close_range` 使用 UNSHARE/CLOEXEC 时)
pub fn close_range_syscall(first: u32, last: u32, flags: u32) -> Result<usize, Errno> {
    const CLOSE_RANGE_UNSHARE: u32 = 1 << 1;
    const CLOSE_RANGE_CLOEXEC: u32 = 1 << 2;
    const CLOSE_RANGE_ALLOWED: u32 = CLOSE_RANGE_UNSHARE | CLOSE_RANGE_CLOEXEC;

    if first > last {
        return Err(Errno::Einval);
    }
    if flags & !CLOSE_RANGE_ALLOWED != 0 {
        return Err(Errno::Einval);
    }
    // SIMPLIFIED: UNSHARE/CLOEXEC 暂不实现 (见函数文档)
    if flags != 0 {
        return Err(Errno::Enosys);
    }

    // 先收集占用 fd 列表 (释放表锁后再逐个关闭, vfs_close 内部自锁避免死锁)
    let mut fds = alloc::vec::Vec::new();
    if let Some(all) = crate::privileged::proc::with_current_fd_table(
        crate::privileged::proc::FdTable::get_all_fds,
    ) {
        for (local, _handle) in all {
            // 有意窄化: 本地 fd 编号 (< MAX_FDS_PER_PROCESS) 截断到 u32
            let fd = crate::functions::intcast::low_u32_from_usize(local);
            if fd >= first && fd <= last {
                fds.push(fd);
            }
        }
    }
    let mut closed = 0usize;
    for fd in fds {
        let _ = crate::functions::fs::api::vfs_close(fd);
        closed += 1;
    }
    Ok(closed)
}

/// pread64(fd, buf, count, pos) — 显式偏移单缓冲读.
///
/// 不改变 fd 当前偏移；`pos` 为负返回 `EINVAL`。数据区先做用户范围校验，
/// 再由 `vfs_pread` 写入调用方地址空间。
///
/// # Errors
/// - `buf == 0` 或用户范围非法 → `EFAULT`
/// - `pos < 0` → `EINVAL`
/// - 底层 `vfs_pread` 返回负值 → 对应 `Errno`（当前无效 fd 与底层读错仍以
///   `-1` 泛化，见 L1 边界登记）
pub fn pread64_syscall(fd: i32, buf: u64, count: u64, pos: i64) -> Result<usize, Errno> {
    if buf == 0 {
        return Err(Errno::Efault);
    }
    if pos < 0 {
        return Err(Errno::Einval);
    }
    if count == 0 {
        return Ok(0);
    }
    if !api::validate_user_buf(buf, count) {
        return Err(Errno::Efault);
    }
    let n = crate::functions::fs::api::vfs_pread(
        fd.cast_unsigned(),
        buf as *mut u8,
        crate::functions::intcast::low_u32_from_u64(count),
        pos.cast_unsigned(),
    );
    if n < 0 {
        return Err(Errno::from_ret(i64::from(n)));
    }
    Ok(crate::functions::intcast::usize_from_i32(n))
}

/// pwrite64(fd, buf, count, pos) — 显式偏移单缓冲写.
///
/// 不改变 fd 当前偏移；`pos` 为负返回 `EINVAL`。数据区先做用户范围校验，
/// 再由 `vfs_pwrite` 从调用方地址空间读取。
///
/// # Errors
/// - `buf == 0` 或用户范围非法 → `EFAULT`
/// - `pos < 0` → `EINVAL`
/// - 底层 `vfs_pwrite` 返回负值 → 对应 `Errno`
pub fn pwrite64_syscall(fd: i32, buf: u64, count: u64, pos: i64) -> Result<usize, Errno> {
    if buf == 0 {
        return Err(Errno::Efault);
    }
    if pos < 0 {
        return Err(Errno::Einval);
    }
    if count == 0 {
        return Ok(0);
    }
    if !api::validate_user_buf(buf, count) {
        return Err(Errno::Efault);
    }
    let n = crate::functions::fs::api::vfs_pwrite(
        fd.cast_unsigned(),
        buf as *const u8,
        crate::functions::intcast::low_u32_from_u64(count),
        pos.cast_unsigned(),
    );
    if n < 0 {
        return Err(Errno::from_ret(i64::from(n)));
    }
    Ok(crate::functions::intcast::usize_from_i32(n))
}

/// preadv2(fd, iov, iovcnt, pos, flags) — 显式偏移向量读 (带 flags).
///
/// SIMPLIFIED: 仅支持 `flags == 0`; `RWF_*` 语义未接线, 非零 flags 返回
/// `ENOTSUP`; 需要 `RWF_NOWAIT/RWF_DSYNC` 等语义时扩展本入口.
///
/// # Errors
/// - `flags != 0` → `ENOTSUP`
/// - 其余错误与 [`preadv_syscall`] 相同.
pub fn preadv2_syscall(
    fd: i32,
    iov_ptr: u64,
    iovcnt: u64,
    pos: i64,
    flags: i32,
) -> Result<usize, Errno> {
    if flags != 0 {
        return Err(Errno::Enotsup);
    }
    preadv_syscall(fd, iov_ptr, iovcnt, pos)
}

/// preadv(fd, iov, iovcnt, pos) — 显式偏移向量读 (T1 G1 实装)
///
/// 逐 iovec 段委托 privileged 机制 `vfs_pread` (显式 offset 读, 不更新 fd
/// 当前偏移). 段读得少于请求字节视为 EOF 提前返回.
///
/// # Errors
/// - `pos` 为负 → `EINVAL`
/// - iovec 段校验失败 → `EFAULT`; 其余错误由底层以对应 `Errno` 传播.
pub fn preadv_syscall(fd: i32, iov_ptr: u64, iovcnt: u64, pos: i64) -> Result<usize, Errno> {
    let iovs = read_iovecs(iov_ptr, iovcnt)?;
    if pos < 0 {
        return Err(Errno::Einval);
    }
    let mut total = 0usize;
    let mut offset = pos.cast_unsigned();
    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        if !api::validate_user_buf(base, len) {
            return Err(Errno::Efault);
        }
        // 有意窄化: 资源类型转换, 单段长度截断到 u32 (与 vfs_read 一致)
        let count =
            crate::functions::intcast::low_u32_from_u64(core::cmp::min(len, u64::from(u32::MAX)));
        let n = crate::functions::fs::api::vfs_pread(
            fd.cast_unsigned(),
            base as *mut u8,
            count,
            offset,
        );
        if n < 0 {
            if total > 0 {
                break;
            }
            return Err(Errno::from_ret(i64::from(n)));
        }
        total += crate::functions::intcast::usize_from_i32(n);
        offset += crate::functions::intcast::u64_from_i32(n);
        if n == 0 || u64::from(n.cast_unsigned()) < len {
            break; // EOF 或部分读
        }
    }
    Ok(total)
}

/// pwritev2(fd, iov, iovcnt, pos, flags) — 显式偏移向量写 (带 flags).
///
/// SIMPLIFIED: 仅支持 `flags == 0`; `RWF_*` 语义未接线, 非零 flags 返回
/// `ENOTSUP`; 需要 `RWF_NOWAIT/RWF_DSYNC` 等语义时扩展本入口.
///
/// # Errors
/// - `flags != 0` → `ENOTSUP`
/// - 其余错误与 [`pwritev_syscall`] 相同.
pub fn pwritev2_syscall(
    fd: i32,
    iov_ptr: u64,
    iovcnt: u64,
    pos: i64,
    flags: i32,
) -> Result<usize, Errno> {
    if flags != 0 {
        return Err(Errno::Enotsup);
    }
    pwritev_syscall(fd, iov_ptr, iovcnt, pos)
}
/// pwritev(fd, iov, iovcnt, pos) — 显式偏移向量写 (T1 G1 实装)
///
/// 逐 iovec 段委托 privileged 机制 `vfs_pwrite` (显式 offset 写, 不更新 fd
/// 当前偏移, 不受 `O_APPEND` 影响). 段写得少于请求字节视为部分写提前返回.
///
/// # Errors
/// - `pos` 为负 → `EINVAL`
/// - iovec 段校验失败 → `EFAULT`; 其余错误由底层以对应 `Errno` 传播.
pub fn pwritev_syscall(fd: i32, iov_ptr: u64, iovcnt: u64, pos: i64) -> Result<usize, Errno> {
    let iovs = read_iovecs(iov_ptr, iovcnt)?;
    if pos < 0 {
        return Err(Errno::Einval);
    }
    let mut total = 0usize;
    let mut offset = pos.cast_unsigned();
    for (base, len) in iovs {
        if len == 0 {
            continue;
        }
        if !api::validate_user_buf(base, len) {
            return Err(Errno::Efault);
        }
        // 有意窄化: 资源类型转换, 单段长度截断到 u32 (与 vfs_write 一致)
        let count =
            crate::functions::intcast::low_u32_from_u64(core::cmp::min(len, u64::from(u32::MAX)));
        let n = crate::functions::fs::api::vfs_pwrite(
            fd.cast_unsigned(),
            base as *const u8,
            count,
            offset,
        );
        if n < 0 {
            if total > 0 {
                break;
            }
            return Err(Errno::from_ret(i64::from(n)));
        }
        total += crate::functions::intcast::usize_from_i32(n);
        offset += crate::functions::intcast::u64_from_i32(n);
        if u64::from(n.cast_unsigned()) < len {
            break; // 部分写
        }
    }
    Ok(total)
}

#[cfg(test)]
mod dp2_io_tests {
    use super::{preadv2_syscall, pwrite64_syscall, pwritev2_syscall};
    use crate::privileged::syscall::Errno;

    /// pwrite64: 空缓冲 / 负偏移必须 fail-closed; 零长写直接成功.
    #[test]
    fn pwrite64_rejects_invalid_args() {
        assert!(matches!(pwrite64_syscall(0, 0, 1, 0), Err(Errno::Efault)));
        assert!(matches!(
            pwrite64_syscall(0, 0x1000, 1, -1),
            Err(Errno::Einval)
        ));
        assert!(matches!(pwrite64_syscall(0, 0x1000, 0, 0), Ok(0)));
    }

    /// preadv2/pwritev2: 非零 flags 不得静默忽略.
    #[test]
    fn v2_flags_fail_closed() {
        assert!(matches!(
            preadv2_syscall(0, 0, 0, 0, 1),
            Err(Errno::Enotsup)
        ));
        assert!(matches!(
            pwritev2_syscall(0, 0, 0, 0, 1),
            Err(Errno::Enotsup)
        ));
    }
}
