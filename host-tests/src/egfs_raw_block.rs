//! Linux 真实 USB 整盘块设备后端与安全门禁.
//!
//! 只接受显式的 `/dev/disk/by-id/usb-*` 整盘设备路径: 校验 USB 传输、序列号、
//! 容量与 512 字节逻辑扇区, 拒绝分区、已挂载设备与根盘.

#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::{
    EGFS_ERR_INVAL, EGFS_ERR_IO, EgfsBlockDevice,
};
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;

/// EGFS 统一扇区大小 (字节).
const SECTOR_SIZE: u64 = 512;
/// 扇区大小的 `usize` 形式, 避免重复整数转换.
const SECTOR_SIZE_USIZE: usize = 512;
/// USB 设备必须来自 `/dev/disk/by-id/usb-*`.
const USB_BY_ID_PREFIX: &str = "/dev/disk/by-id/usb-";
/// 真实 U 盘验收最小容量 (16 MiB), 低于此值直接拒绝.
const MIN_USB_SECTORS: u64 = 16 * 1024 * 1024 / SECTOR_SIZE;

/// 已校验的真实 USB 块设备信息.
#[derive(Debug, Clone)]
pub struct RawDeviceInfo {
    /// `canonicalize` 后的真实块设备路径 (例如 `/dev/sda`).
    pub canonical_path: PathBuf,
    /// 用户传入的 `/dev/disk/by-id/usb-*` 路径.
    pub by_id_path: PathBuf,
    /// sysfs 中的整盘内核名 (例如 `sda`).
    pub disk_name: String,
    /// USB 设备 sysfs `serial` 属性.
    pub serial: String,
    /// 512 字节扇区总数.
    pub sector_count: u64,
    /// 队列逻辑扇区大小.
    pub logical_sector_size: u64,
    /// 队列物理扇区大小.
    pub physical_sector_size: u64,
    /// 设备号 (`st_rdev`), 打开后用于防止校验与使用之间换盘.
    pub rdev: u64,
}

/// 真实块设备后端: 以 512 字节扇区读写整盘设备.
pub struct RawBlockDevice {
    file: Mutex<File>,
    sector_count: u64,
}

impl RawBlockDevice {
    fn open_from_info(info: &RawDeviceInfo) -> Result<Self, String> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&info.canonical_path)
            .map_err(|err| format!("打开块设备失败 {}: {err}", info.canonical_path.display()))?;
        let meta = file
            .metadata()
            .map_err(|err| format!("读取块设备元数据失败: {err}"))?;
        if !meta.file_type().is_block_device() || meta.rdev() != info.rdev {
            return Err("块设备在校验后发生变化, 已拒绝继续".to_string());
        }
        Ok(Self {
            file: Mutex::new(file),
            sector_count: info.sector_count,
        })
    }
}

impl EgfsBlockDevice for RawBlockDevice {
    fn sector_count(&self) -> u64 {
        self.sector_count
    }

    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
        let need = count as usize * SECTOR_SIZE_USIZE;
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        let Some(offset) = lba.checked_mul(SECTOR_SIZE).filter(|off| {
            off.checked_add(need as u64)
                .is_some_and(|end| end <= self.sector_count * SECTOR_SIZE)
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
        let need = count as usize * SECTOR_SIZE_USIZE;
        if count == 0 || buf.len() < need {
            return EGFS_ERR_INVAL;
        }
        let Some(offset) = lba.checked_mul(SECTOR_SIZE).filter(|off| {
            off.checked_add(need as u64)
                .is_some_and(|end| end <= self.sector_count * SECTOR_SIZE)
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

/// 打开 EGFS 数据设备: 普通文件走镜像后端, 块设备走受约束的 USB 整盘后端.
///
/// # Errors
/// 路径不存在、块设备未通过安全门禁或底层打开失败时返回错误文本.
pub fn open_data_device(path: &Path) -> Result<Arc<dyn EgfsBlockDevice>, String> {
    let meta =
        fs::metadata(path).map_err(|err| format!("打开设备失败 {}: {err}", path.display()))?;
    if meta.file_type().is_block_device() {
        let (device, _) = open_raw_block_device(path)?;
        return Ok(Arc::new(device));
    }
    let device = FileBlockDevice::open(path).map_err(|err| format!("打开镜像失败: {err}"))?;
    Ok(Arc::new(device))
}

/// 判断路径是否为块设备 (不打开、不写入).
///
/// # Errors
/// 路径元数据不可读时返回错误文本.
pub fn is_block_device(path: &Path) -> Result<bool, String> {
    let meta =
        fs::metadata(path).map_err(|err| format!("读取设备信息失败 {}: {err}", path.display()))?;
    Ok(meta.file_type().is_block_device())
}

/// 校验并打开真实 USB 整盘块设备.
///
/// # Errors
/// 路径不符合 `/dev/disk/by-id/usb-*`、不是 USB 整盘、序列号/容量不匹配、
/// 设备或其分区已挂载、根盘误选、逻辑扇区不是 512 字节或打开失败时返回错误文本.
pub fn open_raw_block_device(path: &Path) -> Result<(RawBlockDevice, RawDeviceInfo), String> {
    let info = inspect_raw_usb_device(path, None, None)?;
    let device = RawBlockDevice::open_from_info(&info)?;
    Ok((device, info))
}

/// 校验真实 USB 整盘块设备安全条件并返回设备信息.
///
/// # Errors
/// 任一安全门禁不满足或 sysfs 信息读取失败时返回错误文本.
pub fn inspect_raw_usb_device(
    path: &Path,
    expect_serial: Option<&str>,
    expect_size_mib: Option<u64>,
) -> Result<RawDeviceInfo, String> {
    validate_usb_by_id_path(path)?;
    let canonical_path = fs::canonicalize(path)
        .map_err(|err| format!("解析设备路径失败 {}: {err}", path.display()))?;
    let meta = fs::metadata(&canonical_path)
        .map_err(|err| format!("读取设备信息失败 {}: {err}", canonical_path.display()))?;
    if !meta.file_type().is_block_device() {
        return Err(format!(
            "拒绝非块设备路径: {} (不是块设备)",
            canonical_path.display()
        ));
    }
    let rdev = meta.rdev();
    let (major, minor) = split_rdev(rdev);
    let sysfs_link = PathBuf::from(format!("/sys/dev/block/{major}:{minor}"));
    let sysfs_path = fs::canonicalize(&sysfs_link)
        .map_err(|err| format!("解析块设备 sysfs 失败 {}: {err}", sysfs_link.display()))?;
    let Some((disk_name, whole_disk)) = parse_block_sysfs_path(&sysfs_path) else {
        return Err(format!(
            "无法从 sysfs 识别块设备整盘名: {}",
            sysfs_path.display()
        ));
    };
    if !whole_disk {
        return Err(format!(
            "拒绝分区设备 {}: 只接受 USB 整盘设备",
            canonical_path.display()
        ));
    }
    let block_dir = Path::new("/sys/class/block").join(&disk_name);
    let logical_sector_size = read_sysfs_u64(&block_dir.join("queue/logical_block_size"))?;
    let physical_sector_size = read_sysfs_u64(&block_dir.join("queue/physical_block_size"))?;
    if logical_sector_size != SECTOR_SIZE {
        return Err(format!(
            "拒绝逻辑扇区大小 {logical_sector_size} 字节的设备: EGFS 块设备后端要求 512 字节"
        ));
    }
    let sector_count = read_sysfs_u64(&block_dir.join("size"))?;
    if sector_count < MIN_USB_SECTORS {
        return Err(format!(
            "设备容量过小: {sector_count} 扇区, 低于最小值 {MIN_USB_SECTORS} 扇区 (16 MiB)"
        ));
    }
    if let Some(expected_mib) = expect_size_mib {
        let actual_mib = sector_count.saturating_mul(SECTOR_SIZE) / (1024 * 1024);
        if actual_mib != expected_mib {
            return Err(format!(
                "设备容量不匹配: 期望 {expected_mib} MiB, 实际 {actual_mib} MiB"
            ));
        }
    }
    let serial = usb_serial_from_sysfs(&sysfs_path).ok_or_else(|| {
        format!(
            "拒绝非 USB 或缺少序列号的整盘设备: {}",
            canonical_path.display()
        )
    })?;
    if let Some(expected) = expect_serial
        && serial != expected
    {
        return Err(format!("USB 序列号不匹配: 期望 {expected}, 实际 {serial}"));
    }
    let mounted = mounted_disk_names()?;
    if mounted.iter().any(|name| name == &disk_name) {
        return Err(format!(
            "拒绝已挂载设备或其分区: 整盘 {disk_name} 当前存在挂载点, 请先全部卸载"
        ));
    }
    Ok(RawDeviceInfo {
        canonical_path,
        by_id_path: path.to_path_buf(),
        disk_name,
        serial,
        sector_count,
        logical_sector_size,
        physical_sector_size,
        rdev,
    })
}

/// 安全格式化真实 USB 整盘为 EGFS v2.
///
/// # Errors
/// 缺少强制开关、安全门禁不通过或核心格式化/同步失败时返回错误文本.
pub fn format_raw_usb_device(
    path: &Path,
    expect_serial: &str,
    expect_size_mib: Option<u64>,
    force: bool,
) -> Result<RawDeviceInfo, String> {
    if !force {
        return Err("拒绝执行: 必须显式传入 --force 才允许格式化 USB 整盘".to_string());
    }
    let info = inspect_raw_usb_device(path, Some(expect_serial), expect_size_mib)?;
    let device = RawBlockDevice::open_from_info(&info)?;
    let fs = Egfs::format(Arc::new(device)).map_err(|err| format!("格式化失败: {err:?}"))?;
    if fs.format_version() != 2 {
        return Err(format!("格式化后版本异常: {}", fs.format_version()));
    }
    fs.sync().map_err(|err| format!("同步失败: {err:?}"))?;
    Ok(info)
}

/// 打印 `egfs-mkfs` 用法.
#[must_use]
pub fn mkfs_usage() -> &'static str {
    "用法: egfs-mkfs --device /dev/disk/by-id/usb-... --force --expect-serial <SERIAL> [--expect-size-mib <N>]"
}

/// 解析并执行 `egfs-mkfs` CLI 参数 (不包含 argv[0]).
///
/// # Errors
/// 参数缺失、冲突、设备门禁不通过或格式化失败时返回错误文本.
pub fn run_mkfs_cli(args: &[String]) -> Result<(), String> {
    let mut device: Option<String> = None;
    let mut expect_serial: Option<String> = None;
    let mut expect_size_mib: Option<u64> = None;
    let mut force = false;
    let mut index = 0usize;
    while index < args.len() {
        match args[index].as_str() {
            "--device" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("--device 缺少路径".to_string());
                };
                device = Some(value.clone());
                index += 2;
            }
            "--expect-serial" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("--expect-serial 缺少序列号".to_string());
                };
                expect_serial = Some(value.clone());
                index += 2;
            }
            "--expect-size-mib" => {
                let Some(value) = args.get(index + 1) else {
                    return Err("--expect-size-mib 缺少 MiB 数值".to_string());
                };
                expect_size_mib = Some(
                    value
                        .parse::<u64>()
                        .map_err(|_| format!("--expect-size-mib 非整数: {value}"))?,
                );
                index += 2;
            }
            "--force" => {
                force = true;
                index += 1;
            }
            "-h" | "--help" | "help" => {
                println!("{}", mkfs_usage());
                return Ok(());
            }
            other => return Err(format!("未知参数: {other}\n{}", mkfs_usage())),
        }
    }
    if !force {
        return Err(format!("拒绝执行: 必须显式传入 --force\n{}", mkfs_usage()));
    }
    let Some(device) = device else {
        return Err(format!("缺少 --device\n{}", mkfs_usage()));
    };
    let Some(expect_serial) = expect_serial else {
        return Err(format!("缺少 --expect-serial\n{}", mkfs_usage()));
    };
    let info = format_raw_usb_device(Path::new(&device), &expect_serial, expect_size_mib, force)?;
    let size_mib = info.sector_count.saturating_mul(SECTOR_SIZE) / (1024 * 1024);
    println!(
        "formatted: {} (v2, {} MiB, {} sectors, logical={} physical={}, serial={})",
        info.by_id_path.display(),
        size_mib,
        info.sector_count,
        info.logical_sector_size,
        info.physical_sector_size,
        info.serial
    );
    Ok(())
}

fn validate_usb_by_id_path(path: &Path) -> Result<(), String> {
    let Some(text) = path.to_str() else {
        return Err("拒绝非 UTF-8 设备路径".to_string());
    };
    if !text.starts_with(USB_BY_ID_PREFIX) {
        return Err(format!(
            "拒绝设备路径 {text}: 只接受 {USB_BY_ID_PREFIX}* 形式的 USB by-id 整盘路径"
        ));
    }
    if text.contains("..") {
        return Err(format!("拒绝包含 .. 的设备路径: {text}"));
    }
    if text.contains("-part") {
        return Err(format!("拒绝分区 by-id 路径: {text}"));
    }
    Ok(())
}

fn read_sysfs_u64(path: &Path) -> Result<u64, String> {
    let text =
        fs::read_to_string(path).map_err(|err| format!("读取 {} 失败: {err}", path.display()))?;
    text.trim()
        .parse::<u64>()
        .map_err(|err| format!("解析 {} 失败: {err}", path.display()))
}

fn split_rdev(dev: u64) -> (u64, u64) {
    let major = ((dev >> 8) & 0xfff) | ((dev >> 32) & 0xffff_f000);
    let minor = (dev & 0xff) | ((dev >> 12) & 0xffff_ff00);
    (major, minor)
}

fn parse_block_sysfs_path(sysfs_path: &Path) -> Option<(String, bool)> {
    let components: Vec<&std::ffi::OsStr> = sysfs_path
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect();
    let block_index = components.iter().position(|name| *name == "block")?;
    let disk = components.get(block_index + 1)?.to_str()?.to_string();
    let last = components.last()?.to_str()?;
    Some((disk.clone(), last == disk))
}

fn usb_serial_from_sysfs(block_sysfs_path: &Path) -> Option<String> {
    for ancestor in block_sysfs_path.ancestors() {
        if !ancestor.join("idVendor").is_file() {
            continue;
        }
        let is_usb = fs::canonicalize(ancestor.join("subsystem"))
            .ok()
            .and_then(|path| path.file_name().map(|name| name == "usb"))
            .unwrap_or(false);
        if !is_usb {
            continue;
        }
        let serial = fs::read_to_string(ancestor.join("serial")).ok()?;
        let trimmed = serial.trim();
        if trimmed.is_empty() {
            return None;
        }
        return Some(trimmed.to_string());
    }
    None
}

fn disk_name_for_dev_string(dev: &str) -> Option<String> {
    let (major_text, minor_text) = dev.split_once(':')?;
    let major = major_text.parse::<u64>().ok()?;
    let minor = minor_text.parse::<u64>().ok()?;
    let link = PathBuf::from(format!("/sys/dev/block/{major}:{minor}"));
    let canonical = fs::canonicalize(link).ok()?;
    parse_block_sysfs_path(&canonical).map(|(disk, _)| disk)
}

fn mounted_disk_names() -> Result<Vec<String>, String> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")
        .map_err(|err| format!("读取 /proc/self/mountinfo 失败: {err}"))?;
    let mut names: Vec<String> = Vec::new();
    for line in mountinfo.lines() {
        if let Some(dev) = line.split_whitespace().nth(2)
            && let Some(name) = disk_name_for_dev_string(dev)
            && !names.iter().any(|existing| existing == &name)
        {
            names.push(name);
        }
    }
    if let Ok(swaps) = fs::read_to_string("/proc/swaps") {
        for line in swaps.lines().skip(1) {
            if let Some(path) = line.split_whitespace().next()
                && let Ok(meta) = fs::metadata(path)
                && let Some(name) = parse_block_sysfs_path(
                    &fs::canonicalize(format!(
                        "/sys/dev/block/{}:{}",
                        split_rdev(meta.rdev()).0,
                        split_rdev(meta.rdev()).1
                    ))
                    .unwrap_or_default(),
                )
                .map(|(disk, _)| disk)
                && !names.iter().any(|existing| existing == &name)
            {
                names.push(name);
            }
        }
    }
    Ok(names)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        std::env::temp_dir().join(format!(
            "egfs_raw_{name}_{}_{nanos}.tmp",
            std::process::id()
        ))
    }

    #[test]
    fn validates_usb_by_id_path_shape() {
        assert!(
            validate_usb_by_id_path(Path::new(
                "/dev/disk/by-id/usb-Netac_OnlyDisk_3085474631620003-0:0"
            ))
            .is_ok()
        );
        for bad in [
            "/dev/sda",
            "/dev/disk/by-id/ata-FOO",
            "/dev/disk/by-id/usb-Netac_OnlyDisk_3085474631620003-0:0-part1",
            "/dev/disk/by-id/usb-../sda",
        ] {
            assert!(validate_usb_by_id_path(Path::new(bad)).is_err(), "{bad}");
        }
    }

    #[test]
    fn splits_dev_t_major_minor() {
        assert_eq!(split_rdev(0x0800), (8, 0));
        assert_eq!(split_rdev((259u64 << 8) | 3), (259, 3));
    }

    #[test]
    fn parses_whole_disk_and_partition_sysfs_paths() {
        assert_eq!(
            parse_block_sysfs_path(Path::new("/sys/devices/pci/block/sda")),
            Some(("sda".to_string(), true))
        );
        assert_eq!(
            parse_block_sysfs_path(Path::new("/sys/devices/pci/block/sda/sda1")),
            Some(("sda".to_string(), false))
        );
        assert_eq!(parse_block_sysfs_path(Path::new("/sys/devices/pci")), None);
    }

    #[test]
    fn format_requires_force_and_usb_by_id_path() {
        let err = format_raw_usb_device(Path::new("/dev/sda"), "serial", None, false)
            .expect_err("缺少 force 必须拒绝");
        assert!(err.contains("--force"), "{err}");
        let err = format_raw_usb_device(Path::new("/dev/sda"), "serial", None, true)
            .expect_err("非 by-id usb 路径必须拒绝");
        assert!(err.contains("/dev/disk/by-id/usb-"), "{err}");
        assert!(
            format_raw_usb_device(
                Path::new("/dev/disk/by-id/usb-Netac_OnlyDisk_X-0:0-part1"),
                "X",
                None,
                true
            )
            .is_err()
        );
    }

    #[test]
    fn regular_file_is_not_raw_block_device() {
        let path = temp_path("regular");
        fs::write(&path, [0u8; 1024]).expect("写临时文件失败");
        let err = open_raw_block_device(&path)
            .err()
            .expect("普通文件必须被拒绝");
        assert!(err.contains("/dev/disk/by-id/usb-"), "{err}");
        let _ = fs::remove_file(path);
    }

    #[test]
    fn open_data_device_keeps_file_image_backend() {
        let path = temp_path("image");
        fs::write(&path, [0u8; 1024]).expect("写临时镜像失败");
        let dev = open_data_device(&path).expect("普通镜像应走文件后端");
        assert_eq!(dev.sector_count(), 2);
        let _ = fs::remove_file(path);
    }

    #[test]
    fn mkfs_cli_requires_explicit_arguments() {
        let err = run_mkfs_cli(&["--force".to_string()]).expect_err("缺少 --device 必须拒绝");
        assert!(err.contains("--device"), "{err}");
        let err = run_mkfs_cli(&[
            "--device".to_string(),
            "/dev/disk/by-id/usb-Netac_OnlyDisk_X-0:0".to_string(),
            "--expect-serial".to_string(),
            "X".to_string(),
        ])
        .expect_err("缺少 --force 必须拒绝");
        assert!(err.contains("--force"), "{err}");
    }
}
