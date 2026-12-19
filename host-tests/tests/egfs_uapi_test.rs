//! E4: EGFS 控制面 UAPI 与目录 fd ioctl 矩阵测试.
//!
//! 覆盖:
//! - UAPI 请求号编码与结构布局（Rust crate 与 C 头逐字段对应）;
//! - 目录 fd ioctl: create/list/destroy/rollback/clone 正常路径;
//! - 错误矩阵: EEXIST/ENOENT/ENOSPC/EBUSY/EINVAL/EPERM/EFAULT;
//! - 非目录 fd 返回 ENOTDIR;
//! - 权限: 目录写权限; `rollback` 额外要求 `CAP_SYS_ADMIN` 或数据集属主;
//! - 迁移后已退役的快照私有号常量在源码中不再出现.

use std::mem::{offset_of, size_of};
use std::sync::{Mutex, Once, OnceLock};

use edgine::kernel::functions::fs::egfs::entry::get_egfs;
use edgine::kernel::functions::fs::{File, FileSystem, KernelError, RegularFile, SubjectId};
use edgine::kernel::functions::sgeg::capability::FS_CAP_WRITE;
use edgine::kernel::functions::sgeg::types::{CapBits, CapDomain};
use edgine::kernel::privileged::sgeg::identity;
use egfs_uapi::{
    EGFS_IOC_SNAPSHOT_CLONE, EGFS_IOC_SNAPSHOT_CREATE, EGFS_IOC_SNAPSHOT_DESTROY,
    EGFS_IOC_SNAPSHOT_LIST, EGFS_IOC_SNAPSHOT_ROLLBACK, EGFS_SNAPSHOT_INFO_FLAG_LIVE,
    EGFS_SNAPSHOT_NAME_MAX, EGFS_SNAPSHOT_STATE_LIVE, EGFS_UAPI_VERSION, EgfsSnapshotClone,
    EgfsSnapshotCreate, EgfsSnapshotDestroy, EgfsSnapshotInfo, EgfsSnapshotList,
    EgfsSnapshotRollback, is_egfs_snapshot_ioctl,
};
use std::path::PathBuf;

static EGFS_UAPI_LOCK: Mutex<()> = Mutex::new(());
static EGFS_UAPI_INIT: Once = Once::new();

fn ensure_init() {
    EGFS_UAPI_INIT.call_once(|| {
        get_egfs().init();
    });
}

fn pwm_unpriv() -> u64 {
    static PWM: OnceLock<u64> = OnceLock::new();
    *PWM.get_or_init(|| {
        identity::get_table()
            .create("egfs-uapi-unpriv", "egfs-uapi", 0)
            .expect("注册无写权限测试身份失败")
    })
}

fn pwm_writer() -> u64 {
    static PWM: OnceLock<u64> = OnceLock::new();
    *PWM.get_or_init(|| {
        let pwm = identity::get_table()
            .create("egfs-uapi-writer", "egfs-uapi", 0)
            .expect("注册写权限测试身份失败");
        identity::find(pwm)
            .expect("写权限测试身份应已注册")
            .fetch_or_caps(CapDomain::FS, CapBits(FS_CAP_WRITE));
        pwm
    })
}

fn pwm_owner() -> u64 {
    static PWM: OnceLock<u64> = OnceLock::new();
    *PWM.get_or_init(|| {
        let pwm = identity::get_table()
            .create("egfs-uapi-owner", "egfs-uapi", 0)
            .expect("注册属主测试身份失败");
        identity::find(pwm)
            .expect("属主测试身份应已注册")
            .fetch_or_caps(CapDomain::FS, CapBits(FS_CAP_WRITE));
        pwm
    })
}

fn open_dir_fd(path: &str, pwm: u64) -> RegularFile {
    let inode = get_egfs()
        .fs_open(path, 0, SubjectId::new(pwm))
        .expect("打开目录 fd 失败");
    RegularFile::new(inode, pwm)
}

fn create_raw(
    file: &RegularFile,
    version: u32,
    flags: u32,
    name: &[u8],
) -> Result<u64, KernelError> {
    let mut req = EgfsSnapshotCreate {
        version,
        flags,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        snap_id: 0,
    };
    let len = name.len().min(EGFS_SNAPSHOT_NAME_MAX);
    req.name[..len].copy_from_slice(&name[..len]);
    match file.io_control(
        EGFS_IOC_SNAPSHOT_CREATE,
        core::ptr::from_mut(&mut req) as usize,
    ) {
        Ok(0) => Ok(req.snap_id),
        Ok(_) => panic!("create ioctl 应返回 0"),
        Err(err) => Err(err),
    }
}

fn create_snapshot(file: &RegularFile, name: &str) -> Result<u64, KernelError> {
    create_raw(file, EGFS_UAPI_VERSION, 0, name.as_bytes())
}

fn list_snapshots(
    file: &RegularFile,
    entries: &mut [EgfsSnapshotInfo],
) -> Result<(u32, u32), KernelError> {
    let mut req = EgfsSnapshotList {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        count: u32::try_from(entries.len()).expect("容量应能收窄到 u32"),
        total: 0,
        entries: entries.as_mut_ptr() as u64,
    };
    file.io_control(
        EGFS_IOC_SNAPSHOT_LIST,
        core::ptr::from_mut(&mut req) as usize,
    )?;
    Ok((req.count, req.total))
}

fn destroy_snapshot(file: &RegularFile, snap_id: u64) -> Result<(), KernelError> {
    let req = EgfsSnapshotDestroy {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        snap_id,
    };
    file.io_control(
        EGFS_IOC_SNAPSHOT_DESTROY,
        core::ptr::from_ref(&req) as usize,
    )?;
    Ok(())
}

fn rollback_snapshot(file: &RegularFile, snap_id: u64) -> Result<(), KernelError> {
    let req = EgfsSnapshotRollback {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        snap_id,
    };
    file.io_control(
        EGFS_IOC_SNAPSHOT_ROLLBACK,
        core::ptr::from_ref(&req) as usize,
    )?;
    Ok(())
}

fn clone_snapshot(file: &RegularFile, snap_id: u64, name: &str) -> Result<u64, KernelError> {
    let mut req = EgfsSnapshotClone {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        snap_id,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        dataset_id: 0,
    };
    req.name[..name.len()].copy_from_slice(name.as_bytes());
    match file.io_control(
        EGFS_IOC_SNAPSHOT_CLONE,
        core::ptr::from_mut(&mut req) as usize,
    ) {
        Ok(0) => Ok(req.dataset_id),
        Ok(_) => panic!("clone ioctl 应返回 0"),
        Err(err) => Err(err),
    }
}

fn snapshot_name(entry: &EgfsSnapshotInfo) -> &str {
    let end = entry
        .name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(EGFS_SNAPSHOT_NAME_MAX);
    core::str::from_utf8(&entry.name[..end]).unwrap_or("")
}

#[test]
fn uapi_layout_and_request_codes_are_stable() {
    assert_eq!(
        size_of::<EgfsSnapshotCreate>(),
        144,
        "create 结构大小需与 C 头一致"
    );
    assert_eq!(size_of::<EgfsSnapshotDestroy>(), 16);
    assert_eq!(size_of::<EgfsSnapshotRollback>(), 16);
    assert_eq!(size_of::<EgfsSnapshotClone>(), 152);
    assert_eq!(size_of::<EgfsSnapshotList>(), 24);
    assert_eq!(size_of::<EgfsSnapshotInfo>(), 192);

    assert_eq!(offset_of!(EgfsSnapshotCreate, snap_id), 136);
    assert_eq!(offset_of!(EgfsSnapshotClone, name), 16);
    assert_eq!(offset_of!(EgfsSnapshotClone, dataset_id), 144);
    assert_eq!(offset_of!(EgfsSnapshotList, entries), 16);
    assert_eq!(offset_of!(EgfsSnapshotInfo, name), 48);
    assert_eq!(offset_of!(EgfsSnapshotInfo, flags), 176);
    assert_eq!(offset_of!(EgfsSnapshotInfo, state), 180);
    assert_eq!(offset_of!(EgfsSnapshotInfo, reserved), 184);

    // Linux _IOC 编码: x86_64 与 aarch64 asm-generic 一致.
    assert_eq!(EGFS_IOC_SNAPSHOT_CREATE, 0xC090_E601);
    assert_eq!(EGFS_IOC_SNAPSHOT_DESTROY, 0x4010_E602);
    assert_eq!(EGFS_IOC_SNAPSHOT_ROLLBACK, 0x4010_E603);
    assert_eq!(EGFS_IOC_SNAPSHOT_CLONE, 0xC098_E604);
    assert_eq!(EGFS_IOC_SNAPSHOT_LIST, 0xC018_E605);
    assert!(is_egfs_snapshot_ioctl(EGFS_IOC_SNAPSHOT_CREATE));
    assert!(!is_egfs_snapshot_ioctl(0x1234_5678));
}

fn create_and_validate(root_file: &RegularFile, dir_file: &RegularFile) -> u64 {
    let s1 = create_snapshot(root_file, "s1").expect("创建 s1 失败");
    assert!(s1 > 0);
    assert_eq!(
        create_snapshot(dir_file, "s1"),
        Err(KernelError::AlreadyExists)
    );
    assert_eq!(
        create_raw(dir_file, 0, 0, b"bx"),
        Err(KernelError::InvalidArgument)
    );
    assert_eq!(
        create_raw(dir_file, EGFS_UAPI_VERSION, 0, b""),
        Err(KernelError::InvalidArgument)
    );
    assert_eq!(
        create_raw(dir_file, EGFS_UAPI_VERSION, 1, b"bx"),
        Err(KernelError::InvalidArgument)
    );
    s1
}

fn list_contract(dir_file: &RegularFile) {
    let mut entries = [EgfsSnapshotInfo {
        snap_id: 0,
        ds_id: 0,
        birth_txg: 0,
        used_space: 0,
        ref_count: 0,
        origin_snap: 0,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        flags: 0,
        state: 0,
        reserved: [0; 2],
    }; 8];
    let (written, total) = list_snapshots(dir_file, &mut entries).expect("list 失败");
    assert_eq!(written, 1);
    assert_eq!(total, 1);
    assert_eq!(snapshot_name(&entries[0]), "s1");
    assert_ne!(entries[0].flags & EGFS_SNAPSHOT_INFO_FLAG_LIVE, 0);
    assert_eq!(entries[0].state, EGFS_SNAPSHOT_STATE_LIVE);
    let mut one = entries;
    let (written, total) = list_snapshots(dir_file, &mut one[..1]).expect("list 小容量失败");
    assert_eq!(written, 1);
    assert_eq!(total, 1);
    // count=0 时不写数组但仍返回 total.
    let mut empty_list = EgfsSnapshotList {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        count: 0,
        total: 0,
        entries: 0,
    };
    dir_file
        .io_control(
            EGFS_IOC_SNAPSHOT_LIST,
            core::ptr::from_mut(&mut empty_list) as usize,
        )
        .expect("count=0 list 应成功");
    assert_eq!(empty_list.count, 0);
    assert_eq!(empty_list.total, 1);
    // 无效用户指针 EFAULT.
    let mut bad_ptr = EgfsSnapshotList {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        count: 1,
        total: 0,
        entries: 0,
    };
    assert_eq!(
        dir_file.io_control(
            EGFS_IOC_SNAPSHOT_LIST,
            core::ptr::from_mut(&mut bad_ptr) as usize
        ),
        Err(KernelError::Fault)
    );
    assert_eq!(
        dir_file.io_control(EGFS_IOC_SNAPSHOT_LIST, 0),
        Err(KernelError::Fault)
    );
}

fn rollback_and_permissions(dir_file: &RegularFile, s1: u64) {
    // destroy/rollback 不存在: ENOENT.
    assert_eq!(
        destroy_snapshot(dir_file, 999_999),
        Err(KernelError::FileNotFound)
    );
    assert_eq!(
        rollback_snapshot(dir_file, 999_999),
        Err(KernelError::FileNotFound)
    );
    // rollback EBUSY: 存在可写 fd 时拒绝; 关闭后可回滚.
    let writable = get_egfs()
        .open("/file.txt", 0x0002, 0)
        .expect("打开可写句柄失败");
    assert_eq!(rollback_snapshot(dir_file, s1), Err(KernelError::Busy));
    get_egfs().close(writable.cast_unsigned());
    rollback_snapshot(dir_file, s1).expect("回滚 s1 失败");

    // 权限: 默认可行下界身份无 FS_CAP_WRITE → EPERM.
    let unpriv_file = open_dir_fd("/snapdir", pwm_unpriv());
    assert_eq!(
        create_snapshot(&unpriv_file, "denied"),
        Err(KernelError::PermissionDenied)
    );
    // 有 FS_CAP_WRITE 非属主非管理员: create 通过, rollback 额外要求 CAP_SYS_ADMIN.
    let writer_file = open_dir_fd("/snapdir", pwm_writer());
    let w_snap = create_snapshot(&writer_file, "w-snap").expect("writer 创建快照失败");
    assert_eq!(
        rollback_snapshot(&writer_file, w_snap),
        Err(KernelError::PermissionDenied)
    );
    identity::find(pwm_writer())
        .expect("writer 身份应存在")
        .fetch_or_caps(CapDomain::SYSTEM, CapBits(1));
    rollback_snapshot(&writer_file, w_snap).expect("授予 CAP_SYS_ADMIN 后回滚失败");

    // 数据集属主即使没有 CAP_SYS_ADMIN 也可回滚.
    let owner_file = open_dir_fd("/snapdir", pwm_owner());
    let o_snap = create_snapshot(&owner_file, "o-snap").expect("owner 创建快照失败");
    let old_owner = {
        let mut datasets = get_egfs().datasets.lock();
        let old = datasets[0].props.owner_subject;
        datasets[0].props.owner_subject = pwm_owner();
        old
    };
    rollback_snapshot(&owner_file, o_snap).expect("数据集属主回滚失败");
    get_egfs().datasets.lock()[0].props.owner_subject = old_owner;
}

fn clone_and_destroy(dir_file: &RegularFile, s1: u64) {
    let ds_id = clone_snapshot(dir_file, s1, "clone1").expect("clone 失败");
    assert!(ds_id >= 1);
    assert_eq!(
        clone_snapshot(dir_file, s1, "clone1"),
        Err(KernelError::AlreadyExists)
    );
    assert_eq!(
        clone_snapshot(dir_file, 999_999, "no_src"),
        Err(KernelError::FileNotFound)
    );
    assert_eq!(
        clone_snapshot(dir_file, s1, ""),
        Err(KernelError::InvalidArgument)
    );
    // 被克隆引用的快照不可销毁 → EBUSY.
    assert_eq!(destroy_snapshot(dir_file, s1), Err(KernelError::Busy));

    // 普通 destroy 成功, 再次销毁 ENOENT.
    let s2 = create_snapshot(dir_file, "s2").expect("创建 s2 失败");
    destroy_snapshot(dir_file, s2).expect("销毁 s2 失败");
    assert_eq!(
        destroy_snapshot(dir_file, s2),
        Err(KernelError::FileNotFound)
    );
}

fn enospc_and_unknown_ioctl(dir_file: &RegularFile) {
    // ENOSPC: 快照表满 (当前已有 s1/w-snap/o-snap, 上限压到 1).
    get_egfs().snap_mgr.set_max_snapshots(1);
    assert_eq!(
        create_snapshot(dir_file, "overflow"),
        Err(KernelError::NoSpace)
    );
    get_egfs().snap_mgr.set_max_snapshots(64);
    assert_eq!(
        dir_file.io_control(0x1234_5678, 0),
        Err(KernelError::NotSupported)
    );
}

#[test]
fn egfs_snapshot_ioctl_matrix_and_permissions() {
    let _guard = EGFS_UAPI_LOCK.lock().unwrap();
    ensure_init();

    assert_eq!(get_egfs().mkdir("/snapdir", 0), 0, "创建目录失败");
    let fd0 = get_egfs()
        .open("/file.txt", 0x0102, 0)
        .expect("创建文件失败");
    get_egfs().close(fd0.cast_unsigned());

    let root_file = open_dir_fd("/", 0);
    let dir_file = open_dir_fd("/snapdir", 0);
    assert_eq!(
        root_file.file_type(),
        edgine::kernel::functions::fs::VfsFileType::Dir
    );

    // 非目录 fd: ENOTDIR.
    let file_inode = get_egfs()
        .fs_open("/file.txt", 0, SubjectId::new(0))
        .expect("打开普通文件失败");
    let regular = RegularFile::new(file_inode, 0);
    let mut entries = [EgfsSnapshotInfo {
        snap_id: 0,
        ds_id: 0,
        birth_txg: 0,
        used_space: 0,
        ref_count: 0,
        origin_snap: 0,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        flags: 0,
        state: 0,
        reserved: [0; 2],
    }; 8];
    assert_eq!(
        list_snapshots(&regular, &mut entries),
        Err(KernelError::NotADirectory)
    );

    let s1 = create_and_validate(&root_file, &dir_file);
    list_contract(&dir_file);
    rollback_and_permissions(&dir_file, s1);
    clone_and_destroy(&dir_file, s1);
    enospc_and_unknown_ioctl(&dir_file);
}

#[test]
fn retired_snapshot_syscall_symbols_absent_from_sources() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("host-tests 应有父目录")
        .to_path_buf();
    // 目标串拆开拼接, 避免测试源码自身命中退役扫描.
    let needle = concat!("EG_", "SNAPSHOT_");
    for rel in [
        "src/kernel/privileged/syscall/types.rs",
        "src/kernel/functions/syscall/dispatch.rs",
        "src/kernel/functions/fs/mod.rs",
        "src/user/lib/src/sys.rs",
    ] {
        let path = repo_root.join(rel);
        let src = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("无法读取 {}: {e}", path.display()));
        assert!(
            !src.contains(needle),
            "{} 不应再包含已退役的快照私有符号",
            path.display()
        );
    }
}
