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

// === unsafe 依据单源 (sm_fi socket 操作) ===
//
// 本文件 unsafe 块分四类, 逐处注释只引类别 + 写该处特有不变量.
//
// 类别 A「自取锁外壳」: pub unsafe extern C 的 sm_* 入口. 块内取 NET_STATE
//   (IrqSpinLock) 锁, guard 活到块尾, 覆盖块内全部 unsafe 操作; 这些操作只有
//   socket_set() 解引用、要求「已持 NET_STATE 锁」的 *_locked / process_dhcp_events、
//   sockaddr 编解码 (类别 C) 与 k_free 归还. 阻塞入口 (accept/connect/send/recv/
//   sendto/recvfrom) 的块是 loop, 每轮重新取锁, 挂起前显式 drop(guard), 不持锁睡眠.
// 类别 B「已持锁内核实现」: *_locked 私有函数. 锁由类别 A 外壳或 poll_network 持有,
//   本函数不重复加锁 (IrqSpinLock 非可重入, 同核重复加锁自旋死锁). 块内 unsafe =
//   socket_set() 解引用 + sockaddr 编解码 + k_free (unsafe extern C) + 槽位交换.
//   raw::* accessor 本身是 safe fn, 其内部 unsafe 已各自注释.
// 类别 C「sockaddr 编解码」: write_sockaddr / parse_endpoint_trait / parse_endpoint.
//   SockaddrIn (16B) / SockaddrIn6 (28B) 均 #[repr(C)] 且字段序与 Linux 一致, 读写
//   一律用 unaligned 形态, 故不要求指针对齐, 只要求区间已初始化 (读) / 可写 (写).
//   指针来源两种: bind/connect/sendto 经 net::syscall 层把用户 sockaddr 先 copy-in
//   再重编码到内核栈数组 (8B / 28B) 后传下来; accept/getsockname/getpeername/recvfrom
//   的 addr/addrlen 是用户指针直传.
// 类别 D「用户 msghdr/iov 直读」: sm_sendmsg / sm_recvmsg. functions 层
//   (functions::net::syscall 的 sendmsg_syscall / recvmsg_syscall) 已校验 msg 56 字节
//   可读、iov 数组 iovlen*16 字节范围, 并限 iovlen 属于 [1,1024]; 且逐条 iov 的
//   base/len 都经 `validate_user_buf` 校验落在用户地址空间内 (validate_iov_list).
//   本层复用同一上界, 故 lens/bases 两个 [_; 1024] 栈数组不越界.
//
// 用户内存访问依据 (安全缺口 ㉚ ㉜ ㊾ 收口后):
// - 区间/映射: 本层收到的用户指针由 `net::syscall` 六个入口 (accept /
//   recvfrom / sendmsg / recvmsg / getsockname / getpeername) 经
//   `userptr::validate_user_buf` 完整校验 —— 判据 = 非 NULL + 上界 +
//   `checked_add` 回绕拒绝 + 逐页已映射; 函数层的 iov `base`/`len` 另由
//   `validate_iov_list` 逐条校验.
// - 用户内存: 批次 8 起本层不再解引用用户指针; sockaddr 回写经 `copy_to_user`,
//   msghdr/iov 经 `read_struct_from_user`, 数据段经 `copy_from_user`/`copy_to_user`
//   (逐页翻译 + 直射区别名), 因而不依赖 CR4.SMAP 的临时解除.
//   `parse_endpoint_trait` / `sm_setsockopt` 收到的是 syscall 层重编码后的内核
//   栈缓冲, 不涉及用户页.
// - 回写容量: sockaddr 回写以用户 `*addrlen` 为容量上限 (min 于实际结构长度),
//   超出容量的部分不写; `*addrlen` 始终回填实际长度 (Linux `move_addr_to_user` 语义).

/// 读取用户 `*addrlen` 作为 sockaddr 回写容量 (上限 = `sockaddr_in6` 长度).
///
/// - `addr` 为 NULL → 0 (不回写);
/// - `addrlen` 为 NULL → `sockaddr_in6` 长度 (无容量信息, 按 Linux 语义写满);
/// - 否则读 `*addrlen` 并截到 `sockaddr_in6` 长度.
///
/// # Safety
/// 非 NULL 的 `addrlen` 必须指向已校验、已映射的 4 字节用户可读区间.
pub(crate) unsafe fn user_addr_capacity(addr: *mut u8, addrlen: *mut u32) -> usize {
    let max = core::mem::size_of::<SockaddrIn6>();
    if addr.is_null() {
        return 0;
    }
    if addrlen.is_null() {
        return max;
    }
    let mut cap = 0u32;
    if !crate::privileged::userptr::read_struct_from_user(addrlen as u64, &mut cap) {
        return 0;
    }
    core::cmp::min(cap as usize, max)
}

/// 将 `NetEndpoint` 写入 sockaddr C 结构体 (供 recvfrom/getsockname/getpeername 返回地址).
///
/// 双栈 (DECISION-032): V4 写 `SockaddrIn` (16 字节), V6 写 `SockaddrIn6` (28 字节).
/// `cap` 为用户缓冲容量: 只写 `min(cap, 实际长度)` 字节 (Linux `move_addr_to_user`
/// 截断语义); `addrlen` 非 NULL 时**总是**回写实际结构长度 (16 / 28), 即使发生截断.
///
/// 批次 8 起经 `copy_to_user` (逐页翻译 + 直射区别名) 回写; host 构建为宿主 memcpy.
pub(crate) unsafe fn write_sockaddr(
    addr: *mut u8,
    addrlen: *mut u32,
    ep: &crate::privileged::net::iface_trait::NetEndpoint,
    cap: usize,
) {
    if addr.is_null() {
        return;
    }
    let mut buf = [0u8; core::mem::size_of::<SockaddrIn6>()];
    let size = match ep.addr {
        crate::privileged::net::iface_trait::IpAddr::V4(v4) => {
            let sin = SockaddrIn {
                family: 2, // AF_INET
                port: ep.port.to_be(),
                addr: v4.octets(),
                zero: [0; 8],
            };
            // SAFETY: `buf` 是 28 字节栈数组, 写 16 字节 `SockaddrIn` 在其范围内.
            unsafe {
                core::ptr::write_unaligned(buf.as_mut_ptr().cast::<SockaddrIn>(), sin);
            }
            core::mem::size_of::<SockaddrIn>()
        }
        crate::privileged::net::iface_trait::IpAddr::V6(v6) => {
            let sin6 = SockaddrIn6 {
                family: 10, // AF_INET6
                port: ep.port.to_be(),
                flowinfo: 0,
                addr: v6.octets(),
                scope_id: 0,
            };
            // SAFETY: `buf` 是 28 字节栈数组, 写 28 字节 `SockaddrIn6` 恰好填满.
            unsafe {
                core::ptr::write_unaligned(buf.as_mut_ptr().cast::<SockaddrIn6>(), sin6);
            }
            core::mem::size_of::<SockaddrIn6>()
        }
    };
    let n = core::cmp::min(cap, size);
    #[cfg(feature = "host-test")]
    {
        if n > 0 {
            // SAFETY: host 测试为宿主内存, 目标区间由 syscall 层校验过 (判据面不变).
            unsafe {
                core::ptr::copy_nonoverlapping(buf.as_ptr(), addr, n);
            }
        }
        if !addrlen.is_null() {
            // SAFETY: 同上, `addrlen` 为 4 字节宿主可写区间.
            unsafe {
                core::ptr::write_unaligned(
                    addrlen,
                    crate::privileged::glue::low_u32_from_usize(size),
                );
            }
        }
    }
    #[cfg(not(feature = "host-test"))]
    {
        if n > 0
            && crate::privileged::mm::copy_user::copy_to_user(addr as u64, &buf[..n], n).is_err()
        {
            return;
        }
        if !addrlen.is_null() {
            let len = crate::privileged::glue::low_u32_from_usize(size);
            let _ = crate::privileged::mm::copy_user::copy_to_user(
                addrlen as u64,
                &len.to_ne_bytes(),
                4,
            );
        }
    }
}

/// POSIX `sockaddr_in` (16 字节, `#[repr(C)]`, 与 Linux 布局一致).
///
/// 字段名对应 C `sockaddr_in` 的 `sin_family` / `sin_port` / `sin_addr` / `sin_zero`.
#[repr(C)]
struct SockaddrIn {
    family: u16,
    port: u16,
    addr: [u8; 4],
    zero: [u8; 8],
}

/// POSIX `sockaddr_in6` (28 字节, `#[repr(C)]`, 与 Linux 布局一致).
///
/// 字段名对应 C `sockaddr_in6` 的 `sin6_family` / `sin6_port` / `sin6_flowinfo` /
/// `sin6_addr` / `sin6_scope_id`.
#[repr(C)]
struct SockaddrIn6 {
    family: u16,
    port: u16,
    flowinfo: u32,
    addr: [u8; 16],
    scope_id: u32,
}

/// 从 sockaddr C 结构体解析端点 (W4.4 trait 翻译版本, 双栈).
///
/// 按 `sin_family` 分支: 2 (`AF_INET`) → `SockaddrIn` → V4 端点;
/// 10 (`AF_INET6`) → `SockaddrIn6` → V6 端点; 其余族返回 None.
///
/// 解析后**先**填充 trait 抽象的 `NetEndpoint`, 调用方按需通过
/// `endpoint_to_smol()` 翻译回 smoltcp `IpEndpoint`. 这一层翻译是
/// W4.4 目标: 让 sock 路径不直接持有 smoltcp wire 类型.
///
/// # Safety
/// `addr` 必须指向有效的 sockaddr 结构体, 至少含对应族所需的已初始化字节。
pub(crate) unsafe fn parse_endpoint_trait(
    addr: *const u8,
) -> Option<crate::privileged::net::iface_trait::NetEndpoint> {
    // SAFETY: 类别 C. 先 read_unaligned 读前 2 字节族号, 再按族 (2/10) 读 16B/28B
    // 结构; 全用 unaligned 形态故不要求 addr 对齐, addr 为 NULL 已早退. 区间已初始化
    // 由本函数 `# Safety` 契约约束: bind/connect/sendto 路径实为内核栈上重编码数组 (见类别 C).
    unsafe {
        if addr.is_null() {
            return None;
        }
        // 读取族字段 (前 2 字节, 主机字节序)
        let family = core::ptr::read_unaligned(addr.cast::<u16>());
        match family {
            2 => {
                let sin = core::ptr::read_unaligned(addr.cast::<SockaddrIn>());
                let octets = sin.addr;
                let port = u16::from_be(sin.port);
                Some(crate::privileged::net::iface_trait::NetEndpoint::new_v4(
                    crate::privileged::net::iface_trait::Ipv4Addr::from_octets(octets),
                    port,
                ))
            }
            10 => {
                let sin6 = core::ptr::read_unaligned(addr.cast::<SockaddrIn6>());
                let octets = sin6.addr;
                let port = u16::from_be(sin6.port);
                Some(crate::privileged::net::iface_trait::NetEndpoint::new_v6(
                    crate::privileged::net::iface_trait::Ipv6Addr::from_octets(octets),
                    port,
                ))
            }
            _ => None,
        }
    }
}

/// 从 sockaddr C 结构体解析端点为 smoltcp `IpEndpoint` (双栈, DECISION-032).
///
/// 与 `parse_endpoint_trait` 的区别: 本函数返回 smoltcp wire 类型 `IpEndpoint`,
/// 供 `sm_bind`/`sm_connect`/`sm_sendto` 直接传给 smoltcp socket API;
/// `parse_endpoint_trait` 返回 trait 抽象 `NetEndpoint`, 供上层 (functions) 使用.
/// 两者按 `sin_family` 分支逻辑相同 (`2=AF_INET` / `10=AF_INET6`).
///
/// # Safety
/// 同 `parse_endpoint_trait`.
pub(crate) unsafe fn parse_endpoint(addr: *const u8) -> Option<IpEndpoint> {
    // SAFETY: 类别 C. 本块只把 addr 原样转交 parse_endpoint_trait (契约同该函数),
    // 再对返回值做纯值翻译 endpoint_to_smol, 不新增指针操作.
    unsafe { parse_endpoint_trait(addr).map(endpoint_to_smol) }
}

/// 把 trait 本地端点翻译为 smoltcp `IpListenEndpoint` (D4/D5 复用).
///
/// 通配地址 (`0.0.0.0` / `::`) 必须映射为 `addr: None`: 若置 `Some(unspecified)`,
/// smoltcp 会以 unspecified 作为发送源地址, 且 `accepts()` 会因 `addr != dst`
/// 拒绝所有入向报文 (通配语义丢失). 故仅在指定地址时置 `Some`.
fn endpoint_to_listen(ep: crate::privileged::net::iface_trait::NetEndpoint) -> IpListenEndpoint {
    let wildcard = match ep.addr {
        crate::privileged::net::iface_trait::IpAddr::V4(v4) => v4.is_unspecified(),
        crate::privileged::net::iface_trait::IpAddr::V6(v6) => v6.is_unspecified(),
    };
    IpListenEndpoint {
        addr: if wildcard {
            None
        } else {
            Some(wire_to_smol(ep.addr))
        },
        port: ep.port,
    }
}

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
const EPHEMERAL_START: u16 = 49152;
/// 临时端口区间上界 (含).
const EPHEMERAL_END: u16 = 65535;
/// 临时端口总数 (16384).
const EPHEMERAL_COUNT: u32 = (EPHEMERAL_END - EPHEMERAL_START) as u32 + 1;

/// 临时端口分配游标 (指向"最近一次分配的候选值").
static EPHEMERAL_CURSOR: AtomicU16 = AtomicU16::new(EPHEMERAL_START);

/// 判断某本地端口是否已被任一 FD 占用 (扫 D1 local 端点表).
///
/// 调用方须持有 `NET_STATE` 锁.
fn local_port_in_use(port: u16) -> bool {
    (0..MAX_SM_FD).any(|i| raw::socket_local_endpoint(i).is_some_and(|ep| ep.port == port))
}

/// 判断某本地端点 (地址族 + 端口) 是否已被任一 FD 占用 (扫 D1 local 端点表).
///
/// 供 D3 (TCP `bind`) 冲突检测使用. 调用方须持有 `NET_STATE` 锁.
// SIMPLIFIED: 只比较地址族与端口, 不比较具体地址 (如 `0.0.0.0:80` 与 `1.2.3.4:80`
// 视为冲突). 影响面: 同族同端口不同地址的 bind 亦被拒绝, 比 POSIX 严格;
// 扩展时机: 若需精确 POSIX 重叠判定 (通配地址与具体地址的包含关系), 改为逐地址比较.
fn local_endpoint_in_use(ep: crate::privileged::net::iface_trait::NetEndpoint) -> bool {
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
fn next_ephemeral() -> Option<u16> {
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
unsafe fn sm_bind_locked(slot_id: i32, addr: *const u8, _addrlen: u32) -> i32 {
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
unsafe fn sm_listen_locked(slot_id: i32, _backlog: i32) -> i32 {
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
unsafe fn sm_accept_locked(slot_id: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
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
unsafe fn sm_connect_locked(slot_id: i32, addr: *const u8, _addrlen: u32) -> i32 {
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

/// POSIX `sendmsg(fd, msghdr, flags)` 内核实现 (SG 拼接, 栈缓冲 4KB 上限).
///
/// # Safety
/// `msg` 必须是有效用户指针, 含完整 `Msghdr { msg_iov, msg_iovlen, ... }`.
/// 调用方 (functions) 须先校验可读范围.
/// `NET_LOCK` 持有; 由 `sys_sendmsg` 分发.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_sendmsg(
    slot_id: i32,
    msg: *const u8,
    _flags: i32,
    blocking: bool,
) -> i32 {
    // SAFETY: 类别 D. msg 非空已早退; functions 层已校验 msg 56 字节可读与 iov
    // 数组范围, 本处按同一布局读 msg+16 (iov 指针) / msg+24 (iovlen), 并复用
    // iovlen 属于 [1,1024] 上界故 lens/bases 不越界; total 用 checked_add 防溢出,
    // IobRegion::alloc(total) 成功后 off+lens[i] <= total 恒成立, 故 copy_nonoverlapping
    // 的目标区间在 region 内且与源 iov 不重叠 (region 是新分配内核缓冲).
    // 源 iov_base/iov_len 已由 functions 层 `sendmsg_syscall` 逐条
    // `validate_user_buf` 校验落在用户地址空间内 (见该函数 validate_iov_list).
    // 末尾委托 sm_send (类别 A).
    unsafe {
        if msg.is_null() {
            return -E_FAULT;
        }
        // 方案 C: 此处仅校验槽位归属与类型, 实际收发委托 sm_send/sm_recv
        // (其内部自行完成槽位换算与二次校验)。
        if as_slot(slot_id).is_none_or(|slot| raw::fd_type(slot) == 0) {
            return -E_BADF;
        }
        // 读 Msghdr
        // 依据: msg 由 functions 校验可读 56 字节 (u64 Linux x86_64 / aarch64 布局);
        // 批次 8 起经 `read_struct_from_user` 逐字段拷出, 不解引用用户 VA.
        let mut msg_iov_ptr = 0u64;
        if !crate::privileged::userptr::read_struct_from_user(msg as u64 + 16, &mut msg_iov_ptr) {
            return -E_FAULT;
        }
        let mut msg_iovlen_raw = 0u64;
        if !crate::privileged::userptr::read_struct_from_user(msg as u64 + 24, &mut msg_iovlen_raw)
        {
            return -E_FAULT;
        }
        let msg_iovlen_us = crate::privileged::glue::usize_from_u64(msg_iovlen_raw);
        if msg_iovlen_us == 0 || msg_iovlen_us > 1024 {
            return -E_INVAL;
        }
        if msg_iov_ptr == 0 {
            return -E_INVAL;
        }
        // 拼接 iov 到 IobRegion (按需 alloc, 突破 4KB 栈限制; 性能瓶颈解除).
        // 先总容量, 再一次 alloc.
        let mut total: usize = 0;
        let mut lens: [usize; 1024] = [0usize; 1024];
        let mut bases: [u64; 1024] = [0u64; 1024];
        for i in 0..msg_iovlen_us {
            // 依据: msg_iov + i*Iovec(16) 可读 16 字节 (functions 校验 iov 范围);
            // 经 `read_struct_from_user` 逐字段拷出, 不解引用用户 VA.
            let mut iov_base = 0u64;
            let mut iov_len_raw = 0u64;
            if !crate::privileged::userptr::read_struct_from_user(
                msg_iov_ptr + (i as u64) * 16,
                &mut iov_base,
            ) || !crate::privileged::userptr::read_struct_from_user(
                msg_iov_ptr + (i as u64) * 16 + 8,
                &mut iov_len_raw,
            ) {
                return -E_FAULT;
            }
            bases[i] = iov_base;
            lens[i] = crate::privileged::glue::usize_from_u64(iov_len_raw);
            if iov_base == 0 || lens[i] == 0 {
                continue;
            }
            total = match total.checked_add(lens[i]) {
                Some(v) => v,
                None => return -E_INVAL,
            };
        }
        if total == 0 {
            return 0;
        }
        let Some(region) = crate::privileged::iobuf::IobRegion::alloc(total) else {
            return -E_NOMEM;
        };
        let mut off: usize = 0;
        for i in 0..msg_iovlen_us {
            if bases[i] == 0 || lens[i] == 0 {
                continue;
            }
            // 依据: iov_base 由 functions 校验 lens[i] 字节可读; region 容量 >= total >= off+lens[i];
            // 批次 8 起经 `copy_from_user` 逐页拷入 region, 不解引用用户 VA.
            // 依据: `region` 容量 >= total >= off + lens[i], 目标切片在缓冲内.
            let dst = core::slice::from_raw_parts_mut(region.as_mut_ptr().add(off), lens[i]);
            if crate::privileged::mm::copy_user::copy_from_user(dst, bases[i], lens[i]).is_err() {
                return -E_FAULT;
            }
            off += lens[i];
        }

        sm_send(
            slot_id,
            region.as_mut_ptr(),
            crate::privileged::glue::low_u32_from_usize(total),
            0,
            blocking,
        )
    }
}

/// POSIX `recvmsg(fd, msghdr, flags)` 内核实现 (SG 拆分, 栈缓冲 4KB 上限).
///
/// # Safety
/// `msg` 必须是有效可写用户指针, functions 校验.
/// `NET_LOCK` 持有; 由 `sys_recvmsg` 分发.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_recvmsg(
    slot_id: i32,
    msg: *mut u8,
    _flags: i32,
    blocking: bool,
) -> i32 {
    // SAFETY: 类别 D. 同 sm_sendmsg 的 msghdr/iov 读取依据与 iovlen 上界; cap 用
    // checked_add 防溢出, region 容量 = cap. 委托 sm_recv 读入 region (内核缓冲),
    // 再按 cp = min(lens[i], left) 拆分回 iov, off+cp <= n <= cap 故源区间在 region 内;
    // 目标 iov_base 为用户指针, 已由 functions 层 `recvmsg_syscall` 逐条
    // `validate_user_buf` 校验落在用户地址空间内 (见该函数 validate_iov_list).
    unsafe {
        if msg.is_null() {
            return -E_FAULT;
        }
        // 方案 C: 同 sm_sendmsg, 仅校验归属与类型, 拆分委托 sm_recv。
        if as_slot(slot_id).is_none_or(|slot| raw::fd_type(slot) == 0) {
            return -E_BADF;
        }
        // 依据: 同 sm_sendmsg, 经 `read_struct_from_user` 拷出 msghdr 字段.
        let mut msg_iov_ptr = 0u64;
        if !crate::privileged::userptr::read_struct_from_user(msg as u64 + 16, &mut msg_iov_ptr) {
            return -E_FAULT;
        }
        let mut msg_iovlen_raw = 0u64;
        if !crate::privileged::userptr::read_struct_from_user(msg as u64 + 24, &mut msg_iovlen_raw)
        {
            return -E_FAULT;
        }
        let msg_iovlen_us = crate::privileged::glue::usize_from_u64(msg_iovlen_raw);
        if msg_iovlen_us == 0 || msg_iovlen_us > 1024 {
            return -E_INVAL;
        }
        if msg_iov_ptr == 0 {
            return -E_INVAL;
        }
        // 计算总可用 iov 容量 + 收集 iov (突破 4KB 栈限制).
        let mut cap: usize = 0;
        let mut lens: [usize; 1024] = [0usize; 1024];
        let mut bases: [u64; 1024] = [0u64; 1024];
        for i in 0..msg_iovlen_us {
            // 依据: 同 sm_sendmsg 的逐 iov 读取, 经 `read_struct_from_user` 拷出.
            let mut iov_base = 0u64;
            let mut iov_len_raw = 0u64;
            if !crate::privileged::userptr::read_struct_from_user(
                msg_iov_ptr + (i as u64) * 16,
                &mut iov_base,
            ) || !crate::privileged::userptr::read_struct_from_user(
                msg_iov_ptr + (i as u64) * 16 + 8,
                &mut iov_len_raw,
            ) {
                return -E_FAULT;
            }
            bases[i] = iov_base;
            lens[i] = crate::privileged::glue::usize_from_u64(iov_len_raw);
            if iov_base == 0 || lens[i] == 0 {
                continue;
            }
            cap = match cap.checked_add(lens[i]) {
                Some(v) => v,
                None => return -E_INVAL,
            };
        }
        if cap == 0 {
            return 0;
        }
        let Some(region) = crate::privileged::iobuf::IobRegion::alloc(cap) else {
            return -E_NOMEM;
        };
        let n = sm_recv(
            slot_id,
            region.as_mut_ptr(),
            crate::privileged::glue::low_u32_from_usize(cap),
            0,
            blocking,
        );
        if n <= 0 {
            return n;
        }
        // 拆分回 iov
        let mut left = crate::privileged::glue::usize_from_i32(n);
        let mut off = 0usize;
        for i in 0..msg_iovlen_us {
            if left == 0 {
                break;
            }
            if bases[i] == 0 || lens[i] == 0 {
                continue;
            }
            let cp = core::cmp::min(lens[i], left);
            // 依据: iov_base 由 functions 校验 cp 字节可写; 批次 8 起经
            // `copy_to_user` 拷出, 不解引用用户 VA (中途失败则停止拆分).
            // 依据: `region` 有效长度 >= n >= off + cp, 源切片在缓冲内.
            let src = core::slice::from_raw_parts(region.as_mut_ptr().add(off), cp);
            if crate::privileged::mm::copy_user::copy_to_user(bases[i], src, cp).is_err() {
                break;
            }
            off += cp;
            left -= cp;
        }
        n
    }
}

/// POSIX `close(fd)` 内核实现。
///
/// `slot_id` 为 smoltcp 槽位编号 (非进程 fd; 对象关闭时由本函数释放).
///
/// # Safety
/// `NET_LOCK` 持有; 由 `sys_close` 分发, cred 校验已通过。
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sm_close(slot_id: i32) -> i32 {
    // SAFETY: 类别 A. _guard 覆盖全块; 块内 unsafe = socket_set() 解引用 (remove
    // socket) 与 k_free 归还四个缓冲指针 (tcp/udp 的 rx/tx). 归还顺序在 sockets.remove
    // 之后 (TD-07: smoltcp socket 已 drop, buf 借用结束); 每个指针先判非空再 k_free,
    // 归还后立即经 raw setter 置 NULL 并清 handle/fd_type, 故不会二次释放.
    // 这些指针均由 k_malloc 分配且只在本锁内被访问.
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

        let stype = raw::fd_type(slot);
        // P6 (D11 / DECISION-097): socket 销毁 = 撤销其全部组成员资格. 逐位拆离,
        // 仅当本 socket 是该组最后一个成员才请求 iface 拆组 —— 其他 socket 的
        // 订阅必须原样保留.
        let mc_bits = raw::mc_slot_bits(slot);
        for idx in 0..MC_MAX_GROUPS {
            if mc_bits & (1u8 << idx) == 0 {
                continue;
            }
            // 先取址: `mc_force_leave` 令引用归零时会清空登记表表项, 事后再读就没了.
            let addr = raw::mc_addr_at(idx);
            // 簿记无条件推进 (socket 销毁是既定事实); iface 缺席只影响能否真拆掉订阅.
            if raw::mc_force_leave(slot, idx)
                && let (Some(addr), Some(stack)) = (addr, raw::stack_mut())
            {
                let _ = stack.iface.leave_multicast_group(addr);
            }
        }
        // 正常断开 (graceful close) 三步序: `close()` 发起 -> 排空 egress -> `remove()`.
        // 顺序不可颠倒: `raw::remove_socket(sockets, handle)` 会当场销毁 smoltcp socket, 缓冲区里
        // 尚未发出的 payload 与 FIN 直接作废 —— 对端只能等自己的超时才察觉连接消失.
        // 中间的 `smoltcp_net_stack_poll()` 让本 socket 的尾包与 FIN 在销毁前确实上线.
        // 调用前提: 本函数已持 `NET_STATE`, 与 tick 的 `poll_network` 同口径且不重入锁.
        let sockets = &mut *socket_set();

        match stype {
            1 => {
                let Some(sock) = raw::tcp_socket_mut(sockets, handle) else {
                    return -E_BADF;
                };
                sock.close();
            }
            2 => {
                let Some(sock) = raw::udp_socket_mut(sockets, handle) else {
                    return -E_BADF;
                };
                sock.close();
            }
            _ => {}
        }

        raw::smoltcp_net_stack_poll();
        // `smoltcp_net_stack_poll` 内部重新借用了 socket 集, 此处按新临界区重新取.
        let sockets = &mut *socket_set();
        let _ = raw::remove_socket(sockets, handle);
        // TD-07: smoltcp socket 已 drop, buf 借用结束, 此时 k_free 安全.
        // 四个 buffer 指针均来自 k_malloc 分配且尚未释放, 归还后立即置 NULL
        // (所在函数体已在 unsafe 块内).
        if !raw::tcp_rx_buf(slot).is_null() {
            crate::privileged::mm::k_free(raw::tcp_rx_buf(slot));
            raw::set_tcp_rx_buf(slot, core::ptr::null_mut());
        }
        if !raw::tcp_tx_buf(slot).is_null() {
            crate::privileged::mm::k_free(raw::tcp_tx_buf(slot));
            raw::set_tcp_tx_buf(slot, core::ptr::null_mut());
        }
        if !raw::udp_rx_buf(slot).is_null() {
            crate::privileged::mm::k_free(raw::udp_rx_buf(slot));
            raw::set_udp_rx_buf(slot, core::ptr::null_mut());
        }
        if !raw::udp_tx_buf(slot).is_null() {
            crate::privileged::mm::k_free(raw::udp_tx_buf(slot));
            raw::set_udp_tx_buf(slot, core::ptr::null_mut());
        }
        raw::set_socket_handle(slot, None);
        raw::set_fd_type(slot, 0);
        // D1: 清空 local 端点表槽位.
        raw::set_socket_local_endpoint(slot, None);
        // D9: 清空 remote 端点表槽位 (UDP connect 登记的对端).
        raw::set_socket_remote_endpoint(slot, None);
        // 归还槽位, 否则 socket/accept 循环会耗尽 MAX_SM_FD 个槽位.
        slots::free(slot);
        0
    }
}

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
unsafe fn sm_shutdown_locked(slot_id: i32, how: i32) -> i32 {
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
unsafe fn sm_socket_poll_locked(slot_id: i32, events: i16) -> i16 {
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
fn mc_membership(slot: usize, addr: IpAddress, join: bool) -> i32 {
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

// ============================================================================
// P1 契约测试 (host-test): D1 端点表 / D2 临时端口分配器 / G10 FD 归还
// ============================================================================
#[cfg(test)]
mod tests {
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
        let slot = slots::alloc().expect("分配槽位");
        let sid = i32::try_from(slot).expect("槽位号应可入 i32");
        raw::set_socket_handle(slot, Some(handle));
        raw::set_fd_type(slot, 1);

        let rev = unsafe { sm_socket_poll_locked(sid, POLLIN | POLLOUT) };
        assert_ne!(rev & POLLHUP, 0, "Closed TCP 应报 POLLHUP");
        assert_ne!(rev & POLLERR, 0, "Closed TCP 应报 POLLERR");
        slots::free_all();
    }
}
