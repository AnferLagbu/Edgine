//! 安装流程编排：预检 → 选择磁盘 → 收集配置 → 确认 → 写盘 → 目标根部署 → 收尾。

use userlib::sys;
use userlib::{print, println, read_line};

use crate::boot;
use crate::console::{confirm_word, print_error, read_prompt, valid_hostname};
use crate::disk::{Disk, Disks, choose};
use crate::error::{InstallError, Result};
use crate::fsutil;
use crate::manifest::Manifest;

const INSTALL_VERSION: &str = "2.0";
const DEFAULT_HOSTNAME: &str = "edgine";
const MOUNT_POINT: &[u8] = b"/mnt\0";
const FSTAB: &str = "# Edgine filesystem table\n# <source> <mountpoint> <type> <options> <dump> <pass>\nnone /dev devfs defaults 0 0\nnone /proc procfs defaults 0 0\nnone /tmp ramfs defaults,size=64M 0 0\nLABEL=EDGINE_ESP /boot/efi vfat defaults 0 0\n";
const OS_RELEASE: &str = "NAME=\"Edgine\"\nID=edgine\nPRETTY_NAME=\"Edgine\"\nVERSION=\"0.1\"\n";

/// 安装器入口；返回进程退出码。
#[must_use]
pub fn run() -> i32 {
    let mut cmdline_buf = [0u8; 512];
    let cmdline_len = read_boot_cmdline(&mut cmdline_buf);
    let cmdline = &cmdline_buf[..cmdline_len];
    let auto = has_token(cmdline, b"edgine.install=auto");
    let no_reboot = has_token(cmdline, b"edgine.install.no-reboot=1");
    let auto_disk = parse_disk_token(cmdline);
    let result = match run_inner(auto, auto_disk) {
        Ok(()) => {
            println("");
            println("Installation completed successfully.");
            if no_reboot {
                println("Installation finished; skipping reboot (edgine.install.no-reboot=1).");
            } else if auto {
                reboot_now();
            } else {
                println("Remove the installation media, then press ENTER to reboot.");
                let mut buf = [0u8; 8];
                let _ = read_line(&mut buf);
                reboot_now();
            }
            Ok(())
        }
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            println("");
            print_error("[install] FAILED: ", e.message(), e.code());
            1
        }
    }
}

fn reboot_now() {
    sys::fs_sync();
    let _ = sys::reboot(sys::REBOOT_CMD_RESTART);
}

fn read_boot_cmdline(buf: &mut [u8]) -> usize {
    // 挂载 procfs 失败不影响交互模式；自动安装仅用于可重复的门禁腿。
    let _ = fsutil::ensure_dir(b"/proc\0");
    let _ = sys::fs_mount(b"none\0", b"/proc\0", b"procfs\0", b"defaults\0");
    match fsutil::read_small_file(b"/proc/cmdline\0", buf) {
        Ok(n) => n.min(buf.len()),
        Err(_) => 0,
    }
}

fn has_token(cmdline: &[u8], needle: &[u8]) -> bool {
    cmdline
        .split(u8::is_ascii_whitespace)
        .any(|token| token == needle)
}

fn parse_disk_token(cmdline: &[u8]) -> Option<u32> {
    const PREFIX: &[u8] = b"edgine.install.disk=";
    for token in cmdline.split(u8::is_ascii_whitespace) {
        if let Some(value) = token.strip_prefix(PREFIX) {
            let mut parsed: u32 = 0;
            if value.is_empty() {
                return None;
            }
            for &b in value {
                if !b.is_ascii_digit() {
                    return None;
                }
                parsed = parsed.checked_mul(10)?.checked_add(u32::from(b - b'0'))?;
            }
            return Some(parsed);
        }
    }
    None
}

fn run_inner(auto: bool, auto_disk: Option<u32>) -> Result<()> {
    println("========================================");
    println("        Edgine Installer v2");
    println("========================================");
    println("");
    if auto {
        println("Mode: unattended (edgine.install=auto)");
    }
    println("Checking installation media...");
    let manifest = Manifest::load()?;
    manifest.preflight()?;
    boot::preflight()?;
    println("  media payload verified");
    userlib::line(|w| {
        w.s("  payload: ")
            .d(i64::try_from(manifest.file_count()).unwrap_or(i64::MAX))
            .s(" files, ")
            .d(i64::try_from(manifest.dir_count()).unwrap_or(i64::MAX))
            .s(" directories");
    });

    let disks = Disks::probe();
    let disk = if auto {
        let target_id = auto_disk.ok_or(InstallError::AutoDiskMissing)?;
        *disks
            .items()
            .iter()
            .find(|d| d.id == target_id && d.eligible())
            .ok_or(InstallError::NoDisk)?
    } else {
        *choose(&disks)?
    };

    let hostname = if auto {
        let mut buf = [0u8; 64];
        buf[..DEFAULT_HOSTNAME.len()].copy_from_slice(DEFAULT_HOSTNAME.as_bytes());
        (buf, DEFAULT_HOSTNAME.len())
    } else {
        choose_hostname()?
    };

    if !auto {
        print_plan(&disk, &hostname.0[..hostname.1]);
        if !confirm_word("YES") {
            return Err(InstallError::Cancelled);
        }
    }

    apply_install(&manifest, disk, &hostname.0[..hostname.1])?;
    Ok(())
}

fn choose_hostname() -> Result<([u8; 64], usize)> {
    loop {
        let mut buf = [0u8; 64];
        let n = read_prompt("Hostname [edgine]: ", &mut buf);
        let (value, len) = if n == 0 {
            let mut default = [0u8; 64];
            default[..DEFAULT_HOSTNAME.len()].copy_from_slice(DEFAULT_HOSTNAME.as_bytes());
            (default, DEFAULT_HOSTNAME.len())
        } else {
            (buf, n)
        };
        if valid_hostname(&value[..len]) {
            return Ok((value, len));
        }
        println("Invalid hostname: use 1-63 lowercase letters, digits or '-' (not at ends).");
    }
}

fn print_plan(disk: &Disk, hostname: &[u8]) {
    println("");
    println("Installation plan:");
    userlib::line(|w| {
        w.s("  target disk: id=")
            .d(i64::from(disk.id))
            .s("  model=")
            .s(if disk.model_str().is_empty() {
                "(unknown)"
            } else {
                disk.model_str()
            });
    });
    let mib = u64::from(disk.sectors) / 2048;
    userlib::line(|w| {
        w.s("  capacity: ")
            .d(i64::try_from(mib).unwrap_or(i64::MAX))
            .s(" MiB");
    });
    print("  hostname: ");
    println(core::str::from_utf8(hostname).unwrap_or(DEFAULT_HOSTNAME));
    println("  filesystem: GPT + FAT32 ESP + EGFS");
    println("  WARNING: all data on the target disk will be destroyed.");
}

fn apply_install(manifest: &Manifest, disk: Disk, hostname: &[u8]) -> Result<()> {
    let sectors = u64::from(disk.sectors);
    println("");
    println("[1/6] Writing GPT partition table...");
    let r = sys::disk_partition(disk.id, sectors);
    if r != 0 {
        return Err(InstallError::Partition(r));
    }
    println("[2/6] Formatting EFI system partition...");
    let r = sys::fat_format(disk.id);
    if r != 0 {
        return Err(InstallError::FatFormat(r));
    }
    println("[3/6] Formatting EGFS target partition...");
    let r = sys::disk_format(disk.id);
    if r != 0 {
        return Err(InstallError::FormatEgfs(i64::from(r)));
    }
    println("[4/6] Mounting target filesystem...");
    let mr = sys::fs_mount(b"none\0", MOUNT_POINT, b"egfs\0", b"defaults\0");
    if mr != 0 {
        return Err(InstallError::Mount);
    }
    let result = deploy_while_mounted(manifest, disk, hostname);
    let ur = sys::fs_unmount(MOUNT_POINT);
    if let Err(e) = result {
        sys::fs_sync();
        return Err(e);
    }
    if ur != 0 {
        return Err(InstallError::Unmount);
    }
    println("[6/6] Installation finalized.");
    Ok(())
}

fn deploy_while_mounted(manifest: &Manifest, disk: Disk, hostname: &[u8]) -> Result<()> {
    println("[5/6] Deploying target root and configuration...");
    manifest.deploy()?;
    // 进入破坏性阶段后先落一个未完成标记；只有全部步骤成功才替换为完成标记。
    fsutil::write_file(b"/mnt/var/lib/edgine/installing\0", b"incomplete\n")
        .map_err(|_| InstallError::Finalize)?;

    let mut host_line = [0u8; 65];
    let hlen = hostname.len().min(64);
    host_line[..hlen].copy_from_slice(&hostname[..hlen]);
    host_line[hlen] = b'\n';
    fsutil::write_file(b"/mnt/etc/hostname\0", &host_line[..=hlen])
        .map_err(|_| InstallError::Config)?;
    fsutil::write_file(b"/mnt/etc/fstab\0", FSTAB.as_bytes()).map_err(|_| InstallError::Config)?;
    fsutil::write_file(b"/mnt/etc/os-release\0", OS_RELEASE.as_bytes())
        .map_err(|_| InstallError::Config)?;

    let arch = if cfg!(target_arch = "aarch64") {
        "aarch64"
    } else {
        "x86_64"
    };
    let mut info = [0u8; 192];
    let text = format_info(&mut info, arch, disk.id, hostname);
    fsutil::write_file(b"/mnt/etc/edgine/install.conf\0", text)
        .map_err(|_| InstallError::Config)?;

    // 在目标根挂载期间写 ESP；boot_install 从安装介质 /boot/esp 读取目标引导树。
    let r = sys::boot_install(disk.id);
    if r != 0 {
        return Err(InstallError::BootInstall(r));
    }

    let mut marker = [0u8; 128];
    let m = format_marker(&mut marker, arch, disk.id, hostname);
    fsutil::write_file(b"/mnt/var/lib/edgine/install.complete\0", m)
        .map_err(|_| InstallError::Finalize)?;
    sys::fs_sync();
    Ok(())
}

fn format_info<'a>(buf: &'a mut [u8], arch: &str, disk_id: u32, hostname: &[u8]) -> &'a [u8] {
    let mut len = 0usize;
    append(buf, &mut len, b"version=");
    append(buf, &mut len, INSTALL_VERSION.as_bytes());
    append(buf, &mut len, b"\narch=");
    append(buf, &mut len, arch.as_bytes());
    append(buf, &mut len, b"\ndisk=");
    append_dec(buf, &mut len, u64::from(disk_id));
    append(buf, &mut len, b"\nhostname=");
    append(buf, &mut len, hostname);
    append(buf, &mut len, b"\nboot=uefi-gpt\n");
    &buf[..len]
}

fn format_marker<'a>(buf: &'a mut [u8], arch: &str, disk_id: u32, hostname: &[u8]) -> &'a [u8] {
    let mut len = 0usize;
    append(buf, &mut len, b"version=");
    append(buf, &mut len, INSTALL_VERSION.as_bytes());
    append(buf, &mut len, b"\narch=");
    append(buf, &mut len, arch.as_bytes());
    append(buf, &mut len, b"\ndisk=");
    append_dec(buf, &mut len, u64::from(disk_id));
    append(buf, &mut len, b"\nhostname=");
    append(buf, &mut len, hostname);
    append(buf, &mut len, b"\nstatus=complete\n");
    &buf[..len]
}

fn append(buf: &mut [u8], len: &mut usize, data: &[u8]) {
    let available = buf.len().saturating_sub(*len);
    let n = available.min(data.len());
    buf[*len..*len + n].copy_from_slice(&data[..n]);
    *len += n;
}

fn append_dec(buf: &mut [u8], len: &mut usize, mut value: u64) {
    let mut digits = [0u8; 20];
    let mut i = digits.len();
    if value == 0 {
        i -= 1;
        digits[i] = b'0';
    } else {
        while value > 0 {
            i -= 1;
            digits[i] = b'0' + u8::try_from(value % 10).unwrap_or(0);
            value /= 10;
        }
    }
    append(buf, len, &digits[i..]);
}
