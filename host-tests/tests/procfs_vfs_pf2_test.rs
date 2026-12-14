//! procfs VFS 适配层集成测试（PF-2）
//!
//! 覆盖 23 项静态树、嵌套目录游标、已实现条目的真实读取，以及
//! `version` / `uptime` / `stat` / `mounts` 去掉写死机器信息后的形状。
//! PID 动态条目（PF-3）、权限门（PF-4）与写节点（PF-7）不在本文件。

use std::sync::Arc;

use edgine::kernel::functions::fs::procfs_vfs::ProcFs;
use edgine::kernel::functions::fs::{
    FileSystem, Inode, KernelError, SubjectId, VfsFileType, VfsOpenFlags,
};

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

/// 枚举目录的直接子项名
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

#[test]
fn procfs_has_complete_static_tree_with_fixed_node_ids() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let dirs = [
        ("/", 1u32),
        ("sys", 2),
        ("fs", 3),
        ("sys/klog", 4),
        ("sys/kernel", 32),
    ];
    for (path, node_id) in dirs {
        let inode = open(&fs, path);
        assert_eq!(inode.node_id(), node_id, "{path} 节点号");
        assert!(inode.is_dir(), "{path} 应为目录");
    }

    let files = [
        ("current", 16u32),
        ("cpuinfo", 17),
        ("meminfo", 18),
        ("version", 19),
        ("uptime", 20),
        ("stat", 21),
        ("mounts", 22),
        ("slabinfo", 23),
        ("sys/cpu", 24),
        ("sys/memory", 25),
        ("sys/config", 26),
        ("sys/config.json", 27),
        ("sys/klog/sinks", 28),
        ("sys/klog/sinks.json", 29),
        ("fs/dcache", 30),
        ("fs/egfs", 31),
        ("filesystems", 36),
        ("cmdline", 37),
    ];
    for (path, node_id) in files {
        let inode = open(&fs, path);
        assert_eq!(inode.node_id(), node_id, "{path} 节点号");
        assert!(!inode.is_dir(), "{path} 应为文件");
        assert_eq!(inode.stat(0).unwrap().mode, 0o100_444, "{path} 只读权限");
    }

    // PF-7 可写节点：节点号 33/34，权限 0644；读路径依赖当前进程 UTS
    // 上下文，host 集成测试只钉节点身份与权限形状。
    let writable = [
        ("sys/kernel/hostname", 33u32),
        ("sys/kernel/domainname", 34),
    ];
    for (path, node_id) in writable {
        let inode = open(&fs, path);
        assert_eq!(inode.node_id(), node_id, "{path} 节点号");
        assert!(!inode.is_dir(), "{path} 应为文件");
        assert_eq!(inode.stat(0).unwrap().mode, 0o100_644, "{path} 可写权限");
    }

    // PF-9：/proc/self 是符号链接，不是普通文件.
    let self_link = open(&fs, "self");
    assert_eq!(self_link.node_id(), 35);
    assert!(!self_link.is_dir());
    assert_eq!(self_link.stat(0).unwrap().mode, 0o120_777);
    assert_eq!(
        self_link.stat(0).unwrap().file_type,
        VfsFileType::Symlink.as_u8()
    );
}

#[test]
fn procfs_nested_readdir_returns_only_direct_children() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    assert_eq!(
        dir_names(&fs, "/"),
        vec![
            "sys",
            "fs",
            "current",
            "cpuinfo",
            "meminfo",
            "version",
            "uptime",
            "stat",
            "mounts",
            "slabinfo",
            "self",
            "filesystems",
            "cmdline",
        ]
    );
    assert_eq!(
        dir_names(&fs, "sys"),
        vec!["klog", "cpu", "memory", "config", "config.json", "kernel"]
    );
    assert_eq!(dir_names(&fs, "fs"), vec!["dcache", "egfs"]);
    assert_eq!(dir_names(&fs, "sys/klog"), vec!["sinks", "sinks.json"]);
    assert_eq!(dir_names(&fs, "sys/kernel"), vec!["hostname", "domainname"]);

    let root = open(&fs, "/");
    let (_, _, _, next) = root.readdir(13).unwrap();
    assert_eq!(next, 0, "越过根目录子项后应返回结束哨兵");
}

#[test]
fn procfs_nested_read_keys_route_to_real_renderers() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let cpu = read_text(&fs, "sys/cpu");
    assert!(
        cpu.contains("CPU:"),
        "sys/cpu 应走 CPU 渲染器，实际 {cpu:?}"
    );
    let dcache = read_text(&fs, "fs/dcache");
    assert!(
        dcache.contains("dcache"),
        "fs/dcache 应走 dcache 渲染器，实际 {dcache:?}"
    );
    assert!(
        !read_text(&fs, "sys/config").is_empty(),
        "sys/config 不应为空"
    );
    assert!(
        !read_text(&fs, "sys/klog/sinks").is_empty(),
        "sys/klog/sinks 不应为空"
    );
}

#[test]
fn procfs_version_uptime_and_stat_do_not_fake_machine_fields() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let version = read_text(&fs, "version");
    assert!(version.starts_with("Edgine version "), "实际 {version:?}");
    assert!(
        version.contains(env!("CARGO_PKG_VERSION")),
        "版本应来自构建期 CARGO_PKG_VERSION，实际 {version:?}"
    );
    assert!(!version.contains("rustc 1.78.0"), "不得写死 rustc 版本");
    assert!(!version.contains("Mon Jul"), "不得写死构建日期");

    let uptime = read_text(&fs, "uptime");
    let first = uptime.lines().next().expect("uptime 至少一行");
    assert!(first.parse::<f64>().is_ok(), "uptime 首字段应为数字");
    assert!(!first.contains(" 0 1"), "不得用 0 1 冒充 idle / 负载");
    assert!(
        uptime.contains("idle seconds not collected"),
        "未采集的 idle 必须标注，实际 {uptime:?}"
    );

    let stat = read_text(&fs, "stat");
    assert!(!stat.contains("btime 0"), "不得用 btime 0 冒充启动时间");
    assert!(!stat.contains("cpu  0 0"), "不得输出整排 0 的 CPU 时间");
    assert!(
        stat.contains("not collected"),
        "未采集的统计量必须标注，实际 {stat:?}"
    );

    let mounts = read_text(&fs, "mounts");
    assert!(
        !mounts.contains("nosuid") && !mounts.contains("nodev"),
        "未建模的挂载选项不能复制 Linux 默认值，实际 {mounts:?}"
    );
}

#[test]
fn procfs_cpuinfo_has_no_hardcoded_x86_only_fields_on_this_target() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let cpuinfo = read_text(&fs, "cpuinfo");
    assert!(cpuinfo.contains("processor"), "实际 {cpuinfo:?}");
    assert!(cpuinfo.contains("model name"), "实际 {cpuinfo:?}");
    assert!(!cpuinfo.contains("cpu family"), "不得写死 CPU family");
    assert!(!cpuinfo.contains("stepping"), "不得写死 stepping");
    assert!(!cpuinfo.contains("flags\t\t:"), "不得复制写死 flags 列表");

    #[cfg(not(target_arch = "x86_64"))]
    assert!(
        !cpuinfo.contains("vendor_id"),
        "aarch64 上不得输出 x86 vendor_id"
    );
}

#[test]
fn procfs_unknown_nested_path_is_enoent() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let Err(err) = fs.fs_open(
        "sys/missing",
        VfsOpenFlags::RDONLY.bits(),
        SubjectId::new(0),
    ) else {
        panic!("未知嵌套路径必须失败");
    };
    assert_eq!(err, KernelError::FileNotFound);
    let Err(stat_err) = fs.fs_stat("sys/missing", SubjectId::new(0)) else {
        panic!("未知嵌套路径 stat 必须失败");
    };
    assert_eq!(stat_err, KernelError::FileNotFound);
}

#[test]
fn procfs_directory_stat_is_read_only_directory() {
    let fs = ProcFs::new();
    assert!(fs.fs_mount("/proc").is_ok());

    let stat = fs.fs_stat("sys/klog", SubjectId::new(0)).unwrap();
    assert_eq!(stat.node_id, 4);
    assert_eq!(stat.mode, 0o040_555);
    assert_eq!(stat.file_type, VfsFileType::Dir.as_u8());
}
