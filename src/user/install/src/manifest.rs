//! 安装载荷清单：加载、校验与落盘。
//!
//! 清单由构建期 `scripts/make_initramfs_cpio.py --install-media` 生成，
//! 每行描述目标根中的一个目录或文件：
//! - `D <relative-path>`
//! - `F <relative-path> <size-decimal> <crc32-hex>`
//!
//! 安装器先对清单内所有文件做大小 + CRC-32 预检，确认介质完整后才允许擦盘。

use userlib::fs;
use userlib::sys;

use crate::error::{InstallError, Result};
use crate::fsutil;

/// 清单最大条目数（当前双架构载荷约 30 项，预留余量）。
pub const MAX_ENTRIES: usize = 64;
/// 相对路径最大字节数。
pub const MAX_PATH: usize = 64;
/// 清单文件最大字节数。
const MANIFEST_MAX: usize = 4096;
const MANIFEST_PATH: &[u8] = b"/payload/manifest\0";
const PAYLOAD_PREFIX: &[u8] = b"/payload/rootfs";
const MOUNT_PREFIX: &[u8] = b"/mnt";

/// 条目类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryKind {
    /// 目标目录。
    Dir,
    /// 普通文件。
    File,
}

/// 单个清单条目。
#[derive(Clone, Copy)]
pub struct Entry {
    /// 条目类型。
    pub kind: EntryKind,
    /// 相对路径字节（不含 NUL）。
    pub path: [u8; MAX_PATH],
    /// 有效路径长度。
    pub path_len: usize,
    /// 文件字节数（目录为 0）。
    pub size: u64,
    /// 文件 CRC-32（目录为 0）。
    pub crc: u32,
}

impl Entry {
    const fn empty() -> Self {
        Self {
            kind: EntryKind::Dir,
            path: [0u8; MAX_PATH],
            path_len: 0,
            size: 0,
            crc: 0,
        }
    }

    /// 返回相对路径切片。
    #[must_use]
    pub fn path(&self) -> &[u8] {
        &self.path[..self.path_len]
    }
}

/// 解析后的安装载荷清单。
pub struct Manifest {
    entries: [Entry; MAX_ENTRIES],
    len: usize,
}

impl Manifest {
    /// 从安装介质读取并解析清单。
    ///
    /// # Errors
    ///
    /// 清单缺失/超过缓冲、条目格式无效、为空或条目数超限时返回 [`InstallError::Manifest`].
    pub fn load() -> Result<Self> {
        let mut raw = [0u8; MANIFEST_MAX];
        let n =
            fsutil::read_small_file(MANIFEST_PATH, &mut raw).map_err(|_| InstallError::Manifest)?;
        let mut manifest = Self {
            entries: [Entry::empty(); MAX_ENTRIES],
            len: 0,
        };
        for line in raw[..n].split(|b| *b == b'\n') {
            let line = trim_ascii(line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let entry = parse_line(line)?;
            if manifest.len >= MAX_ENTRIES {
                return Err(InstallError::Manifest);
            }
            manifest.entries[manifest.len] = entry;
            manifest.len += 1;
        }
        if manifest.len == 0 {
            return Err(InstallError::Manifest);
        }
        Ok(manifest)
    }

    /// 清单条目切片。
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries[..self.len]
    }

    /// 统计文件数。
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.entries()
            .iter()
            .filter(|e| e.kind == EntryKind::File)
            .count()
    }

    /// 统计目录数。
    #[must_use]
    pub fn dir_count(&self) -> usize {
        self.entries()
            .iter()
            .filter(|e| e.kind == EntryKind::Dir)
            .count()
    }

    /// 预检全部源文件的存在性、大小与 CRC-32。
    ///
    /// # Errors
    ///
    /// 清单路径拼接失败返回 [`InstallError::Manifest`]；任一源文件校验失败返回 [`InstallError::PayloadCorrupt`].
    pub fn preflight(&self) -> Result<()> {
        let mut path_buf = [0u8; 192];
        for entry in self.entries() {
            if entry.kind != EntryKind::File {
                continue;
            }
            let path = fsutil::join_path(PAYLOAD_PREFIX, entry.path(), &mut path_buf)
                .ok_or(InstallError::Manifest)?;
            fsutil::verify_file(path, entry.size, entry.crc)?;
        }
        Ok(())
    }

    /// 把载荷部署到已挂载的 `/mnt` 目标根。
    ///
    /// # Errors
    ///
    /// 路径拼接或创建目录失败返回 [`InstallError::Deploy`] 或 [`InstallError::Manifest`]；复制校验失败返回对应部署/载荷错误.
    pub fn deploy(&self) -> Result<()> {
        let mut path_buf = [0u8; 192];
        for entry in self.entries() {
            if entry.kind != EntryKind::Dir {
                continue;
            }
            let dst = fsutil::join_path(MOUNT_PREFIX, entry.path(), &mut path_buf)
                .ok_or(InstallError::Manifest)?;
            fsutil::ensure_dir(dst).map_err(InstallError::Deploy)?;
        }
        for entry in self.entries() {
            if entry.kind != EntryKind::File {
                continue;
            }
            let src = fsutil::join_path(PAYLOAD_PREFIX, entry.path(), &mut path_buf)
                .ok_or(InstallError::Manifest)?;
            let mut dst_buf = [0u8; 192];
            let dst = fsutil::join_path(MOUNT_PREFIX, entry.path(), &mut dst_buf)
                .ok_or(InstallError::Manifest)?;
            userlib::println(core::str::from_utf8(entry.path()).unwrap_or("?"));
            fsutil::copy_verified(src, dst, entry.size, entry.crc)?;
        }
        Ok(())
    }

    /// 检查清单文件是否存在；供宿主契约测试复用路径常量之外的最小检查。
    #[must_use]
    pub fn manifest_exists() -> bool {
        let fd = fs::file_open(MANIFEST_PATH, sys::O_RDONLY);
        if fd >= 0 {
            let _ = sys::fs_close(fd);
            true
        } else {
            false
        }
    }
}

fn trim_ascii(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if first.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    while let Some((last, rest)) = bytes.split_last() {
        if last.is_ascii_whitespace() {
            bytes = rest;
        } else {
            break;
        }
    }
    bytes
}

fn parse_line(line: &[u8]) -> Result<Entry> {
    let mut fields = line.split(|b| *b == b' ').filter(|s| !s.is_empty());
    let tag = fields.next().ok_or(InstallError::Manifest)?;
    let path = fields.next().ok_or(InstallError::Manifest)?;
    validate_relative_path(path)?;
    let mut entry = Entry::empty();
    entry.path_len = path.len();
    entry.path[..path.len()].copy_from_slice(path);
    match tag {
        b"D" => {
            if fields.next().is_some() {
                return Err(InstallError::Manifest);
            }
            entry.kind = EntryKind::Dir;
        }
        b"F" => {
            let size_raw = fields.next().ok_or(InstallError::Manifest)?;
            let crc_raw = fields.next().ok_or(InstallError::Manifest)?;
            if fields.next().is_some() {
                return Err(InstallError::Manifest);
            }
            entry.kind = EntryKind::File;
            entry.size = parse_decimal_u64(size_raw).ok_or(InstallError::Manifest)?;
            entry.crc = parse_hex_u32(crc_raw).ok_or(InstallError::Manifest)?;
        }
        _ => return Err(InstallError::Manifest),
    }
    Ok(entry)
}

fn validate_relative_path(path: &[u8]) -> Result<()> {
    if path.is_empty() || path.len() > MAX_PATH - 1 || path[0] == b'/' {
        return Err(InstallError::Manifest);
    }
    for &b in path {
        if !(b == b'/' || b == b'.' || b == b'-' || b == b'_' || b.is_ascii_alphanumeric()) {
            return Err(InstallError::Manifest);
        }
    }
    for seg in path.split(|b| *b == b'/') {
        if seg.is_empty() || seg == b"." || seg == b".." {
            return Err(InstallError::Manifest);
        }
    }
    Ok(())
}

fn parse_decimal_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut value = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(value)
}

fn parse_hex_u32(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || bytes.len() > 8 {
        return None;
    }
    let mut value = 0u32;
    for &b in bytes {
        let digit = match b {
            b'0'..=b'9' => u32::from(b - b'0'),
            b'a'..=b'f' => u32::from(b - b'a') + 10,
            b'A'..=b'F' => u32::from(b - b'A') + 10,
            _ => return None,
        };
        value = value.checked_mul(16)?.checked_add(digit)?;
    }
    Some(value)
}
