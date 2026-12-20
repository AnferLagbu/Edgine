//! 模块 `addr`。

use super::{IpEndpoint, IpListenEndpoint, endpoint_to_smol, wire_to_smol};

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
pub(super) struct SockaddrIn {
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
pub(super) struct SockaddrIn6 {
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
pub(super) fn endpoint_to_listen(
    ep: crate::privileged::net::iface_trait::NetEndpoint,
) -> IpListenEndpoint {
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
