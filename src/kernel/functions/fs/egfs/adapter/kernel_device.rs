#![deny(unsafe_code)]
#![deny(missing_docs)]
//! Edgine 块设备适配器: 把 EGDF 块接口接到可移植 `EgfsBlockDevice`.

use crate::functions::fs::egfs::portable::block::{EGFS_ERR_INVAL, EGFS_ERR_IO, EgfsBlockDevice};
use crate::privileged::driver::block;

/// 以 EGDF 全局驱动器下标标识的内核块设备适配器.
pub struct KernelBlockDevice {
    drive: u8,
}

impl KernelBlockDevice {
    /// 绑定 EGDF 全局驱动器下标.
    #[must_use]
    pub fn new(drive: u8) -> Self {
        Self { drive }
    }

    /// 当前注册表中的块设备数量 (仅用于诊断日志).
    #[must_use]
    pub fn device_count() -> usize {
        block::block_device_count()
    }
}

impl EgfsBlockDevice for KernelBlockDevice {
    fn sector_count(&self) -> u64 {
        if block::hdd_is_present(self.drive) {
            block::hdd_total_sectors(self.drive)
        } else {
            0
        }
    }

    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
        let need = crate::functions::intcast::usize_from_u64(u64::from(count) * 512);
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        match crate::privileged::egdf::egdf_blk_read_sectors(
            self.drive,
            lba,
            count,
            &mut buf[..need],
        ) {
            Ok(()) => 0,
            Err(error) => error.as_i32(),
        }
    }

    fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32 {
        let need = crate::functions::intcast::usize_from_u64(u64::from(count) * 512);
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        match crate::privileged::egdf::egdf_blk_write_sectors(self.drive, lba, count, &buf[..need])
        {
            Ok(()) => 0,
            Err(error) => error.as_i32(),
        }
    }

    fn flush(&self) -> i32 {
        let rc = block::hdd_flush(self.drive);
        if rc == 0 { 0 } else { rc.min(EGFS_ERR_IO) }
    }
}
