//! Edgine 安装器公共模块。
//!
//! 安装流程拆分为：控制台交互、载荷清单、磁盘探测、预检/部署、配置和流程编排。
//! 每个阶段返回明确错误；任何破坏性操作之前先完成介质预检与用户确认。

#![no_std]

pub mod boot;
pub mod console;
pub mod crc32;
pub mod disk;
pub mod error;
pub mod flow;
pub mod fsutil;
pub mod manifest;
