//! poll/ppoll 等待语义 — 入睡、唤醒登记与超时/EINTR 收口
//!
//! LC-0-a 把 `poll`/`ppoll` 从"单次扫描即返回"改成真实等待:
//!
//! 1. 先扫一遍 (事件已就绪立即返回, 与旧行为一致);
//! 2. `process_block_prepare` 置 `Blocked`(带超时截止 tick) — **早于登记**,
//!    这样落在"登记前"的事件不会因 `Scheduler::unblock` 的 Running 判据被丢;
//! 3. 把 `(pid, 对象)` 登记进各唤醒源 (pipe 端点队列 / 对象 token / fd 槽);
//! 4. 置 `Blocked` 后**权威复扫** — 覆盖第 2–3 步之间到达的事件;
//! 5. 仍无事件才 `process_block_finish` 真正切走;
//! 6. 醒后撤销全部登记并重扫, 直到事件 / 到期 / 信号。
//!
//! 唤醒源分三类 (登记顺序与唤醒方幂等有关, 见各函数文档):
//! - 管道端点 → `pipe` 自身 `read_wait`/`write_wait` (跨进程按端点唤醒);
//! - `wake_token() != 0` 的匿名对象 (timerfd) → `privileged` 侧的 token 表;
//! - 其余 fd → `fd_notify` 第二槽 (只匹配同进程 `(pid, fd)`).
//!
//! # 已知边界
//!
//! 非管道、非 token 的对象只能在**同进程**内被唤醒 (fd 编号是进程私有,
//! `notify_fd_event` 携带的是产生 I/O 那一方的 fd). 跨进程语义由管道与
//! token 型对象承担; 其余对象若出现跨进程就绪变化, 需要对象自身提供 token.

use crate::functions::fs::{OPEN_FILE_TABLE, vfs_get_fd_handle};
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::poll_wait as wake_registry;

/// 单次 `poll` 的 fd 数上限 (Linux 无硬上限, 这里取定长表可承受的量;
/// 超出返回 `EINVAL`, 不做静默截断).
pub const MAX_POLL_FDS: u32 = 1024;

/// 用户态 `struct pollfd` (`<poll.h>`, 8 字节).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct PollFd {
    /// 用户 fd (`< 0` 表示忽略该项)
    pub fd: i32,
    /// 请求事件位
    pub events: i16,
    /// 返回事件位
    pub revents: i16,
}

/// 读取第 `index` 个 `pollfd`; 用户内存不可读时返回 `None`.
#[must_use]
pub fn read_pollfd(fds_ptr: u64, index: u32) -> Option<PollFd> {
    let mut pfd = PollFd {
        fd: -1,
        events: 0,
        revents: 0,
    };
    let offset = u64::from(index) * core::mem::size_of::<PollFd>() as u64;
    if crate::privileged::syscall::api::read_struct_from_user(fds_ptr + offset, &mut pfd) {
        Some(pfd)
    } else {
        None
    }
}

/// 写回第 `index` 个 `pollfd` 的 `revents`; 失败(用户内存不可写)返回 `false`.
#[must_use]
pub fn write_pollfd(fds_ptr: u64, index: u32, pfd: PollFd) -> bool {
    let offset = u64::from(index) * core::mem::size_of::<PollFd>() as u64;
    crate::privileged::syscall::api::write_struct_to_user(fds_ptr + offset, &pfd)
}

/// 统计有多少个 fd 具备"可登记唤醒源"的资格 (无副作用).
///
/// 只有 0 个时才需要降级轮询; 常规参数下至少有一个 fd 能登记.
#[must_use]
pub fn count_wake_sources(fds_ptr: u64, nfds: u32) -> usize {
    let mut count = 0;
    for index in 0..nfds {
        let Some(pfd) = read_pollfd(fds_ptr, index) else {
            continue;
        };
        if pfd.fd < 0 {
            continue;
        }
        if vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(pfd.fd)).is_some() {
            count += 1;
        }
    }
    count
}

/// 把当前 pid 登记到每个 fd 对应的唤醒源, 返回登记成功数.
///
/// 必须在 `process_block_prepare` 之后调用 (见模块文档的次序契约).
#[must_use]
pub fn register_poll_sources(fds_ptr: u64, nfds: u32, pid: u32) -> usize {
    let mut registered = 0;
    for index in 0..nfds {
        let Some(pfd) = read_pollfd(fds_ptr, index) else {
            continue;
        };
        if pfd.fd < 0 {
            continue;
        }
        if register_fd_source(pfd.fd, pid) {
            registered += 1;
        }
    }
    registered
}

/// 按 fd 列表登记 (供 `select`/`pselect6` 聚合后的 pollfd 列表使用), 返回成功数.
///
/// 与 [`register_poll_sources`] 共用同一逐项逻辑; 调用方同样须先
/// `process_block_prepare`.
#[must_use]
pub fn register_poll_fds(fds: &[i32], pid: u32) -> usize {
    fds.iter()
        .filter(|&&fd| fd >= 0 && register_fd_source(fd, pid))
        .count()
}

/// 单个 fd 的唤醒源登记 — 管道端点优先, 其次对象 token, 最后 fd 槽.
///
/// 供 poll 侧与 `VfsOps::fd_wait_register` (epoll 侧) 共用; 调用方须先
/// `process_block_prepare`.
pub fn register_fd_source(fd: i32, pid: u32) -> bool {
    let Some(handle_id) = vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(fd)) else {
        return false;
    };
    let endpoint = OPEN_FILE_TABLE
        .with_file(handle_id, crate::functions::fs::OpenFile::pipe_endpoint)
        .flatten();
    if let Some((key, is_read)) = endpoint {
        let namespace = &mut crate::privileged::ipc::IPC_NAMESPACE.get_mut();
        return crate::functions::ipc::pipe::pipe_register_waiter(namespace, key, is_read, pid);
    }
    let token = OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| open_file.file().wake_token())
        .unwrap_or(0);
    if token == 0 {
        wake_registry::register_fd(pid, fd)
    } else {
        wake_registry::register_token(pid, token)
    }
}

/// 撤销该 pid 在所有 poll 唤醒源上的登记 (不唤醒).
pub fn unregister_poll_sources(pid: u32) {
    wake_registry::unregister(pid);
    crate::functions::ipc::pipe::pipe_purge_waiter(
        &mut crate::privileged::ipc::IPC_NAMESPACE.get_mut(),
        pid,
    );
}

/// 等待"扫描出现事件 / 超时到期 / 信号到达" (`poll`/`ppoll` 入口).
///
/// 入睡/复扫/收尾的次序与 EINTR 判据统一在
/// `privileged::syscall::wait_core::wait_until` (见该模块文档);
/// 这里只提供 poll 侧的登记与回滚钩子.
///
/// - `timeout_ms < 0` 无限等待; `0` 只扫一遍; `> 0` 等到截止 tick.
/// - `scan` 必须是非阻塞、可重复调用的整个 fd 数组扫描 (返回就绪 fd 数).
/// - `register` 只做登记, 不做判定 (返回成功登记数).
/// - `has_source` 为 `false` 时不允许无限睡, 退化为 10ms 周期重扫.
///
/// # Errors
///
/// 用户内存不可读时透传 `EFAULT`; 等待被未屏蔽信号打断返回 `EINTR`.
pub fn wait_for_events<S, R>(
    timeout_ms: i32,
    has_source: bool,
    scan: S,
    register: R,
) -> Result<i32, Errno>
where
    S: FnMut() -> Result<i32, Errno>,
    R: FnMut(u32) -> usize,
{
    crate::privileged::syscall::wait_core::wait_until(
        timeout_ms,
        has_source,
        scan,
        register,
        unregister_poll_sources,
        |ready: &i32| *ready > 0,
    )
}

/// `nfds == 0` 的 `poll` 退化为纯超时睡眠 (`poll(NULL, 0, t)` 语义).
///
/// 无任何登记, 回滚是空操作 — 不走 poll 的 `unregister_poll_sources`,
/// 避免纯睡眠路径每轮都扫一遍管道表.
///
/// # Errors
///
/// 等待被未屏蔽信号打断返回 `EINTR`.
pub fn sleep_for_timeout(timeout_ms: i32) -> Result<i32, Errno> {
    crate::privileged::syscall::wait_core::wait_until(
        timeout_ms,
        false,
        || Ok(0),
        |_pid| 0,
        |_pid| {},
        |ready: &i32| *ready > 0,
    )
}
