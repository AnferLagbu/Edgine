#![deny(unsafe_code)]
//! Netfilter 包过滤框架 — functions 策略实现
//!
//! ## 归属重审 (P-05, 2026-12-04)
//!
//! DECISION-J 曾以"`sys_nf_*` 被 privileged syscall dispatch 直接调用"为由把
//! 本模块留在 privileged。本次重审按 Q1 复核: 规则匹配、链管理、钩子排序均为
//! 纯安全策略 (0 unsafe, 不碰硬件/MMU/中断), 且 `syscall` 分支本就可由
//! functions 层 `SyscallDispatch` 承接；调用位置不是归属理由。故整体迁回
//! functions；privileged 只保留 syscall 入口汇编与包路径机制。
//!
//! ## DP-3 生产接线 (2026-12-09)
//!
//! 设备层在 `EGDFNetDevice::receive` / `EGDFTxToken::consume` 调用
//! [`netfilter_packet_filter`]（经 privileged `packet_filter` 回调槽），把完整
//! 以太网帧解析成 [`NfPacketInfo`] 后依次走五个 hook 点:
//!
//! - 入向: `Prerouting` → 本机单播 `Input` / 其余 `Forward`；
//! - 出向: `Output` → `Postrouting`。
//!
//! `Forward` 在 0.1 只做判决观察：本内核没有 IP 转发数据面，`Accept` 的
//! 非本机帧仍由 smoltcp 丢弃。`Stolen` / `Queue` 没有用户态队列数据面，按丢弃
//! 折算，不静默放行。

#![deny(missing_docs)]

use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::string::String;
use alloc::vec::Vec;

use crate::privileged::net::packet_filter::{PacketDirection, PacketFilterFn, PacketVerdict};
use crate::privileged::sync::IrqSpinLock;
use crate::privileged::syscall::Errno;

// ============================================================================
// 常量
// ============================================================================

/// 最大规则数
pub const MAX_RULES: usize = 64;

/// 最大钩子回调数 (每个钩子点)
pub const MAX_HOOKS_PER_POINT: usize = 8;

/// 单网卡在规则信息里的合成接口索引（0.1 只有一张网卡）。
const SYNTHETIC_IFINDEX: u32 = 1;

/// IPv6 扩展头最多跳过层数；超过即视为不可解析（L4 端口记 0）。
const MAX_IPV6_EXT_HEADERS: u8 = 8;

// ============================================================================
// 钩子点
// ============================================================================

/// netfilter 钩子点 — 报文流经协议栈时触发回调的五个位置
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum NfHook {
    /// 进入本机路由决策之前.
    Prerouting = 0,
    /// 报文目的地为本机, 交付上层协议之前.
    Input = 1,
    /// 报文经本机转发 (目的非本机).
    Forward = 2,
    /// 本机发出的报文进入协议栈之前.
    Output = 3,
    /// 报文即将离开本机网卡之前.
    Postrouting = 4,
}

impl NfHook {
    /// 按数值解析钩子点, 非法值返回 `None`.
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Prerouting),
            1 => Some(Self::Input),
            2 => Some(Self::Forward),
            3 => Some(Self::Output),
            4 => Some(Self::Postrouting),
            _ => None,
        }
    }

    /// 钩子点总数.
    pub const COUNT: usize = 5;
}

// ============================================================================
// 判定结果
// ============================================================================

/// netfilter 判定结果 — 钩子回调/规则对报文的处置动作
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
pub enum NfVerdict {
    /// 放行报文, 继续后续处理.
    Accept = 0,
    /// 丢弃报文.
    Drop = 1,
    /// 报文已被处理方接管 (如用户态队列), 协议栈不再处理.
    Stolen = 2,
    /// 报文排队等待异步处理.
    Queue = 3,
}

impl NfVerdict {
    /// 按数值解析判定结果, 非法值返回 `None`.
    #[must_use]
    pub fn from_i32(v: i32) -> Option<Self> {
        match v {
            0 => Some(Self::Accept),
            1 => Some(Self::Drop),
            2 => Some(Self::Stolen),
            3 => Some(Self::Queue),
            _ => None,
        }
    }
}

// ============================================================================
// 地址与包信息
// ============================================================================

/// netfilter 地址 — 双栈报文元信息里的 IPv4/IPv6 地址.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NfAddr {
    /// IPv4 地址（网络序字节）.
    V4([u8; 4]),
    /// IPv6 地址（网络序字节）.
    V6([u8; 16]),
}

impl NfAddr {
    /// 返回 IPv4 地址；非 IPv4 返回 `None`.
    #[must_use]
    pub fn as_v4(&self) -> Option<[u8; 4]> {
        match self {
            Self::V4(v) => Some(*v),
            Self::V6(_) => None,
        }
    }

    /// 返回 IPv6 地址；非 IPv6 返回 `None`.
    #[must_use]
    pub fn as_v6(&self) -> Option<[u8; 16]> {
        match self {
            Self::V4(_) => None,
            Self::V6(v) => Some(*v),
        }
    }
}

/// netfilter CIDR — 双栈前缀（网络地址 + 前缀长度）.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NfCidr {
    /// IPv4 CIDR.
    V4([u8; 4], u8),
    /// IPv6 CIDR.
    V6([u8; 16], u8),
}

impl NfCidr {
    /// 判断地址是否落在本前缀内；地址族不匹配返回 `false`.
    #[must_use]
    pub fn matches(&self, addr: &NfAddr) -> bool {
        match (self, addr) {
            (Self::V4(net, prefix), NfAddr::V4(addr)) => cidr_match_bytes(net, *prefix, addr, 32),
            (Self::V6(net, prefix), NfAddr::V6(addr)) => cidr_match_bytes(net, *prefix, addr, 128),
            _ => false,
        }
    }
}

/// 报文元信息 — 供 netfilter 规则匹配使用的五元组与接口索引
#[derive(Debug, Clone)]
pub struct NfPacketInfo {
    /// 源 IP 地址 (网络序字节).
    pub src_ip: NfAddr,
    /// 目的 IP 地址 (网络序字节).
    pub dst_ip: NfAddr,
    /// 源端口 (0 表示非 TCP/UDP 报文或非首片).
    pub src_port: u16,
    /// 目的端口 (0 表示非 TCP/UDP 报文或非首片).
    pub dst_port: u16,
    /// IP 协议号 (如 6 = TCP, 17 = UDP).
    pub protocol: u8,
    /// 是否为 IP 分片（IPv4 MF/offset 或 IPv6 Fragment）.
    pub fragment: bool,
    /// 入接口索引, 本机发出的报文为 `None`.
    pub in_ifindex: Option<u32>,
    /// 出接口索引, 交付本机的报文为 `None`.
    pub out_ifindex: Option<u32>,
}

// ============================================================================
// 过滤规则
// ============================================================================

/// netfilter 过滤规则 — 按 CIDR/端口/协议匹配报文, 并给出判定与优先级
#[derive(Debug, Clone)]
pub struct NfRule {
    /// 规则名, 同一钩子点内用于删除与查重.
    pub name: String,
    /// 源地址 CIDR, `None` 表示不限.
    pub src_cidr: Option<NfCidr>,
    /// 目的地址 CIDR, `None` 表示不限.
    pub dst_cidr: Option<NfCidr>,
    /// 源端口闭区间, `None` 表示不限.
    pub src_port_range: Option<(u16, u16)>,
    /// 目的端口闭区间, `None` 表示不限.
    pub dst_port_range: Option<(u16, u16)>,
    /// 匹配的 IP 协议号, `None` 表示不限.
    pub protocol: Option<u8>,
    /// 命中本规则时的判定动作.
    pub verdict: NfVerdict,
    /// 优先级, 数值越小越先匹配.
    pub priority: i32,
}

impl NfRule {
    /// 判断报文是否命中本规则 (所有已设置的匹配条件取与).
    #[must_use]
    pub fn matches(&self, pkt: &NfPacketInfo) -> bool {
        if let Some(cidr) = &self.src_cidr
            && !cidr.matches(&pkt.src_ip)
        {
            return false;
        }
        if let Some(cidr) = &self.dst_cidr
            && !cidr.matches(&pkt.dst_ip)
        {
            return false;
        }
        if let Some((lo, hi)) = self.src_port_range
            && (pkt.src_port < lo || pkt.src_port > hi)
        {
            return false;
        }
        if let Some((lo, hi)) = self.dst_port_range
            && (pkt.dst_port < lo || pkt.dst_port > hi)
        {
            return false;
        }
        if let Some(proto) = self.protocol
            && pkt.protocol != proto
        {
            return false;
        }
        true
    }
}

fn cidr_match_bytes(net: &[u8], prefix_len: u8, addr: &[u8], width: u32) -> bool {
    if u32::from(prefix_len) > width {
        return false;
    }
    let full = usize::from(prefix_len / 8);
    let rem = prefix_len % 8;
    if net.get(..full) != addr.get(..full) {
        return false;
    }
    if rem == 0 {
        return true;
    }
    let mask = 0xFFu8 << (8 - rem);
    match (net.get(full), addr.get(full)) {
        (Some(n), Some(a)) => (*n & mask) == (*a & mask),
        _ => false,
    }
}

// ============================================================================
// 钩子回调
// ============================================================================

/// netfilter 钩子回调函数指针 — 接收钩子点与报文信息, 返回判定结果
pub type NfHookFn = fn(NfHook, &NfPacketInfo) -> NfVerdict;

struct NfHookEntry {
    priority: i32,
    callback: NfHookFn,
}

// ============================================================================
// 全局状态
// ============================================================================

struct NfChain {
    rules: Vec<NfRule>,
    hooks: Vec<NfHookEntry>,
}

struct NfState {
    chains: [NfChain; NfHook::COUNT],
    hook_counts: [AtomicUsize; NfHook::COUNT],
}

static NF_STATE: IrqSpinLock<NfState> = IrqSpinLock::new(NfState {
    chains: [
        NfChain {
            rules: Vec::new(),
            hooks: Vec::new(),
        },
        NfChain {
            rules: Vec::new(),
            hooks: Vec::new(),
        },
        NfChain {
            rules: Vec::new(),
            hooks: Vec::new(),
        },
        NfChain {
            rules: Vec::new(),
            hooks: Vec::new(),
        },
        NfChain {
            rules: Vec::new(),
            hooks: Vec::new(),
        },
    ],
    hook_counts: [
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
        AtomicUsize::new(0),
    ],
});

/// 已安装规则 + 钩子总数（无锁快路径；只用于"是否值得解析报文"）。
static ACTIVE_BINDINGS: AtomicUsize = AtomicUsize::new(0);

/// 规则名序号（避免用 `nf_hook_count` 生成重名）。
static NEXT_RULE_ID: AtomicUsize = AtomicUsize::new(0);

// ============================================================================
// 核心 API
// ============================================================================

/// 添加一条 netfilter 规则到指定 hook 点
///
/// 规则按 `priority` 升序插入, 供后续报文匹配使用。
///
/// # Errors
///
/// 当规则数量已达 `MAX_RULES` 上限时返回 `Err(-EINVAL)` (错误码 -22)。
pub fn nf_add_rule(hook: NfHook, rule: NfRule) -> Result<(), i32> {
    let mut state = NF_STATE.lock();
    let idx = hook as usize;
    let chain = &mut state.chains[idx];

    if chain.rules.len() >= MAX_RULES {
        return Err(-(22i32));
    }

    chain.rules.push(rule);
    chain.rules.sort_by_key(|r| r.priority);
    ACTIVE_BINDINGS.fetch_add(1, Ordering::Release);
    Ok(())
}

/// 删除指定 hook 点上指定名称的 netfilter 规则
///
/// # Errors
///
/// 当链中不存在名为 `name` 的规则时返回 `Err(-ENOENT)` (错误码 -2)。
pub fn nf_del_rule(hook: NfHook, name: &str) -> Result<(), i32> {
    let mut state = NF_STATE.lock();
    let idx = hook as usize;
    let chain = &mut state.chains[idx];

    let pos = chain.rules.iter().position(|r| r.name == name);
    match pos {
        Some(i) => {
            chain.rules.remove(i);
            ACTIVE_BINDINGS.fetch_sub(1, Ordering::Release);
            Ok(())
        }
        None => Err(-(2i32)),
    }
}

/// 在指定 hook 点注册一个回调函数 (按 priority 升序执行)
///
/// # Errors
///
/// 当该 hook 点注册的回调数量已达 `MAX_HOOKS_PER_POINT` 上限时返回 `Err(-ENOMEM)` (错误码 -12)。
pub fn nf_register_hook(hook: NfHook, priority: i32, callback: NfHookFn) -> Result<(), i32> {
    let mut state = NF_STATE.lock();
    let idx = hook as usize;
    let chain = &mut state.chains[idx];

    if chain.hooks.len() >= MAX_HOOKS_PER_POINT {
        return Err(-(12i32));
    }

    chain.hooks.push(NfHookEntry { priority, callback });
    chain.hooks.sort_by_key(|h| h.priority);
    ACTIVE_BINDINGS.fetch_add(1, Ordering::Release);
    Ok(())
}

/// 从指定 hook 点注销一个已注册的回调函数
///
/// # Errors
///
/// 当该 hook 点上不存在与 `callback` 函数指针匹配的回调时返回 `Err(-ENOENT)` (错误码 -2)。
pub fn nf_unregister_hook(hook: NfHook, callback: NfHookFn) -> Result<(), i32> {
    let mut state = NF_STATE.lock();
    let idx = hook as usize;
    let chain = &mut state.chains[idx];

    let pos = chain
        .hooks
        .iter()
        .position(|h| h.callback as usize == callback as usize);
    match pos {
        Some(i) => {
            chain.hooks.remove(i);
            ACTIVE_BINDINGS.fetch_sub(1, Ordering::Release);
            Ok(())
        }
        None => Err(-(2i32)),
    }
}

/// 在指定 hook 点判定报文 — 依次执行钩子回调与规则匹配
///
/// 钩子按 priority 升序执行, 任一回调返回非 `Accept` 即短路返回该判定;
/// 全部回调通过后再按 priority 升序匹配规则, 命中即返回其判定; 无命中返回 `Accept`。
pub fn nf_hook(hook: NfHook, pkt: &NfPacketInfo) -> NfVerdict {
    let idx = hook as usize;
    let state = NF_STATE.lock();

    state.hook_counts[idx].fetch_add(1, Ordering::Relaxed);

    let chain = &state.chains[idx];

    for entry in &chain.hooks {
        let verdict = (entry.callback)(hook, pkt);
        if verdict != NfVerdict::Accept {
            return verdict;
        }
    }

    for rule in &chain.rules {
        if rule.matches(pkt) {
            return rule.verdict;
        }
    }

    NfVerdict::Accept
}

/// 查询指定 hook 点累计的报文判定调用次数
pub fn nf_hook_count(hook: NfHook) -> usize {
    let state = NF_STATE.lock();
    state.hook_counts[hook as usize].load(Ordering::Relaxed)
}

/// 返回指定 hook 点当前的规则列表 (副本)
pub fn nf_list_rules(hook: NfHook) -> Vec<NfRule> {
    let state = NF_STATE.lock();
    state.chains[hook as usize].rules.clone()
}

/// 是否已安装任何规则或钩子（无锁快路径）。
#[must_use]
pub fn nf_active() -> bool {
    ACTIVE_BINDINGS.load(Ordering::Acquire) != 0
}

// ============================================================================
// 安全封装 API (保持原有调用方兼容)
// ============================================================================

/// 兼容旧调用方的 `add_rule` 封装, 委托给 [`nf_add_rule`]
///
/// # Errors
///
/// 当规则数量已达上限时返回 `Err(-EINVAL)` (错误码 -22)。
pub fn add_rule(hook: NfHook, rule: NfRule) -> Result<(), i32> {
    nf_add_rule(hook, rule)
}

/// 兼容旧调用方的 `del_rule` 封装, 委托给 [`nf_del_rule`]
///
/// # Errors
///
/// 当指定名称的规则不存在时返回 `Err(-ENOENT)` (错误码 -2)。
pub fn del_rule(hook: NfHook, name: &str) -> Result<(), i32> {
    nf_del_rule(hook, name)
}

/// 兼容旧调用方的 `register_hook` 封装, 委托给 [`nf_register_hook`]
///
/// # Errors
///
/// 当 hook 点回调数量已达上限时返回 `Err(-ENOMEM)` (错误码 -12)。
pub fn register_hook(hook: NfHook, priority: i32, callback: NfHookFn) -> Result<(), i32> {
    nf_register_hook(hook, priority, callback)
}

/// 兼容旧调用方的 `unregister_hook` 封装, 委托给 [`nf_unregister_hook`]
///
/// # Errors
///
/// 当 hook 点上不存在匹配的回调时返回 `Err(-ENOENT)` (错误码 -2)。
pub fn unregister_hook(hook: NfHook, callback: NfHookFn) -> Result<(), i32> {
    nf_unregister_hook(hook, callback)
}

/// 兼容旧调用方的 `hook` 封装, 委托给 [`nf_hook`]
#[must_use]
pub fn hook(hook: NfHook, pkt: &NfPacketInfo) -> NfVerdict {
    nf_hook(hook, pkt)
}

/// 兼容旧调用方的 `hook_count` 封装, 委托给 [`nf_hook_count`]
#[must_use]
pub fn hook_count(hook: NfHook) -> usize {
    nf_hook_count(hook)
}

/// 兼容旧调用方的 `list_rules` 封装, 委托给 [`nf_list_rules`]
#[must_use]
pub fn list_rules(hook: NfHook) -> Vec<NfRule> {
    nf_list_rules(hook)
}

// ============================================================================
// 数据面: 以太网帧解析 + 五钩子判决
// ============================================================================

/// 设备层过滤回调（注册到 privileged `packet_filter` 槽）。
///
/// 解析失败（非 IP、截断、扩展头过深）一律放行：netfilter 不能把"看不懂"
/// 变成"静默丢包"，否则 ARP/DHCP/畸形帧会表现成网络随机不可达。
#[must_use]
pub fn netfilter_packet_filter(direction: PacketDirection, frame: &[u8]) -> PacketVerdict {
    if !nf_active() {
        return PacketVerdict::Accept;
    }
    let Some(pkt) = parse_frame(direction, frame) else {
        return PacketVerdict::Accept;
    };

    let mut verdict = nf_hook(NfHook::Prerouting, &pkt);
    if verdict != NfVerdict::Accept {
        return fold_verdict(verdict);
    }

    if direction == PacketDirection::Inbound {
        let local = dst_is_local(&pkt.dst_ip);
        let hook = if local {
            NfHook::Input
        } else {
            NfHook::Forward
        };
        verdict = nf_hook(hook, &pkt);
        // SIMPLIFIED: 0.1 无 IP 转发数据面（无路由转发、TTL 递减、L2 重写）；
        //   Forward 的 Accept 仅表示策略不拦，帧仍交给 smoltcp，由协议栈因
        //   目的非本机而丢弃；何时扩展 = 实现路由器角色 / 多网卡转发时。
        //   影响面 = 需要真正转发的部署不能把本内核当中转节点。
        return fold_verdict(verdict);
    }

    verdict = nf_hook(NfHook::Output, &pkt);
    if verdict != NfVerdict::Accept {
        return fold_verdict(verdict);
    }
    verdict = nf_hook(NfHook::Postrouting, &pkt);
    fold_verdict(verdict)
}

fn fold_verdict(verdict: NfVerdict) -> PacketVerdict {
    if verdict == NfVerdict::Accept {
        PacketVerdict::Accept
    } else {
        // Stolen/Queue 需要用户态队列或接管数据面；0.1 没有，按丢弃折算，
        // 不把"没人接"伪装成"已放行"。
        PacketVerdict::Drop
    }
}

fn dst_is_local(dst: &NfAddr) -> bool {
    match dst {
        NfAddr::V4(addr) => {
            // 未配置 IPv4 时（DHCP 前）全部按本机处理：此时没有可转发身份，
            // 把 DHCP OFFER/ACK 判成 Forward 会让网络永远起不来。
            let Some(local) = local_ipv4() else {
                return true;
            };
            // 广播/受限广播/多播均按本机投递处理（DHCP、ARP 邻居发现依赖）。
            *addr == local
                || *addr == [255, 255, 255, 255]
                || *addr == [0, 0, 0, 0]
                || (addr[0] & 0xF0) == 0xE0
        }
        NfAddr::V6(_) => {
            // SIMPLIFIED: 0.1 没有本地 IPv6 地址的无锁快照（地址在 NET_STATE
            //   锁内，设备过滤路径已持 NET_STATE，不能回锁查询），IPv6 一律按
            //   本机处理，Input 规则生效，Forward v6 规则暂不触发，非本机帧由
            //   smoltcp 丢弃；影响面 = IPv6 转发策略当前不可表达；何时扩展 =
            //   地址变更时维护无锁 IPv6 快照。
            true
        }
    }
}

fn local_ipv4() -> Option<[u8; 4]> {
    crate::privileged::net::api::current_ipv4_address()
}

fn parse_frame(direction: PacketDirection, frame: &[u8]) -> Option<NfPacketInfo> {
    let (ethertype, l3) = parse_ethernet(frame)?;
    let mut pkt = match ethertype {
        0x0800 => parse_ipv4(l3)?,
        0x86DD => parse_ipv6(l3)?,
        _ => return None,
    };
    match direction {
        PacketDirection::Inbound => {
            pkt.in_ifindex = Some(SYNTHETIC_IFINDEX);
            pkt.out_ifindex = None;
        }
        PacketDirection::Outbound => {
            pkt.in_ifindex = None;
            pkt.out_ifindex = Some(SYNTHETIC_IFINDEX);
        }
    }
    Some(pkt)
}

fn parse_ethernet(frame: &[u8]) -> Option<(u16, &[u8])> {
    if frame.len() < 14 {
        return None;
    }
    let mut ethertype = u16::from_be_bytes([frame[12], frame[13]]);
    let mut offset = 14usize;
    // 802.1Q / QinQ：跳过 VLAN 标签，取最内层 EtherType。
    while ethertype == 0x8100 || ethertype == 0x88A8 {
        if frame.len() < offset + 4 {
            return None;
        }
        ethertype = u16::from_be_bytes([frame[offset + 2], frame[offset + 3]]);
        offset += 4;
    }
    frame.get(offset..).map(|payload| (ethertype, payload))
}

fn parse_ipv4(payload: &[u8]) -> Option<NfPacketInfo> {
    if payload.len() < 20 {
        return None;
    }
    let version_ihl = payload[0];
    if version_ihl >> 4 != 4 {
        return None;
    }
    let ihl = usize::from(version_ihl & 0x0F) * 4;
    if ihl < 20 || payload.len() < ihl {
        return None;
    }
    let total_len = usize::from(u16::from_be_bytes([payload[2], payload[3]]));
    if total_len < ihl || total_len > payload.len() {
        return None;
    }
    let protocol = payload[9];
    let src = [payload[12], payload[13], payload[14], payload[15]];
    let dst = [payload[16], payload[17], payload[18], payload[19]];
    let frag_field = u16::from_be_bytes([payload[6], payload[7]]);
    let more_frags = (frag_field & 0x2000) != 0;
    let frag_offset = frag_field & 0x1FFF;
    let fragment = more_frags || frag_offset != 0;

    let (src_port, dst_port) = if frag_offset == 0 {
        parse_l4_ports(protocol, &payload[ihl..total_len])
    } else {
        (0, 0)
    };

    Some(NfPacketInfo {
        src_ip: NfAddr::V4(src),
        dst_ip: NfAddr::V4(dst),
        src_port,
        dst_port,
        protocol,
        fragment,
        in_ifindex: None,
        out_ifindex: None,
    })
}

fn parse_ipv6(payload: &[u8]) -> Option<NfPacketInfo> {
    if payload.len() < 40 || payload[0] >> 4 != 6 {
        return None;
    }
    let payload_len = usize::from(u16::from_be_bytes([payload[4], payload[5]]));
    let end = 40usize.checked_add(payload_len)?;
    if end > payload.len() {
        return None;
    }
    let mut next = payload[6];
    let mut offset = 40usize;
    let mut fragment = false;
    let mut non_first_fragment = false;

    // 跳过常见扩展头：Hop-by-Hop(0)/Routing(43)/Fragment(44)/DestOpts(60)/AH(51)。
    for _ in 0..MAX_IPV6_EXT_HEADERS {
        match next {
            0 | 43 | 60 => {
                if end < offset + 8 {
                    return None;
                }
                let hdr_len = (usize::from(payload[offset + 1]) + 1) * 8;
                next = payload[offset];
                offset = offset.checked_add(hdr_len)?;
            }
            51 => {
                if end < offset + 8 {
                    return None;
                }
                let hdr_len = (usize::from(payload[offset + 1]) + 2) * 4;
                next = payload[offset];
                offset = offset.checked_add(hdr_len)?;
            }
            44 => {
                if end < offset + 8 {
                    return None;
                }
                fragment = true;
                // Fragment Offset 高 13 位；非 0 = 非首片，不能取 L4 端口。
                let frag_off =
                    (u16::from_be_bytes([payload[offset + 2], payload[offset + 3]]) & 0xFFF8) >> 3;
                non_first_fragment = frag_off != 0;
                next = payload[offset];
                offset = offset.checked_add(8)?;
            }
            _ => break,
        }
        if offset > end {
            return None;
        }
    }

    let (src_port, dst_port) = if non_first_fragment {
        (0, 0)
    } else {
        parse_l4_ports(next, payload.get(offset..end)?)
    };

    let src = payload[8..24].try_into().ok()?;
    let dst = payload[24..40].try_into().ok()?;
    Some(NfPacketInfo {
        src_ip: NfAddr::V6(src),
        dst_ip: NfAddr::V6(dst),
        src_port,
        dst_port,
        protocol: next,
        fragment,
        in_ifindex: None,
        out_ifindex: None,
    })
}

fn parse_l4_ports(protocol: u8, payload: &[u8]) -> (u16, u16) {
    if !matches!(protocol, 6 | 17) || payload.len() < 4 {
        return (0, 0);
    }
    (
        u16::from_be_bytes([payload[0], payload[1]]),
        u16::from_be_bytes([payload[2], payload[3]]),
    )
}

/// 注册到 privileged 设备路径的回调（类型别名用于编译期签名校验）。
#[must_use]
pub fn packet_filter_fn() -> PacketFilterFn {
    netfilter_packet_filter
}

// ============================================================================
// Syscall 接口
// ============================================================================

/// `sys_nf_add_rule` — 从 u64 syscall 参数构造并添加一条 IPv4 netfilter 规则
///
/// 当 hook 或 verdict 非法时返回 `-EINVAL`; 成功返回 0, 规则数量达上限时返回对应内核错误码。
#[must_use]
pub fn sys_nf_add_rule(
    hook: u64,
    src_ip: u64,
    src_prefix: u64,
    dst_ip: u64,
    dst_prefix: u64,
    verdict: u64,
) -> i64 {
    let Some(hook) = NfHook::from_u8(crate::privileged::glue::low_u8_from_u64(hook)) else {
        return -(Errno::Einval as i64);
    };

    let Some(vf) = NfVerdict::from_i32(crate::privileged::glue::low_i32_from_u64(verdict)) else {
        return -(Errno::Einval as i64);
    };

    let src_prefix = crate::privileged::glue::low_u8_from_u64(src_prefix);
    let dst_prefix = crate::privileged::glue::low_u8_from_u64(dst_prefix);
    if src_prefix > 32 || dst_prefix > 32 {
        return -(Errno::Einval as i64);
    }

    let rule = NfRule {
        name: alloc::format!("rule_{}", NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed)),
        src_cidr: if src_prefix > 0 {
            Some(NfCidr::V4(
                crate::privileged::glue::low_u32_from_u64(src_ip).to_be_bytes(),
                src_prefix,
            ))
        } else {
            None
        },
        dst_cidr: if dst_prefix > 0 {
            Some(NfCidr::V4(
                crate::privileged::glue::low_u32_from_u64(dst_ip).to_be_bytes(),
                dst_prefix,
            ))
        } else {
            None
        },
        src_port_range: None,
        dst_port_range: None,
        protocol: None,
        verdict: vf,
        priority: 100,
    };

    match nf_add_rule(hook, rule) {
        Ok(()) => 0,
        Err(e) => i64::from(e),
    }
}

/// `sys_nf_del_rule` — 按 hook 与规则序号删除 IPv4 netfilter 规则
///
/// 当 hook 非法时返回 `-EINVAL`; 成功返回 0, 规则不存在时返回 `-ENOENT`。
#[must_use]
pub fn sys_nf_del_rule(hook: u64, rule_index: u64) -> i64 {
    let Some(hook) = NfHook::from_u8(crate::privileged::glue::low_u8_from_u64(hook)) else {
        return -(Errno::Einval as i64);
    };

    let name = alloc::format!("rule_{rule_index}");
    match nf_del_rule(hook, &name) {
        Ok(()) => 0,
        Err(e) => i64::from(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4_packet() -> NfPacketInfo {
        NfPacketInfo {
            src_ip: NfAddr::V4([10, 0, 2, 15]),
            dst_ip: NfAddr::V4([10, 0, 2, 3]),
            src_port: 40000,
            dst_port: 53,
            protocol: 17,
            fragment: false,
            in_ifindex: Some(1),
            out_ifindex: None,
        }
    }

    fn v6_packet() -> NfPacketInfo {
        NfPacketInfo {
            src_ip: NfAddr::V6([0x20, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
            dst_ip: NfAddr::V6([0x20, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]),
            src_port: 443,
            dst_port: 80,
            protocol: 6,
            fragment: false,
            in_ifindex: Some(1),
            out_ifindex: None,
        }
    }

    #[test]
    fn test_rule_matches_all_constraints() {
        let rule = NfRule {
            name: "dns".into(),
            src_cidr: Some(NfCidr::V4([10, 0, 2, 0], 24)),
            dst_cidr: Some(NfCidr::V4([10, 0, 2, 3], 32)),
            src_port_range: Some((1024, 65535)),
            dst_port_range: Some((53, 53)),
            protocol: Some(17),
            verdict: NfVerdict::Accept,
            priority: 10,
        };
        assert!(rule.matches(&v4_packet()));
    }

    #[test]
    fn test_rule_rejects_out_of_range_port() {
        let rule = NfRule {
            name: "web".into(),
            src_cidr: None,
            dst_cidr: None,
            src_port_range: None,
            dst_port_range: Some((80, 80)),
            protocol: Some(6),
            verdict: NfVerdict::Drop,
            priority: 10,
        };
        assert!(!rule.matches(&v4_packet()));
    }

    #[test]
    fn test_v6_cidr_matches_and_family_mismatch() {
        let v6 = NfRule {
            name: "v6".into(),
            src_cidr: Some(NfCidr::V6(
                [0x20, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
                64,
            )),
            dst_cidr: None,
            src_port_range: None,
            dst_port_range: None,
            protocol: Some(6),
            verdict: NfVerdict::Drop,
            priority: 10,
        };
        assert!(v6.matches(&v6_packet()));
        assert!(!v6.matches(&v4_packet()));

        let v4 = NfRule {
            name: "v4".into(),
            src_cidr: Some(NfCidr::V4([10, 0, 0, 0], 8)),
            dst_cidr: None,
            src_port_range: None,
            dst_port_range: None,
            protocol: None,
            verdict: NfVerdict::Drop,
            priority: 10,
        };
        assert!(v4.matches(&v4_packet()));
        assert!(!v4.matches(&v6_packet()));
    }

    #[test]
    fn test_cidr_prefix_boundaries() {
        assert!(NfCidr::V4([10, 0, 0, 0], 0).matches(&NfAddr::V4([10, 0, 2, 15])));
        assert!(NfCidr::V4([10, 0, 2, 15], 32).matches(&NfAddr::V4([10, 0, 2, 15])));
        assert!(!NfCidr::V4([10, 0, 2, 0], 32).matches(&NfAddr::V4([10, 0, 2, 15])));
        assert!(!NfCidr::V4([0; 4], 33).matches(&NfAddr::V4([0; 4])));
    }

    #[test]
    fn test_hook_and_verdict_from_u8_boundaries() {
        assert_eq!(NfHook::from_u8(0), Some(NfHook::Prerouting));
        assert_eq!(NfHook::from_u8(4), Some(NfHook::Postrouting));
        assert_eq!(NfHook::from_u8(5), None);
        assert_eq!(NfVerdict::from_i32(3), Some(NfVerdict::Queue));
        assert_eq!(NfVerdict::from_i32(4), None);
    }

    #[test]
    fn test_parse_ipv4_tcp_frame() {
        let mut frame = alloc::vec![0u8; 14 + 20 + 20];
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        frame[14] = 0x45;
        frame[16..18].copy_from_slice(&40u16.to_be_bytes());
        frame[23] = 6;
        frame[26..30].copy_from_slice(&[10, 0, 2, 15]);
        frame[30..34].copy_from_slice(&[10, 0, 2, 3]);
        frame[34..36].copy_from_slice(&40000u16.to_be_bytes());
        frame[36..38].copy_from_slice(&80u16.to_be_bytes());
        let pkt = parse_frame(PacketDirection::Inbound, &frame).unwrap();
        assert_eq!(pkt.src_ip, NfAddr::V4([10, 0, 2, 15]));
        assert_eq!(pkt.dst_ip, NfAddr::V4([10, 0, 2, 3]));
        assert_eq!(pkt.protocol, 6);
        assert_eq!(pkt.dst_port, 80);
        assert!(!pkt.fragment);
        assert_eq!(pkt.in_ifindex, Some(1));
    }

    #[test]
    fn test_parse_ipv6_tcp_frame() {
        let mut frame = alloc::vec![0u8; 14 + 40 + 20];
        frame[12..14].copy_from_slice(&0x86DDu16.to_be_bytes());
        frame[14] = 0x60;
        frame[18..20].copy_from_slice(&20u16.to_be_bytes());
        frame[20] = 6;
        frame[22..38].copy_from_slice(&[0x20, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
        frame[38..54].copy_from_slice(&[0x20, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
        frame[54..56].copy_from_slice(&443u16.to_be_bytes());
        frame[56..58].copy_from_slice(&80u16.to_be_bytes());
        let pkt = parse_frame(PacketDirection::Inbound, &frame).unwrap();
        assert_eq!(pkt.protocol, 6);
        assert_eq!(pkt.src_port, 443);
        assert_eq!(pkt.dst_port, 80);
    }

    #[test]
    fn test_parse_ipv4_non_first_fragment_has_no_ports() {
        let mut frame = alloc::vec![0u8; 14 + 20 + 8];
        frame[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        frame[14] = 0x45;
        frame[16..18].copy_from_slice(&28u16.to_be_bytes());
        frame[23] = 17;
        frame[20..22].copy_from_slice(&0x0001u16.to_be_bytes());
        assert!(parse_frame(PacketDirection::Inbound, &frame).is_some());
        // 非首片 offset != 0：端口为 0，fragment=true。
        let pkt = parse_frame(PacketDirection::Inbound, &frame).unwrap();
        assert!(pkt.fragment);
        assert_eq!(pkt.src_port, 0);
        assert_eq!(pkt.dst_port, 0);
    }

    #[test]
    fn test_parse_rejects_truncated_and_non_ip() {
        assert!(parse_frame(PacketDirection::Inbound, &[0u8; 13]).is_none());
        let mut arp = alloc::vec![0u8; 42];
        arp[12..14].copy_from_slice(&0x0806u16.to_be_bytes());
        assert!(parse_frame(PacketDirection::Inbound, &arp).is_none());
        let mut bad_ipv4 = alloc::vec![0u8; 34];
        bad_ipv4[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        bad_ipv4[14] = 0x45;
        bad_ipv4[16..18].copy_from_slice(&40u16.to_be_bytes());
        assert!(parse_frame(PacketDirection::Inbound, &bad_ipv4).is_none());
    }

    #[test]
    fn test_parse_vlan_frame() {
        let mut frame = alloc::vec![0u8; 18 + 20];
        frame[12..14].copy_from_slice(&0x8100u16.to_be_bytes());
        frame[16..18].copy_from_slice(&0x0800u16.to_be_bytes());
        frame[18] = 0x45;
        frame[20..22].copy_from_slice(&20u16.to_be_bytes());
        frame[27] = 17;
        let pkt = parse_frame(PacketDirection::Inbound, &frame).unwrap();
        assert_eq!(pkt.protocol, 17);
    }

    #[test]
    fn test_ipv6_destination_is_treated_as_local() {
        // 无 IPv6 本地地址快照时，普通全球单播也必须走 Input，避免把本机
        // 收到的报文误判成 Forward 导致 Input v6 规则失效。
        assert!(dst_is_local(&NfAddr::V6([
            0x20, 0x01, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1
        ])));
    }
}
