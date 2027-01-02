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

#[test]
fn bpf4_runtime_budget_packet_load_and_helper_contracts() {
    let priv_src = code_only(&read_src("src/kernel/privileged/debug/ebpf.rs"));
    assert_contains(&priv_src, "BPF_MAX_EXEC_INSNS", "运行时必须有指令预算常量");
    assert_contains(
        &priv_src,
        "pub fn run_with_budget",
        "解释器必须支持显式预算",
    );
    assert_contains(&priv_src, "InstructionBudgetExceeded", "超预算必须返回错误");
    assert_contains(&priv_src, "fn exec_packet_ld", "packet 读取必须走有界路径");
    assert_contains(&priv_src, "u64::from_be_bytes", "packet 读取按网络字节序");
    assert_contains(
        &priv_src,
        "get_uptime_ns",
        "KTIME_GET_NS 使用系统 uptime 纳秒",
    );
    assert_contains(
        &priv_src,
        "BPF_TRACE_PRINTK_MAX_FMT_SIZE",
        "TRACE_PRINTK marker 长度必须有上限",
    );

    let ver_src = code_only(&read_src("src/kernel/functions/debug/ebpf_verifier.rs"));
    assert_contains(
        &ver_src,
        "packet load only allowed for SocketFilter",
        "LD_ABS/LD_IND 仅允许 SocketFilter",
    );
    assert_contains(
        &ver_src,
        "LD_IND requires scalar index",
        "LD_IND 索引必须是已初始化标量",
    );
    assert_contains(
        &ver_src,
        "unsupported helper CALL encoding",
        "helper CALL 非标准编码必须拒绝",
    );
}

#[test]
fn bpf5_percpu_update_flags_and_map_value_ptr_contracts() {
    let priv_src = code_only(&read_src("src/kernel/privileged/debug/ebpf.rs"));
    assert_contains(
        &priv_src,
        "BPF_MAX_MAP_VALUE_SNAPSHOTS",
        "MapValuePtr 快照 arena 必须有数量上限",
    );
    assert_contains(
        &priv_src,
        "pub struct BpfMapMeta",
        "加载期 map 元数据快照必须为公共契约",
    );
    assert_contains(
        &priv_src,
        "fn commit_value_at_generation",
        "MapValuePtr 写穿必须做代际校验",
    );
    assert_contains(
        &priv_src,
        "fn percpu_value_stride",
        "Per-CPU 用户缓冲必须按 stride 对齐",
    );
    assert_contains(
        &priv_src,
        "verify_with_maps",
        "验证器必须接收加载期 map 元数据",
    );
    assert_contains(
        &priv_src,
        "bytes_for_ptr",
        "helper 必须从快照 arena 读取 map value",
    );
    assert_contains(
        &priv_src,
        "InvalidMapValue",
        "过期 MapValuePtr 必须 fail-closed",
    );

    let ver_src = code_only(&read_src("src/kernel/functions/debug/ebpf_verifier.rs"));
    assert_contains(&ver_src, "MapValuePtr", "验证器必须跟踪 MapValuePtr");
    assert_contains(
        &ver_src,
        "MapValuePtrOrNull",
        "lookup 返回值必须为可空指针类型",
    );
    assert_contains(
        &ver_src,
        "fn map_value_ptr_or_null",
        "lookup 返回类型构造必须集中",
    );
    assert_contains(
        &ver_src,
        "fn invalidate_map_value_regs",
        "下一轮 map helper 调用必须使旧指针失效",
    );
    assert_contains(
        &ver_src,
        "map helper requires constant map fd in R1",
        "map helper 必须解析常量 map fd",
    );
    assert_contains(&ver_src, "unknown map fd", "未登记的 map fd 必须拒绝");
    assert_contains(
        &ver_src,
        "requires null-check",
        "未空检查的 MapValuePtrOrNull 必须拒绝",
    );
    assert_contains(
        &ver_src,
        "fn verify_with_maps",
        "StandardBpfVerifier 必须实现 map 元数据校验",
    );
}

#[test]
fn bpf6_prog_type_ctx_helper_and_socket_mount_contracts() {
    let verifier = read_src("src/kernel/functions/debug/ebpf_verifier.rs");
    let functions_ebpf = read_src("src/kernel/functions/debug/ebpf.rs");
    let net_syscall = read_src("src/kernel/functions/net/syscall.rs");
    let socket_file = read_src("src/kernel/functions/net/socket_file.rs");
    let priv_ebpf = read_src("src/kernel/privileged/debug/ebpf.rs");

    assert_contains(
        &verifier,
        "fn prog_type_supported",
        "验证器必须有按 prog type 的挂载点支持判据",
    );
    assert_contains(
        &verifier,
        "prog_type == BpfProgType::SocketFilter",
        "首期只允许 SocketFilter 程序通过加载",
    );
    assert_contains(
        &verifier,
        "fn is_valid_helper_for_prog",
        "helper 白名单必须按 prog type 解析",
    );
    assert_contains(
        &verifier,
        "BPF_SKB_CTX_LEN_OFFSET",
        "SocketFilter ctx 必须按 __sk_buff.len 最小布局校验",
    );
    assert_contains(
        &functions_ebpf,
        "BPF_PROG_TEST_RUN => bpf_cmd_prog_test_run",
        "BPF_PROG_TEST_RUN 必须接线真实执行入口",
    );
    assert_contains(
        &functions_ebpf,
        "pub(crate) fn apply_socket_filter",
        "socket filter 判定必须走统一执行入口",
    );
    assert_contains(
        &functions_ebpf,
        "current_bpf_map_table()",
        "程序加载必须钉住当前进程 map 引用",
    );
    assert_contains(
        &net_syscall,
        "SO_ATTACH_BPF",
        "setsockopt 必须支持 Linux SO_ATTACH_BPF 挂载 ABI",
    );
    assert_contains(
        &net_syscall,
        "SO_DETACH_BPF",
        "setsockopt 必须支持 Linux SO_DETACH_BPF 卸载 ABI",
    );
    assert_contains(
        &net_syscall,
        "recvfrom_filtered",
        "recvfrom 接收路径必须应用 socket filter",
    );
    assert_contains(
        &net_syscall,
        "recvmsg_filtered",
        "recvmsg 分散 iov 接收必须应用 socket filter",
    );
    assert!(
        !net_syscall.contains("recvmsg 的分散 iov 接收尚未接入过滤器"),
        "recvmsg 不得继续保留 B-18 fail-closed 拒绝占位"
    );
    assert_contains(
        &net_syscall,
        "uds::uds_attach_bpf",
        "setsockopt SO_ATTACH_BPF 必须支持 UDS socket 挂载",
    );
    assert_contains(
        &socket_file,
        "SOCKET_FILE.socket_bpf_filter",
        "SocketFile 过滤器槽必须使用已登记锁类",
    );
    assert_contains(
        &priv_ebpf,
        "pub fn prog_run",
        "privileged 必须提供已验证程序的统一执行入口",
    );
    assert_contains(
        &priv_ebpf,
        "fn exec_ld(",
        "解释器 LDX 必须区分报文数据与 ctx 数据",
    );
}

#[test]
fn bpf7_verifier_log_contracts() {
    let abi_src = code_only(&read_src("src/rust/edgine-abi/src/bpf.rs"));
    let functions_ebpf = code_only(&read_src("src/kernel/functions/debug/ebpf.rs"));
    let priv_ebpf = code_only(&read_src("src/kernel/privileged/debug/ebpf.rs"));

    assert_contains(
        &abi_src,
        "pub const BPF_LOG_LEVEL1: u32",
        "日志级别常量必须单源定义在 edgine-abi",
    );
    assert_contains(
        &abi_src,
        "pub const BPF_LOG_LEVEL_MASK: u32",
        "日志级别掩码必须单源定义在 edgine-abi",
    );
    assert_contains(
        &functions_ebpf,
        "fn parse_prog_load_log",
        "PROG_LOAD 必须集中解析 log_level/log_size/log_buf",
    );
    assert_contains(
        &functions_ebpf,
        "fn write_prog_load_log",
        "verifier log 必须经统一用户写路径回写",
    );
    assert_contains(
        &functions_ebpf,
        "prog_load_success_log",
        "验证成功必须返回确定性摘要日志",
    );
    assert_contains(
        &functions_ebpf,
        "err.verifier_log",
        "验证失败必须把 BpfLoadError 携带的日志写入用户缓冲",
    );
    assert_absent(
        &functions_ebpf,
        "require_zero_u32(&buf, size_usize, abi::BPF_PROG_LOAD_LOG_LEVEL)",
        "B-17 完成后不得再把 log_level 当作必须为零的未实现字段",
    );
    assert_contains(
        &priv_ebpf,
        "pub struct BpfLoadError",
        "privileged 加载路径必须携带结构化错误与 verifier 日志",
    );
    assert_contains(
        &priv_ebpf,
        "pub verifier_log: Vec<u8>",
        "BpfLoadError 必须保留验证器拒绝文案",
    );
    assert_contains(
        &functions_ebpf,
        "bpf_copy_out(log.buf, &out)",
        "日志写入必须走 bpf_copy_out 用户拷贝校验路径",
    );
}
