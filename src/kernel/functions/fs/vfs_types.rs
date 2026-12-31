//! VFS 公共类型 — functions 层完整定义
//!
//! ## 阶段 4b 迁移记录 (VFS 完整下沉 · DECISION-W)
//!
//! VFS 类型定义 (常量/枚举/结构体/FileSystem trait/OpenFile) 按"VFS 完整
//! 下沉 functions"决策从 `privileged::fs::vfs` 迁入本文件. 0 语义变更,
//! `KernelError` 引用保持 `privileged::error::KernelError` 不变.
//! `VfsFileType` 为纯 POD 数据, 保留于 privileged `types_pod`,
//! 本文件 re-export 保持路径兼容.
//!
//! ## 说明
//!
//! - Inode trait 定义于 `super::inode`, 本文件引用之.
//! - 各文件系统 (ramfs/egfs/ext2/exfat/...) 在本模块树内实现本 trait.

#![deny(missing_docs)]

/// 路径缓冲区最大字节数 (含结尾 NUL)
pub const VFS_MAX_PATH: usize = 128;
/// 单个目录项名称最大字节数 (含结尾 NUL)
pub const VFS_MAX_NAME: usize = 64;
/// 同时挂载的文件系统最大数量
pub const VFS_MAX_MOUNTS: usize = 8;
/// 文件系统注册表最大条目数 (注册的 FS 种类上限; 超限注册 fail-closed)
pub const FS_REGISTRY_MAX_ENTRIES: usize = 12;

/// 主体标识 (不透明) — 文件系统只透传与持久化, 解释权在判定方
///
/// 载体中立化 (T-3): 换 SGEG v2 时只换该类型的解释方, 文件系统的签名不动.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubjectId(u64);

impl SubjectId {
    /// 由原始凭证构造 (VFS 边界: syscall 层取得的身份字)
    #[must_use]
    pub const fn new(raw: u64) -> Self {
        Self(raw)
    }

    /// 取原始值 — 仅用于持久化与相等比较, 不得据此做策略决策 (判定归 `authorize`)
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

// 统一到 privileged::error (P0-2 迁回)
pub use crate::privileged::error::KernelError;

/// fs 层特有的类型别名 (向后兼容旧变体名)
pub type NotFound = crate::privileged::error::KernelError;
/// I/O 错误别名 (向后兼容旧变体名, 实际统一为 `KernelError`)
pub type IoError = crate::privileged::error::KernelError;
/// 内存不足错误别名 (向后兼容旧变体名, 实际统一为 `KernelError`)
pub type OutOfMemory = crate::privileged::error::KernelError;
/// 只读文件系统错误别名 (向后兼容旧变体名, 实际统一为 `KernelError`)
pub type ReadOnly = crate::privileged::error::KernelError;

// P-71: `impl KernelError { as_i32 }` 已归位 privileged/error.rs — KernelError 定义
// 在本 crate 之外, 此处再写 inherent impl 触发 E0116. 方法经上方的 re-export 可用.

// 统一到 privileged::error (阶段 4b: 定义迁回 privileged, 本处 re-export)
pub use crate::privileged::error::KernelResult;

/// syscall 返回值转换 — 把 `KernelResult` 折叠为 i32 错误码
pub trait IntoI32 {
    /// 转换为 syscall 返回码 (`0` = 成功, 负值 = 错误)
    fn as_i32(&self) -> i32;
}

impl IntoI32 for Result<(), KernelError> {
    fn as_i32(&self) -> i32 {
        match self {
            Ok(()) => 0,
            Err(e) => e.as_i32(),
        }
    }
}

// 阶段 4b: `VfsFileType` 抽留 privileged `types_pod`, 此处 re-export 保持路径兼容.
pub use crate::privileged::fs::vfs::types_pod::VfsFileType;

/// 权限位: 读
pub const VFS_PERM_R: u16 = 0x04;
/// 权限位: 写
pub const VFS_PERM_W: u16 = 0x02;
/// 权限位: 执行
pub const VFS_PERM_X: u16 = 0x01;

bitflags::bitflags! {
    /// 打开文件标志位 — VFS **内部编码**, 非 Linux `O_*` 数值。
    ///
    /// accmode 为独立位 (RDONLY/WRONLY/RDWR = 1/2/4), `CREAT`=0x0100, 与 Linux
    /// 的 2 位 accmode 字段 (0/1/2) 及 `O_CREAT`=0o100 不同。用户态 syscall 边界
    /// 由 `fs::open::linux_o_flags_to_vfs` 翻译; 内核内部调用方直接产出本编码。
    /// `TRUNC`/`APPEND`/`CLOEXEC` 恰与 Linux 同值, 其余位不得假设与 Linux 对齐。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct VfsOpenFlags: u32 {
        /// 只读打开
        const RDONLY = 0x0001;
        /// 只写打开
        const WRONLY = 0x0002;
        /// 读写打开
        const RDWR   = 0x0004;
        /// 文件不存在时创建
        const CREAT  = 0x0100;
        /// 打开时截断为空文件
        const TRUNC  = 0x0200;
        /// 写入追加到文件末尾
        const APPEND = 0x0400;
        /// fd 级 close-on-exec 标志 (对应 `O_CLOEXEC`, 与 Linux 数值一致);
        /// 由 `vfs_open_internal` 消费后从文件状态标志中剥离.
        const CLOEXEC = 0x0008_0000;
    }
}

/// `lseek` 偏移基准
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VfsSeekWhence {
    /// 以文件开头为基准
    Set,
    /// 以当前偏移为基准
    Cur,
    /// 以文件末尾为基准
    End,
}

impl VfsSeekWhence {
    /// 从 u32 构造 `VfsSeekWhence`
    ///
    /// 返回 `None` 表示非法值 (0-2 为合法值)
    #[must_use]
    pub fn from_u32(value: u32) -> Option<Self> {
        match value {
            0 => Some(Self::Set),
            1 => Some(Self::Cur),
            2 => Some(Self::End),
            _ => None,
        }
    }
}

/// 已注册文件系统类型标识
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsType {
    /// 内存文件系统
    RamFs,
    /// EGFS 文件系统
    Egfs,
    /// 设备文件系统
    DevFs,
    /// ext2 文件系统
    Ext2,
    /// exFAT 文件系统
    ExFat,
    /// 临时文件系统
    TmpFs,
    /// 叠加文件系统
    OverlayFs,
    /// procfs 伪文件系统
    ProcFs,
    /// cgroupfs 控制组层级伪文件系统
    CgroupFs,
    /// bpffs BPF 对象钉住伪文件系统
    BpfFs,
    /// 未知/未识别类型
    Unknown,
}

impl FsType {
    /// 由文件系统名称字符串解析类型 (未知名称映射为 `Unknown`)
    #[must_use]
    pub fn from_name(name: &str) -> Self {
        match name {
            "ramfs" => Self::RamFs,
            "egfs" => Self::Egfs,
            "devfs" => Self::DevFs,
            "ext2" => Self::Ext2,
            "exfat" => Self::ExFat,
            "tmpfs" => Self::TmpFs,
            "overlay" => Self::OverlayFs,
            "procfs" => Self::ProcFs,
            "cgroupfs" => Self::CgroupFs,
            "bpffs" => Self::BpfFs,
            _ => Self::Unknown,
        }
    }

    /// 回写文件系统名称字符串
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RamFs => "ramfs",
            Self::Egfs => "egfs",
            Self::DevFs => "devfs",
            Self::Ext2 => "ext2",
            Self::ExFat => "exfat",
            Self::TmpFs => "tmpfs",
            Self::OverlayFs => "overlay",
            Self::ProcFs => "procfs",
            Self::CgroupFs => "cgroupfs",
            Self::BpfFs => "bpffs",
            Self::Unknown => "unknown",
        }
    }

    /// 该类型是否无需块设备（Linux `/proc/filesystems` 的 `nodev` 标记）
    ///
    /// 内存/伪/叠加文件系统不需要块设备；EGFS、ext2、exFAT 依赖块设备。
    /// `Unknown` 按需要设备处理，避免把未识别后端误报成 `nodev`。
    #[must_use]
    pub fn is_nodev(self) -> bool {
        matches!(
            self,
            Self::RamFs
                | Self::DevFs
                | Self::TmpFs
                | Self::OverlayFs
                | Self::ProcFs
                | Self::CgroupFs
                | Self::BpfFs
        )
    }
}

/// 文件属性 (`stat` 结果)
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct VfsStat {
    /// 节点 ID
    pub node_id: u32,
    /// POSIX 权限位
    pub mode: u16,
    /// 所有者 UID
    pub uid: u32,
    /// 所属组 GID
    pub gid: u32,
    /// 文件大小 (字节)
    pub size: u32,
    /// 最后访问时间
    pub atime: u64,
    /// 最后修改时间
    pub mtime: u64,
    /// 状态变更时间
    pub ctime: u64,
    /// 所有者 PWM 凭证
    pub owner_pwm: u64,
    /// 所属组 PWM 凭证
    pub group_pwm: u64,
    /// 已解析的权限掩码
    pub perm: u16,
    /// 文件类型 (`VfsFileType::as_u8`)
    pub file_type: u8,
    /// 设备节点设备号 (`st_rdev`, Linux 32 位 `new_encode_dev` 布局)
    pub rdev: u32,
    /// 敏感级别
    pub sensitivity: u8,
}

/// 文件系统统计 (`statfs` / `fstatfs` 内核侧视图).
///
/// 字段口径对齐 Linux 64 位 `struct statfs`；各后端按自身容量/节点表填值,
/// 无法精确统计的字段退化为 0 而不是伪造容量.
#[derive(Debug, Clone, Copy)]
pub struct VfsStatFs {
    /// 文件系统类型魔数 (`f_type`)
    pub magic: i64,
    /// 最优传输块大小 (`f_bsize`)
    pub block_size: u32,
    /// 总块数 (`f_blocks`)
    pub total_blocks: u64,
    /// 空闲块数 (`f_bfree`)
    pub free_blocks: u64,
    /// 非特权用户可用块数 (`f_bavail`)
    pub avail_blocks: u64,
    /// 总节点数 (`f_files`)
    pub total_nodes: u64,
    /// 空闲节点数 (`f_ffree`)
    pub free_nodes: u64,
    /// 文件系统标识 (`f_fsid`, 低/高 32 位)
    pub fsid: u64,
    /// 最大文件名长度 (`f_namelen`)
    pub name_max: u32,
    /// 最小分配单元 (`f_frsize`)
    pub fragment_size: u32,
    /// 挂载标志 (`f_flags`, Linux `ST_*`)
    pub flags: u64,
}

impl Default for VfsStatFs {
    fn default() -> Self {
        Self {
            magic: 0,
            block_size: 4096,
            total_blocks: 0,
            free_blocks: 0,
            avail_blocks: 0,
            total_nodes: 0,
            free_nodes: 0,
            fsid: 0,
            name_max: 255,
            fragment_size: 4096,
            flags: 0,
        }
    }
}

impl VfsStatFs {
    /// 由总/空闲块与节点数构造统计, `avail_blocks` 默认等于 `free_blocks`.
    #[must_use]
    pub const fn new(
        magic: i64,
        block_size: u32,
        total_blocks: u64,
        free_blocks: u64,
        total_nodes: u64,
        free_nodes: u64,
    ) -> Self {
        Self {
            magic,
            block_size,
            total_blocks,
            free_blocks,
            avail_blocks: free_blocks,
            total_nodes,
            free_nodes,
            fsid: 0,
            name_max: 255,
            fragment_size: block_size,
            flags: 0,
        }
    }
}

impl Default for VfsStat {
    fn default() -> Self {
        Self {
            node_id: 0,
            mode: 0,
            uid: 0xFFFF_FFFF,
            gid: 0xFFFF_FFFF,
            size: 0,
            atime: 0,
            mtime: 0,
            ctime: 0,
            owner_pwm: 0,
            group_pwm: 0,
            perm: 0,
            file_type: 0,
            rdev: 0,
            sensitivity: 0,
        }
    }
}

/// 目录项 (`readdir` 结果)
#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct VfsDirEntry {
    /// 节点 ID
    pub node: u32,
    /// 文件类型 (`VfsFileType::as_u8`)
    pub file_type: u8,
    /// 名称缓冲区 (NUL 结尾)
    pub name: [u8; VFS_MAX_NAME],
}

impl Default for VfsDirEntry {
    fn default() -> Self {
        Self {
            node: 0,
            file_type: 0,
            name: [0u8; VFS_MAX_NAME],
        }
    }
}

impl VfsDirEntry {
    /// 创建空白目录项 (节点/类型/名称均为 0)
    #[must_use]
    pub fn new() -> Self {
        Self {
            node: 0,
            file_type: 0,
            name: [0; VFS_MAX_NAME],
        }
    }

    /// 写入名称 (超长截断, 并保证 NUL 结尾)
    pub fn set_name(&mut self, name: &str) {
        let bytes = name.as_bytes();
        let len = bytes.len().min(VFS_MAX_NAME - 1);
        self.name[..len].copy_from_slice(&bytes[..len]);
        self.name[len] = 0;
    }

    /// 读取名称 (以首个 NUL 为界, 非法 UTF-8 返回空串)
    #[must_use]
    pub fn get_name(&self) -> &str {
        let end = self
            .name
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(VFS_MAX_NAME);
        core::str::from_utf8(&self.name[..end]).unwrap_or("")
    }
}

// ============================================================================
// FileSystem trait — VFS 分发策略接口
// ============================================================================
//
// E6-4: 将 api.rs 中 14+ 个 `match fs_type` 分发替换为 trait object 分发.
// 新增文件系统只需实现本 trait, 无需修改 privileged.
//
// 设计原则:
// - 统一 RamFS (node_id) / EGFS (fd) 的差异: open 返回 FsOpenResult,
//   内部不透明 handle 由各 FS 自行解释
// - 所有方法接收 `&self` (非 `&mut self`), 内部可变性由各 FS 自行管理
//   (RamFS 用内部 Mutex, EGFS 用内部原子操作)
// - pwm 参数由 VFS 层传入, FS 实现负责权限检查
//
// L4 重构: 核心方法必须实现, 扩展方法提供默认实现 (返回 NotSupported)
// - 核心方法: 生命周期 + 文件操作 + 元数据 + 目录操作 (必须实现)
// - 扩展方法: 符号链接 + 扩展操作 + 扩展属性 (默认返回 NotSupported, 可选择性 override)

/// `fs_open` 返回结果
#[derive(Debug, Clone, Copy)]
pub struct FsOpenResult {
    /// FS 内部不透明 handle (`RamFS` 填 `node_id`, `EGFS` 填 fd)
    pub handle: u32,
    /// 文件初始偏移
    pub offset: u64,
    /// 文件类型 (`VfsFileType::as_u8`)
    pub file_type: u8,
}

/// 文件系统策略接口 — functions 层实现, privileged 层调用
///
/// 所有方法返回 `KernelResult<T>`, 由 VFS api.rs 统一转为 i32 错误码.
/// 新增文件系统只需实现本 trait 并注册到 `VFS_MANAGER`, 无需修改 privileged.
///
/// L4 重构: 核心方法必须实现, 扩展方法提供默认实现 (返回 `NotSupported`).
/// 实现者可以选择性地 override 扩展方法, 减少实现负担.
pub trait FileSystem: Send + Sync {
    /// 文件系统名称 (如 "ramfs", "egfs")
    fn name(&self) -> &'static str;

    // ---- 生命周期 ----

    /// 初始化文件系统 (mount 前调用)
    ///
    /// # Errors
    /// 当底层初始化失败时返回 `KernelError` (具体由实现者决定).
    fn fs_init(&self) -> KernelResult<()>;
    /// 挂载到指定路径
    ///
    /// # Errors
    /// 当路径非法、已被占用或底层挂载失败时返回 `KernelError` (具体由实现者决定).
    fn fs_mount(&self, path: &str) -> KernelResult<()>;

    // ---- 文件操作 ----

    /// 打开文件, 返回 Inode trait object
    ///
    /// Plan B: 返回 `Arc<dyn Inode>` 替代原来的 `FsOpenResult`.
    /// 调用者 (VFS API) 直接将返回的 Inode 封装为 `OpenFile`.
    ///
    /// # Errors
    /// 当路径不存在、无权限或底层打开失败时返回 `KernelError`.
    fn fs_open(
        &self,
        rel_path: &str,
        flags: u32,
        subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>>;
    /// 关闭文件
    ///
    /// # Errors
    /// 当句柄无效或底层关闭失败时返回 `KernelError` (具体由实现者决定).
    fn fs_close(&self, handle: u32) -> KernelResult<()>;
    /// 读文件, 返回实际读取字节数
    ///
    /// # Errors
    /// 当句柄无效、偏移越界或底层 I/O 失败时返回 `KernelError`.
    fn fs_read(
        &self,
        handle: u32,
        offset: u64,
        buf: &mut [u8],
        subject: SubjectId,
    ) -> KernelResult<usize>;
    /// 写文件, 返回实际写入字节数
    ///
    /// # Errors
    /// 当句柄无效、文件只读或底层 I/O 失败时返回 `KernelError`.
    fn fs_write(
        &self,
        handle: u32,
        offset: u64,
        buf: &[u8],
        subject: SubjectId,
    ) -> KernelResult<usize>;

    // ---- 元数据 ----

    /// 获取文件属性
    ///
    /// # Errors
    /// 当路径不存在或底层元数据读取失败时返回 `KernelError`.
    fn fs_stat(&self, rel_path: &str, subject: SubjectId) -> KernelResult<VfsStat>;
    /// 在已有父目录下创建特殊节点 (`mknod` / `mknodat`).
    ///
    /// 支持的类型由后端决定；`RamFS`/`TmpFS` 支持普通文件、FIFO、
    /// 字符/块设备与 socket 节点，并保存权限位与 `rdev`.
    ///
    /// # Errors
    /// 父目录不存在/不是目录/已存在/无权限/不支持的类型按对应错误返回.
    fn fs_mknod(
        &self,
        _parent_path: &str,
        _name: &str,
        _file_type: VfsFileType,
        _mode: u16,
        _rdev: u32,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 获取文件系统统计 (`statfs` / `fstatfs`).
    ///
    /// 默认实现返回零用量骨架 (`block_size=4096`, `name_max=255`), 保证未
    /// 单独统计容量的后端也能让 `statvfs`/`df` 正常完成系统调用; 有真实容量
    /// 或节点账的后端应覆盖本方法.
    ///
    /// # Errors
    /// 后端统计失败时返回对应 `KernelError`.
    fn fs_statfs(&self) -> KernelResult<VfsStatFs> {
        Ok(VfsStatFs::default())
    }
    /// 修改文件权限
    ///
    /// # Errors
    /// 当路径不存在、无权限或底层元数据更新失败时返回 `KernelError`.
    fn fs_chmod(&self, rel_path: &str, mode: u16, subject: SubjectId) -> KernelResult<()>;
    /// 修改文件所有者
    ///
    /// # Errors
    /// 当路径不存在、无权限或底层元数据更新失败时返回 `KernelError`.
    fn fs_chown(
        &self,
        rel_path: &str,
        owner_subject: SubjectId,
        group_subject: SubjectId,
        subject: SubjectId,
    ) -> KernelResult<()>;

    // ---- 目录操作 ----

    /// 创建目录
    ///
    /// # Errors
    /// 当父路径不存在、名称已存在、无权限或底层创建失败时返回 `KernelError`.
    fn fs_mkdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()>;
    /// 删除文件
    ///
    /// # Errors
    /// 当路径不存在、无权限或底层删除失败时返回 `KernelError`.
    fn fs_unlink(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()>;
    /// 删除目录
    ///
    /// # Errors
    /// 当目录不存在、非空、无权限或底层删除失败时返回 `KernelError`.
    fn fs_rmdir(&self, rel_path: &str, subject: SubjectId) -> KernelResult<()>;
    /// 重命名
    ///
    /// # Errors
    /// 当源/目标路径无效、无权限或底层重命名失败时返回 `KernelError`.
    fn fs_rename(&self, old_path: &str, new_path: &str, subject: SubjectId) -> KernelResult<()>;
    /// 读取目录项, 返回 true 表示还有更多项
    ///
    /// # Errors
    /// 当句柄无效、不是目录或底层目录读取失败时返回 `KernelError`.
    fn fs_readdir(&self, handle: u32, offset: u64, entry: &mut VfsDirEntry) -> KernelResult<bool>;

    // ---- 扩展方法 (可选, 默认返回 NotSupported) ----

    // 符号链接
    /// 创建符号链接.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、名称已存在或底层创建失败时返回 `KernelError`.
    fn fs_symlink(&self, _target: &str, _link_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
    /// 读取符号链接目标.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当路径不是符号链接或目标读取失败时返回 `KernelError`.
    fn fs_readlink(&self, _rel_path: &str, _buf: &mut [u8]) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }
    /// 创建硬链接.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、名称已存在或底层链接创建失败时返回 `KernelError`.
    fn fs_link(&self, _old_path: &str, _new_path: &str, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    // 扩展操作
    /// 设置文件时间戳.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当路径不存在、无权限或底层更新失败时返回 `KernelError`.
    fn fs_utimensat(
        &self,
        _rel_path: &str,
        _atime: u64,
        _mtime: u64,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
    /// 截断文件到指定大小.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当句柄无效、无权限或底层截断失败时返回 `KernelError`.
    fn fs_truncate(&self, _handle: u32, _size: u64, _subject: SubjectId) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
    /// 调整文件偏移.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当 `whence` 非法或计算偏移越界时返回 `KernelError`.
    fn fs_seek(
        &self,
        _handle: u32,
        _offset: i64,
        _whence: VfsSeekWhence,
        _current: u64,
    ) -> KernelResult<u64> {
        Err(KernelError::NotSupported)
    }
    /// 把相对路径解析为 FS 内部节点 ID (默认实现返回 `None` 表示不支持)
    fn fs_resolve_path(&self, _rel_path: &str) -> Option<u32> {
        None
    }
    /// 由 FS 内部节点 ID 还原 Inode (默认实现返回 `None` 表示不支持)
    fn fs_resolve_inode(&self, _inode_id: u32, _mount_idx: u32) -> Option<Arc<dyn Inode>> {
        None
    }
    /// 创建文件.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当父路径不存在、无权限或底层创建失败时返回 `KernelError`.
    fn fs_create(
        &self,
        parent_path: &str,
        name: &str,
        subject: SubjectId,
    ) -> KernelResult<Arc<dyn Inode>> {
        let pwm = subject.raw();
        let _ = (parent_path, name, pwm);
        Err(KernelError::NotSupported)
    }
    /// 同步文件系统缓存.
    ///
    /// # Errors
    /// 默认实现恒返回 `Ok(())`; 当底层同步失败时返回 `KernelError`.
    fn fs_sync(&self) -> KernelResult<()> {
        Ok(())
    }
    /// 按 inode ID 直接读取.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当底层读取失败时返回 `KernelError`.
    fn fs_pread_inode(
        &self,
        _node_id: u32,
        _offset: u64,
        _buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    // ---- bpffs 对象钉住扩展 (仅 bpffs 实现) ----

    /// 在 bpffs 挂载实例内按相对路径钉住 BPF 对象.
    ///
    /// `subject` 作为 pin 文件属主记录, 供后续访问判定与 stat 展示.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; bpffs 按路径/配额/冲突返回对应 `KernelError`.
    fn fs_bpf_pin(
        &self,
        _rel_path: &str,
        _obj: BpfPinObject,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
    /// 校验主体能否按指定访问模式打开/获取 bpffs 钉住对象.
    ///
    /// # Errors
    /// 默认实现放行; bpffs 在权限不足时返回 `AccessDenied`, 路径不存在时留待
    /// [`FileSystem::fs_bpf_get`] 返回 `FileNotFound`.
    fn fs_bpf_authorize(
        &self,
        _rel_path: &str,
        _subject: SubjectId,
        _access: BpfAccessMode,
    ) -> KernelResult<()> {
        Ok(())
    }
    /// 从 bpffs 挂载实例按相对路径取回钉住对象.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; bpffs 按路径缺失/目标为目录返回对应 `KernelError`.
    fn fs_bpf_get(&self, _rel_path: &str) -> KernelResult<BpfPinObject> {
        Err(KernelError::NotSupported)
    }

    // 扩展属性
    /// 设置扩展属性.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当路径不存在、无权限或底层设置失败时返回 `KernelError`.
    fn fs_setxattr(
        &self,
        _rel_path: &str,
        _name: &str,
        _value: &[u8],
        _flags: u32,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
    /// 读取扩展属性.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当属性不存在、缓冲区过小或底层读取失败时返回 `KernelError`.
    fn fs_getxattr(
        &self,
        _rel_path: &str,
        _name: &str,
        _buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }
    /// 列出扩展属性.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当缓冲区过小或底层列出失败时返回 `KernelError`.
    fn fs_listxattr(
        &self,
        _rel_path: &str,
        _buf: &mut [u8],
        _subject: SubjectId,
    ) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }
    /// 移除扩展属性.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当属性不存在、无权限或底层移除失败时返回 `KernelError`.
    fn fs_removexattr(
        &self,
        _rel_path: &str,
        _name: &str,
        _subject: SubjectId,
    ) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
    /// 格式化底层介质 (EGFS 磁盘模式使用).
    ///
    /// 封装原 privileged fsformat 路径对 EGFS 内部字段 (`drives_discovered`/
    /// `disk_drive/partition_start`) 的直接访问, 归位 functions 策略
    /// (DECISION-K 项 6: 注入归零).
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 介质格式化失败或不支持时返回 `KernelError`.
    fn fs_format(&self) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }
}

/// 被 bpffs 钉住的 BPF 对象 (`Arc` 强引用即引用计数).
#[derive(Clone)]
pub enum BpfPinObject {
    /// 钉住的 BPF map.
    Map(Arc<crate::privileged::debug::BpfMap>),
    /// 钉住的 BPF 程序.
    Prog(Arc<crate::privileged::debug::BpfProg>),
}

/// BPF 对象 fd 的访问模式 (对应 `BPF_OBJ_GET` 的 `BPF_F_RDONLY`/`BPF_F_WRONLY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BpfAccessMode {
    /// 只读: map lookup 允许, update/delete 拒绝.
    ReadOnly,
    /// 只写: map update/delete 允许, lookup 拒绝.
    WriteOnly,
    /// 读写 (默认).
    ReadWrite,
}

impl BpfAccessMode {
    /// 是否允许读取 map 元素.
    #[must_use]
    pub const fn can_read(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadWrite)
    }
    /// 是否允许写入/删除 map 元素.
    #[must_use]
    pub const fn can_write(self) -> bool {
        matches!(self, Self::WriteOnly | Self::ReadWrite)
    }
}

/// 挂载表持有的文件系统绑定.
///
/// 静态注册后端以 [`MountFsRef::Static`] 零拷贝引用；需要每挂载独立
/// superblock 状态的后端 (如 bpffs) 在挂载时创建 [`MountFsRef::Owned`]，
/// 由挂载表克隆共享、全部卸载后随 `Arc` 释放.
#[derive(Clone)]
pub enum MountFsRef {
    /// 全局静态注册的文件系统实例.
    Static(&'static dyn FileSystem),
    /// 挂载期创建的每挂载文件系统实例.
    Owned(Arc<dyn FileSystem>),
}

impl MountFsRef {
    /// 取得底层 `FileSystem` trait object (对象生命周期为 `'static`).
    #[must_use]
    pub fn as_fs(&self) -> &(dyn FileSystem + 'static) {
        match self {
            Self::Static(fs) => *fs,
            Self::Owned(fs) => fs.as_ref(),
        }
    }

    /// 判断两个绑定是否指向同一个后端对象 (同一挂载/克隆命名空间共享).
    #[must_use]
    pub fn same_object(&self, other: &Self) -> bool {
        core::ptr::eq(self.as_fs(), other.as_fs())
    }
}

impl core::ops::Deref for MountFsRef {
    type Target = dyn FileSystem;

    fn deref(&self) -> &Self::Target {
        self.as_fs()
    }
}

// ============================================================================
// OpenFile — 打开文件描述 (POSIX open file description)
// ============================================================================
//
// 对应 POSIX "打开文件描述", 多个 fd 可共享 (dup 语义).
// offset 和 flags 在所有共享者之间共享.

use super::file::{File, RegularFile};
use super::inode::Inode;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// 打开文件描述 — POSIX open file description 的 `Edgine` 实现
///
/// 多个 fd 可以指向同一个 `OpenFile` (通过 dup).
/// offset 和 flags 在所有共享者之间共享.
///
/// fd 对象模型阶段 2: 持有 `Arc<dyn File>` (统一 fd 对象接口), 文件系统
/// 对象经 [`RegularFile`] 适配器桥接, 非文件对象 (管道/socket) 直接实现
/// `File`. 目录与元数据操作经 [`OpenFile::as_inode`] 回到 Inode.
pub struct OpenFile {
    /// 统一 fd 对象 trait object — I/O / poll / ioctl / 释放
    file: Arc<dyn File>,
    /// 共享文件偏移 (原子操作, dup 共享)
    pub offset: AtomicU64,
    /// 共享状态标志 (`O_RDONLY`, `O_APPEND` 等, dup 共享)
    pub flags: u32,
    /// 权限凭证
    pub pwm: u64,
    /// 引用计数 (dup 增加, close 减少)
    pub refcount: AtomicU32,
    /// 文件类型 (`VfsFileType::as_u8`, 构造时由对象 `file_type()` 派生)
    pub file_type: u8,
    /// 是否匿名文件 (memfd)
    pub is_anonymous: bool,
    /// 匿名管道端点 key (`0` = 非管道端点; 由 `functions::ipc::pipe` 派生,
    /// **非**用户 fd). syscall 层据此定位端点等待队列.
    pub pipe_key: i32,
    /// 管道端点方向 (`true` = 读端), 仅 `pipe_key != 0` 时有意义
    pub pipe_is_read: bool,
    /// 非阻塞标志 (`O_NONBLOCK`): 管道端点空/满时返回 `EAGAIN` 而非睡眠.
    /// 独立于 `flags` 存放, 以便 `fcntl(F_SETFL)` 在 `&OpenFile` 上原子切换.
    pub nonblock: AtomicBool,
}

impl core::fmt::Debug for OpenFile {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("OpenFile")
            // 直接读 `file` 字段: clippy::missing_fields_in_debug 以 fmt 体内字段读取判定"已展示"
            .field("inode_id", &self.file.inode_namespace_id())
            .field("offset", &self.offset)
            .field("flags", &self.flags)
            .field("pwm", &self.pwm)
            .field("refcount", &self.refcount)
            .field("file_type", &self.file_type)
            .field("is_anonymous", &self.is_anonymous)
            .field("pipe_key", &self.pipe_key)
            .field("pipe_is_read", &self.pipe_is_read)
            .field(
                "nonblock",
                &self.nonblock.load(core::sync::atomic::Ordering::Relaxed),
            )
            .finish()
    }
}

impl OpenFile {
    /// 创建新的 `OpenFile` — 文件系统对象经 [`RegularFile`] 适配为 `File`.
    pub fn new(inode: Arc<dyn Inode>, flags: u32, pwm: u64) -> Self {
        Self::from_file(Arc::new(RegularFile::new(inode, pwm)), flags, pwm)
    }

    /// 创建带打开路径快照的 `OpenFile`（路径打开路径使用）.
    pub fn new_at_path(
        inode: Arc<dyn Inode>,
        flags: u32,
        pwm: u64,
        open_path: alloc::string::String,
    ) -> Self {
        let file = Arc::new(RegularFile::new_at_path(inode, pwm, Some(open_path)));
        Self::from_file(file, flags, pwm)
    }

    /// 以统一 `File` 对象构造 `OpenFile` (对象类型由 `file_type()` 派生).
    pub fn from_file(file: Arc<dyn File>, flags: u32, pwm: u64) -> Self {
        let file_type = file.file_type().as_u8();
        Self {
            file,
            offset: AtomicU64::new(0),
            flags,
            pwm,
            refcount: AtomicU32::new(1),
            file_type,
            is_anonymous: false,
            pipe_key: 0,
            pipe_is_read: false,
            nonblock: AtomicBool::new(false),
        }
    }

    /// 打开时的视图路径快照 (`fchdir` 用).
    #[must_use]
    pub fn open_path(&self) -> Option<&str> {
        self.file.open_path()
    }

    /// 创建匿名文件 `OpenFile` (memfd 用)
    pub fn new_anonymous(inode: Arc<dyn Inode>, flags: u32, pwm: u64) -> Self {
        let mut of = Self::new(inode, flags, pwm);
        of.is_anonymous = true;
        of
    }

    /// 创建匿名管道端点 `OpenFile`
    ///
    /// - `file`: 已实现 `File` 的管道端点对象
    /// - `pipe_key`: 端点 key (`functions::ipc::pipe` 派生, 非用户 fd)
    /// - `is_read`: 端点方向
    /// - `nonblock`: 初始 `O_NONBLOCK` 状态 (`pipe2` 标志)
    pub fn new_pipe(
        file: Arc<dyn File>,
        flags: u32,
        pwm: u64,
        pipe_key: i32,
        is_read: bool,
        nonblock: bool,
    ) -> Self {
        let mut of = Self::from_file(file, flags, pwm);
        of.pipe_key = pipe_key;
        of.pipe_is_read = is_read;
        of.nonblock = AtomicBool::new(nonblock);
        of
    }

    /// 是否为终端对象 (`/dev/tty` / `/dev/console` 等字符终端).
    pub fn is_terminal(&self) -> bool {
        self.file.is_terminal()
    }

    /// 是否为匿名管道端点
    pub fn is_pipe_endpoint(&self) -> bool {
        self.pipe_key != 0
    }

    /// 取管道端点元数据 `(key, 是否读端)`; 非管道 fd 返回 `None`
    pub fn pipe_endpoint(&self) -> Option<(i32, bool)> {
        if self.pipe_key == 0 {
            None
        } else {
            Some((self.pipe_key, self.pipe_is_read))
        }
    }

    /// 是否非阻塞 (仅管道端点有意义)
    pub fn is_nonblock(&self) -> bool {
        self.nonblock.load(core::sync::atomic::Ordering::Relaxed)
    }

    /// 设置非阻塞标志 (`fcntl(F_SETFL)`)
    pub fn set_nonblock(&self, nonblock: bool) {
        self.nonblock
            .store(nonblock, core::sync::atomic::Ordering::Relaxed);
    }

    // ---- fd 对象统一面 ----

    /// 获取底层真实 inode 编号 (供 flock / fcntl 等使用)
    ///
    /// 非 inode 对象 (无 Inode 关联, 如 eventfd / signalfd) 返回 `None`.
    /// 注意: 管道端点等伪 inode 对象的编号是合成值; 本方法**不可**用作
    /// pcache / inotify 的命名空间键, 两类消费者一律经
    /// [`File::inode_namespace_id`] 取键.
    pub fn inode_id(&self) -> Option<u32> {
        self.as_inode().map(Inode::node_id)
    }

    /// 获取统一 fd 对象 (`File`) 引用 — I/O / poll / ioctl 单入口
    pub fn file(&self) -> &dyn File {
        &*self.file
    }

    /// 桥接回文件系统 Inode; 非文件对象返回 `None`
    pub fn as_inode(&self) -> Option<&dyn Inode> {
        self.file.as_inode()
    }

    /// 增加引用计数 (dup 时调用)
    pub fn inc_ref(&self) {
        self.refcount.fetch_add(1, Ordering::Relaxed);
    }

    /// 减少引用计数 (close 时调用)
    /// 返回减少前的值, 如果返回 1 说明这是最后一个引用
    pub fn dec_ref(&self) -> u32 {
        self.refcount.fetch_sub(1, Ordering::Release)
    }

    /// 获取当前引用计数
    pub fn ref_count(&self) -> u32 {
        self.refcount.load(Ordering::Acquire)
    }

    /// 获取当前文件偏移
    pub fn get_offset(&self) -> u64 {
        self.offset.load(Ordering::Acquire)
    }

    /// 设置文件偏移
    pub fn set_offset(&self, offset: u64) {
        self.offset.store(offset, Ordering::Release);
    }

    /// 获取状态标志
    pub fn get_flags(&self) -> u32 {
        self.flags
    }

    /// 设置状态标志
    pub fn set_flags(&mut self, flags: u32) {
        self.flags = flags;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // UT-07 (2026-09-26): 注册侧 vfs::types 组全量迁入 —
    // privileged/tests/test_vfs.rs 的 5 例 (FsType 名称映射与回写 /
    // VfsFileType 编码 / VfsSeekWhence 编码 / VfsDirEntry 名称存取)
    // 逐例归并等价判据, 断言数净增不净减; 该注册子块随后删除.

    #[test]
    fn fstype_from_name() {
        assert_eq!(FsType::from_name("ramfs"), FsType::RamFs, "ramfs");
        assert_eq!(FsType::from_name("egfs"), FsType::Egfs, "egfs");
        assert_eq!(FsType::from_name("procfs"), FsType::ProcFs, "procfs");
        assert_eq!(FsType::from_name("cgroupfs"), FsType::CgroupFs, "cgroupfs");
        assert_eq!(FsType::from_name("ext4"), FsType::Unknown, "未知名称");
    }

    #[test]
    fn fstype_as_str() {
        assert_eq!(FsType::RamFs.as_str(), "ramfs", "RamFs 回写");
        assert_eq!(FsType::Egfs.as_str(), "egfs", "Egfs 回写");
        assert_eq!(FsType::ProcFs.as_str(), "procfs", "ProcFs 回写");
        assert_eq!(FsType::CgroupFs.as_str(), "cgroupfs", "CgroupFs 回写");
        assert_eq!(FsType::Unknown.as_str(), "unknown", "Unknown 回写");
    }

    #[test]
    fn vfs_file_type() {
        assert_eq!(VfsFileType::from_u8(0), Some(VfsFileType::File), "0=File");
        assert_eq!(VfsFileType::from_u8(1), Some(VfsFileType::Dir), "1=Dir");
        assert_eq!(VfsFileType::from_u8(2), Some(VfsFileType::Dev), "2=Dev");
        assert_eq!(
            VfsFileType::from_u8(3),
            Some(VfsFileType::Symlink),
            "3=Symlink"
        );
        assert_eq!(VfsFileType::from_u8(99), None, "非法值应为 None");
        assert_eq!(VfsFileType::Dir.as_u8(), 1, "Dir 编码");
    }

    #[test]
    fn vfs_seek_whence() {
        assert_eq!(
            VfsSeekWhence::from_u32(0),
            Some(VfsSeekWhence::Set),
            "0=Set"
        );
        assert_eq!(
            VfsSeekWhence::from_u32(1),
            Some(VfsSeekWhence::Cur),
            "1=Cur"
        );
        assert_eq!(
            VfsSeekWhence::from_u32(2),
            Some(VfsSeekWhence::End),
            "2=End"
        );
        assert_eq!(VfsSeekWhence::from_u32(99), None, "非法值应为 None");
    }

    #[test]
    fn vfs_dirent() {
        let mut dirent = VfsDirEntry::new();
        dirent.set_name("test.txt");
        assert_eq!(dirent.get_name(), "test.txt", "目录项名称");
    }
}
