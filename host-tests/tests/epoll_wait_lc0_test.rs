//! LC-0-b 宿主侧判据: `epoll_wait`/`epoll_pwait` 正超时与循环重扫
//!
//! 三条线:
//! 1. **行为**: 空实例在 `timeout=0` / 无进程上下文时立即返回 0 (不再假睡);
//!    参数与实例校验 (`EINVAL` / `EBADF`) 保持原样;
//! 2. **等待队列**: `WaitQueue::contains` 幂等登记判据 (重复挂入不占第二个槽);
//! 3. **形状锁**: `sys_epoll_wait` 必须走统一等待核心 (不再"timeout>0 直接返回 0"
//!    或单次 `process_block`)、销毁实例前必须先放走等待者、`epoll_pwait` 仍以
//!    临时信号掩码包裹等待.
//!
//! 真实 tick 到期 / 事件唤醒 / `EINTR` 时序无法在宿主侧复现 (无 tick 推进、
//! 无调度切换), 由 LC-0-d 的双架构 `[COMPAT]` 端到端腿负责.

use std::fs;
use std::path::Path;

use edgine::kernel::privileged::ipc::types::{WaitQueue, WaitQueueItem};
use edgine::kernel::privileged::syscall::Errno;
use edgine::kernel::privileged::syscall::epoll::{self as epoll_sys, EpollEvent};

// ============================================================================
// 1. ABI / 行为
// ============================================================================

/// `struct epoll_event` 必须是 Linux 的 packed 12 字节 (events@0, data@4).
///
/// 16 字节对齐版会让外部 musl/glibc 程序的 12 字节步进数组被写越界.
#[test]
fn epoll_event_layout_matches_linux_abi() {
    assert_eq!(
        core::mem::size_of::<EpollEvent>(),
        12,
        "epoll_event 必须 12 字节"
    );
    assert_eq!(core::mem::offset_of!(EpollEvent, events), 0);
    assert_eq!(core::mem::offset_of!(EpollEvent, data), 4);
}

/// 空实例 + `timeout == 0`: 只扫一遍返回 0, 不进阻塞分支.
#[test]
fn empty_instance_zero_timeout_returns_zero() {
    let epfd = epoll_sys::sys_epoll_create(1);
    assert!(epfd > 0, "epoll 实例创建失败: {epfd}");

    // 无兴趣项 ⇒ 就绪表为空; 事件数组地址在此路径上不会被解引用.
    let ret = epoll_sys::sys_epoll_wait(epfd, 0x1000, 2, 0);
    assert_eq!(ret, 0, "空实例 timeout=0 应返回 0, 实际 {ret}");

    epoll_sys::epoll_destroy(epfd.cast_unsigned());
}

/// 宿主侧无当前进程 (`pid == 0`): 正超时必须立即返回 0, 不得入睡.
#[test]
fn positive_timeout_without_process_context_returns_zero() {
    let epfd = epoll_sys::sys_epoll_create(1);
    assert!(epfd > 0, "epoll 实例创建失败: {epfd}");

    let ret = epoll_sys::sys_epoll_wait(epfd, 0x1000, 1, 50);
    assert_eq!(ret, 0, "无进程上下文时正超时应立即返回 0, 实际 {ret}");

    epoll_sys::epoll_destroy(epfd.cast_unsigned());
}

/// 参数/实例校验保持: 非法 `maxevents`/空指针 `EINVAL`, 不存在的实例 `EBADF`.
#[test]
fn epoll_wait_rejects_bad_arguments() {
    assert_eq!(
        epoll_sys::sys_epoll_wait(-1, 0x1000, 1, 0),
        Errno::Einval.as_ret()
    );
    assert_eq!(
        epoll_sys::sys_epoll_wait(1, 0x1000, 0, 0),
        Errno::Einval.as_ret()
    );
    assert_eq!(
        epoll_sys::sys_epoll_wait(1, 0, 1, 0),
        Errno::Einval.as_ret()
    );
    assert_eq!(
        epoll_sys::sys_epoll_wait(0x7FFF_FFFF, 0x1000, 1, 0),
        Errno::Ebadf.as_ret()
    );
}

/// 实例销毁后再等待: `EBADF`, 不进入 10ms 重扫分支.
#[test]
fn destroyed_instance_reports_ebadf() {
    let epfd = epoll_sys::sys_epoll_create(1);
    assert!(epfd > 0);
    epoll_sys::epoll_destroy(epfd.cast_unsigned());

    assert_eq!(
        epoll_sys::sys_epoll_wait(epfd, 0x1000, 1, 0),
        Errno::Ebadf.as_ret()
    );
}

// ============================================================================
// 2. 等待队列
// ============================================================================

/// `contains` 是幂等登记的判据: 只判存在, 不改变队列长度.
#[test]
fn wait_queue_contains_does_not_mutate() {
    let mut queue = WaitQueue::new();
    assert!(!queue.contains(7));
    assert!(queue.add(WaitQueueItem { pid: 7 }));
    assert_eq!(queue.count(), 1);
    assert!(queue.contains(7), "入队后必须可见");
    assert_eq!(queue.count(), 1, "contains 不得增删队列项");

    assert!(queue.remove(7));
    assert!(!queue.contains(7));
    assert!(!queue.remove(7), "重复摘除是空操作");
}

// ============================================================================
// 3. 形状锁: 源码契约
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

/// `sys_epoll_wait` 必须:
/// - 走 `wait_core::wait_until` (统一"置 Blocked → 登记 → 复扫 → 睡"的次序);
/// - 不再有"timeout > 0 直接返回 0"的旧简化说明;
/// - 不再直接 `process_block(...)` (那是无 EINTR / 无超时的单次睡眠).
#[test]
fn sys_epoll_wait_uses_unified_wait_core() {
    let path = Path::new("../src/kernel/privileged/syscall/epoll.rs");
    let src = fs::read_to_string(path).expect("读取 privileged/syscall/epoll.rs 失败");
    let body = pub_fn_body(&src, "pub fn sys_epoll_wait");

    assert!(
        flat(body).contains("wait_core::wait_until("),
        "epoll_wait 必须经统一等待核心:\n{body}"
    );
    assert!(
        !body.contains("当前简化直接返回 0"),
        "旧的\"timeout > 0 直接返回 0\"实现必须删除:\n{body}"
    );
    assert!(
        !flat(body).contains("process_block(current_pid)"),
        "epoll_wait 不得再用单次 process_block:\n{body}"
    );
    assert!(
        flat(body).contains("register_epoll_waiter(epfd_id,pid)"),
        "等待期间必须把 pid 登记进实例 wait_queue:\n{body}"
    );
}

/// 销毁实例前必须摘出并唤醒等待者, 否则等待方永久睡眠.
#[test]
fn epoll_destroy_wakes_waiters_before_removal() {
    let path = Path::new("../src/kernel/privileged/syscall/epoll.rs");
    let src = fs::read_to_string(path).expect("读取 privileged/syscall/epoll.rs 失败");
    let body = pub_fn_body(&src, "pub fn epoll_destroy");

    assert!(
        flat(body).contains("wait_queue.wake_one()"),
        "销毁前必须摘出等待项:\n{body}"
    );
    assert!(
        flat(body).contains("scheduler_unblock("),
        "摘出的等待者必须在锁外 unblock:\n{body}"
    );
    assert!(
        body.find("wait_queue.wake_one()").unwrap() < body.find("instances.remove").unwrap(),
        "必须先在删除实例之前摘出等待者:\n{body}"
    );
}

/// 登记助手必须幂等 (contains 先判) 且真正入队.
#[test]
fn epoll_waiter_registration_is_idempotent() {
    let path = Path::new("../src/kernel/privileged/syscall/epoll.rs");
    let src = fs::read_to_string(path).expect("读取 privileged/syscall/epoll.rs 失败");
    let register = pub_fn_body(&src, "fn register_epoll_waiter");
    let unregister = pub_fn_body(&src, "fn unregister_epoll_waiter");

    assert!(
        flat(register).contains("wait_queue.contains(pid)"),
        "登记前必须查重 (否则重复挂入占满 4 槽):\n{register}"
    );
    assert!(
        flat(register).contains("wait_queue.add(WaitQueueItem{pid})"),
        "登记必须真正入队:\n{register}"
    );
    assert!(
        flat(unregister).contains("wait_queue.remove(pid)"),
        "回滚必须摘除本 pid:\n{unregister}"
    );
}

/// `epoll_pwait` 仍须以临时信号掩码包裹等待 (掩码在等待期生效才可能有 EINTR).
#[test]
fn epoll_pwait_keeps_temporary_sigmask() {
    let path = Path::new("../src/kernel/functions/sync/epoll.rs");
    let src = fs::read_to_string(path).expect("读取 functions/sync/epoll.rs 失败");
    let body = pub_fn_body(&src, "pub fn epoll_pwait_syscall");

    assert!(
        flat(body).contains("with_temporary_sigmask("),
        "epoll_pwait 必须保留临时信号掩码:\n{body}"
    );
    assert!(
        flat(body).contains("epoll_wait_syscall(epfd,events,maxevents,timeout)"),
        "epoll_pwait 必须把等待委托给 epoll_wait:\n{body}"
    );
}
