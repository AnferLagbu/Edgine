#![deny(unsafe_code)]
//! 用户态驱动 (User Driver) — functions 层安全代理
//!
//! 封装 privileged `egdf::user_driver::*`, 向 functions 提供强类型 safe API:
//! - 设备绑定 — `bind` / `unbind`
//! - MMIO 映射 — `map` / `unmap`
//! - 中断应答 — `irq_ack`（mask → 通知 → ACK → unmask）
//!
//! ## 迁移方法
//!
//! 1. privileged 自定义错误码 (`ERR_*` = 0/-1..-6) → [`UserDriverError`] 强类型
//! 2. 每个函数经 `map_err` 收敛错误码, 不向 functions 泄漏 privileged 内部错误类型
//! 3. [`UserDriverError::to_errno`] 统一映射 POSIX errno 供 syscall 层使用
//! 4. 0 unsafe 出现在 functions 层

use crate::privileged::egdf::NodeId;
use crate::privileged::egdf::user_driver as fw;
use crate::privileged::mm::MmStruct;
use crate::privileged::syscall::Errno;

// ============================================================================
// 错误
// ============================================================================

/// 用户态驱动操作错误 — 忠实映射 privileged `ERR_*` 自定义错误码.
///
/// privileged 侧 `user_driver` 使用 0 / -1..-6 私有码, 与 POSIX 语义不兼容
/// (如 `-1` 表示 `NotFound` 而非 `EPERM`), 故本层独立定义强类型枚举,
/// 并单独提供 [`UserDriverError::to_errno`] 转 POSIX。
///
/// 字段说明:
///   - `NotFound`: 进程或设备树节点不存在
///   - `NotAuthorized`: PWM 缺少所需设备能力
///   - `InvalidState`: 节点状态非法 / 已被占用 / 未绑定
///   - `NoMmio`: 节点缺少 reg 属性或地址 / 大小非法
///   - `PidMismatch`: 节点绑定的 PID 与请求 PID 不匹配
///   - `Oom`: 内存不足或 VMA 插入失败
///   - `Unknown(i32)`: 未识别的 privileged 错误码
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserDriverError {
    /// 进程或设备树节点不存在
    NotFound,
    /// PWM 缺少所需设备能力
    NotAuthorized,
    /// 节点状态非法 / 已被占用 / 未绑定
    InvalidState,
    /// 节点缺少 reg 属性或地址 / 大小非法
    NoMmio,
    /// 节点绑定的 PID 与请求 PID 不匹配
    PidMismatch,
    /// 内存不足或 VMA 插入失败
    Oom,
    /// 未识别的 privileged 错误码
    Unknown(i32),
}

impl UserDriverError {
    /// 由 privileged 自定义错误码构造
    #[must_use]
    pub fn from_code(code: i32) -> Self {
        match code {
            fw::ERR_NOT_FOUND => Self::NotFound,
            fw::ERR_NOT_AUTHORIZED => Self::NotAuthorized,
            fw::ERR_INVALID_STATE => Self::InvalidState,
            fw::ERR_NO_MMIO => Self::NoMmio,
            fw::ERR_PID_MISMATCH => Self::PidMismatch,
            fw::ERR_OOM => Self::Oom,
            other => Self::Unknown(other),
        }
    }

    /// 映射为 POSIX errno
    #[must_use]
    pub fn to_errno(self) -> Errno {
        use Errno as E;
        match self {
            Self::NotFound => E::Enoent,
            Self::NotAuthorized | Self::PidMismatch => E::Eperm,
            Self::InvalidState => E::Ebusy,
            Self::NoMmio | Self::Unknown(_) => E::Einval,
            Self::Oom => E::Enomem,
        }
    }
}

/// functions 层结果类型别名
pub type UserDriverResult<T> = Result<T, UserDriverError>;

// ============================================================================
// 设备绑定
// ============================================================================

/// 将设备树节点绑定到指定用户进程, 使该进程获得该设备的独占访问权。
///
/// # Errors
/// PWM 缺少 `DEVICE_CAP_BIND` 权限、进程不存在、节点不存在、节点状态非法或
/// 节点已被其他进程占用时返回 `Err`.
pub fn bind(node_id: NodeId, pid: u32, pwm: u64) -> UserDriverResult<()> {
    fw::devtree_bind_user_device(node_id, pid, pwm)
        .map_err(|e| UserDriverError::from_code(e.code()))
}

/// 解除设备树节点与用户进程的绑定, 并卸载进程地址空间中映射的设备 MMIO 范围。
///
/// # Errors
/// PWM 缺少 `DEVICE_CAP_BIND` 权限、进程不存在、节点不存在、节点映射的 PID 不匹配
/// 或节点未处于可解绑状态时返回 `Err`.
pub fn unbind(node_id: NodeId, pid: u32, pwm: u64, mm: &MmStruct) -> UserDriverResult<()> {
    fw::devtree_unbind_user_device(node_id, pid, pwm, mm)
        .map_err(|e| UserDriverError::from_code(e.code()))
}

// ============================================================================
// MMIO 映射
// ============================================================================

/// 将设备节点的 MMIO 资源映射到用户进程地址空间, 返回映射基址。
///
/// # Errors
/// PWM 缺少 `DEVICE_CAP_MMIO` 权限、进程或节点不存在、节点映射的 PID 不匹配、
/// 节点状态非法、缺少 reg 属性、物理地址或大小非法或内存不足时返回 `Err`.
pub fn map(node_id: NodeId, pid: u32, pwm: u64, mm: &MmStruct) -> UserDriverResult<usize> {
    fw::devtree_map_user_device(node_id, pid, pwm, mm)
        .map_err(|e| UserDriverError::from_code(e.code()))
}

/// 解除设备节点的 MMIO 映射, 将指定虚拟地址范围从用户进程地址空间移除。
///
/// # Errors
/// PWM 缺少 `DEVICE_CAP_MMIO` 权限、进程不存在、节点不存在或节点映射的 PID
/// 不匹配时返回 `Err`.
pub fn unmap(
    node_id: NodeId,
    pid: u32,
    pwm: u64,
    mm: &MmStruct,
    virt_addr: usize,
    size: usize,
) -> UserDriverResult<()> {
    fw::devtree_unmap_user_device(node_id, pid, pwm, mm, virt_addr, size)
        .map_err(|e| UserDriverError::from_code(e.code()))
}

// ============================================================================
// 中断转发与应答
// ============================================================================

/// 用户态 ACK：确认设备中断源已处理，解屏蔽该 IRQ 线。
///
/// `pid` 必须是当前占线进程；未占线、pid 不匹配或缺少 `DEVICE_CAP_IRQ`
/// 时返回错误。
/// # Errors
/// 线路未占用、pid 不匹配、缺少 IRQ 能力或平台解屏蔽失败时返回 `Err`.
pub fn irq_ack(irq: u32, pid: u32, pwm: u64) -> UserDriverResult<()> {
    fw::egdf_irq_ack(irq, pid, pwm).map_err(|e| UserDriverError::from_code(e.code()))
}

// ============================================================================
// DP-3 驱动 syscall ABI
// ============================================================================

/// `EG_EGDF_DRIVER` 子命令：可用户驱动接管的设备节点数量.
pub const EGDF_DRIVER_COUNT: u64 = 0;
/// `EG_EGDF_DRIVER` 子命令：按序号取节点 id（`arg0` = index）.
pub const EGDF_DRIVER_NODE_AT: u64 = 1;
/// `EG_EGDF_DRIVER` 子命令：绑定当前进程到节点（`arg0` = node id）.
pub const EGDF_DRIVER_BIND: u64 = 2;
/// `EG_EGDF_DRIVER` 子命令：解绑并卸载该节点映射（`arg0` = node id）.
pub const EGDF_DRIVER_UNBIND: u64 = 3;
/// `EG_EGDF_DRIVER` 子命令：映射节点 MMIO（`arg0` = node id），返回用户 VA.
pub const EGDF_DRIVER_MAP: u64 = 4;
/// `EG_EGDF_DRIVER` 子命令：解除节点 MMIO（`arg0` = node, `arg1` = VA, `arg2` = size）.
pub const EGDF_DRIVER_UNMAP: u64 = 5;
/// `EG_EGDF_DRIVER` 子命令：查询节点信息（`arg0` = node, `arg1` = 用户缓冲区）.
pub const EGDF_DRIVER_INFO: u64 = 6;
/// `EG_EGDF_DRIVER` 子命令：确认 IRQ 已处理并解屏蔽（`arg0` = irq）.
pub const EGDF_DRIVER_IRQ_ACK: u64 = 7;

/// 用户态驱动节点信息（`EG_EGDF_DRIVER_INFO` 输出布局，64 字节）.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EgdfDriverInfo {
    /// 设备树节点 id.
    pub node_id: u32,
    /// EGDF 设备 id（`0xFFFF_FFFF` 表示未关联）.
    pub device_id: u32,
    /// 协议类别（0=block, 1=char, 2=net, 3=input, 4=bus, 5=other）.
    pub proto: u32,
    /// 设备状态（0=uninit, 1=probing, 2=ready, 3=failed, 4=removed）.
    pub state: u32,
    /// 中断线（`0xFF` 表示无）.
    pub irq: u32,
    /// 标志位：bit0=user-driver capable，bit1=已绑定，bit2=已映射，
    /// bit3=IRQ 已屏蔽（等待 ACK），bit4=IRQ 待 softirq 投递.
    pub flags: u32,
    /// MMIO 物理基址（无则 0）.
    pub mmio_base: u64,
    /// MMIO 窗口大小（无则 0）.
    pub mmio_size: u64,
    /// 用户态映射 VA（未映射则 0）.
    pub user_map: u64,
    /// 用户态映射大小（未映射则 0）.
    pub user_map_size: u64,
    /// IRQ 到达序号（无 IRQ 时为 0）；信号会合并，但序号不丢.
    pub irq_seq: u32,
    /// 保留字段，必须为 0.
    pub reserved: u32,
}

const EGDF_INFO_DEVICE_NONE: u32 = u32::MAX;

/// 用户态驱动节点信息的线缆大小（64 字节）.
pub const EGDF_DRIVER_INFO_SIZE: usize = 64;

fn encode_driver_info(info: &EgdfDriverInfo) -> [u8; EGDF_DRIVER_INFO_SIZE] {
    let mut out = [0u8; EGDF_DRIVER_INFO_SIZE];
    out[0..4].copy_from_slice(&info.node_id.to_le_bytes());
    out[4..8].copy_from_slice(&info.device_id.to_le_bytes());
    out[8..12].copy_from_slice(&info.proto.to_le_bytes());
    out[12..16].copy_from_slice(&info.state.to_le_bytes());
    out[16..20].copy_from_slice(&info.irq.to_le_bytes());
    out[20..24].copy_from_slice(&info.flags.to_le_bytes());
    out[24..32].copy_from_slice(&info.mmio_base.to_le_bytes());
    out[32..40].copy_from_slice(&info.mmio_size.to_le_bytes());
    out[40..48].copy_from_slice(&info.user_map.to_le_bytes());
    out[48..56].copy_from_slice(&info.user_map_size.to_le_bytes());
    out[56..60].copy_from_slice(&info.irq_seq.to_le_bytes());
    out[60..64].copy_from_slice(&info.reserved.to_le_bytes());
    out
}

fn proto_code(proto: crate::privileged::egdf::EGDFProto) -> u32 {
    use crate::privileged::egdf::EGDFProto as P;
    match proto {
        P::Block => 0,
        P::Char => 1,
        P::Net => 2,
        P::Input => 3,
        P::Bus => 4,
        P::Other => 5,
    }
}

fn state_code(state: crate::privileged::egdf::DeviceState) -> u32 {
    use crate::privileged::egdf::DeviceState as S;
    match state {
        S::Uninit => 0,
        S::Probing => 1,
        S::Ready => 2,
        S::Failed => 3,
        S::Removed => 4,
    }
}

fn current_pid() -> u32 {
    crate::privileged::proc::process_get_current_pid()
}

fn current_pwm() -> u64 {
    crate::functions::fs::subject::current_raw()
}

/// 填充并回写 `EGDF_DRIVER_INFO` 的 64 字节节点信息.
fn driver_info(node_id: u32, uaddr: u64) -> Result<i64, Errno> {
    let Some(node) = crate::privileged::egdf::devtree::devtree_get_node(node_id) else {
        return Err(Errno::Enoent);
    };
    if !node.user_driver_capable {
        // 只暴露显式标记为可接管的节点，避免把内核占用设备的 MMIO
        // 物理地址变成普通进程可枚举信息。
        return Err(Errno::Eperm);
    }
    let mmio_base = match node.get_prop("reg") {
        Some(crate::privileged::egdf::PropertyValue::U64(v)) => *v,
        Some(crate::privileged::egdf::PropertyValue::U32(v)) => u64::from(*v),
        _ => 0,
    };
    let mmio_size = match node.get_prop("size") {
        Some(crate::privileged::egdf::PropertyValue::U64(v)) => *v,
        Some(crate::privileged::egdf::PropertyValue::U32(v)) => u64::from(*v),
        _ => 0,
    };
    let irq = node
        .get_prop("interrupts")
        .and_then(crate::privileged::egdf::PropertyValue::as_u32)
        .unwrap_or(0xFF);
    let irq_state = fw::egdf_irq_info(irq).unwrap_or((0, false, false));
    let (user_map, user_map_size) =
        crate::privileged::egdf::devtree::devtree_get_user_map(node_id).unwrap_or((0, 0));
    let mut flags = 0u32;
    if node.user_driver_capable {
        flags |= 1;
    }
    if node.user_mapped.is_some() {
        flags |= 2;
    }
    if user_map != 0 {
        flags |= 4;
    }
    if irq_state.1 {
        flags |= 8;
    }
    if irq_state.2 {
        flags |= 16;
    }
    let info = EgdfDriverInfo {
        node_id,
        device_id: node.device_id.unwrap_or(EGDF_INFO_DEVICE_NONE),
        proto: proto_code(node.proto),
        state: state_code(node.state),
        irq,
        flags,
        mmio_base,
        mmio_size,
        user_map: u64::try_from(user_map).unwrap_or(u64::MAX),
        user_map_size: u64::try_from(user_map_size).unwrap_or(u64::MAX),
        irq_seq: irq_state.0,
        reserved: 0,
    };
    let bytes = encode_driver_info(&info);
    crate::privileged::mm::copy_user::copy_to_user(uaddr, &bytes, EGDF_DRIVER_INFO_SIZE)
        .map(|_| 0)
        .map_err(|_| Errno::Efault)
}

/// `EG_EGDF_DRIVER` 统一入口.
///
/// 返回 `0`/正数表示成功；负数表示 `-errno`。
pub fn egdf_driver_syscall(cmd: u64, a0: u64, a1: u64, a2: u64) -> i64 {
    use crate::privileged::syscall::Errno;

    let node_id = u32::try_from(a0).unwrap_or(u32::MAX);

    let result = match cmd {
        EGDF_DRIVER_COUNT => Ok(i64::try_from(
            crate::privileged::egdf::devtree::devtree_user_driver_count(),
        )
        .unwrap_or(i64::MAX)),
        EGDF_DRIVER_NODE_AT => {
            let index = usize::try_from(a0).unwrap_or(usize::MAX);
            crate::privileged::egdf::devtree::devtree_user_driver_node_at(index)
                .map_or_else(|| Err(Errno::Enoent), |id| Ok(i64::from(id)))
        }
        EGDF_DRIVER_BIND => bind(node_id, current_pid(), current_pwm())
            .map(|()| 0)
            .map_err(UserDriverError::to_errno),
        EGDF_DRIVER_UNBIND => {
            let Some(mm) = crate::privileged::mm::vma_get_current_mm() else {
                return Errno::Enomem.as_ret();
            };
            unbind(node_id, current_pid(), current_pwm(), mm)
                .map(|()| 0)
                .map_err(UserDriverError::to_errno)
        }
        EGDF_DRIVER_MAP => {
            let Some(mm) = crate::privileged::mm::vma_get_current_mm() else {
                return Errno::Enomem.as_ret();
            };
            map(node_id, current_pid(), current_pwm(), mm)
                .map(|base| i64::try_from(base).unwrap_or(i64::MAX))
                .map_err(UserDriverError::to_errno)
        }
        EGDF_DRIVER_UNMAP => {
            let Some(mm) = crate::privileged::mm::vma_get_current_mm() else {
                return Errno::Enomem.as_ret();
            };
            let virt = usize::try_from(a1).unwrap_or(usize::MAX);
            let size = usize::try_from(a2).unwrap_or(usize::MAX);
            unmap(node_id, current_pid(), current_pwm(), mm, virt, size)
                .map(|()| 0)
                .map_err(UserDriverError::to_errno)
        }
        EGDF_DRIVER_INFO => driver_info(node_id, a1),
        EGDF_DRIVER_IRQ_ACK => {
            let irq = u32::try_from(a0).unwrap_or(u32::MAX);
            irq_ack(irq, current_pid(), current_pwm())
                .map(|()| 0)
                .map_err(UserDriverError::to_errno)
        }
        _ => Err(Errno::Enosys),
    };

    result.unwrap_or_else(Errno::as_ret)
}

#[cfg(test)]
mod dp3_tests {
    use super::*;

    #[test]
    fn driver_info_wire_layout_is_stable() {
        let info = EgdfDriverInfo {
            node_id: 7,
            device_id: 0x1234,
            proto: 5,
            state: 2,
            irq: 0x21,
            flags: 0b101,
            mmio_base: 0xFE00_0000,
            mmio_size: 0x2000,
            user_map: 0x4000_0000,
            user_map_size: 0x2000,
            irq_seq: 9,
            reserved: 0,
        };
        let bytes = encode_driver_info(&info);
        assert_eq!(bytes.len(), EGDF_DRIVER_INFO_SIZE);
        assert_eq!(
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
            7
        );
        assert_eq!(
            u64::from_le_bytes([
                bytes[24], bytes[25], bytes[26], bytes[27], bytes[28], bytes[29], bytes[30],
                bytes[31]
            ]),
            0xFE00_0000
        );
        assert_eq!(
            u64::from_le_bytes([
                bytes[40], bytes[41], bytes[42], bytes[43], bytes[44], bytes[45], bytes[46],
                bytes[47]
            ]),
            0x4000_0000
        );
        assert_eq!(&bytes[56..60], &9u32.to_le_bytes()[..]);
        assert_eq!(&bytes[60..64], &[0u8; 4]);
    }
}
