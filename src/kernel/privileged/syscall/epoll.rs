//! epoll — 事件轮询机制 (TCB)
//!
//! 实现 Linux epoll API: `epoll_create` / `epoll_ctl` / `epoll_wait`.
//!
//! ## 架构
//!
//! ```text
//! epoll_instance (哈希表存储 fd→event 映射, 完整集成 VFS poll + 阻塞语义)
//!   ├── interest_list: 注册的所有 fd + 事件
//!   ├── ready_list:    就绪的 fd + 事件 (epoll_wait 返回)
//!   └── wait_queue:    epoll_wait 阻塞时挂起当前线程
//!
//! epoll_ctl(ADD):  fd → interest_list
//! epoll_ctl(MOD):  修改 interest_list 中的事件
//! epoll_ctl(DEL):  从 interest_list 移除
//! epoll_wait:      ready_list → 用户空间 (无事件则挂入 wait_queue, 调度让出)
//! epoll_pwake(fd): 任意 fd 状态变化 (write/close) 时调用, 唤醒该 fd 注册的 epfd
//! epoll_pwake_token: timerfd 等对象按稳定 token 唤醒所有兴趣 (含 dup/多 epoll)
//! ```
//!
//! ## VFS poll 集成
//!
//! - `check_fd_ready` 调用 `vfs_is_fd_valid` + `vfs_fd_type`, 推断真实事件:
//!   * `file_type=File/Empty` → EPOLLIN | EPOLLOUT (ramfs 内存常驻, 始终可读写)
//!   * `file_type=Dir`        → EPOLLIN (读目录项, 写 EPOLLOUT 不报告)
//!   * `file_type=Dev`        → EPOLLHUP (设备节点无可读字节流, 需驱动层注册)
//!   * `file_type=Symlink`    → EPOLLIN | EPOLLHUP (读 link target 后挂断)
//!   * 无效 fd             → EPOLLERR | EPOLLHUP
//!
//! ## 与 Linux 的差异
//!
//! - `interest_list` 使用 Vec 而非红黑树 (简化实现, fd 数量有限)
//! - `wait_queue` 容量 4 (复用 `ipc::types::WaitQueue` 简化版)
//! - 不支持 EPOLLEXCLUSIVE / EPOLLWAKEUP
//!
//! # Safety
//!
//! - epoll 实例通过全局 ID 分配, 避免指针悬挂
//! - `epoll_pwake` 在文件 I/O 路径 (write/close) 调用, 持锁时不可睡眠
//! - 阻塞在 `epoll_wait` 中调用 `SCHEDULER.yield_to_wait`, 无需额外锁保护

#![deny(missing_docs)]

use crate::privileged::fs::vfs_poll_trait::{VfsPollContext, current_vfs_poll_policy};
use crate::privileged::ipc::{WaitQueue, WaitQueueItem};
use crate::privileged::sync::IrqSpinLock as Mutex;
use crate::privileged::syscall::Errno;
use alloc::vec::Vec;

// ============================================================================
// epoll 常量
// ============================================================================

/// EPOLLIN: 可读事件
pub const EPOLLIN: u32 = 0x001;
/// EPOLLOUT: 可写事件
pub const EPOLLOUT: u32 = 0x004;
/// EPOLLERR: 错误事件
pub const EPOLLERR: u32 = 0x008;
/// EPOLLHUP: 挂断事件
pub const EPOLLHUP: u32 = 0x010;
/// EPOLLRDHUP: 对端关闭
pub const EPOLLRDHUP: u32 = 0x2000;
/// EPOLLET: 边沿触发
pub const EPOLLET: u32 = 1 << 31;
/// EPOLLONESHOT: 一次性事件
pub const EPOLLONESHOT: u32 = 1 << 30;

/// `epoll_ctl` 操作
pub const EPOLL_CTL_ADD: i32 = 1;
/// `epoll_ctl` 操作: 从实例中删除 fd
pub const EPOLL_CTL_DEL: i32 = 2;
/// `epoll_ctl` 操作: 修改 fd 的关注事件
pub const EPOLL_CTL_MOD: i32 = 3;

// ============================================================================
// epoll 数据结构
// ============================================================================

/// `epoll_event` — 用户空间事件结构 (Linux ABI: `packed`, 12 字节)
///
/// 内核原先把 `events: u32` 与 `data: u64` 按 8 字节对齐排布 (16 字节), 与真实
/// Linux `<sys/epoll.h>` 的 packed 12 字节不一致: 外部 musl/glibc 程序的
/// `struct epoll_event[]` 按 12 字节步进, 会被本内核写出数组尾并错位读取.
#[derive(Debug, Clone, Copy)]
#[repr(C, packed)]
pub struct EpollEvent {
    /// 事件掩码 (EPOLLIN | EPOLLOUT | ...)
    pub events: u32,
    /// 用户数据 (64-bit, 透传)
    pub data: u64,
}

/// 内核跟踪的 fd 项
#[derive(Debug, Clone, Copy)]
struct EpollItem {
    /// 监控的 fd (用户注册时用于身份/删除; 求值优先走 `handle_id`)
    fd: i32,
    /// 注册时的 `OpenFile` handle (dup 别名共享; 0 = 无)
    handle_id: u32,
    /// 对象稳定唤醒 token (0 = 只能按 fd 唤醒)
    wake_token: u64,
    /// 事件掩码
    events: u32,
    /// 用户数据
    data: u64,
    /// 是否边沿触发
    is_et: bool,
    /// 是否一次性
    is_oneshot: bool,
    /// 是否已就绪 (oneshot 用)
    ready: bool,
}

/// 就绪队列项 — 带内部 token 供对象销毁时精确清理
#[derive(Debug, Clone, Copy)]
struct ReadyEvent {
    /// 对外事件 (data 透传用户值)
    event: EpollEvent,
    /// 产生该就绪项的对象 token (0 = 按 fd 的普通兴趣)
    token: u64,
}

/// epoll 实例
struct EpollInstance {
    /// 感兴趣列表 (所有注册的 fd)
    interest_list: Vec<EpollItem>,
    /// 就绪列表 (有事件待处理的 fd)
    ready_list: Vec<ReadyEvent>,
    /// 等待队列 (`epoll_wait` 阻塞时挂起线程, `epoll_pwake` 唤醒)
    wait_queue: WaitQueue,
    /// 实例 ID
    id: u64,
}

// ============================================================================
// 全局状态
// ============================================================================

/// epoll 实例表
static EPOLL_INSTANCES: Mutex<Vec<EpollInstance>> = Mutex::new(Vec::new());
/// 下一个 epoll 实例 ID
static NEXT_EPOLL_ID: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(1);

// ============================================================================
// epoll 系统调用实现
// ============================================================================

/// `epoll_create` — 创建 epoll 实例
///
/// `size` 参数在 Linux 2.6.8+ 中被忽略, 但必须 > 0.
/// 返回 epoll fd (当前用实例 ID 代替).
pub fn sys_epoll_create(size: i32) -> i64 {
    if size <= 0 {
        return Errno::Einval.as_ret();
    }

    let id = NEXT_EPOLL_ID.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    let instance = EpollInstance {
        interest_list: Vec::new(),
        ready_list: Vec::new(),
        wait_queue: WaitQueue::new(),
        id,
    };

    EPOLL_INSTANCES.lock().push(instance);

    crate::klog_debug!(Sync, "[epoll] Created instance id={}", id);
    id.cast_signed()
}

/// `epoll_ctl` — 控制 epoll 实例
///
/// - `EPOLL_CTL_ADD`: 注册 fd
/// - `EPOLL_CTL_MOD`: 修改 fd 的事件
/// - `EPOLL_CTL_DEL`: 移除 fd
///
/// `event` 为用户态 `struct epoll_event` 的地址; `EPOLL_CTL_DEL` 时忽略。
#[must_use]
pub fn sys_epoll_ctl(epfd: i64, op: i32, fd: i32, event: u64) -> i64 {
    if epfd <= 0 || fd < 0 {
        return Errno::Ebadf.as_ret();
    }
    if op == EPOLL_CTL_DEL {
        return epoll_ctl_impl(epfd, op, fd, None);
    }
    if op != EPOLL_CTL_ADD && op != EPOLL_CTL_MOD {
        return Errno::Einval.as_ret();
    }
    // 从用户地址读取事件结构 (I4: 用户内存经 privileged 安全代理读取).
    let mut ev = EpollEvent { events: 0, data: 0 };
    if !crate::privileged::userptr::read_struct_from_user(event, &mut ev) {
        return Errno::Efault.as_ret();
    }
    epoll_ctl_impl(epfd, op, fd, Some(ev))
}

/// `epoll_ctl` 内核实现 (不接触用户内存).
fn epoll_ctl_impl(epfd: i64, op: i32, fd: i32, event: Option<EpollEvent>) -> i64 {
    let epfd_id = epfd.cast_unsigned();
    let mut instances = EPOLL_INSTANCES.lock();

    // 查找 epoll 实例
    let Some(idx) = instances.iter().position(|i| i.id == epfd_id) else {
        return Errno::Ebadf.as_ret();
    };

    match op {
        EPOLL_CTL_ADD => {
            // 检查 fd 是否已存在
            if instances[idx]
                .interest_list
                .iter()
                .any(|item| item.fd == fd)
            {
                return Errno::Eexist.as_ret();
            }

            // 事件结构由 sys_epoll_ctl 从用户地址读取并转入; DEL 路径不应到达此处.
            let Some(ev) = event else {
                return Errno::Efault.as_ret();
            };

            let ev_events = ev.events;
            let ev_data = ev.data;

            let (handle_id, wake_token) = crate::privileged::fs::current_vfs_ops()
                .fd_watch_token(fd)
                .unwrap_or((0, 0));
            let item = EpollItem {
                fd,
                handle_id,
                wake_token,
                events: ev_events & !EPOLLET & !EPOLLONESHOT,
                data: ev_data,
                is_et: (ev_events & EPOLLET) != 0,
                is_oneshot: (ev_events & EPOLLONESHOT) != 0,
                ready: false,
            };

            instances[idx].interest_list.push(item);
            crate::klog_debug!(
                Sync,
                "[epoll] ADD fd={} events=0x{:X} to epfd={}",
                fd,
                ev_events,
                epfd_id
            );
        }
        EPOLL_CTL_MOD => {
            let Some(item) = instances[idx].interest_list.iter_mut().find(|i| i.fd == fd) else {
                return Errno::Enoent.as_ret();
            };

            // 事件结构已由 sys_epoll_ctl 从用户地址读取并转入.
            let Some(ev) = event else {
                return Errno::Efault.as_ret();
            };

            let ev_events = ev.events;
            let ev_data = ev.data;

            item.events = ev_events & !EPOLLET & !EPOLLONESHOT;
            item.data = ev_data;
            item.is_et = (ev_events & EPOLLET) != 0;
            item.is_oneshot = (ev_events & EPOLLONESHOT) != 0;
            item.ready = false;

            crate::klog_debug!(
                Sync,
                "[epoll] MOD fd={} events=0x{:X} in epfd={}",
                fd,
                ev_events,
                epfd_id
            );
        }
        EPOLL_CTL_DEL => {
            let token = instances[idx]
                .interest_list
                .iter()
                .find(|i| i.fd == fd)
                .map_or(0, |i| i.wake_token);
            let len_before = instances[idx].interest_list.len();
            instances[idx].interest_list.retain(|i| i.fd != fd);
            if instances[idx].interest_list.len() == len_before {
                return Errno::Enoent.as_ret();
            }

            // 同时从就绪列表移除
            let ready_key = crate::privileged::glue::u64_from_i32(fd);
            instances[idx]
                .ready_list
                .retain(|e| !(e.event.data == ready_key && e.token == token));

            crate::klog_debug!(Sync, "[epoll] DEL fd={} from epfd={}", fd, epfd_id);
        }
        _ => {
            return Errno::Einval.as_ret();
        }
    }

    0
}

/// `epoll_wait` — 等待事件 (真实阻塞语义)
///
/// `maxevents` 必须大于 0.
/// `timeout`: -1=无限等待, 0=非阻塞, >0=毫秒超时.
/// `events` 为用户态 `struct epoll_event` 数组的地址.
/// 返回就绪事件数, 或错误码.
///
/// 与 `poll` 共用 `privileged::syscall::wait_core::wait_until` 的入睡次序:
/// 置 `Blocked` → 登记到实例 `wait_queue` → 权威复扫 → 才真正切走; 醒后
/// 循环重扫, 直到事件 / 到期 / 未屏蔽信号 (`EINTR`). 旧实现只在
/// `timeout == -1` 时睡一次且醒后单次重扫, `timeout > 0` 直接返回 0.
#[must_use]
pub fn sys_epoll_wait(epfd: i64, events: u64, maxevents: i32, timeout: i32) -> i64 {
    if epfd <= 0 || events == 0 || maxevents <= 0 {
        return Errno::Einval.as_ret();
    }

    let epfd_id = epfd.cast_unsigned();
    if !epoll_instance_exists(epfd_id) {
        return Errno::Ebadf.as_ret();
    }

    let ready = match crate::privileged::syscall::wait_core::wait_until(
        timeout,
        true,
        || scan_ready_events(epfd_id, maxevents),
        |pid| register_epoll_waiter(epfd_id, pid),
        |pid| unregister_epoll_waiter(epfd_id, pid),
        |ready: &Vec<EpollEvent>| !ready.is_empty(),
    ) {
        Ok(ready) => ready,
        Err(errno) => return errno.as_ret(),
    };

    // 复制到用户空间
    let count = ready
        .len()
        .min(crate::privileged::glue::usize_from_i32(maxevents));
    for (i, event) in ready[..count].iter().enumerate() {
        // I4: 逐项经 privileged 安全代理写入用户态数组 (含地址范围校验).
        let dst = events + (i as u64) * core::mem::size_of::<EpollEvent>() as u64;
        if !crate::privileged::userptr::write_struct_to_user(dst, event) {
            return Errno::Efault.as_ret();
        }
    }

    crate::klog_debug!(
        Sync,
        "[epoll] WAIT epfd={} returned {} events",
        epfd_id,
        count
    );
    crate::privileged::glue::i64_from_usize(count)
}

/// 实例是否仍存在 (关闭/销毁后 `epoll_wait` 返回 `EBADF`, 不进入等待).
fn epoll_instance_exists(epfd_id: u64) -> bool {
    EPOLL_INSTANCES.lock().iter().any(|i| i.id == epfd_id)
}

/// 扫描实例的全部兴趣, 按 `maxevents` 截断后返回就绪事件快照.
///
/// 锁内只做求值 (不睡眠); 实例在等待期间被销毁时报 `EBADF`.
fn scan_ready_events(epfd_id: u64, maxevents: i32) -> Result<Vec<EpollEvent>, Errno> {
    let instances = EPOLL_INSTANCES.lock();
    let Some(idx) = instances.iter().position(|i| i.id == epfd_id) else {
        return Err(Errno::Ebadf);
    };

    let mut ready_events = Vec::new();
    for item in &instances[idx].interest_list {
        let revents = check_item_ready(item, item.events);
        if revents != 0 {
            ready_events.push(EpollEvent {
                events: revents,
                data: item.data,
            });
        }
        if crate::privileged::glue::low_i32_from_usize(ready_events.len()) >= maxevents {
            break;
        }
    }
    Ok(ready_events)
}

/// 把当前 pid 挂入实例等待队列; 返回 1 = 已登记, 0 = 未登记 (队列满/实例已销毁).
///
/// 必须在 `process_block_prepare` 之后调用 (见 `wait_core` 的次序契约).
/// 重复登记幂等 (实例销毁时排队项可能残留).
fn register_epoll_waiter(epfd_id: u64, pid: u32) -> usize {
    if pid == 0 {
        return 0;
    }
    let mut instances = EPOLL_INSTANCES.lock();
    let Some(instance) = instances.iter_mut().find(|i| i.id == epfd_id) else {
        return 0;
    };

    // 除实例等待队列外, 还要按每个兴趣登记对象级唤醒源: 管道写端/对端 I/O 只
    // 唤醒对象自己的等待队列, 按裸 fd 号匹配的 `epoll_pwake` 找不到跨端点监听方.
    let mut registered = 0usize;
    for item in instance.interest_list.iter().copied() {
        if item.wake_token != 0 {
            if crate::privileged::syscall::poll_wait::register_token(pid, item.wake_token) {
                registered += 1;
            }
        } else if item.fd >= 0
            && crate::privileged::fs::current_vfs_ops().fd_wait_register(item.fd, pid)
        {
            registered += 1;
        }
    }

    if !instance.wait_queue.contains(pid) {
        let _ = instance.wait_queue.add(WaitQueueItem { pid });
        registered += 1;
    }
    usize::from(registered > 0)
}

/// 撤销该 pid 在实例等待队列中的登记 (不唤醒).
fn unregister_epoll_waiter(epfd_id: u64, pid: u32) {
    {
        let mut instances = EPOLL_INSTANCES.lock();
        if let Some(instance) = instances.iter_mut().find(|i| i.id == epfd_id) {
            let _ = instance.wait_queue.remove(pid);
        }
    }
    // 对象级登记 (token 表 / 管道队列 / fd 槽) 一并撤销; 锁外执行, 避免与
    // VFS 侧锁序叠加.
    crate::privileged::syscall::poll_wait::unregister(pid);
    crate::privileged::fs::current_vfs_ops().fd_wait_unregister(pid);
}

// ============================================================================
// epoll_pwake — fd 状态变化唤醒 (供 VFS I/O 路径调用)
// ============================================================================

/// 唤醒等待在指定 fd 上的所有 epoll 实例
///
/// 由 VFS I/O 路径 (write/close/fs 变更) 在持锁外调用, 简单遍历所有 epoll 实例
/// 找到包含该 fd 的实例, 加入就绪列表并唤醒等待者.
///
/// 复杂度 O(N×M), N = epoll 实例数, M = 每个实例的 `interest_list` 大小.
/// 单实例 fd 数量受 maxevents 限制, 性能可接受.
///
/// # REVAL-6.2 拆分
///
/// `epoll_pwake` 本身是**机制** (机制层职责):
/// - 遍历所有 epoll 实例
/// - 找到包含 fd 的实例
/// - 唤醒 `wait_queue` 中的等待者
///
/// 策略层职责 (抽到 `enqueue_ready_for_fd`):
/// - 决策 revents (复用 `check_fd_ready`)
/// - 决策 dedup (避免 `ready_list` 重复)
///
/// # Safety
///
/// - 必须在持有 `fd_table` 锁的 VFS 路径外调用 (避免锁顺序倒置)
/// - 不可在中断上下文睡眠 (本函数不睡眠)
pub fn epoll_pwake(fd: i32) {
    let mut instances = EPOLL_INSTANCES.lock();

    for i in 0..instances.len() {
        // 机制: 检查 interest_list 是否包含该 fd
        if !instance_watches_fd(&instances[i], fd) {
            continue;
        }

        // 策略: 把该 fd 就绪事件加入 ready_list (revents + dedup)
        enqueue_ready_for_fd(&mut instances[i], fd);

        // 机制: 唤醒 wait_queue 中的所有等待者
        while let Some(item) = instances[i].wait_queue.wake_one() {
            crate::privileged::proc::scheduler_unblock(item.pid);
        }
    }
}

/// 机制: 检查 epoll 实例是否在监控指定 fd
///
/// REVAL-6.2: 从 `epoll_pwake` 提取, 保持纯函数特性 (0 unsafe, 无副作用).
#[inline]
fn instance_watches_fd(instance: &EpollInstance, fd: i32) -> bool {
    instance.interest_list.iter().any(|item| item.fd == fd)
}

/// 策略: 把 fd 的就绪事件加入 epoll 实例的 `ready_list`
///
/// REVAL-6.2: 从 `epoll_pwake` 提取, 封装:
/// - revents 计算 (走 `check_fd_ready` → `VfsPollPolicy`)
/// - dedup 检查 (避免同一 fd 重复入队, 与 edge-trigger 配合)
/// - 一次性 (oneshot) 标记
///
/// 返回: 是否成功入队 (true = 新增, false = 重复跳过)
fn enqueue_ready_for_fd(instance: &mut EpollInstance, fd: i32) -> bool {
    // 找到该 fd 在 interest_list 中的位置
    let Some(pos) = instance.interest_list.iter().position(|item| item.fd == fd) else {
        return false;
    };
    enqueue_ready_for_item(instance, pos)
}

/// 策略: 把 `interest_list[pos]` 的就绪事件加入 `ready_list`.
///
/// 有对象 token 的项由 token 唤醒直接报告可读 (timerfd 回调只在 tick 后发
/// token), 不在中断上下文回查 VFS; 无 token 的项仍按 fd 求值.
fn enqueue_ready_for_item(instance: &mut EpollInstance, pos: usize) -> bool {
    let item = instance.interest_list[pos];
    if item.wake_token != 0 {
        let revents = item.events & EPOLLIN;
        if revents == 0 {
            return false;
        }
        if instance
            .ready_list
            .iter()
            .any(|e| e.event.data == item.data && e.token == item.wake_token)
        {
            return false;
        }
        instance.ready_list.push(ReadyEvent {
            event: EpollEvent {
                events: revents,
                data: item.data,
            },
            token: item.wake_token,
        });
        return true;
    }

    let events = item.events;
    let data = item.data;

    // 策略 1: 决策 revents (委托 VfsPollPolicy)
    let revents = check_fd_ready(item.fd, events);
    if revents == 0 {
        return false;
    }

    // 策略 2: dedup (避免 ready_list 重复)
    if instance
        .ready_list
        .iter()
        .any(|e| e.event.data == data && e.token == 0)
    {
        return false;
    }

    // 入队
    instance.ready_list.push(ReadyEvent {
        event: EpollEvent {
            events: revents,
            data,
        },
        token: 0,
    });
    true
}

/// 按对象 token 唤醒所有关注该对象的 epoll 兴趣.
///
/// 用于 timerfd 等匿名对象: 回调只带对象 token, 不依赖数值 fd. 同一 token
/// 可被多个 epoll 实例、同一实例的多个 dup 兴趣同时登记; 每个兴趣各入队一次.
pub fn epoll_pwake_token(token: u64) {
    if token == 0 {
        return;
    }
    let mut instances = EPOLL_INSTANCES.lock();
    for instance in instances.iter_mut() {
        let mut matched = false;
        for pos in 0..instance.interest_list.len() {
            if instance.interest_list[pos].wake_token == token {
                matched = true;
                let _ = enqueue_ready_for_item(instance, pos);
            }
        }
        if matched {
            while let Some(item) = instance.wait_queue.wake_one() {
                crate::privileged::proc::scheduler_unblock(item.pid);
            }
        }
    }
}

/// 对象销毁时移除它在所有 epoll 实例中的兴趣与就绪项.
///
/// 最后一个 fd 关闭时由 `TimerFdContext::release` 调用, 先于 context 内存
/// 归零; 因此 token 不会在地址复用后误唤醒新对象.
pub fn epoll_forget_token(token: u64) {
    if token == 0 {
        return;
    }
    let mut instances = EPOLL_INSTANCES.lock();
    for instance in instances.iter_mut() {
        let before = instance.interest_list.len();
        instance.interest_list.retain(|i| i.wake_token != token);
        instance.ready_list.retain(|e| e.token != token);
        if instance.interest_list.len() != before {
            // 对象关闭后兴趣已消失: 让阻塞在 epoll_wait(-1) 的等待者重扫一次,
            // 避免最后一个 timerfd 关闭后永远等不到事件.
            while let Some(item) = instance.wait_queue.wake_one() {
                crate::privileged::proc::scheduler_unblock(item.pid);
            }
        }
    }
}

// ============================================================================
// 辅助函数
// ============================================================================

/// 检查 fd 是否就绪 (完整集成 VFS)
///
/// REVAL-6.1: 4 种 VFS `file_type` → events 位映射改走 `VfsPollPolicy` trait dispatch
/// (`functions/fs/vfs_poll_policy.rs` 的 `StandardVfsPollPolicy`).
/// 未注册策略时使用 `VfsPollPolicyRef::Fallback` 行为, 与原硬编码一致.
///
/// 仍然在 privileged 处理 (因为这些是 syscall 层的特殊 fd):
///   - 非 inode 特殊对象 (eventfd/signalfd/inotify/timerfd 等): 经
///     `VfsOps::fd_poll_special` 回呼对象级 poll
///   - VFS fd: 委托给 `VfsPollPolicy`
///
/// 与 user 事件掩码做 AND 运算, 只报告 user 关心的位.
fn check_item_ready(item: &EpollItem, events: u32) -> u32 {
    if item.wake_token != 0
        && let Some(raw) =
            crate::privileged::fs::current_vfs_ops().open_file_poll(item.handle_id, events)
    {
        return raw & events;
    }
    check_fd_ready(item.fd, events)
}

fn check_fd_ready(fd: i32, events: u32) -> u32 {
    use crate::privileged::fs::VfsFileType;
    // 1. 非 inode 承载的特殊对象: 对象级 poll 快照
    if let Some(raw) = crate::privileged::fs::current_vfs_ops().fd_poll_special(fd, events) {
        return raw & events;
    }

    // 2. VFS fd 空间 — REVAL-6.1: 委托给 VfsPollPolicy

    // 查询 VFS 真实状态 (经 VfsOps 契约 → 当前进程 fd 表 → OpenFile 元数据源)
    let (valid, file_type) = match crate::privileged::fs::current_vfs_ops().fd_file_type(fd) {
        Some(ft) => (true, ft),
        None => (false, 0u8),
    };

    // M6: 处理非法 file_type
    let Some(vfs_file_type) = VfsFileType::from_u8(file_type) else {
        return 0; // 非法类型视为无事件
    };

    // REVAL-6.1: 通过 VfsPollPolicy trait dispatch 决策
    let ctx = VfsPollContext {
        valid,
        file_type: vfs_file_type,
    };
    let raw_revents = current_vfs_poll_policy().events_for(ctx);

    // 只报告 user 关心的位
    raw_revents & events
}

/// 销毁 epoll 实例
pub fn epoll_destroy(epfd: u64) {
    let mut instances = EPOLL_INSTANCES.lock();
    let Some(idx) = instances.iter().position(|i| i.id == epfd) else {
        return;
    };
    // 先摘出等待者再删实例: 否则 epoll_wait 的等待方永远等不到唤醒.
    let mut waiters = Vec::new();
    while let Some(item) = instances[idx].wait_queue.wake_one() {
        waiters.push(item.pid);
    }
    instances.remove(idx);
    drop(instances);
    for pid in waiters {
        crate::privileged::proc::scheduler_unblock(pid);
    }
    crate::klog_debug!(Sync, "[epoll] Destroyed instance id={}", epfd);
}

// ============================================================================
// host 测试辅助 (只构造对象 token 兴趣, 不依赖 fd 表)
// ============================================================================

#[cfg(test)]
pub(crate) fn test_register_token(token: u64, events: u32, data: u64) -> i64 {
    let id = NEXT_EPOLL_ID.fetch_add(1, core::sync::atomic::Ordering::AcqRel);
    EPOLL_INSTANCES.lock().push(EpollInstance {
        interest_list: alloc::vec![EpollItem {
            fd: -1,
            handle_id: 0,
            wake_token: token,
            events: events & !EPOLLET & !EPOLLONESHOT,
            data,
            is_et: false,
            is_oneshot: false,
            ready: false,
        }],
        ready_list: Vec::new(),
        wait_queue: WaitQueue::new(),
        id,
    });
    id.cast_signed()
}

#[cfg(test)]
pub(crate) fn test_token_registered(epfd: i64, token: u64) -> bool {
    let epfd_id = epfd.cast_unsigned();
    EPOLL_INSTANCES
        .lock()
        .iter()
        .find(|i| i.id == epfd_id)
        .is_some_and(|i| i.interest_list.iter().any(|item| item.wake_token == token))
}

#[cfg(test)]
pub(crate) fn test_token_ready(epfd: i64, data: u64) -> bool {
    let epfd_id = epfd.cast_unsigned();
    EPOLL_INSTANCES
        .lock()
        .iter()
        .find(|i| i.id == epfd_id)
        .is_some_and(|i| i.ready_list.iter().any(|event| event.event.data == data))
}

// ============================================================================
// 内核测试
// ============================================================================

#[cfg(feature = "kernel_test")]
fn test_epoll_create() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};

    let fd = sys_epoll_create(1);
    check!(fd > 0, "epoll_create returns positive fd");

    let fd2 = sys_epoll_create(0);
    check!(fd2 < 0, "epoll_create(0) returns error");

    TestResult::Pass
}

#[cfg(feature = "kernel_test")]
fn test_epoll_ctl_add_del() -> crate::privileged::tests::TestResult {
    use crate::privileged::tests::{TestResult, check};

    let epfd = sys_epoll_create(4);
    check!(epfd > 0, "epoll_create ok");

    let ev = EpollEvent {
        events: EPOLLIN,
        data: 42,
    };
    let ret = epoll_ctl_impl(epfd, EPOLL_CTL_ADD, 3, Some(ev));
    check!(ret == 0, "epoll_ctl ADD ok");

    // 重复添加应失败
    let ret2 = epoll_ctl_impl(epfd, EPOLL_CTL_ADD, 3, Some(ev));
    check!(ret2 < 0, "epoll_ctl ADD duplicate fails");

    // 删除
    let ret3 = epoll_ctl_impl(epfd, EPOLL_CTL_DEL, 3, None);
    check!(ret3 == 0, "epoll_ctl DEL ok");

    TestResult::Pass
}

/// 注册 epoll 子系统的内核测试用例.
#[cfg(feature = "kernel_test")]
pub fn register_epoll_tests() {
    use crate::privileged::tests::runner;
    let r = runner();
    r.register("epoll", "create", test_epoll_create);
    r.register("epoll", "ctl_add_del", test_epoll_ctl_add_del);
}
