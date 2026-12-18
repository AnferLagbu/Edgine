#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 内存块设备 (MemVdev).

use super::block::{EGFS_ERR_INVAL, EGFS_ERR_IO, EgfsBlockDevice};
use super::lock::EgfsMutex;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// 扇区大小 (字节).
pub const MEM_SECTOR_SIZE: usize = 512;

/// 内存块设备: 固定容量、按 512 字节扇区读写, 可注入写失败.
pub struct MemBlockDevice {
    data: EgfsMutex<Vec<u8>>,
    fail_writes: AtomicBool,
    flush_count: AtomicU64,
}

impl MemBlockDevice {
    /// 创建 `sector_count` 个扇区的全零内存设备.
    #[must_use]
    pub fn new(sector_count: u64) -> Self {
        let bytes = usize::try_from(sector_count)
            .ok()
            .and_then(|sectors| sectors.checked_mul(MEM_SECTOR_SIZE))
            .unwrap_or(0);
        Self {
            data: EgfsMutex::new(vec![0u8; bytes]),
            fail_writes: AtomicBool::new(false),
            flush_count: AtomicU64::new(0),
        }
    }

    /// 设置是否拒绝后续写入 (故障注入).
    pub fn set_fail_writes(&self, fail: bool) {
        self.fail_writes.store(fail, Ordering::Release);
    }

    /// 已完成的 flush 次数.
    pub fn flush_count(&self) -> u64 {
        self.flush_count.load(Ordering::Acquire)
    }
}

impl EgfsBlockDevice for MemBlockDevice {
    fn sector_count(&self) -> u64 {
        let bytes = self.data.lock().len();
        (bytes / MEM_SECTOR_SIZE) as u64
    }

    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
        let need = count as usize * MEM_SECTOR_SIZE;
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        let Some(start) = usize::try_from(lba)
            .ok()
            .and_then(|lba| lba.checked_mul(MEM_SECTOR_SIZE))
        else {
            return EGFS_ERR_IO;
        };
        let data = self.data.lock();
        let Some(end) = start.checked_add(need) else {
            return EGFS_ERR_IO;
        };
        if end > data.len() {
            return EGFS_ERR_IO;
        }
        buf[..need].copy_from_slice(&data[start..end]);
        0
    }

    fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32 {
        if self.fail_writes.load(Ordering::Acquire) {
            return EGFS_ERR_IO;
        }
        let need = count as usize * MEM_SECTOR_SIZE;
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        let Some(start) = usize::try_from(lba)
            .ok()
            .and_then(|lba| lba.checked_mul(MEM_SECTOR_SIZE))
        else {
            return EGFS_ERR_IO;
        };
        let mut data = self.data.lock();
        let Some(end) = start.checked_add(need) else {
            return EGFS_ERR_IO;
        };
        if end > data.len() {
            return EGFS_ERR_IO;
        }
        data[start..end].copy_from_slice(&buf[..need]);
        0
    }

    fn flush(&self) -> i32 {
        self.flush_count.fetch_add(1, Ordering::AcqRel);
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mem_device_roundtrip_and_failure_injection() {
        let dev = MemBlockDevice::new(4);
        assert_eq!(dev.sector_count(), 4);
        let mut out = [0u8; 512];
        let mut input = [0x5Au8; 512];
        assert_eq!(dev.write_sectors(2, 1, &input), 0);
        assert_eq!(dev.read_sectors(2, 1, &mut out), 0);
        assert_eq!(out, input);

        dev.set_fail_writes(true);
        input[0] = 0x11;
        assert_eq!(dev.write_sectors(2, 1, &input), EGFS_ERR_IO);
        assert_eq!(dev.read_sectors(2, 1, &mut out), 0);
        assert_eq!(out[0], 0x5A);
        assert_eq!(dev.flush(), 0);
        assert_eq!(dev.flush_count(), 1);
        assert_eq!(dev.read_sectors(4, 1, &mut out), EGFS_ERR_IO);
        assert_eq!(dev.read_sectors(0, 0, &mut out), EGFS_ERR_INVAL);
    }
}
