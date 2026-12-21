#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! SGEG 身份/权限/存储子系统 syscall 分发。

use super::as_ret;

/// SGEG 私有系统调用
///
/// M4-sgeg: 按凭证/认证/系统信息/存储设备四段拆分为私有 helper,
/// 依次尝试并在首个命中处返回; 全部未命中返回 None.
pub(super) fn dispatch_sgeg(num: u64, args: [u64; 6]) -> Option<i64> {
    if let Some(ret) = dispatch_sgeg_cred(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_sgeg_auth(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_sgeg_info(num, args) {
        return Some(ret);
    }
    if let Some(ret) = dispatch_sgeg_storage(num, args) {
        return Some(ret);
    }
    None
}

/// 凭证 (UID/GID) 相关系统调用
fn dispatch_sgeg_cred(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_GETEGID, SYS_GETEUID, SYS_GETGID, SYS_GETGROUPS, SYS_GETRESGID, SYS_GETRESUID,
        SYS_GETUID, SYS_SETEGID, SYS_SETEUID, SYS_SETGID, SYS_SETGROUPS, SYS_SETREGID,
        SYS_SETRESGID, SYS_SETRESUID, SYS_SETREUID, SYS_SETUID,
    };
    let [a0, a1, a2, _a3, _a4, _a5] = args;

    Some(match num {
        // 凭证 - UID/GID
        SYS_GETUID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::getuid_syscall())
        }
        SYS_GETGID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::getgid_syscall())
        }
        SYS_SETUID => as_ret(crate::functions::sgeg::uid::setuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_SETGID => as_ret(crate::functions::sgeg::uid::setgid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_GETEUID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::geteuid_syscall())
        }
        SYS_GETEGID => {
            crate::functions::intcast::i64_from_usize(crate::functions::sgeg::uid::getegid_syscall())
        }
        SYS_SETEUID => as_ret(crate::functions::sgeg::uid::seteuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_SETEGID => as_ret(crate::functions::sgeg::uid::setegid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        )),
        SYS_SETREUID => as_ret(crate::functions::sgeg::uid::setreuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_SETREGID => as_ret(crate::functions::sgeg::uid::setregid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_GETGROUPS => as_ret(crate::functions::sgeg::uid::getgroups_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
        SYS_SETGROUPS => as_ret(crate::functions::sgeg::uid::setgroups_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
            a1,
        )),
        SYS_GETRESUID => as_ret(crate::functions::sgeg::uid::getresuid_syscall(a0, a1, a2)),
        SYS_SETRESUID => as_ret(crate::functions::sgeg::uid::setresuid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_u32_from_u64(a2),
        )),
        SYS_GETRESGID => as_ret(crate::functions::sgeg::uid::getresgid_syscall(a0, a1, a2)),
        SYS_SETRESGID => as_ret(crate::functions::sgeg::uid::setresgid_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
            crate::functions::intcast::low_u32_from_u64(a2),
        )),

        _ => return None,
    })
}

/// SGEG 认证/能力/域门控系统调用
fn dispatch_sgeg_auth(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_CAPGET, SYS_CAPSET, SYS_SGEG_CHANGE_PASSWORD, SYS_SGEG_CHECK_CAP,
        SYS_SGEG_CREATE_FIRST, SYS_SGEG_CREATE_IDENTITY, SYS_SGEG_DELETE_IDENTITY,
        SYS_SGEG_GET_CAPS, SYS_SGEG_GET_DOMAIN_FLAGS, SYS_SGEG_GET_PWM, SYS_SGEG_GRANT,
        SYS_SGEG_IDENTITY_INFO, SYS_SGEG_LOGIN, SYS_SGEG_LOGOUT, SYS_SGEG_REVOKE,
        SYS_SGEG_SET_DOMAIN_FLAGS, SYS_SGEG_SET_PWM, SYS_SGEG_VERIFY_PASSWORD,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // SGEG 认证
        SYS_SGEG_LOGIN => crate::functions::sgeg::auth::auth_login_syscall(a0, a1),
        SYS_SGEG_LOGOUT => crate::functions::sgeg::auth::auth_logout_syscall(),
        SYS_SGEG_CREATE_IDENTITY => crate::functions::sgeg::auth::auth_create_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u8_from_u64(a2),
        ),
        SYS_SGEG_DELETE_IDENTITY => crate::functions::sgeg::auth::auth_delete_syscall(a0),
        SYS_SGEG_IDENTITY_INFO => crate::functions::sgeg::auth::auth_info_syscall(a0),
        SYS_SGEG_CHANGE_PASSWORD => crate::functions::sgeg::auth::auth_changepw_syscall(a0, a1),
        SYS_SGEG_VERIFY_PASSWORD => crate::functions::sgeg::auth::auth_verify_syscall(a0),
        SYS_SGEG_CREATE_FIRST => crate::functions::sgeg::auth::auth_create_first_syscall(a0),
        SYS_SGEG_GRANT => crate::functions::sgeg::auth::auth_grant_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u16_from_u64(a2),
            a3,
        ),
        SYS_SGEG_REVOKE => crate::functions::sgeg::auth::auth_revoke_syscall(
            a0,
            a1,
            crate::functions::intcast::low_u16_from_u64(a2),
            a3,
        ),
        SYS_SGEG_CHECK_CAP => crate::functions::sgeg::auth::auth_check_cap_syscall(
            a0,
            crate::functions::intcast::low_u16_from_u64(a1),
            a2,
        ),
        SYS_SGEG_GET_CAPS => crate::functions::sgeg::auth::auth_get_caps_syscall(
            a0,
            crate::functions::intcast::low_u16_from_u64(a1),
        ),
        SYS_SGEG_GET_PWM => crate::functions::sgeg::auth::pwm_get_syscall(),
        SYS_SGEG_SET_PWM => crate::functions::sgeg::auth::pwm_set_syscall(a0),

        // 分册 9 批次 4: 域级行为门控 (DomainFlags) — 查询/设置当前进程
        SYS_SGEG_GET_DOMAIN_FLAGS => crate::functions::sgeg::domain::domain_flags_get_syscall(),
        SYS_SGEG_SET_DOMAIN_FLAGS => crate::functions::sgeg::domain::domain_flags_set_syscall(a0),

        // Linux capability ABI 映射 (分册 9 批次 3): 导出/写回 SYSTEM 域能力
        SYS_CAPGET => crate::functions::sgeg::auth::capget_syscall(a0, a1),
        SYS_CAPSET => crate::functions::sgeg::auth::capset_syscall(a0, a1),

        _ => return None,
    })
}

/// SGEG 系统信息与进程管理类系统调用
fn dispatch_sgeg_info(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_SGEG_BOOT_CHECK, SYS_SGEG_GETHOSTNAME, SYS_SGEG_PROC_CPUTIME, SYS_SGEG_PROC_LIST,
        SYS_SGEG_PROC_SETPRI, SYS_SGEG_PROC_SLEEP, SYS_SGEG_REBOOT, SYS_SGEG_SETHOSTNAME,
    };
    let [a0, a1, _a2, _a3, _a4, _a5] = args;

    Some(match num {
        // SGEG 系统信息
        SYS_SGEG_GETHOSTNAME => crate::functions::proc::sysinfo::gethostname_syscall(a0, a1),
        SYS_SGEG_SETHOSTNAME => crate::functions::proc::sysinfo::sethostname_syscall(a0, a1),
        SYS_SGEG_BOOT_CHECK => crate::functions::proc::sysinfo::boot_check_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),
        SYS_SGEG_PROC_LIST => crate::functions::proc::proc_mgmt::proc_list_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SGEG_PROC_SETPRI => crate::functions::proc::proc_mgmt::proc_setpri_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SGEG_PROC_CPUTIME => crate::functions::proc::proc_mgmt::sgeg_proc_cputime_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        ),
        SYS_SGEG_PROC_SLEEP => {
            // 单位约定: 输入为毫秒 (SGEG 策略), 底层 nanosleep 为纳秒.
            const MS_TO_NS: u64 = 1_000_000;
            let ns = a0 * MS_TO_NS;
            as_ret(crate::functions::timer::sleep::nanosleep_syscall(ns, a1))
        }
        SYS_SGEG_REBOOT => crate::functions::proc::sysinfo::reboot_syscall(
            crate::functions::intcast::low_i32_from_u64(a0),
        ),

        _ => return None,
    })
}

/// SGEG 存储设备管理与格式化系统调用
fn dispatch_sgeg_storage(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        SYS_SGEG_DISK_FORMAT, SYS_SGEG_DISK_INFO, SYS_SGEG_DISK_LIST, SYS_SGEG_DISK_PARTITION,
        SYS_SGEG_FAT_FORMAT, SYS_SGEG_HOTPLUG_STATUS,
    };
    // SYS_SGEG_DISK_INSTALL 仅 x86_64 (非 kernel_test) 或 kernel_test 模式使用
    // (aarch64 生产构建走 `_ =>` 兜底 ENOSYS, 与迁移前 privileged cfg 语义一致)
    #[cfg(any(feature = "kernel_test", target_arch = "x86_64"))]
    use crate::functions::syscall::types::SYS_SGEG_DISK_INSTALL;
    let [a0, a1, _a2, _a3, _a4, _a5] = args;

    Some(match num {
        // 存储设备
        SYS_SGEG_DISK_LIST => as_ret(crate::functions::sgeg::storage::disk::disk_list(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        )),
        SYS_SGEG_DISK_INFO => {
            match crate::functions::sgeg::storage::disk::disk_info(
                crate::functions::intcast::low_u32_from_u64(a0),
                a1,
            ) {
                Ok(()) => 0,
                Err(e) => e.as_ret(),
            }
        }
        SYS_SGEG_DISK_FORMAT => {
            match crate::functions::sgeg::storage::disk::disk_format(
                crate::functions::intcast::low_u32_from_u64(a0),
                a1,
            ) {
                Ok(()) => 0,
                Err(e) => e.as_ret(),
            }
        }
        SYS_SGEG_DISK_PARTITION => {
            match crate::functions::sgeg::storage::disk::disk_partition(
                crate::functions::intcast::low_u32_from_u64(a0),
                a1,
            ) {
                Ok(()) => 0,
                Err(e) => e.as_ret(),
            }
        }
        // T2 批 5: 引导安装 / 热插拔状态 自 privileged 回退层迁移
        // (委托 privileged 机制 sys_boot_install / sys_hotplug_status)
        #[cfg(all(not(feature = "kernel_test"), target_arch = "x86_64"))]
        SYS_SGEG_DISK_INSTALL => crate::functions::sgeg::storage::disk::boot_install_syscall(
            crate::functions::intcast::low_u32_from_u64(a0),
        ),
        #[cfg(feature = "kernel_test")]
        SYS_SGEG_DISK_INSTALL => crate::privileged::syscall::Errno::Enosys.as_ret(),
        SYS_SGEG_HOTPLUG_STATUS => crate::functions::sgeg::storage::disk::hotplug_status_syscall(
            a0,
            crate::functions::intcast::low_u32_from_u64(a1),
        ),
        SYS_SGEG_FAT_FORMAT => match crate::functions::sgeg::storage::disk::fat_format(
            crate::functions::intcast::low_u32_from_u64(a0),
        ) {
            Ok(()) => 0,
            Err(e) => e.as_ret(),
        },

        _ => return None,
    })
}
