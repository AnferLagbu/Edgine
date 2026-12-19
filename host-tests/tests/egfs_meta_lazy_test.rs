//! EGFS 按需元数据加载测试: 挂载不物化整表、按路径读取、修改合并与同步后释放缓存.

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;
use std::sync::Arc;

const SECTORS: u64 = 32_768;

fn memory_device() -> Arc<dyn EgfsBlockDevice> {
    Arc::new(MemBlockDevice::new(SECTORS))
}

fn write_file(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs.open_file(path, 0x0102, 0).expect("打开/创建失败");
    let count = u32::try_from(data.len()).expect("测试长度可收窄");
    assert_eq!(fs.write_file(fd, data, count), Ok(count));
    fs.close_file(fd).expect("关闭失败");
}

fn read_file(fs: &Egfs, path: &str) -> Vec<u8> {
    let fd = fs.open_file(path, 0, 0).expect("打开读取失败");
    let mut buf = vec![0u8; 4096];
    let n = fs.read_file(fd, &mut buf, 4096).expect("读取失败");
    fs.close_file(fd).expect("关闭失败");
    buf.truncate(usize::try_from(n).expect("长度可收窄"));
    buf
}

#[test]
fn lazy_mount_keeps_tables_unmaterialized_until_access() {
    let dev = memory_device();
    {
        let fs = Egfs::format(dev.clone()).expect("格式化失败");
        for i in 0..64usize {
            write_file(&fs, &std::format!("/f{i:02}"), b"lazy-payload");
        }
        fs.set_xattr("/f00", "user.k", b"v")
            .expect("设置 xattr 失败");
        fs.sync().expect("同步失败");
    }
    let fs = Egfs::open(dev.clone()).expect("重挂失败");
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[0];
        let lazy = ds.lazy_meta.lock();
        let meta = lazy.as_ref().expect("v2 挂载必须安装懒加载描述");
        assert!(!meta.objects_loaded(), "挂载不应物化整张对象表");
        assert!(!meta.dir_loaded(), "挂载不应加载目录表");
        assert!(!meta.xattr_loaded(), "挂载不应加载 xattr 表");
        drop(lazy);
        assert_eq!(ds.objset.obj_count(), 0);
        assert_eq!(ds.dir_zap.len(), 0);
        assert_eq!(ds.xattr_zap.len(), 0);
    }

    let root = fs.data().stat("/", 0).expect("根目录应可按需查询");
    assert!(root.obj_id > 0);
    assert_eq!(read_file(&fs, "/f00"), b"lazy-payload");
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[0];
        let lazy = ds.lazy_meta.lock();
        let meta = lazy.as_ref().expect("懒加载描述应存在");
        assert!(meta.dir_loaded(), "路径查询应按需加载目录表");
        assert!(!meta.objects_loaded(), "查询单个对象不应物化整表");
        assert!(!meta.xattr_loaded(), "未访问 xattr 时不应加载 xattr 表");
        drop(lazy);
        assert_eq!(ds.objset.obj_count(), 0, "干净读取不应留下对象叠加层");
    }

    let mut xbuf = [0u8; 16];
    let n = fs
        .get_xattr("/f00", "user.k", &mut xbuf)
        .expect("读取 xattr 失败");
    assert_eq!(&xbuf[..n], b"v");
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[0];
        let lazy = ds.lazy_meta.lock();
        let meta = lazy.as_ref().expect("懒加载描述应存在");
        assert!(meta.xattr_loaded(), "首次读取 xattr 应按需加载 xattr 表");
        assert!(!meta.objects_loaded());
    }
}

#[test]
fn lazy_mutations_merge_with_base_and_reset_cache_after_sync() {
    let dev = memory_device();
    {
        let fs = Egfs::format(dev.clone()).expect("格式化失败");
        for i in 0..32usize {
            write_file(&fs, &std::format!("/f{i:02}"), b"base-data");
        }
        fs.sync().expect("同步失败");
    }
    let fs = Egfs::open(dev.clone()).expect("重挂失败");
    assert_eq!(fs.data().unlink("/f10", 0), 0, "删除应成功");
    assert_eq!(fs.data().rename("/f11", "/renamed", 0), 0, "重命名应成功");
    write_file(&fs, "/f12", b"updated!!");
    write_file(&fs, "/new", b"new-file");
    assert_eq!(read_file(&fs, "/renamed"), b"base-data");
    assert_eq!(read_file(&fs, "/f12"), b"updated!!");
    assert!(fs.open_file("/f10", 0, 0).is_err());
    fs.sync().expect("提交失败");
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[0];
        let lazy = ds.lazy_meta.lock();
        let meta = lazy.as_ref().expect("提交后应安装新懒加载描述");
        assert!(!meta.objects_loaded(), "提交后对象缓存应释放");
        assert!(!meta.dir_loaded(), "提交后目录缓存应释放");
        assert!(!meta.xattr_loaded(), "提交后 xattr 缓存应释放");
        drop(lazy);
        assert_eq!(ds.objset.obj_count(), 0);
        assert_eq!(ds.dir_zap.len(), 0);
        assert_eq!(ds.xattr_zap.len(), 0);
    }
    drop(fs);

    let fs = Egfs::open(dev).expect("再次重挂失败");
    assert!(fs.open_file("/f10", 0, 0).is_err());
    assert!(fs.open_file("/f11", 0, 0).is_err());
    assert_eq!(read_file(&fs, "/renamed"), b"base-data");
    assert_eq!(read_file(&fs, "/f12"), b"updated!!");
    assert_eq!(read_file(&fs, "/new"), b"new-file");
    for i in [0usize, 9, 31] {
        assert_eq!(read_file(&fs, &std::format!("/f{i:02}")), b"base-data");
    }
}

#[test]
fn lazy_rollback_and_clone_restore_from_metadata_header() {
    let dev = memory_device();
    {
        let fs = Egfs::format(dev.clone()).expect("格式化失败");
        write_file(&fs, "/base", b"v1");
        fs.sync().expect("同步失败");
        let snap = fs.snapshot_create("s1").expect("创建快照失败");
        write_file(&fs, "/base", b"v2");
        write_file(&fs, "/post", b"post");
        fs.sync().expect("同步失败");
        fs.snapshot_rollback(snap).expect("回滚失败");
    }
    let fs = Egfs::open(dev.clone()).expect("重挂失败");
    {
        let datasets = fs.data().datasets.lock();
        let lazy = datasets[0].lazy_meta.lock();
        let meta = lazy.as_ref().expect("回滚同步后仍有懒加载描述");
        assert!(!meta.objects_loaded() && !meta.dir_loaded() && !meta.xattr_loaded());
    }
    assert_eq!(read_file(&fs, "/base"), b"v1");
    assert!(fs.open_file("/post", 0, 0).is_err());
    let snap = fs.data().snap_mgr.list_snapshots(0)[0].snap_id;
    assert_eq!(fs.clone_create(snap, "clone1"), Ok(1));
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[1];
        let lazy = ds.lazy_meta.lock();
        let meta = lazy.as_ref().expect("克隆应懒加载快照根元数据");
        assert!(!meta.objects_loaded() && !meta.dir_loaded());
        drop(lazy);
        assert!(ds.lookup_lazy(&fs.data().spa, "base").is_some());
    }
    drop(fs);
    let fs = Egfs::open(dev).expect("克隆后重挂失败");
    {
        let datasets = fs.data().datasets.lock();
        assert_eq!(datasets.len(), 2);
        assert!(datasets[1].lookup_lazy(&fs.data().spa, "base").is_some());
    }
}
