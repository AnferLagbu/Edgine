//! 路由表 smoltcp 同步机制
//!
//! ## 归属重审 (P-05, 2026-12-04)
//!
//! 路由表 CRUD、CIDR 最长前缀匹配与 `sys_route_*` 已迁
//! `functions::net::route`。本文件只保留真正依赖 privileged `raw::stack_mut`
//! 的机制薄层: 把 functions 策略层决定的单条路由 / 全量路由表同步进 smoltcp
//! `Routes`。本层不做路由选择, 不持有路由表。
//!
//! 本文件 0 unsafe (smoltcp 同步经 privileged 内部 safe 包装)。

#![deny(missing_docs)]

use core::sync::atomic::Ordering;

use crate::privileged::net::NET_CONFIGURED;
use crate::privileged::net::iface_trait::IpAddr;

/// 将单条路由同步到 smoltcp Routes (双栈: V4/V6 按 family 分发)
///
/// 网络未配置、smoltcp 栈不可用或路由 family 不匹配时直接忽略该条目.
/// 策略层 (functions) 已决定"加哪条", 本函数只做机制同步。
pub fn sync_route_to_smoltcp(dest: IpAddr, prefix_len: u8, gateway: IpAddr) {
    if !NET_CONFIGURED.load(Ordering::Acquire) {
        return;
    }

    #[cfg(not(feature = "kernel_test"))]
    {
        use crate::privileged::net::init::NET_STATE;
        use crate::privileged::net::raw;
        use smoltcp::wire::{IpAddress, IpCidr, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr};

        // raw::stack_mut 的契约要求调用方持 NET_STATE; 本层是唯一同步入口,
        // 由机制层自己取锁, 策略层不把路由表锁带进来.
        let _guard = NET_STATE.lock();
        let Some(stack) = raw::stack_mut() else {
            return;
        };

        let (via_router, cidr) = match (gateway, dest) {
            (IpAddr::V4(gw), IpAddr::V4(dest)) => {
                let gw = Ipv4Address::new(
                    gw.octets()[0],
                    gw.octets()[1],
                    gw.octets()[2],
                    gw.octets()[3],
                );
                let cidr = Ipv4Cidr::new(
                    Ipv4Address::new(
                        dest.octets()[0],
                        dest.octets()[1],
                        dest.octets()[2],
                        dest.octets()[3],
                    ),
                    prefix_len,
                );
                (IpAddress::Ipv4(gw), IpCidr::Ipv4(cidr))
            }
            (IpAddr::V6(gw), IpAddr::V6(dest)) => {
                let gw = Ipv6Address::from_octets(gw.octets());
                let cidr = Ipv6Cidr::new(Ipv6Address::from_octets(dest.octets()), prefix_len);
                (IpAddress::Ipv6(gw), IpCidr::Ipv6(cidr))
            }
            // family 不匹配 (如 V4 目标 + V6 网关) — 忽略该条目
            _ => return,
        };

        stack.iface.routes_mut().update(|routes| {
            let route = smoltcp::iface::Route {
                cidr,
                via_router,
                preferred_until: None,
                expires_at: None,
            };
            let _ = routes.push(route);
        });
    }

    #[cfg(feature = "kernel_test")]
    {
        let _ = (dest, prefix_len, gateway);
    }
}

/// 从 functions 路由表全量重建 smoltcp Routes (双栈)
///
/// 入参为 `(dest, prefix_len, gateway)` 三元组; 策略层持有路由表, 本函数只做
/// smoltcp `Routes` 的机制替换。
pub fn rebuild_smoltcp_routes(routes: &[(IpAddr, u8, IpAddr)]) {
    #[cfg(not(feature = "kernel_test"))]
    {
        use crate::privileged::net::init::NET_STATE;
        use crate::privileged::net::raw;
        use smoltcp::wire::{IpAddress, IpCidr, Ipv4Address, Ipv4Cidr, Ipv6Address, Ipv6Cidr};

        if !NET_CONFIGURED.load(Ordering::Acquire) {
            return;
        }

        // 同 sync_route_to_smoltcp: 机制层自取 NET_STATE, 满足 raw 锁契约.
        let _guard = NET_STATE.lock();
        let Some(stack) = raw::stack_mut() else {
            return;
        };

        stack.iface.routes_mut().update(|smoltcp_routes| {
            smoltcp_routes.clear();
            for &(dest, prefix_len, gateway) in routes {
                let (via_router, cidr) = match (gateway, dest) {
                    (IpAddr::V4(gw), IpAddr::V4(dest)) => {
                        let gw = Ipv4Address::new(
                            gw.octets()[0],
                            gw.octets()[1],
                            gw.octets()[2],
                            gw.octets()[3],
                        );
                        let cidr = Ipv4Cidr::new(
                            Ipv4Address::new(
                                dest.octets()[0],
                                dest.octets()[1],
                                dest.octets()[2],
                                dest.octets()[3],
                            ),
                            prefix_len,
                        );
                        (IpAddress::Ipv4(gw), IpCidr::Ipv4(cidr))
                    }
                    (IpAddr::V6(gw), IpAddr::V6(dest)) => {
                        let gw = Ipv6Address::from_octets(gw.octets());
                        let cidr =
                            Ipv6Cidr::new(Ipv6Address::from_octets(dest.octets()), prefix_len);
                        (IpAddress::Ipv6(gw), IpCidr::Ipv6(cidr))
                    }
                    _ => continue, // family 不匹配, 跳过
                };
                let route = smoltcp::iface::Route {
                    cidr,
                    via_router,
                    preferred_until: None,
                    expires_at: None,
                };
                let _ = smoltcp_routes.push(route);
            }
        });
    }

    #[cfg(feature = "kernel_test")]
    {
        let _ = routes;
    }
}
