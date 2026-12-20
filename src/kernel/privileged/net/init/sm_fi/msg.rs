//! 模块 `msg`。

use super::{
    E_BADF, E_FAULT, E_INVAL, E_NOMEM, MC_MAX_GROUPS, NET_STATE, as_slot, raw, slots, sm_recv,
    sm_send, socket_set,
};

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
