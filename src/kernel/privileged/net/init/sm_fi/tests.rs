use super::*;
use crate::privileged::net::iface_trait::{
    Ipv4Addr as TraitIpv4Addr, Ipv6Addr as TraitIpv6Addr, NetEndpoint as TraitEndpoint,
};

/// R2.1: sockaddr 回写按用户容量截断, `*addrlen` 始终回填实际长度.
#[test]
fn test_write_sockaddr_truncates_to_capacity() {
    let ep = TraitEndpoint::new_v6(TraitIpv6Addr([0x20; 16]), 0x1234);
    let mut buf = [0xAAu8; 28];
    let mut len: u32 = 0;
    // 容量 16 < V6 实际 28 字节: 只写前 16 字节, 其余保持哨兵值.
    // SAFETY: buf/len 为栈上有效可写内存, 长度 28/4 字节.
    unsafe { write_sockaddr(buf.as_mut_ptr(), &mut len, &ep, 16) };
    assert_eq!(len, 28, "addrlen 应回填实际长度");
    assert!(buf[16..].iter().all(|b| *b == 0xAA), "超出容量部分不得写入");

    // 容量 0: 不写 addr, 但仍回填实际长度.
    let mut untouched = [0xBBu8; 28];
    let mut len0: u32 = 0;
    // SAFETY: untouched/len0 为栈上有效可写内存.
    unsafe { write_sockaddr(untouched.as_mut_ptr(), &mut len0, &ep, 0) };
    assert_eq!(len0, 28);
    assert!(untouched.iter().all(|b| *b == 0xBB), "容量 0 不得写入");

    // V4 实际 16 字节: addrlen 回填 16.
    let ep4 = TraitEndpoint::new_v4(TraitIpv4Addr::new(127, 0, 0, 1), 80);
    let mut buf4 = [0u8; 28];
    let mut len4: u32 = 0;
    // SAFETY: buf4/len4 为栈上有效可写内存.
    unsafe { write_sockaddr(buf4.as_mut_ptr(), &mut len4, &ep4, 28) };
    assert_eq!(len4, 16);
    assert_eq!(u16::from_ne_bytes([buf4[0], buf4[1]]), 2, "AF_INET");
}

/// D1: local 端点表写入/读取/清空 往返一致.
#[test]
fn test_local_endpoint_table_roundtrip() {
    // allocate() 重置全部表, 避免索引越界与跨用例污染; 持锁串行化.
    let mut guard = NET_STATE.lock();
    guard.allocate();

    let ep = TraitEndpoint::new_v4(TraitIpv4Addr::new(127, 0, 0, 1), 12345);
    raw::set_socket_local_endpoint(0, Some(ep));
    assert_eq!(raw::socket_local_endpoint(0), Some(ep));

    raw::set_socket_local_endpoint(0, None);
    assert_eq!(raw::socket_local_endpoint(0), None);
}

/// 槽位位图: 分配 → 释放 → 复用闭环, 编号恒落 `[0, MAX_SM_FD)`.
///
/// 位图是 `sm_socket`/`accept` 的槽位唯一来源 (原 fd 分配器退役);
/// 与共享全局位图的其他用例同在 `NET_STATE` 锁下串行化.
#[test]
fn test_slot_alloc_free_realloc() {
    let _guard = NET_STATE.lock();
    slots::free_all();

    let first = slots::alloc().expect("首次分配应成功");
    assert!(first < MAX_SM_FD, "槽位 {first} 应落在上界内");
    assert!(slots::is_allocated(first));

    slots::free(first);
    assert!(!slots::is_allocated(first), "归还后不应再标记占用");

    let second = slots::alloc().expect("归还后应能重新分配");
    assert!(second < MAX_SM_FD);
    slots::free(second);
    slots::free_all();
}

/// 槽位位图: 释放→复用与耗尽边界.
///
/// 与 `test_slot_alloc_free_realloc` 同在 `NET_STATE` 锁下串行化; 若并发
/// 用例在本用例耗尽循环中途 `free_all`, 计数将超过上限 (故必须持锁).
#[test]
fn test_slot_alloc_free_reuse_and_exhaustion() {
    let _guard = NET_STATE.lock();
    slots::free_all();
    let a = slots::alloc().expect("首个槽位应可分配");
    let b = slots::alloc().expect("第二个槽位应可分配");
    assert_ne!(a, b);
    assert!(slots::is_allocated(a) && slots::is_allocated(b));

    slots::free(a);
    assert!(!slots::is_allocated(a));
    assert!(slots::is_allocated(b), "释放相邻槽位不应影响其它槽位");
    assert_eq!(slots::alloc(), Some(a), "释放后的槽位应被复用");

    // 耗尽路径: 分配剩余全部槽位后必须返回 None.
    let mut n = 2;
    while slots::alloc().is_some() {
        n += 1;
        assert!(n <= slots::MAX_SLOTS, "分配数不得超过槽位上限");
    }
    assert_eq!(n, slots::MAX_SLOTS, "耗尽时必须恰好分配 MAX_SLOTS 个槽位");

    slots::free_all();
    assert!(!slots::is_allocated(0) && !slots::is_allocated(slots::MAX_SLOTS - 1));
    assert!(
        !slots::is_allocated(slots::MAX_SLOTS),
        "越界查询必须返回 false"
    );
    slots::free(slots::MAX_SLOTS);
}

/// D2: 连续分配返回互不相同的端口, 且均落在动态端口区间内.
#[test]
fn test_next_ephemeral_unique_and_in_range() {
    let mut guard = NET_STATE.lock();
    guard.allocate();

    let a = next_ephemeral().expect("应能分配临时端口");
    assert!(
        (EPHEMERAL_START..=EPHEMERAL_END).contains(&a),
        "端口 {a} 越界"
    );

    // 登记 a 为已占用, 下次分配必须避开它.
    let ep = TraitEndpoint::new_v4(TraitIpv4Addr::new(0, 0, 0, 0), a);
    raw::set_socket_local_endpoint(0, Some(ep));

    let b = next_ephemeral().expect("应能分配第二个临时端口");
    assert!((EPHEMERAL_START..=EPHEMERAL_END).contains(&b));
    assert_ne!(a, b, "已占用端口不应被再次分配");

    raw::set_socket_local_endpoint(0, None);
}

/// D2: 游标到达区间上界后回绕到区间下界.
#[test]
fn test_next_ephemeral_wraps_to_start() {
    let mut guard = NET_STATE.lock();
    guard.allocate();

    EPHEMERAL_CURSOR.store(EPHEMERAL_END, Ordering::Relaxed);
    let p = next_ephemeral().expect("回绕后应能分配");
    assert_eq!(p, EPHEMERAL_START);
}

/// D4/D5: `endpoint_to_listen` 把通配地址映射为 `None`, 具体地址保留, 端口透传.
#[test]
fn test_endpoint_to_listen_wildcard_mapping() {
    let wildcard = TraitEndpoint::new_v4(TraitIpv4Addr::UNSPECIFIED, 80);
    let l = endpoint_to_listen(wildcard);
    assert_eq!(l.addr, None, "通配地址应映射为 None");
    assert_eq!(l.port, 80);

    let specific = TraitEndpoint::new_v4(TraitIpv4Addr::new(127, 0, 0, 1), 8080);
    let l = endpoint_to_listen(specific);
    assert!(l.addr.is_some(), "具体地址应保留");
    assert_eq!(l.port, 8080);
}

/// D3: 冲突检测按 (地址族, 端口) 判定; 端口不同不冲突.
#[test]
fn test_local_endpoint_in_use_conflict() {
    let mut guard = NET_STATE.lock();
    guard.allocate();

    let ep = TraitEndpoint::new_v4(TraitIpv4Addr::new(0, 0, 0, 0), 80);
    raw::set_socket_local_endpoint(0, Some(ep));

    // 同族同端口 (地址不同) 视为冲突.
    assert!(local_endpoint_in_use(TraitEndpoint::new_v4(
        TraitIpv4Addr::new(1, 2, 3, 4),
        80
    )));
    // 端口不同不冲突.
    assert!(!local_endpoint_in_use(TraitEndpoint::new_v4(
        TraitIpv4Addr::new(0, 0, 0, 0),
        81
    )));

    raw::set_socket_local_endpoint(0, None);
}

/// D3/D4/D5 契约: TCP bind 登记本地端点 + 冲突检测 → listen 状态迁移 →
/// connect 在网络未配置时返回 `-E_NODEV`. connect 成功路径由 QEMU 端到端覆盖.
#[test]
fn test_tcp_bind_listen_connect_contract() {
    // 全程持单次 NET_STATE 锁 (非可重入), 故只调用 *_locked 变体.
    let mut guard = NET_STATE.lock();
    guard.allocate();
    raw::init_sockets();

    // host-test 下 kmalloc 仅 4 KiB early_buffer, 无法经受保护路径分配 TCP
    // 缓冲; 故以 Box::leak 自建 'static 缓冲并直接装配 socket, 绕开 k_malloc.
    let mk_tcp_fd = |slot: usize| {
        // SAFETY: 持 NET_STATE 锁, SocketSet 已初始化.
        let sockets = unsafe { &mut *raw::socket_set() };
        // Box::leak 交出独占所有权并把生命周期提升为 'static, 仅此处持有.
        let rx: &'static mut [u8] = alloc::boxed::Box::leak(
            alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice(),
        );
        let tx: &'static mut [u8] = alloc::boxed::Box::leak(
            alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice(),
        );
        let handle = sockets.add(tcp::Socket::new(
            tcp::SocketBuffer::new(rx),
            tcp::SocketBuffer::new(tx),
        ));
        raw::set_socket_handle(slot, Some(handle));
        raw::set_fd_type(slot, 1);
    };

    // 127.0.0.1:8080 的 sockaddr (NE family + BE port).
    let mut sa = [0u8; 8];
    sa[0..2].copy_from_slice(&(2u16).to_ne_bytes());
    sa[2..4].copy_from_slice(&8080u16.to_be_bytes());
    sa[4..8].copy_from_slice(&[127, 0, 0, 1]);

    let slot = slots::alloc().expect("分配槽位");
    let sid = i32::try_from(slot).expect("槽位号应可入 i32");
    mk_tcp_fd(slot);
    // SAFETY: 持 NET_STATE 锁, sockaddr 为本地栈数组且含 8 字节.
    assert_eq!(
        unsafe { sm_bind_locked(sid, sa.as_ptr(), 8) },
        0,
        "TCP bind 应成功"
    );
    assert_eq!(
        raw::socket_local_endpoint(slot).map(|e| e.port),
        Some(8080),
        "bind 后应登记本地端点"
    );

    // D3 冲突检测: 同族同端口再 bind 应失败.
    let slot2 = slots::alloc().expect("分配第二个槽位");
    let sid2 = i32::try_from(slot2).expect("槽位号应可入 i32");
    mk_tcp_fd(slot2);
    // SAFETY: 同上.
    assert_eq!(
        unsafe { sm_bind_locked(sid2, sa.as_ptr(), 8) },
        -E_ADDRINUSE,
        "同族同端口 bind 应冲突"
    );

    // D4: listen 后 socket 进入 Listen 状态.
    // SAFETY: 同上.
    assert_eq!(unsafe { sm_listen_locked(sid, 1) }, 0, "TCP listen 应成功");
    let handle = raw::socket_handle(slot).expect("槽位应有 handle");
    // SAFETY: 持 NET_STATE 锁, SocketSet 已初始化.
    let state = unsafe { (&*socket_set()).get::<tcp::Socket>(handle).state() };
    assert_eq!(state, tcp::State::Listen, "listen 后应处于 Listen 状态");

    // D4 缺省分支: 未 bind 直接 listen, 应自动分配临时端口并回写 D1 端点表.
    let slot3 = slots::alloc().expect("分配第三个槽位");
    let sid3 = i32::try_from(slot3).expect("槽位号应可入 i32");
    mk_tcp_fd(slot3);
    // SAFETY: 同上.
    assert_eq!(
        unsafe { sm_listen_locked(sid3, 1) },
        0,
        "缺省 listen 应成功"
    );
    let port3 = raw::socket_local_endpoint(slot3)
        .expect("listen 应回写本地端点")
        .port;
    assert!(
        (EPHEMERAL_START..=EPHEMERAL_END).contains(&port3),
        "缺省端口 {port3} 应落在动态区间"
    );

    // D5: 网络未配置时 connect 返回 -E_NODEV.
    let mut dst = [0u8; 8];
    dst[0..2].copy_from_slice(&(2u16).to_ne_bytes());
    dst[2..4].copy_from_slice(&9999u16.to_be_bytes());
    dst[4..8].copy_from_slice(&[127, 0, 0, 1]);
    // SAFETY: 同上.
    assert_eq!(unsafe { sm_connect_locked(sid, dst.as_ptr(), 8) }, -E_NODEV);
    slots::free_all();
}

/// D6 契约: TCP `accept` 的门控与错误分支.
///
/// 成功交接路径 (Established → 新建监听 → 索引交换 → 回写对端) 需要真实
/// socket 缓冲, host-test 下 early_buffer 仅 4 KiB 无法承载, 故由 QEMU
/// 端到端 (accept → recv → send) 覆盖; 此处仅锁定确定性错误分支.
#[test]
fn test_tcp_accept_contract() {
    let mut guard = NET_STATE.lock();
    guard.allocate();
    raw::init_sockets();

    // 与 D3/D4/D5 契约一致: host-test 下以 Box::leak 自建 'static 缓冲装配 socket.
    let mk_tcp_fd = |slot: usize| {
        // SAFETY: 持 NET_STATE 锁, SocketSet 已初始化.
        let sockets = unsafe { &mut *raw::socket_set() };
        let rx: &'static mut [u8] = alloc::boxed::Box::leak(
            alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice(),
        );
        let tx: &'static mut [u8] = alloc::boxed::Box::leak(
            alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice(),
        );
        let handle = sockets.add(tcp::Socket::new(
            tcp::SocketBuffer::new(rx),
            tcp::SocketBuffer::new(tx),
        ));
        raw::set_socket_handle(slot, Some(handle));
        raw::set_fd_type(slot, 1);
    };

    // 无效槽位: 负数 / 超出上界 / 未使用空槽 → -E_BADF.
    // SAFETY: 持 NET_STATE 锁, 地址指针为 null (accept 容忍 NULL).
    assert_eq!(
        unsafe { sm_accept_locked(-1, core::ptr::null_mut(), core::ptr::null_mut()) },
        -E_BADF
    );
    assert_eq!(
        unsafe {
            sm_accept_locked(
                i32::try_from(MAX_SM_FD).expect("上界应可入 i32"),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        },
        -E_BADF
    );
    // allocate() 后未使用的槽 fd_type == 0.
    assert_eq!(
        unsafe {
            sm_accept_locked(
                i32::try_from(MAX_SM_FD - 1).expect("末槽位应可入 i32"),
                core::ptr::null_mut(),
                core::ptr::null_mut(),
            )
        },
        -E_BADF
    );

    // 非 TCP 类型 (fd_type != 1) → -E_NOTSUPP.
    let other_slot = slots::alloc().expect("分配非 TCP 类型槽位");
    let other_sid = i32::try_from(other_slot).expect("槽位号应可入 i32");
    mk_tcp_fd(other_slot);
    raw::set_fd_type(other_slot, 2);
    // SAFETY: 同上.
    assert_eq!(
        unsafe { sm_accept_locked(other_sid, core::ptr::null_mut(), core::ptr::null_mut()) },
        -E_NOTSUPP
    );

    // TCP 槽位但未完成三次握手 (Closed) → -E_AGAIN.
    let tcp_slot = slots::alloc().expect("分配 TCP 槽位");
    let tcp_sid = i32::try_from(tcp_slot).expect("槽位号应可入 i32");
    mk_tcp_fd(tcp_slot);
    // SAFETY: 同上.
    assert_eq!(
        unsafe { sm_accept_locked(tcp_sid, core::ptr::null_mut(), core::ptr::null_mut()) },
        -E_AGAIN
    );
    slots::free_all();
}

/// D9: remote 端点表写入/读取/清空 往返一致 (UDP connect 登记对端的基础).
#[test]
fn test_remote_endpoint_table_roundtrip() {
    let mut guard = NET_STATE.lock();
    guard.allocate();

    let ep = TraitEndpoint::new_v4(TraitIpv4Addr::new(10, 0, 0, 1), 53);
    raw::set_socket_remote_endpoint(0, Some(ep));
    assert_eq!(raw::socket_remote_endpoint(0), Some(ep));

    raw::set_socket_remote_endpoint(0, None);
    assert_eq!(raw::socket_remote_endpoint(0), None);
}

/// D7: `shutdown` 半关闭契约 — 非法槽位 / 非法 how 错误分支, SHUT_RD no-op 返 0,
/// SHUT_WR 保留 socket (与 close 的关键差异: 不回收 handle/fd_type/槽位).
#[test]
fn test_shutdown_contract() {
    let mut guard = NET_STATE.lock();
    guard.allocate();
    raw::init_sockets();

    // 建一个 TCP socket (host-test 下 Box::leak 自建 'static 缓冲, 绕开 k_malloc).
    // SAFETY: 持 NET_STATE 锁, SocketSet 已初始化.
    let sockets = unsafe { &mut *raw::socket_set() };
    let rx: &'static mut [u8] =
        alloc::boxed::Box::leak(alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice());
    let tx: &'static mut [u8] =
        alloc::boxed::Box::leak(alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice());
    let handle = sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(rx),
        tcp::SocketBuffer::new(tx),
    ));
    let slot = slots::alloc().expect("分配槽位");
    let sid = i32::try_from(slot).expect("槽位号应可入 i32");
    raw::set_socket_handle(slot, Some(handle));
    raw::set_fd_type(slot, 1);

    // 非法槽位 → -E_BADF.
    assert_eq!(unsafe { sm_shutdown_locked(-1, 1) }, -E_BADF);
    // 合法 socket 但非法 how (非 0/1/2) → -E_INVAL.
    assert_eq!(unsafe { sm_shutdown_locked(sid, 5) }, -E_INVAL);
    // SHUT_RD(0) → no-op 返 0, socket 保留.
    assert_eq!(unsafe { sm_shutdown_locked(sid, 0) }, 0);
    assert!(raw::fd_type(slot) == 1 && raw::socket_handle(slot).is_some());
    // SHUT_WR(1) → 返 0, 且 socket/槽位 **未被回收** (区别于 close).
    assert_eq!(unsafe { sm_shutdown_locked(sid, 1) }, 0);
    assert_eq!(raw::fd_type(slot), 1, "SHUT_WR 不应改 fd_type");
    assert!(
        raw::socket_handle(slot).is_some(),
        "SHUT_WR 不应 remove socket"
    );
    slots::free_all();
}

/// D8b: `sm_socket_poll` 错误/状态分支 — 非法槽位与空槽 → POLLNVAL;
/// TCP 新建 socket (state Closed) → POLLHUP|POLLERR. 真实收发就绪由 QEMU e2e 覆盖.
#[test]
fn test_socket_poll_contract() {
    let mut guard = NET_STATE.lock();
    guard.allocate();
    raw::init_sockets();

    // 非法槽位 (负数) → POLLNVAL.
    // SAFETY: 调用 *_locked 变体要求持 NET_STATE 锁 (本测试已持 guard); 负值经 as_slot 返 None, 不解引用 socket_set.
    assert_eq!(unsafe { sm_socket_poll_locked(-1, POLLIN) }, POLLNVAL);
    // 段内未使用空槽 (fd_type == 0) → POLLNVAL.
    // SAFETY: 持 NET_STATE 锁 (guard); 空槽 fd_type==0 于取 handle 前早返回 POLLNVAL, 不触碰 socket_set.
    assert_eq!(
        unsafe {
            sm_socket_poll_locked(
                i32::try_from(MAX_SM_FD - 1).expect("末槽位应可入 i32"),
                POLLIN,
            )
        },
        POLLNVAL
    );

    // 建 TCP socket (新建态 Closed), poll 应报 POLLHUP|POLLERR.
    // SAFETY: 持 NET_STATE 锁, SocketSet 已初始化.
    let sockets = unsafe { &mut *raw::socket_set() };
    let rx: &'static mut [u8] =
        alloc::boxed::Box::leak(alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice());
    let tx: &'static mut [u8] =
        alloc::boxed::Box::leak(alloc::vec![0u8; super::super::TCP_BUF_SIZE].into_boxed_slice());
    let handle = sockets.add(tcp::Socket::new(
        tcp::SocketBuffer::new(rx),
        tcp::SocketBuffer::new(tx),
    ));
    let slot = slots::alloc().expect("分配槽位");
    let sid = i32::try_from(slot).expect("槽位号应可入 i32");
    raw::set_socket_handle(slot, Some(handle));
    raw::set_fd_type(slot, 1);

    let rev = unsafe { sm_socket_poll_locked(sid, POLLIN | POLLOUT) };
    assert_ne!(rev & POLLHUP, 0, "Closed TCP 应报 POLLHUP");
    assert_ne!(rev & POLLERR, 0, "Closed TCP 应报 POLLERR");
    slots::free_all();
}
