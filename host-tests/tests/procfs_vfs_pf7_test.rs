//! procfs 写模型集成测试（PF-7）
//!
//! 覆盖三个真实可写节点：`/proc/<pid>/comm`、
//! `/proc/sys/kernel/hostname`、`/proc/sys/kernel/domainname`。
//! 只读节点仍必须 `EROFS`；UTS 名称的成功写入依赖真实进程上下文，
//! 由 QEMU `init-test` 探针覆盖，本文件钉住节点身份、权限、长度与
//! 跨主体拒绝。

use std::sync::atomic::Ordering;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, KernelError, SubjectId, VfsOpenFlags};
use edgine::kernel::privileged::proc::process::{PROCESS_TABLE, Process};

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

fn mount() -> ProcFs {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    fs
}

fn read_all(inode: &dyn Inode, subject: u64) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let mut buf = [0u8; 256];
        let n = inode.read(offset, &mut buf, subject).expect("读取应成功");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        offset += n as u64;
    }
    out
}

#[test]
fn pf7_writable_nodes_open_and_readonly_nodes_stay_erofs() {
    let fs = mount();

    for path in ["sys/kernel/hostname", "sys/kernel/domainname"] {
        let inode = fs
            .fs_open(
                path,
                VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::TRUNC.bits(),
                SubjectId::new(0),
            )
            .unwrap_or_else(|e| panic!("{path} 应允许写打开（含 O_TRUNC）：{e:?}"));
        let stat = inode.stat(0).unwrap();
        assert_eq!(stat.mode, 0o100_644, "{path} 应为 0644");
        assert_eq!(
            inode.write(0, &[b'x'; 65], 0).unwrap_err(),
            KernelError::InvalidArgument,
            "{path} 去换行后超过 64 字节应 EINVAL"
        );
    }

    // 只读节点与目录的负控制不因 PF-7 放宽.
    let version = fs
        .fs_open("version", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .err()
        .expect("version 只读");
    assert_eq!(version, KernelError::ReadOnlyFilesystem);
    let sys_dir = fs
        .fs_open("sys/kernel", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .err()
        .expect("目录不能以写方式打开");
    assert_eq!(sys_dir, KernelError::IsDirectory);
}

#[test]
fn pf7_comm_write_is_subject_gated_and_roundtrips() {
    let fs = mount();
    let proc = TestProc::new("pf7-before", 0x1234);
    let path = format!("{}/comm", proc.pid);

    let inode = fs
        .fs_open(&path, VfsOpenFlags::WRONLY.bits(), SubjectId::new(0x1234))
        .expect("同主体应能写 comm");
    assert_eq!(inode.stat(0).unwrap().mode, 0o100_644);
    assert_eq!(inode.write(0, b"pf7-after\n", 0x1234).unwrap(), 10);
    assert_eq!(read_all(inode.as_ref(), 0x1234), b"pf7-after\n");

    // Linux 语义：超过 15 字节（含换行）→ EINVAL，先于进程查询.
    assert_eq!(
        inode.write(0, b"abcdefghijklmnop", 0x1234).unwrap_err(),
        KernelError::InvalidArgument
    );

    // 跨主体（未登记主体）写必须 EPERM，不能靠“目标存在”放行。PF-13 起
    // 这条门提前到 `fs_open`：整个 `/proc/<pid>/*` 一套判据，异主体连打开
    // 都拿不到句柄，`write` 侧那道检查成为纵深防线（inode 号还原路径没有
    // open 阶段，仍要靠它）。
    let foreign = fs
        .fs_open(&path, VfsOpenFlags::WRONLY.bits(), SubjectId::new(0x9999))
        .err()
        .expect("异主体不得以写方式打开 comm");
    assert_eq!(foreign, KernelError::PermissionDenied);
}
