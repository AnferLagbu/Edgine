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
    /// Per-CPU 哈希表（Linux `BPF_MAP_TYPE_PERCPU_HASH`，首期未支持）.
    PerCpuHash = 5,
    /// Per-CPU 数组（Linux `BPF_MAP_TYPE_PERCPU_ARRAY`，首期未支持）.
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
        matches!(self, Self::Hash | Self::Array)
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
    /// Map 类型 (哈希表或数组).
    pub map_type: BpfMapType,
    /// 键的固定字节数.
    pub key_size: u32,
    /// 值的固定字节数.
    pub value_size: u32,
    /// 最大条目数: 数组为容量, 哈希表为插入上限.
    pub max_entries: u32,
    /// 对象名（Linux `map_name`，NUL 填充）.
    pub name: [u8; 16],
}

/// BPF Map 实例
pub enum BpfMap {
    /// 哈希表: key → value
    Hash {
        /// Map 定义 (键值尺寸与条目上限).
        def: BpfMapDef,
        /// 哈希表存储, 由自旋锁保护.
        data: IrqSpinLock<BTreeMap<Vec<u8>, Vec<u8>>>,
    },
    /// 数组: index → value
    Array {
        /// Map 定义 (键值尺寸与容量).
        def: BpfMapDef,
        /// 数组槽位; 空槽为 `None`.
        data: IrqSpinLock<Vec<Option<Vec<u8>>>>,
    },
}

/// 计算 Map 的保守内存估算（字节）；仅接受已支持的 Hash/Array 类型.
fn estimate_map_bytes(
    map_type: BpfMapType,
    key_size: u32,
    value_size: u32,
    max_entries: u32,
) -> Option<usize> {
    let key = usize::try_from(key_size).ok()?;
    let value = usize::try_from(value_size).ok()?;
    let entries = usize::try_from(max_entries).ok()?;
    let per_entry = match map_type {
        BpfMapType::Hash => key
            .checked_add(value)?
            .checked_add(BPF_MAP_ENTRY_OVERHEAD_BYTES)?,
        BpfMapType::Array => value.checked_add(core::mem::size_of::<Option<Vec<u8>>>())?,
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
) -> Result<(), i64> {
    if !map_type.is_supported() {
        return Err(-(95i64));
    }
    if key_size == 0
        || value_size == 0
        || max_entries == 0
        || key_size > BPF_MAX_KEY_SIZE
        || value_size > BPF_MAX_VALUE_SIZE
        || max_entries > BPF_MAX_ENTRIES
    {
        return Err(-(22i64));
    }
    if matches!(map_type, BpfMapType::Array) && !matches!(key_size, 1 | 2 | 4 | 8) {
        return Err(-(22i64));
    }
    let Some(bytes) = estimate_map_bytes(map_type, key_size, value_size, max_entries) else {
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
    /// 同 [`BpfMap::create`]；Array 预分配走 `try_reserve_exact`，失败返回 `-ENOMEM`
    /// 而不 panic.
    pub fn create_with_name(
        map_type: BpfMapType,
        key_size: u32,
        value_size: u32,
        max_entries: u32,
        name: [u8; 16],
    ) -> Result<Self, i64> {
        validate_map_params(map_type, key_size, value_size, max_entries)?;
        let def = BpfMapDef {
            id: next_bpf_object_id(),
            map_type,
            key_size,
            value_size,
            max_entries,
            name,
        };
        match map_type {
            BpfMapType::Hash => Ok(Self::Hash {
                def,
                data: IrqSpinLock::new(BTreeMap::new()),
            }),
            BpfMapType::Array => {
                let entries = usize::try_from(max_entries).map_err(|_| -(12i64))?;
                let mut data = Vec::new();
                data.try_reserve_exact(entries).map_err(|_| -(12i64))?;
                data.resize(entries, None);
                Ok(Self::Array {
                    def,
                    data: IrqSpinLock::new(data),
                })
            }
            BpfMapType::ProgArray
            | BpfMapType::PerfEventArray
            | BpfMapType::PerCpuHash
            | BpfMapType::PerCpuArray => Err(-(95i64)),
        }
    }

    /// 查找元素
    pub fn lookup(&self, key: &[u8], value_out: &mut [u8]) -> bool {
        match self {
            Self::Hash { def, data } => {
                if key.len() != def.key_size as usize {
                    return false;
                }
                let map = data.lock();
                map.get(key).is_some_and(|v| {
                    let copy_len = core::cmp::min(v.len(), value_out.len());
                    value_out[..copy_len].copy_from_slice(&v[..copy_len]);
                    true
                })
            }
            Self::Array { def, data } => {
                if key.len() != def.key_size as usize {
                    return false;
                }
                let Some(idx) = Self::key_to_index(key, def.key_size) else {
                    return false;
                };
                let map = data.lock();
                if idx < map.len() {
                    map[idx].as_ref().is_some_and(|v| {
                        let copy_len = core::cmp::min(v.len(), value_out.len());
                        value_out[..copy_len].copy_from_slice(&v[..copy_len]);
                        true
                    })
                } else {
                    false
                }
            }
        }
    }

    /// 更新/插入元素.
    ///
    /// # Errors
    ///
    /// - `-EINVAL`: key/value 长度不匹配、Hash 已满或 Array 索引越界
    /// - `-ENOMEM`: 键值副本分配失败
    pub fn update(&self, key: &[u8], value: &[u8]) -> Result<(), i64> {
        match self {
            Self::Hash { def, data } => {
                if key.len() != def.key_size as usize || value.len() != def.value_size as usize {
                    return Err(-(22i64));
                }
                let key_copy = try_copy_bytes(key)?;
                let value_copy = try_copy_bytes(value)?;
                let mut map = data.lock();
                if map.len() >= def.max_entries as usize && !map.contains_key(key) {
                    return Err(-(22i64)); // 满
                }
                map.insert(key_copy, value_copy);
                Ok(())
            }
            Self::Array { def, data } => {
                if key.len() != def.key_size as usize || value.len() != def.value_size as usize {
                    return Err(-(22i64));
                }
                let Some(idx) = Self::key_to_index(key, def.key_size) else {
                    return Err(-(22i64));
                };
                let value_copy = try_copy_bytes(value)?;
                let mut map = data.lock();
                if idx < map.len() {
                    map[idx] = Some(value_copy);
                    Ok(())
                } else {
                    Err(-(22i64))
                }
            }
        }
    }

    /// 删除元素
    pub fn delete(&self, key: &[u8]) -> bool {
        match self {
            Self::Hash { def, data } => {
                if key.len() != def.key_size as usize {
                    return false;
                }
                data.lock().remove(key).is_some()
            }
            Self::Array { def, data } => {
                let Some(idx) = Self::key_to_index(key, def.key_size) else {
                    return false;
                };
                let mut map = data.lock();
                if idx < map.len() {
                    map[idx] = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// 获取 Map 定义
    pub fn def(&self) -> &BpfMapDef {
        match self {
            Self::Hash { def, .. } | Self::Array { def, .. } => def,
        }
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
}

impl BpfProg {
    /// 以程序类型与指令序列创建程序实例, 引用计数初始化为 1.
    #[must_use]
    pub fn new(prog_type: BpfProgType, insns: Vec<BpfInsn>) -> Self {
        Self::new_with_meta(prog_type, insns, Vec::new(), [0u8; 16])
    }

    /// 以程序类型、指令序列、license 与名字创建程序实例.
    #[must_use]
    pub fn new_with_meta(
        prog_type: BpfProgType,
        insns: Vec<BpfInsn>,
        license: Vec<u8>,
        name: [u8; 16],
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
        }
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
    /// 验证 BPF 程序
    fn verify(&self, prog: &BpfProg) -> VerifyResult;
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
}

/// BPF Helper 函数
pub struct BpfHelper;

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
    /// Map FD → `Arc<BpfMap>` 映射
    pub maps: &'a BTreeMap<u32, Arc<BpfMap>>,
    /// 当前解释器栈的起始地址 (含).
    pub stack_base: u64,
    /// 当前解释器栈的结束地址 (不含).
    pub stack_top: u64,
    /// 当前程序上下文数据, helper 指针参数只允许落在此区间或栈内.
    pub ctx_data: &'a [u8],
}

/// 校验 helper 指针参数并转为切片: 必须整体落在解释器栈或上下文中.
fn arg_bytes<'a>(args: &'a BpfHelperArgs<'_>, ptr: u64, len: usize) -> Option<&'a [u8]> {
    if len == 0 {
        return Some(&[]);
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
        )
    }

    /// 执行 helper 函数
    ///
    /// # 参数
    /// - `args.id`: helper 函数 ID
    /// - `args.r1`-`args.r3`: eBPF 寄存器值
    /// - `args.maps`: Map FD → `Arc<BpfMap>` 映射
    ///
    /// 返回: R0 的值.
    ///
    /// # 语义
    /// - `KTIME_GET_NS`: 返回系统单调 uptime 纳秒数.
    /// - `TRACE_PRINTK`: 仅作为 ftrace 标记记录 `(fmt_len, arg1)` 元数据, 不解析
    ///   或格式化格式串; 成功返回 `0` (不返回写入字节数伪值), 指针越界或长度超过
    ///   `BPF_TRACE_PRINTK_MAX_FMT_SIZE` 返回 `-EINVAL`.
    /// - 未知 helper ID fail-closed, 返回 `-EINVAL`.
    #[must_use]
    pub fn execute(args: &BpfHelperArgs<'_>) -> u64 {
        let BpfHelperArgs {
            id,
            r1,
            r2,
            r3,
            maps,
            ..
        } = *args;
        match id {
            helper_id::KTIME_GET_NS => crate::privileged::timer::get_uptime_ns(),
            helper_id::GET_SMP_PROCESSOR => u64::from(crate::privileged::smp::current_cpu_index()),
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
                // r1 = map_fd, r2 = key_ptr
                let map_fd = crate::privileged::glue::low_u32_from_u64(r1);
                maps.get(&map_fd).map_or(0, |map| {
                    let key_size = map.def().key_size as usize;
                    let Some(key) = arg_bytes(args, r2, key_size) else {
                        return (-(1i64)).cast_unsigned();
                    };
                    let value_size = usize::try_from(map.def().value_size).unwrap_or(0);
                    let mut value = Vec::new();
                    if value.try_reserve_exact(value_size).is_err() {
                        return (-(12i64)).cast_unsigned();
                    }
                    value.resize(value_size, 0);
                    // 返回 1 表示找到 (简化: 不返回 value 指针)
                    u64::from(map.lookup(key, &mut value))
                })
            }
            helper_id::MAP_UPDATE_ELEM => {
                // 寄存器分配: r1=map_fd, r2=key_ptr, r3=value_ptr, r4=flags
                let map_fd = crate::privileged::glue::low_u32_from_u64(r1);
                maps.get(&map_fd).map_or((-(1i64)).cast_unsigned(), |map| {
                    let key_size = map.def().key_size as usize;
                    let val_size = map.def().value_size as usize;
                    let (Some(key), Some(value)) =
                        (arg_bytes(args, r2, key_size), arg_bytes(args, r3, val_size))
                    else {
                        return (-(1i64)).cast_unsigned();
                    };
                    match map.update(key, value) {
                        Ok(()) => 0,
                        Err(e) => e.cast_unsigned(),
                    }
                })
            }
            helper_id::MAP_DELETE_ELEM => {
                let map_fd = crate::privileged::glue::low_u32_from_u64(r1);
                maps.get(&map_fd).map_or((-(1i64)).cast_unsigned(), |map| {
                    let key_size = map.def().key_size as usize;
                    let Some(key) = arg_bytes(args, r2, key_size) else {
                        return (-(1i64)).cast_unsigned();
                    };
                    if map.delete(key) {
                        0
                    } else {
                        (-(1i64)).cast_unsigned()
                    }
                })
            }
            _ => (-(22i64)).cast_unsigned(),
        }
    }
}

// ============================================================================
// BPF 解释器
// ============================================================================

/// eBPF 解释器执行上下文
pub struct BpfCtx<'a> {
    /// 输入数据 (`SocketFilter` 报文数据; 切片长度即 packet 边界)
    pub data: &'a [u8],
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
}

/// eBPF 解释器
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

        // R1 = ctx 指针, R10 = 栈顶
        regs[reg::R1] = ctx.data.as_ptr() as u64;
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

            match insn.class() {
                opcode::ALU | opcode::ALU64 => {
                    Self::exec_alu(insn, &mut regs);
                    pc += 1;
                }
                opcode::LD | opcode::LDX => {
                    Self::exec_ld(insn, &mut regs, prog.prog_type, ctx.data)?;
                    pc += 1;
                }
                opcode::ST | opcode::STX => {
                    Self::exec_st(&insn, &mut regs);
                    pc += 1;
                }
                opcode::JMP | opcode::JMP32 => {
                    if let Some(next) =
                        Self::exec_jmp(insn, &mut regs, pc, max_pc, ctx.maps, ctx.data)?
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
        ctx_data: &[u8],
    ) -> Result<(), BpfRunError> {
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
            return Self::exec_packet_ld(insn, regs, prog_type, ctx_data);
        }

        if insn.class() == opcode::LDX && mode == opcode::MEM {
            let src = usize::from(insn.src());
            let addr = regs[src].wrapping_add(i64::from(insn.off).cast_unsigned());
            match op & 0x18 {
                opcode::W => {
                    // LDX_MEM_W: 从 *(u32*)(src + off) 加载
                    let ptr = addr as *const u32;
                    if !ptr.is_null() {
                        // SAFETY: 验证器保证 addr 指向有效内存 (MapValue/Stack/Ctx)
                        regs[dst] = u64::from(unsafe { core::ptr::read_unaligned(ptr) });
                    }
                }
                opcode::H => {
                    let ptr = addr as *const u16;
                    if !ptr.is_null() {
                        // SAFETY: 同 LDX_MEM_W
                        regs[dst] = u64::from(unsafe { core::ptr::read_unaligned(ptr) });
                    }
                }
                opcode::B => {
                    let ptr = addr as *const u8;
                    if !ptr.is_null() {
                        // SAFETY: 同 LDX_MEM_W
                        regs[dst] = u64::from(unsafe { core::ptr::read_unaligned(ptr) });
                    }
                }
                opcode::DW => {
                    let ptr = addr as *const u64;
                    if !ptr.is_null() {
                        // SAFETY: 同 LDX_MEM_W
                        regs[dst] = unsafe { core::ptr::read_unaligned(ptr) };
                    }
                }
                _ => return Err(BpfRunError::UnsupportedInstruction),
            }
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

    fn exec_st(insn: &BpfInsn, regs: &mut [u64; BPF_REG_NUM]) {
        // B-14 纵深防线: 验证器已拒绝 STX ATOMIC; 若未经验证直接执行, 也不得
        // 静默退化为普通 store.
        if insn.class() == opcode::STX && (insn.op & 0xe0) == opcode::ATOMIC {
            return;
        }
        let dst = insn.dst() as usize;
        let addr = regs[dst].wrapping_add(i64::from(insn.off).cast_unsigned());

        if insn.class() == opcode::ST {
            // ST_IMM: *(size*)(dst + off) = imm
            match insn.op & 0x18 {
                opcode::W => {
                    let ptr = addr as *mut u32;
                    if !ptr.is_null() {
                        // SAFETY: 验证器保证 addr 指向有效可写内存 (MapValue/Stack)
                        unsafe { core::ptr::write_unaligned(ptr, insn.imm.cast_unsigned()) };
                    }
                }
                opcode::H => {
                    let ptr = addr as *mut u16;
                    if !ptr.is_null() {
                        // SAFETY: 同上
                        unsafe {
                            core::ptr::write_unaligned(
                                ptr,
                                crate::privileged::glue::u16_from_i32(insn.imm),
                            );
                        };
                    }
                }
                opcode::B => {
                    let ptr = addr as *mut u8;
                    if !ptr.is_null() {
                        // SAFETY: 同上
                        unsafe {
                            core::ptr::write_unaligned(
                                ptr,
                                crate::privileged::glue::u8_from_i32(insn.imm),
                            );
                        };
                    }
                }
                opcode::DW => {
                    let ptr = addr as *mut u64;
                    if !ptr.is_null() {
                        // SAFETY: 同上
                        unsafe {
                            core::ptr::write_unaligned(
                                ptr,
                                crate::privileged::glue::u64_from_i32(insn.imm),
                            );
                        };
                    }
                }
                _ => {}
            }
        } else {
            // STX: *(size*)(dst + off) = src
            let src = insn.src() as usize;
            match insn.op & 0x18 {
                opcode::W => {
                    let ptr = addr as *mut u32;
                    if !ptr.is_null() {
                        // SAFETY: 验证器保证 addr 指向有效可写内存
                        unsafe {
                            core::ptr::write_unaligned(
                                ptr,
                                crate::privileged::glue::low_u32_from_u64(regs[src]),
                            );
                        };
                    }
                }
                opcode::H => {
                    let ptr = addr as *mut u16;
                    if !ptr.is_null() {
                        // SAFETY: 同上
                        unsafe {
                            core::ptr::write_unaligned(
                                ptr,
                                crate::privileged::glue::low_u16_from_u64(regs[src]),
                            );
                        };
                    }
                }
                opcode::B => {
                    let ptr = addr as *mut u8;
                    if !ptr.is_null() {
                        // SAFETY: 同上
                        unsafe {
                            core::ptr::write_unaligned(
                                ptr,
                                crate::privileged::glue::low_u8_from_u64(regs[src]),
                            );
                        };
                    }
                }
                opcode::DW => {
                    let ptr = addr as *mut u64;
                    if !ptr.is_null() {
                        // SAFETY: 同上
                        unsafe { core::ptr::write_unaligned(ptr, regs[src]) };
                    }
                }
                _ => {}
            }
        }
    }

    fn exec_jmp(
        insn: BpfInsn,
        regs: &mut [u64; BPF_REG_NUM],
        pc: usize,
        max_pc: usize,
        maps: &BTreeMap<u32, Arc<BpfMap>>,
        ctx_data: &[u8],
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
                let stack_base = regs[reg::R10]
                    .saturating_sub(u64::try_from(BPF_STACK_SIZE).unwrap_or(u64::MAX));
                regs[reg::R0] = BpfHelper::execute(&BpfHelperArgs {
                    id: helper_id,
                    r1: regs[reg::R1],
                    r2: regs[reg::R2],
                    r3: regs[reg::R3],
                    maps,
                    stack_base,
                    stack_top: regs[reg::R10],
                    ctx_data,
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
        let prog = BpfProg::new_with_meta(prog_type, insns, license, name);

        // T4-3: 验证通过动态分派到注册的 verifier
        // 安全默认: 未注册时拒绝所有程序
        let verifier_slot = self.verifier.lock();
        let Some(verifier) = *verifier_slot else {
            drop(verifier_slot);
            crate::klog_ffi!(
                klog_ffi_warn,
                "[BPF] no verifier registered, rejecting all programs"
            );
            return Err(-(1i64)); // EPERM
        };
        let result = verifier.verify(&prog);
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
                Err(-(22i64)) // EINVAL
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

    fn lookup_with_key_ptr(key_ptr: u64, stack_base: u64) -> u64 {
        let map = BpfMap::create(BpfMapType::Hash, 8, 8, 8).expect("map create");
        assert!(map.update(&[0u8; 8], &[1u8; 8]).is_ok());
        let mut maps = BTreeMap::new();
        maps.insert(0u32, Arc::new(map));
        BpfHelper::execute(&BpfHelperArgs {
            id: helper_id::MAP_LOOKUP_ELEM,
            r1: 0,
            r2: key_ptr,
            r3: 0,
            maps: &maps,
            stack_base,
            stack_top: stack_base + u64::try_from(BPF_STACK_SIZE).unwrap_or(u64::MAX),
            ctx_data: &[],
        })
    }

    #[test]
    fn helper_map_lookup_accepts_stack_key_pointer() {
        let mut stack = [0u8; BPF_STACK_SIZE];
        let base = stack.as_mut_ptr() as u64;
        // 8 字节 key 恰好落在栈内最后 8 字节.
        assert_eq!(lookup_with_key_ptr(base + 504, base), 1);
    }

    #[test]
    fn helper_map_lookup_rejects_out_of_bounds_key_pointer() {
        let mut stack = [0u8; BPF_STACK_SIZE];
        let base = stack.as_mut_ptr() as u64;
        // 起始在栈内但 key 8 字节越过栈顶 → 必须返回 -1, 不得解引用.
        assert_eq!(lookup_with_key_ptr(base + 505, base), u64::MAX);
        // 完全在栈外的伪造指针同样拒绝.
        assert_eq!(lookup_with_key_ptr(0xdead_beef, base), u64::MAX);
    }

    #[test]
    fn interpreter_runs_and_enforces_instruction_budget() {
        let maps = BTreeMap::new();
        let ctx = BpfCtx {
            data: &[],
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
        let ctx = BpfCtx { data, maps: &maps };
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
        fn make_args<'a>(
            maps: &'a BTreeMap<u32, Arc<BpfMap>>,
            ctx_data: &'a [u8],
            id: u32,
            r1: u64,
            r2: u64,
            r3: u64,
        ) -> BpfHelperArgs<'a> {
            BpfHelperArgs {
                id,
                r1,
                r2,
                r3,
                maps,
                stack_base: 0,
                stack_top: 0,
                ctx_data,
            }
        }

        let before = crate::privileged::timer::get_uptime_ns();
        let now = BpfHelper::execute(&make_args(&maps, &[], helper_id::KTIME_GET_NS, 0, 0, 0));
        let after = crate::privileged::timer::get_uptime_ns();
        assert!(now >= before && now <= after);

        let fmt = b"%d";
        let fmt_ptr = fmt.as_ptr() as u64;
        assert_eq!(
            BpfHelper::execute(&make_args(
                &maps,
                fmt,
                helper_id::TRACE_PRINTK,
                fmt_ptr,
                2,
                9
            )),
            0,
            "trace_printk 作为 ftrace marker 成功返回 0, 不返回伪字节数"
        );
        assert_eq!(
            BpfHelper::execute(&make_args(
                &maps,
                fmt,
                helper_id::TRACE_PRINTK,
                0xdead_beef,
                2,
                9
            )),
            (-(22i64)).cast_unsigned(),
            "越界格式串指针必须 EINVAL"
        );
        assert_eq!(
            BpfHelper::execute(&make_args(
                &maps,
                fmt,
                helper_id::TRACE_PRINTK,
                fmt_ptr,
                BPF_TRACE_PRINTK_MAX_FMT_SIZE as u64 + 1,
                9
            )),
            (-(22i64)).cast_unsigned(),
            "超长格式串必须 EINVAL"
        );
        assert_eq!(
            BpfHelper::execute(&make_args(&maps, &[], 999, 0, 0, 0)),
            (-(22i64)).cast_unsigned(),
            "未知 helper fail-closed"
        );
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
        for ty in [
            BpfMapType::ProgArray,
            BpfMapType::PerfEventArray,
            BpfMapType::PerCpuHash,
            BpfMapType::PerCpuArray,
        ] {
            assert!(!ty.is_supported());
            assert_eq!(BpfMap::create(ty, 4, 8, 4).err(), Some(-95));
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
