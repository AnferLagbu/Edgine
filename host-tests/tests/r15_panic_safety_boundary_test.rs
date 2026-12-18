//! R1-5 结构锁: panic 面与安全边界的施工形状.
//!
//! 这些断言不驱动运行时, 只钉住本次收口的不可回退结构:
//! - SEC-5: `Process::context` 不再向 functions 层公开, 访问收口到两个方法;
//! - SEC-6: `IrqLine` 有阶段门/注销 API, 且启动末尾在进入用户态前封窗;
//! - SEC-3: privileged 网络层不再直接调用会 panic 的 `SocketSet::get_mut`;
//! - SEC-1: release 显式开启溢出检查;
//! - SEC-2: 两处 vendored panic 源的前置不变量仍在源码中可见;
//! - F2: functions 层不得再触碰 `privileged::proc::raw`, 子进程 PCB 生命周期
//!   只经 `ForkChild` RAII 句柄.

use std::fs;
use std::path::{Path, PathBuf};

fn read(rel: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(rel);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", path.display()))
}

/// 递归收集目录下所有 `.rs` 文件 (结构锁只做文本扫描, 不依赖模块图).
fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|e| panic!("读取 {} 失败: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("读取目录项失败").path();
        if path.is_dir() {
            collect_rs(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn sec5_process_context_is_crate_private_with_snapshot_api() {
    let src = read("../src/kernel/privileged/proc/process.rs");
    assert!(
        !src.contains("pub context: Mutex<ProcessContext>"),
        "SEC-5: Process::context 不得再以 pub 字段暴露给 functions"
    );
    assert!(
        src.contains("pub(crate) context: Mutex<ProcessContext>"),
        "SEC-5: context 应保留 crate 内可见, 供 privileged 内部使用"
    );
    assert!(
        src.contains("pub fn context_snapshot(&self) -> ProcessContext"),
        "SEC-5: 缺少只读快照 API"
    );
    assert!(
        src.contains(
            "pub fn with_context_mut<R>(&self, f: impl FnOnce(&mut ProcessContext) -> R) -> R"
        ),
        "SEC-5: 缺少受控修改 API"
    );

    let clone = read("../src/kernel/functions/proc/clone.rs");
    assert!(
        !clone.contains("p.context.lock()") && !clone.contains("child.context.lock()"),
        "SEC-5: functions 层仍直接锁 context"
    );
    assert!(
        clone.contains("Process::context_snapshot"),
        "SEC-5: clone 的父上下文读取应走安全快照"
    );
}

#[test]
fn sec6_irq_registration_has_phase_gate_and_unregister() {
    let src = read("../src/kernel/privileged/irqline.rs");
    assert!(
        src.contains(
            "pub fn on_interrupt(&mut self, handler: InterruptHandler) -> Result<(), IrqError>"
        ),
        "SEC-6: on_interrupt 必须以 Result 表达运行期拒绝"
    );
    assert!(
        src.contains("pub fn off_interrupt(&mut self) -> Result<(), IrqError>"),
        "SEC-6: 缺少注销路径"
    );
    assert!(
        src.contains("static REGISTRATION_PHASE: AtomicU8"),
        "SEC-6: 缺少全局注册阶段门"
    );
    assert!(
        src.contains("pub fn close_registration()"),
        "SEC-6: 缺少关闭注册窗口的入口"
    );

    let lib = read("../src/kernel/boot.rs");
    let seal = lib
        .find("irqline::close_registration()")
        .expect("SEC-6: 启动路径未调用 close_registration");
    let launch = lib
        .find("launch_first_user_process()")
        .expect("启动路径缺少 launch_first_user_process");
    assert!(seal < launch, "SEC-6: 必须在进入用户态前关闭 ISR 注册窗口");
}

#[test]
fn sec3_privileged_net_avoids_panicking_socket_set_accessors() {
    for rel in [
        "../src/kernel/privileged/net/init/sm_fi.rs",
        "../src/kernel/privileged/net/init/dhcpv6.rs",
        "../src/kernel/privileged/net/init/dns.rs",
        "../src/kernel/privileged/net/init/dns_wait.rs",
        "../src/kernel/privileged/net/init/raw.rs",
    ] {
        let src = read(rel);
        assert!(
            !src.contains("get_mut::<"),
            "SEC-3: {rel} 仍直接调用会 panic 的 SocketSet::get_mut"
        );
    }

    let raw = read("../src/kernel/privileged/net/init/raw.rs");
    for api in [
        "pub fn tcp_socket_mut",
        "pub fn udp_socket_mut",
        "pub fn dhcpv4_socket_mut",
        "pub fn dns_socket_mut",
        "pub fn raw_socket_mut",
        "pub fn remove_socket",
    ] {
        assert!(raw.contains(api), "SEC-3: 缺少 checked 访问器 {api}");
    }
    assert!(
        raw.contains("if sockets.iter().any(|(h, _)| h == handle)"),
        "SEC-3: remove_socket 必须先验证句柄存在再 remove"
    );
}

#[test]
fn sec1_release_enables_overflow_checks() {
    let cargo = read("../src/kernel/Cargo.toml");
    let release = cargo
        .split("[profile.release]")
        .nth(1)
        .expect("缺少 [profile.release]");
    assert!(
        release.contains("overflow-checks = true"),
        "SEC-1: release 必须显式开启溢出检查"
    );
}

#[test]
fn sec1_release_overflow_checks_caught_real_underflow() {
    let src = read("../src/kernel/privileged/proc/user_proc.rs");
    assert!(
        !src.contains("stack_top - USER_STACK_TOP + USER_STACK_SIZE"),
        "SEC-1: 初始栈上限不得再用会随 ASLR 偏移下溢的旧式差值"
    );
    assert!(
        src.contains("let stack_limit = USER_STACK_SIZE - 8;"),
        "SEC-1: 初始栈上限应为映射深度 USER_STACK_SIZE - 8"
    );
    assert!(
        src.contains("release overflow-checks") || src.contains("release `overflow-checks`"),
        "SEC-1: 应在源码注明该下溢由 release overflow-checks 首启暴露"
    );
}

#[test]
fn sec2_vendored_panic_preconditions_remain_visible() {
    let frag = read("../src/kernel/functions/net/smoltcp/src/iface/fragmentation.rs");
    let complete = frag
        .find("if !self.is_complete()")
        .expect("缺少 assemble 的完成判据");
    let unwrap = frag
        .find("self.total_size.unwrap()")
        .expect("缺少 assemble 的 unwrap");
    assert!(
        complete < unwrap,
        "SEC-2: assemble 的 unwrap 必须位于 is_complete 之后"
    );
    assert!(
        frag.contains("self.total_size == Some(self.assembler.peek_front())"),
        "SEC-2: is_complete 必须把 total_size 的 Some 作为完成前提"
    );

    let iface = read("../src/kernel/functions/net/smoltcp/src/iface/interface/mod.rs");
    let assign = iface
        .find("neighbor_addr = Some(response.ip_repr().dst_addr())")
        .expect("缺少 neighbor_addr 赋值");
    let expect = iface
        .find("neighbor_addr.expect(\"non-IP response packet\")")
        .expect("缺少 ARP/NDP 的 expect");
    assert!(
        assign < expect,
        "SEC-2: neighbor_addr 必须先赋值, expect 才能结构不可达"
    );

    let purity = read("../scripts/audit_smoltcp_purity.py");
    assert!(
        purity.contains("vendored 源与上游 byte-level 一致"),
        "SEC-2: vendored smoltcp 仍受 byte-level 纯度约束"
    );
}

#[test]
fn f2_functions_never_touch_privileged_proc_raw() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../src/kernel/functions");
    let mut files = Vec::new();
    collect_rs(&root, &mut files);
    assert!(!files.is_empty(), "F2: functions 目录下未找到源码");

    for path in &files {
        let src = fs::read_to_string(path).expect("读取 functions 源码失败");
        assert!(
            !src.contains("privileged::proc::raw"),
            "F2: {} 仍导入 privileged::proc::raw",
            path.display()
        );
    }

    let clone = read("../src/kernel/functions/proc/clone.rs");
    assert!(
        clone.contains("use crate::privileged::proc::{ForkChild, Process, ProcessState}"),
        "F2: clone 必须以 ForkChild 为唯一子进程 PCB 句柄"
    );
    for forbidden in [
        "raw::alloc_process(",
        "raw::process_ref_mut(",
        "raw::drop_boxed_process(",
        "raw::copy_kstack(",
    ] {
        assert!(
            !clone.contains(forbidden),
            "F2: clone 仍直接调用 proc::raw::{forbidden}"
        );
    }

    let fork_child = read("../src/kernel/privileged/proc/fork_child.rs");
    for api in [
        "pub fn allocate(",
        "pub fn with_process<",
        "pub fn with_process_mut<",
        "pub fn insert(",
        "pub fn copy_kernel_stack_from(",
        "impl Drop for ForkChild",
    ] {
        assert!(fork_child.contains(api), "F2: ForkChild 缺少安全 API {api}");
    }
    assert!(
        fork_child.contains("registered: bool"),
        "F2: ForkChild 必须记录所有权是否已移交进程表"
    );

    let boundary = read("../scripts/audit_functions_boundary.py");
    assert!(
        boundary.contains("'privileged::proc::raw'"),
        "F2: functions 边界审计必须禁入 privileged::proc::raw"
    );
}
