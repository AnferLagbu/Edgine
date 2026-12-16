//! procfs 动态节点号往返测试（PF-14）
//!
//! `fs_resolve_path` 与 `fs_resolve_inode` 是同一套动态节点号编码的两个方向：
//! 前者把 `/proc/<pid>/<name>` 编成 `0x8000_0000 | (pid << 4) | sub`，后者经
//! `decode_pid_node_id` 还原。两半的边界必须一致 —— PF-12 加 `maps`（`sub=7`）
//! 时反向边界仍停在 `6`，于是 `maps` 的节点号还原返回 `None`（fail-closed，
//! 不是门绕过，但按号访问这条路不通）。
//!
//! 本文件是**表驱动形状锁**：条目名从 PID 目录的真实 `readdir` 读取，不手抄
//! 清单 —— 新增子项自动进入这张表，`decode` 边界与子项表再漂移就会红。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, SubjectId, VfsOpenFlags};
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
        proc.pwm.store(0, Ordering::SeqCst);
        assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "进程插入失败");
        Self { pid }
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
    }
}

/// 特权主体（pwm = 0）看到的 PID 目录条目名（含 `fd`），按 readdir 顺序。
fn list_pid_entries(fs: &ProcFs, pid: u32) -> Vec<String> {
    let dir = fs
        .fs_open(
            &pid.to_string(),
            VfsOpenFlags::RDONLY.bits(),
            SubjectId::new(0),
        )
        .expect("PID 目录应可打开");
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
    names
}

/// 子项表里的每一个名字，路径解析出的节点号都必须能被 `fs_resolve_inode` 还原.
///
/// 修复前（`decode` 边界 = 6）：`maps` 一项红 —— `fs_resolve_path` 给出
/// `0x8000_0000 | pid<<4 | 7`，`fs_resolve_inode` 返回 `None`。
#[test]
fn every_pid_entry_round_trips_path_to_inode_id() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok(), "首次挂载应成功");
    let proc = TestProc::new("pf14-roundtrip");
    let pid = proc.pid;

    // 目录本身（`sub = 0`）也走同一条编码，必须能还原。
    let dir_id = fs
        .fs_resolve_path(&pid.to_string())
        .expect("PID 目录路径应能解析出节点号");
    assert!(
        fs.fs_resolve_inode(dir_id, 0).is_some(),
        "PID 目录节点号 {dir_id:#x} 应能由 fs_resolve_inode 还原"
    );

    let names = list_pid_entries(&fs, pid);
    assert_eq!(names.len(), 7, "PID 目录应列出七个子项: {names:?}");

    for (idx, name) in names.iter().enumerate() {
        let path = format!("{pid}/{name}");
        let sub = u8::try_from(idx + 1).expect("子项编号应能放进 u8");
        let expected = 0x8000_0000 | (pid << 4) | u32::from(sub);
        let id = fs
            .fs_resolve_path(&path)
            .unwrap_or_else(|| panic!("{path}: 路径应能解析出节点号"));
        assert_eq!(
            id, expected,
            "{path}: 路径解析出的节点号应与 readdir 顺序对应的 sub={sub} 一致"
        );
        let inode = fs.fs_resolve_inode(id, 0).unwrap_or_else(|| {
            panic!("{path}: 路径解析出的节点号 {id:#x} 必须能由 fs_resolve_inode 还原")
        });
        assert_eq!(
            inode.node_id(),
            id,
            "{path}: 往返后的节点号必须与原节点号一致"
        );
        let mut buf = [0u8; 64];
        assert!(
            fs.fs_pread_inode(id, 0, &mut buf, SubjectId::new(0))
                .is_ok(),
            "{path}: 按节点号 pread 应成功"
        );
    }
}
