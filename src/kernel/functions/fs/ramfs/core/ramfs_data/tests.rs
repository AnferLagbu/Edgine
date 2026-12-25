use super::*;
use crate::privileged::sync::IrqSpinLock as Mutex;

/// 测试专用静态实例 — 经 `RamFsData::new()` 常量初始化 (各表为空 `Vec`),
/// 表内存由测试内 `ensure_allocated()` 惰性堆置。
static TEST_FS: Mutex<RamFsData> = Mutex::new(RamFsData::new());

/// `set_times`: 属主写回 / UTIME_OMIT / 非属主拒绝 / 未使用节点拒绝。
#[test]
fn test_set_times_owner_omit_and_permission() {
    let mut fs = TEST_FS.lock();
    // 惰性堆置各表 (避免空 Vec 索引越界)
    fs.ensure_allocated();
    // 直接构造最小已用节点 (绕过 mount/alloc 路径)
    {
        let node = &mut fs.nodes[1];
        node.node_id = 1;
        node.owner_pwm = 7;
        node.atime = 0;
        node.mtime = 0;
        node.used = true;
    }

    // 属主写回 + UTIME_OMIT: 仅 atime 更新, mtime 保持
    assert_eq!(fs.set_times(1, 111, u64::MAX, 7), 0);
    assert_eq!(fs.nodes[1].atime, 111);
    assert_eq!(fs.nodes[1].mtime, 0);

    // 非属主且特权级非 0 (未注册 pwm 恒 0xFF, fail-closed) → PermissionDenied
    assert_eq!(
        fs.set_times(1, 222, 222, 99),
        KernelError::PermissionDenied.as_i32()
    );
    // 拒绝后时间戳保持
    assert_eq!(fs.nodes[1].atime, 111);

    // 未使用节点 → FileNotFound; 越界节点 → FileNotFound
    assert_eq!(fs.set_times(2, 1, 1, 7), KernelError::FileNotFound.as_i32());
    assert_eq!(
        fs.set_times(u32::MAX, 1, 1, 7),
        KernelError::FileNotFound.as_i32()
    );
}

/// 根目录数据块不得落在块号 0 (0 是 `direct_blocks` 的「未分配」哨兵):
/// 读取根目录 (getdents) 不得触发重新分配空块并让根条目整体消失.
#[test]
fn test_root_dir_block_is_nonzero_and_read_preserves_entries() {
    let mut fs = RamFsData::new();
    assert_eq!(fs.mount("/"), 0);
    let root = fs.root_node as usize;
    let root_block = fs.nodes[root].direct_blocks[0];
    assert_ne!(root_block, 0, "根目录块号不能为 0 (未分配哨兵冲突)");

    // 建一个根下文件, 再以读取目录内容的方式读根节点: 修复前 get_or_alloc_block
    // 会把块 0 当作未分配合成新块, 根条目随即全部不可见.
    assert!(fs.create_file("/", "alpha", 0).is_some());
    assert!(fs.resolve_path("/alpha").is_some());
    let mut off = 0u64;
    let mut buf = [0u8; 4096];
    let n = fs.read(fs.root_node, &mut off, &mut buf, 0);
    assert!(n > 0, "读取根目录应有条目数据");
    assert!(
        buf[..usize::try_from(n).unwrap()]
            .windows(5)
            .any(|w| w == b"alpha"),
        "读取根目录必须仍包含 alpha 条目"
    );
    assert!(
        fs.resolve_path("/alpha").is_some(),
        "读取根目录后条目仍应可解析"
    );
}

/// 数据块位图与页池必须随写入按需增长, 不得再在旧 16384 块 (64 MiB) 处截断.
#[test]
fn test_dynamic_blocks_grow_beyond_old_fixed_cap() {
    const OLD_CAP_BLOCKS: usize = 16384;
    let mut fs = RamFsData::new();
    assert_eq!(fs.mount("/"), 0);
    let file = fs.create_file("/", "big", 0).expect("create big file");

    let marker = [0x5Au8];
    for i in 0..=OLD_CAP_BLOCKS {
        let mut offset = (i * RAMFS_BLOCK_SIZE) as u64;
        let n = fs.write(file, &mut offset, &marker, 0);
        assert_eq!(n, 1, "第 {i} 块写入必须成功");
    }

    let last_offset = (OLD_CAP_BLOCKS * RAMFS_BLOCK_SIZE) as u64;
    let mut read_off = last_offset;
    let mut back = [0u8; 1];
    let rc = fs.read(file, &mut read_off, &mut back, 0);
    assert_eq!(rc, 1);
    assert_eq!(back, marker, "高块号数据读回必须一致");
    assert!(
        fs.total_blocks as usize > OLD_CAP_BLOCKS,
        "块槽已登记数量必须超过旧 16384 块上限"
    );

    assert_eq!(fs.truncate(file, 0, 0), 0);
    let stat = fs.get_stat(file, 0).expect("stat after truncate");
    assert_eq!(stat.size, 0);
    assert!(
        fs.free_blocks.load(Ordering::Acquire) > 0,
        "截断释放的块必须进入可复用空闲计数"
    );
}

/// 节点表必须随使用按需增长, 超过初始 256 个节点后仍可创建, 且释放后
/// 位图/空闲计数可回收并复用槽位.
#[test]
fn test_dynamic_nodes_grow_beyond_initial_cap_and_reclaim() {
    use crate::functions::fs::ramfs_core::{RAMFS_INITIAL_NODES, RAMFS_NODE_GROW_STEP};
    use alloc::format;

    let mut fs = RamFsData::new();
    assert_eq!(fs.mount("/"), 0);
    assert_eq!(fs.nodes.len(), RAMFS_INITIAL_NODES);
    assert_eq!(
        fs.free_nodes.load(Ordering::Acquire),
        (RAMFS_INITIAL_NODES - 2) as u32,
        "根节点占用一个槽, 节点 0 为保留哨兵"
    );

    let dir_count = 6;
    let files_per_dir = 50;
    let mut dirs = Vec::new();
    for d in 0..dir_count {
        let name = format!("d{d}");
        assert_eq!(fs.mkdir("/", &name, 0), 0, "mkdir {name}");
        dirs.push(format!("/{name}"));
    }
    let mut files = Vec::new();
    for (d, dir) in dirs.iter().enumerate() {
        for f in 0..files_per_dir {
            let name = format!("f{f}");
            let _node = fs.create_file(dir, &name, 0).expect("create file");
            files.push((d, name));
        }
    }

    let total_created = 1 + dir_count + dir_count * files_per_dir;
    assert!(
        total_created > RAMFS_INITIAL_NODES,
        "测试规模必须超过初始节点容量"
    );
    assert_eq!(
        fs.nodes.len(),
        RAMFS_INITIAL_NODES + RAMFS_NODE_GROW_STEP,
        "超量后节点表按块扩容一次"
    );
    let used_slots = total_created;
    assert_eq!(
        fs.free_nodes.load(Ordering::Acquire) as usize,
        fs.nodes.len() - used_slots - 1,
        "扩容与逐节点占用后的空闲计数必须与位图一致"
    );
    assert!(
        fs.resolve_path("/d5/f49").is_some(),
        "扩容后高编号节点仍可解析"
    );

    for (d, name) in &files {
        let path = format!("/d{d}/{name}");
        assert_eq!(fs.unlink(&path, 0), 0, "unlink {path}");
    }
    for d in 0..dir_count {
        let path = format!("/d{d}");
        assert_eq!(fs.rmdir(&path, 0), 0, "rmdir {path}");
    }
    assert_eq!(
        fs.free_nodes.load(Ordering::Acquire) as usize,
        fs.nodes.len() - 2,
        "全部释放后除根节点与哨兵外均应为空闲"
    );
    assert_eq!(
        fs.free_blocks.load(Ordering::Acquire) as usize,
        dir_count,
        "空文件不预占数据块, 目录释放后其数据块应全部回收"
    );

    let before = fs.nodes.len();
    let reused = fs.create_file("/", "after", 0).expect("recreate");
    assert_eq!(reused, 2, "释放槽位应从低编号开始复用");
    assert_eq!(fs.nodes.len(), before, "复用空闲槽不得继续扩容");
}
