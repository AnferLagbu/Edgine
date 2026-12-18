//! EGFS E2 验收: v2 元数据、快照持久化、真实 xattr 与 v1 只读/离线升级.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::metadata::EgfsMetadataHeaderV2;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::error::EgfsError;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;

const SECTORS: u64 = 32_768;

fn memory_device() -> Arc<dyn EgfsBlockDevice> {
    Arc::new(MemBlockDevice::new(SECTORS))
}

fn temp_path(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    std::env::temp_dir().join(format!("egfs_v2_{name}_{}_{nanos}.img", std::process::id()))
}

fn create_file_with(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs.open_file(path, 0x0102, 0).expect("创建文件失败");
    let count = u32::try_from(data.len()).expect("测试长度可收窄");
    assert_eq!(fs.write_file(fd, data, count), Ok(count));
    fs.close_file(fd).expect("关闭失败");
}

fn read_all(fs: &Egfs, path: &str) -> Result<Vec<u8>, EgfsError> {
    let fd = fs.open_file(path, 0, 0)?;
    let mut buf = vec![0u8; 4096];
    let n = fs.read_file(fd, &mut buf, 4096)?;
    fs.close_file(fd)?;
    buf.truncate(usize::try_from(n).expect("读取长度可收窄"));
    Ok(buf)
}

fn metadata_offset(fs: &Egfs) -> u64 {
    let ub = *fs.data().spa.uberblock.lock();
    assert!(!ub.root_bp.is_null(), "同步后 root_bp 必须非空");
    ub.root_bp.get_dva(0).expect("root_bp 必须带 DVA").offset
}

fn patch_metadata(path: &Path, offset: u64, mutate: impl FnOnce(&mut EgfsMetadataHeaderV2)) {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("打开镜像失败");
    let mut block = vec![0u8; 4096];
    file.seek(SeekFrom::Start(offset)).expect("定位元数据失败");
    file.read_exact(&mut block).expect("读取元数据失败");
    let mut header = EgfsMetadataHeaderV2::decode(&block).expect("v2 头部解码失败");
    mutate(&mut header);
    assert!(header.encode_into(&mut block), "重新编码 v2 头部失败");
    file.seek(SeekFrom::Start(offset)).expect("定位元数据失败");
    file.write_all(&block).expect("写回元数据失败");
    file.sync_all().expect("刷盘失败");
}

#[test]
fn snapshot_persists_rollback_busy_and_clone_refcount() {
    let dev = memory_device();
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    assert_eq!(fs.format_version(), 2);
    assert!(!fs.is_read_only());
    create_file_with(&fs, "/base", b"version-1");
    fs.sync().expect("初次同步失败");
    let snap_id = fs.snapshot_create("s1").expect("创建快照失败");
    assert_eq!(
        fs.snapshot_create("s1"),
        Err(EgfsError::AlreadyExists),
        "同名快照必须拒绝"
    );
    create_file_with(&fs, "/base", b"version-2");
    create_file_with(&fs, "/post", b"after-snapshot");
    fs.sync().expect("更新同步失败");

    drop(fs);
    let fs = Egfs::open(dev.clone()).expect("重启挂载失败");
    assert_eq!(fs.format_version(), 2);
    let snaps = fs.data().snap_mgr.list_snapshots(0);
    assert_eq!(snaps.len(), 1, "重启后快照应仍在");
    assert_eq!(snaps[0].snap_id, snap_id);
    assert!(!snaps[0].root_bp.is_null(), "持久快照必须带根指针");
    assert_eq!(
        read_all(&fs, "/base").expect("读取 base 失败"),
        b"version-2"
    );
    assert_eq!(
        read_all(&fs, "/post").expect("读取 post 失败"),
        b"after-snapshot"
    );

    // 可写句柄需阻止回滚.
    let writable = fs.open_file("/base", 0x0102, 0).expect("打开可写句柄失败");
    assert_eq!(fs.snapshot_rollback(snap_id), Err(EgfsError::Busy));
    fs.close_file(writable).expect("关闭失败");

    fs.snapshot_rollback(snap_id).expect("回滚失败");
    assert_eq!(
        read_all(&fs, "/base").expect("回滚后读取失败"),
        b"version-1"
    );
    assert!(
        read_all(&fs, "/post").is_err(),
        "快照后创建的目录项应在回滚后消失"
    );

    assert_eq!(fs.clone_create(snap_id, "clone1"), Ok(1));
    let snap = fs
        .data()
        .snap_mgr
        .get_snapshot(snap_id)
        .expect("快照应存在");
    assert_eq!(snap.ref_count, 2, "克隆必须增加源快照引用计数");
    assert_eq!(
        fs.snapshot_destroy(snap_id),
        Err(EgfsError::Busy),
        "有克隆引用时必须拒绝销毁"
    );
    {
        let datasets = fs.data().datasets.lock();
        assert_eq!(datasets.len(), 2, "应保留克隆数据集");
        assert!(
            datasets[1].lookup("base").is_some(),
            "克隆应恢复快照时刻的目录索引"
        );
    }
    drop(fs);

    let fs = Egfs::open(dev).expect("克隆后重启挂载失败");
    let snap = fs
        .data()
        .snap_mgr
        .get_snapshot(snap_id)
        .expect("重启后快照应存在");
    assert_eq!(snap.ref_count, 2, "重启后克隆引用计数应保留");
    assert_eq!(
        fs.snapshot_destroy(snap_id),
        Err(EgfsError::Busy),
        "重启后仍须因克隆引用拒绝销毁"
    );
    {
        let datasets = fs.data().datasets.lock();
        assert_eq!(datasets.len(), 2, "重启后克隆数据集应恢复");
        assert_eq!(datasets[1].ds_id, 1);
        assert_eq!(datasets[1].get_name(), "clone1");
        assert_eq!(datasets[1].snapshot_origin, Some(snap_id));
        assert!(
            datasets[1]
                .birth_txg
                .load(std::sync::atomic::Ordering::Acquire)
                > 0
        );
        assert!(datasets[1].lookup("base").is_some(), "克隆目录应可查询");
    }
}

#[test]
fn snapshot_destroy_and_rollback_persist_across_reboot() {
    let dev = memory_device();
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    create_file_with(&fs, "/f", b"first");
    fs.sync().expect("同步失败");
    let s1 = fs.snapshot_create("s1").expect("创建 s1 失败");
    create_file_with(&fs, "/f", b"second");
    fs.sync().expect("同步失败");
    let s2 = fs.snapshot_create("s2").expect("创建 s2 失败");
    assert_eq!(fs.snapshot_destroy(s2), Ok(()));
    drop(fs);

    let fs = Egfs::open(dev.clone()).expect("销毁后重启失败");
    let listed = fs.data().snap_mgr.list_snapshots(0);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].snap_id, s1);
    fs.snapshot_rollback(s1).expect("回滚失败");
    assert_eq!(read_all(&fs, "/f").expect("读取失败"), b"first");
    drop(fs);

    let fs = Egfs::open(dev).expect("回滚后重启失败");
    assert_eq!(read_all(&fs, "/f").expect("读取失败"), b"first");
    let listed = fs.data().snap_mgr.list_snapshots(0);
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].snap_id, s1);
}

#[test]
fn xattr_persists_real_values_and_enforces_limits() {
    let dev = memory_device();
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    create_file_with(&fs, "/x", b"x");
    let max_name = format!("user.{}", "n".repeat(250));
    assert_eq!(max_name.len(), 255);
    let value: Vec<u8> = (0..65_536)
        .map(|i| u8::try_from((i * 13 + 7) % 251).unwrap_or(0))
        .collect();
    fs.set_xattr("/x", &max_name, &value)
        .expect("设置最大 xattr 失败");
    assert!(fs.set_xattr("/x", "user.small", b"v").is_ok());
    assert!(
        fs.set_xattr("/x", &format!("user.{}", "z".repeat(251)), b"v")
            .is_err()
    );
    assert!(
        fs.set_xattr("/x", "user.too_big", &vec![0u8; 65_537])
            .is_err()
    );
    fs.sync().expect("同步失败");
    drop(fs);

    let fs = Egfs::open(dev.clone()).expect("重启挂载失败");
    let mut buf = vec![0u8; 65_536];
    let n = fs
        .get_xattr("/x", &max_name, &mut buf)
        .expect("读取 xattr 失败");
    assert_eq!(n, value.len());
    assert_eq!(&buf[..n], value.as_slice(), "xattr 值必须逐字节可逆");
    let mut tiny = [0u8; 8];
    assert_eq!(
        fs.get_xattr("/x", &max_name, &mut tiny),
        Err(EgfsError::Other(-34)),
        "小缓冲必须返回 ERANGE"
    );
    let mut names = vec![0u8; 512];
    let n = fs.list_xattr("/x", &mut names).expect("listxattr 失败");
    let listed: Vec<&[u8]> = names[..n]
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .collect();
    assert_eq!(listed.len(), 2);
    assert!(listed.contains(&b"user.small".as_slice()));
    assert!(listed.contains(&max_name.as_bytes()));
    let mut one = [0u8; 1];
    assert_eq!(fs.list_xattr("/x", &mut one), Err(EgfsError::Other(-34)));

    fs.remove_xattr("/x", &max_name).expect("删除 xattr 失败");
    fs.sync().expect("同步删除失败");
    drop(fs);
    let fs = Egfs::open(dev.clone()).expect("再次挂载失败");
    assert!(fs.get_xattr("/x", &max_name, &mut buf).is_err());
    let mut names = vec![0u8; 512];
    let n = fs.list_xattr("/x", &mut names).expect("listxattr 失败");
    assert_eq!(&names[..n], b"user.small\0");
    let _ = fs.remove_xattr("/x", "user.missing");
}

#[test]
fn unknown_incompat_rejects_mount_and_unknown_ro_compat_forces_read_only() {
    let path = temp_path("features");
    let dev = Arc::new(FileBlockDevice::create(&path, SECTORS).expect("创建镜像失败"));
    {
        let fs = Egfs::format(dev.clone()).expect("格式化失败");
        create_file_with(&fs, "/keep", b"feature-data");
        fs.sync().expect("同步失败");
        let off = metadata_offset(&fs);
        drop(fs);
        drop(dev);
        patch_metadata(&path, off, |h| {
            h.feature_ro_compat = 1;
        });
    }
    {
        let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
        let fs = Egfs::open(dev).expect("未知 ro_compat 应允许只读挂载");
        assert!(fs.is_read_only(), "未知 ro_compat 必须强制只读");
        assert_eq!(
            read_all(&fs, "/keep").expect("只读读取失败"),
            b"feature-data"
        );
        assert_eq!(
            fs.open_file("/new", 0x0102, 0),
            Err(EgfsError::ReadOnly),
            "只读挂载不得创建文件"
        );
        let off = metadata_offset(&fs);
        drop(fs);
        patch_metadata(&path, off, |h| {
            h.feature_ro_compat = 0;
            h.feature_incompat = 1;
        });
    }
    let dev = Arc::new(FileBlockDevice::open(&path).expect("打开镜像失败"));
    assert!(Egfs::open(dev).is_err(), "未知 incompat 必须拒绝挂载");
    let _ = std::fs::remove_file(path);
}

fn downgrade_meta_to_hvm1(block: &mut [u8]) {
    let header = EgfsMetadataHeaderV2::decode(block).expect("v2 头部解码失败");
    let mut v1 = vec![0u8; block.len()];
    v1[..4].copy_from_slice(b"HVM1");
    v1[4..8].copy_from_slice(&1u32.to_le_bytes());
    v1[8..12].copy_from_slice(&header.obj_count.to_le_bytes());
    v1[12..16].copy_from_slice(&header.entry_count.to_le_bytes());
    v1[16..24].copy_from_slice(&header.next_obj_id.to_le_bytes());
    v1[24..28].copy_from_slice(&header.obj_len.to_le_bytes());
    v1[28..32].copy_from_slice(&header.dir_len.to_le_bytes());
    let bp_bytes = edgine::kernel::functions::fs::egfs::bp::EgfsBlockPointer::BYTES;
    v1[32..32 + bp_bytes].copy_from_slice(header.obj_bp.as_bytes());
    v1[32 + bp_bytes..32 + 2 * bp_bytes].copy_from_slice(header.dir_bp.as_bytes());
    block.copy_from_slice(&v1);
}

#[test]
fn v1_image_mounts_read_only_and_upgrade_copy_preserves_backup() {
    let src = temp_path("v1_src");
    let dst = temp_path("v1_upgraded");
    let dev = Arc::new(FileBlockDevice::create(&src, SECTORS).expect("创建镜像失败"));
    let meta_off = {
        let fs = Egfs::format(dev.clone()).expect("格式化失败");
        create_file_with(&fs, "/keep", b"legacy-data");
        fs.sync().expect("同步失败");
        let off = metadata_offset(&fs);
        drop(fs);
        drop(dev);
        off
    };
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&src)
            .expect("打开镜像失败");
        let mut block = vec![0u8; 4096];
        file.seek(SeekFrom::Start(meta_off)).expect("定位失败");
        file.read_exact(&mut block).expect("读取失败");
        downgrade_meta_to_hvm1(&mut block);
        file.seek(SeekFrom::Start(meta_off)).expect("定位失败");
        file.write_all(&block).expect("写回失败");
        file.sync_all().expect("刷盘失败");
    }
    {
        let dev = Arc::new(FileBlockDevice::open(&src).expect("打开源镜像失败"));
        let fs = Egfs::open(dev).expect("v1 应可挂载");
        assert!(fs.is_legacy_v1());
        assert!(fs.is_read_only());
        assert_eq!(read_all(&fs, "/keep").expect("v1 读取失败"), b"legacy-data");
        assert_eq!(fs.open_file("/new", 0x0102, 0), Err(EgfsError::ReadOnly));
        // 同步必须是 no-op, 不得静默把 v1 原地改写.
        fs.sync().expect("只读同步应为 no-op");
    }
    std::fs::copy(&src, &dst).expect("复制镜像失败");
    {
        let dev = Arc::new(FileBlockDevice::open(&dst).expect("打开副本失败"));
        let fs = Egfs::open(dev).expect("打开副本失败");
        fs.upgrade_v1_to_v2().expect("离线升级失败");
    }
    {
        let dev = Arc::new(FileBlockDevice::open(&dst).expect("重新打开升级副本失败"));
        let fs = Egfs::open(dev).expect("升级后重挂失败");
        assert_eq!(fs.format_version(), 2);
        assert!(!fs.is_read_only());
        assert_eq!(
            read_all(&fs, "/keep").expect("升级后读取失败"),
            b"legacy-data"
        );
    }
    // 源镜像仍是 v1 备份.
    {
        let mut file = OpenOptions::new()
            .read(true)
            .open(&src)
            .expect("打开源备份失败");
        let mut block = vec![0u8; 4096];
        file.seek(SeekFrom::Start(meta_off)).expect("定位失败");
        file.read_exact(&mut block).expect("读取失败");
        assert_eq!(&block[..4], b"HVM1");
    }
    let _ = std::fs::remove_file(src);
    let _ = std::fs::remove_file(dst);
}
#[test]
fn upgrade_cli_roundtrip_preserves_source_and_refuses_overwrite() {
    let src = temp_path("cli_v1_src");
    let dst = temp_path("cli_v2_dst");
    let dev = Arc::new(FileBlockDevice::create(&src, SECTORS).expect("创建镜像失败"));
    let meta_off = {
        let fs = Egfs::format(dev.clone()).expect("格式化失败");
        create_file_with(&fs, "/cli", b"cli-data");
        fs.sync().expect("同步失败");
        let off = metadata_offset(&fs);
        drop(fs);
        drop(dev);
        off
    };
    {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&src)
            .expect("打开镜像失败");
        let mut block = vec![0u8; 4096];
        file.seek(SeekFrom::Start(meta_off)).expect("定位失败");
        file.read_exact(&mut block).expect("读取失败");
        downgrade_meta_to_hvm1(&mut block);
        file.seek(SeekFrom::Start(meta_off)).expect("定位失败");
        file.write_all(&block).expect("写回失败");
        file.sync_all().expect("刷盘失败");
    }
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_egfs-upgrade"))
        .arg(&src)
        .arg(&dst)
        .output()
        .expect("启动升级 CLI 失败");
    assert!(
        output.status.success(),
        "升级 CLI 应成功: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(dst.is_file(), "应生成目标 v2 镜像");
    {
        let mut file = OpenOptions::new()
            .read(true)
            .open(&src)
            .expect("打开源备份失败");
        let mut block = vec![0u8; 4096];
        file.seek(SeekFrom::Start(meta_off)).expect("定位失败");
        file.read_exact(&mut block).expect("读取失败");
        assert_eq!(&block[..4], b"HVM1", "源镜像必须保持 v1 作为备份");
    }
    {
        let dev = Arc::new(FileBlockDevice::open(&dst).expect("打开目标失败"));
        let fs = Egfs::open(dev).expect("目标应可挂载");
        assert_eq!(fs.format_version(), 2);
        assert!(!fs.is_read_only());
        assert_eq!(read_all(&fs, "/cli").expect("目标读取失败"), b"cli-data");
    }
    let again = std::process::Command::new(env!("CARGO_BIN_EXE_egfs-upgrade"))
        .arg(&src)
        .arg(&dst)
        .output()
        .expect("启动升级 CLI 失败");
    assert!(!again.status.success(), "目标已存在时不得覆盖");
    let same = std::process::Command::new(env!("CARGO_BIN_EXE_egfs-upgrade"))
        .arg(&src)
        .arg(&src)
        .output()
        .expect("启动升级 CLI 失败");
    assert!(!same.status.success(), "同路径必须拒绝");
    let _ = std::fs::remove_file(src);
    let _ = std::fs::remove_file(dst);
}
