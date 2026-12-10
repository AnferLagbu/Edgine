//! EGDF 用户态驱动 ABI — 内核与用户态共享的 syscall 号、子命令与线缆结构.
//!
//! 对应内核入口 `functions::egdf::user_driver::egdf_driver_syscall`。所有
//! 常量只在本次定义，内核与 userlib 均引用本模块，禁止在两侧各写一份。

/// `egdf_driver` 私有 syscall 号。
///
/// 属于 Edgine 私有高位段，不是 Linux 公开 syscall：`PRIVATE_BASE + 885`。
pub const EG_EGDF_DRIVER: u64 = crate::linux_syscall::PRIVATE_BASE + 885;

/// 子命令：可接管节点数量。
pub const EGDF_DRIVER_COUNT: u64 = 0;
/// 子命令：按序号取节点 id。
pub const EGDF_DRIVER_NODE_AT: u64 = 1;
/// 子命令：绑定当前进程到节点。
pub const EGDF_DRIVER_BIND: u64 = 2;
/// 子命令：解绑并卸载节点映射。
pub const EGDF_DRIVER_UNBIND: u64 = 3;
/// 子命令：映射节点 MMIO，返回用户 VA。
pub const EGDF_DRIVER_MAP: u64 = 4;
/// 子命令：解除节点 MMIO。
pub const EGDF_DRIVER_UNMAP: u64 = 5;
/// 子命令：查询节点信息。
pub const EGDF_DRIVER_INFO: u64 = 6;
/// 子命令：确认 IRQ 已处理并解屏蔽。
pub const EGDF_DRIVER_IRQ_ACK: u64 = 7;

/// `device_id` 未知时的哨兵值。
pub const EGDF_INFO_DEVICE_NONE: u32 = u32::MAX;

/// 节点允许用户态驱动接管。
pub const EGDF_INFO_FLAG_CAPABLE: u32 = 1 << 0;
/// 节点已被某进程绑定。
pub const EGDF_INFO_FLAG_BOUND: u32 = 1 << 1;
/// 节点已有用户态 MMIO 映射。
pub const EGDF_INFO_FLAG_MAPPED: u32 = 1 << 2;
/// IRQ 线已屏蔽，等待用户态 ACK。
pub const EGDF_INFO_FLAG_IRQ_MASKED: u32 = 1 << 3;
/// IRQ 已排队等待 softirq 投递。
pub const EGDF_INFO_FLAG_IRQ_PENDING: u32 = 1 << 4;

/// 用户态驱动节点信息（`EGDF_DRIVER_INFO` 输出布局，64 字节）。
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct EgdfDriverInfo {
    /// 设备树节点 id。
    pub node_id: u32,
    /// EGDF 设备 id（`EGDF_INFO_DEVICE_NONE` 表示未关联）。
    pub device_id: u32,
    /// 协议类别（0=block, 1=char, 2=net, 3=input, 4=bus, 5=other）。
    pub proto: u32,
    /// 设备状态（0=uninit, 1=probing, 2=ready, 3=failed, 4=removed）。
    pub state: u32,
    /// 中断线（`0xFF` 表示无）。
    pub irq: u32,
    /// 标志位，`EGDF_INFO_FLAG_*` 的按位或。
    pub flags: u32,
    /// MMIO 物理基址（无则 0）。
    pub mmio_base: u64,
    /// MMIO 窗口大小（无则 0）。
    pub mmio_size: u64,
    /// 用户态映射 VA（未映射则 0）。
    pub user_map: u64,
    /// 用户态映射大小（未映射则 0）。
    pub user_map_size: u64,
    /// IRQ 到达序号（无 IRQ 时为 0）；信号会合并，但序号不丢。
    pub irq_seq: u32,
    /// 保留字段，必须为 0。
    pub reserved: u32,
}

/// `EgdfDriverInfo` 的线缆大小（字节）。
pub const EGDF_DRIVER_INFO_SIZE: usize = 64;
