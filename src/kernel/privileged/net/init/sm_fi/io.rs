//! 模块 `io`。

use super::{
    BlockReason, E_AGAIN, E_BADF, E_CONNRESET, E_INTR, E_INVAL, E_NOTCONN, E_NOTSUPP, IpEndpoint,
    MSG_DONTWAIT, NET_STATE, WAITER_READ, WAITER_WRITE, as_slot, endpoint_from_smol,
    has_deliverable_signal, hrtimer_clock_read, in_irq_context, net_add_waiter, net_clear_waiter,
    parse_endpoint, process_get_current_pid, raw, scheduler_block, scheduler_schedule,
    sock_block_deadline, socket_set, user_addr_capacity, wire_to_smol, write_sockaddr,
};

/// POSIX `send(fd, buf, len, flags)` 内核实现。
///
/// # Safety
/// `buf` 必须指向至少 `len` 字节的有效可读内存, 内存必须在调用期间保持有效。
/// `NET_LOCK` 持有; 由 `sys_send` 分发, cred 校验已通过。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_send(
    slot_id: i32,
    buf: *const u8,
    len: u32,
    flags: i32,
    blocking: bool,
) -> i32 {
    // P5b (DECISION-094): TCP 发送缓冲满 (can_send=false) 且连接存活时, 阻塞 fd
    // 登记 WAITER_WRITE 等待者 → 释放 NET_STATE → block+schedule → 回顶重查.
    // P5d (DECISION-096): MSG_DONTWAIT 本次非阻塞 (立即 -E_AGAIN); 阻塞时叠加信号
    // (-EINTR) 与 SO_SNDTIMEO (-E_AGAIN) 两条退出. MSG_NOSIGNAL 无效果 (本核无 SIGPIPE).
    let dontwait = (flags & MSG_DONTWAIT) != 0;
    let pid = process_get_current_pid();
    let can_block = pid != 0 && !in_irq_context();
    let mut deadline: Option<u64> = None;
    // SAFETY: 类别 A (阻塞 loop 形态). 每轮取 NET_STATE 锁, 块内 unsafe 只有
    // socket_set() 解引用; buf/len 的有效性由 `sm_send` 入参契约约束 (send/sendto
    // 路径传的是已 copy-in 的内核 Vec), 挂起前释放 guard.
    unsafe {
        loop {
            let guard = NET_STATE.lock();

            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            if raw::fd_type(slot) == 0 {
                return -E_BADF;
            }
            let Some(handle) = raw::socket_handle(slot) else {
                return -E_BADF;
            };
            if buf.is_null() || len == 0 {
                return -E_INVAL;
            }
            let blocking = blocking && !dontwait;

            let sockets = &mut *socket_set();
            let data = core::slice::from_raw_parts(buf, len as usize);

            // Some(r) = 本次可完成 (返 r); None = TCP 可发送性未就绪且需阻塞.
            // 非阻塞 / 中断路径 / idle 保持旧 eager 语义 (不改变既有返回值).
            let done: Option<i32> = match raw::fd_type(slot) {
                1 => {
                    let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    if !sock.is_open() {
                        Some(-E_CONNRESET)
                    } else if sock.can_send() || !(blocking && can_block) {
                        Some(sock.send_slice(data).map_or(-E_CONNRESET, |n| {
                            crate::privileged::glue::low_i32_from_usize(n)
                        }))
                    } else {
                        None // 阻塞 fd + 连接存活 + 缓冲满 → 挂起等可写
                    }
                }
                2 => {
                    // D9: UDP send 依赖 connect 登记的对端 (D1 remote 表); 未 connect → ENOTCONN.
                    let Some(remote) = raw::socket_remote_endpoint(slot) else {
                        return -E_NOTCONN;
                    };
                    let smol = IpEndpoint {
                        addr: wire_to_smol(remote.addr),
                        port: remote.port,
                    };
                    let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    // UDP 数据报: 维持原语义, 不阻塞 (send 侧无"半包等待"概念).
                    Some(match sock.send_slice(data, smol) {
                        Ok(()) => len.cast_signed(),
                        Err(_) => -E_CONNRESET,
                    })
                }
                _ => Some(-E_NOTSUPP),
            };

            if let Some(r) = done {
                net_clear_waiter(slot, pid);
                return r;
            }
            // None 仅在 (blocking && can_block && TCP 缓冲满) 产生 → P5d: 判信号/超时后挂起.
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
                return -E_AGAIN;
            }
            if !net_add_waiter(slot, pid, WAITER_WRITE, dl) {
                return -E_AGAIN; // 等待者槽满, 保守回退 (见 WAITER_SLOTS SIMPLIFIED)
            }
            drop(guard);
            scheduler_block(BlockReason::WaitingForIo);
            scheduler_schedule();
            // 被 poll_network 唤醒 → 回循环顶重锁重查 can_send.
        }
    }
}

/// POSIX `recv(fd, buf, len, flags)` 内核实现。
///
/// # Safety
/// `buf` 必须指向至少 `len` 字节的有效可写内存, 内存必须在调用期间保持有效。
/// `NET_LOCK` 持有; 由 `sys_recv` 分发。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_recv(
    slot_id: i32,
    buf: *mut u8,
    len: u32,
    flags: i32,
    blocking: bool,
) -> i32 {
    // P5b (DECISION-094): TCP 空缓冲且连接存活 / UDP 无数据报时, 阻塞 fd 登记
    // WAITER_READ → 释放 NET_STATE → block+schedule → 回顶重查. 连接关闭 (EOF) 由
    // poll_network 的 dead 分支唤醒, 避免阻塞挂死.
    // P5d (DECISION-096): MSG_DONTWAIT 本次非阻塞 (立即); 阻塞时叠加信号 (-EINTR) 与
    // SO_RCVTIMEO (-E_AGAIN). SIMPLIFIED: MSG_PEEK 仍未实现 (捐视语义, 归后续轮).
    let dontwait = (flags & MSG_DONTWAIT) != 0;
    let pid = process_get_current_pid();
    let can_block = pid != 0 && !in_irq_context();
    let mut deadline: Option<u64> = None;
    // SAFETY: 类别 A (阻塞 loop 形态). 每轮取 NET_STATE 锁, 块内 unsafe 只有
    // socket_set() 解引用; buf/len 的有效性由 `sm_recv` 入参契约约束 (recvfrom_syscall
    // 传内核栈 bounce 缓冲), 挂起前释放 guard.
    unsafe {
        loop {
            let guard = NET_STATE.lock();

            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            if raw::fd_type(slot) == 0 {
                return -E_BADF;
            }
            let Some(handle) = raw::socket_handle(slot) else {
                return -E_BADF;
            };
            if buf.is_null() || len == 0 {
                return -E_INVAL;
            }
            let blocking = blocking && !dontwait;

            let sockets = &mut *socket_set();
            let data = core::slice::from_raw_parts_mut(buf, len as usize);

            // Some(r) = 本次可完成; None = 未就绪且需阻塞. 非阻塞/中断路径保持旧 eager 语义.
            let done: Option<i32> = match raw::fd_type(slot) {
                1 => {
                    let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    if sock.can_recv() {
                        Some(
                            sock.recv_slice(data)
                                .map_or(0, crate::privileged::glue::low_i32_from_usize),
                        )
                    } else if !sock.is_open() {
                        Some(-E_CONNRESET) // 无数据且连接关闭 (沿用旧 eager 语义: 未细分 EOF/RST)
                    } else if blocking && can_block {
                        None // 连接存活且空 → 阻塞等可读
                    } else {
                        Some(0) // 非阻塞 empty+open: 旧行为返 0
                    }
                }
                2 => {
                    let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    if sock.can_recv() {
                        Some(sock.recv_slice(data).map_or(-E_AGAIN, |(n, _meta)| {
                            crate::privileged::glue::low_i32_from_usize(n)
                        }))
                    } else if blocking && can_block {
                        None
                    } else {
                        Some(-E_AGAIN) // 非阻塞空: 旧行为返 -E_AGAIN
                    }
                }
                _ => Some(-E_NOTSUPP),
            };

            if let Some(r) = done {
                net_clear_waiter(slot, pid);
                return r;
            }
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
            if !net_add_waiter(slot, pid, WAITER_READ, dl) {
                return -E_AGAIN; // 等待者槽满, 保守回退 (见 WAITER_SLOTS SIMPLIFIED)
            }
            drop(guard);
            scheduler_block(BlockReason::WaitingForIo);
            scheduler_schedule();
        }
    }
}

/// POSIX `sendto(fd, buf, len, flags, addr, addrlen)` 内核实现。
///
/// # Safety
/// `buf`/`addr` 必须是有效指针, 内存至少含 `len`/`_addrlen` 字节。
/// `NET_LOCK` 持有; 由 `sys_sendto` 分发。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_sendto(
    slot_id: i32,
    buf: *const u8,
    len: u32,
    flags: i32,
    addr: *const u8,
    _addrlen: u32,
    blocking: bool,
    // SAFETY: addr 为非 NULL 时其有效性在 copy-in 阶段已校验 (见 sm_sendto 调用链);
    // buf 为已 copy-in 的内核 Vec 指针, len 与 Vec 长度一致
) -> i32 {
    // P5b: TCP sendto 与 sm_send 同阻塞语义 (方向 WAITER_WRITE); UDP sendto 为数据报不阻塞.
    // P5d (DECISION-096): MSG_DONTWAIT 本次非阻塞; 阻塞时叠加信号 (-EINTR) 与 SO_SNDTIMEO (-E_AGAIN).
    let dontwait = (flags & MSG_DONTWAIT) != 0;
    let pid = process_get_current_pid();
    let can_block = pid != 0 && !in_irq_context();
    let mut deadline: Option<u64> = None;
    // SAFETY: 类别 A (阻塞 loop 形态). 每轮取 NET_STATE 锁, 块内 unsafe =
    // parse_endpoint(addr) (类别 C, 仅指定目标地址分支) + socket_set() 解引用;
    // data 为已 copy-in 的内核 Vec, 挂起前释放 guard.
    unsafe {
        loop {
            let guard = NET_STATE.lock();

            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            if raw::fd_type(slot) == 0 {
                return -E_BADF;
            }
            let Some(handle) = raw::socket_handle(slot) else {
                return -E_BADF;
            };
            if buf.is_null() || len == 0 {
                return -E_INVAL;
            }

            let Some(endpoint) = parse_endpoint(addr) else {
                return -E_INVAL;
            };
            let blocking = blocking && !dontwait;

            let sockets = &mut *socket_set();
            let data = core::slice::from_raw_parts(buf, len as usize);

            let done: Option<i32> = match raw::fd_type(slot) {
                2 => {
                    let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    // UDP sendto: 数据报 eager, 不阻塞.
                    Some(match sock.send_slice(data, endpoint) {
                        Ok(()) => len.cast_signed(),
                        Err(_) => -E_CONNRESET,
                    })
                }
                1 => {
                    let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    if !sock.is_open() {
                        Some(-E_CONNRESET)
                    } else if sock.can_send() || !(blocking && can_block) {
                        Some(sock.send_slice(data).map_or(-E_CONNRESET, |n| {
                            crate::privileged::glue::low_i32_from_usize(n)
                        }))
                    } else {
                        None
                    }
                }
                _ => Some(-E_NOTSUPP),
            };

            if let Some(r) = done {
                net_clear_waiter(slot, pid);
                return r;
            }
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
                return -E_AGAIN;
            }
            if !net_add_waiter(slot, pid, WAITER_WRITE, dl) {
                return -E_AGAIN;
            }
            drop(guard);
            scheduler_block(BlockReason::WaitingForIo);
            scheduler_schedule();
        }
    }
}

/// POSIX `recvfrom(fd, buf, len, flags, addr, addrlen)` 内核实现。
///
/// # Safety
/// `buf` 必须是有效可写指针, 至少 `len` 字节; `addr`/`addrlen` 可选地写入对端地址
/// (按 `*addrlen` 容量截断, 见 `write_sockaddr`)。
/// `NET_LOCK` 持有; 由 `sys_recvfrom` 分发。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_recvfrom(
    slot_id: i32,
    buf: *mut u8,
    len: u32,
    flags: i32,
    addr: *mut u8,
    addrlen: *mut u32,
    blocking: bool,
    // SAFETY: addr/addrlen 为可空输出指针, 非 NULL 时其可写性在 copy-in 阶段已校验
    // (见 sm_recvfrom 调用链); buf 为内核栈 bounce 缓冲, len ≤ 其长度
) -> i32 {
    // P5b: 与 sm_recv 同阻塞语义 (方向 WAITER_READ), UDP 额外写回对端 sockaddr.
    // P5d (DECISION-096): MSG_DONTWAIT 本次非阻塞; 阻塞时叠加信号 (-EINTR) 与 SO_RCVTIMEO (-E_AGAIN).
    // SIMPLIFIED: MSG_PEEK 仍未实现 (捐视语义, 归后续轮).
    let dontwait = (flags & MSG_DONTWAIT) != 0;
    let pid = process_get_current_pid();
    let can_block = pid != 0 && !in_irq_context();
    let mut deadline: Option<u64> = None;
    // SAFETY: 类别 A (阻塞 loop 形态). 每轮取 NET_STATE 锁, 块内 unsafe =
    // socket_set() 解引用 + write_sockaddr 回写对端地址 (类别 C, addr/addrlen 为
    // 用户指针直传); buf 为内核栈 bounce 缓冲, 挂起前释放 guard.
    unsafe {
        loop {
            let guard = NET_STATE.lock();

            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            if raw::fd_type(slot) == 0 {
                return -E_BADF;
            }
            let Some(handle) = raw::socket_handle(slot) else {
                return -E_BADF;
            };
            if buf.is_null() || len == 0 {
                return -E_INVAL;
            }
            let blocking = blocking && !dontwait;

            let sockets = &mut *socket_set();
            let data = core::slice::from_raw_parts_mut(buf, len as usize);

            let done: Option<i32> = match raw::fd_type(slot) {
                2 => {
                    let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    if sock.can_recv() {
                        Some(sock.recv_slice(data).map_or(-E_AGAIN, |(n, meta)| {
                            // 通过 endpoint_from_smol 将 smoltcp IpEndpoint 翻译为 NetEndpoint,
                            // 再写入 sockaddr_in 供用户态读取对端地址.
                            let ep = endpoint_from_smol(meta.endpoint);
                            write_sockaddr(addr, addrlen, &ep, user_addr_capacity(addr, addrlen));
                            crate::privileged::glue::low_i32_from_usize(n)
                        }))
                    } else if blocking && can_block {
                        None
                    } else {
                        Some(-E_AGAIN)
                    }
                }
                1 => {
                    let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
                        return -E_BADF;
                    };
                    if sock.can_recv() {
                        Some(
                            sock.recv_slice(data)
                                .map_or(0, crate::privileged::glue::low_i32_from_usize),
                        )
                    } else if !sock.is_open() {
                        Some(-E_CONNRESET)
                    } else if blocking && can_block {
                        None
                    } else {
                        Some(0)
                    }
                }
                _ => Some(-E_NOTSUPP),
            };

            if let Some(r) = done {
                net_clear_waiter(slot, pid);
                return r;
            }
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
            if !net_add_waiter(slot, pid, WAITER_READ, dl) {
                return -E_AGAIN;
            }
            drop(guard);
            scheduler_block(BlockReason::WaitingForIo);
            scheduler_schedule();
        }
    }
}
