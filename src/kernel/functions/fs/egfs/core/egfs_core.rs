#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植核心实例 API.
//!
//! [`Egfs`] 持有独立的 [`EgfsData`] 状态, 通过注入的 [`EgfsBlockDevice`] 完成格式化与挂载,
//! 不读取全局单例、不扫描 Edgine 块设备表. Edgine VFS 适配器仍保留 `get_egfs()` 兼容入口.

use crate::functions::fs::KernelError;
use crate::functions::fs::egfs::budget::{EgfsBudget, EgfsResourceStats};
use crate::functions::fs::egfs::egfs_data::EgfsData;
use crate::functions::fs::egfs::portable::block::EgfsBlockDevice;
use crate::functions::fs::egfs::portable::error::EgfsError;
use crate::functions::fs::egfs::scrub::{EgfsFsckReport, EgfsScrubReport};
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
        Self::format_with_budget(device, EgfsBudget::default())
    }

    /// 使用显式资源预算在空白块设备上格式化并挂载新实例.
    ///
    /// # Errors
    /// 设备容量为 0 时返回 [`EgfsError::NoDevice`]; 写 uberblock 失败返回 [`EgfsError::Io`].
    pub fn format_with_budget(
        device: Arc<dyn EgfsBlockDevice>,
        budget: EgfsBudget,
    ) -> Result<Self, EgfsError> {
        if device.sector_count() == 0 {
            return Err(EgfsError::NoDevice);
        }
        let data = EgfsData::new_with_budget(budget);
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
        Self::open_with_budget(device, EgfsBudget::default())
    }

    /// 使用显式资源预算挂载已有块设备.
    ///
    /// # Errors
    /// 设备容量为 0 时返回 [`EgfsError::NoDevice`]; 无有效 uberblock 时返回 [`EgfsError::NotFound`].
    pub fn open_with_budget(
        device: Arc<dyn EgfsBlockDevice>,
        budget: EgfsBudget,
    ) -> Result<Self, EgfsError> {
        if device.sector_count() == 0 {
            return Err(EgfsError::NoDevice);
        }
        let data = EgfsData::new_with_budget(budget);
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

    /// 返回当前资源预算配置.
    #[must_use]
    pub fn budget(&self) -> EgfsBudget {
        self.data.budget()
    }

    /// 更新运行中实例的资源预算.
    pub fn set_budget(&self, budget: EgfsBudget) {
        self.data.set_budget(budget);
    }

    /// 采集当前资源占用与生效预算.
    #[must_use]
    pub fn resource_stats(&self) -> EgfsResourceStats {
        self.data.resource_stats()
    }

    /// 内存压力入口: 为即将写入的 `need_bytes` 腾出 ARC 空间.
    pub fn shrink_arc(&self, need_bytes: usize) -> u64 {
        self.data.shrink_arc(need_bytes)
    }

    /// 内存压力入口: 将 ARC 收缩到低水位.
    pub fn shrink_arc_to_low_watermark(&self) -> u64 {
        self.data.shrink_arc_to_low_watermark()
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

    /// 截断或扩展文件到 `new_size` 字节.
    ///
    /// # Errors
    /// 路径不存在、目标不是普通文件、只读挂载或落盘失败时返回对应 [`EgfsError`].
    pub fn truncate_file(&self, path: &str, new_size: u64) -> Result<(), EgfsError> {
        let rc = self.data.truncate(path, new_size);
        (rc == 0).then_some(()).ok_or_else(|| rc_to_error(rc))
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

    /// 当前盘上元数据格式版本 (0=未格式化, 1=HVM1, 2=HVM2).
    #[must_use]
    pub fn format_version(&self) -> u32 {
        self.data.format_version()
    }

    /// 当前挂载是否只读.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.data.is_read_only()
    }

    /// 是否为旧版 v1 只读挂载.
    #[must_use]
    pub fn is_legacy_v1(&self) -> bool {
        self.data.is_legacy_v1()
    }

    /// 扫描当前池可达块树并返回 scrub 报告.
    #[must_use]
    pub fn scrub(&self) -> EgfsScrubReport {
        self.data.scrub_disk()
    }

    /// 执行在线一致性检查并返回 fsck 报告.
    #[must_use]
    pub fn fsck(&self) -> EgfsFsckReport {
        self.data.fsck_disk()
    }

    /// 修复可在线恢复的引用不一致并落盘 (悬挂目录项/xattr、孤儿对象、链接计数与快照引用).
    ///
    /// # Errors
    /// 未挂载、只读挂载或修复后同步落盘失败时返回对应错误.
    pub fn repair(&self) -> Result<(), EgfsError> {
        let rc = self.data.repair_disk();
        if rc == 0 {
            Ok(())
        } else {
            Err(rc_to_error(rc))
        }
    }

    /// 创建快照并返回快照 ID.
    ///
    /// # Errors
    /// 未初始化/只读/重名/表满或落盘失败时返回对应错误.
    pub fn snapshot_create(&self, name: &str) -> Result<u64, EgfsError> {
        let rc = self.data.snapshot_create(name);
        if rc < 0 {
            return Err(rc_to_error(rc));
        }
        u64::try_from(rc).map_err(|_| EgfsError::InvalidArgument)
    }

    /// 销毁快照.
    ///
    /// # Errors
    /// 快照不存在、被克隆引用或落盘失败时返回对应错误.
    pub fn snapshot_destroy(&self, snap_id: u64) -> Result<(), EgfsError> {
        let rc = self.data.snapshot_destroy(snap_id);
        (rc == 0).then_some(()).ok_or_else(|| rc_to_error(rc))
    }

    /// 回滚到指定快照.
    ///
    /// # Errors
    /// 存在可写句柄、快照缺失或元数据恢复失败时返回对应错误.
    pub fn snapshot_rollback(&self, snap_id: u64) -> Result<(), EgfsError> {
        let rc = self.data.snapshot_rollback(snap_id);
        (rc == 0).then_some(()).ok_or_else(|| rc_to_error(rc))
    }

    /// 从快照创建克隆数据集, 返回新数据集编号.
    ///
    /// # Errors
    /// 快照不存在、名称重复或落盘失败时返回对应错误.
    pub fn clone_create(&self, snap_id: u64, name: &str) -> Result<u64, EgfsError> {
        let rc = self.data.clone_create(snap_id, name);
        if rc < 0 {
            return Err(rc_to_error(rc));
        }
        u64::try_from(rc).map_err(|_| EgfsError::InvalidArgument)
    }

    /// 设置扩展属性 (真实值存储, 名字上限 255B、值上限 64 KiB).
    ///
    /// # Errors
    /// 只读挂载、名字非法、值超限或目标不存在时返回对应错误.
    pub fn set_xattr(&self, path: &str, name: &str, value: &[u8]) -> Result<(), EgfsError> {
        let rc = self.data.setxattr(path, name, value, 0);
        (rc == 0).then_some(()).ok_or_else(|| rc_to_error(rc))
    }

    /// 读取扩展属性; 缓冲不足返回 `Other(-34)` (ERANGE).
    ///
    /// # Errors
    /// 属性不存在、名字非法或缓冲不足时返回对应错误.
    pub fn get_xattr(&self, path: &str, name: &str, buf: &mut [u8]) -> Result<usize, EgfsError> {
        let rc = self.data.getxattr(path, name, buf, 0);
        if rc < 0 {
            return Err(rc_to_error(rc));
        }
        usize::try_from(rc).map_err(|_| EgfsError::InvalidArgument)
    }

    /// 列出扩展属性名 (NUL 分隔); 缓冲不足返回 `Other(-34)` (ERANGE).
    ///
    /// # Errors
    /// 目标不存在或缓冲不足时返回对应错误.
    pub fn list_xattr(&self, path: &str, buf: &mut [u8]) -> Result<usize, EgfsError> {
        let rc = self.data.listxattr(path, buf, 0);
        if rc < 0 {
            return Err(rc_to_error(rc));
        }
        usize::try_from(rc).map_err(|_| EgfsError::InvalidArgument)
    }

    /// 删除扩展属性.
    ///
    /// # Errors
    /// 只读挂载、名字非法或属性不存在时返回对应错误.
    pub fn remove_xattr(&self, path: &str, name: &str) -> Result<(), EgfsError> {
        let rc = self.data.removexattr(path, name, 0);
        (rc == 0).then_some(()).ok_or_else(|| rc_to_error(rc))
    }
}

fn rc_to_error(rc: i32) -> EgfsError {
    if rc < 0 {
        match KernelError::from_i32(-rc) {
            KernelError::Other(code) => EgfsError::Other(-code),
            err => map_kernel_error(err),
        }
    } else {
        EgfsError::Io
    }
}

fn map_kernel_error(err: KernelError) -> EgfsError {
    match err {
        KernelError::PermissionDenied => EgfsError::PermissionDenied,
        KernelError::ReadOnlyFilesystem => EgfsError::ReadOnly,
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
