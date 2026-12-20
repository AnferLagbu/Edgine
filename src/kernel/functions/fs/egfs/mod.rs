#![deny(unsafe_code)]
//! `EGFS` (Edgine File System) — functions 层完整实现
//!
//! 从 privileged 层迁移而来 (E6-6 阶段 2).
//! 所有业务逻辑在此; ARC 缓存经 `Arc<[u8]>` 共享句柄访问, privileged 侧无残留适配层.
//!
//! 目录按职责分层: `core/` 核心运行时, `storage/` 存储池与资源管理,
//! `format/` 盘上格式与元数据, `features/` 高级功能与维护入口,
//! `adapter/` Edgine 宿主适配, `portable/` OS 无关块设备接口.
//! 顶层 `pub use` 保留既有 `functions::fs::egfs::<module>` 导入路径.

/// Edgine 宿主适配层.
pub mod adapter;
/// 核心运行时.
pub mod core;
/// 高级功能与维护入口.
pub mod features;
/// 盘上格式与元数据.
pub mod format;
/// 可移植层: 块设备接口与 OS 无关约定.
pub mod portable;
/// 存储池与资源管理.
pub mod storage;

pub use adapter::{egfs_service, kernel_device};
pub use core::{dmu, egfs_core, egfs_data, egfs_inode, entry};
pub use features::{scrub, snapshot, uapi};
pub use format::{dataset, meta_lazy, metadata, zap, zil, zil_persist};
pub use storage::{
    arc, arc_trait, block_tree, bp, budget, checksum, compress, dedup, dva, metaslab, raidz, spa,
    spacemap, txg, vdev,
};
