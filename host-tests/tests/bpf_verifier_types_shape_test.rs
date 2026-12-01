//! K-3: BPF 验证器寄存器类型追踪 + helper 指针边界形状锁.
//!
//! 直接锁源码形态: 标量不能冒充 helper 指针; 栈指针必须带相对 R10 偏移;
//! helper 运行时必须先校验指针落在解释器栈/ctx 内, 不得直接 `from_raw_parts`.

use std::fs;
use std::path::PathBuf;

fn read_src(rel: &str) -> String {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.parent().expect("repo root");
    fs::read_to_string(root.join(rel)).expect("read source")
}

fn code_only(src: &str) -> String {
    src.lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn norm(src: &str) -> String {
    src.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn assert_contains(hay: &str, needle: &str, why: &str) {
    assert!(hay.contains(needle), "{why}\n期望包含: {needle}");
}

fn assert_absent(hay: &str, needle: &str, why: &str) {
    assert!(!hay.contains(needle), "{why}\n不应出现: {needle}");
}

#[test]
fn helper_signature_requires_pointer_types() {
    let src = code_only(&read_src("src/kernel/functions/debug/ebpf_verifier.rs"));
    assert_contains(&src, "enum ArgKind", "helper 参数必须区分标量/指针");
    assert_contains(
        &src,
        "helper_id::MAP_UPDATE_ELEM => &[ArgKind::Scalar, ArgKind::Pointer, ArgKind::Pointer]",
        "map update 的 key/value 必须要求指针",
    );
    assert_contains(
        &norm(&src),
        "helper_id::MAP_LOOKUP_ELEM | helper_id::MAP_DELETE_ELEM => { &[ArgKind::Scalar, ArgKind::Pointer] }",
        "map lookup/delete 的 key 必须要求指针",
    );
    assert_contains(
        &src,
        "requires R{arg_reg} pointer",
        "标量冒充指针必须给出拒绝错误",
    );
}

#[test]
fn stack_pointer_offset_is_tracked_and_bounded() {
    let src = code_only(&read_src("src/kernel/functions/debug/ebpf_verifier.rs"));
    assert_contains(&src, "stack_off: i32", "栈指针必须带相对 R10 偏移");
    assert_contains(&src, "fn adjust_stack_ptr", "ADD/SUB 必须调整并复核栈偏移");
    assert_contains(&src, "fn stack_access_ok", "栈访问必须按宽度复核边界");
    assert_contains(&src, "fn access_size", "LDX/ST 必须按访问宽度计算");
    assert_contains(
        &src,
        "invalid pointer arithmetic",
        "寄存器运算/越界指针算术必须拒绝",
    );
    assert_contains(&src, "ALU32 on pointer", "32 位 ALU 不得参与 64 位指针运算");
    assert_contains(
        &src,
        "MOV32 cannot copy pointer",
        "32 位 MOV 不得保留指针 provenance",
    );
}

#[test]
fn helper_runtime_validates_stack_and_ctx_bounds() {
    let src = code_only(&read_src("src/kernel/privileged/debug/ebpf.rs"));
    assert_contains(
        &src,
        "fn arg_bytes",
        "helper 指针参数必须先做运行时边界校验",
    );
    assert_contains(&src, "stack_base: u64", "helper 参数必须携带栈下界");
    assert_contains(&src, "stack_top: u64", "helper 参数必须携带栈上界");
    assert_contains(&src, "ctx_data: &'a [u8]", "helper 参数必须携带 ctx 数据");
    assert_contains(&src, "let in_stack", "必须校验落在解释器栈内");
    assert_contains(&src, "let in_ctx", "必须校验落在 ctx 数据内");
}

#[test]
fn helper_args_do_not_bypass_arg_bytes() {
    let src = code_only(&read_src("src/kernel/privileged/debug/ebpf.rs"));
    assert_absent(&src, "from_raw_parts(key_ptr", "key 指针不得绕过 arg_bytes");
    assert_absent(
        &src,
        "from_raw_parts(val_ptr",
        "value 指针不得绕过 arg_bytes",
    );
    let norm_src = norm(&src);
    assert_contains(
        &norm_src,
        "arg_bytes(args, r2, key_size)",
        "map lookup/update/delete 的 key 必须经 arg_bytes",
    );
    assert_contains(
        &norm_src,
        "arg_bytes(args, r3, val_size)",
        "map update 的 value 必须经 arg_bytes",
    );
}
