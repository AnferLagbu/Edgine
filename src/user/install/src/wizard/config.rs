//! 系统配置 — 主机名 + 目录树 + fstab (写入 FHS 目标根 /mnt)

use userlib::fs;
use userlib::sys;
use userlib::{print, println, read_line};

const DEFAULT_HOSTNAME: &[u8] = b"localhost\0";
const HOSTNAME_FILE: &[u8] = b"/mnt/etc/hostname\0";
const FSTAB_FILE: &[u8] = b"/mnt/etc/fstab\0";

fn mkdir(path: &[u8]) {
    let mut p = [0u8; 128];
    let len = core::cmp::min(path.len(), 127);
    p[..len].copy_from_slice(&path[..len]);
    p[len] = 0;
    let _ = sys::fs_mkdir(&p[..=len]);
}

pub fn hostname() {
    println("");
    println("--- Step 5: System Configuration ---");
    println("");
    print("Enter hostname (default: localhost): ");
    let mut h = [0u8; 64];
    let len = read_line(&mut h);
    let name: &[u8] = if len == 0 {
        DEFAULT_HOSTNAME
    } else {
        &h[..=len]
    };
    let name_len = if len == 0 { 9 } else { len };
    let r = sys::sethostname(&name[..name_len]);
    if r == 0 {
        print("Hostname set to: ");
        let s = core::str::from_utf8(&name[..name_len]).unwrap_or("?");
        println(s);
    } else {
        println("Warning: Failed to set hostname, using default.");
    }
    let fd = fs::file_open(HOSTNAME_FILE, sys::O_CREAT | sys::O_WRONLY | sys::O_TRUNC);
    if fd >= 0 {
        let _ = sys::fs_write(fd, &name[..name_len]);
        let _ = sys::fs_close(fd);
    }
    println("");
    println("System configuration complete!");
}

pub fn directory_tree() {
    println("Creating directory structure...");
    for dir in [
        b"/mnt/bin\0".as_slice(),
        b"/mnt/boot\0".as_slice(),
        b"/mnt/boot/efi\0".as_slice(),
        b"/mnt/dev\0".as_slice(),
        b"/mnt/etc\0".as_slice(),
        b"/mnt/etc/edgine\0".as_slice(),
        b"/mnt/home\0".as_slice(),
        b"/mnt/lib\0".as_slice(),
        b"/mnt/lib/modules\0".as_slice(),
        b"/mnt/media\0".as_slice(),
        b"/mnt/mnt\0".as_slice(),
        b"/mnt/opt\0".as_slice(),
        b"/mnt/proc\0".as_slice(),
        b"/mnt/root\0".as_slice(),
        b"/mnt/run\0".as_slice(),
        b"/mnt/sbin\0".as_slice(),
        b"/mnt/srv\0".as_slice(),
        b"/mnt/sys\0".as_slice(),
        b"/mnt/tmp\0".as_slice(),
        b"/mnt/usr\0".as_slice(),
        b"/mnt/usr/bin\0".as_slice(),
        b"/mnt/usr/lib\0".as_slice(),
        b"/mnt/usr/sbin\0".as_slice(),
        b"/mnt/usr/share\0".as_slice(),
        b"/mnt/usr/share/backgrounds\0".as_slice(),
        b"/mnt/usr/share/fonts\0".as_slice(),
        b"/mnt/usr/share/icons\0".as_slice(),
        b"/mnt/usr/share/themes\0".as_slice(),
        b"/mnt/var\0".as_slice(),
        b"/mnt/var/cache\0".as_slice(),
        b"/mnt/var/lib\0".as_slice(),
        b"/mnt/var/lib/edgine\0".as_slice(),
        b"/mnt/var/log\0".as_slice(),
        b"/mnt/var/tmp\0".as_slice(),
    ] {
        mkdir(dir);
    }
    println("  [OK] Directory structure created");
}

pub fn fstab() {
    let fd = fs::file_open(FSTAB_FILE, sys::O_CREAT | sys::O_WRONLY | sys::O_TRUNC);
    if fd < 0 {
        println("  [WARN] Failed to create fstab");
        return;
    }
    let content = b"# Edgine Filesystem Configuration\n# Format: source mountpoint type options\n\nnone    /dev      devfs   defaults\nnone    /proc     procfs  defaults\nnone    /tmp      ramfs   defaults,size=64M\nLABEL=EDGINE_ESP /boot/efi vfat defaults 0 0\n";
    let _ = sys::fs_write(fd, content);
    let _ = sys::fs_close(fd);
    println("  [OK] fstab created");
}
