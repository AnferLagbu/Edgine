#![deny(missing_docs)]

use core::sync::atomic::Ordering;

use crate::privileged::klog::{klog_init_msg, klog_net, klog_net_err};
use crate::privileged::net::{EGDFNetDevice, NetworkStack};
use smoltcp::iface::{SocketHandle, SocketSet};
// 本模块自有子模块 `mod dns` (静态 hosts 解析), smoltcp 客户端模块取别名.
use smoltcp::socket::{dhcpv4, dns as smoltcp_dns};
use smoltcp::socket::{tcp, udp};
// W4.4: Ipv4Address/IpCidr/IpEndpoint/IpAddress 通过 NetStack trait 类型
// 翻译层访问 (functions 边界), 直接使用 smoltcp wire 类型仅在 privileged
// 翻译 helper 内部 (qemu_net_skel 一类适配器). W4.4 阶段先把最常用的
// 4 处 (net_save + setup + parse_endpoint + endpoint 访问) 替换.
use smoltcp::wire::IpCidr;

// REVAL-W W4.1 (2026-06-25): 引入 SmoltcpNetStack 实例, 这是 NetStack
// trait 的 smoltcp 实现 (W3.2 产物). 重构后, init.rs 中的 smoltcp 直接
// 使用将逐步替换为 `SmoltcpNetStack` 的 trait 方法. 此处先添加静态实例,
// 暂不修改现有逻辑, 仅做小步实装 + 编译验证.

pub mod sm_fi;
pub use sm_fi::*;

// B04-09 Step B: 状态管理拆至 state.rs, re-export 保持 init 主体与子模块引用不变.
pub(crate) mod state;
pub use state::*;

// B04-09 Step C: Socket 存储与容量配置拆至 sockets.rs.
pub(crate) mod sockets;
pub use sockets::*;

// B04-09 Step D: 静态 DNS 解析拆至 dns.rs.
pub(crate) mod dns;
pub use dns::*;

// E2 B2: DNS 查询电平重扫等待登记 (免 smoltcp async 的真异步阻塞).
pub(crate) mod dns_wait;

// B04-09 优化 Step E: 查询/控制 API 拆至 query.rs.
pub(crate) mod query;
pub use query::*;

// B04-09 优化 Step F: 设备探测拆至 probe.rs (仅 init 内部使用, 不 re-export).
pub(crate) mod probe;

// ISSUE-SRC-008: 网卡中断接线 (ISR 注册 + 设备侧 ack 分发 + NetRx 置位).
pub(crate) mod irq;

// S-3: 网络轮询截止期驱动 (smoltcp `poll_at` → hrtimer → NetRx 底半部).
pub(crate) mod poll_timer;

// P6b Phase 4: DHCPv6 机制封装 (UDP 字节管道 + 地址落表 + 反转钩子).
pub mod dhcpv6;

// B04-09 优化 Step G: 配置入口 (FFI) 拆至 cmd.rs.
pub(crate) mod cmd;
pub use cmd::*;

// ============================================================================
// 初始化状态管理
// ============================================================================

// B04-09 Step B: NetState/NET_STATE/transition_state/set_failed 已移至 state.rs.

// B04-09 Step C: Socket 存储与容量配置已移至 sockets.rs.
// MAX_SOCKETS/SOCKET_STORAGE/SOCKET_SET/configure/get/set_max_sockets 经 pub use re-export.

// ============================================================================
// REVAL-W W4.1: SmoltcpNetStack 辅助函数
//
// 提供一个 helper 函数构造和初始化 SmoltcpNetStack 实例. W4.2-W4.4 整合
// 时, init_sockets / process_dhcp_events / save_net_state 等函数将
// 改用本 helper 提供的 trait 接口.
//
// ## W4.1 阶段定位
//
// 当前 (W4.1) 仅添加 helper 入口 + 编译验证, 实际调用方替换在 W4.2-W4.4.
// 不修改现有 init_sockets / process_dhcp_events 的 smoltcp 直接使用.
//
// ## 线程安全
//
// 与现有 NET_DEVICE/NET_STACK 一致, 在 NET_LOCK 保护下访问.
// ============================================================================

// B04-09 Step B: transition_state/set_failed 已移至 state.rs.

/// # Safety
///
/// - 仅在内核启动网络子系统的临界区内调用一次
/// - `SOCKET_STORAGE` (惰性堆置切片) 由 `sockets::socket_storage()` 分配并初始化, 供 `SocketSet` 长期借用
/// - `SOCKET_SET` 是 `static mut MaybeUninit<SocketSet<'static>>` (定义见 `net::init::sockets`), 初始化后只读
unsafe fn init_sockets() {
    // SAFETY: 本块经 addr_of_mut! 取 static mut SOCKET_SET (实际类型
    // MaybeUninit<SocketSet<static>>) 的裸指针并 write 初值 (P-64: 不对 static mut
    // 直接取引用). 依据: 上方 SOCKETS_INITIALIZED 的 Acquire 早退使已初始化时不再写;
    // 写入只发生在本函数的单次初始化临界区内 (契约见本函数 # Safety), 此时无其它核
    // 持有 SOCKET_SET 的引用; 复位路径 query::reset_network_state 在 NET_STATE 锁内
    // 清该标志, 故重写同样在锁内. socket_storage() 的堆切片由 SocketSet 长期借用,
    // 不在此释放.
    unsafe {
        if SOCKETS_INITIALIZED.load(Ordering::Acquire) {
            return;
        }
        configure_max_sockets();
        // P-64 第十五批: 经 &raw mut 取裸指针再解引用, 避免对 static mut 直接取引用
        (*core::ptr::addr_of_mut!(SOCKET_SET)).write(SocketSet::new(sockets::socket_storage()));
        SOCKETS_INITIALIZED.store(true, Ordering::Release);
    }
}

/// # Safety
///
/// - 调用前必须已执行 `init_sockets` 完成 `SOCKET_SET` 初始化
/// - 返回的指针仅在同一线程的 socket 调度上下文内使用, 不得跨线程共享
unsafe fn socket_set() -> *mut SocketSet<'static> {
    // SAFETY: 本块只把 static mut SOCKET_SET 的 MaybeUninit 转成 *mut SocketSet
    // (as_mut_ptr 不解引用、不要求已初始化), 经 addr_of_mut! 避免对 static mut 取引用.
    // 返回指针的有效性由本函数 `# Safety` 契约约束: init_sockets 已执行, 且指针只在持
    // NET_STATE 锁的 socket 调度上下文内解引用 (见各调用点注释).
    unsafe { (*core::ptr::addr_of_mut!(SOCKET_SET)).as_mut_ptr() }
}

/// # Safety
///
/// - `sockets` 必须是 `socket_set()` 返回的 `SocketSet`, 同一时间仅本函数独占访问
unsafe fn process_dhcp_events(_sockets: &mut SocketSet<'_>) {
    // REVAL-W W4.3 (2026-06-25): dhcp.poll() → dhcp_state_stub 缓存读取.
    //
    // dhcp_state_stub() 把 smoltcp DHCP 事件翻译为 DhcpState (内部缓存).
    // 本函数据此把状态**边界触发**地落到 iface 与全局观测量:
    //   - Bound 且 NET_CONFIGURED == false → 落 iface CIDR + 默认路由,
    //     写 G_IPV4/G_GATEWAY/G_DNS, 置 NET_CONFIGURED = true.
    //   - Idle 且 NET_CONFIGURED == true → 移除 iface 中 IPv4 地址
    //     (保留 IPv6 SLAAC), 移除默认路由, 清零全局量, 置 false.
    //
    // 以 NET_CONFIGURED 作边沿判据 (而非一次性 static), 使重复的相同状态
    // 不产生重复动作, 且状态真正回归时能再次生效.
    //
    // ## 调用方契约
    //
    // 调用方 (poll_network / smoltcp_net_stack_poll) 已持有 NET_STATE 锁,
    // 故此处直接使用 raw accessor, 不再重复加锁 (会死锁).
    use crate::privileged::net::iface_trait::DhcpState;

    // SAFETY: 由 NET_STATE 锁保护下, socket_set() 返回的指针由 init_sockets
    // 单次初始化, dhcp_handle 在 eg_net_init 阶段由 raw::set_dhcp_handle
    // 写入, 此处只读.
    let sockets_ptr = unsafe { &mut *raw::socket_set() };
    let state = raw::dhcp_state_stub(sockets_ptr, raw::dhcp_handle());
    let configured = crate::privileged::net::NET_CONFIGURED.load(Ordering::Acquire);
    match state {
        DhcpState::Bound { ipv4, .. } => {
            if configured {
                // 已落配置, 边沿未变化, 无动作
                return;
            }
            let prefix = raw::dhcp_prefix_len();
            let router = raw::dhcp_router();
            let dns = raw::dhcp_dns_servers();
            let cidr = IpCidr::Ipv4(smoltcp::wire::Ipv4Cidr::new(
                smoltcp::wire::Ipv4Address::new(ipv4[0], ipv4[1], ipv4[2], ipv4[3]),
                prefix,
            ));
            if let Some(stack) = raw::stack_mut() {
                stack.iface.update_ip_addrs(|addrs| {
                    // A+: 地址池触顶时不得静默丢弃, 显式告警以便定位
                    // (容量由 IFACE_MAX_ADDR_COUNT 决定, 见 src/kernel/Cargo.toml feature).
                    if addrs.push(cidr).is_err() {
                        crate::klog_warn!(
                            Net,
                            "DHCP: iface 地址池已满, IPv4 {} 未落 iface (IFACE_MAX_ADDR_COUNT 不足)",
                            cidr
                        );
                    }
                });
                if let Some(gw) = router {
                    let _ = stack.iface.routes_mut().add_default_ipv4_route(
                        smoltcp::wire::Ipv4Address::new(gw[0], gw[1], gw[2], gw[3]),
                    );
                }
            }
            G_IPV4.store(u32::from_be_bytes(ipv4), Ordering::Release);
            G_GATEWAY.store(
                u32::from_be_bytes(router.unwrap_or([0, 0, 0, 0])),
                Ordering::Release,
            );
            for (i, slot) in G_DNS.iter().enumerate() {
                slot.store(u32::from_be_bytes(dns[i]), Ordering::Release);
            }
            // S2 DNS 接线 (docs/plan/archive/net-feature-alignment.md): 租约 server 同步进 dns::Socket.
            // SIMPLIFIED: Idle (租约丢失) 时 servers 保留旧值直至下次 Bound 刷新;
            //   影响面: 租约丢失窗口内查询因 iface 不可达自然超时返 None;
            //   何时扩展: DHCP 重新配置语义需要清场时.
            // 局部变量 `dns` 遮蔽了子模块名, 走全路径调用.
            self::dns::apply_dns_servers(sockets_ptr, raw::dns_handle(), dns);
            crate::privileged::net::NET_CONFIGURED.store(true, Ordering::Release);
            raw::klog_msg("DHCP configured (lease applied)");
        }
        DhcpState::Idle => {
            if !configured {
                // 从未配置 / 已拆配置, 边沿未变化, 无动作
                return;
            }
            if let Some(stack) = raw::stack_mut() {
                // 仅移除 IPv4 地址, 保留 IPv6 SLAAC 地址
                stack.iface.update_ip_addrs(|addrs| {
                    let mut idx = addrs.len();
                    while idx > 0 {
                        idx -= 1;
                        if matches!(addrs[idx], IpCidr::Ipv4(_)) {
                            let _ = addrs.swap_remove(idx);
                        }
                    }
                });
                let _ = stack.iface.routes_mut().remove_default_ipv4_route();
            }
            G_IPV4.store(0, Ordering::Release);
            G_GATEWAY.store(0, Ordering::Release);
            for slot in &G_DNS {
                slot.store(0, Ordering::Release);
            }
            crate::privileged::net::NET_CONFIGURED.store(false, Ordering::Release);
            raw::klog_msg("DHCP deconfigured");
        }
        // Discovering / Requesting / Renewing / Failed: 中间状态, 暂不处理
        _ => {}
    }
}

// ============================================================================
// 网络轮询 (统一入口，与具体网卡无关)
//
// 使用 NET_STATE.try_lock() 确保互斥访问。
// try_lock() 在 ISR 上下文中不会阻塞：若锁已被持有则直接返回。
// ============================================================================

/// P6a 联调观测: SLAAC 从 RA 前缀派生全局 IPv6 地址后仅上报一次.
///
/// 纯观测标志, 不参与任何协议状态判定; 置位后不再重复打印.
static SLAAC_OBSERVED: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// `poll_network` 每 tick 待唤醒 pid 的定长栈缓冲上限.
/// SIMPLIFIED: 单 tick 就绪且方向匹配的等待者超过 `WAKE_BATCH` 时, 余下待
/// 下一 tick 电平重扫唤醒 (自愈); 影响面为极端批量就绪 (正常负载远不到此量级).
const WAKE_BATCH: usize = 128;

/// 轮询网络栈 (驱动 TX/RX、定时器、DHCP)。
///
/// 在 timer ISR 或网络任务中调用, 内部 `try_lock` 避免阻塞。
/// 若 `NET_LOCK` 已被持有则直接返回, 不会等待。
///
/// # Safety
/// - `try_lock` 保证 ISR 安全 (不阻塞)。
/// - 内部 `raw::device_mut` / `raw::stack_mut` 通过 `NET_LOCK` 互斥保护。
pub unsafe fn poll_network() {
    use crate::privileged::proc::scheduler_unblock;
    // 锁内采集 / 锁外唤醒 (F8: 禁 `NET_STATE → SCHEDULER` 嵌套锁).
    let mut to_wake = [0u32; WAKE_BATCH];
    let mut wake_n: usize = 0;
    // S-3: 本次 poll 得出的下次轮询截止期. 在 `NET_STATE` 临界区内取值,
    // 出临界区后才登记 hrtimer (锁序约束见 `init/poll_timer.rs`).
    // 不预先赋 `None`: 临界区内的早退路径直接 `return`, 能走到下面即已赋值.
    let next_poll_ns: Option<u64>;
    // SAFETY: 本块的 unsafe 操作是 raw::socket_set() 解引用与 process_dhcp_events
    // (两者契约均要求已持 NET_STATE 锁). 块内 NET_STATE.try_lock() 的 _guard 活到
    // 块尾, 覆盖全部访问; try_lock 失败即 return, 故 ISR 上下文不阻塞. device_mut /
    // stack_mut 为 None 时同样早退. SOCKET_SET 已初始化是 socket_set() 的调用契约
    // (见该函数 # Safety), 由本函数的调用时序保证.
    unsafe {
        use crate::privileged::net::{
            SOCKET_WAIT_QUEUES, WAITER_ACCEPT, WAITER_CONNECT, WAITER_READ, WAITER_WRITE,
            WakeReason,
        };
        use crate::privileged::timer::hrtimer_clock_read;
        let Some(_guard) = NET_STATE.try_lock() else {
            return;
        };

        let Some(nic) = raw::device_mut() else { return };
        let Some(stack) = raw::stack_mut() else {
            return;
        };
        let sockets = &mut *raw::socket_set();
        next_poll_ns = crate::privileged::net::poll_stack(nic, stack, sockets);
        raw::process_dhcp_events(sockets);
        // P6b Phase 4: 锁内驱动 functions 层 DHCPv6 客户端 (反转钩子, 同层 12→12).
        let dhcpv6_now_ms = hrtimer_clock_read() / 1_000_000;
        dhcpv6::drive_dhcpv6(sockets, stack, dhcpv6_now_ms);

        // P6a 联调观测: SLAAC 全局 IPv6 地址一次性上报 (只读, 不修改地址表).
        observe_slaac_once(stack);

        // P2-I-41: poll 完毕后通知所有 fd 的等待者, 让 sm_send/sm_recv
        // (未来阻塞扩展点) 重新检查 socket 状态. try_wake 持锁时间 O(1).
        // P5d: 死线到点判定用单调时钟 (纳秒). 每 tick 采一次, 全 fd 循环复用.
        let now_ns = hrtimer_clock_read();
        // E2 B2: 电平重扫排空 DNS 等待登记 (锁内消费结果 + 采集 pid, 释放锁后
        // 与 fd 等待者一并 unblock). 终态槽非破坏重采 ⇒ 丢唤醒下一 tick 自愈.
        if wake_n < WAKE_BATCH {
            wake_n += dns_wait::drain(sockets, now_ns, &mut to_wake[wake_n..]);
        }
        for fd in 0..MAX_SM_FD {
            if raw::fd_type(fd) == 0 {
                continue;
            }
            // P5d: 超时唤醒与 socket 就绪无关 —— 无论 handle 是否存在、是否 ready,
            // 只要该 fd 等待队列有到点死线即采集唤醒 (消费者醒来重判返 -EAGAIN).
            // 取 q 上移至此; 就绪方向采集仍延后到 handle 判定之后.
            let Some(q) = SOCKET_WAIT_QUEUES.get(fd) else {
                continue;
            };
            if wake_n < WAKE_BATCH {
                wake_n += q.collect_expired(now_ns, &mut to_wake[wake_n..]);
            }
            // 用 smoltcp can_send / can_recv + is_open 判定就绪方向与连接关闭.
            // socket_set 访问仍在 NET_STATE 锁保护下 (try_wake 内部 lock 仅保护
            // 自身 pending 标记, 与 smoltcp 状态机无关).
            // P5c: TCP 额外派生 accept-ready / connect-done 两条状态迁移电平,
            // 唤醒 WAITER_ACCEPT / WAITER_CONNECT (与 recv/send 同款非破坏采集 + 自愈).
            let (can_read, can_write, dead, accept_ready, connect_done) =
                match raw::socket_handle(fd) {
                    Some(handle) => match raw::fd_type(fd) {
                        1 => {
                            let s = sockets.get::<tcp::Socket>(handle);
                            let st = s.state();
                            (
                                s.can_recv(),
                                s.can_send(),
                                !s.is_open(),
                                // 监听槽 D6 门控 1 同源: 出现 Established/CloseWait 连接
                                matches!(st, tcp::State::Established | tcp::State::CloseWait),
                                // 异步 connect 握手完成 (失败经 dead=Closed 覆盖)
                                st == tcp::State::Established,
                            )
                        }
                        2 => {
                            let s = sockets.get::<udp::Socket>(handle);
                            (s.can_recv(), s.can_send(), false, false, false)
                        }
                        _ => continue,
                    },
                    None => continue,
                };
            if !can_read && !can_write && !dead && !accept_ready && !connect_done {
                continue;
            }
            let reason = if dead {
                WakeReason::Closed
            } else if can_read {
                WakeReason::Readable
            } else if can_write {
                WakeReason::Writable
            } else if accept_ready {
                WakeReason::AcceptReady
            } else {
                WakeReason::ConnectDone
            };
            q.try_wake(reason);
            // 锁内采集方向匹配等待者 pid (非破坏, 不移除); unblock 延后到释放
            // `NET_STATE` 之后逐个执行 (F8). 连接关闭 (dead) 唤醒读写双向 + CONNECT
            // (connect 失败), 监听就绪 (accept_ready) 唤醒 ACCEPT, 握手完成
            // (connect_done) 唤醒 CONNECT. 丢失唤醒由下一 tick 自愈.
            if wake_n < WAKE_BATCH && (can_read || dead) {
                wake_n += q.collect_waiters(WAITER_READ, &mut to_wake[wake_n..]);
            }
            if wake_n < WAKE_BATCH && (can_write || dead) {
                wake_n += q.collect_waiters(WAITER_WRITE, &mut to_wake[wake_n..]);
            }
            if wake_n < WAKE_BATCH && accept_ready {
                wake_n += q.collect_waiters(WAITER_ACCEPT, &mut to_wake[wake_n..]);
            }
            if wake_n < WAKE_BATCH && (connect_done || dead) {
                wake_n += q.collect_waiters(WAITER_CONNECT, &mut to_wake[wake_n..]);
            }
        }
    }
    // 出 `NET_STATE` 临界区 (`_guard` 已随上一作域块释放) 后逐个唤醒.
    // 若某 pid 因落在“释放锁→尚未 block()”窗口被 `unblock` no-op 吞掉唤醒,
    // 下一 tick `poll_network` 电平重扫会重新采集并唤醒 (自愈).
    //
    // S-3: 同样在临界区外登记下次轮询截止期 (未采到截止期的早退路径不更新,
    // 旧登记保持有效 ⇒ 到点仍会再 poll 一次, 不会让协议栈时限永久停摆).
    poll_timer::net_poll_deadline_update(next_poll_ns);
    for &pid in &to_wake[..wake_n] {
        if pid != 0 {
            scheduler_unblock(pid);
        }
    }
}

/// P6a 联调观测: SLAAC 处理 Router Advertisement 成功后, smoltcp 会把从 RA
/// 前缀派生的全局 IPv6 地址写入 iface 地址表. 此处只读检查并一次性上报
/// (发现即置位 `SLAAC_OBSERVED`, 后续 tick 不重复打印), 不修改地址表.
fn observe_slaac_once(stack: &NetworkStack) {
    if !SLAAC_OBSERVED.load(Ordering::Relaxed) {
        for cidr in stack.iface.ip_addrs() {
            if let IpCidr::Ipv6(v6) = cidr {
                let octets = v6.address().octets();
                // 排除 fe80::/64 link-local (init_stack 注入) 与 :: 未指定
                if octets[0..8] != [0xfe, 0x80, 0, 0, 0, 0, 0, 0] && octets != [0u8; 16] {
                    SLAAC_OBSERVED.store(true, Ordering::Relaxed);
                    crate::klog_info!(Net, "IPv6 SLAAC: global address {} acquired", v6);
                    break;
                }
            }
        }
    }
}

// ============================================================================
// 恢复机制 (P2-I-44 完整实现)
// ============================================================================
//
// 快照 (save.rs) 在 NET_LOCK 持有时序列化 IP/GW/MAC/FD 表; restore
// 跳过 DHCP 重配并把 FD 表恢复到 save 时刻. smoltcp 内部 socket 状态
// (TCP 收发缓冲 / UDP metadata) 因 smoltcp 不暴露 serialize API 而无
// 法恢复, 这是已知限制 (写在 save.rs 文档中).

/// # Safety
///
/// - 调用方须保证单线程进入 (recovery 域串行执行)
/// - 必须在关中断上下文执行, `NET_LOCK` 由本函数获取
///
/// SAFETY: 见上方 # Safety 章节, 调用方保证单线程 + 关中断; `NET_LOCK` 由本函数内部获取
unsafe fn net_save() {
    use crate::privileged::net::save as snap;
    use core::sync::atomic::Ordering;

    let _guard = NET_STATE.lock();

    snap::save(|s| {
        // MAC: 从当前 NIC 读取 (mut 访问因 NET_LOCK 持有而安全)
        if let Some(dev) = raw::device_mut() {
            s.mac = dev.mac;
        }

        // IP / GW / prefix: 从 stack iface 读取
        if let Some(stack) = raw::stack_mut() {
            if let Some(cidr) = stack.iface.ip_addrs().first()
                && let smoltcp::wire::IpCidr::Ipv4(v4) = cidr
            {
                s.ip = v4.address().octets();
                s.prefix_len = v4.prefix_len();
            }
            // smoltcp 0.13 路由 API: get_default_ipv4_route 返回 Option<Route>
            if let Some(route) = stack.iface.routes().get_default_ipv4_route()
                && let smoltcp::wire::IpAddress::Ipv4(gw) = route.via_router
            {
                let oct = gw.octets();
                s.gateway = oct;
            }
        }

        // FD 表
        for i in 0..MAX_SM_FD {
            s.fd_types[i] = raw::fd_type(i);
            s.fd_handles[i] = raw::socket_handle(i).map_or(u32::MAX, as_u32_handle);
        }

        // 状态
        s.net_ready = crate::privileged::net::NET_READY.load(Ordering::Acquire);
        s.net_configured = crate::privileged::net::NET_CONFIGURED.load(Ordering::Acquire);
        s.sockets_initialized = SOCKETS_INITIALIZED.load(Ordering::Acquire);
        s.init_state = G_INIT_STATE.load(Ordering::Acquire);
    });
}

/// `SocketHandle` → u32 (smoltcp `SocketHandle` 是 `pub struct SocketHandle(usize)` 单字段
/// Copy newtype, 用 `transmute_copy` 替代 transmute: 编译期强制 size 匹配, 不依赖
/// repr(transparent) 假设).
#[inline]
fn as_u32_handle(h: smoltcp::iface::SocketHandle) -> u32 {
    // SAFETY: smoltcp::iface::SocketHandle 是单字段 Copy tuple struct (字段类型 usize),
    //         size_of::<SocketHandle>() == size_of::<usize>() 编译期由 transmute_copy 强制.
    //         不要求 repr(transparent) 假设, 避免 W5 记录的 transmute UB 风险.
    let raw: usize = unsafe { core::mem::transmute_copy(&h) };
    crate::privileged::glue::low_u32_from_usize(raw)
}

/// u32 → `SocketHandle` (作为 `as_u32_handle` 的 companion helper).
///
/// # Safety
///
/// 调用方必须保证 `raw` 是同构 smoltcp 版本下 `as_u32_handle` 的输出值;
/// 跨 smoltcp 版本混用会破坏 `SocketSet` 索引语义. 0 是 INVALID 句柄,
/// 不应被分配, 但 `SocketSet` 内部允许 0 (因为 `add` 一定返回非零索引).
#[inline]
unsafe fn smol_handle_from_u32(raw: u32) -> smoltcp::iface::SocketHandle {
    // SAFETY: 同 `as_u32_handle`, 字段类型 usize, transmute_copy 安全.
    let raw_usize = raw as usize;
    // SAFETY: smoltcp::iface::SocketHandle 定义为单字段 tuple struct
    // (pub struct SocketHandle(usize)), 故 usize → SocketHandle 的 transmute_copy
    // 两侧大小恒等 (编译期由 transmute_copy 强制), 不依赖 repr(transparent).
    // raw 须为同构 smoltcp 版本下 as_u32_handle 的输出 (契约见本函数 # Safety).
    unsafe { core::mem::transmute_copy::<usize, smoltcp::iface::SocketHandle>(&raw_usize) }
}

/// # Safety
///
/// - 调用方须确保无其他线程持有 socket fd (例如文件系统已卸载完毕)
/// - 必须在关中断上下文执行, `NET_LOCK` 由本函数获取
///
/// SAFETY: 见上方 # Safety 章节, 调用方保证 socket fd 已无人持有 + 关中断; `NET_LOCK` 由本函数内部获取
unsafe fn net_restore() {
    use crate::privileged::net::save as snap;
    use core::sync::atomic::Ordering;

    // 1. 复位状态机
    {
        let _guard = NET_STATE.lock();
        crate::privileged::net::NET_READY.store(false, Ordering::Release);
        crate::privileged::net::NET_CONFIGURED.store(false, Ordering::Release);
        raw::clear_all();
        SOCKETS_INITIALIZED.store(false, Ordering::Release);
        G_INIT_STATE.store(InitState::Uninitialized as u8, Ordering::Release);
    }

    // 2. 重新初始化 NIC + stack
    eg_net_init();

    // 3. 读取快照, 跳过 DHCP 重配, 直接把 IP/GW 重新绑回
    let saved = snap::load();
    if saved.is_valid() {
        if saved.net_configured
            && saved.ip != [0, 0, 0, 0]
            && saved.prefix_len > 0
            && saved.prefix_len <= 32
        {
            let _guard = NET_STATE.lock();
            if let Some(stack) = raw::stack_mut() {
                let ip = smoltcp::wire::Ipv4Address::new(
                    saved.ip[0],
                    saved.ip[1],
                    saved.ip[2],
                    saved.ip[3],
                );
                let cidr =
                    smoltcp::wire::IpCidr::Ipv4(smoltcp::wire::Ipv4Cidr::new(ip, saved.prefix_len));
                stack.iface.update_ip_addrs(|addrs| {
                    let _ = addrs.push(cidr);
                });
                if saved.gateway != [0, 0, 0, 0] {
                    let gw = smoltcp::wire::Ipv4Address::new(
                        saved.gateway[0],
                        saved.gateway[1],
                        saved.gateway[2],
                        saved.gateway[3],
                    );
                    let _ = stack.iface.routes_mut().add_default_ipv4_route(gw);
                }
                crate::privileged::net::NET_CONFIGURED.store(true, Ordering::Release);
            }
        }
        // FD 表恢复: 仅恢复 (type, handle) 元组; smoltcp socket 内部状态
        // 不可序列化, 已连接 socket 在 restore 后等同于未初始化, 业务
        // 层需自行重新 connect / accept.
        let _guard = NET_STATE.lock();
        for i in 0..MAX_SM_FD {
            raw::set_fd_type(i, saved.fd_types[i]);
            let handle = if saved.fd_handles[i] == u32::MAX {
                None
            } else {
                let raw_handle = saved.fd_handles[i];
                // SAFETY: `raw_handle` 是 `as_u32_handle` 持久化的同构 smoltcp 句柄;
                //         smol_handle_from_u32 用 transmute_copy 安全重建.
                Some(unsafe { smol_handle_from_u32(raw_handle) })
            };
            raw::set_socket_handle(i, handle);
        }
        SOCKETS_INITIALIZED.store(saved.sockets_initialized, Ordering::Release);
    }

    crate::arch!(interrupt_enable());
    raw::klog_msg("--- Network Recovered ---");
    snap::clear();
}

/// # Safety
///
/// - 调用方须确保无其他线程持有 socket fd (例如文件系统已卸载完毕)
unsafe fn net_reset() {
    let _guard = NET_STATE.lock();

    crate::privileged::net::NET_READY.store(false, Ordering::Release);
    crate::privileged::net::NET_CONFIGURED.store(false, Ordering::Release);

    raw::clear_all();
    SOCKETS_INITIALIZED.store(false, Ordering::Release);

    G_INIT_STATE.store(InitState::Uninitialized as u8, Ordering::Release);

    raw::klog_msg("--- Network Hard Reset ---");
}

// ============================================================================
// 网络子系统初始化入口
//
// Linux 风格: 内核只负责硬件探测与初始化, DHCP/IP 配置由用户态或
// timer ISR 异步完成。协议栈在硬件就绪后即可收发原始帧。
// ============================================================================

// SAFETY: FFI 导出函数，通过 C ABI 与外部代码互操作
/// 初始化网络子系统 (C ABI 导出, 由启动流程串行调用; 内部走 `InitState` 状态机).
#[unsafe(no_mangle)]
pub extern "C" fn eg_net_init() {
    raw::klog_init("--- Network Subsystem Init ---");

    if !net_enter_probed_state() {
        return;
    }

    // 分配 NetState 的各 `TOTAL_SLOTS` 项 (惰性堆置), 以覆盖旧内容实现复位.
    // 放在状态机确认 (重) 初始化之后, 避免 "already initialized" 早返回时误清空.
    // 槽位分配位图与 per-slot 表同步复位: 位图残留会让新 socket 复用已占槽位.
    {
        let mut guard = NET_STATE.lock();
        guard.allocate();
        crate::privileged::net::slots::free_all();
    }

    raw::klog_msg("Step1: hardware probe");

    // SAFETY: 网络初始化由启动流程串行调用, 无并发访问全局状态。
    let Some(mut nic) = (unsafe { probe::nic_probe_all() }) else {
        // 忽略理由：无 NIC 是合法终态（无网运行）；状态机若已迁移则迁移失败无副作用。
        let _ = transition_state(InitState::HardwareProbed, InitState::FullyInitialized);
        raw::klog_msg("No NIC found, running without network");
        raw::klog_init("--- Network Subsystem Ready (No Network) ---");
        return;
    };

    raw::klog_msg("Step2: init device hardware");

    let mac = nic.mac;
    let stack = crate::privileged::net::init_stack(&mut nic, mac);

    {
        let _guard = NET_STATE.lock();
        raw::set_device(Some(nic));
        raw::set_stack(Some(stack));
    }

    if transition_state(InitState::HardwareProbed, InitState::InterfaceReady).is_err() {
        set_failed();
        raw::klog_err("Failed to transition to InterfaceReady");
        return;
    }

    raw::klog_msg("Step3: init network interface");
    net_init_open_sockets();

    crate::privileged::net::NET_READY.store(true, Ordering::Release);

    if transition_state(InitState::InterfaceReady, InitState::FullyInitialized).is_err() {
        set_failed();
        raw::klog_err("Failed to transition to FullyInitialized");
        return;
    }

    net_boot_poll_dhcp();

    if !crate::privileged::net::NET_CONFIGURED.load(Ordering::Acquire) {
        apply_static_ip_fallback();
    }

    crate::arch!(interrupt_enable());

    raw::klog_init("--- Network Subsystem Ready ---");

    net_init_register();
}

/// 网络初始化状态机: 把 `Uninitialized` 推进到 `HardwareProbed`.
///
/// 已完全初始化时返回 `false` (不再重复初始化); `Failed` 时复位状态后重试;
/// 其余非法状态直接放弃.
fn net_enter_probed_state() -> bool {
    if transition_state(InitState::Uninitialized, InitState::HardwareProbed).is_ok() {
        return true;
    }

    let current = G_INIT_STATE.load(Ordering::Acquire);
    if current == InitState::FullyInitialized as u8 {
        raw::klog_msg("Network already initialized");
        return false;
    }
    if current == InitState::Failed as u8 {
        raw::klog_err("Previous initialization failed, retrying...");
        G_INIT_STATE.store(InitState::Uninitialized as u8, Ordering::Release);
    } else {
        raw::klog_err("Invalid init state, aborting");
        return false;
    }

    transition_state(InitState::Uninitialized, InitState::HardwareProbed).is_ok()
}

/// 在 `NET_STATE` 锁内注册 DHCP 与 DNS socket (S2 DNS 接线).
fn net_init_open_sockets() {
    let _guard = NET_STATE.lock();
    raw::init_sockets();

    // SAFETY: 网络初始化由启动流程串行调用, 且 `NET_STATE` 已加锁, socket 集合独家访问
    let sockets = unsafe { &mut *raw::socket_set() };

    let dhcp_socket = dhcpv4::Socket::new();
    let handle = sockets.add(dhcp_socket);
    raw::set_dhcp_handle(Some(handle));

    // S2 DNS 客户端接线 (docs/plan/archive/net-feature-alignment.md): 注册 smoltcp dns::Socket.
    // smoltcp 未启 alloc feature → 查询槽表须由外部借出定长数组;
    // Box::leak 取 'static (同 sockets.rs::socket_storage 的堆分配先例).
    // servers 初始为空, 由 DHCP Bound / static fallback 经 apply_dns_servers 注入.
    let query_slots: &'static mut [Option<smoltcp_dns::DnsQuery>] = alloc::boxed::Box::leak(
        alloc::boxed::Box::new([const { None }; dns::DNS_QUERY_SLOTS]),
    );
    let dns_socket = smoltcp_dns::Socket::new(&[], query_slots);
    let dns_handle = sockets.add(dns_socket);
    raw::set_dns_handle(Some(dns_handle));

    // P6b Phase 4: DHCPv6 UDP 字节管道 (bind 546 + join ff02::1:2).
    // stack 已在 Step2 置入 (eg_net_init), 此处取 iface 加入组播组.
    if let Some(stack) = raw::stack_mut() {
        let v6_handle = dhcpv6::open_socket(sockets, &mut stack.iface);
        raw::set_dhcpv6_udp_handle(Some(v6_handle));
    }

    // P6b Phase 5: RA 捕获 raw ICMPv6 socket (M/O 触发 DHCPv6, 不依赖 iface).
    let ra_handle = dhcpv6::open_ra_socket(sockets);
    raw::set_dhcpv6_ra_handle(Some(ra_handle));
}

/// 启动期 DHCP 轮询: 最多 500 次 poll, 取得租约即停 (超时后由 fallback 兜底).
fn net_boot_poll_dhcp() {
    raw::klog_msg("DHCP: boot poll...");
    for _attempt in 0u32..500 {
        // SAFETY: 网络初始化由启动流程串行调用, 无并发访问全局状态。
        unsafe {
            poll_network();
        }
        for _ in 0..50000 {
            core::hint::spin_loop();
        }
        if crate::privileged::net::NET_CONFIGURED.load(Ordering::Acquire) {
            raw::klog_msg("DHCP: lease acquired");
            break;
        }
    }
}

/// 无 DHCP 租约时应用静态 IP 兜底配置 (地址来源见 `net::types::FALLBACK_*`).
fn apply_static_ip_fallback() {
    // I-46: 引用 net::types 中的集中常量, 不再硬编码 10.0.2.15/24/10.0.2.2.
    use crate::privileged::net::types::{
        FALLBACK_DNS, FALLBACK_GATEWAY, FALLBACK_IPV4, FALLBACK_PREFIX,
    };
    let cidr = IpCidr::Ipv4(smoltcp::wire::Ipv4Cidr::new(
        smoltcp::wire::Ipv4Address::new(
            FALLBACK_IPV4[0],
            FALLBACK_IPV4[1],
            FALLBACK_IPV4[2],
            FALLBACK_IPV4[3],
        ),
        FALLBACK_PREFIX,
    ));
    let gw = smoltcp::wire::Ipv4Address::new(
        FALLBACK_GATEWAY[0],
        FALLBACK_GATEWAY[1],
        FALLBACK_GATEWAY[2],
        FALLBACK_GATEWAY[3],
    );
    let _guard = NET_STATE.lock();
    if let Some(stack) = raw::stack_mut() {
        stack.iface.update_ip_addrs(|addrs| {
            let _ = addrs.push(cidr);
        });
        let _ = stack.iface.routes_mut().add_default_ipv4_route(gw);
        crate::privileged::net::NET_CONFIGURED.store(true, Ordering::Release);

        // D1.2: 把 fallback IP/网关写进 G_IPV4/G_GATEWAY, 给 get_* 观测 API
        G_IPV4.store(u32::from_be_bytes(FALLBACK_IPV4), Ordering::Release);
        G_GATEWAY.store(u32::from_be_bytes(FALLBACK_GATEWAY), Ordering::Release);
        // S2 DNS 接线: fallback 路径同步写 G_DNS + 注入 dns::Socket servers,
        // 否则 dns_query_net 的 G_DNS[0] 短路检查在无 DHCP 环境恒 None.
        G_DNS[0].store(u32::from_be_bytes(FALLBACK_DNS), Ordering::Release);
        // SAFETY: 网络初始化由启动流程串行调用, 且 `NET_STATE` 已加锁, socket 集合独家访问
        unsafe {
            dns::apply_dns_servers(&mut *raw::socket_set(), raw::dns_handle(), [[0u8; 4]; 3]);
        }
        raw::klog_msg("Static IP (fallback, see net::types::FALLBACK_*)");
    }
}

/// 网络初始化收尾: 配置校验钩子、恢复域注册、softirq handler 注册与 DNS 自检.
fn net_init_register() {
    // 演进 6: 网络 init 完成后做 driver 维度自检
    // DECISION-K: 经 ConfigValidateHook trait 注入 (Option 可空, 未注册跳过)
    if let Some(hook) = crate::privileged::config::current_config_validate_hook()
        && let Err(e) = hook.validate_network_subsystem()
    {
        crate::klog_drv_warn!("Network validation: {}", e);
    }

    crate::privileged::freg::recovery::recovery_domain_register(
        "net",
        5,
        &[],
        net_save,
        net_restore,
        net_reset,
    );

    // 注册网络 softirq 处理程序
    crate::privileged::irq::open_softirq(
        crate::privileged::irq::SoftirqVec::NetRx,
        net_rx_softirq_handler,
    );
    crate::privileged::irq::open_softirq(
        crate::privileged::irq::SoftirqVec::NetTx,
        net_tx_softirq_handler,
    );

    // S2 DNS 接线 (docs/plan/archive/net-feature-alignment.md): 实机验证钩子 —— feature 门控,
    // KERNEL_FEATURES=dns-selftest 点亮 (仿 lockdep 诊断 feature 先例).
    // boot 完成后发一次真实查询并 printk; 成败均不阻断 boot (只观测).
    #[cfg(feature = "dns-selftest")]
    match dns_resolve("example.com") {
        Some(crate::privileged::net::iface_trait::IpAddr::V4(v4)) => crate::klog_info!(
            Net,
            "dns-selftest: example.com -> {}.{}.{}.{}",
            v4.0[0],
            v4.0[1],
            v4.0[2],
            v4.0[3]
        ),
        // V6 打印原始 16 字节 (诊断观测用, 非标准 IPv6 文本格式).
        Some(crate::privileged::net::iface_trait::IpAddr::V6(v6)) => {
            crate::klog_info!(Net, "dns-selftest: example.com -> {:?}", v6.0)
        }
        None => crate::klog_warn!(Net, "dns-selftest: example.com -> None"),
    }
}

/// `NetRx` softirq 处理程序 — 网络包接收延迟处理
///
/// 由网卡中断 ISR (经 `irq::net_irq_dispatch` 置位) 触发, 在中断退出前的
/// `do_softirq` 中执行: 轮询 smoltcp 栈完成收包与 DHCP 事件处理。
fn net_rx_softirq_handler() {
    // SAFETY: poll_network 内部对 NET_STATE 使用 try_lock (非阻塞), 在
    // 中断/软中断上下文安全; 若锁被普通上下文持有则直接返回, 不阻塞。
    unsafe {
        poll_network();
    }
}

/// `NetTx` softirq 处理程序 — 网络发送完成回收
fn net_tx_softirq_handler() {
    // 当前发送通过 smoltcp 直接完成, 无异步发送队列.
    // 此 handler 为多核 + DMA 完成中断模式预留.
}

// B04-09 优化 Step G: eg_net_start_dhcp / eg_net_static_ip 已移至 cmd.rs.

// ============================================================================
// 公共 API
// ============================================================================

// I-47: 槽位表容量 (每个槽位对应一个 smoltcp socket).
// 容量单源 = `privileged::net::slots::MAX_SLOTS` (阶段 4 起不再经全局编号规划派生).
const MAX_SM_FD: usize = crate::privileged::net::slots::MAX_SLOTS;
const TCP_BUF_SIZE: usize = 4096;
const UDP_BUF_SIZE: usize = 2048;
const UDP_META_COUNT: usize = 4;

// P-18: SmoltcpNetStack 专属槽位段已随「SocketHandle 单入口」改造退役,
// NetState 各表统一为紧凑 sm_socket 槽位空间 [0, MAX_SM_FD).
// 用户可见 fd 现由 `OpenFileTable` 统一分配, 槽位编号存于 `SocketFile`.
const TOTAL_SLOTS: usize = MAX_SM_FD;

// TD-05: 8 张 smoltcp 大表, 现已合并到 NetState 结构中 (由 NET_STATE IrqSpinLock 保护).
// 原 Align64 对齐优化已通过 NetState 内部字段布局保留.
// TCP buffer storage (per fd): 由 k_malloc 按需分配, close 时 k_free 归还.

// B04-09 优化 Step E: 查询/控制 API (is_network_*/get_*/NetStatus/trigger_init/
// shutdown_network/reset_network_state) 已移至 query.rs.

// ============================================================================
// SmoltcpNetStack 轮询桥接 safe API (init 模块顶层)
//
// P-18 后 socket 能力统一走 `functions::net::socket` (SocketHandle 域) →
// `sm_net_socket` → `sm_socket`; 本层只保留轮询/定时查询两个入口.
// ============================================================================

/// `SmoltcpNetStack::poll` 的 safe wrapper (W4.2.3.4).
///
/// 委托给 `raw::smoltcp_net_stack_poll`, 内部持有 `NET_LOCK` 并调用
/// smoltcp `Interface::poll` + `process_dhcp_events`.
#[must_use]
pub fn smoltcp_net_stack_poll() -> crate::privileged::net::iface_trait::PollOutcome {
    raw::smoltcp_net_stack_poll()
}

/// `SmoltcpNetStack::poll_at` 的 safe wrapper (S-3).
///
/// 读出 `poll_network` 本次登记的下次轮询截止期 (绝对单调毫秒, 由 smoltcp
/// `Interface::poll_at` 汇总). `None` = 协议栈无内部定时需求 (只由入向包与
/// tick 侧 poll 驱动), 与 smoltcp 的 `None` 语义一致.
#[must_use]
pub fn smoltcp_net_stack_poll_at_ms() -> Option<u64> {
    poll_timer::net_poll_deadline_ns().map(|ns| ns / 1_000_000)
}

// ============================================================================
// 特权子模块 (Framekernel raw): 集中 static mut 访问
// ============================================================================

pub(crate) mod raw;

// ============================================================================
// 单元测试
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::net::iface_trait::{
        IpAddr, Ipv4Addr as TraitIpv4Addr, NetEndpoint as TraitEndpoint,
    };
    use smoltcp::wire::IpAddress;

    /// W4.4: 验证 wire_to_smol / endpoint_to_smol 翻译不丢字段 (双栈).
    #[test]
    fn test_wire_translation_roundtrip() {
        let trait_addr = TraitIpv4Addr::new(192, 168, 1, 100);
        let smol = wire_to_smol(trait_addr.into_ip_addr());
        if let IpAddress::Ipv4(v4) = smol {
            assert_eq!(v4.octets(), [192, 168, 1, 100]);
        } else {
            panic!("expected IpAddress::Ipv4");
        }
        // endpoint 翻译: 验证 addr+port 双向不丢
        let ep = TraitEndpoint::new_v4(TraitIpv4Addr::new(10, 0, 2, 15), 8080);
        let ep_smol = endpoint_to_smol(ep);
        assert_eq!(ep_smol.port, 8080);
        if let IpAddress::Ipv4(v4) = ep_smol.addr {
            assert_eq!(v4.octets(), [10, 0, 2, 15]);
        } else {
            panic!("expected IpAddress::Ipv4");
        }
        // 反向翻译 (从 smoltcp 类型)
        let back = endpoint_from_smol(ep_smol);
        assert_eq!(back.port, 8080);
        assert_eq!(back.addr.as_v4().unwrap().octets(), [10, 0, 2, 15]);
    }

    /// W4.4: 验证 parse_endpoint_trait 解析后立即落入 trait 抽象类型 (双栈).
    #[test]
    fn test_parse_endpoint_trait_bridge() {
        // 构造一个 sockaddr_in 字节序列
        let mut buf = [0u8; 16];
        buf[0..2].copy_from_slice(&2u16.to_ne_bytes()); // AF_INET
        buf[2..4].copy_from_slice(&8080u16.to_be_bytes()); // port (big-endian)
        buf[4..8].copy_from_slice(&[192, 168, 1, 50]);
        // SAFETY: buf 完整 16 字节, 模拟 C sockaddr_in 布局
        let ep = unsafe { parse_endpoint_trait(buf.as_ptr()) }.unwrap();
        assert_eq!(ep.addr.as_v4().unwrap().octets(), [192, 168, 1, 50]);
        assert_eq!(ep.port, 8080);
    }

    #[test]
    fn test_initialization_state_machine() {
        assert_eq!(get_init_state(), InitState::Uninitialized);
        assert!(!is_network_initialized());

        // SAFETY: 单线程测试, `reset_network_state` 仅触达 `static mut` 单调状态
        unsafe {
            reset_network_state();
        }
        assert_eq!(get_init_state(), InitState::Uninitialized);
    }

    // ── D1.2 新增: parse_ipv4_literal / dns_resolve 纯逻辑测试 ──

    #[test]
    fn test_parse_ipv4_literal_valid() {
        assert_eq!(parse_ipv4_literal("0.0.0.0"), Some([0, 0, 0, 0]));
        assert_eq!(parse_ipv4_literal("10.0.2.15"), Some([10, 0, 2, 15]));
        assert_eq!(
            parse_ipv4_literal("255.255.255.255"),
            Some([255, 255, 255, 255])
        );
        assert_eq!(parse_ipv4_literal("127.0.0.1"), Some([127, 0, 0, 1]));
    }

    #[test]
    fn test_parse_ipv4_literal_invalid() {
        assert_eq!(parse_ipv4_literal(""), None);
        assert_eq!(parse_ipv4_literal("10"), None);
        assert_eq!(parse_ipv4_literal("10.0"), None);
        assert_eq!(parse_ipv4_literal("10.0.2"), None);
        assert_eq!(parse_ipv4_literal("10.0.2.15.1"), None);
        assert_eq!(parse_ipv4_literal("10.0.2.256"), None); // 越界
        assert_eq!(parse_ipv4_literal("10.0..15"), None);
        assert_eq!(parse_ipv4_literal("a.b.c.d"), None);
        assert_eq!(parse_ipv4_literal("10.0.2."), None);
        assert_eq!(parse_ipv4_literal(".10.0.2.15"), None);
        assert_eq!(parse_ipv4_literal("10.0.2.15 "), None); // 尾随空格
    }

    #[test]
    fn test_dns_resolve_static_hosts() {
        assert_eq!(
            dns_resolve("localhost"),
            Some(IpAddr::V4(TraitIpv4Addr([127, 0, 0, 1])))
        );
        assert_eq!(
            dns_resolve("LOCALHOST"),
            Some(IpAddr::V4(TraitIpv4Addr([127, 0, 0, 1])))
        ); // 大小写不敏感
        assert_eq!(
            dns_resolve("Router"),
            Some(IpAddr::V4(TraitIpv4Addr([10, 0, 2, 2])))
        );
        assert_eq!(
            dns_resolve("qemu-gateway"),
            Some(IpAddr::V4(TraitIpv4Addr([10, 0, 2, 2])))
        );
        assert_eq!(
            dns_resolve("edgine-gateway"),
            Some(IpAddr::V4(TraitIpv4Addr([10, 0, 2, 2])))
        );
    }

    #[test]
    fn test_dns_resolve_unknown_falls_back_to_ip_literal() {
        // 未知主机名直接走 IPv4 字面量路径
        assert_eq!(
            dns_resolve("8.8.8.8"),
            Some(IpAddr::V4(TraitIpv4Addr([8, 8, 8, 8])))
        );
        assert_eq!(
            dns_resolve("10.0.2.15"),
            Some(IpAddr::V4(TraitIpv4Addr([10, 0, 2, 15])))
        );
    }

    #[test]
    fn test_dns_resolve_returns_none_for_garbage() {
        assert_eq!(dns_resolve("nonexistent.example.com"), None);
        assert_eq!(dns_resolve(""), None);
        assert_eq!(dns_resolve("999.999.999.999"), None);
    }

    /// S2: host 侧 dns_query_net 短路护栏 —— NET_READY=false 时必须返 None
    /// 且不碰任何 socket (host 单测安全门槛, 契约见 dns.rs::dns_query_net).
    #[test]
    fn test_dns_query_net_host_short_circuit() {
        assert!(!crate::privileged::net::NET_READY.load(Ordering::Acquire));
        assert_eq!(dns_resolve("example.com"), None);
    }

    #[test]
    fn test_ipv4_from_atomic() {
        assert_eq!(ipv4_from_atomic(0), None);
        assert_eq!(ipv4_from_atomic(0x0A00020F), Some([10, 0, 2, 15]));
        assert_eq!(ipv4_from_atomic(0xFF000001), Some([255, 0, 0, 1]));
    }

    #[test]
    fn test_net_status_capture_initial_state() {
        // SAFETY: 单线程测试, reset 仅修改状态原子变量
        unsafe {
            reset_network_state();
        }
        let s = NetStatus::capture();
        assert_eq!(s.state, InitState::Uninitialized);
        assert_eq!(s.ipv4, None);
        assert_eq!(s.gateway, None);
        assert_eq!(s.dns, [None, None, None]);
        assert!(!s.dhcp_configured);
    }

    #[test]
    fn test_dns_servers_default_empty() {
        // SAFETY: 单线程测试, reset 仅修改状态原子变量
        unsafe {
            reset_network_state();
        }
        let dns = get_dns_servers();
        assert_eq!(dns, [None, None, None]);
    }
}
