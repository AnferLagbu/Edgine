//! Inode trait 定义 + 具象 Inode 实现 — functions 层
//!
//! ## 阶段 4b 迁移记录
//!
//! Inode trait (VFS 句柄级操作抽象) 随 VFS 完整下沉从
//! `privileged::fs::vfs::inode` 迁入本文件. 具象实现
//! (AnonymousInode / RamFsInode) 与各文件系统的
//! `impl Inode for ...` 同处 functions 层.
//!
//! ## 与 FileSystem trait 的关系
//!
//! - `FileSystem` trait: 路径级操作 (mount/open/stat by path)
//! - `Inode` trait: 句柄级操作 (read/write/stat by open file)
//! - `FileSystem::fs_open` 返回 `Arc<dyn Inode>`, VFS 层将其封装为 `OpenFile`
//!
//! ## offset 管理
//!
//! read/write 接收 offset 参数, 由 `OpenFile` 层管理共享偏移.
//! Inode 实现者只需按给定 offset 执行 I/O, 不需要管理偏移状态.
//! 这保证 POSIX dup 共享 offset 语义: 多个 fd 通过同一个 OpenFile
//! 共享 offset, Inode 本身是无状态的 I/O 执行器.

#![deny(unsafe_code)]
#![deny(missing_docs)]

use alloc::sync::Arc;

use super::file::PollEvents;
use super::vfs_types::{KernelError, KernelResult, VfsFileType, VfsSeekWhence, VfsStat};

/// 共享映射对象及其在对象内的起始字节偏移.
///
/// DRM 的 `offset` 是驱动私有 handle 编号，映射从对象 0 偏移开始；
/// memfd 的 `offset` 就是文件内页对齐偏移，VMA 缺页按该基址换算页索引.
pub struct MmapSharedObject {
    /// 共享页对象；页表、文件读写与 `ftruncate` 共用同一实例.
    pub object: Arc<crate::privileged::mm::AnonShared>,
    /// 映射起点在对象内的字节偏移（页对齐）.
    pub base_offset: u64,
}

/// Inode trait — 已打开文件的句柄级操作抽象 (read/write/stat by handle)。
pub trait Inode: Send + Sync {
    /// 读取文件数据
    ///
    /// - `offset`: 文件内字节偏移
    /// - `buf`: 目标缓冲区
    /// - `pwm`: 权限凭证
    ///
    /// 返回: 实际读取的字节数
    ///
    /// # Errors
    /// 当偏移超出文件末尾、底层 I/O 失败或权限不足时返回 `KernelError` (具体由实现者决定).
    fn read(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize>;

    /// 写入文件数据
    ///
    /// - `offset`: 文件内字节偏移
    /// - `buf`: 源数据
    /// - `pwm`: 权限凭证
    ///
    /// 返回: 实际写入的字节数
    ///
    /// # Errors
    /// 当文件只读、超出文件系统容量或底层 I/O 失败时返回 `KernelError` (具体由实现者决定).
    fn write(&self, offset: u64, buf: &[u8], pwm: u64) -> KernelResult<usize>;

    /// 获取文件属性
    ///
    /// # Errors
    /// 当 inode 已失效或底层元数据读取失败时返回 `KernelError` (具体由实现者决定).
    fn stat(&self, pwm: u64) -> KernelResult<VfsStat>;

    /// 截断文件到指定大小
    ///
    /// # Errors
    /// 当文件只读、无权限或底层元数据更新失败时返回 `KernelError` (具体由实现者决定).
    fn truncate(&self, size: u64, pwm: u64) -> KernelResult<()>;

    /// 按打开对象的 inode 身份设置扩展属性 (`fsetxattr`).
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 属性名非法、只读或底层失败时返回对应 `KernelError`.
    fn setxattr(&self, _name: &str, _value: &[u8], _flags: u32, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 按打开对象的 inode 身份读取扩展属性 (`fgetxattr`).
    ///
    /// `buf` 为空表示查询所需长度；缓冲不足返回 `RangeError`.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 属性不存在返回 `NoData`, 缓冲不足返回 `RangeError`.
    fn getxattr(&self, _name: &str, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    /// 按打开对象的 inode 身份列出扩展属性 (`flistxattr`).
    ///
    /// `buf` 为空表示查询所需长度；缓冲不足返回 `RangeError`.
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 缓冲不足返回 `RangeError`.
    fn listxattr(&self, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    /// 按打开对象的 inode 身份删除扩展属性 (`fremovexattr`).
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 属性不存在返回 `NoData`.
    fn removexattr(&self, _name: &str, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 计算 seek 后的新偏移
    ///
    /// - `offset`: seek 偏移量 (字节)
    /// - `whence`: 定位基准 (`SEEK_SET/SEEK_CUR/SEEK_END`)
    /// - `current_offset`: 当前文件偏移
    ///
    /// 返回: 新的文件偏移
    ///
    /// # Errors
    /// 当 seek 结果超出可表示范围或 `whence` 非法时返回 `KernelError` (具体由实现者决定).
    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64>;

    /// 是否为目录
    fn is_dir(&self) -> bool;

    /// 对象控制 (ioctl); 默认不支持, 由文件系统 Inode 按需覆盖.
    ///
    /// # Errors
    /// 命令号不支持返回 `NotSupported` (调用方回落默认 ioctl 策略);
    /// 参数非法、目标类型不符或权限不足时返回对应 `KernelError`.
    fn io_control(&self, _cmd: u32, _arg: usize, _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    /// 就绪查询 (`poll`/`epoll`); 默认按常规对象恒可读可写.
    ///
    /// 设备/事件流对象可按自身队列状态覆盖, 只有确有事件时才返回 `IN`.
    fn poll_events(&self, events: PollEvents) -> PollEvents {
        events & (PollEvents::IN | PollEvents::OUT)
    }

    /// 稳定唤醒 token — 非 0 表示对象可作为唤醒登记源.
    ///
    /// 默认 0: 普通文件内容常驻内存, 就绪态不随 I/O 改变, 不需要唤醒.
    fn wake_token(&self) -> u64 {
        0
    }

    /// 是否为终端设备 (`/dev/tty` / `/dev/console`).
    ///
    /// 供 tty 专属 ioctl (如 `VT_ACTIVATE`) 做准入判定; 默认非终端.
    fn is_terminal(&self) -> bool {
        false
    }

    /// open 时绑定的 VT 编号 (仅 `/dev/tty` / `/dev/console` 有).
    ///
    /// `TIOCGWINSZ` 用它取**该终端**的几何, 而不是想当然地返回当前 active 屏
    /// 尺寸; 其它 Inode 一律 `None`.
    fn tty_vt(&self) -> Option<u8> {
        None
    }

    /// 该终端**此刻**对应的 VT 编号 — 作业控制与读闸门的归属来源.
    ///
    /// 与 [`Inode::tty_vt`] 的差别只在 `/dev/console`: 它的读写都跟随 active
    /// (系统控制台就是当前那块屏), 而 `tty_vt` 是 open 时绑定的编号.
    /// `/dev/tty` 两者相同; 非终端一律 `None`.
    fn tty_current_vt(&self) -> Option<u8> {
        self.tty_vt()
    }

    /// 读取目录项 (仅目录 Inode 实现)
    ///
    /// - `offset`: 目录偏移 (字节)
    ///
    /// 返回: (`entry_name`, `file_type`, `inode_number`, `next_offset`),
    /// `next_offset == 0` 表示目录已读完；失败返回 `KernelError`.
    ///
    /// `inode_number` 是目录项指向的节点号，供 `getdents64` 填充 `d_ino`；
    /// 文件系统若没有稳定节点号，实现者应返回 0（Linux 允许 `d_ino=0`）。
    /// `next_offset` 是该后端自己的目录游标单位：ramfs/tmpfs 为字节偏移，
    /// ext2/exfat/devfs 为目录项序号；VFS 不再假设固定步长。
    ///
    /// # Errors
    /// 默认实现返回 `NotADirectory`; 当 inode 不是目录或底层目录读取失败时返回 `KernelError`.
    fn readdir(
        &self,
        _offset: u64,
    ) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        Err(KernelError::NotADirectory)
    }

    /// 创建子目录 (仅目录 Inode 实现)
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、名称已存在或底层创建失败时返回 `KernelError`.
    fn mkdir(&self, _name: &str, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 删除文件 (仅目录 Inode 实现)
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、文件不存在或底层删除失败时返回 `KernelError`.
    fn unlink(&self, _name: &str, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 重命名 (仅目录 Inode 实现)
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、源/目标无效或底层重命名失败时返回 `KernelError`.
    fn rename(&self, _old_name: &str, _new_name: &str, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 创建硬链接 (仅目录 Inode 实现)
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、名称已存在或底层链接创建失败时返回 `KernelError`.
    fn link(&self, _name: &str, _target: &dyn Inode, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 创建符号链接 (仅目录 Inode 实现)
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限、名称已存在或底层符号链接创建失败时返回 `KernelError`.
    fn symlink(&self, _name: &str, _target: &str, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 读取符号链接目标 (仅符号链接 Inode 实现)
    ///
    /// # Errors
    /// 默认实现返回 `InvalidArgument`; 当 inode 不是符号链接或目标读取失败时返回 `KernelError`.
    fn readlink(&self, _buf: &mut [u8]) -> KernelResult<usize> {
        Err(KernelError::InvalidArgument)
    }

    /// 修改权限
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported` (不支持按 inode 修改权限的 FS 显式报错, 不再静默成功); 当无权限或底层元数据更新失败时返回 `KernelError` (具体由实现者决定).
    fn chmod(&self, _mode: u16, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 修改所有者
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported` (不支持按 inode 修改所有者的 FS 显式报错, 不再静默成功); 当无权限或底层元数据更新失败时返回 `KernelError` (具体由实现者决定).
    fn chown(&self, _owner_pwm: u64, _group_pwm: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 设置文件时间戳 (atime, mtime)
    ///
    /// - `atime`: 访问时间 (纳秒), `u64::MAX` 表示不修改
    /// - `mtime`: 修改时间 (纳秒), `u64::MAX` 表示不修改
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当无权限或底层元数据更新失败时返回 `KernelError` (具体由实现者决定).
    fn set_times(&self, _atime: u64, _mtime: u64, _pwm: u64) -> KernelResult<()> {
        Err(KernelError::NotSupported)
    }

    /// 获取底层 `inode_id` (供 pcache 等需要 inode 标识的场景使用)
    fn node_id(&self) -> u32;

    /// 获取挂载点索引 (供 mmap 等需要挂载点信息的场景使用)
    fn mount_idx(&self) -> u32;

    /// 按 `inode_id` 直接读取 (mmap prewarm 用, 不经过 `OpenFile` offset)
    ///
    /// # Errors
    /// 默认实现返回 `NotSupported`; 当底层读取失败时返回 `KernelError` (具体由实现者决定).
    fn pread_inode(&self, _offset: u64, _buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        Err(KernelError::NotSupported)
    }

    /// 共享对象映射钩子: 返回 `offset` / 页对齐长度 `len` 对应的共享页对象
    /// 与对象内基址; 默认 `None`（普通文件/目录走页缓存映射）.
    fn mmap_shared_object(&self, _offset: u64, _len: usize) -> Option<MmapSharedObject> {
        None
    }

    /// 若本 inode 是 cgroupfs 目录，返回其对应的 cgroup 编号.
    ///
    /// 非 cgroupfs inode 一律返回 `None`；调用方（如 `clone3(CLONE_INTO_CGROUP)`）
    /// 用它区分“目录但非 cgroupfs”与“cgroupfs 目录已删除”两种失败路径.
    fn cgroup_id(&self) -> Option<u64> {
        None
    }
}

// 匿名文件 node_id 分配（不挂真实文件系统，避免与真实挂载 inode 编号碰撞）
use core::sync::atomic::{AtomicU32, Ordering};

/// 匿名文件 inode 的合成节点号起点（不作为 pcache/inotify 命名空间键）.
const ANON_INODE_ID_BASE: u32 = 0x8000_0000;
/// 下一个匿名文件节点号.
static NEXT_ANONYMOUS_INODE_ID: AtomicU32 = AtomicU32::new(ANON_INODE_ID_BASE);

fn next_anonymous_inode_id() -> u32 {
    loop {
        let id = NEXT_ANONYMOUS_INODE_ID.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

// ============================================================================
// 通用实现: 匿名 Inode (memfd / 无路径文件)
// ============================================================================

/// 匿名文件 Inode — memfd / 无路径文件的 Inode 实现.
///
/// 数据、文件大小与共享映射统一由 `Arc<AnonShared>` 承载：`read`/`write`/
/// `ftruncate` 与所有进程的 `mmap(MAP_SHARED)` 页表访问同一批物理页，
/// 关闭任意一个 fd 不会销毁仍被其它 fd 或 VMA 持有的共享对象.
pub struct AnonymousInode {
    inode_id: u32,
    /// 共享页对象；fd 的 `OpenFile` 与每个共享映射 VMA 各持一份 `Arc`.
    shared: Arc<crate::privileged::mm::AnonShared>,
}

impl Default for AnonymousInode {
    fn default() -> Self {
        Self::new()
    }
}

impl AnonymousInode {
    /// 创建新的匿名 Inode（文件大小初始为 0）.
    #[must_use]
    pub fn new() -> Self {
        Self {
            inode_id: next_anonymous_inode_id(),
            shared: Arc::new(crate::privileged::mm::AnonShared::new(0)),
        }
    }
}

impl Inode for AnonymousInode {
    fn read(&self, offset: u64, buf: &mut [u8], _pwm: u64) -> KernelResult<usize> {
        let Ok(offset) = usize::try_from(offset) else {
            return Ok(0);
        };
        Ok(self.shared.read_into(offset, buf))
    }

    fn write(&self, offset: u64, buf: &[u8], _pwm: u64) -> KernelResult<usize> {
        let Ok(offset) = usize::try_from(offset) else {
            return Err(KernelError::Io);
        };
        self.shared.write_from(offset, buf).ok_or(KernelError::Io)
    }

    fn stat(&self, _pwm: u64) -> KernelResult<VfsStat> {
        Ok(VfsStat {
            node_id: self.inode_id,
            size: u32::try_from(self.shared.len()).unwrap_or(u32::MAX),
            file_type: VfsFileType::File.as_u8(),
            ..VfsStat::default()
        })
    }

    fn truncate(&self, size: u64, _pwm: u64) -> KernelResult<()> {
        if self.shared.truncate_file(size) {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        let file_size = self.shared.len() as u64;
        let new_offset = match whence {
            VfsSeekWhence::Set => offset.cast_unsigned(),
            VfsSeekWhence::Cur => current_offset.saturating_add(offset.cast_unsigned()),
            VfsSeekWhence::End => file_size.saturating_add(offset.cast_unsigned()),
        };
        Ok(new_offset)
    }

    fn is_dir(&self) -> bool {
        false
    }

    fn set_times(&self, _atime: u64, _mtime: u64, _pwm: u64) -> KernelResult<()> {
        // AnonymousInode: 匿名文件, 无持久时间戳
        Ok(())
    }

    fn node_id(&self) -> u32 {
        self.inode_id
    }

    fn mount_idx(&self) -> u32 {
        u32::MAX
    }

    fn mmap_shared_object(&self, offset: u64, len: usize) -> Option<MmapSharedObject> {
        if len == 0 || !offset.is_multiple_of(u64::from(0x1000u32)) {
            return None;
        }
        Some(MmapSharedObject {
            object: Arc::clone(&self.shared),
            base_offset: offset,
        })
    }
}

// ============================================================================
// RamFs Inode adapter — 将 RamFsData 包装为 Inode trait
// ============================================================================

/// `RamFS` 文件 Inode — 将全局 `RamFsData` 包装为 Inode trait
///
/// 每个实例对应一个 `RamFS` 中的文件节点.
/// 通过全局 `RAMFS_DATA` 锁实现内部可变性.
pub struct RamFsInode {
    inode_id: u32,
    mount_idx: u32,
    /// dcache/icache 命名空间标识 (所属 `RamFS` 实例)
    fs_id: u32,
}

impl RamFsInode {
    /// 创建新的 `RamFS` Inode
    #[must_use]
    pub fn new(inode_id: u32, mount_idx: u32, fs_id: u32) -> Self {
        Self {
            inode_id,
            mount_idx,
            fs_id,
        }
    }
}

/// 从 `RamFsData` 读取一条目录项 — ramfs 与 tmpfs 共用同一目录布局。
///
/// 返回的 `next_offset` 按目录项结构大小推进；`raw_entry.node == 0` 表示结束，
/// 此时 `next_offset` 返回 0。调用方必须已持有 `RamFsData` 锁。
pub(crate) fn ramfs_readdir_entry(
    ramfs: &mut crate::functions::fs::ramfs_core::RamFsData,
    inode_id: u32,
    offset: u64,
) -> (alloc::string::String, VfsFileType, u32, u64) {
    use crate::functions::fs::ramfs_core::RamFsDirEntry;
    let dirent_size = core::mem::size_of::<RamFsDirEntry>();
    let mut raw_buf = alloc::vec![0u8; dirent_size];
    let mut dir_offset = offset;
    let result = ramfs.read(inode_id, &mut dir_offset, &mut raw_buf, 0);
    if result <= 0 {
        return (alloc::string::String::new(), VfsFileType::File, 0, 0);
    }
    let raw_entry = RamFsDirEntry::read_at(&raw_buf, 0);
    if raw_entry.node == 0 {
        return (alloc::string::String::new(), VfsFileType::File, 0, 0);
    }
    let name_len = raw_entry
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(raw_entry.name.len());
    let name = alloc::string::String::from_utf8_lossy(&raw_entry.name[..name_len]).into_owned();
    let file_type = VfsFileType::from_u8(raw_entry.file_type).unwrap_or(VfsFileType::File);
    let next = offset.saturating_add(dirent_size as u64);
    (name, file_type, raw_entry.node, next)
}

impl Inode for RamFsInode {
    fn read(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        let mut ramfs = RAMFS_DATA.lock();
        let (bytes_read, _new_offset) = ramfs.read_at_offset(self.inode_id, offset, buf, pwm);
        if bytes_read == 0 && offset >= u64::from(ramfs.get_file_size(self.inode_id).unwrap_or(0)) {
            // EOF
            Ok(0)
        } else if bytes_read > 0 {
            Ok(bytes_read)
        } else {
            Err(KernelError::Io)
        }
    }

    fn write(&self, offset: u64, buf: &[u8], pwm: u64) -> KernelResult<usize> {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        let mut ramfs = RAMFS_DATA.lock();
        let (bytes_written, _new_offset) = ramfs.write_at_offset(self.inode_id, offset, buf, pwm);
        if bytes_written > 0 {
            Ok(bytes_written)
        } else {
            Err(KernelError::Io)
        }
    }

    fn stat(&self, pwm: u64) -> KernelResult<VfsStat> {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        // icache 快速路径: 避免 RAMFS_DATA 锁
        if let Some(cached) = crate::functions::fs::dcache::icache_lookup(self.fs_id, self.inode_id)
        {
            return Ok(VfsStat {
                node_id: cached.ino,
                file_type: cached.file_type,
                perm: cached.perm,
                rdev: cached.rdev,
                size: cached.size,
                mtime: cached.mtime,
                ctime: cached.ctime,
                owner_pwm: cached.owner_pwm,
                group_pwm: cached.group_pwm,
                ..VfsStat::default()
            });
        }
        // 缓存未命中: 回退到完整 stat
        let ramfs = RAMFS_DATA.lock();
        let st = ramfs.get_stat(self.inode_id, pwm)?;
        // 填充 icache
        crate::functions::fs::dcache::icache_insert(
            &crate::functions::fs::dcache::ICacheInsertArgs {
                fs_id: self.fs_id,
                ino: self.inode_id,
                file_type: st.file_type,
                perm: st.perm,
                rdev: st.rdev,
                size: st.size,
                mtime: st.mtime,
                ctime: st.ctime,
                owner_pwm: st.owner_pwm,
                group_pwm: st.group_pwm,
            },
        );
        Ok(st)
    }

    fn readdir(&self, offset: u64) -> KernelResult<(alloc::string::String, VfsFileType, u32, u64)> {
        let mut ramfs = crate::functions::fs::ramfs_core::RAMFS_DATA.lock();
        Ok(ramfs_readdir_entry(&mut ramfs, self.inode_id, offset))
    }

    fn truncate(&self, size: u64, pwm: u64) -> KernelResult<()> {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        let mut ramfs = RAMFS_DATA.lock();
        let rc = ramfs.truncate(self.inode_id, size, pwm);
        if rc == 0 {
            Ok(())
        } else {
            Err(KernelError::Io)
        }
    }

    fn seek(&self, offset: i64, whence: VfsSeekWhence, current_offset: u64) -> KernelResult<u64> {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        let ramfs = RAMFS_DATA.lock();
        let file_size = u64::from(ramfs.get_file_size(self.inode_id).unwrap_or(0));
        let new_offset = match whence {
            VfsSeekWhence::Set => offset.cast_unsigned(),
            VfsSeekWhence::Cur => current_offset.saturating_add(offset.cast_unsigned()),
            VfsSeekWhence::End => file_size.saturating_add(offset.cast_unsigned()),
        };
        Ok(new_offset)
    }

    fn is_dir(&self) -> bool {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        let ramfs = RAMFS_DATA.lock();
        // B06-09: 节点号范围按节点表当前长度判断, 用 VfsFileType::Dir 替代魔法数 1
        if (self.inode_id as usize) < ramfs.nodes.len() {
            ramfs.nodes[self.inode_id as usize].file_type == VfsFileType::Dir.as_u8()
        } else {
            false
        }
    }

    fn set_times(&self, _atime: u64, _mtime: u64, _pwm: u64) -> KernelResult<()> {
        // RamFS: 内存文件系统, 无持久时间戳, 直接返回成功
        Ok(())
    }

    fn node_id(&self) -> u32 {
        self.inode_id
    }

    fn mount_idx(&self) -> u32 {
        self.mount_idx
    }

    fn pread_inode(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        use crate::functions::fs::ramfs_core::RAMFS_DATA;
        let mut ramfs = RAMFS_DATA.lock();
        let (bytes_read, _) = ramfs.read_at_offset(self.inode_id, offset, buf, pwm);
        Ok(bytes_read)
    }
}

// ============================================================================
// Inode 构造工厂
// ============================================================================

/// 创建匿名 Inode 的 Arc 包装
#[must_use]
pub fn new_anonymous_inode() -> Arc<dyn Inode> {
    Arc::new(AnonymousInode::new())
}

/// 创建 `RamFS` Inode 的 Arc 包装
#[must_use]
pub fn new_ramfs_inode(inode_id: u32, mount_idx: u32, fs_id: u32) -> Arc<dyn Inode> {
    Arc::new(RamFsInode::new(inode_id, mount_idx, fs_id))
}
