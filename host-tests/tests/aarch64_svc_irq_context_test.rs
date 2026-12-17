// SPDX-License-Identifier: MPL-2.0
// 静默回归锁: 跨架构 EL0 syscall 入口必须归零可能泄漏的 IRQ 嵌套深度.
//
// 缺陷: aarch64 定时器 IRQ 在 `handle_irq` 出口经 `run_pending_resched` 切换
// 任务时, 原任务的 `irq_exit` 被挂起, per-CPU `IRQ_DEPTH` 保持 > 0; aarch64
// `svc_handler` 未像 x86_64 `syscall_dispatch_from_frame` 那样在 EL0 入口归零,
// 后续任务的 `poll` 等阻塞路径在 `wait_until` 的 `in_irq_context()` 守卫处
// 误判为中断上下文而立即返回 0 (eintr-poll 偶发 rc=0 ms=0).
//
// 本文件锁定两条 EL0 syscall 入口都具备该归零; 运行期行为由双架构 QEMU 与
// aarch64 `[COMPAT]` eintr 腿承担.

use std::fs;
use std::path::Path;

fn read(rel: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

#[test]
fn aarch64_svc_entry_resets_irq_context_before_dispatch() {
    let src = read("src/kernel/privileged/arch/aarch64/exception.rs");
    let start = src
        .find("pub extern \"C\" fn svc_handler(")
        .expect("必须存在 aarch64 svc_handler");
    let rest = &src[start..];
    let end = rest
        .find("let public_nr = frame.x8;")
        .expect("svc_handler 必须读取 frame.x8 分发号");
    let entry = &rest[..end];
    assert!(
        entry.contains("irq_reset_process_context()"),
        "aarch64 svc_handler 必须在 EL0 入口归零泄漏的 IRQ 嵌套深度 (与 x86_64 CPL3 入口同义)"
    );
}

#[test]
fn x86_syscall_entry_keeps_irq_context_reset_guard() {
    let src = read("src/kernel/privileged/syscall/dispatch.rs");
    let start = src
        .find("pub unsafe extern \"C\" fn syscall_dispatch_from_frame(")
        .expect("必须存在 x86_64 syscall_dispatch_from_frame");
    let rest = &src[start..];
    let end = rest
        .find("// P13:")
        .expect("syscall_dispatch_from_frame 必须保留 P13 取证段");
    let entry = &rest[..end];
    assert!(
        entry.contains("irq_reset_process_context()"),
        "x86_64 syscall 入口必须保留泄漏 IRQ 深度的归零"
    );
    assert!(
        entry.contains("f.cs & 3 == 3"),
        "x86_64 归零只能发生在 CPL3 (用户态) syscall 入口"
    );
}
