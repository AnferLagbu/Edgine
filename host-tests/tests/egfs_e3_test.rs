//! EGFS E3 验收: ZIL 落盘回放、块校验和与 scrub/fsck.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use edgine::kernel::functions::fs::egfs::bp::EgfsBlockPointer;
use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::error::EgfsError;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;
use edgine::kernel::functions::fs::egfs::spa::EgfsUberblock;
use edgine::kernel::functions::fs::egfs::zil::EgfsZilRecord;
use edgine::kernel::functions::fs::egfs::zil_persist::EgfsZilPersist;

const SECTORS: u64 = 32_768;
const UBERBLOCK_SECTORS: u64 = 128;
const SECTOR_BYTES: u64 = 512;

fn temp_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("egfs_e3_{name}_{}_{nanos}.img", std::process::id()))
}

fn create_file_with(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs.open_file(path, 0x0102, 0).expect("创建文件失败");
    let count = u32::try_from(data.len()).expect("测试长度可收窄");
    assert_eq!(fs.write_file(fd, data, count), Ok(count));
    fs.close_file(fd).expect("关闭失败");
}

fn read_all(fs: &Egfs, path: &str) -> Result<Vec<u8>, EgfsError> {
    let fd = fs.open_file(path, 0, 0)?;
    let mut buf = vec![0u8; 8192];
    let n = fs.read_file(fd, &mut buf, 8192)?;
    fs.close_file(fd)?;
    buf.truncate(usize::try_from(n).expect("读取长度可收窄"));
    Ok(buf)
}

fn write_uberblock_slot(path: &Path, slot: u64, ub: &EgfsUberblock) {
    let mut sector = [0u8; 512];
    let bytes = ub.as_bytes();
    sector[..bytes.len()].copy_from_slice(bytes);
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("打开镜像失败");
    file.seek(SeekFrom::Start(slot * SECTOR_BYTES))
        .expect("定位 uberblock 槽位失败");
    file.write_all(&sector).expect("写 uberblock 槽位失败");
    file.sync_all().expect("刷盘失败");
}

#[test]
fn zil_commit_replays_when_final_uberblock_is_lost() {
    let path = temp_path("zil_replay");
    let dev = Arc::new(FileBlockDevice::create(&path, SECTORS).expect("创建镜像失败"));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    create_file_with(&fs, "/stable", b"stable-data");
    fs.sync().expect("初次同步失败");
    let old_ub = { *fs.data().spa.uberblock.lock() };
    let old_txg = old_ub.txg;
    drop(fs);
    drop(dev);

    let dev = Arc::new(FileBlockDevice::open(&path).expect("重新打开失败"));
    let fs = Egfs::open(dev).expect("重启挂载失败");
    create_file_with(&fs, "/recovered", b"committed-only-in-zil");
    fs.sync().expect("第二次同步失败");
    let new_ub = { *fs.data().spa.uberblock.lock() };
    assert_eq!(new_ub.txg, old_txg + 1);
    assert!(!new_ub.zil_head_bp.is_null(), "同步必须写入 ZIL head 指针");
    assert!(!new_ub.zil_head_bp.is_null() && !new_ub.root_bp.is_null());
    drop(fs);

    // 模拟最终 uberblock 未落盘: 保留旧 txg/旧 root, 只推进 zil_head.
    let mut crash_ub = old_ub;
    crash_ub.zil_head_bp = new_ub.zil_head_bp;
    crash_ub.compute_checksum();
    write_uberblock_slot(&path, new_ub.txg % UBERBLOCK_SECTORS, &crash_ub);

    let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
    let fs = Egfs::open(dev).expect("ZIL 重放挂载失败");
    assert_eq!(
        read_all(&fs, "/recovered").expect("读取 ZIL 恢复文件失败"),
        b"committed-only-in-zil"
    );
    assert_eq!(
        read_all(&fs, "/stable").expect("读取旧文件失败"),
        b"stable-data"
    );
    assert_eq!(fs.data().spa.current_txg(), new_ub.txg);
    drop(fs);

    // 再次挂载必须幂等, 不重复产生副作用.
    let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
    let fs = Egfs::open(dev).expect("二次挂载失败");
    assert_eq!(
        read_all(&fs, "/recovered").expect("幂等重挂读取失败"),
        b"committed-only-in-zil"
    );
    assert_eq!(fs.data().spa.current_txg(), new_ub.txg);
    drop(fs);

    // 坏 ZIL block 必须被拒绝而不是 panic: 回退到旧根, 未提交事务不生效.
    write_uberblock_slot(&path, new_ub.txg % UBERBLOCK_SECTORS, &crash_ub);
    let zil_off = new_ub
        .zil_head_bp
        .get_dva(0)
        .expect("ZIL head 必须有 DVA")
        .offset;
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("打开镜像失败");
    file.seek(SeekFrom::Start(zil_off + 100))
        .expect("定位 ZIL block 失败");
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).expect("读取 ZIL block 失败");
    byte[0] ^= 0x5A;
    file.seek(SeekFrom::Start(zil_off + 100))
        .expect("定位 ZIL block 失败");
    file.write_all(&byte).expect("破坏 ZIL block 失败");
    file.sync_all().expect("刷盘失败");
    drop(file);

    let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
    let fs = Egfs::open(dev).expect("坏 ZIL 块应回退旧根挂载");
    assert_eq!(
        read_all(&fs, "/stable").expect("旧根仍可读"),
        b"stable-data"
    );
    assert!(
        read_all(&fs, "/recovered").is_err(),
        "ZIL 损坏时未提交文件不应出现"
    );
    let _ = std::fs::remove_file(path);
}

#[test]
fn zil_commit_record_roundtrips_through_block() {
    let mut meta_bp = EgfsBlockPointer::null();
    let mut bytes = [0u8; 4096];
    bytes[0..4].copy_from_slice(b"TEST");
    meta_bp.compute_checksum(&bytes);
    let rec = EgfsZilRecord::new_commit(7, &meta_bp, 123_456);
    let block = EgfsZilPersist::serialize_records_to_block(&[rec], 7, 99).expect("序列化失败");
    let (header, records) = EgfsZilPersist::read_zil_block(&block).expect("解析失败");
    assert_eq!(header.txg, 7);
    assert_eq!(header.next_block, 99);
    let (decoded_bp, wm) = records[0].decode_commit().expect("提交记录解码失败");
    assert_eq!(decoded_bp.as_bytes(), meta_bp.as_bytes());
    assert_eq!(wm, 123_456);

    let mut corrupt = block;
    corrupt[100] ^= 0x55;
    assert!(EgfsZilPersist::read_zil_block(&corrupt).is_none());
}

#[test]
fn scrub_and_fsck_clean_then_detect_corrupted_data_block() {
    let path = temp_path("scrub");
    let dev = Arc::new(FileBlockDevice::create(&path, SECTORS).expect("创建镜像失败"));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let payload = vec![0xA5u8; 4096];
    create_file_with(&fs, "/data", &payload);
    fs.sync().expect("同步失败");

    let clean = fs.scrub();
    assert!(clean.is_clean(), "新写入池 scrub 应干净: {clean:?}");
    assert!(clean.blocks_verified > 0);
    let fsck = fs.fsck();
    assert!(fsck.is_clean(), "新写入池 fsck 应干净: {fsck:?}");

    let data_off = {
        let datasets = fs.data().datasets.lock();
        let obj_id = datasets[0].lookup("data").expect("目录项应存在");
        let obj = datasets[0].objset.get_obj(obj_id).expect("对象应存在");
        obj.bp.get_dva(0).expect("数据块必须有 DVA").offset
    };
    drop(fs);
    drop(dev);

    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("打开镜像失败");
    file.seek(SeekFrom::Start(data_off + 128))
        .expect("定位数据块失败");
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).expect("读取数据块字节失败");
    byte[0] ^= 0xFF;
    file.seek(SeekFrom::Start(data_off + 128))
        .expect("定位数据块失败");
    file.write_all(&byte).expect("篡改数据块失败");
    file.sync_all().expect("刷盘失败");
    drop(file);

    let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
    let fs = Egfs::open(dev).expect("数据损坏不应阻止挂载");
    let report = fs.scrub();
    assert!(!report.is_clean(), "篡改数据块后 scrub 必须报告损坏");
    assert!(report.blocks_corrupt >= 1);
    assert!(report.corrupt_offsets.contains(&data_off));
    let fsck = fs.fsck();
    assert!(!fsck.is_clean(), "篡改数据块后 fsck 必须失败");
    assert_ne!(fsck.errors.len(), 0, "fsck 应报告坏块错误");
    let _ = std::fs::remove_file(path);
}
