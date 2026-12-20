#![deny(unsafe_code)]
//! EGFS 核心运行时: 实例入口、数据状态、inode 与数据管理单元.

/// DMU: 对象集、对象类型与块读写.
pub mod dmu;
/// 可移植核心实例 API (`Egfs::open/format`).
pub mod egfs_core;
/// 文件描述符、打开模式与文件数据读写.
pub mod egfs_data;
/// inode 元数据: 属性与数据块引用.
pub mod egfs_inode;
/// 模块入口: 文件系统实例的挂载与统一访问.
pub mod entry;
