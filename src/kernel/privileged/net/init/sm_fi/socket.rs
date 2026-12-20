//! 模块 `socket`。

use super::endpoint_to_listen;
use super::{
    AtomicU16, BlockReason, E_ADDRINUSE, E_AFNOSUPPORT, E_AGAIN, E_BADF, E_CONNREFUSED,
    E_INPROGRESS, E_INTR, E_INVAL, E_NFILE, E_NODEV, E_NOMEM, E_NOTSUPP, IpListenEndpoint,
    MAX_SM_FD, NET_STATE, Ordering, WAITER_ACCEPT, WAITER_CONNECT, as_slot, endpoint_from_smol,
    get_max_sockets, has_deliverable_signal, hrtimer_clock_read, in_irq_context,
    is_network_initialized, net_add_waiter, net_clear_waiter, parse_endpoint, parse_endpoint_trait,
    process_get_current_pid, raw, scheduler_block, scheduler_schedule, slots, sm_alloc_slot,
    sock_block_deadline, socket_set, tcp, user_addr_capacity, wire_to_smol, write_sockaddr,
};

// ============================================================================
// Socket FFI 实现
// ============================================================================

/// POSIX `socket(domain, type, protocol)` 内核实现。
///
/// 成功返回**槽位编号** (`slot_id`, 非进程 fd): 进程 fd 由 `functions` 侧
/// `SocketFile` 挂入 `OpenFileTable` 后分配, 见 fd 对象模型阶段 3.
/// 任一失败分支 (地址族/类型不支持、socket 构造失败) 都归还已分配槽位,
/// 不留泄漏.
///
/// # Safety
/// - 由 `sys_socket` 系统调用分发, 参数由 syscall 层校验 (cred 检查)。
/// - 必须 `NET_LOCK` 持有。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_socket(domain: i32, sock_type: i32, _protocol: i32) -> i32 {
    // SAFETY: 类别 A. NET_STATE.lock() 的 _guard 覆盖全块; 块内 unsafe 操作是
    // socket_set() 解引用与 raw::socket_open_stub (要求已持锁). 未初始化早退
    // -E_NODEV, 活动槽数按 I-47 先判 active < get_max_sockets() 再分配.
    unsafe {
        if !is_network_initialized() {
            return -E_NODEV;
        }

        let _guard = NET_STATE.lock();

        // I-47: 检查活动 socket 上限 (≤ G_MAX_SOCKETS ≤ MAX_SOCKETS).
        // 运行时可通过 set_max_sockets 调整, 编译期上限 MAX_SOCKETS 静态保证.
        let active: usize = (0..MAX_SM_FD).filter(|&i| raw::fd_type(i) != 0).count();
        if active >= get_max_sockets() {
            return -E_NFILE;
        }

        let Some(slot) = sm_alloc_slot() else {
            return -E_NFILE;
        };

        // REVAL-W W4.2.3.3 (2026-06-25): sm_socket 路径迁移到 raw::socket_open_stub.
        // 统一走 raw 模块 (与 SmoltcpNetStack 共享).
        // 双栈 (DECISION-032): AF_INET(2) 与 AF_INET6(10) 均创建同一 smoltcp socket
        // (smoltcp 层不区分 family, bind/connect 时按 sockaddr 族解析).
        let kind = match (domain, sock_type) {
            (2 | 10, 1) => crate::privileged::net::iface_trait::SocketKind::Tcp,
            (2 | 10, 2) => crate::privileged::net::iface_trait::SocketKind::Udp,
            _ => {
                slots::free(slot);
                return -E_AFNOSUPPORT;
            }
        };
        let sockets = &mut *socket_set();
        if raw::socket_open_stub(sockets, kind, slot).is_none() {
            slots::free(slot);
            return -E_NOMEM;
        }
        i32::try_from(slot).unwrap_or_else(|_| {
            slots::free(slot);
            -E_NFILE
        })
    }
}

// ============================================================================
// D2: 临时端口 (ephemeral port) 分配器
//
// 区间 49152-65535 (IANA 动态/私有端口段), 共 16384 个端口.
// 分配在 NET_STATE 锁下串行进行, 分配结果由调用方写入 D1 local 端点表.
// ============================================================================

/// 临时端口区间下界 (IANA dynamic port range 起点).
pub(super) const EPHEMERAL_START: u16 = 49152;

/// 临时端口区间上界 (含).
pub(super) const EPHEMERAL_END: u16 = 65535;

/// 临时端口总数 (16384).
pub(super) const EPHEMERAL_COUNT: u32 = (EPHEMERAL_END - EPHEMERAL_START) as u32 + 1;

/// 临时端口分配游标 (指向"最近一次分配的候选值").
pub(super) static EPHEMERAL_CURSOR: AtomicU16 = AtomicU16::new(EPHEMERAL_START);

/// 判断某本地端口是否已被任一 FD 占用 (扫 D1 local 端点表).
///
/// 调用方须持有 `NET_STATE` 锁.
pub(super) fn local_port_in_use(port: u16) -> bool {
    (0..MAX_SM_FD).any(|i| raw::socket_local_endpoint(i).is_some_and(|ep| ep.port == port))
}

/// 判断某本地端点 (地址族 + 端口) 是否已被任一 FD 占用 (扫 D1 local 端点表).
///
/// 供 D3 (TCP `bind`) 冲突检测使用. 调用方须持有 `NET_STATE` 锁.
// SIMPLIFIED: 只比较地址族与端口, 不比较具体地址 (如 `0.0.0.0:80` 与 `1.2.3.4:80`
// 视为冲突). 影响面: 同族同端口不同地址的 bind 亦被拒绝, 比 POSIX 严格;
// 扩展时机: 若需精确 POSIX 重叠判定 (通配地址与具体地址的包含关系), 改为逐地址比较.
pub(super) fn local_endpoint_in_use(ep: crate::privileged::net::iface_trait::NetEndpoint) -> bool {
    (0..MAX_SM_FD).any(|i| {
        raw::socket_local_endpoint(i)
            .is_some_and(|e| e.port == ep.port && e.addr.is_v4() == ep.addr.is_v4())
    })
}

/// 分配下一个可用临时端口; 全区间占满返回 `None`.
///
/// 调用方须持有 `NET_STATE` 锁 (游标读改写与 D1 表扫描均在该锁下串行).
// SIMPLIFIED: 游标用 load + store 而非 fetch_add — u16 的 fetch_add 越过 65535
// 会静默回绕到 0 (落在动态端口区间外), 需额外分支修正; 且分配本身必须在
// NET_STATE 锁下串行, 无需 fetch_add 的原子读改写.
// 影响面: 仅本函数; 扩展时机: 若未来需无锁并发分配, 改用 fetch_update.
pub(super) fn next_ephemeral() -> Option<u16> {
    for _ in 0..EPHEMERAL_COUNT {
        let cur = EPHEMERAL_CURSOR.load(Ordering::Relaxed);
        // EPHEMERAL_END == u16::MAX, 故 `>=` 与 `==` 等价 (clippy absurd_extreme_comparisons).
        let candidate = if cur == EPHEMERAL_END {
            EPHEMERAL_START
        } else {
            cur + 1
        };
        EPHEMERAL_CURSOR.store(candidate, Ordering::Relaxed);
        if !local_port_in_use(candidate) {
            return Some(candidate);
        }
    }
    None
}

/// POSIX `bind(fd, addr, addrlen)` 内核实现。
///
/// # Safety
/// - `addr` 必须是有效的 sockaddr 指针, 含 `_addrlen` 字节已初始化。
/// - 由 `sys_bind` 系统调用分发, 调用方验证权限。
/// - `NET_LOCK` 持有。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_bind(slot_id: i32, addr: *const u8, addrlen: u32) -> i32 {
    // SAFETY: 类别 A. 本块只做「取 NET_STATE 锁 + 调 sm_bind_locked」, 后者契约
    // 要求调用方已持该锁, _guard 活到块尾故满足; addr 的 sockaddr 契约原样转交.
    unsafe {
        let _guard = NET_STATE.lock();
        sm_bind_locked(slot_id, addr, addrlen)
    }
}

/// `sm_bind` 的锁自由内核实现, 要求调用方已持有 `NET_STATE` 锁。
///
/// # Safety
/// - `addr` 必须是有效的 sockaddr 指针, 含 `_addrlen` 字节已初始化。
/// - 调用方必须持有 `NET_STATE` 锁 (非可重入自旋锁, 重复加锁会死锁)。
pub(super) unsafe fn sm_bind_locked(slot_id: i32, addr: *const u8, _addrlen: u32) -> i32 {
    // SAFETY: 类别 B. 锁由 sm_bind 外壳持有, 本函数不重复加锁. 块内 unsafe =
    // socket_set() 解引用 + parse_endpoint_trait(addr) 两次 (UDP/TCP 分支各一);
    // 槽位与 fd_type 先校验, handle 缺失早退 -E_BADF, 故 sockets.get_mut 的
    // handle 来自本槽登记值.
    unsafe {
        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };

        let sockets = &mut *socket_set();

        match raw::fd_type(slot) {
            2 => {
                let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                    return -E_BADF;
                };
                // D1: 解析为 trait 端点, 便于写入本地端点表.
                let Some(mut ep) = parse_endpoint_trait(addr) else {
                    return -E_INVAL;
                };
                // D2: port == 0 表示请求内核自动分配临时端口.
                if ep.port == 0 {
                    match next_ephemeral() {
                        Some(port) => ep.port = port,
                        None => return -E_ADDRINUSE,
                    }
                }
                // 通配绑定 (`[::]` / `0.0.0.0`) 必须映射为 `addr: None`:
                // 若置 `Some(::)`, smoltcp 会以 unspecified 作为发送源地址,
                // 且 `UdpSocket::accepts` 会因 `addr != dst` 拒绝所有入向报文
                // (通配语义丢失). 故仅在指定地址时置 `Some`.
                let wildcard = match ep.addr {
                    crate::privileged::net::iface_trait::IpAddr::V4(v4) => v4.is_unspecified(),
                    crate::privileged::net::iface_trait::IpAddr::V6(v6) => v6.is_unspecified(),
                };
                let endpoint = IpListenEndpoint {
                    addr: if wildcard {
                        None
                    } else {
                        Some(wire_to_smol(ep.addr))
                    },
                    port: ep.port,
                };
                match sock.bind(endpoint) {
                    Ok(()) => {
                        // D1: 记录本地端点 (保留通配族地址), 供端口冲突检测.
                        raw::set_socket_local_endpoint(slot, Some(ep));
                        0
                    }
                    Err(_) => -E_ADDRINUSE,
                }
            }
            1 => {
                // D3: TCP 不调用 smoltcp bind (tcp::Socket 无此方法), 仅登记本地端点,
                // 供 listen (D4) / connect (D5) 复用; 通配地址在 D1 表内保留族.
                let Some(mut ep) = parse_endpoint_trait(addr) else {
                    return -E_INVAL;
                };
                // D2: port == 0 表示请求内核自动分配临时端口.
                if ep.port == 0 {
                    match next_ephemeral() {
                        Some(port) => ep.port = port,
                        None => return -E_ADDRINUSE,
                    }
                }
                // D3: 冲突检测 (同族同端口已占用则拒绝).
                if local_endpoint_in_use(ep) {
                    return -E_ADDRINUSE;
                }
                raw::set_socket_local_endpoint(slot, Some(ep));
                0
            }
            _ => -E_NOTSUPP,
        }
    }
}

/// POSIX `listen(fd, backlog)` 内核实现。
///
/// # Safety
/// `NET_LOCK` 持有; 由 `sys_listen` 分发, 调用方验证权限。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_listen(slot_id: i32, backlog: i32) -> i32 {
    // SAFETY: 类别 A. 取 NET_STATE 锁后调 sm_listen_locked (契约要求已持锁),
    // _guard 活到块尾; 本块无其它指针操作.
    unsafe {
        let _guard = NET_STATE.lock();
        sm_listen_locked(slot_id, backlog)
    }
}

/// `sm_listen` 的锁自由内核实现, 要求调用方已持有 `NET_STATE` 锁。
///
/// # Safety
/// 调用方必须持有 `NET_STATE` 锁 (非可重入自旋锁, 重复加锁会死锁)。
pub(super) unsafe fn sm_listen_locked(slot_id: i32, _backlog: i32) -> i32 {
    // SAFETY: 类别 B. 锁由 sm_listen 外壳持有. 块内 unsafe 只有 socket_set()
    // 解引用; 槽位/fd_type/handle 三重校验后才取 tcp::Socket 并置监听.
    unsafe {
        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };

        if raw::fd_type(slot) != 1 {
            return -E_NOTSUPP;
        }

        // D4: 本地端点优先取 D1 表; 缺省时按 D2 分配临时端口并回写.
        let local_ep = match raw::socket_local_endpoint(slot) {
            Some(ep) if ep.port != 0 => ep,
            _ => {
                let Some(port) = next_ephemeral() else {
                    return -E_ADDRINUSE;
                };
                let ep = crate::privileged::net::iface_trait::NetEndpoint::new(
                    crate::privileged::net::iface_trait::IpAddr::V4(
                        crate::privileged::net::iface_trait::Ipv4Addr::UNSPECIFIED,
                    ),
                    port,
                );
                raw::set_socket_local_endpoint(slot, Some(ep));
                ep
            }
        };

        let local = endpoint_to_listen(local_ep);
        let sockets = &mut *socket_set();
        let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
            return -E_BADF;
        };
        match sock.listen(local) {
            Ok(()) => 0,
            Err(_) => -E_INVAL,
        }
    }
}

/// POSIX `accept(fd, addr, addrlen)` 内核实现。
///
/// `blocking` 为调用方 (`SocketFile`) 维护的阻塞属性; 成功返回**新槽位号**,
/// 进程 fd 由 functions 侧包装为新的 `SocketFile` 后分配.
///
/// # Safety
/// - `addr`/`addrlen` 可为 NULL; 非 NULL 时 `addr` 须指向至少 28 字节可写内存,
///   `addrlen` 须指向有效 u32。
/// - `*addrlen` 作为用户缓冲容量: 只回写 `min(容量, 实际长度)` 字节, 并始终把
///   实际长度 (16 / 28) 回填到 `*addrlen`。
/// - `NET_LOCK` 持有; 由 `sys_accept` 分发, 调用方验证权限。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_accept(
    slot_id: i32,
    addr: *mut u8,
    addrlen: *mut u32,
    blocking: bool,
) -> i32 {
    // P5c (DECISION-095): 监听槽暂无已完成握手的连接 (sm_accept_locked 返 -E_AGAIN)
    // 且 fd 阻塞时, 登记 WAITER_ACCEPT 等待者 → 释放 NET_STATE → block+schedule →
    // 回顶重查; poll_network 检测监听槽迁移到 Established/CloseWait 时唤醒. 非阻塞 /
    // 中断路径保留旧 eager -E_AGAIN 语义 (显式 O_NONBLOCK 或不可挂起场景).
    let pid = process_get_current_pid();
    let can_block = pid != 0 && !in_irq_context();
    // P5d (DECISION-096): 阻塞 accept 至就绪 / 信号 (-EINTR) / SO_RCVTIMEO 到点 (-E_AGAIN).
    // 绝对死线首次挂起时算一次, 重挂复用同一绝对值 (不因重挂而延长超时).
    let mut deadline: Option<u64> = None;
    // SAFETY: 类别 A (阻塞 loop 形态). 每轮 NET_STATE.lock() 的 guard 覆盖
    // sm_accept_locked 调用; 挂起前显式 drop(guard) 再 scheduler_block, 不持锁睡眠.
    // addr/addrlen 原样转交 sm_accept_locked (类别 C 契约).
    unsafe {
        loop {
            let guard = NET_STATE.lock();
            let r = sm_accept_locked(slot_id, addr, addrlen);
            if r != -E_AGAIN {
                if let Some(slot) = as_slot(slot_id) {
                    net_clear_waiter(slot, pid);
                }
                return r;
            }
            // -E_AGAIN 唯一来源: 监听槽无可交付连接 (其余错误直接返回, 不挂起).
            let Some(slot) = as_slot(slot_id) else {
                return r;
            };
            if !blocking || !can_block {
                return r;
            }
            // 醒来重查仍无连接: 先判信号 (-EINTR), 再判超时 (-E_AGAIN), 均自摘等待者.
            if has_deliverable_signal(pid) {
                net_clear_waiter(slot, pid);
                return -E_INTR;
            }
            let dl = *deadline.get_or_insert_with(|| {
                // SAFETY: 持 NET_STATE 锁 (guard 存活); sock_block_deadline 读 per-slot 刻度.
                sock_block_deadline(slot, true)
            });
            if dl != 0 && hrtimer_clock_read() >= dl {
                net_clear_waiter(slot, pid);
                return -E_AGAIN;
            }
            if !net_add_waiter(slot, pid, WAITER_ACCEPT, dl) {
                return -E_AGAIN; // 等待者槽满, 保守回退 (见 WAITER_SLOTS SIMPLIFIED)
            }
            drop(guard);
            scheduler_block(BlockReason::WaitingForIo);
            scheduler_schedule();
            // poll_network 唤醒 (就绪/超时) 或信号置 Ready → 回循环顶重锁重查监听槽状态.
        }
    }
}

/// `sm_accept` 的锁自由内核实现, 要求调用方已持有 `NET_STATE` 锁。
///
/// # Safety
/// - `addr`/`addrlen` 同 [`sm_accept`]。
/// - 调用方必须持有 `NET_STATE` 锁 (非可重入自旋锁, 重复加锁会死锁)。
pub(super) unsafe fn sm_accept_locked(slot_id: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    // SAFETY: 类别 B. 锁由 sm_accept 外壳每轮持有. 块内 unsafe = socket_set()
    // 解引用、raw::socket_open_stub 建新槽、回滚路径 k_free 归还缓冲 (指针来自
    // k_malloc 且尚未释放, 归还后立即经 raw setter 置 NULL)、write_sockaddr 回写
    // 对端地址 (类别 C). 槽位交换只改 raw 表内的 handle/缓冲指针值, 不复制缓冲内容.
    unsafe {
        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }
        let listen_slot = slot;
        let Some(conn_handle) = raw::socket_handle(listen_slot) else {
            return -E_BADF;
        };
        if raw::fd_type(listen_slot) != 1 {
            return -E_NOTSUPP;
        }

        let sockets = &mut *socket_set();

        // D6 门控 1: 监听 socket 上存在已完成三次握手的连接.
        // 可接受状态: Established (正常) 与 CloseWait (对端在 accept 前已发 FIN ——
        // 握手完成但数据/FIN 已到达, POSIX accept 仍应交付该连接; 若只认
        // Established, 客户端 send 后立即 shutdown(SHUT_WR) 的场景会让监听槽永久
        // 卡在 CloseWait, accept 永远 EAGAIN).
        let listen_state = sockets.get::<tcp::Socket>(conn_handle).state();
        if listen_state != tcp::State::Established && listen_state != tcp::State::CloseWait {
            return -E_AGAIN;
        }

        // 监听槽 L 的本地端点 (D4 listen 已回写 D1 表); 缺失或端口为 0 视为异常.
        let listener_local = match raw::socket_local_endpoint(listen_slot) {
            Some(ep) if ep.port != 0 => ep,
            _ => return -E_INVAL,
        };

        // D6 门控 2: 活跃 socket 数上限 (与 sm_socket I-47 同口径).
        let active: usize = (0..MAX_SM_FD).filter(|&i| raw::fd_type(i) != 0).count();
        if active >= get_max_sockets() {
            return -E_NFILE;
        }

        // 步骤 2: 为新连接分配槽位 (与监听槽同一位图空间, 编号全局唯一).
        let Some(conn_slot) = sm_alloc_slot() else {
            return -E_NFILE;
        };

        // 步骤 3: 在槽 n 建新监听 socket (新 handle + 新缓冲).
        // socket_open_stub 失败时已内部归还缓冲, 此处只需归还槽位.
        let kind = crate::privileged::net::iface_trait::SocketKind::Tcp;
        let Some(new_handle) = raw::socket_open_stub(sockets, kind, conn_slot) else {
            slots::free(conn_slot);
            return -E_NOMEM;
        };

        // 步骤 4: 新 socket 立即进入 Listen, 交接前监听即就位 (消除监听槽空闲窗口).
        // listener_local.port != 0 (门控保证) 且新 socket 处于 Closed, listen 必然
        // 成功; Err 分支为防御性回滚 (自建内联清理, sm_close 自锁不可复用).
        let listen_failed = raw::tcp_socket_mut(sockets, new_handle)
            .is_none_or(|sock| sock.listen(endpoint_to_listen(listener_local)).is_err());
        if listen_failed {
            let _ = raw::remove_socket(sockets, new_handle);
            // 回滚: conn_slot 的两个 buffer 指针均来自 k_malloc 分配且尚未释放,
            // 此处归还后立即置 NULL (所在函数体已在 unsafe 块内).
            if !raw::tcp_rx_buf(conn_slot).is_null() {
                crate::privileged::mm::k_free(raw::tcp_rx_buf(conn_slot));
            }
            if !raw::tcp_tx_buf(conn_slot).is_null() {
                crate::privileged::mm::k_free(raw::tcp_tx_buf(conn_slot));
            }
            raw::set_tcp_rx_buf(conn_slot, core::ptr::null_mut());
            raw::set_tcp_tx_buf(conn_slot, core::ptr::null_mut());
            raw::set_socket_handle(conn_slot, None);
            raw::set_fd_type(conn_slot, 0);
            slots::free(conn_slot);
            return -E_INVAL;
        }

        // 步骤 5: 索引交换 (O(1) 值交换, 无内存拷贝).
        // 槽 L 与槽 n 互换 handle 与 TCP 缓冲: 槽 n 承接已连接会话, 槽 L 承接新监听.
        // 两槽 fd_type 恒为 1; D1 local 两槽均写监听本地端点.
        let listener_bufs = (raw::tcp_rx_buf(listen_slot), raw::tcp_tx_buf(listen_slot));
        let fresh_bufs = (raw::tcp_rx_buf(conn_slot), raw::tcp_tx_buf(conn_slot));
        raw::set_socket_handle(conn_slot, Some(conn_handle));
        raw::set_socket_handle(listen_slot, Some(new_handle));
        raw::set_tcp_rx_buf(conn_slot, listener_bufs.0);
        raw::set_tcp_tx_buf(conn_slot, listener_bufs.1);
        raw::set_tcp_rx_buf(listen_slot, fresh_bufs.0);
        raw::set_tcp_tx_buf(listen_slot, fresh_bufs.1);
        raw::set_socket_local_endpoint(conn_slot, Some(listener_local));
        raw::set_socket_local_endpoint(listen_slot, Some(listener_local));

        // 步骤 6: 从已连接会话回写对端地址 (沿用 getsockname/getpeername 直写约定).
        if let Some(remote) = sockets.get::<tcp::Socket>(conn_handle).remote_endpoint() {
            let ep = endpoint_from_smol(remote);
            write_sockaddr(addr, addrlen, &ep, user_addr_capacity(addr, addrlen));
        }

        // 步骤 7: 返回承载已连接会话的新槽位号; 监听槽 L 持续可用.
        i32::try_from(conn_slot).unwrap_or_else(|_| {
            slots::free(conn_slot);
            -E_NFILE
        })
    }
}

/// POSIX `connect(fd, addr, addrlen)` 内核实现。
///
/// `blocking` 为调用方 (`SocketFile`) 维护的阻塞属性.
///
/// # Safety
/// `addr` 必须指向有效的 sockaddr 结构, 至少 `_addrlen` 字节。
/// `NET_LOCK` 持有。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_connect(
    slot_id: i32,
    addr: *const u8,
    addrlen: u32,
    blocking: bool,
) -> i32 {
    // P5c (DECISION-095, A2): TCP connect 发起 SYN 后进入 SynSent, 需等握手完成.
    // 阻塞 fd → 登记 WAITER_CONNECT 挂起, poll_network 检测 Established(成功)/Closed
    // (失败) 唤醒; 非阻塞 / 中断路径 → 发起后返 -E_INPROGRESS (POSIX 异步 connect).
    // UDP connect 为同步登记 (sm_connect_locked 内即时完成), 不涉及等待.
    // Phase A: 单发发起 (含参数/NET_CONFIGURED/UDP 同步/连接错误映射), 复用 locked.
    // SAFETY: 类别 A. 本块取 NET_STATE 锁后调 sm_connect_locked (契约要求已持锁),
    // guard 活到块尾; addr 的 sockaddr 契约原样转交 (类别 C).
    let rc = unsafe {
        let _guard = NET_STATE.lock();
        sm_connect_locked(slot_id, addr, addrlen)
    };
    if rc != 0 {
        return rc; // 发起即失败 (E_BADF/E_NODEV/E_INVAL/E_CONNREFUSED)
    }
    // Phase B: 仅 TCP 可能处于握手进行中; UDP (fd_type!=1) 同步完成直接返 0.
    let pid = process_get_current_pid();
    let can_block = pid != 0 && !in_irq_context();
    // P5d (DECISION-096): 阻塞 connect 叠加信号 (-EINTR) 与 SO_SNDTIMEO (-E_INPROGRESS)
    // 两条退出 (绝对死线首次挂起算一次、重挂复用).
    let mut deadline: Option<u64> = None;
    // SAFETY: 类别 A (阻塞 loop 形态). 每轮重新取 NET_STATE 锁, 块内 unsafe =
    // socket_set() 共享解引用读 TCP 状态 (判 Established/Closed); 挂起前释放 guard,
    // 不持锁睡眠. UDP (fd_type != 1) 同步完成直接返 0.
    unsafe {
        loop {
            let guard = NET_STATE.lock();
            let Some(slot) = as_slot(slot_id) else {
                return 0;
            };
            if raw::fd_type(slot) != 1 {
                net_clear_waiter(slot, pid);
                return 0; // UDP: connect 同步登记完成
            }
            let Some(handle) = raw::socket_handle(slot) else {
                net_clear_waiter(slot, pid);
                return 0;
            };
            let st = (&*socket_set()).get::<tcp::Socket>(handle).state();
            match st {
                tcp::State::Established => {
                    net_clear_waiter(slot, pid);
                    return 0;
                }
                tcp::State::Closed => {
                    // SIMPLIFIED: smoltcp Closed 不区分失败原因 (RST vs 其内部超时),
                    // 统一近似 ECONNREFUSED. P5d (DECISION-096) 已落 SO_SNDTIMEO: 用户态
                    // 连接超时经下行 SynSent 死线分支返 -E_INPROGRESS (有别于 refused);
                    // 唯 Closed 自身成因仍不可细分.
                    net_clear_waiter(slot, pid);
                    return -E_CONNREFUSED;
                }
                tcp::State::SynSent | tcp::State::SynReceived => {
                    if !blocking || !can_block {
                        return -E_INPROGRESS; // 非阻塞 / 不可挂起: 异步进行中
                    }
                    // P5d: 醒来仍 SynSent/SynReceived → 先判信号, 再判超时.
                    // SIMPLIFIED: 返 -EINTR/-E_INPROGRESS 后 smoltcp 仍处 SynSent (后台续接握手),
                    // 不同于 Linux “connect 被打断后 socket 状态未定义”; 用户可后续 getsockopt SO_ERROR 查询.
                    if has_deliverable_signal(pid) {
                        net_clear_waiter(slot, pid);
                        return -E_INTR;
                    }
                    let dl = *deadline.get_or_insert_with(|| {
                        // SAFETY: 持 NET_STATE 锁 (guard 存活); sock_block_deadline 读 per-slot 刻度.
                        sock_block_deadline(slot, false)
                    });
                    if dl != 0 && hrtimer_clock_read() >= dl {
                        net_clear_waiter(slot, pid);
                        return -E_INPROGRESS; // SO_SNDTIMEO 到点: 握手未完成, 保守异步语义
                    }
                    if !net_add_waiter(slot, pid, WAITER_CONNECT, dl) {
                        return -E_INPROGRESS; // 等待者槽满: 保守回退非阻塞语义
                    }
                    drop(guard);
                    scheduler_block(BlockReason::WaitingForIo);
                    scheduler_schedule();
                    // poll_network 唤醒 (Established/Closed/超时) 或信号 → 回顶重查握手结果.
                }
                _ => {
                    // 其他态 (罕见) 视为完成.
                    net_clear_waiter(slot, pid);
                    return 0;
                }
            }
        }
    }
}

/// `sm_connect` 的锁自由内核实现, 要求调用方已持有 `NET_STATE` 锁。
///
/// # Safety
/// - `addr` 必须指向有效的 sockaddr 结构, 至少 `_addrlen` 字节。
/// - 调用方必须持有 `NET_STATE` 锁 (非可重入自旋锁, 重复加锁会死锁)。
pub(super) unsafe fn sm_connect_locked(slot_id: i32, addr: *const u8, _addrlen: u32) -> i32 {
    // SAFETY: 类别 B. 锁由 sm_connect 外壳持有. 块内 unsafe = parse_endpoint(addr)
    // (类别 C) 与 socket_set() 解引用 (TCP/UDP 两分支各一); 槽位/fd_type/handle
    // 校验后才取 socket, 端点表登记经 raw accessor.
    unsafe {
        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };

        if !crate::privileged::net::NET_CONFIGURED.load(Ordering::Acquire) {
            return -E_NODEV;
        }

        let Some(endpoint) = parse_endpoint(addr) else {
            return -E_INVAL;
        };

        // D9: UDP connect — 登记对端到 D1 remote 表; 未 bind 时按 D2 分配临时端口并 bind.
        if raw::fd_type(slot) == 2 {
            let net_remote = endpoint_from_smol(endpoint);
            raw::set_socket_remote_endpoint(slot, Some(net_remote));

            // 已显式 bind (port != 0) 则无需再分配临时端口.
            let need_bind = match raw::socket_local_endpoint(slot) {
                Some(ep) => ep.port == 0,
                None => true,
            };
            if !need_bind {
                return 0;
            }
            let Some(port) = next_ephemeral() else {
                raw::set_socket_remote_endpoint(slot, None);
                return -E_ADDRINUSE;
            };
            let sockets = &mut *socket_set();
            let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                return -E_BADF;
            };
            return if let Ok(()) = sock.bind(IpListenEndpoint { addr: None, port }) {
                raw::set_socket_local_endpoint(
                    slot,
                    Some(crate::privileged::net::iface_trait::NetEndpoint::new(
                        crate::privileged::net::iface_trait::IpAddr::V4(
                            crate::privileged::net::iface_trait::Ipv4Addr::UNSPECIFIED,
                        ),
                        port,
                    )),
                );
                0
            } else {
                raw::set_socket_remote_endpoint(slot, None);
                -E_ADDRINUSE
            };
        }

        if raw::fd_type(slot) != 1 {
            return -E_NOTSUPP;
        }

        // D5: 本地端点取 D1 表; 缺省时按 D2 分配临时端口并回写.
        // 必须在 `stack_mut()` 之前完成 D1/D2 写入: `stack_mut()` 返回
        // `&'static mut NetworkStack`, 与 `set_socket_local_endpoint` 路径对
        // `NET_STATE` 的访问构成别名, 故先写后借.
        let local_ep = match raw::socket_local_endpoint(slot) {
            Some(ep) if ep.port != 0 => ep,
            _ => {
                let Some(port) = next_ephemeral() else {
                    return -E_ADDRINUSE;
                };
                let ep = crate::privileged::net::iface_trait::NetEndpoint::new(
                    crate::privileged::net::iface_trait::IpAddr::V4(
                        crate::privileged::net::iface_trait::Ipv4Addr::UNSPECIFIED,
                    ),
                    port,
                );
                raw::set_socket_local_endpoint(slot, Some(ep));
                ep
            }
        };
        let local = endpoint_to_listen(local_ep);

        let Some(stack) = raw::stack_mut() else {
            return -E_NODEV;
        };

        let sockets = &mut *socket_set();
        let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
            return -E_BADF;
        };

        match sock.connect(stack.iface.context(), endpoint, local) {
            Ok(()) => 0,
            Err(tcp::ConnectError::Unaddressable) => -E_INVAL,
            Err(_) => -E_CONNREFUSED,
        }
    }
}
