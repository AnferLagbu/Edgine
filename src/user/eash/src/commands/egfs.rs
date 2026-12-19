//! EGFS 控制面命令: `egfs snapshot create|list|destroy|rollback|clone`.
//!
//! 通过共享 UAPI（`userlib::egfs_uapi`）在 `/disk` 目录 fd 上发起 ioctl，
//! 与 Edgine 内核 / 后续 Linux FUSE 适配器使用同一组请求号与结构布局。

use core::ptr::{from_mut, from_ref};
use userlib::egfs_uapi::{
    EGFS_IOC_SNAPSHOT_CLONE, EGFS_IOC_SNAPSHOT_CREATE, EGFS_IOC_SNAPSHOT_DESTROY,
    EGFS_IOC_SNAPSHOT_LIST, EGFS_IOC_SNAPSHOT_ROLLBACK, EGFS_SNAPSHOT_NAME_MAX, EGFS_UAPI_VERSION,
    EgfsSnapshotClone, EgfsSnapshotCreate, EgfsSnapshotDestroy, EgfsSnapshotInfo, EgfsSnapshotList,
    EgfsSnapshotRollback,
};
use userlib::sys::{O_RDONLY, fs_close, ioctl};
use userlib::{file_open, print, print_dec, println};

use super::{Cmd, as_str};

/// 控制面目录 fd 默认打开路径（EGFS 挂载点）.
const EGFS_MOUNT_PATH: &[u8] = b"/disk";

fn usage() {
    println("egfs snapshot create <name> [mountpoint]");
    println("egfs snapshot list [mountpoint]");
    println("egfs snapshot destroy <id> [mountpoint]");
    println("egfs snapshot rollback <id> [mountpoint]");
    println("egfs snapshot clone <snapshot-id> <name> [mountpoint]");
}

fn copy_name(dst: &mut [u8; EGFS_SNAPSHOT_NAME_MAX], src: &[u8]) -> bool {
    if src.is_empty() || src.len() >= EGFS_SNAPSHOT_NAME_MAX {
        return false;
    }
    dst[..src.len()].copy_from_slice(src);
    true
}

fn parse_id(arg: &[u8]) -> Option<u64> {
    core::str::from_utf8(arg).ok()?.parse::<u64>().ok()
}

fn print_err(what: &str, rc: i32) {
    print("egfs: ");
    print(what);
    print(" failed: ");
    print_dec(i64::from(rc));
    println("");
}

fn print_name(raw: &[u8]) {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    print(core::str::from_utf8(&raw[..end]).unwrap_or("?"));
}

/// `egfs` 命令入口.
pub fn egfs(cmd: &Cmd) {
    if cmd.n < 3 || as_str(cmd.get(1)) != "snapshot" {
        usage();
        return;
    }
    let action = as_str(cmd.get(2));
    let dir_arg = match action {
        "list" if cmd.n >= 4 => Some(cmd.get(3)),
        "create" | "destroy" | "rollback" if cmd.n >= 5 => Some(cmd.get(4)),
        "clone" if cmd.n >= 6 => Some(cmd.get(5)),
        _ => None,
    };
    let dir_path = dir_arg.unwrap_or(EGFS_MOUNT_PATH);
    let fd = file_open(dir_path, O_RDONLY);
    if fd < 0 {
        print_err("open mountpoint", fd);
        return;
    }
    match action {
        "create" => snapshot_create(cmd, fd),
        "list" => snapshot_list(cmd, fd),
        "destroy" => snapshot_destroy(cmd, fd),
        "rollback" => snapshot_rollback(cmd, fd),
        "clone" => snapshot_clone(cmd, fd),
        _ => usage(),
    }
    let _ = fs_close(fd);
}

fn snapshot_create(cmd: &Cmd, fd: i32) {
    if cmd.n < 4 {
        usage();
        return;
    }
    let mut req = EgfsSnapshotCreate {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        snap_id: 0,
    };
    if !copy_name(&mut req.name, cmd.get(3)) {
        println("egfs: invalid snapshot name");
        return;
    }
    let rc = ioctl(
        fd,
        u64::from(EGFS_IOC_SNAPSHOT_CREATE),
        from_mut(&mut req) as u64,
    );
    if rc < 0 {
        print_err("snapshot create", rc);
        return;
    }
    print("snapshot created: ");
    print_name(&req.name);
    print(" (id=");
    print_dec(i64::try_from(req.snap_id).unwrap_or(i64::MAX));
    println(")");
}

fn snapshot_list(_cmd: &Cmd, fd: i32) {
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
    }; 64];
    let mut req = EgfsSnapshotList {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        count: u32::try_from(entries.len()).unwrap_or(u32::MAX),
        total: 0,
        entries: entries.as_mut_ptr() as u64,
    };
    let rc = ioctl(
        fd,
        u64::from(EGFS_IOC_SNAPSHOT_LIST),
        from_mut(&mut req) as u64,
    );
    if rc < 0 {
        print_err("snapshot list", rc);
        return;
    }
    if req.total == 0 {
        println("(no snapshots)");
        return;
    }
    let written = usize::try_from(req.count).unwrap_or(entries.len());
    for entry in entries.iter().take(written) {
        print("  id=");
        print_dec(i64::try_from(entry.snap_id).unwrap_or(i64::MAX));
        print(" name=");
        print_name(&entry.name);
        print(" refs=");
        print_dec(i64::try_from(entry.ref_count).unwrap_or(i64::MAX));
        println("");
    }
    if req.total > req.count {
        print("  ... ");
        print_dec(i64::from(req.total));
        println(" snapshots total");
    }
}

fn snapshot_destroy(cmd: &Cmd, fd: i32) {
    if cmd.n < 4 {
        usage();
        return;
    }
    let Some(snap_id) = parse_id(cmd.get(3)) else {
        println("egfs: invalid snapshot id");
        return;
    };
    let req = EgfsSnapshotDestroy {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        snap_id,
    };
    let rc = ioctl(
        fd,
        u64::from(EGFS_IOC_SNAPSHOT_DESTROY),
        from_ref(&req) as u64,
    );
    if rc < 0 {
        print_err("snapshot destroy", rc);
        return;
    }
    println("snapshot destroyed");
}

fn snapshot_rollback(cmd: &Cmd, fd: i32) {
    if cmd.n < 4 {
        usage();
        return;
    }
    let Some(snap_id) = parse_id(cmd.get(3)) else {
        println("egfs: invalid snapshot id");
        return;
    };
    let req = EgfsSnapshotRollback {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        snap_id,
    };
    let rc = ioctl(
        fd,
        u64::from(EGFS_IOC_SNAPSHOT_ROLLBACK),
        from_ref(&req) as u64,
    );
    if rc < 0 {
        print_err("snapshot rollback", rc);
        return;
    }
    println("snapshot rolled back");
}

fn snapshot_clone(cmd: &Cmd, fd: i32) {
    if cmd.n < 5 {
        usage();
        return;
    }
    let Some(snap_id) = parse_id(cmd.get(3)) else {
        println("egfs: invalid snapshot id");
        return;
    };
    let mut req = EgfsSnapshotClone {
        version: EGFS_UAPI_VERSION,
        flags: 0,
        snap_id,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        dataset_id: 0,
    };
    if !copy_name(&mut req.name, cmd.get(4)) {
        println("egfs: invalid clone name");
        return;
    }
    let rc = ioctl(
        fd,
        u64::from(EGFS_IOC_SNAPSHOT_CLONE),
        from_mut(&mut req) as u64,
    );
    if rc < 0 {
        print_err("snapshot clone", rc);
        return;
    }
    print("clone created: ");
    print_name(&req.name);
    print(" (dataset_id=");
    print_dec(i64::try_from(req.dataset_id).unwrap_or(i64::MAX));
    println(")");
}
