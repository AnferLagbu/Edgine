//! 模块 `fs`。

use super::{
    SYS_CHMOD, SYS_CLOSE, SYS_FCHMOD, SYS_FSTAT, SYS_FSYNC, SYS_FTRUNCATE, SYS_GETDENTS,
    SYS_GETRANDOM, SYS_LINK, SYS_LSEEK, SYS_LSTAT, SYS_MKDIR, SYS_MOUNT, SYS_OPEN, SYS_PREAD64,
    SYS_PWRITE64, SYS_READ, SYS_READLINK, SYS_RENAME, SYS_RMDIR, SYS_STAT, SYS_SYMLINK, SYS_SYNC,
    SYS_TRUNCATE, SYS_UNLINK, SYS_UTIMENSAT, SYS_WRITE, UserDirEntry, arg_bits, ret_i32, sys0,
    sys1, sys2, sys3, sys4,
};

// ============================================================
// POSIX 标准 syscall wrapper
// ============================================================

pub fn read(fd: i32, buf: &mut [u8]) -> i32 {
    // SAFETY: B 类 — 指针与长度同取自 buf 这一个活借用, 内核 copy_to_user 校验
    // 用户区间后同步写入, 返回前借用一直存活, 不会写到借用之外.
    unsafe {
        ret_i32(sys3(
            SYS_READ,
            arg_bits(i64::from(fd)),
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ))
    }
}

#[must_use]
pub fn write(fd: i32, buf: &[u8]) -> i32 {
    // SAFETY: B 类 — ptr/len 同取自 buf 的只读活借用, 内核 copy_from_user 只读
    // 该区间; 借用存活至 syscall 返回, 内核不会写用户内存.
    unsafe {
        ret_i32(sys3(
            SYS_WRITE,
            arg_bits(i64::from(fd)),
            buf.as_ptr() as u64,
            buf.len() as u64,
        ))
    }
}

#[must_use]
pub fn open(path: &[u8], flags: i32, mode: i32) -> i32 {
    // SAFETY: P 类 — path 指针取自活借用, NUL 结尾由调用方保证 (内核 as_kstr
    // 以 4096 字节为上限扫描, 不会无界读); flags/mode 是 S 类标量.
    unsafe {
        ret_i32(sys3(
            SYS_OPEN,
            path.as_ptr() as u64,
            arg_bits(i64::from(flags)),
            arg_bits(i64::from(mode)),
        ))
    }
}

#[must_use]
pub fn close(fd: i32) -> i32 {
    // SAFETY: S 类 — 只有 fd 标量跨边界, 内核只操作自己的 fd 表, 不触碰用户内存.
    unsafe { ret_i32(sys1(SYS_CLOSE, arg_bits(i64::from(fd)))) }
}

/// `stat(path, statbuf)` — Linux `struct stat` 缓冲由调用方提供.
///
/// `st` 必须至少 144 字节 (x86_64) / 128 字节 (aarch64); 本 wrapper 不解析内容.
#[must_use]
pub fn stat_path(path: &[u8], st: &mut [u8]) -> i64 {
    // SAFETY: P + B 类 — path 取自活借用 (NUL 结尾由调用方保证); st 是活的可写
    // 借用, 内核校验其长度后写入 Linux `struct stat`.
    unsafe { sys2(SYS_STAT, path.as_ptr() as u64, st.as_mut_ptr() as u64) }
}

/// `fstat(fd, statbuf)` — Linux `struct stat` 缓冲由调用方提供.
#[must_use]
pub fn fstat_fd(fd: i32, st: &mut [u8]) -> i64 {
    // SAFETY: S + B 类 — fd 是标量; st 是活的可写借用, 内核校验其长度后写.
    unsafe { sys2(SYS_FSTAT, arg_bits(i64::from(fd)), st.as_mut_ptr() as u64) }
}

#[must_use]
pub fn fs_open(path: &[u8], flags: i32, m: i32) -> i32 {
    // SAFETY: P 类 — path 取自活借用且由调用方保证 NUL 结尾 (内核 4096 上限
    // 扫描); flags/m 是 S 类标量.
    unsafe {
        ret_i32(sys3(
            SYS_OPEN,
            path.as_ptr() as u64,
            arg_bits(i64::from(flags)),
            arg_bits(i64::from(m)),
        ))
    }
}

#[must_use]
pub fn fs_close(fd: i32) -> i32 {
    // SAFETY: S 类 — 只有 fd 标量, 内核只操作自己的 fd 表.
    unsafe { ret_i32(sys1(SYS_CLOSE, arg_bits(i64::from(fd)))) }
}

pub fn fs_read(fd: i32, buf: &mut [u8]) -> i32 {
    // SAFETY: B 类 — ptr/len 同取自 buf 活借用, 内核 copy_to_user 校验区间后
    // 同步写入, 写入量不超过 buf.len().
    unsafe {
        ret_i32(sys3(
            SYS_READ,
            arg_bits(i64::from(fd)),
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ))
    }
}

#[must_use]
pub fn fs_write(fd: i32, buf: &[u8]) -> i32 {
    // SAFETY: B 类 — ptr/len 同取自 buf 只读活借用, 内核 copy_from_user 只读该
    // 区间, 不写用户内存.
    unsafe {
        ret_i32(sys3(
            SYS_WRITE,
            arg_bits(i64::from(fd)),
            buf.as_ptr() as u64,
            buf.len() as u64,
        ))
    }
}

#[must_use]
pub fn fs_mkdir(path: &[u8]) -> i32 {
    // SAFETY: P 类 — path 取自活借用, NUL 结尾由调用方保证; 模式 0o755 是标量.
    unsafe { ret_i32(sys2(SYS_MKDIR, path.as_ptr() as u64, 0o755)) }
}

#[must_use]
pub fn fs_rmdir(path: &[u8]) -> i32 {
    // SAFETY: P 类 — path 取自活借用且 NUL 结尾由调用方保证, 内核有界扫描.
    unsafe { ret_i32(sys1(SYS_RMDIR, path.as_ptr() as u64)) }
}

#[must_use]
pub fn fs_unlink(path: &[u8]) -> i32 {
    // SAFETY: P 类 — 同 fs_rmdir: 活借用指针 + 调用方 NUL 结尾契约.
    unsafe { ret_i32(sys1(SYS_UNLINK, path.as_ptr() as u64)) }
}

#[must_use]
pub fn fs_rename(old: &[u8], new: &[u8]) -> i32 {
    // SAFETY: P 类 — 两个路径各自取自活借用, NUL 结尾由调用方保证; 两借用在
    // syscall 返回前都存活, 内核只读不写.
    unsafe { ret_i32(sys2(SYS_RENAME, old.as_ptr() as u64, new.as_ptr() as u64)) }
}

pub fn fs_readdir(fd: i32, entry: &mut UserDirEntry) -> i32 {
    // SAFETY: T 类 — UserDirEntry 是 repr(C) 定长结构, 指针由 from_mut 从活借用
    // 取得; 内核经 write_struct_to_user 校验该结构大小的用户区间后写一条目录项.
    unsafe {
        ret_i32(sys2(
            SYS_GETDENTS,
            arg_bits(i64::from(fd)),
            core::ptr::from_mut::<UserDirEntry>(entry) as u64,
        ))
    }
}

pub fn fs_sync() {
    // SAFETY: S 类 — 无参数, 内核只回写自己的文件系统缓存.
    unsafe {
        sys0(SYS_SYNC);
    }
}

#[must_use]
pub fn fs_mount(src: &[u8], tgt: &[u8], typ: &[u8], opt: &[u8]) -> i32 {
    // SAFETY: P 类 — 四个串各自取自活借用, NUL 结尾由调用方保证 (内核 as_kstr
    // 逐个有界扫描); 四借用到 syscall 返回前均存活, 内核只读.
    unsafe {
        ret_i32(sys4(
            SYS_MOUNT,
            src.as_ptr() as u64,
            tgt.as_ptr() as u64,
            typ.as_ptr() as u64,
            opt.as_ptr() as u64,
        ))
    }
}

#[must_use]
pub fn fs_unmount(t: &[u8]) -> i32 {
    // SAFETY: P 类 — 挂载点串取自活借用, NUL 结尾由调用方保证; 编号 166 =
    // umount2, 其 flags 形参在内核 vfs_umount_internal 中名为 _flags 且未被使用,
    // 故 sys1 不显式传 a1 (rsi 残留值) 不影响卸载语义.
    unsafe { ret_i32(sys1(166, t.as_ptr() as u64)) }
}

#[must_use]
pub fn truncate(path: &[u8], length: i64) -> i32 {
    // SAFETY: P 类 + 标量 — 路径串取自活借用且 NUL 结尾由调用方保证, 内核
    // truncate_syscall 校验用户地址下界后交 vfs_open 按 NUL 串解析; length 是
    // 数值不是指针, 门只搬运值.
    unsafe { ret_i32(sys2(SYS_TRUNCATE, path.as_ptr() as u64, arg_bits(length))) }
}

#[must_use]
pub fn ftruncate(fd: i32, length: i64) -> i32 {
    // SAFETY: S 类 — fd 与 length 均为数值, 门只搬运值不访存; 内核按 fd 查
    // 已打开文件对象, 不解引用任何用户指针.
    unsafe {
        ret_i32(sys2(
            SYS_FTRUNCATE,
            arg_bits(i64::from(fd)),
            arg_bits(length),
        ))
    }
}

#[must_use]
pub fn fsync(fd: i32) -> i32 {
    // SAFETY: S 类 — 唯一参数是 fd 数值; 内核按 fd 查文件对象后落盘, 无用户
    // 内存访问.
    unsafe { ret_i32(sys1(SYS_FSYNC, arg_bits(i64::from(fd)))) }
}

/// `lseek(fd, offset, whence)` — 调整文件描述符偏移, 返回新偏移或负 errno.
///
/// `whence` 取 0=SET / 1=CUR / 2=END.
#[must_use]
pub fn lseek(fd: i32, offset: i64, whence: i32) -> i64 {
    // SAFETY: S 类 — fd / offset / whence 全是标量; 内核只改自己的 fd 对象.
    unsafe {
        sys3(
            SYS_LSEEK,
            arg_bits(i64::from(fd)),
            arg_bits(offset),
            arg_bits(i64::from(whence)),
        )
    }
}

/// `pread(fd, buf, offset)` — 按显式偏移读, 不改变 fd 当前偏移.
#[must_use]
pub fn pread(fd: i32, buf: &mut [u8], offset: i64) -> i32 {
    // SAFETY: S + B 类 — fd/offset 为标量, buf 是活的可写借用, 内核校验
    // [ptr, ptr+len) 在用户半区后写入.
    unsafe {
        ret_i32(sys4(
            SYS_PREAD64,
            arg_bits(i64::from(fd)),
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            arg_bits(offset),
        ))
    }
}

/// `pwrite(fd, buf, offset)` — 按显式偏移写, 不改变 fd 当前偏移.
#[must_use]
pub fn pwrite(fd: i32, buf: &[u8], offset: i64) -> i32 {
    // SAFETY: S + B 类 — fd/offset 为标量, buf 是活的可读借用, 内核校验
    // [ptr, ptr+len) 在用户半区后读取.
    unsafe {
        ret_i32(sys4(
            SYS_PWRITE64,
            arg_bits(i64::from(fd)),
            buf.as_ptr() as u64,
            buf.len() as u64,
            arg_bits(offset),
        ))
    }
}

/// `chmod(path, mode)` — 修改路径权限位.
#[must_use]
pub fn chmod(path: &[u8], mode: u32) -> i32 {
    // SAFETY: P 类 — path 是 NUL 结尾活借用, mode 是标量; 内核只读路径.
    unsafe { ret_i32(sys2(SYS_CHMOD, path.as_ptr() as u64, u64::from(mode))) }
}

/// `fchmod(fd, mode)` — 按 fd 修改权限位.
#[must_use]
pub fn fchmod(fd: i32, mode: u32) -> i32 {
    // SAFETY: S 类 — fd/mode 均为标量, 内核只操作自己的 fd 对象.
    unsafe { ret_i32(sys2(SYS_FCHMOD, arg_bits(i64::from(fd)), u64::from(mode))) }
}

/// `lstat(path, statbuf)` — 查询路径自身 (不跟随符号链接).
#[must_use]
pub fn lstat_path(path: &[u8], st: &mut [u8]) -> i64 {
    // SAFETY: P + B 类 — path 取自活借用 (NUL 结尾由调用方保证); st 是活的
    // 可写借用, 内核校验其长度后写入 Linux `struct stat`.
    unsafe { sys2(SYS_LSTAT, path.as_ptr() as u64, st.as_mut_ptr() as u64) }
}

/// `readlink(path, buf)` — 读符号链接目标, 返回字节数或负 errno.
#[must_use]
pub fn readlink(path: &[u8], buf: &mut [u8]) -> i32 {
    // SAFETY: P + B 类 — path 为 NUL 结尾的活借用, buf 为活的可写借用;
    // 内核校验两个区间后读路径、写目标.
    unsafe {
        ret_i32(sys3(
            SYS_READLINK,
            path.as_ptr() as u64,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
        ))
    }
}

/// `symlink(target, linkpath)` — 创建符号链接.
#[must_use]
pub fn symlink(target: &[u8], linkpath: &[u8]) -> i32 {
    // SAFETY: P 类 — 两个 NUL 结尾字符串各取自活借用, 内核只读.
    unsafe {
        ret_i32(sys2(
            SYS_SYMLINK,
            target.as_ptr() as u64,
            linkpath.as_ptr() as u64,
        ))
    }
}

/// `link(oldpath, newpath)` — 创建硬链接.
#[must_use]
pub fn link(oldpath: &[u8], newpath: &[u8]) -> i32 {
    // SAFETY: P 类 — 两个 NUL 结尾字符串各取自活借用, 内核只读.
    unsafe {
        ret_i32(sys2(
            SYS_LINK,
            oldpath.as_ptr() as u64,
            newpath.as_ptr() as u64,
        ))
    }
}

/// `utimensat(AT_FDCWD, path, times, 0)` — 设置路径时间戳.
///
/// `times` 为 `[atime_sec, atime_nsec, mtime_sec, mtime_nsec]`, `-1` 表示该字段
/// 不修改 (内核 `utimensat` 语义). 本包装只接受 `AT_FDCWD`.
#[must_use]
pub fn utimensat(path: &[u8], times: &[i64; 4]) -> i32 {
    // SAFETY: P + B 类 — path 为 NUL 结尾活借用; times 是 32 字节活借用,
    // 内核 read_struct_from_user 校验后读取.
    unsafe {
        ret_i32(sys4(
            SYS_UTIMENSAT,
            arg_bits(-100),
            path.as_ptr() as u64,
            times.as_ptr() as u64,
            0,
        ))
    }
}

/// `getrandom(buf, len, 0)` — 从内核熵源取随机字节.
#[must_use]
pub fn getrandom(buf: &mut [u8]) -> i32 {
    // SAFETY: B 类 — buf 是活的可写借用; 内核校验区间后写入随机字节.
    unsafe {
        ret_i32(sys3(
            SYS_GETRANDOM,
            buf.as_mut_ptr() as u64,
            buf.len() as u64,
            0,
        ))
    }
}
