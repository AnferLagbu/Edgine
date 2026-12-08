//! VFS 操作契约 trait — functions 实现, privileged 消费
//!
//! 阶段 4a (DECISION-W): VFS 子系统整体下沉 functions 的「契约先行」前置.
//! privileged 保留机制面在过渡期经 `VfsOps` 契约访问 VFS 逻辑, functions 于
//! `fs::init` 注册实现替换内建回退; 4b 下沉实现时消费点无需再改签名.
//!
//! ## 设计
//!
//! - trait 定义在 privileged, 方法签名仅含 POD / privileged 类型
//!   (`u32`/`i32`/`u64`/`usize`/`&mut [u8]`/`Option<POD>`), 不引用 functions
//!   具象类型 (如 `OpenFile`), 保证依赖单向.
//! - privileged 提供默认回退 (`FallbackVfsOps`), 全部为空操作 (no-op).
//! - functions 在 `fs::init` 中经 `register_vfs_ops()` 注册实现.
//!
//! ## 阶段 4b 变更
//!
//! VFS 具象实现已下沉 `functions::fs`, privileged 侧不再持有可转发的机制函数,
//! `FallbackVfsOps` 由「转发 privileged/fs 函数」改为「全 no-op 桩」.

/// VFS 操作契约 — functions 实现, privileged 消费
///
/// 所有方法均为 POD 边界, 不暴露 functions 具象类型.
pub trait VfsOps: Send + Sync {
    /// 释放指定进程持有的全部文件锁 (flock + POSIX 锁).
    fn release_pid_locks(&self, pid: u32);

    /// 关闭当前进程 fd 表的全部 fd (进程退出路径).
    fn close_all_fds(&self);

    /// 关闭当前进程标记 CLOEXEC 的 fd (execve 成功路径).
    fn close_cloexec_fds(&self);

    /// 递增指定 `OpenFile` handle 的引用计数 (fork 继承路径).
    fn inc_open_file_ref(&self, handle_id: u32);

    /// 递减指定 `OpenFile` handle 的引用计数 (fork 失败回滚路径).
    ///
    /// 仅用于撤销 [`VfsOps::inc_open_file_ref`] 的增量: 此时 fd 从未暴露给
    /// 用户, 无需 pcache 失效 / inotify / fd 通知等关闭副作用.
    fn dec_open_file_ref(&self, handle_id: u32);

    /// 查询 fd 对应的 VFS 文件类型.
    ///
    /// 返回 `None` 表示 fd 非法或未映射; `Some(ft)` 为 `VfsFileType` 原始字节.
    fn fd_file_type(&self, fd: i32) -> Option<u8>;

    /// 查询非 inode 承载对象 (eventfd 等) 的 poll 就绪位.
    ///
    /// 返回 `None` 表示 fd 由 inode 承载 (消费点继续走
    /// [`VfsOps::fd_file_type`] + `VfsPollPolicy`); `Some(raw)` 为对象
    /// `File::poll` 的原始就绪位 (Linux `POLL*` 编码).
    fn fd_poll_special(&self, fd: i32, events: u32) -> Option<u32>;

    /// 查询 fd 的 `(OpenFile handle, 对象唤醒 token)`.
    ///
    /// 返回 `None` 表示 fd 非法; token 为 `0` 表示该对象没有对象级唤醒键.
    /// epoll 在 ADD 时记录 handle 与 token, 后续按 token 唤醒、按 handle 求值,
    /// 不依赖数值 fd 在 dup/close 后仍指向同一对象.
    fn fd_watch_token(&self, _fd: i32) -> Option<(u32, u64)> {
        None
    }

    /// 把 `pid` 登记到 `fd` 对应的对象级唤醒源 (管道端点队列 / 对象 token / fd 槽).
    ///
    /// 供 `epoll_wait` 在挂入实例等待队列时一并登记: 否则管道写端等其他 fd
    /// 上的 I/O 只会唤醒对象队列, 按裸 fd 号匹配的 `epoll_pwake` 找不到监听方.
    /// 返回 `true` 表示至少登记到一处唤醒源.
    fn fd_wait_register(&self, _fd: i32, _pid: u32) -> bool {
        false
    }

    /// 撤销 `pid` 在对象级唤醒源上的全部登记 (管道队列等按 pid 清理).
    ///
    /// 与 [`VfsOps::fd_wait_register`] 配对; 默认无人登记时为空操作.
    fn fd_wait_unregister(&self, _pid: u32) {}

    /// 按 `OpenFile` handle 查询非 inode 承载对象的 poll 就绪位.
    ///
    /// 供 epoll 在 dup 别名或原 fd 已关闭但 `OpenFile` 仍存活时求值; 返回
    /// `None` 表示 handle 非法或对象由 inode 承载.
    fn open_file_poll(&self, _handle_id: u32, _events: u32) -> Option<u32> {
        None
    }

    /// 从 inode 读取数据到缓冲区 (mmap demand paging 路径).
    ///
    /// 返回实际读取字节数, 负数表示错误.
    fn pread_inode(
        &self,
        mount_idx: Option<usize>,
        inode_id: u32,
        offset: u64,
        dst: &mut [u8],
        pwm: u64,
    ) -> i32;
}

/// 框架内建回退实现 — 全部为空操作
///
/// 在 functions 注册实现之前使用 (早期启动阶段). 阶段 4b 起 VFS 具象实现
/// 已下沉 functions, privileged 内不再持有可转发的机制函数, 故此处全部 no-op.
///
/// # 回退安全性
///
/// 早期启动阶段早于任何 fd / 文件锁 / mmap 使用, 消费点仅可能在
/// `functions::fs::init` 前被调用:
/// - `release_pid_locks` / `close_all_fds` / `close_cloexec_fds` /
///   `inc_open_file_ref` / `dec_open_file_ref`: 此时无进程持有 fd 或锁, no-op 语义正确.
/// - `fd_file_type`: 返回 `None` 表示 fd 非法, 消费点 (`epoll`) 会走错误分支.
/// - `pread_inode`: 返回 `0`, 消费点 (`mm/page_fault`) 依 `n > 0` 判定成功,
///   `n <= 0` 保持零页填充, 语义安全.
//
// SIMPLIFIED: FallbackVfsOps 全部空实现; 影响面为「functions 未注册 VfsOps 前的早期启动窗口」; 若未来出现 boot 早期即需 VFS 能力的路径, 需为对应方法补 privileged 侧最小机制实现.
pub struct FallbackVfsOps;

impl VfsOps for FallbackVfsOps {
    fn release_pid_locks(&self, _pid: u32) {}

    fn close_all_fds(&self) {}

    fn close_cloexec_fds(&self) {}

    fn inc_open_file_ref(&self, _handle_id: u32) {}

    fn dec_open_file_ref(&self, _handle_id: u32) {}

    fn fd_file_type(&self, _fd: i32) -> Option<u8> {
        None
    }

    fn fd_poll_special(&self, _fd: i32, _events: u32) -> Option<u32> {
        None
    }

    fn fd_watch_token(&self, _fd: i32) -> Option<(u32, u64)> {
        None
    }

    fn open_file_poll(&self, _handle_id: u32, _events: u32) -> Option<u32> {
        None
    }

    fn pread_inode(
        &self,
        _mount_idx: Option<usize>,
        _inode_id: u32,
        _offset: u64,
        _dst: &mut [u8],
        _pwm: u64,
    ) -> i32 {
        0
    }
}

static FALLBACK_VFS_OPS: FallbackVfsOps = FallbackVfsOps;

/// 全局 VFS 操作契约注册表 — functions 经 `register_vfs_ops` 注册
static VFS_OPS: crate::privileged::sync::OnceLock<&'static dyn VfsOps> =
    crate::privileged::sync::OnceLock::new();

/// 注册 VFS 操作实现 (由 `functions::fs::init` 调用)
///
/// 只能注册一次; 重复注册返回 `Err`.
/// # Errors
/// 实现已被注册过时返回 Err。
pub fn register_vfs_ops(ops: &'static dyn VfsOps) -> Result<(), &'static dyn VfsOps> {
    match VFS_OPS.set(ops) {
        Ok(()) => Ok(()),
        Err(existing) => Err(existing),
    }
}

/// 获取当前 VFS 操作实现 (未注册时返回内建回退)
#[inline]
pub fn current_vfs_ops() -> &'static dyn VfsOps {
    match VFS_OPS.get() {
        Some(&ops) => ops,
        None => &FALLBACK_VFS_OPS,
    }
}
