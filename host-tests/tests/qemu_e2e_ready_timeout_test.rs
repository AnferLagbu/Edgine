// SPDX-License-Identifier: MPL-2.0
// 回归锁: x86_64 e2e 就绪等待默认预算必须覆盖 init 全量探针的实际耗时.
//
// 缺陷: x86_64 init 在打印 `[tcp] Listening on 0.0.0.0:80` 前执行全量探针
// (含 glibc/DHCPv6/网络语义腿), 实测 guest 时间 50–110s (不同宿主, 不含 GRUB 引导),
// 早期默认 60s 仅剩数秒余量, 宿主负载稍高即报 "端到端就绪超时" 假红 (失败日志里
// 两个就绪标记其实随后都已出现). 默认预算应保留足够覆盖宿主波动的余量.

use std::fs;
use std::path::Path;

fn qemu_script() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    fs::read_to_string(root.join("scripts/qemu_boot_test.sh"))
        .expect("read scripts/qemu_boot_test.sh")
}

fn initramfs_script() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    fs::read_to_string(root.join("scripts/initramfs_boot_test.sh"))
        .expect("read scripts/initramfs_boot_test.sh")
}

fn uefi_script() -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    fs::read_to_string(root.join("scripts/uefi_boot_test.sh"))
        .expect("read scripts/uefi_boot_test.sh")
}

fn default_timeout(src: &str, name: &str) -> u32 {
    let needle = format!("${{{name}:-");
    let start = src
        .find(&needle)
        .unwrap_or_else(|| panic!("启动脚本缺少 {name} 默认值定义"));
    let rest = &src[start + needle.len()..];
    let end = rest.find('}').expect("默认值定义缺少右花括号");
    rest[..end].parse().expect("默认值不是整数")
}

#[test]
fn x86_e2e_ready_timeout_default_has_margin_over_observed_boot() {
    let timeout = default_timeout(&qemu_script(), "E2E_READY_TIMEOUT");
    assert!(
        timeout >= 90,
        "x86_64 e2e 就绪超时默认值 {timeout}s 过小: 实测需约 50–110s guest 探针 + 引导器开销, 至少应留到 90s (当前取 180s)"
    );
}

#[test]
fn initramfs_boot_timeout_default_has_margin_over_observed_snapshot() {
    let timeout = default_timeout(&initramfs_script(), "INITRAMFS_BOOT_TIMEOUT");
    assert!(
        timeout >= 90,
        "initramfs 载体启动超时默认值 {timeout}s 过小: 实测 x86_64 约 42s 才打印 [SCHED] SNAP END, 至少应留到 90s (当前取 120s)"
    );
}

#[test]
fn uefi_boot_timeout_default_has_margin_over_observed_snapshot() {
    let timeout = default_timeout(&uefi_script(), "UEFI_BOOT_TIMEOUT");
    assert!(
        timeout >= 90,
        "UEFI 启动超时默认值 {timeout}s 过小: 实测 x86_64 约 147s 才打印 [SCHED] SNAP END, 至少应留到 90s (当前取 240s)"
    );
}
