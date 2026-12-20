#![deny(unsafe_code)]
//! @SAFE: 本文件不含 unsafe 代码。
//!
//! 其他 syscall 与 AHCI 诊断分发。

/// B-04.2 诊断: 取最后一块 AHCI 盘及其注册名.
#[cfg(feature = "ahci-wake")]
fn ahci_diag_last() -> Option<(u8, &'static str)> {
    let mut target = None;
    for drive in 0..8u8 {
        if let Some(name) = crate::privileged::egdf::egdf_blk_name(drive) {
            if name.starts_with("ahci") {
                target = Some((drive, name));
            }
        }
    }
    target
}

/// B-04.2 诊断: 取最后两块 AHCI 盘; 不足两块返回 `None`.
#[cfg(feature = "ahci-wake-fault")]
fn ahci_diag_last_two() -> Option<(u8, u8)> {
    let mut disks = [0u8; 8];
    let mut count = 0usize;
    for drive in 0..8u8 {
        if let Some(name) = crate::privileged::egdf::egdf_blk_name(drive) {
            if name.starts_with("ahci") && count < disks.len() {
                disks[count] = drive;
                count += 1;
            }
        }
    }
    (count >= 2).then(|| (disks[count - 2], disks[count - 1]))
}

/// B-04.2 诊断: 用户上下文对最后一块 AHCI 盘做 `count` 次单扇区读.
#[cfg(feature = "ahci-wake")]
fn ahci_diag_wake(count: u32) -> i64 {
    crate::slog_info!(Driver, "[AHCI-QD] wake syscall count={}", count);
    let Some((drive, name)) = ahci_diag_last() else {
        return 0;
    };
    crate::slog_info!(
        Driver,
        "[AHCI-QD] wake drive={} name={} removed={} outstanding={} pid={} irq={}",
        drive,
        name,
        crate::privileged::egdf::egdf_blk_is_removed(drive),
        crate::privileged::egdf::egdf_blk_outstanding(drive),
        crate::privileged::proc::process_get_current_pid(),
        crate::privileged::sync::in_irq_context()
    );
    crate::slog_info!(
        Driver,
        "[AHCI-QD] wake cpu={}",
        crate::privileged::smp::get_current_cpu()
    );
    let total = crate::privileged::egdf::egdf_blk_total_sectors(drive);
    let mut buf = [0u8; 512];
    let mut done = 0i64;
    for index in 0..u64::from(count) {
        let sector = total.saturating_sub(u64::from(count) + 1) + index;
        let rc = crate::privileged::egdf::egdf_blk_read(drive, sector, &mut buf);
        crate::slog_info!(Driver, "[AHCI-QD] read lba={} rc={}", sector, rc);
        if rc != 0 {
            break;
        }
        done += 1;
    }
    crate::slog_info!(Driver, "[AHCI-QD] wake done={}", done);
    done
}

/// B-04.2 负控制: 完成后超时注入, 返回该次读的 `-EIO`.
#[cfg(feature = "ahci-wake-fault")]
fn ahci_diag_fault() -> i64 {
    let Some((_, drive)) = ahci_diag_last_two() else {
        return -38;
    };
    let total = crate::privileged::egdf::egdf_blk_total_sectors(drive);
    let mut buf = [0u8; 512];
    crate::functions::driver::storage::ahci::ahci_force_post_completion_fault_once();
    let rc = crate::privileged::egdf::egdf_blk_read(drive, total.saturating_sub(1), &mut buf);
    crate::slog_info!(Driver, "[AHCI-QD] fault drive={} rc={}", drive, rc);
    i64::from(rc)
}

/// B-04.2 负控制: 完成竞态注入, 返回该次读的结果.
#[cfg(feature = "ahci-wake-fault")]
fn ahci_diag_race() -> i64 {
    let Some((_, drive)) = ahci_diag_last_two() else {
        return -38;
    };
    let total = crate::privileged::egdf::egdf_blk_total_sectors(drive);
    let mut buf = [0u8; 512];
    crate::functions::driver::storage::ahci::ahci_force_completion_race_once();
    let rc = crate::privileged::egdf::egdf_blk_read(drive, total.saturating_sub(2), &mut buf);
    crate::slog_info!(Driver, "[AHCI-QD] race drive={} rc={}", drive, rc);
    i64::from(rc)
}

/// B-04.2 诊断 syscall 入口; 仅诊断 feature 编译.
#[cfg(feature = "ahci-wake")]
pub(super) fn ahci_diag_dispatch(num: u64, a0: u64) -> Option<i64> {
    use crate::functions::syscall::types::{SYS_AHCI_QD_FAULT, SYS_AHCI_QD_RACE, SYS_AHCI_QD_WAKE};
    Some(match num {
        SYS_AHCI_QD_WAKE => {
            ahci_diag_wake(u32::from(crate::functions::intcast::low_u16_from_u64(a0)).max(1))
        }
        #[cfg(feature = "ahci-wake-fault")]
        SYS_AHCI_QD_FAULT => ahci_diag_fault(),
        #[cfg(feature = "ahci-wake-fault")]
        SYS_AHCI_QD_RACE => ahci_diag_race(),
        _ => return None,
    })
}

/// 其他系统调用 (POSIX Timer, 熵源等)
pub(super) fn dispatch_other(num: u64, args: [u64; 6]) -> Option<i64> {
    use crate::functions::syscall::types::{
        EG_CET, EG_EGDF_DRIVER, EG_FTRACE_DISABLE, EG_FTRACE_ENABLE, EG_FTRACE_READ,
        EG_FTRACE_STAT, EG_FW_DETACH, EG_FW_GET, EG_FW_GET_INFO, EG_FW_LOAD, EG_GET_CANARY,
        EG_KGDB_ENTER, EG_TICKLESS, EG_TIMESYNC, EG_UEFI, SYS_BPF, SYS_CLOCK_GETRES, SYS_FB_MMAP,
        SYS_FB_OPEN, SYS_FB_RELEASE, SYS_GETRANDOM, SYS_IO_URING_ENTER, SYS_IO_URING_SETUP,
        SYS_KEXEC_LOAD, SYS_TIMER_CREATE, SYS_TIMER_DELETE, SYS_TIMER_GETOVERRUN,
        SYS_TIMER_GETTIME, SYS_TIMER_SETTIME,
    };
    let [a0, a1, a2, a3, _a4, _a5] = args;

    Some(match num {
        // POSIX Timer (从 privileged 回退迁移, §6.1 下沉 functions/syscall/posix_timer)
        SYS_TIMER_CREATE => crate::functions::syscall::posix_timer::sys_timer_create(a0, a1, a2),
        SYS_TIMER_SETTIME => {
            crate::functions::syscall::posix_timer::sys_timer_settime(a0, a1, a2, a3)
        }
        SYS_TIMER_GETTIME => crate::functions::syscall::posix_timer::sys_timer_gettime(a0, a1),
        SYS_TIMER_DELETE => crate::functions::syscall::posix_timer::sys_timer_delete(a0),
        SYS_TIMER_GETOVERRUN => crate::functions::syscall::posix_timer::sys_timer_getoverrun(a0),
        SYS_CLOCK_GETRES => crate::functions::syscall::posix_timer::sys_clock_getres(a0, a1),

        // io_uring 异步 I/O (T2 批 3, syscall-followup): 委托 privileged 机制
        // (IoUring 实例表), functions 仅参数转换 + 错误码映射
        SYS_IO_URING_SETUP => crate::functions::io::iouring::io_uring_setup_syscall(a0),
        SYS_IO_URING_ENTER => crate::functions::io::iouring::io_uring_enter_syscall(a0, a1, a2),

        // eBPF / kexec (T2 批 4, syscall-followup): 既有安全代理接线,
        // 委托 privileged 机制 (debug::sys_bpf / driver::sys_kexec)
        SYS_BPF => crate::functions::debug::ebpf::bpf_syscall(a0, a1, a2),
        SYS_KEXEC_LOAD => crate::functions::driver::kexec::kexec_syscall(a0, a1, a2, a3),

        // P-8 门面收口: D7 CET / D8 Tickless / D9 TimeSync / D11 UEFI 四臂自 privileged
        // 回退层迁至此处, 改经各自 functions 安全门面 (shadow_stack / tickless /
        // time_sync / uefi 的 `*_syscall`). 迁前这 4 个门面的 `init()` 由 kernel_init
        // 编排调用而 `*_syscall()` 无任何调用者, 形成「门面 + privileged 直调」双路径;
        // 收口后门面成为访问该机制的唯一入口 (AGENTS.md §4.1).
        // 行为差异: 原 privileged `dispatch!` 宏会额外输出一行 klog 调试轨迹, 与
        // 已迁移的 SYS_KEXEC_LOAD 一致不再保留.
        EG_CET => crate::functions::proc::shadow_stack::cet_syscall(a0, a1, a2),
        EG_TICKLESS => crate::functions::timer::tickless::tickless_syscall(a0, a1, a2),
        EG_TIMESYNC => crate::functions::timer::time_sync::timesync_syscall(a0, a1, a2),
        EG_UEFI => crate::functions::driver::uefi::uefi_syscall(a0, a1, a2),
        // DP-3: 用户态设备驱动 ABI（节点枚举/绑定/MMIO 生命周期/IRQ 查询）
        EG_EGDF_DRIVER => crate::functions::egdf::user_driver::egdf_driver_syscall(a0, a1, a2, a3),

        // 帧缓冲 (T2 批 5, syscall-followup): 委托 privileged 机制
        // (机制函数: sys_fb_open / sys_fb_mmap / sys_fb_release)
        SYS_FB_OPEN => crate::functions::driver::fb::fb_open_syscall(a0, a1),
        SYS_FB_MMAP => crate::functions::driver::fb::fb_mmap_syscall(a0, a1, a2),
        SYS_FB_RELEASE => crate::functions::driver::fb::fb_release_syscall(a0),

        // 熵源 / Stack Canary (§6.1 下沉 functions/syscall/canary)
        SYS_GETRANDOM => crate::functions::syscall::canary::sys_getrandom(a0, a1, a2),
        EG_GET_CANARY => crate::functions::syscall::canary::sys_get_canary(a0, a1),

        // 设备固件加载 (§6.2 下沉 functions/syscall/firmware)
        EG_FW_LOAD => crate::functions::syscall::firmware::sys_fw_load(a0, a1, a2, a3),
        EG_FW_GET => crate::functions::syscall::firmware::sys_fw_get(a0, a1, a2, a3),
        EG_FW_GET_INFO => crate::functions::syscall::firmware::sys_fw_get_info(a0, a1),
        EG_FW_DETACH => crate::functions::syscall::firmware::sys_fw_detach(a0),

        // 内核调试 / 跟踪 (§6.2 下沉 functions/syscall/ftrace)
        EG_FTRACE_ENABLE => crate::functions::syscall::ftrace::sys_ftrace_enable(),
        EG_FTRACE_DISABLE => crate::functions::syscall::ftrace::sys_ftrace_disable(),
        EG_FTRACE_READ => crate::functions::syscall::ftrace::sys_ftrace_read(a0),
        EG_FTRACE_STAT => crate::functions::syscall::ftrace::sys_ftrace_stat(a0),
        EG_KGDB_ENTER => crate::functions::syscall::ftrace::sys_kgdb_enter(),

        _ => return None,
    })
}
