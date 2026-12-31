//! eBPF — 扩展伯克利包过滤器
//!
//! ## 设计
//!
//! 提供 eBPF 程序加载、验证、执行和 Map 管理.
//!
//! ### 与 Linux 的差异
//!
//! 1. **ABI**: 命令号、map/prog 枚举值、attr 偏移与 helper 编号对齐 Linux
//!    `bpf(2)` UAPI（值域单源见 `edgine_abi::bpf`）；首期只开放 Hash/Array
//!    map 与 SocketFilter/Kprobe/Tracepoint 程序，未支持类型在入口 fail-closed.
//! 2. **对象所有权**: 本模块只负责对象机制；fd 归属、`close` 回收与 attr
//!    解析由 `functions::debug::ebpf` 经进程 fd 表完成.
//! 3. **验证器**: 采用简化验证 — 有界循环 + 寄存器类型追踪,
//!    不做 Linux 的完整路径敏感分析
//! 4. **JIT**: 当前仅解释执行, JIT 编译后续实现
//! 5. **Helper**: 仅实现基础 helper 子集, 不支持全部 Linux helper
//!
//! ### 架构
//!
//! ```text
//! 用户态 → functions::debug::ebpf::bpf_syscall()
//!              ├── 进程 fd 表 → BpfMapFile / BpfProgFile
//!              └── BpfSubsystem（机制：验证器注入、对象创建）
//!                      ├── BpfMap (HashMap / ArrayMap)
//!                      ├── BpfProg (insns + type)
//!                      ├── BpfVerifier (安全检查)
//!                      └── BpfInterpreter (执行引擎)
//! ```
//!
//! ## SAFETY
//!
//! 本模块属于 privileged/TCB, 允许 unsafe.
//! 验证器保证程序安全 (无越界/无限循环/非法内存访问).
//! Map 操作通过 Mutex 保护.

// P-59 裁定 ①: 本模块 F8 存量清零, 转由编译器硬执法 (无基线、无豁免).
#![deny(missing_docs)]

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::privileged::sync::IrqSpinLock;

// ============================================================================
// 常量
// ============================================================================

/// eBPF 最大指令数
pub const BPF_MAX_INSNS: u32 = 4096;
/// 最大 Map 数量
pub const BPF_MAX_MAPS: u32 = 1024;
/// 最大程序数量
pub const BPF_MAX_PROGS: u32 = 1024;
/// 单个 Map 的 key 最大字节数.
pub const BPF_MAX_KEY_SIZE: u32 = 512;
/// 单个 Map 的 value 最大字节数.
pub const BPF_MAX_VALUE_SIZE: u32 = 4096;
/// 单个 Map 的最大条目数.
pub const BPF_MAX_ENTRIES: u32 = 65_536;
/// 单个 Map 的预估内存配额上限（字节，含槽位/节点元数据）.
pub const BPF_MAX_MAP_BYTES: usize = 4 * 1024 * 1024;
/// 每个 map 条目的保守元数据开销估算（字节）.
const BPF_MAP_ENTRY_OVERHEAD_BYTES: usize = 32;
/// 最大验证路径深度
pub const BPF_MAX_PATH_DEPTH: u32 = 64;
/// 单次解释执行允许的最大指令步数 (运行时 fuel 预算).
///
/// 验证器只做静态有界性检查; 回边、循环与 helper 调用仍需运行时硬预算,
/// 超过该值立即返回 [`BpfRunError::InstructionBudgetExceeded`]。
pub const BPF_MAX_EXEC_INSNS: u32 = 1_000_000;
/// `bpf_trace_printk` marker 允许的最大格式串字节数.
const BPF_TRACE_PRINTK_MAX_FMT_SIZE: usize = 256;
/// 最大栈深度 (字节)
pub const BPF_STACK_SIZE: usize = 512;
/// eBPF 寄存器数量
pub const BPF_REG_NUM: usize = 11;

// ============================================================================
// BPF 指令集
// ============================================================================

/// eBPF 指令操作码 — 高 3 bit = class, 低 5 bit = operation
pub mod opcode {
    // Classes
    /// 直接加载指令类 (含 64 位立即数加载).
    pub const LD: u8 = 0x00;
    /// 以源寄存器加偏移加载的指令类.
    pub const LDX: u8 = 0x01;
    /// 向内存写入立即数的存储指令类.
    pub const ST: u8 = 0x02;
    /// 把源寄存器值写入内存的存储指令类.
    pub const STX: u8 = 0x03;
    /// 32 位算术逻辑指令类.
    pub const ALU: u8 = 0x04;
    /// 64 位跳转指令类.
    pub const JMP: u8 = 0x05;
    /// 32 位跳转指令类.
    pub const JMP32: u8 = 0x06;
    /// 64 位算术逻辑指令类.
    pub const ALU64: u8 = 0x07;

    // Size modifiers
    /// 宽度修饰: 32 位访问.
    pub const W: u8 = 0x00;
    /// 宽度修饰: 16 位访问.
    pub const H: u8 = 0x08;
    /// 宽度修饰: 8 位访问.
    pub const B: u8 = 0x10;
    /// 宽度修饰: 64 位访问.
    pub const DW: u8 = 0x18;

    // Mode modifiers (for LD/ST)
    /// LD/ST 模式位: 立即数寻址.
    pub const IMM: u8 = 0x00;
    /// LD 模式位: 以报文绝对偏移寻址.
    pub const ABS: u8 = 0x20;
    /// LD 模式位: 以源寄存器值加偏移寻址.
    pub const IND: u8 = 0x40;
    /// LD/ST 模式位: 以源寄存器加偏移访问内存.
    pub const MEM: u8 = 0x60;
    /// STX 模式位: 原子内存操作.
    pub const ATOMIC: u8 = 0xc0;

    // ALU operations
    /// 加法.
    pub const ADD: u8 = 0x00;
    /// 减法.
    pub const SUB: u8 = 0x10;
    /// 乘法.
    pub const MUL: u8 = 0x20;
    /// 无符号除法 (除数为 0 时结果取 0).
    pub const DIV: u8 = 0x30;
    /// 按位或.
    pub const OR: u8 = 0x40;
    /// 按位与.
    pub const AND: u8 = 0x50;
    /// 左移.
    pub const LSH: u8 = 0x60;
    /// 逻辑右移.
    pub const RSH: u8 = 0x70;
    /// 取补 (按位取反后加一).
    pub const NEG: u8 = 0x80;
    /// 无符号取模 (除数为 0 时结果取 0).
    pub const MOD: u8 = 0x90;
    /// 按位异或.
    pub const XOR: u8 = 0xa0;
    /// 传送 (源操作数写入目的寄存器).
    pub const MOV: u8 = 0xb0;
    /// 算术右移 (保留符号位).
    pub const ARSH: u8 = 0xc0;
    /// 字节序转换 (按立即数选择 16/32/64 位).
    pub const END: u8 = 0xd0;

    // JMP operations
    /// 无条件跳转.
    pub const JA: u8 = 0x00;
    /// 相等时跳转.
    pub const JEQ: u8 = 0x10;
    /// 无符号大于时跳转.
    pub const JGT: u8 = 0x20;
    /// 无符号大于等于时跳转.
    pub const JGE: u8 = 0x30;
    /// 按位与非零时跳转.
    pub const JSET: u8 = 0x40;
    /// 不相等时跳转.
    pub const JNE: u8 = 0x50;
    /// 有符号大于时跳转.
    pub const JSGT: u8 = 0x60;
    /// 有符号大于等于时跳转.
    pub const JSGE: u8 = 0x70;
    /// 调用 helper 函数.
    pub const CALL: u8 = 0x80;
    /// 结束程序并返回 R0.
    pub const EXIT: u8 = 0x90;
    /// 无符号小于时跳转.
    pub const JLT: u8 = 0xa0;
    /// 无符号小于等于时跳转.
    pub const JLE: u8 = 0xb0;
    /// 有符号小于时跳转.
    pub const JSLT: u8 = 0xc0;
    /// 有符号小于等于时跳转.
    pub const JSLE: u8 = 0xd0;

    // Source modifier
    /// 源操作数修饰: 立即数.
    pub const K: u8 = 0x00;
    /// 源操作数修饰: 寄存器.
    pub const X: u8 = 0x08;
}

/// eBPF 8-byte 指令格式
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct BpfInsn {
    /// 操作码: 高 3 位为指令类, 低 5 位为具体操作.
    pub op: u8,
    /// 寄存器打包字节: 低 4 位目的寄存器, 高 4 位源寄存器.
    pub dst_reg: u8,
    /// 跳转偏移或内存访问偏移 (有符号 16 位).
    pub off: i16,
    /// 立即数 (有符号 32 位).
    pub imm: i32,
}

impl BpfInsn {
    /// 按操作码、目的/源寄存器编号、偏移与立即数组装一条指令.
    #[must_use]
    pub fn new(op: u8, dst: u8, src: u8, off: i16, imm: i32) -> Self {
        Self {
            op,
            dst_reg: (dst & 0xf) | ((src & 0xf) << 4),
            off,
            imm,
        }
    }

    /// 取目的寄存器编号 (低 4 位).
    #[must_use]
    pub fn dst(self) -> u8 {
        self.dst_reg & 0xf
    }
    /// 取源寄存器编号 (高 4 位).
    #[must_use]
    pub fn src(self) -> u8 {
        (self.dst_reg >> 4) & 0xf
    }
    /// 取指令类码 (操作码低 3 位).
    #[must_use]
    pub fn class(self) -> u8 {
        self.op & 0x07
    }
}

// ============================================================================
// BPF 寄存器
// ============================================================================

/// eBPF 寄存器编号
pub mod reg {
    /// 返回值寄存器.
    pub const R0: usize = 0;
    /// 第 1 个参数 (程序入口处为上下文指针).
    pub const R1: usize = 1;
    /// 第 2 个参数.
    pub const R2: usize = 2;
    /// 第 3 个参数.
    pub const R3: usize = 3;
    /// 第 4 个参数.
    pub const R4: usize = 4;
    /// 第 5 个参数.
    pub const R5: usize = 5;
    /// 被调用者保存寄存器 6.
    pub const R6: usize = 6;
    /// 被调用者保存寄存器 7.
    pub const R7: usize = 7;
    /// 被调用者保存寄存器 8.
    pub const R8: usize = 8;
    /// 被调用者保存寄存器 9.
    pub const R9: usize = 9;
    /// 栈帧指针, 只读.
    pub const R10: usize = 10;
}

// ============================================================================
// BPF 程序类型
// ============================================================================

/// eBPF 程序类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum BpfProgType {
    /// Socket 过滤器（Linux `BPF_PROG_TYPE_SOCKET_FILTER`）.
    SocketFilter = 1,
    /// Kprobe 跟踪点（Linux `BPF_PROG_TYPE_KPROBE`）.
    Kprobe = 2,
    /// Tracepoint 跟踪（Linux `BPF_PROG_TYPE_TRACEPOINT`）.
    Tracepoint = 5,
}

impl BpfProgType {
    /// 由 u32 程序类型值解析枚举; 未知或首期未支持的类型返回 `None`.
    #[must_use]
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            edgine_abi::bpf::BPF_PROG_TYPE_SOCKET_FILTER => Some(Self::SocketFilter),
            edgine_abi::bpf::BPF_PROG_TYPE_KPROBE => Some(Self::Kprobe),
            edgine_abi::bpf::BPF_PROG_TYPE_TRACEPOINT => Some(Self::Tracepoint),
            _ => None,
        }
    }
}

// ============================================================================
// BPF Map
// ============================================================================

/// Per-CPU value 在用户态缓冲区中的对齐步长（Linux `round_up(value_size, 8)`）.
#[must_use]
pub fn percpu_value_stride(value_size: u32) -> usize {
    let value = usize::try_from(value_size).unwrap_or(usize::MAX);
    value.saturating_add(7) & !7
}

/// 当前 CPU 槽位数（至少 1，与 map 创建时快照一致）.
fn map_cpu_count() -> u32 {
    crate::privileged::smp::get_cpu_count().max(1)
}

/// Per-CPU map 用户态 `lookup`/`update` 缓冲区字节数:
/// `round_up(value_size, 8) * num_cpus`.
#[must_use]
pub fn percpu_user_buffer_size(value_size: u32) -> usize {
    percpu_value_stride(value_size)
        .saturating_mul(usize::try_from(map_cpu_count()).unwrap_or(usize::MAX))
}

/// Map 元数据快照，供验证器在加载期按 map fd 解析 map value 指针边界.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BpfMapMeta {
    /// 加载期当前进程 fd（与程序 R1 中的标量 map fd 对应）.
    pub fd: u32,
    /// Map 全局对象编号.
    pub id: u32,
    /// Map 类型.
    pub map_type: BpfMapType,
    /// Key 字节数.
    pub key_size: u32,
    /// 单 CPU/单元素 value 字节数.
    pub value_size: u32,
    /// 最大条目数.
    pub max_entries: u32,
}

/// BPF Map 类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum BpfMapType {
    /// 哈希表（Linux `BPF_MAP_TYPE_HASH`）.
    Hash = 1,
    /// 数组（Linux `BPF_MAP_TYPE_ARRAY`）.
    Array = 2,
    /// 程序数组（Linux `BPF_MAP_TYPE_PROG_ARRAY`，首期未支持）.
    ProgArray = 3,
    /// perf event 数组（Linux `BPF_MAP_TYPE_PERF_EVENT_ARRAY`，首期未支持）.
    PerfEventArray = 4,
    /// Per-CPU 哈希表（Linux `BPF_MAP_TYPE_PERCPU_HASH`）.
    PerCpuHash = 5,
    /// Per-CPU 数组（Linux `BPF_MAP_TYPE_PERCPU_ARRAY`）.
    PerCpuArray = 6,
}

impl BpfMapType {
    /// 由 u32 Map 类型值解析 Linux 枚举; 未知值返回 `None`.
    #[must_use]
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            edgine_abi::bpf::BPF_MAP_TYPE_HASH => Some(Self::Hash),
            edgine_abi::bpf::BPF_MAP_TYPE_ARRAY => Some(Self::Array),
            edgine_abi::bpf::BPF_MAP_TYPE_PROG_ARRAY => Some(Self::ProgArray),
            edgine_abi::bpf::BPF_MAP_TYPE_PERF_EVENT_ARRAY => Some(Self::PerfEventArray),
            edgine_abi::bpf::BPF_MAP_TYPE_PERCPU_HASH => Some(Self::PerCpuHash),
            edgine_abi::bpf::BPF_MAP_TYPE_PERCPU_ARRAY => Some(Self::PerCpuArray),
            _ => None,
        }
    }

    /// 当前是否已有完整实现；未实现类型必须 fail-closed，禁止静默退化.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        matches!(
            self,
            Self::Hash | Self::Array | Self::PerCpuHash | Self::PerCpuArray
        )
    }

    /// 是否为 Per-CPU map 类型.
    #[must_use]
    pub const fn is_percpu(self) -> bool {
        matches!(self, Self::PerCpuHash | Self::PerCpuArray)
    }
}

/// 全局 BPF 对象编号分配（map/prog 共用，从 1 递增）.
fn next_bpf_object_id() -> u32 {
    static NEXT_BPF_OBJECT_ID: AtomicU32 = AtomicU32::new(1);
    NEXT_BPF_OBJECT_ID.fetch_add(1, Ordering::AcqRel)
}

/// BPF Map 定义
#[derive(Debug)]
pub struct BpfMapDef {
    /// 全局对象编号（从 1 递增）.
    pub id: u32,
    /// Map 类型（哈希/数组/Per-CPU 哈希/Per-CPU 数组）.
    pub map_type: BpfMapType,
    /// 键的固定字节数.
    pub key_size: u32,
    /// 单 CPU/单元素值的固定字节数.
    pub value_size: u32,
    /// 最大条目数: 数组为容量, 哈希表为插入上限.
    pub max_entries: u32,
    /// 对象名（Linux `map_name`，NUL 填充）.
    pub name: [u8; 16],
    /// Per-CPU 槽位数（非 Per-CPU map 固定为 1）.
    pub num_cpus: u32,
}

/// Map 内部数据（由自旋锁保护）.
enum BpfMapData {
    /// 哈希表: key → value.
    Hash(BTreeMap<Vec<u8>, Vec<u8>>),
    /// 数组: index → value; 空槽为 `None`.
    Array(Vec<Option<Vec<u8>>>),
    /// Per-CPU 哈希表: key → 每 CPU value.
    PerCpuHash(BTreeMap<Vec<u8>, Vec<Vec<u8>>>),
    /// Per-CPU 数组: index → 每 CPU value.
    PerCpuArray(Vec<Option<Vec<Vec<u8>>>>),
}

/// 锁内完整状态（数据 + 变更代际）.
struct BpfMapInner {
    data: BpfMapData,
    generation: u64,
}

/// BPF Map 实例
pub struct BpfMap {
    def: BpfMapDef,
    bpf_map_inner: IrqSpinLock<BpfMapInner>,
}

/// 计算 Map 的保守内存估算（字节）；仅接受已支持的 map 类型.
fn estimate_map_bytes(
    map_type: BpfMapType,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    num_cpus: u32,
) -> Option<usize> {
    let key = usize::try_from(key_size).ok()?;
    let value = usize::try_from(value_size).ok()?;
    let entries = usize::try_from(max_entries).ok()?;
    let cpus = usize::try_from(num_cpus).ok()?;
    let per_entry = match map_type {
        BpfMapType::Hash => key
            .checked_add(value)?
            .checked_add(BPF_MAP_ENTRY_OVERHEAD_BYTES)?,
        BpfMapType::Array => value.checked_add(core::mem::size_of::<Option<Vec<u8>>>())?,
        BpfMapType::PerCpuHash => key
            .checked_add(value.checked_mul(cpus)?)?
            .checked_add(BPF_MAP_ENTRY_OVERHEAD_BYTES)?,
        BpfMapType::PerCpuArray => value
            .checked_mul(cpus)?
            .checked_add(core::mem::size_of::<Option<Vec<Vec<u8>>>>())?,
        _ => return None,
    };
    entries.checked_mul(per_entry)
}

/// 校验 Map 创建参数：上限违例返回 `EINVAL`，内存配额超限返回 `ENOMEM`.
fn validate_map_params(
    map_type: BpfMapType,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
    num_cpus: u32,
) -> Result<(), i64> {
    if !map_type.is_supported() {
        return Err(-(95i64));
    }
    if key_size == 0
        || value_size == 0
        || max_entries == 0
        || num_cpus == 0
        || key_size > BPF_MAX_KEY_SIZE
        || value_size > BPF_MAX_VALUE_SIZE
        || max_entries > BPF_MAX_ENTRIES
    {
        return Err(-(22i64));
    }
    if matches!(map_type, BpfMapType::Array | BpfMapType::PerCpuArray)
        && !matches!(key_size, 1 | 2 | 4 | 8)
    {
        return Err(-(22i64));
    }
    let Some(bytes) = estimate_map_bytes(map_type, key_size, value_size, max_entries, num_cpus)
    else {
        return Err(-(12i64));
    };
    if bytes > BPF_MAX_MAP_BYTES {
        return Err(-(12i64));
    }
    Ok(())
}

/// 可失败分配并复制字节数组；分配失败返回 `ENOMEM`.
fn try_copy_bytes(bytes: &[u8]) -> Result<Vec<u8>, i64> {
    let mut out = Vec::new();
    out.try_reserve_exact(bytes.len()).map_err(|_| -(12i64))?;
    out.extend_from_slice(bytes);
    Ok(out)
}

/// 分配 `num_cpus` 个零初始化的 `value_size` 字节槽.
fn alloc_cpu_values(num_cpus: u32, value_size: u32) -> Result<Vec<Vec<u8>>, i64> {
    let cpus = usize::try_from(num_cpus).map_err(|_| -(12i64))?;
    let size = usize::try_from(value_size).map_err(|_| -(12i64))?;
    let mut out = Vec::new();
    out.try_reserve_exact(cpus).map_err(|_| -(12i64))?;
    for _ in 0..cpus {
        let mut slot = Vec::new();
        slot.try_reserve_exact(size).map_err(|_| -(12i64))?;
        slot.resize(size, 0);
        out.push(slot);
    }
    Ok(out)
}

/// 解析并校验 map update flags（Linux 仅接受 ANY/NOEXIST/EXIST）.
fn validate_update_flags(flags: u64) -> Result<(), i64> {
    if matches!(
        flags,
        edgine_abi::bpf::BPF_ANY | edgine_abi::bpf::BPF_NOEXIST | edgine_abi::bpf::BPF_EXIST
    ) {
        Ok(())
    } else {
        Err(-(22i64))
    }
}

/// 判断条件更新 flags 与条目是否存在是否兼容.
fn check_update_flags(exists: bool, flags: u64) -> Result<(), i64> {
    match flags {
        edgine_abi::bpf::BPF_NOEXIST if exists => Err(-(17i64)), // EEXIST
        edgine_abi::bpf::BPF_EXIST if !exists => Err(-(2i64)),   // ENOENT
        _ => Ok(()),
    }
}

impl BpfMap {
    /// 创建新的 BPF Map（对象名置零）.
    ///
    /// # Errors
    ///
    /// - `-EOPNOTSUPP`: 未支持 map 类型
    /// - `-EINVAL`: 零值、超过 key/value/entries 上限或 Array 非 1/2/4/8 `key_size`
    /// - `-ENOMEM`: 内存配额超限或预分配失败
    pub fn create(
        map_type: BpfMapType,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
    ) -> Result<Self, i64> {
        Self::create_with_name(map_type, key_size, value_size, max_entries, [0u8; 16])
    }

    /// 创建带对象名的新 BPF Map；参数/配额校验见 `validate_map_params`.
    ///
    /// # Errors
    ///
    /// 同 [`BpfMap::create`]；Array/Per-CPU 预分配走 `try_reserve_exact`，失败返回
    /// `-ENOMEM` 而不 panic.
    pub fn create_with_name(
        map_type: BpfMapType,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        name: [u8; 16],
    ) -> Result<Self, i64> {
        let num_cpus = if map_type.is_percpu() {
            map_cpu_count()
        } else {
            1
        };
        Self::create_with_name_and_cpus(map_type, key_size, value_size, max_entries, name, num_cpus)
    }

    /// 以显式 CPU 槽位数创建 Map（供创建路径与双 CPU 单元测试复用）.
    fn create_with_name_and_cpus(
        map_type: BpfMapType,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        name: [u8; 16],
        num_cpus: u32,
    ) -> Result<Self, i64> {
        validate_map_params(map_type, key_size, value_size, max_entries, num_cpus)?;
        let def = BpfMapDef {
            id: next_bpf_object_id(),
            map_type,
            key_size,
            value_size,
            max_entries,
            name,
            num_cpus,
        };
        let data = match map_type {
            BpfMapType::Hash => BpfMapData::Hash(BTreeMap::new()),
            BpfMapType::Array => {
                let entries = usize::try_from(max_entries).map_err(|_| -(12i64))?;
                let mut data = Vec::new();
                data.try_reserve_exact(entries).map_err(|_| -(12i64))?;
                data.resize(entries, None);
                BpfMapData::Array(data)
            }
            BpfMapType::PerCpuHash => BpfMapData::PerCpuHash(BTreeMap::new()),
            BpfMapType::PerCpuArray => {
                let entries = usize::try_from(max_entries).map_err(|_| -(12i64))?;
                let mut data = Vec::new();
                data.try_reserve_exact(entries).map_err(|_| -(12i64))?;
                data.resize(entries, None);
                BpfMapData::PerCpuArray(data)
            }
            BpfMapType::ProgArray | BpfMapType::PerfEventArray => return Err(-(95i64)),
        };
        Ok(Self {
            def,
            bpf_map_inner: IrqSpinLock::named_lazy(
                "BPF_MAP.bpf_map_inner",
                BpfMapInner {
                    data,
                    generation: 0,
                },
            ),
        })
    }

    /// 查找元素（非 Per-CPU 读唯一槽；Per-CPU 读当前 CPU 槽）并复制到 `value_out`.
    pub fn lookup(&self, key: &[u8], value_out: &mut [u8]) -> bool {
        let cpu = if self.def.map_type.is_percpu() {
            crate::privileged::smp::current_cpu_index()
        } else {
            0
        };
        self.lookup_current_cpu(key, cpu, value_out).is_some()
    }

    /// 查找当前 CPU（Per-CPU map）或唯一槽值，返回条目代际.
    pub fn lookup_current_cpu(&self, key: &[u8], cpu: u32, value_out: &mut [u8]) -> Option<u64> {
        if key.len() != self.def.key_size as usize {
            return None;
        }
        let inner = self.bpf_map_inner.lock();
        match &inner.data {
            BpfMapData::Hash(map) => map.get(key).map(|v| {
                let copy_len = core::cmp::min(v.len(), value_out.len());
                value_out[..copy_len].copy_from_slice(&v[..copy_len]);
                inner.generation
            }),
            BpfMapData::Array(array) => {
                let idx = Self::key_to_index(key, self.def.key_size)?;
                array.get(idx)?.as_ref().map(|v| {
                    let copy_len = core::cmp::min(v.len(), value_out.len());
                    value_out[..copy_len].copy_from_slice(&v[..copy_len]);
                    inner.generation
                })
            }
            BpfMapData::PerCpuHash(map) => {
                let cpu_idx = usize::try_from(cpu).ok()?;
                if cpu_idx >= self.def.num_cpus as usize {
                    return None;
                }
                map.get(key).and_then(|slots| slots.get(cpu_idx)).map(|v| {
                    let copy_len = core::cmp::min(v.len(), value_out.len());
                    value_out[..copy_len].copy_from_slice(&v[..copy_len]);
                    inner.generation
                })
            }
            BpfMapData::PerCpuArray(array) => {
                let idx = Self::key_to_index(key, self.def.key_size)?;
                let cpu_idx = usize::try_from(cpu).ok()?;
                if cpu_idx >= self.def.num_cpus as usize {
                    return None;
                }
                array
                    .get(idx)?
                    .as_ref()
                    .and_then(|slots| slots.get(cpu_idx))
                    .map(|v| {
                        let copy_len = core::cmp::min(v.len(), value_out.len());
                        value_out[..copy_len].copy_from_slice(&v[..copy_len]);
                        inner.generation
                    })
            }
        }
    }

    /// 用户态 `MAP_LOOKUP_ELEM`：非 Per-CPU 复制单值；Per-CPU 按
    /// `round_up(value_size, 8) * num_cpus` 写出全部 CPU 槽（空洞填 0）.
    ///
    /// 返回条目代际；未找到返回 `None`.
    pub fn lookup_all_cpus(&self, key: &[u8], value_out: &mut [u8]) -> Option<u64> {
        if !self.def.map_type.is_percpu() {
            return self.lookup_current_cpu(key, 0, value_out);
        }
        let stride = percpu_value_stride(self.def.value_size);
        let required = stride.checked_mul(self.def.num_cpus as usize)?;
        if value_out.len() < required {
            return None;
        }
        let inner = self.bpf_map_inner.lock();
        let generation = inner.generation;
        match &inner.data {
            BpfMapData::PerCpuHash(map) => {
                if key.len() != self.def.key_size as usize {
                    return None;
                }
                let slots = map.get(key)?;
                for (cpu, slot) in slots.iter().enumerate().take(self.def.num_cpus as usize) {
                    let base = cpu * stride;
                    value_out[base..base + stride].fill(0);
                    value_out[base..base + slot.len()].copy_from_slice(slot);
                }
                Some(generation)
            }
            BpfMapData::PerCpuArray(array) => {
                let idx = Self::key_to_index(key, self.def.key_size)?;
                let slots = array.get(idx)?.as_ref()?;
                for (cpu, slot) in slots.iter().enumerate().take(self.def.num_cpus as usize) {
                    let base = cpu * stride;
                    value_out[base..base + stride].fill(0);
                    value_out[base..base + slot.len()].copy_from_slice(slot);
                }
                Some(generation)
            }
            _ => None,
        }
    }

    /// 更新/插入元素（使用 `BPF_ANY`；Per-CPU map 更新当前 CPU 槽）.
    ///
    /// # Errors
    ///
    /// - `-EINVAL`: key/value 长度不匹配、Hash 已满、Array 索引越界或 flags 非法
    /// - `-ENOMEM`: 键值副本分配失败
    pub fn update(&self, key: &[u8], value: &[u8]) -> Result<(), i64> {
        let cpu = if self.def.map_type.is_percpu() {
            crate::privileged::smp::current_cpu_index()
        } else {
            0
        };
        self.update_current_cpu(key, value, cpu, edgine_abi::bpf::BPF_ANY)
            .map(|_| ())
    }

    /// 更新/插入单个 CPU 槽（Helper 路径；非 Per-CPU 时 `cpu` 忽略）.
    ///
    /// # Errors
    ///
    /// - `-EINVAL`: 参数/索引/flags 非法或 Hash 满
    /// - `-EEXIST` / `-ENOENT`: `BPF_NOEXIST` / `BPF_EXIST` 条件不满足
    /// - `-ENOMEM`: 副本或 Per-CPU 槽分配失败
    pub fn update_current_cpu(
        &self,
        key: &[u8],
        value: &[u8],
        cpu: u32,
        flags: u64,
    ) -> Result<u64, i64> {
        validate_update_flags(flags)?;
        if key.len() != self.def.key_size as usize || value.len() != self.def.value_size as usize {
            return Err(-(22i64));
        }
        if self.def.map_type.is_percpu() && cpu >= self.def.num_cpus {
            return Err(-(22i64));
        }
        let value_copy = try_copy_bytes(value)?;
        let key_copy = try_copy_bytes(key)?;
        let mut inner = self.bpf_map_inner.lock();
        match &mut inner.data {
            BpfMapData::Hash(map) => {
                let exists = map.contains_key(key);
                check_update_flags(exists, flags)?;
                if !exists && map.len() >= self.def.max_entries as usize {
                    return Err(-(22i64));
                }
                if let Some(slot) = map.get_mut(key) {
                    slot.copy_from_slice(&value_copy);
                } else {
                    map.insert(key_copy, value_copy);
                }
            }
            BpfMapData::Array(array) => {
                let idx = Self::key_to_index(key, self.def.key_size).ok_or(-(22i64))?;
                let slot = array.get_mut(idx).ok_or(-(22i64))?;
                let exists = slot.is_some();
                check_update_flags(exists, flags)?;
                *slot = Some(value_copy);
            }
            BpfMapData::PerCpuHash(map) => {
                let exists = map.contains_key(key);
                check_update_flags(exists, flags)?;
                let cpu_idx = cpu as usize;
                if let Some(slots) = map.get_mut(key) {
                    slots[cpu_idx] = value_copy;
                } else {
                    if map.len() >= self.def.max_entries as usize {
                        return Err(-(22i64));
                    }
                    let mut slots = alloc_cpu_values(self.def.num_cpus, self.def.value_size)?;
                    slots[cpu_idx] = value_copy;
                    map.insert(key_copy, slots);
                }
            }
            BpfMapData::PerCpuArray(array) => {
                let idx = Self::key_to_index(key, self.def.key_size).ok_or(-(22i64))?;
                let slot = array.get_mut(idx).ok_or(-(22i64))?;
                let exists = slot.is_some();
                check_update_flags(exists, flags)?;
                let cpu_idx = cpu as usize;
                if let Some(slots) = slot {
                    slots[cpu_idx] = value_copy;
                } else {
                    let mut slots = alloc_cpu_values(self.def.num_cpus, self.def.value_size)?;
                    slots[cpu_idx] = value_copy;
                    *slot = Some(slots);
                }
            }
        }
        inner.generation = inner.generation.wrapping_add(1);
        Ok(inner.generation)
    }

    /// 用户态 `MAP_UPDATE_ELEM`：非 Per-CPU 单值；Per-CPU 输入为
    /// `round_up(value_size, 8) * num_cpus` 字节并一次性写入全部 CPU 槽.
    ///
    /// # Errors
    ///
    /// 同 [`BpfMap::update_current_cpu`]；Per-CPU 缓冲区长度/条件不满足返回错误.
    pub fn update_all_cpus(&self, key: &[u8], value: &[u8], flags: u64) -> Result<u64, i64> {
        if !self.def.map_type.is_percpu() {
            return self.update_current_cpu(key, value, 0, flags);
        }
        validate_update_flags(flags)?;
        if key.len() != self.def.key_size as usize {
            return Err(-(22i64));
        }
        let stride = percpu_value_stride(self.def.value_size);
        let required = stride
            .checked_mul(self.def.num_cpus as usize)
            .ok_or(-(22i64))?;
        if value.len() != required {
            return Err(-(22i64));
        }
        let mut slots = Vec::new();
        slots
            .try_reserve_exact(self.def.num_cpus as usize)
            .map_err(|_| -(12i64))?;
        for cpu in 0..self.def.num_cpus as usize {
            let base = cpu * stride;
            slots.push(try_copy_bytes(
                &value[base..base + self.def.value_size as usize],
            )?);
        }
        let key_copy = try_copy_bytes(key)?;
        let mut inner = self.bpf_map_inner.lock();
        match &mut inner.data {
            BpfMapData::PerCpuHash(map) => {
                let exists = map.contains_key(key);
                check_update_flags(exists, flags)?;
                if !exists && map.len() >= self.def.max_entries as usize {
                    return Err(-(22i64));
                }
                map.insert(key_copy, slots);
            }
            BpfMapData::PerCpuArray(array) => {
                let idx = Self::key_to_index(key, self.def.key_size).ok_or(-(22i64))?;
                let slot = array.get_mut(idx).ok_or(-(22i64))?;
                let exists = slot.is_some();
                check_update_flags(exists, flags)?;
                *slot = Some(slots);
            }
            _ => return Err(-(22i64)),
        }
        inner.generation = inner.generation.wrapping_add(1);
        Ok(inner.generation)
    }

    /// 删除元素（Per-CPU map 删除全部 CPU 槽）并递增代际.
    pub fn delete_with_generation(&self, key: &[u8]) -> bool {
        if key.len() != self.def.key_size as usize {
            return false;
        }
        let mut inner = self.bpf_map_inner.lock();
        let removed = match &mut inner.data {
            BpfMapData::Hash(map) => map.remove(key).is_some(),
            BpfMapData::Array(array) => Self::key_to_index(key, self.def.key_size)
                .and_then(|idx| array.get_mut(idx))
                .is_some_and(|slot| slot.take().is_some()),
            BpfMapData::PerCpuHash(map) => map.remove(key).is_some(),
            BpfMapData::PerCpuArray(array) => Self::key_to_index(key, self.def.key_size)
                .and_then(|idx| array.get_mut(idx))
                .is_some_and(|slot| slot.take().is_some()),
        };
        if removed {
            inner.generation = inner.generation.wrapping_add(1);
        }
        removed
    }

    /// 删除元素（兼容包装，语义同 [`BpfMap::delete_with_generation`]）.
    pub fn delete(&self, key: &[u8]) -> bool {
        self.delete_with_generation(key)
    }

    /// 当前 map 数据代际；每次成功 update/delete/commit 递增.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.bpf_map_inner.lock().generation
    }

    /// 在代际仍为 `expected_generation` 时原地写回 map value 一段字节.
    ///
    /// 用于解释器 `ST/STX` 写穿 `MapValuePtr`.
    ///
    /// # Errors
    ///
    /// - `-EINVAL`: key 长度不匹配、`bytes` 为空、偏移越界或 Per-CPU CPU 索引非法
    /// - `-EAGAIN`: map 代际已变化，旧 `MapValuePtr` 已失效
    /// - `-ENOENT`: 目标条目不存在
    pub fn commit_value_at_generation(
        &self,
        key: &[u8],
        cpu: u32,
        offset: usize,
        bytes: &[u8],
        expected_generation: u64,
    ) -> Result<u64, i64> {
        if key.len() != self.def.key_size as usize || bytes.is_empty() {
            return Err(-(22i64));
        }
        let Some(end) = offset.checked_add(bytes.len()) else {
            return Err(-(22i64));
        };
        if end > self.def.value_size as usize {
            return Err(-(22i64));
        }
        if self.def.map_type.is_percpu() && cpu >= self.def.num_cpus {
            return Err(-(22i64));
        }
        let mut inner = self.bpf_map_inner.lock();
        if inner.generation != expected_generation {
            return Err(-(11i64)); // EAGAIN
        }
        let target: Option<&mut Vec<u8>> = match &mut inner.data {
            BpfMapData::Hash(map) => map.get_mut(key),
            BpfMapData::Array(array) => Self::key_to_index(key, self.def.key_size)
                .and_then(|idx| array.get_mut(idx))
                .and_then(Option::as_mut),
            BpfMapData::PerCpuHash(map) => map
                .get_mut(key)
                .and_then(|slots| slots.get_mut(cpu as usize)),
            BpfMapData::PerCpuArray(array) => Self::key_to_index(key, self.def.key_size)
                .and_then(|idx| array.get_mut(idx))
                .and_then(Option::as_mut)
                .and_then(|slots| slots.get_mut(cpu as usize)),
        };
        let Some(value) = target else {
            return Err(-(2i64));
        };
        let Some(dst) = value.get_mut(offset..end) else {
            return Err(-(22i64));
        };
        dst.copy_from_slice(bytes);
        inner.generation = inner.generation.wrapping_add(1);
        Ok(inner.generation)
    }

    /// 获取 Map 定义
    pub fn def(&self) -> &BpfMapDef {
        &self.def
    }

    /// 生成带加载期 fd 的只读元数据快照.
    #[must_use]
    pub fn meta_with_fd(&self, fd: u32) -> BpfMapMeta {
        BpfMapMeta {
            fd,
            id: self.def.id,
            map_type: self.def.map_type,
            key_size: self.def.key_size,
            value_size: self.def.value_size,
            max_entries: self.def.max_entries,
        }
    }

    /// 生成 bpffs 普通文件读取视图（`cat` 调试输出）的确定性文本.
    ///
    /// 输出含固定两行 debug 警告头、map 定义与当前条目；总长度不超过
    /// `BPF_MAP_DUMP_MAX_BYTES`（64 KiB），超出后以 `# truncated` 结尾并截断，
    /// 避免单个 fd 的 `read` 生成无界文本。格式非稳定 ABI.
    #[must_use]
    pub fn debug_dump(&self) -> Vec<u8> {
        let mut out = Vec::new();
        dump_append(
            &mut out,
            b"# WARNING!! The output is for debug purpose only\n",
        );
        dump_append(&mut out, b"# WARNING!! The output format will change\n");
        let header = alloc::format!(
            "id={} type={:?} key_size={} value_size={} max_entries={}\n",
            self.def.id,
            self.def.map_type,
            self.def.key_size,
            self.def.value_size,
            self.def.max_entries
        );
        if !dump_append(&mut out, header.as_bytes()) {
            return out;
        }
        let inner = self.bpf_map_inner.lock();
        let complete = match &inner.data {
            BpfMapData::Hash(map) => dump_non_percpu_hash(&mut out, map),
            BpfMapData::Array(array) => dump_array(&mut out, array, self.def.key_size),
            BpfMapData::PerCpuHash(map) => dump_percpu_hash(&mut out, map),
            BpfMapData::PerCpuArray(array) => dump_percpu_array(&mut out, array, self.def.key_size),
        };
        if !complete {
            dump_append(&mut out, b"# truncated\n");
        }
        out
    }

    /// 将 key 字节解释为数组索引
    fn key_to_index(key: &[u8], key_size: u32) -> Option<usize> {
        match key_size {
            1 => Some(key[0] as usize),
            2 => Some(u16::from_ne_bytes([key[0], key[1]]) as usize),
            4 => Some(u32::from_ne_bytes([key[0], key[1], key[2], key[3]]) as usize),
            8 => {
                let v = u64::from_ne_bytes([
                    key[0], key[1], key[2], key[3], key[4], key[5], key[6], key[7],
                ]);
                usize::try_from(v).ok()
            }
            _ => None,
        }
    }
}

/// bpffs 调试输出最大字节数（含截断标记预留）.
const BPF_MAP_DUMP_MAX_BYTES: usize = 64 * 1024;
/// 截断标记预留空间.
const BPF_MAP_DUMP_TRUNCATED: &[u8] = b"# truncated\n";

/// 向调试输出追加一段字节；超出上限返回 `false` 并不追加.
fn dump_append(out: &mut Vec<u8>, bytes: &[u8]) -> bool {
    let cap = BPF_MAP_DUMP_MAX_BYTES.saturating_sub(BPF_MAP_DUMP_TRUNCATED.len());
    if out.len().saturating_add(bytes.len()) > cap {
        return false;
    }
    out.extend_from_slice(bytes);
    true
}

/// 追加 `key=` 后接十六进制 key 字节.
fn dump_key(out: &mut Vec<u8>, key: &[u8]) -> bool {
    if !dump_append(out, b"key=") {
        return false;
    }
    for byte in key {
        let line = alloc::format!("{byte:02x}");
        if !dump_append(out, line.as_bytes()) {
            return false;
        }
    }
    true
}

/// 追加 ` value=` 后接十六进制 value 字节并换行.
fn dump_value(out: &mut Vec<u8>, value: &[u8]) -> bool {
    if !dump_append(out, b" value=") {
        return false;
    }
    for byte in value {
        let line = alloc::format!("{byte:02x}");
        if !dump_append(out, line.as_bytes()) {
            return false;
        }
    }
    dump_append(out, b"\n")
}

/// 数组索引按 map `key_size` 小端编码为 key 字节.
fn array_key_bytes(index: usize, key_size: u32) -> [u8; 8] {
    let mut raw = [0u8; 8];
    let bytes = (index as u64).to_ne_bytes();
    let n = usize::try_from(key_size).unwrap_or(8).min(raw.len());
    raw[..n].copy_from_slice(&bytes[..n]);
    raw
}

/// 输出非 Per-CPU hash 条目；返回是否完整输出.
fn dump_non_percpu_hash(out: &mut Vec<u8>, map: &BTreeMap<Vec<u8>, Vec<u8>>) -> bool {
    for (key, value) in map {
        if !dump_key(out, key) || !dump_value(out, value) {
            return false;
        }
    }
    true
}

/// 输出普通数组的已填充条目；返回是否完整输出.
fn dump_array(out: &mut Vec<u8>, array: &[Option<Vec<u8>>], key_size: u32) -> bool {
    for (index, slot) in array.iter().enumerate() {
        let Some(value) = slot else {
            continue;
        };
        let key = array_key_bytes(index, key_size);
        let n = usize::try_from(key_size).unwrap_or(8).min(key.len());
        if !dump_key(out, &key[..n]) || !dump_value(out, value) {
            return false;
        }
    }
    true
}

/// 输出 Per-CPU hash 条目；返回是否完整输出.
fn dump_percpu_hash(out: &mut Vec<u8>, map: &BTreeMap<Vec<u8>, Vec<Vec<u8>>>) -> bool {
    for (key, slots) in map {
        for (cpu, value) in slots.iter().enumerate() {
            if !dump_key(out, key) {
                return false;
            }
            let cpu_line = alloc::format!(" cpu={cpu}");
            if !dump_append(out, cpu_line.as_bytes()) || !dump_value(out, value) {
                return false;
            }
        }
    }
    true
}

/// 输出 Per-CPU 数组的已填充条目；返回是否完整输出.
fn dump_percpu_array(out: &mut Vec<u8>, array: &[Option<Vec<Vec<u8>>>], key_size: u32) -> bool {
    for (index, slot) in array.iter().enumerate() {
        let Some(slots) = slot else {
            continue;
        };
        let key = array_key_bytes(index, key_size);
        let n = usize::try_from(key_size).unwrap_or(8).min(key.len());
        for (cpu, value) in slots.iter().enumerate() {
            if !dump_key(out, &key[..n]) {
                return false;
            }
            let cpu_line = alloc::format!(" cpu={cpu}");
            if !dump_append(out, cpu_line.as_bytes()) || !dump_value(out, value) {
                return false;
            }
        }
    }
    true
}

// ============================================================================
// BPF 程序
// ============================================================================

/// BPF 程序实例
pub struct BpfProg {
    /// 全局对象编号（从 1 递增）.
    pub id: u32,
    /// 程序类型
    pub prog_type: BpfProgType,
    /// 指令序列
    pub insns: Vec<BpfInsn>,
    /// 指令数量
    pub insn_cnt: u32,
    /// 程序名称 (调试用)
    pub name: [u8; 16],
    /// 程序 license 字符串（如 `GPL`）
    pub license: Vec<u8>,
    /// 是否已验证
    pub verified: AtomicBool,
    /// 引用计数
    pub refcnt: AtomicU32,
    /// 加载期解析并钉住的 map 引用（程序 bytecode 中的 map fd 常量 → 对象）.
    maps: BTreeMap<u32, Arc<BpfMap>>,
}

impl BpfProg {
    /// 以程序类型与指令序列创建程序实例, 引用计数初始化为 1.
    #[must_use]
    pub fn new(prog_type: BpfProgType, insns: Vec<BpfInsn>) -> Self {
        Self::new_with_meta_and_maps(prog_type, insns, Vec::new(), [0u8; 16], BTreeMap::new())
    }

    /// 以程序类型、指令序列、license 与名字创建程序实例.
    #[must_use]
    pub fn new_with_meta(
        prog_type: BpfProgType,
        insns: Vec<BpfInsn>,
        license: Vec<u8>,
        name: [u8; 16],
    ) -> Self {
        Self::new_with_meta_and_maps(prog_type, insns, license, name, BTreeMap::new())
    }

    /// 以程序类型、指令序列、license、名字与加载期 map 引用表创建程序实例.
    #[must_use]
    pub fn new_with_meta_and_maps(
        prog_type: BpfProgType,
        insns: Vec<BpfInsn>,
        license: Vec<u8>,
        name: [u8; 16],
        maps: BTreeMap<u32, Arc<BpfMap>>,
    ) -> Self {
        let insn_cnt = crate::privileged::glue::low_u32_from_usize(insns.len());
        Self {
            id: next_bpf_object_id(),
            prog_type,
            insns,
            insn_cnt,
            name,
            license,
            verified: AtomicBool::new(false),
            refcnt: AtomicU32::new(1),
            maps,
        }
    }

    /// 返回加载期钉住的 map 引用表（map fd → 对象）.
    #[must_use]
    pub fn maps(&self) -> &BTreeMap<u32, Arc<BpfMap>> {
        &self.maps
    }
}

// ============================================================================
// BPF 验证器 — Safe Policy Injection 接口 (T4-3)
// ============================================================================
//
// Framekernel 设计: privileged 提供 trait (机制接口), functions 提供实现 (策略).
// 验证逻辑 (`RegType`/`RegState`/逐条规则) 在 functions/debug/ebpf_verifier.rs,
// privileged 仅持有 trait 接口 + VerifyResult 错误类型 + 动态分派 (BpfSubsystem).

/// 验证结果 (T4-3: 仍定义在 privileged, 作为 trait 接口的契约类型)
#[derive(Debug)]
pub enum VerifyResult {
    /// 验证通过, 程序可被加载执行.
    Ok,
    /// 验证失败, 载荷为面向用户的错误说明.
    Err(Vec<u8>),
}

/// eBPF 验证器 trait (T4-3: 从 struct 转为 trait)
///
/// # Framekernel 设计
///
/// - **privileged (本模块)**: 定义 trait 接口, 不包含任何策略细节
/// - **functions (`functions::debug::ebpf_verifier`)**: 实现具体策略
///   (如 `StandardBpfVerifier`), 0 unsafe
///
/// # 注册流程
///
/// 1. privileged 在 `BpfSubsystem` 中持有 `Option<&'static dyn BpfVerifier>`
/// 2. functions 在启动时调用 `BpfSubsystem::set_verifier(&STANDARD_VERIFIER)`
/// 3. `prog_load` 通过动态分派调用注册的 verifier
///
/// # 默认行为
///
/// 若未注册 verifier, `prog_load` 默认拒绝所有程序 (拒绝 = 安全默认).
pub trait BpfVerifier: Sync + Send {
    /// 验证 BPF 程序（无加载期 map 元数据；map helper 将 fail-closed）.
    fn verify(&self, prog: &BpfProg) -> VerifyResult;

    /// 带加载期当前进程 map 元数据快照验证 BPF 程序.
    ///
    /// 默认策略复用 [`BpfVerifier::verify`]（忽略 map 元数据），保持旧实现兼容；
    /// 需要 `MapValuePtr` 边界校验的验证器必须覆盖本方法.
    fn verify_with_maps(&self, prog: &BpfProg, maps: &[BpfMapMeta]) -> VerifyResult {
        let _ = maps;
        self.verify(prog)
    }
}

// ============================================================================
// BPF Helper 函数
// ============================================================================

/// Helper 函数 ID
pub mod helper_id {
    /// `bpf_trace_printk` 的 helper 编号.
    pub const TRACE_PRINTK: u32 = edgine_abi::bpf::BPF_FUNC_TRACE_PRINTK;
    /// `bpf_ktime_get_ns` 的 helper 编号.
    pub const KTIME_GET_NS: u32 = edgine_abi::bpf::BPF_FUNC_KTIME_GET_NS;
    /// `bpf_get_smp_processor_id` 的 helper 编号.
    pub const GET_SMP_PROCESSOR: u32 = edgine_abi::bpf::BPF_FUNC_GET_SMP_PROCESSOR_ID;
    /// `bpf_map_lookup_elem` 的 helper 编号.
    pub const MAP_LOOKUP_ELEM: u32 = edgine_abi::bpf::BPF_FUNC_MAP_LOOKUP_ELEM;
    /// `bpf_map_update_elem` 的 helper 编号.
    pub const MAP_UPDATE_ELEM: u32 = edgine_abi::bpf::BPF_FUNC_MAP_UPDATE_ELEM;
    /// `bpf_map_delete_elem` 的 helper 编号.
    pub const MAP_DELETE_ELEM: u32 = edgine_abi::bpf::BPF_FUNC_MAP_DELETE_ELEM;
    /// `bpf_get_current_pid_tgid` 的 helper 编号.
    pub const GET_CURRENT_PID_TGID: u32 = edgine_abi::bpf::BPF_FUNC_GET_CURRENT_PID_TGID;
}

/// BPF Helper 函数
pub struct BpfHelper;

/// 解释器单次执行期间最多同时保持的 map value 快照数.
///
/// 验证器在每次 map lookup / update / delete 后使旧 `MapValuePtr` 失效；同一
/// map 的新 lookup 会先释放该 map 的旧快照，因此该上限只对直接执行未验证
/// 程序的防御路径有意义（fail-closed，不无限分配内核内存）.
pub const BPF_MAX_MAP_VALUE_SNAPSHOTS: usize = 16;

/// 单个 `MapValuePtr` 背后的快照条目（解释器独占，绝不解引用裸指针）.
struct BpfMapValueSnapshot {
    map: Arc<BpfMap>,
    key: Vec<u8>,
    cpu: u32,
    generation: u64,
    value: Vec<u8>,
}

/// `MapValuePtr` 运行时快照 arena.
///
/// helper `MAP_LOOKUP_ELEM` 返回的指针编码为快照 `value` 缓冲区地址；
/// `LDX/STX` 只在 arena 中找到完整覆盖的条目时才访问数据，从不直接解引用
/// eBPF 寄存器中的地址。`STX` 写穿通过 `commit_value_at_generation` 在代际
/// 匹配时回写 map；代际不匹配（update/delete 后）fail-closed.
#[derive(Default)]
pub struct BpfMapValueArena {
    entries: Vec<BpfMapValueSnapshot>,
}

impl BpfMapValueArena {
    /// 创建空 arena.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// 推入一个快照并返回其 value 缓冲区地址；同一 map 旧快照先失效释放.
    fn push(&mut self, snapshot: BpfMapValueSnapshot) -> Option<u64> {
        let map_id = snapshot.map.def().id;
        self.entries.retain(|entry| entry.map.def().id != map_id);
        if self.entries.len() >= BPF_MAX_MAP_VALUE_SNAPSHOTS {
            return None;
        }
        self.entries.try_reserve(1).ok()?;
        let ptr = snapshot.value.as_ptr() as u64;
        self.entries.push(snapshot);
        Some(ptr)
    }

    /// 找到完整覆盖 `[ptr, ptr+len)` 的快照条目及其内部偏移.
    fn find(&self, ptr: u64, len: usize) -> Option<(usize, usize)> {
        let len_u64 = u64::try_from(len).ok()?;
        let end = ptr.checked_add(len_u64)?;
        for (idx, entry) in self.entries.iter().enumerate() {
            let base = entry.value.as_ptr() as u64;
            let Some(entry_end) = base.checked_add(entry.value.len() as u64) else {
                continue;
            };
            if ptr >= base && end <= entry_end {
                let off = usize::try_from(ptr - base).ok()?;
                return Some((idx, off));
            }
        }
        None
    }

    /// 读取 helper 指针参数（必须完整落在存活 map value 快照内）.
    fn bytes_for_ptr(&self, ptr: u64, len: usize) -> Option<&[u8]> {
        if len == 0 {
            return Some(&[]);
        }
        let (idx, off) = self.find(ptr, len)?;
        self.entries[idx].value.get(off..off + len)
    }

    /// 检查快照对应 map 代际是否仍匹配.
    fn validate_entry(&self, idx: usize) -> Result<(), BpfRunError> {
        let entry = &self.entries[idx];
        if entry.map.generation() == entry.generation {
            Ok(())
        } else {
            Err(BpfRunError::InvalidMapValue)
        }
    }

    /// 从 map value 快照读取 `size` 字节（本机小端）.
    fn read(&self, ptr: u64, size: usize) -> Result<u64, BpfRunError> {
        let (idx, off) = self
            .find(ptr, size)
            .ok_or(BpfRunError::InvalidMemoryAccess)?;
        self.validate_entry(idx)?;
        let bytes = self.entries[idx]
            .value
            .get(off..off + size)
            .ok_or(BpfRunError::InvalidMapValue)?;
        let mut buf = [0u8; 8];
        buf[..size].copy_from_slice(bytes);
        Ok(u64::from_le_bytes(buf))
    }

    /// 向 map value 快照写入并写穿回 map；成功时代际与本地快照同步更新.
    fn write(&mut self, ptr: u64, bytes: &[u8]) -> Result<(), BpfRunError> {
        if bytes.is_empty() {
            return Ok(());
        }
        let (idx, off) = self
            .find(ptr, bytes.len())
            .ok_or(BpfRunError::InvalidMemoryAccess)?;
        self.validate_entry(idx)?;
        let new_generation = {
            let entry = &self.entries[idx];
            entry
                .map
                .commit_value_at_generation(&entry.key, entry.cpu, off, bytes, entry.generation)
                .map_err(|_| BpfRunError::InvalidMapValue)?
        };
        let entry = &mut self.entries[idx];
        let dst = entry
            .value
            .get_mut(off..off + bytes.len())
            .ok_or(BpfRunError::InvalidMapValue)?;
        dst.copy_from_slice(bytes);
        entry.generation = new_generation;
        Ok(())
    }

    /// arena 是否为空（测试/调试）.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// BPF helper 调用参数
pub struct BpfHelperArgs<'a> {
    /// helper 函数 ID
    pub id: u32,
    /// eBPF 寄存器 R1 值
    pub r1: u64,
    /// eBPF 寄存器 R2 值
    pub r2: u64,
    /// eBPF 寄存器 R3 值
    pub r3: u64,
    /// eBPF 寄存器 R4 值（map update flags）.
    pub r4: u64,
    /// Map FD → `Arc<BpfMap>` 映射
    pub maps: &'a BTreeMap<u32, Arc<BpfMap>>,
    /// 当前解释器栈的起始地址 (含).
    pub stack_base: u64,
    /// 当前解释器栈的结束地址 (不含).
    pub stack_top: u64,
    /// 当前程序上下文数据, helper 指针参数只允许落在此区间或栈内.
    pub ctx_data: &'a [u8],
    /// 解释器持有的 map value 快照 arena（lookup 写入，指针参数读取）.
    pub map_values: &'a mut BpfMapValueArena,
}

/// 校验 helper 指针参数并转为切片: 必须整体落在解释器栈、上下文或存活
/// map value 快照内；绝不直接解引用任意寄存器地址.
fn arg_bytes<'a>(args: &'a BpfHelperArgs<'_>, ptr: u64, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
    }
    if let Some(bytes) = args.map_values.bytes_for_ptr(ptr, len) {
        return Some(bytes);
    }
    let Ok(len_u64) = u64::try_from(len) else {
        return None;
    };
    let end = ptr.checked_add(len_u64)?;
    let in_stack = ptr >= args.stack_base && end <= args.stack_top;
    let ctx_base = args.ctx_data.as_ptr() as u64;
    let ctx_end = ctx_base.saturating_add(args.ctx_data.len() as u64);
    let in_ctx = ptr >= ctx_base && end <= ctx_end;
    if !in_stack && !in_ctx {
        return None;
    }
    // SAFETY: 上面已确认 [ptr, ptr+len) 完整落在解释器栈或 ctx_data 内;
    // 两者在 execute 调用期间均保持有效, 返回切片只在本函数内使用.
    Some(unsafe { core::slice::from_raw_parts(ptr as *const u8, len) })
}

impl BpfHelper {
    /// 检查 helper ID 是否合法
    #[must_use]
    pub fn is_valid(id: u32) -> bool {
        matches!(
            id,
            helper_id::TRACE_PRINTK
                | helper_id::KTIME_GET_NS
                | helper_id::GET_SMP_PROCESSOR
                | helper_id::MAP_LOOKUP_ELEM
                | helper_id::MAP_UPDATE_ELEM
                | helper_id::MAP_DELETE_ELEM
                | helper_id::GET_CURRENT_PID_TGID
        )
    }

    /// 执行 helper 函数
    ///
    /// 返回: R0 的值.
    ///
    /// # 语义
    /// - `KTIME_GET_NS`: 返回系统单调 uptime 纳秒数.
    /// - `TRACE_PRINTK`: 仅作为 ftrace 标记记录 `(fmt_len, arg1)` 元数据, 不解析
    ///   或格式化格式串; 成功返回 `0` (不返回写入字节数伪值), 指针越界或长度超过
    ///   `BPF_TRACE_PRINTK_MAX_FMT_SIZE` 返回 `-EINVAL`.
    /// - `MAP_LOOKUP_ELEM`: 返回指向当前 CPU（Per-CPU map）或唯一槽 value 的
    ///   `MapValuePtr`；key 不存在或 map 不可解析返回 `0`（NULL），调用方必须
    ///   做空指针检查后才能解引用；分配失败/arena 满同样返回 `0` fail-closed.
    /// - `MAP_UPDATE_ELEM`: 解析 R4 flags（ANY/NOEXIST/EXIST）并按当前 CPU 更新；
    ///   非法 flags 返回 `-EINVAL`.
    /// - `MAP_DELETE_ELEM`: 删除整个 key（Per-CPU map 含全部 CPU 槽）；不存在
    ///   返回 `-ENOENT`.
    /// - `GET_CURRENT_PID_TGID`: 返回 `(tgid << 32) | (pid & 0xffff_ffff)`，
    ///   按 Linux `bpf_get_current_pid_tgid` 布局拼接当前任务 PID/TGID.
    /// - 未知 helper ID fail-closed, 返回 `-EINVAL`.
    #[must_use]
    pub fn execute(args: &mut BpfHelperArgs<'_>) -> u64 {
        let id = args.id;
        let r1 = args.r1;
        let r2 = args.r2;
        let r3 = args.r3;
        let r4 = args.r4;
        match id {
            helper_id::KTIME_GET_NS => crate::privileged::timer::get_uptime_ns(),
            helper_id::GET_SMP_PROCESSOR => u64::from(crate::privileged::smp::current_cpu_index()),
            helper_id::GET_CURRENT_PID_TGID => {
                let pid = u64::from(crate::privileged::proc::process_get_current_pid());
                let tgid = u64::from(crate::privileged::proc::process_get_current_tgid());
                (tgid << 32) | (pid & 0xffff_ffff)
            }
            helper_id::TRACE_PRINTK => {
                // r1 = fmt 指针, r2 = fmt 长度, r3 = arg1.
                let Ok(len) = usize::try_from(r2) else {
                    return (-(22i64)).cast_unsigned();
                };
                if len > BPF_TRACE_PRINTK_MAX_FMT_SIZE || arg_bytes(args, r1, len).is_none() {
                    return (-(22i64)).cast_unsigned();
                }
                // 只记录 marker 元数据 (长度 + 第一个参数), 不声称已格式化输出.
                crate::privileged::debug::ftrace::record_named(
                    crate::privileged::debug::ftrace::fnv1a_32(b"bpf_trace"),
                    r2,
                    r3,
                    0,
                    0,
                );
                0
            }
            helper_id::MAP_LOOKUP_ELEM => {
                let map_fd = crate::privileged::glue::low_u32_from_u64(r1);
                Self::map_lookup_helper(args, map_fd, r2)
            }
            helper_id::MAP_UPDATE_ELEM => {
                let map_fd = crate::privileged::glue::low_u32_from_u64(r1);
                Self::map_update_helper(args, map_fd, r2, r3, r4)
            }
            helper_id::MAP_DELETE_ELEM => {
                let map_fd = crate::privileged::glue::low_u32_from_u64(r1);
                Self::map_delete_helper(args, map_fd, r2)
            }
            _ => (-(22i64)).cast_unsigned(),
        }
    }

    /// `MAP_LOOKUP_ELEM` helper：R1 为 map fd、R2 为 key 指针；返回 `MapValuePtr` 或 NULL(0).
    fn map_lookup_helper(args: &mut BpfHelperArgs<'_>, map_fd: u32, r2: u64) -> u64 {
        let Some(map) = args.maps.get(&map_fd).cloned() else {
            return 0;
        };
        let key_size = map.def().key_size as usize;
        let key = {
            let Some(key) = arg_bytes(args, r2, key_size) else {
                return (-(1i64)).cast_unsigned();
            };
            match try_copy_bytes(key) {
                Ok(key) => key,
                Err(e) => return e.cast_unsigned(),
            }
        };
        let cpu = if map.def().map_type.is_percpu() {
            crate::privileged::smp::current_cpu_index()
        } else {
            0
        };
        let Ok(value_size) = usize::try_from(map.def().value_size) else {
            return 0;
        };
        let mut value = Vec::new();
        if value.try_reserve_exact(value_size).is_err() {
            return 0;
        }
        value.resize(value_size, 0);
        let Some(generation) = map.lookup_current_cpu(&key, cpu, &mut value) else {
            return 0;
        };
        args.map_values
            .push(BpfMapValueSnapshot {
                map,
                key,
                cpu,
                generation,
                value,
            })
            .unwrap_or(0)
    }

    /// `MAP_UPDATE_ELEM` helper：R1 为 map fd、R2 为 key 指针、R3 为 value 指针、R4 为 flags.
    fn map_update_helper(
        args: &BpfHelperArgs<'_>,
        map_fd: u32,
        r2: u64,
        r3: u64,
        flags: u64,
    ) -> u64 {
        if validate_update_flags(flags).is_err() {
            return (-(22i64)).cast_unsigned();
        }
        let Some(map) = args.maps.get(&map_fd) else {
            return (-(1i64)).cast_unsigned();
        };
        let key_size = map.def().key_size as usize;
        let val_size = map.def().value_size as usize;
        let (Some(key), Some(value)) =
            (arg_bytes(args, r2, key_size), arg_bytes(args, r3, val_size))
        else {
            return (-(1i64)).cast_unsigned();
        };
        let cpu = if map.def().map_type.is_percpu() {
            crate::privileged::smp::current_cpu_index()
        } else {
            0
        };
        match map.update_current_cpu(key, value, cpu, flags) {
            Ok(_) => 0,
            Err(e) => e.cast_unsigned(),
        }
    }

    /// `MAP_DELETE_ELEM` helper：R1 为 map fd、R2 为 key 指针.
    fn map_delete_helper(args: &BpfHelperArgs<'_>, map_fd: u32, r2: u64) -> u64 {
        let Some(map) = args.maps.get(&map_fd) else {
            return (-(1i64)).cast_unsigned();
        };
        let key_size = map.def().key_size as usize;
        let Some(key) = arg_bytes(args, r2, key_size) else {
            return (-(1i64)).cast_unsigned();
        };
        if map.delete_with_generation(key) {
            0
        } else {
            (-(2i64)).cast_unsigned()
        }
    }
}

// ============================================================================
// BPF 解释器
// ============================================================================

/// eBPF 解释器执行上下文
pub struct BpfCtx<'a> {
    /// 输入报文数据 (`SocketFilter` 报文数据; 切片长度即 packet 边界, 供 `LD_ABS`/`LD_IND` 读取)
    pub data: &'a [u8],
    /// 程序上下文对象字节 (`R1` 指向该切片; `SocketFilter` 为最小 `struct __sk_buff`)
    pub ctx_data: &'a [u8],
    /// Map FD → `Arc<BpfMap>` 映射
    pub maps: &'a BTreeMap<u32, Arc<BpfMap>>,
}

/// 解释执行错误
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BpfRunError {
    /// 执行指令数超过 [`BPF_MAX_EXEC_INSNS`] 或调用方给定预算.
    InstructionBudgetExceeded,
    /// 未经验证直接执行时遇到非法寄存器编号.
    InvalidRegister,
    /// 非法/运行期不支持的指令形态 (如错配的 LD/IND 编码).
    UnsupportedInstruction,
    /// 跳转目标越界.
    InvalidJump,
    /// helper ID 非法或使用了不支持的伪 CALL 编码.
    InvalidHelper,
    /// 程序为空、缺少 EXIT 或直接执行越过末尾.
    InvalidProgram,
    /// 访问了已失效/不在存活快照中的 `MapValuePtr` 或写穿失败.
    InvalidMapValue,
    /// 运行期 LDX/ST 访问落在栈、ctx 与 map value 快照之外.
    InvalidMemoryAccess,
}

/// 解释器执行期只读环境（maps/ctx/栈边界）.
struct BpfExecEnv<'a> {
    maps: &'a BTreeMap<u32, Arc<BpfMap>>,
    ctx_data: &'a [u8],
    stack_base: u64,
    stack_top: u64,
}

/// eBPF 解释器
/// 检查 `[addr, addr+size)` 是否完整落在 `[base, top)` 内（溢出返回 false）.
fn memory_range_in(addr: u64, size: usize, base: u64, top: u64) -> bool {
    let Ok(size_u64) = u64::try_from(size) else {
        return false;
    };
    addr >= base && addr.checked_add(size_u64).is_some_and(|end| end <= top)
}

/// 从已验证落在栈/ctx 内的地址按本机小端读取 1/2/4/8 字节.
fn load_native(addr: u64, size: usize) -> Result<u64, BpfRunError> {
    let ptr = addr as *const u8;
    match size {
        1 => {
            // SAFETY: 调用方已校验 [addr, addr+1) 落在解释器栈或 ctx 内.
            Ok(u64::from(unsafe { core::ptr::read_unaligned(ptr) }))
        }
        2 => {
            // SAFETY: 调用方已校验 [addr, addr+2) 落在解释器栈或 ctx 内.
            let v = unsafe { core::ptr::read_unaligned(ptr.cast::<u16>()) };
            Ok(u64::from(v))
        }
        4 => {
            // SAFETY: 调用方已校验 [addr, addr+4) 落在解释器栈或 ctx 内.
            let v = unsafe { core::ptr::read_unaligned(ptr.cast::<u32>()) };
            Ok(u64::from(v))
        }
        8 => {
            // SAFETY: 调用方已校验 [addr, addr+8) 落在解释器栈或 ctx 内.
            Ok(unsafe { core::ptr::read_unaligned(ptr.cast::<u64>()) })
        }
        _ => Err(BpfRunError::UnsupportedInstruction),
    }
}

/// 向已验证落在栈内的地址写入 1/2/4/8 字节（小端）.
fn store_native(addr: u64, bytes: &[u8]) -> Result<(), BpfRunError> {
    let ptr = addr as *mut u8;
    match bytes.len() {
        1 => {
            // SAFETY: 调用方已校验 [addr, addr+1) 落在解释器栈内.
            unsafe { core::ptr::write_unaligned(ptr, bytes[0]) };
        }
        2 => {
            let v = u16::from_le_bytes([bytes[0], bytes[1]]);
            // SAFETY: 调用方已校验 [addr, addr+2) 落在解释器栈内.
            unsafe { core::ptr::write_unaligned(ptr.cast::<u16>(), v) };
        }
        4 => {
            let v = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            // SAFETY: 调用方已校验 [addr, addr+4) 落在解释器栈内.
            unsafe { core::ptr::write_unaligned(ptr.cast::<u32>(), v) };
        }
        8 => {
            let v = u64::from_le_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            // SAFETY: 调用方已校验 [addr, addr+8) 落在解释器栈内.
            unsafe { core::ptr::write_unaligned(ptr.cast::<u64>(), v) };
        }
        _ => return Err(BpfRunError::UnsupportedInstruction),
    }
    Ok(())
}

/// eBPF 解释器：在资源预算内执行已加载程序.
pub struct BpfInterpreter;

impl BpfInterpreter {
    /// 执行 BPF 程序, 使用默认指令预算 [`BPF_MAX_EXEC_INSNS`].
    ///
    /// # Errors
    ///
    /// 见 [`BpfRunError`]. 超预算或遇到非法/不支持指令时 fail-closed, 不返回部分结果.
    pub fn run(prog: &BpfProg, ctx: &BpfCtx) -> Result<u64, BpfRunError> {
        Self::run_with_budget(prog, ctx, BPF_MAX_EXEC_INSNS)
    }

    /// 以显式指令预算执行 BPF 程序.
    ///
    /// 每条实际执行的指令消耗 1 步; 第 `max_insns + 1` 条指令之前即返回
    /// [`BpfRunError::InstructionBudgetExceeded`], 因此 `max_insns == 0` 时
    /// 任何程序都不会被执行.
    ///
    /// # Errors
    ///
    /// 见 [`BpfRunError`].
    pub fn run_with_budget(
        prog: &BpfProg,
        ctx: &BpfCtx,
        max_insns: u32,
    ) -> Result<u64, BpfRunError> {
        let insns = &prog.insns;
        if insns.is_empty() {
            return Err(BpfRunError::InvalidProgram);
        }

        let mut regs = [0u64; BPF_REG_NUM];
        let mut stack = [0u8; BPF_STACK_SIZE];
        let mut map_values = BpfMapValueArena::new();

        // R1 = 程序上下文指针 (ctx_data), R10 = 栈顶
        regs[reg::R1] = ctx.ctx_data.as_ptr() as u64;
        // SAFETY: stack 通过 R10 指针被 eBPF ST/STX 写入
        regs[reg::R10] = stack.as_mut_ptr() as u64 + BPF_STACK_SIZE as u64;

        let mut pc: usize = 0;
        let max_pc = insns.len();
        let mut executed: u32 = 0;

        loop {
            if executed >= max_insns {
                return Err(BpfRunError::InstructionBudgetExceeded);
            }
            if pc >= max_pc {
                return Err(BpfRunError::InvalidProgram);
            }
            let insn = insns[pc];
            if usize::from(insn.dst()) >= BPF_REG_NUM || usize::from(insn.src()) >= BPF_REG_NUM {
                return Err(BpfRunError::InvalidRegister);
            }
            executed += 1;

            let stack_base =
                regs[reg::R10].saturating_sub(u64::try_from(BPF_STACK_SIZE).unwrap_or(u64::MAX));
            let stack_top = regs[reg::R10];
            let env = BpfExecEnv {
                maps: ctx.maps,
                ctx_data: ctx.ctx_data,
                stack_base,
                stack_top,
            };

            match insn.class() {
                opcode::ALU | opcode::ALU64 => {
                    Self::exec_alu(insn, &mut regs);
                    pc += 1;
                }
                opcode::LD | opcode::LDX => {
                    Self::exec_ld(
                        insn,
                        &mut regs,
                        prog.prog_type,
                        (ctx.data, ctx.ctx_data),
                        stack_base,
                        stack_top,
                        &map_values,
                    )?;
                    pc += 1;
                }
                opcode::ST | opcode::STX => {
                    Self::exec_st(insn, &mut regs, stack_base, stack_top, &mut map_values)?;
                    pc += 1;
                }
                opcode::JMP | opcode::JMP32 => {
                    if let Some(next) =
                        Self::exec_jmp(insn, &mut regs, pc, max_pc, &env, &mut map_values)?
                    {
                        pc = next;
                    } else {
                        return Ok(regs[reg::R0]);
                    }
                }
                _ => return Err(BpfRunError::UnsupportedInstruction),
            }
        }
    }

    fn exec_alu(insn: BpfInsn, regs: &mut [u64; BPF_REG_NUM]) {
        let dst = insn.dst() as usize;
        let src = insn.src() as usize;
        let is_64 = insn.class() == opcode::ALU64;
        let op_low = insn.op & 0xf0;
        let use_src = (insn.op & opcode::X) != 0;

        let src_val = if use_src {
            regs[src]
        } else {
            crate::privileged::glue::u64_from_i32(insn.imm)
        };

        let result = match op_low {
            opcode::ADD => regs[dst].wrapping_add(src_val),
            opcode::SUB => regs[dst].wrapping_sub(src_val),
            opcode::MUL => regs[dst].wrapping_mul(src_val),
            opcode::DIV => regs[dst].checked_div(src_val).unwrap_or(0),
            opcode::OR => regs[dst] | src_val,
            opcode::AND => regs[dst] & src_val,
            opcode::LSH => {
                regs[dst].wrapping_shl(crate::privileged::glue::low_u32_from_u64(src_val))
            }
            opcode::RSH => {
                regs[dst].wrapping_shr(crate::privileged::glue::low_u32_from_u64(src_val))
            }
            opcode::NEG => (!regs[dst]).wrapping_add(1),
            opcode::MOD => {
                if src_val == 0 {
                    0
                } else {
                    regs[dst] % src_val
                }
            }
            opcode::XOR => regs[dst] ^ src_val,
            opcode::MOV => src_val,
            opcode::ARSH => {
                // 算术右移
                if is_64 {
                    regs[dst]
                        .cast_signed()
                        .wrapping_shr(crate::privileged::glue::low_u32_from_u64(src_val))
                        .cast_unsigned()
                } else {
                    crate::privileged::glue::u64_from_i32(
                        crate::privileged::glue::low_i32_from_u64(regs[dst])
                            .wrapping_shr(crate::privileged::glue::low_u32_from_u64(src_val)),
                    )
                }
            }
            opcode::END => {
                // 字节序转换: 简化为截断
                match insn.imm {
                    16 => u64::from(crate::privileged::glue::low_u16_from_u64(regs[dst])),
                    32 => u64::from(crate::privileged::glue::low_u32_from_u64(regs[dst])),
                    _ => regs[dst],
                }
            }
            _ => regs[dst],
        };

        if is_64 {
            regs[dst] = result;
        } else {
            regs[dst] = u64::from(crate::privileged::glue::low_u32_from_u64(result));
        }
    }

    fn exec_ld(
        insn: BpfInsn,
        regs: &mut [u64; BPF_REG_NUM],
        prog_type: BpfProgType,
        data_and_ctx: (&[u8], &[u8]),
        stack_base: u64,
        stack_top: u64,
        map_values: &BpfMapValueArena,
    ) -> Result<(), BpfRunError> {
        let (packet_data, ctx_data) = data_and_ctx;
        let dst = usize::from(insn.dst());
        let op = insn.op;

        if op == (opcode::LD | opcode::IMM | opcode::DW) {
            // 64-bit immediate load (2 条指令)
            regs[dst] = u64::from(insn.imm.cast_unsigned())
                | (u64::from(crate::privileged::glue::u32_from_i16(insn.off)) << 32);
            return Ok(());
        }

        let mode = op & 0xe0;
        if mode == opcode::ABS || mode == opcode::IND {
            return Self::exec_packet_ld(insn, regs, prog_type, packet_data);
        }

        if insn.class() == opcode::LDX && mode == opcode::MEM {
            let src = usize::from(insn.src());
            let addr = regs[src].wrapping_add(i64::from(insn.off).cast_unsigned());
            let size = match op & 0x18 {
                opcode::W => 4usize,
                opcode::H => 2,
                opcode::B => 1,
                opcode::DW => 8,
                _ => return Err(BpfRunError::UnsupportedInstruction),
            };
            match map_values.read(addr, size) {
                Ok(value) => {
                    regs[dst] = value;
                    return Ok(());
                }
                Err(BpfRunError::InvalidMapValue) => return Err(BpfRunError::InvalidMapValue),
                Err(BpfRunError::InvalidMemoryAccess) => {}
                Err(err) => return Err(err),
            }
            let in_stack = memory_range_in(addr, size, stack_base, stack_top);
            let ctx_base = ctx_data.as_ptr() as u64;
            let ctx_top = ctx_base.saturating_add(ctx_data.len() as u64);
            let in_ctx = memory_range_in(addr, size, ctx_base, ctx_top);
            if !in_stack && !in_ctx {
                return Err(BpfRunError::InvalidMemoryAccess);
            }
            regs[dst] = load_native(addr, size)?;
            return Ok(());
        }

        Err(BpfRunError::UnsupportedInstruction)
    }

    /// 有界 packet 读取: `LD_ABS` 使用 `imm` 偏移, `LD_IND` 使用
    /// `src` 寄存器标量值 + `imm` 偏移; 仅 `SocketFilter` 允许, 越界返回 0.
    ///
    /// 与 Linux legacy packet access 对齐: 结果写入 R0, R1..R5 视为 scratch
    /// 清零, R6..R9 保留; 读取按网络字节序 (big-endian) 转成 u64.
    fn exec_packet_ld(
        insn: BpfInsn,
        regs: &mut [u64; BPF_REG_NUM],
        prog_type: BpfProgType,
        ctx_data: &[u8],
    ) -> Result<(), BpfRunError> {
        if prog_type != BpfProgType::SocketFilter || insn.dst() != 0 || insn.off != 0 {
            return Err(BpfRunError::UnsupportedInstruction);
        }
        let size = match insn.op & 0x18 {
            opcode::B => 1usize,
            opcode::H => 2,
            opcode::W => 4,
            opcode::DW => 8,
            _ => return Err(BpfRunError::UnsupportedInstruction),
        };
        let offset = match insn.op & 0xe0 {
            opcode::ABS => {
                if insn.src() != 0 {
                    return Err(BpfRunError::UnsupportedInstruction);
                }
                Some(i64::from(insn.imm))
            }
            opcode::IND => {
                let src = usize::from(insn.src());
                i64::try_from(regs[src])
                    .ok()
                    .and_then(|idx| idx.checked_add(i64::from(insn.imm)))
            }
            _ => return Err(BpfRunError::UnsupportedInstruction),
        };

        let value = offset
            .and_then(|off| {
                let start = usize::try_from(off).ok()?;
                let end = start.checked_add(size)?;
                let bytes = ctx_data.get(start..end)?;
                let mut buf = [0u8; 8];
                buf[8 - size..].copy_from_slice(bytes);
                Some(u64::from_be_bytes(buf))
            })
            .unwrap_or(0);

        regs[reg::R0] = value;
        for slot in &mut regs[1..=5] {
            *slot = 0;
        }
        Ok(())
    }

    fn exec_st(
        insn: BpfInsn,
        regs: &mut [u64; BPF_REG_NUM],
        stack_base: u64,
        stack_top: u64,
        map_values: &mut BpfMapValueArena,
    ) -> Result<(), BpfRunError> {
        // B-14 纵深防线: 验证器已拒绝 STX ATOMIC; 直接执行也不得静默退化.
        if insn.class() == opcode::STX && (insn.op & 0xe0) == opcode::ATOMIC {
            return Err(BpfRunError::UnsupportedInstruction);
        }
        let dst = usize::from(insn.dst());
        let addr = regs[dst].wrapping_add(i64::from(insn.off).cast_unsigned());
        let size = match insn.op & 0x18 {
            opcode::W => 4usize,
            opcode::H => 2,
            opcode::B => 1,
            opcode::DW => 8,
            _ => return Err(BpfRunError::UnsupportedInstruction),
        };
        let value = if insn.class() == opcode::ST {
            crate::privileged::glue::u64_from_i32(insn.imm)
        } else {
            let src = usize::from(insn.src());
            regs[src]
        };
        let mut bytes = [0u8; 8];
        bytes[..size].copy_from_slice(&value.to_le_bytes()[..size]);

        match map_values.write(addr, &bytes[..size]) {
            Ok(()) => return Ok(()),
            Err(BpfRunError::InvalidMapValue) => return Err(BpfRunError::InvalidMapValue),
            Err(BpfRunError::InvalidMemoryAccess) => {}
            Err(err) => return Err(err),
        }
        let in_stack = memory_range_in(addr, size, stack_base, stack_top);
        if !in_stack {
            return Err(BpfRunError::InvalidMemoryAccess);
        }
        store_native(addr, &bytes[..size])
    }

    fn exec_jmp(
        insn: BpfInsn,
        regs: &mut [u64; BPF_REG_NUM],
        pc: usize,
        max_pc: usize,
        env: &BpfExecEnv<'_>,
        map_values: &mut BpfMapValueArena,
    ) -> Result<Option<usize>, BpfRunError> {
        let dst = usize::from(insn.dst());
        let src = usize::from(insn.src());
        let op_low = insn.op & 0xf0;
        let is_32 = insn.class() == opcode::JMP32;

        match op_low {
            opcode::JA => Self::jump_target(pc, insn, max_pc).map(Some),
            opcode::EXIT => Ok(None),
            opcode::CALL => {
                // helper CALL 编码: dst=0, src=0, off=0, imm=helper_id.
                // BPF-to-BPF 伪调用 (src=1) 未支持, fail-closed.
                if insn.dst() != 0 || insn.src() != 0 || insn.off != 0 {
                    return Err(BpfRunError::InvalidHelper);
                }
                let helper_id = insn.imm.cast_unsigned();
                if !BpfHelper::is_valid(helper_id) {
                    return Err(BpfRunError::InvalidHelper);
                }
                regs[reg::R0] = BpfHelper::execute(&mut BpfHelperArgs {
                    id: helper_id,
                    r1: regs[reg::R1],
                    r2: regs[reg::R2],
                    r3: regs[reg::R3],
                    r4: regs[4],
                    maps: env.maps,
                    stack_base: env.stack_base,
                    stack_top: env.stack_top,
                    ctx_data: env.ctx_data,
                    map_values,
                });
                // helper 调用后 R1..R5 为 scratch, 清零避免未验证程序读取残留值.
                for slot in &mut regs[1..=5] {
                    *slot = 0;
                }
                Ok(Some(pc + 1))
            }
            _ => {
                // 条件跳转
                let dst_val = regs[dst];
                let src_val = if (insn.op & opcode::X) != 0 {
                    regs[src]
                } else {
                    crate::privileged::glue::u64_from_i32(insn.imm)
                };
                let taken = if is_32 {
                    Self::eval_cond32(
                        op_low,
                        crate::privileged::glue::low_u32_from_u64(dst_val),
                        crate::privileged::glue::low_u32_from_u64(src_val),
                    )
                } else {
                    Self::eval_cond64(op_low, dst_val, src_val)
                };
                if taken {
                    Self::jump_target(pc, insn, max_pc).map(Some)
                } else {
                    Ok(Some(pc + 1))
                }
            }
        }
    }

    /// 计算并校验运行期跳转目标; 越界 fail-closed.
    fn jump_target(pc: usize, insn: BpfInsn, max_pc: usize) -> Result<usize, BpfRunError> {
        let target = crate::privileged::glue::i64_from_usize(pc) + 1 + i64::from(insn.off);
        if target < 0 {
            return Err(BpfRunError::InvalidJump);
        }
        let target = crate::privileged::glue::usize_from_i64(target);
        if target >= max_pc {
            return Err(BpfRunError::InvalidJump);
        }
        Ok(target)
    }

    fn eval_cond64(op: u8, dst: u64, src: u64) -> bool {
        match op {
            opcode::JEQ => dst == src,
            opcode::JGT => dst > src,
            opcode::JGE => dst >= src,
            opcode::JSET => dst & src != 0,
            opcode::JNE => dst != src,
            opcode::JSGT => dst.cast_signed() > src.cast_signed(),
            opcode::JSGE => dst.cast_signed() >= src.cast_signed(),
            opcode::JLT => dst < src,
            opcode::JLE => dst <= src,
            opcode::JSLT => dst.cast_signed() < src.cast_signed(),
            opcode::JSLE => dst.cast_signed() <= src.cast_signed(),
            _ => false,
        }
    }

    fn eval_cond32(op: u8, dst: u32, src: u32) -> bool {
        match op {
            opcode::JEQ => dst == src,
            opcode::JGT => dst > src,
            opcode::JGE => dst >= src,
            opcode::JSET => dst & src != 0,
            opcode::JNE => dst != src,
            opcode::JSGT => dst.cast_signed() > src.cast_signed(),
            opcode::JSGE => dst.cast_signed() >= src.cast_signed(),
            opcode::JLT => dst < src,
            opcode::JLE => dst <= src,
            opcode::JSLT => dst.cast_signed() < src.cast_signed(),
            opcode::JSLE => dst.cast_signed() <= src.cast_signed(),
            _ => false,
        }
    }
}

// ============================================================================
// BPF 子系统
// ============================================================================

/// 程序加载失败结果：负 errno + 验证器拒绝时产生的日志文案.
///
/// 机制层只负责把验证器策略输出原样带回 functions 层；是否/如何写入用户
/// 缓冲区由 functions 层按 `BPF_PROG_LOAD` 的日志请求决定.
#[derive(Debug)]
pub struct BpfLoadError {
    /// 负 errno（与系统调用返回约定一致）.
    pub errno: i64,
    /// 验证器拒绝时的面向用户文案；未注册验证器或分配失败时为空.
    pub verifier_log: Vec<u8>,
}

impl BpfLoadError {
    /// 构造不带验证器日志的加载失败结果.
    #[must_use]
    fn without_log(errno: i64) -> Self {
        Self {
            errno,
            verifier_log: Vec::new(),
        }
    }
}

/// BPF 子系统 — 验证器注入与对象创建机制
///
/// Linux UAPI 路线下，对象生命周期由进程 fd 表与 `OpenFile` 持有；本子系统
/// 不再维护全局 map/prog 表或全局 fd 编号，避免跨进程共享与 `close` 不可回收.
pub struct BpfSubsystem {
    /// 是否已初始化
    initialized: AtomicBool,
    /// T4-3: 已注册的 verifier (None = 拒绝所有, 安全默认)
    /// 使用 `IrqSpinLock<Option<&'static dyn BpfVerifier>>`, 支持运行时注册/查询
    verifier: IrqSpinLock<Option<&'static dyn BpfVerifier>>,
}

impl Default for BpfSubsystem {
    fn default() -> Self {
        Self::new()
    }
}

impl BpfSubsystem {
    /// 构造空的子系统状态: 未初始化、未注册 verifier.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            initialized: AtomicBool::new(false),
            // T4-3: 默认无 verifier, 拒绝所有程序
            verifier: IrqSpinLock::new(None),
        }
    }

    /// T4-3: 注册 verifier (服务层在启动时调用)
    ///
    /// # Framekernel 契约
    ///
    /// - 仅 functions 层应调用此函数
    /// - 注册后, 所有 `prog_load` 调用通过动态分派到注册的 verifier
    /// - 重复注册: 覆盖前一个 (警告日志)
    pub fn set_verifier(&self, v: &'static dyn BpfVerifier) {
        let mut slot = self.verifier.lock();
        if slot.is_some() {
            crate::klog_ffi!(
                klog_ffi_warn,
                "[BPF] verifier replaced (T4-3: dynamic policy injection)"
            );
        }
        *slot = Some(v);
        // 必须先释放锁: 下方 debug_assert 会经 `self.verifier()` 再次加锁, 而
        // `IrqSpinLockGuard` 仅在作用域结束时 Drop 释放 — 持锁重入即自死锁.
        drop(slot);
        crate::klog_ffi!(klog_ffi_info, "[BPF] verifier registered");
        // 注册后验证: 确认 verifier 可读回 (交叉校验)
        debug_assert!(
            self.verifier().is_some(),
            "BPF set_verifier: 注册后验证失败"
        );
    }

    /// T4-3: 获取已注册的 verifier
    pub fn verifier(&self) -> Option<&'static dyn BpfVerifier> {
        *self.verifier.lock()
    }

    /// 初始化 BPF 子系统
    pub fn init(&self) {
        if self.initialized.load(Ordering::Acquire) {
            return;
        }
        self.initialized.store(true, Ordering::Release);
        crate::klog_ffi!(klog_ffi_info, "[BPF] subsystem initialized");
    }

    /// 创建 Map 对象并返回共享句柄；未支持类型或非法参数 fail-closed.
    ///
    /// # Errors
    ///
    /// - `-EOPNOTSUPP (-95)`: 首期未实现的 map 类型
    /// - `-EINVAL (-22)`: `key/value/max_entries` 为零、超过上限或 Array key 宽度非法
    /// - `-ENOMEM (-12)`: 内存配额超限或 Array 预分配失败
    pub fn map_create(
        &self,
        map_type: BpfMapType,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        name: [u8; 16],
    ) -> Result<Arc<BpfMap>, i64> {
        let _ = self;
        BpfMap::create_with_name(map_type, key_size, value_size, max_entries, name).map(Arc::new)
    }

    /// 加载并验证程序对象；返回共享句柄，由调用方安装进进程 fd 表.
    ///
    /// # Errors
    ///
    /// - `-EPERM (-1)`: 未注册 verifier（安全默认）
    /// - `-EINVAL (-22)`: 验证器拒绝
    pub fn prog_load(
        &self,
        prog_type: BpfProgType,
        insns: Vec<BpfInsn>,
        license: Vec<u8>,
        name: [u8; 16],
    ) -> Result<Arc<BpfProg>, i64> {
        self.prog_load_with_maps(prog_type, insns, license, name, &[])
    }

    /// 带加载期 map 元数据快照加载并验证程序.
    ///
    /// 验证器按 `maps`（当前进程 fd → map 元数据）解析 R1 常量 map fd 并跟踪
    /// `MapValuePtr` 类型/边界/失效规则；未在任何 map 元数据中的 fd fail-closed.
    ///
    /// # Errors
    ///
    /// 同 [`BpfSubsystem::prog_load`].
    pub fn prog_load_with_maps(
        &self,
        prog_type: BpfProgType,
        insns: Vec<BpfInsn>,
        license: Vec<u8>,
        name: [u8; 16],
        maps: &[BpfMapMeta],
    ) -> Result<Arc<BpfProg>, i64> {
        let prog = BpfProg::new_with_meta(prog_type, insns, license, name);
        self.verify_loaded_prog(prog, maps).map_err(|err| err.errno)
    }

    /// 带加载期 map 引用表加载并验证程序；验证通过后程序永久钉住这些 map.
    ///
    /// `map_table` 来自当前进程 fd 表（map fd → `Arc<BpfMap>`）. 程序 load 后
    /// 即使原 fd 关闭，解释执行仍使用加载期解析的对象，避免 fd 复用导致访问
    /// 到错误 map. 验证器只接收从该表派生的只读元数据快照.
    ///
    /// # Errors
    ///
    /// 同 [`BpfSubsystem::prog_load`]；元数据快照分配失败返回 `-ENOMEM`。错误
    /// 结果携带 [`BpfLoadError`]，其中 `verifier_log` 保留验证器拒绝文案供
    /// 调用方按 `BPF_PROG_LOAD` 日志请求回写用户缓冲区.
    pub fn prog_load_with_map_table(
        &self,
        prog_type: BpfProgType,
        insns: Vec<BpfInsn>,
        license: Vec<u8>,
        name: [u8; 16],
        map_table: BTreeMap<u32, Arc<BpfMap>>,
    ) -> Result<Arc<BpfProg>, BpfLoadError> {
        let mut metas = Vec::new();
        if metas.try_reserve_exact(map_table.len()).is_err() {
            return Err(BpfLoadError::without_log(-(12i64)));
        }
        for (fd, map) in &map_table {
            metas.push(map.meta_with_fd(*fd));
        }
        let prog = BpfProg::new_with_meta_and_maps(prog_type, insns, license, name, map_table);
        self.verify_loaded_prog(prog, &metas)
    }

    /// 执行已加载并验证通过的程序.
    ///
    /// `data` 为 `SocketFilter` 报文数据（供 `LD_ABS`/`LD_IND`），`ctx_data` 为
    /// 程序上下文对象字节（R1）；map helper 使用程序加载期钉住的 map 引用表.
    ///
    /// # Errors
    ///
    /// - 程序未通过验证: [`BpfRunError::InvalidProgram`]
    /// - 解释执行错误: 见 [`BpfRunError`]
    pub fn prog_run(prog: &BpfProg, data: &[u8], ctx_data: &[u8]) -> Result<u64, BpfRunError> {
        if !prog.verified.load(Ordering::Acquire) {
            return Err(BpfRunError::InvalidProgram);
        }
        let ctx = BpfCtx {
            data,
            ctx_data,
            maps: prog.maps(),
        };
        BpfInterpreter::run(prog, &ctx)
    }

    /// 将已构造程序交给已注册验证器校验并封口.
    fn verify_loaded_prog(
        &self,
        prog: BpfProg,
        maps: &[BpfMapMeta],
    ) -> Result<Arc<BpfProg>, BpfLoadError> {
        let verifier_slot = self.verifier.lock();
        let Some(verifier) = *verifier_slot else {
            drop(verifier_slot);
            crate::klog_ffi!(
                klog_ffi_warn,
                "[BPF] no verifier registered, rejecting all programs"
            );
            return Err(BpfLoadError::without_log(-(1i64))); // EPERM
        };
        let result = verifier.verify_with_maps(&prog, maps);
        drop(verifier_slot);
        match result {
            VerifyResult::Ok => {
                prog.verified.store(true, Ordering::Release);
                Ok(Arc::new(prog))
            }
            VerifyResult::Err(msg) => {
                crate::klog_ffi!(
                    klog_ffi_warn,
                    "[BPF] verifier rejected: {}",
                    core::str::from_utf8(&msg).unwrap_or("???")
                );
                Err(BpfLoadError {
                    errno: -(22i64), // EINVAL
                    verifier_log: msg,
                })
            }
        }
    }
}

/// 全局 BPF 子系统实例
static BPF_SUBSYSTEM: BpfSubsystem = BpfSubsystem::new();

/// 初始化 BPF 子系统
pub fn bpf_init() {
    BPF_SUBSYSTEM.init();
}

/// 获取全局 BPF 子系统
#[must_use]
pub fn bpf_subsystem() -> &'static BpfSubsystem {
    &BPF_SUBSYSTEM
}

/// BPF 是否已初始化
pub fn bpf_is_initialized() -> bool {
    BPF_SUBSYSTEM.initialized.load(Ordering::Acquire)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lookup_with_key_ptr(key_ptr: u64, stack_base: u64, arena: &mut BpfMapValueArena) -> u64 {
        let map = BpfMap::create(BpfMapType::Hash, 8, 8, 8).expect("map create");
        assert!(map.update(&[0u8; 8], &[1u8; 8]).is_ok());
        let mut maps = BTreeMap::new();
        maps.insert(0u32, Arc::new(map));
        BpfHelper::execute(&mut BpfHelperArgs {
            id: helper_id::MAP_LOOKUP_ELEM,
            r1: 0,
            r2: key_ptr,
            r3: 0,
            r4: 0,
            maps: &maps,
            stack_base,
            stack_top: stack_base + u64::try_from(BPF_STACK_SIZE).unwrap_or(u64::MAX),
            ctx_data: &[],
            map_values: arena,
        })
    }

    #[test]
    fn helper_map_lookup_accepts_stack_key_pointer() {
        let mut stack = [0u8; BPF_STACK_SIZE];
        let base = stack.as_mut_ptr() as u64;
        let mut arena = BpfMapValueArena::new();
        // 8 字节 key 恰好落在栈内最后 8 字节；lookup 返回可解引用快照指针.
        let ptr = lookup_with_key_ptr(base + 504, base, &mut arena);
        assert_ne!(ptr, 0);
        assert_eq!(arena.bytes_for_ptr(ptr, 8), Some(&[1u8; 8][..]));
    }

    #[test]
    fn helper_map_lookup_rejects_out_of_bounds_key_pointer() {
        let mut stack = [0u8; BPF_STACK_SIZE];
        let base = stack.as_mut_ptr() as u64;
        let mut arena = BpfMapValueArena::new();
        // 起始在栈内但 key 8 字节越过栈顶 → 必须返回 -1, 不得解引用.
        assert_eq!(lookup_with_key_ptr(base + 505, base, &mut arena), u64::MAX);
        // 完全在栈外的伪造指针同样拒绝.
        assert_eq!(lookup_with_key_ptr(0xdead_beef, base, &mut arena), u64::MAX);
    }

    #[test]
    fn interpreter_runs_and_enforces_instruction_budget() {
        let maps = BTreeMap::new();
        let ctx = BpfCtx {
            data: &[],
            ctx_data: &[],
            maps: &maps,
        };
        let prog = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 7),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(BpfInterpreter::run(&prog, &ctx), Ok(7));
        assert_eq!(BPF_MAX_EXEC_INSNS, 1_000_000);

        let loop_prog = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::JMP | opcode::JA, 0, 0, -1, 0),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run_with_budget(&loop_prog, &ctx, 4),
            Err(BpfRunError::InstructionBudgetExceeded)
        );
        assert_eq!(
            BpfInterpreter::run_with_budget(&prog, &ctx, 0),
            Err(BpfRunError::InstructionBudgetExceeded)
        );
    }

    #[test]
    fn interpreter_packet_loads_are_bounded_and_big_endian() {
        let maps = BTreeMap::new();
        let packet = [
            0xde, 0xad, 0xbe, 0xef, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09,
        ];
        let ctx = BpfCtx {
            data: &packet,
            ctx_data: &[],
            maps: &maps,
        };

        let abs_w = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 1),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run(&abs_w, &ctx),
            Ok(0xadbe_ef01u64),
            "LD_ABS_W 按网络字节序读取"
        );

        let abs_dw = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::LD | opcode::ABS | opcode::DW, 0, 0, 0, 1),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run(&abs_dw, &ctx),
            Ok(0xadbe_ef01_0203_0405u64)
        );

        let abs_oob = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 10),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(BpfInterpreter::run(&abs_oob, &ctx), Ok(0));

        let ind_h = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::ALU64 | opcode::MOV, 2, 0, 0, 2),
                BpfInsn::new(opcode::LD | opcode::IND | opcode::H, 0, 2, 0, 1),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(BpfInterpreter::run(&ind_h, &ctx), Ok(0xef01));

        let kprobe_abs = BpfProg::new(
            BpfProgType::Kprobe,
            vec![
                BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 0),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run(&kprobe_abs, &ctx),
            Err(BpfRunError::UnsupportedInstruction)
        );

        let bad_dst = BpfProg::new(
            BpfProgType::SocketFilter,
            vec![
                BpfInsn::new(opcode::LD | opcode::ABS | opcode::W, 1, 0, 0, 0),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run(&bad_dst, &ctx),
            Err(BpfRunError::UnsupportedInstruction)
        );
    }

    #[test]
    fn interpreter_rejects_invalid_helpers_and_clears_scratch() {
        let maps = BTreeMap::new();
        let ctx = BpfCtx {
            data: &[],
            ctx_data: &[],
            maps: &maps,
        };
        let unknown = BpfProg::new(
            BpfProgType::Kprobe,
            vec![
                BpfInsn::new(opcode::JMP | opcode::CALL, 0, 0, 0, 99),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run(&unknown, &ctx),
            Err(BpfRunError::InvalidHelper)
        );

        let pseudo = BpfProg::new(
            BpfProgType::Kprobe,
            vec![
                BpfInsn::new(
                    opcode::JMP | opcode::CALL,
                    0,
                    1,
                    0,
                    helper_id::KTIME_GET_NS as i32,
                ),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(
            BpfInterpreter::run(&pseudo, &ctx),
            Err(BpfRunError::InvalidHelper)
        );

        let ktime = BpfProg::new(
            BpfProgType::Kprobe,
            vec![
                BpfInsn::new(
                    opcode::JMP | opcode::CALL,
                    0,
                    0,
                    0,
                    helper_id::KTIME_GET_NS as i32,
                ),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        let before = crate::privileged::timer::get_uptime_ns();
        let result = BpfInterpreter::run(&ktime, &ctx).expect("ktime program");
        let after = crate::privileged::timer::get_uptime_ns();
        assert!(result >= before && result <= after);

        // 初始 R1 = ctx 指针 (非零); TRACE_PRINTK 返回 0 后 R1 必须被清零.
        let data = b"x";
        let ctx = BpfCtx {
            data,
            ctx_data: data,
            maps: &maps,
        };
        let scratch = BpfProg::new(
            BpfProgType::Kprobe,
            vec![
                BpfInsn::new(opcode::ALU64 | opcode::MOV, 2, 0, 0, 0),
                BpfInsn::new(opcode::ALU64 | opcode::MOV, 3, 0, 0, 0),
                BpfInsn::new(
                    opcode::JMP | opcode::CALL,
                    0,
                    0,
                    0,
                    helper_id::TRACE_PRINTK as i32,
                ),
                BpfInsn::new(opcode::ALU64 | opcode::ADD | opcode::X, 0, 1, 0, 0),
                BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert_eq!(BpfInterpreter::run(&scratch, &ctx), Ok(0));
    }

    #[test]
    fn helper_ktime_and_trace_printk_marker_semantics() {
        let maps = BTreeMap::new();
        fn run_helper(
            maps: &BTreeMap<u32, Arc<BpfMap>>,
            ctx_data: &[u8],
            id: u32,
            r1: u64,
            r2: u64,
            r3: u64,
        ) -> u64 {
            let mut arena = BpfMapValueArena::new();
            let mut args = BpfHelperArgs {
                id,
                r1,
                r2,
                r3,
                r4: 0,
                maps,
                stack_base: 0,
                stack_top: 0,
                ctx_data,
                map_values: &mut arena,
            };
            BpfHelper::execute(&mut args)
        }

        let before = crate::privileged::timer::get_uptime_ns();
        let now = run_helper(&maps, &[], helper_id::KTIME_GET_NS, 0, 0, 0);
        let after = crate::privileged::timer::get_uptime_ns();
        assert!(now >= before && now <= after);

        let fmt = b"%d";
        let fmt_ptr = fmt.as_ptr() as u64;
        assert_eq!(
            run_helper(&maps, fmt, helper_id::TRACE_PRINTK, fmt_ptr, 2, 9),
            0,
            "trace_printk 作为 ftrace marker 成功返回 0, 不返回伪字节数"
        );
        assert_eq!(
            run_helper(&maps, fmt, helper_id::TRACE_PRINTK, 0xdead_beef, 2, 9),
            (-(22i64)).cast_unsigned(),
            "越界格式串指针必须 EINVAL"
        );
        assert_eq!(
            run_helper(
                &maps,
                fmt,
                helper_id::TRACE_PRINTK,
                fmt_ptr,
                BPF_TRACE_PRINTK_MAX_FMT_SIZE as u64 + 1,
                9
            ),
            (-(22i64)).cast_unsigned(),
            "超长格式串必须 EINVAL"
        );
        assert_eq!(
            run_helper(&maps, &[], 999, 0, 0, 0),
            (-(22i64)).cast_unsigned(),
            "未知 helper fail-closed"
        );
    }

    #[test]
    fn percpu_maps_keep_independent_cpu_slots_and_stride() {
        let map = BpfMap::create_with_name_and_cpus(BpfMapType::PerCpuHash, 4, 8, 4, [0u8; 16], 2)
            .expect("PerCpuHash create");
        assert_eq!(map.def().num_cpus, 2);
        let key = [7u8, 0, 0, 0];
        assert_eq!(map.update_current_cpu(&key, &[1u8; 8], 0, 0), Ok(1));
        assert_eq!(map.update_current_cpu(&key, &[2u8; 8], 1, 0), Ok(2));
        let mut slot0 = [0u8; 8];
        let mut slot1 = [0u8; 8];
        assert!(map.lookup_current_cpu(&key, 0, &mut slot0).is_some());
        assert!(map.lookup_current_cpu(&key, 1, &mut slot1).is_some());
        assert_eq!(slot0, [1u8; 8]);
        assert_eq!(slot1, [2u8; 8]);
        let mut all = [0u8; 16];
        assert!(map.lookup_all_cpus(&key, &mut all).is_some());
        assert_eq!(&all[..8], &[1u8; 8]);
        assert_eq!(&all[8..], &[2u8; 8]);

        // value_size=5 时按 8 字节 stride 对齐并清零 padding.
        let padded =
            BpfMap::create_with_name_and_cpus(BpfMapType::PerCpuArray, 4, 5, 4, [0u8; 16], 2)
                .expect("PerCpuArray create");
        let stride = percpu_value_stride(5);
        assert_eq!(stride, 8);
        assert_eq!(
            percpu_user_buffer_size(5),
            stride * map_cpu_count() as usize
        );
        assert_eq!(stride * padded.def().num_cpus as usize, 16);
        let mut input = [0u8; 16];
        input[..5].copy_from_slice(&[1, 2, 3, 4, 5]);
        input[8..13].copy_from_slice(&[6, 7, 8, 9, 10]);
        input[5..8].fill(0xaa);
        input[13..16].fill(0xbb);
        assert!(padded.update_all_cpus(&[0u8; 4], &input, 0).is_ok());
        let mut out = [0xccu8; 16];
        assert!(padded.lookup_all_cpus(&[0u8; 4], &mut out).is_some());
        assert_eq!(&out[..8], &[1, 2, 3, 4, 5, 0, 0, 0]);
        assert_eq!(&out[8..], &[6, 7, 8, 9, 10, 0, 0, 0]);
    }

    #[test]
    fn update_flags_contracts_and_delete_generation() {
        let map = BpfMap::create(BpfMapType::Hash, 4, 8, 4).expect("Hash create");
        let key = [3u8, 0, 0, 0];
        assert_eq!(map.update_current_cpu(&key, &[1u8; 8], 0, 3), Err(-22));
        assert_eq!(
            map.update_current_cpu(&key, &[1u8; 8], 0, edgine_abi::bpf::BPF_NOEXIST),
            Ok(1)
        );
        assert_eq!(
            map.update_current_cpu(&key, &[2u8; 8], 0, edgine_abi::bpf::BPF_NOEXIST),
            Err(-17)
        );
        assert_eq!(
            map.update_current_cpu(&key, &[2u8; 8], 0, edgine_abi::bpf::BPF_EXIST),
            Ok(2)
        );
        assert_eq!(
            map.update_current_cpu(&[9u8, 0, 0, 0], &[2u8; 8], 0, edgine_abi::bpf::BPF_EXIST),
            Err(-2)
        );

        let generation = map.generation();
        assert_eq!(
            map.commit_value_at_generation(&key, 0, 2, &[9, 9], generation),
            Ok(generation + 1)
        );
        let mut value = [0u8; 8];
        assert!(map.lookup(&key, &mut value));
        assert_eq!(value, [2, 2, 9, 9, 2, 2, 2, 2]);
        assert_eq!(
            map.commit_value_at_generation(&key, 0, 2, &[8], generation),
            Err(-11)
        );
        let current = map.generation();
        assert!(map.lookup_current_cpu(&key, 0, &mut value).is_some());
        assert_eq!(map.delete_with_generation(&key), true);
        assert_eq!(map.delete_with_generation(&key), false);
        assert_eq!(
            map.commit_value_at_generation(&key, 0, 0, &[1], current),
            Err(-11)
        );
        assert_eq!(
            map.commit_value_at_generation(&key, 0, 0, &[1], map.generation()),
            Err(-2)
        );
    }

    #[test]
    fn map_value_arena_writes_through_and_rejects_stale_entries() {
        let map = Arc::new(BpfMap::create(BpfMapType::Hash, 4, 8, 4).expect("Hash create"));
        let key = [0u8, 0, 0, 0];
        assert!(map.update(&key, &[1u8; 8]).is_ok());
        let mut maps = BTreeMap::new();
        maps.insert(0u32, map.clone());
        let mut stack = [0u8; BPF_STACK_SIZE];
        let base = stack.as_mut_ptr() as u64;
        stack[BPF_STACK_SIZE - 4..].copy_from_slice(&key);
        let mut arena = BpfMapValueArena::new();
        let ptr = BpfHelper::execute(&mut BpfHelperArgs {
            id: helper_id::MAP_LOOKUP_ELEM,
            r1: 0,
            r2: base + 508,
            r3: 0,
            r4: 0,
            maps: &maps,
            stack_base: base,
            stack_top: base + 512,
            ctx_data: &[],
            map_values: &mut arena,
        });
        assert_ne!(ptr, 0);
        assert_eq!(arena.read(ptr, 2), Ok(0x0101));
        assert_eq!(arena.write(ptr, &[9, 8]), Ok(()));
        assert_eq!(arena.read(ptr, 2), Ok(0x0809));
        let mut value = [0u8; 8];
        assert!(map.lookup(&key, &mut value));
        assert_eq!(value[..2], [9, 8]);

        // 外部 update 改变代际后旧快照读写均拒绝, 直到重新 lookup.
        assert_eq!(map.update(&key, &[5u8; 8]), Ok(()));
        assert_eq!(arena.read(ptr, 2), Err(BpfRunError::InvalidMapValue));
        assert_eq!(arena.write(ptr, &[1]), Err(BpfRunError::InvalidMapValue));
        let ptr2 = BpfHelper::execute(&mut BpfHelperArgs {
            id: helper_id::MAP_LOOKUP_ELEM,
            r1: 0,
            r2: base + 508,
            r3: 0,
            r4: 0,
            maps: &maps,
            stack_base: base,
            stack_top: base + 512,
            ctx_data: &[],
            map_values: &mut arena,
        });
        assert_ne!(ptr2, 0);
        assert_eq!(arena.read(ptr2, 2), Ok(0x0505));
        assert_eq!(arena.read(ptr, 2), Err(BpfRunError::InvalidMemoryAccess));
    }

    #[test]
    fn helper_map_missing_key_and_update_flags_semantics() {
        let map = Arc::new(BpfMap::create(BpfMapType::Hash, 4, 8, 4).expect("Hash create"));
        let mut maps = BTreeMap::new();
        maps.insert(0u32, map.clone());
        let mut ctx_buf = [0u8; 16];
        ctx_buf[..4].copy_from_slice(&[1, 0, 0, 0]);
        ctx_buf[4..12].copy_from_slice(&[7u8; 8]);
        let ctx_ptr = ctx_buf.as_ptr() as u64;
        let key_ptr = ctx_ptr;
        let mut arena = BpfMapValueArena::new();
        fn call(
            maps: &BTreeMap<u32, Arc<BpfMap>>,
            ctx_buf: &[u8],
            arena: &mut BpfMapValueArena,
            id: u32,
            r2: u64,
            r4: u64,
        ) -> u64 {
            let ctx_ptr = ctx_buf.as_ptr() as u64;
            let value_ptr = ctx_ptr + 4;
            let mut args = BpfHelperArgs {
                id,
                r1: 0,
                r2,
                r3: value_ptr,
                r4,
                maps,
                stack_base: 0,
                stack_top: 0,
                ctx_data: ctx_buf,
                map_values: arena,
            };
            BpfHelper::execute(&mut args)
        }
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_LOOKUP_ELEM,
                key_ptr,
                0
            ),
            0
        );
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_UPDATE_ELEM,
                key_ptr,
                3
            ),
            (-(22i64)).cast_unsigned()
        );
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_UPDATE_ELEM,
                key_ptr,
                edgine_abi::bpf::BPF_EXIST
            ),
            (-(2i64)).cast_unsigned()
        );
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_UPDATE_ELEM,
                key_ptr,
                0
            ),
            0
        );
        let ptr = call(
            &maps,
            &ctx_buf,
            &mut arena,
            helper_id::MAP_LOOKUP_ELEM,
            key_ptr,
            0,
        );
        assert_ne!(ptr, 0);
        assert_eq!(arena.bytes_for_ptr(ptr, 8), Some(&[7u8; 8][..]));
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_DELETE_ELEM,
                key_ptr,
                0
            ),
            0
        );
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_DELETE_ELEM,
                key_ptr,
                0
            ),
            (-(2i64)).cast_unsigned()
        );
        assert_eq!(
            call(
                &maps,
                &ctx_buf,
                &mut arena,
                helper_id::MAP_LOOKUP_ELEM,
                key_ptr,
                0
            ),
            0
        );
    }

    #[test]
    fn interpreter_map_value_ptr_null_check_read_write_roundtrip() {
        let map = Arc::new(BpfMap::create(BpfMapType::Hash, 4, 8, 4).expect("Hash create"));
        let key = [0u8; 4];
        assert!(map.update(&key, &[0u8; 8]).is_ok());
        let mut maps = BTreeMap::new();
        maps.insert(0u32, map.clone());
        let ctx = BpfCtx {
            data: &[],
            ctx_data: &[],
            maps: &maps,
        };
        let insns = vec![
            BpfInsn::new(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            BpfInsn::new(opcode::ST | opcode::DW, 10, 0, -8, 0),
            BpfInsn::new(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            BpfInsn::new(opcode::ALU64 | opcode::ADD, 2, 0, 0, -8),
            BpfInsn::new(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 4, 0),
            BpfInsn::new(opcode::ALU64 | opcode::MOV, 1, 0, 0, 42),
            BpfInsn::new(opcode::STX | opcode::DW | opcode::MEM, 0, 1, 0, 0),
            BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = BpfProg::new(BpfProgType::Kprobe, insns);
        assert_eq!(BpfInterpreter::run(&prog, &ctx), Ok(0));
        let mut value = [0u8; 8];
        assert!(map.lookup(&key, &mut value));
        assert_eq!(value, 42u64.to_le_bytes());

        // key 不存在: lookup 返回 NULL 走 fail 分支.
        let missing = Arc::new(BpfMap::create(BpfMapType::Hash, 4, 8, 4).expect("Hash create"));
        let mut maps2 = BTreeMap::new();
        maps2.insert(0u32, missing);
        let ctx2 = BpfCtx {
            data: &[],
            ctx_data: &[],
            maps: &maps2,
        };
        let insns2 = vec![
            BpfInsn::new(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            BpfInsn::new(opcode::ST | opcode::DW, 10, 0, -8, 0),
            BpfInsn::new(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            BpfInsn::new(opcode::ALU64 | opcode::ADD, 2, 0, 0, -8),
            BpfInsn::new(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            BpfInsn::new(opcode::JMP | opcode::JEQ, 0, 0, 1, 0),
            BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog2 = BpfProg::new(BpfProgType::Kprobe, insns2);
        assert_eq!(BpfInterpreter::run(&prog2, &ctx2), Ok(0));
    }
}

#[cfg(test)]
mod abi_tests {
    use super::*;

    #[test]
    fn linux_enum_values_align_uapi() {
        assert_eq!(BpfMapType::from_u32(1), Some(BpfMapType::Hash));
        assert_eq!(BpfMapType::from_u32(2), Some(BpfMapType::Array));
        assert_eq!(BpfMapType::from_u32(3), Some(BpfMapType::ProgArray));
        assert_eq!(BpfMapType::from_u32(4), Some(BpfMapType::PerfEventArray));
        assert_eq!(BpfMapType::from_u32(5), Some(BpfMapType::PerCpuHash));
        assert_eq!(BpfMapType::from_u32(6), Some(BpfMapType::PerCpuArray));
        assert_eq!(BpfMapType::from_u32(0), None);
        assert_eq!(BpfProgType::from_u32(1), Some(BpfProgType::SocketFilter));
        assert_eq!(BpfProgType::from_u32(2), Some(BpfProgType::Kprobe));
        assert_eq!(BpfProgType::from_u32(5), Some(BpfProgType::Tracepoint));
        assert_eq!(BpfProgType::from_u32(3), None);
        assert_eq!(BpfProgType::from_u32(4), None);
    }

    #[test]
    fn unsupported_map_types_are_not_silently_downgraded() {
        for ty in [BpfMapType::ProgArray, BpfMapType::PerfEventArray] {
            assert!(!ty.is_supported());
            assert_eq!(BpfMap::create(ty, 4, 8, 4).err(), Some(-95));
        }
        for ty in [BpfMapType::PerCpuHash, BpfMapType::PerCpuArray] {
            assert!(ty.is_supported());
            assert!(BpfMap::create(ty, 4, 8, 4).is_ok());
        }
        let map = BpfMap::create(BpfMapType::Hash, 4, 8, 4).expect("Hash map create");
        assert!(map.def().id >= 1);
    }

    #[test]
    fn map_params_enforce_bounds_and_array_key_width() {
        assert_eq!(BpfMap::create(BpfMapType::Hash, 0, 8, 4).err(), Some(-22));
        assert_eq!(BpfMap::create(BpfMapType::Hash, 4, 0, 4).err(), Some(-22));
        assert_eq!(BpfMap::create(BpfMapType::Hash, 4, 8, 0).err(), Some(-22));
        assert_eq!(
            BpfMap::create(BpfMapType::Hash, BPF_MAX_KEY_SIZE + 1, 8, 4).err(),
            Some(-22)
        );
        assert_eq!(
            BpfMap::create(BpfMapType::Hash, 4, BPF_MAX_VALUE_SIZE + 1, 4).err(),
            Some(-22)
        );
        assert_eq!(
            BpfMap::create(BpfMapType::Hash, 4, 8, BPF_MAX_ENTRIES + 1).err(),
            Some(-22)
        );
        for key_size in [1u32, 2, 4, 8] {
            assert!(BpfMap::create(BpfMapType::Array, key_size, 8, 4).is_ok());
        }
        for key_size in [3u32, 5, 16, BPF_MAX_KEY_SIZE] {
            assert_eq!(
                BpfMap::create(BpfMapType::Array, key_size, 8, 4).err(),
                Some(-22)
            );
        }
        // 单项合法但组合超过 4 MiB 预算：返回 ENOMEM，不触发预分配.
        assert_eq!(
            BpfMap::create(BpfMapType::Array, 4, BPF_MAX_VALUE_SIZE, 2048).err(),
            Some(-12)
        );
        assert_eq!(
            BpfMap::create(BpfMapType::Hash, 8, BPF_MAX_VALUE_SIZE, 2048).err(),
            Some(-12)
        );
        // 上限本身的合法 Hash/Array 组合可创建.
        let max_hash =
            BpfMap::create(BpfMapType::Hash, 4, 8, BPF_MAX_ENTRIES).expect("Hash 上限边界应允许");
        assert_eq!(max_hash.def().max_entries, BPF_MAX_ENTRIES);
        let max_array =
            BpfMap::create(BpfMapType::Array, 4, 8, BPF_MAX_ENTRIES).expect("Array 上限边界应允许");
        assert_eq!(max_array.def().max_entries, BPF_MAX_ENTRIES);
    }
}
