//! EGFS 资源预算测试: 配置生效、ARC/元数据子预算、脏/ZIL/快照上限与压力收缩.

use edgine::kernel::functions::fs::egfs::budget::EgfsBudget;
use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::error::EgfsError;
use edgine::kernel::functions::fs::egfs::portable::mem::MemBlockDevice;
use edgine::kernel::functions::fs::egfs::zil::EgfsZilRecord;
use std::sync::Arc;

const SECTORS: u64 = 32_768;

fn format_with(budget: EgfsBudget) -> Egfs {
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(SECTORS));
    Egfs::format_with_budget(dev, budget).expect("格式化失败")
}

fn write_new_file(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs.open_file(path, 0x0102, 0).expect("创建文件失败");
    let count = u32::try_from(data.len()).expect("测试长度必须能收窄到 u32");
    assert_eq!(fs.write_file(fd, data, count), Ok(count));
    fs.close_file(fd).expect("关闭失败");
}

#[test]
fn budget_config_sanitizes_and_exposes_stats() {
    let default_from_zero = EgfsBudget::new(0, 0, 0, 0, 0);
    assert_eq!(default_from_zero, EgfsBudget::default());

    let budget = EgfsBudget::new(16 * 1024, 64 * 1024, 4 * 1024, 0, 999);
    assert_eq!(budget.arc_max_bytes, 16 * 1024);
    assert_eq!(budget.metadata_cache_max_bytes, 16 * 1024);
    assert!(budget.zil_max_bytes >= core::mem::size_of::<EgfsZilRecord>());
    assert_eq!(budget.snapshot_max, 64);

    let fs = format_with(budget);
    assert_eq!(fs.budget(), budget);
    let stats = fs.resource_stats();
    assert_eq!(stats.arc_max_bytes, 16 * 1024);
    assert_eq!(stats.metadata_cache_max_bytes, 16 * 1024);
    assert_eq!(stats.dirty_max_bytes, 4 * 1024);
    assert_eq!(stats.zil_max_bytes, budget.zil_max_bytes as u64);
    assert_eq!(stats.snapshot_max, 64);
}

#[test]
fn arc_metadata_and_data_cache_stay_bounded() {
    let budget = EgfsBudget::new(64 * 1024, 16 * 1024, 1024 * 1024, 512 * 1024, 8);
    let dev: Arc<dyn EgfsBlockDevice> = Arc::new(MemBlockDevice::new(SECTORS));
    let payload = vec![0x5Au8; 20_000];
    {
        let fs = Egfs::format_with_budget(dev.clone(), budget).expect("格式化失败");
        write_new_file(&fs, "/data", &payload);
        fs.sync().expect("同步失败");
        let stats = fs.resource_stats();
        assert!(stats.arc_bytes <= stats.arc_max_bytes);
    }
    let fs = Egfs::open_with_budget(dev, budget).expect("重新挂载失败");
    let stats = fs.resource_stats();
    assert!(
        stats.arc_metadata_bytes > 0,
        "挂载解析元数据应填充元数据缓存"
    );
    assert!(stats.arc_metadata_bytes <= stats.metadata_cache_max_bytes);
    assert!(stats.arc_bytes <= stats.arc_max_bytes);

    let fd = fs.open_file("/data", 0x0001, 0).expect("打开失败");
    let mut buf = [0u8; 4096];
    assert_eq!(fs.read_file(fd, &mut buf, 4096).expect("读取失败"), 4096);
    assert_eq!(buf[0], 0x5A);
    assert!(fs.resource_stats().arc_data_bytes > 0);

    let tight = EgfsBudget::new(8192, 4096, 1024 * 1024, 512 * 1024, 8);
    fs.set_budget(tight);
    let stats = fs.resource_stats();
    assert!(stats.arc_bytes <= 8192, "收紧预算应立即收缩 ARC");
    assert!(stats.arc_metadata_bytes <= 4096);

    let freed = fs.shrink_arc_to_low_watermark();
    assert!(freed > 0);
    let after = fs.resource_stats();
    assert!(
        after.arc_bytes <= 8192 / 2 || after.arc_bytes == 0,
        "压力收缩应到低水位"
    );
    let freed_all = fs.shrink_arc(8192);
    assert!(freed_all > 0 || fs.resource_stats().arc_bytes == 0);
    assert_eq!(fs.resource_stats().arc_bytes, 0);
}

#[test]
fn dirty_budget_early_commits_and_rejects_oversized_write() {
    let dirty_max = 8 * 1024;
    let budget = EgfsBudget::new(64 * 1024, 16 * 1024, dirty_max, 512 * 1024, 8);
    let fs = format_with(budget);
    let fd = fs.open_file("/dirty", 0x0102, 0).expect("创建失败");
    let first = vec![1u8; 6000];
    assert_eq!(fs.write_file(fd, &first, 6000).expect("首写失败"), 6000);
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_data_bytes, 6000);
    assert!(stats.dirty_metadata_bytes > 0, "创建与写入应计入脏元数据");
    assert_eq!(stats.dirty_bytes, 6000 + stats.dirty_metadata_bytes);

    let txg_before = fs.data().spa.current_txg();
    let second = vec![2u8; 6000];
    assert_eq!(fs.write_file(fd, &second, 6000).expect("二写失败"), 6000);
    assert!(
        fs.data().spa.current_txg() > txg_before,
        "超过 dirty 预算应先触发提前提交"
    );
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_data_bytes, 6000);
    assert!(stats.dirty_metadata_bytes > 0);
    assert_eq!(stats.dirty_bytes, 6000 + stats.dirty_metadata_bytes);
    assert!(stats.dirty_bytes <= stats.dirty_max_bytes);

    let big_fd = fs.open_file("/big", 0x0102, 0).expect("创建大文件失败");
    let oversized = vec![3u8; dirty_max + 1];
    let count = u32::try_from(oversized.len()).expect("长度可收窄");
    assert_eq!(
        fs.write_file(big_fd, &oversized, count),
        Err(EgfsError::NoMemory)
    );
    assert_eq!(fs.seek_file(big_fd, 0, 2).expect("取长度失败"), 0);

    fs.sync().expect("同步失败");
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_bytes, 0);
    assert_eq!(stats.dirty_data_bytes, 0);
    assert_eq!(stats.dirty_metadata_bytes, 0);
}

#[test]
fn metadata_dirty_tracking_dedupes_and_early_commits() {
    let dirty_max = 1024;
    let budget = EgfsBudget::new(64 * 1024, 16 * 1024, dirty_max, 512 * 1024, 8);
    let fs = format_with(budget);
    let txg0 = fs.data().spa.current_txg();
    let fd = fs.open_file("/a", 0x0102, 0).expect("创建文件失败");
    fs.close_file(fd).expect("关闭失败");
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_data_bytes, 0);
    assert_eq!(stats.dirty_metadata_bytes, 202 + 27);
    assert_eq!(stats.dirty_bytes, stats.dirty_metadata_bytes);

    assert_eq!(fs.data().chmod("/a", 0o600, 0), 0, "chmod 失败");
    let stats = fs.resource_stats();
    assert_eq!(
        stats.dirty_metadata_bytes,
        202 + 27,
        "同一对象重复修改不应重复计费"
    );
    assert_eq!(fs.data().spa.current_txg(), txg0);

    fs.set_xattr("/a", "user.k", b"v").expect("设置 xattr 失败");
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_metadata_bytes, 202 + 27 + 27);
    assert_eq!(stats.dirty_data_bytes, 0);

    assert_eq!(fs.data().rename("/a", "/a2", 0), 0, "rename 失败");
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_metadata_bytes, 202 + 28 + 27);

    let long1 = std::format!("/{}", "n".repeat(100));
    let long2 = std::format!("/{}", "m".repeat(100));
    for path in [&long1, &long2] {
        let fd = fs.open_file(path, 0x0102, 0).expect("创建长名文件失败");
        fs.close_file(fd).expect("关闭失败");
    }
    assert_eq!(fs.data().spa.current_txg(), txg0);
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_metadata_bytes, 3 * 202 + 256 + 27);
    assert!(stats.dirty_bytes <= stats.dirty_max_bytes);

    let fd = fs.open_file("/z", 0x0102, 0).expect("触发提前提交失败");
    fs.close_file(fd).expect("关闭失败");
    assert!(
        fs.data().spa.current_txg() > txg0,
        "元数据脏字节超限应先触发提前提交"
    );
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_data_bytes, 0);
    assert_eq!(stats.dirty_metadata_bytes, 202 + 271);
    assert!(stats.dirty_bytes <= stats.dirty_max_bytes);

    fs.sync().expect("同步失败");
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_bytes, 0);
    assert_eq!(stats.dirty_metadata_bytes, 0);
}

#[test]
fn zil_budget_auto_commits_and_stays_bounded() {
    let record_bytes = core::mem::size_of::<EgfsZilRecord>();
    let zil_max = record_bytes * 3;
    let budget = EgfsBudget::new(64 * 1024, 16 * 1024, 1024 * 1024, zil_max, 8);
    let fs = format_with(budget);
    for i in 0..8u32 {
        let path = std::format!("/z{i}");
        let fd = fs.open_file(&path, 0x0102, 0).expect("创建失败");
        assert_eq!(fs.write_file(fd, b"x", 1).expect("写入失败"), 1);
        fs.close_file(fd).expect("关闭失败");
        let stats = fs.resource_stats();
        assert!(
            stats.zil_bytes <= stats.zil_max_bytes,
            "ZIL 常驻记录不得超过预算"
        );
    }
    let stats = fs.resource_stats();
    assert!(stats.zil_bytes > 0);
    assert!(stats.zil_bytes <= zil_max as u64);
    fs.sync().expect("同步失败");
    assert_eq!(fs.resource_stats().zil_bytes, 0);
}

#[test]
fn snapshot_count_budget_limits_creation() {
    let budget = EgfsBudget::new(64 * 1024, 16 * 1024, 1024 * 1024, 512 * 1024, 2);
    let fs = format_with(budget);
    let first = fs.snapshot_create("s1").expect("快照 1 失败");
    fs.snapshot_create("s2").expect("快照 2 失败");
    assert_eq!(
        fs.snapshot_create("s3"),
        Err(EgfsError::NoMemory),
        "超过快照预算应返回资源不足"
    );
    assert_eq!(fs.resource_stats().snapshot_count, 2);
    fs.snapshot_destroy(first).expect("销毁快照失败");
    assert_eq!(fs.resource_stats().snapshot_count, 1);
    fs.snapshot_create("s3").expect("释放预算后应可再建快照");
}

#[test]
fn oversized_metadata_component_is_rejected_after_sync() {
    let budget = EgfsBudget::new(64 * 1024, 16 * 1024, 350, 512 * 1024, 8);
    let fs = format_with(budget);

    let fd = fs.open_file("/a", 0x0102, 0).expect("创建短名文件失败");
    fs.close_file(fd).expect("关闭失败");
    assert_eq!(fs.resource_stats().dirty_metadata_bytes, 202 + 27);

    // 350 字节预算下, 第二个对象同步后 202 + 目录 141 = 343 仍可写入.
    let long = std::format!("/{}", "x".repeat(100));
    let fd = fs.open_file(&long, 0x0102, 0).expect("创建长名文件失败");
    fs.close_file(fd).expect("关闭失败");
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_metadata_bytes, 202 + 141);
    assert_eq!(stats.dirty_bytes, 343);

    // 再建短名对象需同步后 202 + 目录 156 = 358, 超过预算必须拒绝且不落脏.
    let err = fs
        .open_file("/b", 0x0102, 0)
        .expect_err("超限元数据必须被拒绝");
    assert_eq!(err, EgfsError::NoMemory);
    let stats = fs.resource_stats();
    assert_eq!(stats.dirty_metadata_bytes, 0);
    assert!(fs.open_file("/b", 0, 0).is_err());
}
