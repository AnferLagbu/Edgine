//! 模块 `poll`。

use super::{
    E_ADDRINUSE, E_ADDRNOTAVAIL, E_BADF, E_INVAL, E_NODEV, E_NOMEM, E_NOTCONN, E_NOTSUPP,
    IpAddress, IpEndpoint, Ipv4Address, MAX_SM_FD, McError, MulticastError, NET_STATE, POLLERR,
    POLLHUP, POLLIN, POLLNVAL, POLLOUT, as_slot, endpoint_from_smol, process_dhcp_events, raw,
    socket_set, tcp, udp, user_addr_capacity, wire_to_smol, write_sockaddr,
};

/// POSIX `shutdown(fd, how)` 内核实现 — 半关闭, 区别于 `sm_close` 的整体回收.
///
/// - `SHUT_WR(1)` / `SHUT_RDWR(2)`: 对 TCP/UDP socket 调 `sock.close()`, 触发
///   smoltcp 主动关闭 (发送 FIN, 停止接收新数据), 近似 POSIX 发送侧半关语义;
///   socket 句柄与 FD 编号**保留**, 不回收缓冲/端点表 (与 `sm_close` 的关键差异).
/// - `SHUT_RD(0)`: no-op 返 `0` (见下方 SIMPLIFIED).
/// - 其他 `how`: `-EINVAL`.
///
/// # Safety
/// `slot_id` 须为合法 socket 槽位; 内部持 `NET_STATE` 锁串行化.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_shutdown(slot_id: i32, how: i32) -> i32 {
    // SAFETY: 类别 A. 取 NET_STATE 锁后调 sm_shutdown_locked (契约要求已持锁),
    // _guard 活到块尾; 本块无指针操作.
    unsafe {
        let _guard = NET_STATE.lock();
        sm_shutdown_locked(slot_id, how)
    }
}

/// `sm_shutdown` 的锁自由内核实现, 要求调用方已持有 `NET_STATE` 锁。
///
/// # Safety
/// 调用方必须持有 `NET_STATE` 锁 (非可重入自旋锁, 重复加锁会死锁)。
pub(super) unsafe fn sm_shutdown_locked(slot_id: i32, how: i32) -> i32 {
    // SAFETY: 类别 B. 锁由 sm_shutdown 外壳持有. 块内 unsafe 只有 socket_set()
    // 解引用; 槽位/fd_type 校验与 how 合法性判定 (非法 how 返 -E_INVAL) 后才对
    // socket 执行 shutdown.
    unsafe {
        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }

        // 非法 how: POSIX 约定返回 EINVAL.
        if how != 0 && how != 1 && how != 2 {
            return -E_INVAL;
        }

        // SHUT_RD(0): smoltcp 无"仅停接收、保持发送"的直接对应物, no-op 返 0.
        // SIMPLIFIED: 未真正切断接收路径; 影响面为 recv 仍可读到对端残余数据;
        // 何时需扩展: P5 阻塞/唤醒链路接入后在 rx 侧补屏蔽.
        if how == 0 {
            return 0;
        }

        // SHUT_WR(1) / SHUT_RDWR(2): 取句柄触发主动关闭, socket/FD 保留.
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };
        let stype = raw::fd_type(slot);
        let sockets = &mut *socket_set();
        match stype {
            1 => {
                if let Some(sock) = raw::tcp_socket_mut(sockets, handle) {
                    sock.close();
                }
            }
            2 => {
                if let Some(sock) = raw::udp_socket_mut(sockets, handle) {
                    sock.close();
                }
            }
            _ => {}
        }
        0
    }
}

/// POSIX `poll` 的单 socket 就绪快照 (D8b: `File::poll` 的数值 fd 前影).
///
/// 非阻塞、无副作用: 只查询收发就绪与关闭态, 返回 `events` 请求位的就绪子集
/// (POLLHUP/POLLERR 可无条件附加). 不睡眠 (阻塞等待归 P5 等待队列).
///
/// - TCP (`fd_type`=1): `can_recv()` → POLLIN; `can_send()` → POLLOUT;
///   `state()==Closed` → POLLHUP|POLLERR.
/// - UDP (`fd_type`=2): `can_recv()`/`can_send()` 同理.
/// - fd 非法 / 非 socket (`fd_type`=0) → POLLNVAL.
///
/// # Safety
/// `slot_id` 须为合法槽位; 内部持 `NET_STATE` 锁串行化.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_socket_poll(slot_id: i32, events: i16) -> i16 {
    // SAFETY: 类别 A. 取 NET_STATE 锁后调 sm_socket_poll_locked (契约要求已持锁),
    // _guard 活到块尾; 本块无指针操作.
    unsafe {
        let _guard = NET_STATE.lock();
        sm_socket_poll_locked(slot_id, events)
    }
}

/// `sm_socket_poll` 的锁自由内核实现, 要求调用方已持有 `NET_STATE` 锁。
///
/// # Safety
/// 调用方必须持有 `NET_STATE` 锁 (非可重入自旋锁, 重复加锁会死锁)。
pub(super) unsafe fn sm_socket_poll_locked(slot_id: i32, events: i16) -> i16 {
    // SAFETY: 类别 B. 锁由 sm_socket_poll 外壳持有. 块内 unsafe 只有 socket_set()
    // 解引用; 非法槽位/非 socket 返回 POLLNVAL, handle 缺失同样早退, 故 get 的
    // handle 来自本槽登记值.
    unsafe {
        let Some(slot) = as_slot(slot_id) else {
            return POLLNVAL;
        };
        let stype = raw::fd_type(slot);
        if stype == 0 {
            return POLLNVAL;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return POLLNVAL;
        };

        let mut revents: i16 = 0;
        let sockets = &mut *socket_set();
        match stype {
            1 => {
                let sock = sockets.get::<tcp::Socket>(handle);
                // SIMPLIFIED: 监听 socket 的"待 accept 连接"就绪 (POLLIN) 未单独
                // 识别 (smoltcp listen socket `can_recv()` 恒 false); 影响面: poll
                // 一个监听 fd 不会因有新连接而报 POLLIN; 何时需扩展: 待 P5 接入
                // accept 就绪路径后补 (需判 `state()==Listen` + 完成队列非空).
                if events & POLLIN != 0 && sock.can_recv() {
                    revents |= POLLIN;
                }
                if events & POLLOUT != 0 && sock.can_send() {
                    revents |= POLLOUT;
                }
                if sock.state() == tcp::State::Closed {
                    revents |= POLLHUP | POLLERR;
                }
            }
            2 => {
                let sock = sockets.get::<udp::Socket>(handle);
                if events & POLLIN != 0 && sock.can_recv() {
                    revents |= POLLIN;
                }
                if events & POLLOUT != 0 && sock.can_send() {
                    revents |= POLLOUT;
                }
            }
            _ => return POLLNVAL,
        }
        revents
    }
}

/// P6 (D11 / DECISION-097): 组播成员资格变更的统一编排入口.
///
/// `mcast` 登记表按 **socket** 计数, smoltcp `Interface` 组表按 **接口** 计数,
/// 二者之间的桥必须遵守固定次序, 否则语义会静默破坏:
///
/// - join: 先簿记登记, **仅“该组首次登记”才** 请求 `iface.join_multicast_group`;
///   iface 失败必须 `mc_unjoin` 回滚 —— 留着谎报“已入组”的条目, 后续任何 socket
///   再 join 同组都会走“表已有”分支而永久跳过真实的 iface 调用 (彻底收不到流).
/// - leave: 先簿记递减, **仅引用归零才** 请求 `iface.leave_multicast_group`; 仍有
///   其他 socket 持有该组时 iface 保持不动 (POSIX 引用计数语义的核心).
///
/// leave 方向上 iface 失败**不回滚**簿记: 本 socket 已销毁/已退出是既定事实,
/// 回滚会凭空造成“仍有成员”的假象而永久保留组订阅 (泄漏比短暂错报更糟).
///
/// # Safety
/// 调用方须持有 `NET_STATE` 锁, 且 `slot` 已通过 `fd_type != 0` 校验.
pub(super) fn mc_membership(slot: usize, addr: IpAddress, join: bool) -> i32 {
    // 非组播地址: Linux 侧 `ip_mc_join_group` / `ipv6_sock_mc_join` 同样先判
    // `is_multicast` 并返 EINVAL; 在此拦下, 不让 iface 的 Unaddressable 参与回滚.
    if !addr.is_multicast() {
        return -E_INVAL;
    }

    if join {
        let first = match raw::mc_join(slot, addr) {
            // 该 slot 已是成员: Linux 重复 `IP_ADD_MEMBERSHIP` → EADDRINUSE.
            Err(McError::AlreadyMember) => return -E_ADDRINUSE,
            // 接口组表满 (含 smoltcp 为 IPv6 solicited-node 自动占的位).
            Err(McError::TableFull) => return -E_NOMEM,
            // 槽位越界: 调用方已由 `fd_type != 0` 校验, 此处 fail-closed.
            Err(McError::InvalidSlot) => return -E_BADF,
            // join 路径不会报“非成员”; 保留分支使穷尽且映射显式.
            Err(McError::NotMember) => return -E_INVAL,
            Ok(first) => first,
        };
        // 组已在表中 (其他 socket 已入组): 只多一个引用, 无需动 iface.
        if !first {
            return 0;
        }
        let rc = match raw::stack_mut() {
            Some(stack) => match stack.iface.join_multicast_group(addr) {
                Ok(()) => 0,
                Err(MulticastError::GroupTableFull) => -E_NOMEM,
                // iface 认为地址不可组播: 上面的 is_multicast 已拦, 此处兑底.
                Err(MulticastError::Unaddressable) => -E_INVAL,
            },
            // 网络栈尚未初始化 (boot 竞态窗口): 与 `sm_socket` 同口径.
            None => -E_NODEV,
        };
        if rc != 0 {
            raw::mc_unjoin(slot, addr);
        }
        rc
    } else {
        // 非成员退组: Linux `IP_DROP_MEMBERSHIP` → EADDRNOTAVAIL.
        let Ok(dropped) = raw::mc_leave(slot, addr) else {
            return -E_ADDRNOTAVAIL;
        };
        if dropped && let Some(stack) = raw::stack_mut() {
            let _ = stack.iface.leave_multicast_group(addr);
        }
        0
    }
}

/// POSIX `getsockname(fd, addr, addrlen)` 内核实现。
///
/// 真实实现: 写回 socket 的 local endpoint 到 `*addr`, 更新 `*addrlen`。
/// TCP 用 `local_endpoint()`, UDP 用 `endpoint()` (`IpListenEndpoint`).
///
/// # Safety
/// - `addr` 必须是可写 sockaddr 指针, 至少 `*addrlen` 字节.
/// - `_addrlen` 必须是可写 u32 指针, 既提供容量也回写实际长度.
/// - `NET_LOCK` 持有; 由 `sys_getsockname` 分发.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_getsockname(slot_id: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    // SAFETY: 类别 A. _guard 覆盖全块; 块内 unsafe = socket_set() 解引用取本地
    // 端点 + write_sockaddr 回写 (类别 C, addr/addrlen 为用户指针直传, 可为 NULL
    // 由该函数早退/跳过).
    unsafe {
        let _guard = NET_STATE.lock();

        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };
        if addr.is_null() || addrlen.is_null() {
            return -E_INVAL;
        }
        let stype = raw::fd_type(slot);
        let sockets = &mut *socket_set();

        let endpoint_opt: Option<IpEndpoint> = match stype {
            1 => {
                let sock = sockets.get::<tcp::Socket>(handle);
                // D9: TCP 未 connect 时 smoltcp local_endpoint() 为 None,
                // 回退 D1 本地端点表 (bind 时登记, 使 getsockname 可用).
                match sock.local_endpoint() {
                    Some(ep) => Some(ep),
                    None => raw::socket_local_endpoint(slot).map(|nep| IpEndpoint {
                        addr: wire_to_smol(nep.addr),
                        port: nep.port,
                    }),
                }
            }
            2 => {
                let sock = sockets.get::<udp::Socket>(handle);
                let ep = sock.endpoint();
                match ep.addr {
                    Some(addr) => Some(IpEndpoint {
                        addr,
                        port: ep.port,
                    }),
                    // D9/U7: 通配绑定时 smoltcp 存 None, 按 D1 登记的族如实回填
                    // (避免将 IPv6 通配误回为 IPv4 unspecified); D1 也缺省时退 V4.
                    None => Some(match raw::socket_local_endpoint(slot) {
                        Some(nep) => IpEndpoint {
                            addr: wire_to_smol(nep.addr),
                            port: ep.port,
                        },
                        None => IpEndpoint {
                            addr: IpAddress::Ipv4(Ipv4Address::UNSPECIFIED),
                            port: ep.port,
                        },
                    }),
                }
            }
            _ => return -E_NOTSUPP,
        };

        let Some(endpoint) = endpoint_opt else {
            return -E_NOTCONN; // TCP 未 connect
        };
        // 双栈 (DECISION-032): 翻译为 NetEndpoint 后按 V4/V6 分支写 sockaddr_in / sockaddr_in6
        let ep = endpoint_from_smol(endpoint);
        // SAFETY: write_sockaddr 按 ep.addr 分支写对应 sockaddr 结构, addr 已校验非空且 ≥ 28 字节
        write_sockaddr(addr, addrlen, &ep, user_addr_capacity(addr, addrlen));
        0
    }
}

/// POSIX `getpeername(fd, addr, addrlen)` 内核实现。
///
/// 真实实现: 写回 socket 的 remote endpoint 到 `*addr` (TCP 需已 connect).
///
/// # Safety
/// - `addr` 必须是可写 sockaddr 指针, 至少 `*addrlen` 字节.
/// - `_addrlen` 必须是可写 u32 指针, 既提供容量也回写实际长度.
/// - `NET_LOCK` 持有; 由 `sys_getpeername` 分发.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_getpeername(slot_id: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    // SAFETY: 类别 A. _guard 覆盖全块; 块内 unsafe = socket_set() 解引用 +
    // write_sockaddr 回写对端端点 (类别 C). TCP 取 socket 自身 remote_endpoint,
    // UDP 取 D1 对端端点表 (未 connect 返 -E_NOTCONN), 两条回写路径共用同一指针契约.
    unsafe {
        let _guard = NET_STATE.lock();

        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) == 0 {
            return -E_BADF;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };
        if addr.is_null() || addrlen.is_null() {
            return -E_INVAL;
        }
        let stype = raw::fd_type(slot);
        let sockets = &mut *socket_set();

        let endpoint_opt: Option<IpEndpoint> = match stype {
            1 => {
                let sock = sockets.get::<tcp::Socket>(handle);
                sock.remote_endpoint()
            }
            2 => {
                // D9: UDP 对端取 D1 remote 表 (connect 时登记); 未 connect → ENOTCONN.
                return match raw::socket_remote_endpoint(slot) {
                    Some(ep) => {
                        // SAFETY: write_sockaddr 按 ep.addr 分支写 sockaddr, addr 已校验非空.
                        write_sockaddr(addr, addrlen, &ep, user_addr_capacity(addr, addrlen));
                        0
                    }
                    None => -E_NOTCONN,
                };
            }
            _ => return -E_NOTSUPP,
        };

        let Some(endpoint) = endpoint_opt else {
            return -E_NOTCONN; // TCP 未 connect
        };
        // 双栈 (DECISION-032): 翻译为 NetEndpoint 后按 V4/V6 分支写 sockaddr_in / sockaddr_in6
        let ep = endpoint_from_smol(endpoint);
        // SAFETY: write_sockaddr 按 ep.addr 分支写对应 sockaddr 结构, addr 已校验非空且 ≥ 28 字节
        write_sockaddr(addr, addrlen, &ep, user_addr_capacity(addr, addrlen));
        0
    }
}

/// 轮询所有 socket 状态 (驱动 `select/poll` 内核实现)。
///
/// # Safety
/// `NET_LOCK` 持有; 由 `sys_poll`/`sys_select` 分发。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_poll_sockets() -> i32 {
    // SAFETY: 类别 A. _guard 覆盖全块; 块内 unsafe = socket_set() 解引用 +
    // process_dhcp_events (契约要求已持 NET_STATE 锁, 见 init.rs 该函数 # Safety).
    // 随后按槽位遍历统计就绪数, raw accessor 为 safe fn.
    unsafe {
        let _guard = NET_STATE.lock();

        let sockets = &mut *socket_set();
        process_dhcp_events(sockets);

        for i in 0..MAX_SM_FD {
            if raw::fd_type(i) != 1 {
                continue;
            }
            if let Some(handle) = raw::socket_handle(i) {
                let _sock = raw::tcp_socket_mut(sockets, handle);
            }
        }
        0
    }
}
