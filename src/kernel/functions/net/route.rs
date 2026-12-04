#![deny(unsafe_code)]
//! 路由表管理 — functions 策略实现
//!
//! ## 归属重审 (P-05, 2026-12-04)
//!
//! DECISION-J 曾以"`RouteEntry` 被 privileged smoltcp 同步机制消费、
//! `sys_route_*` 被 privileged syscall dispatch 调用"为由把路由表整体留在
//! privileged。本次重审把两件事分开:
//!
//! - **策略**: 路由表 CRUD、CIDR 最长前缀匹配、syscall 参数解码 — 纯安全数据
//!   操作, 0 unsafe, 归 functions (本文件)。
//! - **机制**: 把路由条目同步进 privileged smoltcp `Routes` (依赖
//!   `raw::stack_mut`) — 留在 `privileged::net::route` 的薄同步层。
//!
//! 这样既保留 smoltcp 同步的机制边界, 又不再让 privileged 持有可替换的路由
//! 选择策略。

use alloc::string::String;
use alloc::vec::Vec;

use crate::privileged::errno::Errno;
use crate::privileged::net::iface_trait::{IpAddr, Ipv4Addr, Ipv6Addr};
use crate::privileged::sync::IrqSpinLock;

// ============================================================================
// 常量
// ============================================================================

/// 最大路由条目数
pub const MAX_ROUTES: usize = 16;

// ============================================================================
// 路由条目
// ============================================================================

/// 路由条目 — 内核级路由表示 (双栈, DECISION-032)
#[derive(Debug, Clone)]
pub struct RouteEntry {
    /// 目标地址 (V4 或 V6)
    pub dest: IpAddr,
    /// 前缀长度 (V4: 0-32, V6: 0-128)
    pub prefix_len: u8,
    /// 下一跳网关 (V4 或 V6)
    pub gateway: IpAddr,
    /// 接口名 (可选)
    pub iface: Option<String>,
}

impl RouteEntry {
    /// 构造默认路由 (`::/0` via gateway)
    #[must_use]
    pub fn default_route(gateway: IpAddr) -> Self {
        let dest = match gateway {
            IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        };
        Self {
            dest,
            prefix_len: 0,
            gateway,
            iface: None,
        }
    }

    /// 是否为默认路由
    #[must_use]
    pub fn is_default(&self) -> bool {
        self.prefix_len == 0
            && match self.dest {
                IpAddr::V4(a) => a.is_unspecified(),
                IpAddr::V6(a) => a.is_unspecified(),
            }
    }
}

/// 路由查询结果
#[derive(Debug, Clone)]
pub struct RouteQueryResult {
    /// 下一跳网关地址
    pub gateway: IpAddr,
    /// 目标前缀长度 (单位: 位)
    pub prefix_len: u8,
}

// ============================================================================
// 内核路由表
// ============================================================================

static KERNEL_ROUTE_TABLE: IrqSpinLock<Vec<RouteEntry>> = IrqSpinLock::new(Vec::new());

// ============================================================================
// 路由操作
// ============================================================================

/// 添加路由条目
///
/// # Errors
///
/// 当路由表已满时返回 `Err(Errno::Enomem)`; 当存在完全相同的 (dest, `prefix_len`, gateway)
/// 重复条目时返回 `Err(Errno::Eexist)`。
pub fn route_add(entry: RouteEntry) -> Result<(), Errno> {
    let sync_target = (entry.dest, entry.prefix_len, entry.gateway);
    {
        let mut table = KERNEL_ROUTE_TABLE.lock();

        if table.len() >= MAX_ROUTES {
            return Err(Errno::Enomem);
        }

        if table.iter().any(|r| {
            r.dest == entry.dest && r.prefix_len == entry.prefix_len && r.gateway == entry.gateway
        }) {
            return Err(Errno::Eexist);
        }

        table.push(entry);
    }

    // 先释放路由表锁, 再进 smoltcp 同步层 (其内部取 NET_STATE); 避免
    // KERNEL_ROUTE_TABLE -> NET_STATE 的跨层锁嵌套.
    crate::privileged::net::route::sync_route_to_smoltcp(
        sync_target.0,
        sync_target.1,
        sync_target.2,
    );
    Ok(())
}

/// 删除路由条目
///
/// # Errors
///
/// 当路由表中不存在与 (dest, `prefix_len`, gateway) 完全匹配的条目时返回 `Err(Errno::Enoent)`。
pub fn route_del(dest: IpAddr, prefix_len: u8, gateway: IpAddr) -> Result<(), Errno> {
    let routes: Vec<(IpAddr, u8, IpAddr)> = {
        let mut table = KERNEL_ROUTE_TABLE.lock();

        let Some(idx) = table
            .iter()
            .position(|r| r.dest == dest && r.prefix_len == prefix_len && r.gateway == gateway)
        else {
            return Err(Errno::Enoent);
        };

        table.remove(idx);
        table
            .iter()
            .map(|r| (r.dest, r.prefix_len, r.gateway))
            .collect()
    };

    // 同 route_add: 路由表锁已释放, 再由机制层取 NET_STATE 重建 smoltcp 路由.
    crate::privileged::net::route::rebuild_smoltcp_routes(&routes);
    Ok(())
}

/// 查询路由 (最长前缀匹配, 按 family 分发)
pub fn route_query(dest: IpAddr) -> Option<RouteQueryResult> {
    let table = KERNEL_ROUTE_TABLE.lock();

    table
        .iter()
        .filter(|r| cidr_contains(r, &dest))
        .max_by_key(|r| r.prefix_len)
        .map(|r| RouteQueryResult {
            gateway: r.gateway,
            prefix_len: r.prefix_len,
        })
}

/// 列出所有路由条目
pub fn route_list() -> Vec<RouteEntry> {
    KERNEL_ROUTE_TABLE.lock().clone()
}

// ============================================================================
// CIDR 匹配 (V4: 32 位掩码 / V6: 128 位逐字节掩码)
// ============================================================================

fn cidr_contains(entry: &RouteEntry, dest: &IpAddr) -> bool {
    if entry.prefix_len == 0 {
        return true;
    }
    match (entry.dest, *dest) {
        (IpAddr::V4(net), IpAddr::V4(d)) => {
            let mask = if entry.prefix_len >= 32 {
                0xFF_FF_FF_FFu32
            } else {
                !((1u32 << (32 - entry.prefix_len)) - 1)
            };
            let net_dest = u32::from_be_bytes(d.octets()) & mask;
            let net_entry = u32::from_be_bytes(net.octets()) & mask;
            net_dest == net_entry
        }
        (IpAddr::V6(net), IpAddr::V6(d)) => ipv6_cidr_contains(net, d, entry.prefix_len),
        _ => false, // family 不匹配
    }
}

/// IPv6 CIDR 匹配: 按 `prefix_len` (0-128) 逐字节掩码比较.
fn ipv6_cidr_contains(net: Ipv6Addr, dest: Ipv6Addr, prefix_len: u8) -> bool {
    let n = prefix_len as usize;
    if n >= 128 {
        return net == dest;
    }
    let full_bytes = n / 8;
    let rem_bits = n % 8;
    let n_octets = net.octets();
    let d_octets = dest.octets();
    if n_octets[..full_bytes] != d_octets[..full_bytes] {
        return false;
    }
    if rem_bits == 0 {
        return true;
    }
    // 剩余 1-7 位: 掩码 = 高 rem_bits 位为 1
    let mask = 0xFFu8 << (8 - rem_bits);
    (n_octets[full_bytes] & mask) == (d_octets[full_bytes] & mask)
}

// ============================================================================
// Syscall 接口 (保持 u32 ABI 兼容, 仅 IPv4; V6 路由走 route_add/route_query)
// ============================================================================

/// `sys_route_add` — 从 u32 ABI 参数添加 IPv4 路由 (前缀长度 > 32 返回 `-EINVAL`)
#[must_use]
pub fn sys_route_add(dest_u32: u64, prefix_len: u64, gateway_u32: u64) -> i64 {
    let entry = RouteEntry {
        dest: IpAddr::V4(Ipv4Addr::from_octets(
            crate::privileged::glue::low_u32_from_u64(dest_u32).to_be_bytes(),
        )),
        prefix_len: if prefix_len > 32 {
            return -(Errno::Einval as i64);
        } else {
            crate::privileged::glue::low_u8_from_u64(prefix_len)
        },
        gateway: IpAddr::V4(Ipv4Addr::from_octets(
            crate::privileged::glue::low_u32_from_u64(gateway_u32).to_be_bytes(),
        )),
        iface: None,
    };

    match route_add(entry) {
        Ok(()) => 0,
        Err(e) => -(e as i64),
    }
}

/// `sys_route_del` — 从 u32 ABI 参数删除 IPv4 路由 (前缀长度 > 32 返回 `-EINVAL`)
#[must_use]
pub fn sys_route_del(dest_u32: u64, prefix_len: u64, gateway_u32: u64) -> i64 {
    match route_del(
        IpAddr::V4(Ipv4Addr::from_octets(
            crate::privileged::glue::low_u32_from_u64(dest_u32).to_be_bytes(),
        )),
        if prefix_len > 32 {
            return -(Errno::Einval as i64);
        } else {
            crate::privileged::glue::low_u8_from_u64(prefix_len)
        },
        IpAddr::V4(Ipv4Addr::from_octets(
            crate::privileged::glue::low_u32_from_u64(gateway_u32).to_be_bytes(),
        )),
    ) {
        Ok(()) => 0,
        Err(e) => -(e as i64),
    }
}

/// `sys_route_query` — 查询 IPv4 目标的最长前缀匹配网关 (不可达返回 `-ENETUNREACH`)
#[must_use]
pub fn sys_route_query(dest_u32: u64) -> i64 {
    route_query(IpAddr::V4(Ipv4Addr::from_octets(
        crate::privileged::glue::low_u32_from_u64(dest_u32).to_be_bytes(),
    )))
    .map_or(-(Errno::Enetunreach as i64), |result| {
        match result.gateway {
            IpAddr::V4(v4) => i64::from(u32::from_be_bytes(v4.octets())),
            // V6 路由在 u32 syscall ABI 下不可表达, 视为不可达
            IpAddr::V6(_) => -(Errno::Enetunreach as i64),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cidr_contains_v4_prefix() {
        let entry = RouteEntry {
            dest: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 0)),
            prefix_len: 24,
            gateway: IpAddr::V4(Ipv4Addr::new(10, 0, 2, 1)),
            iface: None,
        };
        assert!(cidr_contains(
            &entry,
            &IpAddr::V4(Ipv4Addr::new(10, 0, 2, 15))
        ));
        assert!(!cidr_contains(
            &entry,
            &IpAddr::V4(Ipv4Addr::new(10, 0, 3, 15))
        ));
    }

    #[test]
    fn test_cidr_contains_v6_prefix() {
        let entry = RouteEntry {
            dest: IpAddr::V6(Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 0])),
            prefix_len: 32,
            gateway: IpAddr::V6(Ipv6Addr::new([0x2001, 0xdb8, 0, 0, 0, 0, 0, 1])),
            iface: None,
        };
        assert!(cidr_contains(
            &entry,
            &IpAddr::V6(Ipv6Addr::new([0x2001, 0xdb8, 0, 1, 0, 0, 0, 1]))
        ));
        assert!(!cidr_contains(
            &entry,
            &IpAddr::V6(Ipv6Addr::new([0x2001, 0xdb9, 0, 1, 0, 0, 0, 1]))
        ));
    }

    #[test]
    fn test_default_route_is_default() {
        let route = RouteEntry::default_route(IpAddr::V4(Ipv4Addr::new(10, 0, 2, 1)));
        assert!(route.is_default());
    }
}
