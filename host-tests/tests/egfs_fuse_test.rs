//! E5 Linux FUSE 适配器跨 OS 验收.
//!
//! 父测试在宿主机用 EGFS 核心创建 v2 镜像并写入/快照/截断，随后在
//! `unshare -Ur -m` 用户命名空间内调用本测试二进制作为 helper，挂载
//! `egfs-fuse` 完成读写、控制 socket、`FUSE_IOCTL`、`xattr`、`rename`、
//! `truncate`、快照回滚和卸载；最后回到核心重新挂载镜像，验证 FUSE 写入可被
//! Edgine 核心读取且 fsck 干净.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use edgine::kernel::functions::fs::egfs::egfs_core::Egfs;
use edgine::kernel::functions::fs::egfs::portable::block::EgfsBlockDevice;
use edgine::kernel::functions::fs::egfs::portable::file::FileBlockDevice;

const SECTORS: u64 = 32_768;

fn temp_root(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = PathBuf::from(format!(
        "/tmp/egfs_fuse_{tag}_{}_{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("创建测试临时目录失败");
    dir
}

fn write_core_file(fs: &Egfs, path: &str, data: &[u8]) {
    let fd = fs.open_file(path, 0x0102, 0).expect("核心创建文件失败");
    let cap = u32::try_from(data.len()).expect("测试载荷应能收窄到 u32");
    let written = fs.write_file(fd, data, cap).expect("核心写入失败");
    assert_eq!(written as usize, data.len());
    fs.close_file(fd).expect("核心关闭失败");
}

fn read_core_file(fs: &Egfs, path: &str) -> Vec<u8> {
    let fd = fs.open_file(path, 0x0001, 0).expect("核心打开文件失败");
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let cap = u32::try_from(buf.len()).expect("缓冲长度应能收窄到 u32");
        let n = fs.read_file(fd, &mut buf, cap).expect("核心读取失败");
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    fs.close_file(fd).expect("核心关闭失败");
    out
}

fn run_cmd(program: &str, args: &[&str]) -> String {
    let output = Command::new(program)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("执行 {program} 失败: {err}"));
    assert!(
        output.status.success(),
        "{program} {args:?} 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn py_xattr(path: &Path, name: &str) -> String {
    run_cmd(
        "python3",
        &[
            "-c",
            "import os,sys; print(os.getxattr(sys.argv[1], sys.argv[2]).decode())",
            &path.to_string_lossy(),
            name,
        ],
    )
}

fn py_set_xattr(path: &Path, name: &str, value: &str) {
    run_cmd(
        "python3",
        &[
            "-c",
            "import os,sys; os.setxattr(sys.argv[1], sys.argv[2], sys.argv[3].encode())",
            &path.to_string_lossy(),
            name,
            value,
        ],
    );
}

fn ctl(bin: &Path, socket: &Path, args: &[&str]) -> String {
    let output = Command::new(bin)
        .arg("ctl")
        .arg(socket)
        .args(args)
        .output()
        .expect("执行 egfs-fuse ctl 失败");
    assert!(
        output.status.success(),
        "ctl {args:?} 失败: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn wait_mounted(child: &mut std::process::Child, socket: &Path, mountpoint: &Path, log: &Path) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if socket.exists()
            && Command::new("mountpoint")
                .arg("-q")
                .arg(mountpoint)
                .status()
                .is_ok_and(|status| status.success())
        {
            return;
        }
        if let Some(status) = child.try_wait().expect("等待挂载进程失败") {
            let text = fs::read_to_string(log).unwrap_or_default();
            panic!("egfs-fuse 提前退出 ({status}): {text}");
        }
        thread::sleep(Duration::from_millis(50));
    }
    let text = fs::read_to_string(log).unwrap_or_default();
    panic!("等待 FUSE 挂载超时: {text}");
}

fn fuse_environment_ready() -> bool {
    if !Path::new("/dev/fuse").exists() {
        eprintln!("SKIP egfs_fuse_cross_os_image_roundtrip: 缺少 /dev/fuse");
        return false;
    }
    if !Command::new("unshare")
        .args(["-Ur", "-m", "true"])
        .status()
        .is_ok_and(|status| status.success())
    {
        eprintln!("SKIP egfs_fuse_cross_os_image_roundtrip: 当前环境不支持 unshare -Ur -m");
        return false;
    }
    if !Command::new("sh")
        .args(["-c", "command -v fusermount3 >/dev/null 2>&1"])
        .status()
        .is_ok_and(|status| status.success())
    {
        eprintln!("SKIP egfs_fuse_cross_os_image_roundtrip: 缺少 fusermount3");
        return false;
    }
    true
}

fn prepare_core_image(image: &Path) {
    let device: Arc<dyn EgfsBlockDevice> =
        Arc::new(FileBlockDevice::create(image, SECTORS).expect("创建镜像失败"));
    let fs = Egfs::format(device).expect("格式化镜像失败");
    fs.mkdir("/core-dir", 0).expect("核心建目录失败");
    write_core_file(&fs, "/core-dir/core.txt", b"core-original");
    fs.set_xattr("/core-dir/core.txt", "user.from_core", b"cv")
        .expect("核心设置 xattr 失败");
    fs.sync().expect("核心同步失败");
    let snap_id = fs.snapshot_create("core-snap").expect("核心创建快照失败");
    assert_eq!(snap_id, 1, "首个快照编号应为 1");
    fs.truncate_file("/core-dir/core.txt", 0)
        .expect("核心清空失败");
    write_core_file(&fs, "/core-dir/core.txt", b"core-mutated");
    fs.sync().expect("核心二次同步失败");
}

fn spawn_fuse_helper(root: &Path, image: &Path) {
    let mountpoint = root.join("mnt");
    let socket = root.join("ctl.sock");
    let log = root.join("fuse.log");
    fs::create_dir(&mountpoint).expect("创建挂载点失败");
    let exe = std::env::current_exe().expect("获取当前测试二进制路径失败");
    let status = Command::new("unshare")
        .args(["-Ur", "-m"])
        .arg(&exe)
        .args([
            "--exact",
            "--ignored",
            "--nocapture",
            "egfs_fuse_helper_inside_namespace",
        ])
        .env("EGFS_FUSE_HELPER_IMAGE", image)
        .env("EGFS_FUSE_HELPER_MNT", &mountpoint)
        .env("EGFS_FUSE_HELPER_SOCK", &socket)
        .env("EGFS_FUSE_HELPER_LOG", &log)
        .env("EGFS_FUSE_HELPER_BIN", env!("CARGO_BIN_EXE_egfs-fuse"))
        .status()
        .expect("启动用户命名空间 helper 失败");
    if !status.success() {
        let text = fs::read_to_string(&log).unwrap_or_default();
        panic!("FUSE 跨 OS helper 失败 ({status}):\n{text}");
    }
}

fn verify_core_after_fuse(image: &Path) {
    let device: Arc<dyn EgfsBlockDevice> =
        Arc::new(FileBlockDevice::open(image).expect("重新打开镜像失败"));
    let fs = Egfs::open(device).expect("核心重新挂载镜像失败");
    assert_eq!(
        read_core_file(&fs, "/fuse-dir2/hello.txt"),
        b"fuse\0\0\0\0",
        "FUSE 写入、truncate 与 rename 后的文件必须可被核心读取"
    );
    let mut xattr = [0u8; 64];
    let len = fs
        .get_xattr("/fuse-dir2/hello.txt", "user.from_fuse", &mut xattr)
        .expect("核心读取 FUSE 设置的 xattr 失败");
    assert_eq!(&xattr[..len], b"fv");
    let snaps = fs.data().snapshot_list();
    let names: Vec<String> = snaps
        .iter()
        .map(|snap| {
            let end = snap
                .name
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(snap.name.len());
            String::from_utf8_lossy(&snap.name[..end]).into_owned()
        })
        .collect();
    assert!(
        names.iter().any(|name| name == "core-snap"),
        "快照缺失: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == "fuse-snap"),
        "快照缺失: {names:?}"
    );
    assert!(
        !names.iter().any(|name| name == "io-snap"),
        "io-snap 应已通过 ioctl 销毁"
    );
    let report = fs.fsck();
    assert!(report.is_clean(), "跨 OS 往返后 fsck 必须干净: {report:?}");
}

#[test]
fn egfs_fuse_cross_os_image_roundtrip() {
    if !fuse_environment_ready() {
        return;
    }
    let root = temp_root("e2e");
    let image = root.join("disk.img");
    prepare_core_image(&image);
    spawn_fuse_helper(&root, &image);
    verify_core_after_fuse(&image);

    let fsck_output = Command::new(env!("CARGO_BIN_EXE_egfs-fsck"))
        .arg(&image)
        .output()
        .expect("运行 egfs-fsck 失败");
    assert!(
        fsck_output.status.success(),
        "离线 egfs-fsck 失败: {}",
        String::from_utf8_lossy(&fsck_output.stdout)
    );
    let _ = fs::remove_dir_all(&root);
}

fn verify_core_snapshot_rollback(bin: &Path, socket: &Path, mountpoint: &Path) {
    let core_file = mountpoint.join("core-dir/core.txt");
    assert_eq!(
        fs::read(&core_file).expect("FUSE 读取核心文件失败"),
        b"core-mutated",
        "FUSE 应看到核心快照后的写入"
    );
    assert_eq!(py_xattr(&core_file, "user.from_core").trim(), "cv");
    let list = ctl(bin, socket, &["list"]);
    assert!(
        list.contains("core-snap"),
        "控制 socket list 应包含 core-snap: {list}"
    );
    let rollback = ctl(bin, socket, &["rollback", "1"]);
    assert!(rollback.starts_with("ok"), "回滚核心快照应成功: {rollback}");
    assert_eq!(
        fs::read(&core_file).expect("回滚后读取失败"),
        b"core-original",
        "通过 FUSE 回滚后应恢复核心快照内容"
    );
    assert_eq!(
        py_xattr(&core_file, "user.from_core").trim(),
        "cv",
        "回滚后核心 xattr 应保留"
    );
}

fn exercise_fuse_file_ops(bin: &Path, socket: &Path, mountpoint: &Path) {
    let fuse_dir = mountpoint.join("fuse-dir");
    fs::create_dir(&fuse_dir).expect("FUSE mkdir 失败");
    let hello = fuse_dir.join("hello.txt");
    fs::write(&hello, b"fuse-data").expect("FUSE 写文件失败");
    fs::set_permissions(&fuse_dir, fs::Permissions::from_mode(0o755)).expect("设置目录权限失败");

    let created = ctl(bin, socket, &["create", "fuse-snap"]);
    let snap_id = created
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse::<u64>().ok())
        .unwrap_or_else(|| panic!("创建 fuse-snap 响应异常: {created}"));
    let mut append = OpenOptions::new()
        .append(true)
        .open(&hello)
        .expect("FUSE 追加打开失败");
    append.write_all(b"more").expect("FUSE 追加写入失败");
    drop(append);
    assert_eq!(fs::read(&hello).expect("追加后读取失败"), b"fuse-datamore");
    let rollback = ctl(bin, socket, &["rollback", &snap_id.to_string()]);
    assert!(
        rollback.starts_with("ok"),
        "回滚 fuse-snap 应成功: {rollback}"
    );
    assert_eq!(fs::read(&hello).expect("回滚后读取失败"), b"fuse-data");

    let file = OpenOptions::new()
        .write(true)
        .open(&hello)
        .expect("打开文件截断失败");
    file.set_len(4).expect("FUSE truncate 缩短失败");
    file.set_len(8).expect("FUSE truncate 扩展失败");
    drop(file);
    assert_eq!(
        fs::read(&hello).expect("truncate 后读取失败"),
        b"fuse\0\0\0\0"
    );

    py_set_xattr(&hello, "user.from_fuse", "fv");
    assert_eq!(py_xattr(&hello, "user.from_fuse").trim(), "fv");
    fs::rename(&fuse_dir, mountpoint.join("fuse-dir2")).expect("FUSE rename 目录失败");
    assert_eq!(
        fs::read(mountpoint.join("fuse-dir2/hello.txt")).expect("rename 后读取失败"),
        b"fuse\0\0\0\0"
    );
    fs::create_dir(mountpoint.join("empty-dir")).expect("创建空目录失败");
    fs::remove_dir(mountpoint.join("empty-dir")).expect("FUSE rmdir 空目录失败");
    fs::write(mountpoint.join("tmpfile"), b"x").expect("创建临时文件失败");
    fs::remove_file(mountpoint.join("tmpfile")).expect("FUSE unlink 失败");
}

const IOCTL_SCRIPT: &str = r#"
import fcntl, os, struct, sys
mnt = sys.argv[1]
CREATE = 0xC090E601
DESTROY = 0x4010E602
LIST = 0xC018E605
fd = os.open(mnt, os.O_RDONLY | os.O_DIRECTORY)
name = b"io-snap" + b"\0" * (128 - len(b"io-snap"))
out = fcntl.ioctl(fd, CREATE, struct.pack("<II128sQ", 1, 0, name, 0))
snap_id = struct.unpack("<Q", out[136:144])[0]
assert snap_id > 0, snap_id
lst = fcntl.ioctl(fd, LIST, struct.pack("<IIIIQ", 1, 0, 0, 0, 0))
_, _, count, total, _ = struct.unpack("<IIIIQ", lst)
assert count == 0 and total >= 1, (count, total)
fcntl.ioctl(fd, DESTROY, struct.pack("<IIQ", 1, 0, snap_id))
lst2 = fcntl.ioctl(fd, LIST, struct.pack("<IIIIQ", 1, 0, 0, 0, 0))
assert struct.unpack("<IIIIQ", lst2)[3] == total - 1
print("ioctl-ok")
"#;

fn exercise_fuse_ioctl(bin: &Path, socket: &Path, mountpoint: &Path) {
    let output = run_cmd(
        "python3",
        &["-c", IOCTL_SCRIPT, &mountpoint.to_string_lossy()],
    );
    assert!(output.contains("ioctl-ok"), "FUSE_IOCTL 校验失败: {output}");
    let list_after = ctl(bin, socket, &["list"]);
    assert!(
        list_after.contains("fuse-snap"),
        "ioctl 销毁后 fuse-snap 应仍存活: {list_after}"
    );
    assert!(
        !list_after.contains("io-snap"),
        "io-snap 应已被 ioctl 销毁: {list_after}"
    );
}

fn unmount_and_wait(child: &mut std::process::Child, mountpoint: &Path, log_path: &Path) {
    let unmount = Command::new("fusermount3")
        .args(["-u"])
        .arg(mountpoint)
        .status()
        .expect("执行 fusermount3 -u 失败");
    assert!(unmount.success(), "fusermount3 -u 卸载失败");
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if child.try_wait().expect("等待 egfs-fuse 退出失败").is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    if child.try_wait().expect("检查 egfs-fuse 状态失败").is_none() {
        let _ = child.kill();
    }
    let status = child.wait().expect("等待 egfs-fuse 结束失败");
    if !status.success() {
        let text = fs::read_to_string(log_path).unwrap_or_default();
        panic!("egfs-fuse 非正常退出 ({status}): {text}");
    }
}

/// 由父测试在 `unshare -Ur -m` 命名空间内以 `--ignored --exact` 调用.
#[test]
#[ignore = "由 egfs_fuse_cross_os_image_roundtrip 在用户命名空间内调用"]
fn egfs_fuse_helper_inside_namespace() {
    let image = PathBuf::from(std::env::var("EGFS_FUSE_HELPER_IMAGE").expect("缺少镜像路径"));
    let mountpoint = PathBuf::from(std::env::var("EGFS_FUSE_HELPER_MNT").expect("缺少挂载点"));
    let socket = PathBuf::from(std::env::var("EGFS_FUSE_HELPER_SOCK").expect("缺少控制 socket"));
    let log_path = PathBuf::from(std::env::var("EGFS_FUSE_HELPER_LOG").expect("缺少日志路径"));
    let bin = PathBuf::from(std::env::var("EGFS_FUSE_HELPER_BIN").expect("缺少 egfs-fuse 路径"));

    let log = File::create(&log_path).expect("创建 FUSE 日志失败");
    let log_err = log.try_clone().expect("复制 FUSE 日志句柄失败");
    let mut child = Command::new(&bin)
        .args(["mount"])
        .arg(&image)
        .arg(&mountpoint)
        .arg("--control-socket")
        .arg(&socket)
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(log_err))
        .spawn()
        .expect("启动 egfs-fuse 失败");
    wait_mounted(&mut child, &socket, &mountpoint, &log_path);

    verify_core_snapshot_rollback(&bin, &socket, &mountpoint);
    exercise_fuse_file_ops(&bin, &socket, &mountpoint);
    exercise_fuse_ioctl(&bin, &socket, &mountpoint);
    unmount_and_wait(&mut child, &mountpoint, &log_path);
}
