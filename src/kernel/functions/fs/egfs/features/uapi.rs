#![deny(unsafe_code)]
#![deny(missing_docs)]
//! EGFS 控制面 ioctl 分发 (§E4).
//!
//! 将共享 UAPI 请求号 [`egfs_uapi`] 映射到 [`EgfsData`] 快照核心方法,
//! 并完成版本/标志校验、权限判定、用户态结构拷贝与 errno 映射.
//!
//! 权限口径:
//! - 全部快照控制面请求要求根数据集属主或持有 `FS_CAP_WRITE` 能力;
//! - 回滚额外要求 SYSTEM 域 `CAP_SYS_ADMIN` 或根数据集属主.

use crate::functions::fs::authorize::{self, FS_CAP_WRITE};
use crate::functions::fs::egfs::egfs_data::EgfsData;
use crate::functions::fs::egfs::snapshot::EgfsSnapshotState;
use crate::functions::fs::{KernelError, KernelResult, SubjectId};
use crate::functions::intcast::{low_u32_from_usize, u64_from_i32, u64_from_usize};
use crate::privileged::syscall::api::{
    read_struct_from_user, validate_user_buf, write_struct_to_user,
};
use egfs_uapi::{
    EGFS_IOC_SNAPSHOT_CLONE, EGFS_IOC_SNAPSHOT_CREATE, EGFS_IOC_SNAPSHOT_DESTROY,
    EGFS_IOC_SNAPSHOT_LIST, EGFS_IOC_SNAPSHOT_ROLLBACK, EGFS_SNAPSHOT_INFO_FLAG_CLONE,
    EGFS_SNAPSHOT_INFO_FLAG_LIVE, EGFS_SNAPSHOT_NAME_MAX, EGFS_UAPI_VERSION, EgfsSnapshotClone,
    EgfsSnapshotCreate, EgfsSnapshotDestroy, EgfsSnapshotInfo, EgfsSnapshotList,
    EgfsSnapshotRollback, is_egfs_snapshot_ioctl,
};

/// 判断请求号是否属于 EGFS 快照控制面.
#[must_use]
pub(crate) const fn is_egfs_ioctl(cmd: u32) -> bool {
    is_egfs_snapshot_ioctl(cmd)
}

/// 校验请求头版本与保留标志.
fn validate_header(version: u32, flags: u32) -> KernelResult<()> {
    if version != EGFS_UAPI_VERSION || flags != 0 {
        return Err(KernelError::InvalidArgument);
    }
    Ok(())
}

/// 从定长 NUL 结尾名字字段解析快照名.
fn snapshot_name(name: &[u8; EGFS_SNAPSHOT_NAME_MAX]) -> KernelResult<&str> {
    let end = name
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(EGFS_SNAPSHOT_NAME_MAX);
    if end >= EGFS_SNAPSHOT_NAME_MAX {
        return Err(KernelError::InvalidArgument);
    }
    core::str::from_utf8(&name[..end]).map_err(|_| KernelError::InvalidArgument)
}

/// 根数据集写权限: 属主或持有 `FS_CAP_WRITE`.
fn require_dir_write(egfs: &EgfsData, pwm: u64) -> KernelResult<()> {
    if pwm == egfs.root_dataset_owner() {
        return Ok(());
    }
    let subject = SubjectId::new(pwm);
    if authorize::has_fs_capability(subject, FS_CAP_WRITE) {
        Ok(())
    } else {
        Err(KernelError::PermissionDenied)
    }
}

/// 回滚额外权限: 根数据集属主或 SYSTEM 域 `CAP_SYS_ADMIN`.
fn require_rollback_perm(egfs: &EgfsData, pwm: u64) -> KernelResult<()> {
    if pwm == egfs.root_dataset_owner() {
        return Ok(());
    }
    authorize::require_system_admin(SubjectId::new(pwm))
}

/// 把核心返回的负 errno/非负结果转为 `KernelResult`.
fn map_rc(rc: i32) -> KernelResult<u64> {
    if rc < 0 {
        Err(KernelError::from_i32(rc.saturating_neg()))
    } else {
        Ok(u64_from_i32(rc))
    }
}

/// 从用户态读取请求结构.
fn read_request<T: Copy>(arg: u64, req: &mut T) -> KernelResult<()> {
    if read_struct_from_user(arg, req) {
        Ok(())
    } else {
        Err(KernelError::Fault)
    }
}

/// 向用户态写回请求结构.
fn write_request<T: Copy>(arg: u64, req: &T) -> KernelResult<()> {
    if write_struct_to_user(arg, req) {
        Ok(())
    } else {
        Err(KernelError::Fault)
    }
}

/// 处理快照创建请求.
fn handle_create(egfs: &EgfsData, arg: u64) -> KernelResult<usize> {
    let mut req = EgfsSnapshotCreate {
        version: 0,
        flags: 0,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        snap_id: 0,
    };
    read_request(arg, &mut req)?;
    validate_header(req.version, req.flags)?;
    let name = snapshot_name(&req.name)?;
    req.snap_id = map_rc(egfs.snapshot_create(name))?;
    write_request(arg, &req)?;
    Ok(0)
}

/// 处理快照销毁请求.
fn handle_destroy(egfs: &EgfsData, arg: u64) -> KernelResult<usize> {
    let mut req = EgfsSnapshotDestroy {
        version: 0,
        flags: 0,
        snap_id: 0,
    };
    read_request(arg, &mut req)?;
    validate_header(req.version, req.flags)?;
    let _ = map_rc(egfs.snapshot_destroy(req.snap_id))?;
    Ok(0)
}

/// 处理快照回滚请求.
fn handle_rollback(egfs: &EgfsData, arg: u64) -> KernelResult<usize> {
    let mut req = EgfsSnapshotRollback {
        version: 0,
        flags: 0,
        snap_id: 0,
    };
    read_request(arg, &mut req)?;
    validate_header(req.version, req.flags)?;
    let _ = map_rc(egfs.snapshot_rollback(req.snap_id))?;
    Ok(0)
}

/// 处理快照克隆请求.
fn handle_clone(egfs: &EgfsData, arg: u64) -> KernelResult<usize> {
    let mut req = EgfsSnapshotClone {
        version: 0,
        flags: 0,
        snap_id: 0,
        name: [0u8; EGFS_SNAPSHOT_NAME_MAX],
        dataset_id: 0,
    };
    read_request(arg, &mut req)?;
    validate_header(req.version, req.flags)?;
    let name = snapshot_name(&req.name)?;
    req.dataset_id = map_rc(egfs.clone_create(req.snap_id, name))?;
    write_request(arg, &req)?;
    Ok(0)
}

/// 处理快照列表请求（部分填充 + 回写总数）.
fn handle_list(egfs: &EgfsData, arg: u64) -> KernelResult<usize> {
    let mut req = EgfsSnapshotList {
        version: 0,
        flags: 0,
        count: 0,
        total: 0,
        entries: 0,
    };
    read_request(arg, &mut req)?;
    validate_header(req.version, req.flags)?;
    let snaps = egfs.snapshot_list();
    let total = u32::try_from(snaps.len()).map_err(|_| KernelError::Overflow)?;
    let capacity = usize::try_from(req.count).map_err(|_| KernelError::Overflow)?;
    let write_count = capacity.min(snaps.len());
    if write_count > 0 {
        let elem_size = u64_from_usize(core::mem::size_of::<EgfsSnapshotInfo>());
        let bytes = u64_from_usize(write_count)
            .checked_mul(elem_size)
            .ok_or(KernelError::Overflow)?;
        if !validate_user_buf(req.entries, bytes) {
            return Err(KernelError::Fault);
        }
        for (index, snap) in snaps.iter().take(write_count).enumerate() {
            let mut flags = EGFS_SNAPSHOT_INFO_FLAG_LIVE;
            if snap.is_clone || (snap.flags & 1) != 0 {
                flags |= EGFS_SNAPSHOT_INFO_FLAG_CLONE;
            }
            let info = EgfsSnapshotInfo {
                snap_id: snap.snap_id,
                ds_id: snap.ds_id,
                birth_txg: snap.birth_txg,
                used_space: snap.used_space,
                ref_count: snap.ref_count,
                origin_snap: snap.origin_snap.unwrap_or(0),
                name: snap.name,
                flags,
                state: match snap.state {
                    EgfsSnapshotState::Live => egfs_uapi::EGFS_SNAPSHOT_STATE_LIVE,
                    EgfsSnapshotState::Deleting => egfs_uapi::EGFS_SNAPSHOT_STATE_DELETING,
                },
                reserved: [0; 2],
            };
            let offset = u64_from_usize(index).saturating_mul(elem_size);
            let target = req.entries.checked_add(offset).ok_or(KernelError::Fault)?;
            write_request(target, &info)?;
        }
    }
    req.count = low_u32_from_usize(write_count);
    req.total = total;
    write_request(arg, &req)?;
    Ok(0)
}

/// 分发单个 EGFS 控制面 ioctl 请求.
///
/// `arg` 为用户态请求结构地址; 调用方 (`EgfsInode::io_control`) 已保证目标是
/// EGFS 目录 fd. 成功返回 0.
///
/// # Errors
/// - 请求号不支持: `NotSupported` (调用方回落默认 ioctl 策略);
/// - 权限不足: `PermissionDenied`;
/// - 用户指针无效: `Fault`;
/// - 版本/标志/名字非法: `InvalidArgument`;
/// - 其余由快照核心返回 (如 `AlreadyExists`/`FileNotFound`/`Busy`/`NoSpace`).
pub(crate) fn dispatch_ioctl(egfs: &EgfsData, cmd: u32, arg: u64, pwm: u64) -> KernelResult<usize> {
    if !is_egfs_ioctl(cmd) {
        return Err(KernelError::NotSupported);
    }
    if !egfs.is_initialized() {
        return Err(KernelError::NotInitialized);
    }
    require_dir_write(egfs, pwm)?;
    if cmd == EGFS_IOC_SNAPSHOT_ROLLBACK {
        require_rollback_perm(egfs, pwm)?;
    }
    match cmd {
        EGFS_IOC_SNAPSHOT_CREATE => handle_create(egfs, arg),
        EGFS_IOC_SNAPSHOT_DESTROY => handle_destroy(egfs, arg),
        EGFS_IOC_SNAPSHOT_ROLLBACK => handle_rollback(egfs, arg),
        EGFS_IOC_SNAPSHOT_CLONE => handle_clone(egfs, arg),
        EGFS_IOC_SNAPSHOT_LIST => handle_list(egfs, arg),
        _ => Err(KernelError::NotSupported),
    }
}
