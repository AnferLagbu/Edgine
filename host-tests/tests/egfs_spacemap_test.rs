//! EGFS 持久 spacemap 与旧 COW 块回收测试.
//!
//! 覆盖: 覆盖写/删除后空间回收、冷挂载按持久位图继续分配、快照期间旧块
//! 不被提前复用且销毁快照后可回收.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;

const SECTORS: u64 = 32_768;

fn free_bytes(fs: &Egfs) -> u64 {
    let ms = fs.data().spa.metaslabs.lock();
    ms.iter()
        .map(|m| m.free_space.load(Ordering::Relaxed))
        .sum()
}

fn write_new_file(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs
        .open_file(path, 0x0102, 0x0102)
        .expect("创建/打开文件失败");
    let count = u32::try_from(data.len()).expect("测试长度应可收窄");
    assert_eq!(fs.write_file(fd, data, count), Ok(count), "写入失败");
    fs.close_file(fd).expect("关闭失败");
}

fn read_all(fs: &Egfs, path: &str) -> Vec<u8> {
    let fd = fs.open_file(path, 0x0001, 0).expect("打开读失败");
    let stat = fs.data().stat(path, 0).expect("stat 失败");
    let mut buf = vec![0u8; usize::try_from(stat.size).expect("大小应收窄")];
    let total = u32::try_from(buf.len()).expect("长度应收窄");
    let n = fs.read_file(fd, &mut buf, total).expect("读取失败");
    buf.truncate(usize::try_from(n).expect("读取长度应收窄"));
    fs.close_file(fd).expect("关闭失败");
    buf
}

fn pattern(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(u8::try_from(i % 251).expect("余数应小于 251")))
        .collect()
}

#[test]
fn cow_reclaim_persists_spacemap_and_allows_reuse_after_remount() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(SECTORS));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let free_initial = free_bytes(&fs);

    let first = pattern(0x11, 2 * 1024 * 1024);
    write_new_file(&fs, "/a", &first);
    fs.sync().expect("首写同步失败");
    let free_after_create = free_bytes(&fs);

    // 同一文件重复覆盖写: 旧 COW 叶块与间接路径应在提交后回收, 空间不单调下降.
    for round in 0..3u8 {
        let data = pattern(0x20 + round * 17, first.len());
        write_new_file(&fs, "/a", &data);
        fs.sync().expect("覆盖写同步失败");
        let free_now = free_bytes(&fs);
        assert!(
            free_now + 128 * 1024 >= free_after_create,
            "覆盖写第 {round} 轮回收不足: after_create={free_after_create} now={free_now}"
        );
    }

    // 删除文件后整棵数据树回收, 空间应回到接近首次写入前.
    assert_eq!(fs.data().unlink("/a", 0), 0, "删除失败");
    fs.sync().expect("删除同步失败");
    let free_after_delete = free_bytes(&fs);
    assert!(
        free_after_delete + 64 * 1024 >= free_initial,
        "删除后空间未回收: initial={free_initial} after_delete={free_after_delete}"
    );
    drop(fs);

    // 冷挂载必须按持久 spacemap 恢复空闲块 (若错误回退水位模式, 低位大块仍被占).
    let fs = Egfs::open(dev.clone()).expect("重挂失败");
    let free_reopened = free_bytes(&fs);
    assert_eq!(
        free_reopened, free_after_delete,
        "重挂后空闲空间应与持久 spacemap 一致"
    );
    let big = pattern(0x77, 6 * 1024 * 1024);
    write_new_file(&fs, "/big", &big);
    fs.sync().expect("重挂后大文件同步失败");
    drop(fs);

    let fs = Egfs::open(dev).expect("再次重挂失败");
    let got = read_all(&fs, "/big");
    assert_eq!(got.len(), big.len());
    assert_eq!(got, big, "持久 spacemap 复用块后数据必须完整");
}

#[test]
fn snapshot_holds_old_blocks_until_destroy_then_reclaims() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(SECTORS));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let v1 = pattern(0x31, 512 * 1024);
    write_new_file(&fs, "/s", &v1);
    fs.sync().expect("同步失败");
    let snap_id = fs.snapshot_create("s1").expect("创建快照失败");
    let free_with_snapshot = free_bytes(&fs);

    let v2 = pattern(0xa5, v1.len());
    write_new_file(&fs, "/s", &v2);
    fs.sync().expect("覆盖写同步失败");
    assert_eq!(read_all(&fs, "/s"), v2, "当前版本应立即可见新数据");
    // 快照存在期间旧块必须保留, 不能提前回收.
    let free_while_snapshot = free_bytes(&fs);
    assert!(
        free_while_snapshot < free_with_snapshot,
        "快照存在时覆盖写应保留旧块, 空间不应回收"
    );
    fs.snapshot_destroy(snap_id).expect("销毁快照失败");
    let free_after_destroy = free_bytes(&fs);
    assert!(
        free_after_destroy > free_while_snapshot + 256 * 1024,
        "销毁快照后应回收旧版本数据与元数据: before={free_while_snapshot} after={free_after_destroy}"
    );
    drop(fs);

    let fs = Egfs::open(dev).expect("销毁后重挂失败");
    assert_eq!(read_all(&fs, "/s"), v2, "回收旧块不得破坏当前版本");
}

#[test]
fn snapshot_rollback_does_not_reclaim_restored_root_blocks() {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(SECTORS));
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let v1 = pattern(0x41, 512 * 1024);
    write_new_file(&fs, "/s", &v1);
    fs.sync().expect("同步失败");
    let snap_id = fs.snapshot_create("s1").expect("创建快照失败");

    let v2 = pattern(0x9e, v1.len());
    write_new_file(&fs, "/s", &v2);
    fs.sync().expect("覆盖写同步失败");
    drop(fs);

    let fs = Egfs::open(dev.clone()).expect("重挂失败");
    fs.snapshot_rollback(snap_id).expect("回滚失败");
    assert_eq!(read_all(&fs, "/s"), v1, "回滚后必须读回快照数据");
    fs.snapshot_destroy(snap_id).expect("销毁快照失败");
    assert_eq!(
        read_all(&fs, "/s"),
        v1,
        "销毁快照触发回收时不得释放回滚后当前根仍引用的块"
    );
    drop(fs);

    let fs = Egfs::open(dev).expect("销毁后重挂失败");
    assert_eq!(read_all(&fs, "/s"), v1);
}
