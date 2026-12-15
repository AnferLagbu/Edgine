//! procfs VFS 适配层集成测试（PF-12）
//!
//! 覆盖 `/proc/<pid>/maps` 的接线与边界：PID 目录必须列出 `maps`、节点号按
//! 动态高位编码取 `sub = 7`、只读 0444，以及**非当前进程**读取时返回一行显式
//! 说明而不是空表（空表会被读成「该进程没有映射」，那是假读数）。
//!
//! 当前进程的真实渲染留给 `init-test` 的 `/proc/self/maps` 探针 —— host 侧没有
//! 当前 mm，`vma_snapshot_current()` 在宿主环境里没有意义。

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, SubjectId, VfsOpenFlags};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

/// 宿主进程句柄：构造 + 插入全局 `PROCESS_TABLE`，Drop 时回收.
struct TestProc {
    pid: u32,
}

impl TestProc {
    fn new(name: &str) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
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
fn maps_for_other_pid_reports_scope_instead_of_empty_table() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf12-scope");
    let text = read_text(open(&fs, &format!("{}/maps", proc.pid)).as_ref());
    assert!(
        text.contains("仅采集当前进程 (PF-12)"),
        "非当前进程应给出显式范围说明，实际 {text:?}"
    );
    assert!(
        text.contains("PF-12b"),
        "范围说明应指向跨进程 mm 的下一批，实际 {text:?}"
    );
    assert!(
        !text.starts_with("0000"),
        "非当前进程不得输出伪造的映射行，实际 {text:?}"
    );
}
