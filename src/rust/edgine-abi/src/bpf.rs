//! Linux `bpf(2)` UAPI 常量、`union bpf_attr` 字段偏移与对象元数据结构.
//!
//! 值域基准: Linux `<linux/bpf.h>`（x86_64 与 aarch64 同值域）. 本模块只承载
//! 跨层共享的数值与布局，不含策略逻辑；内核 `functions/debug/ebpf` 与用户态
//! 探针共用同一份定义. 首期支持子集为 Hash/Array map 与 `SocketFilter`/Kprobe/
//! Tracepoint 程序，未支持项由调用方在入口 fail-closed 拒绝.

/// `BPF_OBJ_NAME_LEN` — 对象名字节数.
pub const BPF_OBJ_NAME_LEN: usize = 16;
/// `BPF_TAG_SIZE` — 程序标签字节数.
pub const BPF_TAG_SIZE: usize = 8;
/// `sizeof(union bpf_attr)` — 当前对齐的 UAPI attr 最大字节数.
pub const BPF_ATTR_SIZE: usize = 168;

// ---------------------------------------------------------------------------
// bpf_cmd
// ---------------------------------------------------------------------------

/// 创建 map.
pub const BPF_MAP_CREATE: u32 = 0;
/// 查询 map 元素.
pub const BPF_MAP_LOOKUP_ELEM: u32 = 1;
/// 更新 map 元素.
pub const BPF_MAP_UPDATE_ELEM: u32 = 2;
/// 删除 map 元素.
pub const BPF_MAP_DELETE_ELEM: u32 = 3;
/// 遍历 map 下一个 key（首期未实现）.
pub const BPF_MAP_GET_NEXT_KEY: u32 = 4;
/// 加载程序.
pub const BPF_PROG_LOAD: u32 = 5;
/// pin 对象到 bpffs.
pub const BPF_OBJ_PIN: u32 = 6;
/// 从 bpffs 获取对象 fd.
pub const BPF_OBJ_GET: u32 = 7;
/// 挂载程序（首期未实现）.
pub const BPF_PROG_ATTACH: u32 = 8;
/// 卸载程序（首期未实现）.
pub const BPF_PROG_DETACH: u32 = 9;
/// 测试运行程序（首期未实现）.
pub const BPF_PROG_TEST_RUN: u32 = 10;
/// 获取下一个程序 ID（首期未实现）.
pub const BPF_PROG_GET_NEXT_ID: u32 = 11;
/// 获取下一个 map ID（首期未实现）.
pub const BPF_MAP_GET_NEXT_ID: u32 = 12;
/// 按 ID 获取程序 fd（首期未实现）.
pub const BPF_PROG_GET_FD_BY_ID: u32 = 13;
/// 按 ID 获取 map fd（首期未实现）.
pub const BPF_MAP_GET_FD_BY_ID: u32 = 14;
/// 按 fd 查询对象元数据.
pub const BPF_OBJ_GET_INFO_BY_FD: u32 = 15;

// ---------------------------------------------------------------------------
// bpf_map_type / bpf_prog_type / update flags / helper IDs
// ---------------------------------------------------------------------------

/// map 类型: 哈希表.
pub const BPF_MAP_TYPE_HASH: u32 = 1;
/// map 类型: 数组.
pub const BPF_MAP_TYPE_ARRAY: u32 = 2;
/// map 类型: 程序数组（首期未实现）.
pub const BPF_MAP_TYPE_PROG_ARRAY: u32 = 3;
/// map 类型: perf event 数组（首期未实现）.
pub const BPF_MAP_TYPE_PERF_EVENT_ARRAY: u32 = 4;
/// map 类型: per-CPU 哈希表（首期未实现）.
pub const BPF_MAP_TYPE_PERCPU_HASH: u32 = 5;
/// map 类型: per-CPU 数组（首期未实现）.
pub const BPF_MAP_TYPE_PERCPU_ARRAY: u32 = 6;

/// 程序类型: socket filter.
pub const BPF_PROG_TYPE_SOCKET_FILTER: u32 = 1;
/// 程序类型: kprobe.
pub const BPF_PROG_TYPE_KPROBE: u32 = 2;
/// 程序类型: sched cls（首期未实现）.
pub const BPF_PROG_TYPE_SCHED_CLS: u32 = 3;
/// 程序类型: sched act（首期未实现）.
pub const BPF_PROG_TYPE_SCHED_ACT: u32 = 4;
/// 程序类型: tracepoint.
pub const BPF_PROG_TYPE_TRACEPOINT: u32 = 5;

/// map update 标志: 任意插入或覆盖.
pub const BPF_ANY: u64 = 0;
/// map update 标志: 仅 key 不存在时插入.
pub const BPF_NOEXIST: u64 = 1;
/// map update 标志: 仅 key 存在时更新.
pub const BPF_EXIST: u64 = 2;

/// helper: `bpf_map_lookup_elem`.
pub const BPF_FUNC_MAP_LOOKUP_ELEM: u32 = 1;
/// helper: `bpf_map_update_elem`.
pub const BPF_FUNC_MAP_UPDATE_ELEM: u32 = 2;
/// helper: `bpf_map_delete_elem`.
pub const BPF_FUNC_MAP_DELETE_ELEM: u32 = 3;
/// helper: `bpf_ktime_get_ns`.
pub const BPF_FUNC_KTIME_GET_NS: u32 = 5;
/// helper: `bpf_trace_printk`.
pub const BPF_FUNC_TRACE_PRINTK: u32 = 6;
/// helper: `bpf_get_smp_processor_id`.
pub const BPF_FUNC_GET_SMP_PROCESSOR_ID: u32 = 8;
/// helper: `bpf_get_current_pid_tgid`.
pub const BPF_FUNC_GET_CURRENT_PID_TGID: u32 = 14;

/// 最长 license 字符串字节数（含终止 NUL 之前的内容）.
pub const BPF_LICENSE_MAX_LEN: usize = 128;

/// `BPF_LOG_LEVEL1` — 基础 verifier log 级别（本子集唯一支持的日志级别）.
pub const BPF_LOG_LEVEL1: u32 = 1;
/// `BPF_LOG_LEVEL2` — 详细 verifier log 级别（本子集未实现，显式拒绝）.
pub const BPF_LOG_LEVEL2: u32 = 2;
/// `BPF_LOG_STATS` — verifier 统计信息输出（本子集未实现，显式拒绝）.
pub const BPF_LOG_STATS: u32 = 4;
/// `BPF_LOG_FIXED` — verifier log 固定截断行为位（本子集未实现，显式拒绝）.
pub const BPF_LOG_FIXED: u32 = 8;
/// `BPF_LOG_LEVEL_MASK` — Linux `log_level` 合法位掩码.
pub const BPF_LOG_LEVEL_MASK: u32 = BPF_LOG_LEVEL1 | BPF_LOG_LEVEL2 | BPF_LOG_STATS | BPF_LOG_FIXED;

// ---------------------------------------------------------------------------
// union bpf_attr 字段偏移（BPF_MAP_CREATE）
// ---------------------------------------------------------------------------

/// `BPF_MAP_CREATE` 最小 attr 长度: 覆盖 `map_type..max_entries`.
pub const BPF_MAP_CREATE_ATTR_MIN_SIZE: usize = 16;
/// `BPF_MAP_CREATE` attr 中 `map_type` 偏移.
pub const BPF_MAP_CREATE_MAP_TYPE: usize = 0;
/// `BPF_MAP_CREATE` attr 中 `key_size` 偏移.
pub const BPF_MAP_CREATE_KEY_SIZE: usize = 4;
/// `BPF_MAP_CREATE` attr 中 `value_size` 偏移.
pub const BPF_MAP_CREATE_VALUE_SIZE: usize = 8;
/// `BPF_MAP_CREATE` attr 中 `max_entries` 偏移.
pub const BPF_MAP_CREATE_MAX_ENTRIES: usize = 12;
/// `BPF_MAP_CREATE` attr 中 `map_flags` 偏移.
pub const BPF_MAP_CREATE_MAP_FLAGS: usize = 16;
/// `BPF_MAP_CREATE` attr 中 `inner_map_fd` 偏移.
pub const BPF_MAP_CREATE_INNER_MAP_FD: usize = 20;
/// `BPF_MAP_CREATE` attr 中 `numa_node` 偏移.
pub const BPF_MAP_CREATE_NUMA_NODE: usize = 24;
/// `BPF_MAP_CREATE` attr 中 `map_name` 偏移.
pub const BPF_MAP_CREATE_MAP_NAME: usize = 28;
/// `BPF_MAP_CREATE` attr 中 `map_ifindex` 偏移.
pub const BPF_MAP_CREATE_MAP_IFINDEX: usize = 44;
/// `BPF_MAP_CREATE` attr 中 `btf_fd` 偏移.
pub const BPF_MAP_CREATE_BTF_FD: usize = 48;
/// `BPF_MAP_CREATE` attr 中 `btf_key_type_id` 偏移.
pub const BPF_MAP_CREATE_BTF_KEY_TYPE_ID: usize = 52;
/// `BPF_MAP_CREATE` attr 中 `btf_value_type_id` 偏移.
pub const BPF_MAP_CREATE_BTF_VALUE_TYPE_ID: usize = 56;
/// `BPF_MAP_CREATE` attr 中 `btf_vmlinux_value_type_id` 偏移.
pub const BPF_MAP_CREATE_BTF_VMLINUX_VALUE_TYPE_ID: usize = 60;
/// `BPF_MAP_CREATE` attr 中 `map_extra` 偏移.
pub const BPF_MAP_CREATE_MAP_EXTRA: usize = 64;

// ---------------------------------------------------------------------------
// union bpf_attr 字段偏移（MAP_*_ELEM）
// ---------------------------------------------------------------------------

/// `BPF_MAP_LOOKUP_ELEM` 最小 attr 长度（覆盖 `map_fd..value`）.
pub const BPF_MAP_LOOKUP_ATTR_MIN_SIZE: usize = 24;
/// `BPF_MAP_DELETE_ELEM` 最小 attr 长度（覆盖 `map_fd..key`）.
pub const BPF_MAP_DELETE_ATTR_MIN_SIZE: usize = 16;
/// `BPF_MAP_UPDATE_ELEM` 最小 attr 长度（含 `flags` 字段）.
pub const BPF_MAP_UPDATE_ATTR_MIN_SIZE: usize = 32;
/// map 元素 attr 中 `map_fd` 偏移.
pub const BPF_MAP_ELEM_MAP_FD: usize = 0;
/// map 元素 attr 中 `key` 指针偏移.
pub const BPF_MAP_ELEM_KEY: usize = 8;
/// map 元素 attr 中 `value`/`next_key` 指针偏移.
pub const BPF_MAP_ELEM_VALUE: usize = 16;
/// map 元素 attr 中 `flags` 偏移.
pub const BPF_MAP_ELEM_FLAGS: usize = 24;

// ---------------------------------------------------------------------------
// union bpf_attr 字段偏移（BPF_OBJ_PIN / BPF_OBJ_GET）与对象文件标志
// ---------------------------------------------------------------------------

/// `BPF_OBJ_PIN` 最小 attr 长度: 覆盖 `pathname..file_flags`.
pub const BPF_OBJ_PIN_ATTR_MIN_SIZE: usize = 16;
/// `BPF_OBJ_PIN` attr 中 `pathname` 指针偏移.
pub const BPF_OBJ_PIN_PATHNAME: usize = 0;
/// `BPF_OBJ_PIN` attr 中 `bpf_fd` 偏移.
pub const BPF_OBJ_PIN_BPF_FD: usize = 8;
/// `BPF_OBJ_PIN` attr 中 `file_flags` 偏移.
pub const BPF_OBJ_PIN_FILE_FLAGS: usize = 12;

/// `BPF_OBJ_GET` 最小 attr 长度（8 字节对齐，逻辑字段到 `file_flags`）.
pub const BPF_OBJ_GET_ATTR_MIN_SIZE: usize = 16;
/// `BPF_OBJ_GET` attr 中 `pathname` 指针偏移.
pub const BPF_OBJ_GET_PATHNAME: usize = 0;
/// `BPF_OBJ_GET` attr 中 `file_flags` 偏移.
pub const BPF_OBJ_GET_FILE_FLAGS: usize = 8;
/// `BPF_OBJ_GET` 逻辑结构尾部结束偏移（12：`file_flags` 之后的 4 字节为对齐填充）.
pub const BPF_OBJ_GET_STRUCT_END: usize = 12;

/// `BPF_F_RDONLY` — `BPF_OBJ_GET` 以只读模式取回 map fd（禁止更新/删除元素）.
/// `BPF_OBJ_PIN` 不接受该位（非零 `file_flags` 返回 `EINVAL`）.
pub const BPF_F_RDONLY: u32 = 1 << 3;
/// `BPF_F_WRONLY` — `BPF_OBJ_GET` 以只写模式取回 map fd（禁止查询元素）.
/// `BPF_OBJ_PIN` 不接受该位（非零 `file_flags` 返回 `EINVAL`）.
pub const BPF_F_WRONLY: u32 = 1 << 4;

// ---------------------------------------------------------------------------
// union bpf_attr 字段偏移（BPF_PROG_LOAD）
// ---------------------------------------------------------------------------

/// `BPF_PROG_LOAD` 最小 attr 长度: 覆盖 `prog_type..license`.
pub const BPF_PROG_LOAD_ATTR_MIN_SIZE: usize = 24;
/// `BPF_PROG_LOAD` attr 中 `prog_type` 偏移.
pub const BPF_PROG_LOAD_PROG_TYPE: usize = 0;
/// `BPF_PROG_LOAD` attr 中 `insn_cnt` 偏移.
pub const BPF_PROG_LOAD_INSN_CNT: usize = 4;
/// `BPF_PROG_LOAD` attr 中 `insns` 指针偏移.
pub const BPF_PROG_LOAD_INSNS: usize = 8;
/// `BPF_PROG_LOAD` attr 中 `license` 指针偏移.
pub const BPF_PROG_LOAD_LICENSE: usize = 16;
/// `BPF_PROG_LOAD` attr 中 `log_level` 偏移.
pub const BPF_PROG_LOAD_LOG_LEVEL: usize = 24;
/// `BPF_PROG_LOAD` attr 中 `log_size` 偏移.
pub const BPF_PROG_LOAD_LOG_SIZE: usize = 28;
/// `BPF_PROG_LOAD` attr 中 `log_buf` 指针偏移.
pub const BPF_PROG_LOAD_LOG_BUF: usize = 32;
/// `BPF_PROG_LOAD` attr 中 `kern_version` 偏移.
pub const BPF_PROG_LOAD_KERN_VERSION: usize = 40;
/// `BPF_PROG_LOAD` attr 中 `prog_flags` 偏移.
pub const BPF_PROG_LOAD_PROG_FLAGS: usize = 44;
/// `BPF_PROG_LOAD` attr 中 `prog_name` 偏移.
pub const BPF_PROG_LOAD_PROG_NAME: usize = 48;
/// `BPF_PROG_LOAD` attr 中 `prog_ifindex` 偏移.
pub const BPF_PROG_LOAD_PROG_IFINDEX: usize = 64;
/// `BPF_PROG_LOAD` attr 中 `expected_attach_type` 偏移.
pub const BPF_PROG_LOAD_EXPECTED_ATTACH_TYPE: usize = 68;

// ---------------------------------------------------------------------------
// union bpf_attr 字段偏移（BPF_PROG_TEST_RUN）
// ---------------------------------------------------------------------------

/// `BPF_PROG_TEST_RUN` 最小 attr 长度: 覆盖 `prog_fd..ctx_out`.
pub const BPF_PROG_TEST_RUN_ATTR_MIN_SIZE: usize = 64;
/// `BPF_PROG_TEST_RUN` attr 中 `prog_fd` 偏移.
pub const BPF_PROG_TEST_RUN_PROG_FD: usize = 0;
/// `BPF_PROG_TEST_RUN` attr 中 `retval` 偏移（输出）.
pub const BPF_PROG_TEST_RUN_RETVAL: usize = 4;
/// `BPF_PROG_TEST_RUN` attr 中 `data_size_in` 偏移.
pub const BPF_PROG_TEST_RUN_DATA_SIZE_IN: usize = 8;
/// `BPF_PROG_TEST_RUN` attr 中 `data_size_out` 偏移（输出容量/实际长度）.
pub const BPF_PROG_TEST_RUN_DATA_SIZE_OUT: usize = 12;
/// `BPF_PROG_TEST_RUN` attr 中 `data_in` 用户指针偏移.
pub const BPF_PROG_TEST_RUN_DATA_IN: usize = 16;
/// `BPF_PROG_TEST_RUN` attr 中 `data_out` 用户指针偏移.
pub const BPF_PROG_TEST_RUN_DATA_OUT: usize = 24;
/// `BPF_PROG_TEST_RUN` attr 中 `repeat` 偏移（首期仅接受 0/1）.
pub const BPF_PROG_TEST_RUN_REPEAT: usize = 32;
/// `BPF_PROG_TEST_RUN` attr 中 `duration` 偏移（输出，纳秒）.
pub const BPF_PROG_TEST_RUN_DURATION: usize = 36;
/// `BPF_PROG_TEST_RUN` attr 中 `ctx_size_in` 偏移.
pub const BPF_PROG_TEST_RUN_CTX_SIZE_IN: usize = 40;
/// `BPF_PROG_TEST_RUN` attr 中 `ctx_size_out` 偏移（输出容量/实际长度）.
pub const BPF_PROG_TEST_RUN_CTX_SIZE_OUT: usize = 44;
/// `BPF_PROG_TEST_RUN` attr 中 `ctx_in` 用户指针偏移.
pub const BPF_PROG_TEST_RUN_CTX_IN: usize = 48;
/// `BPF_PROG_TEST_RUN` attr 中 `ctx_out` 用户指针偏移.
pub const BPF_PROG_TEST_RUN_CTX_OUT: usize = 56;
/// `BPF_PROG_TEST_RUN` attr 中 `flags` 偏移（首期必须为 0）.
pub const BPF_PROG_TEST_RUN_FLAGS: usize = 64;
/// `BPF_PROG_TEST_RUN` attr 中 `cpu` 偏移（首期必须为 0）.
pub const BPF_PROG_TEST_RUN_CPU: usize = 68;
/// `BPF_PROG_TEST_RUN` attr 中 `batch_size` 偏移（首期必须为 0）.
pub const BPF_PROG_TEST_RUN_BATCH_SIZE: usize = 72;

// ---------------------------------------------------------------------------
// `struct __sk_buff` 最小上下文布局（`SocketFilter`）
// ---------------------------------------------------------------------------

/// `SocketFilter` 程序上下文中 `len` 字段偏移（`struct __sk_buff.len`）.
pub const BPF_SKB_CTX_LEN_OFFSET: usize = 0;
/// `SocketFilter` 程序上下文中 `len` 字段宽度.
pub const BPF_SKB_CTX_LEN_SIZE: usize = 4;
/// `SocketFilter` 最小 `__sk_buff` 上下文长度（覆盖至 `cb[5]` 之前）.
pub const BPF_SKB_CTX_MIN_SIZE: usize = 68;

// ---------------------------------------------------------------------------
// union bpf_attr 字段偏移（BPF_OBJ_GET_INFO_BY_FD）
// ---------------------------------------------------------------------------

/// `BPF_OBJ_GET_INFO_BY_FD` 最小 attr 长度.
pub const BPF_OBJ_GET_INFO_ATTR_MIN_SIZE: usize = 16;
/// 对象信息 attr 中 `bpf_fd` 偏移.
pub const BPF_OBJ_GET_INFO_BPF_FD: usize = 0;
/// 对象信息 attr 中 `info_len` 偏移.
pub const BPF_OBJ_GET_INFO_INFO_LEN: usize = 4;
/// 对象信息 attr 中 `info` 指针偏移.
pub const BPF_OBJ_GET_INFO_INFO: usize = 8;

// ---------------------------------------------------------------------------
// bpf_map_info / bpf_prog_info 布局
// ---------------------------------------------------------------------------

/// `struct bpf_map_info` — map 元数据.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BpfMapInfo {
    /// map 类型（`BPF_MAP_TYPE_*`）.
    pub type_: u32,
    /// 内核对象 ID.
    pub id: u32,
    /// key 字节数.
    pub key_size: u32,
    /// value 字节数.
    pub value_size: u32,
    /// 最大条目数.
    pub max_entries: u32,
    /// 创建标志.
    pub map_flags: u32,
    /// 对象名（NUL 填充）.
    pub name: [u8; BPF_OBJ_NAME_LEN],
    /// 关联网卡 ifindex.
    pub ifindex: u32,
    /// BTF vmlinux value type id.
    pub btf_vmlinux_value_type_id: u32,
    /// 所属网络命名空间设备号.
    pub netns_dev: u64,
    /// 所属网络命名空间 inode 号.
    pub netns_ino: u64,
    /// BTF id.
    pub btf_id: u32,
    /// BTF key type id.
    pub btf_key_type_id: u32,
    /// BTF value type id.
    pub btf_value_type_id: u32,
    /// BTF vmlinux id.
    pub btf_vmlinux_id: u32,
    /// map extra 字段.
    pub map_extra: u64,
    /// map 内容哈希（未实现时为 0）.
    pub hash: u64,
    /// map 内容哈希长度.
    pub hash_size: u32,
    /// 对齐保留字段.
    pub pad: u32,
}

/// `struct bpf_prog_info` — 程序元数据.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct BpfProgInfo {
    /// 程序类型（`BPF_PROG_TYPE_*`）.
    pub type_: u32,
    /// 内核对象 ID.
    pub id: u32,
    /// 程序标签（未实现时为 0）.
    pub tag: [u8; BPF_TAG_SIZE],
    /// JIT 后指令长度（解释器为 0）.
    pub jited_prog_len: u32,
    /// 翻译后指令长度（未实现时为 0）.
    pub xlated_prog_len: u32,
    /// JIT 后指令缓冲区指针.
    pub jited_prog_insns: u64,
    /// 翻译后指令缓冲区指针.
    pub xlated_prog_insns: u64,
    /// 加载时间（ns since boottime）.
    pub load_time: u64,
    /// 创建者 uid.
    pub created_by_uid: u32,
    /// 引用 map ID 数量.
    pub nr_map_ids: u32,
    /// 引用 map ID 缓冲区指针.
    pub map_ids: u64,
    /// 程序名（NUL 填充）.
    pub name: [u8; BPF_OBJ_NAME_LEN],
    /// 关联网卡 ifindex.
    pub ifindex: u32,
    /// GPL 兼容位（bit0；其余保留）.
    pub gpl_compatible: u32,
    /// 所属网络命名空间设备号.
    pub netns_dev: u64,
    /// 所属网络命名空间 inode 号.
    pub netns_ino: u64,
    /// JIT ksym 数量.
    pub nr_jited_ksyms: u32,
    /// JIT 函数长度数量.
    pub nr_jited_func_lens: u32,
    /// JIT ksym 缓冲区指针.
    pub jited_ksyms: u64,
    /// JIT 函数长度缓冲区指针.
    pub jited_func_lens: u64,
    /// BTF id.
    pub btf_id: u32,
    /// 函数信息记录大小.
    pub func_info_rec_size: u32,
    /// 函数信息缓冲区指针.
    pub func_info: u64,
    /// 函数信息数量.
    pub nr_func_info: u32,
    /// 行信息数量.
    pub nr_line_info: u32,
    /// 行信息缓冲区指针.
    pub line_info: u64,
    /// JIT 行信息缓冲区指针.
    pub jited_line_info: u64,
    /// JIT 行信息数量.
    pub nr_jited_line_info: u32,
    /// 行信息记录大小.
    pub line_info_rec_size: u32,
    /// JIT 行信息记录大小.
    pub jited_line_info_rec_size: u32,
    /// 程序标签数量.
    pub nr_prog_tags: u32,
    /// 程序标签缓冲区指针.
    pub prog_tags: u64,
    /// 运行总时间（ns）.
    pub run_time_ns: u64,
    /// 运行次数.
    pub run_cnt: u64,
    /// 递归未命中次数.
    pub recursion_misses: u64,
    /// 验证指令数.
    pub verified_insns: u32,
    /// attach BTF 对象 ID.
    pub attach_btf_obj_id: u32,
    /// attach BTF ID.
    pub attach_btf_id: u32,
    /// 对齐保留字段.
    pub pad: u32,
}

/// `struct bpf_map_info` 中 `type` 偏移.
pub const BPF_MAP_INFO_TYPE: usize = 0;
/// `struct bpf_map_info` 中 `id` 偏移.
pub const BPF_MAP_INFO_ID: usize = 4;
/// `struct bpf_map_info` 中 `key_size` 偏移.
pub const BPF_MAP_INFO_KEY_SIZE: usize = 8;
/// `struct bpf_map_info` 中 `value_size` 偏移.
pub const BPF_MAP_INFO_VALUE_SIZE: usize = 12;
/// `struct bpf_map_info` 中 `max_entries` 偏移.
pub const BPF_MAP_INFO_MAX_ENTRIES: usize = 16;
/// `struct bpf_map_info` 中 `map_flags` 偏移.
pub const BPF_MAP_INFO_MAP_FLAGS: usize = 20;
/// `struct bpf_map_info` 中 `name` 偏移.
pub const BPF_MAP_INFO_NAME: usize = 24;

/// `struct bpf_prog_info` 中 `type` 偏移.
pub const BPF_PROG_INFO_TYPE: usize = 0;
/// `struct bpf_prog_info` 中 `id` 偏移.
pub const BPF_PROG_INFO_ID: usize = 4;
/// `struct bpf_prog_info` 中 `name` 偏移.
pub const BPF_PROG_INFO_NAME: usize = 64;
/// `struct bpf_prog_info` 中 `gpl_compatible` 位域偏移.
pub const BPF_PROG_INFO_GPL_COMPATIBLE: usize = 84;

/// `sizeof(struct bpf_map_info)`.
pub const BPF_MAP_INFO_SIZE: usize = 104;
/// `sizeof(struct bpf_prog_info)`.
pub const BPF_PROG_INFO_SIZE: usize = 232;

const _: () = assert!(BPF_MAP_INFO_SIZE == core::mem::size_of::<BpfMapInfo>());
const _: () = assert!(BPF_PROG_INFO_SIZE == core::mem::size_of::<BpfProgInfo>());
const _: () = assert!(core::mem::offset_of!(BpfMapInfo, id) == 4);
const _: () = assert!(core::mem::offset_of!(BpfMapInfo, name) == 24);
const _: () = assert!(core::mem::offset_of!(BpfMapInfo, netns_dev) == 48);
const _: () = assert!(core::mem::offset_of!(BpfMapInfo, map_extra) == 80);
const _: () = assert!(core::mem::offset_of!(BpfMapInfo, hash_size) == 96);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, id) == 4);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, jited_prog_len) == 16);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, load_time) == 40);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, name) == 64);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, netns_dev) == 88);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, btf_id) == 128);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, run_time_ns) == 192);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, verified_insns) == 216);
const _: () = assert!(core::mem::offset_of!(BpfProgInfo, attach_btf_id) == 224);
