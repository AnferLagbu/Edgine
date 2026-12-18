#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植层: 只依赖 core/alloc 的块设备与错误约定.

/// 可移植块设备接口与 errno 约定.
pub mod block;
