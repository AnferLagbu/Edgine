//! procfs 退出后 maps 读面测试（PF-15）
//!
//! PF-12c 的 `PinnedMm` 让 `MmStruct` 与 VMA 容器在目标被回收后存活到 fd 关闭，
//! 但 `ProcfsInode::read` 入口的 `ensure_alive()` 与 PF-13 的按「目标当前 pwm」
//! 重判把这条能力堵死了：目标一从进程表消失，同一个已打开的 `maps` 句柄读回
//! `NoSuchProcess`。
//!
//! 本文件钉住 PF-15 的甲案口径：已打开的 `maps` fd 是自足的最后一眼 —— 目标
//! 回收后仍读打开时钉住的那份 VMA 列表；权限按打开时随 `PinnedMm` 捕获的目标
//! 主体重判（同主体或系统特权级）；回收后**新** open 仍失败；其它子项与
//! 非 `maps` 路径不受影响；zombie 窗口的新 open 照旧可读。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, KernelError, SubjectId, VfsOpenFlags};
use edgine::kernel::privileged::mm::{MmStruct, PageFlags, Vma, VmaType};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

/// 宿主进程句柄：构造 + 插入全局 `PROCESS_TABLE`，未显式回收时 Drop 回收.
struct TestProc {
    pid: u32,
    live: bool,
}

impl TestProc {
    fn with_mm(name: &str, pwm: u64, start: u64, end: u64) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        proc.pwm.store(pwm, Ordering::SeqCst);
        let mm = Box::new(MmStruct::new());
        mm.vmas.lock().push(Vma::new(
            usize::try_from(start).expect("区间起点溢出"),
            usize::try_from(end).expect("区间终点溢出"),
            PageFlags::PRESENT,
            VmaType::Anonymous,
        ));
        proc.mm.store(Box::into_raw(mm), Ordering::Release);
        assert!(PROCESS_TABLE.insert(Box::into_raw(proc)), "进程插入失败");
        Self { pid, live: true }
    }

    /// 模拟父进程 `wait4` 收割：从进程表摘除并释放 `Process` 与进程侧 mm 引用.
    fn reap(mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
        self.live = false;
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        if self.live {
            PROCESS_TABLE.remove_and_free(self.pid);
        }
    }
}

fn open(
    fs: &ProcFs,
    path: &str,
    subject: SubjectId,
) -> Result<std::sync::Arc<dyn Inode>, KernelError> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), subject)
}

fn read_text(inode: &dyn Inode, pwm: u64) -> Result<String, KernelError> {
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut buf = [0u8; 4096];
        let n = inode.read(offset, &mut buf, pwm)?;
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        offset += n as u64;
    }
    let text = String::from_utf8(out).map_err(|_| KernelError::InvalidArgument)?;
    Ok(text)
}

/// 目标被回收后，同一个已打开的 `maps` 句柄仍读得到打开时钉住的最后一份映射.
///
/// 改动前（PF-14 口径）这里读回 `NoSuchProcess`：`read` 入口的 `ensure_alive`
/// 先拦下，PF-12c 的 pin 根本没有机会被用上。
#[test]
fn pinned_maps_reads_last_snapshot_after_target_reaped() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_mm("pf15-last-glance", 0x1234, 0x6000, 0x7000);
    let pid = proc.pid;

    let inode =
        open(&fs, &format!("{pid}/maps"), SubjectId::new(0x1234)).expect("同主体应能打开 maps");
    let before = read_text(inode.as_ref(), 0x1234).expect("回收前读取应成功");
    assert!(
        before.contains("00006000-00007000"),
        "打开时就应读到目标区间，实际 {before:?}"
    );

    proc.reap();

    let after = read_text(inode.as_ref(), 0x1234).expect("回收后已打开的 maps fd 仍应可读");
    assert!(
        after.contains("00006000-00007000"),
        "回收后必须仍读得到打开时钉住的映射，实际 {after:?}"
    );
    assert!(
        !after.contains("已退出") && !after.contains("无用户地址空间"),
        "钉住的地址空间仍有效，不得退化成三态说明行，实际 {after:?}"
    );
    assert_eq!(
        open(&fs, &format!("{pid}/maps"), SubjectId::new(0)).err(),
        Some(KernelError::FileNotFound),
        "回收后新 open 必须失败：旧地址空间不随路径复活"
    );
}

/// 目标被回收后，权限按打开时捕获的目标主体重判：同主体与系统特权级放行，
/// 异主体一律 EPERM；打开时目标未登记（`pwm == 0`）仍只有特权级可读.
#[test]
fn pinned_maps_after_reap_rechecks_against_captured_subject() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_mm("pf15-captured-pwm", 0x1234, 0x6000, 0x7000);
    let pid = proc.pid;
    let inode =
        open(&fs, &format!("{pid}/maps"), SubjectId::new(0x1234)).expect("同主体应能打开 maps");
    proc.reap();

    assert!(
        read_text(inode.as_ref(), 0x1234).is_ok(),
        "回收后同主体（捕获的 pwm）必须放行"
    );
    assert_eq!(
        read_text(inode.as_ref(), 0x5678).err(),
        Some(KernelError::PermissionDenied),
        "回收后异主体读同一个 maps 句柄必须 EPERM"
    );
    assert!(
        read_text(inode.as_ref(), 0).is_ok(),
        "回收后系统特权级仍放行"
    );

    // 打开时目标主体未登记：捕获的 pwm 为 0，非特权读者即使 pwm 也是 0 之外
    // 的任何值都必须被拒（不回落全员可读）。
    let unregistered = TestProc::with_mm("pf15-zero-pwm", 0, 0x8000, 0x9000);
    let zero_pid = unregistered.pid;
    let zero_inode = open(&fs, &format!("{zero_pid}/maps"), SubjectId::new(0))
        .expect("特权主体应能打开未登记目标的 maps");
    unregistered.reap();
    assert_eq!(
        read_text(zero_inode.as_ref(), 0x7777).err(),
        Some(KernelError::PermissionDenied),
        "捕获的主体为 0 时非特权读者必须被拒"
    );
    assert!(
        read_text(zero_inode.as_ref(), 0).is_ok(),
        "捕获的主体为 0 时系统特权级仍放行"
    );
}

/// zombie 窗口（进程仍在表里、未收割）的新 open 照旧可读，这是刻意保留的调试窗口.
#[test]
fn zombie_window_new_open_still_reads_maps() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_mm("pf15-zombie", 0x1234, 0xa000, 0xb000);
    let pid = proc.pid;
    PROCESS_TABLE.with_process(pid, Process::mark_zombie);

    let inode = open(&fs, &format!("{pid}/maps"), SubjectId::new(0x1234))
        .expect("zombie 窗口的新 open 应照旧成功");
    let text = read_text(inode.as_ref(), 0x1234).expect("zombie 窗口读 maps 应成功");
    assert!(
        text.contains("0000a000-0000b000"),
        "zombie 窗口仍应读到映射，实际 {text:?}"
    );

    proc.reap();
    assert!(
        read_text(inode.as_ref(), 0x1234).is_ok(),
        "收割后同一个 fd 仍可读最后一眼"
    );
}

/// 其它子项不享受 PF-15 的放宽：已打开的 `status` 在目标回收后仍报 `NoSuchProcess`.
#[test]
fn non_maps_fd_still_fails_after_reap() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc = TestProc::with_mm("pf15-status", 0x1234, 0x6000, 0x7000);
    let pid = proc.pid;

    let inode =
        open(&fs, &format!("{pid}/status"), SubjectId::new(0x1234)).expect("同主体应能打开 status");
    assert!(
        read_text(inode.as_ref(), 0x1234).is_ok(),
        "回收前 status 应可读"
    );

    proc.reap();

    assert_eq!(
        read_text(inode.as_ref(), 0x1234).err(),
        Some(KernelError::NoSuchProcess),
        "非 maps 子项回收后仍必须 NoSuchProcess"
    );
}
