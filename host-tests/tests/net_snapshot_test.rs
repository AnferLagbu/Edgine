//! P2-I-44: 网络快照 (`net_save` / `net_restore`) host-test
//!
//! 验证:
//! 1. save.rs 模块存在, 暴露 `NetSnapshot` / save / load / clear / `is_valid`
//! 2. `NetSnapshot` 字段完整 (MAC, IP, GW, prefix, FD 表, 状态, 校验)
//! 3. 校验和能检测篡改
//! 4. save → load → clear 流程闭环
//! 5. `net_save` 不再是空函数体 (静态契约: 必须有 `snap::save` 调用)
//! 6. `net_restore` 读取快照并应用 (必须调用 `snap::load`)
//! 7. net/mod.rs 注册了 save 模块
//! 8. `NET_SNAPSHOT_LOCK` 不可与 `NET_LOCK` 死锁 (本测试仅镜像源代码契约)
//! 9. 单元测试数量

use std::fs;
use std::path::PathBuf;

use edgine::kernel::privileged::net::save::{
    NET_SNAPSHOT_MAGIC, NET_SNAPSHOT_VERSION, NetSnapshot, SNAPSHOT_DNS_COUNT, SNAPSHOT_FD_COUNT,
    clear, load, save,
};

fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap().to_path_buf()
}

fn read_src(rel: &str) -> String {
    let p = repo_root().join(rel);
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("无法读取 {}: {}", p.display(), e))
}

#[test]
fn save_module_exists() {
    let src = read_src("src/kernel/privileged/net/save.rs");
    assert!(
        src.contains("pub struct NetSnapshot"),
        "P2-I-44: save.rs 必须定义 pub struct NetSnapshot"
    );
    assert!(
        src.contains("pub fn save<")
            && src.contains("pub fn load()")
            && src.contains("pub fn clear()"),
        "P2-I-44: save.rs 必须暴露 save/load/clear 三个入口"
    );
}

#[test]
fn snapshot_empty_defaults_and_layout_behavior() {
    // 行为面：empty() 的全零/无效默认值，字段容量与公开常量一致。
    let s = NetSnapshot::empty();
    assert_eq!(s.magic, 0);
    assert_eq!(s.version, 0);
    assert_eq!(s.mac, [0u8; 6]);
    assert_eq!(s.ip, [0u8; 4]);
    assert_eq!(s.prefix_len, 0);
    assert_eq!(s.gateway, [0u8; 4]);
    assert_eq!(s.dns.len(), SNAPSHOT_DNS_COUNT);
    assert_eq!(s.fd_types.len(), SNAPSHOT_FD_COUNT);
    assert_eq!(s.fd_handles.len(), SNAPSHOT_FD_COUNT);
    assert!(!s.net_ready);
    assert!(!s.net_configured);
    assert!(!s.sockets_initialized);
    assert_eq!(s.init_state, 0);
    assert_eq!(s.checksum, 0);
    assert!(!s.is_valid(), "未 seal 的空快照不得通过校验");
}

#[test]
fn seal_sets_magic_version_and_validates() {
    // 行为面：seal 写入魔数/版本并刷新 checksum，is_valid 必须接受。
    let mut s = NetSnapshot::empty();
    s.mac = [0x52, 0x54, 0x00, 0x12, 0x34, 0x56];
    s.ip = [10, 0, 2, 15];
    s.prefix_len = 24;
    s.gateway = [10, 0, 2, 2];
    s.dns[0] = [8, 8, 8, 8];
    s.fd_types[3] = 1;
    s.fd_handles[3] = 77;
    s.net_ready = true;
    s.net_configured = true;
    s.sockets_initialized = true;
    s.init_state = 3;
    s.seal();

    assert_eq!(s.magic, NET_SNAPSHOT_MAGIC);
    assert_eq!(s.version, NET_SNAPSHOT_VERSION);
    assert_eq!(s.checksum, s.compute_checksum());
    assert!(s.is_valid(), "seal 后的快照必须通过校验");
}

#[test]
fn checksum_detects_each_field_group_tampering() {
    // 行为面：逐组篡改都必须被 is_valid 拒绝，恢复后重新通过。
    let mut s = NetSnapshot::empty();
    s.mac = [1, 2, 3, 4, 5, 6];
    s.ip = [192, 168, 0, 1];
    s.prefix_len = 24;
    s.gateway = [192, 168, 0, 254];
    s.dns[0] = [1, 1, 1, 1];
    s.fd_types[3] = 1;
    s.fd_handles[3] = 9;
    s.net_ready = true;
    s.init_state = 2;
    s.seal();
    assert!(s.is_valid());

    s.mac[0] ^= 0xff;
    assert!(!s.is_valid(), "MAC 篡改必须被发现");
    s.mac[0] ^= 0xff;
    assert!(s.is_valid());

    s.ip[3] ^= 0xff;
    assert!(!s.is_valid(), "IP 篡改必须被发现");
    s.ip[3] ^= 0xff;

    s.prefix_len ^= 0xff;
    assert!(!s.is_valid(), "prefix_len 篡改必须被发现");
    s.prefix_len ^= 0xff;

    s.gateway[0] ^= 0xff;
    assert!(!s.is_valid(), "gateway 篡改必须被发现");
    s.gateway[0] ^= 0xff;

    s.dns[0][0] ^= 0xff;
    assert!(!s.is_valid(), "DNS 篡改必须被发现");
    s.dns[0][0] ^= 0xff;

    s.fd_types[3] ^= 0xff;
    assert!(!s.is_valid(), "fd_types 篡改必须被发现");
    s.fd_types[3] ^= 0xff;

    s.fd_handles[3] ^= 0xffff_ffff;
    assert!(!s.is_valid(), "fd_handles 篡改必须被发现");
    s.fd_handles[3] ^= 0xffff_ffff;

    s.net_ready = !s.net_ready;
    assert!(!s.is_valid(), "net_ready 篡改必须被发现");
    s.net_ready = !s.net_ready;

    s.init_state ^= 0xff;
    assert!(!s.is_valid(), "init_state 篡改必须被发现");
    s.init_state ^= 0xff;

    assert!(s.is_valid(), "全部字段恢复后必须重新通过");
}

#[test]
fn save_load_clear_roundtrip_behavior() {
    // 行为面：全局快照经 save→load→clear 闭环；clear 后必须回到无效空态。
    clear();
    assert!(!load().is_valid(), "clear 后必须是无效空快照");

    save(|s| {
        s.mac = [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF];
        s.ip = [172, 16, 0, 1];
        s.prefix_len = 12;
        s.gateway = [172, 16, 0, 254];
        s.fd_types[5] = 2;
        s.fd_handles[5] = 1234;
        s.net_ready = true;
    });

    let got = load();
    assert!(got.is_valid(), "save 必须写入已 seal 的快照");
    assert_eq!(got.mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
    assert_eq!(got.ip, [172, 16, 0, 1]);
    assert_eq!(got.prefix_len, 12);
    assert_eq!(got.gateway, [172, 16, 0, 254]);
    assert_eq!(got.fd_types[5], 2);
    assert_eq!(got.fd_handles[5], 1234);
    assert!(got.net_ready);

    clear();
    assert!(!load().is_valid(), "clear 必须复位全局快照");
}

#[test]
fn save_uses_internal_lock() {
    let src = read_src("src/kernel/privileged/net/save.rs");
    assert!(
        src.contains("NET_SNAPSHOT_LOCK") && src.contains("IrqSpinLock"),
        "P2-I-44: 快照必须用独立 IrqSpinLock 保护 (与 NET_LOCK 死锁矩阵分析见 deadlock_matrix.py)"
    );
}

#[test]
fn net_save_not_empty_anymore() {
    let src = read_src("src/kernel/privileged/net/init.rs");
    let marker = "unsafe fn net_save()";
    let start = src
        .find(marker)
        .unwrap_or_else(|| panic!("P2-I-44: 找不到 {marker}"));
    // 找下一个 fn (即 net_restore) 之前的范围
    let next_fn = src[start..]
        .find("\nunsafe fn net_restore()")
        .map_or(src.len(), |o| start + o);
    let body = &src[start..next_fn];
    assert!(
        !body.contains("unsafe fn net_save() {}\n") && !body.contains("unsafe fn net_save(){}"),
        "P2-I-44: net_save 不再是空函数体"
    );
    assert!(
        body.contains("snap::save"),
        "P2-I-44: net_save 必须调用 snap::save 填充快照"
    );
    assert!(
        body.contains("NET_STATE.lock()") || body.contains("NET_STATE.try_lock()"),
        "P2-I-44: net_save 必须持有 NET_STATE (与 smoltcp state 一致性)"
    );
}

#[test]
fn net_restore_reads_snapshot() {
    let src = read_src("src/kernel/privileged/net/init.rs");
    let marker = "unsafe fn net_restore()";
    let start = src
        .find(marker)
        .unwrap_or_else(|| panic!("P2-I-44: 找不到 {marker}"));
    let next_fn = src[start..]
        .find("\nunsafe fn net_reset()")
        .map_or(src.len(), |o| start + o);
    let body = &src[start..next_fn];
    assert!(
        body.contains("snap::load()"),
        "P2-I-44: net_restore 必须调用 snap::load() 读取快照"
    );
    assert!(
        body.contains("saved.is_valid()"),
        "P2-I-44: net_restore 必须先检查 saved.is_valid()"
    );
    assert!(
        body.contains("addrs.push(cidr)"),
        "P2-I-44: net_restore 必须把 IP 重新 push 到 iface (而不是依赖 DHCP)"
    );
    assert!(
        body.contains("add_default_ipv4_route"),
        "P2-I-44: net_restore 必须把 GW 重新加入默认路由"
    );
    assert!(
        body.contains("snap::clear()"),
        "P2-I-44: net_restore 末尾必须 snap::clear() 避免脏读"
    );
}

#[test]
fn net_restore_restores_fd_table() {
    let src = read_src("src/kernel/privileged/net/init.rs");
    let marker = "unsafe fn net_restore()";
    let start = src.find(marker).expect("missing net_restore");
    // 定长窗口末端须落在 UTF-8 字符边界上, 否则中文注释被切在字节中间会 panic
    let mut end = (start + 5000).min(src.len());
    while !src.is_char_boundary(end) {
        end -= 1;
    }
    let body = &src[start..end];
    assert!(
        body.contains("raw::set_fd_type("),
        "P2-I-44: net_restore 必须按 fd 恢复 FD_TYPES"
    );
    assert!(
        body.contains("raw::set_socket_handle("),
        "P2-I-44: net_restore 必须按 fd 恢复 SOCKET_TABLE"
    );
}

#[test]
fn save_module_registered() {
    let src = read_src("src/kernel/privileged/net/mod.rs");
    assert!(
        src.contains("pub mod save"),
        "P2-I-44: net/mod.rs 必须 pub mod save"
    );
}

#[test]
fn snapshot_fd_count_sized_by_fdplan_capacity() {
    let src = read_src("src/kernel/privileged/net/save.rs");
    // 根治: SNAPSHOT_FD_COUNT 不得硬编码, 必须与 net/init.rs 的 MAX_SM_FD 复用
    // 同一单一来源 (`net::slots::MAX_SLOTS`). net_save / net_restore 按
    // 0..MAX_SM_FD 读写本数组, 若滞留旧值 16 (< 现容量 256) 会越界 panic.
    assert!(
        src.contains("SNAPSHOT_FD_COUNT: usize = crate::privileged::net::slots::MAX_SLOTS"),
        "P2-I-44/根治: SNAPSHOT_FD_COUNT 必须从 net::slots::MAX_SLOTS 单一来源派生 (与 MAX_SM_FD 恒等)"
    );
    assert!(
        !src.contains("SNAPSHOT_FD_COUNT: usize = 16"),
        "P2-I-44/根治: 禁止回退到硬编码 16 (曾与 MAX_SM_FD=256 不一致致 net_save 越界崩溃)"
    );
    assert!(
        src.contains("fd_types: [u8; SNAPSHOT_FD_COUNT]"),
        "P2-I-44: fd_types 数组必须按 SNAPSHOT_FD_COUNT 分配"
    );
    assert!(
        src.contains("fd_handles: [u32; SNAPSHOT_FD_COUNT]"),
        "P2-I-44: fd_handles 数组必须按 SNAPSHOT_FD_COUNT 分配"
    );
    // 消费侧: net_save / net_restore 的循环上界必须与数组同源 (均为 MAX_SM_FD),
    // 长度恒等由单一来源保证 — 回归防线.
    let init_src = read_src("src/kernel/privileged/net/init.rs");
    assert!(
        init_src.contains("const MAX_SM_FD: usize = crate::privileged::net::slots::MAX_SLOTS;"),
        "根治: MAX_SM_FD 与 SNAPSHOT_FD_COUNT 必须共用 net::slots::MAX_SLOTS 单一来源"
    );
}
