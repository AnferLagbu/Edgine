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

#![deny(missing_docs)]

use core::sync::atomic::{AtomicUsize, Ordering};

use alloc::string::String;
use alloc::vec::Vec;

use crate::privileged::sync::IrqSpinLock;
use crate::privileged::syscall::Errno;

// ============================================================================
// 常量
// ============================================================================

/// 最大规则数
pub const MAX_RULES: usize = 64;

/// 最大钩子回调数 (每个钩子点)
pub const MAX_HOOKS_PER_POINT: usize = 8;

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
// 包信息
// ============================================================================

/// 报文元信息 — 供 netfilter 规则匹配使用的五元组与接口索引
#[derive(Debug, Clone)]
pub struct NfPacketInfo {
    /// 源 IPv4 地址 (网络序字节).
    pub src_ip: [u8; 4],
    /// 目的 IPv4 地址 (网络序字节).
    pub dst_ip: [u8; 4],
    /// 源端口 (0 表示非 TCP/UDP 报文).
    pub src_port: u16,
    /// 目的端口 (0 表示非 TCP/UDP 报文).
    pub dst_port: u16,
    /// IP 协议号 (如 6 = TCP, 17 = UDP).
    pub protocol: u8,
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
    /// 源地址 CIDR (网络地址 + 前缀长度), `None` 表示不限.
    pub src_cidr: Option<([u8; 4], u8)>,
    /// 目的地址 CIDR (网络地址 + 前缀长度), `None` 表示不限.
    pub dst_cidr: Option<([u8; 4], u8)>,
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
        if let Some((net, prefix_len)) = self.src_cidr
            && !cidr_match(net, prefix_len, pkt.src_ip)
        {
            return false;
        }
        if let Some((net, prefix_len)) = self.dst_cidr
            && !cidr_match(net, prefix_len, pkt.dst_ip)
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

fn cidr_match(net: [u8; 4], prefix_len: u8, addr: [u8; 4]) -> bool {
    if prefix_len == 0 {
        return true;
    }
    let mask = if prefix_len >= 32 {
        0xFF_FF_FF_FFu32
    } else {
        !((1u32 << (32 - prefix_len)) - 1)
    };
    let net_val = u32::from_be_bytes(net) & mask;
    let addr_val = u32::from_be_bytes(addr) & mask;
    net_val == addr_val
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

    NF_STATE.lock().hook_counts[idx].fetch_add(1, Ordering::Relaxed);

    let state = NF_STATE.lock();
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

    let rule = NfRule {
        name: alloc::format!("rule_{}", nf_hook_count(hook)),
        src_cidr: if src_prefix > 0 {
            Some((
                crate::privileged::glue::low_u32_from_u64(src_ip).to_be_bytes(),
                crate::privileged::glue::low_u8_from_u64(src_prefix),
            ))
        } else {
            None
        },
        dst_cidr: if dst_prefix > 0 {
            Some((
                crate::privileged::glue::low_u32_from_u64(dst_ip).to_be_bytes(),
                crate::privileged::glue::low_u8_from_u64(dst_prefix),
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

    fn packet() -> NfPacketInfo {
        NfPacketInfo {
            src_ip: [10, 0, 2, 15],
            dst_ip: [10, 0, 2, 3],
            src_port: 40000,
            dst_port: 53,
            protocol: 17,
            in_ifindex: Some(1),
            out_ifindex: None,
        }
    }

    #[test]
    fn test_rule_matches_all_constraints() {
        let rule = NfRule {
            name: "dns".into(),
            src_cidr: Some(([10, 0, 2, 0], 24)),
            dst_cidr: Some(([10, 0, 2, 3], 32)),
            src_port_range: Some((1024, 65535)),
            dst_port_range: Some((53, 53)),
            protocol: Some(17),
            verdict: NfVerdict::Accept,
            priority: 10,
        };
        assert!(rule.matches(&packet()));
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
        assert!(!rule.matches(&packet()));
    }

    #[test]
    fn test_hook_and_verdict_from_u8_boundaries() {
        assert_eq!(NfHook::from_u8(0), Some(NfHook::Prerouting));
        assert_eq!(NfHook::from_u8(4), Some(NfHook::Postrouting));
        assert_eq!(NfHook::from_u8(5), None);
        assert_eq!(NfVerdict::from_i32(3), Some(NfVerdict::Queue));
        assert_eq!(NfVerdict::from_i32(4), None);
    }
}
