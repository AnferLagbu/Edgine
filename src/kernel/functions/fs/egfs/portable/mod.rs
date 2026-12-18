#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植层: 只依赖 core/alloc 的块设备、错误与锁约定.

/// 可移植块设备接口与 errno 约定.
pub mod block;
/// OS 无关的错误类型.
pub mod error;
/// 文件镜像块设备 (仅 host 测试/用户态适配).
#[cfg(any(test, feature = "host-test"))]
pub mod file;
/// 可移植锁抽象.
pub mod lock;
/// 内存块设备.
pub mod mem;
