// SPDX-License-Identifier: MPL-2.0
// 静默回归锁: 挂起重调度必须在 `irq_exit()` 之后执行, 且 IRQ 嵌套内不得消费
// 挂起标志.
//
// 缺陷: aarch64 定时器 IRQ 在 `handle_irq` 出口经 `run_pending_resched` 切换
// 任务时, 原任务的 `irq_exit` 被挂起, per-CPU `IRQ_DEPTH` 保持 > 0; 后续任务
// 的 `poll` 等阻塞路径在 `wait_until` 的 `in_irq_context()` 守卫处被误判为
// 中断上下文而立即返回 0 (eintr-poll 偶发 rc=0 ms=0). 边界归零只是掩盖症状;
// 本文件锁定根治后的结构与次序不变量, 运行期行为由双架构 QEMU 与 aarch64
// `[COMPAT]` eintr 腿承担.

use std::fs;
use std::path::Path;

fn read(rel: &str) -> String {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    fs::read_to_string(root.join(rel)).unwrap_or_else(|e| panic!("read {rel}: {e}"))
}

/// 从签名起点提取函数体文本 (按花括号配对, 跳过行注释/块注释/字符串/字符字面量).
fn function_body(src: &str, signature: &str) -> String {
    let start = src
        .find(signature)
        .unwrap_or_else(|| panic!("必须存在函数签名: {signature}"));
    let bytes = &src.as_bytes()[start..];
    let mut i = bytes
        .iter()
        .position(|&b| b == b'{')
        .expect("函数必须有函数体");
    let mut depth = 0usize;
    let body_start = i;
    while i < bytes.len() {
        match bytes[i] {
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'/' => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'\'' => {
                // 字符字面量或生命周期: 仅跳过带闭合单引号的转义字符.
                if i + 2 < bytes.len() && bytes[i + 1] == b'\\' {
                    i += 4;
                } else if i + 2 < bytes.len() && bytes[i + 2] == b'\'' {
                    i += 3;
                } else {
                    i += 1;
                }
            }
            b'{' => {
                depth += 1;
                i += 1;
            }
            b'}' => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return src[start + body_start..start + i].to_string();
                }
            }
            _ => i += 1,
        }
    }
    panic!("函数体花括号未闭合: {signature}");
}

fn assert_order(haystack: &str, needles: &[&str], label: &str) {
    let mut last = 0usize;
    for needle in needles {
        let pos = haystack[last..]
            .find(needle)
            .unwrap_or_else(|| panic!("{label} 缺少 `{needle}`"))
            + last;
        last = pos + needle.len();
    }
}

fn collect_rs(dir: &Path, out: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(fs::read_to_string(&path).unwrap());
        }
    }
}

#[test]
fn aarch64_handle_irq_does_not_reschedule_inside_irq_context() {
    let src = read("src/kernel/privileged/arch/aarch64/exception.rs");
    let dispatch = function_body(&src, "fn handle_irq(");
    assert!(
        !dispatch.contains("run_pending_resched()"),
        "aarch64 handle_irq 不得在 irq_exit() 之前执行 run_pending_resched"
    );
    let inner = function_body(&src, "fn handle_irq_inner(from_el0: bool");
    assert!(
        !inner.contains("run_pending_resched()"),
        "aarch64 handle_irq_inner 不得内嵌挂起重调度"
    );
}

#[test]
fn aarch64_irq_wrappers_reschedule_after_irq_exit() {
    let src = read("src/kernel/privileged/arch/aarch64/exception.rs");
    let el0 = function_body(&src, "pub extern \"C\" fn irq_handler_el0(");
    assert_order(
        &el0,
        &[
            "irq_enter()",
            "handle_irq(",
            "irq_exit()",
            "finish_signal_post(",
            "run_pending_resched()",
        ],
        "aarch64 irq_handler_el0",
    );
    let el1 = function_body(&src, "pub extern \"C\" fn irq_handler(_frame:");
    assert_order(
        &el1,
        &[
            "irq_enter()",
            "handle_irq(",
            "irq_exit()",
            "finish_signal_post(",
            "run_pending_resched()",
        ],
        "aarch64 irq_handler",
    );
}

#[test]
fn x86_irq_wrapper_reschedules_after_irq_exit() {
    let src = read("src/kernel/privileged/idt/mod.rs");
    let handler = function_body(&src, "pub unsafe extern \"C\" fn irq_handler(");
    assert_order(
        &handler,
        &[
            "irq_enter()",
            "let signal_post = manager.handle_irq(",
            "irq_exit()",
            "finish_signal_post(",
            "run_pending_resched()",
        ],
        "x86_64 idt::irq_handler",
    );
}

#[test]
fn x86_handle_irq_does_not_reschedule_and_exception_path_keeps_exit_point() {
    let src = read("src/kernel/privileged/idt/table.rs");
    let handler = function_body(&src, "pub unsafe fn handle_irq(");
    assert!(
        !handler.contains("run_pending_resched()"),
        "x86_64 IdtManager::handle_irq 不得在 irq_exit() 之前执行 run_pending_resched"
    );
    let exception = function_body(&src, "pub unsafe fn handle_exception(&self");
    let branch_start = exception
        .find("} else if (vector as usize) >= IRQ_BASE as usize")
        .expect("handle_exception 必须保留 IRQ 向量分发分支");
    let branch_rest = &exception[branch_start..];
    let branch_end = branch_rest
        .find("} else {")
        .expect("handle_exception 的 IRQ 向量分支必须后接 else");
    assert_order(
        &branch_rest[..branch_end],
        &[
            "irq_enter()",
            "self.handle_irq(frame, vector)",
            "irq_exit()",
            "finish_signal_post(",
            "run_pending_resched()",
        ],
        "handle_exception IRQ 分支",
    );
}

#[test]
fn signal_delivery_never_schedules_inside_irq_context() {
    let src = read("src/kernel/privileged/proc/signal.rs");
    let deliver = function_body(&src, "pub fn do_signal_deliver<F: UserFrame>");
    assert!(
        !deliver.contains("Scheduler::schedule()"),
        "do_signal_deliver 不得直接调度: 停止等待与致命退出必须延后到深度 0 的 finish_signal_post"
    );
    assert!(
        !deliver.contains("terminate_from_fatal_signal("),
        "do_signal_deliver 不得直接终止: 致命信号退出属于任务切换, 必须经收尾动作延后"
    );
    let default = function_body(&src, "pub fn do_signal_default_action(");
    assert!(
        !default.contains("Scheduler::schedule()")
            && !default.contains("terminate_from_fatal_signal("),
        "do_signal_default_action 不得调度或退出, 只返回 SignalPostAction"
    );
    let finish = function_body(&src, "pub fn finish_signal_post(");
    assert_order(
        &finish,
        &["wait_until_resumed()", "terminate_from_fatal_signal("],
        "finish_signal_post",
    );
    assert!(
        src.contains("pub enum SignalPostAction"),
        "必须存在显式的信号收尾动作类型"
    );

    let a64 = read("src/kernel/privileged/arch/aarch64/exception.rs");
    let svc = function_body(&a64, "pub extern \"C\" fn svc_handler(");
    assert!(
        svc.contains("do_signal_deliver(frame)") && svc.contains("finish_signal_post(frame_addr)"),
        "aarch64 syscall 出口必须在深度 0 立即落定信号收尾动作"
    );
    let x86_sys = read("src/kernel/privileged/syscall/dispatch.rs");
    let body = function_body(&x86_sys, "fn syscall_dispatch_from_frame(");
    assert!(
        body.contains("do_signal_deliver(f)") && body.contains("finish_signal_post(frame_addr)"),
        "x86_64 syscall 出口必须在深度 0 立即落定信号收尾动作"
    );
}

#[test]
fn run_pending_resched_defers_when_nested_in_irq_context() {
    let src = read("src/kernel/privileged/proc/cpu_queue.rs");
    let body = function_body(&src, "pub fn run_pending_resched()");
    assert_order(
        &body,
        &["in_irq_context()", "take_need_reschedule()"],
        "run_pending_resched",
    );
}

#[test]
fn no_irq_depth_reset_bandaid_remains_in_kernel_source() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    collect_rs(&root.join("src"), &mut files);
    assert!(!files.is_empty(), "必须扫描到内核源码");
    for file in files {
        assert!(
            !file.contains("irq_reset_process_context"),
            "根治后不应再保留 IRQ_DEPTH 边界归零兜底"
        );
    }
}
