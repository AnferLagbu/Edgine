//! Socket FFI 公共 API (sm_* 函数)
//!
//! 从 init.rs 拆分, 集中 POSIX socket FFI 实现:
//! `sm_socket、sm_bind、sm_listen、sm_accept、sm_connect、sm_send`、
//! `sm_recv、sm_sendto、sm_recvfrom、sm_sendmsg、sm_recvmsg、sm_close`、
//! `sm_setsockopt、sm_getsockopt、sm_getsockname、sm_getpeername`、
//! `sm_poll_sockets` 等函数.
//!
//! ## 依赖
//!
//! 通过 `use super::*` 访问 init.rs 的私有项 (`NET_STATE`, raw 模块, `socket_set`,
//! `parse_endpoint` 等). Rust 模块系统允许子模块访问父模块所有项.

use super::{
    MAX_SM_FD, NET_STATE, Ordering, get_max_sockets, is_network_initialized, process_dhcp_events,
    raw, socket_set,
};
use crate::privileged::net::mcast::{MC_MAX_GROUPS, McError};
use crate::privileged::net::slots;
use crate::privileged::net::{
    SOCKET_WAIT_QUEUES, WAITER_ACCEPT, WAITER_CONNECT, WAITER_READ, WAITER_WRITE,
};
use crate::privileged::proc::{
    BlockReason, has_deliverable_signal, process_get_current_pid, scheduler_block,
    scheduler_schedule,
};
use crate::privileged::sync::in_irq_context;
use crate::privileged::timer::hrtimer_clock_read;
use core::sync::atomic::AtomicU16;
// sockopt 跨层 ABI 常量单一权威源 (Linux x86_64 asm-generic 值域, 与 userlib
// 共用; 见 plan socket-option-constants-unification 裁定记录).
use edgine_abi::socket::{
    IP_ADD_MEMBERSHIP, IP_DROP_MEMBERSHIP, IPPROTO_IP, IPPROTO_IPV6, IPPROTO_TCP,
    IPV6_ADD_MEMBERSHIP, IPV6_DROP_MEMBERSHIP, SO_BROADCAST, SO_ERROR, SO_KEEPALIVE, SO_RCVTIMEO,
    SO_REUSEADDR, SO_REUSEPORT, SO_SNDTIMEO, SO_TYPE, SOL_SOCKET, TCP_NODELAY,
};
use smoltcp::iface::MulticastError;
use smoltcp::socket::{tcp, udp};
use smoltcp::time::Duration;
use smoltcp::wire::{IpAddress, IpEndpoint, IpListenEndpoint, Ipv4Address, Ipv6Address};

// ============================================================================
// POSIX errno 常量 (i32)
// ============================================================================
const E_INTR: i32 = 4;
const E_BADF: i32 = 9;
const E_AGAIN: i32 = 11;
const E_NOMEM: i32 = 12;
const E_FAULT: i32 = 14;
const E_INVAL: i32 = 22;
const E_NFILE: i32 = 23;
const E_NOTSUPP: i32 = 95;
const E_AFNOSUPPORT: i32 = 97;
const E_ADDRINUSE: i32 = 98;
const E_CONNRESET: i32 = 104;
const E_NOTCONN: i32 = 107;
const E_CONNREFUSED: i32 = 111;
const E_INPROGRESS: i32 = 115;
const E_NODEV: i32 = 19;
const E_NOPROTOOPT: i32 = 92;
/// `EADDRNOTAVAIL` (Linux x86 = 99): `IP_DROP_MEMBERSHIP` 拆一个本 slot 未持有的组.
const E_ADDRNOTAVAIL: i32 = 99;

/// `MSG_DONTWAIT` (Linux 0x40): 仅本次调用非阻塞, 不改变 socket 自身的阻塞属性.
/// 自 fd 对象模型阶段 3 起, 每槽位阻塞属性由 `SocketFile` 经 `blocking` 参数传入,
/// 本标志仍由 privileged 解释, 二者按与关系合成.
const MSG_DONTWAIT: i32 = 0x40;

// ============================================================================
// D8: sock 类型回值 (sockopt 常量已迁 edgine-abi 单源, 见顶部 use)
// ============================================================================
const SOCK_STREAM: i32 = 1;
const SOCK_DGRAM: i32 = 2;

// ============================================================================
// D11: 组播成员参数长度 (P6 / DECISION-097; 成员管理选项常量已迁 edgine-abi)
// ============================================================================
/// `struct ip_mreq` 长度: `imr_multiaddr` (4B, 网络序) + `imr_interface` (4B).
const IP_MREQ_LEN: u32 = 8;
/// `struct ipv6_mreq` 长度: `ipv6mr_multiaddr` (16B) + `ipv6mr_interface` (4B).
const IPV6_MREQ_LEN: u32 = 20;

// ============================================================================
// D8b: poll 事件位 (Linux <poll.h> 值域; 与 functions/fs/file_ops.rs 一致)
// ============================================================================
const POLLIN: i16 = 1;
const POLLOUT: i16 = 4;
const POLLERR: i16 = 8;
const POLLHUP: i16 = 16;
const POLLNVAL: i16 = 32;

// ============================================================================
// fd 对象模型阶段 3: 槽位号校验 (原 fd → 槽位换算退役)
// ============================================================================

/// 校验对象持有的槽位号并转索引.
///
/// 槽位号由 `slots::alloc` 分配, 只存在于 `SocketFile` 私有状态; 用户 fd 由
/// per-process `FdTable` 分配, 两者不再共享编号空间。本模块全部 `raw::*` 静态表
/// 以槽位索引空间 (`[0, MAX_SM_FD)`) 运作, 槽位号仅经本函数进入表。
#[inline]
fn as_slot(slot_id: i32) -> Option<usize> {
    let slot = usize::try_from(slot_id).ok()?;
    (slot < MAX_SM_FD).then_some(slot)
}

/// 登记当前进程为 `slot` 上方向 `want`、绝对死线 `deadline_ns` (0=无超时) 的
/// 等待者 (须在持 `NET_STATE` 时调用). 返 false 表示等待者槽满 → 调用方应回退
/// 非阻塞语义 (见 `WAITER_SLOTS` SIMPLIFIED).
#[inline]
fn net_add_waiter(slot: usize, pid: u32, want: u8, deadline_ns: u64) -> bool {
    SOCKET_WAIT_QUEUES
        .get(slot)
        .is_some_and(|q| q.add_waiter(pid, want, deadline_ns))
}

/// 清除当前进程在 `slot` 上的等待登记 (IO 返回前自摘; 无登记则 no-op).
/// 因 `poll_network` 采用非破坏 `collect_waiters` + 电平重扫, 等待者必须由
/// 消费者在成功返回/放弃阻塞时自行摘除, 否则槽位永久泄漏.
#[inline]
fn net_clear_waiter(slot: usize, pid: u32) {
    if pid != 0
        && let Some(q) = SOCKET_WAIT_QUEUES.get(slot)
    {
        q.remove_waiter(pid);
    }
}

/// P5d: 进入阻塞前算绝对超时死线 (纳秒, `hrtimer_clock_read` 单调时钟). `recv=true`
/// 取 `SO_RCVTIMEO`, `false` 取 `SO_SNDTIMEO`. 刻度 0 = 无超时 (返 0, 阻塞至就绪/信号).
/// 消费者在首次真正挂起时用 `Option::get_or_insert_with` 计算一次, 后续重挂复用
/// 同一绝对死线 (不因重挂而延长超时).
///
/// # Safety
/// 调用方须持有 `NET_STATE` 锁 (读 per-slot 超时刻度).
#[inline]
unsafe fn sock_block_deadline(slot: usize, recv: bool) -> u64 {
    // raw::sock_timeout_ns 为 safe 签名访问器 (内部 unsafe 块要求调用方持 NET_STATE
    // 锁, 由本 unsafe fn 契约保证); 本处无 unsafe 操作, 无需再裹 unsafe 块.
    let to = raw::sock_timeout_ns(slot, recv);
    if to == 0 {
        0
    } else {
        hrtimer_clock_read().saturating_add(to)
    }
}

/// 分配一个空槽位; 槽位耗尽返回 `None`.
///
/// 调用方须持有 `NET_STATE` 锁 (与 `slots::free` 的调用点同一临界区约定).
#[inline]
fn sm_alloc_slot() -> Option<usize> {
    slots::alloc()
}

// ============================================================================
// W4.4: smoltcp wire 类型 ↔ NetStack trait 抽象类型的翻译 helper
//
// 仅在 privileged 边界 (raw::qemu_net_skel 一类适配器, 或 boot 阶段从 MAC/IP
// 字面量构造 Interface::update_ip_addrs) 使用, functions 层访问地址一律走
// Ipv4Addr / Ipv4Cidr / NetEndpoint. 此处的 smoltcp wire 类型导入仅服务于
// 翻译函数本身.
//
// ## 与 W3.2 SmoltcpNetStack 的职责划分
//
// - SmoltcpNetStack::init / socket_open / dhcp_state: 服务层 trait API,
//   不暴露 smoltcp wire 类型.
// - 本模块的 wire_to_* / *_to_wire: 框架层内部适配器, 仅在
//   qemu_net_skel / update_ip_addrs 等 privileged 内部使用.
// ============================================================================

/// 把 trait 抽象的 `IpAddr` 翻译成 smoltcp 的 `IpAddress` (双栈, DECISION-032).
#[inline]
pub(crate) fn wire_to_smol(a: crate::privileged::net::iface_trait::IpAddr) -> IpAddress {
    match a {
        crate::privileged::net::iface_trait::IpAddr::V4(v4) => {
            let o = v4.octets();
            IpAddress::Ipv4(Ipv4Address::new(o[0], o[1], o[2], o[3]))
        }
        crate::privileged::net::iface_trait::IpAddr::V6(v6) => {
            IpAddress::Ipv6(Ipv6Address::from_octets(v6.octets()))
        }
    }
}

/// 把 trait 抽象的 `NetEndpoint` 翻译成 smoltcp 的 `IpEndpoint`.
#[inline]
pub(crate) fn endpoint_to_smol(e: crate::privileged::net::iface_trait::NetEndpoint) -> IpEndpoint {
    IpEndpoint {
        addr: wire_to_smol(e.addr),
        port: e.port,
    }
}

/// 把 smoltcp 的 `IpEndpoint` 翻译回 trait 抽象的 `NetEndpoint`.
pub(crate) fn endpoint_from_smol(
    ep: IpEndpoint,
) -> crate::privileged::net::iface_trait::NetEndpoint {
    match ep.addr {
        IpAddress::Ipv4(v4) => crate::privileged::net::iface_trait::NetEndpoint::new_v4(
            crate::privileged::net::iface_trait::Ipv4Addr::from_octets(v4.octets()),
            ep.port,
        ),
        IpAddress::Ipv6(v6) => crate::privileged::net::iface_trait::NetEndpoint::new_v6(
            crate::privileged::net::iface_trait::Ipv6Addr::from_octets(v6.octets()),
            ep.port,
        ),
    }
}

mod addr;
mod io;
mod msg;
mod options;
mod poll;
mod socket;

use addr::endpoint_to_listen;
pub(crate) use addr::{parse_endpoint, parse_endpoint_trait, user_addr_capacity, write_sockaddr};
pub use io::{sm_recv, sm_recvfrom, sm_send, sm_sendto};
pub use msg::{sm_close, sm_recvmsg, sm_sendmsg};
pub use options::{sm_getsockopt, sm_setsockopt};
use poll::mc_membership;
pub use poll::{sm_getpeername, sm_getsockname, sm_poll_sockets, sm_shutdown, sm_socket_poll};
pub use socket::{sm_accept, sm_bind, sm_connect, sm_listen, sm_socket};

#[cfg(test)]
use self::poll::{sm_shutdown_locked, sm_socket_poll_locked};
#[cfg(test)]
use self::socket::{
    EPHEMERAL_CURSOR, EPHEMERAL_END, EPHEMERAL_START, local_endpoint_in_use, next_ephemeral,
    sm_accept_locked, sm_bind_locked, sm_connect_locked, sm_listen_locked,
};

#[cfg(test)]
mod tests;
