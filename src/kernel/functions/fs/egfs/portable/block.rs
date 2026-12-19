#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 可移植块设备边界.
//!
//! 核心只通过 [`EgfsBlockDevice`] 收发扇区, 不直接调用 Edgine 块层.

/// 无效参数 (负 errno, 与内核错误码一致).
pub const EGFS_ERR_INVAL: i32 = -22;
/// I/O 错误 (负 errno).
pub const EGFS_ERR_IO: i32 = -5;
/// 设备不存在 (负 errno).
pub const EGFS_ERR_NODEV: i32 = -19;

/// EGFS 崩溃注入点: 供测试设备在事务提交各阶段模拟掉电.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum EgfsFailPoint {
    /// 文件数据块写完之后.
    DataWriteAfter = 0,
    /// 元数据根块写完之后 (ZIL 提交块之前).
    MetadataWriteAfter = 1,
    /// ZIL 提交块写完之后 (uberblock 之前).
    ZilWriteAfter = 2,
    /// uberblock 扇区写入之前.
    UberblockBefore = 3,
    /// uberblock 扇区写入之后、flush 之前.
    UberblockAfter = 4,
    /// uberblock 持久化屏障之前.
    FlushBefore = 5,
    /// uberblock 持久化屏障之后.
    FlushAfter = 6,
}

/// EGFS 块设备接口: 以 512 字节扇区为单位读写, 成功返回 0, 失败返回负 errno.
pub trait EgfsBlockDevice: Send + Sync {
    /// 设备总扇区数; 0 表示设备不存在或容量未知.
    fn sector_count(&self) -> u64;

    /// 从 `lba` 起连续读取 `count` 个扇区到 `buf` (长度不少于 `count * 512`).
    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32;

    /// 从 `lba` 起连续写入 `count` 个扇区, 数据取自 `buf` (长度不少于 `count * 512`).
    fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32;

    /// 下发持久化屏障, 成功返回 0.
    fn flush(&self) -> i32;

    /// 事务阶段 failpoint 钩子; 默认无操作返回 0, 测试设备可在此注入掉电失败.
    fn failpoint(&self, _point: EgfsFailPoint) -> i32 {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use std::sync::Mutex;

    /// 测试用内存块设备: 固定扇区数, 支持部分写失败注入.
    struct MockDev {
        data: Mutex<Vec<u8>>,
        fail_writes: bool,
    }

    impl EgfsBlockDevice for MockDev {
        fn sector_count(&self) -> u64 {
            (self.data.lock().expect("锁中毒").len() / 512) as u64
        }

        fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
            let need = count as usize * 512;
            if count == 0 || buf.len() < need {
                return EGFS_ERR_INVAL;
            }
            let data = self.data.lock().expect("锁中毒");
            let start = lba as usize * 512;
            if start + need > data.len() {
                return EGFS_ERR_IO;
            }
            buf[..need].copy_from_slice(&data[start..start + need]);
            0
        }

        fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32 {
            if self.fail_writes {
                return EGFS_ERR_IO;
            }
            let need = count as usize * 512;
            if count == 0 || buf.len() < need {
                return EGFS_ERR_INVAL;
            }
            let mut data = self.data.lock().expect("锁中毒");
            let start = lba as usize * 512;
            if start + need > data.len() {
                return EGFS_ERR_IO;
            }
            data[start..start + need].copy_from_slice(&buf[..need]);
            0
        }

        fn flush(&self) -> i32 {
            0
        }
    }

    /// 正常读写往返.
    #[test]
    fn test_block_device_roundtrip() {
        let dev = MockDev {
            data: Mutex::new(vec![0u8; 1024]),
            fail_writes: false,
        };
        assert_eq!(dev.sector_count(), 2);
        let mut buf = [0xAAu8; 512];
        assert_eq!(dev.write_sectors(1, 1, &buf), 0);
        buf.fill(0);
        assert_eq!(dev.read_sectors(1, 1, &mut buf), 0);
        assert!(buf.iter().all(|&b| b == 0xAA));
    }

    /// 越界与写失败必须返回负 errno, 不得静默成功.
    #[test]
    fn test_block_device_rejects_invalid_io() {
        let dev = MockDev {
            data: Mutex::new(vec![0u8; 512]),
            fail_writes: true,
        };
        let mut buf = [0u8; 512];
        assert_eq!(dev.read_sectors(1, 1, &mut buf), EGFS_ERR_IO);
        assert_eq!(dev.write_sectors(0, 1, &buf), EGFS_ERR_IO);
        assert_eq!(dev.read_sectors(0, 0, &mut buf), EGFS_ERR_INVAL);
        assert_eq!(dev.read_sectors(0, 2, &mut buf), EGFS_ERR_INVAL);
    }
}
