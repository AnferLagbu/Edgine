//! procfs VFS 适配层集成测试（PF-12 / PF-12b）
//!
//! 覆盖 `/proc/<pid>/maps` 的接线与边界：PID 目录必须列出 `maps`、节点号按
//! 动态高位编码取 `sub = 7`、只读 0444；跨进程读取必须是**目标进程自己的**
//! 快照；「进程没了」与「进程在但没有用户地址空间」各自给显式说明行，都不能
//! 退化成空表（空表会被读成「该进程没有映射」，那是假读数）。
//!
//! 真实 `init-test` 侧的父子进程读取留给 QEMU 探针 —— host 侧只有一个 mock
//! 进程表，没有真实 fork 出来的地址空间。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, SubjectId, VfsOpenFlags};
use edgine::kernel::privileged::mm::{MmStruct, PageFlags, Vma, VmaType};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

/// 宿主进程句柄：构造 + 插入全局 `PROCESS_TABLE`，Drop 时回收.
struct TestProc {
    pid: u32,
}

impl TestProc {
    fn with_mm(name: &str, start: u64, end: u64) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        let mm = Box::new(MmStruct::new());
        mm.vmas.lock().push(Vma::new(
            usize::try_from(start).expect("区间起点溢出"),
            usize::try_from(end).expect("区间终点溢出"),
            PageFlags::PRESENT,
            VmaType::Anonymous,
        ));
        // 所有权交给 mock 进程（ref_count = 1），`remove_and_free` 时经
        // `mm_release` 回收。
        proc.mm.store(Box::into_raw(mm), Ordering::Release);
        assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "进程插入失败");
        Self { pid }
    }

    fn new(name: &str) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "进程插入失败");
        Self { pid }
    }

    /// 造一个挂 `count` 条映射的 mock 进程（PF-12d：文档长度超过定长读上限）.
    fn with_vma_count(name: &str, count: usize) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        let mm = Box::new(MmStruct::new());
        {
            let mut vmas = mm.vmas.lock();
            for i in 0..count {
                let base = 0x1000u64
                    .saturating_mul(u64::try_from(i).expect("下标溢出"))
                    .saturating_add(0x1000_0000);
                vmas.push(Vma::new(
                    usize::try_from(base).expect("区间起点溢出"),
                    usize::try_from(base.saturating_add(0x1000)).expect("区间终点溢出"),
                    PageFlags::PRESENT,
                    VmaType::Anonymous,
                ));
            }
        }
        proc.mm.store(Box::into_raw(mm), Ordering::Release);
        assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "进程插入失败");
        Self { pid }
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
    }
}

fn open(fs: &ProcFs, path: &str) -> std::sync::Arc<dyn Inode> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .expect("只读打开应成功")
}

fn read_text(inode: &dyn Inode) -> String {
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut buf = [0u8; 4096];
        let n = inode.read(offset, &mut buf, 0).expect("读取应成功");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        offset += n as u64;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[test]
fn pid_maps_is_listed_and_uses_high_bit_node_id() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf12-maps");
    let pid_name = proc.pid.to_string();

    let dir = open(&fs, &pid_name);
    let mut names = Vec::new();
    let mut offset = 0u64;
    loop {
        let (name, _, _, next) = dir.readdir(offset).expect("目录枚举应成功");
        if next == 0 {
            break;
        }
        names.push(name);
        offset = next;
    }
    assert!(
        names.iter().any(|name| name == "maps"),
        "PID 目录应列出 maps，实际 {names:?}"
    );

    let file = open(&fs, &format!("{pid_name}/maps"));
    let stat = file.stat(0).expect("maps stat 应成功");
    let expected_id = 0x8000_0000 | (proc.pid << 4) | 7;
    assert_eq!(stat.node_id, expected_id, "maps 节点号应为高位编码 sub=7");
    assert_eq!(stat.mode, 0o100_444, "maps 只读 0444");
}

#[test]
fn maps_for_other_pid_reads_that_process_own_snapshot() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_mm("pf12b-xproc", 0x4000, 0x5000);
    let text = read_text(open(&fs, &format!("{}/maps", proc.pid)).as_ref());
    assert!(
        text.contains("# start-end perms offset inode label"),
        "跨进程读取也必须有列口径声明，实际 {text:?}"
    );
    assert!(
        text.contains("00004000-00005000"),
        "应输出目标进程自己的映射区间，实际 {text:?}"
    );
    assert!(
        !text.contains("已退出") && !text.contains("无用户地址空间"),
        "有 mm 的进程不得走说明行分支，实际 {text:?}"
    );
}

#[test]
fn maps_for_pid_without_address_space_reports_reason_not_empty_table() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf12b-nomm");
    let text = read_text(open(&fs, &format!("{}/maps", proc.pid)).as_ref());
    assert!(
        text.contains("无用户地址空间"),
        "无 mm 的进程应给出显式说明，实际 {text:?}"
    );
    assert!(
        !text.starts_with("0000"),
        "无 mm 的进程不得输出伪造的映射行，实际 {text:?}"
    );
}

/// PF-12c：同一个 fd 必须钉住**打开时**的地址空间。
///
/// 这里模拟 exec 的换表：把目标的 `Process::mm` 换成一份没有任何 VMA 的新 mm，
/// 并注销进程对旧 mm 的那一份引用（钉住者手里那份不动）。钉住生效时，同一个
/// inode 再读仍应看到旧地址空间的区间；没有钉住时读的是新 mm，只剩表头。
///
/// 判别力来自「换表后读到的区间」：两侧都不 panic、都返回成功，只有内容不同。
#[test]
fn maps_fd_pins_address_space_across_exec_swap() {
    use edgine::kernel::privileged::mm::mm_release;

    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_mm("pf12c-pin", 0x6000, 0x7000);
    let inode = open(&fs, &format!("{}/maps", proc.pid));
    let before = read_text(inode.as_ref());
    assert!(
        before.contains("00006000-00007000"),
        "打开时就读到目标进程的区间，实际 {before:?}"
    );

    PROCESS_TABLE.with_process(proc.pid, |p| {
        let fresh = Box::into_raw(Box::new(MmStruct::new()));
        let old = p.mm.swap(fresh, Ordering::Release);
        // SAFETY: `old` 是上一行换下来的旧 mm，进程侧这一份引用由本测试注销；
        // 钉住者仍持有一份，故此处不会把对象释放掉。
        unsafe { mm_release(old) };
    });

    let after = read_text(inode.as_ref());
    assert!(
        after.contains("00006000-00007000"),
        "同一 fd 在换表后必须仍读打开时那份地址空间，实际 {after:?}"
    );
    assert!(
        !after.contains("已退出") && !after.contains("无用户地址空间"),
        "钉住的地址空间仍然有效，不得退化成说明行，实际 {after:?}"
    );
}

/// PF-12d：`maps` 的文档长度不受单次读上限约束，分块读取必须整份可达。
///
/// 判别力来自两条读数：整份文本长度与行数。改动前 `read` 先把全文渲染进
/// `PROCFS_READ_MAX = 64 KiB` 的 scratch 再按 `offset` 切片，第 64 KiB 之后
/// 的映射行与「offset 落在 64 KiB 之后」的读都拿不到 —— 这条用例会读到截断
/// 标记、行数少于 1600、末尾大偏移读回 0，三处同时红。
#[test]
fn maps_document_beyond_read_cap_is_fully_reachable() {
    const ROWS: usize = 1600;
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_vma_count("pf12d-big-maps", ROWS);
    let inode = open(&fs, &format!("{}/maps", proc.pid));

    // 4096 字节一块顺序读完：这是「用户按页读整个文件」的真实形态。
    let text = read_text(inode.as_ref());
    assert!(
        text.len() > 64 * 1024,
        "本用例必须超过改动前的 64 KiB 上限才有判别力，实际 {} 字节",
        text.len()
    );
    assert!(
        !text.contains("# 截断"),
        "流式渲染不该再出现截断标记，实际末尾 {:?}",
        text.chars().rev().take(120).collect::<String>()
    );
    assert_eq!(
        text.lines().count(),
        ROWS + 1,
        "行数应为表头 + {ROWS} 条映射"
    );

    // 大偏移 + 小缓冲：改动前 `offset >= PROCFS_READ_MAX` 直接返回 0。
    let mut buf = [0u8; 128];
    let n = inode.read(70_000, &mut buf, 0).expect("大偏移读取应成功");
    assert!(n == 128, "缓冲足够时应写满 128 字节，实际 {n}");
    assert_eq!(
        &buf[..n],
        text.as_bytes()
            .get(70_000..70_000 + n)
            .expect("全文对应区间应存在"),
        "大偏移读到的字节必须逐字节等于全文对应位置"
    );

    // 偏移与分块无关：同一个 offset 无论前面怎么读，返回的字节都一样。
    let mut again = [0u8; 128];
    let m = inode.read(70_000, &mut again, 0).expect("重复读取应成功");
    assert_eq!(n, m, "同一 offset 两次读长度不一致");
    assert!(buf[..n] == again[..m], "同一 offset 两次读内容不一致");
}
