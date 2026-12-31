//! BPF-8: `BPF_OBJ_PIN` / `BPF_OBJ_GET` + bpffs 最小子集 + 跨进程 `SCM_RIGHTS` 回归锁.
//!
//! 覆盖:
//! - `edgine-abi::bpf` 的 `BPF_OBJ_PIN`/`BPF_OBJ_GET` attr 偏移、最小尺寸与 `file_flags` 常量；
//! - `mount("bpffs")` 走生产注册表并绑定真实 `FileSystem` trait object；
//! - map/prog pin → 关闭原 fd → `BPF_OBJ_GET` 重建 fd 共享同一对象；
//! - 取消 pin / 目录回收 / 重复 pin / 非目录父路径 / 根路径 / 配额之外的错误码；
//! - `file_flags`、attr 尾部零、非法路径指针、未挂载路径与无 `SYSTEM_CAP_BPF` fail-closed；
//! - `SCM_RIGHTS` 对任意 `OpenFile`（含 BPF fd）的引用计数/失败回滚源码契约锁。

use std::sync::{Mutex, Once};

use edgine::kernel::functions::debug::ebpf::{self, BpfInsn};
use edgine::kernel::functions::fs::handle::{vfs_readdir_safe, vfs_seek_safe};
use edgine::kernel::functions::fs::open::close_syscall;
use edgine::kernel::functions::fs::{
    self, KernelError, MountFsRef, SubjectId, VFS_MANAGER, VfsDirEntry, VfsOpenFlags,
    vfs_mount_safe, vfs_unlink_safe,
};
use edgine::kernel::privileged::debug::ebpf::opcode;
use edgine::kernel::privileged::proc::{PROCESS_TABLE, Process, Scheduler};
use edgine::kernel::privileged::sgeg::identity;
use edgine::kernel::privileged::sgeg::session;
use edgine_abi::bpf as abi;

/// 本测试二进制内串行化全局进程表 / 当前进程 / `OpenFileTable` / VFS/bpffs 操作.
static GLOBAL: Mutex<()> = Mutex::new(());
static INIT: Once = Once::new();

const MOUNT: &str = "/sys/fs/bpf";
const PWM: u64 = 0;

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

fn init_once() {
    INIT.call_once(|| {
        ebpf::init();
        fs::init();
        VFS_MANAGER.init();
        assert_eq!(
            vfs_mount_safe(MOUNT, "bpffs"),
            0,
            "mount(\"bpffs\") 必须成功"
        );
    });
}

/// 取当前 `MOUNT` 挂载点的 bpffs 实例 (每挂载独立状态, 不能绕过挂载表直调模板).
fn mounted_bpffs() -> MountFsRef {
    let (_, fs_type, fs) = VFS_MANAGER
        .resolve_mount_fs("/sys/fs/bpf/state-probe")
        .expect("bpffs 必须已挂载");
    assert_eq!(fs_type, edgine::kernel::functions::fs::FsType::BpfFs);
    fs.expect("bpffs 挂载必须绑定实例")
}

fn put_u32(buf: &mut [u8], off: usize, value: u32) {
    buf[off..off + 4].copy_from_slice(&value.to_ne_bytes());
}

fn put_u64(buf: &mut [u8], off: usize, value: u64) {
    buf[off..off + 8].copy_from_slice(&value.to_ne_bytes());
}

fn get_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_ne_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn ptr_u64<T: ?Sized>(ptr: *const T) -> u64 {
    ptr.cast::<()>() as u64
}

fn syscall(cmd: u32, attr: &[u8]) -> i64 {
    ebpf::bpf_syscall(
        u64::from(cmd),
        ptr_u64(attr.as_ptr()),
        u64::try_from(attr.len()).expect("attr len"),
    )
}

fn map_create_attr(map_type: u32, key_size: u32, value_size: u32, max_entries: u32) -> [u8; 48] {
    let mut attr = [0u8; 48];
    put_u32(&mut attr, abi::BPF_MAP_CREATE_MAP_TYPE, map_type);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_KEY_SIZE, key_size);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_VALUE_SIZE, value_size);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_MAX_ENTRIES, max_entries);
    attr
}

fn map_update_attr(map_fd: u32, key_ptr: u64, value_ptr: u64) -> [u8; 32] {
    let mut attr = [0u8; 32];
    put_u32(&mut attr, abi::BPF_MAP_ELEM_MAP_FD, map_fd);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_KEY, key_ptr);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_VALUE, value_ptr);
    attr
}

fn map_lookup_attr(map_fd: u32, key_ptr: u64, value_ptr: u64) -> [u8; 24] {
    let mut attr = [0u8; 24];
    put_u32(&mut attr, abi::BPF_MAP_ELEM_MAP_FD, map_fd);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_KEY, key_ptr);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_VALUE, value_ptr);
    attr
}

fn obj_info_attr(fd: u32, info_len: u32, info_ptr: u64) -> [u8; 16] {
    let mut attr = [0u8; 16];
    put_u32(&mut attr, abi::BPF_OBJ_GET_INFO_BPF_FD, fd);
    put_u32(&mut attr, abi::BPF_OBJ_GET_INFO_INFO_LEN, info_len);
    put_u64(&mut attr, abi::BPF_OBJ_GET_INFO_INFO, info_ptr);
    attr
}

fn obj_pin_attr(path: &[u8], fd: u32, flags: u32) -> [u8; 16] {
    let mut attr = [0u8; 16];
    put_u64(&mut attr, abi::BPF_OBJ_PIN_PATHNAME, ptr_u64(path.as_ptr()));
    put_u32(&mut attr, abi::BPF_OBJ_PIN_BPF_FD, fd);
    put_u32(&mut attr, abi::BPF_OBJ_PIN_FILE_FLAGS, flags);
    attr
}

fn obj_get_attr(path: &[u8], flags: u32) -> [u8; 16] {
    let mut attr = [0u8; 16];
    put_u64(&mut attr, abi::BPF_OBJ_GET_PATHNAME, ptr_u64(path.as_ptr()));
    put_u32(&mut attr, abi::BPF_OBJ_GET_FILE_FLAGS, flags);
    attr
}

fn create_map(name: &[u8]) -> u32 {
    let mut attr = map_create_attr(abi::BPF_MAP_TYPE_HASH, 4, 8, 4);
    let copy_len = name.len().min(abi::BPF_OBJ_NAME_LEN);
    attr[abi::BPF_MAP_CREATE_MAP_NAME..abi::BPF_MAP_CREATE_MAP_NAME + copy_len]
        .copy_from_slice(&name[..copy_len]);
    let fd = syscall(abi::BPF_MAP_CREATE, &attr);
    assert!((3..=64).contains(&fd), "MAP_CREATE 应返回 fd, got {fd}");
    u32::try_from(fd).expect("fd")
}

fn map_id(fd: u32) -> u32 {
    let mut info = [0u8; abi::BPF_MAP_INFO_SIZE];
    let attr = obj_info_attr(
        fd,
        u32::try_from(abi::BPF_MAP_INFO_SIZE).expect("BPF_MAP_INFO_SIZE 应可适配 u32"),
        ptr_u64(info.as_mut_ptr()),
    );
    assert_eq!(syscall(abi::BPF_OBJ_GET_INFO_BY_FD, &attr), 0);
    assert_eq!(get_u32(&attr, abi::BPF_OBJ_GET_INFO_INFO_LEN), 104);
    get_u32(&info, abi::BPF_MAP_INFO_ID)
}

fn load_socket_filter(name: &[u8]) -> u32 {
    let insns = [
        BpfInsn::new(opcode::ALU64 | opcode::MOV, 0, 0, 0, 1),
        BpfInsn::new(opcode::JMP | opcode::EXIT, 0, 0, 0, 0),
    ];
    let license = b"GPL\0";
    let mut attr = [0u8; 64];
    put_u32(
        &mut attr,
        abi::BPF_PROG_LOAD_PROG_TYPE,
        abi::BPF_PROG_TYPE_SOCKET_FILTER,
    );
    put_u32(
        &mut attr,
        abi::BPF_PROG_LOAD_INSN_CNT,
        u32::try_from(insns.len()).expect("insn cnt"),
    );
    put_u64(&mut attr, abi::BPF_PROG_LOAD_INSNS, ptr_u64(insns.as_ptr()));
    put_u64(
        &mut attr,
        abi::BPF_PROG_LOAD_LICENSE,
        ptr_u64(license.as_ptr()),
    );
    let copy_len = name.len().min(abi::BPF_OBJ_NAME_LEN);
    attr[abi::BPF_PROG_LOAD_PROG_NAME..abi::BPF_PROG_LOAD_PROG_NAME + copy_len]
        .copy_from_slice(&name[..copy_len]);
    let fd = syscall(abi::BPF_PROG_LOAD, &attr);
    assert!((3..=64).contains(&fd), "PROG_LOAD 应返回 fd, got {fd}");
    u32::try_from(fd).expect("prog fd")
}

fn prog_id(fd: u32) -> u32 {
    let mut info = [0u8; abi::BPF_PROG_INFO_SIZE];
    let attr = obj_info_attr(
        fd,
        u32::try_from(abi::BPF_PROG_INFO_SIZE).expect("BPF_PROG_INFO_SIZE 应可适配 u32"),
        ptr_u64(info.as_mut_ptr()),
    );
    assert_eq!(syscall(abi::BPF_OBJ_GET_INFO_BY_FD, &attr), 0);
    assert_eq!(get_u32(&attr, abi::BPF_OBJ_GET_INFO_INFO_LEN), 232);
    assert_eq!(
        get_u32(&info, abi::BPF_PROG_INFO_TYPE),
        abi::BPF_PROG_TYPE_SOCKET_FILTER
    );
    get_u32(&info, abi::BPF_PROG_INFO_ID)
}

#[test]
fn obj_pin_get_abi_layout_is_locked() {
    assert_eq!(abi::BPF_OBJ_PIN, 6);
    assert_eq!(abi::BPF_OBJ_GET, 7);
    assert_eq!(abi::BPF_OBJ_PIN_ATTR_MIN_SIZE, 16);
    assert_eq!(abi::BPF_OBJ_PIN_PATHNAME, 0);
    assert_eq!(abi::BPF_OBJ_PIN_BPF_FD, 8);
    assert_eq!(abi::BPF_OBJ_PIN_FILE_FLAGS, 12);
    assert_eq!(abi::BPF_OBJ_GET_ATTR_MIN_SIZE, 16);
    assert_eq!(abi::BPF_OBJ_GET_PATHNAME, 0);
    assert_eq!(abi::BPF_OBJ_GET_FILE_FLAGS, 8);
    assert_eq!(abi::BPF_OBJ_GET_STRUCT_END, 12);
    assert_eq!(abi::BPF_F_RDONLY, 1 << 3);
    assert_eq!(abi::BPF_F_WRONLY, 1 << 4);
    assert_eq!(fs::FsType::from_name("bpffs"), fs::FsType::BpfFs);
    assert_eq!(fs::FsType::BpfFs.as_str(), "bpffs");
    assert!(fs::FsType::BpfFs.is_nodev());
}

#[test]
fn bpffs_mount_through_registry_binds_real_filesystem() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    assert!(VFS_MANAGER.is_mount_point(MOUNT), "bpffs 挂载点应已登记");
    let (mount_idx, fs_type, fs) = VFS_MANAGER
        .resolve_mount_fs("/sys/fs/bpf/demo/map0")
        .expect("路径必须归并到 bpffs 挂载");
    assert_eq!(fs_type, fs::FsType::BpfFs);
    assert!(fs.is_some(), "挂载点必须绑定 trait object");
    assert_eq!(
        VFS_MANAGER.get_relative_path("/sys/fs/bpf/demo/map0", mount_idx),
        "demo/map0"
    );
    assert_eq!(
        fs.expect("bpffs fs").name(),
        "bpffs",
        "注册表解析出的后端名称必须是 bpffs"
    );
    assert_eq!(fs::vfs_mount_safe("/tmp/not-bpffs", "notbpffs"), -95);
}

#[test]
fn map_pin_get_close_and_unpin_lifecycle() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpf8-map-pin");
    assert_eq!(
        mounted_bpffs().fs_mkdir("m8", SubjectId::new(PWM)),
        Ok(()),
        "创建 pin 子目录"
    );

    let fd = create_map(b"pinned_map");
    let id = map_id(fd);
    let key = 7u32.to_ne_bytes();
    let value = 0x1122_3344_5566_7788u64.to_ne_bytes();
    let upd = map_update_attr(fd, ptr_u64(key.as_ptr()), ptr_u64(value.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd), 0);

    let path1 = b"/sys/fs/bpf/m8/map1\0";
    let pin1 = obj_pin_attr(path1, fd, 0);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &pin1), 0, "map pin 应成功");
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &pin1),
        -17,
        "同路径重复 pin 必须 EEXIST"
    );

    // 关闭原 fd：pin 持有 Arc 引用，对象仍可通过 BPF_OBJ_GET 取回.
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
    let get1 = obj_get_attr(path1, 0);
    let fd_from_pin = syscall(abi::BPF_OBJ_GET, &get1);
    assert!(
        (3..=64).contains(&fd_from_pin),
        "GET 应返回 fd, got {fd_from_pin}"
    );
    let fd_from_pin = u32::try_from(fd_from_pin).expect("pin fd");
    assert_eq!(map_id(fd_from_pin), id, "取回对象必须与原 map 同一对象");

    let mut out = [0u8; 8];
    let look = map_lookup_attr(
        fd_from_pin,
        ptr_u64(key.as_ptr()),
        ptr_u64(out.as_mut_ptr()),
    );
    assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &look), 0);
    assert_eq!(out, value, "pin/get 后元素内容必须保留");

    // 同一对象可 pin 到多个路径；GET 得到的新 fd 共享底层 Arc.
    let path2 = b"/sys/fs/bpf/m8/map2\0";
    let pin2 = obj_pin_attr(path2, fd_from_pin, 0);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &pin2), 0);
    let get2 = obj_get_attr(path2, 0);
    let fd2 = u32::try_from(syscall(abi::BPF_OBJ_GET, &get2)).expect("map2 fd");
    assert_eq!(map_id(fd2), id);
    assert_eq!(close_syscall(i32::try_from(fd2).expect("fd2")), Ok(0));

    // 非空目录不可 rmdir；取消两个 pin 后可回收.
    assert_eq!(
        mounted_bpffs().fs_rmdir("m8", SubjectId::new(PWM)),
        Err(KernelError::NotEmpty)
    );
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/m8/map1", PWM), 0);
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/m8/map2", PWM), 0);
    assert_eq!(
        syscall(abi::BPF_OBJ_GET, &get1),
        -2,
        "取消 pin 后 GET 必须 ENOENT"
    );
    assert_eq!(
        mounted_bpffs().fs_rmdir("m8", SubjectId::new(PWM)),
        Ok(()),
        "空目录应可回收"
    );
    assert_eq!(
        close_syscall(i32::try_from(fd_from_pin).expect("fd")),
        Ok(0)
    );
}

fn map_delete_attr(map_fd: u32, key_ptr: u64) -> [u8; 16] {
    let mut attr = [0u8; 16];
    put_u32(&mut attr, abi::BPF_MAP_ELEM_MAP_FD, map_fd);
    put_u64(&mut attr, abi::BPF_MAP_ELEM_KEY, key_ptr);
    attr
}

fn bpffs_metadata_rename_and_prog_view_contracts(fs_ref: &MountFsRef, map_fd: u32) {
    // 路径级 chmod/chown + rename 元数据保持.
    assert_eq!(
        fs_ref.fs_chmod("v10/map", 0o400, SubjectId::new(PWM)),
        Ok(())
    );
    assert_eq!(
        fs_ref.fs_chown(
            "v10/map",
            SubjectId::new(42),
            SubjectId::new(43),
            SubjectId::new(PWM)
        ),
        Ok(())
    );
    let stat = fs_ref
        .fs_stat("v10/map", SubjectId::new(PWM))
        .expect("chmod/chown stat");
    assert_eq!(stat.perm, 0o400);
    assert_eq!(stat.owner_pwm, 42);
    assert_eq!(stat.group_pwm, 43);

    assert_eq!(
        fs_ref.fs_rename("v10/map", "v10/map2", SubjectId::new(PWM)),
        Ok(())
    );
    assert_eq!(
        fs_ref.fs_stat("v10/map", SubjectId::new(PWM)).err(),
        Some(KernelError::FileNotFound)
    );
    let moved = fs_ref
        .fs_stat("v10/map2", SubjectId::new(PWM))
        .expect("renamed pin stat");
    assert_eq!(moved.perm, 0o400);
    assert_eq!(moved.owner_pwm, 42);

    // 目录 rename 重写后代 pin；禁止移入自身子树.
    assert_eq!(fs_ref.fs_mkdir("v10/sub", SubjectId::new(PWM)), Ok(()));
    let sub_pin = b"/sys/fs/bpf/v10/sub/pin\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(sub_pin, map_fd, 0)),
        0
    );
    assert_eq!(
        fs_ref.fs_rename("v10/sub", "v10/sub2", SubjectId::new(PWM)),
        Ok(())
    );
    assert_eq!(
        fs_ref.fs_stat("v10/sub/pin", SubjectId::new(PWM)).err(),
        Some(KernelError::FileNotFound)
    );
    assert!(
        fs_ref.fs_stat("v10/sub2/pin", SubjectId::new(PWM)).is_ok(),
        "目录 rename 后后代 pin 必须在目标路径可见"
    );
    assert_eq!(
        fs_ref.fs_rename("v10/sub2", "v10/sub2/inside", SubjectId::new(PWM)),
        Err(KernelError::InvalidArgument)
    );

    // pinned prog 普通 open 按 Linux 语义返回 EIO.
    let prog_fd = load_socket_filter(b"view_prog");
    let prog_path = b"/sys/fs/bpf/v10/prog\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(prog_path, prog_fd, 0)),
        0
    );
    let prog_open = fs::vfs_open_safe("/sys/fs/bpf/v10/prog", VfsOpenFlags::RDONLY.bits(), PWM);
    assert_eq!(prog_open, -5, "pinned prog 普通 open 必须 EIO");

    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/v10/map2", PWM), 0);
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/v10/sub2/pin", PWM), 0);
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/v10/prog", PWM), 0);
    assert_eq!(fs_ref.fs_rmdir("v10/sub2", SubjectId::new(PWM)), Ok(()));
    assert_eq!(fs_ref.fs_rmdir("v10", SubjectId::new(PWM)), Ok(()));
    assert_eq!(close_syscall(i32::try_from(map_fd).expect("map fd")), Ok(0));
    assert_eq!(
        close_syscall(i32::try_from(prog_fd).expect("prog fd")),
        Ok(0)
    );
}

#[test]
fn bpffs_file_view_readdir_and_metadata_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpf10-view");
    let fs_ref = mounted_bpffs();
    assert_eq!(fs_ref.fs_mkdir("v10", SubjectId::new(PWM)), Ok(()));

    let map_fd = create_map(b"view_map");
    let key = 0x0102_0304u32.to_ne_bytes();
    let value = [0xaau8, 0xbb, 0xcc, 0xdd, 0x11, 0x22, 0x33, 0x44];
    let upd = map_update_attr(map_fd, ptr_u64(key.as_ptr()), ptr_u64(value.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd), 0);
    let pin_path = b"/sys/fs/bpf/v10/map\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(pin_path, map_fd, 0)),
        0
    );

    let stat = fs_ref
        .fs_stat("v10/map", SubjectId::new(PWM))
        .expect("pin stat");
    assert_eq!(stat.perm, 0o600);
    assert_eq!(stat.mode, 0o100_600);
    assert_eq!(stat.owner_pwm, PWM);
    assert_eq!(stat.file_type, fs::VfsFileType::File.as_u8());

    // 目录 open + readdir 枚举直属 pin.
    let dir_fd = fs::vfs_open_safe("/sys/fs/bpf/v10", VfsOpenFlags::RDONLY.bits(), PWM);
    assert!(dir_fd >= 0, "bpffs 目录 open 应成功, got {dir_fd}");
    let dir_fd = u32::try_from(dir_fd).expect("dir fd");
    let mut names = Vec::new();
    loop {
        let mut entry = VfsDirEntry::new();
        let n = vfs_readdir_safe(dir_fd, &mut entry);
        if n <= 0 {
            break;
        }
        names.push(entry.get_name().to_string());
    }
    assert_eq!(names, vec!["map".to_string()]);
    assert_eq!(fs::vfs_close_safe(dir_fd), 0);

    // pinned map 只读 open + read 输出调试视图；写/截断 fail-closed.
    let map_view = fs::vfs_open_safe("/sys/fs/bpf/v10/map", VfsOpenFlags::RDONLY.bits(), PWM);
    assert!(map_view >= 0, "pin map 只读 open 应成功, got {map_view}");
    let map_view = u32::try_from(map_view).expect("map view fd");
    let mut buf = vec![0u8; 8192];
    let n = fs::vfs_read_safe(map_view, &mut buf);
    assert!(n > 0, "read 应返回调试视图, got {n}");
    let text = String::from_utf8_lossy(&buf[..usize::try_from(n).expect("read len")]);
    assert!(text.contains("WARNING"), "调试视图头缺失: {text}");
    assert!(text.contains("key=04030201"), "调试视图缺 key: {text}");
    assert!(
        text.contains("value=aabbccdd11223344"),
        "调试视图缺 value: {text}"
    );
    assert_eq!(
        fs::vfs_write_safe(map_view, b"x"),
        -edgine::kernel::privileged::syscall::Errno::Ebadf.as_i32(),
        "只读 open 的写必须 EBADF"
    );
    assert_eq!(vfs_seek_safe(map_view, 0, 0), 0);
    assert_eq!(fs::vfs_close_safe(map_view), 0);

    // 只写 open 允许打开（写入后端不支持），但读必须 EBADF、写 EOPNOTSUPP.
    let write_fd = fs::vfs_open_safe("/sys/fs/bpf/v10/map", VfsOpenFlags::WRONLY.bits(), PWM);
    assert!(write_fd >= 0, "pin map 只写 open 应成功, got {write_fd}");
    let write_fd = u32::try_from(write_fd).expect("write fd");
    let mut rbuf = [0u8; 16];
    assert_eq!(
        fs::vfs_read_safe(write_fd, &mut rbuf),
        -edgine::kernel::privileged::syscall::Errno::Ebadf.as_i32(),
        "只写 open 的读必须 EBADF"
    );
    assert_eq!(
        fs::vfs_write_safe(write_fd, b"x"),
        -edgine::kernel::privileged::syscall::Errno::Enotsup.as_i32(),
        "bpffs pinned 文件写必须 EOPNOTSUPP"
    );
    assert_eq!(fs::vfs_close_safe(write_fd), 0);

    let trunc_fd = fs::vfs_open_safe(
        "/sys/fs/bpf/v10/map",
        VfsOpenFlags::RDWR.bits() | VfsOpenFlags::TRUNC.bits(),
        PWM,
    );
    assert_eq!(trunc_fd, -95, "bpffs open(O_TRUNC) 必须 EOPNOTSUPP");

    bpffs_metadata_rename_and_prog_view_contracts(&fs_ref, map_fd);
}

#[test]
fn obj_get_access_modes_enforce_map_ops() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpf10-access");
    let fs_ref = mounted_bpffs();
    assert_eq!(fs_ref.fs_mkdir("a10", SubjectId::new(PWM)), Ok(()));
    let map_fd = create_map(b"access_map");
    let key = [1u8, 0, 0, 0];
    let v1 = [0x11u8; 8];
    let v2 = [0x22u8; 8];
    let path = b"/sys/fs/bpf/a10/m\0";
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(path, map_fd, 0)), 0);

    // BPF_F_RDONLY: lookup 可，update/delete EPERM, info 可.
    let get_ro = syscall(abi::BPF_OBJ_GET, &obj_get_attr(path, abi::BPF_F_RDONLY));
    let ro_fd = u32::try_from(get_ro).expect("rdonly fd");
    let upd_orig = map_update_attr(map_fd, ptr_u64(key.as_ptr()), ptr_u64(v1.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd_orig), 0);
    let mut out = [0u8; 8];
    let lookup = map_lookup_attr(ro_fd, ptr_u64(key.as_ptr()), ptr_u64(out.as_mut_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &lookup), 0);
    assert_eq!(out, v1);
    let upd = map_update_attr(ro_fd, ptr_u64(key.as_ptr()), ptr_u64(v2.as_ptr()));
    assert_eq!(
        syscall(abi::BPF_MAP_UPDATE_ELEM, &upd),
        -1,
        "只读 fd update 必须 EPERM"
    );
    let del = map_delete_attr(ro_fd, ptr_u64(key.as_ptr()));
    assert_eq!(
        syscall(abi::BPF_MAP_DELETE_ELEM, &del),
        -1,
        "只读 fd delete 必须 EPERM"
    );
    assert_eq!(map_id(ro_fd), map_id(map_fd));
    assert_eq!(close_syscall(i32::try_from(ro_fd).expect("ro fd")), Ok(0));

    // BPF_F_WRONLY: lookup EPERM，update/delete 可.
    let get_wo = syscall(abi::BPF_OBJ_GET, &obj_get_attr(path, abi::BPF_F_WRONLY));
    let wo_fd = u32::try_from(get_wo).expect("wronly fd");
    let mut out2 = [0u8; 8];
    let lookup2 = map_lookup_attr(wo_fd, ptr_u64(key.as_ptr()), ptr_u64(out2.as_mut_ptr()));
    assert_eq!(
        syscall(abi::BPF_MAP_LOOKUP_ELEM, &lookup2),
        -1,
        "只写 fd lookup 必须 EPERM"
    );
    let upd2 = map_update_attr(wo_fd, ptr_u64(key.as_ptr()), ptr_u64(v2.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd2), 0);
    let del2 = map_delete_attr(wo_fd, ptr_u64(key.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_DELETE_ELEM, &del2), 0);
    assert_eq!(close_syscall(i32::try_from(wo_fd).expect("wo fd")), Ok(0));

    // 默认 GET = 读写.
    let get_default = syscall(abi::BPF_OBJ_GET, &obj_get_attr(path, 0));
    let default_fd = u32::try_from(get_default).expect("default fd");
    let upd3 = map_update_attr(default_fd, ptr_u64(key.as_ptr()), ptr_u64(v1.as_ptr()));
    assert_eq!(syscall(abi::BPF_MAP_UPDATE_ELEM, &upd3), 0);
    let lookup3 = map_lookup_attr(
        default_fd,
        ptr_u64(key.as_ptr()),
        ptr_u64(out2.as_mut_ptr()),
    );
    assert_eq!(syscall(abi::BPF_MAP_LOOKUP_ELEM, &lookup3), 0);
    assert_eq!(out2, v1);
    assert_eq!(
        close_syscall(i32::try_from(default_fd).expect("default fd")),
        Ok(0)
    );

    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/a10/m", PWM), 0);
    assert_eq!(fs_ref.fs_rmdir("a10", SubjectId::new(PWM)), Ok(()));
    assert_eq!(close_syscall(i32::try_from(map_fd).expect("map fd")), Ok(0));
}

#[test]
fn prog_pin_get_round_trip() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpf8-prog-pin");
    assert_eq!(mounted_bpffs().fs_mkdir("p8", SubjectId::new(PWM)), Ok(()));
    let fd = load_socket_filter(b"pinned_prog");
    let id = prog_id(fd);
    let path = b"/sys/fs/bpf/p8/prog1\0";
    let pin = obj_pin_attr(path, fd, 0);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &pin), 0);
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));

    let get = obj_get_attr(path, 0);
    let got = u32::try_from(syscall(abi::BPF_OBJ_GET, &get)).expect("prog from pin");
    assert_eq!(prog_id(got), id, "GET 必须取回同一 prog 对象");
    assert_eq!(close_syscall(i32::try_from(got).expect("got")), Ok(0));
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/p8/prog1", PWM), 0);
    assert_eq!(syscall(abi::BPF_OBJ_GET, &get), -2);
    assert_eq!(mounted_bpffs().fs_rmdir("p8", SubjectId::new(PWM)), Ok(()));
}

#[test]
fn obj_pin_get_fail_closed_contracts() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpf8-errors");
    assert_eq!(mounted_bpffs().fs_mkdir("e8", SubjectId::new(PWM)), Ok(()));
    let fd = create_map(b"err_map");
    let valid = b"/sys/fs/bpf/e8/obj\0";

    // attr 太短 / 尾部非零.
    let short = obj_pin_attr(valid, fd, 0);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &short[..8]), -22);
    let mut tail = [0u8; 24];
    tail[..16].copy_from_slice(&obj_pin_attr(valid, fd, 0));
    tail[16] = 1;
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &tail), -22);
    let mut get_tail = [0u8; 24];
    get_tail[..16].copy_from_slice(&obj_get_attr(valid, 0));
    get_tail[20] = 1;
    assert_eq!(syscall(abi::BPF_OBJ_GET, &get_tail), -22);
    // GET 的 12..16 是对齐填充，也必须为 0.
    let mut get_pad = obj_get_attr(valid, 0);
    get_pad[12] = 1;
    assert_eq!(syscall(abi::BPF_OBJ_GET, &get_pad), -22);

    // PIN 不接受只读/只写文件标志（Linux 语义），任何非零值 EINVAL；
    // GET 接受 0/RDONLY/WRONLY，矛盾组合或未知位 EINVAL.
    let unknown_flag = obj_pin_attr(valid, fd, 1 << 9);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &unknown_flag), -22);
    let rdonly = obj_pin_attr(valid, fd, abi::BPF_F_RDONLY);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &rdonly), -22);
    let both = obj_pin_attr(valid, fd, abi::BPF_F_RDONLY | abi::BPF_F_WRONLY);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &both), -22);
    let get_rdonly = obj_get_attr(valid, abi::BPF_F_RDONLY);
    assert_eq!(syscall(abi::BPF_OBJ_GET, &get_rdonly), -2);
    let get_both = obj_get_attr(valid, abi::BPF_F_RDONLY | abi::BPF_F_WRONLY);
    assert_eq!(syscall(abi::BPF_OBJ_GET, &get_both), -22);
    let get_unknown = obj_get_attr(valid, 1 << 9);
    assert_eq!(syscall(abi::BPF_OBJ_GET, &get_unknown), -22);

    // 非法 fd / 非法路径 / 未挂载路径.
    let bad_fd = obj_pin_attr(valid, 999, 0);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &bad_fd), -9);
    let mut null_path = obj_pin_attr(valid, fd, 0);
    put_u64(&mut null_path, abi::BPF_OBJ_PIN_PATHNAME, 0);
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &null_path), -14);
    let empty_path = b"\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(empty_path, fd, 0)),
        -22
    );
    let non_bpffs = b"/tmp/not-bpffs/obj\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(non_bpffs, fd, 0)),
        -22,
        "非 bpffs 挂载路径必须 EINVAL"
    );
    assert_eq!(syscall(abi::BPF_OBJ_GET, &obj_get_attr(non_bpffs, 0)), -22);

    // 路径层级错误：根/目录、缺失父目录、以 pin 为父、缺失对象.
    let root = b"/sys/fs/bpf\0";
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(root, fd, 0)), -21);
    assert_eq!(syscall(abi::BPF_OBJ_GET, &obj_get_attr(root, 0)), -21);
    let dir = b"/sys/fs/bpf/e8\0";
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(dir, fd, 0)), -17);
    assert_eq!(syscall(abi::BPF_OBJ_GET, &obj_get_attr(dir, 0)), -21);
    let missing_parent = b"/sys/fs/bpf/e8/no-such/obj\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(missing_parent, fd, 0)),
        -2
    );
    let missing_obj = b"/sys/fs/bpf/e8/missing\0";
    assert_eq!(syscall(abi::BPF_OBJ_GET, &obj_get_attr(missing_obj, 0)), -2);
    let pin_path = b"/sys/fs/bpf/e8/p\0";
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(pin_path, fd, 0)), 0);
    let under_pin = b"/sys/fs/bpf/e8/p/child\0";
    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(under_pin, fd, 0)),
        -20,
        "以 pinned 叶节点为父目录必须 ENOTDIR"
    );
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/e8/p", PWM), 0);
    assert_eq!(mounted_bpffs().fs_rmdir("e8", SubjectId::new(PWM)), Ok(()));
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
}

#[test]
fn obj_pin_get_requires_bpf_capability() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpf8-cap-gate");
    assert_eq!(mounted_bpffs().fs_mkdir("c8", SubjectId::new(PWM)), Ok(()));
    let fd = create_map(b"cap_map");
    let path = b"/sys/fs/bpf/c8/m\0";
    assert_eq!(syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(path, fd, 0)), 0);

    let table = identity::get_table();
    let note = "bpf8-cap-user";
    let password = "bpf8-cap-password";
    let pwm = table.create(password, note, 0).expect("测试身份创建应成功");
    session::login(note, password).expect("测试身份登录应成功");
    assert_eq!(session::get_current_pwm(), pwm);

    assert_eq!(
        syscall(abi::BPF_OBJ_PIN, &obj_pin_attr(path, fd, 0)),
        -1,
        "无 SYSTEM_CAP_BPF 身份 PIN 必须 EPERM"
    );
    assert_eq!(
        syscall(abi::BPF_OBJ_GET, &obj_get_attr(path, 0)),
        -1,
        "无 SYSTEM_CAP_BPF 身份 GET 必须 EPERM"
    );
    assert_eq!(
        mounted_bpffs().fs_unlink("c8/m", SubjectId::new(pwm)),
        Err(KernelError::PermissionDenied),
        "bpffs 取消 pin 路径也必须要求 SYSTEM_CAP_BPF"
    );
    session::logout();
    assert_eq!(session::get_current_pwm(), 0);

    // 能力门拒绝后 pin 仍完整存在，bootstrap 身份可正常取回.
    let got = syscall(abi::BPF_OBJ_GET, &obj_get_attr(path, 0));
    assert!(got >= 3, "bootstrap PWM 0 应可 GET, got {got}");
    assert_eq!(close_syscall(i32::try_from(got).expect("got")), Ok(0));
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/c8/m", PWM), 0);
    assert_eq!(mounted_bpffs().fs_rmdir("c8", SubjectId::new(PWM)), Ok(()));
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
    table.delete(pwm).expect("测试身份清理应成功");
}

fn read_repo(rel: &str) -> String {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("repo root");
    std::fs::read_to_string(root.join(rel)).unwrap_or_else(|_| panic!("读 {rel}"))
}

#[test]
fn scm_rights_generic_open_file_and_bpf_gate_contracts() {
    let sys = read_repo("src/kernel/functions/net/syscall.rs");
    assert!(
        sys.contains("vfs_get_fd_handle_ref"),
        "SCM_RIGHTS 必须对任意 OpenFile 增引用"
    );
    assert!(
        sys.contains("uds::ScmRights::from_handles"),
        "发送端句柄集合必须走统一引用计数"
    );
    assert!(
        sys.contains("for &rest in &rights.handles()[installed_count..]")
            && sys.contains("OPEN_FILE_TABLE.close(rest)"),
        "fd 表安装失败必须释放未安装的 BPF/通用句柄引用"
    );
    assert!(sys.contains("close_installed_fds(&installed[..installed_count])"));

    let ebpf_src = read_repo("src/kernel/functions/debug/ebpf.rs");
    let gate = ebpf_src
        .find("if !current_has_bpf_capability()")
        .expect("bpf_syscall 权限门必须存在");
    let dispatch = ebpf_src.find("match cmd_u32").expect("命令分派必须存在");
    assert!(gate < dispatch, "权限门必须先于 BPF_OBJ_PIN/GET 命令解析");
    assert!(ebpf_src.contains("abi::BPF_OBJ_PIN => bpf_cmd_obj_pin"));
    assert!(ebpf_src.contains("abi::BPF_OBJ_GET => bpf_cmd_obj_get"));
    assert!(
        ebpf_src.contains("FsType::BpfFs"),
        "路径解析必须校验 bpffs 挂载类型"
    );
    assert!(
        ebpf_src.contains("fs.fs_bpf_get(&rel)") && ebpf_src.contains("install_bpf_file(file)"),
        "BPF_OBJ_GET 必须按路径所属挂载实例取回对象并重建 fd"
    );
    assert!(
        ebpf_src.contains("resolve_bpffs_mount")
            && ebpf_src.contains("fs.fs_bpf_pin(&rel, obj, subject)"),
        "BPF_OBJ_PIN 必须解析 bpffs 挂载实例再写入实例内 pin 表"
    );
    let probe = read_repo("src/user/init-test/src/bpf_probe.rs");
    assert!(
        probe.contains("scm_rights"),
        "用户态探针必须覆盖 BPF fd 跨进程 SCM_RIGHTS"
    );
    assert!(
        probe.contains("BPF] PASS") || probe.contains("[BPF] PASS"),
        "探针必须输出明确 PASS 标记"
    );
}
