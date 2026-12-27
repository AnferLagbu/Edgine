//! 模块 `net`。

use super::{
    EG_DHCPV6_GET_POLICY, EG_DHCPV6_SET_POLICY, EG_GETADDRINFO, EgAddrInfo, EgDhcpv6Policy, Msghdr,
    SYS_ACCEPT, SYS_BIND, SYS_CLOSE, SYS_CONNECT, SYS_GETPEERNAME, SYS_GETSOCKNAME, SYS_GETSOCKOPT,
    SYS_IOCTL, SYS_LISTEN, SYS_RECVFROM, SYS_RECVMSG, SYS_SENDMSG, SYS_SENDTO, SYS_SETSOCKOPT,
    SYS_SHUTDOWN, SYS_SOCKET, SYS_SOCKETPAIR, arg_bits, ret_i32, ret_isize, sys1, sys2, sys3, sys4,
    sys5, sys6,
};

// ============================================================
// 网络 syscall wrapper
// ============================================================

#[must_use]
pub fn socket(domain: i32, sock_type: i32, protocol: i32) -> i32 {
    // SAFETY: S 类 — 三参全是协议族/类型/协议号数值, 门只搬运值不访存;
    // 内核 socket_syscall 按数值建对象, 无用户指针解引用.
    unsafe {
        ret_i32(sys3(
            SYS_SOCKET,
            arg_bits(i64::from(domain)),
            arg_bits(i64::from(sock_type)),
            arg_bits(i64::from(protocol)),
        ))
    }
}

/// `socketpair(domain, type, protocol, sv)` — 创建一对互连套接字并写回两个 fd.
///
/// 当前内核仅支持 `AF_UNIX` (domain=1); 成功返回 0, 失败返 `-Errno`.
#[must_use]
pub fn socketpair(domain: i32, sock_type: i32, protocol: i32, sv: &mut [i32; 2]) -> i32 {
    // SAFETY: T 类 — sv 取自定长数组活借用, 内核恰写 2 个 i32 (8 字节), 容量一致.
    unsafe {
        ret_i32(sys4(
            SYS_SOCKETPAIR,
            arg_bits(i64::from(domain)),
            arg_bits(i64::from(sock_type)),
            arg_bits(i64::from(protocol)),
            sv.as_mut_ptr() as u64,
        ))
    }
}

#[must_use]
pub fn bind(sockfd: i32, addr: *const u8, addrlen: u32) -> i32 {
    // SAFETY: R 类 — 调用方契约: addr 指向至少 addrlen 字节可读的 sockaddr
    // (sockaddr_un / sockaddr_in / sockaddr_in6), 且该内存在本调用期间存活.
    // 本层只把指针值搬进寄存器, 从不解引用; 内核 bind_syscall 先读 sun_family
    // 分流, UDS 路径经 raw_read_sockaddr_un 按 addrlen 校验并 copy-in,
    // INET/INET6 路径由 privileged 校验用户区间, 越界返 -EFAULT.
    unsafe {
        ret_i32(sys3(
            SYS_BIND,
            arg_bits(i64::from(sockfd)),
            addr as u64,
            u64::from(addrlen),
        ))
    }
}

#[must_use]
pub fn listen(sockfd: i32, backlog: i32) -> i32 {
    // SAFETY: S 类 — fd 与 backlog 均为数值; 内核 listen_syscall 拒负值后按
    // fd 解析 socket 对象, 不访存用户内存.
    unsafe {
        ret_i32(sys2(
            SYS_LISTEN,
            arg_bits(i64::from(sockfd)),
            arg_bits(i64::from(backlog)),
        ))
    }
}

pub fn accept(sockfd: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    // SAFETY: R 类 — 调用方契约: addr 指向可写的 sockaddr 缓冲, addrlen 指向
    // 一个 u32 (入参为缓冲容量, 出参为实际地址长度), 两者在调用期间存活且
    // 互不重叠. 本层不解引用; 内核 accept_syscall 经 privileged 校验这两个
    // 用户区间后回写, 无效则返 -EFAULT; UDS 分支忽略这两个出参.
    unsafe {
        ret_i32(sys3(
            SYS_ACCEPT,
            arg_bits(i64::from(sockfd)),
            addr as u64,
            addrlen as u64,
        ))
    }
}

#[must_use]
pub fn connect(sockfd: i32, addr: *const u8, addrlen: u32) -> i32 {
    // SAFETY: R 类 — 调用方契约同 bind: addr 指向至少 addrlen 字节可读的
    // sockaddr 且存活至返回. 本层只搬运指针值; 内核 connect_syscall 读
    // sun_family 分流后按 addrlen 校验/copy-in (UDS) 或交 privileged 校验
    // 用户区间 (INET/INET6).
    unsafe {
        ret_i32(sys3(
            SYS_CONNECT,
            arg_bits(i64::from(sockfd)),
            addr as u64,
            u64::from(addrlen),
        ))
    }
}

// sendto/recvfrom 为 6 参数 syscall; 显式传入 a5/a6 (含 null) 以规避内核从
// r8/r9 采集残留寄存器值被误当作地址指针的隐患 (见 DECISION-032).
#[must_use]
pub fn sendto(
    sockfd: i32,
    buf: *const u8,
    len: usize,
    flags: i32,
    dest: *const u8,
    destlen: u32,
) -> isize {
    // SAFETY: R 类 — 调用方契约: buf 指向至少 len 字节可读缓冲, dest 指向至少
    // destlen 字节可读的 sockaddr, 两者在调用期间存活. 本层只搬运指针值,
    // 不解引用; 内核 sendto_syscall 对 UDS 路径 raw_copy_in(buf, len) +
    // raw_read_sockaddr_un(dest, destlen), INET 路径交 privileged 校验用户区间,
    // 越界返 -EFAULT. a5/a6 显式传入 (见上 DECISION-032 注).
    unsafe {
        ret_isize(sys6(
            SYS_SENDTO,
            arg_bits(i64::from(sockfd)),
            buf as u64,
            len as u64,
            arg_bits(i64::from(flags)),
            dest as u64,
            u64::from(destlen),
        ))
    }
}

pub fn recvfrom(
    sockfd: i32,
    buf: *mut u8,
    len: usize,
    flags: i32,
    src: *mut u8,
    srclen: *mut u32,
) -> isize {
    // SAFETY: R 类 — 调用方契约: buf 指向至少 len 字节**可写**缓冲; src 若非 0
    // 须指向可写 sockaddr, srclen 若非 0 须指向一个 u32, 均在调用期间存活.
    // 本层不解引用; 内核 recvfrom_syscall 校验 buf 区间后 copy-out 至多 len
    // 字节. 注意 UDS 分支 (v1) 显式忽略 src/srclen 不回填, INET 分支才按
    // 校验后的区间写回源地址, 故不得假定返回后 src 一定被填.
    unsafe {
        ret_isize(sys6(
            SYS_RECVFROM,
            arg_bits(i64::from(sockfd)),
            buf as u64,
            len as u64,
            arg_bits(i64::from(flags)),
            src as u64,
            srclen as u64,
        ))
    }
}

#[must_use]
pub fn send(sockfd: i32, buf: *const u8, len: usize, flags: i32) -> isize {
    // SAFETY: R 类 — 调用方契约: buf 指向至少 len 字节可读缓冲且存活至返回;
    // 本层不解引用, 内核按 len 校验后 copy-in. 复用 SYS_SENDTO 但 a5/a6 显式
    // 传 0 (无目标地址 ⇒ 走已连接 socket 路径), 避免残留寄存器被当作指针.
    unsafe {
        ret_isize(sys6(
            SYS_SENDTO,
            arg_bits(i64::from(sockfd)),
            buf as u64,
            len as u64,
            arg_bits(i64::from(flags)),
            0,
            0,
        ))
    }
}

pub fn recv(sockfd: i32, buf: *mut u8, len: usize, flags: i32) -> isize {
    // SAFETY: R 类 — 调用方契约: buf 指向至少 len 字节可写缓冲且存活至返回;
    // 本层不解引用, 内核校验区间后 copy-out 至多 len 字节. 复用 SYS_RECVFROM
    // 且 a5/a6 显式传 0 ⇒ 不请求源地址回填.
    unsafe {
        ret_isize(sys6(
            SYS_RECVFROM,
            arg_bits(i64::from(sockfd)),
            buf as u64,
            len as u64,
            arg_bits(i64::from(flags)),
            0,
            0,
        ))
    }
}

#[must_use]
pub fn sendmsg(sockfd: i32, msg: *const Msghdr, flags: i32) -> isize {
    // SAFETY: R 类 — 调用方契约: msg 指向 56 字节 Msghdr (内核按该定长校验),
    // 其 msg_iov 指向 iovlen 个 16 字节 Iovec (iovlen ∈ 1..=1024), 各 iov_base
    // 指向 iov_len 字节可读缓冲; msg_control 若非 0 须指向 msg_controllen 字节
    // **可写**区域 (SO_PASSCRED 的 UDS 路径会回写 28 字节凭据 cmsg). 上述内存
    // 均须存活至返回. 本层只搬运 msg 指针值, 不解引用; 内核 sendmsg_syscall
    // 逐段 validate_user_buf 后经 read/write_u64_to_user 访问, 越界返 -EFAULT.
    unsafe {
        ret_isize(sys3(
            SYS_SENDMSG,
            arg_bits(i64::from(sockfd)),
            msg as u64,
            arg_bits(i64::from(flags)),
        ))
    }
}

pub fn recvmsg(sockfd: i32, msg: *mut Msghdr, flags: i32) -> isize {
    // SAFETY: R 类 — 调用方契约: msg 指向 56 字节**可写** Msghdr, msg_iov 指向
    // iovlen 个 16 字节 Iovec 且各 iov_base 指向 iov_len 字节可写缓冲,
    // msg_control 若非 0 须可写 (内核回写对端注入的 SCM_CREDENTIALS cmsg 并
    // 更新 msg_controllen / msg_flags). 全部内存存活至返回. 本层不解引用;
    // 内核 recvmsg_syscall 逐段校验用户区间后搬运, 越界返 -EFAULT.
    unsafe {
        ret_isize(sys3(
            SYS_RECVMSG,
            arg_bits(i64::from(sockfd)),
            msg as u64,
            arg_bits(i64::from(flags)),
        ))
    }
}

#[must_use]
pub fn setsockopt(sockfd: i32, level: i32, optname: i32, optval: *const u8, optlen: u32) -> i32 {
    // SAFETY: R 类 — 调用方契约: optval 指向至少 optlen 字节可读的选项值且
    // 存活至返回. 本层不解引用; 内核 setsockopt_syscall 对 SOL_SOCKET/
    // SO_PASSCRED 先 copy-in min(optlen, 20) 字节再要求 ≥4, 其余选项交
    // privileged 按 optlen 校验用户区间, 越界返 -EFAULT.
    unsafe {
        ret_i32(sys5(
            SYS_SETSOCKOPT,
            arg_bits(i64::from(sockfd)),
            arg_bits(i64::from(level)),
            arg_bits(i64::from(optname)),
            optval as u64,
            u64::from(optlen),
        ))
    }
}

pub fn getsockopt(sockfd: i32, level: i32, optname: i32, optval: *mut u8, optlen: *mut u32) -> i32 {
    // SAFETY: R 类 — 调用方契约: optval 指向可写缓冲, optlen 指向一个 u32
    // (入参为容量, 出参为实际长度), 两者存活至返回且互不重叠. 本层不解引用;
    // 内核 getsockopt_syscall 交 privileged 校验这两个用户区间后回写,
    // 无效返 -EFAULT.
    unsafe {
        ret_i32(sys5(
            SYS_GETSOCKOPT,
            arg_bits(i64::from(sockfd)),
            arg_bits(i64::from(level)),
            arg_bits(i64::from(optname)),
            optval as u64,
            optlen as u64,
        ))
    }
}

pub fn getsockname(sockfd: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    // SAFETY: R 类 — 调用方契约: addr 指向可写 sockaddr 缓冲, addrlen 指向一个
    // u32 (入参容量 / 出参实际长度), 两者存活至返回且互不重叠. 本层不解引用;
    // 内核 getsockname_syscall 交 privileged 校验这两个用户区间后回写本端地址.
    unsafe {
        ret_i32(sys3(
            SYS_GETSOCKNAME,
            arg_bits(i64::from(sockfd)),
            addr as u64,
            addrlen as u64,
        ))
    }
}

pub fn getpeername(sockfd: i32, addr: *mut u8, addrlen: *mut u32) -> i32 {
    // SAFETY: R 类 — 调用方契约同 getsockname, 回写的是对端地址; 本层只搬运
    // 指针值, 内核校验用户区间后写入, 无效返 -EFAULT.
    unsafe {
        ret_i32(sys3(
            SYS_GETPEERNAME,
            arg_bits(i64::from(sockfd)),
            addr as u64,
            addrlen as u64,
        ))
    }
}

/// `EG_GETADDRINFO(name, out)` — 双栈 DNS 解析 (DNS 双栈 E1, IPv6 优先).
///
/// 成功返 0 并回写单个 [`EgAddrInfo`]; 解析失败返 `-ENOENT`, 主机名非 UTF-8
/// 返 `-EINVAL`, 用户缓冲无效返 `-EFAULT`. `name` 为主机名字节 (不含 NUL 终止符).
#[must_use]
pub fn getaddrinfo(name: &[u8], out: &mut EgAddrInfo) -> i64 {
    // SAFETY: B 类 (name) + T 类 (out) — name 的指针与长度同取自一个活借用,
    // 按文档契约不含 NUL, 内核按 name_len 校验区间后 copy-in 再做 UTF-8 校验;
    // out 是 repr(C) 定长 EgAddrInfo, 指针由 from_mut 从活借用取得, 内核经
    // write_struct_to_user 校验该结构大小的用户区间后回写. 两借用均存活至返回.
    unsafe {
        sys3(
            EG_GETADDRINFO,
            name.as_ptr() as u64,
            name.len() as u64,
            core::ptr::from_mut(out) as u64,
        )
    }
}

/// `EG_DHCPV6_SET_POLICY(policy)` — 设置 `DHCPv6` 运行时策略 + 启用开关 (#298).
///
/// 成功返 0; `enabled` 非 0/1 或策略字段非法返 `-EINVAL`, 用户缓冲无效返 `-EFAULT`.
/// `policy.enabled` 取 0 (关闭内核客户端, 用户态守护接管) / 1 (启用).
#[must_use]
pub fn dhcpv6_set_policy(policy: &EgDhcpv6Policy) -> i64 {
    // SAFETY: T 类 (只读方向) — EgDhcpv6Policy 是 edgine-abi 单源的 repr(C)
    // 定长结构, 指针由 from_ref 从活借用取得且存活至返回; 内核
    // dhcpv6_set_policy_syscall 经 read_struct_from_user 校验该结构大小的用户
    // 区间后只读拷入内核栈副本, 不回写用户内存.
    unsafe { sys1(EG_DHCPV6_SET_POLICY, core::ptr::from_ref(policy) as u64) }
}

/// `EG_DHCPV6_GET_POLICY(policy)` — 读取当前 `DHCPv6` 运行时策略 + 启用开关 (#298).
///
/// 成功返 0 并回写 [`EgDhcpv6Policy`] (客户端未构造时返待生效配置或默认值);
/// 用户缓冲无效返 `-EFAULT`.
#[must_use]
pub fn dhcpv6_get_policy(policy: &mut EgDhcpv6Policy) -> i64 {
    // SAFETY: T 类 — 同一 repr(C) 定长 ABI 结构, 指针由 from_mut 从活借用取得;
    // 内核 dhcpv6_get_policy_syscall 经 write_struct_to_user 校验该结构大小的
    // 用户区间后回写, 借用存活至返回.
    unsafe { sys1(EG_DHCPV6_GET_POLICY, core::ptr::from_mut(policy) as u64) }
}

/// `shutdown(sockfd, how)` — D7 半关语义透传 (`SHUT_RD`/`SHUT_WR`/`SHUT_RDWR`).
#[must_use]
pub fn shutdown(sockfd: i32, how: i32) -> i32 {
    // SAFETY: S 类 — fd 与 how 均为数值; 内核 shutdown_syscall 按 fd 解析对象
    // 后执行半关, 不访存用户内存.
    unsafe {
        ret_i32(sys2(
            SYS_SHUTDOWN,
            arg_bits(i64::from(sockfd)),
            arg_bits(i64::from(how)),
        ))
    }
}

#[must_use]
pub fn close_socket(sockfd: i32) -> i32 {
    // SAFETY: S 类 — 唯一参数是 fd 数值; 内核按 fd 查表关闭对象, 无用户指针
    // 解引用.
    unsafe { ret_i32(sys1(SYS_CLOSE, arg_bits(i64::from(sockfd)))) }
}

#[must_use]
pub fn ioctl(fd: i32, request: u64, arg: u64) -> i32 {
    // SAFETY: R 类 — arg 的语义由 request 决定: TIOCGWINSZ 与 UFFDIO_* 下它是
    // 指向调用方**可写**结构 (Winsize / uffd ioctl 参数) 的用户指针, 须存活至
    // 返回; 其余 request 下它是数值. 本层只搬运该 u64, 从不解引用; 内核
    // ioctl_syscall 按 request 分流, 指针形态经 write_struct_to_user / uffd
    // 路径校验用户区间后访问, 无效返 -EFAULT.
    unsafe { ret_i32(sys3(SYS_IOCTL, arg_bits(i64::from(fd)), request, arg)) }
}
