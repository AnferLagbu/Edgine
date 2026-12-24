//! 安装器统一错误类型与稳定退出码。

/// 安装失败原因；面向控制台输出，不携带动态字符串。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InstallError {
    /// 载荷清单不存在、格式非法或超出容量。
    Manifest,
    /// 安装介质载荷大小或校验和不匹配。
    PayloadCorrupt,
    /// 缺少目标 ESP 所需引导载荷。
    BootPayloadMissing,
    /// 没有满足容量要求的候选磁盘。
    NoDisk,
    /// 自动安装模式未通过 `edgine.install.disk=<id>` 指定目标磁盘。
    AutoDiskMissing,
    /// 用户取消操作。
    Cancelled,
    /// 写分区表失败。
    Partition(i64),
    /// 格式化 FAT ESP 失败。
    FatFormat(i64),
    /// 格式化 EGFS 目标分区失败。
    FormatEgfs(i64),
    /// 写入 ESP 引导载荷失败。
    BootInstall(i64),
    /// 挂载目标 EGFS 失败。
    Mount,
    /// 卸载目标 EGFS 失败。
    Unmount,
    /// 目标根文件或目录写入失败。
    Deploy(i64),
    /// 系统配置文件写入失败。
    Config,
    /// 完成标记写入失败。
    Finalize,
}

impl InstallError {
    /// 返回适合控制台展示的短说明。
    #[must_use]
    pub const fn message(self) -> &'static str {
        match self {
            Self::Manifest => "payload manifest is missing or invalid",
            Self::PayloadCorrupt => "install payload failed integrity check",
            Self::BootPayloadMissing => "install media is missing target boot assets",
            Self::NoDisk => "no eligible target disk found",
            Self::AutoDiskMissing => "unattended mode requires edgine.install.disk=<id>",
            Self::Cancelled => "installation cancelled by user",
            Self::Partition(_) => "failed to write partition table",
            Self::FatFormat(_) => "failed to format EFI system partition",
            Self::FormatEgfs(_) => "failed to format target filesystem",
            Self::BootInstall(_) => "failed to install boot files onto ESP",
            Self::Mount => "failed to mount target filesystem",
            Self::Unmount => "failed to unmount target filesystem",
            Self::Deploy(_) => "failed to deploy target root files",
            Self::Config => "failed to write target configuration",
            Self::Finalize => "failed to finalize installation",
        }
    }

    /// 返回需要附带打印的底层错误码（没有则为 `None`）。
    #[must_use]
    pub const fn code(self) -> Option<i64> {
        match self {
            Self::Partition(c)
            | Self::FatFormat(c)
            | Self::FormatEgfs(c)
            | Self::BootInstall(c)
            | Self::Deploy(c) => Some(c),
            _ => None,
        }
    }
}

/// 安装器结果类型。
pub type Result<T> = core::result::Result<T, InstallError>;
