//! 四类 syscall 简化边界完整化后的行为回归锁.
//!
//! 覆盖:
//! - `mknod`/`mknodat`: FIFO/字符设备/块设备/socket 类型、`st_rdev`、umask、
//!   相对目录 fd 与非法类型/坏 fd 负控制;
//! - xattr `l*`/`f*`: 路径入口跟随末级符号链接、`l*` 操作链接本身、size query、
//!   `ERANGE`/`ENODATA`、`XATTR_CREATE`/`XATTR_REPLACE`、unlink 后 fd 身份仍有效.

use std::sync::Mutex;

use edgine::kernel::functions::fs;
use edgine::kernel::functions::fs::egfs::entry::get_egfs;
use edgine::kernel::functions::fs::mode as fs_mode;
use edgine::kernel::functions::fs::mode::{mkdir_syscall, mknod_syscall, mknodat_syscall};
use edgine::kernel::functions::fs::open::{
    O_CREAT, O_DIRECTORY, O_RDONLY, O_RDWR, close_syscall, open_syscall,
};
use edgine::kernel::functions::fs::ramfs_core;
use edgine::kernel::functions::fs::stat::{Statx, statx_syscall};
use edgine::kernel::functions::fs::xattr::{
    fgetxattr_syscall, fsetxattr_syscall, getxattr_syscall, lgetxattr_syscall, lsetxattr_syscall,
    setxattr_syscall,
};
use edgine::kernel::functions::fs::{VFS_MANAGER, VfsFileType};
use edgine::kernel::privileged::proc::{PROCESS_TABLE, Process, Scheduler};
use edgine::kernel::privileged::syscall::Errno;

static GLOBAL: Mutex<()> = Mutex::new(());

struct TestProc {
    pid: u32,
}

impl TestProc {
    fn new(name: &str) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        PROCESS_TABLE.insert(Box::into_raw(proc));
        Scheduler::set_current(pid);
        Self { pid }
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
        Scheduler::set_current(0);
    }
}

fn init_ramfs_root() {
    fs::init();
    ramfs_core::init();
    VFS_MANAGER.init();
    let _ = fs::vfs_mount_safe("/", "ramfs");
}

fn cstr(bytes: &[u8]) -> u64 {
    bytes.as_ptr() as u64
}

fn stat_file(path: &[u8]) -> fs::VfsStat {
    fs::vfs_path::vfs_stat_result_safe(path.as_ptr(), 0).expect("stat 应成功")
}

#[test]
fn mknod_types_rdev_umask_and_dirfd() {
    let _guard = GLOBAL.lock().expect("全局锁");
    let _proc = TestProc::new("mknod-complete");
    init_ramfs_root();

    let _ = fs_mode::umask_syscall(0o022);

    // FIFO: S_IFIFO|0666 经 umask 022 => 0644.
    assert_eq!(
        mknod_syscall(cstr(b"/bnd_fifo\0"), 0o010_666, 0),
        Ok(0),
        "mknod FIFO 应成功"
    );
    let st = stat_file(b"/bnd_fifo\0");
    assert_eq!(
        VfsFileType::from_u8(st.file_type),
        Some(VfsFileType::Fifo),
        "FIFO 类型应写入 VFS stat"
    );
    assert_eq!(st.mode & 0o777, 0o644, "umask 022 应作用到 mknod 权限");

    // 字符设备 major=1 minor=3 (new_encode_dev=0x103).
    assert_eq!(
        mknod_syscall(cstr(b"/bnd_chr\0"), 0o020_666, 0x103),
        Ok(0),
        "mknod 字符设备应成功"
    );
    let st = stat_file(b"/bnd_chr\0");
    assert_eq!(VfsFileType::from_u8(st.file_type), Some(VfsFileType::Dev));
    assert_eq!(st.rdev, 0x103, "VfsStat 应保留设备号");
    // 再 stat 一次命中的是 icache 路径, 设备号仍不得丢.
    assert_eq!(
        stat_file(b"/bnd_chr\0").rdev,
        0x103,
        "icache 命中后 rdev 不得丢"
    );

    // 块设备 major=8 minor=1, 并经 statx syscall 验证 ABI 解码.
    assert_eq!(
        mknod_syscall(cstr(b"/bnd_blk\0"), 0o060_640, 0x801),
        Ok(0),
        "mknod 块设备应成功"
    );
    let st = stat_file(b"/bnd_blk\0");
    assert_eq!(
        VfsFileType::from_u8(st.file_type),
        Some(VfsFileType::BlockDev)
    );
    let mut stx_buf = [0u64; core::mem::size_of::<Statx>().div_ceil(8)];
    let stx_ptr = stx_buf.as_mut_ptr().cast::<u8>();
    assert_eq!(
        statx_syscall(-100, cstr(b"/bnd_blk\0"), 0, 0x7ff, stx_ptr as u64),
        Ok(0),
        "statx 应成功"
    );
    // SAFETY: stx_buf 8 字节对齐且容量覆盖 Statx; statx 已写满该缓冲.
    let stx = unsafe { core::ptr::read(stx_buf.as_ptr().cast::<Statx>()) };
    assert_eq!(stx.rdev_major, 8, "statx major 解码");
    assert_eq!(stx.rdev_minor, 1, "statx minor 解码");

    // socket 类型.
    assert_eq!(
        mknod_syscall(cstr(b"/bnd_sock\0"), 0o140_755, 0),
        Ok(0),
        "mknod socket 应成功"
    );
    let st = stat_file(b"/bnd_sock\0");
    assert_eq!(
        VfsFileType::from_u8(st.file_type),
        Some(VfsFileType::Socket)
    );
    assert_eq!(st.mode & 0o777, 0o755);

    // mknodat 相对目录 fd.
    assert_eq!(mkdir_syscall(cstr(b"/bnd_dir\0"), 0o755), Ok(0));
    let dfd =
        open_syscall(cstr(b"/bnd_dir\0"), O_DIRECTORY | O_RDONLY, 0).expect("打开目录 fd 应成功");
    let dfd_i = i32::try_from(dfd).expect("fd 可由 i32 表示");
    assert_eq!(
        mknodat_syscall(dfd_i, cstr(b"inner_fifo\0"), 0o010_666, 0),
        Ok(0),
        "mknodat 相对目录 fd 应成功"
    );
    assert_eq!(
        VfsFileType::from_u8(stat_file(b"/bnd_dir/inner_fifo\0").file_type),
        Some(VfsFileType::Fifo)
    );
    assert_eq!(close_syscall(dfd_i), Ok(0));

    // 负控制: 非法类型 (目录) EINVAL; 坏目录 fd EBADF; 重名 EEXIST.
    assert_eq!(
        mknod_syscall(cstr(b"/bnd_bad\0"), 0o040_755, 0),
        Err(Errno::Einval),
        "mknod 不得用于创建目录"
    );
    assert_eq!(
        mknodat_syscall(999_999, cstr(b"x\0"), 0o010_666, 0),
        Err(Errno::Ebadf),
        "坏 dirfd 应 EBADF"
    );
    assert_eq!(
        mknod_syscall(cstr(b"/bnd_fifo\0"), 0o010_666, 0),
        Err(Errno::Eexist),
        "重名 mknod 应 EEXIST"
    );
}

fn mount_egfs_disk() {
    init_ramfs_root();
    get_egfs().init();
    let rc = fs::vfs_mount_safe("/disk", "egfs");
    assert_eq!(rc, 0, "EGFS 挂载 /disk 应成功");
}

fn get_x(path: &[u8], name: &[u8], buf: &mut [u8], l: bool) -> Result<usize, Errno> {
    let ptr = buf.as_mut_ptr() as u64;
    if l {
        lgetxattr_syscall(cstr(path), cstr(name), ptr, buf.len(), 0)
    } else {
        getxattr_syscall(cstr(path), cstr(name), ptr, buf.len(), 0)
    }
}

fn set_x(path: &[u8], name: &[u8], value: &[u8], flags: u32) -> Result<usize, Errno> {
    setxattr_syscall(
        cstr(path),
        cstr(name),
        value.as_ptr() as u64,
        value.len(),
        flags,
        0,
    )
}

fn fget_x(fd: i32, name: &[u8], buf: &mut [u8]) -> Result<usize, Errno> {
    fgetxattr_syscall(fd, cstr(name), buf.as_mut_ptr() as u64, buf.len(), 0)
}

fn fset_x(fd: i32, name: &[u8], value: &[u8]) -> Result<usize, Errno> {
    fsetxattr_syscall(fd, cstr(name), value.as_ptr() as u64, value.len(), 0, 0)
}

#[test]
fn xattr_lf_semantics_flags_and_fd_identity() {
    let _guard = GLOBAL.lock().expect("全局锁");
    let _proc = TestProc::new("xattr-complete");
    mount_egfs_disk();

    let fd = i32::try_from(
        open_syscall(cstr(b"/disk/xtarget\0"), O_CREAT | O_RDWR, 0o644)
            .expect("在 EGFS 上创建文件应成功"),
    )
    .expect("fd i32");
    let other_fd = open_syscall(cstr(b"/disk/xother\0"), O_CREAT | O_RDWR, 0o644)
        .expect("创建第二个文件用于区分对象");
    assert_eq!(
        close_syscall(i32::try_from(other_fd).expect("fd i32")),
        Ok(0)
    );
    assert_eq!(
        fs::link::symlink_syscall(cstr(b"xtarget\0"), cstr(b"/disk/xlink\0")),
        Ok(0),
        "创建符号链接应成功"
    );

    let value = b"payload";
    let target = b"/disk/xtarget\0";
    let link = b"/disk/xlink\0";
    let name_a = b"user.a\0";
    assert_eq!(set_x(target, name_a, value, 0x10), Err(Errno::Einval));
    assert_eq!(set_x(target, name_a, value, 3), Err(Errno::Einval));
    assert_eq!(set_x(target, name_a, value, 1), Ok(0), "XATTR_CREATE 首次");
    assert_eq!(set_x(target, name_a, value, 1), Err(Errno::Eexist));
    assert_eq!(
        set_x(target, name_a, b"new", 2),
        Ok(0),
        "XATTR_REPLACE 存在"
    );
    assert_eq!(
        set_x(target, b"user.missing\0", value, 2),
        Err(Errno::Enodata)
    );

    // 普通入口跟随 symlink 读目标属性; l* 读链接自身 -> ENODATA.
    let mut buf = [0u8; 32];
    assert_eq!(get_x(link, name_a, &mut buf, false), Ok(3));
    assert_eq!(&buf[..3], b"new");
    assert_eq!(get_x(link, name_a, &mut buf, true), Err(Errno::Enodata));
    let name_l = b"user.l\0";
    assert_eq!(
        lsetxattr_syscall(cstr(link), cstr(name_l), b"lk".as_ptr() as u64, 2, 0, 0),
        Ok(0)
    );
    assert_eq!(get_x(link, name_l, &mut buf, true), Ok(2));
    assert_eq!(get_x(link, name_l, &mut buf, false), Err(Errno::Enodata));

    // size query (buf_ptr=0, buf_len=0)、ERANGE、ENODATA.
    assert_eq!(getxattr_syscall(cstr(target), cstr(name_a), 0, 0, 0), Ok(3));
    let mut tiny = [0u8; 1];
    assert_eq!(get_x(target, name_a, &mut tiny, false), Err(Errno::Erange));
    assert_eq!(
        get_x(target, b"user.none\0", &mut buf, false),
        Err(Errno::Enodata)
    );

    // f* 操作 fd 对应对象; unlink 后仍有效.
    let mut fbuf = [0u8; 16];
    assert_eq!(fset_x(fd, b"user.f\0", b"fdval"), Ok(0));
    assert_eq!(fget_x(fd, b"user.f\0", &mut fbuf), Ok(5));
    assert_eq!(&fbuf[..5], b"fdval");
    assert_eq!(
        fs::access::unlink_syscall(cstr(target)),
        Ok(0),
        "unlink 打开中的文件应成功"
    );
    assert_eq!(fget_x(fd, b"user.f\0", &mut fbuf), Ok(5));
    assert_eq!(fset_x(fd, b"user.f\0", b"after"), Ok(0));
    assert_eq!(fget_x(fd, b"user.f\0", &mut fbuf), Ok(5));
    assert_eq!(&fbuf[..5], b"after");
    assert_eq!(close_syscall(fd), Ok(0));
}
