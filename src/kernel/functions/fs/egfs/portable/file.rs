#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 文件镜像块设备 (FileVdev, 仅 host 测试/用户态适配使用).

use super::block::{EGFS_ERR_INVAL, EGFS_ERR_IO, EgfsBlockDevice, EgfsFailPoint};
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

/// 文件镜像故障注入状态.
struct FailPointState {
    armed_point: Option<EgfsFailPoint>,
    crash_after_ops: Option<u64>,
    op_count: u64,
    crashed: bool,
}

/// 带 failpoint 的文件镜像块设备: 在事务阶段或第 N 次 I/O 后模拟掉电.
///
/// 触发后当前操作按阶段语义返回错误, 后续写入与 flush 均被拒绝, 读取仍可用;
/// 用于验证崩溃恢复与未提交块回收.
pub struct FailPointFileDevice {
    inner: FileBlockDevice,
    state: Mutex<FailPointState>,
}

impl FailPointFileDevice {
    /// 包装现有文件镜像块设备.
    #[must_use]
    pub fn new(inner: FileBlockDevice) -> Self {
        Self {
            inner,
            state: Mutex::new(FailPointState {
                armed_point: None,
                crash_after_ops: None,
                op_count: 0,
                crashed: false,
            }),
        }
    }

    /// 在指定事务阶段触发一次掉电注入.
    pub fn arm_failpoint(&self, point: EgfsFailPoint) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.armed_point = Some(point);
        state.crash_after_ops = None;
        state.op_count = 0;
        state.crashed = false;
    }

    /// 在第 `ops` 次设备写/屏障操作成功后触发掉电注入.
    pub fn arm_crash_after_ops(&self, ops: u64) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.armed_point = None;
        state.crash_after_ops = Some(ops.max(1));
        state.op_count = 0;
        state.crashed = false;
    }

    /// 已成功完成的写/屏障操作次数.
    #[must_use]
    pub fn op_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .op_count
    }

    /// 故障是否已触发.
    #[must_use]
    pub fn crashed(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .crashed
    }

    fn take_io_failure(&self) -> bool {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.crashed
    }

    fn note_op(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.crashed {
            return;
        }
        state.op_count = state.op_count.saturating_add(1);
        if state
            .crash_after_ops
            .is_some_and(|limit| state.op_count >= limit)
        {
            state.crashed = true;
        }
    }
}

impl EgfsBlockDevice for FailPointFileDevice {
    fn sector_count(&self) -> u64 {
        self.inner.sector_count()
    }

    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
        self.inner.read_sectors(lba, count, buf)
    }

    fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32 {
        if self.take_io_failure() {
            return EGFS_ERR_IO;
        }
        let rc = self.inner.write_sectors(lba, count, buf);
        if rc == 0 {
            self.note_op();
        }
        rc
    }

    fn flush(&self) -> i32 {
        if self.take_io_failure() {
            return EGFS_ERR_IO;
        }
        let rc = self.inner.flush();
        if rc == 0 {
            self.note_op();
        }
        rc
    }

    fn failpoint(&self, point: EgfsFailPoint) -> i32 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.crashed {
            return EGFS_ERR_IO;
        }
        if state.armed_point == Some(point) {
            state.armed_point = None;
            state.crashed = true;
            return EGFS_ERR_IO;
        }
        0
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
