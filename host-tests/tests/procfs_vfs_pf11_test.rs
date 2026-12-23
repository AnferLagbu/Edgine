//! procfs VFS 适配层集成测试（PF-11）
//!
//! 覆盖 `/proc/cmdline`：节点身份、只读权限、未捕获时的显式说明，以及引导层发布
//! 原文后的逐字节输出。`cmdline` 是进程级单写全局 (启动期写一次)，因此本文件只保留
//! 一个串行用例：先在未写入状态读一次，再发布快照后读第二次，两次都在同一用例内。

use std::sync::Arc;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{FileSystem, Inode, SubjectId, VfsFileType, VfsOpenFlags};
use edgine::kernel::privileged::boot::cmdline::{self, BootCmdline};

/// 以只读方式打开节点
fn open(fs: &ProcFs, path: &str) -> Arc<dyn Inode> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .expect("只读打开应成功")
}

/// 按 offset 连续读取到文件末尾
fn read_text(fs: &ProcFs, path: &str) -> String {
    let inode = open(fs, path);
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

#[test]
fn procfs_cmdline_reports_capture_state_and_real_bytes() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let inode = open(&fs, "cmdline");
    assert_eq!(inode.node_id(), 37);
    assert!(!inode.is_dir());
    let stat = inode.stat(0).unwrap();
    assert_eq!(stat.mode, 0o100_444);
    assert_eq!(stat.file_type, VfsFileType::File.as_u8());
    assert_eq!(stat.size, 0, "动态内容不伪造长度");

    // 引导层尚未发布命令行: 必须显式说明未捕获, 不能输出空文件冒充"空命令行".
    assert_eq!(cmdline::get(), None, "本用例必须从未捕获状态开始");
    assert_eq!(
        read_text(&fs, "cmdline"),
        "# boot cmdline not captured by loader\n"
    );

    // 发布引导器原文后按字节输出, 行尾补换行 (Linux 语义).
    let raw = b"console=ttyS0 rdinit=/opt/edgine-test/bin/init-test quiet";
    cmdline::set(&BootCmdline::from_bytes(raw));
    assert_eq!(
        read_text(&fs, "cmdline"),
        "console=ttyS0 rdinit=/opt/edgine-test/bin/init-test quiet\n"
    );
}
