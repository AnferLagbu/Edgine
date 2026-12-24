//! 目标 ESP 引导载荷预检。
//!
//! 真正写入 FAT32/GPT 由内核存储路径完成；安装器在任何破坏性操作前确认
//! `/boot/esp` 源树与 `/boot/kernel.bin` 完整存在，避免擦盘后才发现介质缺件。

use userlib::fs;
use userlib::sys;

use crate::error::{InstallError, Result};

const REQUIRED_BOOT_PATHS: &[&[u8]] = &[
    b"/boot/kernel.bin\0",
    b"/boot/esp/EFI/Linux/edgine.efi\0",
    b"/boot/esp/loader/entries/edgine.conf\0",
];

#[cfg(target_arch = "x86_64")]
const FALLBACK_EFI_PATH: &[u8] = b"/boot/esp/EFI/BOOT/BOOTX64.EFI\0";
#[cfg(target_arch = "aarch64")]
const FALLBACK_EFI_PATH: &[u8] = b"/boot/esp/EFI/BOOT/BOOTAA64.EFI\0";

/// 预检安装介质携带的目标 ESP 与内核文件。
///
/// # Errors
///
/// 任一必需引导载荷无法打开或关闭时返回 [`InstallError::BootPayloadMissing`].
pub fn preflight() -> Result<()> {
    for path in REQUIRED_BOOT_PATHS
        .iter()
        .copied()
        .chain(core::iter::once(FALLBACK_EFI_PATH))
    {
        let fd = fs::file_open(path, sys::O_RDONLY);
        if fd < 0 {
            return Err(InstallError::BootPayloadMissing);
        }
        let close = sys::fs_close(fd);
        if close != 0 {
            return Err(InstallError::BootPayloadMissing);
        }
    }
    Ok(())
}
