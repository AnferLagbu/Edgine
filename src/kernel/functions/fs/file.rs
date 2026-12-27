#![deny(unsafe_code)]
#![deny(missing_docs)]
//! 统一 fd 对象接口 (`File` trait) + 文件系统薄适配器 (`RegularFile`)
//!
//! ## 设计立场
//!
//! fd 对象模型的单一 trait: 一切 fd 指向的对象 (常规文件 / 管道 / socket /
//! 事件对象) 都以 `Arc<dyn File>` 形态挂在 `OpenFileTable`. 与 `Inode` 的
//! 关系是**叠加适配, 不做继承** — 文件系统对象经 [`RegularFile`] 薄适配器
//! 桥接, `Inode` 保持文件系统中心语义 (readdir/truncate/chmod 等目录与
//! 元数据操作经 `File::as_inode` 回到 Inode).
//!
//! 阶段 2 收口: 抽象落地 (VFS 单分发点); 阶段 3 收口 8 个非 VFS 子系统迁移;
//! 阶段 4 收口: 全局 FD 编号规划层与 fd→槽位换算适配层已整体退役. 详见
//! `docs/design/fd-object-model-design.md`.

use alloc::sync::Arc;

use super::inode::Inode;
use super::vfs_types::{KernelResult, VfsFileType};

bitflags::bitflags! {
    /// poll 就绪事件位 — 数值与 Linux `<poll.h>` 对齐
    ///
    /// 用户态 ABI 兼容优先: 真实用户程序直接按这些位值使用, 内核内部不再
    /// 另造编码, 避免 syscall 边界翻译.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct PollEvents: i16 {
        /// 可读 (`POLLIN`)
        const IN = 1;
        /// 优先数据可读 (`POLLPRI`)
        const PRI = 2;
        /// 可写 (`POLLOUT`)
        const OUT = 4;
        /// 错误 (`POLLERR`)
        const ERR = 8;
        /// 挂断 (`POLLHUP`)
        const HUP = 16;
        /// fd 无效 (`POLLNVAL`)
        const NVAL = 32;
    }
}

/// 统一 fd 对象接口 — 与文件系统解耦.
///
/// 契约:
/// - `poll` 非阻塞、可重复调用, 返回值是请求位的子集 (`ERR`/`HUP` 可附加);
/// - `read_at`/`write_at` 不修改对象级偏移, 偏移由 `OpenFile` 管理;
/// - `release` 在最后一个引用关闭时调用, 且不持 `OpenFileTable` 锁.
pub trait File: Send + Sync + 'static {
    /// 从对象读取 (offset 由分发层提供).
    ///
    /// # Errors
    /// 偏移越界 / 权限不足 / 底层 I/O 失败时返回 `KernelError` (由实现者决定).
    fn read_at(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize>;

    /// 向对象写入 (offset 由分发层提供).
    ///
    /// # Errors
    /// 只读对象 / 容量不足 / 底层 I/O 失败时返回 `KernelError` (由实现者决定).
    fn write_at(&self, offset: u64, buf: &[u8], pwm: u64) -> KernelResult<usize>;

    /// 就绪查询: 输入请求位, 返回就绪位 (非阻塞, 可重复调用).
    fn poll(&self, events: PollEvents) -> PollEvents;

    /// 稳定唤醒 token — 非 0 表示对象可作为 epoll 兴趣的唤醒键.
    ///
    /// 默认 `0`: 仅按 fd 唤醒. timerfd 等匿名对象返回对象级稳定令牌, 使
    /// `dup` 别名与多个 epoll 兴趣共享同一唤醒源, 不依赖数值 fd 复用.
    fn wake_token(&self) -> u64 {
        0
    }

    /// 对象控制 (ioctl / socket option 统一入口).
    ///
    /// # Errors
    /// 命令号不支持或参数非法时返回 `KernelError`; `NotSupported` 表示对象
    /// 不处理该命令, 由调用方回落到默认策略.
    fn io_control(&self, cmd: u32, arg: usize) -> KernelResult<usize>;

    /// 最后一个引用关闭时回收对象资源 (在 `OpenFileTable` 锁外调用).
    fn release(&self) {}

    /// 对象类型 (`fstat` 的 `st_mode` 派生 + `/proc` 展示).
    fn file_type(&self) -> VfsFileType;

    /// 是否为终端设备对象 (`/dev/tty` / `/dev/console`).
    ///
    /// `VT_ACTIVATE` 等 tty 专属 ioctl 用它拒绝普通文件/设备的误用.
    fn is_terminal(&self) -> bool {
        false
    }

    /// 名字/描述 (默认无名; socket 等对象可给出 `socket:[ino]` 形态).
    fn name(&self) -> Option<&str> {
        None
    }

    /// 前进型读取 (管道 / uart 类一次性流); 默认 `None` = 走 [`File::read_at`].
    fn read_forward(&self, _buf: &mut [u8]) -> Option<KernelResult<usize>> {
        None
    }

    /// 非 seekable 判据: 为 `true` 时 `lseek` 返回 ESPIPE.
    fn stream(&self) -> bool {
        false
    }

    /// 桥接回文件系统 Inode (目录 / 元数据操作经此); 非文件对象返回 `None`.
    fn as_inode(&self) -> Option<&dyn Inode> {
        None
    }

    /// 文件映射后端凭据 (`mmap` 文件映射的合法性判据); 默认不可映射.
    fn mmap_backing(&self) -> Option<MmapBacking> {
        None
    }

    /// 共享对象映射钩子: 返回 `offset` / 页对齐长度 `len` 对应的共享页对象
    /// 与对象内基址; 默认 `None`, 走页缓存文件映射路径.
    ///
    /// 供 DRM dumb buffer 与 memfd 一类自带共享页后备的对象使用; `mmap` 在
    /// 解析到 `Some` 时要求 `MAP_SHARED` 并直接建立共享匿名映射, 不再进入
    /// 页缓存路径.
    fn mmap_shared_object(
        &self,
        _offset: u64,
        _len: usize,
    ) -> Option<super::inode::MmapSharedObject> {
        None
    }

    /// 对象在 VFS inode 命名空间 (`pcache` / `inotify` 键空间) 中的编号.
    ///
    /// 默认 `None`: 伪 inode 对象 (管道端点等) 的编号是合成值, 不是命名空间
    /// 成员, 不得作为 `pcache` / `inotify` 的键. 与 [`File::mmap_backing`] 的
    /// 「可映射」判据不同 — 目录 / 设备是真实命名空间成员 (可作 inotify 事件
    /// 源), 但不可作文件映射.
    fn inode_namespace_id(&self) -> Option<u32> {
        None
    }

    /// 打开时绑定的 VFS 视图路径（`fchdir` 用）.
    ///
    /// 仅路径打开的文件系统对象提供；匿名对象/句柄重开返回 `None`.
    fn open_path(&self) -> Option<&str> {
        None
    }

    /// 类型擦除入口 — 需要对象特有方法 (socket 协议操作) 时按具体类型下转型.
    ///
    /// 通用 `read_at` / `write_at` / `io_control` 只承载无需多参数的请求;
    /// `socket(2)` 系 syscall 的入参组合超出 `io_control` 的 `(u32, usize)` 面,
    /// 由 syscall 层 `downcast_ref` 到对象后走对象方法, 避免在 functions 层
    /// 恢复裸指针.
    fn as_any(&self) -> &dyn core::any::Any;
}

/// 文件映射后端凭据 — 可作为页缓存后端的对象提供的命名空间键.
///
/// `mmap` 只接受**常规文件内容的页缓存后端**: 管道 / 事件对象等虽同样报告
/// `VfsFileType::File`, 但其 inode 编号是伪命名空间 (或根本没有), 绝不能落进
/// `pcache` 的 inode 键空间. 是否存在本凭据由对象自行声明, 不使用类型或
/// `inode_id` 数值猜测.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MmapBacking {
    /// 页缓存命名空间键 (对象真实 inode 编号)
    pub inode_id: u32,
    /// 缺页回填时的文件系统挂载点 (`None` = 无挂载点, 如 memfd)
    pub mount_idx: Option<usize>,
}

/// 文件系统对象 → [`File`] 的薄适配器.
///
/// `read_at`/`write_at` 直转 `Inode`; `poll` 对有效对象恒报请求的 `IN|OUT`
/// (内容常驻内存); 目录 / 设备 / 符号链接的差异化就绪位由 epoll 的
/// `VfsPollPolicy` 承担, 本适配器不改写该路径.
pub struct RegularFile {
    /// 文件系统 Inode
    inode: Arc<dyn Inode>,
    /// 对象类型 — 构造时由 `stat` 派生 (失败按普通文件)
    file_type: VfsFileType,
    /// 打开时绑定的权限主体 (供 ioctl 权限判定)
    pwm: u64,
    /// 路径打开时的归一化视图路径快照（`fchdir` 用；不随 rename/unlink 更新）
    open_path: Option<alloc::string::String>,
}

impl RegularFile {
    /// 包装文件系统 Inode, 对象类型由 `stat` 派生.
    #[must_use]
    pub fn new(inode: Arc<dyn Inode>, pwm: u64) -> Self {
        Self::new_at_path(inode, pwm, None)
    }

    /// 包装 Inode 并记录打开时的视图路径（供 `fchdir`）.
    #[must_use]
    pub fn new_at_path(
        inode: Arc<dyn Inode>,
        pwm: u64,
        open_path: Option<alloc::string::String>,
    ) -> Self {
        let file_type = inode
            .stat(pwm)
            .ok()
            .and_then(|stat| VfsFileType::from_u8(stat.file_type))
            .unwrap_or(VfsFileType::File);
        Self {
            inode,
            file_type,
            pwm,
            open_path,
        }
    }
}

impl File for RegularFile {
    fn read_at(&self, offset: u64, buf: &mut [u8], pwm: u64) -> KernelResult<usize> {
        self.inode.read(offset, buf, pwm)
    }

    fn write_at(&self, offset: u64, buf: &[u8], pwm: u64) -> KernelResult<usize> {
        self.inode.write(offset, buf, pwm)
    }

    fn poll(&self, events: PollEvents) -> PollEvents {
        // 委派给 Inode: 默认实现保持常规对象恒可读可写, 设备/事件流可按队列
        // 状态只报告实际就绪的方向.
        self.inode.poll_events(events)
    }

    fn wake_token(&self) -> u64 {
        self.inode.wake_token()
    }

    fn io_control(&self, cmd: u32, arg: usize) -> KernelResult<usize> {
        // 委派给 Inode; 未实现控制面的文件系统返回 NotSupported,
        // 由 syscall 层回落终端/默认策略 (保持既有 ENOTTY 语义).
        self.inode.io_control(cmd, arg, self.pwm)
    }

    fn file_type(&self) -> VfsFileType {
        self.file_type
    }

    fn is_terminal(&self) -> bool {
        self.inode.is_terminal()
    }

    fn as_inode(&self) -> Option<&dyn Inode> {
        Some(&*self.inode)
    }

    fn inode_namespace_id(&self) -> Option<u32> {
        if self.inode.mount_idx() == u32::MAX {
            None
        } else {
            Some(self.inode.node_id())
        }
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }

    fn open_path(&self) -> Option<&str> {
        self.open_path.as_deref()
    }

    fn mmap_backing(&self) -> Option<MmapBacking> {
        // 仅常规文件内容有页缓存后端; 目录 / 设备 / 符号链接不可作文件映射.
        if self.file_type != VfsFileType::File {
            return None;
        }
        let mount = self.inode.mount_idx();
        // 无挂载点哨兵表示伪/匿名 inode：没有可解析的 FileSystem 后端，
        // 不能作为 pcache 文件映射后端（memfd 由 `mmap_shared_object` 承载）.
        if mount == u32::MAX {
            return None;
        }
        Some(MmapBacking {
            inode_id: self.inode.node_id(),
            mount_idx: usize::try_from(mount).ok(),
        })
    }

    fn mmap_shared_object(
        &self,
        offset: u64,
        len: usize,
    ) -> Option<super::inode::MmapSharedObject> {
        self.inode.mmap_shared_object(offset, len)
    }
}
