#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。机制状态与锁操作全部经 privileged 安全 API。
//! cgroup (Control Group) — functions 侧 syscall 策略入口
//!
//! ## 分层 (P-09.2)
//!
//! - `privileged::proc::cgroup`：cgroup 层级、成员迁移、四个资源控制器与
//!   全局管理器等机制状态；这些字段的生命周期和锁由 TCB 持有。
//! - `functions::proc::cgroup`：五个 `sys_cgroup_*` 的 syscall 参数解释、
//!   控制器/统计项编号映射与返回码策略；本文件 0 unsafe。
//!
//! 机制类型仍经 glob re-export 暴露，供 functions 内其他策略模块复用；
//! syscall 入口不再回落到 privileged dispatch。
//!
//! ## DECISION-J 归属反转记录 (2026-09-13)
//!
//! cgroup 层级管理器是进程资源控制机制状态，按统一判据迁回
//! `privileged/proc/cgroup.rs`。P-09.2 进一步把 syscall 策略与机制状态分离：
//! 机制留在 privileged，策略入口回到 functions，避免 privileged dispatch
//! 直接承载控制器编号等策略映射。

pub use crate::privileged::proc::cgroup::*;

/// 将 cgroup 子系统错误码转成 syscall 负返回码。
fn cgroup_errno(e: Errno) -> i64 {
    -(e as i64)
}

/// 在指定父 cgroup 下创建子 cgroup。
///
/// 成功返回新 cgroup id，初始化未完成或父组非法时返回负错误码。
#[must_use]
pub fn sys_cgroup_create(parent_id: u64, _name_ptr: u64, _name_len: u64) -> i64 {
    if !cgroup_is_initialized() {
        return cgroup_errno(Errno::Einval);
    }

    let name = alloc::format!("cg_{parent_id}");
    let id = cgroup_subsystem().create_cgroup(parent_id, &name);
    if id == 0 {
        return cgroup_errno(Errno::Einval);
    }
    id.cast_signed()
}

/// 销毁指定 cgroup。
///
/// 成功返回 0，初始化未完成或销毁失败时返回负错误码。
#[must_use]
pub fn sys_cgroup_destroy(cg_id: u64) -> i64 {
    if !cgroup_is_initialized() {
        return cgroup_errno(Errno::Einval);
    }
    match cgroup_subsystem().remove_cgroup(cg_id) {
        Ok(()) => 0,
        Err(e) => cgroup_errno(e),
    }
}

/// 将进程 `pid` 迁移到指定 cgroup。
///
/// 成功返回 0，初始化未完成或迁移失败时返回负错误码。
#[must_use]
pub fn sys_cgroup_attach(cg_id: u64, pid: u64) -> i64 {
    if !cgroup_is_initialized() {
        return cgroup_errno(Errno::Einval);
    }
    match cgroup_subsystem().migrate(crate::functions::intcast::low_u32_from_u64(pid), cg_id) {
        Ok(()) => 0,
        Err(e) => cgroup_errno(e),
    }
}

/// 设置指定 cgroup 的资源上限。
///
/// `controller`: 0=CPU 配额, 1=CPU 周期, 2=内存, 3=PID 上限。
/// 成功返回 0，初始化未完成、组不存在或控制器非法时返回负错误码。
#[must_use]
pub fn sys_cgroup_set_limit(cg_id: u64, controller: u64, value: u64) -> i64 {
    if !cgroup_is_initialized() {
        return cgroup_errno(Errno::Einval);
    }

    let Some(cg) = cgroup_subsystem().find(cg_id) else {
        return cgroup_errno(Errno::Enoent);
    };

    match controller {
        0 => cg.cpu.set_quota(value),
        1 => cg.cpu.set_period(value),
        2 => cg.memory.set_limit(value),
        3 => cg.pids.set_max(value),
        _ => return cgroup_errno(Errno::Einval),
    }

    0
}

/// 读取指定 cgroup 的统计值。
///
/// `stat_type` 选择统计项，成功返回非负值；初始化未完成、组不存在或
/// 统计项非法时返回负错误码。
#[must_use]
pub fn sys_cgroup_get_stat(cg_id: u64, stat_type: u64) -> i64 {
    use core::sync::atomic::Ordering;

    if !cgroup_is_initialized() {
        return cgroup_errno(Errno::Einval);
    }

    let Some(cg) = cgroup_subsystem().find(cg_id) else {
        return cgroup_errno(Errno::Enoent);
    };

    match stat_type {
        0 => cg.cpu.runtime_used.load(Ordering::Acquire).cast_signed(),
        1 => cg
            .memory
            .usage_in_bytes
            .load(Ordering::Acquire)
            .cast_signed(),
        2 => cg.pids.current.load(Ordering::Acquire).cast_signed(),
        3 => cg.io.stat_read_bytes.load(Ordering::Acquire).cast_signed(),
        4 => cg.io.stat_write_bytes.load(Ordering::Acquire).cast_signed(),
        5 => cg.cpu.nr_throttled.load(Ordering::Acquire).cast_signed(),
        6 => cg
            .memory
            .max_usage_in_bytes
            .load(Ordering::Acquire)
            .cast_signed(),
        7 => cg
            .pids
            .events_fork_fail
            .load(Ordering::Acquire)
            .cast_signed(),
        _ => cgroup_errno(Errno::Einval),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 初始化共享 `CGROUP_SUBSYSTEM`。测试只操作各自新建的子组，
    /// `OnceLock` 与组内锁保证并发安全，因此不新增测试专用取锁点。
    fn init_cgroup() {
        cgroup_init();
    }

    #[test]
    fn test_cgroup_create_destroy_returns_posix_codes() {
        init_cgroup();

        let id = sys_cgroup_create(0, 0, 0).cast_unsigned();
        assert!(id > 0, "根组下创建必须返回正 cgroup id");

        assert_eq!(
            sys_cgroup_destroy(0),
            cgroup_errno(Errno::Ebusy),
            "销毁根 cgroup 必须 EBUSY"
        );
        assert_eq!(sys_cgroup_destroy(id), 0, "空子组必须可销毁");
        assert_eq!(
            sys_cgroup_destroy(id),
            cgroup_errno(Errno::Enoent),
            "重复销毁必须 ENOENT"
        );
        assert_eq!(
            sys_cgroup_create(u64::MAX, 0, 0),
            cgroup_errno(Errno::Einval),
            "不存在的父组必须 EINVAL"
        );
    }

    #[test]
    fn test_cgroup_limit_stat_and_attach_keep_original_codes() {
        init_cgroup();

        let id = sys_cgroup_create(0, 0, 0).cast_unsigned();
        assert!(id > 0);

        assert_eq!(sys_cgroup_set_limit(id, 0, 4096), 0);
        assert_eq!(sys_cgroup_set_limit(id, 3, 64), 0);
        assert_eq!(
            sys_cgroup_set_limit(id, 99, 0),
            cgroup_errno(Errno::Einval),
            "未知控制器必须 EINVAL"
        );
        assert_eq!(
            sys_cgroup_set_limit(u64::MAX, 0, 0),
            cgroup_errno(Errno::Enoent),
            "未知 cgroup 必须 ENOENT"
        );

        assert_eq!(sys_cgroup_get_stat(id, 0), 0, "初始 CPU runtime 必须为 0");
        assert_eq!(
            sys_cgroup_get_stat(id, 99),
            cgroup_errno(Errno::Einval),
            "未知统计项必须 EINVAL"
        );
        assert_eq!(
            sys_cgroup_get_stat(u64::MAX, 0),
            cgroup_errno(Errno::Enoent),
            "未知 cgroup 必须 ENOENT"
        );

        assert_eq!(sys_cgroup_attach(id, 4242), 0, "迁移到子组必须成功");
        assert_eq!(
            sys_cgroup_attach(u64::MAX, 4242),
            cgroup_errno(Errno::Enoent),
            "迁移到不存在的组必须 ENOENT"
        );
        assert_eq!(sys_cgroup_attach(0, 4242), 0, "迁回根组必须成功");
        assert_eq!(sys_cgroup_destroy(id), 0, "迁空后的子组必须可销毁");
    }
}
