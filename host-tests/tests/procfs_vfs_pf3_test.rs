//! procfs VFS 进程条目与生命周期测试（PF-3）
//!
//! 用真实 `Process` + 全局 `PROCESS_TABLE` 验证：`/proc/<pid>` 按进程表
//! 动态出现、退出后消失；`status/cmdline/stat/fd` 通过 VFS 可读；旧 fd
//! 在进程被回收后返回 `NoSuchProcess`。权限门（PF-4）不在本文件。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{
    FileSystem, Inode, KernelError, SubjectId, VfsFileType, VfsOpenFlags,
};
use edgine::kernel::privileged::proc::ProcessState;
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

    fn with<R>(&self, f: impl FnOnce(&Process) -> R) -> R {
        let ptr = PROCESS_TABLE.get(self.pid).expect("测试进程应在表中");
        // SAFETY: PROCESS_TABLE.get() 返回有效指针, 测试期间进程不会被释放
        let proc = unsafe { &*ptr };
        f(proc)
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
        assert!(out.len() <= 64 * 1024, "单节点读取超过 64 KiB 上限");
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn dir_names(fs: &ProcFs, path: &str) -> Vec<String> {
    let inode = open(fs, path);
    assert!(inode.is_dir());
    let mut names = Vec::new();
    let mut offset = 0u64;
    loop {
        let (name, _, _, next) = inode.readdir(offset).expect("目录枚举应成功");
        if next == 0 {
            break;
        }
        names.push(name);
        offset = next;
        assert!(names.len() <= 32, "目录游标不得死循环");
    }
    names
}

fn pid_node_id(pid: u32, sub: u8) -> u32 {
    0x8000_0000 | (pid << 4) | u32::from(sub)
}

#[test]
fn pid_directory_and_children_are_generated_from_process_table() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf3-proc");
    proc.with(|p| {
        p.state
            .store(ProcessState::Blocked as u32, Ordering::SeqCst);
        p.pwm.store(0xDEAD_BEEF, Ordering::SeqCst);
    });

    let pid = proc.pid;
    let pid_name = pid.to_string();

    let root_names = dir_names(&fs, "/");
    assert!(
        root_names.contains(&pid_name),
        "根目录应动态列出 PID {pid}，实际 {root_names:?}"
    );

    let pid_dir = open(&fs, &pid_name);
    assert!(pid_dir.is_dir());
    assert_eq!(pid_dir.node_id(), pid_node_id(pid, 0));

    let children = dir_names(&fs, &pid_name);
    // PF-12 追加 `maps`：顺序即 `PID_SUB_*` 编号，新增子项必须追加在末尾，
    // 否则既有节点的 `node_id` 会整体平移（那是 ABI 变化，不是加功能）。
    assert_eq!(
        children,
        vec!["status", "cmdline", "stat", "fd", "comm", "limits", "maps"]
    );

    let status = open(&fs, &format!("{pid}/status"));
    assert_eq!(status.node_id(), pid_node_id(pid, 1));
    let status_text = read_text(status.as_ref());
    assert!(status_text.contains("Name:\tpf3-proc"), "{status_text}");
    assert!(
        status_text.contains(&format!("Pid:\t{pid}")),
        "{status_text}"
    );

    // PF-7: /proc/<pid>/comm 读当前 comm + '\n'，节点号 5 段.
    let comm = open(&fs, &format!("{pid}/comm"));
    assert_eq!(comm.node_id(), pid_node_id(pid, 5));
    assert_eq!(read_text(comm.as_ref()), "pf3-proc\n");
    assert!(
        status_text.contains("State:\tS (sleeping)"),
        "State 应来自 ProcessState::Blocked，而不是固定 R: {status_text}"
    );
    assert!(
        !status_text.contains("Uid:\t0\t0\t0\t0"),
        "未登记主体的 Uid 不应继续伪装成四个 0: {status_text}"
    );

    let cmdline = read_text(open(&fs, &format!("{pid}/cmdline")).as_ref());
    assert!(cmdline.starts_with("pf3-proc"), "{cmdline:?}");

    let stat_text = read_text(open(&fs, &format!("{pid}/stat")).as_ref());
    assert!(
        stat_text.starts_with(&format!("{pid} (pf3-proc) S ")),
        "{stat_text}"
    );

    // `readdir` 必须给出 sub 节点号；`/fd` 仍是只读文件而非目录。
    let (_, file_type, fd_id, next) = pid_dir.readdir(3).unwrap();
    assert_eq!(file_type, VfsFileType::File);
    assert_eq!(fd_id, pid_node_id(pid, 4));
    assert_eq!(next, 4);
}

#[test]
fn resolve_and_pread_accept_dynamic_pid_nodes() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf3-resolve");

    let pid_path = proc.pid.to_string();
    let status_id = pid_node_id(proc.pid, 1);
    assert_eq!(
        fs.fs_resolve_path(&pid_path),
        Some(pid_node_id(proc.pid, 0))
    );
    assert_eq!(
        fs.fs_resolve_path(&format!("{pid_path}/status")),
        Some(status_id)
    );

    let inode = fs
        .fs_resolve_inode(status_id, 0)
        .expect("动态 status inode 应可还原");
    let text = read_text(inode.as_ref());
    assert!(text.contains("Name:\tpf3-resolve"), "{text}");

    // `sub=0` 是 PID 目录本身，必须与文件子项一样能从节点号还原；
    // 否则 `fs_resolve_path` 返回的目录节点号无法再打开。
    assert!(
        fs.fs_resolve_inode(pid_node_id(proc.pid, 0), 0).is_some(),
        "动态 PID 目录 inode 应可还原"
    );

    let mut buf = [0u8; 64];
    let n = fs
        .fs_pread_inode(status_id, 0, &mut buf, SubjectId::new(0))
        .expect("动态节点 pread 应成功");
    assert!(n > 0);
}

#[test]
fn process_exit_removes_pid_and_stales_old_fds() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let (pid, pid_name, stale_dir, stale_status) = {
        let proc = TestProc::new("pf3-exit");
        let pid = proc.pid;
        let pid_name = pid.to_string();
        let stale_dir = open(&fs, &pid_name);
        let stale_status = open(&fs, &format!("{pid}/status"));
        (pid, pid_name, stale_dir, stale_status)
    };

    assert!(
        !dir_names(&fs, "/").contains(&pid_name),
        "退出后根目录不应再列出 PID {pid}"
    );
    assert_eq!(
        fs.fs_open(&pid_name, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
            .err(),
        Some(KernelError::FileNotFound)
    );

    let mut buf = [0u8; 64];
    assert_eq!(
        stale_status.read(0, &mut buf, 0).unwrap_err(),
        KernelError::NoSuchProcess,
        "旧 status fd 不得读取已退出的进程"
    );
    assert_eq!(
        stale_dir.readdir(0).unwrap_err(),
        KernelError::NoSuchProcess,
        "旧目录 fd 不得继续枚举已退出的进程"
    );
}
