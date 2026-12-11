//! W6: DHCP 策略 trait 抽象 — 端到端契约
//!
//! 验证:
//! 1. `DhcpPolicy` trait 签名稳定 (编译期)
//! 2. `DefaultDhcpPolicy` 对 `DhcpState` 6 个变体均返回合法 `DhcpAction`
//! 3. 决策无副作用 (相同输入产生相同输出)
//! 4. 边界: 0 `lease、u64::MAX` elapsed、自定义策略注入
//! 5. `SmoltcpNetStack::dhcp_decide_default` 接入路径正确
//!
//! 注意: 本测试不依赖 `kernel_test` feature, 通过 `path` 引用 edgine
//! 的 functions/net 公共 API, 验证 trait 设计契约.

// R3-4 混合：结构锁只锁 trait/接线/内部状态形状；策略决策与默认配置由真实
// `DefaultDhcpPolicy` API 行为覆盖。
use edgine::kernel::functions::net::dhcp_policy::{
    DefaultDhcpPolicy, DhcpAction, DhcpPolicy, DhcpPolicyConfig,
};
use edgine::kernel::privileged::net::iface_trait::{DhcpState, Ipv4Addr, NetConfig};
use std::fs;
use std::path::Path;

const POLICY_RS: &str = "../src/kernel/functions/net/dhcp_policy.rs";
const IMPL_RS: &str = "../src/kernel/functions/net/smoltcp_impl.rs";

fn read(path: &str) -> String {
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {} 失败: {}", Path::new(path).display(), e))
}

#[test]
fn test_dhcp_policy_module_exists() {
    // 验证 dhcp_policy.rs 存在且包含核心 trait 定义
    let content = read(POLICY_RS);
    assert!(
        content.contains("pub trait DhcpPolicy"),
        "应定义 DhcpPolicy trait"
    );
    assert!(
        content.contains("pub struct DefaultDhcpPolicy"),
        "应定义 DefaultDhcpPolicy"
    );
    assert!(
        content.contains("pub enum DhcpAction"),
        "应定义 DhcpAction 枚举"
    );
    assert!(
        content.contains("#![deny(unsafe_code)]"),
        "functions 层应禁用 unsafe"
    );
}

#[test]
fn test_dhcp_action_variants_defined() {
    // 验证 DhcpAction 至少 4 个变体: Continue, Renew, FallbackToStatic, GiveUp
    let content = read(POLICY_RS);
    for variant in &["Continue", "Renew", "FallbackToStatic", "GiveUp"] {
        assert!(
            content.contains(variant),
            "DhcpAction 应包含变体: {variant}"
        );
    }
}

#[test]
fn test_dhcp_policy_decide_signature() {
    // 验证 decide 函数签名稳定: 6 参数 (state, cfg, policy_cfg, retry, elapsed, lease)
    let content = read(POLICY_RS);
    let sig = "fn decide(";
    let idx = content.find(sig).expect("应存在 decide 函数定义");
    let after = &content[idx..];
    let required_params = [
        "&self",
        "state: DhcpState",
        "&NetConfig",
        "policy_cfg: DhcpPolicyConfig",
        "retry_count: u32",
        "elapsed_ms: u64",
        "lease_duration_ms: u64",
    ];
    for p in &required_params {
        assert!(after.contains(p), "decide 签名应包含参数: {p}");
    }
}

#[test]
fn test_default_policy_config_matches_rfc_2131() {
    // 直接读真实默认配置: 4 次重试 + RFC 2131 §4.4.5 的 T1=50% / T2=87.5%.
    let cfg = DhcpPolicyConfig::default();
    assert_eq!(cfg.max_retries, 4, "默认 max_retries = 4");
    assert_eq!(cfg.renew_t1_ratio, 5000, "默认 T1 = 50%");
    assert_eq!(cfg.renew_t2_ratio, 8750, "默认 T2 = 87.5%");
    assert!(cfg.fallback_to_static, "默认 fallback 开启");
}

#[test]
fn test_default_policy_decisions_match_rfc_2131() {
    let policy = DefaultDhcpPolicy;
    let cfg = DhcpPolicyConfig::default();
    let net = NetConfig::empty();

    // Idle / 重试未耗尽 / 重试耗尽且无静态地址.
    assert_eq!(
        policy.decide(DhcpState::Idle, &net, cfg, 0, 0, 0),
        DhcpAction::Continue
    );
    assert_eq!(
        policy.decide(DhcpState::Discovering, &net, cfg, 3, 0, 0),
        DhcpAction::Continue
    );
    assert_eq!(
        policy.decide(DhcpState::Discovering, &net, cfg, 4, 0, 0),
        DhcpAction::GiveUp
    );

    // 失败且配置了静态地址 -> 回退到该地址.
    let mut with_static = NetConfig::empty();
    with_static.static_ipv4 = Some([10, 0, 2, 15]);
    assert_eq!(
        policy.decide(DhcpState::Failed, &with_static, cfg, 0, 0, 0),
        DhcpAction::FallbackToStatic(Ipv4Addr::from_octets([10, 0, 2, 15]))
    );

    // Bound: T1 前 Continue, T1..T2 与 T2 后都触发 Renew, 租期未知不续约.
    let bound = DhcpState::Bound {
        ipv4: [10, 0, 2, 15],
        lease_expires_at: 0,
    };
    assert_eq!(
        policy.decide(bound, &net, cfg, 0, 4_999, 10_000),
        DhcpAction::Continue
    );
    assert_eq!(
        policy.decide(bound, &net, cfg, 0, 5_000, 10_000),
        DhcpAction::Renew
    );
    assert_eq!(
        policy.decide(bound, &net, cfg, 0, 9_000, 10_000),
        DhcpAction::Renew
    );
    assert_eq!(
        policy.decide(bound, &net, cfg, 0, u64::MAX, 0),
        DhcpAction::Continue
    );
    assert_eq!(
        policy.decide(
            DhcpState::Renewing {
                ipv4: [10, 0, 2, 15]
            },
            &net,
            cfg,
            0,
            0,
            10_000
        ),
        DhcpAction::Continue
    );

    // 纯函数: 相同输入重复调用得到相同结果.
    let first = policy.decide(bound, &with_static, cfg, 0, 6_000, 10_000);
    let second = policy.decide(bound, &with_static, cfg, 0, 6_000, 10_000);
    assert_eq!(first, second);
}

#[test]
fn test_dhcp_policy_unit_tests_present() {
    // 验证 dhcp_policy.rs 包含至少 9 个单元测试
    let content = read(POLICY_RS);
    let fn_test_count = content.matches("fn test_").count();
    assert!(
        fn_test_count >= 9,
        "应有至少 9 个单元测试, 实测: {fn_test_count}"
    );
}

#[test]
fn test_smoltcp_impl_exposes_dhcp_decide() {
    // 验证 SmoltcpNetStack 暴露 dhcp_decide 接入点
    let content = read(IMPL_RS);
    assert!(
        content.contains("fn dhcp_decide"),
        "SmoltcpNetStack::dhcp_decide 接入点应存在"
    );
    assert!(
        content.contains("fn dhcp_decide_default"),
        "SmoltcpNetStack::dhcp_decide_default 便捷方法应存在"
    );
}

#[test]
fn test_dhcp_decide_integration_tests_present() {
    // 验证 SmoltcpNetStack 内部对 DHCP 策略有集成测试覆盖
    let content = read(IMPL_RS);
    let test_count = content.matches("fn test_dhcp_decide").count();
    assert!(
        test_count >= 5,
        "SmoltcpNetStack 应有至少 5 个 DHCP 策略集成测试, 实测: {test_count}"
    );
}

#[test]
fn test_dhcp_internal_state_tracking_present() {
    // W7-E: SmoltcpNetStack 内部 DHCP 状态追踪 (retry/elapsed/lease)
    let content = read(IMPL_RS);

    // 字段
    assert!(
        content.contains("dhcp_retry_count: u32"),
        "SmoltcpNetStack 应有 dhcp_retry_count 字段"
    );
    assert!(
        content.contains("dhcp_bound_at_ms: u64"),
        "SmoltcpNetStack 应有 dhcp_bound_at_ms 字段"
    );
    assert!(
        content.contains("dhcp_lease_duration_ms: u64"),
        "SmoltcpNetStack 应有 dhcp_lease_duration_ms 字段"
    );

    // 方法
    assert!(
        content.contains("fn record_dhcp_retry"),
        "应有 record_dhcp_retry 方法"
    );
    assert!(
        content.contains("fn record_dhcp_bound"),
        "应有 record_dhcp_bound 方法"
    );
    assert!(
        content.contains("fn record_dhcp_unbound"),
        "应有 record_dhcp_unbound 方法"
    );
    assert!(
        content.contains("fn dhcp_decide_at"),
        "应有 dhcp_decide_at 便捷方法"
    );

    // 测试覆盖 (至少 8 个 W7-E 相关测试)
    let w7e_tests = content.matches("fn test_record_dhcp").count()
        + content.matches("fn test_dhcp_decide_at").count();
    assert!(
        w7e_tests >= 8,
        "W7-E DHCP 内部状态追踪应有至少 8 个测试, 实测: {w7e_tests}"
    );
}

#[test]
fn test_dhcp_decide_at_signature() {
    // 验证 dhcp_decide_at 仅接收 now_ms, 自动取内部 retry/elapsed/lease
    let content = read(IMPL_RS);
    let sig = "fn dhcp_decide_at(";
    let idx = content.find(sig).expect("应存在 dhcp_decide_at 函数");
    let header = &content[idx..];
    // 找到函数体起点
    let body_start = header.find(") -> DhcpAction").expect("应有完整签名");
    let header_only = &header[..body_start];
    assert!(
        header_only.contains("&self"),
        "dhcp_decide_at 应为 &self 方法"
    );
    assert!(
        header_only.contains("now_ms: u64"),
        "dhcp_decide_at 应接收 now_ms: u64"
    );
    // 应仅 1 个参数 (now_ms), retry/elapsed/lease 从内部状态取
    let param_count = header_only.matches(": u32").count() + header_only.matches(": u64").count();
    assert_eq!(
        param_count, 1,
        "dhcp_decide_at 应仅 1 个 u64 参数 (now_ms), 实测: {param_count} 个"
    );
}

#[test]
fn test_record_dhcp_retry_uses_saturating_add() {
    // 验证 record_dhcp_retry 用 saturating_add 防止 u32 溢出
    let content = read(IMPL_RS);
    let idx = content.find("fn record_dhcp_retry").expect("应有此函数");
    let end = content[idx..]
        .find('}')
        .map(|e| idx + e)
        .expect("应有函数体结束");
    let body = &content[idx..end];
    assert!(
        body.contains("saturating_add"),
        "record_dhcp_retry 应使用 saturating_add 防溢出"
    );
}

#[test]
fn test_record_dhcp_bound_clears_retry() {
    // 验证 record_dhcp_bound 在设置 bound_at_ms 时同时清零 retry_count
    let content = read(IMPL_RS);
    let idx = content.find("fn record_dhcp_bound").expect("应有此函数");
    let end = content[idx..]
        .find('}')
        .map(|e| idx + e)
        .expect("应有函数体结束");
    let body = &content[idx..end];
    assert!(
        body.contains("dhcp_retry_count = 0"),
        "record_dhcp_bound 应清零 dhcp_retry_count"
    );
    assert!(
        body.contains("dhcp_bound_at_ms = now_ms"),
        "record_dhcp_bound 应设置 dhcp_bound_at_ms"
    );
    assert!(
        body.contains("dhcp_lease_duration_ms = lease_duration_ms"),
        "record_dhcp_bound 应设置 dhcp_lease_duration_ms"
    );
}

#[test]
fn test_no_unsafe_in_dhcp_policy() {
    // 验证 functions 层铁律: dhcp_policy.rs 0 unsafe
    let content = read(POLICY_RS);
    assert!(
        content.contains("#![deny(unsafe_code)]"),
        "dhcp_policy.rs 应启用 deny(unsafe_code)"
    );
    // 不应出现 unsafe 块 (除 deny 属性与注释外)
    // 检查 unsafe 关键字的实际使用形态
    let unsafe_block = content.matches("unsafe {").count();
    let unsafe_fn = content.matches("unsafe fn").count();
    let unsafe_impl = content.matches("unsafe impl").count();
    let unsafe_trait = content.matches("unsafe trait").count();
    let total_unsafe_use = unsafe_block + unsafe_fn + unsafe_impl + unsafe_trait;
    assert_eq!(
        total_unsafe_use, 0,
        "dhcp_policy.rs 应 0 unsafe 实际使用, 实测: block={unsafe_block}, fn={unsafe_fn}, impl={unsafe_impl}, trait={unsafe_trait}"
    );
}

#[test]
fn test_dhcp_action_derives_eq_copy() {
    // 验证 DhcpAction 实现 Copy/PartialEq (便于策略层比较 + 复制)
    let content = read(POLICY_RS);
    // 找 DhcpAction 的定义前的 derive 行
    let idx = content
        .find("pub enum DhcpAction")
        .expect("应存在 DhcpAction 定义");
    // 用 chars 边界安全地向前切片
    let prefix: String = content[..idx]
        .chars()
        .rev()
        .take(400)
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    assert!(
        prefix.contains("#[derive"),
        "DhcpAction 前应有 #[derive(...)] 行, 实际: {prefix}"
    );
    let derive_line = prefix
        .lines()
        .rev()
        .find(|l| l.contains("#[derive"))
        .expect("应能找到 derive 行");
    assert!(derive_line.contains("Clone"), "DhcpAction 应 derive Clone");
    assert!(derive_line.contains("Copy"), "DhcpAction 应 derive Copy");
    assert!(
        derive_line.contains("PartialEq"),
        "DhcpAction 应 derive PartialEq"
    );
}

#[test]
fn test_dhcp_policy_trait_is_dynamic_dispatchable() {
    // 验证 DhcpPolicy 是 dyn-compatible trait (无 Self 类型限定)
    // trait 定义应不含 : Sized 限制, 否则不能 dyn dispatch
    let content = read(POLICY_RS);
    let idx = content.find("pub trait DhcpPolicy").expect("应存在 trait");
    // 取 trait 头 (直到行末)
    let end = content[idx..]
        .find(';')
        .map(|e| idx + e)
        .or_else(|| content[idx..].find('{').map(|e| idx + e))
        .expect("trait 定义应完整");
    let header = &content[idx..end];
    assert!(
        !header.contains("Sized"),
        "DhcpPolicy 不应含 Sized 限制 (需 dyn dispatchable), 实际头: {header}"
    );
}
