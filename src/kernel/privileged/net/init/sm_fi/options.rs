//! 模块 `options`。

use super::mc_membership;
use super::{
    Duration, E_BADF, E_CONNREFUSED, E_INPROGRESS, E_INVAL, E_NOPROTOOPT, IP_ADD_MEMBERSHIP,
    IP_DROP_MEMBERSHIP, IP_MREQ_LEN, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP, IPV6_ADD_MEMBERSHIP,
    IPV6_DROP_MEMBERSHIP, IPV6_MREQ_LEN, IpAddress, Ipv4Address, Ipv6Address, NET_STATE,
    SO_BROADCAST, SO_ERROR, SO_KEEPALIVE, SO_RCVTIMEO, SO_REUSEADDR, SO_REUSEPORT, SO_SNDTIMEO,
    SO_TYPE, SOCK_DGRAM, SOCK_STREAM, SOL_SOCKET, TCP_NODELAY, as_slot, raw, socket_set, tcp,
};

/// POSIX `setsockopt` 内核实现 (D8: 精简集).
///
/// `slot_id` 为 smoltcp 槽位编号 (非进程 fd); `SO_PASSCRED` 属 UDS 专属
/// 选项, 已在 `functions::net::syscall::setsockopt_syscall` 按 fd 分流.
///
/// 已支持选项:
/// - `SO_RCVTIMEO`(20)/`SO_SNDTIMEO`(21): 收发超时, 参数 `struct timeval` (16 字节: `tv_sec` i64 + `tv_usec` i64); 存 ns 于 per-slot (P5d).
/// - `IP_ADD_MEMBERSHIP`/`IP_DROP_MEMBERSHIP` (`IPPROTO_IP`/35、36) 与
///   `IPV6_ADD_MEMBERSHIP`/`IPV6_DROP_MEMBERSHIP` (`IPPROTO_IPV6`/20、21): 组播
///   成员管理, 参数 `struct ip_mreq` (8B) / `struct ipv6_mreq` (20B) (P6 / D11).
/// - `SO_REUSEADDR`(2)/`SO_REUSEPORT`(15)/`SO_BROADCAST`(6): 接受但忽略 (本内核
///   无端口复用调度需求; 广播闸门真语义待消费者出现时单开工程, 见 plan
///   socket-option-constants-unification 裁定记录).
/// - `SO_KEEPALIVE` (`SOL_SOCKET`/9, 仅 TCP): 置/清 keep-alive (7200s 缺省间隔).
/// - `TCP_NODELAY` (`IPPROTO_TCP`/6, 仅 TCP): `val != 0` 关闭 Nagle.
///   其余 (`level`, `optname`): `-ENOPROTOOPT`.
///
/// # Safety
/// `optval` 必须是 syscall 层提供的有效内核指针 (i32 选项 4 字节 / `SO_RCVTIMEO`、`SO_SNDTIMEO` 的 `struct timeval` 16 字节 / 组播选项的 `ip_mreq` 8 字节、`ipv6_mreq` 20 字节), `optlen` 为其长度。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_setsockopt(
    slot_id: i32,
    level: i32,
    optname: i32,
    optval: *const u8,
    optlen: u32,
) -> i32 {
    // SAFETY: optval 为 syscall 层传入的内核栈指针 (含 4 字节); NET_STATE 锁保护 socket 集合.
    unsafe {
        // P5d (DECISION-096): SO_RCVTIMEO / SO_SNDTIMEO — 收发超时. 参数为
        // struct timeval (tv_sec: i64 @0 + tv_usec: i64 @8, 共 16 字节). 存 ns 于
        // per-slot, 供阻塞循环 (accept/connect/send/recv/sendto/recvfrom) 进入挂起
        // 前经 sock_block_deadline 计算绝对死线. ns=0 语义为"无超时".
        if level == SOL_SOCKET && (optname == SO_RCVTIMEO || optname == SO_SNDTIMEO) {
            if optlen < 16 {
                return -E_INVAL;
            }
            // 负值非法 (POSIX EINVAL); try_from 兼拦负值与类型边界, 免 cast lint.
            // 直读 struct timeval 两字段 (i64 @0 = 秒, i64 @8 = 微秒), 不引入中间
            // 同名绑定 (免 clippy similar_names 对 tv_sec/tv_usec 相似命名的误报).
            let Ok(sec) = u64::try_from(core::ptr::read_unaligned(optval.cast::<i64>())) else {
                return -E_INVAL;
            };
            let Ok(usec) = u64::try_from(core::ptr::read_unaligned(optval.add(8).cast::<i64>()))
            else {
                return -E_INVAL;
            };
            // sec→ns (1e9) + usec→ns (1e3); saturating 防溢出 (超大 timeval 钳制为
            // "近乎无限", 与 0=无超时 同向, 不会提前误触超时).
            let ns = sec
                .saturating_mul(1_000_000_000)
                .saturating_add(usec.saturating_mul(1_000));
            let _guard = NET_STATE.lock();
            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            if raw::fd_type(slot) == 0 {
                return -E_BADF;
            }
            raw::set_sock_timeout_ns(slot, optname == SO_RCVTIMEO, ns);
            return 0;
        }

        // P6 (D11 / DECISION-097): 组播成员管理. `level` 定地址族与 mreq 布局,
        // `optname` 定 join/leave 方向.
        let direction = match (level, optname) {
            (IPPROTO_IP, IP_ADD_MEMBERSHIP) => Some((false, true)),
            (IPPROTO_IP, IP_DROP_MEMBERSHIP) => Some((false, false)),
            (IPPROTO_IPV6, IPV6_ADD_MEMBERSHIP) => Some((true, true)),
            (IPPROTO_IPV6, IPV6_DROP_MEMBERSHIP) => Some((true, false)),
            _ => None,
        };
        if let Some((is_v6, join)) = direction {
            // mreq 长度按族区分; 取“至少容纳地址字段”的宽松校验 (与 P5d 超时选项口径一致).
            if optlen < if is_v6 { IPV6_MREQ_LEN } else { IP_MREQ_LEN } {
                return -E_INVAL;
            }
            // 组地址取 mreq 首字段 (网络序): `ipv6mr_multiaddr` 16B / `imr_multiaddr` 4B.
            // `optval` 由 syscall 层拷入内核栈缓冲, 长度已按上面的 `optlen` 校验,
            // `read_unaligned` 避免对齐假设 (用户态 mreq 可能奇数地址).
            let addr = if is_v6 {
                let octets = core::ptr::read_unaligned(optval.cast::<[u8; 16]>());
                IpAddress::from(Ipv6Address::from_octets(octets))
            } else {
                let octets = core::ptr::read_unaligned(optval.cast::<[u8; 4]>());
                IpAddress::from(Ipv4Address::from_octets(octets))
            };
            // SIMPLIFIED: mreq 的接口字段 (`imr_interface` / `ipv6mr_interface`) 被
            // 忽略; 影响面: 多接口机器上无法按网卡指定加入组; 何时需扩展: 本内核
            // 接入第二个网络接口时 (需先给 iface 建接口索引模型).
            let _guard = NET_STATE.lock();
            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            if raw::fd_type(slot) == 0 {
                return -E_BADF;
            }
            return mc_membership(slot, addr, join);
        }

        // D8: SOL_SOCKET 层的 REUSEADDR/REUSEPORT/BROADCAST 接受但忽略.
        if level == SOL_SOCKET
            && (optname == SO_REUSEADDR || optname == SO_REUSEPORT || optname == SO_BROADCAST)
        {
            return 0;
        }

        // D8: TCP_NODELAY (IPPROTO_TCP) 与 SO_KEEPALIVE (SOL_SOCKET) 需 TCP socket.
        let need_tcp = (level == IPPROTO_TCP && optname == TCP_NODELAY)
            || (level == SOL_SOCKET && optname == SO_KEEPALIVE);
        if !need_tcp {
            return -E_NOPROTOOPT;
        }
        if optlen < 4 {
            return -E_INVAL;
        }
        let val = core::ptr::read_unaligned(optval.cast::<i32>());

        let _guard = NET_STATE.lock();
        let Some(slot) = as_slot(slot_id) else {
            return -E_BADF;
        };
        if raw::fd_type(slot) != 1 {
            // 仅 TCP socket 支持 Nagle / keep-alive.
            return -E_NOPROTOOPT;
        }
        let Some(handle) = raw::socket_handle(slot) else {
            return -E_BADF;
        };
        let sockets = &mut *socket_set();
        let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
            return -E_BADF;
        };
        if level == IPPROTO_TCP {
            // TCP_NODELAY: val != 0 关闭 Nagle.
            sock.set_nagle_enabled(val == 0);
        } else {
            // SO_KEEPALIVE: 开启用 7200s 缺省间隔 (对齐 Linux tcp_keepalive_time).
            sock.set_keep_alive(if val != 0 {
                Some(Duration::from_secs(7200))
            } else {
                None
            });
        }
        0
    }
}

/// POSIX `getsockopt` 内核实现 (D8: 精简集).
///
/// 已支持选项 (i32 类写回 4 字节, `*optlen` 置 4; 超时类写回 `struct timeval` 16 字节):
/// - `SO_TYPE` (`SOL_SOCKET`/3): `SOCK_STREAM(1)` / `SOCK_DGRAM(2)`.
/// - `SO_RCVTIMEO`(20)/`SO_SNDTIMEO`(21): 回填 `struct timeval` (16 字节, 读自 per-slot ns; P5d).
/// - `SO_ERROR` (`SOL_SOCKET`/4): 近似恒 0 (见下方 SIMPLIFIED).
/// - `TCP_NODELAY` (`IPPROTO_TCP`/1, 仅 TCP): Nagle 禁用时 1, 启用时 0.
///   其余 (`level`, `optname`): `-ENOPROTOOPT`.
///
/// # Safety
/// `optval` 必须是 syscall 层提供的可写内核指针 (i32 选项 ≥ 4 字节 / 超时选项 ≥ 16 字节), `optlen` 为可写内核 u32 指针。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_getsockopt(
    slot_id: i32,
    level: i32,
    optname: i32,
    optval: *mut u8,
    optlen: *mut u32,
) -> i32 {
    // SAFETY: optval/optlen 为 syscall 层传入的内核栈指针 (NET_STATE 锁保护 socket 集合).
    unsafe {
        if optval.is_null() || optlen.is_null() {
            return -E_INVAL;
        }
        // P5d (DECISION-096): SO_RCVTIMEO / SO_SNDTIMEO 回填 struct timeval
        // (16 字节: tv_sec i64 @0 + tv_usec i64 @8), 读 per-slot ns 刻度拆回.
        if level == SOL_SOCKET && (optname == SO_RCVTIMEO || optname == SO_SNDTIMEO) {
            if core::ptr::read_unaligned(optlen) < 16 {
                return -E_INVAL;
            }
            let ns = {
                let _guard = NET_STATE.lock();
                let Some(slot) = as_slot(slot_id) else {
                    return -E_BADF;
                };
                if raw::fd_type(slot) == 0 {
                    return -E_BADF;
                }
                raw::sock_timeout_ns(slot, optname == SO_RCVTIMEO)
            };
            // ns 拆回秒 + 微秒; try_from 兜底钳制 (免 cast lint), 实际值域远小于 i64::MAX.
            let sec = i64::try_from(ns / 1_000_000_000).unwrap_or(i64::MAX);
            let usec = i64::try_from((ns % 1_000_000_000) / 1_000).unwrap_or(i64::MAX);
            core::ptr::write_unaligned(optval.cast::<i64>(), sec);
            core::ptr::write_unaligned(optval.add(8).cast::<i64>(), usec);
            core::ptr::write_unaligned(optlen, 16);
            return 0;
        }
        // 出参缓冲容量由 syscall 层按用户 *optlen 传入 (≤ 16 字节); i32 选项需 ≥ 4.
        if core::ptr::read_unaligned(optlen) < 4 {
            return -E_INVAL;
        }

        let out: i32 = {
            let _guard = NET_STATE.lock();
            let Some(slot) = as_slot(slot_id) else {
                return -E_BADF;
            };
            let stype = raw::fd_type(slot);
            if stype == 0 {
                return -E_BADF;
            }
            match (level, optname) {
                (SOL_SOCKET, SO_TYPE) => {
                    if stype == 1 {
                        SOCK_STREAM
                    } else {
                        SOCK_DGRAM
                    }
                }
                // P5c (DECISION-095): 非阻塞 connect 语义闭环 — sticky so_error
                // 从 smoltcp TCP 连接状态派生 (Established/优雅关闭态→0; SynSent/
                // SynReceived→EINPROGRESS; Closed→ECONNREFUSED; 监听→0). UDP 无异步
                // connect, 恒 0.
                // SIMPLIFIED: smoltcp 无 sticky so_error 字段, 且 Closed 不区分
                // "connect 失败" vs "从未连接"; Edgine 中 socket 关闭即从集合移除,
                // state==Closed 窗口实际仅对应 connect 失败, 故近似 ECONNREFUSED.
                // P5d 已落 SO_SNDTIMEO (阻塞 connect 超时→connect 返 -E_INPROGRESS); SO_ERROR
                // 仍纯态派生, Closed 的 refused-vs-timeout 成因不可细分 (smoltcp 无此信息).
                (SOL_SOCKET, SO_ERROR) => {
                    if stype == 1 {
                        raw::socket_handle(slot).map_or(0, |h| {
                            let s = (&*socket_set()).get::<tcp::Socket>(h);
                            match s.state() {
                                tcp::State::SynSent | tcp::State::SynReceived => E_INPROGRESS,
                                tcp::State::Closed => E_CONNREFUSED,
                                _ => 0,
                            }
                        })
                    } else {
                        0
                    }
                }
                (IPPROTO_TCP, TCP_NODELAY) => {
                    if stype != 1 {
                        return -E_NOPROTOOPT;
                    }
                    let Some(handle) = raw::socket_handle(slot) else {
                        return -E_BADF;
                    };
                    let sockets = &mut *socket_set();
                    let sock = sockets.get::<tcp::Socket>(handle);
                    i32::from(!sock.nagle_enabled())
                }
                _ => return -E_NOPROTOOPT,
            }
        };
        core::ptr::write_unaligned(optval.cast::<i32>(), out);
        core::ptr::write_unaligned(optlen, 4);
        0
    }
}
