#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植核心实例 API.
//!
//! [`Egfs`] 持有独立的 [`EgfsData`] 状态, 通过注入的 [`EgfsBlockDevice`] 完成格式化与挂载,
//! 不读取全局单例、不扫描 Edgine 块设备表. Edgine VFS 适配器仍保留 `get_egfs()` 兼容入口.

use super::egfs_data::EgfsData;
use super::portable::block::EgfsBlockDevice;
use super::portable::error::EgfsError;
use crate::functions::fs::KernelError;
use alloc::sync::Arc;

/// EGFS 文件系统核心实例.
pub struct Egfs {
    data: EgfsData,
}

impl Egfs {
    /// 在空白块设备上格式化并挂载新实例.
    ///
    /// # Errors
    /// 设备容量为 0 时返回 [`EgfsError::NoDevice`]; 写 uberblock 失败返回 [`EgfsError::Io`].
    pub fn format(device: Arc<dyn EgfsBlockDevice>) -> Result<Self, EgfsError> {
        if device.sector_count() == 0 {
            return Err(EgfsError::NoDevice);
        }
        let data = EgfsData::new();
        if data.format_with_device(device) {
            Ok(Self { data })
        } else {
            Err(EgfsError::Io)
        }
    }

    /// 从已有有效 uberblock 的块设备挂载实例.
    ///
    /// # Errors
    /// 设备容量为 0 时返回 [`EgfsError::NoDevice`]; 无有效 uberblock 时返回 [`EgfsError::NotFound`].
    pub fn open(device: Arc<dyn EgfsBlockDevice>) -> Result<Self, EgfsError> {
        if device.sector_count() == 0 {
            return Err(EgfsError::NoDevice);
        }
        let data = EgfsData::new();
        if data.mount_with_device(device) {
            Ok(Self { data })
        } else {
            Err(EgfsError::NotFound)
        }
    }

    /// 访问底层实例状态 (兼容现有调用面).
    pub fn data(&self) -> &EgfsData {
        &self.data
    }

    /// 从已有核心状态构造实例, 供 Edgine 服务适配器内置单例使用.
    pub(crate) fn from_data(data: EgfsData) -> Self {
        Self { data }
    }

    /// 以 `flags` 打开/创建路径, 返回非负描述符编号.
    ///
    /// # Errors
    /// 路径不存在、权限不足、描述符表满等时返回对应 [`EgfsError`].
    pub fn open_file(&self, path: &str, flags: u32, pwm: u64) -> Result<u32, EgfsError> {
        match self.data.open(path, flags, pwm) {
            Ok(fd) => u32::try_from(fd).map_err(|_| EgfsError::Other(-22)),
            Err(err) => Err(map_kernel_error(err)),
        }
    }

    /// 从描述符当前偏移读取, 返回实际读取字节数.
    ///
    /// # Errors
    /// 描述符无效、路径不存在或底层读取失败时返回对应 [`EgfsError`].
    pub fn read_file(&self, fd: u32, buf: &mut [u8], count: u32) -> Result<u32, EgfsError> {
        let rc = self.data.read(fd, buf, count);
        if rc < 0 {
            Err(rc_to_error(rc))
        } else {
            u32::try_from(rc).map_err(|_| EgfsError::Other(-22))
        }
    }

    /// 向描述符当前偏移写入, 返回实际写入字节数.
    ///
    /// # Errors
    /// 描述符无效、空间不足或底层写入失败时返回对应 [`EgfsError`].
    pub fn write_file(&self, fd: u32, buf: &[u8], count: u32) -> Result<u32, EgfsError> {
        let rc = self.data.write(fd, buf, count);
        if rc < 0 {
            Err(rc_to_error(rc))
        } else {
            u32::try_from(rc).map_err(|_| EgfsError::Other(-22))
        }
    }

    /// 调整文件描述符当前偏移 (`whence`: 0=SET, 1=CUR, 2=END), 返回新偏移.
    ///
    /// # Errors
    /// 描述符或 `whence` 无效、或对象不存在时返回对应 [`EgfsError`].
    pub fn seek_file(&self, fd: u32, offset: i64, whence: u32) -> Result<u64, EgfsError> {
        let rc = self.data.seek(fd, offset, whence);
        if rc < 0 {
            return Err(match i32::try_from(rc) {
                Ok(code) => rc_to_error(code),
                Err(_) => EgfsError::InvalidArgument,
            });
        }
        u64::try_from(rc).map_err(|_| EgfsError::InvalidArgument)
    }

    /// 关闭描述符.
    ///
    /// # Errors
    /// 描述符无效时返回 [`EgfsError::InvalidArgument`].
    pub fn close_file(&self, fd: u32) -> Result<(), EgfsError> {
        let rc = self.data.close(fd);
        if rc == 0 {
            Ok(())
        } else {
            Err(rc_to_error(rc))
        }
    }

    /// 创建目录.
    ///
    /// # Errors
    /// 路径已存在、非目录或空间不足时返回对应 [`EgfsError`].
    pub fn mkdir(&self, path: &str, pwm: u64) -> Result<(), EgfsError> {
        let rc = self.data.mkdir(path, pwm);
        if rc == 0 {
            Ok(())
        } else {
            Err(rc_to_error(rc))
        }
    }

    /// 把元数据与 uberblock 同步落盘.
    ///
    /// # Errors
    /// 序列化或底层写入失败时返回 [`EgfsError::Io`].
    pub fn sync(&self) -> Result<(), EgfsError> {
        let rc = self.data.sync();
        if rc == 0 {
            Ok(())
        } else {
            Err(rc_to_error(rc))
        }
    }
}

fn rc_to_error(rc: i32) -> EgfsError {
    if rc < 0 {
        map_kernel_error(KernelError::from_i32(-rc))
    } else {
        EgfsError::Io
    }
}

fn map_kernel_error(err: KernelError) -> EgfsError {
    match err {
        KernelError::PermissionDenied => EgfsError::PermissionDenied,
        KernelError::Io => EgfsError::Io,
        KernelError::FileNotFound => EgfsError::NotFound,
        KernelError::BadFd => EgfsError::BadFd,
        KernelError::NoMemory | KernelError::NoSpace => EgfsError::NoMemory,
        KernelError::NoDevice => EgfsError::NoDevice,
        KernelError::InvalidArgument => EgfsError::InvalidArgument,
        KernelError::NotSupported => EgfsError::NotSupported,
        KernelError::AlreadyExists => EgfsError::AlreadyExists,
        KernelError::NotEmpty => EgfsError::NotEmpty,
        KernelError::Busy => EgfsError::Busy,
        KernelError::NotADirectory => EgfsError::NotDirectory,
        KernelError::IsDirectory => EgfsError::IsDirectory,
        KernelError::ProcessFileLimit => EgfsError::TooManyOpenFiles,
        _ => EgfsError::Other(err.as_i32()),
    }
}
