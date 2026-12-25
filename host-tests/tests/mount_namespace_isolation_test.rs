//! 进程级挂载命名空间 (per-process mount namespace) 行为回归锁.
//!
//! 覆盖:
//! 1. 初始 Mount namespace 固定 id 0; `new_from` 派生新 id 并记录父 id.
//! 2. `unshare(CLONE_NEWNS)` 后子进程拿到父挂载表副本, 后续挂载/卸载只影响
//!    该命名空间; 另一个仍在初始命名空间的进程看不到这些改动.
//! 3. VFS `clone_mount_namespace(parent, child)` 与 `new_from` 的接线一致:
//!    新命名空间继承父表, 改子表不污染父表.
//!
//! 结构说明: 宿主测试没有真实 syscall 入口, 用真实 `Process` + `Scheduler`
//! 切换当前进程, 直接调用内核 `unshare_syscall` / VFS 管理器.

use std::sync::Mutex;

use edgine::kernel::functions::fs::{self, VFS_MANAGER};
use edgine::kernel::functions::proc::namespace::unshare_syscall;
use edgine::kernel::privileged::proc::namespace::{CLONE_NEWNS, MountNamespace};
use edgine::kernel::privileged::proc::{
    PROCESS_TABLE, Process, Scheduler, process_with, process_with_mut,
};

/// 全局进程表/挂载表串行锁 (同一测试二进制内并行用例互不干扰).
static GLOBAL: Mutex<()> = Mutex::new(());

/// 临时当前进程: 真实 `Process::new` 插入全局表, Drop 时回收.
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
        Self {
            pid,
            active: true,
        }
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

/// 取进程当前 mount namespace id.
fn mount_ns_id(pid: u32) -> u64 {
    process_with(pid, |p| p.namespaces.lock().mount.id).expect("进程必须存在")
}

/// 取进程当前 mount namespace (供派生新命名空间).
fn current_mount_ns(pid: u32) -> std::sync::Arc<MountNamespace> {
    process_with(pid, |p| p.namespaces.lock().mount.clone()).expect("进程必须存在")
}

#[test]
fn initial_mount_namespace_is_zero_and_new_from_records_parent() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    let process = Process::new(0x9A01, "mount-ns-zero", None);
    let initial = process.namespaces.lock().mount.clone();
    assert_eq!(initial.id, 0, "初始 Mount namespace id 必须固定为 0");
    assert_eq!(initial.parent_id, 0, "初始 Mount namespace 父 id 必须为 0");

    let derived = MountNamespace::new_from(&initial);
    assert_ne!(derived.id, 0, "派生的 Mount namespace 必须获得新 id");
    assert_ne!(derived.id, initial.id);
    assert_eq!(
        derived.parent_id, initial.id,
        "派生 Mount namespace 必须记录父 id"
    );
    assert_eq!(
        derived.root.lock().as_str(),
        "/",
        "派生 Mount namespace 根路径应与父一致"
    );
}

#[test]
fn unshare_mount_namespace_isolates_mount_and_unmount() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    fs::init();
    VFS_MANAGER.init();
    VFS_MANAGER.mount("/", "ramfs").expect("初始根挂载");

    let mut child = TestProc::new("mount-ns-child");
    let parent_ns_id = mount_ns_id(child.pid);
    assert_eq!(parent_ns_id, 0, "新进程启动时应在初始命名空间");

    assert_eq!(unshare_syscall(CLONE_NEWNS), 0, "unshare(CLONE_NEWNS) 应成功");
    let child_ns_id = mount_ns_id(child.pid);
    assert_ne!(child_ns_id, parent_ns_id, "unshare 后必须切换到新命名空间");
    assert!(
        VFS_MANAGER.is_mount_point("/"),
        "子命名空间必须继承父的根挂载"
    );

    VFS_MANAGER
        .mount("/only-child", "ramfs")
        .expect("子命名空间挂载 /only-child");
    assert!(
        VFS_MANAGER.is_mount_point("/only-child"),
        "子命名空间应看到自己新增的挂载"
    );

    let mut observer = TestProc::new("mount-ns-observer");
    assert_eq!(mount_ns_id(observer.pid), 0, "观察者仍在初始命名空间");
    assert!(
        !VFS_MANAGER.is_mount_point("/only-child"),
        "初始命名空间不得看到子命名空间的挂载"
    );
    assert!(
        VFS_MANAGER.is_mount_point("/"),
        "初始命名空间根挂载应保持不变"
    );

    child.activate();
    VFS_MANAGER.unmount("/").expect("子命名空间卸载根");
    assert!(!VFS_MANAGER.is_mount_point("/"), "子命名空间卸载应生效");

    observer.activate();
    assert!(
        VFS_MANAGER.is_mount_point("/"),
        "子命名空间卸载根不得影响父命名空间"
    );
}

#[test]
fn vfs_clone_mount_namespace_copies_parent_table_and_isolates_child() {
    let _guard = GLOBAL.lock().expect("全局测试锁");
    fs::init();
    VFS_MANAGER.init();
    VFS_MANAGER.mount("/", "ramfs").expect("初始根挂载");

    let mut child = TestProc::new("mount-ns-clone-child");
    let parent_ns = current_mount_ns(child.pid);
    let child_ns = MountNamespace::new_from(&parent_ns);
    let child_ns_id = child_ns.id;

    process_with_mut(child.pid, |p| {
        p.namespaces.lock().mount = child_ns;
    })
    .expect("替换子进程 mount namespace");

    // clone(CLONE_NEWNS) 路径由 functions/proc/clone.rs 做同一接线.
    VFS_MANAGER.clone_mount_namespace(parent_ns.id, child_ns_id);
    assert!(
        VFS_MANAGER.is_mount_point("/"),
        "克隆出的挂载表必须继承父表根挂载"
    );

    VFS_MANAGER
        .mount("/clone-only", "ramfs")
        .expect("子命名空间挂载 /clone-only");
    assert!(VFS_MANAGER.is_mount_point("/clone-only"));

    let observer = TestProc::new("mount-ns-clone-observer");
    assert_eq!(mount_ns_id(observer.pid), 0);
    assert!(
        !VFS_MANAGER.is_mount_point("/clone-only"),
        "VFS 克隆挂载表不得把子挂载泄漏给父命名空间"
    );

    child.activate();
    assert!(
        VFS_MANAGER.is_mount_point("/clone-only"),
        "切回子进程后其命名空间挂载应仍在"
    );
}