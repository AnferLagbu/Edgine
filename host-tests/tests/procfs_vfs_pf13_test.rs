//! procfs 统一访问判据测试（PF-13）
//!
//! PF-4 是按「这条会不会泄露」逐项权衡：只把 `cmdline` / `fd` 上了门，`status` /
//! `stat` / `comm` / `limits` / `maps` 谁都能读。结果是同一个 `/proc/<pid>` 目录
//! 下不同文件不同门，而 `maps` 恰恰是泄露面最大的一个（直接给出目标的地址空间
//! 布局，等于把 ASLR 的收益抹掉）。
//!
//! 本文件把「整个 `/proc/<pid>/*` 一套门」钉成矩阵：七个子项 × 三类主体
//! （异主体 / 同主体 / 系统特权级），外加两条容易漏的形态——目标进程主体未登记
//! （`pwm == 0`）、以及「特权主体开的句柄被异主体拿去读」（句柄换主体必须重新
//! 判，不能只判 open 一次）。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, KernelError, SubjectId, VfsOpenFlags};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

/// PID 目录下的全部子项（顺序即 `sub` 编号）
const SUBS: [&str; 7] = ["status", "cmdline", "stat", "fd", "comm", "limits", "maps"];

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

fn open(
    fs: &ProcFs,
    path: &str,
    subject: SubjectId,
) -> Result<std::sync::Arc<dyn Inode>, KernelError> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), subject)
}

/// 七个子项对三类主体必须给出同一套结论：异主体 EPERM，同主体与特权主体放行.
///
/// 矩阵形态是本用例的全部价值：PF-13 之前 `cmdline` / `fd` 拒、其余五项放行，
/// 任意一项漏改都会被这张表抓出来（改之前 `status` / `stat` / `comm` /
/// `limits` / `maps` 五条都会红）。
#[test]
fn every_pid_entry_shares_one_predicate() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf13-matrix", 0x1234);
    let pid = proc.pid;

    let foreign = SubjectId::new(0x4321);
    let same = SubjectId::new(0x1234);
    let privileged = SubjectId::new(0);

    for sub in SUBS {
        let path = format!("{pid}/{sub}");
        assert_eq!(
            open(&fs, &path, foreign).err(),
            Some(KernelError::PermissionDenied),
            "{sub}：异主体必须 EPERM"
        );
        assert!(
            open(&fs, &path, same).is_ok(),
            "{sub}：同主体必须放行（自己读自己）"
        );
        assert!(
            open(&fs, &path, privileged).is_ok(),
            "{sub}：系统特权级必须放行"
        );
    }
}

/// 目标进程主体未登记（`pwm == 0`）时只有特权主体能读.
///
/// 这条是「不回落全员可读」的判据：若把「双方主体相等」当成放行条件而不排除
/// `0`，所有未登记主体会互相读到对方 —— 那等于没有门。
#[test]
fn unregistered_target_is_visible_only_to_privileged() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf13-nopwm", 0);
    let pid = proc.pid;

    assert_eq!(
        open(&fs, &format!("{pid}/status"), SubjectId::new(0x7777)).err(),
        Some(KernelError::PermissionDenied),
        "目标是未登记主体时，任意非 0 主体都必须被拒"
    );
    assert!(
        open(&fs, &format!("{pid}/status"), SubjectId::new(0)).is_ok(),
        "系统特权级仍可读"
    );
}

/// 特权主体打开、异主体拿去读：读侧必须重新判，不能只判 open 一次.
///
/// 这正是 fd 传递（把句柄交给别的进程）时的路径 —— `Inode::read` 收到的
/// `pwm` 是**发起本次读**的主体，不是开句柄的那个。
#[test]
fn read_rechecks_subject_not_only_open() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf13-handoff", 0x8888);

    let inode =
        open(&fs, &format!("{}/maps", proc.pid), SubjectId::new(0)).expect("特权主体应能打开 maps");
    let mut buf = [0u8; 128];
    assert_eq!(
        inode.read(0, &mut buf, 0x9999).unwrap_err(),
        KernelError::PermissionDenied,
        "异主体读特权主体开的 maps 句柄必须 EPERM（maps 是 ASLR 泄露面）"
    );
    assert!(
        inode.read(0, &mut buf, 0x8888).unwrap() > 0,
        "同主体读同一句柄应成功"
    );
}

/// 列表口径不变：异主体仍能看到全部条目名（`fd` 除外），名字不是内容.
///
/// 若哪天把「列表」也收紧成空目录，这条会红 —— 那会让 `ls /proc/<pid>` 变成
/// 空目录，读者会误判「这个进程什么都没有」，比 EPERM 更糟。
#[test]
fn directory_listing_stays_open_while_content_is_gated() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::new("pf13-list", 0x1111);
    let pid_name = proc.pid.to_string();

    let dir = open(&fs, &pid_name, SubjectId::new(0x2222)).expect("目录本身可枚举");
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
    assert_eq!(
        names,
        vec!["status", "cmdline", "stat", "comm", "limits", "maps"],
        "无权主体应看不到 fd，其余名字照列"
    );
    assert!(
        open(&fs, &pid_name, SubjectId::new(0x2222)).is_ok(),
        "PID 目录节点本身不是 PID 文件，不受内容门约束"
    );
}
