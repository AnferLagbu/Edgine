//! E1.5 索引层验收: 可增长 ZAP、稀疏对象表、多级文件块树与持久化往返.

use edgine::kernel::functions::fs::egfs::block_tree::HV_BTREE_FANOUT;
use edgine::kernel::functions::fs::egfs::dmu::{EgfsObjSet, EgfsObjType};
use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;
use edgine::kernel::functions::fs::egfs::zap::EgfsZap;
use std::sync::Arc;

const SECTORS: u64 = 32_768;

fn memory_device() -> Arc<dyn EgfsBlockDevice> {
    Arc::new(MemBlockDevice::new(SECTORS))
}

#[test]
fn zap_handles_100k_variable_entries_without_full_scan_fallback() {
    let zap = EgfsZap::with_capacity(256);
    for i in 0..100_000u64 {
        let name = format!(
            "entry_{i:06}_{}",
            "p".repeat(usize::try_from(i % 97).expect("取模为小整数"))
        );
        assert!(
            zap.insert_u64(&name, i),
            "growing ZAP must accept entry {i}"
        );
    }
    assert_eq!(zap.len(), 100_000, "all 100k entries must be retained");
    for i in [0u64, 1, 255, 256, 4096, 65_535, 99_999] {
        let name = format!(
            "entry_{i:06}_{}",
            "p".repeat(usize::try_from(i % 97).expect("取模为小整数"))
        );
        assert_eq!(zap.lookup_u64(&name), Some(i), "lookup mismatch for {i}");
    }
    for i in (0..100_000u64).step_by(2) {
        let name = format!(
            "entry_{i:06}_{}",
            "p".repeat(usize::try_from(i % 97).expect("取模为小整数"))
        );
        assert!(zap.remove(&name), "remove must succeed for {i}");
    }
    assert_eq!(zap.len(), 50_000, "half of the entries should remain");
    for i in (1..100_000u64).step_by(2) {
        let name = format!(
            "entry_{i:06}_{}",
            "p".repeat(usize::try_from(i % 97).expect("取模为小整数"))
        );
        assert_eq!(zap.lookup_u64(&name), Some(i), "survivor mismatch for {i}");
    }
}

#[test]
fn object_table_supports_million_scale_sparse_ids() {
    let objset = EgfsObjSet::new();
    objset.init(0);
    let stride = 1_000_000u64;
    let count = 10_000u64;
    for i in 0..count {
        let id = 1_000_003 + i * stride;
        assert!(
            objset.alloc_obj_at(id, EgfsObjType::File, 0),
            "sparse alloc failed at {id}"
        );
    }
    assert!(
        !objset.alloc_obj_at(1_000_003, EgfsObjType::File, 0),
        "duplicate must reject"
    );
    assert_eq!(
        objset.obj_count(),
        count + 2,
        "root + meta + sparse objects"
    );
    for i in [0u64, 1, 999, 4_096, 9_999] {
        let id = 1_000_003 + i * stride;
        assert!(objset.get_obj(id).is_some(), "missing sparse object {id}");
    }
    let last = 1_000_003 + (count - 1) * stride;
    assert!(objset.free_obj(last), "free sparse object must work");
    assert!(
        objset.get_obj(last).is_none(),
        "freed object must disappear"
    );
}

#[test]
fn file_block_tree_spans_multiple_levels_and_survives_reopen() {
    let dev = memory_device();
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let len = 200_000usize;
    let payload: Vec<u8> = (0..len)
        .map(|i| u8::try_from((i * 37 + i / 251) % 251).unwrap_or(0))
        .collect();
    let fd = fs.open_file("/big.bin", 0x0102, 0).expect("创建大文件失败");
    let count = u32::try_from(len).expect("测试长度需能收窄");
    assert_eq!(fs.write_file(fd, &payload, count), Ok(count));
    fs.close_file(fd).expect("关闭失败");

    let level = {
        let datasets = fs.data().datasets.lock();
        let obj_id = datasets[0].lookup("big.bin").expect("目录项应存在");
        datasets[0]
            .objset
            .get_obj(obj_id)
            .expect("对象应存在")
            .bp
            .prop
            .level
    };
    assert!(
        level >= 2,
        "200 KiB 需要至少 2 级间接块 (fanout={HV_BTREE_FANOUT}), got {level}"
    );
    fs.sync().expect("关闭前同步失败");
    drop(fs);

    let fs = Egfs::open(dev.clone()).expect("重新挂载失败");
    let fd = fs.open_file("/big.bin", 0x0002, 0).expect("重开后打开失败");
    let mut back = vec![0u8; len];
    let mut off = 0usize;
    while off < len {
        let want = u32::try_from(len - off).expect("读取长度需能收窄");
        let n = usize::try_from(fs.read_file(fd, &mut back[off..], want).expect("读取失败"))
            .expect("返回长度应非负");
        assert!(n > 0, "读取不应提前结束");
        off += n;
    }
    assert_eq!(back, payload, "跨块读写必须逐字节一致");

    // 非对齐跨块覆盖: 起点落在块尾, 写入跨过两个物理块边界.
    let patch = vec![0xA5u8; 300];
    let at = 4_090u64;
    fs.seek_file(fd, i64::try_from(at).expect("偏移可表示"), 0)
        .expect("seek 失败");
    assert_eq!(
        fs.write_file(fd, &patch, u32::try_from(patch.len()).expect("长度可收窄")),
        Ok(u32::try_from(patch.len()).expect("长度可收窄"))
    );
    let mut verify = vec![0u8; len];
    fs.seek_file(fd, 0, 0).expect("seek 起点失败");
    let mut done = 0usize;
    while done < len {
        let want = u32::try_from(len - done).expect("长度可收窄");
        let n = usize::try_from(
            fs.read_file(fd, &mut verify[done..], want)
                .expect("覆盖后读取失败"),
        )
        .expect("返回长度应非负");
        done += n;
    }
    let start = usize::try_from(at).expect("偏移可收窄");
    assert_eq!(&verify[start..start + patch.len()], &patch[..]);
    assert_eq!(&verify[..start], &payload[..start]);
    assert_eq!(
        &verify[start + patch.len()..],
        &payload[start + patch.len()..]
    );
    fs.close_file(fd).expect("关闭失败");
    fs.sync().expect("同步失败");
    drop(fs);

    let fs = Egfs::open(dev).expect("再次挂载失败");
    let fd = fs.open_file("/big.bin", 0x0002, 0).expect("再次打开失败");
    let mut reread = vec![0u8; len];
    let mut done = 0usize;
    while done < len {
        let want = u32::try_from(len - done).expect("长度可收窄");
        let n = usize::try_from(
            fs.read_file(fd, &mut reread[done..], want)
                .expect("读回失败"),
        )
        .expect("返回长度应非负");
        done += n;
    }
    assert_eq!(reread, verify, "覆盖写后的内容必须持久化");
    let _ = fs.close_file(fd);
}

#[test]
fn sparse_file_supports_multi_gigabyte_logical_offsets() {
    let dev = memory_device();
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let offset = (2u64 << 30) + 123;
    let payload = [0x5Au8; 4096];
    let fd = fs
        .open_file("/sparse.bin", 0x0102, 0)
        .expect("创建稀疏文件失败");
    assert_eq!(
        fs.seek_file(fd, i64::try_from(offset).expect("2GiB 偏移可表示"), 0),
        Ok(offset)
    );
    assert_eq!(
        fs.write_file(
            fd,
            &payload,
            u32::try_from(payload.len()).expect("长度可收窄")
        ),
        Ok(u32::try_from(payload.len()).expect("长度可收窄"))
    );
    // 读取起始空洞: 应补零而不是报错.
    fs.seek_file(fd, 0, 0).expect("seek 起点失败");
    let mut hole = [0xFFu8; 128];
    let n = fs.read_file(fd, &mut hole, 128).expect("读空洞失败");
    assert_eq!(n, 128);
    assert!(hole.iter().all(|&b| b == 0), "稀疏空洞应读为零");
    {
        let datasets = fs.data().datasets.lock();
        let obj_id = datasets[0].lookup("sparse.bin").expect("目录项应存在");
        let bp = datasets[0].objset.get_obj(obj_id).expect("对象应存在").bp;
        assert!(
            bp.prop.level >= 3,
            "2GiB 逻辑偏移需要多级块树, got level {}",
            bp.prop.level
        );
    }
    fs.close_file(fd).expect("关闭失败");
    fs.sync().expect("同步失败");
    drop(fs);

    let fs = Egfs::open(dev).expect("稀疏文件重挂失败");
    let fd = fs.open_file("/sparse.bin", 0x0002, 0).expect("重开失败");
    fs.seek_file(fd, i64::try_from(offset).expect("偏移可表示"), 0)
        .expect("seek 失败");
    let mut back = vec![0u8; payload.len()];
    let want = u32::try_from(back.len()).expect("长度可收窄");
    let n = fs.read_file(fd, &mut back, want).expect("稀疏读失败");
    assert_eq!(n, 4096);
    assert_eq!(back, payload, "多 GB 稀疏偏移读写必须一致");
    let _ = fs.close_file(fd);
}

#[test]
fn directory_zap_grows_past_256_and_persists_long_names() {
    let dev = memory_device();
    let fs = Egfs::format(dev.clone()).expect("格式化失败");
    let mut names = Vec::new();
    for i in 0..300usize {
        let name = format!("/dir_entry_{i:04}_{}", "y".repeat(96));
        let fd = fs.open_file(&name, 0x0102, 0).expect("创建目录项失败");
        fs.close_file(fd).expect("关闭失败");
        names.push(name);
    }
    assert_eq!(fs.data().datasets.lock()[0].dir_zap.len(), 300);
    fs.sync().expect("同步失败");
    drop(fs);

    let fs = Egfs::open(dev).expect("重挂失败");
    {
        let datasets = fs.data().datasets.lock();
        let ds = &datasets[0];
        assert!(ds.ensure_all_loaded(&fs.data().spa));
        assert_eq!(ds.dir_zap.len(), 300);
    }
    for idx in [0usize, 127, 255, 299] {
        let fd = fs
            .open_file(&names[idx], 0x0002, 0)
            .expect("持久化目录项缺失");
        fs.close_file(fd).expect("关闭失败");
    }
}
