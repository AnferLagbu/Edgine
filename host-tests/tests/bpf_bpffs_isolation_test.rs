//! BPF-9: bpffs 每挂载 superblock 状态与挂载命名空间隔离回归锁.
//!
//! 覆盖:
//! - 同命名空间内两次独立 `mount("bpffs")` 得到不同 `BpfFs` 实例，目录/pin
//!   表互不可见，同一对象可分别 pin 到两边且生命周期互不影响；
//! - `unshare(CLONE_NEWNS)` 克隆挂载命名空间时复制同一 `Arc<dyn FileSystem>`，
//!   子命名空间仍看到父命名空间已有 pin；
//! - 子命名空间卸载 bpffs 不影响父命名空间 pin；在子命名空间同一路径重新挂载
//!   bpffs 会得到全新实例，同一路径 suffix 不继承父实例的 pin；
//! - 路径解析经挂载表拿到实例绑定，证明无全局静态 pin 表旁路。

use std::sync::{Mutex, Once};

use edgine::kernel::functions::debug::ebpf;
use edgine::kernel::functions::fs::open::close_syscall;
use edgine::kernel::functions::fs::{
    self, FsType, MountFsRef, SubjectId, VFS_MANAGER, vfs_mount_safe, vfs_unlink_safe,
};
use edgine::kernel::functions::proc::namespace::unshare_syscall;
use edgine::kernel::privileged::proc::namespace::CLONE_NEWNS;
use edgine::kernel::privileged::proc::{PROCESS_TABLE, Process, Scheduler};
use edgine_abi::bpf as abi;

static GLOBAL: Mutex<()> = Mutex::new(());
static INIT: Once = Once::new();

const MOUNT_A: &str = "/sys/fs/bpf";
const MOUNT_B: &str = "/sys/fs/bpf-b";
const PWM: u64 = 0;

struct TestProc {
    pid: u32,
    active: bool,
}

impl TestProc {
    fn new(name: &str) -> Self {
        let pid = PROCESS_TABLE
            .allocate_pid()
            .expect("PROCESS_TABLE.allocate_pid 失败");
        let proc = Box::new(Process::new(pid, name, None));
        PROCESS_TABLE.insert(Box::into_raw(proc));
        Scheduler::set_current(pid);
        Self { pid, active: true }
    }

    fn activate(&mut self) {
        Scheduler::set_current(self.pid);
        self.active = true;
    }
}

impl Drop for TestProc {
    fn drop(&mut self) {
        PROCESS_TABLE.remove_and_free(self.pid);
        if self.active {
            Scheduler::set_current(0);
        }
    }
}

fn init_once() {
    INIT.call_once(|| {
        ebpf::init();
        fs::init();
        VFS_MANAGER.init();
        assert_eq!(
            vfs_mount_safe(MOUNT_A, "bpffs"),
            0,
            "mount(\"bpffs\") 到 MOUNT_A 必须成功"
        );
        assert_eq!(
            vfs_mount_safe(MOUNT_B, "bpffs"),
            0,
            "第二次独立 mount(\"bpffs\") 到 MOUNT_B 必须成功"
        );
    });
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

fn create_map(name: &[u8]) -> u32 {
    let mut attr = [0u8; 48];
    put_u32(
        &mut attr,
        abi::BPF_MAP_CREATE_MAP_TYPE,
        abi::BPF_MAP_TYPE_HASH,
    );
    put_u32(&mut attr, abi::BPF_MAP_CREATE_KEY_SIZE, 4);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_VALUE_SIZE, 8);
    put_u32(&mut attr, abi::BPF_MAP_CREATE_MAX_ENTRIES, 4);
    let copy_len = name.len().min(abi::BPF_OBJ_NAME_LEN);
    attr[abi::BPF_MAP_CREATE_MAP_NAME..abi::BPF_MAP_CREATE_MAP_NAME + copy_len]
        .copy_from_slice(&name[..copy_len]);
    let fd = syscall(abi::BPF_MAP_CREATE, &attr);
    assert!((3..=64).contains(&fd), "MAP_CREATE 应返回 fd, got {fd}");
    u32::try_from(fd).expect("fd")
}

fn obj_get(path: &str) -> i64 {
    let mut path_c = path.as_bytes().to_vec();
    path_c.push(0);
    let mut attr = [0u8; 16];
    put_u64(
        &mut attr,
        abi::BPF_OBJ_GET_PATHNAME,
        ptr_u64(path_c.as_ptr()),
    );
    syscall(abi::BPF_OBJ_GET, &attr)
}

fn obj_pin(path: &str, fd: u32, flags: u32) -> i64 {
    let mut path_c = path.as_bytes().to_vec();
    path_c.push(0);
    let mut attr = [0u8; 16];
    put_u64(
        &mut attr,
        abi::BPF_OBJ_PIN_PATHNAME,
        ptr_u64(path_c.as_ptr()),
    );
    put_u32(&mut attr, abi::BPF_OBJ_PIN_BPF_FD, fd);
    put_u32(&mut attr, abi::BPF_OBJ_PIN_FILE_FLAGS, flags);
    syscall(abi::BPF_OBJ_PIN, &attr)
}

fn map_id(fd: u32) -> u32 {
    let mut info = [0u8; abi::BPF_MAP_INFO_SIZE];
    let mut attr = [0u8; 16];
    put_u32(&mut attr, abi::BPF_OBJ_GET_INFO_BPF_FD, fd);
    put_u32(
        &mut attr,
        abi::BPF_OBJ_GET_INFO_INFO_LEN,
        u32::try_from(abi::BPF_MAP_INFO_SIZE).expect("BPF_MAP_INFO_SIZE 应可适配 u32"),
    );
    put_u64(
        &mut attr,
        abi::BPF_OBJ_GET_INFO_INFO,
        ptr_u64(info.as_mut_ptr()),
    );
    assert_eq!(syscall(abi::BPF_OBJ_GET_INFO_BY_FD, &attr), 0);
    get_u32(&info, abi::BPF_MAP_INFO_ID)
}

fn close_fd(fd: i64) {
    let fd = u32::try_from(fd).expect("fd 必须为非负");
    assert_eq!(close_syscall(i32::try_from(fd).expect("fd")), Ok(0));
}

fn mounted_bpffs(path: &str) -> MountFsRef {
    let probe = format!("{path}/probe");
    let (_, fs_type, fs) = VFS_MANAGER
        .resolve_mount_fs(&probe)
        .unwrap_or_else(|| panic!("{path} 必须已挂载 bpffs"));
    assert_eq!(fs_type, FsType::BpfFs);
    fs.expect("bpffs 挂载必须绑定实例")
}

#[test]
fn separate_bpffs_mounts_have_independent_directory_and_pin_tables() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();
    let _proc = TestProc::new("bpffs-separate-mounts");

    let fs_a = mounted_bpffs(MOUNT_A);
    let fs_b = mounted_bpffs(MOUNT_B);
    assert!(
        !fs_a.same_object(&fs_b),
        "两次独立 mount(\"bpffs\") 必须得到不同 superblock 实例"
    );

    let map_fd = create_map(b"iso_map");
    let expected_id = map_id(map_fd);

    // 目录表隔离: 同名目录只在各自挂载实例内可见/可创建.
    assert_eq!(fs_a.fs_mkdir("iso", SubjectId::new(PWM)), Ok(()));
    assert_eq!(fs_b.fs_mkdir("iso", SubjectId::new(PWM)), Ok(()));
    assert_eq!(obj_get("/sys/fs/bpf/iso/m"), -2);
    assert_eq!(obj_get("/sys/fs/bpf-b/iso/m"), -2);

    // 同一对象可分别 pin 到两个挂载实例; 一边存在不影响另一边查找.
    assert_eq!(obj_pin("/sys/fs/bpf/iso/m", map_fd, 0), 0);
    assert_eq!(
        obj_get("/sys/fs/bpf-b/iso/m"),
        -2,
        "MOUNT_A 的 pin 不得泄漏到 MOUNT_B"
    );
    let got_a = obj_get("/sys/fs/bpf/iso/m");
    assert!(got_a >= 3, "MOUNT_A pin 应可 GET 重建 fd, got {got_a}");
    assert_eq!(map_id(u32::try_from(got_a).expect("fd")), expected_id);
    close_fd(got_a);

    assert_eq!(obj_pin("/sys/fs/bpf-b/iso/m", map_fd, 0), 0);
    let got_b = obj_get("/sys/fs/bpf-b/iso/m");
    assert!(got_b >= 3, "MOUNT_B pin 应可 GET 重建 fd, got {got_b}");
    assert_eq!(map_id(u32::try_from(got_b).expect("fd")), expected_id);
    close_fd(got_b);

    // 生命周期隔离: 删除 MOUNT_A 的 pin 不回收 MOUNT_B 的 pin.
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/iso/m", PWM), 0);
    assert_eq!(obj_get("/sys/fs/bpf/iso/m"), -2);
    let got_b_after = obj_get("/sys/fs/bpf-b/iso/m");
    assert!(got_b_after >= 3, "MOUNT_A unpin 不得影响 MOUNT_B");
    assert_eq!(map_id(u32::try_from(got_b_after).expect("fd")), expected_id);
    close_fd(got_b_after);

    assert_eq!(vfs_unlink_safe("/sys/fs/bpf-b/iso/m", PWM), 0);
    assert_eq!(fs_a.fs_rmdir("iso", SubjectId::new(PWM)), Ok(()));
    assert_eq!(fs_b.fs_rmdir("iso", SubjectId::new(PWM)), Ok(()));
    close_fd(i64::from(map_fd));
}

#[test]
fn cloned_mount_namespace_shares_bpffs_instance_and_child_remount_isolates() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    init_once();

    let mut parent = TestProc::new("bpffs-ns-parent");
    let parent_fs = mounted_bpffs(MOUNT_A);
    assert_eq!(parent_fs.fs_mkdir("ns", SubjectId::new(PWM)), Ok(()));

    let parent_map = create_map(b"parent_map");
    let parent_map_id = map_id(parent_map);
    assert_eq!(obj_pin("/sys/fs/bpf/ns/m", parent_map, 0), 0);

    // 新进程初始仍在 init mount namespace; unshare 克隆挂载表并复制 Arc.
    let mut child = TestProc::new("bpffs-ns-child");
    assert_eq!(unshare_syscall(CLONE_NEWNS), 0);
    let got_shared = obj_get("/sys/fs/bpf/ns/m");
    assert!(
        got_shared >= 3,
        "克隆命名空间必须共享同一 bpffs 实例并看到父 pin, got {got_shared}"
    );
    assert_eq!(
        map_id(u32::try_from(got_shared).expect("fd")),
        parent_map_id
    );
    close_fd(got_shared);

    // 子命名空间卸载 bpffs: 父命名空间仍持有同一实例的挂载引用.
    VFS_MANAGER
        .unmount(MOUNT_A)
        .expect("子命名空间卸载 bpffs 应成功");
    assert_eq!(
        obj_get("/sys/fs/bpf/ns/m"),
        -22,
        "卸载后路径不再属于 bpffs, 必须 EINVAL fail-closed"
    );

    parent.activate();
    let got_parent = obj_get("/sys/fs/bpf/ns/m");
    assert!(
        got_parent >= 3,
        "子命名空间卸载不得销毁父命名空间仍引用的 bpffs 状态"
    );
    assert_eq!(
        map_id(u32::try_from(got_parent).expect("fd")),
        parent_map_id
    );
    close_fd(got_parent);

    // 子命名空间在同一路径重新挂载 bpffs: 必须得到全新实例.
    child.activate();
    assert_eq!(
        vfs_mount_safe(MOUNT_A, "bpffs"),
        0,
        "子命名空间重新挂载 bpffs 应成功"
    );
    let child_fs = mounted_bpffs(MOUNT_A);
    assert!(
        !child_fs.same_object(&parent_fs),
        "子命名空间重新挂载必须创建新 superblock 实例"
    );
    assert_eq!(
        obj_get("/sys/fs/bpf/ns/m"),
        -2,
        "新挂载实例不得继承父实例同路径的 pin"
    );

    assert_eq!(child_fs.fs_mkdir("ns", SubjectId::new(PWM)), Ok(()));
    let child_map = create_map(b"child_map");
    let child_map_id = map_id(child_map);
    assert_eq!(obj_pin("/sys/fs/bpf/ns/m", child_map, 0), 0);

    // 父命名空间同路径仍解析回自己的实例与 pin, 不被子实例覆盖.
    parent.activate();
    let got_parent_again = obj_get("/sys/fs/bpf/ns/m");
    assert!(got_parent_again >= 3);
    assert_eq!(
        map_id(u32::try_from(got_parent_again).expect("fd")),
        parent_map_id,
        "父命名空间 pin 必须保持原对象, 不受子命名空间同名 pin 影响"
    );
    assert_ne!(parent_map_id, child_map_id);
    close_fd(got_parent_again);

    // 父侧清理.
    assert_eq!(vfs_unlink_safe("/sys/fs/bpf/ns/m", PWM), 0);
    assert_eq!(parent_fs.fs_rmdir("ns", SubjectId::new(PWM)), Ok(()));
    close_fd(i64::from(parent_map));
    child.activate();
    close_fd(i64::from(child_map));
}
