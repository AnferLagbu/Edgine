// UT-07 (2026-09-25): idt::statistics 与 idt::types 注册副本已删 —
// 其纯逻辑断言分别以 privileged/idt/statistics.rs 与 privileged/idt/types.rs
// 的 #[cfg(test)] 为唯一归属.
// UT-07 (2026-09-26): idt::handlers 注册副本 (8 组) 已删 — 源侧
// privileged/idt/handlers.rs #[cfg(test)] 为唯一归属 (含互补的 0x02 内核态写缺页
// 场景与 #99 未知分类断言); idt::safety 仅保留 cpu_features_no_panic —
// 其 address_validation 七条地址谓词已迁 privileged/idt/safety.rs #[cfg(test)].
use crate::privileged::idt::CpuFeatures;
use crate::privileged::tests::{TestResult, check, runner};
use crate::register_tests_inner;

fn cpu_features_no_panic() -> TestResult {
    let features = CpuFeatures::detect();
    // x86_64: detect() 经 CPUID leaf 0/1 真实解析 — 须满足最低硬件不变量
    #[cfg(target_arch = "x86_64")]
    {
        check!(features.max_cpuid_leaf >= 1, "max_cpuid_leaf must be >= 1");
        check!(features.has_apic, "leaf1 EDX bit9 (APIC) must be set");
        // x2APIC 为可选特性 (QEMU 默认 CPU 不暴露); 架构上 x2APIC 蕴含 APIC
        check!(
            !features.has_x2apic || features.has_apic,
            "x2APIC must imply APIC"
        );
    }
    // aarch64: 中断控制器为 GIC, 无 APIC/x2APIC (detect 返回架构中性缺省值)
    #[cfg(target_arch = "aarch64")]
    {
        check!(!features.has_apic, "aarch64 must not report APIC");
        check!(!features.has_x2apic, "aarch64 must not report x2APIC");
        check!(
            features.max_cpuid_leaf == 0,
            "aarch64 max_cpuid_leaf default"
        );
    }
    TestResult::Pass
}

/// F 批: 运行时 IDT 探针. 静态形状锁只能证明源码写了什么, 这里读 `lidt`
/// 实际装载的 IDT 条目, 钉住两件事: 0x82 仍指向 `isr0x82`, 且是 DPL0 /
/// IST3 的 FREG 恢复门; 0x80 没有指向保留的 `syscall_handler` (系统调用
/// 只走 `syscall`).
///
/// `syscall_handler` 的 global 符号由本测试的 extern 引用保活, 防止链接期
/// 被当作死代码裁掉; 其用户路径由 host 形状锁与统一入口宏覆盖.
fn legacy_idt_gate_runtime_shape() -> TestResult {
    #[cfg(target_arch = "x86_64")]
    {
        use crate::privileged::idt::table::idt_entries_base_lma;
        use crate::privileged::idt::{IDT_DPL_USER, IDT_TYPE_TRAP, IdtEntry};

        // SAFETY: 两个符号均由 isr.asm 以 global 导出, 本测试只取地址比较.
        unsafe extern "C" {
            fn syscall_handler();
            fn isr0x82();
        }

        let base = idt_entries_base_lma();
        // SAFETY: base 指向 IdtManager 的 256 项静态 entries 数组, 0x80/0x82
        // 均在界内; IdtEntry 是 repr(C, packed), 必须 read_unaligned.
        let entries = base as *const IdtEntry;
        // SAFETY: entries 指向静态 IDT 数组, 0x82 在界内; packed 条目用 read_unaligned.
        let e82 = unsafe { core::ptr::read_unaligned(entries.add(0x82)) };
        // SAFETY: 同上, 0x80 在界内且只读.
        let e80 = unsafe { core::ptr::read_unaligned(entries.add(0x80)) };

        check!(
            e82.handler_address() == isr0x82 as *const () as usize as u64,
            "0x82 gate must point at isr0x82"
        );
        check!(
            e82.type_attr == IDT_TYPE_TRAP,
            "0x82 gate must remain IDT_TYPE_TRAP"
        );
        check!(
            (e82.type_attr & IDT_DPL_USER) == 0,
            "0x82 gate must be DPL0"
        );
        check!(e82.ist == 3, "0x82 gate must use IST3");
        check!(
            e80.handler_address() != syscall_handler as *const () as usize as u64,
            "0x80 must not install the retired syscall_handler"
        );
    }
    #[cfg(target_arch = "aarch64")]
    {
        TestResult::Skip("x86_64 only")
    }
    #[cfg(target_arch = "x86_64")]
    {
        TestResult::Pass
    }
}

pub fn register_idt_safety_tests() {
    let r = runner();
    register_tests_inner! { r:
        "idt::safety": {
            "cpu_features_no_panic": cpu_features_no_panic,
            "legacy_idt_gate_runtime_shape": legacy_idt_gate_runtime_shape,
        },
    }
}

pub fn register_tests() {
    register_idt_safety_tests();
}
