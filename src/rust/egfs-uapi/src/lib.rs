//! EGFS 控制面 UAPI（Linux/Edgine 共享）.
//!
//! 本 crate 是 EGFS 快照控制面的单一权威定义：ioctl 请求号、请求/响应结构
//! 布局与版本号。内核（Edgine VFS 与后续 Linux FUSE 适配器）和用户态
//! （userlib / eash CLI）共用同一份定义，避免两侧 ABI 漂移。
//!
//! 约定：
//! - 所有控制面结构均以 `version` 开头，当前值为 [`EGFS_UAPI_VERSION`]；
//! - 所有请求均以目录 fd 为目标，非目录 fd 由适配器返回 `ENOTDIR`；
//! - 请求号采用 Linux ioctl 的 `_IOC` 位域编码；`x86_64` 与 `aarch64` 共用
//!   asm-generic 布局，故双架构数值一致；
//! - 结构字段为定长整数与小端无关的字节数组，C 头
//!   `include/egfs_uapi.h` 与本文件逐字段对应。
//!
//! 本 crate 为纯常量与 `repr(C)` 数据布局定义，无 `unsafe`、无 `alloc`、无依赖。

#![no_std]
#![deny(missing_docs)]

/// 当前 UAPI 版本号.
pub const EGFS_UAPI_VERSION: u32 = 1;

/// 快照名最大字节数（含结尾 NUL）.
pub const EGFS_SNAPSHOT_NAME_MAX: usize = 128;

/// 快照名有效最大字节数（不含结尾 NUL）.
pub const EGFS_SNAPSHOT_NAME_LEN_MAX: usize = EGFS_SNAPSHOT_NAME_MAX - 1;

/// ioctl 请求类型魔数（Linux `_IOC_TYPE`）.
pub const EGFS_IOC_TYPE: u8 = 0xE6;

const EGFS_IOC_TYPE_U32: u32 = 0xE6;

/// 快照信息标志：该快照由克隆产生.
pub const EGFS_SNAPSHOT_INFO_FLAG_CLONE: u32 = 1 << 0;
/// 快照信息标志：快照处于存活状态.
pub const EGFS_SNAPSHOT_INFO_FLAG_LIVE: u32 = 1 << 1;

/// 快照状态：存活.
pub const EGFS_SNAPSHOT_STATE_LIVE: u32 = 0;
/// 快照状态：正在删除.
pub const EGFS_SNAPSHOT_STATE_DELETING: u32 = 1;

// Linux `_IOC` 位域（asm-generic，与架构无关）.
const IOC_NRBITS: u32 = 8;
const IOC_TYPEBITS: u32 = 8;
const IOC_SIZEBITS: u32 = 14;
const IOC_NRSHIFT: u32 = 0;
const IOC_TYPESHIFT: u32 = IOC_NRSHIFT + IOC_NRBITS;
const IOC_SIZESHIFT: u32 = IOC_TYPESHIFT + IOC_TYPEBITS;
const IOC_DIRSHIFT: u32 = IOC_SIZESHIFT + IOC_SIZEBITS;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

/// 计算 Linux `_IOC(dir, type, nr, size)` 编码（const 版本）.
///
/// `size` 为结构字节数（调用方传入已核对的定长常量；host 测试再断言其与
/// `size_of` 一致）。
#[must_use]
pub const fn ioc(dir: u32, ty: u32, nr: u32, size: u32) -> u32 {
    (dir << IOC_DIRSHIFT) | (ty << IOC_TYPESHIFT) | (nr << IOC_NRSHIFT) | (size << IOC_SIZESHIFT)
}

/// 快照创建请求/响应（`EGFS_IOC_SNAPSHOT_CREATE`）.
///
/// 输入：`name` 为 NUL 结尾快照名；输出：`snap_id` 为新快照编号。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgfsSnapshotCreate {
    /// UAPI 版本，必须等于 [`EGFS_UAPI_VERSION`].
    pub version: u32,
    /// 保留标志，必须为 0.
    pub flags: u32,
    /// NUL 结尾快照名（最长 127 字节）.
    pub name: [u8; EGFS_SNAPSHOT_NAME_MAX],
    /// 输出：新创建的快照编号.
    pub snap_id: u64,
}

/// 快照销毁请求（`EGFS_IOC_SNAPSHOT_DESTROY`）.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgfsSnapshotDestroy {
    /// UAPI 版本，必须等于 [`EGFS_UAPI_VERSION`].
    pub version: u32,
    /// 保留标志，必须为 0.
    pub flags: u32,
    /// 目标快照编号.
    pub snap_id: u64,
}

/// 快照回滚请求（`EGFS_IOC_SNAPSHOT_ROLLBACK`）.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgfsSnapshotRollback {
    /// UAPI 版本，必须等于 [`EGFS_UAPI_VERSION`].
    pub version: u32,
    /// 保留标志，必须为 0.
    pub flags: u32,
    /// 目标快照编号.
    pub snap_id: u64,
}

/// 快照克隆请求/响应（`EGFS_IOC_SNAPSHOT_CLONE`）.
///
/// 输入：`snap_id` 为源快照编号，`name` 为新克隆数据集名；
/// 输出：`dataset_id` 为新数据集编号。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgfsSnapshotClone {
    /// UAPI 版本，必须等于 [`EGFS_UAPI_VERSION`].
    pub version: u32,
    /// 保留标志，必须为 0.
    pub flags: u32,
    /// 源快照编号.
    pub snap_id: u64,
    /// NUL 结尾克隆名（最长 127 字节）.
    pub name: [u8; EGFS_SNAPSHOT_NAME_MAX],
    /// 输出：新克隆数据集编号.
    pub dataset_id: u64,
}

/// 单条快照信息（用于 `EGFS_IOC_SNAPSHOT_LIST` 输出数组）.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgfsSnapshotInfo {
    /// 快照编号.
    pub snap_id: u64,
    /// 所属数据集编号.
    pub ds_id: u64,
    /// 创建快照时的事务组号.
    pub birth_txg: u64,
    /// 快照时数据集已用空间（字节）.
    pub used_space: u64,
    /// 引用计数（克隆会增加）.
    pub ref_count: u64,
    /// 克隆来源快照编号；非克隆为 0.
    pub origin_snap: u64,
    /// NUL 结尾快照名.
    pub name: [u8; EGFS_SNAPSHOT_NAME_MAX],
    /// 标志位，见 [`EGFS_SNAPSHOT_INFO_FLAG_CLONE`] /
    /// [`EGFS_SNAPSHOT_INFO_FLAG_LIVE`].
    pub flags: u32,
    /// 状态，见 [`EGFS_SNAPSHOT_STATE_LIVE`] / [`EGFS_SNAPSHOT_STATE_DELETING`].
    pub state: u32,
    /// 保留字段，必须为 0.
    pub reserved: [u32; 2],
}

/// 快照列表请求/响应（`EGFS_IOC_SNAPSHOT_LIST`）.
///
/// 输入：`count` 为 `entries` 数组容量，`entries` 指向用户态
/// [`EgfsSnapshotInfo`] 数组；输出：`count` 为实际写入条数，`total` 为当前
/// 存活快照总数（可能大于容量）。
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EgfsSnapshotList {
    /// UAPI 版本，必须等于 [`EGFS_UAPI_VERSION`].
    pub version: u32,
    /// 保留标志，必须为 0.
    pub flags: u32,
    /// 输入：数组容量；输出：实际写入条数.
    pub count: u32,
    /// 输出：存活快照总数.
    pub total: u32,
    /// 用户态 [`EgfsSnapshotInfo`] 数组地址.
    pub entries: u64,
}

/// `EGFS_IOC_SNAPSHOT_CREATE`: 创建快照.
pub const EGFS_IOC_SNAPSHOT_CREATE: u32 = ioc(IOC_READ | IOC_WRITE, EGFS_IOC_TYPE_U32, 0x01, 144);

/// `EGFS_IOC_SNAPSHOT_DESTROY`: 销毁快照.
pub const EGFS_IOC_SNAPSHOT_DESTROY: u32 = ioc(IOC_WRITE, EGFS_IOC_TYPE_U32, 0x02, 16);

/// `EGFS_IOC_SNAPSHOT_ROLLBACK`: 回滚到快照.
pub const EGFS_IOC_SNAPSHOT_ROLLBACK: u32 = ioc(IOC_WRITE, EGFS_IOC_TYPE_U32, 0x03, 16);

/// `EGFS_IOC_SNAPSHOT_CLONE`: 从快照创建克隆数据集.
pub const EGFS_IOC_SNAPSHOT_CLONE: u32 = ioc(IOC_READ | IOC_WRITE, EGFS_IOC_TYPE_U32, 0x04, 152);

/// `EGFS_IOC_SNAPSHOT_LIST`: 枚举存活快照.
pub const EGFS_IOC_SNAPSHOT_LIST: u32 = ioc(IOC_READ | IOC_WRITE, EGFS_IOC_TYPE_U32, 0x05, 24);

/// 判断请求号是否属于 EGFS 快照控制面.
#[must_use]
pub const fn is_egfs_snapshot_ioctl(cmd: u32) -> bool {
    matches!(
        cmd,
        EGFS_IOC_SNAPSHOT_CREATE
            | EGFS_IOC_SNAPSHOT_DESTROY
            | EGFS_IOC_SNAPSHOT_ROLLBACK
            | EGFS_IOC_SNAPSHOT_CLONE
            | EGFS_IOC_SNAPSHOT_LIST
    )
}
