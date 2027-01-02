#![deny(unsafe_code)]
//! Socket 系统调用 — functions 层入口代理
//!
//! ## 职责
//!
//! - 0 unsafe,纯类型安全
//! - 委托 privileged/net/syscall.rs 完成用户空间数据搬运 + smoltcp 协议栈调用
//!
//! ## 与 [`mod@super::socket`] 区别
//!
//! - [`mod@super::socket`] 强类型 API (Domain, `SockType`, `SockAddrIn`, `&[u8]`)
//! - 本模块 syscall 入口 API (i32, u64 用户指针, u32 长度)
//!
//! ## fd 对象模型 (阶段 3 第 4 个迁移子系统)
//!
//! smoltcp socket 与 `AF_UNIX` socket 均由 fd 对象承载并挂在 `OpenFileTable`:
//! 用户 fd 经 per-process fd 表 → `handle_id` → 对象, 对象只持协议栈/策略表
//! 槽位编号. 本模块的每个 socket 系统调用经 `SocketObject::resolve` 快照对象
//! 类型与 `(槽位, 非阻塞)` 并在调用期间以引用计数钉住对象 (槽位不会被并发
//! close 回收), 再按对象类型委托 privileged 入口或 functions UDS 策略.
//! 阻塞语义由 `OpenFile::nonblock` + `MSG_DONTWAIT` 合成.

use alloc::sync::Arc;

use super::socket_file::SocketFile;
use super::unix as uds;
use super::unix_socket_file::UnixSocketFile;
use crate::functions::debug::ebpf::{self, BpfProg, BpfProgType};
use crate::functions::fs::{OPEN_FILE_TABLE, vfs_get_fd_handle};
use crate::functions::syscall::types::{SO_ATTACH_BPF, SO_DETACH_BPF, SO_PASSCRED, SOL_SOCKET};
use crate::privileged::net::socket_types::SOCK_NONBLOCK;
use crate::privileged::net::syscall as fw;
use crate::privileged::syscall::Errno;
use crate::privileged::syscall::api;

/// `MSG_DONTWAIT` (Linux 0x40): 仅本次调用非阻塞, 不改变 socket 自身阻塞属性
const MSG_DONTWAIT: i32 = 0x40;

// ============================================================================
// socket fd 对象解析守卫
// ============================================================================

/// 已解析的 socket fd 对象 — 持有对象引用直至本次系统调用结束
///
/// `resolve` 在 `OpenFileTable` 锁内完成对象下转型与 `inc_ref`, `Drop` 时
/// `dec_ref`: 并发 close 只会降引用计数, 槽位在本调用期间不被回收.
enum SocketObject {
    /// smoltcp (`AF_INET` / `AF_INET6`) socket
    Inet {
        /// 对象在 `OpenFileTable` 的句柄
        handle_id: u32,
        /// 协议栈槽位编号
        slot: i32,
        /// fd 级非阻塞标志快照 (`OpenFile::nonblock`)
        nonblock: bool,
        /// 挂载的 socket filter 快照（空表示未挂载）
        filter: Option<Arc<BpfProg>>,
    },
    /// `AF_UNIX` socket (functions 层策略表槽位)
    Unix {
        /// 对象在 `OpenFileTable` 的句柄
        handle_id: u32,
        /// 策略表槽位下标
        idx: u8,
        /// fd 级非阻塞标志快照 (`OpenFile::nonblock`)
        nonblock: bool,
    },
}

impl SocketObject {
    /// 由用户 fd 解析对象: fd 无效 → `EBADF`, 非 socket 对象 → `ENOTSOCK`
    fn resolve(fd: i32) -> Result<Self, Errno> {
        let fd_idx = usize::try_from(fd).map_err(|_| Errno::Ebadf)?;
        let Some(handle_id) = vfs_get_fd_handle(fd_idx) else {
            return Err(Errno::Ebadf);
        };
        let resolved = OPEN_FILE_TABLE.with_file(handle_id, |of| {
            let file = of.file();
            let nonblock = of.is_nonblock();
            if let Some(socket) = file.as_any().downcast_ref::<SocketFile>() {
                let slot = socket.slot();
                let filter = socket.bpf_filter();
                of.inc_ref();
                return Some(Self::Inet {
                    handle_id,
                    slot,
                    nonblock,
                    filter,
                });
            }
            if let Some(unix) = file.as_any().downcast_ref::<UnixSocketFile>() {
                let idx = unix.idx();
                of.inc_ref();
                return Some(Self::Unix {
                    handle_id,
                    idx,
                    nonblock,
                });
            }
            None
        });
        match resolved {
            None => Err(Errno::Ebadf),
            Some(None) => Err(Errno::Enotsock),
            Some(Some(object)) => Ok(object),
        }
    }

    /// fd 级非阻塞标志快照
    fn nonblock(&self) -> bool {
        match self {
            Self::Inet { nonblock, .. } | Self::Unix { nonblock, .. } => *nonblock,
        }
    }

    /// 本次调用是否允许阻塞: 对象非阻塞位与 `MSG_DONTWAIT` 按与关系合成
    fn blocks(&self, flags: i32) -> bool {
        !self.nonblock() && (flags & MSG_DONTWAIT) == 0
    }

    /// UDS 策略表槽位 (非 UDS 对象返回 `None`)
    fn unix_idx(&self) -> Option<u8> {
        match self {
            Self::Unix { idx, .. } => Some(*idx),
            Self::Inet { .. } => None,
        }
    }

    /// 当前 socket filter 快照（UDS 对象返回 `None`）
    fn bpf_filter(&self) -> Option<Arc<BpfProg>> {
        match self {
            Self::Inet { filter, .. } => filter.clone(),
            Self::Unix { .. } => None,
        }
    }

    /// 挂载 eBPF socket filter（inet 与 UDS socket 均支持）
    fn attach_bpf_filter(&self, prog: Arc<BpfProg>) -> Result<(), Errno> {
        match self {
            Self::Inet { handle_id, .. } => OPEN_FILE_TABLE
                .with_file(*handle_id, |of| {
                    of.file()
                        .as_any()
                        .downcast_ref::<SocketFile>()
                        .ok_or(Errno::Enotsock)?
                        .attach_bpf(prog)
                })
                .unwrap_or(Err(Errno::Enotsock)),
            Self::Unix { idx, .. } => uds::uds_attach_bpf(*idx, prog).map_err(uds_errno),
        }
    }

    /// 卸载 eBPF socket filter（inet 与 UDS socket 均支持，幂等）
    fn detach_bpf_filter(&self) -> Result<(), Errno> {
        match self {
            Self::Inet { handle_id, .. } => OPEN_FILE_TABLE
                .with_file(*handle_id, |of| {
                    of.file()
                        .as_any()
                        .downcast_ref::<SocketFile>()
                        .ok_or(Errno::Enotsock)?
                        .detach_bpf();
                    Ok(())
                })
                .unwrap_or(Err(Errno::Enotsock)),
            Self::Unix { idx, .. } => uds::uds_detach_bpf(*idx).map_err(uds_errno),
        }
    }

    /// smoltcp 协议栈槽位
    // SIMPLIFIED: UDS 对象未实现 inet-only 操作面 (getsockopt/getsockname/
    // getpeername/shutdown); 迁移前 UDS fd 不在 VFS 表, 同路径返 EBADF.
    // 影响: 现以 ENOTSUP 区分"是 socket 但不支持该命令"; 何时需扩展: UDS 补齐
    // 这些命令的语义时按对象类型分派到 UDS 策略.
    fn inet_slot(&self) -> Result<i32, Errno> {
        match self {
            Self::Inet { slot, .. } => Ok(*slot),
            Self::Unix { .. } => Err(Errno::Enotsup),
        }
    }
}

impl Drop for SocketObject {
    fn drop(&mut self) {
        let handle_id = match self {
            Self::Inet { handle_id, .. } | Self::Unix { handle_id, .. } => *handle_id,
        };
        OPEN_FILE_TABLE.dec_ref(handle_id);
    }
}

/// privileged 原生返回值 (`i64`, 负值为 `-errno`) → `Result<usize, Errno>`
fn ret_to_result(r: i64) -> Result<usize, Errno> {
    if r < 0 {
        Err(Errno::from_ret(r))
    } else {
        Ok(crate::functions::intcast::usize_from_i64(r))
    }
}

/// UDS 策略错误 → errno (`UnixSocketError` 为映射单一来源)
fn uds_errno(e: uds::UdsError) -> Errno {
    super::unix::UnixSocketError::from(e).to_errno()
}

// ============================================================================
// 12 个 Socket Syscall 安全代理
// ============================================================================

/// socket(domain, type, protocol) — 返回新 FD
///
/// 分流: `AF_UNIX(1)` → UDS 子系统; `AF_INET(2)` → smoltcp 协议栈; 其他 → EAFNOSUPPORT
///
/// # Errors
///
/// 当 `AF_UNIX` 的 `sock_type` 非 Stream/Dgram 时返回 `Err(Errno::Einval)`; 不支持的协议族返回
/// `Err(Errno::Eafnosupport)`; 底层创建失败时返回对应的 `Errno`; 对象或 fd 表耗尽返回 `Err(Errno::Emfile)`。
pub fn socket_syscall(domain: i32, sock_type: i32, protocol: i32) -> Result<usize, Errno> {
    let nonblock = (sock_type & SOCK_NONBLOCK) != 0;
    // AF_UNIX 分流
    if domain == 1 {
        let st = uds::UnixSockType::from_i32(sock_type & !SOCK_NONBLOCK).ok_or(Errno::Einval)?;
        return UnixSocketFile::create(st, nonblock, false);
    }
    // AF_INET (smoltcp): privileged 返回槽位编号, fd 由本层分配
    let r = fw::socket_syscall(domain, sock_type, protocol);
    if r < 0 {
        return Err(Errno::from_ret(r));
    }
    let slot = i32::try_from(r).map_err(|_| Errno::Einval)?;
    SocketFile::create(slot, nonblock, false)
}

/// bind(fd, addr, addrlen)
///
/// 分流: 读取 `sun_family` 决定走 UDS 或 smoltcp
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; 用户地址不可读时返回 `Err(Errno::Efault)`; 不支持的协议族返回
/// `Err(Errno::Eafnosupport)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`; 底层 bind 失败时返回对应的 `Errno`。
pub fn bind_syscall(fd: i32, addr_ptr: u64, addrlen: u32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    // Peek sun_family
    let family = fw::raw_read_sun_family(addr_ptr)?;
    match family {
        1 => {
            // AF_UNIX
            let addr = fw::raw_read_sockaddr_un(addr_ptr, addrlen)?;
            let obj = SocketObject::resolve(fd)?;
            let idx = obj.unix_idx().ok_or(Errno::Einval)?;
            uds::uds_bind(idx, addr.path_slice())
                .map(|()| 0)
                .map_err(uds_errno)
        }
        2 | 10 => {
            // AF_INET / AF_INET6 (双栈, DECISION-032)
            let obj = SocketObject::resolve(fd)?;
            ret_to_result(fw::bind_syscall(obj.inet_slot()?, addr_ptr, addrlen))
        }
        _ => Err(Errno::Eafnosupport),
    }
}

/// listen(fd, backlog)
///
/// 分流: UDS FD 走 `uds::listen`, smoltcp FD 走 `fw::listen`
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; 当 `backlog` 为负数时返回 `Err(Errno::Einval)`;
/// fd 非 socket 时返回 `Err(Errno::Enotsock)`; 底层 listen 失败时返回对应的 `Errno`。
pub fn listen_syscall(fd: i32, backlog: i32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if backlog < 0 {
        return Err(Errno::Einval);
    }
    let obj = SocketObject::resolve(fd)?;
    if let Some(idx) = obj.unix_idx() {
        return uds::uds_listen(idx).map(|()| 0).map_err(uds_errno);
    }
    ret_to_result(fw::listen_syscall(obj.inet_slot()?, backlog))
}

/// `SOCK_CLOEXEC`（Linux `O_CLOEXEC`，accept4 的 flags 位）
const SOCK_CLOEXEC: i32 = 0o2_000_000;

/// accept(fd, addr, addrlen)
///
/// 分流: UDS FD 走 `uds::accept`, smoltcp FD 走 `fw::accept`
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 accept 失败 (如无待处理连接) 时返回对应的 `Errno`。
pub fn accept_syscall(fd: i32, addr_ptr: u64, addrlen_ptr: u64) -> Result<usize, Errno> {
    accept_impl(fd, addr_ptr, addrlen_ptr, false, false)
}

/// accept4(fd, addr, addrlen, flags) — 带 `SOCK_NONBLOCK` / `SOCK_CLOEXEC` 的 accept.
///
/// SIMPLIFIED: 仅接受 `SOCK_NONBLOCK` 与 `SOCK_CLOEXEC`; 其他位明确返回 `EINVAL`;
/// 需要接入更多 socket flag 时扩展本入口. 等待是否阻塞仍由监听 socket 自身属性决定.
///
/// # Errors
/// - `flags` 含未知位 → `EINVAL`
/// - 其余错误与 [`accept_syscall`] 相同.
pub fn accept4_syscall(
    fd: i32,
    addr_ptr: u64,
    addrlen_ptr: u64,
    flags: i32,
) -> Result<usize, Errno> {
    let allowed = SOCK_NONBLOCK | SOCK_CLOEXEC;
    if flags & !allowed != 0 {
        return Err(Errno::Einval);
    }
    accept_impl(
        fd,
        addr_ptr,
        addrlen_ptr,
        flags & SOCK_NONBLOCK != 0,
        flags & SOCK_CLOEXEC != 0,
    )
}

fn accept_impl(
    fd: i32,
    addr_ptr: u64,
    addrlen_ptr: u64,
    nonblock: bool,
    cloexec: bool,
) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let obj = SocketObject::resolve(fd)?;
    if let Some(idx) = obj.unix_idx() {
        // 新连接 fd 默认不继承监听端 O_NONBLOCK / CLOEXEC; accept4 可显式设置.
        return UnixSocketFile::create_accepted(idx, nonblock, cloexec);
    }
    let r = fw::accept_syscall(obj.inet_slot()?, addr_ptr, addrlen_ptr, !obj.nonblock());
    if r < 0 {
        return Err(Errno::from_ret(r));
    }
    let slot = i32::try_from(r).map_err(|_| Errno::Einval)?;
    // 新连接 fd 默认不继承监听端 O_NONBLOCK / CLOEXEC; accept4 可显式设置.
    SocketFile::create(slot, nonblock, cloexec)
}

/// connect(fd, addr, addrlen)
///
/// 分流: 读取 `sun_family` 决定走 UDS 或 smoltcp
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; 用户地址不可读时返回 `Err(Errno::Efault)`; 不支持的协议族返回
/// `Err(Errno::Eafnosupport)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`; 底层 connect 失败时返回对应的 `Errno`。
pub fn connect_syscall(fd: i32, addr_ptr: u64, addrlen: u32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let family = fw::raw_read_sun_family(addr_ptr)?;
    match family {
        1 => {
            let addr = fw::raw_read_sockaddr_un(addr_ptr, addrlen)?;
            let obj = SocketObject::resolve(fd)?;
            let idx = obj.unix_idx().ok_or(Errno::Einval)?;
            uds::uds_connect(idx, addr.path_slice())
                .map(|()| 0)
                .map_err(uds_errno)
        }
        2 | 10 => {
            // AF_INET / AF_INET6 (双栈, DECISION-032)
            let obj = SocketObject::resolve(fd)?;
            ret_to_result(fw::connect_syscall(
                obj.inet_slot()?,
                addr_ptr,
                addrlen,
                !obj.nonblock(),
            ))
        }
        _ => Err(Errno::Eafnosupport),
    }
}

/// `sendto` 系统调用 — 签名 `(fd, buf, len, flags, dest_addr, addrlen)`
///
/// 分流: UDS FD + `AF_UNIX` dest → `uds::sendto`; 其他 → `fw::sendto`
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; UDS 目标地址为空时按已连接套接字发送;
/// 用户缓冲区不可读时返回 `Err(Errno::Efault)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 sendto 失败时返回对应的 `Errno`。
pub fn sendto_syscall(
    fd: i32,
    buf_ptr: u64,
    len: u32,
    flags: i32,
    dest_ptr: u64,
    dest_len: u32,
) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let obj = SocketObject::resolve(fd)?;
    if let Some(idx) = obj.unix_idx() {
        // copy-in 用户数据
        let data = fw::raw_copy_in(buf_ptr, len)?;
        if dest_ptr == 0 {
            // `send(fd, ...)` 走 SYS_SENDTO 且目标地址为 NULL；已连接 UDS 按
            // send-on-connected 语义发送，而非要求对端路径.
            return uds::uds_send_connected(idx, &data).map_err(uds_errno);
        }
        // 解析 sockaddr_un
        let addr = fw::raw_read_sockaddr_un(dest_ptr, dest_len)?;
        return uds::uds_sendto(&data, addr.path_slice()).map_err(uds_errno);
    }
    ret_to_result(fw::sendto_syscall(
        obj.inet_slot()?,
        buf_ptr,
        len,
        flags,
        dest_ptr,
        dest_len,
        obj.blocks(flags),
    ))
}

/// `recvfrom` 系统调用 — 签名 `(fd, buf, len, flags, src_addr, addrlen)`
///
/// 分流: UDS FD → copy-out 到用户缓冲, 忽略 `src_addr` 填写 (v1 简化)
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; 用户缓冲区无效时返回 `Err(Errno::Efault)`;
/// fd 非 socket 时返回 `Err(Errno::Enotsock)`; 底层 recvfrom 失败时返回对应的 `Errno`。
pub fn recvfrom_syscall(
    fd: i32,
    buf_ptr: u64,
    len: u32,
    flags: i32,
    src_ptr: u64,
    src_len_ptr: u64,
) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if buf_ptr == 0 || len == 0 {
        return Err(Errno::Efault);
    }
    let obj = SocketObject::resolve(fd)?;
    if let Some(idx) = obj.unix_idx() {
        if !api::validate_user_buf(buf_ptr, u64::from(len)) {
            return Err(Errno::Efault);
        }
        // 栈上缓冲接收, 再 copy-out (走 TCB raw_copy_out, 0 unsafe)
        let mut stack_buf = alloc::vec![0u8; len as usize];
        let sock_type = uds::uds_sock_type(idx).map_err(uds_errno)?;
        let n = match sock_type {
            uds::UnixSockType::Stream => uds::uds_recv(idx, &mut stack_buf),
            uds::UnixSockType::Dgram => uds::uds_recvfrom(idx, &mut stack_buf),
        }
        .map_err(uds_errno)?;
        if n > 0 {
            fw::raw_copy_out(
                buf_ptr,
                crate::functions::intcast::low_u32_from_usize(n),
                &stack_buf[..n],
            )?;
        }
        // v1 简化: 不填 src_addr / addrlen (POSIX 允许)
        let _ = (src_ptr, src_len_ptr);
        return Ok(n);
    }
    if let Some(filter) = obj.bpf_filter() {
        return recvfrom_filtered(&obj, &filter, buf_ptr, len, flags, src_ptr, src_len_ptr);
    }
    ret_to_result(fw::recvfrom_syscall(
        obj.inet_slot()?,
        buf_ptr,
        len,
        flags,
        src_ptr,
        src_len_ptr,
        obj.blocks(flags),
    ))
}

/// 带 socket filter 的 inet recvfrom：先收进有界内核缓冲，过滤后再交付用户.
///
/// 过滤器返回 0 时丢弃该报文并继续接收下一报文（阻塞调用等待下一包，非阻塞
/// 无后续数据时由底层返回 EAGAIN）；返回长度超过报文长度时按报文长度截断.
fn recvfrom_filtered(
    obj: &SocketObject,
    filter: &Arc<BpfProg>,
    buf_ptr: u64,
    len: u32,
    flags: i32,
    src_ptr: u64,
    src_len_ptr: u64,
) -> Result<usize, Errno> {
    if !api::validate_user_buf(buf_ptr, u64::from(len)) {
        return Err(Errno::Efault);
    }
    let want = usize::try_from(len.min(4096)).unwrap_or(4096);
    let mut packet = alloc::vec![0u8; want];
    loop {
        let rc = fw::recvfrom_kernel_syscall(
            obj.inet_slot()?,
            &mut packet,
            flags,
            src_ptr,
            src_len_ptr,
            obj.blocks(flags),
        );
        if rc < 0 {
            return Err(Errno::from_ret(rc));
        }
        let n = usize::try_from(rc).map_err(|_| Errno::Eio)?;
        if n == 0 {
            return Ok(0);
        }
        if let Some(accepted) = ebpf::apply_socket_filter(filter, &packet[..n])? {
            let accepted = accepted.min(n);
            if accepted > 0 {
                fw::raw_copy_out(
                    buf_ptr,
                    crate::functions::intcast::low_u32_from_usize(accepted),
                    &packet[..accepted],
                )?;
            }
            return Ok(accepted);
        }
    }
}

/// 带 socket filter 的 inet recvmsg：把分散 iov 视为一个连续接收缓冲，先收进有界
/// 内核缓冲过滤，再按 verdict 截断并依 iov 顺序 copy-out.
///
/// 过滤输入为本次从协议栈读出的连续报文前缀（容量上限 `min(iov 总容量, 4096)`）；
/// 零长度 iov 跳过且不占容量；过滤器返回 0 丢弃该报文并继续接收下一报文；
/// 返回正数按 `min(verdict, 报文长度)` 截断后跨段落位。与既有未过滤 recvmsg
/// 保持一致，不回写 `msg_name`/`msg_flags`，过滤截断按已过滤报文长度返回.
fn recvmsg_filtered(
    obj: &SocketObject,
    filter: &Arc<BpfProg>,
    iov_ptr: u64,
    total_cap: u64,
    flags: i32,
) -> Result<usize, Errno> {
    let want = crate::functions::intcast::usize_from_u64(total_cap).min(4096);
    if want == 0 {
        return Ok(0);
    }
    let mut packet = alloc::vec![0u8; want];
    loop {
        let rc = fw::recvfrom_kernel_syscall(
            obj.inet_slot()?,
            &mut packet,
            flags,
            0,
            0,
            obj.blocks(flags),
        );
        if rc < 0 {
            return Err(Errno::from_ret(rc));
        }
        let n = usize::try_from(rc).map_err(|_| Errno::Eio)?;
        if n == 0 {
            return Ok(0);
        }
        if let Some(accepted) = ebpf::apply_socket_filter(filter, &packet[..n])? {
            let accepted = accepted.min(n);
            if accepted > 0 {
                copy_out_to_entry_iov(iov_ptr, &packet[..accepted])?;
            }
            return Ok(accepted);
        }
    }
}

/// `SO_ATTACH_BPF` / `SO_DETACH_BPF`: 校验 BPF 能力与 prog fd 后挂载/卸载 socket filter.
///
/// inet 与 UDS socket 均支持；`SO_ATTACH_BPF` 需要 `SYSTEM_CAP_BPF`，optval 必须为
/// 4 字节 prog fd，且程序类型必须为 `SocketFilter`；UDS 过滤器按策略槽位持有，
/// 由 UDS 接收路径在锁外执行.
fn setsockopt_bpf_filter(fd: i32, optname: i32, val_ptr: u64, valen: u32) -> Result<usize, Errno> {
    let obj = SocketObject::resolve(fd)?;
    if !ebpf::current_has_bpf_capability() {
        return Err(Errno::Eperm);
    }
    if optname == SO_DETACH_BPF {
        obj.detach_bpf_filter()?;
        return Ok(0);
    }
    if valen != 4 {
        return Err(Errno::Einval);
    }
    let raw = fw::raw_copy_in(val_ptr, 4)?;
    let prog_fd = i32::from_ne_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if prog_fd < 0 {
        return Err(Errno::Ebadf);
    }
    let Ok(prog_fd_u32) = u32::try_from(prog_fd) else {
        return Err(Errno::Ebadf);
    };
    let Some(prog) = ebpf::lookup_bpf_prog(prog_fd_u32) else {
        return Err(Errno::Ebadf);
    };
    if prog.prog_type != BpfProgType::SocketFilter {
        return Err(Errno::Einval);
    }
    obj.attach_bpf_filter(prog)?;
    Ok(0)
}

/// setsockopt(fd, level, optname, val, valen)
///
/// `SOL_SOCKET/SO_PASSCRED` 是 UDS 专属选项, 由本层按 fd 分流到
/// [`uds::uds_setsockopt`] (privileged 侧不再持有 UDS 策略钩子);
/// 其余选项解析 socket 对象后按槽位委托 privileged.
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; `SO_PASSCRED` 的取值不可读时返回
/// `Err(Errno::Efault)`、长度不足 4 字节返回 `Err(Errno::Einval)`、fd 非 UDS 时返回
/// `Err(Errno::Ebadf)`; 其他选项在 fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 setsockopt 失败时返回对应的 `Errno`。
pub fn setsockopt_syscall(
    fd: i32,
    level: i32,
    optname: i32,
    val_ptr: u64,
    valen: u32,
) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    // BPF-6: Linux SocketFilter eBPF 挂载 ABI = setsockopt(SO_ATTACH_BPF) /
    // SO_DETACH_BPF; BPF_PROG_ATTACH 面向 cgroup/LSM 等未实现挂载点，保持 EOPNOTSUPP.
    if level == SOL_SOCKET && (optname == SO_ATTACH_BPF || optname == SO_DETACH_BPF) {
        return setsockopt_bpf_filter(fd, optname, val_ptr, valen);
    }
    // v2 SO_PASSCRED 分流: 保持旧语义次序 — 先 copy-in (EFAULT), 再长度校验
    // (EINVAL), 最后按对象类型分流 (非 UDS socket → EBADF)
    if level == SOL_SOCKET && optname == SO_PASSCRED {
        let len = (valen as usize).min(20);
        let buf = fw::raw_copy_in(val_ptr, crate::functions::intcast::low_u32_from_usize(len))?;
        if len < 4 {
            return Err(Errno::Einval);
        }
        let enable = i32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) != 0;
        let obj = SocketObject::resolve(fd)?;
        let idx = obj.unix_idx().ok_or(Errno::Ebadf)?;
        let rc = uds::uds_setsockopt(idx, enable);
        return ret_to_result(i64::from(rc));
    }
    let obj = SocketObject::resolve(fd)?;
    ret_to_result(fw::setsockopt_syscall(
        obj.inet_slot()?,
        level,
        optname,
        val_ptr,
        valen,
    ))
}

/// getsockopt(fd, level, optname, val, valen)
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 getsockopt 失败时返回对应的 `Errno`。
pub fn getsockopt_syscall(
    fd: i32,
    level: i32,
    optname: i32,
    val_ptr: u64,
    valen_ptr: u64,
) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let obj = SocketObject::resolve(fd)?;
    ret_to_result(fw::getsockopt_syscall(
        obj.inet_slot()?,
        level,
        optname,
        val_ptr,
        valen_ptr,
    ))
}

/// getsockname(fd, addr, addrlen) — 获取本端地址
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 getsockname 失败时返回对应的 `Errno`。
pub fn getsockname_syscall(fd: i32, addr_ptr: u64, addrlen_ptr: u64) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let obj = SocketObject::resolve(fd)?;
    ret_to_result(fw::getsockname_syscall(
        obj.inet_slot()?,
        addr_ptr,
        addrlen_ptr,
    ))
}

/// getpeername(fd, addr, addrlen) — 获取对端地址
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 getpeername 失败时返回对应的 `Errno`。
pub fn getpeername_syscall(fd: i32, addr_ptr: u64, addrlen_ptr: u64) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let obj = SocketObject::resolve(fd)?;
    ret_to_result(fw::getpeername_syscall(
        obj.inet_slot()?,
        addr_ptr,
        addrlen_ptr,
    ))
}

/// getaddrinfo(name, `name_len`, out) — 双栈 DNS 解析安全代理 (DNS 双栈 E1)
///
/// 0 unsafe: 仅把用户指针透传给 privileged 后端, 由其完成 copy-in/out 与
/// `dns_resolve`. DNS 解析非 socket 操作, 不涉 fd 对象解析.
///
/// # Errors
/// 主机名非 UTF-8 → `Errno::Einval`; 解析失败 → `Errno::Enoent`;
/// 用户缓冲无效 → `Errno::Efault`.
#[cfg(not(feature = "kernel_test"))]
pub fn getaddrinfo_syscall(name_ptr: u64, name_len: u32, out_ptr: u64) -> Result<usize, Errno> {
    ret_to_result(fw::getaddrinfo_syscall(name_ptr, name_len, out_ptr))
}

// ============================================================================
// DHCPv6 运行时策略配置面 (#298)
// ============================================================================

#[cfg(not(feature = "kernel_test"))]
use super::dhcpv6::policy::{Dhcpv6PolicyConfig, validate_config};

/// ABI 结构 → 内核策略配置 (丢弃 `enabled`, 由调用方单独解码).
///
/// 纯函数, 14 个策略字段一一映射, 与用户内存搬运解耦以便单测.
#[cfg(not(feature = "kernel_test"))]
fn policy_from_abi(p: &edgine_abi::dhcpv6::EgDhcpv6Policy) -> Dhcpv6PolicyConfig {
    Dhcpv6PolicyConfig {
        sol_timeout_ms: p.sol_timeout_ms,
        sol_max_rt_ms: p.sol_max_rt_ms,
        req_timeout_ms: p.req_timeout_ms,
        req_max_rt_ms: p.req_max_rt_ms,
        ren_timeout_ms: p.ren_timeout_ms,
        ren_max_rt_ms: p.ren_max_rt_ms,
        reb_timeout_ms: p.reb_timeout_ms,
        reb_max_rt_ms: p.reb_max_rt_ms,
        inf_timeout_ms: p.inf_timeout_ms,
        inf_max_rt_ms: p.inf_max_rt_ms,
        rel_timeout_ms: p.rel_timeout_ms,
        max_retries: p.max_retries,
        renew_t1_ratio: p.renew_t1_ratio,
        renew_t2_ratio: p.renew_t2_ratio,
    }
}

/// 内核策略配置 + 启用开关 → ABI 结构 (`enabled` 编码为 0/1).
#[cfg(not(feature = "kernel_test"))]
fn policy_to_abi(cfg: Dhcpv6PolicyConfig, enabled: bool) -> edgine_abi::dhcpv6::EgDhcpv6Policy {
    edgine_abi::dhcpv6::EgDhcpv6Policy {
        sol_timeout_ms: cfg.sol_timeout_ms,
        sol_max_rt_ms: cfg.sol_max_rt_ms,
        req_timeout_ms: cfg.req_timeout_ms,
        req_max_rt_ms: cfg.req_max_rt_ms,
        ren_timeout_ms: cfg.ren_timeout_ms,
        ren_max_rt_ms: cfg.ren_max_rt_ms,
        reb_timeout_ms: cfg.reb_timeout_ms,
        reb_max_rt_ms: cfg.reb_max_rt_ms,
        inf_timeout_ms: cfg.inf_timeout_ms,
        inf_max_rt_ms: cfg.inf_max_rt_ms,
        rel_timeout_ms: cfg.rel_timeout_ms,
        max_retries: cfg.max_retries,
        renew_t1_ratio: cfg.renew_t1_ratio,
        renew_t2_ratio: cfg.renew_t2_ratio,
        enabled: u32::from(enabled),
    }
}

/// `dhcpv6_set_policy(policy_ptr)` — 设置 `DHCPv6` 运行时策略 + 启用开关 (#298)
///
/// 读用户 [`edgine_abi::dhcpv6::EgDhcpv6Policy`] → 解码 `enabled` (仅 0/1) →
/// [`validate_config`] 逐字段校验 → 写入 [`super::dhcpv6::driver::set_policy`].
/// 用户内存搬运经 privileged 安全代理 (I4); 驱动调用留在 functions 层
/// (privileged 生产代码禁反向依赖 functions: P-71 拆 crate 后 `crate::functions` 在 privileged crate 内不可解析, 编译期即保证).
///
/// # Errors
/// 用户缓冲无效 → `Errno::Efault`; `enabled` 非 0/1 或策略字段非法 → `Errno::Einval`.
#[cfg(not(feature = "kernel_test"))]
pub fn dhcpv6_set_policy_syscall(policy_ptr: u64) -> Result<usize, Errno> {
    let mut abi = edgine_abi::dhcpv6::EgDhcpv6Policy::default();
    if !api::read_struct_from_user(policy_ptr, &mut abi) {
        return Err(Errno::Efault);
    }
    let enabled = match abi.enabled {
        0 => false,
        1 => true,
        _ => return Err(Errno::Einval),
    };
    let cfg = policy_from_abi(&abi);
    validate_config(cfg).map_err(|_| Errno::Einval)?;
    super::dhcpv6::driver::set_policy(cfg, enabled);
    Ok(0)
}

/// `dhcpv6_get_policy(policy_ptr)` — 读取当前 `DHCPv6` 运行时策略 + 启用开关 (#298)
///
/// 从 [`super::dhcpv6::driver::get_policy`] 取配置 (客户端未构造时返待生效配置
/// 或默认值) → 编码为 ABI 结构 → 回写用户缓冲.
///
/// # Errors
/// 用户缓冲无效 → `Errno::Efault`.
#[cfg(not(feature = "kernel_test"))]
pub fn dhcpv6_get_policy_syscall(policy_ptr: u64) -> Result<usize, Errno> {
    let (cfg, enabled) = super::dhcpv6::driver::get_policy();
    let abi = policy_to_abi(cfg, enabled);
    if !api::write_struct_to_user(policy_ptr, &abi) {
        return Err(Errno::Efault);
    }
    Ok(0)
}

#[cfg(all(test, not(feature = "kernel_test")))]
mod dhcpv6_policy_tests {
    use super::{policy_from_abi, policy_to_abi};
    use crate::functions::net::dhcpv6::policy::Dhcpv6PolicyConfig;

    /// 默认配置往返: cfg → ABI → cfg 逐字段不变, `enabled` 独立编码.
    #[test]
    fn round_trip_default_enabled_true() {
        let cfg = Dhcpv6PolicyConfig::default();
        let abi = policy_to_abi(cfg, true);
        assert_eq!(abi.enabled, 1);
        let back = policy_from_abi(&abi);
        assert_eq!(back.sol_timeout_ms, cfg.sol_timeout_ms);
        assert_eq!(back.sol_max_rt_ms, cfg.sol_max_rt_ms);
        assert_eq!(back.req_max_rt_ms, cfg.req_max_rt_ms);
        assert_eq!(back.ren_timeout_ms, cfg.ren_timeout_ms);
        assert_eq!(back.reb_max_rt_ms, cfg.reb_max_rt_ms);
        assert_eq!(back.inf_max_rt_ms, cfg.inf_max_rt_ms);
        assert_eq!(back.rel_timeout_ms, cfg.rel_timeout_ms);
        assert_eq!(back.max_retries, cfg.max_retries);
        assert_eq!(back.renew_t1_ratio, cfg.renew_t1_ratio);
        assert_eq!(back.renew_t2_ratio, cfg.renew_t2_ratio);
    }

    /// 关闭开关编码为 0; 非默认字段往返保真.
    #[test]
    fn round_trip_custom_disabled() {
        let mut cfg = Dhcpv6PolicyConfig::default();
        cfg.sol_timeout_ms = 2_000;
        cfg.max_retries = 16;
        cfg.renew_t1_ratio = 4_000;
        let abi = policy_to_abi(cfg, false);
        assert_eq!(abi.enabled, 0);
        let back = policy_from_abi(&abi);
        assert_eq!(back.sol_timeout_ms, 2_000);
        assert_eq!(back.max_retries, 16);
        assert_eq!(back.renew_t1_ratio, 4_000);
    }
}

/// shutdown(fd, how)
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 shutdown 失败时返回对应的 `Errno`。
pub fn shutdown_syscall(fd: i32, how: i32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    let obj = SocketObject::resolve(fd)?;
    ret_to_result(fw::shutdown_syscall(obj.inet_slot()?, how))
}

/// 逐条校验 iovec 的 `base`/`len` 都落在用户地址空间内 (㉛).
///
/// `sendmsg`/`recvmsg` 的 `msg_iov` 由用户提供, 其 `iov_base` / `iov_len` 是任意
/// 64 位值. 若不在本层校验, privileged 侧 `sm_sendmsg`/`sm_recvmsg` 会直接
/// `copy_nonoverlapping` 读写该地址 —— `iov_base` 指向内核地址即可读写内核内存
/// (违反 I4). 本函数与其它用户指针判据同源, 统一走 `validate_user_buf` 的区间判据.
///
/// `iovlen` 的上界由调用方先行限制 (≤ `UIO_MAXIOV`), 本函数按 16 字节 iovec 布局读取.
///
/// # Errors
/// iov 数组本身不可读, 或任一段落在用户地址空间之外时返回 `Err(Errno::Efault)`。
fn validate_iov_list(iov_ptr: u64, iovlen: u64) -> Result<(), Errno> {
    for j in 0..iovlen {
        let base = api::read_u64_from_user(iov_ptr + j * 16).ok_or(Errno::Efault)?;
        let seg_len = api::read_u64_from_user(iov_ptr + j * 16 + 8).ok_or(Errno::Efault)?;
        if seg_len == 0 {
            continue;
        }
        if base == 0 || !api::validate_user_buf(base, seg_len) {
            return Err(Errno::Efault);
        }
    }
    Ok(())
}

/// `cmsghdr` 固定头长度（64 位：`size_t` + 两个 `int`）.
const CMSG_HDR_LEN: usize = 16;
/// `SOL_SOCKET` 协议层级.
const SOL_SOCKET_LEVEL: i32 = 1;
/// `SCM_RIGHTS` 控制消息类型.
const SCM_RIGHTS_TYPE: i32 = 1;
/// `MSG_CTRUNC`: 控制消息被截断.
const MSG_CTRUNC_FLAG: u32 = 0x8;
/// `MSG_CMSG_CLOEXEC`: 接收到的 fd 设置 CLOEXEC（Linux `0x4000_0000`）.
const MSG_CMSG_CLOEXEC_FLAG: i32 = 0x4000_0000;
/// 接收控制消息本地拼装缓冲上限（28 字节凭据 + 16 + 32*4 字节 `SCM_RIGHTS`）.
const RECV_CMSG_BUF_LEN: usize = 176;

/// 取 `u64` 低 32 位并按补码解释为 `i32`（`cmsg_level`/`cmsg_type` 读取）.
fn low_i32_from_u64(v: u64) -> i32 {
    i32::from_ne_bytes(crate::functions::intcast::low_u32_from_u64(v).to_ne_bytes())
}

/// 解析用户 `msg_control` 中的 `SCM_RIGHTS` cmsg 序列，返回原始 fd 列表.
///
/// 只做格式校验（线性遍历、长度对齐、单条消息 fd 数上限），不取得 `OpenFile`
/// 引用；非法序列返回 `EINVAL`，用户缓冲不可读返回 `EFAULT`.
fn parse_scm_rights_fds(
    control_ptr: u64,
    control_len: usize,
) -> Result<([i32; uds::SCM_MAX_FDS], usize), Errno> {
    let mut fds = [0i32; uds::SCM_MAX_FDS];
    let mut count = 0usize;
    if control_ptr == 0 || control_len < CMSG_HDR_LEN {
        return Ok((fds, count));
    }
    let mut coff = 0usize;
    while coff + CMSG_HDR_LEN <= control_len {
        let cmsg_len = crate::functions::intcast::usize_from_u64(
            api::read_u64_from_user(control_ptr + coff as u64).ok_or(Errno::Efault)?,
        );
        let level = low_i32_from_u64(
            api::read_u64_from_user(control_ptr + coff as u64 + 8).ok_or(Errno::Efault)?,
        );
        let typ = low_i32_from_u64(
            api::read_u64_from_user(control_ptr + coff as u64 + 12).ok_or(Errno::Efault)?,
        );
        if cmsg_len < CMSG_HDR_LEN || cmsg_len > control_len - coff {
            return Err(Errno::Einval);
        }
        if level == SOL_SOCKET_LEVEL && typ == SCM_RIGHTS_TYPE {
            let payload = cmsg_len - CMSG_HDR_LEN;
            if !payload.is_multiple_of(4) {
                return Err(Errno::Einval);
            }
            let n = payload / 4;
            if n > uds::SCM_MAX_FDS || count + n > uds::SCM_MAX_FDS {
                return Err(Errno::Einval);
            }
            for i in 0..n {
                let off = coff + CMSG_HDR_LEN + i * 4;
                let raw = fw::raw_copy_in(control_ptr + off as u64, 4)?;
                let bytes: [u8; 4] = raw.as_slice().try_into().map_err(|_| Errno::Efault)?;
                fds[count] = i32::from_ne_bytes(bytes);
                count += 1;
            }
        }
        coff = coff
            .checked_add(cmsg_len)
            .and_then(|v| v.checked_add(3))
            .map(|v| v & !3)
            .ok_or(Errno::Einval)?;
    }
    Ok((fds, count))
}

/// 把原始 fd 列表解析成当前进程 `OpenFile` handle 引用集合.
///
/// 任一 fd 非法时归还此前已取得的全部引用并返回 `EBADF`；全部成功时所有权
/// 随返回值交给调用方.
fn resolve_scm_rights(fds: &[i32]) -> Result<uds::ScmRights, Errno> {
    let mut handles = [0u32; uds::SCM_MAX_FDS];
    let mut count = 0usize;
    for &fd in fds {
        if fd < 0 {
            for &handle in &handles[..count] {
                OPEN_FILE_TABLE.close(handle);
            }
            return Err(Errno::Ebadf);
        }
        let Some(handle) = crate::functions::fs::vfs_get_fd_handle_ref(
            crate::functions::intcast::usize_from_i32(fd),
        ) else {
            for &handle in &handles[..count] {
                OPEN_FILE_TABLE.close(handle);
            }
            return Err(Errno::Ebadf);
        };
        handles[count] = handle;
        count += 1;
    }
    uds::ScmRights::from_handles(&handles[..count]).ok_or(Errno::Einval)
}

/// 解析单条 `sendmsg` 控制消息并取得 `SCM_RIGHTS` 引用（失败路径不泄漏引用）.
fn take_sendmsg_scm_rights(control_ptr: u64, control_len: usize) -> Result<uds::ScmRights, Errno> {
    let (fds, count) = parse_scm_rights_fds(control_ptr, control_len)?;
    resolve_scm_rights(&fds[..count])
}

/// 发送一条带可选 `SCM_RIGHTS` 的 UDS `sendmsg` 消息.
///
/// 成功返回时 `rights` 所有权转交对端队列；失败时所有权仍归调用方.
fn sendmsg_uds_entry_with_rights(
    idx: u8,
    entry: u64,
    rights: uds::ScmRights,
) -> Result<usize, Errno> {
    let data = gather_entry_iov(entry)?;
    let st = uds::uds_sock_type(idx).map_err(uds_errno)?;
    let name_ptr = api::read_u64_from_user(entry + MSGHDR_NAME_OFF).ok_or(Errno::Efault)?;
    if name_ptr != 0 {
        if data.len() > uds::UNIX_DGRAM_MAX {
            return Err(Errno::Emsgsize);
        }
        let namelen = api::read_u64_from_user(entry + MSGHDR_NAMELEN_OFF).ok_or(Errno::Efault)?;
        let addr = fw::raw_read_sockaddr_un(
            name_ptr,
            crate::functions::intcast::low_u32_from_u64(namelen),
        )?;
        uds::uds_sendto_with_rights(&data, addr.path_slice(), rights).map_err(uds_errno)
    } else {
        if st == uds::UnixSockType::Dgram && data.len() > uds::UNIX_DGRAM_MAX {
            return Err(Errno::Emsgsize);
        }
        uds::uds_send_connected_with_rights(idx, &data, rights).map_err(uds_errno)
    }
}

/// 关闭一组刚安装进当前进程 fd 表的临时 fd（控制消息写回失败时回滚）.
fn close_installed_fds(installed: &[i32]) {
    for &fd in installed {
        let _ = crate::functions::fs::api::vfs_close_safe(fd.cast_unsigned());
    }
}

/// 将接收到的 `SCM_RIGHTS` 句柄安装进当前进程 fd 表.
///
/// 成功返回已安装数量并写入 `installed`；失败路径负责释放尚未安装的句柄引用
/// 与已安装的临时 fd（避免泄漏）.
fn install_recv_rights(
    rights: uds::ScmRights,
    cloexec: bool,
    installed: &mut [i32; uds::SCM_MAX_QUEUED_FDS],
) -> Result<usize, Errno> {
    let free_slots = crate::privileged::proc::with_current_fd_table(
        crate::privileged::proc::FdTable::free_count,
    )
    .unwrap_or(0);
    if free_slots < rights.len() {
        uds::release_scm_handles(&rights);
        return Err(Errno::Emfile);
    }
    let mut installed_count = 0usize;
    for &handle in rights.handles() {
        let fd = crate::privileged::proc::with_current_fd_table(|t| t.alloc_fd(handle, cloexec))
            .flatten();
        let Some(fd) = fd else {
            // 极端并发下槽位被抢走：卸载已安装 fd 与尚未安装的引用.
            close_installed_fds(&installed[..installed_count]);
            for &rest in &rights.handles()[installed_count..] {
                OPEN_FILE_TABLE.close(rest);
            }
            return Err(Errno::Emfile);
        };
        installed[installed_count] = crate::functions::intcast::low_i32_from_usize(fd);
        installed_count += 1;
    }
    Ok(installed_count)
}

/// UDS `recvmsg` 完整路径：数据、凭据、`SCM_RIGHTS` 安装与 `msg_flags` 写回.
///
/// `control_ptr`/`control_len` 已由调用方校验落在用户可写区间.
fn recvmsg_uds_entry_with_control(
    idx: u8,
    entry: u64,
    st: uds::UnixSockType,
    control_ptr: u64,
    control_len: usize,
    control_present: bool,
    flags: i32,
) -> Result<usize, Errno> {
    let (iov_ptr, total_cap) = read_entry_iov_cap(entry)?;
    let cap_limit = match st {
        uds::UnixSockType::Stream => uds::UNIX_STREAM_BUF,
        uds::UnixSockType::Dgram => uds::UNIX_DGRAM_MAX,
    };
    let cap = crate::functions::intcast::usize_from_u64(total_cap).min(cap_limit);
    let mut buf = alloc::vec![0u8; cap];
    let cred = uds::uds_peer_creds(idx);
    let (n, rights) = match st {
        uds::UnixSockType::Stream => {
            uds::uds_recv_stream_with_fds(idx, &mut buf).map_err(uds_errno)?
        }
        uds::UnixSockType::Dgram => {
            let (n, _cred, rights) =
                uds::uds_recvfrom_with_fds(idx, &mut buf).map_err(uds_errno)?;
            (n, rights)
        }
    };
    if let Err(err) = copy_out_to_entry_iov(iov_ptr, &buf[..n]) {
        uds::release_scm_handles(&rights);
        return Err(err);
    }

    // SIMPLIFIED: MSG_TRUNC 以"收满接收缓冲"近似判定, Stream 恰满与真截断不可区分;
    // 影响: 满缓冲消息可能被多报 MSG_TRUNC; 扩展时机: UDS 携带真实报文长度时精确判定.
    let mut out_flags: u32 = if cap > 0 && n >= cap {
        MSG_TRUNC_FLAG
    } else {
        0
    };

    let mut cmsg_buf = [0u8; RECV_CMSG_BUF_LEN];
    let mut used = 0usize;
    if let Some(cred) = cred {
        if control_present && control_len >= 28 {
            cmsg_buf[0..8].copy_from_slice(&28u64.to_ne_bytes());
            cmsg_buf[8..12].copy_from_slice(&SOL_SOCKET_LEVEL.to_ne_bytes());
            cmsg_buf[12..16].copy_from_slice(&2i32.to_ne_bytes());
            cmsg_buf[16..20].copy_from_slice(&cred.pid.to_ne_bytes());
            cmsg_buf[20..24].copy_from_slice(&cred.uid.to_ne_bytes());
            cmsg_buf[24..28].copy_from_slice(&cred.gid.to_ne_bytes());
            used = 28;
        } else {
            out_flags |= MSG_CTRUNC_FLAG;
        }
    }

    let mut installed = [0i32; uds::SCM_MAX_QUEUED_FDS];
    let mut installed_count = 0usize;
    if !rights.is_empty() {
        let need = CMSG_HDR_LEN + rights.len() * 4;
        let avail = if control_present && used <= control_len {
            control_len - used
        } else {
            0
        };
        if avail < need {
            uds::release_scm_handles(&rights);
            out_flags |= MSG_CTRUNC_FLAG;
        } else {
            let cloexec = (flags & MSG_CMSG_CLOEXEC_FLAG) != 0;
            installed_count = install_recv_rights(rights, cloexec, &mut installed)?;
            cmsg_buf[used..used + 8].copy_from_slice(&(need as u64).to_ne_bytes());
            cmsg_buf[used + 8..used + 12].copy_from_slice(&SOL_SOCKET_LEVEL.to_ne_bytes());
            cmsg_buf[used + 12..used + 16].copy_from_slice(&SCM_RIGHTS_TYPE.to_ne_bytes());
            for (i, &fd) in installed[..installed_count].iter().enumerate() {
                let off = used + CMSG_HDR_LEN + i * 4;
                cmsg_buf[off..off + 4].copy_from_slice(&fd.cast_unsigned().to_ne_bytes());
            }
            used += need;
        }
    }

    if used > 0
        && let Err(err) = fw::raw_copy_out(
            control_ptr,
            crate::functions::intcast::low_u32_from_usize(used),
            &cmsg_buf[..used],
        )
    {
        close_installed_fds(&installed[..installed_count]);
        return Err(err);
    }
    if !api::write_u64_to_user(entry + 40, used as u64) {
        close_installed_fds(&installed[..installed_count]);
        return Err(Errno::Efault);
    }
    if fw::raw_copy_out(entry + MSGHDR_FLAGS_OFF, 4, &out_flags.to_ne_bytes()).is_err() {
        close_installed_fds(&installed[..installed_count]);
        return Err(Errno::Efault);
    }
    Ok(n)
}

/// sendmsg(fd, msg, flags) — 真实实现
///
/// v2: UDS 协议 sendmsg 路径 — 在 fw 之前处理 `msg_control` 注入 `SCM_CREDENTIALS`
/// (对端 `SO_PASSCRED` 启用时), 解析 cmsg 头序列处理 `SCM_RIGHTS` (跨进程 fd).
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; `msg_ptr` 或 `iov` 等用户缓冲区无效时返回 `Err(Errno::Efault)`;
/// 参数不合法 (如 `iovlen` 为 0 或超过上限) 时返回 `Err(Errno::Einval)`; fd 非 socket 时返回
/// `Err(Errno::Enotsock)`; 底层 sendmsg 失败时返回对应的 `Errno`。
pub fn sendmsg_syscall(fd: i32, msg_ptr: u64, flags: i32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if msg_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_buf(msg_ptr, 56) {
        return Err(Errno::Efault);
    }
    let iov_ptr = api::read_u64_from_user(msg_ptr + 16).ok_or(Errno::Efault)?;
    let iovlen = api::read_u64_from_user(msg_ptr + 24).ok_or(Errno::Efault)?;
    if iovlen == 0 || iovlen > 1024 {
        return Err(Errno::Einval);
    }
    if iov_ptr == 0 {
        return Err(Errno::Einval);
    }
    let iov_bytes = iovlen.checked_mul(16).ok_or(Errno::Einval)?;
    if !api::validate_user_buf(iov_ptr, iov_bytes) {
        return Err(Errno::Efault);
    }
    // 逐条 iov 的 base/len 同样必须落在用户地址空间内 (㉛): privileged 侧直接以
    // `copy_nonoverlapping` 读写这些地址, 不校验即可触内核内存.
    validate_iov_list(iov_ptr, iovlen)?;
    // UDS cmsg 处理：先解析 SCM_RIGHTS（取得 fd 引用），再保留既有
    // SO_PASSCRED 写回行为；解析失败或发送失败时在返回前归还引用.
    let msg_control_ptr = api::read_u64_from_user(msg_ptr + 32).ok_or(Errno::Efault)?;
    let msg_controllen_raw = crate::functions::intcast::usize_from_u64(
        api::read_u64_from_user(msg_ptr + 40).ok_or(Errno::Efault)?,
    );
    let control_present = msg_control_ptr != 0 && msg_controllen_raw > 0;
    if control_present && !api::validate_user_buf(msg_control_ptr, msg_controllen_raw as u64) {
        return Err(Errno::Efault);
    }
    let obj = SocketObject::resolve(fd)?;
    let unix_idx = obj.unix_idx();
    let scm_rights = if unix_idx.is_some() {
        take_sendmsg_scm_rights(msg_control_ptr, msg_controllen_raw)?
    } else {
        uds::ScmRights::empty()
    };
    if control_present
        && msg_controllen_raw >= 28
        && let Some(idx) = unix_idx
        && uds::uds_getsockopt_passcred(idx) > 0
    {
        // B07-02: 保留既有 SO_PASSCRED 控制区回写（真实当前进程凭据）.
        let pid: u64 = u64::from(crate::privileged::proc::process_get_current_pid());
        let uid: u64 = u64::from(crate::privileged::sgeg::get_current_uid());
        let gid: u64 = u64::from(crate::privileged::sgeg::get_current_gid());
        if !api::write_u64_to_user(msg_control_ptr, 28u64)
            || !api::write_u64_to_user(msg_control_ptr + 8, (2u64 << 32) | 1u64)
            || !api::write_u64_to_user(msg_control_ptr + 16, (pid << 32) | uid)
            || !api::write_u64_to_user(msg_control_ptr + 24, gid)
            || !api::write_u64_to_user(msg_ptr + 40, 28u64)
        {
            uds::release_scm_handles(&scm_rights);
            return Err(Errno::Efault);
        }
    }

    if let Some(idx) = unix_idx {
        return match sendmsg_uds_entry_with_rights(idx, msg_ptr, scm_rights) {
            Ok(n) => Ok(n),
            Err(err) => {
                uds::release_scm_handles(&scm_rights);
                Err(err)
            }
        };
    }
    ret_to_result(fw::sendmsg_syscall(
        obj.inet_slot()?,
        msg_ptr,
        flags,
        obj.blocks(flags),
    ))
}

/// recvmsg(fd, msg, flags)
///
/// v2: UDS 协议 recvmsg 路径 — 写回对端注入的 `SCM_CREDENTIALS` cmsg
/// 到用户 `msg_control` 区域 (对端 send 时已注入).
///
/// # Errors
///
/// 当 `fd` 为负数时返回 `Err(Errno::Ebadf)`; `msg_ptr` 或 `iov` 等用户缓冲区无效时返回 `Err(Errno::Efault)`;
/// 参数不合法时返回 `Err(Errno::Einval)`; fd 非 socket 时返回 `Err(Errno::Enotsock)`;
/// 底层 recvmsg 失败时返回对应的 `Errno`。
pub fn recvmsg_syscall(fd: i32, msg_ptr: u64, flags: i32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if msg_ptr == 0 {
        return Err(Errno::Efault);
    }
    if !api::validate_user_buf(msg_ptr, 56) {
        return Err(Errno::Efault);
    }
    let iov_ptr = api::read_u64_from_user(msg_ptr + 16).ok_or(Errno::Efault)?;
    let iovlen = api::read_u64_from_user(msg_ptr + 24).ok_or(Errno::Efault)?;
    if iovlen == 0 || iovlen > 1024 {
        return Err(Errno::Einval);
    }
    if iov_ptr == 0 {
        return Err(Errno::Einval);
    }
    let iov_bytes = iovlen.checked_mul(16).ok_or(Errno::Einval)?;
    if !api::validate_user_buf(iov_ptr, iov_bytes) {
        return Err(Errno::Efault);
    }
    // 逐条 iov 的 base/len 同样必须落在用户地址空间内 (㉛): privileged 侧会把
    // 接收数据 `copy_nonoverlapping` 写回这些地址, 不校验即可写内核内存.
    validate_iov_list(iov_ptr, iovlen)?;
    let msg_control_ptr = api::read_u64_from_user(msg_ptr + 32).ok_or(Errno::Efault)?;
    let msg_controllen = crate::functions::intcast::usize_from_u64(
        api::read_u64_from_user(msg_ptr + 40).ok_or(Errno::Efault)?,
    );
    let control_present = msg_control_ptr != 0 && msg_controllen > 0;
    if control_present && !api::validate_user_buf(msg_control_ptr, msg_controllen as u64) {
        return Err(Errno::Efault);
    }
    let obj = SocketObject::resolve(fd)?;
    let unix_idx = obj.unix_idx();
    if let Some(idx) = unix_idx {
        let st = uds::uds_sock_type(idx).map_err(uds_errno)?;
        return recvmsg_uds_entry_with_control(
            idx,
            msg_ptr,
            st,
            msg_control_ptr,
            msg_controllen,
            control_present,
            flags,
        );
    }
    // BPF-11: recvmsg 分散 iov 接收统一按连续逻辑缓冲执行 socket filter，
    // verdict 截断后按 iov 顺序 copy-out；recvmmsg 逐 entry 复用本路径.
    if let Some(filter) = obj.bpf_filter() {
        let (iov_ptr, total_cap) = read_entry_iov_cap(msg_ptr)?;
        return recvmsg_filtered(&obj, &filter, iov_ptr, total_cap, flags);
    }
    ret_to_result(fw::recvmsg_syscall(
        obj.inet_slot()?,
        msg_ptr,
        flags,
        obj.blocks(flags),
    ))
}

// ============================================================================
// socketpair / sendmmsg / recvmmsg (T1 G3 实装)
// ============================================================================

/// mmsghdr 用户态大小 = msghdr (56B) + `msg_len` (u32) = 64 字节
/// (x86_64 与 aarch64 同布局, 8 字节对齐)
const MMSGHDR_SIZE: u64 = 64;
/// `msghdr.msg_name` 偏移
const MSGHDR_NAME_OFF: u64 = 0;
/// `msghdr.msg_namelen` 偏移
const MSGHDR_NAMELEN_OFF: u64 = 8;
/// `msghdr.msg_iov` 偏移
const MSGHDR_IOV_OFF: u64 = 16;
/// `msghdr.msg_iovlen` 偏移
const MSGHDR_IOVLEN_OFF: u64 = 24;
/// `msghdr.msg_flags` 偏移 (int, 4 字节)
const MSGHDR_FLAGS_OFF: u64 = 48;
/// `mmsghdr.msg_len` 偏移 (unsigned int, 4 字节)
const MMSGHDR_MSGLEN_OFF: u64 = 56;
/// 单条消息 iov 数量上限 (`UIO_MAXIOV`)
const UIO_MAXIOV: u64 = 1024;
/// `MSG_TRUNC` (数据被截断)
const MSG_TRUNC_FLAG: u32 = 0x20;
/// `MSG_DONTWAIT` (本次调用非阻塞)
const MSG_DONTWAIT_FLAG: u32 = 0x40;
/// `MSG_WAITFORONE` (recvmmsg: 首条之后不再阻塞等待)
const MSG_WAITFORONE_FLAG: u32 = 0x1_0000;
/// struct `timespec.tv_nsec` 合法上界 (半开区间)
const NSEC_PER_SEC: i64 = 1_000_000_000;

/// socketpair(domain, `sock_type`, protocol, `sv[2]`) — 创建一对互相连接的套接字
///
/// 仅支持 `AF_UNIX(1)` (两端同类型互为 peer, 无路径绑定), FD 写回用户 `sv` (2 × i32)。
///
/// # Errors
///
/// `sv` 指针无效时返回 `Err(Errno::Efault)`; 非 `AF_UNIX` 或 `sock_type` 非 Stream/Dgram 时
/// 返回 `Err(Errno::Enotsup)`; `protocol` 非 0 时返回 `Err(Errno::Eprotonosupport)`;
/// 创建或写回失败时返回对应 `Errno`。
pub fn socketpair_syscall(
    domain: i32,
    sock_type: i32,
    protocol: i32,
    sv_ptr: u64,
) -> Result<usize, Errno> {
    if sv_ptr == 0 || !api::validate_user_buf(sv_ptr, 8) {
        return Err(Errno::Efault);
    }
    if domain != 1 {
        return Err(Errno::Enotsup);
    }
    if protocol != 0 {
        return Err(Errno::Eprotonosupport);
    }
    let st = uds::UnixSockType::from_i32(sock_type & !SOCK_NONBLOCK).ok_or(Errno::Enotsup)?;
    let nonblock = (sock_type & SOCK_NONBLOCK) != 0;
    let (fd0, fd1) = UnixSocketFile::create_pair(st, nonblock, false)?;
    // sv[0]=fd0, sv[1]=fd1: 拼为主机序 u64 一次写回 (低 4 字节落在 sv[0])
    let packed = (u64::from(crate::functions::intcast::low_u32_from_usize(fd1)) << 32)
        | u64::from(crate::functions::intcast::low_u32_from_usize(fd0));
    if !api::write_u64_to_user(sv_ptr, packed) {
        // 写回失败: 两端 FD 已无用户可见入口, 走 VFS 共享关闭链回收
        let _ = crate::functions::fs::api::vfs_close_safe(
            crate::functions::intcast::low_u32_from_usize(fd0),
        );
        let _ = crate::functions::fs::api::vfs_close_safe(
            crate::functions::intcast::low_u32_from_usize(fd1),
        );
        return Err(Errno::Efault);
    }
    Ok(0)
}

/// sendmmsg(fd, msgvec, vlen, flags) — 批量发送消息
///
/// UDS 分流: 逐 entry 收集 iov 数据, 有 `msg_name` 走路径发送 (与 `sendto` UDS 路径一致),
/// 无则走已连接发送; 非 UDS 逐 entry 委托 [`sendmsg_syscall`] (smoltcp)。
/// 出错时若已发送 ≥1 条则返回已发送条数 (Linux 语义)。
///
/// # Errors
///
/// `fd` 为负时返回 `Err(Errno::Ebadf)`; `vlen` 超过 `UIO_MAXIOV` 时返回 `Err(Errno::Einval)`;
/// entry 或 iov 用户缓冲无效时返回 `Err(Errno::Efault)`; 首条发送失败透传底层 `Errno`。
pub fn sendmmsg_syscall(fd: i32, msgvec_ptr: u64, vlen: u32, flags: u32) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if vlen == 0 {
        return Ok(0);
    }
    if u64::from(vlen) > UIO_MAXIOV {
        return Err(Errno::Einval);
    }
    let obj = SocketObject::resolve(fd)?;
    let unix_idx = obj.unix_idx();
    let mut sent: usize = 0;
    for i in 0..u64::from(vlen) {
        let entry = msgvec_ptr + i * MMSGHDR_SIZE;
        if !api::validate_user_buf(entry, MMSGHDR_SIZE) {
            if sent > 0 {
                break;
            }
            return Err(Errno::Efault);
        }
        let r = if let Some(idx) = unix_idx {
            sendmmsg_uds_entry(idx, entry)
        } else {
            sendmsg_syscall(fd, entry, flags.cast_signed())
        };
        match r {
            Ok(n) => {
                // msg_len (u32) 写回 entry+56, 4 字节粒度写避免越界下一条 entry
                let len32 = u32::try_from(n).unwrap_or(u32::MAX);
                if fw::raw_copy_out(entry + MMSGHDR_MSGLEN_OFF, 4, &len32.to_ne_bytes()).is_err()
                    && sent == 0
                {
                    return Err(Errno::Efault);
                }
                sent += 1;
            }
            Err(e) => {
                if sent > 0 {
                    break;
                }
                return Err(e);
            }
        }
    }
    Ok(sent)
}

/// sendmmsg 单条 UDS entry 发送: 收集 iov 数据后按有无 `msg_name` 分流
///
/// # Errors
///
/// iov 参数非法时返回 `Err(Errno::Einval)`; 用户缓冲无效时返回 `Err(Errno::Efault)`;
/// 数据报超长时返回 `Err(Errno::Emsgsize)`; 底层 UDS 发送失败透传对应 `Errno`。
fn sendmmsg_uds_entry(idx: u8, entry: u64) -> Result<usize, Errno> {
    let data = gather_entry_iov(entry)?;
    let st = uds::uds_sock_type(idx).map_err(uds_errno)?;
    let name_ptr = api::read_u64_from_user(entry + MSGHDR_NAME_OFF).ok_or(Errno::Efault)?;
    if name_ptr != 0 {
        // 有目标地址: 按路径发送, 目标为 Dgram, 数据超过单报上限拒绝
        if data.len() > uds::UNIX_DGRAM_MAX {
            return Err(Errno::Emsgsize);
        }
        let namelen = api::read_u64_from_user(entry + MSGHDR_NAMELEN_OFF).ok_or(Errno::Efault)?;
        let addr = fw::raw_read_sockaddr_un(
            name_ptr,
            crate::functions::intcast::low_u32_from_u64(namelen),
        )?;
        uds::uds_sendto(&data, addr.path_slice()).map_err(uds_errno)
    } else {
        // 无目标地址: 已连接发送; 已连接 Dgram 单报上限与路径发送一致
        if st == uds::UnixSockType::Dgram && data.len() > uds::UNIX_DGRAM_MAX {
            return Err(Errno::Emsgsize);
        }
        uds::uds_send_connected(idx, &data).map_err(uds_errno)
    }
}

/// 读取 entry 的 iov 链并收集为连续缓冲 (sendmmsg UDS 路径)
///
/// # Errors
///
/// `iovlen` 为 0 或超过 `UIO_MAXIOV` 时返回 `Err(Errno::Einval)`; 用户缓冲无效时返回
/// `Err(Errno::Efault)`。
fn gather_entry_iov(entry: u64) -> Result<alloc::vec::Vec<u8>, Errno> {
    let iov_ptr = api::read_u64_from_user(entry + MSGHDR_IOV_OFF).ok_or(Errno::Efault)?;
    let iovlen = api::read_u64_from_user(entry + MSGHDR_IOVLEN_OFF).ok_or(Errno::Efault)?;
    if iovlen == 0 || iovlen > UIO_MAXIOV || iov_ptr == 0 {
        return Err(Errno::Einval);
    }
    let iov_bytes = iovlen.checked_mul(16).ok_or(Errno::Einval)?;
    if !api::validate_user_buf(iov_ptr, iov_bytes) {
        return Err(Errno::Efault);
    }
    let mut data = alloc::vec::Vec::new();
    for j in 0..iovlen {
        let base = api::read_u64_from_user(iov_ptr + j * 16).ok_or(Errno::Efault)?;
        let seg_len = api::read_u64_from_user(iov_ptr + j * 16 + 8).ok_or(Errno::Efault)?;
        if seg_len == 0 {
            continue;
        }
        if base == 0 || !api::validate_user_buf(base, seg_len) {
            return Err(Errno::Efault);
        }
        // 单段长度需可经 raw_copy_in 的 u32 长度参数表达
        let seg_len32 = u32::try_from(seg_len).map_err(|_| Errno::Einval)?;
        let seg = fw::raw_copy_in(base, seg_len32)?;
        data.extend_from_slice(&seg);
    }
    Ok(data)
}

// SIMPLIFIED: recvmmsg 无 timeout (timeout_ptr==0) 时不阻塞等待, 空数据立即返回 EAGAIN;
// 影响: 阻塞 socket 语义未达成, 调用方需自行轮询或传入 timeout; 忙等已通过 yield 规避;
// 扩展时机: functions wait_queue 阻塞机制就位后接入睡眠等待.
/// recvmmsg(fd, msgvec, vlen, flags, timeout) — 批量接收消息
///
/// 语义 (Linux): deadline = now + timeout, 逐 entry 尝试接收, 每条成功后检查 deadline;
/// ≥1 条后出错返回已收条数; deadline 到期且 0 条返回 `EAGAIN`; `MSG_WAITFORONE` 首条后
/// 不再阻塞等待; `MSG_DONTWAIT` 本次调用非阻塞; UDS 分流按套接字类型选接收原语,
/// 非 UDS 逐 entry 委托 [`recvmsg_syscall`]。
///
/// # Errors
///
/// `fd` 为负时返回 `Err(Errno::Ebadf)`; `vlen` 超过 `UIO_MAXIOV` 或 timeout 字段非法时
/// 返回 `Err(Errno::Einval)`; entry/iov 用户缓冲无效时返回 `Err(Errno::Efault)`;
/// 首条接收失败透传底层 `Errno`。
pub fn recvmmsg_syscall(
    fd: i32,
    msgvec_ptr: u64,
    vlen: u32,
    flags: u32,
    timeout_ptr: u64,
) -> Result<usize, Errno> {
    if fd < 0 {
        return Err(Errno::Ebadf);
    }
    if vlen == 0 {
        return Ok(0);
    }
    if u64::from(vlen) > UIO_MAXIOV {
        return Err(Errno::Einval);
    }
    // timeout 解析: struct timespec { tv_sec: i64, tv_nsec: i64 }, 相对时长
    let mut deadline_ms: u64 = 0;
    if timeout_ptr != 0 {
        if !api::validate_user_buf(timeout_ptr, 16) {
            return Err(Errno::Efault);
        }
        let sec_raw = api::read_u64_from_user(timeout_ptr).ok_or(Errno::Efault)?;
        let nsec_raw = api::read_u64_from_user(timeout_ptr + 8).ok_or(Errno::Efault)?;
        if sec_raw > i64::MAX as u64 || nsec_raw > i64::MAX as u64 {
            return Err(Errno::Einval);
        }
        let (sec, nsec) = (sec_raw.cast_signed(), nsec_raw.cast_signed());
        if sec < 0 || !(0..NSEC_PER_SEC).contains(&nsec) {
            return Err(Errno::Einval);
        }
        let rel_ms = sec
            .cast_unsigned()
            .checked_mul(1000)
            .and_then(|ms| ms.checked_add(nsec.cast_unsigned() / 1_000_000));
        let now = crate::privileged::syscall::api::get_ticks();
        // 相对时长或当前 tick 溢出时饱和为"永不超时"
        deadline_ms = rel_ms.and_then(|r| now.checked_add(r)).unwrap_or(u64::MAX);
    }
    let blocking = timeout_ptr != 0 && (flags & MSG_DONTWAIT_FLAG) == 0;
    let waitforone = (flags & MSG_WAITFORONE_FLAG) != 0;
    // UDS 接收分流: 套接字类型决定 Stream/Dgram 接收原语 (逐 entry 一致)
    let obj = SocketObject::resolve(fd)?;
    let uds_target = match obj.unix_idx() {
        Some(idx) => Some((idx, uds::uds_sock_type(idx).map_err(uds_errno)?)),
        None => None,
    };
    let mut received: usize = 0;
    for i in 0..u64::from(vlen) {
        let entry = msgvec_ptr + i * MMSGHDR_SIZE;
        if !api::validate_user_buf(entry, MMSGHDR_SIZE) {
            if received > 0 {
                break;
            }
            return Err(Errno::Efault);
        }
        // 单条接收, 空数据时按阻塞语义 yield 重试直至 deadline
        let r = loop {
            let attempt = match uds_target {
                Some((idx, t)) => recvmmsg_uds_entry(idx, entry, t),
                None => recvmsg_syscall(fd, entry, flags.cast_signed()),
            };
            match attempt {
                Err(Errno::Eagain) => {
                    let now = crate::privileged::syscall::api::get_ticks();
                    let deadline_passed = timeout_ptr != 0 && now >= deadline_ms;
                    if !blocking || deadline_passed || (waitforone && received > 0) {
                        break Err(Errno::Eagain);
                    }
                    crate::privileged::proc::scheduler_yield();
                }
                other => break other,
            }
        };
        match r {
            Ok(n) => {
                // msg_len (u32) 写回 entry+56 (recvmsg_syscall 不写 msg_len, 此处必须补写)
                let len32 = u32::try_from(n).unwrap_or(u32::MAX);
                if fw::raw_copy_out(entry + MMSGHDR_MSGLEN_OFF, 4, &len32.to_ne_bytes()).is_err()
                    && received == 0
                {
                    return Err(Errno::Efault);
                }
                received += 1;
            }
            Err(e) => {
                if received > 0 {
                    break;
                }
                return Err(e);
            }
        }
    }
    if received == 0 {
        // 0 条成功且以 EAGAIN 终止 (deadline 到期 / 非阻塞语义)
        return Err(Errno::Eagain);
    }
    Ok(received)
}

/// recvmmsg 单条 UDS entry 接收: 按套接字类型选择接收原语, 数据 copy-out 到各 iov 段
///
/// `msg_name` 不回填 (与 `recvfrom_syscall` v1 简化一致); `msg_flags` 逐条写回。
///
/// # Errors
///
/// iov 参数非法时返回 `Err(Errno::Einval)`; 用户缓冲无效时返回 `Err(Errno::Efault)`;
/// 底层 UDS 接收失败透传对应 `Errno`。
fn recvmmsg_uds_entry(idx: u8, entry: u64, st: uds::UnixSockType) -> Result<usize, Errno> {
    let (iov_ptr, total_cap) = read_entry_iov_cap(entry)?;
    // 接收缓冲: 以 iov 总容量为上限, 封顶该类型单端缓冲大小
    let cap_limit = match st {
        uds::UnixSockType::Stream => uds::UNIX_STREAM_BUF,
        uds::UnixSockType::Dgram => uds::UNIX_DGRAM_MAX,
    };
    let cap = crate::functions::intcast::usize_from_u64(total_cap).min(cap_limit);
    let mut buf = alloc::vec![0u8; cap];
    let n = match st {
        uds::UnixSockType::Stream => uds::uds_recv(idx, &mut buf).map_err(uds_errno)?,
        uds::UnixSockType::Dgram => uds::uds_recvfrom(idx, &mut buf).map_err(uds_errno)?,
    };
    copy_out_to_entry_iov(iov_ptr, &buf[..n])?;
    // msg_flags 逐条写回: 收满缓冲视为可能截断
    // SIMPLIFIED: MSG_TRUNC 以"收满接收缓冲"近似判定, Stream 恰满与真截断不可区分;
    // 影响: 满缓冲消息可能被多报 MSG_TRUNC; 扩展时机: UDS 携带真实报文长度时精确判定.
    let out_flags: u32 = if cap > 0 && n >= cap {
        MSG_TRUNC_FLAG
    } else {
        0
    };
    if fw::raw_copy_out(entry + MSGHDR_FLAGS_OFF, 4, &out_flags.to_ne_bytes()).is_err() {
        return Err(Errno::Efault);
    }
    Ok(n)
}

/// 读取 entry 的 iov 链, 返回 (iov 指针, 各段长度之和)
///
/// # Errors
///
/// `iovlen` 为 0 或超过 `UIO_MAXIOV` 时返回 `Err(Errno::Einval)`; 用户缓冲无效时返回
/// `Err(Errno::Efault)`。
fn read_entry_iov_cap(entry: u64) -> Result<(u64, u64), Errno> {
    let iov_ptr = api::read_u64_from_user(entry + MSGHDR_IOV_OFF).ok_or(Errno::Efault)?;
    let iovlen = api::read_u64_from_user(entry + MSGHDR_IOVLEN_OFF).ok_or(Errno::Efault)?;
    if iovlen == 0 || iovlen > UIO_MAXIOV || iov_ptr == 0 {
        return Err(Errno::Einval);
    }
    let iov_bytes = iovlen.checked_mul(16).ok_or(Errno::Einval)?;
    if !api::validate_user_buf(iov_ptr, iov_bytes) {
        return Err(Errno::Efault);
    }
    let mut total: u64 = 0;
    for j in 0..iovlen {
        let seg_len = api::read_u64_from_user(iov_ptr + j * 16 + 8).ok_or(Errno::Efault)?;
        total = total.saturating_add(seg_len);
    }
    Ok((iov_ptr, total))
}

/// 将接收数据按序 copy-out 到 entry 的各 iov 段 (数据量不超过 iov 总容量)
///
/// # Errors
///
/// iov 段指针无效时返回 `Err(Errno::Efault)`。
fn copy_out_to_entry_iov(iov_ptr: u64, data: &[u8]) -> Result<(), Errno> {
    let mut off = 0usize;
    let mut j: u64 = 0;
    while off < data.len() {
        let base = api::read_u64_from_user(iov_ptr + j * 16).ok_or(Errno::Efault)?;
        let seg_len = api::read_u64_from_user(iov_ptr + j * 16 + 8).ok_or(Errno::Efault)?;
        if seg_len == 0 {
            j += 1;
            continue;
        }
        // take 受剩余数据与段长双重约束, 恒不超过缓冲大小 (u32 可表达)
        let take = (data.len() - off).min(crate::functions::intcast::usize_from_u64(seg_len));
        fw::raw_copy_out(
            base,
            crate::functions::intcast::low_u32_from_usize(take),
            &data[off..off + take],
        )?;
        off += take;
        j += 1;
    }
    Ok(())
}

#[cfg(all(test, not(feature = "kernel_test")))]
mod iov_validation_tests {
    use super::{accept4_syscall, validate_iov_list};
    use crate::privileged::syscall::Errno;

    /// ㉛ 回归: `iov_base` 指向内核地址时必须被拒, 不得进入 privileged 的裸搬运.
    #[test]
    fn rejects_kernel_iov_base() {
        // 内核高半区地址 (≥ USER_ADDR_MAX) 段; len 非零.
        let iov: [[u64; 2]; 1] = [[0xFFFF_8000_0000_0000, 8]];
        let ret = validate_iov_list(iov.as_ptr() as u64, 1);
        assert!(matches!(ret, Err(Errno::Efault)));
    }

    /// 合法用户段 (真实宿主栈缓冲) 必须通过, 说明判据未误伤.
    #[test]
    fn accepts_user_iov_base() {
        let data = [0u8; 32];
        let iov: [[u64; 2]; 1] = [[data.as_ptr() as u64, 32]];
        assert!(validate_iov_list(iov.as_ptr() as u64, 1).is_ok());
    }

    /// 长度为 0 的段被跳过 (与 rw_copy 语义一致), 不因 base 非法而报错.
    #[test]
    fn skips_zero_length_segment() {
        let only_zero: [[u64; 2]; 1] = [[0xFFFF_8000_0000_0000, 0]];
        assert!(validate_iov_list(only_zero.as_ptr() as u64, 1).is_ok());
    }

    /// 零长度段被跳过后, 不得掩盖后续非法段.
    #[test]
    fn zero_length_skip_does_not_mask_later_bad_segment() {
        let iov: [[u64; 2]; 2] = [[0xFFFF_8000_0000_0000, 0], [0xFFFF_8000_0000_1000, 8]];
        assert!(matches!(
            validate_iov_list(iov.as_ptr() as u64, 2),
            Err(Errno::Efault)
        ));
    }

    /// accept4 的未知 flags 必须在解析 fd 之前失败.
    #[test]
    fn accept4_rejects_unknown_flags() {
        assert!(matches!(
            accept4_syscall(0, 0, 0, 0x100),
            Err(Errno::Einval)
        ));
    }

    /// 负 fd 仍是 EBADF.
    #[test]
    fn accept4_rejects_negative_fd() {
        assert!(matches!(accept4_syscall(-1, 0, 0, 0), Err(Errno::Ebadf)));
    }
}
