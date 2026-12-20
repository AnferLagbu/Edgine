use super::*;
use alloc::vec::Vec;

/// 以只读方式打开测试节点
fn open(fs: &ProcFs, path: &str) -> Arc<dyn Inode> {
    fs.fs_open(path, VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .expect("open 应成功")
}

#[test]
fn mount_then_read_version_with_offset() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok(), "首次挂载应成功");
    assert!(fs.fs_mount("/proc").is_ok(), "重复挂载应幂等");

    let inode = open(&fs, "version");
    assert_eq!(inode.node_id(), 19);
    assert!(!inode.is_dir());

    let mut first = [0u8; 8];
    assert_eq!(inode.read(0, &mut first, 0).unwrap(), 8);
    assert_eq!(&first, b"Edgine v");

    let mut second = [0u8; 8];
    assert_eq!(inode.read(8, &mut second, 0).unwrap(), 8);
    let mut joined = Vec::new();
    joined.extend_from_slice(&first);
    joined.extend_from_slice(&second);
    assert!(
        joined.starts_with(b"Edgine version"),
        "按 offset 切片后应连续"
    );

    let stat = inode.stat(0).unwrap();
    assert_eq!(stat.mode, 0o100_444);
    assert_eq!(stat.file_type, VfsFileType::File.as_u8());
    assert_eq!(stat.node_id, 19);
}

#[test]
fn root_readdir_reports_static_children_once() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let root = open(&fs, "/");
    assert!(root.is_dir());

    let mut names = Vec::new();
    let mut offset = 0u64;
    loop {
        let (name, file_type, node_id, next) = root.readdir(offset).unwrap();
        if next == 0 {
            break;
        }
        names.push((name, file_type, node_id));
        offset = next;
        assert!(names.len() <= 32, "目录游标不得死循环");
    }

    assert!(
        names.len() >= 13,
        "根下应有 2 个目录 + 10 个文件 + self 链接"
    );
    assert_eq!(names[0].0, "sys");
    assert_eq!(names[0].1, VfsFileType::Dir);
    assert_eq!(names[0].2, 2);
    assert_eq!(names[1].0, "fs");
    assert_eq!(names[2].0, "current");
    assert_eq!(names[2].2, 16);
    assert_eq!(names[10].0, "self");
    assert_eq!(names[10].1, VfsFileType::Symlink);
    assert_eq!(names[10].2, PROC_SELF_NODE);
    assert_eq!(names[11].0, "filesystems");
    assert_eq!(names[11].1, VfsFileType::File);
    assert_eq!(names[11].2, PROC_FILESYSTEMS_NODE);
    assert_eq!(names[12].0, "cmdline");
    assert_eq!(names[12].1, VfsFileType::File);
    assert_eq!(names[12].2, PROC_CMDLINE_NODE);
    assert_eq!(
        open(&fs, "self").stat(0).unwrap().mode,
        0o120_777,
        "/proc/self 应暴露符号链接权限"
    );
    for (name, file_type, node_id) in &names[13..] {
        assert!(
            name.parse::<u32>().is_ok(),
            "静态项之后的额外项必须是动态 PID 目录，实际 {name:?}"
        );
        assert_eq!(*file_type, VfsFileType::Dir);
        assert_ne!(node_id & PID_NODE_FLAG, 0, "动态 PID 必须使用高位编码");
    }

    let sys = open(&fs, "sys");
    let (name, file_type, node_id, next) = sys.readdir(0).unwrap();
    assert_eq!(name, "klog");
    assert_eq!(file_type, VfsFileType::Dir);
    assert_eq!(node_id, 4);
    assert_eq!(next, 1, "/sys 下第一个子项是 klog 目录");
}

#[test]
fn read_only_and_error_paths() {
    let fs = ProcFs::new();
    let unopened = fs
        .fs_open("version", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .err()
        .expect("未挂载必须失败");
    assert_eq!(unopened, KernelError::NotInitialized);

    assert!(fs.fs_mount("/proc").is_ok());
    let write_file = fs
        .fs_open("version", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .err()
        .expect("静态文件不可写");
    assert_eq!(write_file, KernelError::ReadOnlyFilesystem);

    let write_dir = fs
        .fs_open("sys", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .err();
    assert!(write_dir.is_none(), "目录只读打开应成功");
    let dir_write = fs
        .fs_open("sys", VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .err()
        .expect("目录不可写");
    assert_eq!(dir_write, KernelError::IsDirectory);

    let missing = fs
        .fs_open("missing", VfsOpenFlags::RDONLY.bits(), SubjectId::new(0))
        .err()
        .expect("未知路径必须失败");
    assert_eq!(missing, KernelError::FileNotFound);

    let creat_existing = fs.fs_open(
        "version",
        VfsOpenFlags::RDONLY.bits() | VfsOpenFlags::CREAT.bits(),
        SubjectId::new(0),
    );
    assert!(creat_existing.is_ok(), "O_CREAT 打开已存在文件应成功");

    let truncate = fs
        .fs_open(
            "version",
            VfsOpenFlags::RDONLY.bits() | VfsOpenFlags::TRUNC.bits(),
            SubjectId::new(0),
        )
        .err()
        .expect("O_TRUNC 必须失败");
    assert_eq!(truncate, KernelError::ReadOnlyFilesystem);

    let inode = open(&fs, "version");
    let mut empty = [];
    assert_eq!(inode.read(0, &mut empty, 0).unwrap(), 0);
    let write = inode.write(0, b"x", 0).err().expect("Inode 写入必须失败");
    assert_eq!(write, KernelError::Io, "无写后端必须返回 EIO");
    assert_eq!(inode.truncate(0, 0).unwrap_err(), KernelError::Io);
    assert_eq!(
        inode.chmod(0o644, 0).unwrap_err(),
        KernelError::PermissionDenied
    );
    assert_eq!(
        inode.chown(1, 1, 0).unwrap_err(),
        KernelError::PermissionDenied
    );
    let dir_inode = open(&fs, "sys");
    assert_eq!(
        dir_inode.truncate(0, 0).unwrap_err(),
        KernelError::IsDirectory
    );
    assert_eq!(
        fs.fs_write(0, 0, b"x", SubjectId::new(0)).unwrap_err(),
        KernelError::Io
    );
    assert_eq!(
        fs.fs_truncate(0, 0, SubjectId::new(0)).unwrap_err(),
        KernelError::Io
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
    assert_eq!(inode.readdir(0).unwrap_err(), KernelError::NotADirectory);
    assert_eq!(
        inode.seek(0, VfsSeekWhence::End, 0).unwrap_err(),
        KernelError::NotSupported
    );
}

#[test]
fn pf7_static_kernel_nodes_are_visible_and_writable() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let sys = open(&fs, "sys");
    let mut names = Vec::new();
    for index in 0.. {
        let (name, _, _, next) = sys.readdir(index).unwrap();
        if next == 0 {
            break;
        }
        names.push(name);
    }
    assert!(names.iter().any(|name| name == "kernel"));

    let kernel = open(&fs, "sys/kernel");
    assert!(kernel.is_dir());
    let hostname = open(&fs, "sys/kernel/hostname");
    assert_eq!(hostname.node_id(), 33);
    let stat = hostname.stat(0).unwrap();
    assert_eq!(stat.perm, 0o644, "可写节点必须暴露 0644");
    assert_eq!(stat.mode, 0o100_644);

    // 超长（去换行后 65 字节）由写后端拒绝，不是 EROFS.
    let writable = fs
        .fs_open(
            "sys/kernel/hostname",
            VfsOpenFlags::WRONLY.bits() | VfsOpenFlags::TRUNC.bits(),
            SubjectId::new(0),
        )
        .expect("hostname 应允许写打开（含 O_TRUNC）");
    assert_eq!(
        writable.write(0, &[b'x'; 65], 0).unwrap_err(),
        KernelError::InvalidArgument
    );
    assert_eq!(
        writable.truncate(0, 0).unwrap_err(),
        KernelError::Io,
        "可写节点没有 truncate 后端，应返回 EIO"
    );
}

#[test]
fn pf7_pid_comm_read_write_and_readdir() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc =
        crate::privileged::proc::TempProcess::install("pf7-before").expect("临时进程安装失败");
    let comm_path = alloc::format!("{}/comm", proc.pid());

    let dir = open(&fs, &alloc::format!("{}", proc.pid()));
    let mut names = Vec::new();
    for index in 0.. {
        let (name, _, _, next) = dir.readdir(index).unwrap();
        if next == 0 {
            break;
        }
        names.push(name);
    }
    assert!(
        names.iter().any(|name| name == "comm"),
        "PID 目录应列出 comm"
    );

    let inode = fs
        .fs_open(&comm_path, VfsOpenFlags::WRONLY.bits(), SubjectId::new(0))
        .expect("同主体/特权主体应能写 comm");
    assert_eq!(inode.stat(0).unwrap().perm, 0o644);
    assert_eq!(inode.write(0, b"pf7-after\n", 0).unwrap(), 10);
    let mut buf = [0u8; 32];
    let n = inode.read(0, &mut buf, 0).unwrap();
    assert_eq!(&buf[..n], b"pf7-after\n");

    // Linux 语义：单次写入超过 15 字节（含换行）→ EINVAL.
    assert_eq!(
        inode.write(0, b"abcdefghijklmnop", 0).unwrap_err(),
        KernelError::InvalidArgument
    );
}

#[test]
fn pf9_pid_limits_are_rendered_from_real_table() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());
    let proc =
        crate::privileged::proc::TempProcess::install("pf9-limits").expect("临时进程安装失败");
    let path = alloc::format!("{}/limits", proc.pid());

    let dir = open(&fs, &alloc::format!("{}", proc.pid()));
    let mut names = Vec::new();
    for index in 0.. {
        let (name, _, _, next) = dir.readdir(index).unwrap();
        if next == 0 {
            break;
        }
        names.push(name);
    }
    assert!(
        names.iter().any(|name| name == "limits"),
        "PID 目录应列出 limits，实际 {names:?}"
    );

    let inode = open(&fs, &path);
    let mut buf = [0u8; 1024];
    let mut out = Vec::new();
    let mut offset = 0u64;
    loop {
        let n = inode.read(offset, &mut buf, 0).expect("limits 读取应成功");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n]);
        offset += n as u64;
    }
    let text = alloc::string::String::from_utf8_lossy(&out);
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
}

#[test]
fn dynamic_generation_mismatch_is_rejected() {
    let proc =
        crate::privileged::proc::TempProcess::install("pf3-generation").expect("临时进程安装失败");
    let node = ProcfsNodeRef::PidFile {
        pid: proc.pid(),
        sub: PID_SUB_STATUS,
    };

    // 模拟旧 fd：打开时捕获的创建时间与当前进程代际不一致。
    let stale = ProcfsInode::new(node, 0, SubjectId::new(0), 1);
    let mut buf = [0u8; 64];
    assert_eq!(
        stale.read(0, &mut buf, 0).unwrap_err(),
        KernelError::NoSuchProcess
    );

    // 创建时间为 0 的进程（内核线程/测试夹具）退化为存在性检查。
    let live = ProcfsInode::new(node, 0, SubjectId::new(0), 0);
    assert!(live.read(0, &mut buf, 0).unwrap() > 0);
}
