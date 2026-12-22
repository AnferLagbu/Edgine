//! EGFS E3 验收: ZIL 落盘回放、块校验和与 scrub/fsck.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use edgine::kernel::functions::fs::egfs::bp::EgfsBlockPointer;
use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::{
    EGFS_ERR_INVAL, EGFS_ERR_IO, EgfsBlockDevice,
};
use edgine::kernel::functions::fs::egfs::portable::error::EgfsError;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;
use edgine::kernel::functions::fs::egfs::spa::{
    EgfsUberblock, HV_UBERBLOCK_COUNT, HV_UBERBLOCK_SECTOR,
};
use edgine::kernel::functions::fs::egfs::zil::EgfsZilRecord;
use edgine::kernel::functions::fs::egfs::zil_persist::EgfsZilPersist;

/// 用于回归“缺少提交前持久化屏障”的块设备: 非 uberblock 写入先停在可见缓存,
/// 只有 flush 才落到 durable; 若 uberblock 在未 flush 时先到达, 模拟掉电只保留
/// 该 uberblock 扇区并返回 I/O 错误.
struct ReorderCrashDevice {
    state: Mutex<ReorderCrashState>,
}

struct ReorderCrashState {
    visible: Vec<u8>,
    durable: Vec<u8>,
    pending_non_ub: bool,
    armed: bool,
    hazard: bool,
}

impl ReorderCrashDevice {
    fn new(sector_count: u64) -> Self {
        let bytes = usize::try_from(sector_count.saturating_mul(512)).expect("测试镜像大小可收窄");
        Self {
            state: Mutex::new(ReorderCrashState {
                visible: vec![0u8; bytes],
                durable: vec![0u8; bytes],
                pending_non_ub: false,
                armed: false,
                hazard: false,
            }),
        }
    }

    fn arm(&self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .armed = true;
    }

    fn hazard_triggered(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .hazard
    }
}

impl EgfsBlockDevice for ReorderCrashDevice {
    fn sector_count(&self) -> u64 {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        u64::try_from(state.visible.len() / 512).unwrap_or(0)
    }

    fn read_sectors(&self, lba: u64, count: u32, buf: &mut [u8]) -> i32 {
        let need = count as usize * 512;
        let Ok(start) = usize::try_from(lba.saturating_mul(512)) else {
            return EGFS_ERR_IO;
        };
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(end) = start.checked_add(need) else {
            return EGFS_ERR_IO;
        };
        if count == 0 || buf.len() < need || end > state.visible.len() {
            return EGFS_ERR_INVAL;
        }
        buf[..need].copy_from_slice(&state.visible[start..end]);
        0
    }

    fn write_sectors(&self, lba: u64, count: u32, buf: &[u8]) -> i32 {
        let need = count as usize * 512;
        let Ok(start) = usize::try_from(lba.saturating_mul(512)) else {
            return EGFS_ERR_IO;
        };
        let ub_start = u64::from(HV_UBERBLOCK_SECTOR);
        let ub_end = ub_start.saturating_add(u64::try_from(HV_UBERBLOCK_COUNT).unwrap_or(0));
        let is_uberblock = lba >= ub_start && lba.saturating_add(u64::from(count)) <= ub_end;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(end) = start.checked_add(need) else {
            return EGFS_ERR_IO;
        };
        if count == 0 || buf.len() < need || end > state.visible.len() {
            return EGFS_ERR_INVAL;
        }
        if state.armed && is_uberblock && state.pending_non_ub {
            state.durable[start..end].copy_from_slice(&buf[..need]);
            state.hazard = true;
            state.armed = false;
            return EGFS_ERR_IO;
        }
        state.visible[start..end].copy_from_slice(&buf[..need]);
        if !is_uberblock {
            state.pending_non_ub = true;
        }
        0
    }

    fn flush(&self) -> i32 {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ReorderCrashState {
            visible,
            durable,
            pending_non_ub,
            ..
        } = &mut *state;
        durable.copy_from_slice(visible);
        *pending_non_ub = false;
        0
    }
}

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
    let n = usize::try_from(n).map_err(|_| EgfsError::Io)?;
    buf.truncate(n);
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
    let report = fs.fsck();
    assert!(
        !report.checks.zil_ok,
        "坏 ZIL 尾部必须被 fsck 报告: {report:?}"
    );
    assert!(!report.is_clean(), "坏 ZIL 尾部时 fsck 不得判干净");
    drop(fs);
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
    drop(fs);
    let scrub_bin = env!("CARGO_BIN_EXE_egfs-scrub");
    let out = Command::new(scrub_bin)
        .arg(&path)
        .output()
        .expect("运行 egfs-scrub 失败");
    assert!(!out.status.success(), "坏块镜像 scrub CLI 应返回非零");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("blocks_corrupt"),
        "scrub CLI 应输出坏块计数"
    );
    let _ = std::fs::remove_file(path);
}

// ==== E3 剩余验收: failpoint、随机掉电、引用修复与离线 CLI ====

use edgine::kernel::functions::fs::egfs::dmu::EgfsObjType;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsFailPoint;
use edgine::kernel::functions::fs::egfs::portable::file::FailPointFileDevice;
use std::process::Command;

const SMALL_SECTORS: u64 = 2048;

fn make_base_image(path: &Path) -> (u64, u64) {
    let dev = Arc::new(FileBlockDevice::create(path, SMALL_SECTORS).expect("创建镜像失败"));
    let fs = Egfs::format(dev).expect("格式化失败");
    create_file_with(&fs, "/stable", b"stable-data");
    fs.sync().expect("基础同步失败");
    let ub = { *fs.data().spa.uberblock.lock() };
    drop(fs);
    (ub.txg, ub.alloc_watermark)
}

fn reopen(path: &Path) -> Egfs {
    let dev = Arc::new(FileBlockDevice::open(path).expect("重开镜像失败"));
    Egfs::open(dev).expect("重开后挂载失败")
}

#[test]
fn each_failpoint_preserves_committed_state_and_recovers() {
    let cases = [
        (EgfsFailPoint::DataWriteAfter, "data_write_after"),
        (EgfsFailPoint::MetadataWriteAfter, "metadata_write_after"),
        (EgfsFailPoint::ZilWriteAfter, "zil_write_after"),
        (EgfsFailPoint::UberblockBefore, "uberblock_before"),
        (EgfsFailPoint::UberblockAfter, "uberblock_after"),
        (EgfsFailPoint::FlushBefore, "flush_before"),
        (EgfsFailPoint::FlushAfter, "flush_after"),
    ];
    for (point, name) in cases {
        let path = temp_path(name);
        let (base_txg, base_watermark) = make_base_image(&path);
        let dev = Arc::new(FailPointFileDevice::new(
            FileBlockDevice::open(&path).expect("打开镜像失败"),
        ));
        let fs = Egfs::open(dev.clone()).expect("挂载镜像失败");
        if point == EgfsFailPoint::DataWriteAfter {
            dev.arm_failpoint(point);
            let fd = fs.open_file("/unstable", 0x0102, 0).expect("创建文件失败");
            let payload = b"unstable-data";
            let count = u32::try_from(payload.len()).expect("payload 长度可收窄");
            let rc = fs.write_file(fd, payload, count);
            assert!(
                rc.is_err(),
                "{name}: 数据写后 failpoint 应导致写失败: {rc:?}"
            );
            let _ = fs.close_file(fd);
            assert!(fs.sync().is_err(), "{name}: 掉电后同步应失败");
        } else {
            create_file_with(&fs, "/unstable", b"unstable-data");
            dev.arm_failpoint(point);
            let rc = fs.sync();
            assert!(
                rc.is_err(),
                "{name}: failpoint {point:?} 应导致 sync 失败: {rc:?}"
            );
            assert!(dev.crashed(), "{name}: failpoint 应触发设备掉电状态");
        }
        drop(fs);
        drop(dev);

        let fs = reopen(&path);
        assert_eq!(
            read_all(&fs, "/stable").expect("旧提交文件必须可读"),
            b"stable-data",
            "{name}: 旧提交数据丢失"
        );
        let ub = { *fs.data().spa.uberblock.lock() };
        assert!(ub.txg >= base_txg, "{name}: txg 回退");
        let unstable = read_all(&fs, "/unstable");
        if let Ok(data) = unstable {
            assert_eq!(data, b"unstable-data", "{name}: ZIL 恢复内容错误");
            assert!(ub.txg > base_txg, "{name}: 新根可见时 txg 必须推进");
        } else {
            assert_eq!(ub.txg, base_txg, "{name}: 回退旧根时 txg 必须保持旧值");
            assert_eq!(
                ub.alloc_watermark, base_watermark,
                "{name}: 未提交块水位必须回退"
            );
        }
        let report = fs.fsck();
        assert!(
            report.is_clean(),
            "{name}: 恢复后 fsck 必须干净: {report:?}"
        );
        // 恢复后继续写入必须能用未提交块所在空间并保持校验和干净.
        create_file_with(&fs, "/after", b"after-recovery");
        fs.sync().expect("恢复后同步失败");
        assert_eq!(
            read_all(&fs, "/after").expect("恢复后新文件读取失败"),
            b"after-recovery"
        );
        let report = fs.fsck();
        assert!(
            report.is_clean(),
            "{name}: 二次同步后 fsck 必须干净: {report:?}"
        );
        drop(fs);
        let _ = std::fs::remove_file(path);
    }
}

#[test]
fn random_power_loss_1000_points_keep_filesystem_consistent() {
    let base_path = temp_path("power_base");
    let work_path = temp_path("power_work");
    let (base_txg, _) = make_base_image(&base_path);
    let base_bytes = std::fs::read(&base_path).expect("读取基础镜像失败");

    // 先测一次无掉电写入+sync 的设备操作总数, 随机点覆盖 [1, total_ops].
    std::fs::write(&work_path, &base_bytes).expect("写入工作镜像失败");
    let dev = Arc::new(FailPointFileDevice::new(
        FileBlockDevice::open(&work_path).expect("打开工作镜像失败"),
    ));
    let fs = Egfs::open(dev.clone()).expect("挂载工作镜像失败");
    dev.arm_crash_after_ops(u64::MAX);
    create_file_with(&fs, "/unstable", b"unstable-data");
    fs.sync().expect("无掉电同步失败");
    let total_ops = dev.op_count();
    assert!(total_ops > 0, "写入事务至少应产生一个设备操作");
    drop(fs);
    drop(dev);

    let mut seed: u64 = 0x1234_5678_9ABC_DEF0;
    let mut saw_old_root = false;
    let mut saw_recovered = false;
    for iteration in 0..1000usize {
        seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let crash_after = ((seed >> 17) % total_ops) + 1;
        std::fs::write(&work_path, &base_bytes).expect("重置工作镜像失败");
        let dev = Arc::new(FailPointFileDevice::new(
            FileBlockDevice::open(&work_path).expect("打开工作镜像失败"),
        ));
        let fs = Egfs::open(dev.clone()).expect("挂载工作镜像失败");
        dev.arm_crash_after_ops(crash_after);
        let fd = match fs.open_file("/unstable", 0x0102, 0) {
            Ok(fd) => fd,
            Err(err) => panic!("iter={iteration} 创建文件失败: {err:?}"),
        };
        let payload = b"unstable-data";
        let count = u32::try_from(payload.len()).expect("payload 长度可收窄");
        let _ = fs.write_file(fd, payload, count);
        let _ = fs.close_file(fd);
        let _ = fs.sync();
        drop(fs);
        drop(dev);

        let fs = reopen(&work_path);
        assert_eq!(
            read_all(&fs, "/stable").expect("基础文件必须可读"),
            b"stable-data",
            "iter={iteration} crash_after={crash_after}/{total_ops}: 旧提交丢失"
        );
        let ub = { *fs.data().spa.uberblock.lock() };
        assert!(
            ub.txg >= base_txg,
            "iter={iteration} crash_after={crash_after}/{total_ops}: txg 低于基础值"
        );
        if let Ok(data) = read_all(&fs, "/unstable") {
            saw_recovered = true;
            assert_eq!(
                data, b"unstable-data",
                "iter={iteration} crash_after={crash_after}/{total_ops}: 恢复内容错误"
            );
            assert!(
                ub.txg > base_txg,
                "iter={iteration} crash_after={crash_after}/{total_ops}: 新根可见但 txg 未推进"
            );
        } else {
            saw_old_root = true;
            assert_eq!(
                ub.txg, base_txg,
                "iter={iteration} crash_after={crash_after}/{total_ops}: 旧根 txg 不一致"
            );
        }
        let report = fs.fsck();
        assert!(
            report.is_clean(),
            "iter={iteration} crash_after={crash_after}/{total_ops}: 恢复后 fsck 不干净: {report:?}"
        );
        // 恢复后再次提交: 未提交块必须被新分配复用, 且旧/新文件都完整.
        create_file_with(&fs, "/after", b"after-recovery");
        fs.sync().expect("恢复后同步失败");
        assert_eq!(
            read_all(&fs, "/after").expect("恢复后新文件读取失败"),
            b"after-recovery",
            "iter={iteration} crash_after={crash_after}/{total_ops}: 新写入内容错误"
        );
        let report = fs.fsck();
        assert!(
            report.is_clean(),
            "iter={iteration} crash_after={crash_after}/{total_ops}: 二次提交后 fsck 不干净: {report:?}"
        );
        drop(fs);
    }
    assert!(saw_old_root, "随机点必须覆盖未提交/旧根路径");
    assert!(saw_recovered, "随机点必须覆盖 ZIL 恢复/新根路径");
    let _ = std::fs::remove_file(base_path);
    let _ = std::fs::remove_file(work_path);
}

#[test]
fn bad_uberblock_checksum_falls_back_or_rejects_mount() {
    let path = temp_path("bad_ub");
    let dev = Arc::new(FileBlockDevice::create(&path, SECTORS).expect("创建镜像失败"));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    create_file_with(&fs, "/v1", b"v1");
    fs.sync().expect("第一次同步失败");
    let ub1 = { *fs.data().spa.uberblock.lock() };
    create_file_with(&fs, "/v2", b"v2");
    fs.sync().expect("第二次同步失败");
    let ub2 = { *fs.data().spa.uberblock.lock() };
    drop(fs);
    drop(dev);
    assert!(ub2.txg > ub1.txg);

    // 破坏最高 txg 槽位校验和, 挂载必须回退到上一有效槽.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .expect("打开镜像失败");
    let ub2_slot = ub2.txg % UBERBLOCK_SECTORS;
    let checksum_offset = ub2_slot * SECTOR_BYTES + 56;
    file.seek(SeekFrom::Start(checksum_offset))
        .expect("定位 uberblock 校验和失败");
    let mut byte = [0u8; 1];
    file.read_exact(&mut byte).expect("读取校验和字节失败");
    byte[0] ^= 0x5A;
    file.seek(SeekFrom::Start(checksum_offset))
        .expect("定位 uberblock 校验和失败");
    file.write_all(&byte).expect("破坏校验和失败");
    file.sync_all().expect("刷盘失败");

    let fs = reopen(&path);
    let ub = { *fs.data().spa.uberblock.lock() };
    assert_eq!(ub.txg, ub1.txg, "必须回退到上一有效 uberblock");
    assert!(read_all(&fs, "/v1").is_ok(), "上一有效提交的数据必须保留");
    assert!(read_all(&fs, "/v2").is_err(), "最高槽位损坏的提交不应生效");
    drop(fs);

    // 破坏全部槽位: 无有效 uberblock, 挂载必须明确拒绝而不是格式化/挂空盘.
    let len = std::fs::metadata(&path).expect("读取镜像长度失败").len();
    let mut raw = std::fs::read(&path).expect("读取镜像失败");
    let ub_region = usize::try_from(UBERBLOCK_SECTORS * SECTOR_BYTES).expect("区域大小可收窄");
    assert!(raw.len() >= ub_region);
    for off in (0..ub_region).step_by(512) {
        raw[off + 56] ^= 0xFF;
    }
    std::fs::write(&path, &raw).expect("写回损坏镜像失败");
    assert!(len > 0);
    let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
    assert!(Egfs::open(dev).is_err(), "无有效 uberblock 必须拒绝挂载");
    let _ = std::fs::remove_file(path);
}

fn make_reference_corrupted_image(path: &Path) -> u64 {
    let dev = Arc::new(FileBlockDevice::create(path, SECTORS).expect("创建镜像失败"));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    create_file_with(&fs, "/file", b"payload");
    fs.sync().expect("文件同步失败");
    let snap_id = fs.snapshot_create("s1").expect("创建快照失败");
    let clone_id = fs.clone_create(snap_id, "clone1").expect("创建克隆失败");
    assert!(clone_id > 0);

    // 注入多种引用不一致后落盘: 悬挂目录项、孤儿对象、错误链接数、悬挂 xattr、快照计数错误.
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[0];
        assert!(ds.ensure_all_loaded(&fs.data().spa));
        assert!(ds.dir_zap.insert_u64("ghost", 999_999));
        assert!(ds.objset.alloc_obj(EgfsObjType::File, 0).is_some());
        let file_id = ds.lookup("file").expect("file 目录项应存在");
        let mut file_obj = ds.objset.get_obj(file_id).expect("文件对象应存在");
        file_obj.link_count += 5;
        assert!(ds.objset.update_obj(&file_obj));
        assert!(ds.xattr_zap.insert("999_998:bad", b"x"));
    }
    {
        let mut snaps = fs.data().snap_mgr.snapshots.lock();
        let snap = snaps
            .iter_mut()
            .find(|snap| snap.snap_id == snap_id)
            .expect("快照应存在");
        snap.ref_count += 10;
    }
    fs.sync().expect("写入不一致元数据失败");
    snap_id
}

#[test]
fn fsck_detects_reference_inconsistency_and_repair_fixes_it() {
    let path = temp_path("ref_repair");
    let snap_id = make_reference_corrupted_image(&path);

    let fs = reopen(&path);
    let report = fs.fsck();
    assert!(!report.is_clean(), "不一致元数据必须被 fsck 检出");
    assert!(!report.checks.references_ok, "references_ok 必须为 false");
    assert!(
        report.errors.iter().any(|e| e.contains("ghost"))
            && report.errors.iter().any(|e| e.contains("orphaned"))
            && report.errors.iter().any(|e| e.contains("ref_count")),
        "fsck 应报告目录/孤儿/快照引用错误: {:?}",
        report.errors
    );
    drop(fs);

    // 通过离线 CLI 修复前先验证无 --repair 返回非零, --repair 生成备份并复检干净.
    let fsck_bin = env!("CARGO_BIN_EXE_egfs-fsck");
    let dirty = Command::new(fsck_bin)
        .arg(&path)
        .output()
        .expect("运行 egfs-fsck 失败");
    assert!(!dirty.status.success(), "脏镜像普通 fsck 应返回非零");
    let repaired = Command::new(fsck_bin)
        .arg(&path)
        .arg("--repair")
        .output()
        .expect("运行 egfs-fsck --repair 失败");
    assert!(
        repaired.status.success(),
        "修复后复检应成功: stdout={} stderr={}",
        String::from_utf8_lossy(&repaired.stdout),
        String::from_utf8_lossy(&repaired.stderr)
    );
    let backup = PathBuf::from(format!("{}.fsck-backup", path.display()));
    assert!(backup.exists(), "--repair 必须生成修复前镜像备份");
    assert!(
        String::from_utf8_lossy(&repaired.stdout).contains("result: clean"),
        "修复后输出应包含复检干净标记"
    );

    let fs = reopen(&path);
    let report = fs.fsck();
    assert!(
        report.is_clean(),
        "离线修复并重挂后 fsck 必须干净: {report:?}"
    );
    assert_eq!(
        read_all(&fs, "/file").expect("修复后文件应可读"),
        b"payload"
    );
    let datasets = fs.data().datasets.lock();
    assert_eq!(datasets.len(), 2, "克隆数据集应保留");
    assert!(datasets[0].lookup("ghost").is_none(), "悬挂目录项应被移除");
    let file_id = datasets[0].lookup("file").expect("file 目录项应保留");
    let file_obj = datasets[0].objset.get_obj(file_id).expect("文件对象应保留");
    assert_eq!(file_obj.link_count, 1, "链接计数应恢复");
    let snaps = fs.data().snap_mgr.snapshots.lock();
    let snap = snaps
        .iter()
        .find(|snap| snap.snap_id == snap_id)
        .expect("快照应保留");
    assert_eq!(snap.ref_count, 2, "快照引用计数应恢复为 1+克隆数");
    drop(snaps);
    drop(datasets);
    drop(fs);
    let scrub_bin = env!("CARGO_BIN_EXE_egfs-scrub");
    let out = Command::new(scrub_bin)
        .arg(&path)
        .output()
        .expect("运行 egfs-scrub 失败");
    assert!(
        out.status.success(),
        "修复后 scrub CLI 应通过: {} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = std::fs::remove_file(backup);
    let _ = std::fs::remove_file(path);
}

#[test]
fn commit_flushes_zil_before_intermediate_uberblock() {
    let device = Arc::new(ReorderCrashDevice::new(SECTORS));
    let fs = Egfs::format(device.clone()).expect("格式化失败");
    create_file_with(&fs, "/stable", b"stable-data");
    fs.sync().expect("基础同步失败");
    device.arm();
    create_file_with(&fs, "/next", b"next-data");
    fs.sync()
        .expect("提交必须在写中间 uberblock 前先刷新 ZIL/元数据");
    assert!(
        !device.hazard_triggered(),
        "缺少提交前持久化屏障: uberblock 先于 ZIL 落盘"
    );
    let report = fs.fsck();
    assert!(report.is_clean(), "提交后 fsck 必须干净: {report:?}");
    assert_eq!(
        read_all(&fs, "/next").expect("读取新文件失败"),
        b"next-data"
    );
    drop(fs);
}

#[test]
fn reformat_invalidates_previous_uberblock_slots() {
    let path = temp_path("reformat");
    {
        let dev = Arc::new(FileBlockDevice::create(&path, SECTORS).expect("创建镜像失败"));
        let fs = Egfs::format(dev).expect("首次格式化失败");
        create_file_with(&fs, "/old", b"old-data");
        fs.sync().expect("写入旧文件失败");
        fs.snapshot_create("old-snap").expect("创建旧快照失败");
        fs.sync().expect("提交旧快照失败");
    }
    // 复用同一镜像再次格式化: 不能沿用旧高 txg uberblock 槽.
    let dev = Arc::new(FileBlockDevice::open(&path).expect("重新打开镜像失败"));
    let fs = Egfs::format(dev).expect("二次格式化失败");
    fs.sync().expect("二次格式化同步失败");
    drop(fs);

    let fs = reopen(&path);
    assert!(read_all(&fs, "/old").is_err(), "重新格式化后旧文件不应复活");
    fs.snapshot_create("usb-snap1")
        .expect("重新格式化后旧快照名不应冲突");
    fs.sync().expect("新快照同步失败");
    let report = fs.fsck();
    assert!(report.is_clean(), "重新格式化后 fsck 必须干净: {report:?}");
    drop(fs);
    let _ = std::fs::remove_file(path);
}
