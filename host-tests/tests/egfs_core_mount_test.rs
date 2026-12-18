//! EGFS 可移植核心挂载测试: 不经过 Edgine 块设备层, 直接用注入块设备完成 format/open/读写.

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const SECTORS: u64 = 32_768;

fn write_read_roundtrip(fs: &Egfs) {
    fs.mkdir("/docs", 0).expect("创建目录失败");
    let fd = fs
        .open_file("/docs/hello.txt", 0x0102, 0)
        .expect("创建文件失败");
    let payload = b"hello portable egfs";
    let len = u32::try_from(payload.len()).expect("测试载荷长度必须能收窄到 u32");
    let written = fs.write_file(fd, payload, len).expect("写入失败");
    assert_eq!(written as usize, payload.len());
    fs.close_file(fd).expect("关闭失败");
    fs.sync().expect("sync 失败");

    let fd = fs
        .open_file("/docs/hello.txt", 0x0001, 0)
        .expect("打开文件失败");
    let mut buf = [0u8; 64];
    let cap = u32::try_from(buf.len()).expect("测试缓冲长度必须能收窄到 u32");
    let n = fs.read_file(fd, &mut buf, cap).expect("读取失败");
    assert_eq!(&buf[..n as usize], payload);
    fs.close_file(fd).expect("关闭失败");
}

#[test]
fn egfs_core_mem_device_format_mount_read_write() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(SECTORS));
    let fs = Egfs::format(dev.clone()).expect("内存盘格式化失败");
    write_read_roundtrip(&fs);
    drop(fs);

    let reopened = Egfs::open(dev).expect("内存盘重新挂载失败");
    let fd = reopened
        .open_file("/docs/hello.txt", 0x0001, 0)
        .expect("重挂后打开失败");
    let mut buf = [0u8; 64];
    let cap = u32::try_from(buf.len()).expect("测试缓冲长度必须能收窄到 u32");
    let n = reopened
        .read_file(fd, &mut buf, cap)
        .expect("重挂后读取失败");
    assert_eq!(&buf[..n as usize], b"hello portable egfs");
    assert_eq!(reopened.close_file(fd), Ok(()));
}

#[test]
fn egfs_core_file_device_image_roundtrip() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let path = PathBuf::from(format!(
        "/tmp/egfs_core_mount_{}_{nanos}.img",
        std::process::id()
    ));
    {
        let dev: Arc<dyn EgfsBlockDevice> =
            Arc::new(FileBlockDevice::create(&path, SECTORS).expect("创建镜像失败"));
        let fs = Egfs::format(dev).expect("镜像格式化失败");
        write_read_roundtrip(&fs);
    }
    {
        let dev: Arc<dyn EgfsBlockDevice> =
            Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
        let fs = Egfs::open(dev).expect("镜像重新挂载失败");
        let fd = fs
            .open_file("/docs/hello.txt", 0x0001, 0)
            .expect("打开失败");
        let mut buf = [0u8; 64];
        let cap = u32::try_from(buf.len()).expect("测试缓冲长度必须能收窄到 u32");
        let n = fs.read_file(fd, &mut buf, cap).expect("读取失败");
        assert_eq!(&buf[..n as usize], b"hello portable egfs");
        let _ = fs.close_file(fd);
    }
    let _ = std::fs::remove_file(path);
}

#[test]
fn egfs_core_rejects_zero_sized_device() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(0));
    assert!(Egfs::format(dev).is_err());
}
