#![deny(unsafe_code)]
//! EGFS 高级功能与维护入口: 快照、scrub 与控制面 ioctl.

/// 块树完整性校验与 scrub/fsck 报告.
pub mod scrub;
/// 快照的创建、查询与销毁.
pub mod snapshot;
/// 快照控制面 ioctl 分发（共享 UAPI → 核心快照方法）.
pub mod uapi;
