#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 文件镜像块设备 (FileVdev, 仅 host 测试/用户态适配使用).

use super::block::{EGFS_ERR_INVAL, EGFS_ERR_IO, EgfsBlockDevice};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

/// 扇区大小 (字节).
const FILE_SECTOR_SIZE: usize = 512;

/// 文件镜像块设备: 将磁盘镜像文件按 512 字节扇区暴露给 EGFS 核心.
pub struct FileBlockDevice {
    file: Mutex<File>,
    sector_count: u64,
}

impl FileBlockDevice {
    /// 创建/截断指定路径的镜像文件并设置容量.
    ///
    /// # Errors
    /// 镜像文件创建、截断或设置长度失败时返回底层 I/O 错误.
    pub fn create(path: &Path, sector_count: u64) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)?;
        file.set_len(sector_count.saturating_mul(FILE_SECTOR_SIZE as u64))?;
        Ok(Self {
            file: Mutex::new(file),
            sector_count,
        })
    }

    /// 打开已存在的镜像文件.
    ///
    /// # Errors
    /// 镜像文件打开或读取元数据失败时返回底层 I/O 错误.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let bytes = file.metadata()?.len();
        Ok(Self {
            file: Mutex::new(file),
            sector_count: bytes / FILE_SECTOR_SIZE as u64,
        })
    }
}

impl EgfsBlockDevice for FileBlockDevice {
    fn sector_count(&self) -> u64 {
        self.sector_count
    }

    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
        let need = count as usize * FILE_SECTOR_SIZE;
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        let Some(offset) = lba.checked_mul(FILE_SECTOR_SIZE as u64).filter(|off| {
            off.saturating_add(need as u64) <= self.sector_count * FILE_SECTOR_SIZE as u64
        }) else {
            return EGFS_ERR_IO;
        };
        let mut file = match self.file.lock() {
            Ok(file) => file,
            Err(poison) => poison.into_inner(),
        };
        if file.seek(SeekFrom::Start(offset)).is_err() || file.read_exact(&mut buf[..need]).is_err()
        {
            return EGFS_ERR_IO;
        }
        0
    }

    fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32 {
        let need = count as usize * FILE_SECTOR_SIZE;
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        let Some(offset) = lba.checked_mul(FILE_SECTOR_SIZE as u64).filter(|off| {
            off.saturating_add(need as u64) <= self.sector_count * FILE_SECTOR_SIZE as u64
        }) else {
            return EGFS_ERR_IO;
        };
        let mut file = match self.file.lock() {
            Ok(file) => file,
            Err(poison) => poison.into_inner(),
        };
        if file.seek(SeekFrom::Start(offset)).is_err() || file.write_all(&buf[..need]).is_err() {
            return EGFS_ERR_IO;
        }
        0
    }

    fn flush(&self) -> i32 {
        let file = match self.file.lock() {
            Ok(file) => file,
            Err(poison) => poison.into_inner(),
        };
        if file.sync_all().is_err() {
            EGFS_ERR_IO
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!("egfs_{name}_{}_{nanos}.img", std::process::id()))
    }

    #[test]
    fn file_device_persists_across_reopen() {
        let path = temp_path("filevdev");
        {
            let dev = FileBlockDevice::create(&path, 8).expect("创建镜像失败");
            assert_eq!(dev.sector_count(), 8);
            let buf = [0xC3u8; 512];
            assert_eq!(dev.write_sectors(3, 1, &buf), 0);
            assert_eq!(dev.flush(), 0);
        }
        {
            let dev = FileBlockDevice::open(&path).expect("打开镜像失败");
            let mut buf = [0u8; 512];
            assert_eq!(dev.sector_count(), 8);
            assert_eq!(dev.read_sectors(3, 1, &mut buf), 0);
            assert!(buf.iter().all(|&b| b == 0xC3));
            assert_eq!(dev.read_sectors(8, 1, &mut buf), EGFS_ERR_IO);
            assert_eq!(dev.write_sectors(0, 0, &buf), EGFS_ERR_INVAL);
        }
        let _ = std::fs::remove_file(path);
    }
}
