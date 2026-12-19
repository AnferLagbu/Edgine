//! EGFS 核心 `truncate` 验收: 缩短/清空/稀疏扩展、持久化与快照回滚.

use std::sync::Arc;

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::error::EgfsError;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;

fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| u8::try_from((i * 31) % 251).unwrap_or(0))
        .collect()
}

fn write_all(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs.open_file(path, 0x0102, 0).expect("创建文件失败");
    let cap = u32::try_from(data.len()).expect("测试载荷应能收窄到 u32");
    let written = fs.write_file(fd, data, cap).expect("写入失败");
    assert_eq!(written as usize, data.len());
    fs.close_file(fd).expect("关闭失败");
}

fn read_all(fs: &Egfs, path: &str) -> Vec<u8> {
    let fd = fs.open_file(path, 0x0001, 0).expect("打开文件失败");
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let cap = u32::try_from(buf.len()).expect("缓冲长度应能收窄到 u32");
        let n = fs.read_file(fd, &mut buf, cap).expect("读取失败");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    fs.close_file(fd).expect("关闭失败");
    out
}

#[test]
fn truncate_shrink_grow_zero_and_persist() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(32_768));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let data = pattern(20_000);
    write_all(&fs, "/big.bin", &data);
    fs.sync().expect("初始同步失败");

    fs.truncate_file("/big.bin", 5_000).expect("缩短失败");
    assert_eq!(
        fs.data().stat("/big.bin", 0).expect("stat 失败").size,
        5_000
    );
    assert_eq!(read_all(&fs, "/big.bin"), data[..5_000]);

    fs.truncate_file("/big.bin", 9_000).expect("稀疏扩展失败");
    assert_eq!(
        fs.data().stat("/big.bin", 0).expect("stat 失败").size,
        9_000
    );
    let extended = read_all(&fs, "/big.bin");
    assert_eq!(&extended[..5_000], &data[..5_000], "扩展不得破坏已有前缀");
    assert!(
        extended[5_000..].iter().all(|byte| *byte == 0),
        "扩展区必须读为零"
    );

    fs.truncate_file("/big.bin", 0).expect("清空失败");
    assert!(read_all(&fs, "/big.bin").is_empty(), "清空后必须为空文件");
    write_all(&fs, "/big.bin", b"after-zero");
    fs.sync().expect("同步失败");
    drop(fs);

    let reopened = Egfs::open(dev).expect("重新挂载失败");
    assert_eq!(read_all(&reopened, "/big.bin"), b"after-zero");
    assert!(reopened.fsck().is_clean(), "truncate 后挂载应通过 fsck");
}

#[test]
fn truncate_snapshot_rollback_and_errors() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(32_768));
    let fs = Egfs::format(dev).expect("格式化失败");
    let data = pattern(12_345);
    write_all(&fs, "/snap.bin", &data);
    fs.sync().expect("同步失败");
    let snap_id = fs.snapshot_create("before-truncate").expect("创建快照失败");

    fs.truncate_file("/snap.bin", 128).expect("缩短失败");
    fs.sync().expect("同步失败");
    assert_eq!(read_all(&fs, "/snap.bin"), data[..128]);
    fs.snapshot_rollback(snap_id).expect("回滚失败");
    fs.sync().expect("回滚后同步失败");
    assert_eq!(read_all(&fs, "/snap.bin"), data, "回滚必须恢复截断前内容");

    assert_eq!(
        fs.truncate_file("/missing.bin", 1),
        Err(EgfsError::NotFound),
        "不存在的对象应返回 NotFound"
    );
    fs.mkdir("/dir", 0).expect("创建目录失败");
    assert_eq!(
        fs.truncate_file("/dir", 0),
        Err(EgfsError::IsDirectory),
        "目录不能被 truncate"
    );
}
