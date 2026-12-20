#![deny(unsafe_code)]
//! EGFS 宿主适配层: Edgine 服务单例与块设备适配器.

/// Edgine 服务适配器: 单例、磁盘扫描、热插拔与 `FileSystem` 实现.
pub mod egfs_service;
/// Edgine 块设备适配器.
pub mod kernel_device;
