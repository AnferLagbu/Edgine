//! VFS 句柄 (fd) 操作 — 从 `api.rs` 拆出的物理子模块
//!
//! 归属: fd 句柄相关函数 (open/close/read/write/seek/readdir/truncate/
//! fstat/fchmod/fchown/dup/dup2) 及其 safe 包装与 fd 表操作. `api.rs` 通过
//! `pub use handle::*;` 保持对外调用路径不变.

#![deny(missing_docs)]

use super::api::{
    PCACHE_FAST_MAX_BYTES, PCACHE_FAST_MIN_BYTES, ptr_to_str, split_parent_name, with_cstr,
};
use super::inode::Inode;
use super::open_file_table::OPEN_FILE_TABLE;
use super::open_guard::{OpenSource, authorize_open};
use super::vfs_manager::VFS_MANAGER;
use super::vfs_types::{
    FileSystem, KernelError, OpenFile, VFS_MAX_PATH, VfsDirEntry, VfsFileType, VfsOpenFlags,
    VfsSeekWhence, VfsStat,
};
use crate::privileged::fd_notify;
use crate::privileged::mm::{PAGE_SIZE, copy_user::copy_to_user, pcache};
use crate::privileged::userptr::{UserReadPtr, UserWritePtr};

use super::subject;
use super::vfs_types::SubjectId;
/// 通过本地 fd 取当前进程 fd 表 (权威表) 的 `OpenFile` `handle_id`.
///
/// 内联全限定路径调用 `privileged::proc::with_current_fd_table`, 避免新增
/// `fs → proc` 的 `use` 依赖 (耦合审计)。无进程上下文 (host 侧单测) 返回 None。
fn current_fd_handle(fd_idx: usize) -> Option<u32> {
    crate::privileged::proc::with_current_fd_table(|t| t.get_handle_id(fd_idx)).flatten()
}

/// fd 是否指向非 inode 承载的特殊对象 (eventfd 等).
///
/// 该判据供: 写循环对特殊对象短写即停 / sendfile 排除特殊对象 / 特殊对象
/// I/O 后通知 epoll 重新求值.
#[must_use]
pub fn vfs_is_special_fd(fd: u32) -> bool {
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return false;
    };
    OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| open_file.as_inode().is_none())
        .unwrap_or(false)
}

/// 对象 I/O 是否可能改变 epoll 就绪态 (管道端点 / 非 inode 特殊对象).
///
/// 普通文件内容恒可读可写, 就绪态不随 I/O 变化, 无需通知.
fn fd_event_may_change(open_file: &OpenFile) -> bool {
    open_file.is_pipe_endpoint() || open_file.as_inode().is_none()
}

// ============================================================================
// VFS 核心接口 (内部)
// ============================================================================

/// 发布已打开的对象 — 唯一 publish 出口: 判定 → `OpenFile` → 全局表 → per-process fd.
///
/// `source` 区分路径打开与句柄打开; 判定统一走 [`authorize_open`] (T-1: 判定入口唯一).
///
/// # Errors
/// 判定拒绝返回对应 `KernelError`; 全局表满返回 `NoMemory`; fd 表满或无进程
/// 上下文返回 `ProcessFileLimit` (已回收全局表条目).
pub(super) fn publish_opened_inode(
    inode: alloc::sync::Arc<dyn Inode>,
    flags: u32,
    pwm: u64,
    cloexec: bool,
    source: OpenSource,
    open_path: Option<&str>,
) -> Result<usize, KernelError> {
    authorize_open(pwm, source)?;
    // Plan B: fs_open / fs_create 直接返回 Inode trait object, 经 RegularFile 适配为 File
    let open_file = match open_path {
        Some(p) => OpenFile::new_at_path(inode, flags, pwm, alloc::string::String::from(p)),
        None => OpenFile::new(inode, flags, pwm),
    };
    let handle_id = OPEN_FILE_TABLE
        .alloc(open_file)
        .ok_or(KernelError::NoMemory)?;
    // B-9.5: 在 per-process fd 表 (Process.fd_table, 权威表) 分配本地 fd.
    // 元数据 (node_id/flags/offset) 统一由共享 OpenFile 承载, 不写入全局 fd 表.
    // 无进程上下文 (host 侧单测) 时按 fd 表满处理并回收全局表条目.
    if let Some(fd_idx) =
        crate::privileged::proc::with_current_fd_table(|t| t.alloc_fd(handle_id, cloexec)).flatten()
    {
        Ok(fd_idx)
    } else {
        OPEN_FILE_TABLE.close(handle_id);
        Err(KernelError::ProcessFileLimit)
    }
}

/// 打开文件 — VFS 核心实现 (trait object 分发).
///
/// 归一化用户路径 + 解析挂载点后调用 `fs_open`; 目标不存在且带 `CREAT`
/// 时改走 `fs_create`. 成功返回本地 fd, 失败返回负 errno. `CLOEXEC` 从
/// `flags` 剥离, 作为 fd 级标志交由 per-process fd 表保存.
pub extern "C" fn vfs_open_internal(path: *const u8, flags: u32, pwm: u64) -> i32 {
    // CLOEXEC 是 fd 级标志 (fcntl F_GETFD/F_SETFD 语义), 不属于文件状态标志;
    // 从 flags 中剥离, 避免其经 OpenFile::get_flags 被 F_GETFL 误报.
    let cloexec = (flags & VfsOpenFlags::CLOEXEC.bits()) != 0;
    let flags = flags & !VfsOpenFlags::CLOEXEC.bits();
    let path = ptr_to_str(path);
    let mut pbuf = [0u8; VFS_MAX_PATH];
    let Some(path) = VFS_MANAGER.resolve_user_path(path, &mut pbuf) else {
        return -1;
    };

    let Some((mount_idx, _fs_type, fs_opt)) = VFS_MANAGER.resolve_mount_fs(path) else {
        return -1;
    };
    let rel_path = VFS_MANAGER.get_relative_path(path, mount_idx);

    // E6-4: trait object 分发 (优先于 fs_type match)
    if let Some(fs) = fs_opt {
        match fs.fs_open(rel_path, flags, SubjectId::new(pwm)) {
            Ok(inode) => {
                match publish_opened_inode(inode, flags, pwm, cloexec, OpenSource::Path, Some(path))
                {
                    Ok(fd_idx) => crate::functions::intcast::low_i32_from_usize(fd_idx),
                    Err(_) => -1,
                }
            }
            Err(KernelError::FileNotFound) if (flags & VfsOpenFlags::CREAT.bits()) != 0 => {
                // CREAT: 文件不存在, 尝试创建
                let (parent_path, name) = split_parent_name(rel_path);
                match fs.fs_create(parent_path, name, SubjectId::new(pwm)) {
                    Ok(inode) => {
                        let inode_id = inode.node_id();
                        let Ok(fd_idx) = publish_opened_inode(
                            inode,
                            flags,
                            pwm,
                            cloexec,
                            OpenSource::Path,
                            Some(path),
                        ) else {
                            return -1;
                        };

                        // inotify: 父目录 IN_CREATE + 新文件 IN_OPEN
                        // 父目录解析失败时不发事件 (0 不是「无父目录」的合法键)
                        if let Some(parent_ino) = fs.fs_resolve_path(parent_path) {
                            super::inotify::inotify_notify(
                                parent_ino,
                                super::inotify::IN_CREATE,
                                name,
                                false,
                            );
                        }
                        super::inotify::inotify_notify(
                            inode_id,
                            super::inotify::IN_OPEN,
                            "",
                            false,
                        );
                        crate::functions::intcast::low_i32_from_usize(fd_idx)
                    }
                    Err(_) => -1,
                }
            }
            Err(e) => e.as_i32(),
        }
    } else {
        // E6-5: fallback 已移除, 所有文件系统均通过 trait object 分发
        KernelError::NotSupported.as_i32()
    }
}

/// 释放一个 `OpenFile` 引用并触发全部关闭副作用
///
/// `close(2)` 与 `dup2(2)` 覆盖旧 fd 是同一语义: 递减引用计数, 对象关联
/// inode 时失效其 pcache 缓存页、按打开模式通知 inotify `IN_CLOSE_*`,
/// 并唤醒该 fd 的 epoll 等待者. 两处共用本入口, 避免 dup2 直连
/// `OPEN_FILE_TABLE.close` 绕开副作用链.
fn release_open_file(handle_id: u32, fd_idx: u32) {
    // B-9.5: 元数据改源 OpenFile (退役全局 VfsManager.fd_table 的 node_id/flags 副本)
    let (node_id, flags) = OPEN_FILE_TABLE
        .with_file(handle_id, |of| {
            (of.file().inode_namespace_id(), of.get_flags())
        })
        .unwrap_or((None, 0));

    // 减少 OpenFile 引用计数 (POSIX dup 语义)
    OPEN_FILE_TABLE.close(handle_id);

    // B2: 释放该 fd 关联 inode 的全部 pcache 缓存页, 并通知 inotify 关闭事件.
    // 非 inode 命名空间对象 (eventfd / signalfd / 管道伪 inode) 两者都跳过.
    if let Some(node_id) = node_id {
        pcache::pcache_invalidate_inode(node_id);
        // inotify: 文件关闭通知
        let close_mask = if (flags & VfsOpenFlags::WRONLY.bits()) != 0
            || (flags & VfsOpenFlags::RDWR.bits()) != 0
        {
            super::inotify::IN_CLOSE_WRITE
        } else {
            super::inotify::IN_CLOSE_NOWRITE
        };
        super::inotify::inotify_notify(node_id, close_mask, "", false);
    }
    // C1: fd 关闭 → 唤醒该 fd 注册的所有 epoll 等待者 (EPOLLHUP|EPOLLERR)
    fd_notify::notify_fd_close(fd_idx.cast_signed());
}

// 注意: 保持 Rust ABI — vfs_close_internal 为内核内部调用 (fd 表原子回收),
//        TD-03 契约测试按 Rust ABI 签名匹配该函数体.
/// 关闭 fd — 原子 claim-and-clear 后释放 `OpenFile` 引用.
///
/// 幂等: 无进程上下文 / fd 未使用 / 已关闭均返回 0. 关闭路径同时触发
/// pcache 失效、inotify `IN_CLOSE_*` 通知与 epoll 等待者唤醒
/// (副作用实现见 `release_open_file`, 与 dup2 覆盖共享).
#[must_use]
pub fn vfs_close_internal(fd_idx: u32) -> i32 {
    let fd_idx_us = fd_idx as usize;
    // TD-03: 原子 claim-and-clear — FdTable::close_fd 在同一临界区内快照 handle_id
    // 并清空槽位 (entries→u32::MAX, cloexec→false), 避免双核同时 close 同一 fd
    // 导致 pcache/inotify 二次触发. 未使用 fd 或越界返回 None, 天然保持幂等.
    let snapshot = crate::privileged::proc::with_current_fd_table(|t| t.close_fd(fd_idx_us));
    let Some(Some(handle_id)) = snapshot else {
        // 无进程上下文 (host 侧单测), 或 fd 已关闭/未使用 → 跳过全部副作用
        return 0;
    };

    release_open_file(handle_id, fd_idx);
    0
}

/// 关闭全部标记 CLOEXEC 的 fd — execve 成功路径调用 (POSIX close-on-exec)。
///
/// 带 `FD_CLOEXEC` 的 fd 在 exec 成功后关闭, 其余保留。
/// 先收集 CLOEXEC fd 索引再逐个 `vfs_close_internal`, 避免持 `FdTable`
/// 锁递归 (`vfs_close_internal` 内部会再次获取同一把锁 → 自锁死)。
pub fn vfs_close_cloexec_fds() {
    let targets: alloc::vec::Vec<u32> = crate::privileged::proc::with_current_fd_table(
        crate::privileged::proc::FdTable::get_cloexec_fds,
    )
    .unwrap_or_default()
    .into_iter()
    .map(crate::functions::intcast::low_u32_from_usize)
    .collect();
    for fd in targets {
        let rc = vfs_close_internal(fd);
        // 幂等关闭对有效 fd 恒返回 0; 绑定消费 #[must_use] 并守护该契约
        debug_assert_eq!(rc, 0, "close 幂等路径必须返回 0");
    }
}

/// 关闭当前进程 fd 表的全部 fd — 进程退出路径调用。
///
/// B-9.5: per-process fd 表权威化后, 进程退出须逐 fd 释放 `OpenFile` 引用
/// (递减引用计数) 并触发 pcache 失效 / inotify / fd 通知, 否则全局
/// `OPEN_FILE_TABLE` 槽位泄漏。先收集 fd 索引再逐个 `vfs_close_internal`,
/// 避免持 `FdTable` 锁递归 (`vfs_close_internal` 内部会再次获取同一把锁)。
/// 无进程上下文时为空操作。
pub fn vfs_close_all_fds() {
    let targets: alloc::vec::Vec<u32> = crate::privileged::proc::with_current_fd_table(
        crate::privileged::proc::FdTable::get_all_fds,
    )
    .unwrap_or_default()
    .into_iter()
    .map(|(local, _)| crate::functions::intcast::low_u32_from_usize(local))
    .collect();
    for fd in targets {
        let rc = vfs_close_internal(fd);
        // 幂等关闭对有效 fd 恒返回 0; 绑定消费 #[must_use] 并守护该契约
        debug_assert_eq!(rc, 0, "close 幂等路径必须返回 0");
    }
}

/// pcache 快路径判据 — 仅「inode 命名空间成员 + 4KB 对齐整页 + 页数在上限内」成立.
///
/// 返回 `(node_id, 首页号)`; `None` = 走 `File` 对象分发慢路径.
/// 伪 inode 对象 (eventfd / signalfd / 管道端点) 不声明命名空间键, 必须落
/// `None`: 它们的编号是合成值, 若用作 pcache 键会与真实 inode 命名空间混淆.
fn pcache_fast_target(node_id: Option<u32>, count: u32, offset: u64) -> Option<(u32, u64)> {
    let node_id = node_id?;
    let is_aligned_4k = u64::from(count) >= PCACHE_FAST_MIN_BYTES as u64
        && u64::from(count) <= PCACHE_FAST_MAX_BYTES as u64
        && u64::from(count).is_multiple_of(PAGE_SIZE)
        && offset.is_multiple_of(PAGE_SIZE);
    is_aligned_4k.then_some((node_id, offset / PAGE_SIZE))
}

/// VFS 读核心 — 以切片作为目标缓冲 (用户/内核路径共用).
///
/// 用户路径 (`vfs_read_internal`) 先经 `UserWritePtr` 校验; 内核路径
/// (`vfs_read_kernel`) 由调用方保证切片有效, 用于管道/sendfile 等内核 bounce
/// 缓冲 (内核地址无法通过 `UserWritePtr::checked_new`).
fn vfs_read_slice(fd_idx: u32, dst: &mut [u8]) -> i32 {
    let count = crate::functions::intcast::low_u32_from_usize(dst.len());
    // Plan B: 通过 OpenFile 的 Inode trait 执行 I/O
    // 获取 handle_id (B-9.5: 源自 per-process fd 表, 权威表)
    let Some(handle_id) = current_fd_handle(fd_idx as usize) else {
        return KernelError::BadFd.as_vfs_ret();
    };

    // 通过 OpenFile 获取 offset 和 Inode.
    // 就绪变化通知只带出标志、锁释放后再发出: `with_file` 闭包持
    // `OpenFileTable` 自旋锁, 而 epoll 回调的就绪重算 (`fd_poll_special`)
    // 会再次取同一把锁 (不可重入) → 自锁死.
    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let offset = open_file.get_offset();
        let pwm = open_file.pwm;

        // B2: pcache 快路径 — 仅 inode 命名空间成员可进 (伪 inode 无命名空间键)
        if let Some((node_id, first_pi)) =
            pcache_fast_target(open_file.file().inode_namespace_id(), count, offset)
        {
            let npages = (u64::from(count) / PAGE_SIZE) as usize;

            let mut all_hit = true;
            for i in 0..npages {
                if pcache::pcache_lookup(node_id, first_pi + i as u64).is_none() {
                    all_hit = false;
                    break;
                }
            }

            if all_hit {
                let mut all_ok = true;
                for i in 0..npages {
                    // 4KB 对齐保证该分片落在 dst 内
                    let part = &mut dst[i * crate::functions::intcast::usize_from_u64(PAGE_SIZE)
                        ..(i + 1) * crate::functions::intcast::usize_from_u64(PAGE_SIZE)];
                    if !pcache::pcache_read_to_slice(node_id, first_pi + i as u64, part) {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    return (count.cast_signed(), false);
                }
            }
        }

        // 慢速路径: File 对象分发 (前进型流优先 read_forward; 错误保留 errno,
        // 管道 EAGAIN/EPIPE/ESPIPE 依赖此传播)
        let file = open_file.file();
        let result = match file.read_forward(dst) {
            Some(result) => result,
            None => file.read_at(offset, dst, pwm),
        };
        let mut notify = false;
        let ret = result.map_or_else(KernelError::as_vfs_ret, |n| {
            let new_offset = offset + n as u64;
            open_file.set_offset(new_offset);
            // 管道 / 特殊对象读走数据 ⇒ 就绪状态可能变化 (普通文件就绪态恒定)
            notify = fd_event_may_change(open_file);
            crate::functions::intcast::low_i32_from_usize(n)
        });
        (ret, notify)
    });

    let Some((ret, notify)) = result else {
        return KernelError::BadFd.as_vfs_ret();
    };
    if notify {
        fd_notify::notify_fd_event(fd_idx.cast_signed());
    }
    ret
}

/// 读 fd — 用户缓冲入口.
///
/// 用户内存经 `UserWritePtr` 校验 (I4) 后转 `vfs_read_slice`; 成功返回
/// 读取字节数, 失败返回负 errno.
pub extern "C" fn vfs_read_internal(fd_idx: u32, buf: *mut u8, count: u32) -> i32 {
    if buf.is_null() || count == 0 {
        return -1;
    }

    // I4: 用户内存经 privileged 安全代理 (可写预检 + 单页直射/跨页暂存窗口)
    let Some(mut user_buf) = UserWritePtr::checked_new(buf, count as usize) else {
        return -1;
    };

    let ret = vfs_read_slice(fd_idx, user_buf.as_mut_slice());
    if ret < 0 {
        return ret;
    }
    // 暂存形态在此一次性写回用户内存; 直射形态数据已就位.
    if !user_buf.commit(crate::functions::intcast::usize_from_i32(ret)) {
        return -1;
    }
    ret
}

/// 内核缓冲读 — 调用方持有内核内存, 不经用户指针校验.
///
/// 供 functions 层内部 I/O 复用 (`sendfile/splice/copy_file_range` 等).
pub fn vfs_read_kernel(fd: u32, dst: &mut [u8]) -> i32 {
    if dst.is_empty() {
        return KernelError::InvalidArgument.as_vfs_ret();
    }
    vfs_read_slice(fd, dst)
}

/// 按挂载点索引取已挂载的 `FileSystem` (调用方持有返回的 `'static` 引用).
///
/// 单点封装 `VFS_MANAGER.fs_by_mount_idx`: 按 inode 寻址的读写路径共用,
/// 并在当前进程的挂载命名空间表内解析槽位.
fn fs_for_mount(mount_idx: Option<usize>) -> Option<&'static dyn FileSystem> {
    let mount_idx = u32::try_from(mount_idx?).ok()?;
    VFS_MANAGER.fs_by_mount_idx(mount_idx)
}

/// 按 `inode_id` 直接读取文件数据 (B2: mmap prewarm 用)
///
/// 区别于 `vfs_read_internal`: 不依赖 fd, 而是按 inode 寻址.
/// 用于 mmap 创建 VMA 时, 同步预热 Page Cache (prewarm 全部页).
///
/// 参数:
/// - `node_id`: ramfs 内部 inode 编号
/// - `file_offset`: 文件内字节偏移 (调用方保证页对齐)
/// - `dst`: 目标缓冲区 (长度由调用方提供, 通常为 `PAGE_SIZE`)
/// - `pwm`: 权限字; 由 `pwm_has_capability` / `check_privilege` 在内部做权限校验,
///   0 表示无会话,privileged 层 ramfs.read 应当返回 EACCES 而非降级为管理员。
///
/// 返回: 实际读取字节数, 负数表示错误.
// 注意: 保持 Rust ABI — 参数含 `Option<usize>` / `&mut [u8]` 等非 FFI-safe 类型
pub fn vfs_pread_inode(
    mount_idx: Option<usize>,
    node_id: u32,
    file_offset: u64,
    dst: &mut [u8],
    pwm: u64,
) -> i32 {
    // P3-I-19: 走 FileSystem trait 分发. 旧实现直接访问 RAMFS_DATA,
    // 非 RamFS (EGFS/DevFS 等) 挂载 mmap 时无法工作. 现按 mount_idx
    // 派发, 无挂载则返回 -1 (EIO). mmap prewarm 由 page_fault 传入
    // vma.mount_idx (mmap 时已解析).
    let Some(fs) = fs_for_mount(mount_idx) else {
        return -1;
    };
    fs.fs_pread_inode(node_id, file_offset, dst, SubjectId::new(pwm))
        .map_or(-1, crate::functions::intcast::low_i32_from_usize)
}

/// 按 `inode_id` 把一段页缓存数据写回文件 (msync 写回路径).
///
/// 与 [`vfs_pread_inode`] 对称: 不依赖 fd, 按挂载点 + inode 直接寻址.
/// `src` 通常是一页 `PAGE_SIZE` 数据; 写入长度按当前文件大小截断, 避免
/// 文件末页因页粒度写回而被意外扩到页边界.
///
/// 返回: 实际写回的字节数, 负数表示错误; `0` 表示偏移已在文件末尾之外.
#[must_use]
pub fn vfs_writeback_inode(
    mount_idx: Option<usize>,
    node_id: u32,
    file_offset: u64,
    src: &[u8],
    pwm: u64,
) -> i32 {
    let Some(mount_idx) = mount_idx else {
        return -1;
    };
    let Ok(mount_idx_u32) = u32::try_from(mount_idx) else {
        return -1;
    };
    let Some(fs) = fs_for_mount(Some(mount_idx)) else {
        return -1;
    };
    let Some(inode) = fs.fs_resolve_inode(node_id, mount_idx_u32) else {
        return -1;
    };
    let size = match inode.stat(pwm) {
        Ok(stat) => u64::from(stat.size),
        Err(_) => return -1,
    };
    if file_offset >= size {
        return 0;
    }
    let writable = core::cmp::min(
        src.len(),
        crate::functions::intcast::usize_from_u64(size - file_offset),
    );
    match inode.write(file_offset, &src[..writable], pwm) {
        Ok(n) if n == writable => crate::functions::intcast::low_i32_from_usize(n),
        // 短写/零写意味着文件系统没有完整落盘; 若静默返回部分长度, msync 会把
        // 半页当成功. 统一返回 -1, 由 msync 映射为 EIO.
        _ => -1,
    }
}

/// 截断 fd 对应文件到 `size` 字节.
///
/// 经 `OpenFile` 的 Inode trait 执行; 成功发 inotify `IN_MODIFY`.
/// 成功返回 0, fd 无效或后端失败返回负值.
pub extern "C" fn vfs_truncate_internal(fd: u32, size: u64) -> i32 {
    // B-9.5: 边界由 per-process fd 表 (MAX_FDS_PER_PROCESS) 承担, 不再用
    // 全局 VFS_MAX_FDS=32 检查 (否则会误拒 32..64 的合法 per-process fd).
    // Plan B: 通过 OpenFile 的 Inode trait 执行
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return -1;
    };

    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let pwm = open_file.pwm;
        let Some(inode) = open_file.as_inode() else {
            return -1;
        };
        match inode.truncate(size, pwm) {
            Ok(()) => {
                let node_id = inode.node_id();
                super::inotify::inotify_notify(node_id, super::inotify::IN_MODIFY, "", false);
                0
            }
            Err(_) => -1,
        }
    });

    result.unwrap_or(-1)
}

/// VFS 写核心 — 以切片作为源缓冲 (用户/内核路径共用).
///
/// 用户路径 (`vfs_write_internal`) 先经 `UserReadPtr` 校验; 内核路径
/// (`vfs_write_kernel`) 由调用方保证切片有效 (内核 bounce 缓冲无法通过
/// `UserReadPtr::checked_new`).
fn vfs_write_slice(fd_idx: u32, src: &[u8]) -> i32 {
    if src.is_empty() {
        return KernelError::InvalidArgument.as_vfs_ret();
    }

    // Plan B: 通过 OpenFile 的 Inode trait 执行 I/O
    let Some(handle_id) = current_fd_handle(fd_idx as usize) else {
        return KernelError::BadFd.as_vfs_ret();
    };

    // 就绪变化通知同样只带出标志、锁释放后再发出 (见 `vfs_read_slice` 的
    // 不可重入说明).
    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let pwm = open_file.pwm;
        let node_id = open_file.file().inode_namespace_id();
        // O_APPEND: 写入前自动 seek 到文件末尾 (POSIX 原子 append);
        // 仅文件对象有 inode 尺寸, 非文件对象按当前偏移写.
        let offset = if (open_file.get_flags() & super::vfs_types::VfsOpenFlags::APPEND.bits()) != 0
        {
            open_file
                .as_inode()
                .and_then(|inode| inode.stat(pwm).ok())
                .map_or_else(|| open_file.get_offset(), |stat| u64::from(stat.size))
        } else {
            open_file.get_offset()
        };

        let mut notify = false;
        let ret =
            open_file
                .file()
                .write_at(offset, src, pwm)
                .map_or_else(KernelError::as_vfs_ret, |n| {
                    let new_offset = offset + n as u64;
                    open_file.set_offset(new_offset);
                    // 管道 / 特殊对象写入数据 ⇒ 就绪状态变化; 普通文件就绪态恒定.
                    notify = fd_event_may_change(open_file);
                    if let Some(node_id) = node_id {
                        super::inotify::inotify_notify(
                            node_id,
                            super::inotify::IN_MODIFY,
                            "",
                            false,
                        );
                    }
                    crate::functions::intcast::low_i32_from_usize(n)
                });
        (ret, notify)
    });

    let Some((ret, notify)) = result else {
        return KernelError::BadFd.as_vfs_ret();
    };
    if notify {
        fd_notify::notify_fd_event(fd_idx.cast_signed());
    }
    ret
}

/// 写 fd — 用户缓冲入口.
///
/// 用户内存经 `UserReadPtr` 校验 (I4) 后转 `vfs_write_slice`; 成功返回
/// 写入字节数, 失败返回负 errno.
#[must_use]
pub extern "C" fn vfs_write_internal(fd_idx: u32, buf: *const u8, count: u32) -> i32 {
    if buf.is_null() || count == 0 {
        return -1;
    }

    // I4: 用户内存经 privileged 安全代理 (范围校验后构造只读视图)
    let Some(user_buf) = UserReadPtr::checked_new(buf, count as usize) else {
        return -1;
    };

    vfs_write_slice(fd_idx, user_buf.as_slice())
}

/// 内核缓冲写 — 调用方持有内核内存, 不经用户指针校验.
///
/// 供 functions 层内部 I/O 复用 (bounce 缓冲: 管道写 / sendfile / splice /
/// `copy_file_range`). 返回值语义同 [`vfs_write_internal`] (负 = -errno,
/// 非负 = 已写字节数, 管道支持部分写).
#[must_use]
pub fn vfs_write_kernel(fd: u32, src: &[u8]) -> i32 {
    if src.is_empty() {
        return KernelError::InvalidArgument.as_vfs_ret();
    }
    vfs_write_slice(fd, src)
}

/// 读目录项 — 从 fd 当前偏移取一项并写入用户空间.
///
/// 成功返回 1 (已写入一项) / 0 (目录读完) / 负 errno; 用户结构体写入
/// 经 privileged 安全代理 (I4).
pub extern "C" fn vfs_readdir_internal(fd: u32, entry: *mut VfsDirEntry) -> i32 {
    if entry.is_null() {
        return -1;
    }

    // Plan B: 通过 OpenFile 的 Inode trait 执行
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return -1;
    };

    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let offset = open_file.get_offset();
        let Some(inode) = open_file.as_inode() else {
            return -1;
        };

        match inode.readdir(offset) {
            Ok((name, file_type, node, next_offset)) => {
                if next_offset == 0 {
                    return 0;
                }
                let mut dir_entry = VfsDirEntry::default();
                dir_entry.set_name(&name);
                dir_entry.file_type = file_type.as_u8();
                dir_entry.node = node;
                // I4: 用户内存经 privileged 安全代理 (范围校验后写入)
                if !crate::privileged::userptr::write_struct_to_user(entry as u64, &dir_entry) {
                    return -1;
                }
                open_file.set_offset(next_offset);
                1
            }
            Err(_) => -1,
        }
    });

    result.unwrap_or(-1)
}

/// Linux `getdents64` ABI 的目录读取实现。
///
/// 旧 `vfs_readdir` 把内核 `VfsDirEntry` 原样写回用户态，布局与
/// `struct linux_dirent64` 不同；busybox `ls/find` 按 Linux ABI 解析时会
/// 读到全零名称而静默输出空目录。本函数按 Linux 记录格式打包：
/// `d_ino(8) + d_off(8) + d_reclen(2) + d_type(1) + NUL 结尾名称`，
/// 每条记录 8 字节对齐，并在 `count` 用尽时返回已写字节数。
///
/// 每次调用只返回一条记录：Linux ABI 允许 getdents 返回少于缓冲容量的
/// 部分结果，Edgine 用户库 `fs_readdir` 以单条结构封装且不保存跨调用残余
/// 缓冲，依赖此约定避免丢弃同批次其余记录；外部 musl/glibc 本就循环读取。
///
/// `d_ino` 取自 `Inode::readdir` 返回的节点号；无稳定节点号的文件系统
/// 按 trait 约定返回 0，此时等价于 Linux 的“未知 inode”。游标也由
/// `Inode::readdir` 返回，VFS 不再假设固定结构步长。
pub fn vfs_readdir_linux(fd: u32, buf_ptr: u64, count: u64) -> i64 {
    const EINVAL: i64 = -22;
    const EFAULT: i64 = -14;
    const EBADF: i64 = -9;
    const MAX_RECORD: usize = 288;

    if buf_ptr == 0 || count == 0 {
        return EINVAL;
    }
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return EBADF;
    };
    let capacity = usize::try_from(count).unwrap_or(usize::MAX);
    let mut buffer_full = false;
    let mut record_too_long = false;
    let item = OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            let offset = open_file.get_offset();
            let inode = open_file.as_inode()?;
            match inode.readdir(offset) {
                Ok((name, file_type, node, next_offset)) if next_offset != 0 => {
                    let reclen = (19 + name.len() + 1 + 7) & !7;
                    if reclen > MAX_RECORD {
                        record_too_long = true;
                        return None;
                    }
                    // 缓冲放不下当前记录时不能推进目录偏移，否则该条会被永久跳过。
                    if reclen > capacity {
                        buffer_full = true;
                        return None;
                    }
                    open_file.set_offset(next_offset);
                    Some((name, file_type, node, next_offset, reclen))
                }
                _ => None,
            }
        })
        .flatten();
    if record_too_long || buffer_full {
        return EINVAL;
    }
    let Some((name, file_type, node, next_offset, reclen)) = item else {
        return 0;
    };

    let name_len = name.len();
    let mut record = [0u8; MAX_RECORD];
    record[0..8].copy_from_slice(&u64::from(node).to_ne_bytes());
    record[8..16].copy_from_slice(&i64::try_from(next_offset).unwrap_or(i64::MAX).to_ne_bytes());
    record[16..18].copy_from_slice(&u16::try_from(reclen).unwrap_or(u16::MAX).to_ne_bytes());
    record[18] = match file_type {
        VfsFileType::Dir => 4,
        VfsFileType::Dev => 2,
        VfsFileType::BlockDev => 6,
        VfsFileType::Socket => 12,
        VfsFileType::Symlink => 10,
        VfsFileType::Fifo => 1,
        VfsFileType::File => 8,
    };
    record[19..19 + name_len].copy_from_slice(name.as_bytes());
    record[19 + name_len] = 0;

    if copy_to_user(buf_ptr, &record[..reclen], reclen).is_err() {
        return EFAULT;
    }
    // 单条即返回（见函数 doc）；游标已推进到下一条.
    i64::try_from(reclen).unwrap_or(i64::MAX)
}

// ============================================================================
// 公共 VFS API
// ============================================================================

/// Safe 包装: `vfs_open` (接受 &str 路径)
#[must_use]
pub fn vfs_open_safe(path: &str, flags: u32, pwm: u64) -> i32 {
    with_cstr(path, |ptr| vfs_open_internal(ptr, flags, pwm))
}

/// Safe 包装: `vfs_read` (接受可变切片)
pub fn vfs_read_safe(fd: u32, buf: &mut [u8]) -> i32 {
    // 切片必为内核内存: 用户缓冲入口 `vfs_read_internal` 经 I4 代理校验,
    // 会把高半区内核地址判为非法而拒绝.
    vfs_read_kernel(fd, buf)
}

/// Safe 包装: `vfs_write` (接受不可变切片)
#[must_use]
pub fn vfs_write_safe(fd: u32, buf: &[u8]) -> i32 {
    // 同 `vfs_read_safe`: 切片必为内核内存, 不能走用户缓冲入口.
    vfs_write_kernel(fd, buf)
}

/// Safe 包装: 把 POD 结构体按位写入 fd (供 coredump 等序列化场景)
///
/// 以 `&T` 的只读字节视图调用 `vfs_write_safe`, 不产生对齐/别名假设;
/// 仅要求 `T: Copy` (无 Drop, 位视图读取安全).
pub fn vfs_write_pod<T: Copy>(fd: u32, val: &T) -> i32 {
    let size = core::mem::size_of::<T>();
    if size == 0 {
        return 0;
    }
    // I4: POD 字节视图经 privileged 安全辅助构造 (无对齐/别名假设)
    let bytes = crate::privileged::mm::pod_as_bytes(val);
    vfs_write_safe(fd, bytes)
}

// ============================================================================
// pread / pwrite — 显式 offset I/O (T1 G1, preadv/pwritev 机制)
// ============================================================================

/// pread — 从显式 offset 读取, 不更新 fd 当前偏移 (POSIX pread 语义)
///
/// SIMPLIFIED: 不走 pcache 快路径 (直接 Inode trait 分发), 影响面: 4KB
/// 对齐大读性能低于 `vfs_read` 快路径; 何时需扩展: 复用 `vfs_read_internal` 的
/// 对齐检测 + pcache 快路径后.
pub fn vfs_pread(fd: u32, buf: *mut u8, count: u32, offset: u64) -> i32 {
    if buf.is_null() || count == 0 {
        return -1;
    }
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return -1;
    };
    // I4: 用户内存经 privileged 安全代理 (可写预检 + 单页直射/跨页暂存窗口)
    let Some(mut user_buf) = UserWritePtr::checked_new(buf, count as usize) else {
        return -1;
    };
    let ret = OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            let pwm = open_file.pwm;
            open_file
                .file()
                .read_at(offset, user_buf.as_mut_slice(), pwm)
                .map_or(-1, crate::functions::intcast::low_i32_from_usize)
        })
        .unwrap_or(-1);
    if ret < 0 {
        return ret;
    }
    // 暂存形态在此一次性写回用户内存; 直射形态数据已就位.
    if !user_buf.commit(crate::functions::intcast::usize_from_i32(ret)) {
        return -1;
    }
    ret
}

/// pwrite — 从显式 offset 写入, 不更新 fd 当前偏移 (POSIX pwrite 语义)
///
/// 忽略 `O_APPEND` (pwrite 不受 append 模式影响, 写固定 offset).
pub fn vfs_pwrite(fd: u32, buf: *const u8, count: u32, offset: u64) -> i32 {
    if buf.is_null() || count == 0 {
        return -1;
    }
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return -1;
    };
    // I4: 用户内存经 privileged 安全代理 (范围校验后构造只读视图)
    let Some(user_buf) = UserReadPtr::checked_new(buf, count as usize) else {
        return -1;
    };
    OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            let pwm = open_file.pwm;
            let node_id = open_file.file().inode_namespace_id();
            open_file
                .file()
                .write_at(offset, user_buf.as_slice(), pwm)
                .map_or(-1, |n| {
                    // inotify IN_MODIFY 通知 (与 vfs_write 一致; 仅 inode 对象)
                    if let Some(node_id) = node_id {
                        super::inotify::inotify_notify(
                            node_id,
                            super::inotify::IN_MODIFY,
                            "",
                            false,
                        );
                    }
                    crate::functions::intcast::low_i32_from_usize(n)
                })
        })
        .unwrap_or(-1)
}

/// Safe 包装: `vfs_close`
#[must_use]
pub fn vfs_close_safe(fd: u32) -> i32 {
    vfs_close(fd)
}

/// Safe 包装: `vfs_seek`
#[must_use]
pub fn vfs_seek_safe(fd: u32, offset: i32, whence: u32) -> i32 {
    vfs_seek(fd, offset, whence)
}

/// Safe 包装: `vfs_readdir`
pub fn vfs_readdir_safe(fd: u32, entry: &mut super::vfs_types::VfsDirEntry) -> i32 {
    // SAFETY: entry 是调用方拥有的有效可写结构体
    vfs_readdir(fd, core::ptr::from_mut(entry))
}

/// `open(2)` 入口 — 转 [`vfs_open_internal`].
#[must_use]
pub extern "C" fn vfs_open(path: *const u8, flags: u32, pwm: u64) -> i32 {
    vfs_open_internal(path, flags, pwm)
}

/// `close(2)` 入口 — 转 [`vfs_close_internal`].
#[must_use]
pub extern "C" fn vfs_close(fd: u32) -> i32 {
    vfs_close_internal(fd)
}

/// `read(2)` 入口 — 转 [`vfs_read_internal`].
pub extern "C" fn vfs_read(fd: u32, buf: *mut u8, count: u32) -> i32 {
    vfs_read_internal(fd, buf, count)
}

/// `write(2)` 入口 — 转 [`vfs_write_internal`].
#[must_use]
pub extern "C" fn vfs_write(fd: u32, buf: *const u8, count: u32) -> i32 {
    vfs_write_internal(fd, buf, count)
}

/// `getdents` 入口 — 转 [`vfs_readdir_internal`].
pub extern "C" fn vfs_readdir(fd: u32, entry: *mut VfsDirEntry) -> i32 {
    vfs_readdir_internal(fd, entry)
}

// ============================================================================
// fchmod — 按 fd 修改文件权限
// ============================================================================

/// `fchmod(2)` — 按 fd 修改文件权限位.
///
/// fd 无效或无进程上下文返回 `-EBADF`, 后端拒绝返回 `-1`.
pub extern "C" fn vfs_fchmod(fd: u32, mode: u16) -> i32 {
    // Plan B: 通过 OpenFile 的 Inode trait 执行
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return -9;
    };

    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let Some(inode) = open_file.as_inode() else {
            return -1;
        };
        match inode.chmod(mode, open_file.pwm) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    });

    result.unwrap_or(-9)
}

// ============================================================================
// fchown — 按 fd 修改文件所有者
// ============================================================================

/// `fchown(2)` — 按 fd 修改文件所有者 / 所属组.
///
/// `owner_pwm` / `group_pwm` 为 SGEG 身份凭证; fd 无效返回 `-EBADF`,
/// 后端拒绝返回 `-1`.
pub extern "C" fn vfs_fchown(fd: u32, owner_pwm: u64, group_pwm: u64, pwm: u64) -> i32 {
    // Plan B: 通过 OpenFile 的 Inode trait 执行
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return -9;
    };

    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let Some(inode) = open_file.as_inode() else {
            return -1;
        };
        match inode.chown(owner_pwm, group_pwm, pwm) {
            Ok(()) => 0,
            Err(_) => -1,
        }
    });

    result.unwrap_or(-9)
}

/// `lseek(2)` — 调整 fd 当前偏移.
///
/// `whence` 由 [`VfsSeekWhence::from_u32`] 解析; 成功返回新偏移,
/// 参数非法返回 `-EINVAL`, fd 无效返回 `-EBADF`.
pub extern "C" fn vfs_seek(fd: u32, offset: i32, whence: u32) -> i32 {
    let Some(whence) = VfsSeekWhence::from_u32(whence) else {
        return KernelError::InvalidArgument.as_i32();
    };

    // Plan B: 通过 OpenFile 的 Inode trait 执行
    let Some(handle_id) = current_fd_handle(fd as usize) else {
        return KernelError::BadFd.as_vfs_ret();
    };

    let result = OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        // 流式对象 (pipe/socket) 不可定位 (POSIX ESPIPE)
        if open_file.file().stream() {
            return KernelError::IllegalSeek.as_vfs_ret();
        }
        let Some(inode) = open_file.as_inode() else {
            return KernelError::IllegalSeek.as_vfs_ret();
        };
        let current_offset = open_file.get_offset();
        inode
            .seek(i64::from(offset), whence, current_offset)
            .map_or_else(KernelError::as_vfs_ret, |new_offset| {
                open_file.set_offset(new_offset);
                crate::functions::intcast::low_i32_from_u64(new_offset)
            })
    });

    result.unwrap_or(KernelError::BadFd.as_vfs_ret())
}

/// 在 fd 指向的 [`Inode`] 上执行只读/就地操作 (`f*xattr` 等句柄级扩展).
///
/// # Errors
/// fd 无效、句柄无 inode 或回调返回错误时返回对应 `KernelError`.
pub fn vfs_fd_with_inode<R>(
    fd: u32,
    f: impl FnOnce(&dyn Inode) -> crate::functions::fs::KernelResult<R>,
) -> crate::functions::fs::KernelResult<R> {
    let handle = current_fd_handle(fd as usize).ok_or(KernelError::BadFd)?;
    OPEN_FILE_TABLE
        .with_file(handle, |open_file| {
            open_file.as_inode().map_or(Err(KernelError::BadFd), f)
        })
        .unwrap_or(Err(KernelError::BadFd))
}

// ============================================================================
// fstat — 从 fd 获取文件属性
// ============================================================================

/// `fstat` 核心 — 从 fd 取 `VfsStat`，**不写用户内存**。
///
/// `vfs_fstat_safe` 曾复用 `vfs_fstat` 并把内核栈 `VfsStat` 当用户缓冲传入，
/// `write_struct_to_user` 必拒，导致所有内核侧 fstat 恒 `EIO`。glibc 的
/// `ld.so` 在装载 `libc.so.6` 时走 fstat，正好命中该失败面（D7 G0）。
#[must_use]
pub fn vfs_fstat_core(fd: u32, _pwm: u64) -> Option<VfsStat> {
    let handle_id = current_fd_handle(fd as usize)?;

    OPEN_FILE_TABLE.with_file(handle_id, |open_file| {
        let pwm = open_file.pwm;
        let mut stat = match open_file.as_inode() {
            Some(inode) => inode.stat(pwm).ok()?,
            None => VfsStat {
                perm: 0o600,
                file_type: open_file.file_type,
                owner_pwm: pwm,
                ..VfsStat::default()
            },
        };
        stat.uid = subject::uid_of(SubjectId::new(stat.owner_pwm));
        stat.gid = subject::gid_of(SubjectId::new(stat.group_pwm));
        if stat.gid == 0xFFFF_FFFF {
            stat.gid = stat.uid;
        }
        Some(stat)
    })?
}

/// `fstatfs` 核心 — 从 fd 取所在挂载文件系统统计, 不写用户内存.
///
/// 先把 `mount_idx` 从 `OpenFileTable` 锁内带出, 再在锁外查询后端, 避免
/// 文件表锁与文件系统内部锁形成嵌套. 非 inode 对象 (管道/socket 等) 返回
/// 默认统计骨架, 与 Linux 上 `fstatfs(pipe)` 可成功保持一致.
#[must_use]
pub fn vfs_fstatfs_core(fd: u32, _pwm: u64) -> Option<super::VfsStatFs> {
    let handle_id = current_fd_handle(fd as usize)?;
    let mount_idx = OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            open_file.as_inode().map(super::inode::Inode::mount_idx)
        })
        .flatten();
    if let Some(idx) = mount_idx
        && idx != u32::MAX
        && let Some(fs) = VFS_MANAGER.fs_by_mount_idx(idx)
        && let Ok(stats) = fs.fs_statfs()
    {
        return Some(stats);
    }
    Some(super::VfsStatFs::default())
}

/// 安全包装: 从 fd 取文件系统统计.
#[must_use]
pub fn vfs_fstatfs_safe(fd: u32, pwm: u64) -> Option<super::VfsStatFs> {
    vfs_fstatfs_core(fd, pwm)
}

/// 取目录 fd 的打开路径快照，供 `mknodat` 等 `*at` 相对路径入口解析.
///
/// # Errors
/// fd 无效 `BadFd`；非目录 `NotADirectory`；句柄无路径快照 `NotSupported`.
pub fn vfs_fd_dir_path(fd: u32) -> Result<alloc::string::String, KernelError> {
    let handle_id = current_fd_handle(fd as usize).ok_or(KernelError::BadFd)?;
    let (is_dir, path) = OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            (
                open_file.file_type == VfsFileType::Dir.as_u8(),
                open_file.open_path().map(alloc::string::String::from),
            )
        })
        .ok_or(KernelError::BadFd)?;
    if !is_dir {
        return Err(KernelError::NotADirectory);
    }
    path.ok_or(KernelError::NotSupported)
}

/// `fchdir` 核心 — 将当前工作目录切到目录 fd 打开时的视图路径.
///
/// 仅接受以目录类型打开、且带路径快照的 fd；hande 重开 (`open_by_handle_at`)
/// 或匿名对象因未保留路径返回 `NotSupported`，非目录返回 `NotADirectory`.
///
/// # Errors
/// fd 无效 `BadFd`; 目标不是目录 `NotADirectory`; 无路径快照 `NotSupported`.
pub fn vfs_fchdir_core(fd: u32, _pwm: u64) -> Result<(), KernelError> {
    let handle_id = current_fd_handle(fd as usize).ok_or(KernelError::BadFd)?;
    let (is_dir, path) = OPEN_FILE_TABLE
        .with_file(handle_id, |open_file| {
            (
                open_file.file_type == VfsFileType::Dir.as_u8(),
                open_file.open_path().map(alloc::string::String::from),
            )
        })
        .ok_or(KernelError::BadFd)?;
    if !is_dir {
        return Err(KernelError::NotADirectory);
    }
    let path = path.ok_or(KernelError::NotSupported)?;
    VFS_MANAGER.set_current_cwd(&path);
    Ok(())
}

/// 安全包装: `fchdir`.
///
/// # Errors
/// 同 [`vfs_fchdir_core`].
pub fn vfs_fchdir_safe(fd: u32, pwm: u64) -> Result<(), KernelError> {
    vfs_fchdir_core(fd, pwm)
}

/// `fstat(2)` — 从 fd 取文件属性并写入用户空间.
///
/// 属性中的 uid/gid 经 SGEG 身份表映射 (I4 写入用户内存); fd 无效返回
/// `-EBADF`, 后端失败返回 `-1`.
pub extern "C" fn vfs_fstat(fd: u32, st: *mut VfsStat, pwm: u64) -> i32 {
    if st.is_null() {
        return -1;
    }

    let Some(stat) = vfs_fstat_core(fd, pwm) else {
        return -1;
    };
    if crate::privileged::userptr::write_struct_to_user(st as u64, &stat) {
        0
    } else {
        -1
    }
}

/// Safe 包装: functions 层用, 返回 `VfsStat` 而非 raw pointer.
#[must_use]
pub fn vfs_fstat_safe(fd: u32, pwm: u64) -> Option<VfsStat> {
    vfs_fstat_core(fd, pwm)
}

// ============================================================================
// fd handle_id 操作 (POSIX 打开文件描述)
// ============================================================================

/// 获取本地 fd 的 `OpenFile` `handle_id` (B-9.5: 源自 per-process fd 表).
#[must_use]
pub fn vfs_get_fd_handle(fd_idx: usize) -> Option<u32> {
    current_fd_handle(fd_idx)
}

/// 为 `SCM_RIGHTS` 取得 fd 对应 `OpenFile` handle 并增加一份引用.
///
/// 返回的 handle 引用所有权由调用方持有：转移进 UDS 队列或接收进程 fd 表
/// 时保留；丢弃时必须 `OPEN_FILE_TABLE.close(handle)` 归还.
#[must_use]
pub fn vfs_get_fd_handle_ref(fd_idx: usize) -> Option<u32> {
    let (handle_id, _) =
        crate::privileged::proc::with_current_fd_table(|t| t.get_entry(fd_idx)).flatten()?;
    OPEN_FILE_TABLE.inc_ref(handle_id);
    Some(handle_id)
}

// ============================================================================
// dup / dup2 — 文件描述符复制
// ============================================================================

/// `dup(2)` — 复制 fd, 新旧 fd 共享同一 `OpenFile` (offset/flags 共享).
///
/// 新 fd 无 CLOEXEC; 源 fd 无效返回 `-EBADF`, fd 表满返回 `-EMFILE`.
pub extern "C" fn vfs_dup(oldfd: u32) -> i32 {
    let old_usize = oldfd as usize;
    // B-9.5: 源 fd 取自 per-process fd 表; 无效 → EBADF
    let Some((handle_id, _)) =
        crate::privileged::proc::with_current_fd_table(|t| t.get_entry(old_usize)).flatten()
    else {
        return -9; // EBADF
    };

    // POSIX dup: 新 fd 与 oldfd 共享同一 OpenFile (offset/flags 共享), 无 CLOEXEC
    let Some(new_fd) =
        crate::privileged::proc::with_current_fd_table(|t| t.alloc_fd(handle_id, false)).flatten()
    else {
        return -24; // EMFILE: per-process fd 表已满
    };

    // 增加 OpenFile 引用计数 (POSIX dup 语义)
    OPEN_FILE_TABLE.inc_ref(handle_id);
    crate::functions::intcast::low_i32_from_usize(new_fd)
}

/// `dup2(2)` — 把 `oldfd` 复制到指定 `newfd`, 覆盖其原有打开文件.
///
/// 覆盖前先按关闭语义释放 `newfd` 原有 `OpenFile` (pcache 失效 / inotify
/// `IN_CLOSE_*` / epoll 唤醒); 结果 fd 无 CLOEXEC.
/// `oldfd` 无效或 `newfd` 越界返回 `-EBADF`.
pub extern "C" fn vfs_dup2(oldfd: u32, newfd: u32) -> i32 {
    let old_usize = oldfd as usize;
    let new_usize = newfd as usize;

    // B-9.5: 源 fd 取自 per-process fd 表; 无效 → EBADF
    let Some((old_handle_id, _)) =
        crate::privileged::proc::with_current_fd_table(|t| t.get_entry(old_usize)).flatten()
    else {
        return -9; // EBADF
    };
    // newfd 超出 per-process fd 表容量 → EBADF
    if new_usize >= crate::privileged::proc::fd_table::MAX_FDS_PER_PROCESS {
        return -9; // EBADF
    }
    if new_usize == old_usize {
        return newfd.cast_signed();
    }

    // POSIX dup2: 原子替换 newfd 槽位 (结果为无 CLOEXEC 的副本, 共享同一 OpenFile).
    // set_fd_at 返回被覆盖的原 handle_id (None 表示原槽位空闲).
    let prev = crate::privileged::proc::with_current_fd_table(|t| {
        t.set_fd_at(new_usize, old_handle_id, false)
    });
    let Some(prev) = prev else {
        return -9; // EBADF: 无进程上下文
    };

    // 若 newfd 原本已打开, 按关闭语义释放其 OpenFile 引用 (POSIX: dup2 先关闭 newfd)
    if let Some(prev_hid) = prev {
        release_open_file(prev_hid, newfd);
    }
    // 共享 OpenFile: 增加引用计数
    OPEN_FILE_TABLE.inc_ref(old_handle_id);
    newfd.cast_signed()
}

#[cfg(test)]
mod tests {
    use super::{PCACHE_FAST_MAX_BYTES, PCACHE_FAST_MIN_BYTES, pcache_fast_target};
    use crate::functions::intcast::low_u32_from_u64;
    use crate::privileged::mm::PAGE_SIZE;

    /// 非 inode 对象 (eventfd / signalfd 等) 必须落在快路径之外.
    ///
    /// 历史缺陷: `inode_id()` 曾以 0 哨兵表示"无 inode", 快路径把它当作真实
    /// inode 0 去查页缓存 — 一旦该命名空间有条目, 特殊对象读会把他人文件
    /// 数据当成自己的读结果返回.
    #[test]
    fn pcache_fast_target_rejects_non_inode_objects() {
        let page = low_u32_from_u64(PAGE_SIZE);
        assert_eq!(pcache_fast_target(None, page, 0), None);
        assert_eq!(
            pcache_fast_target(None, page * 16, 0),
            None,
            "尺寸/偏移完全对齐也不得进快路径"
        );
        assert_eq!(
            pcache_fast_target(None, page, PAGE_SIZE * 5),
            None,
            "页对齐偏移也不得进快路径"
        );
    }

    #[test]
    fn pcache_fast_target_accepts_aligned_inode_reads() {
        let page = low_u32_from_u64(PAGE_SIZE);
        assert_eq!(pcache_fast_target(Some(7), page, 0), Some((7, 0)));
        assert_eq!(
            pcache_fast_target(Some(7), page * 2, PAGE_SIZE * 3),
            Some((7, 3))
        );
        assert_eq!(
            pcache_fast_target(Some(7), low_u32_from_u64(PCACHE_FAST_MAX_BYTES as u64), 0),
            Some((7, 0)),
            "64KB 上限含端点"
        );
    }

    #[test]
    fn pcache_fast_target_rejects_unaligned_or_out_of_range() {
        let page = low_u32_from_u64(PAGE_SIZE);
        assert_eq!(pcache_fast_target(Some(7), page - 1, 0), None, "非整页");
        assert_eq!(pcache_fast_target(Some(7), page, 1), None, "偏移未对齐");
        assert_eq!(
            pcache_fast_target(
                Some(7),
                low_u32_from_u64(PCACHE_FAST_MIN_BYTES as u64) - 1,
                0
            ),
            None,
            "低于 4KB 下限"
        );
        assert_eq!(
            pcache_fast_target(
                Some(7),
                low_u32_from_u64(PCACHE_FAST_MAX_BYTES as u64) + page,
                0
            ),
            None,
            "超过 64KB 上限"
        );
    }
}
