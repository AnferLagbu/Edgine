//! net: IPv6 地址抽象行为验证 (`iface_trait.rs`)
//!
//! DP-5 行为化：原文件逐项读取源码断言类型/字段/签名存在，属于结构锁；
//! 本版改为直接构造 `Ipv4Addr` / `Ipv6Addr` / `IpAddr` / `Ipv6Cidr` /
//! `NetEndpoint` 并验证往返、判定与边界。类型是否存在由编译期导入保证，
//! 不再用字符串匹配替代行为。
//!
//! 覆盖：
//!   - IPv6 8 段大端构造、16 字节往返、UNSPECIFIED/LOOPBACK 常量
//!   - `is_unspecified` / `is_loopback` / `is_multicast` 判定与负控制
//!   - `IpAddr` 的 V4/V6 分支、`as_v4` / `as_v6`、`into_ip_addr`
//!   - `Ipv6Cidr` 前缀边界与 `NetEndpoint::new_v4` / `new_v6`
//!
//! 追踪: DECISION-032 (IPv4/IPv6 双栈)
//! SPDX-License-Identifier: MPL-2.0

use edgine::kernel::privileged::net::iface_trait::{
    IpAddr, Ipv4Addr, Ipv6Addr, Ipv6Cidr, NetEndpoint,
};

#[test]
fn ipv6_constructors_and_octets_roundtrip() {
    // 2001:db8::1 按 8 个 16 位段大端写入，验证段序与字节序。
    let addr = Ipv6Addr::new([0x2001, 0x0db8, 0, 0, 0, 0, 0, 1]);
    assert_eq!(
        addr.octets(),
        [
            0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x01
        ]
    );

    // from_octets / octets 必须无损往返。
    let raw = [0xfe, 0x80, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14];
    assert_eq!(Ipv6Addr::from_octets(raw).octets(), raw);

    // 常量语义：:: 全零，::1 仅末字节为 1。
    assert_eq!(Ipv6Addr::UNSPECIFIED.octets(), [0u8; 16]);
    assert_eq!(
        Ipv6Addr::LOOPBACK.octets(),
        [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
    );
}

#[test]
fn ipv6_predicates_and_negative_controls() {
    // is_unspecified：:: 为真，::1 与普通地址为假。
    assert!(Ipv6Addr::UNSPECIFIED.is_unspecified());
    assert!(!Ipv6Addr::LOOPBACK.is_unspecified());
    assert!(!Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]).is_unspecified());

    // is_loopback：::1 为真，:: 与普通地址为假。
    assert!(Ipv6Addr::LOOPBACK.is_loopback());
    assert!(!Ipv6Addr::UNSPECIFIED.is_loopback());
    assert!(!Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]).is_loopback());

    // is_multicast：最高字节 0xff 为真，单播/环回为假。
    assert!(Ipv6Addr::new([0xff02, 0, 0, 0, 0, 0, 0, 1]).is_multicast());
    assert!(!Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]).is_multicast());
    assert!(!Ipv6Addr::LOOPBACK.is_multicast());
}

#[test]
fn ip_addr_enum_v4_v6_roundtrip() {
    let v4 = Ipv4Addr::new(192, 0, 2, 1);
    let v6 = Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1]);

    let any_v4 = v4.into_ip_addr();
    assert!(any_v4.is_v4());
    assert!(!any_v4.is_v6());
    assert_eq!(any_v4.as_v4(), Some(v4));
    assert_eq!(any_v4.as_v6(), None);

    let any_v6 = v6.into_ip_addr();
    assert!(any_v6.is_v6());
    assert!(!any_v6.is_v4());
    assert_eq!(any_v6.as_v6(), Some(v6));
    assert_eq!(any_v6.as_v4(), None);

    // 统一入口与 From 转换必须落到同一分支。
    assert_eq!(IpAddr::from(v4), any_v4);
    assert_eq!(IpAddr::from(v6), any_v6);
    assert_ne!(any_v4, any_v6);
}

#[test]
fn ipv6_cidr_prefix_boundaries() {
    let addr = Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0]);
    for prefix in [0u8, 1, 64, 127, 128] {
        let cidr = Ipv6Cidr::new(addr, prefix);
        assert_eq!(cidr.address, addr);
        assert_eq!(cidr.prefix_len, prefix);
    }

    // 前缀是字段而非截断值：0 与 128 必须保持区分。
    assert_ne!(
        Ipv6Cidr::new(addr, 0).prefix_len,
        Ipv6Cidr::new(addr, 128).prefix_len
    );
}

#[test]
fn net_endpoint_v4_v6_and_unspecified() {
    let v4 = Ipv4Addr::new(198, 51, 100, 7);
    let v6 = Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 7]);

    let ep4 = NetEndpoint::new_v4(v4, 8080);
    assert_eq!(ep4.port, 8080);
    assert_eq!(ep4.addr, IpAddr::V4(v4));

    let ep6 = NetEndpoint::new_v6(v6, 443);
    assert_eq!(ep6.port, 443);
    assert_eq!(ep6.addr, IpAddr::V6(v6));

    // 统一构造入口与专用构造必须一致。
    assert_eq!(NetEndpoint::new(IpAddr::V6(v6), 443), ep6);
    assert_eq!(NetEndpoint::UNSPECIFIED.port, 0);
    assert_eq!(
        NetEndpoint::UNSPECIFIED.addr,
        IpAddr::V4(Ipv4Addr::UNSPECIFIED)
    );
}

#[test]
fn ipv4_and_ipv6_are_distinct_types_in_endpoint() {
    // 负控制：V4 端点不得被误判为 V6，反之亦然；防止 addr 字段回退成
    // 仅 IPv4 的字节数组后仍能通过编译。
    let ep4 = NetEndpoint::new_v4(Ipv4Addr::new(127, 0, 0, 1), 80);
    let ep6 = NetEndpoint::new_v6(Ipv6Addr::LOOPBACK, 80);
    assert!(ep4.addr.is_v4());
    assert!(!ep4.addr.is_v6());
    assert!(ep6.addr.is_v6());
    assert!(!ep6.addr.is_v4());
    assert_ne!(ep4, ep6);
}
