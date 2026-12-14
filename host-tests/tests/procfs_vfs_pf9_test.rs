//! procfs VFS 读覆盖扩展测试（PF-9）
//!
//! 覆盖 `/proc/self` 符号链接的静态形状，以及 `/proc/<pid>/limits`
//! 从目标进程真实 `RlimitTable` 渲染的字段。`readlink` 的当前 PID 解析
//! 在双架构 QEMU 探针里做端到端验证，host 侧只钉链接类型与节点号。

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, SubjectId, VfsFileType, VfsOpenFlags};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

/// 宿主进程句柄：构造 + 插入全局 `PROCESS_TABLE`, Drop 时回收.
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
fn procfs_self_is_a_symlink_with_fixed_node_id() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let link = open(&fs, "self");
    assert_eq!(link.node_id(), 35, "/proc/self 固定节点号");
    assert!(!link.is_dir(), "/proc/self 不是目录");
    let stat = link.stat(0).expect("self stat 应成功");
    assert_eq!(stat.mode, 0o120_777, "self 应为 0777 符号链接");
    assert_eq!(stat.file_type, VfsFileType::Symlink.as_u8());
}

#[test]
fn pid_limits_renders_real_rlimit_table_and_lists_in_directory() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf9-limits");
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
        names.iter().any(|name| name == "limits"),
        "PID 目录应列出 limits，实际 {names:?}"
    );

    let text = read_text(open(&fs, &format!("{pid_name}/limits")).as_ref());
    assert!(
        text.starts_with(
            "Limit                     Soft Limit           Hard Limit           Units\n"
        ),
        "limits 表头不符: {text:?}"
    );
    let nofile = text
        .lines()
        .find(|line| line.starts_with("Max open files"))
        .expect("缺少 NOFILE 行");
    assert_eq!(
        nofile.split_whitespace().collect::<Vec<_>>(),
        ["Max", "open", "files", "32", "unlimited", "files"],
        "NOFILE 软限制应来自默认表: {nofile:?}"
    );
    let stack = text
        .lines()
        .find(|line| line.starts_with("Max stack size"))
        .expect("缺少 STACK 行");
    assert_eq!(
        stack.split_whitespace().collect::<Vec<_>>(),
        ["Max", "stack", "size", "8388608", "unlimited", "bytes"],
        "STACK 软限制应来自默认表: {stack:?}"
    );
    assert!(
        text.lines()
            .any(|line| line.starts_with("Max processes             ")),
        "缺少 NPROC 行: {text:?}"
    );
}
