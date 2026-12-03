// SPDX-License-Identifier: MPL-2.0
//! `BlockDevice` 批量契约 host 侧测试.
//!
//! 追踪：`docs/plan/block-scheduling-engineering.md` B-01.
//!
//! 覆盖默认多扇区实现、单次上限、512 字节倍数校验与负数 errno 返回；
//! 不依赖真实硬件。

use edgine::kernel::privileged::egdf::BlockDevice;

/// 只实现单扇区接口的旧驱动.
struct LegacyDevice {
    reads: u32,
    writes: u32,
    last_read_sector: u64,
    last_write_sector: u64,
}

impl LegacyDevice {
    fn new() -> Self {
        Self {
            reads: 0,
            writes: 0,
            last_read_sector: 0,
            last_write_sector: 0,
        }
    }
}

impl BlockDevice for LegacyDevice {
    fn blk_read(&mut self, sector: u64, buf: &mut [u8]) -> i32 {
        self.reads += 1;
        self.last_read_sector = sector;
        if buf.len() < 512 {
            return -22;
        }
        0
    }

    fn blk_write(&mut self, sector: u64, buf: &[u8]) -> i32 {
        self.writes += 1;
        self.last_write_sector = sector;
        if buf.len() < 512 {
            return -22;
        }
        0
    }

    fn blk_is_present(&self) -> bool {
        true
    }

    fn blk_total_sectors(&self) -> u64 {
        1024
    }
}

/// 只声明批量上限、复用默认循环实现的驱动.
struct MaxOnlyDevice {
    reads: u32,
    writes: u32,
}

impl MaxOnlyDevice {
    fn new() -> Self {
        Self {
            reads: 0,
            writes: 0,
        }
    }
}

impl BlockDevice for MaxOnlyDevice {
    fn blk_read(&mut self, _sector: u64, _buf: &mut [u8]) -> i32 {
        self.reads += 1;
        0
    }

    fn blk_write(&mut self, _sector: u64, _buf: &[u8]) -> i32 {
        self.writes += 1;
        0
    }

    fn blk_max_sectors(&self) -> u16 {
        4
    }

    fn blk_is_present(&self) -> bool {
        true
    }

    fn blk_total_sectors(&self) -> u64 {
        1024
    }
}

#[test]
fn legacy_driver_defaults_to_one_sector() {
    let mut dev = LegacyDevice::new();
    assert_eq!(dev.blk_max_sectors(), 1);

    let mut one = [0u8; 512];
    assert_eq!(dev.blk_read_multi(7, &mut one), 0);
    assert_eq!(dev.reads, 1);
    assert_eq!(dev.last_read_sector, 7);

    let mut two = [0u8; 1024];
    assert_eq!(dev.blk_read_multi(0, &mut two), -22);
    assert_eq!(dev.reads, 1, "超过上限的请求不得调用底层 blk_read");
}

#[test]
fn default_multi_loops_up_to_declared_max() {
    let mut dev = MaxOnlyDevice::new();
    let mut buf = [0u8; 2048];
    assert_eq!(dev.blk_read_multi(10, &mut buf), 0);
    assert_eq!(dev.reads, 4, "默认实现应按上限逐扇区循环");

    assert_eq!(dev.blk_write_multi(20, &buf), 0);
    assert_eq!(dev.writes, 4, "默认写实现应按上限逐扇区循环");
}

#[test]
fn multi_rejects_non_sector_multiple_and_zero_length() {
    let mut dev = LegacyDevice::new();
    let mut odd = [0u8; 513];
    assert_eq!(dev.blk_read_multi(0, &mut odd), -22);
    assert_eq!(dev.blk_write_multi(0, &odd), -22);
    assert_eq!(dev.reads, 0);
    assert_eq!(dev.writes, 0);

    assert_eq!(dev.blk_read_multi(0, &mut []), -22);
    assert_eq!(dev.blk_write_multi(0, &[]), -22);
}

#[test]
fn multi_rejects_sector_count_overflow() {
    let mut dev = MaxOnlyDevice::new();
    // 4 扇区上限: 5 扇区必须拒绝, 且不得进入底层循环.
    let mut buf = [0u8; 2560];
    assert_eq!(dev.blk_read_multi(0, &mut buf), -22);
    assert_eq!(dev.reads, 0);
}
