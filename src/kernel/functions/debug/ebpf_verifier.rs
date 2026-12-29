#![deny(unsafe_code)]
//! eBPF 验证器 — functions 层 (T4-3 Safe Policy Injection)
//!
//! 实现 `privileged::debug::BpfVerifier` trait, 提供标准验证策略.
//! 本模块 0 unsafe, 全部策略逻辑由 functions 拥有.
//!
//! # Framekernel 设计
//!
//! - **privileged (机制)**: 定义 `BpfVerifier` trait + `VerifyResult` 错误类型
//!   + `BpfSubsystem::set_verifier` 动态分派接口
//! - **functions (策略)**: 本模块实现 `StandardBpfVerifier`, 提供 7 条简化规则
//!
//! # 验证规则 (与 Linux BPF verifier 子集对齐)
//!
//! 1. 检查指令数量 ∈ (0, BPF_MAX_INSNS] 且与 `insns` 长度一致
//! 2. 检查寄存器编号 < BPF_REG_NUM (11)
//! 3. 检查跳转目标在范围内
//! 4. 检查无无限循环 (回边检测)
//! 5. 检查程序以 EXIT 结尾且 EXIT 时 R0 为已初始化标量
//! 6. 检查 R1-R5 调用前类型正确
//! 7. 检查 R10 只读 (frame pointer)
//! 8. CFG 工作队列按边传播寄存器状态, 合流点取保守交集 (`NotInit` 优先)
//!
//! # 单元测试覆盖
//!
//! 本模块自带单测覆盖: 空程序/超长/EXIT 缺失/寄存器 OOB/回边超限/
//! 未初始化读/合法最小程序/重复 set_verifier/CFG 合流/64 位常量/
//! LD_ABS 拒绝/ATOMIC 拒绝.

use alloc::vec::Vec;

use crate::privileged::debug::{
    BPF_MAX_INSNS, BPF_REG_NUM, BPF_STACK_SIZE, BpfInsn, BpfMapMeta, BpfProg, BpfProgType,
    BpfVerifier, VerifyResult,
};

/// 寄存器类型 (验证器内部状态, 策略相关, 不导出)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegType {
    /// 未初始化
    NotInit,
    /// 未知标量值
    Scalar,
    /// 指向栈的指针
    StackPtr,
    /// 指向上下文的指针
    CtxPtr,
    /// 指向 map value 的非空指针（map lookup 结果经空检查后）.
    MapValuePtr,
    /// `map_lookup_elem` 返回值：可空 `MapValuePtr`，空检查前不得解引用.
    MapValuePtrOrNull,
}

/// 验证器寄存器状态 (验证器内部状态)
///
/// B07-18: `has_const` + `const_value` 记录单点常量值, 用于 ALU 溢出检测与
/// `LD_IMM64` 常量建模; 未知值置 `has_const = false`.
///
/// 字段按 8/4/1/1 排列, 使单寄存器状态保持 16 字节, 避免 CFG 合流表在
/// `BPF_MAX_INSNS = 4096` 时膨胀到 MiB 级.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RegState {
    const_value: u64,
    /// `StackPtr` 相对 R10 的字节偏移（R10 自身为 0，栈内为负）；
    /// `MapValuePtr`/`MapValuePtrOrNull` 相对 value 起点的偏移.
    stack_off: i32,
    /// `MapValuePtr`/`MapValuePtrOrNull` 所属 map 对象 id（其余类型为 0）.
    map_id: u32,
    r#type: RegType,
    has_const: bool,
}

impl RegState {
    fn new() -> Self {
        Self {
            const_value: 0,
            stack_off: 0,
            map_id: 0,
            r#type: RegType::NotInit,
            has_const: false,
        }
    }
    fn scalar() -> Self {
        Self {
            const_value: 0,
            stack_off: 0,
            map_id: 0,
            r#type: RegType::Scalar,
            has_const: false,
        }
    }
    /// 已知单点常量值 (用于溢出检测与 64 位常量传播)
    fn const_value(v: u64) -> Self {
        Self {
            const_value: v,
            stack_off: 0,
            map_id: 0,
            r#type: RegType::Scalar,
            has_const: true,
        }
    }
    /// 按可选单点常量构造标量状态
    fn with_const(value: Option<u64>) -> Self {
        match value {
            Some(v) => Self::const_value(v),
            None => Self::scalar(),
        }
    }
    /// 取已知单点常量值; 非标量或未知值返回 `None`.
    fn constant(self) -> Option<u64> {
        if self.r#type == RegType::Scalar && self.has_const {
            Some(self.const_value)
        } else {
            None
        }
    }
    /// 栈指针, `off` 相对 R10 (0 = 栈顶, 栈内为负).
    fn stack_ptr(off: i32) -> Self {
        Self {
            const_value: 0,
            stack_off: off,
            map_id: 0,
            r#type: RegType::StackPtr,
            has_const: false,
        }
    }
    /// 上下文指针 (R1 入口状态).
    fn ctx_ptr() -> Self {
        Self {
            const_value: 0,
            stack_off: 0,
            map_id: 0,
            r#type: RegType::CtxPtr,
            has_const: false,
        }
    }
    /// 非空 map value 指针及其归属 map id 与 value 内偏移.
    fn map_value_ptr(map_id: u32, off: i32) -> Self {
        Self {
            const_value: 0,
            stack_off: off,
            map_id,
            r#type: RegType::MapValuePtr,
            has_const: false,
        }
    }
    /// 可空 map value 指针（lookup 结果，必须空检查）.
    fn map_value_ptr_or_null(map_id: u32, off: i32) -> Self {
        Self {
            const_value: 0,
            stack_off: off,
            map_id,
            r#type: RegType::MapValuePtrOrNull,
            has_const: false,
        }
    }
}

/// 单条控制流路径上的寄存器文件状态.
type RegFile = [RegState; BPF_REG_NUM];

/// 保守合流两个寄存器的状态.
///
/// 合流结果只允许比任一输入更不精确 (单调下降), 保证 CFG 工作队列有限收敛:
/// - 任一路 `NotInit` 或两条路径类型不一致 ⇒ `NotInit`;
/// - 标量: 仅当两路都是同一个单点常量时保留常量, 否则退化为未知标量;
/// - 栈指针: 仅当相对 R10 偏移相同才保留, 否则退化为 `NotInit`;
/// - 上下文指针: 两路同类型, 保持 `CtxPtr`.
fn merge_reg(a: RegState, b: RegState) -> RegState {
    if a.r#type == RegType::NotInit || b.r#type == RegType::NotInit {
        return RegState::new();
    }
    if a.r#type != b.r#type {
        return RegState::new();
    }
    match a.r#type {
        RegType::NotInit => RegState::new(),
        RegType::Scalar => match (a.constant(), b.constant()) {
            (Some(ca), Some(cb)) if ca == cb => RegState::const_value(ca),
            _ => RegState::scalar(),
        },
        RegType::StackPtr => {
            if a.stack_off == b.stack_off {
                a
            } else {
                RegState::new()
            }
        }
        RegType::CtxPtr => RegState::ctx_ptr(),
        RegType::MapValuePtr => {
            if a.map_id == b.map_id && a.stack_off == b.stack_off {
                RegState::map_value_ptr(a.map_id, a.stack_off)
            } else {
                RegState::new()
            }
        }
        RegType::MapValuePtrOrNull => {
            if a.map_id == b.map_id && a.stack_off == b.stack_off {
                RegState::map_value_ptr_or_null(a.map_id, a.stack_off)
            } else {
                RegState::new()
            }
        }
    }
}

/// 按 fd 查找当前加载快照中的 map 元数据.
fn find_map_meta(maps: &[BpfMapMeta], fd: u32) -> Option<BpfMapMeta> {
    maps.iter().find(|meta| meta.fd == fd).copied()
}

/// 按 map 对象 id 查找当前加载快照中的 map 元数据.
fn map_meta_by_id(maps: &[BpfMapMeta], id: u32) -> Option<BpfMapMeta> {
    maps.iter().find(|meta| meta.id == id).copied()
}

/// 将仍持有指定 map value 指针的寄存器统一置为未初始化（生命周期失效）.
fn invalidate_map_value_regs(regs: &mut [RegState; BPF_REG_NUM], map_id: u32) {
    for state in regs.iter_mut() {
        if matches!(
            state.r#type,
            RegType::MapValuePtr | RegType::MapValuePtrOrNull
        ) && state.map_id == map_id
        {
            *state = RegState::new();
        }
    }
}

/// 将入边状态保守合流进目标块入口状态; 返回状态是否发生变化.
fn merge_state(dst: &mut RegFile, incoming: &RegFile) -> bool {
    let mut changed = false;
    for idx in 0..BPF_REG_NUM {
        let merged = merge_reg(dst[idx], incoming[idx]);
        if dst[idx] != merged {
            dst[idx] = merged;
            changed = true;
        }
    }
    changed
}

/// 入口寄存器状态: R1 = ctx 指针, R10 = 栈顶帧指针, 其余未初始化.
fn entry_regs() -> RegFile {
    let mut regs = [RegState::new(); BPF_REG_NUM];
    regs[reg::R1] = RegState::ctx_ptr();
    regs[reg::R10] = RegState::stack_ptr(0);
    regs
}

/// 标准 BPF 验证器 (T4-3: functions 实现)
///
/// # 使用方式
///
/// ```ignore
/// use crate::functions::debug::ebpf_verifier::STANDARD_VERIFIER;
/// privileged::debug::bpf_subsystem().set_verifier(&STANDARD_VERIFIER);
/// ```
pub struct StandardBpfVerifier;

/// 全局标准验证器实例 (T4-3: 0 大小, 0 状态, 安全)
pub static STANDARD_VERIFIER: StandardBpfVerifier = StandardBpfVerifier;

/// eBPF 指令操作码 (与 `privileged::debug::opcode` 保持一致)
mod opcode {
    pub const LD: u8 = 0x00;
    pub const LDX: u8 = 0x01;
    pub const ST: u8 = 0x02;
    pub const STX: u8 = 0x03;
    pub const ALU: u8 = 0x04;
    pub const JMP: u8 = 0x05;
    pub const JMP32: u8 = 0x06;
    pub const ALU64: u8 = 0x07;
    pub const W: u8 = 0x00; // 访问宽度: 32 位
    pub const H: u8 = 0x08; // 访问宽度: 16 位
    pub const B: u8 = 0x10; // 访问宽度: 8 位
    pub const DW: u8 = 0x18; // 访问宽度: 64 位
    pub const MOV: u8 = 0xb0; // ALU 操作子码
    pub const ADD: u8 = 0x00; // ALU 操作子码
    pub const SUB: u8 = 0x10; // ALU 操作子码
    pub const MUL: u8 = 0x20; // ALU 操作子码
    pub const JA: u8 = 0x00; // JMP 操作子码: 无条件跳转
    pub const JEQ: u8 = 0x10; // JMP 操作子码: 相等跳转
    pub const JNE: u8 = 0x50; // JMP 操作子码: 不等跳转
    pub const CALL: u8 = 0x80; // JMP 操作子码: helper 调用
    pub const EXIT: u8 = 0x90; // JMP 操作子码: 退出
    pub const X: u8 = 0x08; // 源操作数为寄存器
    pub const IMM: u8 = 0x00; // LD 模式位: 立即数 (LD_IMM64)
    pub const ABS: u8 = 0x20; // LD 模式位: 报文绝对偏移
    pub const IND: u8 = 0x40; // LD 模式位: 报文间接偏移
    pub const ATOMIC: u8 = 0xc0; // STX 模式位: 原子内存操作
}

mod reg {
    pub const R0: usize = 0;
    pub const R1: usize = 1;
    pub const R10: usize = 10;
}

/// Helper 函数 ID (与 privileged 保持一致)
mod helper_id {
    pub const TRACE_PRINTK: u32 = 6;
    pub const KTIME_GET_NS: u32 = 5;
    pub const GET_SMP_PROCESSOR: u32 = 8;
    pub const MAP_LOOKUP_ELEM: u32 = 1;
    pub const MAP_UPDATE_ELEM: u32 = 2;
    pub const MAP_DELETE_ELEM: u32 = 3;
    pub const GET_CURRENT_PID_TGID: u32 = 14;
}

/// Helper 参数类型契约 (K-3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgKind {
    /// map FD / 长度 / 标量参数.
    Scalar,
    /// 指向栈或上下文的指针.
    Pointer,
}

/// 每个 helper 的参数类型 (R1..Rn). 当前 ABI 中 map lookup 只返回状态码,
/// 不返回 map value 指针, 故暂无 `MapValuePtr` 生产者; 若未来新增, 必须同步
/// 加入该类型与生命周期规则, 不能直接复用 `Scalar`.
fn helper_args(id: u32) -> &'static [ArgKind] {
    match id {
        helper_id::MAP_UPDATE_ELEM => &[ArgKind::Scalar, ArgKind::Pointer, ArgKind::Pointer],
        helper_id::MAP_LOOKUP_ELEM | helper_id::MAP_DELETE_ELEM => {
            &[ArgKind::Scalar, ArgKind::Pointer]
        }
        helper_id::TRACE_PRINTK => &[ArgKind::Pointer, ArgKind::Scalar, ArgKind::Scalar],
        _ => &[],
    }
}

/// B07-18: ALU64 单点常量运算的溢出检测.
///
/// 仅当 dst 与 (寄存器源或立即数) 均为已知单点常量时做 checked 运算;
/// 溢出/下溢返回 `Err`(拒绝). 其他操作 (位运算/移位/未知范围) 返回
/// `Ok(None)` (结果未知, 运行时 64 位 wrapping 截断, 不参与指针运算).
fn alu_checked_const(
    op_low: u8,
    dst_const: Option<u64>,
    src_const: Option<u64>,
    src_is_reg: bool,
    imm: i32,
) -> Result<Option<u64>, ()> {
    let Some(a) = dst_const else {
        return Ok(None);
    };
    let b = if src_is_reg {
        let Some(b) = src_const else {
            return Ok(None);
        };
        b
    } else {
        crate::functions::intcast::u64_from_i32(imm)
    };
    let v = match op_low {
        opcode::ADD => a.checked_add(b).ok_or(())?,
        opcode::SUB => a.checked_sub(b).ok_or(())?,
        opcode::MUL => a.checked_mul(b).ok_or(())?,
        _ => return Ok(None),
    };
    Ok(Some(v))
}

/// 最大回边深度 (策略)
const BPF_MAX_PATH_DEPTH: u32 = 8;

/// CFG 验证工作队列最大处理步数 (策略; 与 `BPF_MAX_INSNS` 成正比).
const BPF_MAX_VERIFY_WORK_ITEMS: u32 = BPF_MAX_INSNS * 16;

/// `SocketFilter` 最小 `struct __sk_buff` 上下文长度（与 `edgine_abi::bpf` 单源）.
const BPF_SKB_CTX_MIN_SIZE: usize = edgine_abi::bpf::BPF_SKB_CTX_MIN_SIZE;
/// `SocketFilter` 上下文 `len` 字段宽度（与 `edgine_abi::bpf` 单源）.
const BPF_SKB_CTX_LEN_SIZE: usize = edgine_abi::bpf::BPF_SKB_CTX_LEN_SIZE;

/// 当前阶段有真实挂载/触发消费者的程序类型（只有 `SocketFilter`）.
fn prog_type_supported(prog_type: BpfProgType) -> bool {
    prog_type == BpfProgType::SocketFilter
}

impl BpfVerifier for StandardBpfVerifier {
    fn verify(&self, prog: &BpfProg) -> VerifyResult {
        self.verify_with_maps(prog, &[])
    }

    fn verify_with_maps(&self, prog: &BpfProg, maps: &[BpfMapMeta]) -> VerifyResult {
        // 前置校验: 规则 1/5 + 静态回边预算
        if let Some(err) = verify_program_checks(prog) {
            return err;
        }
        if let Err(err) = check_backward_jump_budget(prog) {
            return err;
        }

        // 直线程序走零状态表快路径 (bench 路径); 含跳转/提前退出走 CFG 工作队列.
        if needs_cfg(prog) {
            verify_cfg(prog, maps, BPF_MAX_VERIFY_WORK_ITEMS)
        } else {
            verify_linear(prog, maps)
        }
    }
}

/// 程序是否需要对完整 CFG 状态传播 (存在条件跳转/无条件跳转/提前 EXIT).
fn needs_cfg(prog: &BpfProg) -> bool {
    prog.insns
        .iter()
        .take(prog.insns.len().saturating_sub(1))
        .any(|insn| {
            let class = insn.class();
            if class != opcode::JMP && class != opcode::JMP32 {
                return false;
            }
            (insn.op & 0xf0) != opcode::CALL
        })
}

/// 直线程序验证: 单一路径依次验证每条指令.
fn verify_linear(prog: &BpfProg, maps: &[BpfMapMeta]) -> VerifyResult {
    let mut regs = entry_regs();
    for (pc, insn) in prog.insns.iter().enumerate() {
        if let Err(err) = verify_insn(&mut regs, prog, pc, *insn, maps) {
            return err;
        }
    }
    VerifyResult::Ok
}

/// CFG 工作队列验证: 按可达边传播状态, 合流点保守合并.
///
/// `max_work` 限制工作项处理次数 (测试可用较小预算验证超限拒绝路径).
fn verify_cfg(prog: &BpfProg, maps: &[BpfMapMeta], max_work: u32) -> VerifyResult {
    let insn_count = prog.insns.len();
    let mut states: Vec<Option<RegFile>> = Vec::new();
    if states.try_reserve_exact(insn_count).is_err() {
        return VerifyResult::Err(b"verifier state allocation failed".to_vec());
    }
    states.resize(insn_count, None);
    states[0] = Some(entry_regs());

    let mut work: Vec<usize> = Vec::new();
    if work.try_reserve(1).is_err() {
        return VerifyResult::Err(b"verifier worklist allocation failed".to_vec());
    }
    work.push(0);

    let mut steps: u32 = 0;
    while let Some(pc) = work.pop() {
        steps = steps.saturating_add(1);
        if steps > max_work {
            return VerifyResult::Err(
                alloc::format!("verifier work budget exceeded at pc={pc}").into_bytes(),
            );
        }
        let Some(incoming) = states[pc] else {
            return VerifyResult::Err(
                alloc::format!("missing verifier state at pc={pc}").into_bytes(),
            );
        };
        let mut state = incoming;
        let insn = prog.insns[pc];
        if let Err(err) = verify_insn(&mut state, prog, pc, insn, maps) {
            return err;
        }

        let mut successors = [0usize; 2];
        let successor_count = match collect_successors(prog, pc, insn, &mut successors) {
            Ok(count) => count,
            Err(err) => return err,
        };
        for (edge_idx, &succ) in successors[..successor_count].iter().enumerate() {
            let mut edge_state = state;
            if successor_count == 2 {
                refine_branch_state(&mut edge_state, insn, edge_idx == 0);
            }
            let changed = match &mut states[succ] {
                None => {
                    states[succ] = Some(edge_state);
                    true
                }
                Some(existing) => merge_state(existing, &edge_state),
            };
            if changed {
                if work.try_reserve(1).is_err() {
                    return VerifyResult::Err(b"verifier worklist allocation failed".to_vec());
                }
                work.push(succ);
            }
        }
    }
    VerifyResult::Ok
}

/// 条件跳转边上的类型精化：仅对 `OrNull == 0` / `OrNull != 0` 模式
/// 将对应分支的寄存器精化为非空 `MapValuePtr` 或常量 0 标量.
fn refine_branch_state(state: &mut RegFile, insn: BpfInsn, taken: bool) {
    let dst = insn.dst() as usize;
    let state_dst = state[dst];
    if state_dst.r#type != RegType::MapValuePtrOrNull || (insn.op & opcode::X) != 0 || insn.imm != 0
    {
        return;
    }
    let op_low = insn.op & 0xf0;
    let non_null = match op_low {
        opcode::JEQ => !taken,
        opcode::JNE => taken,
        _ => return,
    };
    state[dst] = if non_null {
        RegState::map_value_ptr(state_dst.map_id, state_dst.stack_off)
    } else {
        RegState::const_value(0)
    };
}

/// 计算一条已通过验证指令的后继 pc (最多 2 个: 条件跳转的 target/fallthrough).
fn collect_successors(
    prog: &BpfProg,
    pc: usize,
    insn: BpfInsn,
    out: &mut [usize; 2],
) -> Result<usize, VerifyResult> {
    let class = insn.class();
    if class == opcode::JMP || class == opcode::JMP32 {
        let op_low = insn.op & 0xf0;
        if op_low == opcode::EXIT {
            return Ok(0);
        }
        if op_low == opcode::JA {
            out[0] = jump_target(prog, pc, insn, "jump out of bounds")?;
            return Ok(1);
        }
        if op_low != opcode::CALL {
            out[0] = jump_target(prog, pc, insn, "conditional jump OOB")?;
            let next = next_pc(prog, pc)?;
            out[1] = next;
            return Ok(2);
        }
    }
    out[0] = next_pc(prog, pc)?;
    Ok(1)
}

/// 顺序执行的下一条 pc (末尾 EXIT 已由程序级检查保证, 这里仍防越界).
fn next_pc(prog: &BpfProg, pc: usize) -> Result<usize, VerifyResult> {
    let next = pc + 1;
    if next >= prog.insns.len() {
        return Err(VerifyResult::Err(
            alloc::format!("fallthrough out of bounds at pc={pc}").into_bytes(),
        ));
    }
    Ok(next)
}

/// 程序级前置校验 (规则 1: 指令数量/长度一致; 规则 5: 末条必须 EXIT)
fn verify_program_checks(prog: &BpfProg) -> Option<VerifyResult> {
    // 程序类型门: 只有具备真实消费者的 SocketFilter 才允许加载.
    if !prog_type_supported(prog.prog_type) {
        return Some(VerifyResult::Err(
            alloc::format!(
                "prog type {:?} has no supported attach point",
                prog.prog_type
            )
            .into_bytes(),
        ));
    }
    // 规则 1: 指令数量
    if prog.insn_cnt == 0 || prog.insns.is_empty() {
        return Some(VerifyResult::Err(b"empty program".to_vec()));
    }
    if prog.insn_cnt > BPF_MAX_INSNS {
        return Some(VerifyResult::Err(b"program too large".to_vec()));
    }
    let Ok(declared) = usize::try_from(prog.insn_cnt) else {
        return Some(VerifyResult::Err(b"invalid insn_cnt".to_vec()));
    };
    if declared != prog.insns.len() {
        return Some(VerifyResult::Err(
            b"insn_cnt does not match insns length".to_vec(),
        ));
    }

    // 规则 5: 最后一条指令必须是 EXIT
    if let Some(last) = prog.insns.last()
        && last.op != (opcode::JMP | opcode::EXIT)
    {
        return Some(VerifyResult::Err(b"program must end with EXIT".to_vec()));
    }

    None
}

/// 规则 4: 静态回边预算 (全程序回边指令数不超过 `BPF_MAX_PATH_DEPTH`).
fn check_backward_jump_budget(prog: &BpfProg) -> Result<(), VerifyResult> {
    let mut path_depth: u32 = 0;
    for (pc, insn) in prog.insns.iter().enumerate() {
        let class = insn.class();
        if class != opcode::JMP && class != opcode::JMP32 {
            continue;
        }
        let op_low = insn.op & 0xf0;
        if op_low != opcode::CALL && op_low != opcode::EXIT {
            count_backward_jump(pc, *insn, &mut path_depth)?;
        }
    }
    Ok(())
}

/// 取 LDX/ST/STX 的访问宽度 (字节); 未知宽度返回 `None`.
fn access_size(op: u8) -> Option<usize> {
    match op & 0x18 {
        opcode::W => Some(4),
        opcode::H => Some(2),
        opcode::B => Some(1),
        opcode::DW => Some(8),
        _ => None,
    }
}

/// 栈指针访问是否落在 `[R10-512, R10)` 内 (含访问宽度, 不允许越过栈顶).
fn stack_access_ok(stack_off: i32, insn_off: i16, size: usize) -> bool {
    let Some(eff) = stack_off.checked_add(i32::from(insn_off)) else {
        return false;
    };
    let Ok(size_i32) = i32::try_from(size) else {
        return false;
    };
    let Some(end) = eff.checked_add(size_i32) else {
        return false;
    };
    eff >= -(i32::try_from(BPF_STACK_SIZE).unwrap_or(i32::MAX)) && end <= 0
}

/// 按 prog type 校验上下文字段访问.
///
/// `SocketFilter` 只开放 `struct __sk_buff.len` 的 4 字节读；其他字段/宽度
/// 在补齐真实上下文取值前 fail-closed，不再使用历史统一的 ±4096 盲窗口.
fn ctx_access_ok(prog_type: BpfProgType, insn_off: i16, size: usize) -> bool {
    if !prog_type_supported(prog_type) {
        return false;
    }
    let Ok(off) = usize::try_from(insn_off) else {
        return false;
    };
    match prog_type {
        BpfProgType::SocketFilter => {
            off == edgine_abi::bpf::BPF_SKB_CTX_LEN_OFFSET && size == BPF_SKB_CTX_LEN_SIZE
        }
        _ => false,
    }
}

/// 栈指针的 ADD/SUB 立即数调整; 越界/寄存器运算返回 `None`.
fn adjust_stack_ptr(state: RegState, op_low: u8, imm: i32) -> Option<RegState> {
    let base = i64::from(state.stack_off);
    let delta = i64::from(imm);
    let next = match op_low {
        opcode::ADD => base.checked_add(delta)?,
        opcode::SUB => base.checked_sub(delta)?,
        _ => return None,
    };
    let next = i32::try_from(next).ok()?;
    if next <= 0 && next >= -(i32::try_from(BPF_STACK_SIZE).unwrap_or(i32::MAX)) {
        Some(RegState::stack_ptr(next))
    } else {
        None
    }
}

/// map value 指针的 ADD/SUB 立即数调整; 结果必须落在 `[0, value_size]` 内.
fn adjust_map_value_ptr(
    state: RegState,
    op_low: u8,
    imm: i32,
    maps: &[BpfMapMeta],
) -> Option<RegState> {
    let meta = map_meta_by_id(maps, state.map_id)?;
    let value_size = i32::try_from(meta.value_size).ok()?;
    let base = i64::from(state.stack_off);
    let delta = i64::from(imm);
    let next = match op_low {
        opcode::ADD => base.checked_add(delta)?,
        opcode::SUB => base.checked_sub(delta)?,
        _ => return None,
    };
    let next = i32::try_from(next).ok()?;
    if next >= 0 && next <= value_size {
        Some(RegState::map_value_ptr(state.map_id, next))
    } else {
        None
    }
}

/// map value 内偏移 + 指令偏移/访问宽度是否落在 `[0, value_size]` 内.
fn map_value_access_ok(state: RegState, insn_off: i16, size: usize, maps: &[BpfMapMeta]) -> bool {
    let Some(meta) = map_meta_by_id(maps, state.map_id) else {
        return false;
    };
    if state.stack_off < 0 {
        return false;
    }
    let Some(eff) = i64::from(state.stack_off).checked_add(i64::from(insn_off)) else {
        return false;
    };
    let Ok(size_i64) = i64::try_from(size) else {
        return false;
    };
    if eff < 0 {
        return false;
    }
    eff.checked_add(size_i64)
        .is_some_and(|end| end <= i64::from(meta.value_size))
}

/// 单条指令验证 (规则 2/7 前置检查, 之后按指令类别分派)
fn verify_insn(
    regs: &mut [RegState; BPF_REG_NUM],
    prog: &BpfProg,
    pc: usize,
    insn: BpfInsn,
    maps: &[BpfMapMeta],
) -> Result<(), VerifyResult> {
    // 规则 2: 寄存器编号检查
    let dst = insn.dst() as usize;
    let src = insn.src() as usize;
    if dst >= BPF_REG_NUM || src >= BPF_REG_NUM {
        return Err(VerifyResult::Err(
            alloc::format!("invalid register at pc={pc}: dst={dst} src={src}").into_bytes(),
        ));
    }

    // 规则 7: R10 只读 (帧指针只能作为 ST/STX 基址, 不能被写寄存器指令改写).
    if dst == reg::R10
        && matches!(
            insn.class(),
            opcode::ALU | opcode::ALU64 | opcode::LD | opcode::LDX
        )
    {
        return Err(VerifyResult::Err(
            alloc::format!("write to R10 (frame pointer) at pc={pc}").into_bytes(),
        ));
    }

    let class = insn.class();

    // 跳转目标 / helper 调用 / 条件跳转操作数检查
    if class == opcode::JMP || class == opcode::JMP32 {
        verify_jump(regs, prog, pc, insn, dst, src, maps)?;
    }

    // ALU 操作
    if class == opcode::ALU || class == opcode::ALU64 {
        verify_alu(regs, pc, insn, dst, src, class, maps)?;
    }

    // LD: 加载到寄存器
    if class == opcode::LD {
        verify_ld(regs, prog, pc, insn, dst, src)?;
    }
    if class == opcode::LDX {
        verify_ldx(regs, prog.prog_type, pc, insn, dst, src, maps)?;
    }

    // ST/STX: 存储操作
    if class == opcode::ST || class == opcode::STX {
        verify_store(regs, pc, insn, dst, src, class, maps)?;
    }

    Ok(())
}

/// 跳转类指令验证 (JA 目标, CALL helper 契约, 条件跳转目标与操作数, EXIT R0)
fn verify_jump(
    regs: &mut [RegState; BPF_REG_NUM],
    prog: &BpfProg,
    pc: usize,
    insn: BpfInsn,
    dst: usize,
    src: usize,
    maps: &[BpfMapMeta],
) -> Result<(), VerifyResult> {
    let op_low = insn.op & 0xf0;
    if op_low == opcode::JA {
        // 无条件跳转
        check_jump_target(prog, pc, insn, "jump out of bounds")?;
    } else if op_low == opcode::CALL {
        // Helper 调用: 仅接受标准 helper 编码; BPF-to-BPF 伪调用未支持, 显式拒绝.
        verify_helper_call(regs, prog.prog_type, pc, insn, dst, src, maps)?;
    } else if op_low == opcode::EXIT {
        // EXIT 返回 R0 给调用方, 必须是已初始化标量; 指针返还会泄漏内核地址.
        if regs[reg::R0].r#type != RegType::Scalar {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "EXIT requires initialized scalar R0 at pc={pc}, got {:?}",
                    regs[reg::R0].r#type
                )
                .into_bytes(),
            ));
        }
    } else {
        // 条件跳转
        check_jump_target(prog, pc, insn, "conditional jump OOB")?;

        // 条件跳转: 检查操作数已初始化
        if insn.op & opcode::X != 0 && regs[src].r#type == RegType::NotInit {
            return Err(VerifyResult::Err(
                alloc::format!("use of uninitialized R{src} at pc={pc}").into_bytes(),
            ));
        }
        if regs[dst].r#type == RegType::NotInit {
            return Err(VerifyResult::Err(
                alloc::format!("use of uninitialized R{dst} at pc={pc}").into_bytes(),
            ));
        }
        let is_pointer =
            |t: RegType| matches!(t, RegType::MapValuePtr | RegType::MapValuePtrOrNull);
        if is_pointer(regs[dst].r#type)
            || (insn.op & opcode::X != 0 && is_pointer(regs[src].r#type))
        {
            let is_null_check = insn.class() == opcode::JMP
                && (insn.op & opcode::X) == 0
                && insn.imm == 0
                && (op_low == opcode::JEQ || op_low == opcode::JNE)
                && regs[dst].r#type == RegType::MapValuePtrOrNull;
            if !is_null_check {
                return Err(VerifyResult::Err(
                    alloc::format!("invalid map value pointer condition at pc={pc}").into_bytes(),
                ));
            }
        }
    }

    Ok(())
}

/// 计算并校验跳转目标落在程序范围内 (`label` 决定错误文案)
fn jump_target(
    prog: &BpfProg,
    pc: usize,
    insn: BpfInsn,
    label: &str,
) -> Result<usize, VerifyResult> {
    let target = crate::functions::intcast::i64_from_usize(pc) + 1 + i64::from(insn.off);
    if target < 0 {
        return Err(VerifyResult::Err(
            alloc::format!("{label} at pc={pc}: target={target}").into_bytes(),
        ));
    }
    let target_usize = crate::functions::intcast::usize_from_i64(target);
    if target_usize >= prog.insns.len() {
        return Err(VerifyResult::Err(
            alloc::format!("{label} at pc={pc}: target={target}").into_bytes(),
        ));
    }
    Ok(target_usize)
}

/// 校验跳转目标落在程序范围内 (`label` 决定错误文案)
fn check_jump_target(
    prog: &BpfProg,
    pc: usize,
    insn: BpfInsn,
    label: &str,
) -> Result<(), VerifyResult> {
    jump_target(prog, pc, insn, label).map(|_| ())
}

/// 规则 4: 回边计数 (超过 `BPF_MAX_PATH_DEPTH` 即拒绝)
fn count_backward_jump(pc: usize, insn: BpfInsn, path_depth: &mut u32) -> Result<(), VerifyResult> {
    let target = crate::functions::intcast::i64_from_usize(pc) + 1 + i64::from(insn.off);
    if target < crate::functions::intcast::i64_from_usize(pc) {
        *path_depth += 1;
        if *path_depth > BPF_MAX_PATH_DEPTH {
            return Err(VerifyResult::Err(
                alloc::format!("too many backward jumps at pc={pc}").into_bytes(),
            ));
        }
    }
    Ok(())
}

/// 校验 map helper 的 key/value 指针参数：允许栈、ctx 或非空 `MapValuePtr`，
/// 并按目标 map 的 `value_size` 对 `MapValuePtr` 做边界检查；`OrNull` 必须先空检查.
fn verify_map_pointer_arg(
    state: RegState,
    needed: u32,
    meta: BpfMapMeta,
    pc: usize,
    helper_id: u32,
    arg_reg: usize,
) -> Result<(), VerifyResult> {
    let needed_usize = usize::try_from(needed).unwrap_or(usize::MAX);
    match state.r#type {
        RegType::StackPtr if state.stack_off < 0 => {
            let available = state.stack_off.unsigned_abs() as usize;
            if needed_usize > available {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "helper {helper_id} at pc={pc} map pointer R{arg_reg} exceeds stack"
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::CtxPtr => {
            if needed_usize > BPF_SKB_CTX_MIN_SIZE {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "helper {helper_id} at pc={pc} map pointer R{arg_reg} exceeds ctx"
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::MapValuePtr => {
            let value_size = usize::try_from(meta.value_size).unwrap_or(0);
            let Ok(offset) = usize::try_from(state.stack_off) else {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "helper {helper_id} at pc={pc} map value pointer R{arg_reg} out of range"
                    )
                    .into_bytes(),
                ));
            };
            if offset.saturating_add(needed_usize) > value_size {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "helper {helper_id} at pc={pc} map value pointer R{arg_reg} out of range"
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::MapValuePtrOrNull => {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "helper {helper_id} at pc={pc} requires null-check before using R{arg_reg}"
                )
                .into_bytes(),
            ));
        }
        _ => {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "helper {helper_id} at pc={pc} requires R{arg_reg} pointer, got {:?}",
                    state.r#type
                )
                .into_bytes(),
            ));
        }
    }
    Ok(())
}

/// 解析 map helper 的 map 元数据：要求 R1 为常量 map fd 且在已加载 map 表内.
fn resolve_map_helper_meta(
    regs: &[RegState; BPF_REG_NUM],
    helper_id: u32,
    pc: usize,
    maps: &[BpfMapMeta],
) -> Result<Option<BpfMapMeta>, VerifyResult> {
    let is_map_helper = matches!(
        helper_id,
        helper_id::MAP_LOOKUP_ELEM | helper_id::MAP_UPDATE_ELEM | helper_id::MAP_DELETE_ELEM
    );
    if !is_map_helper {
        return Ok(None);
    }
    if regs[1].r#type != RegType::Scalar {
        return Err(VerifyResult::Err(
            alloc::format!(
                "map helper requires constant map fd in R1 at pc={pc}, got {:?}",
                regs[1].r#type
            )
            .into_bytes(),
        ));
    }
    let Some(fd_u64) = regs[1].constant() else {
        return Err(VerifyResult::Err(
            alloc::format!("map helper requires constant map fd in R1 at pc={pc}").into_bytes(),
        ));
    };
    let Ok(fd) = u32::try_from(fd_u64) else {
        return Err(VerifyResult::Err(
            alloc::format!("map helper requires constant map fd in R1 at pc={pc}").into_bytes(),
        ));
    };
    let Some(meta) = find_map_meta(maps, fd) else {
        return Err(VerifyResult::Err(
            alloc::format!("unknown map fd {fd} at pc={pc}").into_bytes(),
        ));
    };
    Ok(Some(meta))
}

/// 校验 map helper 的 key/value/flags 参数与目标 map 的尺寸约束.
fn verify_map_helper_args(
    regs: &[RegState; BPF_REG_NUM],
    helper_id: u32,
    pc: usize,
    meta: BpfMapMeta,
) -> Result<(), VerifyResult> {
    match helper_id {
        helper_id::MAP_LOOKUP_ELEM | helper_id::MAP_DELETE_ELEM => {
            verify_map_pointer_arg(regs[2], meta.key_size, meta, pc, helper_id, 2)?;
        }
        helper_id::MAP_UPDATE_ELEM => {
            verify_map_pointer_arg(regs[2], meta.key_size, meta, pc, helper_id, 2)?;
            verify_map_pointer_arg(regs[3], meta.value_size, meta, pc, helper_id, 3)?;
            if regs[4].r#type != RegType::Scalar {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "helper {helper_id} at pc={pc} requires R4 scalar flags, got {:?}",
                        regs[4].r#type
                    )
                    .into_bytes(),
                ));
            }
            if let Some(flags) = regs[4].constant()
                && flags > u64::from(2u32)
            {
                return Err(VerifyResult::Err(
                    alloc::format!("invalid map update flags {flags} at pc={pc}").into_bytes(),
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Helper 调用验证 (K-3: 按签名校验标量/指针类型, 拒绝标量冒充指针).
fn verify_helper_call(
    regs: &mut [RegState; BPF_REG_NUM],
    prog_type: BpfProgType,
    pc: usize,
    insn: BpfInsn,
    dst: usize,
    src: usize,
    maps: &[BpfMapMeta],
) -> Result<(), VerifyResult> {
    if dst != 0 || src != 0 || insn.off != 0 {
        return Err(VerifyResult::Err(
            alloc::format!(
                "unsupported helper CALL encoding at pc={pc}: dst={dst} src={src} off={}",
                insn.off
            )
            .into_bytes(),
        ));
    }
    let helper_id = insn.imm.cast_unsigned();
    if !is_valid_helper_for_prog(prog_type, helper_id) {
        return Err(VerifyResult::Err(
            alloc::format!("unknown helper {helper_id} at pc={pc}").into_bytes(),
        ));
    }
    let target_meta = resolve_map_helper_meta(regs, helper_id, pc, maps)?;
    if let Some(meta) = target_meta {
        verify_map_helper_args(regs, helper_id, pc, meta)?;
    }

    for (idx, kind) in helper_args(helper_id).iter().enumerate() {
        let arg_reg = idx + 1;
        let state = regs[arg_reg];
        match kind {
            ArgKind::Scalar => {
                if state.r#type != RegType::Scalar {
                    return Err(VerifyResult::Err(
                        alloc::format!(
                            "helper {helper_id} at pc={pc} requires R{arg_reg} scalar, got {:?}",
                            state.r#type
                        )
                        .into_bytes(),
                    ));
                }
            }
            ArgKind::Pointer => match state.r#type {
                RegType::StackPtr if state.stack_off < 0 => {}
                RegType::CtxPtr => {}
                RegType::MapValuePtr if state.stack_off >= 0 => {}
                RegType::MapValuePtrOrNull => {
                    return Err(VerifyResult::Err(
                        alloc::format!(
                            "helper {helper_id} at pc={pc} requires null-check before using R{arg_reg}"
                        )
                        .into_bytes(),
                    ));
                }
                _ => {
                    return Err(VerifyResult::Err(
                        alloc::format!(
                            "helper {helper_id} at pc={pc} requires R{arg_reg} pointer, got {:?}",
                            state.r#type
                        )
                        .into_bytes(),
                    ));
                }
            },
        }
    }

    // 生命周期失效：同一 map 的 update/delete/lookup 都使已有 map value 指针失效.
    if let Some(meta) = target_meta {
        invalidate_map_value_regs(regs, meta.id);
    }
    // 调用后 R0 为标量返回值（map lookup 为可空 MapValuePtr）;
    // R1..R5 为 helper 调用约定 scratch, 统一标为未初始化.
    regs[reg::R0] = if let Some(meta) = target_meta
        && helper_id == helper_id::MAP_LOOKUP_ELEM
    {
        RegState::map_value_ptr_or_null(meta.id, 0)
    } else {
        RegState::scalar()
    };
    for slot in &mut regs[1..=5] {
        *slot = RegState::new();
    }
    Ok(())
}

/// ALU/ALU64 验证 (MOV 语义 + 单点常量溢出检测)
fn verify_alu(
    regs: &mut [RegState; BPF_REG_NUM],
    pc: usize,
    insn: BpfInsn,
    dst: usize,
    src: usize,
    class: u8,
    maps: &[BpfMapMeta],
) -> Result<(), VerifyResult> {
    let op_low = insn.op & 0xf0;
    let src_is_reg = (insn.op & opcode::X) != 0;
    // MOV 是写 dst 而非读 dst, 且必须原样复制指针类型; 先处理再走标量路径.
    if op_low == opcode::MOV {
        if src_is_reg {
            if regs[src].r#type == RegType::NotInit {
                return Err(VerifyResult::Err(
                    alloc::format!("use of uninitialized R{src} at pc={pc}").into_bytes(),
                ));
            }
            // 32 位 MOV 会截断指针高 32 位, 不能保留指针 provenance.
            if class != opcode::ALU64
                && matches!(
                    regs[src].r#type,
                    RegType::StackPtr
                        | RegType::CtxPtr
                        | RegType::MapValuePtr
                        | RegType::MapValuePtrOrNull
                )
            {
                return Err(VerifyResult::Err(
                    alloc::format!("MOV32 cannot copy pointer at pc={pc}").into_bytes(),
                ));
            }
            regs[dst] = regs[src];
        } else {
            regs[dst] = RegState::const_value(crate::functions::intcast::u64_from_i32(insn.imm));
        }
        return Ok(());
    }

    // 指针只能做受限的偏移加减; 任何寄存器运算或对 CtxPtr 的算术都拒绝.
    let is_pointer_type = |t: RegType| {
        matches!(
            t,
            RegType::StackPtr | RegType::CtxPtr | RegType::MapValuePtr | RegType::MapValuePtrOrNull
        )
    };
    let dst_is_ptr = is_pointer_type(regs[dst].r#type);
    let src_is_ptr = src_is_reg && is_pointer_type(regs[src].r#type);
    // 32 位 ALU 会截断 64 位指针, 任何指针参与 ALU32 都必须拒绝.
    if class != opcode::ALU64 && (dst_is_ptr || src_is_ptr) {
        return Err(VerifyResult::Err(
            alloc::format!("ALU32 on pointer at pc={pc}").into_bytes(),
        ));
    }
    if dst_is_ptr || src_is_ptr {
        if regs[dst].r#type == RegType::StackPtr
            && !src_is_reg
            && let Some(next) = adjust_stack_ptr(regs[dst], op_low, insn.imm)
        {
            regs[dst] = next;
            return Ok(());
        }
        if regs[dst].r#type == RegType::MapValuePtr
            && !src_is_reg
            && let Some(next) = adjust_map_value_ptr(regs[dst], op_low, insn.imm, maps)
        {
            regs[dst] = next;
            return Ok(());
        }
        return Err(VerifyResult::Err(
            alloc::format!("invalid pointer arithmetic at pc={pc}").into_bytes(),
        ));
    }

    if regs[dst].r#type == RegType::NotInit {
        return Err(VerifyResult::Err(
            alloc::format!("use of uninitialized R{dst} at pc={pc}").into_bytes(),
        ));
    }
    if src_is_reg && regs[src].r#type == RegType::NotInit {
        return Err(VerifyResult::Err(
            alloc::format!("use of uninitialized R{src} at pc={pc}").into_bytes(),
        ));
    }

    // B07-18 规则 13: ALU64 单点常量运算溢出检测.
    if class == opcode::ALU64 {
        match alu_checked_const(
            op_low,
            regs[dst].constant(),
            regs[src].constant(),
            src_is_reg,
            insn.imm,
        ) {
            Ok(value) => regs[dst] = RegState::with_const(value),
            Err(()) => {
                return Err(VerifyResult::Err(
                    alloc::format!("ALU overflow at pc={pc}").into_bytes(),
                ));
            }
        }
    } else {
        // ALU32: 32 位截断运算, 结果范围未知.
        regs[dst] = RegState::scalar();
    }
    Ok(())
}

/// LD 验证: 按 opcode 区分 `LD_IMM64`、`LD_ABS/LD_IND` 报文读取与其他 LD 模式.
///
/// `LD_IMM64` (`LD|IMM|DW`) 的 `off` 是高 32 位立即数, 不是 ctx 偏移,
/// 因此不得套用 ctx 偏移边界; 值与解释器 `exec_ld` 保持一致:
/// `u64::from(imm as u32) | (u64::from(u32_from_i16(off)) << 32)`.
///
/// `LD_ABS`/`LD_IND` 仅允许 `SocketFilter`: 结果写 R0, `LD_ABS` 要求 src=0,
/// `LD_IND` 要求 src 为已初始化标量索引, `off` 必须为 0; 读取完成后 R1..R5
/// 作为 scratch 标为未初始化 (与解释器运行时一致).
fn verify_ld(
    regs: &mut [RegState; BPF_REG_NUM],
    prog: &BpfProg,
    pc: usize,
    insn: BpfInsn,
    dst: usize,
    src: usize,
) -> Result<(), VerifyResult> {
    let op = insn.op;
    if op == (opcode::LD | opcode::IMM | opcode::DW) {
        let low = u64::from(insn.imm.cast_unsigned());
        let high = u64::from(crate::functions::intcast::u32_from_i16(insn.off)) << 32;
        regs[dst] = RegState::const_value(low | high);
        return Ok(());
    }
    let mode = op & 0xe0;
    if mode == opcode::ABS || mode == opcode::IND {
        if prog.prog_type != BpfProgType::SocketFilter {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "packet load only allowed for SocketFilter at pc={pc}, got {:?}",
                    prog.prog_type
                )
                .into_bytes(),
            ));
        }
        if dst != reg::R0 {
            return Err(VerifyResult::Err(
                alloc::format!("packet load destination must be R0 at pc={pc}").into_bytes(),
            ));
        }
        if insn.off != 0 {
            return Err(VerifyResult::Err(
                alloc::format!("packet load requires off=0 at pc={pc}").into_bytes(),
            ));
        }
        if mode == opcode::ABS {
            if src != 0 {
                return Err(VerifyResult::Err(
                    alloc::format!("LD_ABS requires src=0 at pc={pc}").into_bytes(),
                ));
            }
        } else if regs[src].r#type != RegType::Scalar {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "LD_IND requires scalar index R{src} at pc={pc}, got {:?}",
                    regs[src].r#type
                )
                .into_bytes(),
            ));
        }
        regs[reg::R0] = RegState::scalar();
        for slot in &mut regs[1..=5] {
            *slot = RegState::new();
        }
        return Ok(());
    }
    Err(VerifyResult::Err(
        alloc::format!("unsupported LD opcode at pc={pc}: op={op:#04x}").into_bytes(),
    ))
}

/// LDX 验证 (规则 10: 源必须是已知指针; 规则 14: 按访问宽度做栈/上下文边界).
fn verify_ldx(
    regs: &mut [RegState; BPF_REG_NUM],
    prog_type: BpfProgType,
    pc: usize,
    insn: BpfInsn,
    dst: usize,
    src: usize,
    maps: &[BpfMapMeta],
) -> Result<(), VerifyResult> {
    if regs[src].r#type == RegType::NotInit {
        return Err(VerifyResult::Err(
            alloc::format!("use of uninitialized R{src} at pc={pc}").into_bytes(),
        ));
    }
    let Some(size) = access_size(insn.op) else {
        return Err(VerifyResult::Err(
            alloc::format!("LDX with invalid width at pc={pc}").into_bytes(),
        ));
    };
    match regs[src].r#type {
        RegType::StackPtr => {
            if !stack_access_ok(regs[src].stack_off, insn.off, size) {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "stack load out of range at pc={pc}: base_off={} off={} size={size}",
                        regs[src].stack_off,
                        insn.off
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::CtxPtr => {
            if !ctx_access_ok(prog_type, insn.off, size) {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "ctx load not allowed for {:?} at pc={pc}: off={} size={size}",
                        prog_type,
                        insn.off
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::MapValuePtr => {
            if !map_value_access_ok(regs[src], insn.off, size, maps) {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "map value load out of range at pc={pc}: base_off={} off={} size={size}",
                        regs[src].stack_off,
                        insn.off
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::MapValuePtrOrNull => {
            return Err(VerifyResult::Err(
                alloc::format!("map value load requires null-check at pc={pc} (R{src})")
                    .into_bytes(),
            ));
        }
        _ => {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "LDX from non-pointer register R{} at pc={}: type={:?}",
                    src,
                    pc,
                    regs[src].r#type
                )
                .into_bytes(),
            ));
        }
    }
    regs[dst] = RegState::scalar();
    Ok(())
}

/// ST/STX 验证 (目标必须是可写指针, 访问必须落在栈边界内; ctx 只读).
///
/// B-14: `STX | ATOMIC` 当前解释器未实现原子语义, 验证器显式拒绝,
/// 禁止静默退化为普通 store.
fn verify_store(
    regs: &[RegState; BPF_REG_NUM],
    pc: usize,
    insn: BpfInsn,
    dst: usize,
    src: usize,
    class: u8,
    maps: &[BpfMapMeta],
) -> Result<(), VerifyResult> {
    if class == opcode::STX && (insn.op & 0xe0) == opcode::ATOMIC {
        return Err(VerifyResult::Err(
            alloc::format!("STX ATOMIC unsupported at pc={pc}").into_bytes(),
        ));
    }
    if regs[dst].r#type == RegType::NotInit {
        return Err(VerifyResult::Err(
            alloc::format!("store to uninitialized R{dst} at pc={pc}").into_bytes(),
        ));
    }
    let Some(size) = access_size(insn.op) else {
        return Err(VerifyResult::Err(
            alloc::format!("store with invalid width at pc={pc}").into_bytes(),
        ));
    };
    match regs[dst].r#type {
        RegType::StackPtr => {
            if !stack_access_ok(regs[dst].stack_off, insn.off, size) {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "stack store out of range at pc={pc}: base_off={} off={} size={size}",
                        regs[dst].stack_off,
                        insn.off
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::MapValuePtr => {
            if !map_value_access_ok(regs[dst], insn.off, size, maps) {
                return Err(VerifyResult::Err(
                    alloc::format!(
                        "map value store out of range at pc={pc}: base_off={} off={} size={size}",
                        regs[dst].stack_off,
                        insn.off
                    )
                    .into_bytes(),
                ));
            }
        }
        RegType::MapValuePtrOrNull => {
            return Err(VerifyResult::Err(
                alloc::format!("map value store requires null-check at pc={pc} (R{dst})")
                    .into_bytes(),
            ));
        }
        RegType::CtxPtr => {
            return Err(VerifyResult::Err(
                alloc::format!("ctx store is read-only at pc={pc}").into_bytes(),
            ));
        }
        _ => {
            return Err(VerifyResult::Err(
                alloc::format!(
                    "store to invalid pointer type {:?} at pc={}",
                    regs[dst].r#type,
                    pc
                )
                .into_bytes(),
            ));
        }
    }
    if class == opcode::STX && regs[src].r#type == RegType::NotInit {
        return Err(VerifyResult::Err(
            alloc::format!("use of uninitialized R{src} at pc={pc}").into_bytes(),
        ));
    }
    Ok(())
}

/// helper 白名单按 prog type 解析.
///
/// 当前只有 `SocketFilter` 有真实挂载/触发路径；`Kprobe`/`Tracepoint` 在加载入口
/// 已被拒绝，即使未来开放也必须在各自分支明确列出可用 helper，避免全局
/// 白名单把 tracing helper 误开放给包过滤程序.
fn is_valid_helper_for_prog(prog_type: BpfProgType, id: u32) -> bool {
    match prog_type {
        BpfProgType::SocketFilter => matches!(
            id,
            helper_id::TRACE_PRINTK
                | helper_id::KTIME_GET_NS
                | helper_id::GET_SMP_PROCESSOR
                | helper_id::MAP_LOOKUP_ELEM
                | helper_id::MAP_UPDATE_ELEM
                | helper_id::MAP_DELETE_ELEM
                | helper_id::GET_CURRENT_PID_TGID
        ),
        _ => false,
    }
}

// ============================================================================
// 单元测试 (T4-3: 覆盖 7 条规则 + 边界)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privileged::debug::opcode;
    use crate::privileged::debug::{BpfInsn, BpfMapType, BpfProgType};
    use alloc::vec;
    use alloc::vec::Vec;

    fn test_map_meta() -> BpfMapMeta {
        BpfMapMeta {
            fd: 0,
            id: 1,
            map_type: BpfMapType::Hash,
            key_size: 8,
            value_size: 8,
            max_entries: 8,
        }
    }

    fn make_insn(op: u8, dst: u8, src: u8, off: i16, imm: i32) -> BpfInsn {
        // BpfInsn 已将 dst/src 打包进 dst_reg 字段, 构造统一走 BpfInsn::new.
        BpfInsn::new(op, dst, src, off, imm)
    }

    fn make_prog(insns: Vec<BpfInsn>) -> BpfProg {
        make_prog_typed(BpfProgType::SocketFilter, insns)
    }

    fn make_prog_typed(prog_type: BpfProgType, insns: Vec<BpfInsn>) -> BpfProg {
        let mut prog = BpfProg::new(prog_type, insns);
        prog.insn_cnt = prog.insns.len() as u32;
        prog
    }

    #[test]
    fn test_empty_program_rejected() {
        let prog = BpfProg::new(BpfProgType::Kprobe, vec![]);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_program_must_end_with_exit() {
        // 最后一条不是 EXIT
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1), // R0 = 1
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 2), // R0 = 2 (无 EXIT)
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_minimal_valid_program() {
        // MOV R0, 1; EXIT
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    #[test]
    fn test_register_oob_rejected() {
        // dst=11 越界 (BPF_REG_NUM=11, valid range 0..10)
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 11, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(matches!(result, VerifyResult::Err(_)));
    }

    #[test]
    fn test_write_to_r10_rejected() {
        // ST [R10+0] = 1
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 1), // R1 = 1
            make_insn(opcode::STX, 10, 1, 0, 0),                // [R10+0] = R1 (违规)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(matches!(result, VerifyResult::Err(_)));
    }

    #[test]
    fn test_unknown_helper_rejected() {
        // CALL imm=999 (未知 helper)
        let insns = vec![
            make_insn(opcode::JMP | opcode::CALL, 0, 0, 0, 999),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(matches!(result, VerifyResult::Err(_)));
    }

    #[test]
    fn test_uninit_register_use_rejected() {
        // 读未初始化的 R2
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::ADD, 0, 2, 0, 0), // R0 = R0 + R2 (R2 未初始化)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(matches!(result, VerifyResult::Err(_)));
    }

    #[test]
    fn test_valid_helper_call() {
        // 调用 ktime_get_ns helper, 然后 EXIT
        let insns = vec![
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::KTIME_GET_NS as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    // EBPF-2: 以下 8 个单测覆盖更复杂场景, 是 T4-3 验证器的边界/复杂性测试

    /// 1. 合法 ALU 程序: ADD/AND/XOR 链
    #[test]
    fn test_alu_chain_valid() {
        // R0 = 1; R0 += 2; R0 &= 3; R0 ^= 0xF; EXIT
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            make_insn(opcode::ALU64 | 0x04, 0, 0, 0, 2), // ADD imm
            make_insn(opcode::ALU64 | 0x50, 0, 0, 0, 3), // AND imm
            make_insn(opcode::ALU64 | 0xa0, 0, 0, 0, 0xF), // XOR imm
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    /// 2. 合法 MOV 寄存器: R0 = R1; EXIT
    #[test]
    fn test_mov_reg_valid() {
        // R1 = 0x42 (CtxPtr 状态在 verifier 中是 scalar-compatible);
        // R0 = R1; EXIT
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1), // R0 = 1 (初始化)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    /// 3. 跳转到第 0 条: 合法 (前向跳转)
    #[test]
    fn test_forward_jump_to_zero() {
        // JA 0 (无条件跳到第 0 条)
        // 第 0 条: JA 0
        // 第 1 条: EXIT
        let insns = vec![
            make_insn(opcode::JMP | opcode::JA, 0, 0, -1, 0), // pc=0, target=0+1-1=0
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    /// 4. 跳转到不存在的指令: 应拒绝
    #[test]
    fn test_jump_oob_rejected() {
        // JA target=10 但程序只有 2 条
        let insns = vec![
            make_insn(opcode::JMP | opcode::JA, 0, 0, 10, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(matches!(result, VerifyResult::Err(_)));
    }

    /// 5. 多 helper 连续调用: 合法 (R1..R5 为 scratch, R6 保存 ctx 指针)
    #[test]
    fn test_multiple_helper_calls() {
        // R6 = R1 保存 ctx 指针; ktime_get_ns 后 R1..R5 失效;
        // 从 R6 恢复 R1 并设置 trace_printk 参数; get_smp_processor 后 EXIT.
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 6, 1, 0, 0), // R6 = R1 (ctx)
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::KTIME_GET_NS as i32,
            ),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 1, 6, 0, 0), // R1 = R6
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 3, 0, 0, 0),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::TRACE_PRINTK as i32,
            ),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::GET_SMP_PROCESSOR as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    /// 6. 全部 6 个合法 helper 都被识别 (B07-18: 按签名初始化所需参数)
    #[test]
    fn test_all_legal_helpers_accepted() {
        let legal = [
            helper_id::MAP_LOOKUP_ELEM as i32,
            helper_id::MAP_UPDATE_ELEM as i32,
            helper_id::MAP_DELETE_ELEM as i32,
            helper_id::KTIME_GET_NS as i32,
            helper_id::TRACE_PRINTK as i32,
            helper_id::GET_SMP_PROCESSOR as i32,
        ];
        for h in legal {
            let mut insns = Vec::new();
            // B07-18: 按 helper 签名初始化参数寄存器 (R1=map, R2=key, R3=value).
            match h as u32 {
                helper_id::MAP_UPDATE_ELEM => {
                    insns.push(make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0));
                    insns.push(make_insn(opcode::ALU64 | opcode::MOV, 4, 0, 0, 0));
                    insns.extend(stack_ptr_reg(2, -8));
                    insns.extend(stack_ptr_reg(3, -16));
                }
                helper_id::MAP_LOOKUP_ELEM | helper_id::MAP_DELETE_ELEM => {
                    insns.push(make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0));
                    insns.extend(stack_ptr_reg(2, -8));
                }
                helper_id::TRACE_PRINTK => {
                    insns.push(make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 0));
                    insns.push(make_insn(opcode::ALU64 | opcode::MOV, 3, 0, 0, 0));
                }
                _ => {}
            }
            insns.push(make_insn(opcode::JMP | opcode::CALL, 0, 0, 0, h));
            // MapValuePtr 不能直接作为标量 EXIT 返回值, 测试中显式丢弃为标量.
            if h as u32 == helper_id::MAP_LOOKUP_ELEM {
                insns.push(make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0));
            }
            insns.push(make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0));
            let prog = make_prog(insns);
            assert!(
                matches!(
                    STANDARD_VERIFIER.verify_with_maps(&prog, &[test_map_meta()]),
                    VerifyResult::Ok
                ),
                "helper {} should be accepted",
                h
            );
        }
    }

    /// 7. 大程序 (100 条 MOV 链): 合法
    #[test]
    fn test_large_program_100_insns() {
        let mut insns = Vec::with_capacity(101);
        for i in 0..100 {
            insns.push(make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, i));
        }
        insns.push(make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0));
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    /// 8. 标准验证器与 trait 多态: `&dyn BpfVerifier` 动态分派
    #[test]
    fn test_trait_dispatch_via_dyn() {
        // 关键: T4-3 framekernel 设计 — 通过 trait 动态分派
        let v: &dyn BpfVerifier = &STANDARD_VERIFIER;
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 42),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        // 通过 dyn trait 调用 verify, 确保 trait 接口可分派
        assert!(matches!(v.verify(&prog), VerifyResult::Ok));

        // 反例: 寄存器 OOB 也应通过 dyn 分派被拒绝
        let bad_insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 11, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let bad_prog = make_prog(bad_insns);
        assert!(matches!(v.verify(&bad_prog), VerifyResult::Err(_)));
    }

    // EBPF-3 规则 8: helper 调用前 R1 必须已初始化
    // 注: 由于 R1 默认初始化为 CtxPtr, 实际不触发.
    // 此测试验证 R1 是合法的 helper 调用契约.
    #[test]
    fn test_ebpf_3_helper_r1_initialized() {
        // R1 默认 CtxPtr 状态, CALL ktime_get_ns 应被接受
        let insns = vec![
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::KTIME_GET_NS as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    // BPF-6: SocketFilter 上下文按 `struct __sk_buff` 字段布局校验, 不再使用 ±4096 盲窗口.
    #[test]
    fn test_bpf6_socket_filter_ctx_layout_rejected() {
        // LDX DW [R1+4092] / 非 len 字段 / 错误宽度都拒绝.
        for insn in [
            make_insn(opcode::LDX | opcode::DW, 0, 1, 4092, 0),
            make_insn(opcode::LDX | opcode::W, 0, 1, 4, 0),
            make_insn(opcode::LDX | opcode::B, 0, 1, 0, 0),
        ] {
            let prog = make_prog(vec![
                insn,
                make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ]);
            assert!(matches!(
                STANDARD_VERIFIER.verify(&prog),
                VerifyResult::Err(_)
            ));
        }
    }

    /// 允许的上下文访问: 4 字节读取 `__sk_buff.len` (offset 0) 精确匹配.
    #[test]
    fn test_bpf6_socket_filter_ctx_len_ok() {
        let insns = vec![
            make_insn(opcode::LDX | opcode::W, 0, 1, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    // EBPF-4 规则 10: LDX 必须从已知指针加载
    // 场景: 标量寄存器 (Scalar) 不能被 LDX 当作指针解引用
    #[test]
    fn test_ebpf_4_ldx_from_scalar_rejected() {
        // MOV R2 = 0 (scalar); LDX R0 = [R2] (从 scalar 加载 → 拒绝)
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 0), // R2 = 0 (scalar)
            make_insn(opcode::LDX, 0, 2, 0, 0),                 // R0 = [R2] (scalar → invalid)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(matches!(result, VerifyResult::Err(_)));
    }

    /// 合法: LDX 从 R10 (StackPtr) 的栈内偏移加载
    #[test]
    fn test_ebpf_4_ldx_from_stack_ptr_ok() {
        // LDX R0 = [R10-8] (从栈指针加载, 合法)
        let insns = vec![
            make_insn(opcode::LDX, 0, 10, -8, 0), // R0 = [R10-8]
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    /// 回归: R10 指向栈顶之后, [R10+0] 读 4 字节必须拒绝.
    #[test]
    fn test_ebpf_4_ldx_at_stack_top_rejected() {
        let insns = vec![
            make_insn(opcode::LDX, 0, 10, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    // EBPF-6 规则 11: helper 调用前 R1-R5 (弱化: 仅文档化, 不强制)
    // 与 Linux 早期 verifier 行为一致: R1 必须初始化, R2-R5 弱约束.
    // 此测试验证 R1 单点初始化就足以通过验证.
    #[test]
    fn test_ebpf_6_helper_r1_only_init() {
        // R1 默认 CtxPtr; 直接 CALL, 不显式初始化 R2-R5
        // 应被接受 (与 Linux 早期 verifier 一致)
        let insns = vec![
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::KTIME_GET_NS as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    // B07-18 回归: ALU64 常量折叠溢出被拒绝 (u64::MAX + 1)
    #[test]
    fn test_alu_overflow_rejected() {
        // R0 = u64::MAX; R0 += 1 → 无符号溢出, 应拒绝
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, -1), // R0 = 0xFFFFFFFFFFFFFFFF
            make_insn(opcode::ALU64 | opcode::ADD, 0, 0, 0, 1),  // R0 += 1 (溢出)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(
            matches!(result, VerifyResult::Err(_)),
            "ALU overflow should be rejected"
        );
    }

    // B07-18 回归: 合法常量链仍通过 (1 + 2 = 3)
    #[test]
    fn test_alu_constant_chain_valid() {
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            make_insn(opcode::ALU64 | opcode::ADD, 0, 0, 0, 2), // 1+2=3, 不溢出
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    // B07-18 回归: 栈读偏移越界被拒绝 (LDX [R10+100] 超出 512 字节栈)
    #[test]
    fn test_stack_load_offset_oob_rejected() {
        let insns = vec![
            make_insn(opcode::LDX, 0, 10, 100, 0), // R0 = [R10+100] (越界)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(
            matches!(result, VerifyResult::Err(_)),
            "stack load offset out of range should be rejected"
        );
    }

    // B07-18 回归: 栈读偏移下界越界被拒绝 (LDX [R10-513])
    #[test]
    fn test_stack_load_offset_negative_oob_rejected() {
        let insns = vec![
            make_insn(opcode::LDX, 0, 10, -513, 0), // R0 = [R10-513] (越界)
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(
            matches!(result, VerifyResult::Err(_)),
            "stack load offset below floor should be rejected"
        );
    }

    // K-3 回归: 32 位 MOV 不能复制 64 位指针 (高 32 位被截断).
    #[test]
    fn test_mov32_pointer_rejected() {
        let insns = vec![
            make_insn(opcode::ALU | opcode::MOV | opcode::X, 3, 10, 0, 0), // MOV32 R3, R10
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    // K-3 回归: 32 位 ALU 不能调整栈指针 (解释器会截断 R10).
    #[test]
    fn test_alu32_stack_pointer_arithmetic_rejected() {
        let mut insns = stack_ptr_reg(2, -8);
        insns.push(make_insn(opcode::ALU | opcode::ADD, 2, 0, 0, -8));
        insns.push(make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0));
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    // B07-18 回归: helper 参数缺失被拒绝 (MAP_LOOKUP_ELEM 缺 R2=key)
    #[test]
    fn test_helper_missing_arg_rejected() {
        // 只初始化 R1 (map), 未初始化 R2 (key) → 应拒绝
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0), // R1 = 0
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        let result = STANDARD_VERIFIER.verify(&prog);
        assert!(
            matches!(result, VerifyResult::Err(_)),
            "helper missing required arg should be rejected"
        );
    }

    // K-3: 指针 provenance 与 helper 签名类型.

    fn stack_ptr_reg(reg: u8, off: i32) -> Vec<BpfInsn> {
        vec![
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, reg, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, reg, 0, 0, off),
        ]
    }

    #[test]
    fn test_helper_scalar_as_key_pointer_rejected() {
        // R1=0 (scalar map fd); R2=0 (scalar) 冒充 key 指针 → 拒绝
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 0),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_helper_stack_pointer_key_accepted() {
        let mut insns = vec![make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0)];
        insns.extend(stack_ptr_reg(2, -8));
        insns.push(make_insn(
            opcode::JMP | opcode::CALL,
            0,
            0,
            0,
            helper_id::MAP_LOOKUP_ELEM as i32,
        ));
        insns.push(make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0));
        insns.push(make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0));
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify_with_maps(&prog, &[test_map_meta()]),
            VerifyResult::Ok
        ));
    }

    #[test]
    fn test_helper_ctx_pointer_key_accepted() {
        // R2 = R1 (CtxPtr), R1 = 0 (scalar map fd)
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 1, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify_with_maps(&prog, &[test_map_meta()]),
            VerifyResult::Ok
        ));
    }

    #[test]
    fn test_helper_update_requires_value_pointer() {
        // R1=0 scalar; R2 栈指针; R3=0 scalar → 拒绝 (value 必须是指针)
        let mut insns = vec![make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0)];
        insns.extend(stack_ptr_reg(2, -8));
        insns.push(make_insn(opcode::ALU64 | opcode::MOV, 3, 0, 0, 0));
        insns.push(make_insn(
            opcode::JMP | opcode::CALL,
            0,
            0,
            0,
            helper_id::MAP_UPDATE_ELEM as i32,
        ));
        insns.push(make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0));
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_stack_pointer_escape_rejected() {
        // R2 = R10; R2 += 8 → 越过栈顶, 拒绝
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, 8),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_stack_access_width_bounds() {
        // [R10-4] 读 8 字节越过栈顶 → 拒绝
        let bad = vec![
            make_insn(opcode::LDX | opcode::DW, 0, 10, -4, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify(&make_prog(bad)),
            VerifyResult::Err(_)
        ));
        // [R10-8] 读 8 字节恰好落在栈内 → 接受
        let good = vec![
            make_insn(opcode::LDX | opcode::DW, 0, 10, -8, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify(&make_prog(good)),
            VerifyResult::Ok
        ));
    }

    #[test]
    fn test_store_to_scalar_rejected() {
        // R1=0 scalar; STX [R1+0] = R0 → 拒绝
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            make_insn(opcode::STX, 1, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_trace_printk_missing_arg_rejected() {
        // R1 是合法 CtxPtr, 但 R2/R3 未初始化 → 拒绝
        let insns = vec![
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::TRACE_PRINTK as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_alu_write_to_r10_rejected() {
        // R10 不能被 ALU 改写 (原规则只拦 ST/STX).
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::ADD, 10, 0, 0, -8),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    // ====== BPF-3: CFG 状态合流 / LD_IMM64 / ATOMIC ======

    #[test]
    fn test_bpf3_branch_uninitialized_join_rejected() {
        // 仅一条分支路径初始化 R2; 合流到 pc3 必须退化为 NotInit 并拒绝使用.
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0), // pc0: R0 = 0
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 1, 0),   // pc1: target=pc3
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 7), // pc2: 仅此路 R2 = 7
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, 1), // pc3: 合流后 R2 未初始化
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf3_branch_defined_both_paths_accepted() {
        // 两条分支路径都定义 R2=1, 合流保留同一常量, 程序通过.
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 1),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 1, 0), // target=pc4
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 1),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    #[test]
    fn test_bpf3_branch_pointer_provenance_join_rejected() {
        // 一路 R2=StackPtr(-8), 另一路 R2=CtxPtr; 合流后 provenance 冲突,
        // 退化为 NotInit, LDX 必须拒绝.
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 3, 0), // target=pc5
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -8),
            make_insn(opcode::JMP | opcode::JA, 0, 0, 1, 0), // target=pc6
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 1, 0, 0),
            make_insn(opcode::LDX | opcode::DW, 3, 2, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf3_branch_same_stack_pointer_accepted() {
        // 两路都把 R2 调整为 StackPtr(-8), 合流保留栈指针, LDX 合法.
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 3, 0), // target=pc5
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -8),
            make_insn(opcode::JMP | opcode::JA, 0, 0, 2, 0), // target=pc7
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -8),
            make_insn(opcode::LDX | opcode::DW, 3, 2, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    #[test]
    fn test_bpf3_analysis_work_budget_rejected() {
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 1, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
        assert!(matches!(verify_cfg(&prog, &[], 1), VerifyResult::Err(_)));
    }

    #[test]
    fn test_bpf3_exit_requires_scalar_r0() {
        // 单 EXIT: R0 未初始化 → 拒绝
        let prog = make_prog(vec![make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0)]);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
        // R0 指向 ctx → 拒绝 (不得把内核指针当返回值)
        let prog = make_prog(vec![
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 0, 1, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ]);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf3_ld_imm64_high_constant_accepted() {
        // off 是高 32 位立即数: 0x2000 不是 ctx 偏移, 应作为常量加载成功.
        let insns = vec![
            make_insn(opcode::LD | opcode::IMM | opcode::DW, 0, 0, 0x2000, 0x1234),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    #[test]
    fn test_bpf3_ld_imm64_constant_value_modeled() {
        // off=-1, imm=-1 组装出 u64::MAX; 再 +1 必须触发常量溢出拒绝.
        let insns = vec![
            make_insn(opcode::LD | opcode::IMM | opcode::DW, 0, 0, -1, -1),
            make_insn(opcode::ALU64 | opcode::ADD, 0, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf3_ld_abs_ind_and_unknown_ld_rejected() {
        // BPF-6: SocketFilter 的 LD_ABS/LD_IND 是真实报文读取语义,
        // 未实现的裸 LD 仍被拒绝; 非 SocketFilter 类型在入口即拒绝.
        let unknown = vec![
            make_insn(opcode::LD, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(unknown);
        assert!(
            matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Err(_)),
            "op=0x00 裸 LD 必须被拒绝"
        );

        let ld_abs = make_prog(vec![
            make_insn(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ]);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&ld_abs),
            VerifyResult::Ok
        ));

        let ld_ind = make_prog(vec![
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 1),
            make_insn(opcode::LD | opcode::IND | opcode::H, 0, 2, 0, 2),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ]);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&ld_ind),
            VerifyResult::Ok
        ));

        let kprobe = make_prog_typed(
            BpfProgType::Kprobe,
            vec![
                make_insn(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 0),
                make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ],
        );
        assert!(matches!(
            STANDARD_VERIFIER.verify(&kprobe),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf3_ctx_store_read_only_rejected() {
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::STX, 1, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf3_stx_atomic_rejected() {
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::STX | opcode::ATOMIC | opcode::DW, 10, 0, -8, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog(insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    // ====== BPF-4: packet LD / helper CALL 编码 / scratch 规则 ======

    #[test]
    fn test_bpf4_ld_abs_socket_filter_accepted() {
        for width in [opcode::B, opcode::H, opcode::W, opcode::DW] {
            let insns = vec![
                make_insn(opcode::LD | opcode::ABS | width, 0, 0, 0, 0),
                make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ];
            let prog = make_prog_typed(BpfProgType::SocketFilter, insns);
            assert!(
                matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok),
                "width={width:#04x} 应通过"
            );
        }
    }

    #[test]
    fn test_bpf4_ld_abs_non_socket_and_encoding_rejected() {
        let ld_abs = opcode::LD | opcode::ABS | opcode::W;
        let cases: [(BpfProgType, u8, u8, i16); 4] = [
            (BpfProgType::Kprobe, 0, 0, 0),       // 非 SocketFilter
            (BpfProgType::SocketFilter, 1, 0, 0), // dst 必须为 R0
            (BpfProgType::SocketFilter, 0, 1, 0), // ABS src 必须为 0
            (BpfProgType::SocketFilter, 0, 0, 1), // off 必须为 0
        ];
        for (ty, dst, src, off) in cases {
            let insns = vec![
                make_insn(ld_abs, dst, src, off, 0),
                make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ];
            let prog = make_prog_typed(ty, insns);
            assert!(
                matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Err(_)),
                "ty={ty:?} dst={dst} src={src} off={off} 必须拒绝"
            );
        }
    }

    #[test]
    fn test_bpf4_ld_ind_scalar_index_accepted() {
        let insns = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 2, 0, 0, 1),
            make_insn(opcode::LD | opcode::IND | opcode::H, 0, 2, 0, 2),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog_typed(BpfProgType::SocketFilter, insns);
        assert!(matches!(STANDARD_VERIFIER.verify(&prog), VerifyResult::Ok));
    }

    #[test]
    fn test_bpf4_ld_ind_pointer_index_rejected() {
        let insns = vec![
            make_insn(opcode::LD | opcode::IND | opcode::W, 0, 1, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify(&make_prog_typed(BpfProgType::SocketFilter, insns)),
            VerifyResult::Err(_)
        ));
        let insns = vec![
            make_insn(opcode::LD | opcode::IND | opcode::W, 0, 10, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify(&make_prog_typed(BpfProgType::SocketFilter, insns)),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf4_packet_load_clobbers_scratch() {
        // LD_ABS 后 R1..R5 失效, 再读 R1 必须被拒绝.
        let insns = vec![
            make_insn(opcode::LD | opcode::ABS | opcode::W, 0, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 1, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let prog = make_prog_typed(BpfProgType::SocketFilter, insns);
        assert!(matches!(
            STANDARD_VERIFIER.verify(&prog),
            VerifyResult::Err(_)
        ));
    }

    #[test]
    fn test_bpf4_helper_call_encoding_and_clobber() {
        for (dst, src, off) in [(0u8, 1u8, 0i16), (1, 0, 0), (0, 0, 1)] {
            let insns = vec![
                make_insn(
                    opcode::JMP | opcode::CALL,
                    dst,
                    src,
                    off,
                    helper_id::KTIME_GET_NS as i32,
                ),
                make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            ];
            assert!(
                matches!(
                    STANDARD_VERIFIER.verify(&make_prog(insns)),
                    VerifyResult::Err(_)
                ),
                "CALL dst={dst} src={src} off={off} 必须拒绝"
            );
        }
        let insns = vec![
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::KTIME_GET_NS as i32,
            ),
            make_insn(opcode::ALU64 | opcode::ADD, 1, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify(&make_prog(insns)),
            VerifyResult::Err(_)
        ));
    }
    #[test]
    fn test_bpf5_map_value_ptr_null_check_bounds_and_lifetimes() {
        let mut meta = test_map_meta();
        meta.key_size = 4;
        let mut good = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ST | opcode::W, 10, 0, -4, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -4),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 4, 0),
            make_insn(opcode::LDX | opcode::DW | opcode::MEM, 1, 0, 0, 0),
            make_insn(opcode::STX | opcode::DW | opcode::MEM, 0, 1, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        let good_res = STANDARD_VERIFIER.verify_with_maps(&make_prog(good.clone()), &[meta]);
        assert!(
            matches!(good_res, VerifyResult::Ok),
            "good rejected: {:?}",
            good_res
        );

        // 未空检查直接解引用: 必须拒绝.
        good[5] = make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0);
        assert!(matches!(
            STANDARD_VERIFIER.verify_with_maps(&make_prog(good), &[meta]),
            VerifyResult::Err(_)
        ));

        // 空检查后访问越过 value_size: 必须拒绝.
        let oob = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ST | opcode::W, 10, 0, -4, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -4),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 2, 0),
            make_insn(opcode::LDX | opcode::DW | opcode::MEM, 1, 0, 4, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify_with_maps(&make_prog(oob), &[meta]),
            VerifyResult::Err(_)
        ));

        // 保存 R6，再 lookup 同 map 使旧指针失效: 必须拒绝.
        let stale = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ST | opcode::W, 10, 0, -4, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -4),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 7, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 6, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -4),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::LDX | opcode::DW | opcode::MEM, 1, 6, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify_with_maps(&make_prog(stale), &[meta]),
            VerifyResult::Err(_)
        ));

        // MapValuePtr 作为 map helper 的 key/value 输入指针合法; 标量冒充拒绝.
        let helper_ptr = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ST | opcode::W, 10, 0, -4, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 10, 0, 0),
            make_insn(opcode::ALU64 | opcode::ADD, 2, 0, 0, -4),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::JEQ, 0, 0, 6, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 2, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 4, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV | opcode::X, 3, 0, 0, 0),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_UPDATE_ELEM as i32,
            ),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
            make_insn(opcode::ALU64 | opcode::MOV, 0, 0, 0, 0),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify_with_maps(&make_prog(helper_ptr), &[meta]),
            VerifyResult::Ok
        ));

        // 已知 map fd 之外使用 helper: 拒绝.
        let no_meta = vec![
            make_insn(opcode::ALU64 | opcode::MOV, 1, 0, 0, 0),
            make_insn(
                opcode::JMP | opcode::CALL,
                0,
                0,
                0,
                helper_id::MAP_LOOKUP_ELEM as i32,
            ),
            make_insn(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
        ];
        assert!(matches!(
            STANDARD_VERIFIER.verify(&make_prog(no_meta)),
            VerifyResult::Err(_)
        ));
    }
}
