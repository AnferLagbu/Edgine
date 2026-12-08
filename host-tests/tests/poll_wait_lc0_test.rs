//! LC-0-a 宿主侧判据: poll/ppoll 真实等待语义
//!
//! 三条线:
//! 1. **ABI / 纯逻辑**: `pollfd` 布局、等待核心的短路与错误透传;
//! 2. **等待队列**: `WaitQueue::remove` 的陈旧项清理 (超时/EINTR 回滚依赖它);
//! 3. **形状锁**: `poll_syscall` 必须走等待核心 (不再忽略 timeout)、无效 fd 报
//!    `POLLNVAL`; `ppoll_syscall` 必须把解析出的毫秒值真正传给等待核心。
//!
//! 真实阻塞/唤醒时序无法在宿主侧复现 (无 tick 推进、无调度器切换),
//! 由 LC-0-d 的双架构 `[COMPAT]` 端到端腿负责; 这里只钉可离线判定的部分.

use std::fs;
use std::path::Path;

use edgine::kernel::functions::fs::poll_wait::{self, PollFd};
use edgine::kernel::privileged::ipc::types::{WaitQueue, WaitQueueItem};
use edgine::kernel::privileged::syscall::Errno;
use edgine::kernel::privileged::syscall::poll_wait as registry;

// ============================================================================
// 1. ABI / 纯逻辑
// ============================================================================

/// `struct pollfd` 必须与 Linux `<poll.h>` 同形: 8 字节, 字段偏移 0/4/6.
///
/// 布局错位会让 `read_struct_from_user` 把用户数组读成垃圾, 且 revents 写回
/// 会覆盖相邻元素.
#[test]
fn pollfd_layout_matches_linux_abi() {
    assert_eq!(core::mem::size_of::<PollFd>(), 8, "pollfd 必须是 8 字节");
    assert_eq!(core::mem::offset_of!(PollFd, fd), 0);
    assert_eq!(core::mem::offset_of!(PollFd, events), 4);
    assert_eq!(core::mem::offset_of!(PollFd, revents), 6);
}

/// 首轮就有事件: 只扫一遍即返回, 不进等待核心的阻塞分支.
#[test]
fn immediate_ready_short_circuits_before_blocking() {
    let mut scans = 0u32;
    let result = poll_wait::wait_for_events(
        50,
        true,
        || {
            scans += 1;
            Ok(2)
        },
        |_| 0,
    );
    assert_eq!(result, Ok(2));
    assert_eq!(scans, 1, "就绪时不得重复扫描/入睡");
}

/// `timeout == 0` 且无事件: 只扫一遍, 返回 0 (非阻塞语义).
#[test]
fn zero_timeout_without_events_returns_zero() {
    let mut scans = 0u32;
    let result = poll_wait::wait_for_events(
        0,
        true,
        || {
            scans += 1;
            Ok(0)
        },
        |_| 0,
    );
    assert_eq!(result, Ok(0));
    assert_eq!(scans, 1);
}

/// 扫描阶段的用户内存错误必须原样上抛 (不能吞成 0), 否则 `poll` 会把
/// EFAULT 伪装成"没有事件".
#[test]
fn scan_error_is_propagated() {
    let result = poll_wait::wait_for_events(0, true, || Err(Errno::Efault), |_| 0);
    assert_eq!(result, Err(Errno::Efault));
}

// ============================================================================
// 2. 等待队列的陈旧项清理
// ============================================================================

/// `WaitQueue::remove` 必须精确摘除目标 pid, 不影响其他等待者, 且幂等.
///
/// LC-0-a 的超时/EINTR 回滚依赖它: 等待项若不摘, 队列会指向已回到用户态的
/// pid (pid 复用时会错醒无关进程).
#[test]
fn wait_queue_remove_drops_only_target_pid() {
    let mut queue = WaitQueue::new();
    assert!(queue.add(WaitQueueItem { pid: 11 }));
    assert!(queue.add(WaitQueueItem { pid: 12 }));
    assert_eq!(queue.count(), 2);

    assert!(queue.remove(11), "目标项应被摘除");
    assert_eq!(queue.count(), 1);
    assert!(!queue.remove(11), "重复摘除必须是空操作");
    assert_eq!(queue.count(), 1);

    assert!(queue.remove(12));
    assert_eq!(queue.count(), 0);
    assert!(!queue.remove(12));
}

// ============================================================================
// 3. 唤醒登记表
// ============================================================================

/// 登记幂等 + 非法参数拒绝 + 无等待者时唤醒为空操作.
///
/// 这里不制造真实等待者 (需要调度器切换), 只钉表的契约: pid 0 拒绝、重复登记
/// 不占第二个槽、唤醒后登记被消费 (第二次唤醒返回 0).
#[test]
fn wake_registry_rejects_pid_zero_and_is_idempotent() {
    const TOKEN: u64 = 0x5A5A_0000_0000_0001;
    assert!(!registry::register_token(0, TOKEN), "pid 0 不得登记");
    assert!(!registry::register_token(7, 0), "token 0 不得登记");

    assert!(registry::register_token(7, TOKEN));
    assert!(registry::register_token(7, TOKEN), "重复登记应幂等成功");
    registry::unregister(7);
    assert_eq!(
        registry::wake_token(TOKEN),
        0,
        "撤销后不得再投递 (重复登记只能占一个槽)"
    );
}

/// fd 型登记同样拒绝 pid 0 / 负 fd.
#[test]
fn fd_registry_rejects_invalid_arguments() {
    assert!(!registry::register_fd(0, 3));
    assert!(!registry::register_fd(9, -1));
    registry::unregister(9);
}

// ============================================================================
// 形状锁: 源码契约
// ============================================================================

/// 提取 `src` 中列首 `pub fn` 起始的顶层函数体 (至下一个列首 `pub fn`/`fn` 前).
fn pub_fn_body<'a>(src: &'a str, sig: &str) -> &'a str {
    let start = src
        .find(sig)
        .unwrap_or_else(|| panic!("未找到函数签名: {sig}"));
    let rest = &src[start + sig.len()..];
    let mut end = rest.len();
    for pat in ["\npub fn ", "\nfn "] {
        if let Some(i) = rest.find(pat) {
            end = end.min(i + 1);
        }
    }
    &src[start..start + sig.len() + end]
}

/// 去空白后的归一文本 (rustfmt 换行不影响判据).
fn flat(body: &str) -> String {
    body.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 去空白与逗号后的归一文本 (用于跨行拆参的调用形状比对).
fn compact(body: &str) -> String {
    body.chars()
        .filter(|c| !c.is_whitespace() && *c != ',')
        .collect()
}

/// `poll_syscall` 必须:
/// - 走 `poll_wait::wait_for_events` 等待核心 (timeout 真正生效);
/// - 不再出现 `_timeout` (未使用参数 = 旧"忽略超时"实现);
/// - fd 无效报 `POLLNVAL` (POSIX), 不再静默视为未就绪.
#[test]
fn poll_syscall_uses_wait_core_and_reports_nval() {
    let path = Path::new("../src/kernel/functions/fs/file_ops.rs");
    let src = fs::read_to_string(path).expect("读取 functions/fs/file_ops.rs 失败");
    let body = pub_fn_body(&src, "pub fn poll_syscall");
    let signature = body.lines().next().unwrap_or_default();

    assert!(
        flat(body).contains("poll_wait::wait_for_events("),
        "poll_syscall 必须经等待核心入睡 (LC-0-a):\n{body}"
    );
    assert!(
        !signature.contains("_timeout"),
        "poll_syscall 不得再有被忽略的 _timeout 参数:\n{signature}"
    );
    assert!(
        flat(body).contains("PollEvents::NVAL.bits()"),
        "fd 无效必须报 POLLNVAL:\n{body}"
    );
    assert!(
        compact(body)
            .contains("vfs_get_fd_handle(crate::functions::intcast::usize_from_i32(pfd.fd))"),
        "fd 有效性仍须由 per-process fd 表判定 (B-9.5 形状锁):\n{body}"
    );
}

/// `ppoll_syscall` 必须把解析出的毫秒值真正传给 `poll_syscall`,
/// 且旧"超时未阻塞"的 SIMPLIFIED 说明不得残留.
#[test]
fn ppoll_syscall_forwards_timeout_to_poll() {
    let path = Path::new("../src/kernel/functions/fs/file_ops.rs");
    let src = fs::read_to_string(path).expect("读取 functions/fs/file_ops.rs 失败");
    let body = pub_fn_body(&src, "pub fn ppoll_syscall");

    assert!(
        flat(body).contains("poll_syscall(fds_ptr,nfds,timeout_ms)"),
        "ppoll 必须把 timeout_ms 传给 poll_syscall:\n{body}"
    );
    assert!(
        !src.contains("SIMPLIFIED: 超时未阻塞"),
        "旧的\"超时未阻塞\"SIMPLIFIED 说明必须删除"
    );
}
