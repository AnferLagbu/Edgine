#![deny(unsafe_code)]
//! EGFS 盘上格式与元数据: 数据集、元数据头、ZAP 与 ZIL.

/// 数据集的属性、状态与生命周期管理.
pub mod dataset;
/// 元数据头部 v2 格式、版本与特性位.
pub mod meta_lazy;
/// 元数据头部 v2 格式、版本与特性位.
pub mod metadata;
/// ZFS 属性处理器 (ZAP): 键值属性存储.
pub mod zap;
/// 写意图日志 (ZIL): 记录与重放.
pub mod zil;
/// ZIL 的 WAL 磁盘持久化层.
pub mod zil_persist;
