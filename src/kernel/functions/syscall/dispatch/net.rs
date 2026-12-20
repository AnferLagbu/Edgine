#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 网络子系统 syscall 分发。

use super::as_ret;

/// 网络相关系统调用
///
/// M4-net: 前段 (连接/收发 UDS 单条消息) 与后段 (批量收发/套接字选项/地址查询)
/// 各自由私有 helper 承担, 全部未命中返回 None.
pub(super) fn dispatch_net(num: u64, args: [u64; 6]) -> Option<i64> {
    if let Some(ret) = dispatch_net_socket(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_net_msg(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_net_policy(num, args) {
        return Some(ret);
    }
    #[cfg(not(feature = "kernel_test"))]
    if let Some(ret) = dispatch_net_dns(num, args) {
        return Some(ret);
    }
    #[cfg(not(feature = "kernel_test"))]
    if let Some(ret) = dispatch_net_dhcpv6(num, args) {
        return Some(ret);
    }
    None
}

/// 路由表 / Netfilter 策略系统调用 — P-05 从 privileged dispatch 迁入.
///
/// 这些分支只做参数解码与纯安全策略 (路由表 CRUD/CIDR、规则链管理),
/// smoltcp 路由同步仍经 `privileged::net::route` 的机制薄层。
fn dispatch_net_policy(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        EG_NF_ADD_RULE, EG_NF_DEL_RULE, EG_ROUTE_ADD, EG_ROUTE_DEL, EG_ROUTE_QUERY,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        EG_ROUTE_ADD => crate::functions::net::route::sys_route_add(a0, a1, a2),
        EG_ROUTE_DEL => crate::functions::net::route::sys_route_del(a0, a1, a2),
        EG_ROUTE_QUERY => crate::functions::net::route::sys_route_query(a0),
        EG_NF_ADD_RULE => crate::functions::net::netfilter::sys_nf_add_rule(a0, a1, a2, a3, a4, a5),
        EG_NF_DEL_RULE => crate::functions::net::netfilter::sys_nf_del_rule(a0, a1),
        _ => return None,
    })
}

/// 网络地址解析 (DNS) 系统调用 — `EG_GETADDRINFO` (DNS 双栈 E1)
///
/// `kernel_test` 下 `dns_resolve` 被 cfg 过滤 (无真实网络), 故本 helper 同步 gate.
#[cfg(not(feature = "kernel_test"))]
fn dispatch_net_dns(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::EG_GETADDRINFO;
    let [a0, a1, a2, _, _, _] = args;
    Some(match num {
        EG_GETADDRINFO => as_ret(crate::functions::net::syscall::getaddrinfo_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
            a2,
        )),
        _ => return None,
    })
}

/// `DHCPv6` 运行时策略配置系统调用 — `EG_DHCPV6_SET_POLICY` / `EG_DHCPV6_GET_POLICY` (#298)
///
/// `kernel_test` 下 `dhcpv6::driver` 被 cfg 过滤 (依赖 privileged `Dhcpv6PollCtx`),
/// 故本 helper 同步 gate. 单指针参数 (`policy_ptr`), 配置读写与校验在 functions 代理层.
#[cfg(not(feature = "kernel_test"))]
fn dispatch_net_dhcpv6(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{EG_DHCPV6_GET_POLICY, EG_DHCPV6_SET_POLICY};
    let [a0, _, _, _, _, _] = args;
    Some(match num {
        EG_DHCPV6_SET_POLICY => as_ret(crate::functions::net::syscall::dhcpv6_set_policy_syscall(
            a0,
        )),
        EG_DHCPV6_GET_POLICY => as_ret(crate::functions::net::syscall::dhcpv6_get_policy_syscall(
            a0,
        )),
        _ => return None,
    })
}

/// 套接字创建/连接/单条消息收发系统调用
fn dispatch_net_socket(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_ACCEPT, SYS_ACCEPT4, SYS_BIND, SYS_CONNECT, SYS_LISTEN, SYS_RECVFROM, SYS_RECVMSG,
        SYS_SENDMSG, SYS_SENDTO, SYS_SHUTDOWN, SYS_SOCKET,
    };
    let [a0, a1, a2, a3, a4, a5] = args;

    Some(match num {
        SYS_SOCKET => as_ret(crate::functions::net::syscall::socket_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_CONNECT => as_ret(crate::functions::net::syscall::connect_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        SYS_ACCEPT => as_ret(crate::functions::net::syscall::accept_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_ACCEPT4 => as_ret(crate::functions::net::syscall::accept4_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
            crate::functions::intcast::low_i32_from_u64(a3),
        )),
        SYS_SENDTO => as_ret(crate::functions::net::syscall::sendto_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            a4,
            crate::functions::intcast::low_u32_from_u64(a5),
        )),
        SYS_RECVFROM => as_ret(crate::functions::net::syscall::recvfrom_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_i32_from_u64(a3),
            a4,
            a5,
        )),
        SYS_SHUTDOWN => as_ret(crate::functions::net::syscall::shutdown_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_BIND => as_ret(crate::functions::net::syscall::bind_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        SYS_LISTEN => as_ret(crate::functions::net::syscall::listen_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
        )),
        SYS_SENDMSG => as_ret(crate::functions::net::syscall::sendmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),
        SYS_RECVMSG => as_ret(crate::functions::net::syscall::recvmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_i32_from_u64(a2),
        )),

        _ => return None,
    })
}

/// 批量收发/套接字选项/地址查询系统调用
fn dispatch_net_msg(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETPEERNAME, SYS_GETSOCKNAME, SYS_GETSOCKOPT, SYS_RECVMMSG, SYS_SENDMMSG,
        SYS_SETSOCKOPT, SYS_SOCKETPAIR,
    };
    let [a0, a1, a2, a3, a4, _a5] = args;

    Some(match num {
        // recvmmsg/sendmmsg/socketpair (T1 G3 实装): UDS 分流在 functions 层
        SYS_RECVMMSG => as_ret(crate::functions::net::syscall::recvmmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
            a4,
        )),
        SYS_SENDMMSG => as_ret(crate::functions::net::syscall::sendmmsg_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            crate::functions::intcast::low_u32_from_u64(a2),
            crate::functions::intcast::low_u32_from_u64(a3),
        )),
        SYS_SOCKETPAIR => as_ret(crate::functions::net::syscall::socketpair_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
        )),
        SYS_SETSOCKOPT => as_ret(crate::functions::net::syscall::setsockopt_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            crate::functions::intcast::low_u32_from_u64(a4),
        )),
        SYS_GETSOCKOPT => as_ret(crate::functions::net::syscall::getsockopt_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            crate::functions::intcast::low_i32_from_u64(a1),
            crate::functions::intcast::low_i32_from_u64(a2),
            a3,
            a4,
        )),
        SYS_GETSOCKNAME => as_ret(crate::functions::net::syscall::getsockname_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),
        SYS_GETPEERNAME => as_ret(crate::functions::net::syscall::getpeername_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
            a2,
        )),

        _ => return None,
    })
}
