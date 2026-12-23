// SPDX-License-Identifier: MPL-2.0
//! functions/sgeg/storage — SGEG 私有存储子系统 (块设备 / 格式化 / 分区) safe 代理

#![deny(unsafe_code)]

pub mod disk;
pub mod esp;
