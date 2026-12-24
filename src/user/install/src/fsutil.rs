//! 带完整错误检查的文件系统操作，避免旧实现静默忽略短写/读错误。

use userlib::fs;
use userlib::sys;

use crate::crc32::Crc32;
use crate::error::{InstallError, Result};

/// 拼接 `prefix/rel` 到 NUL 结尾路径缓冲，返回含 NUL 的切片。
pub fn join_path<'a>(prefix: &[u8], rel: &[u8], out: &'a mut [u8; 192]) -> Option<&'a [u8]> {
    let mut pos = 0usize;
    for &b in prefix {
        if pos >= out.len() - 1 {
            return None;
        }
        out[pos] = b;
        pos += 1;
    }
    if rel.first() != Some(&b'/') {
        if pos >= out.len() - 1 {
            return None;
        }
        out[pos] = b'/';
        pos += 1;
    }
    for &b in rel {
        if b == 0 {
            break;
        }
        if pos >= out.len() - 1 {
            return None;
        }
        out[pos] = b;
        pos += 1;
    }
    out[pos] = 0;
    Some(&out[..=pos])
}

/// 写满整个缓冲区；短写继续，零/负返回失败。
///
/// # Errors
///
/// 写入返回零、负错误码或异常字节数时返回该错误码.
pub fn write_all(fd: i32, mut data: &[u8]) -> core::result::Result<(), i64> {
    while !data.is_empty() {
        let n = sys::fs_write(fd, data);
        if n <= 0 {
            return Err(i64::from(n));
        }
        let Ok(n) = usize::try_from(n) else {
            return Err(-5);
        };
        if n > data.len() {
            return Err(-5);
        }
        data = &data[n..];
    }
    Ok(())
}

/// 创建目录；`EEXIST`（-17）视为成功。
///
/// # Errors
///
/// `mkdir` 返回除成功与 `EEXIST` 外的负错误码时返回该错误码.
pub fn ensure_dir(path: &[u8]) -> core::result::Result<(), i64> {
    let r = sys::fs_mkdir(path);
    if r == 0 || r == -17 {
        Ok(())
    } else {
        Err(i64::from(r))
    }
}

/// 原子语义地覆盖写文件：截断、写满、fsync、检查 close。
///
/// # Errors
///
/// 打开、截断、写入、同步或关闭任一步失败时返回对应负错误码.
pub fn write_file(path: &[u8], data: &[u8]) -> core::result::Result<(), i64> {
    let fd = fs::file_open(path, sys::O_CREAT | sys::O_WRONLY | sys::O_TRUNC);
    if fd < 0 {
        return Err(i64::from(fd));
    }
    let trunc = sys::ftruncate(fd, 0);
    if trunc != 0 {
        let _ = sys::fs_close(fd);
        return Err(i64::from(trunc));
    }
    if let Err(e) = write_all(fd, data) {
        let _ = sys::fs_close(fd);
        return Err(e);
    }
    let sync = sys::fsync(fd);
    let close = sys::fs_close(fd);
    if sync != 0 {
        return Err(i64::from(sync));
    }
    if close != 0 {
        return Err(i64::from(close));
    }
    Ok(())
}

/// 读取整个小文件（至多缓冲容量），返回有效字节数。
///
/// # Errors
///
/// 打开或读取失败返回负错误码；文件超过缓冲容量返回 `-ERANGE`.
pub fn read_small_file(path: &[u8], buf: &mut [u8]) -> core::result::Result<usize, i64> {
    let fd = fs::file_open(path, sys::O_RDONLY);
    if fd < 0 {
        return Err(i64::from(fd));
    }
    let mut total = 0usize;
    loop {
        if total >= buf.len() {
            let _ = sys::fs_close(fd);
            return Err(-34); // ERANGE: 文件超过调用方缓冲
        }
        let n = sys::fs_read(fd, &mut buf[total..]);
        if n < 0 {
            let _ = sys::fs_close(fd);
            return Err(i64::from(n));
        }
        if n == 0 {
            break;
        }
        let Ok(n) = usize::try_from(n) else {
            let _ = sys::fs_close(fd);
            return Err(-5);
        };
        if n > buf.len() - total {
            let _ = sys::fs_close(fd);
            return Err(-5);
        }
        total += n;
    }
    let close = sys::fs_close(fd);
    if close != 0 {
        return Err(i64::from(close));
    }
    Ok(total)
}

/// 校验源文件大小与 CRC-32；不修改任何状态。
///
/// # Errors
///
/// 文件无法打开/读取、大小不符或 CRC-32 不匹配时返回 [`InstallError::PayloadCorrupt`].
pub fn verify_file(path: &[u8], expected_size: u64, expected_crc: u32) -> Result<()> {
    let fd = fs::file_open(path, sys::O_RDONLY);
    if fd < 0 {
        return Err(InstallError::PayloadCorrupt);
    }
    let mut crc = Crc32::new();
    let mut total = 0u64;
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::fs_read(fd, &mut buf);
        if n < 0 {
            let _ = sys::fs_close(fd);
            return Err(InstallError::PayloadCorrupt);
        }
        if n == 0 {
            break;
        }
        let Ok(n) = usize::try_from(n) else {
            let _ = sys::fs_close(fd);
            return Err(InstallError::PayloadCorrupt);
        };
        if n > buf.len() {
            let _ = sys::fs_close(fd);
            return Err(InstallError::PayloadCorrupt);
        }
        crc.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let _ = sys::fs_close(fd);
    if total != expected_size || crc.finish() != expected_crc {
        return Err(InstallError::PayloadCorrupt);
    }
    Ok(())
}

/// 复制源文件到目标，校验读取计数与 CRC，落盘后关闭。
///
/// # Errors
///
/// 源/目标打开、截断、写入或落盘失败返回 [`InstallError::Deploy`]；读取 CRC 校验失败返回 [`InstallError::PayloadCorrupt`].
pub fn copy_verified(src: &[u8], dst: &[u8], expected_size: u64, expected_crc: u32) -> Result<()> {
    let rfd = fs::file_open(src, sys::O_RDONLY);
    if rfd < 0 {
        userlib::println("copy: open src failed");
        return Err(InstallError::Deploy(i64::from(rfd)));
    }
    let wfd = fs::file_open(dst, sys::O_CREAT | sys::O_WRONLY | sys::O_TRUNC);
    if wfd < 0 {
        userlib::println("copy: open dst failed");
        let _ = sys::fs_close(rfd);
        return Err(InstallError::Deploy(i64::from(wfd)));
    }
    let trunc = sys::ftruncate(wfd, 0);
    if trunc != 0 {
        userlib::println("copy: trunc failed");
        let _ = sys::fs_close(rfd);
        let _ = sys::fs_close(wfd);
        return Err(InstallError::Deploy(i64::from(trunc)));
    }
    let mut crc = Crc32::new();
    let mut total = 0u64;
    let mut buf = [0u8; 4096];
    loop {
        let n = sys::fs_read(rfd, &mut buf);
        if n < 0 {
            let _ = sys::fs_close(rfd);
            let _ = sys::fs_close(wfd);
            return Err(InstallError::Deploy(i64::from(n)));
        }
        if n == 0 {
            break;
        }
        let Ok(n) = usize::try_from(n) else {
            let _ = sys::fs_close(rfd);
            let _ = sys::fs_close(wfd);
            return Err(InstallError::Deploy(-5));
        };
        if n > buf.len() {
            let _ = sys::fs_close(rfd);
            let _ = sys::fs_close(wfd);
            return Err(InstallError::Deploy(-5));
        }
        crc.update(&buf[..n]);
        total = total.saturating_add(n as u64);
        if let Err(e) = write_all(wfd, &buf[..n]) {
            userlib::println("copy: write failed");
            let _ = sys::fs_close(rfd);
            let _ = sys::fs_close(wfd);
            return Err(InstallError::Deploy(e));
        }
    }
    let _ = sys::fs_close(rfd);
    let sync = sys::fsync(wfd);
    if sync != 0 {
        userlib::println("copy: fsync failed");
    }
    let close = sys::fs_close(wfd);
    if total != expected_size || crc.finish() != expected_crc {
        return Err(InstallError::PayloadCorrupt);
    }
    if sync != 0 {
        return Err(InstallError::Deploy(i64::from(sync)));
    }
    if close != 0 {
        return Err(InstallError::Deploy(i64::from(close)));
    }
    Ok(())
}
