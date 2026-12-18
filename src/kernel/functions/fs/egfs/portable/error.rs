#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植错误类型.
//!
//! 核心只使用本文件的 OS 无关错误; Edgine `KernelError` 与 Linux errno 的映射留在各适配器.

/// EGFS 核心错误.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EgfsError {
    /// 参数无效.
    InvalidArgument,
    /// 设备不存在或容量为 0.
    NoDevice,
    /// 目标不存在.
    NotFound,
    /// 目标已存在.
    AlreadyExists,
    /// 目标不是目录.
    NotDirectory,
    /// 目标是目录.
    IsDirectory,
    /// 目录非空.
    NotEmpty,
    /// 权限不足.
    PermissionDenied,
    /// 文件系统只读.
    ReadOnly,
    /// 文件描述符无效.
    BadFd,
    /// 已无可用描述符.
    TooManyOpenFiles,
    /// 操作不受支持.
    NotSupported,
    /// 底层 I/O 失败或数据损坏.
    Io,
    /// 没有可用内存.
    NoMemory,
    /// 设备或资源忙.
    Busy,
    /// 其他内核错误 (负 errno).
    Other(i32),
}

impl EgfsError {
    /// 映射为负 errno, 供适配器统一返回.
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::PermissionDenied => -1,
            Self::ReadOnly => -30,
            Self::NotFound => -2,
            Self::Io => -5,
            Self::BadFd => -9,
            Self::NoMemory => -12,
            Self::Busy => -16,
            Self::AlreadyExists => -17,
            Self::NoDevice => -19,
            Self::NotDirectory => -20,
            Self::IsDirectory => -21,
            Self::InvalidArgument => -22,
            Self::TooManyOpenFiles => -23,
            Self::NotEmpty => -39,
            Self::NotSupported => -95,
            Self::Other(code) => code,
        }
    }
}
