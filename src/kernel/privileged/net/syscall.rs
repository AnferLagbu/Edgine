//! Socket 系统调用 — privileged TCB 入口
//!
//! 服务于 `functions::net::syscall` 调用的 raw unsafe 桥接。
//! 实际完成:
//! - 用户空间数据 copy-in/copy-out (依赖 `userptr::validate_user_buf`)
//! - 调 smoltcp 协议栈 (`privileged::net::init::sm`_*)
//!
//! functions 层通过 privileged 层接口访问,本模块是 functions/net/syscall.rs 的 TCB 后端.

use crate::privileged::errno::Errno;
use crate::privileged::mm::{
    copy_from_user as safe_copy_from_user, copy_to_user as safe_copy_to_user,
};
use crate::privileged::net_socket;
use crate::privileged::userptr;

use crate::privileged::net::socket_types::{
    Domain, SOCK_NONBLOCK, SockAddrIn, SockAddrUn, SockType,
};

/// 用户地址回写缓冲上限 (`sockaddr_in6` = 28 字节; V4 为 16 字节).
///
/// accept / recvfrom / getsockname / getpeername 的 `addr` 由 sm 层按对端族直接回写,
/// 本层按该上限统一校验 (sm 的安全契约要求最多 28 字节可写).
const USER_SOCKADDR_MAX: u64 = 28;

// ============================================================================
// 用户空间数据搬运 (TCB)
// ============================================================================

/// 从用户空间读 8 字节 `sockaddr_in,返回` (`SockAddrIn`, Errno)
///
/// # Errors
/// 当 `ptr` 无效或无法从用户空间拷贝数据时返回 `Errno::Efault`;
/// 当地址族不是 `AF_INET` (2) 时返回 `Errno::Eafnosupport`.
pub fn raw_read_sockaddr_in(ptr: u64) -> Result<SockAddrIn, Errno> {
    if ptr == 0 || !userptr::validate_user_buf(ptr, 8) {
        return Err(Errno::Efault);
    }
    let mut buf = [0u8; 8];
    // P0-I-37 修复: 走异常表保护版 copy_from_user, 用户 munmap 缓冲区时
    // 返回 EFAULT 而非 panic.
    if safe_copy_from_user(&mut buf, ptr, 8).is_err() {
        return Err(Errno::Efault);
    }
    // 双栈 (DECISION-032): sin_family 用主机序 (NE) 读取, 与 Linux sa_family_t
    // 一致, 且与 sm_fi.rs::parse_endpoint_trait 的 read_unaligned 读取契约对齐.
    // sin_port 保持 BE (POSIX 网络字节序), 与 sm_fi.rs::parse_endpoint_trait
    // 的 u16::from_be(sin.sin_port) 一致.
    let family = u16::from_ne_bytes([buf[0], buf[1]]);
    if family != 2 {
        return Err(Errno::Eafnosupport);
    }
    let port = u16::from_be_bytes([buf[2], buf[3]]);
    let mut ip = [0u8; 4];
    ip.copy_from_slice(&buf[4..8]);
    Ok(SockAddrIn { port, ip })
}

/// 从用户空间读 28 字节 `sockaddr_in6` (双栈, DECISION-032), 返回原始字节.
///
/// 调用方 (`sm_bind/sm_connect/sm_sendto`) 内部通过 `parse_endpoint_trait`
/// 按 family 分支解析, 此处仅做 copy-in 与边界校验. 族字段校验由
/// 调用方在分流时经 `raw_read_sun_family` 完成, 与本函数保持一致.
///
/// # Errors
/// 当 `ptr` 无效或无法从用户空间拷贝 28 字节时返回 `Errno::Efault`.
pub fn raw_read_sockaddr_in6(ptr: u64) -> Result<[u8; 28], Errno> {
    if ptr == 0 || !userptr::validate_user_buf(ptr, 28) {
        return Err(Errno::Efault);
    }
    let mut buf = [0u8; 28];
    if safe_copy_from_user(&mut buf, ptr, 28).is_err() {
        return Err(Errno::Efault);
    }
    Ok(buf)
}

/// copy-in 用户空间数据到 `alloc::vec::Vec`
///
/// # Errors
/// 当 `ptr` 无效 (`ptr == 0` 或未通过用户缓冲区校验) 或拷贝失败时返回 `Errno::Efault`.
pub fn raw_copy_in(ptr: u64, len: u32) -> Result<alloc::vec::Vec<u8>, Errno> {
    if len == 0 {
        return Ok(alloc::vec::Vec::new());
    }
    if ptr == 0 || !userptr::validate_user_buf(ptr, u64::from(len)) {
        return Err(Errno::Efault);
    }
    let mut buf = alloc::vec![0u8; len as usize];
    // P0-I-37 修复: 走异常表保护版
    if safe_copy_from_user(&mut buf, ptr, len as usize).is_err() {
        return Err(Errno::Efault);
    }
    Ok(buf)
}

/// copy-out 内核数据到用户空间,返回实际写入字节数
///
/// # Errors
/// 当 `ptr` 无效 (`ptr == 0` 或未通过用户缓冲区校验) 或写入失败时返回 `Errno::Efault`.
pub fn raw_copy_out(ptr: u64, len: u32, data: &[u8]) -> Result<u32, Errno> {
    if len == 0 {
        return Ok(0);
    }
    if ptr == 0 || !userptr::validate_user_buf(ptr, u64::from(len)) {
        return Err(Errno::Efault);
    }
    let n = data.len().min(len as usize);
    // P0-I-37 修复: 走异常表保护版
    if safe_copy_to_user(ptr, &data[..n], n).is_err() {
        return Err(Errno::Efault);
    }
    Ok(crate::privileged::glue::low_u32_from_usize(n))
}

/// 读取 4 字节 u32
///
/// 批次 8 起经 `copy_from_user` (逐页翻译 + 直射区别名) 读取; host 构建保留
/// 宿主 memcpy 语义 (只锁判据面).
///
/// # Errors
/// 当 `ptr` 无效或未通过用户缓冲区校验时返回 `Errno::Efault`.
pub fn raw_read_u32(ptr: u64) -> Result<u32, Errno> {
    if ptr == 0 || !userptr::validate_user_buf(ptr, 4) {
        return Err(Errno::Efault);
    }
    let mut buf = [0u8; 4];
    #[cfg(feature = "host-test")]
    {
        // SAFETY: host 测试无页表模型, 按字节 memcpy 自宿主内存 (判据已过).
        unsafe {
            core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), 4);
        }
    }
    #[cfg(not(feature = "host-test"))]
    if safe_copy_from_user(&mut buf, ptr, 4).is_err() {
        return Err(Errno::Efault);
    }
    Ok(u32::from_ne_bytes(buf))
}

/// 写入 4 字节 u32
///
/// 批次 8 起经 `copy_to_user` (逐页翻译 + 直射区别名) 写入; host 构建保留
/// 宿主 memcpy 语义.
///
/// # Errors
/// 当 `ptr` 无效或未通过用户缓冲区校验时返回 `Errno::Efault`.
pub fn raw_write_u32(ptr: u64, v: u32) -> Result<(), Errno> {
    if ptr == 0 || !userptr::validate_user_buf(ptr, 4) {
        return Err(Errno::Efault);
    }
    let bytes = v.to_ne_bytes();
    #[cfg(feature = "host-test")]
    {
        // SAFETY: host 测试无页表模型, 按字节 memcpy 到宿主内存 (判据已过).
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, 4);
        }
        Ok(())
    }
    #[cfg(not(feature = "host-test"))]
    {
        if safe_copy_to_user(ptr, &bytes, 4).is_err() {
            return Err(Errno::Efault);
        }
        Ok(())
    }
}

// ============================================================================
// sockaddr_un 解析 (Phase C.3 UDS)
// ============================================================================

/// 从用户指针读 2 字节 `sun_family` (原生序 u16)
///
/// 批次 8 起经 `copy_from_user` 读取; 原先的逐字节 volatile 读合并为一次拷贝
/// (用户并发改写语义与 `copy_from_user` 的其他站点一致).
///
/// # Errors
/// 当 `ptr` 无效或未通过用户缓冲区校验时返回 `Errno::Efault`.
pub fn raw_read_sun_family(ptr: u64) -> Result<u16, Errno> {
    if ptr == 0 || !userptr::validate_user_buf(ptr, 2) {
        return Err(Errno::Efault);
    }
    let mut buf = [0u8; 2];
    #[cfg(feature = "host-test")]
    {
        // SAFETY: host 测试无页表模型, 按字节 memcpy 自宿主内存 (判据已过).
        unsafe {
            core::ptr::copy_nonoverlapping(ptr as *const u8, buf.as_mut_ptr(), 2);
        }
    }
    #[cfg(not(feature = "host-test"))]
    if safe_copy_from_user(&mut buf, ptr, 2).is_err() {
        return Err(Errno::Efault);
    }
    // 与旧实现的 `from_be_bytes([hi, lo])` 等价 (低地址为低字节, 原生序).
    Ok(u16::from_ne_bytes(buf))
}

/// 从用户指针读 `sockaddr_un` (110 字节布局: family u16 + path`[108]`)
///
/// 返回 (`path_bytes`, `path_len)。若用户提供的` addrlen 不足 2 字节返回 EFAULT。
///
/// # Errors
/// 当 `ptr` 无效、`addrlen` 不足 2 字节或拷贝失败时返回 `Errno::Efault`;
/// 当 `sun_family` 不是 `AF_UNIX` (1) 时返回 `Errno::Eafnosupport`;
/// 当路径以 NUL 开头 (空路径) 时返回 `Errno::Einval`.
pub fn raw_read_sockaddr_un(ptr: u64, addrlen: u32) -> Result<SockAddrUn, Errno> {
    if ptr == 0 || addrlen < 2 {
        return Err(Errno::Efault);
    }
    if !userptr::validate_user_buf(ptr, u64::from(addrlen)) {
        return Err(Errno::Efault);
    }
    let mut buf = [0u8; 110];
    let copy_len = (addrlen as usize).min(110);
    // P0-I-37 修复: 走异常表保护版
    if safe_copy_from_user(&mut buf[..copy_len], ptr, copy_len).is_err() {
        return Err(Errno::Efault);
    }
    // 校验 family = AF_UNIX = 1
    let family = u16::from_be_bytes([buf[0], buf[1]]);
    if family != 1 {
        return Err(Errno::Eafnosupport);
    }
    // 路径从 offset 2 开始, 到第一个 NUL 或末尾
    let path_bytes = &buf[2..copy_len];
    let nul_pos = path_bytes
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(path_bytes.len());
    if nul_pos == 0 {
        return Err(Errno::Einval);
    }
    let mut path = [0u8; 108];
    path[..nul_pos].copy_from_slice(&path_bytes[..nul_pos]);
    Ok(SockAddrUn {
        path,
        path_len: crate::privileged::glue::low_u16_from_usize(nul_pos),
    })
}

/// 向用户指针写 `sockaddr_un` (110 字节布局)
///
/// # Errors
/// 当 `ptr`/`addrlen_ptr` 无效或任一用户缓冲区校验失败时返回 `Errno::Efault`.
pub fn raw_write_sockaddr_un(ptr: u64, addrlen_ptr: u64, addr: &SockAddrUn) -> Result<(), Errno> {
    if ptr == 0 || addrlen_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !userptr::validate_user_buf(ptr, 110) {
        return Err(Errno::Efault);
    }
    if !userptr::validate_user_buf(addrlen_ptr, 4) {
        return Err(Errno::Efault);
    }
    let mut buf = [0u8; 110];
    buf[0..2].copy_from_slice(&(1u16).to_be_bytes()); // AF_UNIX
    let n = addr.path_len as usize;
    buf[2..2 + n].copy_from_slice(&addr.path[..n]);
    // P0-I-37 修复: 走异常表保护版
    if safe_copy_to_user(ptr, &buf, 110).is_err() {
        return Err(Errno::Efault);
    }
    // 写回 addrlen = 110
    let total = crate::privileged::glue::low_u32_from_usize(n + 2);
    let total_bytes = total.to_ne_bytes();
    if safe_copy_to_user(addrlen_ptr, &total_bytes, 4).is_err() {
        return Err(Errno::Efault);
    }
    Ok(())
}

// ============================================================================
// Socket 12 Syscall TCB 实现
// ============================================================================

/// socket — 创建 socket, 成功返回**槽位编号** (进程 fd 由 functions 侧分配)
#[must_use]
pub fn socket_syscall(domain: i32, sock_type: i32, _protocol: i32) -> i64 {
    let Some(d) = Domain::from_i32(domain) else {
        return Errno::Eafnosupport.as_ret();
    };
    // SOCK_NONBLOCK 是 type 参数的标志位, 非 socket 类型本身: 校验前剥离,
    // 只对基础类型过 SockType. 非阻塞属性归 `functions::net::SocketFile`,
    // 本层不再持有 per-slot 标志.
    let base_type = sock_type & !SOCK_NONBLOCK;
    let Some(t) = SockType::from_i32(base_type) else {
        return Errno::Einval.as_ret();
    };
    let slot_id = net_socket::sm_socket(d as i32, t as i32, 0);
    if slot_id < 0 {
        Errno::Einval.as_ret()
    } else {
        i64::from(slot_id)
    }
}

/// bind — 绑定本地地址到 socket (按 sockaddr 族分流 IPv4/IPv6)
#[must_use]
pub fn bind_syscall(slot_id: i32, addr_ptr: u64, _addrlen: u32) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // 双栈 (DECISION-032): 按 sockaddr 族分流 — 2 = AF_INET, 10 = AF_INET6
    let family = match raw_read_sun_family(addr_ptr) {
        Ok(f) => f,
        Err(e) => return e.as_ret(),
    };
    let rc = match family {
        2 => {
            let addr = match raw_read_sockaddr_in(addr_ptr) {
                Ok(a) => a,
                Err(e) => return e.as_ret(),
            };
            // 双栈 (DECISION-032): sin_family 用主机序 (NE), 与 sm_fi.rs
            // parse_endpoint_trait 的 read_unaligned 读取一致. sin_port 保持
            // BE (POSIX), 与 sm_fi.rs 的 u16::from_be(sin.sin_port) 一致.
            let mut bytes = [0u8; 8];
            bytes[0..2].copy_from_slice(&(2u16).to_ne_bytes());
            bytes[2..4].copy_from_slice(&addr.port.to_be_bytes());
            bytes[4..8].copy_from_slice(&addr.ip);
            // SAFETY: bytes 为栈上有效 8 字节 sockaddr, sm_bind 同步读取.
            unsafe { net_socket::sm_bind(slot_id, bytes.as_ptr(), 8) }
        }
        10 => {
            let buf = match raw_read_sockaddr_in6(addr_ptr) {
                Ok(b) => b,
                Err(e) => return e.as_ret(),
            };
            // SAFETY: buf 为栈上有效 28 字节 sockaddr, sm_bind 同步读取.
            unsafe { net_socket::sm_bind(slot_id, buf.as_ptr(), 28) }
        }
        _ => return Errno::Eafnosupport.as_ret(),
    };
    i64::from(rc)
}

/// listen — 将 socket 置为监听状态并设置连接队列长度
#[must_use]
pub fn listen_syscall(slot_id: i32, backlog: i32) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    if backlog < 0 {
        return Errno::Einval.as_ret();
    }
    let rc = net_socket::sm_listen(slot_id, backlog);
    i64::from(rc)
}

/// accept — 接受连接, 并把对端地址回写到 `addr`/`addrlen` (二者可为 0)。
#[must_use]
pub fn accept_syscall(slot_id: i32, addr_ptr: u64, addrlen_ptr: u64, blocking: bool) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // addr/addrlen 可为 0 (表示不关心); 非 0 时须为完整合法的用户可写区间
    // (区间上界 + 加法回绕 + 已映射); sm 层按用户 `*addrlen` 容量截断回写
    // (最多 28 字节, 并把实际长度回填 `*addrlen`).
    if (addr_ptr != 0 && !userptr::validate_user_buf(addr_ptr, USER_SOCKADDR_MAX))
        || (addrlen_ptr != 0 && !userptr::validate_user_buf(addrlen_ptr, 4))
    {
        return Errno::Efault.as_ret();
    }
    // SAFETY: 上方已校验非零指针的区间与映射; sm 层按 `*addrlen` 容量截断回写 (可为 0).
    let rc = unsafe {
        net_socket::sm_accept(
            slot_id,
            addr_ptr as *mut u8,
            addrlen_ptr as *mut u32,
            blocking,
        )
    };
    i64::from(rc)
}

/// connect — 连接远端地址 (按 sockaddr 族分流 IPv4/IPv6)
#[must_use]
pub fn connect_syscall(slot_id: i32, addr_ptr: u64, _addrlen: u32, blocking: bool) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // 双栈 (DECISION-032): 按 sockaddr 族分流 — 2 = AF_INET, 10 = AF_INET6
    let family = match raw_read_sun_family(addr_ptr) {
        Ok(f) => f,
        Err(e) => return e.as_ret(),
    };
    let rc = match family {
        2 => {
            let addr = match raw_read_sockaddr_in(addr_ptr) {
                Ok(a) => a,
                Err(e) => return e.as_ret(),
            };
            // 双栈 (DECISION-032): sin_family 用主机序 (NE), sin_port 保持 BE.
            let mut bytes = [0u8; 8];
            bytes[0..2].copy_from_slice(&(2u16).to_ne_bytes());
            bytes[2..4].copy_from_slice(&addr.port.to_be_bytes());
            bytes[4..8].copy_from_slice(&addr.ip);
            // SAFETY: bytes 为栈上有效 8 字节 sockaddr, sm_connect 同步读取.
            unsafe { net_socket::sm_connect(slot_id, bytes.as_ptr(), 8, blocking) }
        }
        10 => {
            let buf = match raw_read_sockaddr_in6(addr_ptr) {
                Ok(b) => b,
                Err(e) => return e.as_ret(),
            };
            // SAFETY: buf 为栈上有效 28 字节 sockaddr, sm_connect 同步读取.
            unsafe { net_socket::sm_connect(slot_id, buf.as_ptr(), 28, blocking) }
        }
        _ => return Errno::Eafnosupport.as_ret(),
    };
    i64::from(rc)
}

/// sendto / send — 发送数据, 指定目标地址时按族分流, 否则走已连接路径
#[must_use]
pub fn sendto_syscall(
    slot_id: i32,
    buf_ptr: u64,
    len: u32,
    flags: i32,
    dest_ptr: u64,
    _dest_len: u32,
    blocking: bool,
) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    let data = match raw_copy_in(buf_ptr, len) {
        Ok(v) => v,
        Err(e) => return e.as_ret(),
    };
    let rc = if dest_ptr == 0 {
        // SAFETY: data 为已 copy-in 的内核 Vec, sm_send 同步读取.
        unsafe {
            net_socket::sm_send(
                slot_id,
                data.as_ptr(),
                crate::privileged::glue::low_u32_from_usize(data.len()),
                flags,
                blocking,
            )
        }
    } else {
        // 双栈 (DECISION-032): 按 sockaddr 族分流 — 2 = AF_INET, 10 = AF_INET6
        let family = match raw_read_sun_family(dest_ptr) {
            Ok(f) => f,
            Err(e) => return e.as_ret(),
        };
        match family {
            2 => {
                let dest = match raw_read_sockaddr_in(dest_ptr) {
                    Ok(a) => a,
                    Err(e) => return e.as_ret(),
                };
                // 双栈 (DECISION-032): sin_family 用主机序 (NE), sin_port 保持 BE.
                let mut bytes = [0u8; 8];
                bytes[0..2].copy_from_slice(&(2u16).to_ne_bytes());
                bytes[2..4].copy_from_slice(&dest.port.to_be_bytes());
                bytes[4..8].copy_from_slice(&dest.ip);
                // SAFETY: data / bytes 均为内核侧有效缓冲, sm_sendto 同步读取.
                unsafe {
                    net_socket::sm_sendto(
                        slot_id,
                        data.as_ptr(),
                        crate::privileged::glue::low_u32_from_usize(data.len()),
                        flags,
                        bytes.as_ptr(),
                        8,
                        blocking,
                    )
                }
            }
            10 => {
                let buf = match raw_read_sockaddr_in6(dest_ptr) {
                    Ok(b) => b,
                    Err(e) => return e.as_ret(),
                };
                // SAFETY: data / buf 均为内核侧有效缓冲, sm_sendto 同步读取.
                unsafe {
                    net_socket::sm_sendto(
                        slot_id,
                        data.as_ptr(),
                        crate::privileged::glue::low_u32_from_usize(data.len()),
                        flags,
                        buf.as_ptr(),
                        28,
                        blocking,
                    )
                }
            }
            _ => return Errno::Eafnosupport.as_ret(),
        }
    };
    i64::from(rc)
}

/// recvfrom / recv — 接收数据到用户缓冲区, 并回写对端地址 (D9).
#[must_use]
pub fn recvfrom_syscall(
    slot_id: i32,
    buf_ptr: u64,
    len: u32,
    flags: i32,
    src_ptr: u64,
    src_len_ptr: u64,
    blocking: bool,
) -> i64 {
    const MAX: usize = 4096;
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    if buf_ptr == 0 || len == 0 {
        return Errno::Efault.as_ret();
    }
    if !userptr::validate_user_buf(buf_ptr, u64::from(len)) {
        return Errno::Efault.as_ret();
    }
    // src/src_len 可为 0 (不关心对端地址); 非 0 时须为完整合法的用户可写区间.
    if (src_ptr != 0 && !userptr::validate_user_buf(src_ptr, USER_SOCKADDR_MAX))
        || (src_len_ptr != 0 && !userptr::validate_user_buf(src_len_ptr, 4))
    {
        return Errno::Efault.as_ret();
    }
    // 在栈上准备临时缓冲
    let want = (len as usize).min(MAX);
    let mut stack_buf = [0u8; MAX];
    // D9: 改调 sm_recvfrom 取回对端地址; data 仍走内核栈 bounce (保 P0-I-37 异常表保护),
    // 对端 sockaddr 按 accept/getsockname 约定由 sm 层直写用户 src_ptr (可为 0).
    // SAFETY: stack_buf 为内核栈缓冲, src_ptr/src_len_ptr 为上方已校验的用户指针 (可为 0).
    let n = unsafe {
        net_socket::sm_recvfrom(
            slot_id,
            stack_buf.as_mut_ptr(),
            crate::privileged::glue::low_u32_from_usize(want),
            flags,
            src_ptr as *mut u8,
            src_len_ptr as *mut u32,
            blocking,
        )
    };
    if n < 0 {
        return i64::from(n);
    }
    // P0-I-37 修复: 走异常表保护版
    if safe_copy_to_user(
        buf_ptr,
        &stack_buf[..crate::privileged::glue::usize_from_i32(n)],
        crate::privileged::glue::usize_from_i32(n),
    )
    .is_err()
    {
        return Errno::Efault.as_ret();
    }
    i64::from(n)
}

/// recvfrom 到调用方提供的内核缓冲；供 functions 层 socket filter 在交付前检查报文.
///
/// 与 [`recvfrom_syscall`] 相同校验 `src_ptr/src_len_ptr` 用户指针并调用
/// `sm_recvfrom`，但接收数据写入安全切片 `buf`，不做 copy-out（由调用方
/// 过滤后再交付）. 返回读取字节数或负 errno.
pub fn recvfrom_kernel_syscall(
    slot_id: i32,
    buf: &mut [u8],
    flags: i32,
    src_ptr: u64,
    src_len_ptr: u64,
    blocking: bool,
) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    if buf.is_empty() {
        return Errno::Efault.as_ret();
    }
    if (src_ptr != 0 && !userptr::validate_user_buf(src_ptr, USER_SOCKADDR_MAX))
        || (src_len_ptr != 0 && !userptr::validate_user_buf(src_len_ptr, 4))
    {
        return Errno::Efault.as_ret();
    }
    let Ok(want) = u32::try_from(buf.len()) else {
        return Errno::E2BIG.as_ret();
    };
    // SAFETY: buf 为调用方持有的有效内核切片，src_ptr/src_len_ptr 为上方已校验的用户指针（可为 0）.
    let n = unsafe {
        net_socket::sm_recvfrom(
            slot_id,
            buf.as_mut_ptr(),
            want,
            flags,
            src_ptr as *mut u8,
            src_len_ptr as *mut u32,
            blocking,
        )
    };
    i64::from(n)
}

/// setsockopt — 设置 socket 选项 (按 valen 全长 copy-in, 覆盖 i32 / timeval / mreq 选项)
#[must_use]
pub fn setsockopt_syscall(slot_id: i32, level: i32, optname: i32, val_ptr: u64, valen: u32) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // P5d (DECISION-096) + P6 (D11): 按 valen 全长 copy-in, 上限 20 字节 —— 覆盖
    // i32 选项 (4B)、SO_RCVTIMEO/SO_SNDTIMEO 的 struct timeval (16B), 以及组播
    // 成员选项的 struct ipv6_mreq (20B); 旧实现硬读 4 字节, 无法承载后两者.
    // 定长内核栈缓冲, 免堆分配.
    let len = (valen as usize).min(20);
    let mut buf = [0u8; 20];
    if len > 0 {
        if val_ptr == 0 || !userptr::validate_user_buf(val_ptr, len as u64) {
            return Errno::Efault.as_ret();
        }
        // copy_from_user 内部走异常表保护 (P0-I-37), 用户 munmap 时返 EFAULT 而非 panic.
        if safe_copy_from_user(&mut buf[..len], val_ptr, len).is_err() {
            return Errno::Efault.as_ret();
        }
    }
    // SAFETY: buf 为内核栈缓冲 (已 copy-in), sm_setsockopt 同步读取.
    let rc = unsafe {
        net_socket::sm_setsockopt(
            slot_id,
            level,
            optname,
            buf.as_ptr(),
            crate::privileged::glue::low_u32_from_usize(len),
        )
    };
    i64::from(rc)
}

/// getsockopt — 获取 socket 选项 (按用户 *optlen 容量回填, 覆盖 i32 与 timeval 选项)
#[must_use]
pub fn getsockopt_syscall(
    slot_id: i32,
    level: i32,
    optname: i32,
    val_ptr: u64,
    optlen_ptr: u64,
) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // P5d (DECISION-096): 长度感知 — 读用户 *optlen (socklen_t) 作缓冲容量, 上限
    // 16 字节 (i32 选项 4B / SO_RCVTIMEO/SNDTIMEO timeval 16B). 旧实现硬写 4 字节,
    // 无法回填 timeval.
    let cap = match raw_read_u32(optlen_ptr) {
        Ok(x) => x,
        Err(e) => return e.as_ret(),
    };
    let in_len = cap.min(16);
    if in_len == 0 {
        return Errno::Einval.as_ret();
    }
    let mut buf = [0u8; 16];
    let mut out_len = in_len;
    // SAFETY: buf / out_len 均为内核栈缓冲, sm_getsockopt 同步读写.
    let rc = unsafe {
        net_socket::sm_getsockopt(
            slot_id,
            level,
            optname,
            buf.as_mut_ptr(),
            core::ptr::from_mut(&mut out_len),
        )
    };
    if rc != 0 {
        return i64::from(rc);
    }
    // copy-out 实际长度 (out_len ≤ 16) 到用户缓冲区; raw_copy_out 内 validate + 异常表保护.
    if let Err(e) = raw_copy_out(val_ptr, out_len, &buf) {
        return e.as_ret();
    }
    // 回写 *optlen = 实际选项长度 (POSIX 语义).
    if let Err(e) = raw_write_u32(optlen_ptr, out_len) {
        return e.as_ret();
    }
    0
}

/// shutdown(fd, how) — 半关闭 socket (D7: 透传 how 到 `sm_shutdown`)
#[must_use]
pub fn shutdown_syscall(slot_id: i32, how: i32) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    let rc = net_socket::sm_shutdown(slot_id, how);
    i64::from(rc)
}

/// sendmsg(fd, msg, flags) — functions 层入口
#[must_use]
pub fn sendmsg_syscall(slot_id: i32, msg_ptr: u64, flags: i32, blocking: bool) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // Linux msghdr 布局共 56 字节, sm 层按该布局读取; 完整判据含已映射校验.
    if !userptr::validate_user_buf(msg_ptr, 56) {
        return Errno::Efault.as_ret();
    }
    // SAFETY: 上方已校验 msg_ptr 的 56 字节区间合法且已映射, sm 层按 msghdr 布局读取.
    let rc = unsafe { net_socket::sm_sendmsg(slot_id, msg_ptr as *const u8, flags, blocking) };
    i64::from(rc)
}

/// recvmsg(fd, msg, flags) — functions 层入口
#[must_use]
pub fn recvmsg_syscall(slot_id: i32, msg_ptr: u64, flags: i32, blocking: bool) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // Linux msghdr 布局共 56 字节, sm 层按该布局读写; 完整判据含已映射校验.
    if !userptr::validate_user_buf(msg_ptr, 56) {
        return Errno::Efault.as_ret();
    }
    // SAFETY: 上方已校验 msg_ptr 的 56 字节区间合法且已映射, sm 层按 msghdr 布局读写.
    let rc = unsafe { net_socket::sm_recvmsg(slot_id, msg_ptr as *mut u8, flags, blocking) };
    i64::from(rc)
}

/// getsockname(fd, addr, addrlen) — 获取本端地址
#[must_use]
pub fn getsockname_syscall(slot_id: i32, addr_ptr: u64, addrlen_ptr: u64) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // addr/addrlen 非 0 时须为完整合法的用户可写区间; sm 层直接回写.
    if (addr_ptr != 0 && !userptr::validate_user_buf(addr_ptr, USER_SOCKADDR_MAX))
        || (addrlen_ptr != 0 && !userptr::validate_user_buf(addrlen_ptr, 4))
    {
        return Errno::Efault.as_ret();
    }
    // SAFETY: 上方已校验非零指针的区间与映射; sm 层按 `*addrlen` 容量截断回写 (可为 0).
    let rc = unsafe {
        net_socket::sm_getsockname(slot_id, addr_ptr as *mut u8, addrlen_ptr as *mut u32)
    };
    i64::from(rc)
}

/// getpeername(fd, addr, addrlen) — 获取对端地址
#[must_use]
pub fn getpeername_syscall(slot_id: i32, addr_ptr: u64, addrlen_ptr: u64) -> i64 {
    if slot_id < 0 {
        return Errno::Ebadf.as_ret();
    }
    // addr/addrlen 非 0 时须为完整合法的用户可写区间; sm 层直接回写.
    if (addr_ptr != 0 && !userptr::validate_user_buf(addr_ptr, USER_SOCKADDR_MAX))
        || (addrlen_ptr != 0 && !userptr::validate_user_buf(addrlen_ptr, 4))
    {
        return Errno::Efault.as_ret();
    }
    // SAFETY: 上方已校验非零指针的区间与映射; sm 层按 `*addrlen` 容量截断回写 (可为 0).
    let rc = unsafe {
        net_socket::sm_getpeername(slot_id, addr_ptr as *mut u8, addrlen_ptr as *mut u32)
    };
    i64::from(rc)
}

/// 把双栈 `IpAddr` 映射为单个 `EgAddrInfo` (ABI 序列化, DNS 双栈 E1).
///
/// IPv4 → `family = EG_AF_INET` + 4 字节零扩展到 16; IPv6 → `family = EG_AF_INET6`
/// + 16 字节原样. 纯函数, 与用户内存搬运解耦以便单测.
#[cfg(not(feature = "kernel_test"))]
fn ip_to_addrinfo(ip: crate::privileged::net::iface_trait::IpAddr) -> edgine_abi::net::EgAddrInfo {
    use crate::privileged::net::iface_trait::IpAddr;
    use edgine_abi::net::{EG_AF_INET, EG_AF_INET6, EgAddrInfo};
    match ip {
        IpAddr::V4(v4) => {
            let mut addr = [0u8; 16];
            addr[..4].copy_from_slice(&v4.octets());
            EgAddrInfo {
                family: EG_AF_INET,
                addr,
            }
        }
        IpAddr::V6(v6) => EgAddrInfo {
            family: EG_AF_INET6,
            addr: v6.octets(),
        },
    }
}

/// getaddrinfo(name, `name_len`, out) — 双栈 DNS 解析 (DNS 双栈 E1)
///
/// 读用户主机名 → [`super::api::dns_resolve`] (IPv6 优先) → 回写单个
/// [`edgine_abi::net::EgAddrInfo`]. 成功返 0; 主机名非 UTF-8 返 `-EINVAL`;
/// 解析失败 (网络未就绪 / 无 server / 无记录) 返 `-ENOENT`; 用户缓冲无效返 `-EFAULT`.
///
/// # 调用契约
/// 仅限**进程上下文**: `dns_resolve` 内部 `poll_network` + 有界自旋,
/// IRQ/持锁路径调用会死锁 (详见 `init::dns::dns_query_net`).
/// `kernel_test` 下 `dns_resolve` 被 cfg 过滤 (无真实网络), 故本入口同步 gate.
#[cfg(not(feature = "kernel_test"))]
#[must_use]
pub fn getaddrinfo_syscall(name_ptr: u64, name_len: u32, out_ptr: u64) -> i64 {
    let name_bytes = match raw_copy_in(name_ptr, name_len) {
        Ok(bytes) => bytes,
        Err(e) => return e.as_ret(),
    };
    let Ok(name) = core::str::from_utf8(&name_bytes) else {
        return Errno::Einval.as_ret();
    };
    let Some(ip) = super::api::dns_resolve(name) else {
        return Errno::Enoent.as_ret();
    };
    let info = ip_to_addrinfo(ip);
    if !userptr::write_struct_to_user(out_ptr, &info) {
        return Errno::Efault.as_ret();
    }
    0
}

#[cfg(all(test, not(feature = "kernel_test")))]
mod getaddrinfo_tests {
    use super::ip_to_addrinfo;
    use crate::privileged::net::iface_trait::{IpAddr, Ipv4Addr, Ipv6Addr};
    use edgine_abi::net::{EG_AF_INET, EG_AF_INET6};

    /// IPv4 映射: family=AF_INET, 4 字节零扩展到 16.
    #[test]
    fn v4_maps_to_af_inet_zero_extended() {
        let info = ip_to_addrinfo(IpAddr::V4(Ipv4Addr([10, 0, 2, 15])));
        assert_eq!(info.family, EG_AF_INET);
        let mut expect = [0u8; 16];
        expect[..4].copy_from_slice(&[10, 0, 2, 15]);
        assert_eq!(info.addr, expect);
    }

    /// IPv6 映射: family=AF_INET6, 16 字节原样.
    #[test]
    fn v6_maps_to_af_inet6_full() {
        let mut v6 = [0u8; 16];
        v6[0] = 0xfd;
        v6[15] = 0x53;
        let info = ip_to_addrinfo(IpAddr::V6(Ipv6Addr(v6)));
        assert_eq!(info.family, EG_AF_INET6);
        assert_eq!(info.addr, v6);
    }
}
