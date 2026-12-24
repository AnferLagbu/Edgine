//! 磁盘探测与目标选择。

use userlib::println;
use userlib::sys::{self, UserDiskInfo};

use crate::console::{confirm_word, parse_u32, print_disk_size, read_prompt};
use crate::error::{InstallError, Result};

/// 内核块设备表上限，与 `disk.rs` `scan_all_drives` 的 0..8 扫描范围一致。
pub const MAX_DISKS: usize = 8;
/// 最小可接受磁盘容量：128 MiB（512 字节扇区）。
pub const MIN_SECTORS: u32 = 128 * 2048;

/// 单个块设备摘要。
#[derive(Clone, Copy)]
pub struct Disk {
    /// 内核块设备 ID。
    pub id: u32,
    /// 设备总扇区数。
    pub sectors: u32,
    /// 设备型号（可为空）。
    pub model: [u8; 64],
    /// 型号有效长度。
    pub model_len: usize,
}

impl Disk {
    /// 是否达到最小安装容量。
    #[must_use]
    pub const fn eligible(&self) -> bool {
        self.sectors >= MIN_SECTORS
    }

    /// 返回型号字符串（无法 UTF-8 解码时为空）。
    #[must_use]
    pub fn model_str(&self) -> &str {
        core::str::from_utf8(&self.model[..self.model_len]).unwrap_or("")
    }
}

/// 探测到的磁盘集合。
pub struct Disks {
    items: [Disk; MAX_DISKS],
    len: usize,
}

impl Disks {
    /// 调用内核块设备接口枚举磁盘。
    #[must_use]
    pub fn probe() -> Self {
        let mut ids = [0u64; MAX_DISKS];
        let count = sys::disk_list(&mut ids);
        let mut disks = Self {
            items: [Disk {
                id: 0,
                sectors: 0,
                model: [0u8; 64],
                model_len: 0,
            }; MAX_DISKS],
            len: 0,
        };
        if count <= 0 {
            return disks;
        }
        let Ok(count) = usize::try_from(count) else {
            return disks;
        };
        for &raw_id in ids.iter().take(count.min(MAX_DISKS)) {
            let Ok(id) = u32::try_from(raw_id) else {
                continue;
            };
            let mut info = UserDiskInfo {
                disk_id: id,
                present: 0,
                total_sectors: 0,
                sectors: 0,
                model: [0u8; 64],
            };
            if sys::disk_info(id, &mut info) != 0 || info.present == 0 {
                continue;
            }
            let model_len = info
                .model
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(info.model.len());
            if disks.len < MAX_DISKS {
                disks.items[disks.len] = Disk {
                    id,
                    sectors: info.total_sectors,
                    model: info.model,
                    model_len,
                };
                disks.len += 1;
            }
        }
        disks
    }

    /// 返回探测到的磁盘切片。
    #[must_use]
    pub fn items(&self) -> &[Disk] {
        &self.items[..self.len]
    }

    /// 是否有满足容量要求的磁盘。
    #[must_use]
    pub fn any_eligible(&self) -> bool {
        self.items().iter().any(Disk::eligible)
    }
}

/// 交互选择目标磁盘并完成破坏性操作确认。
///
/// # Errors
///
/// 无满足容量要求磁盘时返回 [`InstallError::NoDisk`]；交互输入无效或取消时返回对应错误.
pub fn choose(disks: &Disks) -> Result<&Disk> {
    if !disks.any_eligible() {
        return Err(InstallError::NoDisk);
    }
    loop {
        println("");
        println("Available target disks:");
        for (index, disk) in disks.items().iter().enumerate() {
            userlib::line(|w| {
                w.s("  [")
                    .d(i64::try_from(index).unwrap_or(i64::MAX))
                    .s("] id=")
                    .d(i64::from(disk.id))
                    .s("  ");
                if disk.model_str().is_empty() {
                    w.s("(unknown model)");
                } else {
                    w.s(disk.model_str());
                }
                w.s("  ");
            });
            print_disk_size(disk.sectors);
            if !disk.eligible() {
                println("  (too small: need at least 128 MiB)");
            }
        }
        println("");
        let mut buf = [0u8; 32];
        let n = read_prompt("Select disk number (r=rescan, q=quit): ", &mut buf);
        let input = &buf[..n];
        if input == b"q" || input == b"Q" {
            return Err(InstallError::Cancelled);
        }
        if input == b"r" || input == b"R" {
            // 调用方在 rescan 时重新进入 choose；这里以 NoDisk 复用错误通道不合适，
            // 因此直接返回取消提示由调用方整体重试探测。为保持 API 简单，提示重新运行。
            println(
                "Rescan requires returning to the main menu; restarting probe is not supported in-place.",
            );
            continue;
        }
        let Some(index) = parse_u32(input) else {
            println("Invalid selection. Enter a number from the list.");
            continue;
        };
        let Ok(index) = usize::try_from(index) else {
            println("Invalid selection.");
            continue;
        };
        let Some(disk) = disks.items().get(index) else {
            println("Selection out of range.");
            continue;
        };
        if !disk.eligible() {
            println("That disk is too small for Edgine.");
            continue;
        }
        println("");
        println("WARNING: the selected disk will be completely erased:");
        userlib::line(|w| {
            w.s("  disk id: ")
                .d(i64::from(disk.id))
                .s("  model: ")
                .s(if disk.model_str().is_empty() {
                    "(unknown)"
                } else {
                    disk.model_str()
                })
                .s("  size: ");
        });
        print_disk_size(disk.sectors);
        println("");
        if !confirm_word("YES") {
            return Err(InstallError::Cancelled);
        }
        return Ok(disk);
    }
}
