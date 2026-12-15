//! procfs VFS 权限门与只读边界测试（PF-4）
//!
//! 用真实 `Process` + 全局 `PROCESS_TABLE` 验证：`cmdline` / `fd` 只允许
//! 同主体或系统特权主体读取；无权主体枚举 PID 目录时看不到 `fd`；经
//! inode 号还原的目录按失败关闭处理；`stat` 的 uid/gid 按目标进程主体
//! 解析；元数据修改统一返回 `PermissionDenied`（EPERM）。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{
    FileSystem, Inode, KernelError, SubjectId, VfsOpenFlags, subject,
};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

/// 宿主进程句柄：构造 + 插入全局 `PROCESS_TABLE`, Drop 时回收.
struct TestProc {
    pid: u32,
}

impl TestProc {
    fn new(name: &str, pwm: u64) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        proc.pwm.store(pwm, Ordering::SeqCst);
        assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "进程插入失败");
        Self { pid }
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
    }
}

fn pid_node_id(pid: u32, sub: u8) -> u32 {
    0x8000_0000 | (pid << 4) | u32::from(sub)
}

fn open(
    fs: &ProcFs,
    path: &str,
    subject: SubjectId,
) -> Result<std::sync::Arc<dyn Inode>, KernelError> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), subject)
}

fn dir_names(fs: &ProcFs, path: &str, subject: SubjectId) -> Vec<String> {
    let inode = open(fs, path, subject).expect("目录只读打开应成功");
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

#[test]
fn sensitive_entries_require_same_subject_or_privilege() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf4-proc", 0x1111);
    let pid = proc.pid;

    let foreign = SubjectId::new(0x2222);
    let same = SubjectId::new(0x1111);
    let privileged = SubjectId::new(0);

    assert_eq!(
        open(&fs, &format!("{pid}/cmdline"), foreign)
            .err()
            .expect("异主体不得打开 cmdline"),
        KernelError::PermissionDenied
    );
    assert_eq!(
        open(&fs, &format!("{pid}/fd"), foreign)
            .err()
            .expect("异主体不得打开 fd"),
        KernelError::PermissionDenied
    );

    // PF-13 起整目录一套门：非敏感条目的「例外」不存在了，异主体读
    // `status` / `stat` / `comm` 同样 EPERM（本用例一并钉住这次收紧）.
    assert_eq!(
        open(&fs, &format!("{pid}/status"), foreign)
            .err()
            .expect("异主体不得打开 status"),
        KernelError::PermissionDenied
    );
    assert_eq!(
        open(&fs, &format!("{pid}/stat"), foreign)
            .err()
            .expect("异主体不得打开 stat"),
        KernelError::PermissionDenied
    );
    assert_eq!(
        open(&fs, &format!("{pid}/comm"), foreign)
            .err()
            .expect("异主体不得打开 comm"),
        KernelError::PermissionDenied
    );

    // 同主体与系统特权主体放行。
    assert!(open(&fs, &format!("{pid}/cmdline"), same).is_ok());
    assert!(open(&fs, &format!("{pid}/fd"), privileged).is_ok());
    assert!(
        open(&fs, &format!("{pid}/status"), same).is_ok(),
        "同主体读自己的 status 不受门约束"
    );
}

#[test]
fn pid_dir_hides_fd_for_foreign_subject() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf4-dir", 0x3333);
    let pid_name = proc.pid.to_string();

    let foreign = dir_names(&fs, &pid_name, SubjectId::new(0x4444));
    assert_eq!(
        foreign,
        vec!["status", "cmdline", "stat", "comm", "limits", "maps"],
        "无权主体不应看到 fd，但 comm / limits / maps 仍应列出"
    );

    let same = dir_names(&fs, &pid_name, SubjectId::new(0x3333));
    assert_eq!(
        same,
        vec!["status", "cmdline", "stat", "fd", "comm", "limits", "maps"]
    );

    // 经 inode 号还原的目录拿不到打开主体，必须失败关闭而不是默认放行。
    let restored = fs
        .fs_resolve_inode(pid_node_id(proc.pid, 0), 0)
        .expect("目录 inode 应可还原");
    let mut names = Vec::new();
    let mut offset = 0u64;
    loop {
        let (name, _, _, next) = restored.readdir(offset).expect("目录枚举应成功");
        if next == 0 {
            break;
        }
        names.push(name);
        offset = next;
    }
    assert_eq!(
        names,
        vec!["status", "cmdline", "stat", "comm", "limits", "maps"]
    );
}

#[test]
fn stat_uses_target_subject_for_dynamic_nodes() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let pwm = 0xDEAD_BEEF;
    let proc = TestProc::new("pf4-stat", pwm);
    let pid_name = proc.pid.to_string();

    let stat = fs
        .fs_stat(&pid_name, SubjectId::new(0x5555))
        .expect("PID 目录 stat 应成功");
    assert_eq!(stat.owner_pwm, pwm, "动态节点 owner 应为目标进程主体");
    assert_eq!(stat.group_pwm, pwm);
    assert_eq!(stat.uid, subject::uid_of(SubjectId::new(pwm)));
    assert_eq!(stat.gid, subject::gid_of(SubjectId::new(pwm)));

    let static_stat = fs
        .fs_stat("version", SubjectId::new(0x5555))
        .expect("静态节点 stat 应成功");
    assert_eq!(static_stat.owner_pwm, 0, "静态节点归内核所有");
    assert_eq!(static_stat.uid, 0);
    assert_eq!(static_stat.gid, 0);
}

#[test]
fn pread_inode_enforces_sensitivity_and_metadata_is_read_only() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf4-pread", 0x6666);
    let cmdline_id = pid_node_id(proc.pid, 2);
    let status_id = pid_node_id(proc.pid, 1);

    let mut buf = [0u8; 64];
    assert_eq!(
        fs.fs_pread_inode(cmdline_id, 0, &mut buf, SubjectId::new(0x7777))
            .unwrap_err(),
        KernelError::PermissionDenied,
        "按 inode 直接 pread 也必须过主体校验"
    );
    assert!(
        fs.fs_pread_inode(cmdline_id, 0, &mut buf, SubjectId::new(0x6666))
            .unwrap()
            > 0
    );
    assert_eq!(
        fs.fs_pread_inode(status_id, 0, &mut buf, SubjectId::new(0x7777))
            .unwrap_err(),
        KernelError::PermissionDenied,
        "status 与 cmdline 同门（PF-13），按 inode 直接 pread 也不放行"
    );
    assert!(
        fs.fs_pread_inode(status_id, 0, &mut buf, SubjectId::new(0x6666))
            .unwrap()
            > 0,
        "同主体按 inode pread 自己的 status 应成功"
    );

    let inode = open(&fs, &format!("{}/status", proc.pid), SubjectId::new(0)).unwrap();
    assert_eq!(
        inode.chmod(0o644, 0).unwrap_err(),
        KernelError::PermissionDenied
    );
    assert_eq!(
        inode.chown(1, 1, 0).unwrap_err(),
        KernelError::PermissionDenied
    );
    assert_eq!(
        fs.fs_chmod("version", 0o644, SubjectId::new(0))
            .unwrap_err(),
        KernelError::PermissionDenied
    );
    assert_eq!(
        fs.fs_chown(
            "version",
            SubjectId::new(1),
            SubjectId::new(1),
            SubjectId::new(0)
        )
        .unwrap_err(),
        KernelError::PermissionDenied
    );
}
